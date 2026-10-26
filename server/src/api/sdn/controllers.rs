use std::collections::HashSet;

use anyhow::Error;

use pdm_api_types::{remotes::REMOTE_ID_SCHEMA, sdn::ListController};
use proxmox_router::{Permission, Router, RpcEnvironment};
use proxmox_schema::api;
use pve_api_types::ListControllersType;

use crate::context::PdmApplication;
use crate::parallel_fetcher::ParallelFetcher;

pub const ROUTER: Router = Router::new().get(&API_METHOD_LIST_CONTROLLERS);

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
                type: ListControllersType,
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
        description: "Get a list of controllers fitting the filtering criteria.",
        items: {
            type: ListController,
        },
    },
    access: {
        permission: &Permission::Anybody,
        description: "The user needs to have at least the `Resource.Audit` privilege under `/resource`.
        Only controllers from remotes for which the user has `Resource.Audit` on `/resource/{remote_name}`
        will be included in the returned list."
    }
)]
/// Query controllers of remotes with optional filtering options
pub async fn list_controllers(
    pending: Option<bool>,
    running: Option<bool>,
    ty: Option<ListControllersType>,
    remotes: Option<HashSet<String>>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Vec<ListController>, Error> {
    let remotes = super::audited_pve_remotes(rpcenv, app.remote_config(), remotes.as_ref())?;

    let mut vnets = Vec::new();

    let fetcher = ParallelFetcher::new(app, (pending, running, ty));

    let results = fetcher
        .do_for_all_remotes(remotes, async |args| {
            Ok(args
                .pdm_application()
                .client_factory()
                .make_pve_client(args.remote())?
                .list_controllers(args.context().0, args.context().1, args.context().2)
                .await?)
        })
        .await;

    for remote_response in results {
        let remote = remote_response.remote().to_string();

        match remote_response.into_data() {
            Ok(sdn_controllers) => {
                vnets.extend(
                    sdn_controllers
                        .into_iter()
                        .map(|controller| ListController {
                            remote: remote.clone(),
                            controller,
                        }),
                )
            }
            Err(error) => {
                log::error!(
                    "could not fetch controllers from remote {remote}: {}",
                    crate::remote_error::describe_error(&error)
                )
            }
        }
    }

    Ok(vnets)
}
