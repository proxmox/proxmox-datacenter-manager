use anyhow::{Context, Error, format_err};
use serde::{Deserialize, Serialize};

use crate::acl::PlacementPermissions;
use proxmox_config_digest::ConfigDigest;
use proxmox_router::{Permission, Router, RpcEnvironment, http_bail, http_err};
use proxmox_schema::{api, param_bail};

use pdm_api_types::{
    PRIV_RESOURCE_AUDIT, PRIV_RESOURCE_MODIFY, VIEW_ID_SCHEMA,
    views::{ViewConfig, ViewConfigEntry, ViewConfigUpdater, ViewTemplate},
};

use pdm_config::views;

use crate::context::PdmApplication;

const VIEW_ROUTER: Router = Router::new()
    .put(&API_METHOD_UPDATE_VIEW)
    .delete(&API_METHOD_REMOVE_VIEW)
    .get(&API_METHOD_READ_VIEW);

pub const ROUTER: Router = Router::new()
    .get(&API_METHOD_GET_VIEWS)
    .post(&API_METHOD_ADD_VIEW)
    .match_all("id", &VIEW_ROUTER);

#[api(
    access: {
        permission: &Permission::Anybody,
        description: "Returns the views the user has access to.",
    },
    returns: {
        description: "List of views.",
        type: Array,
        items: {
            type: ViewConfig,
        },
    },
)]
/// List views.
pub fn get_views(
    #[state] app: PdmApplication,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Vec<ViewConfig>, Error> {
    let (config, config_digest) = views::config(app.product_config())?;

    let user_info = PlacementPermissions::new(&app)?;
    let auth_id = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;

    let views: Vec<ViewConfig> = config
        .into_iter()
        .filter_map(|(view, value)| {
            if user_info
                .check_privs(&auth_id, &["view", &view], PRIV_RESOURCE_AUDIT, false)
                .is_err()
            {
                return None;
            };
            match value {
                ViewConfigEntry::View(conf) => Some(conf),
            }
        })
        .collect();

    rpcenv["digest"] = config_digest.to_hex().into();

    Ok(views)
}

#[api(
    input: {
        properties: {
            view: {
                flatten: true,
                type: ViewConfig,
            },
            digest: {
                type: ConfigDigest,
                optional: true,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["view"], PRIV_RESOURCE_MODIFY, false),
    },
)]
/// Add new view.
pub fn add_view(
    #[state] app: PdmApplication,
    mut view: ViewConfig,
    digest: Option<ConfigDigest>,
) -> Result<(), Error> {
    view.comment = view.comment.and_then(normalize_comment);

    let product = app.product_config();
    let _lock = views::lock_config(product)?;
    let (mut config, config_digest) = views::config(product)?;

    config_digest.detect_modification(digest.as_ref())?;

    let id = view.id.clone();

    if !view.layout.is_empty() {
        match serde_json::from_str::<ViewTemplate>(&view.layout) {
            Ok(ViewTemplate { layout, .. }) => {
                if layout.has_unknown_widgets() {
                    param_bail!("layout", format_err!("layout has unknown widgets"));
                }
            }
            Err(err) => param_bail!("layout", "layout is not valid: '{}'", err),
        }
    }

    if let Some(ViewConfigEntry::View(_)) = config.insert(id.clone(), ViewConfigEntry::View(view)) {
        param_bail!("id", "view '{}' already exists.", id)
    }

    views::save_config(product, &config)
}

/// Trim a comment, an empty one is no comment.
fn normalize_comment(comment: String) -> Option<String> {
    let comment = comment.trim();
    (!comment.is_empty()).then(|| comment.to_string())
}

#[api()]
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
/// Deletable property name
pub enum DeletableProperty {
    /// Delete the include filters.
    Include,
    /// Delete the exclude filters.
    Exclude,
    /// Delete the layout.
    Layout,
    /// Delete include-all flag
    IncludeAll,
    /// Delete the comment.
    Comment,
}

#[api(
    input: {
        properties: {
            id: {
                schema: VIEW_ID_SCHEMA,
            },
            view: {
                flatten: true,
                type: ViewConfigUpdater,
            },
            delete: {
                description: "List of properties to delete.",
                type: Array,
                optional: true,
                items: {
                    type: DeletableProperty,
                }
            },
            digest: {
                type: ConfigDigest,
                optional: true,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["view", "{id}"], PRIV_RESOURCE_MODIFY, false),
        description: "Changing the filters also requires Resource.Modify on '/view'.",
    },
)]
/// Update View.
pub fn update_view(
    #[state] app: PdmApplication,
    id: String,
    view: ViewConfigUpdater,
    delete: Option<Vec<DeletableProperty>>,
    digest: Option<ConfigDigest>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<(), Error> {
    // Destructure and match exhaustively, so that new fields have to be classified here.
    let ViewConfigUpdater {
        include_all,
        include,
        exclude,
        layout,
        comment,
    } = view;

    // The filters define which resources the view grants access to, so changing them needs the
    // same privilege as adding a view.
    let changes_filters = include_all.is_some()
        || include.is_some()
        || exclude.is_some()
        || delete.iter().flatten().any(|prop| match prop {
            DeletableProperty::Include
            | DeletableProperty::Exclude
            | DeletableProperty::IncludeAll => true,
            DeletableProperty::Layout | DeletableProperty::Comment => false,
        });
    if changes_filters {
        let auth_id = rpcenv
            .get_auth_id()
            .context("no authid available")?
            .parse()?;
        PlacementPermissions::new(&app)?.check_privs(
            &auth_id,
            &["view"],
            PRIV_RESOURCE_MODIFY,
            false,
        )?;
    }

    let product = app.product_config();
    let _lock = views::lock_config(product)?;
    let (mut config, config_digest) = views::config(product)?;

    config_digest.detect_modification(digest.as_ref())?;

    let entry = config
        .get_mut(&id)
        .ok_or_else(|| http_err!(NOT_FOUND, "no such view '{id}'"))?;

    let ViewConfigEntry::View(conf) = entry;

    if let Some(delete) = delete {
        for delete_prop in delete {
            match delete_prop {
                DeletableProperty::Include => conf.include = Vec::new(),
                DeletableProperty::Exclude => conf.exclude = Vec::new(),
                DeletableProperty::Layout => conf.layout = String::new(),
                DeletableProperty::IncludeAll => conf.include_all = None,
                DeletableProperty::Comment => conf.comment = None,
            }
        }
    }

    if let Some(include) = include {
        conf.include = include;
    }

    if let Some(exclude) = exclude {
        conf.exclude = exclude;
    }

    if include_all.is_some() {
        conf.include_all = include_all;
    }

    if let Some(comment) = comment {
        conf.comment = normalize_comment(comment);
    }

    if let Some(layout) = layout {
        if !layout.is_empty() {
            match serde_json::from_str::<ViewTemplate>(&layout) {
                Ok(ViewTemplate { layout, .. }) => {
                    if layout.has_unknown_widgets() {
                        param_bail!("layout", format_err!("layout has unknown widgets"));
                    }
                }
                Err(err) => param_bail!("layout", "layout is not valid: '{}'", err),
            }
        }
        conf.layout = layout;
    }

    views::save_config(product, &config)
}

#[api(
    protected: true,
    input: {
        properties: {
            id: {
                schema: VIEW_ID_SCHEMA,
            },
            digest: {
                type: ConfigDigest,
                optional: true,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["view"], PRIV_RESOURCE_MODIFY, false),
    },
)]
/// Delete the view with the given id.
pub fn remove_view(
    #[state] app: PdmApplication,
    id: String,
    digest: Option<ConfigDigest>,
) -> Result<(), Error> {
    let product = app.product_config();
    let _lock = views::lock_config(product)?;
    let (mut config, config_digest) = views::config(product)?;

    config_digest.detect_modification(digest.as_ref())?;

    match config.remove(&id) {
        Some(ViewConfigEntry::View(_)) => {}
        None => http_bail!(NOT_FOUND, "view '{id}' does not exist."),
    }

    // Remove the ACL entries first: if that fails, the view stays and the removal can be retried,
    // instead of releasing the ID while entries for it remain.
    crate::acl::remove_acl_subtree(&format!("/view/{id}"))?;

    views::save_config(product, &config)
}

#[api(
    input: {
        properties: {
            id: {
                schema: VIEW_ID_SCHEMA,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["view", "{id}"], PRIV_RESOURCE_AUDIT, false),
    },
    returns: { type: ViewConfig },
)]
/// Get the config of a single view.
pub fn read_view(
    #[state] app: PdmApplication,
    id: String,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<ViewConfig, Error> {
    let (config, config_digest) = views::config(app.product_config())?;

    let view = config
        .get(&id)
        .ok_or_else(|| http_err!(NOT_FOUND, "no such view '{id}'"))?;

    let view = match view {
        ViewConfigEntry::View(view) => view.clone(),
    };

    rpcenv["digest"] = config_digest.to_hex().into();

    Ok(view)
}
