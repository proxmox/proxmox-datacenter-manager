//! Update summary commands.

use anyhow::Error;

use proxmox_router::cli::{
    CliCommand, CliCommandMap, CommandLineInterface, OutputFormat, format_and_print_result,
};
use proxmox_schema::api;

use pdm_api_types::VIEW_ID_SCHEMA;
use pdm_api_types::folders::FOLDER_PATH_SCHEMA;
use pdm_api_types::remote_updates::{
    NodeUpdateStatus, ProductRepositoryStatus, RemoteUpdateStatus,
};

use crate::{client, env, tasks};

pub fn cli() -> CommandLineInterface {
    CliCommandMap::new()
        .insert("summary", CliCommand::new(&API_METHOD_UPDATE_SUMMARY))
        .insert(
            "refresh",
            CliCommand::new(&API_METHOD_REFRESH_UPDATE_SUMMARY),
        )
        .into()
}

#[api(
    input: {
        properties: {
            view: {
                schema: VIEW_ID_SCHEMA,
                optional: true,
            },
            folder: {
                schema: FOLDER_PATH_SCHEMA,
                optional: true,
            },
        },
    },
)]
/// Show the pending updates and the repository status of all remote nodes.
///
/// The summary shows the state of the last refresh, see 'updates refresh'.
async fn update_summary(view: Option<String>, folder: Option<String>) -> Result<(), Error> {
    let summary = client()?
        .remote_update_summary(view.as_deref(), folder.as_deref())
        .await?;

    let output_format = env().format_args.output_format;
    if output_format != OutputFormat::Text {
        format_and_print_result(&summary, &output_format.to_string());
        return Ok(());
    }

    if summary.remotes.is_empty() {
        println!("No remotes found.");
        return Ok(());
    }

    let mut remotes: Vec<_> = summary.remotes.iter().collect();
    remotes.sort_by(|a, b| a.0.cmp(b.0));
    for (remote, entry) in remotes {
        match entry.status {
            RemoteUpdateStatus::Success => println!("{remote}:"),
            RemoteUpdateStatus::Unknown => {
                println!("{remote}: not polled yet");
                continue;
            }
            RemoteUpdateStatus::Error => {
                let message = entry.status_message.as_deref().unwrap_or("unknown error");
                println!("{remote}: failed to retrieve update status - {message}");
                continue;
            }
        }

        let mut nodes: Vec<_> = entry.nodes.iter().collect();
        nodes.sort_by(|a, b| a.0.cmp(b.0));
        for (node, info) in nodes {
            if info.status == NodeUpdateStatus::Error {
                let message = info.status_message.as_deref().unwrap_or("unknown error");
                println!("    {node}: failed to retrieve update status - {message}");
                continue;
            }

            match info.number_of_updates {
                0 => println!("    {node}: up-to-date"),
                1 => println!("    {node}: 1 update pending"),
                count => println!("    {node}: {count} updates pending"),
            }
            println!("        {}", repository_status_text(info.repository_status));
            println!(
                "        last refresh: {}",
                crate::time::format_epoch_lossy(info.last_refresh)
            );
        }
    }
    Ok(())
}

fn repository_status_text(status: ProductRepositoryStatus) -> &'static str {
    match status {
        ProductRepositoryStatus::Ok => "production-ready enterprise repository enabled",
        ProductRepositoryStatus::NonProductionReady => "non-production-ready repositories enabled",
        ProductRepositoryStatus::MissingSubscriptionForEnterprise => {
            "enterprise repository configured, but missing subscription"
        }
        ProductRepositoryStatus::NoProductRepository => "no product repository configured",
        ProductRepositoryStatus::Error => "errors in the repository configuration",
    }
}

#[api]
/// Refresh the update summary of all remotes.
///
/// Queries all remotes for their pending updates and repository status and waits until done. This
/// does not update the package lists on the remotes.
async fn refresh_update_summary() -> Result<(), Error> {
    let client = client()?;
    let upid = client.refresh_remote_update_summary().await?;
    tasks::wait_for_local(&client, &upid.to_string()).await
}
