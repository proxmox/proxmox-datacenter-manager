use std::rc::Rc;

use anyhow::Error;
use gloo_timers::callback::Interval;
use pwt::css::ColorScheme;
use serde::Deserialize;

use pwt::AsyncAbortGuard;
use pwt::prelude::*;
use pwt::widget::menu::{Menu, MenuButton, MenuEntry, MenuEvent, MenuItem};
use yew::html::{IntoEventCallback, IntoPropValue};
use yew::virtual_dom::{VComp, VNode};

use pwt::state::{Loader, Theme, ThemeObserver};
use pwt::widget::{Button, Container, Fa, Row, ThemeModeSelector, Tooltip};

use proxmox_yew_comp::RunningTasksButton;
use proxmox_yew_comp::utils::set_location_href;
use proxmox_yew_comp::{LanguageDialog, TaskViewer, ThemeDialog, http_get};

use pwt_macros::builder;

use pbs_api_types::TaskListItem;
use pdm_api_types::RemoteUpid;

use crate::tasks::format_optional_remote_upid;
use crate::widget::SearchBox;

mod change_password;

#[derive(Deserialize)]
pub struct VersionInfo {
    version: String,
    release: String,
    #[serde(rename = "ui-version")]
    ui_version: Option<String>,
}

async fn load_version() -> Result<VersionInfo, Error> {
    http_get("/version", None).await
}

fn ui_version_changed(loaded: Option<&str>, installed: Option<&str>) -> bool {
    match (loaded, installed) {
        (None | Some(""), _) | (_, None | Some("")) => false,
        (Some(loaded), Some(installed)) => loaded != installed,
    }
}

fn reload_notice() -> Tooltip {
    Tooltip::new(
        Row::new()
            .class("pwt-align-items-center")
            .gap(1)
            .with_child(Fa::new("info-circle").class("pwt-color-primary"))
            .with_child(tr!("New version"))
            .with_child(Button::new(tr!("Reload UI")).on_activate(|_| {
                let _ = gloo_utils::window().location().reload();
            })),
    )
    .tip(tr!(
        "A new version of the web interface was installed. Reload the page to use it."
    ))
}

#[derive(Clone, PartialEq, Properties)]
#[builder]
pub struct TopNavBar {
    running_tasks: Loader<Vec<TaskListItem>>,

    #[builder_cb(IntoEventCallback, into_event_callback, ())]
    #[prop_or_default]
    pub on_logout: Option<Callback<()>>,
    #[builder(IntoPropValue, into_prop_value)]
    #[prop_or_default]
    pub username: Option<String>,
}

impl TopNavBar {
    pub fn new(running_tasks: Loader<Vec<TaskListItem>>) -> Self {
        yew::props!(Self { running_tasks })
    }
}

#[derive(Clone)]
pub enum ViewState {
    LanguageDialog,
    ThemeDialog,
    ChangePassword,
    OpenTask((String, Option<i64>)),
}

pub enum Msg {
    ThemeChanged((Theme, /* dark_mode */ bool)),
    Load,
    LoadResult(Result<VersionInfo, Error>),
    ChangeView(Option<ViewState>),
}

pub struct PdmTopNavBar {
    _theme_observer: ThemeObserver,
    dark_mode: bool,
    version: Option<String>,
    show_reload_notice: bool,
    version_poll: Option<Interval>,
    view_state: Option<ViewState>,
    abort_guard: Option<AsyncAbortGuard>,
}

impl PdmTopNavBar {
    fn poll_version(ctx: &Context<Self>) -> Option<Interval> {
        ctx.props().username.as_ref()?;
        let link = ctx.link().clone();
        link.send_message(Msg::Load);
        Some(Interval::new(2 * 60 * 1000, move || {
            link.send_message(Msg::Load)
        }))
    }
}

impl Component for PdmTopNavBar {
    type Message = Msg;
    type Properties = TopNavBar;

    fn create(ctx: &Context<Self>) -> Self {
        let _theme_observer = ThemeObserver::new(ctx.link().callback(Msg::ThemeChanged));
        let dark_mode = _theme_observer.dark_mode();

        Self {
            _theme_observer,
            dark_mode,
            version: None,
            show_reload_notice: false,
            version_poll: Self::poll_version(ctx),
            view_state: None,
            abort_guard: None,
        }
    }

    fn changed(&mut self, ctx: &Context<Self>, old_props: &Self::Properties) -> bool {
        let props = ctx.props();
        if props.username != old_props.username {
            self.abort_guard = None;
            self.version = None;
            self.show_reload_notice = false;
            self.version_poll = Self::poll_version(ctx);
        }
        true
    }

    fn update(&mut self, ctx: &Context<Self>, msg: Self::Message) -> bool {
        match msg {
            Msg::ChangeView(view_state) => {
                self.view_state = view_state;
                true
            }
            Msg::ThemeChanged((_theme, dark_mode)) => {
                self.dark_mode = dark_mode;
                true
            }
            Msg::Load if ctx.props().username.is_some() => {
                let link = ctx.link().clone();
                self.abort_guard.replace(AsyncAbortGuard::spawn(async move {
                    link.send_message(Msg::LoadResult(load_version().await))
                }));
                false
            }
            Msg::LoadResult(Ok(info)) if ctx.props().username.is_some() => {
                let loaded = crate::SERVER_CONFIG
                    .as_ref()
                    .and_then(|cfg| cfg.ui_version.as_deref());
                let show_notice = ui_version_changed(loaded, info.ui_version.as_deref());
                let changed = self.version.is_none() || self.show_reload_notice != show_notice;
                self.version
                    .get_or_insert_with(|| format!("{}.{}", info.version, info.release));
                self.show_reload_notice = show_notice;
                changed
            }
            Msg::LoadResult(Err(err)) if ctx.props().username.is_some() => {
                log::warn!("load version info failed: {err}");
                false
            }
            Msg::Load | Msg::LoadResult(_) => false,
        }
    }

    fn view(&self, ctx: &Context<Self>) -> Html {
        let props = ctx.props();

        let on_logout = props
            .on_logout
            .clone()
            .map(|cb| Callback::from(move |_event: MenuEvent| cb.emit(())));

        let password_item: Option<MenuEntry> = props
            .username
            .as_deref()
            .filter(|userid| change_password::can_change_password(userid))
            .map(|_| {
                MenuItem::new(tr!("Change Password"))
                    .icon_class("fa fa-key")
                    .on_select(
                        ctx.link()
                            .callback(|_| Msg::ChangeView(Some(ViewState::ChangePassword))),
                    )
                    .into()
            });

        let menu = Menu::new()
            // FIXME: implement
            //.with_item(MenuItem::new(tr!("My Settings")).icon_class("fa fa-gear"))
            .with_item(
                MenuItem::new(tr!("Language"))
                    .icon_class("fa fa-language")
                    .on_select(
                        ctx.link()
                            .callback(|_| Msg::ChangeView(Some(ViewState::LanguageDialog))),
                    ),
            )
            .with_item(
                MenuItem::new(tr!("Theme"))
                    .icon_class("fa fa-desktop")
                    .on_select(
                        ctx.link()
                            .callback(|_| Msg::ChangeView(Some(ViewState::ThemeDialog))),
                    ),
            )
            .items(password_item)
            .with_item(MenuEntry::Separator)
            .with_item(
                MenuItem::new(tr!("Logout"))
                    .icon_class("fa fa-sign-out")
                    .on_select(on_logout),
            );

        let mut button_group = Row::new()
            .class("pwt-align-items-center")
            .gap(2)
            .with_child(ThemeModeSelector::new().class("pwt-scheme-neutral-alt"))
            // FIXME: implement
            //.with_child(HelpButton::new().class("pwt-scheme-neutral"))
            .with_child(
                Tooltip::new(
                    Button::new(tr!("Documentation"))
                        .icon_class("fa fa-book")
                        .class(ColorScheme::Neutral)
                        .on_activate(|_| {
                            let _ = gloo_utils::window()
                                .open_with_url_and_target("docs/index.html", "_blank");
                        }),
                )
                .tip(tr!("Open the documentation in a new tab.")),
            );

        button_group.add_optional_child(props.username.is_some().then(|| {
            RunningTasksButton::new(props.running_tasks.clone())
                .on_show_task(
                    ctx.link()
                        .callback(|info| Msg::ChangeView(Some(ViewState::OpenTask(info)))),
                )
                .buttons(vec![
                    Button::new(tr!("Show Local Tasks"))
                        .class(ColorScheme::Primary)
                        .on_activate(move |_| {
                            set_location_href("#/administration/tasks");
                        }),
                    Button::new(tr!("Show Remote Tasks"))
                        .class(ColorScheme::Primary)
                        .on_activate(move |_| {
                            set_location_href("#/remotes/tasks");
                        }),
                ])
                .render(|item: &TaskListItem| format_optional_remote_upid(&item.upid, true).into())
        }));

        button_group.add_optional_child(props.username.as_ref().map(|username| {
            MenuButton::new(username.clone())
                .icon_class("fa fa-user")
                .show_arrow(true)
                .class(ColorScheme::Tertiary)
                .menu(menu)
        }));

        let dialog: Option<Html> = self.view_state.as_ref().map(|view_state| match view_state {
            ViewState::LanguageDialog => LanguageDialog::new()
                .on_close(ctx.link().callback(|_| Msg::ChangeView(None)))
                .into(),
            ViewState::ThemeDialog => ThemeDialog::new()
                .on_close(ctx.link().callback(|_| Msg::ChangeView(None)))
                .into(),
            ViewState::ChangePassword => match &props.username {
                Some(userid) => change_password::change_password_dialog(userid.clone())
                    .on_done(ctx.link().callback(|_| Msg::ChangeView(None)))
                    .into(),
                None => html! {},
            },
            ViewState::OpenTask((task_id, _endtime)) => {
                let base_url = task_id
                    .parse::<RemoteUpid>()
                    .ok()
                    .map(|upid| format!("/{}/remotes/{}/tasks", upid.remote_type(), upid.remote()));
                TaskViewer::new(task_id)
                    .base_url(base_url.unwrap_or("/nodes/localhost/tasks".to_string()))
                    .on_close(ctx.link().callback(|_| Msg::ChangeView(None)))
                    .into()
            }
        });

        let src = if self.dark_mode {
            "/images/proxmox_logo_white.svg"
        } else {
            "/images/proxmox_logo.svg"
        };

        Row::new()
            .attribute("role", "banner")
            .attribute("aria-label", "Datacenter Manager")
            //.class("pwt-bg-color-tertiary-container")
            .class("pwt-bg-color-neutral-alt")
            .class("pwt-justify-content-space-between pwt-align-items-center")
            .class("pwt-border-bottom")
            .padding(2)
            .gap(1)
            .with_child(html! {
                <a class="pdm-top-nav-logo" href="https://www.proxmox.com" target="_blank">
                    <img {src} height="30" alt="Proxmox logo"/>
                </a>
            })
            .with_child({
                let text = if let Some(version) = &self.version {
                    format!("Datacenter Manager {version}")
                } else {
                    "Datacenter Manager".into()
                };
                Row::new()
                    .class("pwt-align-items-center pwt-white-space-nowrap")
                    .gap(if self.show_reload_notice { 2 } else { 0 })
                    .padding_x(2)
                    .with_child(
                        Container::from_tag("span")
                            .class("pwt-font-title-medium")
                            .with_child(text),
                    )
                    .with_child(
                        Container::new()
                            .attribute("role", "status")
                            .with_optional_child(self.show_reload_notice.then(reload_notice)),
                    )
            })
            .with_flex_spacer()
            .with_optional_child(props.username.is_some().then(SearchBox::new))
            .with_flex_spacer()
            .with_child(button_group)
            .with_optional_child(dialog)
            .into()
    }
}

impl From<TopNavBar> for VNode {
    fn from(val: TopNavBar) -> Self {
        let comp = VComp::new::<PdmTopNavBar>(Rc::new(val), None);
        VNode::from(comp)
    }
}

#[cfg(test)]
mod tests {
    use super::ui_version_changed;

    #[test]
    fn reload_only_for_different_known_versions() {
        let loaded = Some("1.1.9-1");
        assert!(!ui_version_changed(loaded, loaded));
        assert!(ui_version_changed(loaded, Some("1.1.9-2")));
        for unknown in [None, Some("")] {
            assert!(!ui_version_changed(loaded, unknown));
            assert!(!ui_version_changed(unknown, loaded));
            assert!(!ui_version_changed(unknown, unknown));
        }
    }
}
