//! Task commands and helpers for commands waiting for a task.

use std::fmt;

use anyhow::{Error, bail};
use serde::Serialize;

use proxmox_router::cli::{OutputFormat, format_and_print_result};

use pdm_api_types::TaskStateType;

use crate::env;

/// Show the UPID of a task the command is going to wait for.
pub fn print_upid(upid: &impl fmt::Display) {
    if env().format_args.output_format == OutputFormat::Text {
        println!("upid: {upid}");
    } else {
        // keep stdout parseable, but show the UPID in case the wait is interrupted
        eprintln!("upid: {upid}");
    }
}

/// Print the status of an ended task and fail unless it finished OK or with warnings.
pub fn report_result(status: &impl Serialize, exitstatus: &str) -> Result<(), Error> {
    let output_format = env().format_args.output_format;
    if output_format != OutputFormat::Text {
        format_and_print_result(status, &output_format.to_string());
    }

    check_result(exitstatus)?;

    if output_format == OutputFormat::Text {
        println!("Task finished: {exitstatus}");
    }
    Ok(())
}

/// Fail unless a task finished OK or with warnings.
pub fn check_result(exitstatus: &str) -> Result<(), Error> {
    match TaskStateType::new_from_str(exitstatus) {
        TaskStateType::OK | TaskStateType::Warning => Ok(()),
        TaskStateType::Error => bail!("task failed - {exitstatus}"),
        TaskStateType::Unknown => bail!("task ended with an unknown status"),
    }
}
