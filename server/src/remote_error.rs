//! Describe failed requests to remotes in words a person can act on.
//!
//! proxmox-client names the transport layer that failed (`client error (Connect)`) and keeps the
//! cause in the source chain, or for TLS failures in one string. The helpers here tell the kind of
//! failure ([`FailureKind`]) apart from how it is put into words, name it and, where known, the
//! endpoint, and keep the remote's own message once.

use std::error::Error as StdError;
use std::fmt;
use std::io;

use http::StatusCode;
use http::uri::Authority;
use nix::errno::Errno;
use openssl::error::ErrorStack;

use proxmox_client::Error as ClientError;
use proxmox_router::HttpError;

/// PVE's proxy answers with this status when it cannot connect to the node a request is for.
const FORWARDING_FAILED: u16 = 595;

// the message of the remote can name the token and its user
const REJECTED_CREDENTIALS: &str = "authentication failed - the remote rejected the credentials";

/// What failed in a request to a remote, independent of how it is described.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    /// The host name of the endpoint cannot be resolved.
    HostNotFound,
    /// The endpoint refused the connection.
    Refused,
    /// There is no route to the endpoint.
    NotReachable,
    /// The host of PDM does not permit the connection, for example because of a firewall rule.
    NotPermitted,
    /// The endpoint did not answer in time.
    TimedOut,
    /// The certificate of the endpoint failed the check.
    Certificate,
    /// The TLS handshake failed for another reason.
    Tls,
    /// Connecting failed for another reason.
    Connect,
    /// The connection was closed before the answer was complete.
    Closed,
    /// The request failed after connecting for another reason.
    Request,
    /// The remote rejected the credentials.
    Rejected,
    /// The remote refused the request because the credentials lack a privilege.
    Forbidden,
    /// The remote does not know the requested path.
    NotFound,
    /// The remote does not support the request.
    NotImplemented,
    /// The remote could not forward the request to the node it is for.
    NodeNotReachable,
    /// The remote answered with an error status but without a message.
    NoMessage,
    /// The answer of the remote cannot be used.
    BadAnswer,
    /// The remote reported an error with a message, for example that a guest is locked.
    Remote,
    /// Any other failure, for example in building the request.
    Other,
}

impl FailureKind {
    /// Whether the endpoint gave no usable answer, so that it counts as unreachable.
    pub fn is_unreachable(self) -> bool {
        matches!(
            self,
            Self::HostNotFound
                | Self::Refused
                | Self::NotReachable
                | Self::NotPermitted
                | Self::TimedOut
                | Self::Certificate
                | Self::Tls
                | Self::Connect
                | Self::Closed
                | Self::Request
        )
    }

    /// The status of PDM's answer to a request that failed like this. Failures of the remote are
    /// those of a gateway, also a refusal of the credentials of PDM: PDM's own 401 would log the
    /// user out, and its 403 would say that they lack a privilege on PDM.
    pub fn status(self) -> StatusCode {
        match self {
            Self::TimedOut => StatusCode::GATEWAY_TIMEOUT,
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::NotImplemented => StatusCode::NOT_IMPLEMENTED,
            Self::Remote | Self::Other => StatusCode::BAD_REQUEST,
            _ => StatusCode::BAD_GATEWAY,
        }
    }

    /// Whether the remote answered, with an error.
    pub fn is_answer(self) -> bool {
        matches!(
            self,
            Self::Rejected
                | Self::Forbidden
                | Self::NotFound
                | Self::NotImplemented
                | Self::NodeNotReachable
                | Self::NoMessage
                | Self::BadAnswer
                | Self::Remote
        )
    }

    /// Whether the API of the endpoint answered, with a refusal or an error of its own. A gateway
    /// error, an error status without a message and an answer that is no API answer can also come
    /// from something in front of the API, or from a daemon of the remote that is down.
    pub fn is_api_answer(self) -> bool {
        matches!(
            self,
            Self::Rejected | Self::Forbidden | Self::NotFound | Self::NotImplemented | Self::Remote
        )
    }
}

/// The kind of a failed request to a remote.
pub fn classify(err: &ClientError) -> FailureKind {
    match err {
        ClientError::Connect(cause) => match cause.downcast_ref::<Failure>() {
            Some(failure) => failure.kind,
            None => connect_kind(&**cause),
        },
        ClientError::Client(cause) => match cause.downcast_ref::<Failure>() {
            Some(failure) => failure.kind,
            None => client_kind(&**cause),
        },
        ClientError::Unauthorized => FailureKind::Rejected,
        ClientError::Api(status, message) => api_kind(*status, message),
        // a login answer or a ticket that cannot be read, not rejected credentials
        ClientError::BadApi(..)
        | ClientError::UnexpectedData
        | ClientError::Authentication(_)
        | ClientError::Ticket(_) => FailureKind::BadAnswer,
        // proxmox-client reports a failure to read the body of an answer like this
        ClientError::Anyhow(err) => {
            transport_kind(err.chain()).unwrap_or(if err.chain().any(is_transport_error) {
                FailureKind::Request
            } else {
                FailureKind::Other
            })
        }
        _ => FailureKind::Other,
    }
}

/// The kind of the first failed request to a remote in the chain of `err`, if there is one.
pub fn classify_error(err: &anyhow::Error) -> Option<FailureKind> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<ClientError>())
        .map(classify)
}

/// Turn an error that a failed request to a remote caused into the error PDM's API answers with:
/// its description, with the status of [`FailureKind::status`]. Errors that already are an
/// [`HttpError`], or that no failed request to a remote caused, stay as they are.
pub fn into_http_error(err: impl Into<anyhow::Error>) -> anyhow::Error {
    let err = err.into();
    if err.is::<HttpError>() {
        return err;
    }
    match classify_error(&err) {
        Some(kind) => HttpError::new(kind.status(), describe_error(&err)).into(),
        None => err,
    }
}

/// The error PDM's API answers with if `what` failed because of `err`: what failed and the
/// description of `err`, with the status of [`FailureKind::status`], or 400 if no failed request
/// to a remote caused it.
pub fn http_error(what: impl fmt::Display, err: &anyhow::Error) -> anyhow::Error {
    let status = classify_error(err).map_or(StatusCode::BAD_REQUEST, FailureKind::status);
    HttpError::new(status, format!("{what} - {}", describe_error(err))).into()
}

/// The certificate fingerprint a connection to an endpoint accepts besides the certificates the
/// system trusts.
#[derive(Clone, Copy, Debug)]
pub enum Fingerprint {
    /// Whether one is stored for the endpoint of a remote.
    Stored(bool),
    /// Whether one was given for an endpoint that is being added or probed.
    Given(bool),
    Unknown,
}

/// An endpoint of a remote, as far as a failed connection to it is described with it.
#[derive(Clone, Debug)]
pub struct Endpoint {
    /// Host and port.
    authority: String,
    fingerprint: Fingerprint,
}

impl Endpoint {
    pub fn new(authority: impl Into<String>, fingerprint: Fingerprint) -> Self {
        Self {
            authority: authority.into(),
            fingerprint,
        }
    }

    /// Name this endpoint and the kind of failure in the error of a request to it.
    ///
    /// The variant stays, so that retries and checks of the error keep working. `path` is the
    /// requested path, which names the node a PVE cluster could not forward the request to.
    pub fn annotate(&self, err: ClientError, path: Option<&str>) -> ClientError {
        match err {
            ClientError::Connect(cause) if !cause.is::<Failure>() => {
                let kind = connect_kind(&*cause);
                let message = failure_message(kind, &*cause, Some(self));
                ClientError::Connect(Box::new(Failure::new(kind, message, cause)))
            }
            ClientError::Client(cause) if !cause.is::<Failure>() => {
                let kind = client_kind(&*cause);
                let message = failure_message(kind, &*cause, Some(self));
                ClientError::Client(Box::new(Failure::new(kind, message, cause)))
            }
            // the plain "unauthorized" of the client reads like a refusal by PDM itself, and a
            // 401 message from the remote can name the token and its user
            ClientError::Unauthorized | ClientError::Api(StatusCode::UNAUTHORIZED, _) => {
                ClientError::Api(StatusCode::UNAUTHORIZED, REJECTED_CREDENTIALS.to_string())
            }
            ClientError::Api(status, message) if is_forwarding_placeholder(status, &message) => {
                ClientError::Api(status, forwarding_failure(path))
            }
            // PVE ends the message of an HTTP error answer with a line break, which would end up
            // inside the wrapper; errors reported in a successful answer are not seen here
            ClientError::Api(status, message) => {
                ClientError::Api(status, message.trim_end().to_string())
            }
            err => err,
        }
    }

    /// Like [`describe_error`], with a failed connection described with this endpoint.
    pub fn describe_error(&self, err: &anyhow::Error) -> String {
        describe_error_at(err, Some(self))
    }

    /// The error of a request to this endpoint that got no answer within `secs` seconds. Like
    /// other failures after connecting, it may have reached the remote.
    pub fn timeout_error(&self, secs: u64) -> ClientError {
        ClientError::Client(Box::new(Failure {
            kind: FailureKind::TimedOut,
            message: format!("'{}' did not answer within {secs} seconds", self.authority),
            cause: None,
        }))
    }
}

/// A failure described for a person, with the original error as its source.
struct Failure {
    kind: FailureKind,
    message: String,
    cause: Option<Box<dyn StdError + Send + Sync + 'static>>,
}

impl Failure {
    fn new(
        kind: FailureKind,
        message: String,
        cause: Box<dyn StdError + Send + Sync + 'static>,
    ) -> Self {
        Self {
            kind,
            message,
            cause: Some(cause),
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl fmt::Debug for Failure {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match &self.cause {
            Some(cause) => write!(f, "{} ({cause:?})", self.message),
            None => f.write_str(&self.message),
        }
    }
}

impl StdError for Failure {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.cause.as_deref().map(|cause| cause as _)
    }
}

/// The error of a request that is not sent, because the endpoints of the remote failed with
/// `reason`, as [`describe`] put it, and are not retried yet.
pub fn unreachable_error(reason: &str) -> ClientError {
    // the variant adds this again, and reasons stored by older versions start with it
    let reason = reason.strip_prefix("connection failed: ").unwrap_or(reason);
    ClientError::Connect(Box::new(Failure {
        kind: FailureKind::Connect,
        message: reason.to_string(),
        cause: None,
    }))
}

/// The error of a request that the HTTP client of proxmox-http failed, told apart like
/// proxmox-client does, so that it can be described.
pub fn http_client_error(err: anyhow::Error) -> ClientError {
    let connect = err
        .downcast_ref::<hyper_util::client::legacy::Error>()
        .is_some_and(hyper_util::client::legacy::Error::is_connect);
    if connect {
        ClientError::Connect(err.into())
    } else {
        ClientError::Client(err.into())
    }
}

/// Describe a failed request to a remote in one sentence, which names what failed and so needs no
/// "connection failed" in front.
pub fn describe(err: &ClientError) -> String {
    describe_at(err, None)
}

fn describe_at(err: &ClientError, endpoint: Option<&Endpoint>) -> String {
    match err {
        ClientError::Connect(cause) | ClientError::Client(cause) => {
            match cause.downcast_ref::<Failure>() {
                Some(failure) => failure.message.clone(),
                None => failure_message(classify(err), &**cause, endpoint),
            }
        }
        ClientError::Unauthorized => REJECTED_CREDENTIALS.to_string(),
        ClientError::Api(status, message) => answer_message(classify(err), *status, message),
        ClientError::BadApi(message, cause) => match cause {
            Some(cause) => format!("unexpected answer from the remote - {message}: {cause}"),
            None => format!("unexpected answer from the remote - {message}"),
        },
        ClientError::UnexpectedData => {
            "unexpected answer from the remote - it returned data where none was expected"
                .to_string()
        }
        ClientError::Authentication(err) => format!("authentication failed - {err}"),
        ClientError::Ticket(err) => format!("authentication failed - {err}"),
        ClientError::Anyhow(err) => format!("{err:#}"),
        err => err.to_string(),
    }
}

/// Like the alternate form (`{:#}`) of an error, with its causes, but with a failed request to a
/// remote described by [`describe`] instead of followed by its causes, which only repeat it.
pub fn describe_error(err: &anyhow::Error) -> String {
    describe_error_at(err, None)
}

fn describe_error_at(err: &anyhow::Error, endpoint: Option<&Endpoint>) -> String {
    let mut parts = Vec::new();
    for cause in err.chain() {
        if let Some(err) = cause.downcast_ref::<ClientError>() {
            parts.push(describe_at(err, endpoint));
            break;
        }
        parts.push(cause.to_string());
    }
    parts.join(": ")
}

/// An error and its sources.
fn causes<'a>(
    err: &'a (dyn StdError + 'static),
) -> impl Iterator<Item = &'a (dyn StdError + 'static)> {
    std::iter::successors(Some(err), |&err| err.source())
}

fn is_transport_error(err: &(dyn StdError + 'static)) -> bool {
    err.is::<hyper::Error>() || err.is::<io::Error>()
}

/// The kind of a failed connection or transfer that its typed causes tell, where they survive.
fn transport_kind<'a>(
    mut causes: impl Iterator<Item = &'a (dyn StdError + 'static)>,
) -> Option<FailureKind> {
    causes.find_map(|cause| {
        if let Some(err) = cause.downcast_ref::<hyper::Error>() {
            if err.is_timeout() {
                return Some(FailureKind::TimedOut);
            }
            if err.is_incomplete_message() {
                return Some(FailureKind::Closed);
            }
        }
        let err = cause.downcast_ref::<io::Error>()?;
        match err.raw_os_error() {
            Some(code) => errno_kind(Errno::from_raw(code)),
            None => match err.kind() {
                io::ErrorKind::ConnectionRefused => Some(FailureKind::Refused),
                io::ErrorKind::TimedOut => Some(FailureKind::TimedOut),
                io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::BrokenPipe
                | io::ErrorKind::NotConnected
                | io::ErrorKind::UnexpectedEof => Some(FailureKind::Closed),
                _ => None,
            },
        }
    })
}

fn errno_kind(errno: Errno) -> Option<FailureKind> {
    match errno {
        Errno::ECONNREFUSED => Some(FailureKind::Refused),
        Errno::ENETUNREACH | Errno::EHOSTUNREACH | Errno::ENETDOWN | Errno::EHOSTDOWN => {
            Some(FailureKind::NotReachable)
        }
        Errno::ETIMEDOUT => Some(FailureKind::TimedOut),
        Errno::ECONNRESET | Errno::ECONNABORTED | Errno::EPIPE | Errno::ENOTCONN => {
            Some(FailureKind::Closed)
        }
        Errno::EACCES | Errno::EPERM => Some(FailureKind::NotPermitted),
        _ => None,
    }
}

/// proxmox-http turns the errors of resolving the host name and of connecting into text, and
/// proxmox-client the error of a failed TLS handshake, so most failures to connect are only told
/// by their text. Errors of the socket during the TLS handshake keep their type.
fn connect_kind(cause: &(dyn StdError + 'static)) -> FailureKind {
    if let Some(kind) = transport_kind(causes(cause)) {
        return kind;
    }
    let text = chain_texts(cause).join("\n");
    if text.contains("dns error") {
        return FailureKind::HostNotFound;
    }
    if let Some(kind) = os_error(&text).and_then(errno_kind) {
        return kind;
    }
    let reasons = openssl_reasons(cause, &text);
    if reasons
        .iter()
        .any(|reason| reason == "certificate verify failed")
    {
        FailureKind::Certificate
    } else if !reasons.is_empty() {
        FailureKind::Tls
    } else {
        FailureKind::Connect
    }
}

/// hyper keeps the cause of a failure after connecting typed.
fn client_kind(cause: &(dyn StdError + 'static)) -> FailureKind {
    transport_kind(causes(cause)).unwrap_or(FailureKind::Request)
}

fn api_kind(status: StatusCode, message: &str) -> FailureKind {
    match status {
        StatusCode::UNAUTHORIZED => FailureKind::Rejected,
        StatusCode::FORBIDDEN => FailureKind::Forbidden,
        StatusCode::NOT_FOUND => FailureKind::NotFound,
        StatusCode::NOT_IMPLEMENTED => FailureKind::NotImplemented,
        StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT => FailureKind::TimedOut,
        _ if status.as_u16() == FORWARDING_FAILED => FailureKind::NodeNotReachable,
        _ if message == placeholder(status) => FailureKind::NoMessage,
        StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE => FailureKind::BadAnswer,
        _ => FailureKind::Remote,
    }
}

/// The texts of an error and its sources.
fn chain_texts(err: &(dyn StdError + 'static)) -> Vec<String> {
    causes(err).map(|err| err.to_string()).collect()
}

/// The last OS error in `text`, whose code Rust prints independently of the locale.
fn os_error(text: &str) -> Option<Errno> {
    let (_, rest) = text.rsplit_once("(os error ")?;
    Some(Errno::from_raw(rest.split_once(')')?.0.parse().ok()?))
}

/// The host and port proxmox-http names in a failed connection.
fn connecting_to(text: &str) -> Option<Authority> {
    let (_, rest) = text.split_once("error connecting to ")?;
    let url = rest.split_whitespace().next()?;
    url.parse::<http::Uri>().ok()?.authority().cloned()
}

/// The distinct reasons of the OpenSSL errors of a failed TLS handshake: those of the error stack
/// in the causes of `cause`, or, as proxmox-client keeps only their text, those in `text`, which
/// are separated by ", " and have the form `error:CODE:LIBRARY:FUNCTION:REASON:FILE:LINE:DATA`.
fn openssl_reasons(cause: &(dyn StdError + 'static), text: &str) -> Vec<String> {
    let reasons: Vec<&str> =
        match causes(cause).find_map(|cause| cause.downcast_ref::<ErrorStack>()) {
            Some(stack) => stack
                .errors()
                .iter()
                .filter_map(|error| error.reason())
                .collect(),
            None => match text.split_once("OpenSSL Error: ") {
                Some((_, errors)) => errors
                    .split("error:")
                    .skip(1)
                    .filter_map(|error| error.split(':').nth(3))
                    .collect(),
                None => Vec::new(),
            },
        };
    let mut distinct: Vec<String> = Vec::new();
    for reason in reasons {
        if !reason.is_empty() && !distinct.iter().any(|known| known == reason) {
            distinct.push(reason.to_string());
        }
    }
    distinct
}

/// The innermost cause, without proxmox-http's `error connecting to URL - ` in front.
fn innermost(texts: &[String]) -> &str {
    let text = texts.last().map(String::as_str).unwrap_or_default();
    match text.strip_prefix("error connecting to ") {
        Some(rest) => rest.split_once(" - ").map(|(_, rest)| rest).unwrap_or(text),
        None => text,
    }
}

/// Describe a failed connection or a failure after connecting of the given kind.
fn failure_message(
    kind: FailureKind,
    cause: &(dyn StdError + 'static),
    endpoint: Option<&Endpoint>,
) -> String {
    let texts = chain_texts(cause);
    let text = texts.join("\n");

    // an endpoint that is being added is known as entered, maybe without the port
    let authority = connecting_to(&text)
        .or_else(|| endpoint.and_then(|endpoint| endpoint.authority.parse().ok()));
    let target = match (&authority, endpoint) {
        (Some(authority), _) => format!("'{authority}'"),
        (None, Some(endpoint)) => format!("'{}'", endpoint.authority),
        (None, None) => "the remote".to_string(),
    };

    match kind {
        FailureKind::HostNotFound => match &authority {
            Some(authority) => format!("the host name '{}' cannot be resolved", authority.host()),
            None => "the host name of the remote cannot be resolved".to_string(),
        },
        FailureKind::Refused => format!("{target} refused the connection"),
        FailureKind::NotReachable => format!("{target} is not reachable"),
        FailureKind::NotPermitted => format!(
            "connections to {target} are not permitted on the host of Proxmox Datacenter \
             Manager, for example by a firewall rule"
        ),
        FailureKind::TimedOut => format!("{target} did not answer"),
        // OpenSSL does not tell why the check failed, so the usual reasons are named
        FailureKind::Certificate => {
            let fingerprint =
                endpoint.map_or(Fingerprint::Unknown, |endpoint| endpoint.fingerprint);
            let problem = match fingerprint {
                Fingerprint::Stored(true) => {
                    "does not match the stored fingerprint - check whether the certificate changed"
                }
                Fingerprint::Stored(false) => {
                    "cannot be verified, for example because it has expired, is for another host \
                     name or is not signed by a trusted authority, and no fingerprint is stored \
                     for it"
                }
                Fingerprint::Given(true) => "does not match the given fingerprint",
                Fingerprint::Given(false) => {
                    "cannot be verified, for example because it has expired, is for another host \
                     name or is not signed by a trusted authority, and no fingerprint was given"
                }
                Fingerprint::Unknown => "cannot be verified or does not match the fingerprint",
            };
            format!("the certificate of {target} {problem}")
        }
        FailureKind::Tls => format!(
            "TLS handshake with {target} failed - {}",
            openssl_reasons(cause, &text).join(", ")
        ),
        FailureKind::Closed => format!("{target} closed the connection before answering"),
        FailureKind::Request => format!("request to {target} failed - {}", innermost(&texts)),
        _ => format!("connection to {target} failed - {}", innermost(&texts)),
    }
}

/// Describe an error the remote answered with.
fn answer_message(kind: FailureKind, status: StatusCode, message: &str) -> String {
    match kind {
        FailureKind::Rejected => REJECTED_CREDENTIALS.to_string(),
        // the message of the remote names the path and the privilege, which the token lacks
        FailureKind::Forbidden => format!(
            "the remote refused the request because a privilege is missing - {}",
            message.trim_end()
        ),
        FailureKind::NotImplemented => format!(
            "the remote does not support this request - {}",
            message.trim_end()
        ),
        FailureKind::NodeNotReachable if message == placeholder(status) => forwarding_failure(None),
        // already described by the client of the remote
        FailureKind::NodeNotReachable => message.trim_end().to_string(),
        _ if message == placeholder(status) => format!(
            "the remote answered with HTTP error {} and no message",
            status.as_u16()
        ),
        _ => format!("the remote reported an error - {}", message.trim_end()),
    }
}

/// proxmox-client's message for an error without body, which the reason phrase of the status
/// line, for example of a forwarding failure of PVE, does not reach.
fn placeholder(status: StatusCode) -> String {
    format!("HTTP error {}", status.as_u16())
}

fn is_forwarding_placeholder(status: StatusCode, message: &str) -> bool {
    status.as_u16() == FORWARDING_FAILED && message == placeholder(status)
}

/// A PVE node forwards requests for other nodes to them, and answers with 595 if that fails.
fn forwarding_failure(path: Option<&str>) -> String {
    let node = path
        .and_then(|path| path.split_once("/nodes/"))
        .and_then(|(_, rest)| rest.split(['/', '?']).next())
        .filter(|node| !node.is_empty());
    match node {
        Some(node) => {
            let node = percent_encoding::percent_decode_str(node).decode_utf8_lossy();
            format!("the remote could not reach node '{node}' - it may be offline")
        }
        None => {
            "the remote could not reach the node for this request - it may be offline".to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An error with a chain of causes, like the ones of hyper-util and proxmox-http.
    #[derive(Debug)]
    struct Chain(String, Option<Box<Chain>>);

    impl fmt::Display for Chain {
        fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str(&self.0)
        }
    }

    impl StdError for Chain {
        fn source(&self) -> Option<&(dyn StdError + 'static)> {
            self.1.as_deref().map(|cause| cause as _)
        }
    }

    fn chain(texts: &[&str]) -> Box<Chain> {
        let mut error = None;
        for text in texts.iter().rev() {
            error = Some(Box::new(Chain(text.to_string(), error)));
        }
        error.unwrap()
    }

    /// The error of hyper-util and proxmox-http for a failed connection setup.
    fn connect(cause: &str) -> ClientError {
        ClientError::Connect(chain(&[
            "client error (Connect)",
            &format!("error connecting to https://pbs.example.com:8007/ - {cause}"),
        ]))
    }

    /// proxmox-client's error for a failed TLS handshake, which keeps only this text.
    fn tls(openssl: &str) -> ClientError {
        ClientError::Connect(
            format!(
                "Could not establish a TLS connection. Check whether the fingerprint matches or \
                 the certificate on the remote is valid. The system log might also contain more \
                 information. OpenSSL Error: {openssl}"
            )
            .into(),
        )
    }

    const VERIFY_FAILED: &str = "error:0A000086:SSL routines:\
        tls_post_process_server_certificate:certificate verify failed:\
        ../ssl/statem/statem_clnt.c:2124:";

    fn endpoint(fingerprint: Fingerprint) -> Endpoint {
        Endpoint::new("pbs.example.com:8007", fingerprint)
    }

    /// The sentence for a failed request to the endpoint.
    fn annotated(err: ClientError, fingerprint: Fingerprint) -> String {
        describe(&endpoint(fingerprint).annotate(err, None))
    }

    fn api(status: u16, message: &str) -> ClientError {
        ClientError::Api(StatusCode::from_u16(status).unwrap(), message.to_string())
    }

    #[test]
    fn connection_failures() {
        let dns = "dns error: failed to lookup address information: Name or service not known";
        let refused = "tcp connect error: Connection refused (os error 111)";
        for (cause, message) in [
            (dns, "the host name 'pbs.example.com' cannot be resolved"),
            (refused, "'pbs.example.com:8007' refused the connection"),
            (
                "tcp connect error: No route to host (os error 113)",
                "'pbs.example.com:8007' is not reachable",
            ),
            (
                "tcp connect error: Network is unreachable (os error 101)",
                "'pbs.example.com:8007' is not reachable",
            ),
            (
                "tcp connect error: Connection timed out (os error 110)",
                "'pbs.example.com:8007' did not answer",
            ),
            (
                "tcp connect error: Host is down (os error 112)",
                "'pbs.example.com:8007' is not reachable",
            ),
            (
                "tcp connect error: Connection reset by peer (os error 104)",
                "'pbs.example.com:8007' closed the connection before answering",
            ),
            (
                "tcp connect error: Operation not permitted (os error 1)",
                "connections to 'pbs.example.com:8007' are not permitted on the host of Proxmox \
                 Datacenter Manager, for example by a firewall rule",
            ),
            (
                "tcp connect error: Permission denied (os error 13)",
                "connections to 'pbs.example.com:8007' are not permitted on the host of Proxmox \
                 Datacenter Manager, for example by a firewall rule",
            ),
            (
                "tcp connect error: Cannot assign requested address (os error 99)",
                "connection to 'pbs.example.com:8007' failed - tcp connect error: Cannot assign \
                 requested address (os error 99)",
            ),
        ] {
            assert_eq!(
                annotated(connect(cause), Fingerprint::Stored(false)),
                message
            );
            // without an endpoint, the host and port come from the error
            assert_eq!(describe(&connect(cause)), message);
            // the variant keeps the client's own text in front
            let err = endpoint(Fingerprint::Unknown).annotate(connect(cause), None);
            assert_eq!(err.to_string(), format!("connection failed: {message}"));
        }
    }

    #[test]
    fn certificate_failures() {
        // a certificate that is not trusted, one for another name and an expired one fail alike
        for (fingerprint, problem) in [
            (
                Fingerprint::Stored(false),
                "cannot be verified, for example because it has expired, is for another host name \
                 or is not signed by a trusted authority, and no fingerprint is stored for it",
            ),
            (
                Fingerprint::Stored(true),
                "does not match the stored fingerprint - check whether the certificate changed",
            ),
            (
                Fingerprint::Given(false),
                "cannot be verified, for example because it has expired, is for another host name \
                 or is not signed by a trusted authority, and no fingerprint was given",
            ),
            (
                Fingerprint::Given(true),
                "does not match the given fingerprint",
            ),
            (
                Fingerprint::Unknown,
                "cannot be verified or does not match the fingerprint",
            ),
        ] {
            assert_eq!(
                annotated(tls(VERIFY_FAILED), fingerprint),
                format!("the certificate of 'pbs.example.com:8007' {problem}"),
            );
        }
        assert_eq!(
            describe(&tls(VERIFY_FAILED)),
            "the certificate of the remote cannot be verified or does not match the fingerprint",
        );
        // for example plain HTTP on the port
        let not_tls = "error:0A00010B:SSL routines:tls_validate_record_header:\
            wrong version number:../ssl/record/methods/tlsany_meth.c:77:";
        assert_eq!(
            annotated(tls(not_tls), Fingerprint::Stored(false)),
            "TLS handshake with 'pbs.example.com:8007' failed - wrong version number",
        );
        // every error of the stack counts, also for a failed verification further down
        let stack = format!(
            "error:0A000412:SSL routines:ssl3_read_bytes:sslv3 alert bad certificate:\
             ../ssl/record/rec_layer_s3.c:1605:SSL alert number 42, {VERIFY_FAILED}"
        );
        assert_eq!(
            annotated(tls(&stack), Fingerprint::Stored(true)),
            "the certificate of 'pbs.example.com:8007' does not match the stored fingerprint - \
             check whether the certificate changed",
        );
        let stack =
            format!("{not_tls}, {not_tls}, error:0A0000C1:SSL routines::no shared cipher::");
        assert_eq!(
            annotated(tls(&stack), Fingerprint::Unknown),
            "TLS handshake with 'pbs.example.com:8007' failed - wrong version number, no shared \
             cipher",
        );

        // the typed error stack, as the HTTP client of proxmox-http keeps it
        let stack = openssl::x509::X509::from_pem(b"not a certificate").unwrap_err();
        let reason = stack.errors()[0].reason().unwrap().to_string();
        let err = ClientError::Connect(Box::new(stack));
        assert_eq!(classify(&err), FailureKind::Tls);
        assert_eq!(
            annotated(err, Fingerprint::Stored(false)),
            format!("TLS handshake with 'pbs.example.com:8007' failed - {reason}"),
        );
        // without the error of hyper-util that tells a failed connection
        let err = http_client_error(anyhow::format_err!("frame too large"));
        assert!(matches!(err, ClientError::Client(_)));
    }

    /// An error of hyper-util with a cause that keeps its type, like hyper's errors after
    /// connecting and the errors of the socket during a TLS handshake.
    #[derive(Debug)]
    struct Typed(&'static str, io::Error);

    impl fmt::Display for Typed {
        fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str(self.0)
        }
    }

    impl StdError for Typed {
        fn source(&self) -> Option<&(dyn StdError + 'static)> {
            Some(&self.1)
        }
    }

    fn after_connecting(cause: io::Error) -> ClientError {
        ClientError::Client(Box::new(Typed("client error (SendRequest)", cause)))
    }

    #[test]
    fn failures_after_connecting() {
        let closed = "'pbs.example.com:8007' closed the connection before answering";
        for cause in [
            io::Error::from(io::ErrorKind::ConnectionReset),
            io::Error::from_raw_os_error(Errno::ECONNRESET as i32),
            io::Error::from(io::ErrorKind::UnexpectedEof),
        ] {
            assert_eq!(
                annotated(after_connecting(cause), Fingerprint::Unknown),
                closed
            );
        }
        let timeout = io::Error::new(
            io::ErrorKind::TimedOut,
            "timed out waiting for remote response body data",
        );
        assert_eq!(
            annotated(after_connecting(timeout), Fingerprint::Unknown),
            "'pbs.example.com:8007' did not answer",
        );
        // the socket failing during the TLS handshake
        let reset = ClientError::Connect(Box::new(Typed(
            "client error (Connect)",
            io::Error::from_raw_os_error(Errno::ECONNRESET as i32),
        )));
        assert_eq!(annotated(reset, Fingerprint::Stored(true)), closed);

        let other = ClientError::Client(chain(&["client error (SendRequest)", "frame too large"]));
        assert_eq!(
            describe(&other),
            "request to the remote failed - frame too large"
        );

        // proxmox-client's error for a failed read of the body of an answer
        let body = ClientError::Anyhow(
            anyhow::Error::new(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for remote response body data",
            ))
            .context("failed to retrieve response body"),
        );
        assert_eq!(classify(&body), FailureKind::TimedOut);
        assert_eq!(
            describe(&body),
            "failed to retrieve response body: timed out waiting for remote response body data",
        );
    }

    #[test]
    fn kinds_of_failures() {
        let unreachable = [
            (connect("dns error: x"), FailureKind::HostNotFound),
            (connect("x (os error 111)"), FailureKind::Refused),
            (connect("x (os error 113)"), FailureKind::NotReachable),
            (connect("x (os error 1)"), FailureKind::NotPermitted),
            (connect("x (os error 110)"), FailureKind::TimedOut),
            (connect("x"), FailureKind::Connect),
            (tls(VERIFY_FAILED), FailureKind::Certificate),
            (
                tls("error:0A00010B:SSL routines::wrong version number::"),
                FailureKind::Tls,
            ),
            (
                after_connecting(io::Error::from(io::ErrorKind::BrokenPipe)),
                FailureKind::Closed,
            ),
            (
                ClientError::Client(chain(&["client error (SendRequest)", "x"])),
                FailureKind::Request,
            ),
            (
                endpoint(Fingerprint::Unknown).timeout_error(60),
                FailureKind::TimedOut,
            ),
            (api(408, "Request Timeout"), FailureKind::TimedOut),
            (api(504, "Gateway Timeout"), FailureKind::TimedOut),
            (unreachable_error("x"), FailureKind::Connect),
        ];
        let api_answers = [
            (ClientError::Unauthorized, FailureKind::Rejected),
            (api(401, "x"), FailureKind::Rejected),
            (api(403, "x"), FailureKind::Forbidden),
            (api(404, "x"), FailureKind::NotFound),
            (api(501, "x"), FailureKind::NotImplemented),
            (api(500, "x"), FailureKind::Remote),
            (api(409, "x"), FailureKind::Remote),
        ];
        let other_answers = [
            (api(595, "HTTP error 595"), FailureKind::NodeNotReachable),
            (api(595, "x"), FailureKind::NodeNotReachable),
            (api(502, "HTTP error 502"), FailureKind::NoMessage),
            (api(502, "<html>Bad Gateway</html>"), FailureKind::BadAnswer),
            (api(503, "Service Unavailable"), FailureKind::BadAnswer),
            (
                ClientError::BadApi("x".into(), None),
                FailureKind::BadAnswer,
            ),
            (ClientError::UnexpectedData, FailureKind::BadAnswer),
            (
                ClientError::Authentication("no ticket in response".into()),
                FailureKind::BadAnswer,
            ),
            (
                ClientError::Ticket(proxmox_login::error::TicketError),
                FailureKind::BadAnswer,
            ),
        ];
        for (err, kind) in unreachable {
            assert_eq!(classify(&err), kind, "{err:?}");
            assert!(kind.is_unreachable() && !kind.is_answer(), "{kind:?}");
            // annotating keeps the kind
            let err = endpoint(Fingerprint::Unknown).annotate(err, None);
            assert_eq!(classify(&err), kind, "{err:?}");
        }
        for (err, kind) in api_answers {
            assert_eq!(classify(&err), kind, "{err:?}");
            assert!(kind.is_answer() && kind.is_api_answer(), "{kind:?}");
            assert!(!kind.is_unreachable(), "{kind:?}");
        }
        for (err, kind) in other_answers {
            assert_eq!(classify(&err), kind, "{err:?}");
            assert!(kind.is_answer() && !kind.is_api_answer(), "{kind:?}");
            assert!(!kind.is_unreachable(), "{kind:?}");
        }
        let other = ClientError::Other("missing response body");
        assert_eq!(classify(&other), FailureKind::Other);
        assert!(!FailureKind::Other.is_answer() && !FailureKind::Other.is_unreachable());

        assert_eq!(
            classify(&api(408, "Request Timeout")).status(),
            StatusCode::GATEWAY_TIMEOUT
        );
        assert_eq!(
            classify(&api(504, "Gateway Timeout")).status(),
            StatusCode::GATEWAY_TIMEOUT
        );
        assert_eq!(
            classify(&api(502, "<html>Bad Gateway</html>")).status(),
            StatusCode::BAD_GATEWAY
        );
        assert_eq!(
            classify(&api(503, "Service Unavailable")).status(),
            StatusCode::BAD_GATEWAY
        );

        let err = anyhow::Error::new(api(403, "x")).context("storages");
        assert_eq!(classify_error(&err), Some(FailureKind::Forbidden));
        assert_eq!(classify_error(&anyhow::format_err!("x")), None);
    }

    #[test]
    fn errors_of_the_remote() {
        for (err, message) in [
            (
                ClientError::Unauthorized,
                "authentication failed - the remote rejected the credentials",
            ),
            // neither the token nor its user
            (
                api(401, "no such token 'pdm' for user 'root@pam'\n"),
                "authentication failed - the remote rejected the credentials",
            ),
            (
                api(
                    403,
                    "Permission check failed (/nodes/pdmtest1, Sys.Audit)\n",
                ),
                "the remote refused the request because a privilege is missing - Permission check \
                 failed (/nodes/pdmtest1, Sys.Audit)",
            ),
            (
                api(403, "Permission check failed (/, Sys.Audit)\n"),
                "the remote refused the request because a privilege is missing - Permission check \
                 failed (/, Sys.Audit)",
            ),
            (
                api(500, "VM 100 is locked (backup)\n"),
                "the remote reported an error - VM 100 is locked (backup)",
            ),
            (
                api(501, "Method 'GET /nodes/pve1/foo' not implemented\n"),
                "the remote does not support this request - Method 'GET /nodes/pve1/foo' not \
                 implemented",
            ),
            (
                api(502, "HTTP error 502"),
                "the remote answered with HTTP error 502 and no message",
            ),
            (
                api(595, "HTTP error 595"),
                "the remote could not reach the node for this request - it may be offline",
            ),
            (
                ClientError::BadApi("expected json body, got text/html".into(), None),
                "unexpected answer from the remote - expected json body, got text/html",
            ),
            (
                ClientError::BadApi(
                    "failed to parse api response".into(),
                    Some(Box::new(Chain(
                        "expected ident at line 1 column 2".into(),
                        None,
                    ))),
                ),
                "unexpected answer from the remote - failed to parse api response: expected \
                 ident at line 1 column 2",
            ),
        ] {
            assert_eq!(describe(&err), message);
        }

        let annotated_401 = endpoint(Fingerprint::Unknown)
            .annotate(api(401, "no such token 'pdm' for user 'root@pam'\n"), None);
        assert_eq!(
            describe(&annotated_401),
            "authentication failed - the remote rejected the credentials"
        );
        match annotated_401 {
            ClientError::Api(status, message) => {
                assert_eq!(status, StatusCode::UNAUTHORIZED);
                assert!(!message.contains("pdm") && !message.contains("root@pam"));
            }
            other => panic!("unexpected annotated error: {other:?}"),
        }
    }

    #[test]
    fn annotating_keeps_what_callers_match() {
        let path = "/api2/extjs/nodes/pve2/qemu/100/status/current";
        match endpoint(Fingerprint::Unknown).annotate(api(595, "HTTP error 595"), Some(path)) {
            ClientError::Api(status, message) => {
                assert_eq!(status.as_u16(), 595);
                assert_eq!(
                    message,
                    "the remote could not reach node 'pve2' - it may be offline"
                );
                let err = ClientError::Api(status, message);
                assert_eq!(
                    describe(&err),
                    "the remote could not reach node 'pve2' - it may be offline",
                );
            }
            err => panic!("unexpected variant: {err:?}"),
        }
        assert!(matches!(
            endpoint(Fingerprint::Unknown).annotate(api(501, "not implemented\n"), Some(path)),
            ClientError::Api(StatusCode::NOT_IMPLEMENTED, message) if message == "not implemented"
        ));
        // a 401 keeps its status, the client's own "unauthorized" would read like PDM's
        assert!(matches!(
            endpoint(Fingerprint::Stored(true)).annotate(ClientError::Unauthorized, None),
            ClientError::Api(StatusCode::UNAUTHORIZED, message)
                if message == "authentication failed - the remote rejected the credentials"
        ));

        // a second endpoint does not replace the description of the first one
        let err = endpoint(Fingerprint::Stored(true)).annotate(connect("dns error: x"), None);
        let err = Endpoint::new("other.example.com:8007", Fingerprint::Unknown).annotate(err, None);
        assert!(matches!(err, ClientError::Connect(_)));
        assert_eq!(
            describe(&err),
            "the host name 'pbs.example.com' cannot be resolved"
        );
    }

    #[test]
    fn forwarding_failures_name_the_node() {
        for (path, message) in [
            (
                "/api2/extjs/nodes/pve2/qemu/100/status/current",
                "the remote could not reach node 'pve2' - it may be offline",
            ),
            (
                "/api2/json/nodes/pve2?timeframe=hour",
                "the remote could not reach node 'pve2' - it may be offline",
            ),
            // the path is taken from the request URL, which has the node percent-encoded
            (
                "/api2/json/nodes/pve%2D2/status",
                "the remote could not reach node 'pve-2' - it may be offline",
            ),
            (
                "/api2/json/cluster/resources",
                "the remote could not reach the node for this request - it may be offline",
            ),
        ] {
            assert_eq!(forwarding_failure(Some(path)), message, "path: {path}");
        }
    }

    #[test]
    fn requests_that_time_out() {
        let err = endpoint(Fingerprint::Unknown).timeout_error(60);
        assert!(matches!(err, ClientError::Client(_)));
        assert_eq!(
            describe(&err),
            "'pbs.example.com:8007' did not answer within 60 seconds"
        );
        // a second endpoint does not replace it
        let err = Endpoint::new("other.example.com:8007", Fingerprint::Unknown).annotate(err, None);
        assert_eq!(
            describe(&err),
            "'pbs.example.com:8007' did not answer within 60 seconds"
        );
    }

    #[test]
    fn requests_not_retried_during_the_back_off() {
        let reason =
            describe(&endpoint(Fingerprint::Unknown).annotate(connect("x (os error 111)"), None));
        assert_eq!(reason, "'pbs.example.com:8007' refused the connection");
        assert_eq!(describe(&unreachable_error(&reason)), reason);
        // reasons stored by older versions
        assert_eq!(
            describe(&unreachable_error(
                "connection failed: client error (Connect)"
            )),
            "client error (Connect)",
        );
        assert_eq!(
            describe(&unreachable_error(
                "the remote did not answer within 60 seconds"
            )),
            "the remote did not answer within 60 seconds",
        );
    }

    #[test]
    fn described_errors_keep_their_context() {
        let err = anyhow::Error::new(api(403, "Permission check failed (/, Sys.Audit)\n"))
            .context("storages");
        assert_eq!(
            describe_error(&err),
            "storages: the remote refused the request because a privilege is missing - \
             Permission check failed (/, Sys.Audit)",
        );
        let err = anyhow::Error::new(
            endpoint(Fingerprint::Unknown).annotate(connect("x (os error 111)"), None),
        );
        assert_eq!(
            describe_error(&err),
            "'pbs.example.com:8007' refused the connection",
        );
        let err = anyhow::format_err!("remote 'a' is not a pbs remote");
        assert_eq!(describe_error(&err), "remote 'a' is not a pbs remote");
    }

    #[test]
    fn answers_of_the_api() {
        for (err, status, message) in [
            (
                connect("x (os error 111)"),
                502,
                "'pbs.example.com:8007' refused the connection",
            ),
            (
                tls(VERIFY_FAILED),
                502,
                "the certificate of the remote cannot be verified or does not match the \
                 fingerprint",
            ),
            (
                endpoint(Fingerprint::Unknown).timeout_error(60),
                504,
                "'pbs.example.com:8007' did not answer within 60 seconds",
            ),
            (
                connect("x (os error 110)"),
                504,
                "'pbs.example.com:8007' did not answer",
            ),
            (
                ClientError::Unauthorized,
                502,
                "authentication failed - the remote rejected the credentials",
            ),
            (
                api(403, "Permission check failed (/, Sys.Audit)\n"),
                502,
                "the remote refused the request because a privilege is missing - Permission check \
                 failed (/, Sys.Audit)",
            ),
            (
                api(595, "HTTP error 595"),
                502,
                "the remote could not reach the node for this request - it may be offline",
            ),
            (
                api(502, "HTTP error 502"),
                502,
                "the remote answered with HTTP error 502 and no message",
            ),
            (
                api(502, "<html>Bad Gateway</html>"),
                502,
                "the remote reported an error - <html>Bad Gateway</html>",
            ),
            (
                api(503, "Service Unavailable"),
                502,
                "the remote reported an error - Service Unavailable",
            ),
            (
                api(504, "Gateway Timeout"),
                504,
                "the remote reported an error - Gateway Timeout",
            ),
            (
                api(408, "Request Timeout"),
                504,
                "the remote reported an error - Request Timeout",
            ),
            (
                ClientError::BadApi("expected json body, got text/html".into(), None),
                502,
                "unexpected answer from the remote - expected json body, got text/html",
            ),
            (
                api(501, "Method 'GET /x' not implemented\n"),
                501,
                "the remote does not support this request - Method 'GET /x' not implemented",
            ),
            (
                api(404, "no such guest\n"),
                404,
                "the remote reported an error - no such guest",
            ),
            (
                api(500, "VM 100 is locked (backup)\n"),
                400,
                "the remote reported an error - VM 100 is locked (backup)",
            ),
            (
                api(409, "conflict\n"),
                400,
                "the remote reported an error - conflict",
            ),
        ] {
            let err = into_http_error(anyhow::Error::new(err).context("listing guests"))
                .downcast::<HttpError>()
                .unwrap();
            assert_eq!(err.code.as_u16(), status, "{message}");
            assert_eq!(err.message, format!("listing guests: {message}"));
        }

        // already an answer, or no failed request to a remote
        let err = into_http_error(HttpError::new(StatusCode::NOT_FOUND, "x".into()));
        assert_eq!(
            err.downcast::<HttpError>().unwrap().code,
            StatusCode::NOT_FOUND
        );
        let err = into_http_error(anyhow::format_err!("no such remote"));
        assert!(!err.is::<HttpError>());

        let err = http_error(
            "ceph cluster c: failed to list pools",
            &api(403, "x").into(),
        )
        .downcast::<HttpError>()
        .unwrap();
        assert_eq!(err.code, StatusCode::BAD_GATEWAY);
        assert_eq!(
            err.message,
            "ceph cluster c: failed to list pools - the remote refused the request because a \
             privilege is missing - x"
        );
        let err = http_error("check failed", &anyhow::format_err!("no such node"))
            .downcast::<HttpError>()
            .unwrap();
        assert_eq!(err.code, StatusCode::BAD_REQUEST);
        assert_eq!(err.message, "check failed - no such node");
    }

    /// A remote that is being added is known by the host name as entered, maybe without the port.
    #[test]
    fn errors_of_a_remote_that_is_being_added() {
        let entered = Endpoint::new("pbs.example.com", Fingerprint::Unknown);
        for (err, message) in [
            (
                anyhow::Error::new(ClientError::Unauthorized),
                "authentication failed - the remote rejected the credentials",
            ),
            (
                anyhow::Error::new(connect("x (os error 111)")).context("could not login"),
                "could not login: 'pbs.example.com:8007' refused the connection",
            ),
            (
                anyhow::Error::new(tls(VERIFY_FAILED)),
                "the certificate of 'pbs.example.com' cannot be verified or does not match the \
                 fingerprint",
            ),
            (
                anyhow::Error::new(api(403, "Permission check failed (/, Sys.Audit)\n")),
                "the remote refused the request because a privilege is missing - Permission check \
                 failed (/, Sys.Audit)",
            ),
        ] {
            assert_eq!(entered.describe_error(&err), message);
        }
    }

    /// The real errors of proxmox-client for a closed port and a dropped connection, to notice
    /// when hyper-util or proxmox-http change what they report.
    #[tokio::test]
    async fn real_connection_failures() {
        use proxmox_client::HttpApiClient;
        use tokio::io::AsyncReadExt;

        let closed = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap()
        };
        let client = proxmox_client::Client::new(format!("http://{closed}").parse().unwrap());
        client.set_authentication(proxmox_client::Token {
            userid: "root@pam!test".into(),
            value: "test".into(),
            prefix: "PBSAPIToken".into(),
            perl_compat: false,
        });
        let err = client
            .request(http::Method::GET, "/", None::<()>)
            .await
            .err()
            .unwrap();
        assert_eq!(describe(&err), format!("'{closed}' refused the connection"),);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0; 1024];
            let _ = socket.read(&mut buffer).await;
        });
        let client = proxmox_client::Client::new(format!("http://{address}").parse().unwrap());
        client.set_authentication(proxmox_client::Token {
            userid: "root@pam!test".into(),
            value: "test".into(),
            prefix: "PBSAPIToken".into(),
            perl_compat: false,
        });
        let err = client
            .request(http::Method::GET, "/", None::<()>)
            .await
            .err()
            .unwrap();
        assert_eq!(
            Endpoint::new(address.to_string(), Fingerprint::Unknown)
                .annotate(err, None)
                .to_string(),
            format!("'{address}' closed the connection before answering"),
        );
    }
}
