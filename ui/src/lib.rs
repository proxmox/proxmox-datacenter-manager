use std::sync::LazyLock;

use gloo_utils::format::JsValueSerdeExt;
use gloo_utils::window;
use js_sys::{Array, JsString, Object};
use pdm_api_types::remote_updates::RemoteUpdateSummary;
use pdm_api_types::remotes::{ListedRemote, RemoteType};
use pdm_api_types::resource::AsResourceView;
use pdm_api_types::subscription::PdmSubscriptionInfo;
use proxmox_deb_version::Version;
use pwt::props::ContainerBuilder;
use pwt::tr;
use pwt::widget::{AlertDialog, Container};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use proxmox_yew_comp::http_get;

mod administration;

pub use administration::ServerAdministration;

mod certificates;
pub use certificates::CertificatesPanel;

mod configuration;
pub use configuration::{AccessControl, SystemConfiguration};

mod main_menu;
pub use main_menu::MainMenu;

mod remotes;
pub use remotes::RemoteConfigPanel;

mod top_nav_bar;
pub use top_nav_bar::TopNavBar;

mod search_provider;
pub use search_provider::SearchProvider;

mod dashboard;
pub mod folders;

mod guests;

use wasm_bindgen::JsValue;
use yew::Html;
use yew::html::IntoEventCallback;
use yew_router::prelude::RouterScopeExt;

mod widget;

pub mod ceph;

pub mod pbs;
pub mod pve;

pub mod sdn;

pub mod renderer;

mod load_result;
pub use load_result::LoadResult;

mod permissions;
pub use permissions::{PermissionNotice, PermissionProvider, PermissionStatus};

mod tasks;
pub use tasks::register_tasks;

mod view_list_context;
pub use view_list_context::ViewListContext;

pub fn pdm_client() -> pdm_client::PdmClient<std::rc::Rc<proxmox_yew_comp::HttpClientWasm>> {
    pdm_client::PdmClient(proxmox_yew_comp::CLIENT.with(|c| std::rc::Rc::clone(&c.borrow())))
}

/// An error that the UI shows to a person.
pub(crate) trait ShownError {
    /// The error and its causes, the outermost first.
    fn causes(&self) -> impl Iterator<Item = &(dyn std::error::Error + 'static)>;
}

impl ShownError for anyhow::Error {
    fn causes(&self) -> impl Iterator<Item = &(dyn std::error::Error + 'static)> {
        self.chain()
    }
}

impl ShownError for proxmox_client::Error {
    fn causes(&self) -> impl Iterator<Item = &(dyn std::error::Error + 'static)> {
        std::iter::once(self as &(dyn std::error::Error + 'static))
    }
}

/// The text of an error to show, with its causes: for an error of the API its message, without
/// what the client puts around it.
pub(crate) fn error_text(err: &impl ShownError) -> String {
    let mut texts: Vec<String> = Vec::new();
    for cause in err.causes() {
        let text = match cause.downcast_ref() {
            Some(proxmox_client::Error::Api(_, message)) => message.trim_end().to_string(),
            _ => cause.to_string(),
        };
        // some errors repeat the text of their cause
        if !texts.last().is_some_and(|last| last.ends_with(&text)) {
            texts.push(text);
        }
    }
    texts.join(": ")
}

/// The error for proxmox-yew-comp and the loaders of pwt to show for a failed load or submit, as
/// they show the text of an error as it is: the text of [`error_text`].
pub fn shown_error(err: impl Into<anyhow::Error>) -> anyhow::Error {
    anyhow::Error::msg(error_text(&err.into()))
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RemoteList(Vec<ListedRemote>);

impl From<Vec<ListedRemote>> for RemoteList {
    fn from(mut value: Vec<ListedRemote>) -> Self {
        value.retain(|remote| !remote.is_disabled());
        Self(value)
    }
}

impl RemoteList {
    /// Whether the remote is a cluster, see [`is_cluster`], false if it is not in the list.
    pub fn is_cluster(&self, id: &str) -> bool {
        self.iter()
            .find(|remote| remote.id == id)
            .is_some_and(is_cluster)
    }
}

impl std::ops::Deref for RemoteList {
    type Target = [ListedRemote];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct RemoteListCacheEntry {
    pub folder: Option<String>,
    pub ty: RemoteType,
    pub id: String,
    #[serde(default)]
    pub disabled: bool,
    /// Whether the remote is a cluster, see [`is_cluster`].
    #[serde(default)]
    pub cluster: bool,
}

impl From<&ListedRemote> for RemoteListCacheEntry {
    fn from(remote: &ListedRemote) -> Self {
        Self {
            id: remote.id.clone(),
            ty: remote.ty,
            folder: remote.folder.clone(),
            disabled: remote.is_disabled(),
            cluster: is_cluster(remote),
        }
    }
}

/// Get the global remote list if loaded
pub(crate) fn get_remote_list<C: yew::Component>(link: &yew::html::Scope<C>) -> Option<RemoteList> {
    let (list, _) = link.context(yew::Callback::from(|_: RemoteList| {}))?;
    Some(list)
}

/// Redraw a component when the list of remotes changes, for what depends on it but can arrive after
/// the component was created. The component keeps the returned handle.
pub(crate) fn watch_remotes<C: proxmox_yew_comp::LoadableComponent>(
    link: &proxmox_yew_comp::LoadableComponentScope<C>,
) -> Option<yew::context::ContextHandle<RemoteList>> {
    use proxmox_yew_comp::LoadableComponentScopeExt;

    let redraw = link.clone();
    let on_change = yew::Callback::from(move |_: RemoteList| redraw.send_redraw());
    link.context(on_change).map(|(_, handle)| handle)
}

/// Get the given remote from the global remote list if loaded
pub(crate) fn get_remote<C: yew::Component>(
    link: &yew::html::Scope<C>,
    id: &str,
) -> Option<pdm_client::types::Remote> {
    for remote in get_remote_list(link)?.iter() {
        if remote.id == id {
            return Some(remote.remote.clone());
        }
    }

    None
}

/// Whether a remote is a cluster, as the server saw it last. Until the server reached the remote,
/// one with more than one configured node address is taken for a cluster.
pub(crate) fn is_cluster(remote: &ListedRemote) -> bool {
    remote.cluster.unwrap_or(remote.nodes.len() > 1)
}

/// Whether the remote is a cluster according to the global remote list, false if it is not loaded.
pub(crate) fn remote_is_cluster<C: yew::Component>(link: &yew::html::Scope<C>, id: &str) -> bool {
    get_remote_list(link).is_some_and(|list| list.is_cluster(id))
}

/// Whether the user may refresh the cached state of a remote, in `folder` and its subfolders if
/// given, which needs Resource.Modify on the remote itself, not only on one of its resources.
pub(crate) fn may_refresh_remotes<C: yew::Component>(
    link: &yew::html::Scope<C>,
    acl: &proxmox_yew_comp::AclContext,
    folder: Option<&str>,
) -> bool {
    let in_folder = |remote: &ListedRemote| {
        folder.is_none_or(|folder| {
            let home = remote.remote.folder.as_deref();
            home.is_some_and(|home| pdm_api_types::folders::folder_relative(folder, home).is_some())
        })
    };
    get_remote_list(link).is_some_and(|remotes| {
        remotes
            .iter()
            .filter(|remote| in_folder(remote))
            .any(|remote| {
                acl.check_privs(
                    &["resource", &remote.remote.id],
                    pdm_api_types::PRIV_RESOURCE_MODIFY,
                )
            })
    })
}

/// Get a deep link to the given remote/id pair
///
/// Returns None if the remote can't be found, or there is no global remote list
pub(crate) fn get_deep_url<C: yew::Component>(
    link: &yew::html::Scope<C>,
    remote: &str,
    _node: Option<&str>,
    id: &str,
) -> Option<web_sys::Url> {
    let hash = match (id, get_remote(link, remote)?.ty) {
        ("", _) => String::new(),
        (id, pdm_api_types::remotes::RemoteType::Pve) => format!("v1::={id}"),
        (id, pdm_api_types::remotes::RemoteType::Pbs) => format!("DataStore-{id}"),
    };
    get_deep_url_low_level(link, remote, _node, &hash)
}

/// Get a deep link to the given remote/low-level-hash pair
///
/// The hash is the lower level route. It not only specific to a product but also has a hash format
/// version there and depending on the product version not all components might be supported.
/// While the format version itself was not yet bumped as of PVE 9, new entries get added
/// frequently.
///
/// Returns None if the remote can't be found, or there is no global remote list
pub(crate) fn get_deep_url_low_level<C: yew::Component>(
    link: &yew::html::Scope<C>,
    remote: &str,
    _node: Option<&str>,
    hash: &str,
) -> Option<web_sys::Url> {
    let remote = get_remote(link, remote)?;
    let url = remote
        .web_url
        .and_then(|orig_url| {
            let mut parts = orig_url.clone().into_parts();
            if parts.scheme.is_none() {
                parts.scheme = Some(http::uri::Scheme::HTTPS);
                if parts.path_and_query.is_none() {
                    parts.path_and_query = Some(http::uri::PathAndQuery::from_static("/"));
                }
            }
            http::Uri::from_parts(parts)
                .inspect_err(|err| {
                    log::error!(
                        "failed to rebuild URL from {orig_url:?} with scheme 'https' - {err:?}"
                    )
                })
                .ok()
        })
        .and_then(|url| web_sys::Url::new(&url.to_string()).ok())
        .or_else(|| {
            let node = remote.nodes.first()?;
            let url = web_sys::Url::new(&format!("https://{}/", node.hostname));
            url.ok().inspect(|url| {
                if url.port() == "" {
                    let default_port = match remote.ty {
                        pdm_api_types::remotes::RemoteType::Pve => "8006",
                        pdm_api_types::remotes::RemoteType::Pbs => "8007",
                    };
                    url.set_port(default_port);
                }
            })
        });

    url.inspect(|url| {
        url.set_hash(hash);
    })
}

pub(crate) fn navigate_to<C: yew::Component>(
    link: &yew::html::Scope<C>,
    remote: &str,
    resource: Option<&pdm_client::types::Resource>,
) {
    if let Some(nav) = link.navigator() {
        let (prefix, id) = resource
            .and_then(|resource| {
                if let Some(vmid) = resource.as_resource_view().vmid() {
                    return Some((true, format!("guest+{vmid}")));
                }

                Some(match resource {
                    pdm_client::types::Resource::PveNode(node) => {
                        (true, format!("node+{}", node.node))
                    }
                    pdm_client::types::Resource::PveStorage(storage) => (
                        true,
                        format!("storage+{}+{}", storage.node, storage.storage),
                    ),
                    pdm_client::types::Resource::PveNetwork(_) => (false, "sdn".to_string()),
                    pdm_client::types::Resource::PbsDatastore(store) => (true, store.name.clone()),
                    // FIXME: implement
                    _ => return None,
                })
            })
            .unwrap_or_else(|| (true, String::new()));

        let prefix = if prefix {
            format!("remote-{remote}/")
        } else {
            String::new()
        };

        nav.push(&yew_router::AnyRoute::new(format!("/{prefix}{id}")));
    }
}

/// Wrapper to 'locale compare' to strings
///
/// Note: The first parameter must be a [`String`], since it needs to be converted to a [`js_sys::JsString`].
/// The `numeric` parameter corresponds to the numeric parameter of `String.localeCompare` from
/// Javascript.
///
/// Seel also
/// https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/String/localeCompare
pub(crate) fn locale_compare(first: String, second: &str, numeric: bool) -> std::cmp::Ordering {
    let first: JsString = first.into();
    let options = Object::new();
    // TODO: find a better way to create the options object
    let _ = js_sys::Reflect::set(&options, &"numeric".into(), &numeric.into());
    first
        .locale_compare(second, &Array::new(), &options)
        .cmp(&0)
}

/// Returns true if the global PDM subscription checks succeeded.
///
/// NOTE: This should be only used for PDM itself, or for when it's checked for a PDM specific
/// feature, i.e., one that's not just relayed 1:1 to a specific remote node, as for that one should
/// use the remote-specific check.
pub async fn check_pdm_subscription() -> bool {
    let data: Result<Value, _> = http_get("/nodes/localhost/subscription", None).await;
    let mut is_active = proxmox_yew_comp::subscription_is_active(Some(&data));
    if !is_active {
        if let Ok(Ok(info)) = data.map(serde_json::from_value::<PdmSubscriptionInfo>) {
            if info.statistics.total_nodes == 0 {
                is_active = true;
            }
        }
    }
    is_active
}

/// Returns an [`AlertDialog`] with a PDM specific 'no valid subscription' popup.
///
///
/// NOTE: This should be only used for PDM itself, or for when it's used for a PDM specific feature,
/// i.e., one that's not just relayed 1:1 to a specific remote node, as for that one should use the
/// remote-specific alert.
pub fn pdm_subscription_alert(on_close: impl IntoEventCallback<()>) -> AlertDialog {
    let (title, msg) = pdm_subscription_title_and_message();
    AlertDialog::new(Container::from_tag("p").with_child(msg))
        .title(title)
        .on_close(on_close)
}

/// returns the PDM specific title and message for the subscription alert
pub fn pdm_subscription_title_and_message() -> (String, Html) {
    let dest =
        "<a target=\"_blank\" href=\"https://pdm.proxmox.com/docs/faq.html\">pdm.proxmox.com</a>"
            .to_string();

    let msg = tr!(
        "Too many remote nodes without active basic or higher subscription. Please visit {0} for more details.",
        dest
    );
    let msg = Html::from_html_unchecked(msg.into());
    (tr!("No valid subscriptions"), msg)
}

/// Compare two Debian package versions.
///
/// Versions which cannot be parsed sort before all others, by their text. This keeps the order
/// total, which sorting requires.
pub(crate) fn compare_package_versions(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    match (a.parse::<Version>(), b.parse::<Version>()) {
        (Ok(a), Ok(b)) => a.cmp(&b),
        (Err(_), Ok(_)) => Ordering::Less,
        (Ok(_), Err(_)) => Ordering::Greater,
        (Err(_), Err(_)) => a.cmp(b),
    }
}

/// Extract the version of a specific package from `RemoteUpdateSummary` for a specific node
pub fn extract_package_version(
    updates: &RemoteUpdateSummary,
    node: &str,
    package_name: &str,
) -> Option<Version> {
    let entry = updates.nodes.get(node)?;
    let version = entry
        .versions
        .iter()
        .find_map(|package| (package.package == package_name).then_some(package.version.clone()))?;

    version.parse().ok()
}

#[derive(Deserialize)]
struct ProxmoxServerConfig {
    #[serde(alias = "NodeName")]
    node_name: String,
    #[serde(rename = "UIVersion")]
    ui_version: Option<String>,
}

static SERVER_CONFIG: LazyLock<Option<ProxmoxServerConfig>> = LazyLock::new(|| {
    let value = js_sys::Reflect::get(&window(), &JsValue::from_str("Proxmox")).ok()?;
    JsValueSerdeExt::into_serde(&value).ok()
});

/// Returns the nodename from the index if set
pub fn get_nodename() -> Option<String> {
    Some(SERVER_CONFIG.as_ref()?.node_name.clone())
}

#[cfg(test)]
mod tests {
    use http::StatusCode;

    use super::{compare_package_versions, error_text};

    #[test]
    fn error_text_leaves_out_the_status_of_api_errors() {
        let api_error = || {
            anyhow::Error::new(proxmox_client::Error::Api(
                StatusCode::BAD_REQUEST,
                "'pbs.example.com:8007' refused the connection\n".to_string(),
            ))
        };
        assert_eq!(
            error_text(&api_error()),
            "'pbs.example.com:8007' refused the connection"
        );
        assert_eq!(
            error_text(&api_error().context("could not load the datastores")),
            "could not load the datastores: 'pbs.example.com:8007' refused the connection"
        );
        assert_eq!(
            error_text(&anyhow::Error::new(proxmox_client::Error::Unauthorized)),
            "unauthorized"
        );
        assert_eq!(error_text(&anyhow::format_err!("no data")), "no data");
        // its cause is already in its text
        assert_eq!(
            error_text(&anyhow::Error::new(proxmox_client::Error::Connect(
                "network is down".into()
            ))),
            "connection failed: network is down"
        );

        let client_error = proxmox_client::Error::Api(
            StatusCode::FORBIDDEN,
            "permission check failed - missing Resource.Modify on /resource/pve".to_string(),
        );
        assert_eq!(
            error_text(&client_error),
            "permission check failed - missing Resource.Modify on /resource/pve"
        );
    }

    #[test]
    fn package_version_order() {
        let mut versions = vec!["9.1.4", "bad:1.0", "9.0.11", "9.1.4+mp3", "", "10.0.1"];
        versions.sort_by(|a, b| compare_package_versions(a, b));
        assert_eq!(
            versions,
            ["", "bad:1.0", "9.0.11", "9.1.4", "9.1.4+mp3", "10.0.1"]
        );
    }
}
