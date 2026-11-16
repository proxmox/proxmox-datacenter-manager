use std::rc::Rc;

use anyhow::Error;
use gloo_timers::callback::Timeout;
use yew::prelude::*;

use pwt::prelude::*;
use pwt::props::LoadCallback;
use pwt::state::Loader;
use pwt::widget::{Button, Column, Row, error_message};

use pdm_api_types::permission_projection::{PermissionProjection, PlacementSource};
use proxmox_yew_comp::{AclContext, AclResolver};

/// Placement and ACL changes made elsewhere show up within this interval.
const REFRESH_INTERVAL_MS: u32 = 5_000;

#[derive(Default, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(transparent)]
struct Resolver(PermissionProjection);

impl AclResolver for Resolver {
    fn check_privs(&self, path: &[&str], required: u64) -> bool {
        self.0.effective(path) & required != 0
    }

    fn any_privs_below(&self, path: &[&str], required: u64) -> bool {
        self.0.any_below(path) & required != 0
    }
}

#[derive(Default)]
struct Snapshot {
    resolver: Rc<Resolver>,
    /// Whether the last load succeeded, so the resolver holds its projection.
    loaded: bool,
    error: Option<String>,
}

impl Snapshot {
    fn update(&mut self, data: &Result<Rc<Resolver>, Error>) -> bool {
        let (projection, error) = match data {
            Ok(projection) => (Rc::clone(projection), None),
            Err(err) => (Rc::default(), Some(crate::error_text(err))),
        };
        let changed = self.resolver != projection;
        if changed {
            self.resolver = projection;
        }
        // an empty first projection equals the default one, but still settles the permissions
        let state_changed = self.loaded != data.is_ok() || self.error != error;
        self.loaded = data.is_ok();
        self.error = error;
        changed || state_changed
    }

    fn context(&self) -> AclContext {
        AclContext::from_resolver(self.resolver.clone())
    }
}

#[derive(Clone, PartialEq)]
/// The load state of the session's permissions, and a way to reload them after a placement or ACL
/// change.
pub struct PermissionStatus {
    refresh: Callback<()>,
    loaded: bool,
    error: Option<String>,
    unavailable: Vec<PlacementSource>,
}

impl PermissionStatus {
    pub fn refresh(&self) {
        self.refresh.emit(());
    }

    /// Whether the ACL context holds all privileges of the session. Before the first load, after
    /// a failed one, and while a placement source is unavailable, some are missing.
    pub fn is_ready(&self) -> bool {
        self.loaded && self.unavailable.is_empty()
    }
}

#[function_component]
pub fn PermissionNotice() -> Html {
    let status = use_context::<PermissionStatus>();
    let Some(status) = status else {
        return Html::default();
    };
    if let Some(error) = &status.error {
        return Row::new()
            .gap(2)
            .padding(2)
            .with_child(error_message(&tr!(
                "Could not load permissions: {0}",
                error
            )))
            .with_child(Button::new(tr!("Retry")).onclick(move |_| status.refresh()))
            .into();
    }
    if status.unavailable.is_empty() {
        return Html::default();
    }
    Column::new()
        .gap(2)
        .padding(2)
        .children(status.unavailable.iter().map(|source| {
            error_message(&match source {
                PlacementSource::Remotes => tr!(
                    "Permissions on remotes are unavailable: the remote configuration cannot be read."
                ),
                PlacementSource::Folders => tr!(
                    "Permissions on folders and filed remotes are unavailable: the folder configuration cannot be read."
                ),
            })
            .into()
        }))
        .into()
}

#[derive(PartialEq, Properties)]
pub struct PermissionProviderProps {
    pub children: Html,
}

pub enum Msg {
    Refresh,
    Loaded,
}

/// One non-persistent loader per login. The parent keys the component by session, not user name.
pub struct PermissionProvider {
    loader: Loader<Resolver>,
    timeout: Option<Timeout>,
    snapshot: Snapshot,
    refresh: Callback<()>,
}

impl Component for PermissionProvider {
    type Properties = PermissionProviderProps;
    type Message = Msg;

    fn create(ctx: &Context<Self>) -> Self {
        let loader = Loader::new()
            .on_change(ctx.link().callback(|_| Msg::Loaded))
            .loader(LoadCallback::new(|| async {
                Ok(Resolver(crate::pdm_client().permission_projection().await?))
            }));
        loader.load();
        Self {
            loader,
            timeout: None,
            snapshot: Snapshot::default(),
            refresh: ctx.link().callback(|_| Msg::Refresh),
        }
    }

    fn update(&mut self, _ctx: &Context<Self>, msg: Msg) -> bool {
        match msg {
            Msg::Refresh => {
                self.timeout = None;
                self.loader.load();
                false
            }
            Msg::Loaded => {
                let refresh = self.refresh.clone();
                self.timeout = Some(Timeout::new(REFRESH_INTERVAL_MS, move || refresh.emit(())));
                self.loader
                    .read()
                    .data
                    .as_ref()
                    .is_some_and(|result| self.snapshot.update(result))
            }
        }
    }

    fn view(&self, ctx: &Context<Self>) -> Html {
        let status = PermissionStatus {
            refresh: self.refresh.clone(),
            loaded: self.snapshot.loaded,
            error: self.snapshot.error.clone(),
            unavailable: self.snapshot.resolver.0.unavailable.clone(),
        };
        html! {
            <ContextProvider<AclContext> context={self.snapshot.context()}>
                <ContextProvider<PermissionStatus> context={status}>
                    {ctx.props().children.clone()}
                </ContextProvider<PermissionStatus>>
            </ContextProvider<AclContext>>
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdm_api_types::permission_projection::{PathMasks, PrivilegeMask};
    use std::cell::Cell;

    /// A loader of a projection with a privilege on everything below `/resource/site`, and the
    /// number of times it was called.
    fn site_loader() -> (LoadCallback<Resolver>, Rc<Cell<usize>>) {
        let count = Rc::new(Cell::new(0));
        let load = LoadCallback::new({
            let count = count.clone();
            move || {
                count.set(count.get() + 1);
                async {
                    let mut projection = PermissionProjection::default();
                    projection.paths.insert(
                        "/resource/site".into(),
                        PathMasks {
                            effective: PrivilegeMask(0),
                            descendants: PrivilegeMask(2),
                            any_below: PrivilegeMask(2),
                        },
                    );
                    Ok(Resolver(projection))
                }
            }
        });
        (load, count)
    }

    fn poll(load: &LoadCallback<Resolver>) -> Result<Rc<Resolver>, Error> {
        futures::executor::block_on(load.apply()).map(Rc::new)
    }

    fn site_session(load: &LoadCallback<Resolver>) -> Snapshot {
        let mut session = Snapshot::default();
        assert!(session.update(&poll(load)));
        session
    }

    #[test]
    fn one_load_answers_all_rows() {
        let (load, count) = site_loader();
        let acl = site_session(&load).context();
        assert!(!acl.check_privs(&["resource/site"], 3));
        assert!(acl.any_privs_below(&["resource/site"], 3));
        for id in 100..600 {
            assert!(acl.check_privs(&["resource", "site", "guest", &id.to_string()], 3));
        }
        assert_eq!(count.get(), 1);
    }

    #[test]
    fn equal_refreshes_keep_the_context() {
        let (load, _) = site_loader();
        let mut session = site_session(&load);
        let acl = session.context();
        assert!(!session.update(&poll(&load)));
        assert!(acl == session.context());
    }

    #[test]
    fn failed_refresh_drops_the_privileges() {
        let (load, _) = site_loader();
        let mut session = site_session(&load);
        assert!(session.update(&Err(anyhow::anyhow!("offline"))));
        assert!(session.error.is_some());
        assert!(
            !session
                .context()
                .check_privs(&["resource/site/guest/100"], 3)
        );
    }

    #[test]
    fn refresh_after_a_failure_restores_the_privileges() {
        let (load, _) = site_loader();
        let mut session = site_session(&load);
        session.update(&Err(anyhow::anyhow!("offline")));
        assert!(session.update(&poll(&load)));
        assert!(session.error.is_none());
        assert!(
            session
                .context()
                .check_privs(&["resource/site/guest/100"], 3)
        );
    }

    #[test]
    fn next_login_starts_without_the_previous_privileges() {
        let (load, _) = site_loader();
        let session = site_session(&load);
        let next_login = Snapshot::default();
        assert!(next_login.context() != session.context());
        assert!(!next_login.context().any_privs_below(&["resource/site"], 3));
    }

    #[test]
    fn a_load_without_grants_still_settles_the_permissions() {
        let mut session = Snapshot::default();
        assert!(!session.loaded);
        assert!(session.update(&Ok(Rc::default())));
        assert!(session.loaded);
        assert!(!session.update(&Ok(Rc::default())));
        assert!(session.update(&Err(anyhow::anyhow!("offline"))));
        assert!(!session.loaded);
    }
}
