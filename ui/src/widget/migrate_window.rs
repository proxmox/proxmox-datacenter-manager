use anyhow::{Error, bail};
use pdm_client::types::StorageContent;
use serde_json::{Value, json};
use yew::{
    Callback, Component, Properties,
    html::{IntoEventCallback, IntoPropValue},
};

use proxmox_client::ApiResponseData;
use proxmox_human_byte::HumanByte;
use proxmox_yew_comp::{EditWindow, Status};
use pwt::AsyncAbortGuard;
use pwt::css;
use pwt::prelude::*;
use pwt::widget::{
    Column, Container, Fa, InputPanel, Row,
    form::{Checkbox, DisplayField, FormContext, Number},
};
use pwt_macros::{builder, widget};

use pdm_api_types::RemoteUpid;
use pdm_api_types::remotes::RemoteType;
use pdm_client::types::QemuMigratePreconditions;
use pdm_client::{MigrateLxc, MigrateQemu, RemoteMigrateLxc, RemoteMigrateQemu};

use crate::pve::GuestInfo;
use crate::pve::GuestType;

use super::remote_endpoint_selector::EndpointSelector;
use super::{
    PveMigrateMap, PveNetworkSelector, PveNodeSelector, PveStorageSelector, RemoteSelector,
};

#[widget(comp=PdmMigrateWindow)]
#[builder]
#[derive(Clone, Properties, PartialEq)]
/// The interactive window to start a migration for a single guest
pub struct MigrateWindow {
    /// The source remote of the guest
    pub remote: AttrValue,

    /// The guest Info
    pub guest_info: GuestInfo,

    /// The name of the guest, empty if not known.
    pub name: AttrValue,

    /// The node the guest currently runs on. Threaded through to the target-node selector for
    /// intra-cluster migrations so it hides the guest's current node from the target list.
    #[builder(IntoPropValue, into_prop_value)]
    #[prop_or_default]
    pub source_node: Option<AttrValue>,

    /// Close/Abort callback.
    #[builder_cb(IntoEventCallback, into_event_callback, ())]
    #[prop_or_default]
    pub on_close: Option<Callback<()>>,

    /// Submit callback.
    ///
    /// Will be called when the window was successfully submitted.
    #[prop_or_default]
    #[builder_cb(IntoEventCallback, into_event_callback, RemoteUpid)]
    pub on_submit: Option<Callback<RemoteUpid>>,
}

impl MigrateWindow {
    pub fn new(
        remote: impl Into<AttrValue>,
        guest_info: GuestInfo,
        name: impl Into<AttrValue>,
    ) -> Self {
        yew::props!(Self {
            remote: remote.into(),
            guest_info,
            name: name.into(),
        })
    }
}

pub enum Msg {
    RemoteChange(String),
    EndpointChange(String),
    NodenameResult(Result<Option<String>, proxmox_client::Error>),
    Result(RemoteUpid),
    LoadPreconditions(Option<AttrValue>),
    PreconditionResult(Result<QemuMigratePreconditions, proxmox_client::Error>),
    /// The target cluster's next free VMID, fetched after picking an external target remote.
    NextidResult(Option<u32>),
    /// Records the VMID just auto-seeded into the field, to tell a prefill from a manual edit.
    Seeded(u32),
}

pub struct PdmMigrateWindow {
    target_remote: AttrValue,
    /// The preconditions for the selected target node, or a warning why they could not be queried.
    preconditions: Option<Result<QemuMigratePreconditions, String>>,
    /// Aborts the precondition query for a previously selected target node.
    precondition_guard: Option<AsyncAbortGuard>,
    /// The node of the selected target endpoint, or a warning why it could not be looked up.
    target_node: Option<Result<AttrValue, String>>,
    /// Aborts the node name lookup for a previously selected target endpoint.
    target_node_guard: Option<AsyncAbortGuard>,
    /// Next free VMID on the (external) target cluster, used to prefill the target VMID field.
    target_nextid: Option<u32>,
    /// Aborts the next free VMID lookup for a previously selected target remote.
    nextid_guard: Option<AsyncAbortGuard>,
    /// The VMID last auto-seeded into the field; distinguishes a prefill from a manual override.
    last_seeded: Option<u32>,
}

impl PdmMigrateWindow {
    async fn get_nodename(
        remote: AttrValue,
        target_endpoint: AttrValue,
    ) -> Result<Option<String>, proxmox_client::Error> {
        let status_list = crate::pdm_client()
            .pve_cluster_status(&remote, Some(&target_endpoint))
            .await?;

        Ok(status_list
            .into_iter()
            .find(|status| status.local.unwrap_or(false))
            .map(|status| status.name))
    }

    async fn load_preconditions(
        remote: String,
        guest_info: GuestInfo,
        target: String,
    ) -> Result<QemuMigratePreconditions, proxmox_client::Error> {
        let res = crate::pdm_client()
            .pve_qemu_migrate_preconditions(&remote, None, guest_info.vmid, Some(target))
            .await?;

        Ok(res)
    }

    async fn load(
        remote: AttrValue,
        guest_info: GuestInfo,
    ) -> Result<ApiResponseData<serde_json::Value>, Error> {
        let mode = match guest_info.guest_type {
            crate::pve::GuestType::Qemu => {
                let status = crate::pdm_client()
                    .pve_qemu_status(&remote, None, guest_info.vmid)
                    .await
                    .map_err(crate::shown_error)?;

                match status.status {
                    pdm_client::types::IsRunning::Running => tr!("Online"),
                    pdm_client::types::IsRunning::Stopped => tr!("Offline"),
                    pdm_client::types::IsRunning::UnknownEnumValue(value) => {
                        bail!("encountered unknown guest status: {value}")
                    }
                }
            }
            crate::pve::GuestType::Lxc => {
                let status = crate::pdm_client()
                    .pve_lxc_status(&remote, None, guest_info.vmid)
                    .await
                    .map_err(crate::shown_error)?;
                match status.status {
                    pdm_client::types::IsRunning::Running => tr!("Restart"),
                    pdm_client::types::IsRunning::Stopped => tr!("Offline"),
                    pdm_client::types::IsRunning::UnknownEnumValue(value) => {
                        bail!("encountered unknown guest status: {value}")
                    }
                }
            }
        };

        let response = ApiResponseData {
            attribs: std::collections::HashMap::new(),
            data: json!({
                "migrate-mode": mode,
            }),
        };

        Ok(response)
    }

    async fn submit(
        scope: yew::html::Scope<Self>,
        remote: AttrValue,
        guest_info: GuestInfo,
        form_ctx: FormContext,
    ) -> Result<(), Error> {
        let value = form_ctx.get_submit_data();
        let target_remote = value["remote"].as_str().unwrap_or_default();

        let upid = if target_remote != remote {
            let target_endpoint = value.get("target-endpoint").and_then(|e| e.as_str());
            match guest_info.guest_type {
                crate::pve::GuestType::Qemu => {
                    let mut migrate_opts = RemoteMigrateQemu::new()
                        .delete_source(value["delete-source"].as_bool().unwrap_or_default())
                        .online(true);

                    if let Some(Value::Number(vmid)) = value.get("target-vmid") {
                        migrate_opts = migrate_opts.target_vmid(vmid.as_u64().unwrap() as u32);
                    }

                    if form_ctx.read().get_field_checked("detailed-mode") {
                        match value.get("detail-map") {
                            Some(Value::Array(list)) => {
                                for map in list {
                                    let (ty, mapping) = map
                                        .as_str()
                                        .unwrap_or_default()
                                        .split_once(":")
                                        .unwrap_or_default();
                                    let (from, to) = mapping.split_once("=").unwrap_or_default();

                                    match ty {
                                        "s" => migrate_opts = migrate_opts.map_storage(from, to),
                                        "n" => migrate_opts = migrate_opts.map_bridge(from, to),
                                        _ => {}
                                    }
                                }
                            }
                            _ => bail!("invalid map data"),
                        }
                    } else {
                        migrate_opts = migrate_opts
                            .map_storage("*", value["target_storage"].as_str().unwrap())
                            .map_bridge("*", value["target_network"].as_str().unwrap());
                    }
                    crate::pdm_client()
                        .pve_qemu_remote_migrate(
                            &remote,
                            None,
                            guest_info.vmid,
                            target_remote.to_string(),
                            target_endpoint,
                            migrate_opts,
                        )
                        .await
                        .map_err(crate::shown_error)?
                }
                crate::pve::GuestType::Lxc => {
                    let mut migrate_opts = RemoteMigrateLxc::new()
                        .delete_source(value["delete-source"].as_bool().unwrap_or_default())
                        .restart(true, None);

                    if let Some(Value::Number(vmid)) = value.get("target-vmid") {
                        migrate_opts = migrate_opts.target_vmid(vmid.as_u64().unwrap() as u32);
                    }

                    if form_ctx.read().get_field_checked("detailed-mode") {
                        match value.get("detail-map") {
                            Some(Value::Array(list)) => {
                                for map in list {
                                    let (ty, mapping) = map
                                        .as_str()
                                        .unwrap_or_default()
                                        .split_once(":")
                                        .unwrap_or_default();
                                    let (from, to) = mapping.split_once("=").unwrap_or_default();

                                    match ty {
                                        "s" => migrate_opts = migrate_opts.map_storage(from, to),
                                        "n" => migrate_opts = migrate_opts.map_bridge(from, to),
                                        _ => {}
                                    }
                                }
                            }
                            _ => bail!("invalid map data"),
                        }
                    } else {
                        migrate_opts = migrate_opts
                            .map_storage("*", value["target_storage"].as_str().unwrap())
                            .map_bridge("*", value["target_network"].as_str().unwrap());
                    }
                    crate::pdm_client()
                        .pve_lxc_remote_migrate(
                            &remote,
                            None,
                            guest_info.vmid,
                            target_remote.to_string(),
                            target_endpoint,
                            migrate_opts,
                        )
                        .await
                        .map_err(crate::shown_error)?
                }
            }
        } else {
            match guest_info.guest_type {
                crate::pve::GuestType::Qemu => {
                    let mut migrate_opts = MigrateQemu::new().online(true).with_local_disks(true);
                    if let Some(Some(storage)) = value.get("target_storage").map(|v| v.as_str()) {
                        migrate_opts = migrate_opts.map_storage("*", storage);
                    }

                    crate::pdm_client()
                        .pve_qemu_migrate(
                            &remote,
                            None,
                            guest_info.vmid,
                            value["node"].as_str().unwrap().to_string(),
                            migrate_opts,
                        )
                        .await
                        .map_err(crate::shown_error)?
                }
                crate::pve::GuestType::Lxc => crate::pdm_client()
                    .pve_lxc_migrate(
                        &remote,
                        None,
                        guest_info.vmid,
                        value["node"].as_str().unwrap().to_string(),
                        MigrateLxc::new().restart(true, None),
                    )
                    .await
                    .map_err(crate::shown_error)?,
            }
        };

        scope.send_message(Msg::Result(upid));
        Ok(())
    }

    // a render helper that legitimately threads many display/form inputs
    #[allow(clippy::too_many_arguments)]
    fn input_panel(
        link: &yew::html::Scope<Self>,
        form_ctx: &FormContext,
        target_remote: AttrValue,
        source_remote: AttrValue,
        source_node: Option<AttrValue>,
        guest_info: GuestInfo,
        preconditions: Option<Result<QemuMigratePreconditions, String>>,
        target_node: Option<Result<AttrValue, String>>,
        target_nextid: Option<u32>,
        last_seeded: Option<u32>,
    ) -> Html {
        let same_remote = target_remote == source_remote;
        let mut warnings = Vec::new();
        if !same_remote {
            let node = match target_node {
                Some(Ok(node)) => node.to_string(),
                Some(Err(warning)) => {
                    warnings.push(warning_row(warning));
                    String::new()
                }
                None => String::new(),
            };
            form_ctx.write().set_field_value("node", node.into());
            // Prefill the target VMID with the target cluster's next free id. Reseed while the
            // field is empty or still holds the previously auto-seeded id (so switching targets
            // updates it), but leave a manual override untouched.
            if let Some(nextid) = target_nextid {
                let current = form_ctx.read().get_field_text("target-vmid");
                let unedited =
                    current.is_empty() || last_seeded.is_some_and(|s| current == s.to_string());
                if unedited && current != nextid.to_string() {
                    form_ctx
                        .write()
                        .set_field_value("target-vmid", nextid.into());
                    link.send_message(Msg::Seeded(nextid));
                }
            }
        }
        let detail_mode = !same_remote && form_ctx.read().get_field_checked("detailed-mode");
        let mut uses_local_disks = false;
        let mut uses_local_resources = false;
        let mut running = false;
        let target_node = form_ctx.read().get_field_text("node");
        let target_node = if target_node.is_empty() {
            None
        } else {
            Some(target_node)
        };
        if same_remote {
            if let Some(Err(warning)) = &preconditions {
                warnings.push(warning_row(warning.clone()));
            }
            if let Some(Ok(preconditions)) = preconditions {
                running = preconditions.running;
                for disk in preconditions.local_disks {
                    uses_local_disks = true;
                    warnings.push(warning_row(tr!(
                        "Migration with local disk might take long: {0} ({1})",
                        disk.volid,
                        HumanByte::from(disk.size as u64)
                    )));
                }

                for resource in preconditions.local_resources {
                    uses_local_resources = true;
                    warnings.push(
                        Row::new()
                            .gap(2)
                            .with_child(Fa::from(Status::Error))
                            .with_child(tr!("Cannot migrate with local resource: {0}", resource))
                            .into(),
                    );
                }
            }
        }

        let show_target_storage =
            (same_remote && uses_local_disks && running) || (!same_remote && !detail_mode);

        let mut input = InputPanel::new()
            .padding(4)
            // hidden field for migration status
            .with_field(
                tr!("Source Remote"),
                DisplayField::new()
                    .value(source_remote)
                    .key("source_remote"),
            )
            .with_right_field(
                tr!("Target Remote"),
                RemoteSelector::new()
                    .remote_type(RemoteType::Pve)
                    .name("remote")
                    .default(target_remote.clone())
                    .on_change({
                        let link = link.clone();
                        let form_ctx = form_ctx.clone();
                        move |new_remote: String| {
                            form_ctx
                                .write()
                                .set_field_value("target-endpoint", String::new().into());
                            form_ctx
                                .write()
                                .set_field_value("node", String::new().into());
                            form_ctx
                                .write()
                                .set_field_value("detailed-mode", false.into());
                            link.send_message(Msg::RemoteChange(new_remote));
                        }
                    })
                    .required(true),
            )
            .with_field(
                tr!("Mode"),
                DisplayField::new().name("migrate-mode").key("mode"),
            )
            .with_field_and_options(
                pwt::widget::FieldPosition::Right,
                false,
                !same_remote,
                tr!("Target Node"),
                PveNodeSelector::new(target_remote.clone())
                    .name("node")
                    .required(same_remote)
                    // only hide the current node in intra-cluster migrations; for remote
                    // migrations the source node name does not exist on the target cluster
                    .source_node(same_remote.then(|| source_node.clone()).flatten())
                    .on_change(link.callback(Msg::LoadPreconditions))
                    .disabled(!same_remote),
            )
            .with_field_and_options(
                pwt::widget::FieldPosition::Right,
                false,
                same_remote,
                tr!("Target Endpoint"),
                EndpointSelector::new(target_remote.clone())
                    .placeholder(tr!("Automatic"))
                    .name("target-endpoint")
                    .on_change(link.callback(Msg::EndpointChange))
                    .disabled(same_remote),
            );

        if !same_remote || uses_local_disks || uses_local_resources {
            input.add_spacer(false);
        }

        if uses_local_resources {
            // just to prevent submitting
            input.add_field_with_options(
                pwt::widget::FieldPosition::Left,
                false,
                true,
                "",
                Checkbox::new()
                    .name("force")
                    .validate(|_: &bool| bail!("Uses local resources")),
            );
        }

        input.add_custom_child(
            Container::new()
                .key("remote_title")
                .padding_bottom(1)
                .class((same_remote && !show_target_storage).then_some(css::Display::None))
                .class(css::FontStyle::TitleSmall)
                .with_child(if same_remote {
                    tr!("Migration Settings")
                } else {
                    tr!("Remote Migration Settings")
                }),
        );

        input.add_field_with_options(
            pwt::widget::FieldPosition::Left,
            false,
            same_remote,
            tr!("Delete Source"),
            Checkbox::new()
                .name("delete-source")
                .default(true)
                .disabled(same_remote),
        );
        input.add_field_with_options(
            pwt::widget::FieldPosition::Right,
            false,
            same_remote,
            tr!("Target VMID"),
            Number::new()
                .min(100u32)
                .max(999999999)
                .name("target-vmid")
                .placeholder(guest_info.vmid.to_string())
                .disabled(same_remote),
        );
        input.add_large_field(
            false,
            same_remote,
            tr!("Detailed Mapping"),
            Checkbox::new().name("detailed-mode"),
        );

        let content_types = match guest_info.guest_type {
            GuestType::Qemu => vec![StorageContent::Images],
            GuestType::Lxc => vec![StorageContent::Rootdir],
        };
        input.add_large_field(
            false,
            !show_target_storage,
            tr!("Target Storage"),
            PveStorageSelector::new(target_remote.clone())
                .key(format!("storage-{target_remote}"))
                .name("target_storage")
                .node(target_node.clone())
                .disabled(!show_target_storage)
                .autoselect(!same_remote)
                .content_types(content_types.clone())
                .placeholder(tr!("Current layout"))
                .required(show_target_storage && !same_remote),
        );
        input.add_large_field(
            false,
            same_remote || detail_mode,
            tr!("Target Network"),
            PveNetworkSelector::new(target_remote.clone())
                .key(format!("network-{target_remote}"))
                .name("target_network")
                .node(target_node.clone())
                .disabled(same_remote || detail_mode)
                .required(!same_remote && !detail_mode),
        );
        input.add_large_field(
            false,
            !detail_mode,
            "",
            PveMigrateMap::new(target_remote, guest_info)
                .content_types(content_types)
                .name("detail-map")
                .node(target_node)
                .submit(detail_mode)
                .required(detail_mode),
        );

        if !warnings.is_empty() {
            input.add_large_custom_child(Column::new().key("warnings").gap(1).children(warnings));
        }

        input.into()
    }
}

fn warning_row(text: String) -> Html {
    Row::new()
        .gap(2)
        .with_child(Fa::from(Status::Warning))
        .with_child(text)
        .into()
}

impl Component for PdmMigrateWindow {
    type Message = Msg;
    type Properties = MigrateWindow;

    fn create(ctx: &yew::Context<Self>) -> Self {
        Self {
            target_remote: ctx.props().remote.clone(),
            preconditions: None,
            precondition_guard: None,
            target_node: None,
            target_node_guard: None,
            target_nextid: None,
            nextid_guard: None,
            last_seeded: None,
        }
    }

    fn update(&mut self, ctx: &Context<Self>, msg: Self::Message) -> bool {
        let props = ctx.props();
        match msg {
            Msg::RemoteChange(remote) => {
                let changed = self.target_remote != remote;
                self.target_remote = remote.clone().into();
                if changed {
                    // the target node and its preconditions belong to the previous remote
                    self.target_node = None;
                    self.target_node_guard = None;
                    self.preconditions = None;
                    self.precondition_guard = None;
                    // stale until refetched; only external migrations get a prefilled VMID
                    self.target_nextid = None;
                    self.nextid_guard = None;
                    if remote != props.remote.as_str() {
                        let link = ctx.link().clone();
                        self.nextid_guard = Some(AsyncAbortGuard::spawn(async move {
                            // endpoint-agnostic: nextid is cluster-wide
                            let res = crate::pdm_client()
                                .pve_cluster_nextid(&remote, None)
                                .await
                                .ok();
                            link.send_message(Msg::NextidResult(res));
                        }));
                    }
                }
                changed
            }
            Msg::Result(remote_upid) => {
                if let Some(on_submit) = &props.on_submit {
                    on_submit.emit(remote_upid);
                }
                true
            }
            Msg::LoadPreconditions(target) => {
                self.preconditions = None;
                self.precondition_guard = None;
                // the hidden node field of a remote migration carries a node of the target remote
                let same_remote = self.target_remote == props.remote;
                if props.guest_info.guest_type == GuestType::Lxc || !same_remote {
                    return true;
                }
                if let Some(target) = target {
                    let remote = props.remote.to_string();
                    let guest_info = props.guest_info;
                    let target = target.to_string();
                    let link = ctx.link().clone();
                    self.precondition_guard = Some(AsyncAbortGuard::spawn(async move {
                        let res = Self::load_preconditions(remote, guest_info, target).await;
                        link.send_message(Msg::PreconditionResult(res));
                    }));
                }
                true
            }
            Msg::PreconditionResult(res) => {
                self.preconditions = Some(res.map_err(|err| {
                    tr!(
                        "Could not check the migration preconditions: {0}",
                        crate::error_text(&err)
                    )
                }));
                true
            }
            Msg::EndpointChange(endpoint) => {
                self.target_node = None;
                self.target_node_guard = None;
                // an empty endpoint selects one automatically, so the node is not known upfront
                if !endpoint.is_empty() {
                    let remote = self.target_remote.clone();
                    let link = ctx.link().clone();
                    self.target_node_guard = Some(AsyncAbortGuard::spawn(async move {
                        let res = Self::get_nodename(remote, endpoint.into()).await;
                        link.send_message(Msg::NodenameResult(res));
                    }));
                }
                true
            }
            Msg::NextidResult(nextid) => {
                self.target_nextid = nextid;
                nextid.is_some()
            }
            Msg::Seeded(id) => {
                self.last_seeded = Some(id);
                false
            }
            Msg::NodenameResult(result) => {
                self.target_node = Some(match result {
                    Ok(Some(node)) => Ok(node.into()),
                    Ok(None) => Err(tr!("Could not determine the node of the target endpoint.")),
                    Err(err) => Err(tr!(
                        "Could not determine the node of the target endpoint: {0}",
                        crate::error_text(&err)
                    )),
                });
                true
            }
        }
    }

    fn view(&self, ctx: &yew::Context<Self>) -> yew::Html {
        let props = ctx.props();
        let guest_info = props.guest_info;
        let remote = props.remote.clone();
        let title = if props.name.is_empty() {
            tr!("Migrate - {0} on {1}", guest_info.vmid, remote)
        } else {
            tr!(
                "Migrate - {0} ({1}) on {2}",
                props.name,
                guest_info.vmid,
                remote
            )
        };
        EditWindow::new(title)
            .edit(false)
            .submit_text(tr!("Migrate"))
            .on_close(props.on_close.clone())
            .on_submit({
                let link = ctx.link().clone();
                move |ctx| Self::submit(link.clone(), remote.clone(), guest_info, ctx)
            })
            .loader({
                let remote = props.remote.clone();
                move || Self::load(remote.clone(), guest_info)
            })
            .renderer({
                let target = self.target_remote.clone();
                let source_remote = ctx.props().remote.clone();
                let source_node = ctx.props().source_node.clone();
                let link = ctx.link().clone();
                let preconditions = self.preconditions.clone();
                let target_node = self.target_node.clone();
                let target_nextid = self.target_nextid;
                let last_seeded = self.last_seeded;
                move |form| {
                    Self::input_panel(
                        &link,
                        form,
                        target.clone(),
                        source_remote.clone(),
                        source_node.clone(),
                        guest_info,
                        preconditions.clone(),
                        target_node.clone(),
                        target_nextid,
                        last_seeded,
                    )
                }
            })
            .into()
    }
}
