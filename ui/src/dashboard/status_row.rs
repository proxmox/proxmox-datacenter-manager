use anyhow::Error;
use gloo_timers::callback::Interval;
use yew::html::{IntoEventCallback, IntoPropValue};
use yew::{Component, Properties};
use yew_router::AnyRoute;
use yew_router::prelude::RouterScopeExt;

use pwt::prelude::*;
use pwt::{AsyncPool, css};
use pwt::{
    css::AlignItems,
    widget::{ActionIcon, Container, Row, Tooltip, menu::MenuButton},
};
use pwt_macros::{builder, widget};

use proxmox_subscription::SubscriptionStatus;
use proxmox_yew_comp::subscription_icon;
use proxmox_yew_comp::utils::render_epoch;

use pdm_api_types::subscription::PdmSubscriptionInfo;

use crate::LoadResult;
use crate::dashboard::view::{EditingMessage, LayoutEditState};
use crate::pve::action_tooltip;
use proxmox_yew_comp::{BulkGuestAction, bulk_guest_action_menu};

#[widget(comp=PdmDashboardStatusRow)]
#[derive(Properties, PartialEq, Clone)]
#[builder]
pub struct DashboardStatusRow {
    last_refresh: Option<f64>,
    reload_interval_s: u32,

    on_reload: Callback<bool>,

    on_settings_click: Callback<()>,

    #[builder]
    #[prop_or_default]
    /// Load the Datacenter Manager subscription status and show a notice if it is not active.
    subscription_notice: bool,

    #[builder(IntoPropValue, into_prop_value)]
    #[prop_or_default]
    /// If set, shows the edit/finish/cancel buttons of the layout editor for this state.
    layout_edit: Option<LayoutEditState>,

    #[builder(IntoPropValue, into_prop_value)]
    #[prop_or_default]
    /// Why the user may not edit the layout, shown on the disabled edit button.
    layout_edit_blocked: Option<String>,

    #[builder_cb(IntoEventCallback, into_event_callback, EditingMessage)]
    #[prop_or_default]
    /// Called when one of the layout editor buttons is clicked.
    on_edit: Option<Callback<EditingMessage>>,

    #[builder_cb(IntoEventCallback, into_event_callback, BulkGuestAction)]
    #[prop_or_default]
    /// If set, shows the "Bulk Actions" menu button and calls this callback with the chosen action.
    on_bulk_action: Option<Callback<BulkGuestAction>>,

    #[builder(IntoPropValue, into_prop_value)]
    #[prop_or_default]
    /// Why the "Bulk Actions" menu button is disabled, if at all.
    bulk_actions_disabled: Option<String>,

    #[builder(IntoPropValue, into_prop_value)]
    #[prop_or_default]
    /// Why management actions inside the "Bulk Actions" menu are disabled, if at all.
    bulk_manage_disabled: Option<String>,

    #[builder(IntoPropValue, into_prop_value)]
    #[prop_or_default]
    /// Why "Bulk Migrate" inside the "Bulk Actions" menu is disabled, if at all.
    bulk_migrate_disabled: Option<String>,
}

impl DashboardStatusRow {
    pub fn new(
        last_refresh: Option<f64>,
        reload_interval_s: u32,
        on_reload: impl Into<Callback<bool>>,
        on_settings_click: impl Into<Callback<()>>,
    ) -> Self {
        yew::props!(Self {
            last_refresh,
            reload_interval_s,
            on_reload: on_reload.into(),
            on_settings_click: on_settings_click.into(),
        })
    }
}

pub enum Msg {
    /// The bool denotes if the reload comes from the click or the timer.
    Reload(bool),
    SubscriptionInfoLoaded(Result<PdmSubscriptionInfo, Error>),
    Edit(EditingMessage),
}

#[doc(hidden)]
pub struct PdmDashboardStatusRow {
    _interval: Interval,
    loading: bool,

    async_pool: AsyncPool,
    subscription_info: LoadResult<PdmSubscriptionInfo, Error>,
    subscription_loading: bool,
}

impl PdmDashboardStatusRow {
    fn create_interval(ctx: &yew::Context<Self>) -> Interval {
        let link = ctx.link().clone();
        let _interval = Interval::new(
            ctx.props().reload_interval_s.saturating_mul(1000),
            move || {
                link.send_message(Msg::Reload(false));
            },
        );

        _interval
    }

    fn load_subscription(&mut self, ctx: &yew::Context<Self>) {
        if !ctx.props().subscription_notice {
            return;
        }
        // do not pile up requests when one takes longer than the reload interval
        if self.subscription_loading {
            return;
        }
        self.subscription_loading = true;
        self.async_pool.send_future(ctx.link().clone(), async move {
            let res = proxmox_yew_comp::http_get("/nodes/localhost/subscription", None).await;
            Msg::SubscriptionInfoLoaded(res)
        });
    }
}

impl Component for PdmDashboardStatusRow {
    type Message = Msg;
    type Properties = DashboardStatusRow;

    fn create(ctx: &yew::Context<Self>) -> Self {
        let mut this = Self {
            _interval: Self::create_interval(ctx),
            loading: false,
            async_pool: AsyncPool::new(),
            subscription_info: LoadResult::new(),
            subscription_loading: false,
        };
        this.load_subscription(ctx);
        this
    }

    fn update(&mut self, ctx: &Context<Self>, msg: Self::Message) -> bool {
        let props = ctx.props();
        match msg {
            Msg::Reload(clicked) => {
                props.on_reload.emit(clicked);
                self.load_subscription(ctx);
                self.loading = true;
                true
            }
            Msg::Edit(editing) => {
                if let Some(on_edit) = &props.on_edit {
                    on_edit.emit(editing);
                }
                false
            }
            Msg::SubscriptionInfoLoaded(res) => {
                self.subscription_loading = false;
                self.subscription_info.update(res);
                true
            }
        }
    }

    fn changed(&mut self, ctx: &Context<Self>, old_props: &Self::Properties) -> bool {
        let props = ctx.props();
        // count the interval from the last refresh, other re-renders must not postpone the next one
        if props.reload_interval_s != old_props.reload_interval_s
            || props.last_refresh != old_props.last_refresh
        {
            self._interval = Self::create_interval(ctx);
        }
        let new_refresh = props.last_refresh;
        if new_refresh.is_some() && old_props.last_refresh != new_refresh {
            self.loading = false;
        }
        true
    }

    fn view(&self, ctx: &yew::Context<Self>) -> yew::Html {
        let props = ctx.props();
        let is_loading = props.last_refresh.is_none()
            || self.loading
            || (props.subscription_notice && !self.subscription_info.has_data());
        let on_settings_click = props.on_settings_click.clone();
        Row::new()
            .gap(1)
            .class(AlignItems::Center)
            .with_child(
                Tooltip::new(
                    ActionIcon::new(if is_loading {
                        "fa fa-refresh fa-spin"
                    } else {
                        "fa fa-refresh"
                    })
                    .tabindex(0)
                    .disabled(is_loading)
                    .on_activate(ctx.link().callback(|_| Msg::Reload(true))),
                )
                .tip(tr!("Refresh now")),
            )
            .with_child(Container::new().with_child(match ctx.props().last_refresh {
                Some(last_refresh) => {
                    let date = render_epoch(last_refresh as i64);
                    tr!("Last refresh: {0}", date)
                }
                None => tr!("Now refreshing"),
            }))
            .with_flex_spacer()
            .with_optional_child(if props.subscription_notice {
                create_subscription_notice(&self.subscription_info).map(|element| {
                    element.class("pwt-pointer").onclick({
                        let link = ctx.link().clone();
                        move |_| {
                            if let Some(nav) = link.navigator() {
                                nav.push(&AnyRoute::new("/subscription"));
                            }
                        }
                    })
                })
            } else {
                None
            })
            .with_flex_spacer()
            .with_optional_child(props.on_bulk_action.as_ref().and_then(|on_bulk_action| {
                (props.layout_edit != Some(LayoutEditState::Editing)).then(|| {
                    let manage_disabled = props.bulk_manage_disabled.clone();
                    let migrate_disabled = props.bulk_migrate_disabled.clone();
                    let button = MenuButton::new(tr!("Bulk Actions"))
                        .icon_class("fa fa-ellipsis-v")
                        .disabled(props.bulk_actions_disabled.is_some())
                        .menu(bulk_guest_action_menu(
                            on_bulk_action.clone(),
                            move |action| match action {
                                BulkGuestAction::Migrate => migrate_disabled.clone(),
                                BulkGuestAction::Start
                                | BulkGuestAction::Shutdown
                                | BulkGuestAction::Hibernate => manage_disabled.clone(),
                            },
                        ));
                    // a tooltip would cover the opened menu, so only the disabled button gets one
                    match &props.bulk_actions_disabled {
                        Some(reason) => Tooltip::new(button).tip(reason.clone()).into(),
                        None => Html::from(button),
                    }
                })
            }))
            .with_optional_child(props.layout_edit.and_then(|state| {
                (state != LayoutEditState::Editing).then_some({
                    let blocked = props.layout_edit_blocked.clone();
                    action_tooltip(
                        ActionIcon::new("fa fa-pencil")
                            .tabindex(0)
                            // a previous edit is still being loaded or saved
                            .disabled(state != LayoutEditState::Idle || blocked.is_some())
                            .on_activate({
                                ctx.link()
                                    .callback(move |_| Msg::Edit(EditingMessage::Start))
                            }),
                        tr!("Edit"),
                        blocked,
                    )
                })
            }))
            .with_optional_child(props.layout_edit.and_then(|state| {
                (state == LayoutEditState::Editing).then_some({
                    Tooltip::new(
                        ActionIcon::new("fa fa-check")
                            .class(css::ColorScheme::Success)
                            .tabindex(0)
                            .on_activate({
                                ctx.link()
                                    .callback(move |_| Msg::Edit(EditingMessage::Finish))
                            }),
                    )
                    .tip(tr!("Finish Editing"))
                })
            }))
            .with_optional_child(props.layout_edit.and_then(|state| {
                (state == LayoutEditState::Editing).then_some({
                    Tooltip::new(
                        ActionIcon::new("fa fa-times")
                            .class(css::ColorScheme::Error)
                            .tabindex(0)
                            .on_activate({
                                ctx.link()
                                    .callback(move |_| Msg::Edit(EditingMessage::Cancel))
                            }),
                    )
                    .tip(tr!("Cancel Editing"))
                })
            }))
            .with_child(
                Tooltip::new(
                    ActionIcon::new("fa fa-cogs")
                        .tabindex(0)
                        .on_activate(move |_| on_settings_click.emit(())),
                )
                .tip(tr!("Dashboard Settings")),
            )
            .into()
    }
}

fn create_subscription_notice(
    subscriptions: &LoadResult<PdmSubscriptionInfo, Error>,
) -> Option<Tooltip> {
    if !subscriptions.has_data() {
        return None;
    }
    let mut tooltip = None;
    if let Some(subscriptions) = &subscriptions.data {
        if subscriptions.statistics.total_nodes == 0 {
            return None;
        } else if let SubscriptionStatus::Active = subscriptions.info.status {
            return None;
        }
    } else if let Some(err) = &subscriptions.error {
        tooltip = Some(crate::error_text(err))
    }
    // only get here if there are remotes and PDM-subscription failed.
    let text = tr!(
        "Too many remote nodes without basic or higher subscriptions! No access to Enterprise-Repository or Enterprise Support."
    );
    let icon = subscription_icon(&SubscriptionStatus::NotFound.to_string());

    Some(
        Tooltip::new(
            Row::new()
                .padding_x(2)
                .gap(2)
                .class(css::AlignItems::Center)
                .with_child(icon.large())
                .with_child(Container::new().with_child(text)),
        )
        .tip(tooltip),
    )
}
