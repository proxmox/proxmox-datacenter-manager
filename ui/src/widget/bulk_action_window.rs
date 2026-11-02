//! A dialog to start, shut down, hibernate, or migrate many guests at once using Proxmox VE's
//! cluster-wide bulk actions.

use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use futures::future::join_all;
use yew::html::{IntoEventCallback, IntoPropValue};
use yew::virtual_dom::{Key, VComp, VNode};

use proxmox_yew_comp::form::pve::PveGuestType;
use proxmox_yew_comp::{
    AclContext, BulkGuestAction, BulkGuestActionWindow, BulkGuestItem, BulkGuestOptions,
    BulkGuestSubmit, BulkTargetNodeSelectorArgs, TaskViewer,
};
use pwt::css::{AlignItems, Flex, FontColor, JustifyContent};
use pwt::prelude::*;
use pwt::widget::form::Field;
use pwt::widget::{Button, Column, Container, Dialog, InputPanel, Row, Tooltip};
use pwt_macros::builder;

use pdm_api_types::resource::{AsResourceView, Resource};
use pdm_api_types::{
    PRIV_RESOURCE_MANAGE, PRIV_RESOURCE_MIGRATE, PRIV_RESOURCE_POWER_MANAGEMENT, RemoteUpid,
};

use super::PveNodeSelector;

use crate::guests::GuestEntry;
use crate::pve::utils::{TagCount, render_guest_lock, render_guest_tags_limited};
use crate::pve::{blocked_reason, check_guest_privs};
use crate::renderer::{render_status_icon, render_tree_column};

const DIALOG_TAG_LIMIT: usize = 2;
const DIALOG_TAG_MAX_WIDTH: &str = "calc(8ch + 2 * var(--pwt-spacer-2))";

fn eligible_guest_vmid(entry: &GuestEntry, action: BulkGuestAction) -> Option<u32> {
    match &entry.resource {
        Resource::PveQemu(q) if matches!(action, BulkGuestAction::Migrate) || !q.template => {
            Some(q.vmid)
        }
        Resource::PveLxc(c) if matches!(action, BulkGuestAction::Migrate) || !c.template => {
            Some(c.vmid)
        }
        _ => None,
    }
}

fn required_privilege(action: BulkGuestAction) -> u64 {
    match action {
        BulkGuestAction::Start | BulkGuestAction::Shutdown => PRIV_RESOURCE_POWER_MANAGEMENT,
        BulkGuestAction::Hibernate => PRIV_RESOURCE_MANAGE,
        BulkGuestAction::Migrate => PRIV_RESOURCE_MIGRATE,
    }
}

fn any_authorized_guest(
    guests: &[GuestEntry],
    action: BulkGuestAction,
    allowed: impl Fn(&str, u32) -> bool,
) -> bool {
    guests.iter().any(|entry| {
        eligible_guest_vmid(entry, action).is_some_and(|vmid| allowed(&entry.remote, vmid))
    })
}

fn bulk_action_disabled_reason_with(
    guests: &[GuestEntry],
    action: BulkGuestAction,
    migrate_extra: Option<&str>,
    allowed: impl Fn(&str, u32, u64) -> bool,
) -> Option<String> {
    if !guests
        .iter()
        .any(|entry| eligible_guest_vmid(entry, action).is_some())
    {
        return Some(tr!("No guests available"));
    }
    let privs = required_privilege(action);
    if !any_authorized_guest(guests, action, |remote, vmid| allowed(remote, vmid, privs)) {
        let priv_name = pdm_api_types::privs_to_priv_names(privs)[0];
        return blocked_reason(Some(priv_name), None);
    }
    if action == BulkGuestAction::Migrate {
        return migrate_extra.map(str::to_string);
    }
    None
}

/// Returns why `action` should be disabled in a bulk menu for `guests`, if any.
pub fn bulk_action_disabled_reason(
    acl: &AclContext,
    guests: &[GuestEntry],
    action: BulkGuestAction,
    migrate_extra: Option<&str>,
) -> Option<String> {
    bulk_action_disabled_reason_with(guests, action, migrate_extra, |remote, vmid, privs| {
        check_guest_privs(acl, remote, vmid, privs)
    })
}

/// Filters `guests` to those the user holds the required privilege for and builds both the generic
/// [`BulkGuestItem`] list for `proxmox-yew-comp` and a lookup map for PDM's custom cell renderers.
fn build_guest_items(
    guests: &[GuestEntry],
    allowed: impl Fn(&str, u32) -> bool,
) -> (Rc<Vec<BulkGuestItem>>, Rc<HashMap<Key, Resource>>) {
    let mut items = Vec::new();
    let mut resources = HashMap::new();
    for entry in guests {
        let (guest_type, vmid, template, ha_state) = match &entry.resource {
            Resource::PveQemu(q) => (PveGuestType::Qemu, q.vmid, q.template, &q.ha_state),
            Resource::PveLxc(c) => (PveGuestType::Lxc, c.vmid, c.template, &c.ha_state),
            _ => continue,
        };
        if !allowed(&entry.remote, vmid) {
            continue;
        }
        let view = entry.resource.as_resource_view();
        let key = Key::from(entry.resource.global_id());
        resources.insert(key.clone(), entry.resource.clone());
        items.push(BulkGuestItem {
            key,
            vmid,
            name: entry.resource.name().to_string(),
            guest_type,
            status: entry.resource.status().to_string(),
            template,
            remote: Some(entry.remote.clone()),
            node: view.node().unwrap_or_default().to_string(),
            pool: view.pool().filter(|p| !p.is_empty()).map(str::to_string),
            tags: view.tags().to_vec(),
            ha_state: ha_state
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        });
    }
    (Rc::new(items), Rc::new(resources))
}

fn guests_by_remote(guests: &[BulkGuestItem]) -> BTreeMap<String, Vec<u32>> {
    let mut remotes: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    for guest in guests {
        let remote = guest.remote.as_deref().unwrap_or_default().to_string();
        remotes.entry(remote).or_default().push(guest.vmid);
    }
    remotes
}

async fn run_remote_action(
    action: BulkGuestAction,
    remote: &str,
    vms: &[u32],
    opt: &BulkGuestOptions,
) -> Result<RemoteUpid, proxmox_client::Error> {
    let c = crate::pdm_client();
    match action {
        BulkGuestAction::Start => c.pve_bulk_start(remote, vms, opt.max_workers).await,
        BulkGuestAction::Shutdown => {
            c.pve_bulk_shutdown(
                remote,
                vms,
                Some(opt.force_stop),
                opt.timeout,
                opt.max_workers,
            )
            .await
        }
        BulkGuestAction::Hibernate => c.pve_bulk_hibernate(remote, vms, opt.max_workers).await,
        BulkGuestAction::Migrate => {
            let target = opt.target_node.as_deref().unwrap_or_default();
            c.pve_bulk_migrate(
                remote,
                vms,
                target,
                Some(opt.online),
                Some(opt.with_local_disks),
                opt.max_workers,
            )
            .await
        }
    }
}

#[derive(Clone, PartialEq)]
struct TaskRow {
    remote: String,
    node: Option<String>,
    vms: Vec<u32>,
    upid: Option<RemoteUpid>,
    error: Option<String>,
}

fn task_row(remote: String, vms: Vec<u32>, result: Result<RemoteUpid, String>) -> TaskRow {
    match result {
        Ok(upid) => TaskRow {
            remote,
            node: upid.pve_upid().ok().map(|u| u.node),
            vms,
            upid: Some(upid),
            error: None,
        },
        Err(err) => TaskRow {
            remote,
            node: None,
            vms,
            upid: None,
            error: Some(err),
        },
    }
}

/// Modal dialog wrapping `proxmox-yew-comp`'s [`BulkGuestActionWindow`], dispatching one
/// cluster-wide bulk task per remote and opening the task viewer or multi-remote summary.
#[derive(Clone, PartialEq, Properties)]
#[builder]
pub struct BulkActionWindow {
    action: BulkGuestAction,
    guests: Rc<Vec<GuestEntry>>,
    #[builder]
    #[prop_or(false)]
    show_remote: bool,
    #[builder]
    #[prop_or(true)]
    show_node: bool,
    #[builder(IntoPropValue, into_prop_value)]
    #[prop_or_default]
    fixed_remote: Option<AttrValue>,
    #[builder(IntoPropValue, into_prop_value)]
    #[prop_or_default]
    source_node: Option<AttrValue>,
    /// Called once at least one remote started a bulk task.
    #[builder_cb(IntoEventCallback, into_event_callback, ())]
    #[prop_or_default]
    on_sent: Option<Callback<()>>,
    /// Called with the started UPID when a single remote succeeds and the user may read its log.
    #[builder_cb(IntoEventCallback, into_event_callback, RemoteUpid)]
    #[prop_or_default]
    on_task: Option<Callback<RemoteUpid>>,
    on_close: Callback<()>,
}

impl BulkActionWindow {
    pub fn new(
        action: BulkGuestAction,
        guests: Rc<Vec<GuestEntry>>,
        on_close: impl Into<Callback<()>>,
    ) -> Self {
        yew::props!(Self {
            action,
            guests,
            on_close: on_close.into()
        })
    }
}

impl From<BulkActionWindow> for VNode {
    fn from(val: BulkActionWindow) -> Self {
        VComp::new::<PdmBulkActionWindow>(Rc::new(val), None).into()
    }
}

fn target_node_selector(args: &BulkTargetNodeSelectorArgs) -> Html {
    let remote = (!args.disabled)
        .then(|| args.remote.as_ref().filter(|r| !r.is_empty()))
        .flatten();
    let mut panel = InputPanel::new()
        .key("target-node-panel")
        .label_width("max-content")
        .class("pwt-w-100");
    match remote {
        Some(remote) => panel.add_field(
            tr!("Target Node"),
            PveNodeSelector::new(remote.clone())
                .key(format!("target-node-{remote}"))
                .name("target-node")
                .source_node(args.source_node.clone())
                .autoselect(false)
                .placeholder(tr!("Select target node"))
                .required(true),
        ),
        None => panel.add_field(
            tr!("Target Node"),
            Field::new()
                .key("target-node-disabled")
                .name("target-node")
                .disabled(true)
                .placeholder(tr!("Select target node")),
        ),
    }
    panel.into()
}

fn render_results(
    action: BulkGuestAction,
    rows: &[TaskRow],
    acl: Option<&AclContext>,
    shown_task: &UseStateHandle<Option<RemoteUpid>>,
    on_close: &Callback<()>,
) -> Html {
    let mut list = Column::new().gap(2);
    for row in rows {
        let vms: Vec<String> = row.vms.iter().map(u32::to_string).collect();
        let target = match &row.node {
            Some(node) => format!("{} ({node}): {}", row.remote, vms.join(", ")),
            None => format!("{}: {}", row.remote, vms.join(", ")),
        };
        let status: Html = if let Some(upid) = &row.upid {
            let may_read = acl.is_some_and(|a| crate::tasks::may_read_task(a, upid));
            let blocked = blocked_reason((!may_read).then_some("Resource.Audit"), None);
            let (shown_task, upid) = (shown_task.clone(), upid.clone());
            Tooltip::new(
                Button::new(tr!("Show Log"))
                    .disabled(blocked.is_some())
                    .on_activate(move |_| shown_task.set(Some(upid.clone()))),
            )
            .tip(blocked)
            .into()
        } else {
            let err = row.error.as_deref().unwrap_or_default();
            Tooltip::new(Container::new().class(FontColor::Error).with_child(err))
                .tip(err.to_string())
                .into()
        };
        list.add_child(
            Row::new()
                .class(AlignItems::Center)
                .gap(2)
                .with_child(Container::new().class(Flex::Fill).with_child(target))
                .with_child(status),
        );
    }
    let body = Column::new()
        .padding(3)
        .gap(2)
        .with_child(tr!("Each remote handles its guests in one task."))
        .with_child(list)
        .with_child(Row::new().class(JustifyContent::FlexEnd).with_child(
            Button::new(tr!("Close")).on_activate({
                let on_close = on_close.clone();
                move |_| on_close.emit(())
            }),
        ));
    let task_viewer = shown_task
        .as_ref()
        .filter(|upid| acl.is_some_and(|a| crate::tasks::may_read_task(a, upid)))
        .map(|upid| {
            TaskViewer::new(upid.to_string())
                .base_url(format!("/pve/remotes/{}/tasks", upid.remote()))
                .on_close({
                    let shown_task = shown_task.clone();
                    move |_| shown_task.set(None)
                })
        });
    html! {
        <>
            {Dialog::new(action.title()).width(640).on_close(on_close.clone()).with_child(body)}
            {task_viewer}
        </>
    }
}

#[function_component(PdmBulkActionWindow)]
fn bulk_action_window(props: &BulkActionWindow) -> Html {
    let acl = use_context::<AclContext>();
    let required_priv = required_privilege(props.action);
    let prepared = use_memo(
        (props.action, props.guests.clone(), acl.clone()),
        |(_, guests, acl)| {
            build_guest_items(guests, |remote, vmid| {
                acl.as_ref()
                    .is_some_and(|a| check_guest_privs(a, remote, vmid, required_priv))
            })
        },
    );
    let (items, resource_map) = &*prepared;
    let results = use_state(|| None::<Rc<Vec<TaskRow>>>);
    let shown_task = use_state(|| None::<RemoteUpid>);

    if let Some(rows) = &*results {
        return render_results(
            props.action,
            rows,
            acl.as_ref(),
            &shown_task,
            &props.on_close,
        );
    }

    let render_name = {
        let resource_map = resource_map.clone();
        move |item: &BulkGuestItem| {
            let Some(res) = resource_map.get(&item.key) else {
                return html! { <span title={item.name.clone()}>{&item.name}</span> };
            };
            let lock = res.as_resource_view().lock().map(render_guest_lock);
            render_tree_column(render_status_icon(res).into(), item.name.clone())
                .attribute("title", item.name.clone())
                .with_optional_child(lock)
                .into()
        }
    };
    let render_tags = |item: &BulkGuestItem| {
        render_guest_tags_limited(
            &item.tags,
            DIALOG_TAG_LIMIT,
            DIALOG_TAG_MAX_WIDTH,
            TagCount::Text,
        )
    };
    let (results, on_sent, on_task, on_close, acl) = (
        results.clone(),
        props.on_sent.clone(),
        props.on_task.clone(),
        props.on_close.clone(),
        acl.clone(),
    );
    let window_key = format!(
        "bulk-{:?}-{}-{}",
        props.action,
        props.fixed_remote.as_deref().unwrap_or(""),
        props.source_node.as_deref().unwrap_or("")
    );

    BulkGuestActionWindow::new(
        props.action,
        items.clone(),
        move |submit: BulkGuestSubmit| {
            let (results, on_sent, on_task, on_close, acl) = (
                results.clone(),
                on_sent.clone(),
                on_task.clone(),
                on_close.clone(),
                acl.clone(),
            );
            async move {
                let remotes = guests_by_remote(&submit.guests);
                if remotes.len() == 1 {
                    let (remote, vms) = remotes.into_iter().next().unwrap();
                    let upid = run_remote_action(submit.action, &remote, &vms, &submit.options)
                        .await
                        .map_err(|err| anyhow::Error::msg(crate::error_text(&err)))?;
                    if let Some(cb) = on_sent {
                        cb.emit(());
                    }
                    let may_read = acl
                        .as_ref()
                        .is_some_and(|a| crate::tasks::may_read_task(a, &upid));
                    if let Some(on_task) = on_task.filter(|_| may_read) {
                        on_close.emit(());
                        on_task.emit(upid);
                    } else {
                        results.set(Some(Rc::new(vec![task_row(remote, vms, Ok(upid))])));
                    }
                    return Ok(());
                }
                let options = &submit.options;
                let requests = remotes.into_iter().map(|(remote, vms)| async move {
                    let res = run_remote_action(submit.action, &remote, &vms, options).await;
                    task_row(remote, vms, res.map_err(|err| crate::error_text(&err)))
                });
                let rows = join_all(requests).await;
                let started = rows.iter().any(|row| row.upid.is_some());
                results.set(Some(Rc::new(rows)));
                if let Some(cb) = on_sent.filter(|_| started) {
                    cb.emit(());
                }
                Ok::<(), anyhow::Error>(())
            }
        },
    )
    .key(window_key)
    .show_remote(props.show_remote)
    .show_node(props.show_node)
    .fixed_remote(props.fixed_remote.clone())
    .source_node(props.source_node.clone())
    .target_node_selector(target_node_selector)
    .render_name(render_name)
    .render_tags(render_tags)
    .on_close(props.on_close.clone())
    .into()
}

#[cfg(test)]
mod tests {
    use pdm_api_types::resource::{PveLxcResource, PveQemuResource};

    use super::*;

    fn qemu(remote: &str, node: &str, vmid: u32, template: bool) -> GuestEntry {
        GuestEntry {
            remote: remote.into(),
            resource: Resource::PveQemu(PveQemuResource {
                cpu: 0.0,
                maxcpu: 1.0,
                disk: 0,
                maxdisk: 0,
                ha_state: Some("started".into()),
                id: format!("remote/{remote}/guest/{vmid}"),
                lock: None,
                maxmem: 0,
                mem: 0,
                name: format!("vm-{vmid}"),
                node: node.into(),
                pool: "pool-a".into(),
                status: "stopped".into(),
                tags: vec!["prod".into()],
                template,
                uptime: 0,
                vmid,
            }),
        }
    }

    fn lxc(remote: &str, node: &str, vmid: u32) -> GuestEntry {
        GuestEntry {
            remote: remote.into(),
            resource: Resource::PveLxc(PveLxcResource {
                cpu: 0.0,
                maxcpu: 1.0,
                disk: 0,
                maxdisk: 0,
                ha_state: None,
                id: format!("remote/{remote}/guest/{vmid}"),
                lock: None,
                maxmem: 0,
                mem: 0,
                name: format!("ct-{vmid}"),
                node: node.into(),
                pool: String::new(),
                status: "running".into(),
                tags: Vec::new(),
                template: false,
                uptime: 0,
                vmid,
            }),
        }
    }

    #[test]
    fn required_privilege_for_each_bulk_action() {
        assert_eq!(
            required_privilege(BulkGuestAction::Start),
            PRIV_RESOURCE_POWER_MANAGEMENT
        );
        assert_eq!(
            required_privilege(BulkGuestAction::Shutdown),
            PRIV_RESOURCE_POWER_MANAGEMENT
        );
        assert_eq!(
            required_privilege(BulkGuestAction::Hibernate),
            PRIV_RESOURCE_MANAGE
        );
        assert_eq!(
            required_privilege(BulkGuestAction::Migrate),
            PRIV_RESOURCE_MIGRATE
        );
    }

    #[test]
    fn authorized_guests_keep_their_fields_and_group_by_remote() {
        let guests = [
            qemu("b", "n1", 105, false),
            lxc("a", "n1", 100),
            qemu("a", "n2", 103, true),
            qemu("b", "n1", 101, false),
        ];
        let (items, map) = build_guest_items(&guests, |remote, vmid| (remote, vmid) != ("b", 101));
        assert_eq!((items.len(), map.len()), (3, 3));
        assert_eq!(items[0].remote.as_deref(), Some("b"));
        assert_eq!(items[0].pool.as_deref(), Some("pool-a"));
        assert_eq!(items[0].ha_state.as_deref(), Some("started"));
        assert_eq!(items[0].tags, ["prod"]);
        assert_eq!(
            (items[1].guest_type, items[1].pool.as_deref()),
            (PveGuestType::Lxc, None)
        );
        assert_eq!(
            guests_by_remote(&items),
            BTreeMap::from([("a".into(), vec![100, 103]), ("b".into(), vec![105])])
        );
    }

    #[test]
    fn templates_count_only_for_migration() {
        let guests = [qemu("b", "n1", 105, false), qemu("a", "n2", 103, true)];
        assert_eq!(
            eligible_guest_vmid(&guests[0], BulkGuestAction::Start),
            Some(105)
        );
        assert_eq!(
            eligible_guest_vmid(&guests[1], BulkGuestAction::Start),
            None
        );
        assert_eq!(
            eligible_guest_vmid(&guests[1], BulkGuestAction::Migrate),
            Some(103)
        );
        assert!(any_authorized_guest(
            &guests,
            BulkGuestAction::Start,
            |remote, vmid| { (remote, vmid) == ("b", 105) }
        ));
        assert!(!any_authorized_guest(
            &guests,
            BulkGuestAction::Start,
            |remote, vmid| { (remote, vmid) == ("c", 999) }
        ));
    }

    #[test]
    fn a_node_is_not_an_eligible_guest() {
        let non_guest = [GuestEntry {
            remote: "a".into(),
            resource: Resource::PveNode(pdm_api_types::resource::PveNodeResource {
                cgroup_mode: 0,
                cpu: 0.0,
                maxcpu: 1.0,
                id: "remote/a/node/n1".into(),
                maxmem: 0,
                mem: 0,
                node: "n1".into(),
                uptime: 0,
                status: "online".into(),
                level: String::new(),
                ha_state: None,
            }),
        }];
        assert_eq!(
            eligible_guest_vmid(&non_guest[0], BulkGuestAction::Start),
            None
        );
        assert!(!any_authorized_guest(
            &non_guest,
            BulkGuestAction::Start,
            |_, _| true
        ));

        assert_eq!(
            bulk_action_disabled_reason_with(
                &non_guest,
                BulkGuestAction::Start,
                None,
                |_, _, _| true
            )
            .as_deref(),
            Some("No guests available")
        );
    }

    #[test]
    fn templates_without_a_power_action_are_not_reported_as_missing_a_privilege() {
        let templates_only = [qemu("a", "n1", 900, true)];
        assert_eq!(
            bulk_action_disabled_reason_with(
                &templates_only,
                BulkGuestAction::Start,
                None,
                |_, _, _| true,
            )
            .as_deref(),
            Some("No guests available")
        );
        assert_eq!(
            bulk_action_disabled_reason_with(
                &templates_only,
                BulkGuestAction::Hibernate,
                None,
                |_, _, _| false,
            )
            .as_deref(),
            Some("No guests available")
        );
        assert_eq!(
            bulk_action_disabled_reason_with(
                &templates_only,
                BulkGuestAction::Migrate,
                None,
                |_, _, _| false,
            )
            .as_deref(),
            Some("Requires the Resource.Migrate privilege")
        );
    }

    #[test]
    fn missing_privilege_precedes_migration_constraints() {
        let guests = [lxc("a", "n1", 100)];
        for (action, expected) in [
            (
                BulkGuestAction::Start,
                "Requires the Resource.PowerManagement privilege",
            ),
            (
                BulkGuestAction::Shutdown,
                "Requires the Resource.PowerManagement privilege",
            ),
            (
                BulkGuestAction::Hibernate,
                "Requires the Resource.Manage privilege",
            ),
        ] {
            assert_eq!(
                bulk_action_disabled_reason_with(&guests, action, None, |_, _, _| false).as_deref(),
                Some(expected)
            );
        }
        assert_eq!(
            bulk_action_disabled_reason_with(
                &guests,
                BulkGuestAction::Migrate,
                Some("Migration requires at least two nodes"),
                |_, _, _| false,
            )
            .as_deref(),
            Some("Requires the Resource.Migrate privilege")
        );
        assert_eq!(
            bulk_action_disabled_reason_with(
                &guests,
                BulkGuestAction::Migrate,
                Some("Migration requires at least two nodes"),
                |_, _, _| true,
            )
            .as_deref(),
            Some("Migration requires at least two nodes")
        );
        assert_eq!(
            bulk_action_disabled_reason_with(&guests, BulkGuestAction::Start, None, |_, _, _| {
                true
            }),
            None
        );
    }

    #[test]
    fn remote_task_and_error_rows() {
        let upid: RemoteUpid = "pve:a!UPID:n1:00039E4D:002638B8:67B4A9D1:startall::root@pam:"
            .parse()
            .unwrap();
        let ok = task_row("a".into(), vec![100, 101], Ok(upid.clone()));
        assert_eq!(
            (
                ok.remote.as_str(),
                ok.node.as_deref(),
                ok.vms.as_slice(),
                ok.upid.as_ref(),
                ok.error.as_deref()
            ),
            ("a", Some("n1"), &[100, 101][..], Some(&upid), None)
        );
        let err = task_row("b".into(), vec![103], Err("unreachable".into()));
        assert_eq!(
            (
                err.remote.as_str(),
                err.node.as_deref(),
                err.vms.as_slice(),
                err.upid.as_ref(),
                err.error.as_deref()
            ),
            ("b", None, &[103][..], None, Some("unreachable"))
        );
    }
}
