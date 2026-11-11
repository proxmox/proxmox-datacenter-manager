use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Error;
use proxmox_router::{RpcEnvironment, http_bail, http_err};

use pdm_api_types::NativeUpid;
use pdm_api_types::resource::Resource;

use super::Access;
use crate::context::PdmApplication;
use crate::views::{self, View};

#[derive(Clone)]
enum Selection {
    Direct,
    Folder(Arc<HashSet<String>>),
    View(Arc<View>),
}

/// A folder narrows direct audit rights. A view is an independent inventory grant.
///
/// | Predicates | Decide |
/// |---|---|
/// | `includes_*` | whether an object contributes rows |
/// | `lists_*` | whether the remote, or data it reports per node, is shown as such |
/// | `shows_remote`, `keeps_failed_remote` | whether a list shows the rows' remote, or its error |
/// | `queries_*` | whether to query a remote for itself and its nodes, or for any row |
/// | `reads_task_logs`, `require_inventory` | what the scope grants as a whole |
#[derive(Clone)]
pub(crate) struct ReadScope {
    access: Access,
    selection: Selection,
}

impl ReadScope {
    pub fn resolve(
        rpcenv: &dyn RpcEnvironment,
        app: &PdmApplication,
        view: Option<&str>,
        folder: Option<&str>,
    ) -> Result<Self, Error> {
        let access = Access::new(rpcenv, app)?;
        let selection = match (view, folder) {
            (None, None) => Selection::Direct,
            (Some(_), Some(_)) => {
                http_bail!(BAD_REQUEST, "select either a view or a folder, not both")
            }
            (Some(id), None) => {
                access.check_audit(&["view", id])?;
                Selection::View(Arc::new(views::get_view(app, id, access.placement()?)?))
            }
            (None, Some(folder)) => {
                // Rows stay bounded by direct audit, so reading the folder is enough.
                access.require_folder(folder)?;
                Selection::Folder(
                    access
                        .placement()?
                        .members(folder)?
                        .ok_or_else(|| http_err!(NOT_FOUND, "no such folder '{folder}'"))?,
                )
            }
        };
        Ok(Self { access, selection })
    }

    /// A view for a caller without privileges of its own.
    #[cfg(test)]
    pub fn of_view(view: View) -> Self {
        Self {
            access: Access {
                permissions: super::PlacementPermissions::none(),
                auth_id: "nobody@pdm".parse().unwrap(),
            },
            selection: Selection::View(Arc::new(view)),
        }
    }

    /// The caller's own privileges, which a view does not extend.
    pub fn access(&self) -> &Access {
        &self.access
    }

    pub fn require_inventory(&self) -> Result<(), Error> {
        if matches!(self.selection, Selection::Direct)
            && !self.access.may_audit_below(&["resource"])?
        {
            http_bail!(FORBIDDEN, "user has no access to resources");
        }
        Ok(())
    }

    /// Whether a remote can contribute rows, not whether its configuration is readable.
    pub fn includes_remote(&self, remote: &str) -> bool {
        match &self.selection {
            Selection::Direct => true,
            Selection::Folder(members) => members.contains(remote),
            Selection::View(view) => !view.can_skip_remote(remote),
        }
    }

    /// Whether the remote itself is visible, with its status and errors, even without rows. A view
    /// grants the rows it selects, not their remotes.
    pub fn lists_remote(&self, remote: &str) -> bool {
        match &self.selection {
            Selection::View(_) => false,
            _ => self.includes_remote(remote) && self.access.may_audit(&["resource", remote]),
        }
    }

    /// Whether the error of a remote that could not be queried is shown.
    pub fn keeps_failed_remote(&self, remote: &str) -> bool {
        match &self.selection {
            // Other rules can only match the resources that the failed query did not return.
            Selection::View(view) => view.is_remote_explicitly_included(remote),
            _ => self.lists_remote(remote),
        }
    }

    /// Whether a list of the remote's rows shows the remote itself, given whether the scope
    /// includes any of its rows and whether its query failed. A view includes a remote through its
    /// rows.
    pub fn shows_remote(&self, remote: &str, has_rows: bool, failed: bool) -> bool {
        match &self.selection {
            Selection::View(_) => has_rows || failed && self.keeps_failed_remote(remote),
            _ => self.lists_remote(remote),
        }
    }

    /// Whether a query of the remote can show the remote itself or any of its nodes.
    pub fn queries_remote(&self, remote: &str) -> bool {
        match &self.selection {
            Selection::View(_) => self.includes_remote(remote),
            _ => self.lists_remote(remote),
        }
    }

    /// Whether a query of the remote can show the remote itself or any row below it.
    pub fn queries_rows(&self, remote: &str) -> Result<bool, Error> {
        Ok(match &self.selection {
            Selection::View(_) => self.includes_remote(remote),
            _ => {
                self.lists_remote(remote)
                    || self.includes_remote(remote)
                        && self.access.may_audit_below(&["resource", remote])?
            }
        })
    }

    pub fn includes_resource(&self, remote: &str, resource: &Resource) -> bool {
        match &self.selection {
            Selection::View(view) => view.resource_matches(remote, resource),
            _ => self.includes_remote(remote) && self.access.may_audit_resource(remote, resource),
        }
    }

    pub fn includes_node(&self, remote: &str, node: &str) -> bool {
        match &self.selection {
            Selection::View(view) => view.is_node_included(remote, node),
            _ => {
                self.includes_remote(remote)
                    && self.access.may_audit(&["resource", remote, "node", node])
            }
        }
    }

    /// Whether data that the remote reports per node is shown for `node`. Outside a view, this
    /// needs audit on the remote as a whole.
    pub fn lists_node(&self, remote: &str, node: &str) -> bool {
        match &self.selection {
            Selection::View(view) => view.is_node_included(remote, node),
            _ => self.lists_remote(remote),
        }
    }

    /// Whether a location on the remote, and on the node if known, is shown. A view shows only the
    /// nodes it includes.
    pub fn includes_location(&self, remote: &str, node: Option<&str>) -> bool {
        match &self.selection {
            Selection::View(view) => node.is_some_and(|node| view.is_node_included(remote, node)),
            _ => {
                self.lists_remote(remote)
                    && node.is_none_or(|node| self.includes_node(remote, node))
            }
        }
    }

    /// Whether a task is listed: in a view by the node it ran on, otherwise by the object that
    /// reading its log needs audit on.
    pub fn includes_task(&self, remote: &str, raw: &str, task: &NativeUpid) -> bool {
        match &self.selection {
            Selection::View(view) => view.is_node_included(remote, task.inventory_node()),
            _ => {
                self.includes_remote(remote)
                    && pdm_api_types::may_read_task(remote, raw, task, |path| {
                        self.access.may_audit(path)
                    })
            }
        }
    }

    /// Whether the caller may read the log of every listed task, which a view does not grant.
    pub fn reads_task_logs(&self) -> bool {
        !matches!(self.selection, Selection::View(_))
    }
}
