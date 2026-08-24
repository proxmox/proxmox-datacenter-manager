use serde_json::{Value, json};

use proxmox_router::cli::{
    CliCommand, CliCommandMap, CommandLineInterface, OUTPUT_FORMAT, format_and_print_result_full,
    get_output_format,
};
use proxmox_router::{ApiHandler, RpcEnvironment};
use proxmox_schema::api;

pub fn cli() -> CommandLineInterface {
    CliCommandMap::new()
        .insert("get", CliCommand::new(&API_METHOD_SUPPORT_STATUS))
        .insert("update", CliCommand::new(&API_METHOD_UPDATE_SUPPORT_STATUS))
        .into()
}

#[api(
    input: {
        properties: {
            "output-format": {
                schema: OUTPUT_FORMAT,
                optional: true,
            },
        }
    }
)]
/// Get the support status information.
async fn support_status(
    param: Value,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<(), anyhow::Error> {
    let info = &server::api::nodes::subscription::API_METHOD_GET_SUBSCRIPTION;

    let mut data = match info.handler {
        ApiHandler::Async(handler) => (handler)(json!({}), info, rpcenv).await?,
        _ => unreachable!(),
    };

    let output_format = get_output_format(&param);

    format_and_print_result_full(
        &mut data,
        &info.returns,
        &output_format,
        &Default::default(),
    );
    Ok(())
}

#[api(
    input: {
        properties: {
            "output-format": {
                schema: OUTPUT_FORMAT,
                optional: true,
            },
        }
    }
)]
/// Update the support status information.
async fn update_support_status(
    param: Value,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<(), anyhow::Error> {
    let info = &server::api::nodes::subscription::API_METHOD_CHECK_SUBSCRIPTION;

    let mut data = match info.handler {
        ApiHandler::Async(handler) => (handler)(json!({}), info, rpcenv).await?,
        _ => unreachable!(),
    };

    let output_format = get_output_format(&param);

    format_and_print_result_full(
        &mut data,
        &info.returns,
        &output_format,
        &Default::default(),
    );
    Ok(())
}
