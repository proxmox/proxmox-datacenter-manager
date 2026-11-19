//! Subscription key pool management API.
//!
//! Manages a PDM-side pool of subscription keys, proposes key-to-node assignments, and pushes
//! assigned keys to remote nodes. All entries are added manually for now; each entry is a bare
//! `key` string with the product type derived from its prefix.

use std::collections::HashSet;

use anyhow::{Context, Error, bail, format_err};
use futures::future::join_all;

use proxmox_access_control::CachedUserInfo;
use proxmox_client::HttpApiClient;
use proxmox_config_digest::ConfigDigest;
use proxmox_log::{info, warn};
use proxmox_router::{
    Permission, Router, RpcEnvironment, SubdirMap, http_bail, http_err, list_subdirs_api_method,
};
use proxmox_schema::api;
use proxmox_section_config::typed::SectionConfigData;
use proxmox_sortable_macro::sortable;

use pdm_api_types::remotes::{REMOTE_ID_SCHEMA, Remote};
use pdm_api_types::subscription::{
    AddKeysResult, AdoptedEntry, AutoAssignProposal, ClearPendingResult, ProductType,
    ProposedAssignment, RemoteNodeStatus, SUBSCRIPTION_KEY_SCHEMA, SubscriptionKeyEntry,
    SubscriptionKeySource, SubscriptionLevel, pick_best_pve_socket_key, socket_count_from_key,
};
use pdm_api_types::{
    Authid, NODE_SCHEMA, PRIV_RESOURCE_AUDIT, PRIV_RESOURCE_MODIFY, PRIV_SYS_AUDIT, PRIV_SYS_MODIFY,
};

use crate::api::remotes::RemoteIterator;
use crate::api::resources::{
    get_subscription_info_for_remote, invalidate_subscription_info_for_remote,
};
use crate::context::PdmApplication;
use crate::pbs_client::PbsClient;

pub const ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(SUBDIRS))
    .subdirs(SUBDIRS);

#[sortable]
const SUBDIRS: SubdirMap = &sorted!([
    ("adopt-all", &Router::new().post(&API_METHOD_ADOPT_ALL)),
    ("adopt-key", &Router::new().post(&API_METHOD_ADOPT_KEY)),
    (
        "apply-pending",
        &Router::new().post(&API_METHOD_APPLY_PENDING)
    ),
    ("auto-assign", &Router::new().post(&API_METHOD_AUTO_ASSIGN)),
    ("bulk-assign", &Router::new().post(&API_METHOD_BULK_ASSIGN)),
    ("check", &Router::new().post(&API_METHOD_CHECK_SUBSCRIPTION)),
    (
        "clear-pending",
        &Router::new().post(&API_METHOD_CLEAR_PENDING)
    ),
    ("keys", &KEYS_ROUTER),
    ("node-status", &Router::new().get(&API_METHOD_NODE_STATUS)),
    ("queue-clear", &Router::new().post(&API_METHOD_QUEUE_CLEAR)),
    (
        "revert-pending-clear",
        &Router::new().post(&API_METHOD_REVERT_PENDING_CLEAR),
    ),
]);

const KEYS_ROUTER: Router = Router::new()
    .get(&API_METHOD_LIST_KEYS)
    .post(&API_METHOD_ADD_KEYS)
    .match_all("key", &KEY_ITEM_ROUTER);

const KEY_ITEM_ROUTER: Router = Router::new()
    .get(&API_METHOD_GET_KEY)
    .delete(&API_METHOD_DELETE_KEY)
    .subdirs(KEY_ITEM_SUBDIRS);

const KEY_ITEM_SUBDIRS: SubdirMap = &[("assignment", &ASSIGNMENT_ROUTER)];

const ASSIGNMENT_ROUTER: Router = Router::new()
    .post(&API_METHOD_SET_ASSIGNMENT)
    .delete(&API_METHOD_CLEAR_ASSIGNMENT);

/// Force-fresh node-status query so the next view reflects the new state instead of returning a
/// cached entry up to 5 minutes later. Used by auto-assign / apply-pending / clear-pending to
/// avoid double-driving a node that has already moved to Active in the cache window.
const FRESH_NODE_STATUS_MAX_AGE: u64 = 0;

/// Cached node-status freshness used by read-only views. Five minutes matches the resource-cache
/// convention and is short enough that admins rarely see stale data on the panel.
const PANEL_NODE_STATUS_MAX_AGE: u64 = 5 * 60;

/// Render a subscription key for worker logs and bail messages without exposing the full secret.
/// Keeps the product prefix and the first/last hex characters of the secret so an operator can
/// still tell two keys apart in a tail of `journalctl`, but the full key never lands in a log
/// file readable by anyone other than the priv user.
///
/// Uses `chars()` rather than byte slicing so a hostile remote returning a non-ASCII subscription
/// key cannot trigger a slice-on-non-char-boundary panic; schema-validated pool keys are pure
/// ASCII per `PRODUCT_KEY_REGEX`, but `redact_key` is also reached by the adoption path on a
/// live key the remote owned, which can be any string.
fn redact_key(key: &str) -> String {
    let Some((prefix, secret)) = key.split_once('-') else {
        return "<malformed-key>".to_string();
    };
    let mut chars = secret.chars();
    let Some(first) = chars.next() else {
        return format!("{prefix}-...");
    };
    match chars.next_back() {
        Some(last) => format!("{prefix}-{first}...{last}"),
        None => format!("{prefix}-{first}..."),
    }
}

/// Build the canonical 404 error for a missing pool entry.
fn key_not_found(key: &str) -> Error {
    http_err!(NOT_FOUND, "key '{key}' not found in pool")
}

#[api(
    returns: {
        type: Array,
        description: "List of subscription keys in the pool.",
        items: { type: SubscriptionKeyEntry },
    },
    access: {
        permission: &Permission::Privilege(&["system"], PRIV_SYS_AUDIT, false),
    },
)]
/// List all subscription keys in the key pool the caller has audit access to.
///
/// Unbound pool entries are visible to anyone holding the system-AUDIT bit. Bound entries are
/// additionally gated on per-remote `PRIV_RESOURCE_AUDIT` so that an operator who can audit the
/// pool but not a specific remote does not learn which keys are pinned to it (and through that,
/// the existence and rough size of that remote's deployment).
pub fn list_keys(
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Vec<SubscriptionKeyEntry>, Error> {
    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let user_info = CachedUserInfo::new()?;

    let (config, digest) = app.subscription_key_config().read()?;

    rpcenv["digest"] = digest.to_hex().into();
    Ok(config
        .into_iter()
        .filter_map(|(_id, mut entry)| {
            if let Some(remote) = entry.remote.as_deref() {
                if user_info.lookup_privs(&auth_id, &["resource", remote]) & PRIV_RESOURCE_AUDIT
                    == 0
                {
                    return None;
                }
            }
            entry.level = SubscriptionLevel::from_key(Some(&entry.key));
            Some(entry)
        })
        .collect())
}

#[api(
    input: {
        properties: {
            keys: {
                type: Array,
                description: "Subscription keys to add to the pool.",
                items: { schema: SUBSCRIPTION_KEY_SCHEMA },
            },
            digest: {
                type: ConfigDigest,
                optional: true,
            },
        },
    },
    returns: { type: AddKeysResult },
    access: {
        permission: &Permission::Privilege(&["system"], PRIV_SYS_MODIFY, false),
    },
)]
/// Add one or more subscription keys to the pool.
///
/// The key prefix determines the product type via [`ProductType::from_key`]. The schema regex
/// rejects anything that isn't a PVE or PBS key today; widen [`PRODUCT_KEY_REGEX`] in lockstep
/// with `from_key` and `push_key_to_remote` when PMG/POM remote support lands.
///
/// Duplicate keys within the input are silently collapsed to a single entry; the dropped count is
/// reported back so a CLI / API caller can tell pasting the same key twice apart from a genuine
/// add. Keys already present in the pool are still a hard CONFLICT - that is operator-visible
/// state, not an input typo. Apart from dedup the request stays all-or-nothing: a single bad
/// prefix or an existing-pool collision fails the call and leaves the pool untouched.
///
/// The post-save digest is set on the response so clients can chain a follow-up mutation without
/// a refetch round-trip.
pub async fn add_keys(
    keys: Vec<String>,
    digest: Option<ConfigDigest>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<AddKeysResult, Error> {
    if keys.is_empty() {
        http_bail!(BAD_REQUEST, "no keys provided");
    }

    // Dedup the input first (keep first occurrence); the existing-pool CONFLICT runs later in the
    // locked section, so a key both duplicated and already in the pool yields one CONFLICT.
    let mut entries: Vec<SubscriptionKeyEntry> = Vec::with_capacity(keys.len());
    let mut seen: HashSet<&str> = HashSet::new();
    let mut deduplicated = 0u32;
    for key in &keys {
        if !seen.insert(key.as_str()) {
            deduplicated += 1;
            continue;
        }
        let product_type = ProductType::from_key(key).ok_or_else(|| {
            // Currently unreachable because the schema regex caps inputs to known prefixes, but
            // a future regex widening (PMG/POM) where `from_key` lags behind would fire this -
            // redact defensively so a real key doesn't end up in the journal.
            warn!(
                "rejecting unrecognised key prefix '{}', possibly a new product line",
                redact_key(key),
            );
            http_err!(BAD_REQUEST, "unrecognised key format: {}", redact_key(key))
        })?;
        entries.push(SubscriptionKeyEntry {
            key: key.clone(),
            product_type,
            level: SubscriptionLevel::from_key(Some(key)),
            source: SubscriptionKeySource::Manual,
            ..Default::default()
        });
    }

    let added = entries.len() as u32;
    let new_digest = tokio::task::spawn_blocking(move || -> Result<ConfigDigest, Error> {
        let _lock = app.subscription_key_config().lock()?;
        let (mut config, config_digest) = app.subscription_key_config().read()?;
        config_digest.detect_modification(digest.as_ref())?;

        // `insert` returns the previous entry when one existed; treat that as the duplicate
        // signal. Doing this inline avoids a second pass over `entries` and falls out of the
        // loop on the first collision. The all-or-nothing contract holds because save_config
        // only runs after the loop completes, so a bail on entry N leaves the on-disk pool
        // untouched even if entries 1..N already landed in the in-memory `config`.
        for entry in entries {
            if let Some(existing) = config.insert(entry.key.clone(), entry) {
                http_bail!(CONFLICT, "key '{}' already exists in pool", existing.key);
            }
        }

        app.subscription_key_config().write(&config)
    })
    .await??;
    rpcenv["digest"] = new_digest.to_hex().into();
    Ok(AddKeysResult {
        added,
        deduplicated,
    })
}

#[api(
    input: {
        properties: {
            key: { schema: SUBSCRIPTION_KEY_SCHEMA },
        },
    },
    returns: { type: SubscriptionKeyEntry },
    access: {
        permission: &Permission::Privilege(&["system"], PRIV_SYS_AUDIT, false),
    },
)]
/// Get details for a single key.
///
/// Bound entries are hidden from operators who cannot audit the bound remote (mirrors the
/// `list_keys` filter); the response is the same 404 either way so a probe cannot distinguish
/// "key exists but you cannot see it" from "key not in pool".
pub fn get_key(
    key: String,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<SubscriptionKeyEntry, Error> {
    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let user_info = CachedUserInfo::new()?;

    let (config, digest) = app.subscription_key_config().read()?;
    rpcenv["digest"] = digest.to_hex().into();
    let mut entry = config
        .get(&key)
        .cloned()
        .ok_or_else(|| key_not_found(&key))?;

    if let Some(remote) = entry.remote.as_deref() {
        if user_info.lookup_privs(&auth_id, &["resource", remote]) & PRIV_RESOURCE_AUDIT == 0 {
            return Err(key_not_found(&key));
        }
    }

    entry.level = SubscriptionLevel::from_key(Some(&entry.key));
    Ok(entry)
}

#[api(
    // Required because save_shadow writes a priv:priv 0600 file (signed-blob storage); only the
    // privileged daemon can chown to that uid.
    protected: true,
    input: {
        properties: {
            key: { schema: SUBSCRIPTION_KEY_SCHEMA },
            digest: {
                type: ConfigDigest,
                optional: true,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["system"], PRIV_SYS_MODIFY, false),
    },
)]
/// Remove a key from the pool.
///
/// If the key is currently assigned to a remote node, the caller must also have
/// `PRIV_RESOURCE_MODIFY` on that remote, so an audit-only operator cannot release a key
/// another admin had pinned. Refuses if the key is currently the live active key on its bound
/// node, since dropping the pool entry would orphan that subscription on the remote: the
/// operator must run Clear Key on the Node Subscription Status panel first.
pub async fn delete_key(
    key: String,
    digest: Option<ConfigDigest>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<(), Error> {
    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let user_info = CachedUserInfo::new()?;

    // Authorise the caller against the entry's bound remote BEFORE hitting the network: an
    // operator with only PRIV_SYS_MODIFY should not be able to probe live subscription state on
    // a remote they cannot audit. Read the entry once without the lock for this gate; the
    // authoritative read happens under the spawn_blocking section below.
    let (pre_config, pre_digest) = app.subscription_key_config().read()?;
    let Some(pre_entry) = pre_config.get(&key) else {
        return Err(key_not_found(&key));
    };
    if let Some(assigned_remote) = pre_entry.remote.as_deref() {
        user_info.check_privs(
            &auth_id,
            &["resource", assigned_remote],
            PRIV_RESOURCE_MODIFY,
            false,
        )?;
    }

    // Live fetch must happen before the lock since the lock cannot span an .await. Pass the
    // pre-read binding so the helper hits only a remote we already priv-checked above: a
    // parallel rebind to a remote we cannot AUDIT would otherwise probe that remote here.
    let pre_binding = pre_entry.remote.as_deref().zip(pre_entry.node.as_deref());
    // Owned bool so the orphan guard inside spawn_blocking does not borrow `pre_config`.
    let pre_had_binding = pre_binding.is_some();
    let synced_block = check_synced_assignment_for_unassign(&app, &key, pre_binding).await?;
    drop(pre_config);

    // The lock + sync IO runs on a blocking thread so the async runtime is free for other work
    // even when /etc/proxmox-datacenter-manager/subscriptions is on slow storage. The
    // post-lock priv re-check is duplicated inside the closure since `user_info` cannot easily
    // cross the boundary; reconstructing it is cheap (it just reads the shared ACL cache).
    let new_digest = tokio::task::spawn_blocking(move || -> Result<ConfigDigest, Error> {
        let user_info = CachedUserInfo::new()?;
        let _lock = app.subscription_key_config().lock()?;
        let (mut config, config_digest) = app.subscription_key_config().read()?;
        config_digest.detect_modification(digest.as_ref())?;

        let Some(entry) = config.get(&key) else {
            return Err(key_not_found(&key));
        };

        // Re-check the priv on the locked entry: a parallel rebind during the live fetch could
        // have moved the binding to a remote the caller cannot modify.
        if let Some(assigned_remote) = entry.remote.as_deref() {
            user_info.check_privs(
                &auth_id,
                &["resource", assigned_remote],
                PRIV_RESOURCE_MODIFY,
                false,
            )?;
        }

        // Orphan guard: refuse on any post-lock divergence that makes the pre-lock live check
        // stale (still synced; digest moved while bound; binding appeared during the .await).
        let bound_post = entry.remote.is_some();
        let raced = config_digest != pre_digest;
        let still_synced = synced_block
            .as_ref()
            .map(|(r, n)| {
                entry.remote.as_deref() == Some(r.as_str())
                    && entry.node.as_deref() == Some(n.as_str())
            })
            .unwrap_or(false);
        let appeared_unchecked = !pre_had_binding && bound_post;
        if still_synced || (raced && bound_post) || appeared_unchecked {
            http_bail!(
                BAD_REQUEST,
                "key '{key}' is currently bound to a remote node with a live active \
                 subscription; run Clear Key on the Node Subscription Status panel first"
            );
        }

        config.remove(&key);
        // Save the authoritative pool config first: an interrupted remove must not leave a `key`
        // entry whose signed blob is gone. A stale shadow blob with no main entry is benign, as
        // readers do not consult it.
        let new_digest = app.subscription_key_config().write(&config)?;
        // Best-effort shadow cleanup. The shadow only caches signed info, so a corrupt or
        // otherwise unparseable shadow must not block removing the key from the pool: drop the
        // cached blob when the shadow loads, and leave the orphan entry behind otherwise.
        match app.subscription_key_config().read_shadow() {
            Ok(mut shadow) => {
                shadow.remove(&key);
                if let Err(err) = app.subscription_key_config().write_shadow(&shadow) {
                    warn!("key '{key}' removed from pool, but updating its shadow failed: {err}");
                }
            }
            Err(err) => warn!(
                "key '{key}' removed from pool, but its shadow could not be read to drop the \
                 cached info: {err}"
            ),
        }
        Ok(new_digest)
    })
    .await??;
    rpcenv["digest"] = new_digest.to_hex().into();

    Ok(())
}

#[api(
    input: {
        properties: {
            key: { schema: SUBSCRIPTION_KEY_SCHEMA },
            remote: { schema: REMOTE_ID_SCHEMA },
            // NODE_SCHEMA rejects path-traversal input before it ends up interpolated into the
            // remote URL `/api2/extjs/nodes/{node}/subscription`.
            node: { schema: NODE_SCHEMA },
            digest: {
                type: ConfigDigest,
                optional: true,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["system"], PRIV_SYS_MODIFY, false),
    },
)]
/// Bind a pool key to a remote node.
///
/// `PRIV_SYS_MODIFY` lets the caller touch the pool config; per-remote `PRIV_RESOURCE_MODIFY`
/// is enforced inside this handler so an operator cannot push a key to a remote they have no
/// other authority on.
pub async fn set_assignment(
    key: String,
    remote: String,
    node: String,
    digest: Option<ConfigDigest>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<(), Error> {
    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let user_info = CachedUserInfo::new()?;
    user_info.check_privs(
        &auth_id,
        &["resource", &remote],
        PRIV_RESOURCE_MODIFY,
        false,
    )?;

    // Pre-lock orphan-prevention for the rebind path: pushing the same key to a NEW remote at
    // the next Apply Pending makes the shop reissue the serverid against the new remote and
    // orphans whatever live subscription the old remote still ran. Same shape and same guard
    // as delete_key / clear_assignment; only fires when the binding actually moves (re-set to
    // the same target leaves the OLD binding intact and carries no orphan risk).
    let (pre_config, pre_digest) = app.subscription_key_config().read()?;
    let pre_entry = pre_config.get(&key);
    let pre_binding = pre_entry.and_then(|e| e.remote.as_deref().zip(e.node.as_deref()));
    let rebind_moves_binding = match pre_binding {
        Some((r, n)) => r != remote.as_str() || n != node.as_str(),
        None => false,
    };
    if rebind_moves_binding {
        if let Some((prev_remote, _)) = pre_binding {
            // Reassigning away from a previous remote requires modify on that remote too,
            // otherwise an audit-only-on-A operator could effectively pull a key off A by
            // re-binding it to a remote B they can modify and applying the push (which makes
            // the shop reissue the serverid to B and invalidates A).
            user_info.check_privs(
                &auth_id,
                &["resource", prev_remote],
                PRIV_RESOURCE_MODIFY,
                false,
            )?;
        }
    }
    let pre_had_binding = pre_binding.is_some();
    let synced_block = if rebind_moves_binding {
        check_synced_assignment_for_unassign(&app, &key, pre_binding).await?
    } else {
        None
    };
    drop(pre_config);

    // Lock + sync IO under spawn_blocking so the async runtime stays free during the file
    // operations. `user_info` is reconstructed inside the closure since the priv check happens
    // under the lock.
    let new_digest = tokio::task::spawn_blocking(move || -> Result<ConfigDigest, Error> {
        let user_info = CachedUserInfo::new()?;
        let _lock = app.subscription_key_config().lock()?;
        let (mut config, config_digest) = app.subscription_key_config().read()?;
        config_digest.detect_modification(digest.as_ref())?;

        let Some(stored_entry) = config.get(&key).cloned() else {
            return Err(key_not_found(&key));
        };
        let product_type = stored_entry.product_type;

        // Re-check the priv on the locked entry: a parallel rebind during the live fetch could
        // have moved the binding to a remote the caller cannot modify.
        if let Some(prev_remote) = stored_entry.remote.as_deref() {
            if prev_remote != remote {
                user_info.check_privs(
                    &auth_id,
                    &["resource", prev_remote],
                    PRIV_RESOURCE_MODIFY,
                    false,
                )?;
            }
        }

        // Orphan guard for the rebind path: refuse on any post-lock divergence that makes the
        // pre-lock live check stale (still synced; digest moved while bound; binding appeared
        // during the .await). Only fires when the binding moves: re-set to the same target
        // leaves the old binding intact and is not a rebind.
        let bound_post = stored_entry.remote.is_some();
        let post_moves = match (stored_entry.remote.as_deref(), stored_entry.node.as_deref()) {
            (Some(r), Some(n)) => r != remote.as_str() || n != node.as_str(),
            _ => false,
        };
        let raced = config_digest != pre_digest;
        let still_synced = synced_block
            .as_ref()
            .map(|(r, n)| {
                stored_entry.remote.as_deref() == Some(r.as_str())
                    && stored_entry.node.as_deref() == Some(n.as_str())
            })
            .unwrap_or(false);
        let appeared_unchecked = !pre_had_binding && bound_post && post_moves;
        if (still_synced && post_moves) || (raced && bound_post && post_moves) || appeared_unchecked
        {
            http_bail!(
                BAD_REQUEST,
                "key '{key}' is currently bound to a remote node with a live active \
                 subscription; run Clear Key on the Node Subscription Status panel before \
                 rebinding"
            );
        }

        let (remotes_config, _) = app.remote_config().read()?;
        let remote_entry = remotes_config
            .get(&remote)
            .ok_or_else(|| http_err!(NOT_FOUND, "remote '{remote}' not found"))?;

        if !product_type.matches_remote_type(remote_entry.ty) {
            http_bail!(
                BAD_REQUEST,
                "key type '{product_type}' does not match remote type '{}'",
                remote_entry.ty
            );
        }

        for (_id, other) in config.iter() {
            if other.key != key
                && other.remote.as_deref() == Some(remote.as_str())
                && other.node.as_deref() == Some(node.as_str())
            {
                http_bail!(
                    CONFLICT,
                    "key '{}' is already assigned to {remote}/{node}",
                    other.key
                );
            }
        }

        // Safe: the earlier `config.get(&key).cloned()` above proved the key exists, and the
        // `_lock` guard keeps the config stable across this section.
        let entry = config
            .get_mut(&key)
            .expect("entry verified to exist under lock above");
        entry.remote = Some(remote);
        entry.node = Some(node);
        if post_moves {
            // Drop any clear queued against the previous owner so it does not silently fire on
            // the new node at the next Apply Pending. Only on an actual move - re-asserting the
            // same binding must not silently cancel a queued Clear Key (use Revert / Clear
            // Pending for that).
            entry.pending_clear = false;
        }

        app.subscription_key_config().write(&config)
    })
    .await??;
    rpcenv["digest"] = new_digest.to_hex().into();

    Ok(())
}

#[api(
    input: {
        properties: {
            key: { schema: SUBSCRIPTION_KEY_SCHEMA },
            digest: {
                type: ConfigDigest,
                optional: true,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["system"], PRIV_SYS_MODIFY, false),
    },
)]
/// Drop the remote-node binding for a pool key.
///
/// Refuses when the binding is currently synced (the assigned key is the live active key on
/// its remote): unassigning then would orphan that subscription, so the operator must run
/// Clear Key on the Node Subscription Status panel first.
async fn clear_assignment(
    key: String,
    digest: Option<ConfigDigest>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<(), Error> {
    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let user_info = CachedUserInfo::new()?;

    // Authorise against the entry's bound remote BEFORE hitting the network. An operator with
    // only PRIV_SYS_MODIFY should not be able to probe live subscription state on a remote
    // they cannot audit. The authoritative re-check happens after the lock below.
    let (pre_config, pre_digest) = app.subscription_key_config().read()?;
    let pre_entry = pre_config.get(&key);
    if let Some(pre_entry) = pre_entry {
        if let Some(assigned_remote) = pre_entry.remote.as_deref() {
            user_info.check_privs(
                &auth_id,
                &["resource", assigned_remote],
                PRIV_RESOURCE_MODIFY,
                false,
            )?;
        }
    }

    // The live fetch must happen before the lock since the lock cannot span an .await. Snapshot
    // the digest above so the post-lock check below can refuse if a parallel admin rebound the
    // entry during the .await - in that race the original remote still has our live
    // subscription and unbinding here would orphan it. Pass the pre-read binding so the helper
    // hits only the remote the pre-priv check above already covered.
    let pre_binding = pre_entry.and_then(|e| e.remote.as_deref().zip(e.node.as_deref()));
    // Owned bool so the orphan guard inside spawn_blocking does not borrow `pre_config`.
    let pre_had_binding = pre_binding.is_some();
    let synced_block = check_synced_assignment_for_unassign(&app, &key, pre_binding).await?;
    drop(pre_config);

    // The lock + sync IO runs on a blocking thread so the async runtime is free for other work
    // even when /etc/proxmox-datacenter-manager/subscriptions is on slow storage. The post-lock
    // priv re-check is duplicated inside the closure since `user_info` cannot easily cross the
    // boundary; reconstructing it is cheap (it just reads the shared ACL cache).
    let new_digest = tokio::task::spawn_blocking(move || -> Result<ConfigDigest, Error> {
        let user_info = CachedUserInfo::new()?;
        let _lock = app.subscription_key_config().lock()?;
        let (mut config, config_digest) = app.subscription_key_config().read()?;
        config_digest.detect_modification(digest.as_ref())?;

        let Some(stored_entry) = config.get(&key).cloned() else {
            return Err(key_not_found(&key));
        };

        // Re-check the priv on the locked entry: a parallel rebind during the live fetch could
        // have moved the binding to a remote the caller cannot modify.
        if let Some(prev_remote) = stored_entry.remote.as_deref() {
            user_info.check_privs(
                &auth_id,
                &["resource", prev_remote],
                PRIV_RESOURCE_MODIFY,
                false,
            )?;
        }

        // Orphan guard: refuse on any post-lock divergence that makes the pre-lock live check
        // stale (still synced; digest moved while bound; binding appeared during the .await).
        let bound_post = stored_entry.remote.is_some();
        let raced = config_digest != pre_digest;
        let still_synced = synced_block
            .as_ref()
            .map(|(r, n)| {
                stored_entry.remote.as_deref() == Some(r.as_str())
                    && stored_entry.node.as_deref() == Some(n.as_str())
            })
            .unwrap_or(false);
        let appeared_unchecked = !pre_had_binding && bound_post;
        if still_synced || (raced && bound_post) || appeared_unchecked {
            http_bail!(
                BAD_REQUEST,
                "key '{key}' is currently bound to a remote node with a live active \
                 subscription; run Clear Key on the Node Subscription Status panel first"
            );
        }
        // Safe: the earlier `config.get(&key).cloned()` above proved the key exists, and the
        // `_lock` guard keeps the config stable across this section.
        let entry = config
            .get_mut(&key)
            .expect("entry verified to exist under lock above");
        entry.remote = None;
        entry.node = None;
        // pending_clear without a binding is meaningless - reset so a later reassignment does
        // not re-trigger a stale teardown.
        entry.pending_clear = false;

        app.subscription_key_config().write(&config)
    })
    .await??;
    rpcenv["digest"] = new_digest.to_hex().into();

    Ok(())
}

/// Pre-lock check for the unassign / delete-key paths ([`clear_assignment`] and [`delete_key`]):
/// returns the (remote, node) the entry is currently active on, if any, so the lock-protected
/// branch can refuse the operation and prompt the operator to run Clear Key first. Returns
/// `None` for entries with no binding, no live subscription, or a live subscription whose key
/// does not match the entry.
///
/// Takes the binding from the caller's pre-read entry rather than re-reading config so the
/// remote we hit on the network is the one the caller's pre-priv check already covered: a
/// parallel rebind between pre-read and here cannot redirect us at a remote the caller has no
/// AUDIT on.
async fn check_synced_assignment_for_unassign(
    app: &PdmApplication,
    key: &str,
    binding: Option<(&str, &str)>,
) -> Result<Option<(String, String)>, Error> {
    let Some((prev_remote, prev_node)) = binding else {
        return Ok(None);
    };
    let (remotes_config, _) = app.remote_config().read()?;
    let Some(remote_entry) = remotes_config.get(prev_remote) else {
        return Ok(None);
    };
    let live = match get_subscription_info_for_remote(app, remote_entry, FRESH_NODE_STATUS_MAX_AGE)
        .await
    {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };
    let synced = live
        .get(prev_node)
        .and_then(|info| info.as_ref())
        .map(|info| {
            info.status == proxmox_subscription::SubscriptionStatus::Active
                && info.key.as_deref() == Some(key)
        })
        .unwrap_or(false);
    Ok(synced.then_some((prev_remote.to_string(), prev_node.to_string())))
}

/// Push a single key to its assigned remote node. Operates on a borrowed `Remote` so the
/// caller can fetch the remotes-config once and reuse it.
async fn push_key_to_remote(
    app: &PdmApplication,
    remote: &Remote,
    key: &str,
    node_name: &str,
) -> Result<(), Error> {
    let product_type =
        ProductType::from_key(key).ok_or_else(|| format_err!("unrecognised key format: {key}"))?;

    match product_type {
        ProductType::Pve => {
            let client = app.client_factory().make_pve_client(remote)?;
            client
                .set_subscription(
                    node_name,
                    pve_api_types::SetSubscription {
                        key: key.to_string(),
                    },
                )
                .await?;
        }
        ProductType::Pbs => {
            let client = app.client_factory().make_pbs_client(remote)?;
            client
                .set_subscription(proxmox_subscription::SetSubscription {
                    key: key.to_string(),
                })
                .await?;
        }
        ProductType::Pmg | ProductType::Pom => {
            bail!("PDM cannot push '{product_type}' keys: no remote support yet");
        }
    }

    info!(
        "pushed key '{}' to {}/{node_name}",
        redact_key(key),
        remote.id,
    );
    Ok(())
}

/// Tear down a node's subscription via the remote's `/nodes/{node}/subscription` endpoint.
async fn delete_subscription_on_remote(
    app: &PdmApplication,
    remote: &Remote,
    product_type: ProductType,
    node_name: &str,
) -> Result<(), Error> {
    match product_type {
        ProductType::Pve => {
            let client = app.client_factory().make_pve_client(remote)?;
            client.delete_subscription(node_name).await?;
        }
        ProductType::Pbs => {
            let client = app.client_factory().make_pbs_client(remote)?;
            if !delete_pbs_subscription(&client).await? {
                info!("no subscription on {}/{node_name} to remove", remote.id);
                return Ok(());
            }
        }
        ProductType::Pmg | ProductType::Pom => {
            bail!("PDM cannot clear '{product_type}' keys: no remote support yet");
        }
    }

    info!("removed subscription from {}/{node_name}", remote.id);
    Ok(())
}

/// Remove the subscription of a PBS node and return whether it had one.
///
/// Unlike PVE, PBS fails to remove a subscription that does not exist. It also hides the key from
/// users and tokens without Sys.Audit on '/', so only a "not found" status without a key means
/// that there is none.
async fn delete_pbs_subscription<C>(client: &PbsClient<C>) -> Result<bool, Error>
where
    C: HttpApiClient<Body = proxmox_http::Body>,
{
    let info = client.get_subscription().await?;
    if info.status == proxmox_subscription::SubscriptionStatus::NotFound && info.key.is_none() {
        return Ok(false);
    }
    client.delete_subscription().await?;
    Ok(true)
}

/// Trigger a fresh shop-side subscription check on `remote`/`node` and return once the remote
/// has stored the result. Equivalent to the per-product "Check" button, just driven through PDM.
async fn check_subscription_on_remote(
    app: &PdmApplication,
    remote: &Remote,
    product_type: ProductType,
    node_name: &str,
) -> Result<(), Error> {
    match product_type {
        ProductType::Pve => {
            let client = app.client_factory().make_pve_client(remote)?;
            client
                .update_subscription(
                    node_name,
                    pve_api_types::UpdateSubscription { force: Some(true) },
                )
                .await?;
        }
        ProductType::Pbs => {
            let client = app.client_factory().make_pbs_client(remote)?;
            client
                .check_subscription(proxmox_subscription::UpdateSubscription { force: Some(true) })
                .await?;
        }
        ProductType::Pmg | ProductType::Pom => {
            bail!("PDM cannot check '{product_type}' keys: no remote support yet");
        }
    }

    info!("re-checked subscription on {}/{node_name}", remote.id);
    Ok(())
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            // NODE_SCHEMA rejects path-traversal input before it ends up interpolated into
            // the remote URL `/api2/extjs/nodes/{node}/subscription`.
            node: { schema: NODE_SCHEMA },
            digest: {
                type: ConfigDigest,
                optional: true,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["system"], PRIV_SYS_MODIFY, false),
    },
)]
/// Queue a clear on a remote node, that is, mark its subscription for removal so the key can
/// be reassigned elsewhere.
///
/// Sets `pending_clear` on the pool entry currently bound to (remote, node). Apply Pending
/// later issues the DELETE on the remote and clears the binding on success; Discard Pending only
/// resets the flag and leaves the binding intact so the operator can retry.
///
/// Refuses if no pool entry is bound to (remote, node): importing a foreign live subscription
/// into the pool is the job of the explicit Adopt Key action, not a side effect of queueing a
/// clear. The split keeps the audit trail honest; queueing a clear should only ever schedule
/// a removal, never silently materialise new pool state the operator did not ask for.
///
/// Per-remote `PRIV_RESOURCE_MODIFY` is enforced inside the handler so an operator with global
/// system access alone cannot tear down subscriptions on remotes they have no other authority on.
async fn queue_clear(
    remote: String,
    node: String,
    digest: Option<ConfigDigest>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<(), Error> {
    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let user_info = CachedUserInfo::new()?;
    user_info.check_privs(
        &auth_id,
        &["resource", &remote],
        PRIV_RESOURCE_MODIFY,
        false,
    )?;

    // No live fetch: the pool entry's binding is authoritative for queueing the operation; the
    // worker re-validates against the live remote at apply time and aborts if the remote runs a
    // different key.
    //
    // The lock + sync IO runs on a blocking thread so the async runtime stays free for other
    // work even when /etc/proxmox-datacenter-manager/subscriptions is on slow storage.
    let new_digest = tokio::task::spawn_blocking(move || -> Result<ConfigDigest, Error> {
        let _lock = app.subscription_key_config().lock()?;
        let (mut config, config_digest) = app.subscription_key_config().read()?;
        config_digest.detect_modification(digest.as_ref())?;

        let bound_id = config
            .iter()
            .find(|(_, e)| {
                e.remote.as_deref() == Some(remote.as_str())
                    && e.node.as_deref() == Some(node.as_str())
            })
            .map(|(id, _)| id.to_string());

        let Some(id) = bound_id else {
            http_bail!(
                BAD_REQUEST,
                "no pool-managed assignment on {remote}/{node}; \
                 run Adopt Key first to import a foreign subscription into the pool"
            );
        };
        let entry = config
            .get_mut(&id)
            .expect("entry verified to exist under lock above");
        if entry.pending_clear {
            http_bail!(BAD_REQUEST, "clear already queued for {remote}/{node}");
        }
        entry.pending_clear = true;

        app.subscription_key_config().write(&config)
    })
    .await??;
    rpcenv["digest"] = new_digest.to_hex().into();
    Ok(())
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA },
            digest: {
                type: ConfigDigest,
                optional: true,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["system"], PRIV_SYS_MODIFY, false),
    },
)]
/// Drop a queued Clear Key on `remote`/`node` while keeping the binding intact.
///
/// Backs out a Queue Clear on a single node without going through the global Discard Pending
/// path (which scrubs every pending change in the pool). The binding stays so the operator can
/// retry the queueing or leave the live subscription untouched.
async fn revert_pending_clear(
    remote: String,
    node: String,
    digest: Option<ConfigDigest>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<(), Error> {
    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let user_info = CachedUserInfo::new()?;
    user_info.check_privs(
        &auth_id,
        &["resource", &remote],
        PRIV_RESOURCE_MODIFY,
        false,
    )?;

    let new_digest = tokio::task::spawn_blocking(move || -> Result<ConfigDigest, Error> {
        let _lock = app.subscription_key_config().lock()?;
        let (mut config, config_digest) = app.subscription_key_config().read()?;
        config_digest.detect_modification(digest.as_ref())?;

        let bound_id = config
            .iter()
            .find(|(_, e)| {
                e.remote.as_deref() == Some(remote.as_str())
                    && e.node.as_deref() == Some(node.as_str())
            })
            .map(|(id, _)| id.to_string());

        let Some(id) = bound_id else {
            http_bail!(BAD_REQUEST, "no pool-managed assignment on {remote}/{node}");
        };
        let entry = config
            .get_mut(&id)
            .expect("entry verified to exist under lock above");
        if !entry.pending_clear {
            http_bail!(BAD_REQUEST, "no pending clear queued on {remote}/{node}");
        }
        entry.pending_clear = false;

        app.subscription_key_config().write(&config)
    })
    .await??;
    rpcenv["digest"] = new_digest.to_hex().into();
    Ok(())
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            // NODE_SCHEMA rejects path-traversal input before it ends up interpolated into the
            // remote URL `/api2/extjs/nodes/{node}/subscription`.
            node: { schema: NODE_SCHEMA },
        },
    },
    access: {
        permission: &Permission::Privilege(&["system"], PRIV_SYS_MODIFY, false),
    },
)]
/// Trigger a fresh shop-side subscription check on `remote`/`node`.
///
/// Mirrors the per-product "Check" button on PVE / PBS: drives the remote's
/// `update_subscription(force=true)` endpoint so a status that went stale at the shop (Invalid,
/// Expired) gets re-verified without waiting for the next periodic check. The cached
/// subscription state for the remote is invalidated so the next node-status read reflects the
/// fresh verdict instead of a 5-minute-stale snapshot.
///
/// Per-remote `PRIV_RESOURCE_MODIFY` is enforced inside the handler since the call costs an
/// outbound HTTPS request to the shop.
async fn check_subscription(
    remote: String,
    node: String,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<(), Error> {
    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let user_info = CachedUserInfo::new()?;
    user_info.check_privs(
        &auth_id,
        &["resource", &remote],
        PRIV_RESOURCE_MODIFY,
        false,
    )?;

    let (remotes_config, _) = app.remote_config().read()?;
    let remote_entry = remotes_config
        .get(&remote)
        .ok_or_else(|| http_err!(NOT_FOUND, "remote '{remote}' not found"))?;

    let product_type = match remote_entry.ty {
        pdm_api_types::remotes::RemoteType::Pve => ProductType::Pve,
        pdm_api_types::remotes::RemoteType::Pbs => ProductType::Pbs,
    };

    check_subscription_on_remote(&app, remote_entry, product_type, &node)
        .await
        .map_err(|err| {
            crate::remote_error::http_error(format_args!("check failed on {remote}/{node}"), &err)
        })?;
    invalidate_subscription_info_for_remote(app.api_cache(), &remote).await;
    Ok(())
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            // NODE_SCHEMA rejects path-traversal input before it ends up interpolated into the
            // remote URL `/api2/extjs/nodes/{node}/subscription`.
            node: { schema: NODE_SCHEMA },
            digest: {
                type: ConfigDigest,
                optional: true,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["system"], PRIV_SYS_MODIFY, false),
    },
)]
/// Adopt the live subscription on a remote node into the pool.
///
/// Reads the live current key from `remote`/`node` and brings the pool under management of it
/// without touching the remote (no DELETE / push). Three sub-cases for the live key:
///
/// - Not in the pool: a fresh `Adopted` entry is inserted, bound to (remote, node).
/// - In the pool, unbound: rebound to (remote, node); the source is left untouched so a key
///   that was originally added manually keeps its `Manual` label even after a remote re-import.
/// - In the pool, bound elsewhere: refused; the operator has to reconcile the binding first.
///
/// Refuses if a pool entry is already bound to (remote, node): adopting a node that is already
/// pool-managed would either be a no-op or a footgun (rebinding the same node to a different
/// key in the pool), so the caller has to pick the right Assign/Clear path explicitly.
///
/// Per-remote `PRIV_RESOURCE_MODIFY` is enforced inside the handler so an operator with global
/// system access alone cannot pull subscriptions off remotes they have no other authority on
/// (an adopted key bound to (remote, node) is itself an audit-side surface against that node).
async fn adopt_key(
    remote: String,
    node: String,
    digest: Option<ConfigDigest>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<(), Error> {
    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let user_info = CachedUserInfo::new()?;
    user_info.check_privs(
        &auth_id,
        &["resource", &remote],
        PRIV_RESOURCE_MODIFY,
        false,
    )?;

    // Pre-fetch digest to catch a parallel set_assignment during the live read below.
    let (_pre_config, pre_digest) = app.subscription_key_config().read()?;

    // Fetch live state before grabbing the config lock so the network call does not pin the
    // lock for the duration of a remote query.
    let (remotes_config, _) = app.remote_config().read()?;
    let remote_entry = remotes_config
        .get(&remote)
        .ok_or_else(|| http_err!(NOT_FOUND, "remote '{remote}' not found"))?;
    let live = get_subscription_info_for_remote(&app, remote_entry, FRESH_NODE_STATUS_MAX_AGE)
        .await
        .map_err(|err| {
            crate::remote_error::http_error(
                format_args!("could not read subscription on {remote}/{node}"),
                &err,
            )
        })?;
    let live_current_key: String = live
        .get(&node)
        .and_then(|info| info.as_ref())
        .and_then(|info| info.key.clone())
        .ok_or_else(|| {
            http_err!(
                NOT_FOUND,
                "no live subscription on {remote}/{node} to adopt"
            )
        })?;

    // The lock + sync IO runs on a blocking thread so the async runtime stays free for other
    // work even when /etc/proxmox-datacenter-manager/subscriptions is on slow storage.
    let new_digest = tokio::task::spawn_blocking(move || -> Result<ConfigDigest, Error> {
        let _lock = app.subscription_key_config().lock()?;
        let (mut config, config_digest) = app.subscription_key_config().read()?;
        config_digest.detect_modification(digest.as_ref())?;
        if config_digest != pre_digest {
            http_bail!(
                CONFLICT,
                "pool config changed during live fetch; refresh and retry adopt of \
                 {remote}/{node}"
            );
        }

        let target_bound = config.iter().any(|(_, e)| {
            e.remote.as_deref() == Some(remote.as_str()) && e.node.as_deref() == Some(node.as_str())
        });
        if target_bound {
            http_bail!(
                BAD_REQUEST,
                "{remote}/{node} is already pool-managed; adopt only applies to foreign \
                 subscriptions"
            );
        }

        if let Some(existing) = config.get_mut(&live_current_key) {
            if existing.remote.is_some() || existing.node.is_some() {
                http_bail!(
                    CONFLICT,
                    "key '{}' is in the pool but bound elsewhere; resolve manually first",
                    redact_key(&live_current_key),
                );
            }
            existing.remote = Some(remote.clone());
            existing.node = Some(node.clone());
        } else {
            // Schema-validate the live key before letting it touch the on-disk pool. The
            // remote claimed it via /nodes/{node}/subscription, but that surface is not a
            // strict-schema gate (older PVE versions accept whatever the operator typed at
            // setup time), so re-validate here against the same schema that manual entry
            // uses.
            SUBSCRIPTION_KEY_SCHEMA
                .parse_simple_value(&live_current_key)
                .map_err(|err| {
                    http_err!(
                        BAD_REQUEST,
                        "key '{}' rejected: {err}",
                        redact_key(&live_current_key),
                    )
                })?;
            let product_type = ProductType::from_key(&live_current_key).ok_or_else(|| {
                http_err!(
                    BAD_REQUEST,
                    "unrecognised key prefix: {}",
                    redact_key(&live_current_key),
                )
            })?;
            let entry = SubscriptionKeyEntry {
                key: live_current_key.clone(),
                product_type,
                level: SubscriptionLevel::from_key(Some(&live_current_key)),
                source: SubscriptionKeySource::Adopted,
                remote: Some(remote.clone()),
                node: Some(node.clone()),
                ..Default::default()
            };
            config.insert(live_current_key, entry);
        }

        app.subscription_key_config().write(&config)
    })
    .await??;
    rpcenv["digest"] = new_digest.to_hex().into();
    Ok(())
}

#[api(
    input: {
        properties: {
            digest: {
                type: ConfigDigest,
                optional: true,
            },
        },
    },
    returns: {
        type: Array,
        description: "List of (remote, node, key) tuples that were adopted into the pool.",
        items: { type: AdoptedEntry },
    },
    access: {
        permission: &Permission::Privilege(&["system"], PRIV_SYS_MODIFY, false),
    },
)]
/// Adopt every foreign live subscription in one transaction.
///
/// Walks the node-status view (so only remotes the caller can audit are considered), collects
/// every (remote, node) that has a live current key but no pool entry bound to it, and imports
/// each one into the pool with source = `Adopted`. Candidates are skipped (not adopted, not an
/// error) when:
///
/// - The caller has no `PRIV_RESOURCE_MODIFY` on the candidate's remote: an audit-only operator
///   should not be able to materialise pool state for a remote they cannot manage.
/// - The live key is already in the pool but bound elsewhere: leaving the rebind as a manual
///   step keeps the bulk action from silently competing with a deliberate prior assignment.
/// - The live key fails schema validation or its prefix is unknown: a buggy or malicious
///   remote should not be able to inject garbage into the pool through a bulk shortcut.
///
/// Successfully-adopted entries are returned so the caller (CLI / UI) can summarise the outcome
/// without needing a separate refresh round-trip.
async fn adopt_all(
    digest: Option<ConfigDigest>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Vec<AdoptedEntry>, Error> {
    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;

    // Use a fresh node-status snapshot: a cached entry from minutes ago could miss a live
    // subscription that was just installed on a remote, or vice-versa, claim a subscription
    // that has since been removed. Adopting bogus or already-cleared keys would be a footgun.
    let node_statuses = collect_node_status(&app, FRESH_NODE_STATUS_MAX_AGE, rpcenv).await?;

    // Lock + sync IO under spawn_blocking. The closure re-resolves the candidate set under the
    // lock: a parallel admin's Assign / Adopt between the network read above and the lock
    // acquisition here would otherwise let us race-import a key that has just been bound by
    // them.
    let (adopted, new_digest_opt) = tokio::task::spawn_blocking(
        move || -> Result<(Vec<AdoptedEntry>, Option<ConfigDigest>), Error> {
            let user_info = CachedUserInfo::new()?;
            let _lock = app.subscription_key_config().lock()?;
            let (mut config, config_digest) = app.subscription_key_config().read()?;
            config_digest.detect_modification(digest.as_ref())?;

            let mut adopted: Vec<AdoptedEntry> = Vec::new();
            for n in &node_statuses {
                let Some(current_key) = n.current_key.as_deref() else {
                    continue;
                };
                if n.assigned_key.is_some() {
                    continue;
                }
                if user_info.lookup_privs(&auth_id, &["resource", &n.remote]) & PRIV_RESOURCE_MODIFY
                    == 0
                {
                    continue;
                }
                // Re-validate foreign node name: later interpolated into remote URL.
                if NODE_SCHEMA.parse_simple_value(&n.node).is_err() {
                    warn!(
                        "skipping adopt-all candidate on {}/{}: node name fails schema",
                        n.remote, n.node,
                    );
                    continue;
                }
                // Re-check binding state under the lock - between the network read and here a
                // parallel Adopt / Assign on the same target could have created a pool entry
                // bound to (remote, node) that the cached node-status snapshot did not see.
                let target_bound = config.iter().any(|(_, e)| {
                    e.remote.as_deref() == Some(n.remote.as_str())
                        && e.node.as_deref() == Some(n.node.as_str())
                });
                if target_bound {
                    continue;
                }

                if let Some(existing) = config.get_mut(current_key) {
                    if existing.remote.is_some() || existing.node.is_some() {
                        // Bound elsewhere: leave the rebind as an explicit operator decision.
                        continue;
                    }
                    existing.remote = Some(n.remote.clone());
                    existing.node = Some(n.node.clone());
                } else {
                    if SUBSCRIPTION_KEY_SCHEMA
                        .parse_simple_value(current_key)
                        .is_err()
                    {
                        warn!(
                            "skipping adopt-all candidate on {}/{}: key '{}' fails schema",
                            n.remote,
                            n.node,
                            redact_key(current_key),
                        );
                        continue;
                    }
                    let Some(product_type) = ProductType::from_key(current_key) else {
                        warn!(
                            "skipping adopt-all candidate on {}/{}: unrecognised key prefix \
                             '{}'",
                            n.remote,
                            n.node,
                            redact_key(current_key),
                        );
                        continue;
                    };
                    let entry = SubscriptionKeyEntry {
                        key: current_key.to_string(),
                        product_type,
                        level: SubscriptionLevel::from_key(Some(current_key)),
                        source: SubscriptionKeySource::Adopted,
                        remote: Some(n.remote.clone()),
                        node: Some(n.node.clone()),
                        ..Default::default()
                    };
                    config.insert(current_key.to_string(), entry);
                }
                adopted.push(AdoptedEntry {
                    remote: n.remote.clone(),
                    node: n.node.clone(),
                    key: current_key.to_string(),
                });
            }

            let new_digest = if adopted.is_empty() {
                None
            } else {
                Some(app.subscription_key_config().write(&config)?)
            };
            Ok((adopted, new_digest))
        },
    )
    .await??;

    if let Some(new_digest) = new_digest_opt {
        rpcenv["digest"] = new_digest.to_hex().into();
    }
    Ok(adopted)
}

#[api(
    input: {
        properties: {
            "max-age": {
                type: u64,
                optional: true,
                description: "Override the cache freshness window in seconds. \
                              Default 300 for panel views; pass 0 to force a fresh query.",
            },
        },
    },
    returns: {
        type: Array,
        description: "Subscription status of all remote nodes the user can audit.",
        items: { type: RemoteNodeStatus },
    },
    access: {
        permission: &Permission::Privilege(&["system"], PRIV_SYS_AUDIT, false),
    },
)]
/// Get the subscription status of every remote node the caller can audit, combined with key pool
/// assignment information.
///
/// Per-remote `PRIV_RESOURCE_AUDIT` is enforced inside the handler so users only see remotes
/// they may audit.
async fn node_status(
    max_age: Option<u64>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Vec<RemoteNodeStatus>, Error> {
    collect_node_status(&app, max_age.unwrap_or(PANEL_NODE_STATUS_MAX_AGE), rpcenv).await
}

/// Shared helper: fan out subscription queries to all remotes the caller has audit privilege on,
/// in parallel, reusing the per-remote API cache via `get_subscription_info_for_remote`.
/// Joins the results with the key-pool assignment table.
async fn collect_node_status(
    app: &PdmApplication,
    max_age: u64,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Vec<RemoteNodeStatus>, Error> {
    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let user_info = CachedUserInfo::new()?;

    let visible_remotes: Vec<(String, Remote)> = RemoteIterator::new(app.remote_config())?
        .any_privs(&user_info, &auth_id, PRIV_RESOURCE_AUDIT)
        .into_iter()
        .collect();

    let (keys_config, _) = app.subscription_key_config().read()?;

    // `get_subscription_info_for_remote` re-uses the per-remote API cache so this
    // fan-out is safe to run concurrently.
    let fetch = visible_remotes.iter().map(|(name, remote)| async move {
        let res = get_subscription_info_for_remote(app, remote, max_age).await;
        (name.clone(), remote.ty, res)
    });
    let results = join_all(fetch).await;

    let mut out = Vec::new();
    for (remote_name, remote_ty, result) in results {
        let node_infos = match result {
            Ok(info) => info,
            Err(err) => {
                warn!(
                    "failed to query subscription for remote {remote_name}: {}",
                    crate::remote_error::describe_error(&err)
                );
                continue;
            }
        };

        for (node_name, node_info) in &node_infos {
            let (status, level, sockets, current_key, check_time, next_due_date) = match node_info {
                Some(info) => (
                    info.status,
                    info.level,
                    info.sockets,
                    info.key.clone(),
                    info.check_time,
                    info.next_due_date.clone(),
                ),
                None => (
                    proxmox_subscription::SubscriptionStatus::NotFound,
                    SubscriptionLevel::None,
                    None,
                    None,
                    None,
                    None,
                ),
            };

            let pool_entry = keys_config.iter().find(|(_id, entry)| {
                entry.remote.as_deref() == Some(remote_name.as_str())
                    && entry.node.as_deref() == Some(node_name.as_str())
            });
            let (assigned_key, pending_clear) = match pool_entry {
                Some((_id, entry)) => (Some(entry.key.clone()), entry.pending_clear),
                None => (None, false),
            };

            out.push(RemoteNodeStatus {
                remote: remote_name.clone(),
                ty: remote_ty,
                node: node_name.to_string(),
                sockets,
                status,
                level,
                assigned_key,
                current_key,
                pending_clear,
                check_time,
                next_due_date,
            });
        }
    }

    out.sort_by(|a, b| (&a.remote, &a.node).cmp(&(&b.remote, &b.node)));
    Ok(out)
}

#[api(
    returns: { type: AutoAssignProposal },
    access: {
        permission: &Permission::Privilege(&["system"], PRIV_SYS_MODIFY, false),
    },
)]
/// Compute a proposed mapping of unused pool keys to nodes without an active subscription.
///
/// Returns the plan plus snapshots of the inputs (pool digest and a hash of the consulted
/// node-status). The plan is committed by `bulk_assign` and rejected there if either snapshot no
/// longer matches the live state, so an operator never silently applies a plan that drifted
/// between preview and commit.
///
/// `PRIV_SYS_MODIFY` is required to *preview* the plan; the actual commit performed by
/// `bulk_assign` additionally drops proposals on any remote the caller cannot
/// `PRIV_RESOURCE_MODIFY`, so an audit-only-on-a-remote operator can see the suggestion but the
/// write never lands there.
///
/// The response carries nested `AutoAssignProposal` data; clients must submit follow-up
/// `bulk_assign` calls with an `application/json` body, the form-urlencoded path cannot encode
/// the nested structure.
async fn auto_assign(
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<AutoAssignProposal, Error> {
    let node_statuses = collect_node_status(&app, FRESH_NODE_STATUS_MAX_AGE, rpcenv).await?;
    let (config, keys_digest) = app.subscription_key_config().read()?;
    let assignments = compute_proposals(&config, &node_statuses);
    Ok(AutoAssignProposal {
        assignments,
        keys_digest,
        node_status_digest: hash_node_status(&node_statuses),
    })
}

#[api(
    input: {
        properties: {
            proposal: { type: AutoAssignProposal },
        },
    },
    returns: {
        type: Array,
        description: "Assignments that were actually persisted.",
        items: { type: ProposedAssignment },
    },
    access: {
        permission: &Permission::Privilege(&["system"], PRIV_SYS_MODIFY, false),
    },
)]
/// Apply a proposal previously returned by `auto_assign`.
///
/// Rejects with 409 if the pool config digest has moved or the live node-status hash differs
/// from what the proposal was computed against; the caller is expected to refresh the proposal
/// and retry. Per-remote `PRIV_RESOURCE_MODIFY` is checked inside the handler so an audit-only
/// caller's previously-rendered preview cannot be applied on their behalf.
///
/// The request body is a nested `AutoAssignProposal`; callers must submit it as
/// `application/json`, the form-urlencoded path cannot encode the nested structure.
async fn bulk_assign(
    proposal: AutoAssignProposal,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Vec<ProposedAssignment>, Error> {
    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;

    let node_statuses = collect_node_status(&app, FRESH_NODE_STATUS_MAX_AGE, rpcenv).await?;
    let live_digest = hash_node_status(&node_statuses);
    if live_digest != proposal.node_status_digest {
        http_bail!(
            CONFLICT,
            "node status changed since proposal; refresh and try again"
        );
    }

    // Lock + sync IO under spawn_blocking so the async runtime stays free during the file
    // operations. `user_info` and `auth_id` are reconstructed/cloned into the closure since the
    // priv lookups for every proposal entry happen under the lock.
    let (applied, new_digest_opt) = tokio::task::spawn_blocking(
        move || -> Result<(Vec<ProposedAssignment>, Option<ConfigDigest>), Error> {
            let user_info = CachedUserInfo::new()?;
            let _lock = app.subscription_key_config().lock()?;
            let (mut config, config_digest) = app.subscription_key_config().read()?;
            config_digest.detect_modification(Some(&proposal.keys_digest))?;
            let (remotes_config, _) = app.remote_config().read()?;

            let mut applied = Vec::with_capacity(proposal.assignments.len());
            for p in &proposal.assignments {
                // Audit-only callers may see a remote in the preview but must not be able to
                // stage a write for it that another admin would later push on their behalf.
                if user_info.lookup_privs(&auth_id, &["resource", &p.remote]) & PRIV_RESOURCE_MODIFY
                    == 0
                {
                    continue;
                }
                // The proposal is client-controlled (a malicious client could submit a
                // fabricated `p.node`) and was originally sourced from each remote's
                // node-status reply (a compromised or buggy remote could inject a
                // path-traversal token). Re-validate against NODE_SCHEMA before persisting; the
                // node string later interpolates into the remote URL in `push_key_to_remote`,
                // so this is the only line of defence at that boundary.
                if NODE_SCHEMA.parse_simple_value(&p.node).is_err() {
                    warn!(
                        "skipping bulk-assign entry with invalid node name from proposal: \
                         remote={} (raw node rejected)",
                        p.remote,
                    );
                    continue;
                }
                // Mirror set_assignment's invariants: a client-fabricated proposal must not be
                // able to bind a PVE key to a PBS remote (apply-pending would fail leaving the
                // pool inconsistent), nor double-bind a single (remote, node) target.
                let Some(remote_entry) = remotes_config.get(&p.remote) else {
                    continue;
                };
                let Some(pool_entry) = config.get(&p.key) else {
                    continue;
                };
                if !pool_entry.product_type.matches_remote_type(remote_entry.ty) {
                    continue;
                }
                if config.iter().any(|(_, e)| {
                    e.key != p.key
                        && e.remote.as_deref() == Some(p.remote.as_str())
                        && e.node.as_deref() == Some(p.node.as_str())
                }) {
                    continue;
                }
                if let Some(entry) = config.get_mut(&p.key) {
                    // Defensive: with the digest check above the entry should still be unbound,
                    // but a bug in the proposal computation could otherwise overwrite a foreign
                    // binding.
                    if entry.remote.is_none() {
                        entry.remote = Some(p.remote.clone());
                        entry.node = Some(p.node.clone());
                        // Mirror set_assignment: stale flags from a prior binding cycle must
                        // not silently fire against the new target at the next Apply Pending.
                        entry.pending_clear = false;
                        applied.push(p.clone());
                    }
                }
            }

            let new_digest = if applied.is_empty() {
                None
            } else {
                Some(app.subscription_key_config().write(&config)?)
            };
            Ok((applied, new_digest))
        },
    )
    .await??;

    if let Some(new_digest) = new_digest_opt {
        rpcenv["digest"] = new_digest.to_hex().into();
    }

    Ok(applied)
}

/// Stable hash of the slice of node-status fields consulted by `compute_proposals`. Changing
/// what `compute_proposals` reads requires updating this digest to match, otherwise the
/// preview/commit guarantee breaks silently.
fn hash_node_status(statuses: &[RemoteNodeStatus]) -> String {
    let mut keyed: Vec<(
        &str,
        &str,
        proxmox_subscription::SubscriptionStatus,
        Option<i64>,
        bool,
    )> = statuses
        .iter()
        .map(|n| {
            (
                n.remote.as_str(),
                n.node.as_str(),
                n.status,
                n.sockets,
                n.assigned_key.is_some(),
            )
        })
        .collect();
    keyed.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
    let raw = serde_json::to_vec(&keyed).unwrap_or_default();
    hex::encode(openssl::sha::sha256(&raw))
}

fn compute_proposals(
    config: &SectionConfigData<SubscriptionKeyEntry>,
    node_statuses: &[RemoteNodeStatus],
) -> Vec<ProposedAssignment> {
    let mut target_nodes: Vec<&RemoteNodeStatus> = node_statuses
        .iter()
        .filter(|n| {
            n.assigned_key.is_none() && n.status != proxmox_subscription::SubscriptionStatus::Active
        })
        .collect();

    // Sort PVE nodes by socket count descending so large nodes get keys first.
    target_nodes.sort_by_key(|n| std::cmp::Reverse(n.sockets.unwrap_or(0)));

    let mut proposals: Vec<ProposedAssignment> = Vec::new();
    let mut taken: HashSet<String> = HashSet::new();

    for node in &target_nodes {
        let remote_type = node.ty;

        let candidates = config.iter().filter(|(id, entry)| {
            entry.remote.is_none()
                && !taken.contains(*id)
                && entry.product_type.matches_remote_type(remote_type)
        });

        let best_key = if remote_type == pdm_api_types::remotes::RemoteType::Pve {
            let node_sockets = node.sockets.unwrap_or(1) as u32;
            pick_best_pve_socket_key(
                node_sockets,
                candidates.map(|(id, entry)| (id.to_string(), entry.key.as_str())),
            )
        } else {
            candidates.map(|(id, _)| id.to_string()).next()
        };

        if let Some(key_id) = best_key {
            let ks = config
                .get(&key_id)
                .and_then(|e| socket_count_from_key(&e.key));
            taken.insert(key_id.clone());
            proposals.push(ProposedAssignment {
                key: key_id,
                remote: node.remote.clone(),
                node: node.node.clone(),
                key_sockets: ks,
                node_sockets: node.sockets,
            });
        }
    }

    proposals
}

#[api(
    input: {
        properties: {
            digest: {
                type: ConfigDigest,
                optional: true,
            },
        },
    },
    returns: {
        schema: pdm_api_types::UPID_SCHEMA,
        optional: true,
    },
    access: {
        permission: &Permission::Privilege(&["system"], PRIV_SYS_MODIFY, false),
    },
)]
/// Apply every pending pool change to its remote node.
///
/// Pending entries are pool keys whose live `current_key` on the bound node does not match the
/// assigned pool key (either a different live key, no key, or the remote did not respond / the
/// node is gone). Each step is logged from a worker task so the admin can follow progress.
///
/// Subscription health (Invalid, Expired, ...) is intentionally not considered pending: the
/// assigned key already reached the node, re-pushing it would not change the shop's verdict.
///
/// The worker attempts every pending entry rather than bailing on the first failure: a failed
/// push or clear is collected and its entry stays pending, the worker then exits with an error
/// summarising the failures, and a later apply retries only those.
///
/// Returns `None` when nothing is pending so the caller can show a short info message instead of
/// opening a task progress dialog for a no-op worker.
///
/// The optional `digest` rejects the call at the API boundary if the pool changed since the
/// caller last loaded it, so a stale browser tab cannot start a worker on a plan the operator
/// no longer sees. The worker itself deliberately re-reads the pool when it fires (a worker can
/// be scheduled with delay), so a parallel admin edit between API return and worker firing is
/// still honoured - the digest only pins the at-API-call-time plan, not the executed plan.
pub async fn apply_pending(
    digest: Option<ConfigDigest>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Option<String>, Error> {
    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let user_info = CachedUserInfo::new()?;

    let (_, config_digest) = app.subscription_key_config().read()?;
    config_digest.detect_modification(digest.as_ref())?;

    let node_statuses = collect_node_status(&app, FRESH_NODE_STATUS_MAX_AGE, rpcenv).await?;
    let (remotes_config, _) = app.remote_config().read()?;
    let pending = compute_pending(&app, &user_info, &auth_id, &node_statuses, &remotes_config)?;

    if pending.is_empty() {
        return Ok(None);
    }

    let worker_auth = auth_id.clone();
    let upid = proxmox_rest_server::WorkerTask::spawn(
        "subscription-apply-pending",
        None,
        auth_id.to_string(),
        true,
        move |_worker| async move { run_apply_pending(&app, worker_auth).await },
    )?;

    Ok(Some(upid))
}

/// Re-validate and run the apply-pending plan from inside a worker.
///
/// The worker re-reads remotes and the pool config so a reassign or removal between the API call
/// returning a UPID and the worker firing is honoured (pushing the old key to a node after the
/// operator retracted the assignment was a real footgun).
async fn run_apply_pending(app: &PdmApplication, auth_id: Authid) -> Result<(), Error> {
    let user_info = CachedUserInfo::new()?;
    let (remotes_config, _) = app.remote_config().read()?;

    let node_statuses = collect_status_uncached(app, &remotes_config).await;
    let pending = compute_pending(app, &user_info, &auth_id, &node_statuses, &remotes_config)?;

    if pending.is_empty() {
        info!("apply-pending: nothing to do (state changed since the API call)");
        return Ok(());
    }

    let total = pending.len();
    let mut ok = 0usize;
    // Keep going on per-entry errors instead of aborting, so one unreachable node does not strand
    // the rest; failed entries stay pending and are retried on the next Apply Pending.
    let mut failures: Vec<String> = Vec::new();

    for entry in pending {
        // Re-read the pool on every iteration: the previous iteration's `save_config` (Clear
        // branch) makes the at-start snapshot stale, and a parallel admin's Discard Pending
        // between worker start and this iteration must cancel a planned op rather than have us
        // execute it against a flag the operator just retracted.
        let (config, _) = app.subscription_key_config().read()?;
        if !pool_assignment_still_valid(&config, &entry) {
            info!(
                "skipping {}/{}: pool entry changed before worker ran",
                entry.remote, entry.node
            );
            continue;
        }
        // For each branch, the entry's current `pending_clear` state must still match the planned
        // op or the operator's intent has changed under us (a Discard Pending fired for Clear, or
        // a parallel queue_clear fired for Push).
        let current_pending_clear = config
            .get(&entry.key)
            .map(|e| e.pending_clear)
            .unwrap_or(false);
        let op_consistent = match entry.op {
            PendingOp::Push => !current_pending_clear,
            PendingOp::Clear => current_pending_clear,
        };
        if !op_consistent {
            info!(
                "skipping {}/{}: pending state changed before this step ran",
                entry.remote, entry.node
            );
            continue;
        }

        let redacted = redact_key(&entry.key);
        let remote = remotes_config.get(&entry.remote);
        match entry.op {
            PendingOp::Push => {
                let Some(remote) = remote else {
                    warn!(
                        "skipping push of {redacted} to {}/{}: remote vanished",
                        entry.remote, entry.node
                    );
                    failures.push(format!("{}/{}: remote vanished", entry.remote, entry.node));
                    continue;
                };
                info!("pushing {redacted} to {}/{}...", entry.remote, entry.node);
                if let Err(err) = push_key_to_remote(app, remote, &entry.key, &entry.node).await {
                    let err = crate::remote_error::describe_error(&err);
                    warn!(
                        "push of {redacted} to {}/{} failed: {err}",
                        entry.remote, entry.node
                    );
                    failures.push(format!("push to {}/{}: {err}", entry.remote, entry.node));
                    continue;
                }
            }
            PendingOp::Clear => {
                let product_type = match ProductType::from_key(&entry.key) {
                    Some(ty) => ty,
                    None => {
                        warn!("skipping clear of {redacted}: unrecognised key format");
                        failures.push(format!(
                            "clear on {}/{}: unrecognised key format",
                            entry.remote, entry.node
                        ));
                        continue;
                    }
                };
                // Vanished remote: skip the (moot) delete but still drop the binding below, else
                // the entry resurfaces on every Apply Pending.
                if let Some(remote) = remote {
                    info!(
                        "clearing {redacted} from {}/{}...",
                        entry.remote, entry.node
                    );
                    if let Err(err) =
                        delete_subscription_on_remote(app, remote, product_type, &entry.node).await
                    {
                        let err = crate::remote_error::describe_error(&err);
                        warn!(
                            "clear of {redacted} on {}/{} failed: {err}",
                            entry.remote, entry.node
                        );
                        failures.push(format!("clear on {}/{}: {err}", entry.remote, entry.node));
                        continue;
                    }
                } else {
                    info!(
                        "remote '{}' vanished; dropping stale pool binding for {redacted} \
                         without contacting it",
                        entry.remote
                    );
                }
                // Clear the binding under the config lock. A subsequent compute_pending call must
                // not propose another push or clear for the same entry. The lock + sync IO run
                // on a blocking thread so the worker does not park one of the async runtime's
                // worker threads on file IO.
                let entry_key = entry.key.clone();
                let entry_remote = entry.remote.clone();
                let entry_node = entry.node.clone();
                let app = app.clone();
                let pool_update = tokio::task::spawn_blocking(move || -> Result<(), Error> {
                    let _lock = app.subscription_key_config().lock()?;
                    let (mut updated, _) = app.subscription_key_config().read()?;
                    if let Some(stored) = updated.get_mut(&entry_key) {
                        if stored.remote.as_deref() == Some(entry_remote.as_str())
                            && stored.node.as_deref() == Some(entry_node.as_str())
                        {
                            stored.remote = None;
                            stored.node = None;
                            stored.pending_clear = false;
                        }
                    }
                    // Worker context: no `rpcenv` to set, post-save digest is unused here.
                    let _ = app.subscription_key_config().write(&updated)?;
                    Ok(())
                })
                .await
                .map_err(Error::from)
                .and_then(|res| res);
                if let Err(err) = pool_update {
                    warn!(
                        "clear of {redacted} on {}/{}: dropping pool binding failed: {err}",
                        entry.remote, entry.node
                    );
                    failures.push(format!(
                        "clear on {}/{}: pool update failed: {err}",
                        entry.remote, entry.node
                    ));
                    continue;
                }
            }
        }
        info!("  success");
        invalidate_subscription_info_for_remote(app.api_cache(), &entry.remote).await;
        ok += 1;
    }

    if !failures.is_empty() {
        let shown = failures
            .iter()
            .take(5)
            .cloned()
            .collect::<Vec<_>>()
            .join("; ");
        let more = failures.len().saturating_sub(5);
        let suffix = if more > 0 {
            format!(" (and {more} more)")
        } else {
            String::new()
        };
        bail!(
            "apply-pending: {ok}/{total} succeeded, {} failed: {shown}{suffix}",
            failures.len(),
        );
    }

    info!("finished: {ok}/{total} operations succeeded");
    Ok(())
}

#[api(
    input: {
        properties: {
            digest: {
                type: ConfigDigest,
                optional: true,
            },
        },
    },
    returns: { type: ClearPendingResult },
    access: {
        permission: &Permission::Privilege(&["system"], PRIV_SYS_MODIFY, false),
    },
)]
/// Drop every queued change in one bulk transaction.
///
/// Two shapes of pending change are discarded:
///   * pool key bound to a remote node whose live `current_key` does not match the assigned
///     pool key (a different live key, no key, or no row returned at all because the remote is
///     unreachable / the node is gone): the binding is dropped, the key returns to the free
///     pool, and the remote is not touched.
///   * queued Clear Keys (`pending_clear = true`): the flag is cleared; the binding and the
///     live key on the remote stay intact.
///
/// Only entries the caller has `PRIV_RESOURCE_MODIFY` on are touched; remotes the caller may
/// only audit are skipped. Mirrors `apply-pending` but drops the queue instead of pushing it,
/// so an operator can disown stuck changes without first having to bring the target back online.
///
/// The optional `digest` is checked twice: once before the live-state fetch so a stale browser
/// tab is rejected up-front, and again under the config lock so a parallel admin edit between
/// fetch and write does not get silently overwritten.
async fn clear_pending(
    digest: Option<ConfigDigest>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<ClearPendingResult, Error> {
    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let user_info = CachedUserInfo::new()?;

    let (_, pre_digest) = app.subscription_key_config().read()?;
    pre_digest.detect_modification(digest.as_ref())?;

    let node_statuses = collect_node_status(&app, FRESH_NODE_STATUS_MAX_AGE, rpcenv).await?;
    let (remotes_config, _) = app.remote_config().read()?;
    let pending = compute_pending(&app, &user_info, &auth_id, &node_statuses, &remotes_config)?;

    if pending.is_empty() {
        return Ok(ClearPendingResult { cleared: 0 });
    }

    // Lock + sync IO under spawn_blocking so the async runtime stays free during the file
    // operations.
    let (cleared, new_digest_opt) =
        tokio::task::spawn_blocking(move || -> Result<(u32, Option<ConfigDigest>), Error> {
            let _lock = app.subscription_key_config().lock()?;
            let (mut config, locked_digest) = app.subscription_key_config().read()?;
            locked_digest.detect_modification(digest.as_ref())?;

            let mut cleared: u32 = 0;
            for entry in &pending {
                // Re-check inside the lock so a concurrent reassign is not silently
                // overwritten.
                if let Some(stored) = config.get_mut(&entry.key) {
                    if stored.remote.as_deref() == Some(entry.remote.as_str())
                        && stored.node.as_deref() == Some(entry.node.as_str())
                    {
                        match entry.op {
                            PendingOp::Clear => {
                                // Only reset the flag - leave the binding so the operator can
                                // retry the clear without having to re-import a foreign key
                                // from scratch.
                                stored.pending_clear = false;
                            }
                            PendingOp::Push => {
                                stored.remote = None;
                                stored.node = None;
                                // Defensive: an entry that flipped to pending_clear between
                                // the pre-lock snapshot and now would otherwise leave a
                                // meaningless flag on a now-unbound entry. Reset alongside the
                                // binding clear.
                                stored.pending_clear = false;
                            }
                        }
                        cleared += 1;
                    }
                }
            }

            let new_digest = if cleared > 0 {
                Some(app.subscription_key_config().write(&config)?)
            } else {
                None
            };
            Ok((cleared, new_digest))
        })
        .await??;

    if let Some(new_digest) = new_digest_opt {
        rpcenv["digest"] = new_digest.to_hex().into();
    }

    Ok(ClearPendingResult { cleared })
}

/// Plan entry for one pending push or clear.
#[derive(Clone, Debug)]
struct PendingEntry {
    key: String,
    remote: String,
    node: String,
    op: PendingOp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingOp {
    /// PUT the assigned key to the remote because the live state does not match.
    Push,
    /// DELETE the subscription on the remote and clear the binding on success.
    Clear,
}

fn compute_pending(
    app: &PdmApplication,
    user_info: &CachedUserInfo,
    auth_id: &Authid,
    node_statuses: &[RemoteNodeStatus],
    remotes_config: &SectionConfigData<Remote>,
) -> Result<Vec<PendingEntry>, Error> {
    let (config, _) = app.subscription_key_config().read()?;

    Ok(config
        .iter()
        .filter_map(|(_id, entry)| {
            let remote = entry.remote.as_deref()?;
            let node = entry.node.as_deref()?;

            if user_info.lookup_privs(auth_id, &["resource", remote]) & PRIV_RESOURCE_MODIFY == 0 {
                return None;
            }

            if remotes_config
                .get(remote)
                .is_some_and(|remote| remote.is_disabled())
            {
                return None;
            }

            if entry.pending_clear {
                return Some(PendingEntry {
                    key: entry.key.clone(),
                    remote: remote.to_string(),
                    node: node.to_string(),
                    op: PendingOp::Clear,
                });
            }

            // Pending push = the live current key on the node does not match the assigned pool
            // key. Subscription health (Invalid, Expired, ...) is a separate axis surfaced via
            // the Status column; re-pushing the same key would not change the shop's verdict.
            // Unreachable remotes count as pending so a stuck assignment can still be cleared
            // without first having to bring the target back online.
            let is_pending = match node_statuses
                .iter()
                .find(|n| n.remote == remote && n.node == node)
            {
                Some(n) => n.current_key.as_deref() != Some(entry.key.as_str()),
                None => true,
            };

            is_pending.then(|| PendingEntry {
                key: entry.key.clone(),
                remote: remote.to_string(),
                node: node.to_string(),
                op: PendingOp::Push,
            })
        })
        .collect())
}

fn pool_assignment_still_valid(
    config: &SectionConfigData<SubscriptionKeyEntry>,
    entry: &PendingEntry,
) -> bool {
    let Some(stored) = config.get(&entry.key) else {
        return false;
    };
    stored.remote.as_deref() == Some(entry.remote.as_str())
        && stored.node.as_deref() == Some(entry.node.as_str())
}

/// Like [`collect_node_status`] but bypasses the auth filter, for the apply-pending worker
/// which gates each entry through its own per-remote priv check based on the persisted pool plan.
async fn collect_status_uncached(
    app: &PdmApplication,
    remotes_config: &SectionConfigData<Remote>,
) -> Vec<RemoteNodeStatus> {
    let fetch = remotes_config
        .iter()
        .filter(|(_, remote)| !remote.is_disabled())
        .map(|(name, remote)| async move {
            let res =
                get_subscription_info_for_remote(app, remote, FRESH_NODE_STATUS_MAX_AGE).await;
            (name.to_string(), remote.ty, res)
        });
    let results = join_all(fetch).await;

    let mut out = Vec::new();
    for (remote_name, remote_ty, result) in results {
        let Ok(node_infos) = result else { continue };
        for (node_name, node_info) in &node_infos {
            let (status, level, sockets, current_key, check_time, next_due_date) = match node_info {
                Some(info) => (
                    info.status,
                    info.level,
                    info.sockets,
                    info.key.clone(),
                    info.check_time,
                    info.next_due_date.clone(),
                ),
                None => (
                    proxmox_subscription::SubscriptionStatus::NotFound,
                    SubscriptionLevel::None,
                    None,
                    None,
                    None,
                    None,
                ),
            };
            out.push(RemoteNodeStatus {
                remote: remote_name.clone(),
                ty: remote_ty,
                node: node_name.to_string(),
                sockets,
                status,
                level,
                assigned_key: None,
                current_key,
                pending_clear: false,
                check_time,
                next_due_date,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdm_api_types::remotes::RemoteType;
    use pdm_api_types::subscription::SubscriptionKeyEntry;
    use proxmox_subscription::SubscriptionStatus;

    use std::collections::VecDeque;
    use std::sync::Mutex;

    use proxmox_client::{HttpApiResponse, HttpApiResponseStream};

    /// Answers requests with scripted ExtJS response bodies and records the methods asked for.
    struct ScriptedClient {
        methods: Mutex<Vec<http::Method>>,
        responses: Mutex<VecDeque<&'static str>>,
    }

    impl ScriptedClient {
        fn new(responses: &[&'static str]) -> PbsClient<Self> {
            PbsClient(Self {
                methods: Mutex::new(Vec::new()),
                responses: Mutex::new(responses.iter().copied().collect()),
            })
        }
    }

    impl HttpApiClient for ScriptedClient {
        type ResponseFuture<'a> =
            std::future::Ready<Result<HttpApiResponse, proxmox_client::Error>>;
        type Body = proxmox_http::Body;
        type ResponseStreamFuture<'a> =
            std::future::Pending<Result<HttpApiResponseStream<Self::Body>, proxmox_client::Error>>;

        fn request<'a, T>(
            &'a self,
            method: http::Method,
            _path_and_query: &'a str,
            _params: Option<T>,
        ) -> Self::ResponseFuture<'a>
        where
            T: serde::Serialize + 'a,
        {
            self.methods.lock().unwrap().push(method);
            let body = self.responses.lock().unwrap().pop_front().unwrap();
            std::future::ready(Ok(HttpApiResponse {
                status: 200,
                content_type: Some("application/json".to_string()),
                body: body.as_bytes().to_vec(),
            }))
        }

        fn streaming_request<'a, T>(
            &'a self,
            _method: http::Method,
            _path_and_query: &'a str,
            _params: Option<T>,
        ) -> Self::ResponseStreamFuture<'a>
        where
            T: serde::Serialize + 'a,
        {
            std::future::pending()
        }
    }

    const DELETED: &str = r#"{"data":null,"success":true}"#;

    #[tokio::test]
    async fn pbs_subscription_is_deleted_unless_reported_absent() {
        use http::Method;

        // Without Sys.Audit on '/', PBS reports an existing subscription without its key.
        let client =
            ScriptedClient::new(&[r#"{"data":{"status":"active"},"success":true}"#, DELETED]);
        assert!(delete_pbs_subscription(&client).await.unwrap());
        assert_eq!(
            *client.0.methods.lock().unwrap(),
            [Method::GET, Method::DELETE]
        );

        let client = ScriptedClient::new(&[
            r#"{"data":{"status":"notfound","message":"There is no subscription key"},"success":true}"#,
        ]);
        assert!(!delete_pbs_subscription(&client).await.unwrap());
        assert_eq!(*client.0.methods.lock().unwrap(), [Method::GET]);

        let client = ScriptedClient::new(&[
            r#"{"data":null,"success":false,"status":403,"message":"permission check failed"}"#,
        ]);
        delete_pbs_subscription(&client)
            .await
            .expect_err("a failed query was taken as no subscription");
        assert_eq!(*client.0.methods.lock().unwrap(), [Method::GET]);

        let client = ScriptedClient::new(&[
            r#"{"data":{"status":"active","key":"pbsc-0123456789"},"success":true}"#,
            r#"{"data":null,"success":false,"status":403,"message":"permission check failed"}"#,
        ]);
        delete_pbs_subscription(&client)
            .await
            .expect_err("a failed removal was reported as success");
        assert_eq!(
            *client.0.methods.lock().unwrap(),
            [Method::GET, Method::DELETE]
        );
    }

    #[test]
    fn redact_key_handles_standard_pve_key() {
        assert_eq!(redact_key("pve4b-1234567890"), "pve4b-1...0");
    }

    #[test]
    fn redact_key_handles_standard_pbs_key() {
        assert_eq!(redact_key("pbsc-abcdef0123"), "pbsc-a...3");
    }

    #[test]
    fn redact_key_safe_on_non_ascii_secret() {
        // Slicing by byte index on a UTF-8 boundary would panic; chars()-based redaction must
        // tolerate hostile / buggy remote inputs in the foreign-key adoption path.
        let key = "pve4b-1\u{1F600}";
        let redacted = redact_key(key);
        assert!(redacted.starts_with("pve4b-1..."));
    }

    #[test]
    fn redact_key_safe_on_single_char_secret() {
        assert_eq!(redact_key("pve4b-x"), "pve4b-x...");
    }

    #[test]
    fn redact_key_safe_on_empty_secret() {
        assert_eq!(redact_key("pve4b-"), "pve4b-...");
    }

    #[test]
    fn redact_key_malformed_no_dash() {
        assert_eq!(redact_key("nodash"), "<malformed-key>");
    }

    fn pool_entry(key: &str, remote: Option<&str>, node: Option<&str>) -> SubscriptionKeyEntry {
        SubscriptionKeyEntry {
            key: key.to_string(),
            product_type: ProductType::from_key(key).unwrap_or_default(),
            level: SubscriptionLevel::from_key(Some(key)),
            source: SubscriptionKeySource::Manual,
            remote: remote.map(str::to_string),
            node: node.map(str::to_string),
            ..Default::default()
        }
    }

    fn pool_config(entries: Vec<SubscriptionKeyEntry>) -> SectionConfigData<SubscriptionKeyEntry> {
        let mut data = SectionConfigData::default();
        for e in entries {
            data.insert(e.key.clone(), e);
        }
        data
    }

    fn node_status(
        remote: &str,
        node: &str,
        ty: RemoteType,
        sockets: Option<i64>,
    ) -> RemoteNodeStatus {
        RemoteNodeStatus {
            remote: remote.to_string(),
            ty,
            node: node.to_string(),
            sockets,
            status: SubscriptionStatus::NotFound,
            level: SubscriptionLevel::None,
            assigned_key: None,
            current_key: None,
            pending_clear: false,
            check_time: None,
            next_due_date: None,
        }
    }

    #[test]
    fn compute_proposals_picks_smallest_covering_pve_key() {
        // Pool has a 1-socket, 2-socket, and 4-socket PVE key; the 2-socket target node should
        // take the 2-socket key (smallest covering), not the 4-socket one.
        let config = pool_config(vec![
            pool_entry("pve1b-1111111111", None, None),
            pool_entry("pve2b-2222222222", None, None),
            pool_entry("pve4b-4444444444", None, None),
        ]);
        let statuses = vec![node_status("remote1", "node1", RemoteType::Pve, Some(2))];
        let proposals = compute_proposals(&config, &statuses);
        assert_eq!(proposals.len(), 1);
        assert_eq!(proposals[0].key, "pve2b-2222222222");
        assert_eq!(proposals[0].remote, "remote1");
        assert_eq!(proposals[0].node, "node1");
    }

    #[test]
    fn compute_proposals_skips_active_nodes() {
        let config = pool_config(vec![pool_entry("pve2b-2222222222", None, None)]);
        let mut active = node_status("remote1", "node1", RemoteType::Pve, Some(2));
        active.status = SubscriptionStatus::Active;
        let proposals = compute_proposals(&config, &[active]);
        assert!(proposals.is_empty());
    }

    #[test]
    fn compute_proposals_no_double_assignment() {
        // Two nodes compete for one pool key; only one should be assigned.
        let config = pool_config(vec![pool_entry("pve2b-2222222222", None, None)]);
        let statuses = vec![
            node_status("remote1", "node1", RemoteType::Pve, Some(2)),
            node_status("remote1", "node2", RemoteType::Pve, Some(2)),
        ];
        let proposals = compute_proposals(&config, &statuses);
        assert_eq!(proposals.len(), 1);
    }

    #[test]
    fn compute_proposals_pbs_picks_first_candidate() {
        // PBS keys have no socket count; the first matching candidate wins.
        let config = pool_config(vec![pool_entry("pbsc-1111111111", None, None)]);
        let statuses = vec![node_status("remote1", "node1", RemoteType::Pbs, None)];
        let proposals = compute_proposals(&config, &statuses);
        assert_eq!(proposals.len(), 1);
        assert_eq!(proposals[0].key, "pbsc-1111111111");
    }

    #[test]
    fn hash_node_status_stable_across_input_order() {
        let a = node_status("r1", "n1", RemoteType::Pve, Some(2));
        let b = node_status("r2", "n2", RemoteType::Pve, Some(4));
        let h1 = hash_node_status(&[a.clone(), b.clone()]);
        let h2 = hash_node_status(&[b, a]);
        assert_eq!(h1, h2, "hash must be order-independent");
    }

    #[test]
    fn hash_node_status_changes_with_status() {
        let mut a = node_status("r1", "n1", RemoteType::Pve, Some(2));
        let before = hash_node_status(&[a.clone()]);
        a.status = SubscriptionStatus::Active;
        let after = hash_node_status(&[a]);
        assert_ne!(before, after, "hash must reflect status changes");
    }

    #[test]
    fn hash_node_status_changes_with_assigned_key_presence() {
        let mut a = node_status("r1", "n1", RemoteType::Pve, Some(2));
        let before = hash_node_status(&[a.clone()]);
        a.assigned_key = Some("pve2b-1234567890".to_string());
        let after = hash_node_status(&[a]);
        assert_ne!(
            before, after,
            "hash must reflect assigned_key presence (gates the auto-assign apply window)"
        );
    }
}
