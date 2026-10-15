use anyhow::Error;
use serde_json::{Value, json};

use proxmox_router::cli::{
    CliCommand, CliCommandMap, CommandLineInterface, OUTPUT_FORMAT, format_and_print_result_full,
    get_output_format,
};
use proxmox_router::{ApiHandler, RpcEnvironment};
use proxmox_schema::api;

use server::api::nodes::config as node_config;

pub fn cli() -> CommandLineInterface {
    CliCommandMap::new()
        .insert("show", CliCommand::new(&API_METHOD_SHOW_NODE_CONFIG))
        .insert(
            "update",
            CliCommand::new(&node_config::API_METHOD_UPDATE_NODE_CONFIG)
                .fixed_param("node", "localhost".to_string()),
        )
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
/// Show the node configuration.
fn show_node_config(param: Value, rpcenv: &mut dyn RpcEnvironment) -> Result<(), Error> {
    let info = &node_config::API_METHOD_GET_NODE_CONFIG;
    let mut data = match info.handler {
        ApiHandler::Sync(handler) => (handler)(json!({}), info, rpcenv)?,
        _ => unreachable!(),
    };

    format_and_print_result_full(
        &mut data,
        &info.returns,
        &get_output_format(&param),
        &Default::default(),
    );
    Ok(())
}
