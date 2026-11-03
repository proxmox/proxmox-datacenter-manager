//! The notes of guests and nodes, which Proxmox VE stores as the description in their
//! configuration.

use std::collections::HashMap;
use std::rc::Rc;

use serde_json::json;
use yew::virtual_dom::{VComp, VNode};

use pwt::prelude::*;

use proxmox_client::ApiResponseData;
use proxmox_yew_comp::{AclContext, ApiLoadCallback, NotesView, NotesWithDigest};

use pdm_api_types::{ConfigurationState, PRIV_RESOURCE_MODIFY};

use super::{GuestInfo, blocked_reason, config_change_blocked};

/// The notes of a guest, editable with Resource.Modify on the guest while it is not locked.
#[derive(Clone, PartialEq, Properties)]
pub struct GuestNotes {
    remote: AttrValue,
    guest: GuestInfo,
    /// The config lock of the guest, which blocks changes.
    #[prop_or_default]
    lock: Option<AttrValue>,
}

impl GuestNotes {
    pub fn new(remote: impl Into<AttrValue>, guest: GuestInfo, lock: Option<String>) -> Self {
        yew::props!(Self {
            remote: remote.into(),
            guest,
            lock: lock.map(AttrValue::from),
        })
    }
}

impl From<GuestNotes> for VNode {
    fn from(val: GuestNotes) -> Self {
        VComp::new::<PdmGuestNotes>(Rc::new(val), None).into()
    }
}

/// The notes of a node, editable with Resource.Modify on the node.
#[derive(Clone, PartialEq, Properties)]
pub struct NodeNotes {
    remote: AttrValue,
    node: AttrValue,
}

impl NodeNotes {
    pub fn new(remote: impl Into<AttrValue>, node: impl Into<AttrValue>) -> Self {
        yew::props!(Self {
            remote: remote.into(),
            node: node.into(),
        })
    }
}

impl From<NodeNotes> for VNode {
    fn from(val: NodeNotes) -> Self {
        VComp::new::<PdmNodeNotes>(Rc::new(val), None).into()
    }
}

/// Notes with the digest of the configuration they come from, as the notes view expects them.
fn notes_response(notes: Option<String>, digest: Option<String>) -> ApiResponseData<String> {
    let attribs = digest
        .map(|digest| HashMap::from([("digest".to_string(), digest.into())]))
        .unwrap_or_default();
    ApiResponseData {
        data: notes.unwrap_or_default(),
        attribs,
    }
}

#[function_component(PdmGuestNotes)]
fn pdm_guest_notes(props: &GuestNotes) -> Html {
    let acl = use_context::<AclContext>();
    let remote = props.remote.to_string();
    let guest = props.guest;

    let loader = ApiLoadCallback::new({
        let remote = remote.clone();
        move || {
            let remote = remote.clone();
            async move {
                let config = guest
                    .config(&remote, ConfigurationState::Active)
                    .await
                    .map_err(crate::shown_error)?;
                let text = |key: &str| config[key].as_str().map(String::from);
                Ok(notes_response(text("description"), text("digest")))
            }
        }
    })
    .url(format!(
        "/pve/remotes/{remote}/{}/{}/config",
        guest.guest_type, guest.vmid
    ));

    let mut view = NotesView::new(loader);
    let blocked = config_change_blocked(acl.as_ref(), &remote, guest.vmid, props.lock.as_deref());
    if let Some(reason) = blocked {
        view.set_edit_disabled_reason(AttrValue::from(reason));
    } else {
        view.set_on_submit(move |NotesWithDigest { notes, digest }| {
            let remote = remote.clone();
            async move {
                // like Proxmox VE, drop the description instead of keeping an empty one
                let mut update = if notes.is_empty() {
                    json!({ "delete": ["description"] })
                } else {
                    json!({ "description": notes })
                };
                if let Some(digest) = digest {
                    update["digest"] = digest;
                }
                guest
                    .update_config(&remote, update)
                    .await
                    .map_err(crate::shown_error)?;
                Ok(())
            }
        });
    }
    view.into()
}

#[function_component(PdmNodeNotes)]
fn pdm_node_notes(props: &NodeNotes) -> Html {
    let acl = use_context::<AclContext>();
    let (remote, node) = (props.remote.to_string(), props.node.to_string());

    let loader = ApiLoadCallback::new({
        let (remote, node) = (remote.clone(), node.clone());
        move || {
            let (remote, node) = (remote.clone(), node.clone());
            async move {
                let config = crate::pdm_client()
                    .pve_node_config(&remote, &node)
                    .await
                    .map_err(crate::shown_error)?;
                Ok(notes_response(config.description, config.digest))
            }
        }
    })
    .url(format!("/pve/remotes/{remote}/nodes/{node}/config"));

    let mut view = NotesView::new(loader);
    let path = ["resource", remote.as_str(), "node", node.as_str()];
    let may_modify = acl.is_some_and(|acl| acl.check_privs(&path, PRIV_RESOURCE_MODIFY));
    let blocked = blocked_reason((!may_modify).then_some("Resource.Modify"), None);
    if let Some(reason) = blocked {
        view.set_edit_disabled_reason(AttrValue::from(reason));
    } else {
        view.set_on_submit(move |NotesWithDigest { notes, digest }| {
            let (remote, node) = (remote.clone(), node.clone());
            async move {
                let digest = digest.as_ref().and_then(|v| v.as_str());
                crate::pdm_client()
                    .pve_node_update_notes(&remote, &node, &notes, digest)
                    .await
                    .map_err(crate::shown_error)?;
                Ok(())
            }
        });
    }
    view.into()
}
