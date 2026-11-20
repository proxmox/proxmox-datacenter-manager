use std::collections::HashSet;

use anyhow::{Context, Error};

use pbs_api_types::REMOTE_ID_SCHEMA;
use pdm_api_types::{
    Authid, PRIV_RESOURCE_AUDIT,
    remotes::RemoteType,
    sdn::{CreateZoneRemote, ListZone, SDN_ID_SCHEMA, VXLAN_ID_SCHEMA},
};
use proxmox_access_control::CachedUserInfo;
use proxmox_rest_server::WorkerTask;
use proxmox_router::{Permission, Router, RpcEnvironment, http_bail};
use proxmox_schema::api;
use pve_api_types::{CreateZone, ListZonesType};

use crate::{api::remotes::RemoteIterator, context::PdmApplication};
use crate::{parallel_fetcher::ParallelFetcher, sdn_client::LockedSdnClients};

pub const ROUTER: Router = Router::new()
    .get(&API_METHOD_LIST_ZONES)
    .post(&API_METHOD_CREATE_ZONE);

#[api(
    input: {
        properties: {
            pending: {
                type: Boolean,
                optional: true,
                description: "Include a list of attributes whose changes are currently pending.",
            },
            running: {
                type: Boolean,
                optional: true,
                description: "If true shows the running configuration, otherwise the pending configuration.",
            },
            ty: {
                type: ListZonesType,
                optional: true,
            },
            remotes: {
                type: Array,
                optional: true,
                description: "Only return controllers from the specified remotes.",
                items: {
                    schema: REMOTE_ID_SCHEMA,
                }
            },
        }
    },
    returns: {
        type: Array,
        description: "Get a list of zones fitting the filtering criteria.",
        items: {
            type: ListZone,
        },
    },
    access: {
        permission: &Permission::Anybody,
        description: "The user needs to have at least the `Resource.Audit` privilege under `/resource`.
        Only zones from remotes for which the user has `Resource.Audit` on `/resource/{remote_name}`
        will be included in the returned list."
    }
)]
/// Query zones of remotes with optional filtering options
pub async fn list_zones(
    pending: Option<bool>,
    running: Option<bool>,
    ty: Option<ListZonesType>,
    remotes: Option<HashSet<String>>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Vec<ListZone>, Error> {
    let user_info = CachedUserInfo::new()?;

    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;

    if !user_info.any_privs_below(&auth_id, &["resource"], PRIV_RESOURCE_AUDIT)? {
        http_bail!(FORBIDDEN, "user has no access to resources");
    }

    let mut iter = RemoteIterator::new(app.remote_config())?
        .remote_type(RemoteType::Pve)
        .any_privs(&user_info, &auth_id, PRIV_RESOURCE_AUDIT);
    if let Some(ref filter) = remotes {
        iter = iter.name_filter(filter);
    }

    let mut vnets = Vec::new();
    let fetcher = ParallelFetcher::new(app, (pending, running, ty));

    let results = fetcher
        .do_for_all_remotes(iter.into_remotes(), async |args| {
            Ok(args
                .pdm_application()
                .client_factory()
                .make_pve_client(args.remote())?
                .list_zones(args.context().0, args.context().1, args.context().2)
                .await?)
        })
        .await;

    for remote_response in results {
        let remote = remote_response.remote().to_string();

        match remote_response.into_data() {
            Ok(zones) => vnets.extend(zones.into_iter().map(|zone| ListZone {
                remote: remote.clone(),
                zone,
            })),
            Err(error) => {
                log::error!(
                    "could not fetch zones from remote {remote}: {}",
                    crate::remote_error::describe_error(&error)
                )
            }
        }
    }

    Ok(vnets)
}

#[api(
    input: {
        properties: {
            zone: { schema: SDN_ID_SCHEMA },
            "vrf-vxlan": {
                schema: VXLAN_ID_SCHEMA,
                optional: true,
            },
            remotes: {
                type: Array,
                min_length: 1,
                description: "List of remotes with their controller where zone should get created.",
                items: {
                    type: CreateZoneRemote
                }
            },
        },
    },
    returns: { schema: pdm_api_types::UPID_SCHEMA },
    access: {
        permission: &Permission::Anybody,
        description: "The user needs `Resource.Modify` on `/resource/{remote}` for every remote in `remotes`.",
    },
)]
/// Create a zone across multiple remotes
async fn create_zone(
    zone: String,
    vrf_vxlan: Option<u32>,
    remotes: Vec<CreateZoneRemote>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<String, Error> {
    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;

    super::check_remotes_modify(
        &auth_id,
        remotes.iter().map(|remote| remote.remote.as_str()),
    )?;

    let upid = WorkerTask::spawn(
        "create_zone",
        None,
        auth_id.to_string(),
        false,
        move |_worker| async move {
            LockedSdnClients::from_remote_names(
                remotes
                    .into_iter()
                    .map(|remote| (remote.remote.clone(), remote)),
                false,
            )
            .await?
            .for_each(async move |client, ctx| {
                let params = CreateZone {
                    zone: zone.clone(),
                    vrf_vxlan,
                    controller: Some(ctx.data().controller.clone()),
                    secondary_controllers: None,
                    ty: ListZonesType::Evpn,
                    advertise_subnets: None,
                    bridge: None,
                    bridge_disable_mac_learning: None,
                    dhcp: None,
                    disable_arp_nd_suppression: None,
                    dns: None,
                    dnszone: None,
                    dp_id: None,
                    exitnodes: None,
                    exitnodes_local_routing: None,
                    exitnodes_primary: None,
                    ipam: None,
                    mac: None,
                    mtu: None,
                    nodes: None,
                    peers: None,
                    reversedns: None,
                    rt_import: None,
                    tag: None,
                    vlan_protocol: None,
                    vxlan_port: None,
                    lock_token: None,
                    fabric: None,
                };

                client.create_zone(params).await
            })
            .await?
            .apply_and_release()
            .await
        },
    )?;

    Ok(upid)
}
