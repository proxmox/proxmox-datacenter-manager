use anyhow::Error;
use gloo_timers::callback::Timeout;
use serde_json::json;
use wasm_bindgen::JsCast;
use web_sys::HtmlElement;

use yew::prelude::*;

use pwt::AsyncPool;
use pwt::prelude::*;
use pwt::props::RenderFn;
use pwt::state::{Loader, PersistentState, SharedStateObserver};
use pwt::widget::{Column, DesktopApp, Dialog, Mask};

use pbs_api_types::TaskListItem;
use proxmox_login::Authentication;
use proxmox_yew_comp::utils::init_task_descr_table_base;
use proxmox_yew_comp::{
    AuthObserver, LoginPanel, authentication_from_cookie, http_get, register_auth_observer,
};

//use pbs::MainMenu;
use pdm_api_types::remotes::Remote;
use pdm_api_types::views::ViewConfig;
use pdm_ui::{
    MainMenu, PermissionNotice, PermissionProvider, RemoteList, RemoteListCacheEntry,
    SearchProvider, TopNavBar, ViewListContext, check_pdm_subscription, pdm_subscription_alert,
};

type MsgRemoteList = Result<Vec<Remote>, Error>;
type MsgViewList = Result<Vec<String>, Error>;

enum Msg {
    ConfirmSubscription,
    ShowSubscriptionAlert,
    Login(Authentication),
    // SaveFingerprint(String), FIXME
    Logout,
    TaskChanged,
    RemoteList(MsgRemoteList),
    ViewList(MsgViewList),
    UpdateViewList,
}

struct DatacenterManagerApp {
    _auth_observer: AuthObserver,
    login_info: Option<Authentication>,
    session_generation: u64,
    subscription_confirmed: bool,
    show_subscription_alert: Option<bool>,
    running_tasks: Loader<Vec<TaskListItem>>,
    running_tasks_timeout: Option<Timeout>,
    remote_list: RemoteList,
    remote_list_cache: PersistentState<Vec<RemoteListCacheEntry>>,
    remote_list_error: Option<String>,
    remote_list_timeout: Option<Timeout>,
    search_provider: SearchProvider,

    view_list: Vec<String>,
    view_list_context: ViewListContext,
    _view_list_observer: SharedStateObserver<usize>,

    async_pool: AsyncPool,
}

/*
async fn get_fingerprint() -> Option<Msg> {
    http_get("/nodes/localhost/status", None)
        .await
        .ok()
        .map(|data: NodeStatus| Msg::SaveFingerprint(data.info.fingerprint))
}
*/
impl DatacenterManagerApp {
    fn on_login(&mut self, ctx: &Context<Self>, fresh_login: bool) {
        if let Some(info) = &self.login_info {
            self.running_tasks.load();
            if fresh_login {
                if self.subscription_confirmed {
                    ctx.link().send_message(Msg::ConfirmSubscription);
                } else {
                    self.async_pool.send_future(ctx.link().clone(), async move {
                        let is_active = check_pdm_subscription().await;

                        if !is_active {
                            Msg::ShowSubscriptionAlert
                        } else {
                            Msg::ConfirmSubscription
                        }
                    });
                }
            } else {
                ctx.link().send_message(Msg::ConfirmSubscription);
                proxmox_yew_comp::http_set_auth(info.clone());
            }
            //ctx.link().send_future_batch(get_fingerprint());
            //
            self.remote_list_timeout = self.poll_remote_list(ctx, true);
            self.update_views(ctx);
        }
    }

    fn update_views(&mut self, ctx: &Context<Self>) {
        self.async_pool.send_future(ctx.link().clone(), async move {
            let res = http_get("/config/views", None)
                .await
                .map(|list: Vec<ViewConfig>| {
                    let mut list: Vec<_> = list.into_iter().map(|config| config.id).collect();
                    list.sort();
                    list
                });

            Msg::ViewList(res)
        });
    }

    fn update_remotes(&mut self, ctx: &Context<Self>, result: MsgRemoteList) -> bool {
        self.remote_list_timeout = self.poll_remote_list(ctx, false);
        let mut changed = false;
        match result {
            Err(err) => {
                if self.remote_list_error.is_none() {
                    self.remote_list_error = Some(err.to_string());
                    changed = true;
                }
                // do not touch remote_list data
            }
            Ok(list) => {
                if self.remote_list_error.is_some() {
                    self.remote_list_error = None;
                    changed = true;
                }
                // the menu lists the disabled remotes too, the shared list only the enabled ones
                let remote_list_cache: Vec<RemoteListCacheEntry> = list
                    .iter()
                    .map(|item| RemoteListCacheEntry {
                        id: item.id.clone(),
                        ty: item.ty,
                        disabled: item.is_disabled(),
                    })
                    .collect();

                let list = RemoteList::from(list);
                if self.remote_list != list {
                    self.remote_list = list;
                    changed = true;
                }

                if *self.remote_list_cache != remote_list_cache {
                    self.remote_list_cache.update(remote_list_cache);
                    changed = true;
                }
            }
        }
        changed
    }

    fn poll_remote_list(&self, ctx: &Context<Self>, first: bool) -> Option<Timeout> {
        let link = ctx.link().clone();
        let async_pool = self.async_pool.clone();
        let timeout = Timeout::new(if first { 0 } else { 5_000 }, move || {
            async_pool.send_future(link, async move {
                Msg::RemoteList(Self::get_remote_list().await)
            })
        });
        Some(timeout)
    }

    async fn get_remote_list() -> Result<Vec<Remote>, Error> {
        let mut list = pdm_ui::pdm_client().list_remotes(None).await?;
        list.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(list)
    }
}

impl Component for DatacenterManagerApp {
    type Message = Msg;
    type Properties = ();

    fn create(ctx: &Context<Self>) -> Self {
        let _auth_observer = register_auth_observer(ctx.link().callback(|_| {
            log::info!("AUTH OBSERVER - AUTH FAILED");
            Msg::Logout
        }));

        let running_tasks = Loader::new()
            .on_change(ctx.link().callback(|_| Msg::TaskChanged))
            .loader((
                |url: AttrValue| async move {
                    // TODO replace with pdm client call
                    let params = Some(json!({
                        "limit": 100,
                        "running": true,
                    }));
                    let mut res: Vec<TaskListItem> =
                        http_get(url.to_string(), params.clone()).await?;

                    let res2: Vec<_> = http_get("/remotes/tasks/list", params).await?;
                    res.extend_from_slice(&res2);

                    Ok(res.into_iter().take(100).collect())
                },
                "/nodes/localhost/tasks",
            ));

        let login_info = authentication_from_cookie(&proxmox_yew_comp::ExistingProduct::PDM);

        let view_list_context = ViewListContext::new();
        let _view_list_observer =
            view_list_context.add_listener(ctx.link().callback(|_| Msg::UpdateViewList));

        let mut this = Self {
            _auth_observer,
            login_info,
            session_generation: 0,
            subscription_confirmed: false,
            show_subscription_alert: None,
            running_tasks,
            running_tasks_timeout: None,
            remote_list: Vec::new().into(),
            remote_list_cache: PersistentState::new("PdmRemoteListCache"),
            remote_list_error: None,
            remote_list_timeout: None,
            search_provider: SearchProvider::new(),
            view_list: Vec::new(),
            view_list_context,
            _view_list_observer,
            async_pool: AsyncPool::new(),
        };

        this.on_login(ctx, false);
        this
    }

    fn update(&mut self, ctx: &Context<Self>, msg: Self::Message) -> bool {
        match msg {
            Msg::ConfirmSubscription => {
                self.subscription_confirmed = true;
                self.show_subscription_alert = Some(false);
                true
            }
            Msg::ShowSubscriptionAlert => {
                self.subscription_confirmed = false;
                self.show_subscription_alert = Some(true);
                true
            }
            Msg::Logout => {
                //log::info!("CLEAR COOKIE");
                // this will drop the pool and abort all current requests
                self.async_pool = AsyncPool::new();
                self.running_tasks.abort();
                self.remote_list_timeout = None;
                proxmox_yew_comp::http_clear_auth();
                self.login_info = None;
                self.running_tasks_timeout = None;
                self.show_subscription_alert = None;
                self.remote_list = Vec::new().into();
                self.remote_list_cache.update(Vec::new());
                self.remote_list_error = None;
                self.view_list.clear();
                for state_id in [
                    "SystemConfigurationState",
                    "AccessControlState",
                    "ServerAdministrationState",
                    "RemotesPanelState",
                    "CertificatesState",
                    "EvpnPanelState",
                ] {
                    pwt::state::delete_state(&pwt::props::StorageLocation::session(state_id));
                }
                true
            }
            Msg::Login(info) => {
                //log::info!("LOGIN");
                self.session_generation += 1;
                self.login_info = Some(info);
                self.on_login(ctx, true);
                true
            }
            Msg::TaskChanged => {
                if self.login_info.is_some() {
                    let running_tasks = self.running_tasks.clone();
                    self.running_tasks_timeout = Some(Timeout::new(3000, move || {
                        running_tasks.load();
                    }));
                }
                false
            } /*
            Msg::SaveFingerprint(fp) => {
            PersistentState::<String>::with_location(
            "fingerprint",
            pwt::state::StorageLocation::Session,
            )
            .update(fp);
            false
            }
             */
            Msg::RemoteList(remotes) => {
                if self.login_info.is_some() {
                    return self.update_remotes(ctx, remotes);
                }
                false
            }
            Msg::ViewList(views) => {
                self.view_list = views.ok().unwrap_or_default();
                true
            }
            Msg::UpdateViewList => {
                self.update_views(ctx);
                false
            }
        }
    }

    fn view(&self, ctx: &Context<Self>) -> Html {
        let on_login = ctx.link().callback(Msg::Login);
        let loading = self.login_info.is_some() && self.show_subscription_alert.is_none();
        let subscription_alert = self.show_subscription_alert.and_then(|show| {
            (self.login_info.is_some() && show).then_some(pdm_subscription_alert(
                ctx.link().callback(|_| Msg::ConfirmSubscription),
            ))
        });

        let username = self.login_info.as_ref().map(|info| info.userid.to_owned());
        let mut body: Html = Column::new()
            .class("pwt-viewport")
            .with_child(
                TopNavBar::new(self.running_tasks.clone())
                    .username(username.clone())
                    .on_logout(ctx.link().callback(|_| Msg::Logout)),
            )
            .with_child(html! { <PermissionNotice/> })
            .with_child({
                let main_view: Html = if self.login_info.is_some() && !loading {
                    MainMenu::new()
                        .view_list(self.view_list.clone())
                        .username(username.clone())
                        .remote_list(self.remote_list_cache.clone())
                        .remote_list_loading(self.remote_list_error.is_some())
                        .into()
                } else {
                    Dialog::new(tr!("Proxmox Datacenter Manager Login"))
                        .with_child(
                            Mask::new(LoginPanel::new().on_login(on_login)).visible(loading),
                        )
                        .into()
                };
                main_view
            })
            .with_optional_child(subscription_alert)
            .into();

        if self.login_info.is_some() {
            body = html! { <PermissionProvider key={self.session_generation}>{body}</PermissionProvider> };
        }

        let context = self.remote_list.clone();
        let search_context = self.search_provider.clone();
        let view_list_context = self.view_list_context.clone();

        DesktopApp::new(html! {
            <ContextProvider<SearchProvider> context={search_context}>
                <ContextProvider<RemoteList> {context}>
                    <ContextProvider<ViewListContext> context={view_list_context}>
                        {body}
                    </ContextProvider<ViewListContext>>
                </ContextProvider<RemoteList>>
            </ContextProvider<SearchProvider>>
        })
        .catalog_url_builder(RenderFn::new(|lang| format!("locale/catalog-{lang}.mo")))
        .into()
    }
}

fn panic_hook() -> Box<dyn Fn(&std::panic::PanicHookInfo) + 'static + Sync + Send> {
    Box::new(|info: &std::panic::PanicHookInfo<'_>| {
        let msg = format!("Application panicked: {info}");
        web_sys::console::error_1(&msg.into());

        let document = web_sys::window().unwrap().document().unwrap();
        let body: HtmlElement = document.create_element("body").unwrap().dyn_into().unwrap();

        let title = document.create_element("h1").unwrap();
        title.set_class_name("panicked__title");
        title.set_text_content(Some("Application panicked!"));
        body.append_child(&title).unwrap();

        let reason = document.create_element("p").unwrap();
        reason.set_text_content(Some(&format!("Reason: {info}")));
        body.append_child(&reason).unwrap();

        document.set_body(Some(&body));
    })
}

fn main() {
    wasm_logger::init(wasm_logger::Config::default());

    yew::set_custom_panic_hook(panic_hook());

    init_task_descr_table_base();
    pdm_ui::register_tasks();

    proxmox_yew_comp::http_setup(&proxmox_yew_comp::ExistingProduct::PDM);

    pwt::props::set_http_get_method(|url| async move {
        proxmox_yew_comp::http_get(&url, None)
            .await
            .map_err(pdm_ui::shown_error)
    });

    pwt::state::set_available_themes(&["Desktop", "Crisp"]);

    pwt::state::set_available_languages(proxmox_yew_comp::available_language_list());

    if let Err(e) =
        proxmox_access_control::init::init_access_config(&pdm_api_types::AccessControlConfig)
    {
        log::error!("could not initialize access control config - {e:#}");
    }

    yew::Renderer::<DatacenterManagerApp>::new().render();
}
