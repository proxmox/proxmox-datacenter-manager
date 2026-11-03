use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, Once, OnceLock, PoisonError};
use std::time::Duration;

use anyhow::{Context, Error, bail};
use http::Method;
use serde::de::DeserializeOwned;
use serde_json::Value;

use proxmox_router::cli::CliEnvironment;
use proxmox_router::{
    ApiHandler, Router, RpcEnvironment, SharedStateRegistry, UserInformation, check_api_permission,
};
use proxmox_sys::fs::CreateOptions;

use server::context::PdmApplication;

mod environment;
mod test_application;

pub use environment::TestRpcEnvironment;
pub use test_application::*;

/// Read and deserialize a previously captured API response.
pub async fn read_captured_response<T: DeserializeOwned, P: AsRef<Path>>(
    path: P,
) -> Result<T, proxmox_client::Error> {
    let s = tokio::fs::read_to_string(path.as_ref())
        .await
        .with_context(|| format!("could not read from {path}", path = path.as_ref().display()))
        .map_err(proxmox_client::Error::Anyhow)?;

    serde_json::from_str(&s).map_err(|e| proxmox_client::Error::Anyhow(e.into()))
}

static STATIC_TEMP_DIR: OnceLock<PathBuf> = OnceLock::new();

extern "C" fn cleanup() {
    if let Some(dir) = STATIC_TEMP_DIR.get() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Run commonly-used setup steps that must only run *once*.
///
/// Be sure to call this at the start of every test.
pub fn test_setup() -> &'static Path {
    static INIT: Once = Once::new();

    INIT.call_once(|| {
        let user = nix::unistd::User::from_uid(nix::unistd::Uid::current())
            .expect("test user lookup succeeded")
            .expect("test user exists in the user database");
        proxmox_product_config::init(user.clone(), user);

        let base = env!("CARGO_TARGET_TMPDIR");

        let file_opts = CreateOptions::new();

        let dir = proxmox_sys::fs::make_tmp_dir(base, None).unwrap();
        STATIC_TEMP_DIR.set(dir.clone()).unwrap();

        proxmox_rest_server::init_worker_tasks(dir.clone(), file_opts).unwrap();
        proxmox_access_control::init::init(&pdm_api_types::AccessControlConfig, dir)
            .expect("failed to setup access control config");

        unsafe {
            libc::atexit(cleanup);
        }
    });
    STATIC_TEMP_DIR.get().unwrap()
}

/// Create a [`TestRpcEnvironment`] for the use in a test.
pub fn rpcenv() -> TestRpcEnvironment {
    TestRpcEnvironment {
        attribs: serde_json::json!({}),
    }
}

/// The application of a test binary, held by one test at a time until dropped.
///
/// The application context and the access control directory exist once per process, so the tests
/// of a binary take turns. Each starts without configuration files, ACL entries, users and
/// recorded remote state.
pub struct ExclusiveApp {
    pub app: PdmApplication,
    pub factory: TestApplication,
    _turn: MutexGuard<'static, ()>,
}

/// Wait for the turn of this test. `factory` builds the application on the first call only, so
/// every test of a binary must pass the same one.
pub fn exclusive_app(factory: impl FnOnce() -> TestApplication) -> ExclusiveApp {
    static TURN: Mutex<()> = Mutex::new(());
    static APP: OnceLock<(TestApplication, PdmApplication)> = OnceLock::new();

    // A failed test poisons the lock, the next one still starts from a clean state.
    let turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
    let acl_dir = test_setup();
    let (factory, app) = APP.get_or_init(|| {
        let factory = factory();
        let app = server::context::init_with_factory(&factory).expect("application init failed");
        (factory, app)
    });
    factory
        .reset()
        .expect("failed to reset the test application");
    for file in ["acl.cfg", "user.cfg"] {
        match std::fs::remove_file(acl_dir.join(file)) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                panic!("failed to remove {file}: {err}")
            }
            _ => (),
        }
    }
    ExclusiveApp {
        app: app.clone(),
        factory: factory.clone(),
        _turn: turn,
    }
}

/// Replace the ACL with the entries of `raw`, written in `acl.cfg` syntax.
pub fn set_acl(raw: &str) -> Result<(), Error> {
    proxmox_access_control::acl::save_config(&proxmox_access_control::acl::AclTree::from_raw(raw)?)
}

/// An environment that calls the API as `auth_id`, with `app` as state for router handlers.
pub fn rpcenv_as(auth_id: &str, app: &PdmApplication) -> CliEnvironment {
    let mut registry = SharedStateRegistry::default();
    registry
        .register(app.clone())
        .expect("failed to register the application");
    let mut env = CliEnvironment::new();
    env.set_shared_state_registry(registry);
    env.set_auth_id(Some(auth_id.into()));
    env
}

/// Call the handler of `method` on `path` below `router`, adding the path parameters to `params`
/// like the REST server does.
pub async fn call(
    router: &'static Router,
    method: Method,
    path: &[&str],
    mut params: Value,
    env: &mut dyn RpcEnvironment,
) -> Result<Value, Error> {
    let mut uri_params = HashMap::new();
    let api_method = router
        .find_method(path, method.clone(), &mut uri_params)
        .unwrap_or_else(|| panic!("no {method} handler on {path:?}"));
    let object = params
        .as_object_mut()
        .expect("parameters must be an object");
    for (name, value) in uri_params {
        object.entry(name).or_insert(value.into());
    }
    match api_method.handler {
        ApiHandler::Sync(handler) => handler(params, api_method, env),
        ApiHandler::Async(handler) => handler(params, api_method, env).await,
        _ => panic!("unexpected handler type for {method} on {path:?}"),
    }
}

/// Whether the router admits `auth_id` to `method` on `path`, before the handler runs.
pub fn admits(
    router: &'static Router,
    method: Method,
    path: &[&str],
    auth_id: &str,
    info: &dyn UserInformation,
) -> bool {
    let mut uri_params = HashMap::new();
    let api_method = router
        .find_method(path, method.clone(), &mut uri_params)
        .unwrap_or_else(|| panic!("no {method} handler on {path:?}"));
    check_api_permission(
        api_method.access.permission,
        Some(auth_id),
        &uri_params,
        info,
    )
}

#[allow(unused)]
macro_rules! assert_http_error {
    ($result:expr, $status:expr $(, $expected:expr)? $(,)?) => {{
        let err = $result.unwrap_err();
        let http_err = err.downcast_ref::<proxmox_router::HttpError>().unwrap();

        assert_eq!(http_err.code, $status);

        $(
            let err_text = err.to_string();
            assert!(
                err_text.contains($expected),
                "'{}' not contained in '{}'",
                $expected,
                err_text,
            );
        )?
    }};
}

#[allow(unused)]
pub(crate) use assert_http_error;

/// Wait for a task to finish.
///
/// At the moment, this uses a hard-coded timeout of 5 seconds.
pub async fn wait_for_task(
    app: &server::context::PdmApplication,
    upid: &str,
) -> Result<String, Error> {
    let upid = upid.parse::<pdm_api_types::UPID>()?;

    for _ in 0..50 {
        let response =
            server::api::nodes::tasks::get_task_status(upid.clone(), &mut rpcenv(), app.clone())
                .await?;

        if response["status"].as_str().unwrap() != "running" {
            return Ok(response["exitstatus"]
                .as_str()
                .context("expected exitstatus to be a string")?
                .into());
        }

        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    bail!("worker did not finish after timeout");
}
