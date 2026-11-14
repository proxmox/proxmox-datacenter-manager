use std::io::{self, IsTerminal};
use std::sync::OnceLock;

use anyhow::{Error, bail, format_err};
use once_cell::sync::Lazy;

use proxmox_auth_api::types::Userid;
use proxmox_client::{Client, TlsOptions};
use proxmox_login::Login;
use proxmox_login::ticket::Validity;
use proxmox_router::cli::{CliCommand, CliCommandMap, CliEnvironment, Confirmation, GlobalOptions};
use proxmox_schema::api;

use pdm_client::PdmClient;

#[macro_use]
pub mod env;

pub mod term;

pub mod upid;

pub mod acl;
pub mod config;
pub mod folders;
pub mod metric_collection;
pub mod pbs;
pub mod pve;
pub mod remotes;
pub mod resources;
pub mod subscriptions;
pub mod tasks;
pub mod time;
pub mod updates;
pub mod user;

use config::PdmConnectArgs;

pub static XDG: Lazy<xdg::BaseDirectories> = Lazy::new(|| {
    xdg::BaseDirectories::new().expect("failed to initialize XDG base directory info")
});

static ENV: OnceLock<env::Env> = OnceLock::new();

pub fn env() -> &'static env::Env {
    // unwrap: initialized at startup
    ENV.get().unwrap()
}

pub fn client() -> Result<PdmClient<Client>, Error> {
    let address = env().url()?.parse()?;

    let options = match &env().connect_args.fingerprint {
        // An explicitly set fingerprint replaces the fingerprint cache, which is then neither
        // consulted nor updated.
        Some(fingerprint) => TlsOptions::Fingerprint(fingerprint.to_vec()),
        None => TlsOptions::Callback(Box::new(|valid, store| {
            if valid {
                return true;
            }

            match env().verify_cert(store) {
                Ok(b) => b,
                Err(err) => {
                    eprintln!("failed to validate TLS certificate: {err}");
                    false
                }
            }
        })),
    };

    let userid = env().query_userid(&address)?;
    let mut client = Client::with_options(address.clone(), options, Default::default())?;
    client.set_cookie_name("__Host-PDMAuthCookie");

    if let Some(ticket) = env().load_ticket(&address, &userid)? {
        let auth: proxmox_client::Authentication = serde_json::from_slice(&ticket)?;
        client.set_authentication(auth);
    }

    Ok(PdmClient(client))
}

/// Ask on the terminal whether to go on with a disruptive action, defaulting to no. Without a
/// terminal on standard input, for example in a script, the action goes on without asking.
pub fn confirm_action(query: &str) -> Result<(), Error> {
    if io::stdin().is_terminal()
        && Confirmation::query_with_default(query, Confirmation::No)?.is_no()
    {
        bail!("Aborting.");
    }
    Ok(())
}

/// Renew the login ticket if it expires soon and store the new one, for commands that keep sending
/// requests for longer than a ticket is valid.
pub async fn renew_ticket(client: &PdmClient<Client>) -> Result<(), Error> {
    if !matches!(client.ticket_validity(), Ok(Validity::Refresh)) {
        return Ok(());
    }

    client.refresh_ticket().await?;
    if let Some(ticket) = client.serialize_ticket()? {
        let userid = env().query_userid(client.api_url())?;
        env().store_ticket(client.api_url(), &userid, &ticket)?;
    }
    Ok(())
}

fn main() {
    //pbs_tools::setup_libc_malloc_opts(); // TODO: move from PBS to proxmox-sys and uncomment

    // Rust ignores SIGPIPE, so printing into a closed pipe (`| head`) panics. End quietly instead,
    // like other command line tools.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }

    proxmox_log::Logger::from_env("PDM_LOG", proxmox_log::LevelFilter::INFO)
        .stderr()
        .init()
        .expect("failed to set up logger");

    match main_do() {
        Ok(()) => (),
        Err(err) => {
            eprintln!("{err:?}");
            std::process::exit(1);
        }
    }
}

/// The command line prints the error of a command after "Error: ", so an error of the API is passed
/// on as its message alone, without what the client puts around it, with the contexts around it,
/// and the causes of other errors of the client.
fn shown_error(err: Error) -> Error {
    // a rejected ticket keeps its type for the login hint, and its text needs no change
    if !err.chain().any(|cause| cause.is::<proxmox_client::Error>()) || unauthorized(&err) {
        return err;
    }
    let mut texts: Vec<String> = Vec::new();
    for cause in err.chain() {
        let text = match cause.downcast_ref() {
            Some(proxmox_client::Error::Api(_, message)) => message.trim_end().to_string(),
            _ => cause.to_string(),
        };
        // some errors repeat the text of their cause
        if !texts.last().is_some_and(|last| last.ends_with(&text)) {
            texts.push(text);
        }
    }
    format_err!("{}", texts.join(": "))
}

/// Whether the server rejected the request because the ticket is missing or expired.
fn unauthorized(err: &Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref(),
            Some(proxmox_client::Error::Unauthorized)
        )
    })
}

fn main_do() -> Result<(), Error> {
    let mut env = env::Env::new()?;

    unsafe {
        libc::setlocale(libc::LC_ALL, [0].as_ptr());
    }

    let cmd_def = CliCommandMap::new()
        .global_option(GlobalOptions::of::<PdmConnectArgs>())
        .global_option(
            GlobalOptions::of::<config::FormatArgs>().completion_cb("color", env::complete_color),
        )
        .insert("acl", acl::cli())
        .insert("login", CliCommand::new(&API_METHOD_LOGIN))
        .insert("metric-collection", metric_collection::cli())
        .insert("pbs", pbs::cli())
        .insert("pve", pve::cli())
        .insert("folder", folders::cli())
        .insert("remote", remotes::cli())
        .insert("resources", resources::cli())
        .insert("subscriptions", subscriptions::cli())
        .insert("task", tasks::cli())
        .insert("updates", updates::cli())
        .insert("user", user::cli())
        .insert_help()
        .build();

    let mut rpcenv = CliEnvironment::new();

    let cli_parser = proxmox_router::cli::CommandLine::new(cmd_def)
        .with_async(|future| proxmox_async::runtime::main(future).map_err(shown_error));
    // The parser and the command handlers print their errors themselves.
    let Ok(invocation) = cli_parser.parse(&mut rpcenv, std::env::args()) else {
        std::process::exit(1);
    };

    env.connect_args = rpcenv
        .take_global_option()
        .ok_or_else(|| format_err!("missing connect args"))?;
    // the environment, like the options, chooses a server over the remembered one
    env.connect_args.fill_from_env()?;
    let remembered = env.recall_current_server().unwrap_or_else(|err| {
        eprintln!("error reading current server from cache: {err}");
        None
    });
    env.connect_args.fill_from_config()?;
    if let Some(server) = remembered {
        env.use_remembered_fingerprint(server);
    }
    env.format_args = rpcenv.take_global_option().unwrap_or_default();

    if ENV.set(env).is_err() {
        bail!("failed to initialize environment");
    }

    if let Err(err) = invocation.call(&mut rpcenv) {
        // the server answers with 401 without a valid ticket
        if unauthorized(&err) {
            eprintln!(
                "not logged in or the login expired, run 'proxmox-datacenter-manager-client login' first"
            );
        }
        std::process::exit(1);
    }

    if let Err(err) = self::env().remember_current_server() {
        eprintln!("error setting current server: {err:?}");
    }

    Ok(())
}

#[api]
/// Log into a server.
async fn login() -> Result<(), Error> {
    if env().connect_args.host.is_none() {
        bail!("no server chosen, use '--host' or PDM_HOST");
    }

    let client = client()?;
    let userid = env().query_userid(client.api_url())?;

    let login_how = 'login: {
        if let Some(server) = env().connect_args.host.as_deref() {
            if matches!(server, "localhost" | "127.0.0.1" | "::1") {
                if let Some(login_how) = try_create_local_ticket(&client, &userid)? {
                    break 'login login_how;
                }
            }
        }

        let password = env().query_password(client.api_url(), &userid)?;
        Login::new(client.api_url().to_string(), userid.as_str(), password)
    };

    if let Some(tfa) = client.login(login_how).await? {
        let response = env().query_second_factor(client.api_url(), &userid, &tfa.challenge)?;
        let response = tfa.respond_raw(&response);
        client.login_tfa(tfa, response).await?;
    }

    if let Some(ticket) = client.serialize_ticket()? {
        env().store_ticket(client.api_url(), &userid, &ticket)?;
    }

    Ok(())
}

fn try_create_local_ticket(
    client: &PdmClient<Client>,
    userid: &Userid,
) -> Result<Option<Login>, Error> {
    use proxmox_auth_api::api::ApiTicket;
    use proxmox_auth_api::ticket::Ticket;
    use proxmox_auth_api::{Keyring, PrivateKey};

    let authkey_path = pdm_buildcfg::configdir!("/auth/authkey.key");
    let keyring = match std::fs::read(authkey_path) {
        Err(err) => {
            if !matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) {
                log::error!("failed to read auth key from {authkey_path:?}: {err:?}");
            }
            return Ok(None);
        }
        Ok(pem) => Keyring::with_private_key(PrivateKey::from_pem(&pem)?),
    };

    let ticket = Ticket::new("PDM", &ApiTicket::Full(userid.clone()))?.sign(&keyring, None)?;

    Ok(Some(
        Login::renew(client.api_url().to_string(), ticket)
            .expect("failed to parse generated ticket"),
    ))
}

#[cfg(test)]
mod tests {
    use anyhow::{Error, format_err};
    use http::StatusCode;

    use super::{shown_error, unauthorized};

    #[test]
    fn errors_of_the_client_are_shown_with_their_contexts_and_causes() {
        let api = || {
            Error::new(proxmox_client::Error::Api(
                StatusCode::BAD_GATEWAY,
                "'pbs.example.com:8007' refused the connection".to_string(),
            ))
        };
        assert_eq!(
            shown_error(api()).to_string(),
            "'pbs.example.com:8007' refused the connection"
        );
        assert_eq!(
            shown_error(api().context("cannot check the status of guest 100")).to_string(),
            "cannot check the status of guest 100: 'pbs.example.com:8007' refused the connection"
        );
        let connect = Error::new(proxmox_client::Error::Connect(
            format_err!("error connecting to https://localhost:8443/ - Connection refused").into(),
        ));
        assert_eq!(
            shown_error(connect).to_string(),
            "connection failed: error connecting to https://localhost:8443/ - Connection refused"
        );
        let other = format_err!("no such remote").context("listing guests");
        assert_eq!(shown_error(other).to_string(), "listing guests");
        // the check for a missing login needs the type
        let unauthorized_error = Error::new(proxmox_client::Error::Unauthorized).context("x");
        assert!(unauthorized(&shown_error(unauthorized_error)));
    }
}
