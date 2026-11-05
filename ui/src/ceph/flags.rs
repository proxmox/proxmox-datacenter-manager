//! Ceph OSD flags tab: a table over `GET /ceph/clusters/{id}/flags`, with a dialog to set and clear
//! them like the "Manage Global Flags" dialog of Proxmox VE.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

use anyhow::Error;
use serde_json::Value;

use yew::virtual_dom::{Key, VComp, VNode};

use pwt::css::AlignItems;
use pwt::prelude::*;
use pwt::state::{Selection, Store};
use pwt::widget::data_table::{DataTable, DataTableColumn, DataTableHeader};
use pwt::widget::{Button, Column, Fa, Row, Toolbar, Tooltip, error_message};

use proxmox_client::ApiResponseData;
use proxmox_yew_comp::ceph::CephFlagsEditWindow;
use proxmox_yew_comp::{
    LoadableComponent, LoadableComponentContext, LoadableComponentMaster,
    LoadableComponentScopeExt, LoadableComponentState, Status,
};

use pdm_client::types::{CephFlagInfo, RemoteUpid, SetCephFlags};

use crate::pve::blocked_reason;

async fn load_flags(cluster: &str) -> Result<Vec<CephFlagInfo>, Error> {
    proxmox_yew_comp::http_get(format!("/ceph/clusters/{cluster}/flags"), None).await
}

#[derive(PartialEq, Properties)]
pub struct CephFlagsPanel {
    cluster: AttrValue,
    /// The name of the cluster shown to the user.
    display_name: AttrValue,
    /// Whether the user may change the flags.
    #[prop_or_default]
    may_modify: bool,
}

impl CephFlagsPanel {
    pub fn new(
        cluster: impl Into<AttrValue>,
        display_name: impl Into<AttrValue>,
        may_modify: bool,
    ) -> Self {
        yew::props!(Self {
            cluster: cluster.into(),
            display_name: display_name.into(),
            may_modify,
        })
    }
}

#[derive(PartialEq)]
pub enum ViewState {
    ManageFlags,
}

pub enum Msg {
    ShowTask(RemoteUpid),
    LoadFinished(Result<Vec<CephFlagInfo>, Error>),
}

pub struct PdmCephFlagsPanel {
    state: LoadableComponentState<ViewState>,
    store: Store<CephFlagInfo>,
    load_error: Option<String>,
    // row-highlight only, no action on select
    selection: Selection,
    columns: Rc<Vec<DataTableHeader<CephFlagInfo>>>,
}

pwt::impl_deref_mut_property!(PdmCephFlagsPanel, state, LoadableComponentState<ViewState>);

impl PdmCephFlagsPanel {
    fn flags_dialog(&self, ctx: &LoadableComponentContext<Self>) -> Html {
        let props = ctx.props();
        let link = ctx.link().clone();
        let cluster = props.cluster.clone();

        CephFlagsEditWindow::new()
            .hint(tr!(
                "The flags apply to all OSDs of Ceph cluster '{0}'.",
                props.display_name
            ))
            .on_close(link.change_view_callback(|_| None))
            .loader({
                let cluster = cluster.clone();
                move || {
                    let cluster = cluster.clone();
                    async move {
                        let data = load_flags(&cluster).await.map_err(crate::shown_error)?;
                        Ok(ApiResponseData {
                            data,
                            attribs: HashMap::new(),
                        })
                    }
                }
            })
            .on_submit(move |changes: Value| {
                let link = link.clone();
                let cluster = cluster.clone();
                async move {
                    let flags: SetCephFlags = serde_json::from_value(changes)?;
                    let upid = crate::pdm_client()
                        .ceph_set_flags(&cluster, &flags)
                        .await
                        .map_err(crate::shown_error)?;
                    link.send_message(Msg::ShowTask(upid));
                    Ok(())
                }
            })
            .into()
    }
}

impl LoadableComponent for PdmCephFlagsPanel {
    type Message = Msg;
    type Properties = CephFlagsPanel;
    type ViewState = ViewState;

    fn create(ctx: &LoadableComponentContext<Self>) -> Self {
        ctx.link().repeated_load(15_000);
        let store = Store::with_extract_key(|f: &CephFlagInfo| Key::from(f.name.to_string()));
        Self {
            state: LoadableComponentState::new(),
            store,
            load_error: None,
            selection: Selection::new(),
            columns: columns(),
        }
    }

    fn update(&mut self, ctx: &LoadableComponentContext<Self>, msg: Self::Message) -> bool {
        match msg {
            Msg::ShowTask(upid) => {
                self.set_task_base_url(format!("/pve/remotes/{}/tasks", upid.remote()).into());
                ctx.link().show_task_progress(upid.to_string());
                false
            }
            Msg::LoadFinished(Ok(data)) => {
                self.load_error = None;
                self.store.write().set_data(data);
                true
            }
            Msg::LoadFinished(Err(err)) => {
                self.load_error = Some(crate::error_text(&err));
                true
            }
        }
    }

    fn load(
        &self,
        ctx: &LoadableComponentContext<Self>,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>>>> {
        let cluster = ctx.props().cluster.clone();
        let link = ctx.link().clone();
        Box::pin(async move {
            // Keep transient 15s poll errors inline so an open ManageFlags dialog survives.
            let res = load_flags(&cluster).await;
            link.send_message(Msg::LoadFinished(res));
            Ok(())
        })
    }

    fn toolbar(&self, ctx: &LoadableComponentContext<Self>) -> Option<Html> {
        let link = ctx.link().clone();
        let loading = self.loading();
        let missing_privilege = (!ctx.props().may_modify).then_some("System.Modify");
        let blocked = blocked_reason(missing_privilege, None);
        let manage = Button::new(tr!("Manage Global Flags"))
            .icon_class("fa fa-flag")
            .disabled(blocked.is_some() || self.store.data_len() == 0)
            .on_activate(
                ctx.link()
                    .change_view_callback(|_| Some(ViewState::ManageFlags)),
            );
        Some(
            Toolbar::new()
                .class("pwt-overflow-hidden")
                .class("pwt-border-bottom")
                .with_child(Tooltip::new(manage).tip(blocked))
                .with_flex_spacer()
                .with_child(Button::refresh(loading).onclick(move |_| link.send_reload()))
                .into(),
        )
    }

    fn main_view(&self, _ctx: &LoadableComponentContext<Self>) -> Html {
        Column::new()
            .class(pwt::css::FlexFit)
            .with_optional_child(self.load_error.as_deref().map(error_message))
            .with_child(
                DataTable::new(Rc::clone(&self.columns), self.store.clone())
                    .class(pwt::css::FlexFit)
                    .selection(self.selection.clone()),
            )
            .into()
    }

    fn dialog_view(
        &self,
        ctx: &LoadableComponentContext<Self>,
        view_state: &Self::ViewState,
    ) -> Option<Html> {
        match view_state {
            ViewState::ManageFlags => Some(self.flags_dialog(ctx)),
        }
    }
}

impl From<CephFlagsPanel> for VNode {
    fn from(val: CephFlagsPanel) -> Self {
        VNode::from(VComp::new::<LoadableComponentMaster<PdmCephFlagsPanel>>(
            Rc::new(val),
            None,
        ))
    }
}

fn columns() -> Rc<Vec<DataTableHeader<CephFlagInfo>>> {
    Rc::new(vec![
        DataTableColumn::new(tr!("Flag"))
            .width("160px")
            .render(|f: &CephFlagInfo| html! { { f.name.to_string() } })
            .into(),
        DataTableColumn::new(tr!("State"))
            .width("110px")
            .render(|f: &CephFlagInfo| {
                // A set flag is operationally noteworthy (e.g. noout during maintenance), so draw
                // attention to it rather than mark green.
                let status = if f.value {
                    Status::Warning
                } else {
                    Status::Success
                };
                let label = if f.value { tr!("set") } else { tr!("unset") };
                Row::new()
                    .gap(2)
                    .class(AlignItems::Center)
                    .with_child(Fa::from(status))
                    .with_child(html! { { label } })
                    .into()
            })
            .into(),
        DataTableColumn::new(tr!("Description"))
            .flex(1)
            .render(|f: &CephFlagInfo| html! { { f.description.clone() } })
            .into(),
    ])
}
