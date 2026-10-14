use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

use anyhow::Error;

use proxmox_schema::property_string::PropertyString;

use crate::remotes::RemoteCertCheck;
use crate::remotes::edit_remote::EditRemote;
use crate::remotes::remove_remote::RemoveRemote;
use crate::remotes::{remote_status_display, updates};
//use pwt::widget::form::{Field, FormContext, InputType};

use pdm_api_types::remotes::{Remote, RemoteStatusSummary};
use pdm_api_types::resource::RemoteStatus;
use pdm_api_types::{PRIV_RESOURCE_AUDIT, PRIV_RESOURCE_MODIFY};
//use proxmox_schema::{property_string::PropertyString, ApiType};
use proxmox_yew_comp::AclContext;
use proxmox_yew_comp::percent_encoding::percent_encode_component;
use proxmox_yew_comp::utils::{format_duration_human, render_epoch};

//use pbs_api_types::CERT_FINGERPRINT_SHA256_SCHEMA;

//use proxmox_schema::api_types::{CERT_FINGERPRINT_SHA256_SCHEMA, DNS_NAME_OR_IP_SCHEMA};

use serde_json::{Value, json};
use yew::virtual_dom::{Key, VComp, VNode};

use pwt::prelude::*;
use pwt::state::{Selection, Store};
use pwt::widget::data_table::{DataTable, DataTableColumn, DataTableHeader, DataTableMouseEvent};
//use pwt::widget::form::{delete_empty_values, Field, FormContext, InputType};
use pwt::widget::{
    Button, Column, Fa, Row, Toolbar, Tooltip, error_message,
    menu::{Menu, MenuButton, MenuItem},
};
//use pwt::widget::InputPanel;

//use proxmox_yew_comp::EditWindow;
use proxmox_yew_comp::{
    LoadableComponent, LoadableComponentContext, LoadableComponentMaster, LoadableComponentScope,
    LoadableComponentScopeExt, LoadableComponentState,
};

use pdm_api_types::remotes::{NodeUrl, RemoteType};

use crate::compare_package_versions;
use crate::renderer::empty_state;
use crate::widget::{DetailsSection, details_action, details_dialog};

/// Reload interval, so that the status and the time since the last collection stay current.
const RELOAD_INTERVAL_MS: u32 = 30_000;

async fn load_remotes() -> Result<Vec<Remote>, Error> {
    proxmox_yew_comp::http_get("/remotes/remote", None).await
}

/// A configured remote with its status, if that could be loaded.
#[derive(Clone, PartialEq)]
struct RemoteEntry {
    remote: Remote,
    status: Option<RemoteStatusSummary>,
}

async fn delete_item(key: Key, delete_token: bool) -> Result<(), Error> {
    let id = key.to_string();
    let param = Some(json!({
        "delete-token": delete_token,
    }));
    let url = format!("/remotes/remote/{}", percent_encode_component(&id));
    proxmox_yew_comp::http_delete(&url, param).await?;
    Ok(())
}

pub async fn create_remote(mut data: Value, remote_type: RemoteType) -> Result<(), Error> {
    if data.get("nodes").is_none() {
        let nodes = vec![PropertyString::new(NodeUrl {
            hostname: data["hostname"].as_str().unwrap_or_default().to_string(),
            fingerprint: data["fingerprint"].as_str().map(|fp| fp.to_string()),
        })];
        data["nodes"] = serde_json::to_value(nodes)?;
    }
    data["type"] = match remote_type {
        RemoteType::Pve => "pve",
        RemoteType::Pbs => "pbs",
    }
    .into();

    let remote: Remote = serde_json::from_value(data.clone())?;

    let mut params = serde_json::to_value(remote)?;
    if let Some(token) = data["create-token"].as_str() {
        params["create-token"] = token.into();
    }

    proxmox_yew_comp::http_post("/remotes/remote", Some(params))
        .await
        .map_err(crate::shown_error)
}

/*
async fn update_item(form_ctx: FormContext) -> Result<(), Error> {
    let data = form_ctx.get_submit_data();

    let data = delete_empty_values(&data, &["fingerprint", "comment", "port"], true);

    let name = form_ctx.read().get_field_text("name");

    let url = format!("/config/remote/{}", percent_encode_component(&name));

    proxmox_yew_comp::http_put(&url, Some(data)).await
}
*/

#[derive(PartialEq, Properties)]
pub struct RemoteConfigPanel;

impl RemoteConfigPanel {
    pub fn new() -> Self {
        yew::props!(Self {})
    }
}

#[derive(PartialEq)]
pub enum ViewState {
    Add(RemoteType),
    Edit,
    Remove,
    CheckCertificate,
    /// The details of the connection to a remote.
    Details(Key),
}

pub enum Msg {
    RemoveItem(bool),
    /// The loaded remotes and their status.
    Loaded(
        Result<Vec<Remote>, String>,
        Result<Vec<RemoteStatusSummary>, String>,
    ),
    UpdateAcl(AclContext),
}

pub struct PbsRemoteConfigPanel {
    state: LoadableComponentState<ViewState>,
    store: Store<RemoteEntry>,
    selection: Selection,
    remote_list_columns: Rc<Vec<DataTableHeader<RemoteEntry>>>,
    load_error: Option<String>,
    /// Whether the list of remotes loaded once, so that an empty store means there are none.
    loaded: bool,
    status_error: Option<String>,
    acl_context: AclContext,
    _acl_context_handle: ContextHandle<AclContext>,
}

pwt::impl_deref_mut_property!(
    PbsRemoteConfigPanel,
    state,
    LoadableComponentState<ViewState>
);

impl LoadableComponent for PbsRemoteConfigPanel {
    type Message = Msg;
    type Properties = RemoteConfigPanel;
    type ViewState = ViewState;

    fn load(
        &self,
        ctx: &LoadableComponentContext<Self>,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>>>> {
        let link = ctx.link().clone();
        Box::pin(async move {
            let client = crate::pdm_client();
            let (remotes, status) = futures::join!(load_remotes(), client.remote_status());
            // Errors are shown inline, as a failed load would replace an open dialog.
            link.send_message(Msg::Loaded(
                remotes.map_err(|err| crate::error_text(&err)),
                status.map_err(|err| crate::error_text(&err)),
            ));
            Ok(())
        })
    }

    fn create(ctx: &LoadableComponentContext<Self>) -> Self {
        ctx.link().repeated_load(RELOAD_INTERVAL_MS);

        let store =
            Store::with_extract_key(|record: &RemoteEntry| Key::from(record.remote.id.clone()));

        let selection = Selection::new().on_select({
            let link = ctx.link().clone();
            move |_| link.send_redraw()
        });

        let remote_list_columns = remote_list_columns(ctx.link().clone());

        let (acl_context, _acl_context_handle) = ctx
            .link()
            .context(ctx.link().callback(Msg::UpdateAcl))
            .expect("acl context not present");

        Self {
            state: LoadableComponentState::new(),
            store,
            selection,
            remote_list_columns,
            load_error: None,
            loaded: false,
            status_error: None,
            acl_context,
            _acl_context_handle,
        }
    }

    fn update(&mut self, ctx: &LoadableComponentContext<Self>, msg: Self::Message) -> bool {
        match msg {
            Msg::RemoveItem(v) => {
                if let Some(key) = self.selection.selected_key() {
                    let link = ctx.link().clone();
                    self.spawn(async move {
                        if let Err(err) = delete_item(key, v).await {
                            link.show_error(
                                tr!("Unable to delete item"),
                                crate::error_text(&err),
                                true,
                            );
                        }
                        link.send_reload();
                    })
                }
                false
            }
            Msg::Loaded(remotes, status) => {
                // The configuration stays usable if the status cannot be loaded.
                let mut status: HashMap<String, RemoteStatusSummary> = match status {
                    Ok(status) => {
                        self.status_error = None;
                        status
                            .into_iter()
                            .map(|status| (status.collection.remote.clone(), status))
                            .collect()
                    }
                    Err(err) => {
                        self.status_error = Some(err);
                        HashMap::new()
                    }
                };

                match remotes {
                    Ok(remotes) => {
                        self.load_error = None;
                        self.loaded = true;
                        self.store.write().set_data(
                            remotes
                                .into_iter()
                                .map(|remote| RemoteEntry {
                                    status: status.remove(&remote.id),
                                    remote,
                                })
                                .collect(),
                        );
                    }
                    Err(err) => self.load_error = Some(err),
                }
                true
            }
            Msg::UpdateAcl(acl_context) => {
                self.acl_context = acl_context;
                true
            }
        }
    }

    fn toolbar(&self, ctx: &LoadableComponentContext<Self>) -> Option<Html> {
        let link = ctx.link();

        let selected = self.selection.selected_key().map(|key| key.to_string());
        // adding and removing remotes is checked on /resource itself
        let may_add_or_remove = self
            .acl_context
            .check_privs(&["resource"], PRIV_RESOURCE_MODIFY);
        let may_edit = selected
            .as_deref()
            .is_some_and(|id| may_edit_remote(&self.acl_context, id));
        // probing the certificates needs less than storing a changed fingerprint
        let may_check = selected.as_deref().is_some_and(|id| {
            self.acl_context
                .check_privs(&["resource", id], PRIV_RESOURCE_AUDIT)
        });
        let blocked = |allowed: bool, privilege: &str| {
            (selected.is_some() && !allowed).then(|| tr!("Requires the {0} privilege", privilege))
        };

        let toolbar = Toolbar::new()
            .class("pwt-overflow-hidden")
            .class("pwt-border-bottom")
            .with_child(
                Tooltip::new(
                    MenuButton::new(tr!("Add"))
                        .show_arrow(true)
                        .disabled(!may_add_or_remove)
                        .menu(
                            Menu::new()
                                .with_item(
                                    MenuItem::new("Proxmox VE")
                                        .icon_class("fa fa-building")
                                        .on_select(link.change_view_callback(|_| {
                                            Some(ViewState::Add(RemoteType::Pve))
                                        })),
                                )
                                .with_item(
                                    MenuItem::new("Proxmox Backup Server")
                                        .icon_class("fa fa-floppy-o")
                                        .on_select(link.change_view_callback(|_| {
                                            Some(ViewState::Add(RemoteType::Pbs))
                                        })),
                                ),
                        ),
                )
                .tip(
                    (!may_add_or_remove)
                        .then(|| tr!("Requires the {0} privilege", "Resource.Modify")),
                ),
            )
            .with_spacer()
            .with_child(
                Tooltip::new(
                    Button::new(tr!("Edit"))
                        .disabled(!may_edit)
                        .on_activate(link.change_view_callback(|_| Some(ViewState::Edit))),
                )
                .tip(blocked(may_edit, "Resource.Modify")),
            )
            .with_child(
                Tooltip::new(
                    Button::new(tr!("Remove"))
                        .disabled(selected.is_none() || !may_add_or_remove)
                        .on_activate(link.change_view_callback(|_| Some(ViewState::Remove))),
                )
                .tip(blocked(may_add_or_remove, "Resource.Modify")),
            )
            .with_child(
                Tooltip::new(
                    Button::new(tr!("Check Certificate"))
                        .disabled(!may_check)
                        .on_activate(
                            link.change_view_callback(|_| Some(ViewState::CheckCertificate)),
                        ),
                )
                .tip(blocked(may_check, "Resource.Audit")),
            )
            .with_flex_spacer()
            .with_child({
                let loading = self.loading();
                let link = ctx.link().clone();
                Button::refresh(loading).onclick(move |_| link.send_reload())
            });

        Some(toolbar.into())
    }

    fn main_view(&self, ctx: &LoadableComponentContext<Self>) -> Html {
        let columns = Rc::clone(&self.remote_list_columns);
        let link = ctx.link().clone();
        let acl_context = self.acl_context.clone();
        let status_error = self.status_error.as_ref().map(|err| {
            error_message(&tr!("Could not load the status of the remotes: {0}", err)).padding(2)
        });

        Column::new()
            .class(pwt::css::FlexFit)
            .with_optional_child(
                self.load_error
                    .as_deref()
                    .map(|err| error_message(err).padding(2)),
            )
            .with_optional_child(status_error)
            .with_child(if self.loaded && self.store.read().is_empty() {
                let hint = crate::renderer::no_remotes_hint(
                    &self.acl_context,
                    tr!("Add a Proxmox VE or Proxmox Backup Server remote to list it here."),
                );
                empty_state("server", tr!("No remotes available"), hint)
            } else {
                DataTable::new(columns, self.store.clone())
                    .class(pwt::css::FlexFit)
                    .selection(self.selection.clone())
                    .on_row_dblclick(move |event: &mut DataTableMouseEvent| {
                        if may_edit_remote(&acl_context, &event.record_key) {
                            link.change_view(Some(ViewState::Edit));
                        }
                    })
                    .into()
            })
            .into()
    }

    fn dialog_view(
        &self,
        ctx: &LoadableComponentContext<Self>,
        view_state: &Self::ViewState,
    ) -> Option<Html> {
        match view_state {
            ViewState::Add(ty) => Some(self.create_add_dialog(ctx, *ty)),
            ViewState::Edit => self
                .selection
                .selected_key()
                .map(|key| self.create_edit_dialog(ctx, key)),
            ViewState::Remove => self
                .selection
                .selected_key()
                .map(|key| self.create_remove_remote_dialog(ctx, key)),
            ViewState::CheckCertificate => self.selection.selected_key().and_then(|key| {
                self.store.read().lookup_record(&key).cloned().map(|entry| {
                    RemoteCertCheck::new(entry.remote)
                        .on_close(ctx.link().change_view_callback(|_| None))
                        .into()
                })
            }),
            ViewState::Details(key) => {
                let store = self.store.read();
                let entry = store.lookup_record(key)?;
                let status = entry.status.as_ref()?;
                let dialog = details_dialog(
                    tr!("Remote {0}", key.to_string()),
                    &status_details(status, entry.remote.nodes.len() == 1),
                    ctx.link().change_view_callback(|_| None),
                );
                Some(dialog.into())
            }
        }
    }
}

/*
fn add_remote_input_panel(_form_ctx: &FormContext) -> Html {
    InputPanel::new()
        .padding(4)
        .with_field(tr!("Remote ID"), Field::new().name("id").required(true))
        .with_right_field(
            tr!("Fingerprint"),
            Field::new()
                .name("fingerprint")
                .schema(&CERT_FINGERPRINT_SHA256_SCHEMA),
        )
        .with_field(
            tr!("Server address"),
            Field::new().name("server").required(true),
        )
        .with_field(
            tr!("User/Token"),
            Field::new()
                .name("authid")
                .schema(&pdm_api_types::Authid::API_SCHEMA)
                .required(true),
        )
        .with_field(
            tr!("Password/Secret"),
            Field::new()
                .name("token")
                .input_type(InputType::Password)
                .required(true),
        )
        .into()
}
*/

impl PbsRemoteConfigPanel {
    fn create_add_dialog(
        &self,
        ctx: &LoadableComponentContext<Self>,
        remote_type: RemoteType,
    ) -> Html {
        super::AddWizard::new(remote_type)
            .on_close(ctx.link().change_view_callback(|_| None))
            .on_submit(move |ctx| create_remote(ctx, remote_type))
            .into()

        // EditWindow::new(tr!("Add") + ": " + &tr!("Remote"))
        //     .renderer(add_remote_input_panel)
        //     .on_submit(move |ctx: FormContext| create_item(ctx.get_submit_data(), remote_type))
        //     .on_done(ctx.link().change_view_callback(|_| None))
        //     .into()
    }

    fn create_edit_dialog(&self, ctx: &LoadableComponentContext<Self>, key: Key) -> Html {
        EditRemote::new(&key)
            .on_done(ctx.link().change_view_callback(|_| None))
            .into()
    }

    fn create_remove_remote_dialog(&self, ctx: &LoadableComponentContext<Self>, key: Key) -> Html {
        let link = ctx.link().clone();
        let close = link.change_view_callback(|_| None);

        RemoveRemote::new(key.to_string())
            .on_dismiss(close.clone())
            .on_confirm(Callback::from(move |v| {
                link.send_message(Msg::RemoveItem(v));
                link.change_view(None);
            }))
            .into()
    }
}

/// Whether the user may change the configuration of the remote.
fn may_edit_remote(acl_context: &AclContext, id: &str) -> bool {
    acl_context.check_privs(&["resource", id], PRIV_RESOURCE_MODIFY)
}

impl From<RemoteConfigPanel> for VNode {
    fn from(val: RemoteConfigPanel) -> Self {
        let comp = VComp::new::<LoadableComponentMaster<PbsRemoteConfigPanel>>(Rc::new(val), None);
        VNode::from(comp)
    }
}

fn remote_list_columns(
    link: LoadableComponentScope<PbsRemoteConfigPanel>,
) -> Rc<Vec<DataTableHeader<RemoteEntry>>> {
    Rc::new(vec![
        DataTableColumn::new(tr!("Remote ID"))
            .width("200px")
            .render(|item: &RemoteEntry| {
                html! {
                    &item.remote.id
                }
            })
            .sorter(|a: &RemoteEntry, b: &RemoteEntry| a.remote.id.cmp(&b.remote.id))
            .sort_order(true)
            .into(),
        DataTableColumn::new(tr!("Type"))
            .width("60px")
            // the short product names, as in "Add PVE Remote" on the dashboard
            .render(|item: &RemoteEntry| match item.remote.ty {
                RemoteType::Pve => html! { "PVE" },
                RemoteType::Pbs => html! { "PBS" },
            })
            .sorter(|a: &RemoteEntry, b: &RemoteEntry| a.remote.ty.cmp(&b.remote.ty))
            .into(),
        DataTableColumn::new(tr!("Connection"))
            .width("140px")
            .render({
                let link = link.clone();
                move |item: &RemoteEntry| match &item.status {
                    Some(status) => {
                        let key = Key::from(item.remote.id.clone());
                        let on_details = link
                            .change_view_callback(move |_| Some(ViewState::Details(key.clone())));
                        render_status(status, on_details)
                    }
                    None => html! {},
                }
            })
            .sorter(|a: &RemoteEntry, b: &RemoteEntry| status_severity(a).cmp(&status_severity(b)))
            .into(),
        DataTableColumn::new(tr!("Version"))
            .width("110px")
            .render({
                let link = link.clone();
                move |item: &RemoteEntry| match &item.status {
                    Some(status) => {
                        let key = Key::from(item.remote.id.clone());
                        let on_details = link
                            .change_view_callback(move |_| Some(ViewState::Details(key.clone())));
                        render_versions(status, on_details)
                    }
                    None => html! {},
                }
            })
            .sorter(
                |a: &RemoteEntry, b: &RemoteEntry| match (entry_version(a), entry_version(b)) {
                    (Some(a), Some(b)) => compare_package_versions(a, b),
                    (a, b) => a.is_some().cmp(&b.is_some()),
                },
            )
            .into(),
        DataTableColumn::new(tr!("Last Collection"))
            .width("140px")
            .hidden(true)
            .render(|item: &RemoteEntry| match &item.status {
                Some(status) => render_last_collection(status),
                None => html! {},
            })
            .sorter(|a: &RemoteEntry, b: &RemoteEntry| {
                let last_collection = |item: &RemoteEntry| {
                    item.status
                        .as_ref()
                        .and_then(|s| s.collection.last_collection)
                };
                last_collection(a).cmp(&last_collection(b))
            })
            .into(),
        DataTableColumn::new(tr!("Auth ID"))
            .width("minmax(200px, 1fr)")
            .render(|item: &RemoteEntry| {
                html! {
                    &item.remote.authid
                }
            })
            .sorter(|a: &RemoteEntry, b: &RemoteEntry| a.remote.authid.cmp(&b.remote.authid))
            .into(),
        DataTableColumn::new(tr!("Nodes"))
            .flex(2)
            .render(|item: &RemoteEntry| {
                let item = &item.remote;
                if item.nodes.is_empty() {
                    html! {tr!("None")}
                } else {
                    let nodes = item
                        .nodes
                        .iter()
                        .map(|n| n.hostname.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let mut tip = Column::new();
                    tip.add_children(item.nodes.iter().map(|n| {
                        let text = match n.fingerprint.clone() {
                            Some(fp) => format!("{} ({fp})", n.hostname),
                            None => n.hostname.to_string(),
                        };
                        html! {<div>{text}</div>}
                    }));
                    Tooltip::new(nodes).rich_tip(tip).into()
                }
            })
            .into(),
        /*
        DataTableColumn::new(tr!("Auth ID"))
            .width("200px")
            .render(|item: &Remote| html!{
                item.config.auth_id.clone()
            })
            .sorter(|a: &Remote, b: &Remote| {
                a.config.auth_id.cmp(&b.config.auth_id)
            })
            .into(),

        DataTableColumn::new(tr!("Fingerprint"))
            .width("200px")
            .render(|item: &Remote| html!{
                item.config.fingerprint.clone().unwrap_or(String::new())
            })
            .into(),

        DataTableColumn::new(tr!("Comment"))
            .flex(1)
            .render(|item: &Remote| html!{
                item.config.comment.clone().unwrap_or(String::new())
            })
            .into()
            */
    ])
}

fn render_status(status: &RemoteStatusSummary, on_details: Callback<()>) -> Html {
    let (icon, text) = remote_status_display(&status.status);

    Row::new()
        .gap(2)
        .class(pwt::css::AlignItems::Center)
        .with_child(Fa::from(icon))
        .with_child(text)
        .with_child(details_action(tr!("Details"), None, on_details))
        .into()
}

/// The details of the connection to a remote: the checks its status is based on, as the dashboard
/// derives a status of its own, and the version of each node.
fn status_details(status: &RemoteStatusSummary, single_endpoint: bool) -> Vec<DetailsSection> {
    let result = match (&status.status, &status.collection.error) {
        (_, Some(_)) => tr!("The last metric collection failed."),
        (RemoteStatus::Good, None) => {
            tr!("The last metric collection succeeded and all endpoints are reachable.")
        }
        (RemoteStatus::Warning, None) => {
            tr!("The last metric collection succeeded, but some endpoints are unreachable.")
        }
        (RemoteStatus::Error, None) => tr!("No endpoint is reachable."),
        (RemoteStatus::Unknown, None) => {
            tr!("No metrics have been collected from this remote yet.")
        }
    };
    let last_collection = match status.collection.last_collection {
        Some(time) => {
            let age = (proxmox_time::epoch_i64() - time).max(0);
            tr!(
                "{0} ({1} ago)",
                render_epoch(time),
                format_duration_human(age as f64)
            )
        }
        None => tr!("Never"),
    };
    let mut sections = vec![
        DetailsSection::new(tr!("Connection"))
            .row(tr!("Result"), result)
            .optional_row(tr!("Error"), status.collection.error.clone())
            .row(tr!("Last successful metric collection"), last_collection),
    ];

    // The "Error" row of a remote with a single endpoint already says why it is unreachable. The
    // endpoints of a cluster can fail with the same text, which need not name the endpoint, so all
    // of them are listed.
    let endpoints: Vec<_> = status
        .unreachable_endpoints
        .iter()
        .filter(|endpoint| {
            !single_endpoint || status.collection.error.as_ref() != Some(&endpoint.error)
        })
        .collect();
    if !endpoints.is_empty() {
        let mut section = DetailsSection::new(tr!("Unreachable Endpoints"));
        for endpoint in endpoints {
            section = section.row(endpoint.hostname.clone(), endpoint.error.clone());
        }
        sections.push(section);
    }

    if !status.versions.is_empty() {
        let mut versions = DetailsSection::new(tr!("Versions"));
        for (node, version) in &status.versions {
            versions = versions.row(node.clone(), version.clone());
        }
        sections.push(versions);
    }

    sections
}

/// Severity rank for sorting, higher is worse. Unknown ranks above good, so that a remote without
/// collected data is not mistaken for one with a working connection.
fn status_severity(item: &RemoteEntry) -> u8 {
    match item.status.as_ref().map(|s| &s.status) {
        None => 0,
        Some(RemoteStatus::Good) => 1,
        Some(RemoteStatus::Unknown) => 2,
        Some(RemoteStatus::Warning) => 3,
        Some(RemoteStatus::Error) => 4,
    }
}

fn highest_version(versions: &BTreeMap<String, String>) -> Option<&str> {
    updates::highest_product_version(versions.values().map(String::as_str))
}

fn entry_version(item: &RemoteEntry) -> Option<&str> {
    highest_version(&item.status.as_ref()?.versions)
}

/// Renders the highest version of the nodes, marked if the nodes run different versions, with an
/// action to open the details, which list the version of each node.
fn render_versions(status: &RemoteStatusSummary, on_details: Callback<()>) -> Html {
    let summary = updates::summarize_product_versions(status.versions.values().map(String::as_str));
    let Some(highest) = summary.highest else {
        return html! {};
    };

    if summary.oldest.is_none() {
        return highest.into();
    }

    let label = tr!("The nodes run different versions");
    Row::new()
        .gap(2)
        .class(pwt::css::AlignItems::Center)
        .with_child(highest)
        .with_child(details_action(label, None, on_details))
        .into()
}

fn render_last_collection(status: &RemoteStatusSummary) -> Html {
    match status.collection.last_collection {
        Some(time) => {
            let age = (proxmox_time::epoch_i64() - time).max(0);
            Tooltip::new(tr!("{0} ago", format_duration_human(age as f64)))
                .tip(render_epoch(time))
                .into()
        }
        None => tr!("Never").into(),
    }
}

#[cfg(test)]
mod tests {
    use pdm_api_types::RemoteMetricCollectionStatus;
    use pdm_api_types::remotes::UnreachableEndpoint;

    use super::*;

    #[test]
    fn details_of_the_connection() {
        let endpoint = |hostname: &str| UnreachableEndpoint {
            hostname: hostname.to_string(),
            error: "connection refused".to_string(),
        };
        let status = RemoteStatusSummary {
            status: RemoteStatus::Warning,
            collection: RemoteMetricCollectionStatus {
                remote: "pve".to_string(),
                error: None,
                last_collection: None,
            },
            unreachable_endpoints: vec![endpoint("192.0.2.2")],
            versions: BTreeMap::from([
                ("node1".to_string(), "9.1.4".to_string()),
                ("node2".to_string(), "9.1.2".to_string()),
            ]),
        };

        let sections = status_details(&status, false);
        let rows: Vec<Vec<(&str, &str)>> = sections
            .iter()
            .map(|section| {
                let rows = section.rows.iter();
                rows.map(|(label, value)| (label.as_str(), value.as_str()))
                    .collect()
            })
            .collect();
        assert_eq!(
            rows,
            [
                vec![
                    (
                        "Result",
                        "The last metric collection succeeded, but some endpoints are unreachable."
                    ),
                    ("Last successful metric collection", "Never"),
                ],
                vec![("192.0.2.2", "connection refused")],
                vec![("node1", "9.1.4"), ("node2", "9.1.2")],
            ]
        );

        // the error of a failed collection is a row of its own
        let failed = RemoteStatusSummary {
            status: RemoteStatus::Error,
            collection: RemoteMetricCollectionStatus {
                remote: "pve".to_string(),
                error: Some("timeout".to_string()),
                last_collection: None,
            },
            unreachable_endpoints: Vec::new(),
            versions: BTreeMap::new(),
        };
        let sections = status_details(&failed, false);
        assert_eq!(sections.len(), 1);
        assert_eq!(
            sections[0].rows[..2],
            [
                (
                    "Result".to_string(),
                    "The last metric collection failed.".to_string()
                ),
                ("Error".to_string(), "timeout".to_string()),
            ]
        );

        // the error of the one endpoint of a remote is said once
        let refused = || Some("connection refused".to_string());
        let single = RemoteStatusSummary {
            collection: RemoteMetricCollectionStatus {
                remote: "pve".to_string(),
                error: refused(),
                last_collection: None,
            },
            unreachable_endpoints: vec![endpoint("192.0.2.2")],
            ..failed.clone()
        };
        let sections = status_details(&single, true);
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].rows[1].1, "connection refused");
        // every unreachable endpoint of a cluster is listed, also with the text of the error row
        let cluster = RemoteStatusSummary {
            unreachable_endpoints: vec![endpoint("192.0.2.2"), endpoint("192.0.2.3")],
            ..single
        };
        let sections = status_details(&cluster, false);
        let rows = &sections[1].rows;
        assert_eq!(
            *rows,
            [
                ("192.0.2.2".to_string(), "connection refused".to_string()),
                ("192.0.2.3".to_string(), "connection refused".to_string()),
            ]
        );
    }
}
