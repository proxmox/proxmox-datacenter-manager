use std::pin::pin;
use std::sync::Arc;
use std::sync::OnceLock;

use anyhow::{Error, bail, format_err};
use nix::sys::stat::Mode;
use serde_json::{Value, json};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::mpsc::{self, Sender};
use tokio::sync::oneshot;

use proxmox_daemon::command_socket::CommandSocket;

use pdm_api_types::RemoteMetricCollectionStatus;
use pdm_buildcfg::PDM_STATE_DIR_M;

mod local_collection_task;
mod remote_collection_task;
pub mod rrd_cache;
mod rrd_task;
mod state;
pub mod top_entities;

use remote_collection_task::{ControlMsg, RemoteMetricCollectionTask};
use rrd_cache::RrdCache;

use crate::context::PdmApplication;
use crate::metric_collection::local_collection_task::LocalMetricCollectionTask;

const RRD_CACHE_BASEDIR: &str = concat!(PDM_STATE_DIR_M!(), "/rrdb");

static CONTROL_MESSAGE_TX: OnceLock<Sender<ControlMsg>> = OnceLock::new();
const RELOAD_INTERVAL_COMMAND: &str = "metric-collection-reload-interval";

/// Initialize the RRD cache
pub fn init() -> Result<(), Error> {
    let file_options = proxmox_product_config::default_create_options();
    let mode = Mode::from_bits_truncate(0o0750);
    let dir_options = file_options.perm(mode);

    let cache = RrdCache::new(RRD_CACHE_BASEDIR, dir_options, file_options)?;
    rrd_cache::set_cache(Arc::new(cache))?;

    Ok(())
}

/// Start the metric collection task.
pub fn start_task(app: PdmApplication) -> Result<(), Error> {
    let (metric_data_tx, metric_data_rx) = mpsc::channel(128);

    let cache = rrd_cache::get_cache();
    tokio::spawn(async move {
        let rrd_task_future = pin!(rrd_task::store_in_rrd_task(cache, metric_data_rx));
        let abort_future = pin!(proxmox_daemon::shutdown_future());
        futures::future::select(rrd_task_future, abort_future).await;
    });

    let (trigger_collection_tx, trigger_collection_rx) = mpsc::channel(128);
    if CONTROL_MESSAGE_TX.set(trigger_collection_tx).is_err() {
        bail!("control message sender already set");
    }

    let metric_data_tx_clone = metric_data_tx.clone();
    tokio::spawn(async move {
        let metric_collection_task_future = pin!(async move {
            match RemoteMetricCollectionTask::new(app, metric_data_tx_clone, trigger_collection_rx)
            {
                Ok(mut task) => task.run().await,
                Err(err) => log::error!("could not start metric collection task: {err}"),
            }
        });

        let abort_future = pin!(proxmox_daemon::shutdown_future());
        futures::future::select(metric_collection_task_future, abort_future).await;
    });

    tokio::spawn(async move {
        let metric_collection_task_future =
            pin!(async move { LocalMetricCollectionTask::new(metric_data_tx).run().await });

        let abort_future = pin!(proxmox_daemon::shutdown_future());
        futures::future::select(metric_collection_task_future, abort_future).await;
    });

    Ok(())
}

/// Schedule metric collection for the given remote IDs as soon as possible.
///
/// If `wait` is `true`, this function waits for the completion of the requested
/// metric collection run.
///
/// Has no effect if the tx end of the channel has not been initialized yet.
/// Returns an error if the mpsc channel has been closed already, or if it is
/// full and `wait` is `false`.
pub async fn trigger_remote_metric_collection(
    remotes: Vec<String>,
    wait: bool,
) -> Result<(), Error> {
    if remotes.is_empty() {
        return Ok(());
    }

    if let Some(sender) = CONTROL_MESSAGE_TX.get() {
        let message = |done| ControlMsg::TriggerMetricCollection(remotes, done);
        send_trigger(sender, message, wait).await?;
    }

    Ok(())
}

/// Collect the newest metrics of a remote for a view of them and wait for its completion.
///
/// Views request this whenever they load. Unlike [`trigger_remote_metric_collection`], the remote
/// is skipped if its last collection attempt ended shortly before or failed recently, so views of
/// an unreachable remote do not keep the collection task busy.
///
/// Has no effect if the tx end of the channel has not been initialized yet.
/// Returns an error if the mpsc channel has been closed already.
pub async fn collect_metrics_for_view(remote: String) -> Result<(), Error> {
    if let Some(sender) = CONTROL_MESSAGE_TX.get() {
        let message = |done| ControlMsg::CollectForView(remote, done);
        send_trigger(sender, message, true).await?;
    }

    Ok(())
}

/// The command of the API daemon's command socket that drops the state of a removed remote.
const FORGET_REMOTE_COMMAND: &str = "metric-collection-forget-remote";

/// Drop the metric collection state of a removed remote, so that a new remote with the same ID
/// does not show it as its own.
///
/// The collection task runs in the API daemon, while remotes are removed in the privileged daemon
/// or the admin CLI, which pass this on through the command socket of the API daemon. Does not
/// wait for the state to be dropped, but a collection requested afterwards sees it dropped.
pub async fn forget_remote(remote: String) -> Result<(), Error> {
    if let Some(sender) = CONTROL_MESSAGE_TX.get() {
        sender.send(ControlMsg::ForgetRemote(remote)).await?;
        return Ok(());
    }

    crate::send_api_command(&forget_remote_command(&remote)).await
}

pub(crate) async fn reload_interval() -> Result<(), Error> {
    crate::send_api_command(&json!({ "command": RELOAD_INTERVAL_COMMAND })).await
}

/// Register the commands through which configuration writers notify the collector.
pub fn register_commands(command_socket: &mut CommandSocket) -> Result<(), Error> {
    command_socket.register_command(RELOAD_INTERVAL_COMMAND.to_string(), |_| {
        queue_command(control_sender()?, ControlMsg::ReloadInterval)
    })?;
    command_socket.register_command(FORGET_REMOTE_COMMAND.to_string(), |args| {
        queue_forget_remote(control_sender()?, args)
    })
}

fn control_sender() -> Result<&'static Sender<ControlMsg>, Error> {
    CONTROL_MESSAGE_TX
        .get()
        .ok_or_else(|| format_err!("the metric collection is not running"))
}

fn queue_command(sender: &Sender<ControlMsg>, message: ControlMsg) -> Result<Value, Error> {
    sender.try_send(message).map_err(|err| match err {
        TrySendError::Full(_) => format_err!("the metric collection control queue is full"),
        TrySendError::Closed(_) => format_err!("the metric collection is not running"),
    })?;
    Ok(Value::Null)
}

/// The command that [`forget_remote`] sends to the command socket of the API daemon.
fn forget_remote_command(remote: &str) -> Value {
    json!({ "command": FORGET_REMOTE_COMMAND, "args": { "remote": remote } })
}

/// Handle the arguments of the command of [`forget_remote_command`]. The message is queued before
/// the command is answered, so it comes before a collection that a later add of the remote asks
/// for.
fn queue_forget_remote(sender: &Sender<ControlMsg>, args: Option<&Value>) -> Result<Value, Error> {
    let remote = args
        .and_then(|args| args["remote"].as_str())
        .ok_or_else(|| format_err!("no remote given"))?;
    queue_command(sender, ControlMsg::ForgetRemote(remote.to_string()))
}

async fn send_trigger(
    sender: &Sender<ControlMsg>,
    message: impl FnOnce(oneshot::Sender<()>) -> ControlMsg,
    wait: bool,
) -> Result<(), Error> {
    let (done_sender, done_receiver) = oneshot::channel();
    let message = message(done_sender);

    if wait {
        sender.send(message).await?;
        done_receiver.await?;
    } else {
        // A best-effort trigger must not stall its caller behind a full control queue. The next
        // periodic collection run covers the remote anyway.
        sender.try_send(message).map_err(|err| match err {
            TrySendError::Full(_) => {
                format_err!("too many pending metric collection requests, try again later")
            }
            closed => closed.into(),
        })?;
    }

    Ok(())
}

/// Get each remote's metric collection status.
pub fn remote_metric_collection_status() -> Result<Vec<RemoteMetricCollectionStatus>, Error> {
    let (remotes, _) = pdm_config::remotes::config()?;
    let state = remote_collection_task::load_state()?;

    let mut result = Vec::new();

    for remote in crate::api::remotes::RemoteIterator::from_config(remotes).into_names() {
        if let Some(status) = state.get_status(&remote) {
            result.push(RemoteMetricCollectionStatus {
                remote,
                error: status.error.clone(),
                last_collection: status.last_collection,
            })
        }
    }

    Ok(result)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn forget_remote_through_the_command_socket() {
        let (sender, mut receiver) = mpsc::channel(2);
        let (done_sender, _done_receiver) = oneshot::channel();
        sender
            .try_send(ControlMsg::TriggerMetricCollection(
                vec!["pve-1".into()],
                done_sender,
            ))
            .unwrap();

        // the handler takes what the other processes send, and queues it after earlier messages
        let command = forget_remote_command("pve-1");
        assert_eq!(command["command"], FORGET_REMOTE_COMMAND);
        queue_forget_remote(&sender, command.get("args")).unwrap();
        assert!(matches!(
            receiver.try_recv(),
            Ok(ControlMsg::TriggerMetricCollection(remotes, _)) if remotes == ["pve-1"]
        ));
        assert!(matches!(
            receiver.try_recv(),
            Ok(ControlMsg::ForgetRemote(remote)) if remote == "pve-1"
        ));

        assert!(queue_forget_remote(&sender, None).is_err());
        assert!(queue_forget_remote(&sender, Some(&json!({ "remote": 1 }))).is_err());
        // a full queue is an error for the removal to log, not a wait inside the command socket
        for _ in 0..2 {
            queue_forget_remote(&sender, command.get("args")).unwrap();
        }
        assert!(queue_forget_remote(&sender, command.get("args")).is_err());
    }

    #[test]
    fn acknowledge_interval_reload_only_when_queued() {
        let (sender, mut receiver) = mpsc::channel(1);
        assert_eq!(
            queue_command(&sender, ControlMsg::ReloadInterval).unwrap(),
            Value::Null
        );
        let full = queue_command(&sender, ControlMsg::ReloadInterval).unwrap_err();
        assert!(full.to_string().contains("queue is full"));
        assert!(matches!(
            receiver.try_recv(),
            Ok(ControlMsg::ReloadInterval)
        ));
        drop(receiver);
        let closed = queue_command(&sender, ControlMsg::ReloadInterval).unwrap_err();
        assert!(closed.to_string().contains("not running"));
    }

    #[tokio::test]
    async fn best_effort_trigger_does_not_wait_for_queue_capacity() {
        let (sender, _receiver) = mpsc::channel(1);
        let (done_sender, _done_receiver) = oneshot::channel();
        sender
            .try_send(ControlMsg::TriggerMetricCollection(
                vec!["pve-b".into()],
                done_sender,
            ))
            .unwrap();

        let result = tokio::time::timeout(
            Duration::from_millis(100),
            send_trigger(
                &sender,
                |done| ControlMsg::TriggerMetricCollection(vec!["pve-a".into()], done),
                false,
            ),
        )
        .await
        .expect("best-effort trigger waited for a full control queue");

        let error = result.expect_err("a full control queue must reject the trigger");
        assert!(error.to_string().contains("too many pending"));
    }
}
