use anyhow::{Error, bail};
use pdm_api_types::folders::{
    DeletableFolderProperty, FOLDER_PATH_SCHEMA, FOLDER_REMOTES_SCHEMA, Folder, FolderUpdater,
};
use proxmox_config_digest::PROXMOX_CONFIG_DIGEST_SCHEMA;
use proxmox_router::cli::{
    CliCommand, CliCommandMap, CommandLineInterface, OutputFormat, format_and_print_result,
};
use proxmox_schema::api;

use crate::{client, env};

pub fn cli() -> CommandLineInterface {
    CliCommandMap::new()
        .insert("list", CliCommand::new(&API_METHOD_LIST_FOLDERS))
        .insert(
            "show",
            CliCommand::new(&API_METHOD_SHOW_FOLDER).arg_param(&["folder"]),
        )
        .insert(
            "add",
            CliCommand::new(&API_METHOD_ADD_FOLDER).arg_param(&["folder"]),
        )
        .insert(
            "update",
            CliCommand::new(&API_METHOD_UPDATE_FOLDER).arg_param(&["folder"]),
        )
        .insert(
            "delete",
            CliCommand::new(&API_METHOD_DELETE_FOLDER).arg_param(&["folder"]),
        )
        .into()
}

fn json_result(
    data: &impl serde::Serialize,
    digest: Option<pdm_client::ConfigDigest>,
    with_digest: bool,
) -> Result<serde_json::Value, Error> {
    Ok(if with_digest {
        serde_json::json!({"data": data, "digest": digest})
    } else {
        serde_json::to_value(data)?
    })
}

fn digest_line(digest: Option<pdm_client::ConfigDigest>) -> String {
    let value = digest.map(serde_json::Value::from);
    format!(
        "Digest: {}",
        value
            .as_ref()
            .and_then(|v| v.as_str())
            .unwrap_or("unavailable")
    )
}

fn list_row(entry: &pdm_api_types::folders::FolderListEntry) -> String {
    let marker = if entry.ancestor_only {
        "\t(ancestor only)"
    } else {
        ""
    };
    format!("{}{marker}", entry.folder.path)
}

#[api(
    input: {
        properties: {
            "with-digest": {
                description: "Include the configuration revision.",
                type: bool,
                optional: true,
                default: false,
            },
        }
    }
)]
/// List remote folders.
async fn list_folders(with_digest: bool) -> Result<(), Error> {
    let (entries, digest) = client()?.list_folders().await?;
    let format = env().format_args.output_format;
    if format == OutputFormat::Text {
        for entry in &entries {
            println!("{}", list_row(entry));
        }
        if with_digest {
            println!("{}", digest_line(digest));
        }
    } else {
        format_and_print_result(
            &json_result(&entries, digest, with_digest)?,
            &format.to_string(),
        );
    }
    Ok(())
}

#[api(
    input: {
        properties: {
            folder: { schema: FOLDER_PATH_SCHEMA },
            "with-digest": {
                description: "Include the configuration revision.",
                type: bool,
                optional: true,
                default: false,
            },
        }
    }
)]
/// Show a remote folder.
async fn show_folder(folder: String, with_digest: bool) -> Result<(), Error> {
    let (folder, digest) = client()?.read_folder(&folder).await?;
    let format = env().format_args.output_format;
    if format == OutputFormat::Text {
        println!("Folder: {}", folder.path);
        if let Some(comment) = folder.comment {
            println!("Comment: {comment}");
        }
        if with_digest {
            println!("{}", digest_line(digest));
        }
    } else {
        format_and_print_result(
            &json_result(&folder, digest, with_digest)?,
            &format.to_string(),
        );
    }
    Ok(())
}

#[api(
    input: {
        properties: {
            folder: {
                type: Folder,
                flatten: true,
            },
            digest: {
                schema: PROXMOX_CONFIG_DIGEST_SCHEMA,
                optional: true,
            },
        }
    }
)]
/// Create a remote folder, at the top level or in an existing folder.
async fn add_folder(folder: Folder, digest: Option<String>) -> Result<(), Error> {
    Ok(client()?
        .add_folder(&folder, digest.map(Into::into))
        .await?)
}

#[api(
    input: {
        properties: {
            folder: { schema: FOLDER_PATH_SCHEMA },
            updater: {
                type: FolderUpdater,
                flatten: true,
            },
            delete: {
                description: "Properties to clear.",
                type: Array,
                optional: true,
                items: {
                    type: DeletableFolderProperty,
                },
            },
            remotes: {
                schema: FOLDER_REMOTES_SCHEMA,
                optional: true,
            },
            digest: {
                schema: PROXMOX_CONFIG_DIGEST_SCHEMA,
                optional: true,
            },
        }
    }
)]
/// Change the comment of a folder, or move remotes into it.
async fn update_folder(
    folder: String,
    updater: FolderUpdater,
    delete: Option<Vec<DeletableFolderProperty>>,
    remotes: Option<Vec<String>>,
    digest: Option<String>,
) -> Result<(), Error> {
    let remotes = remotes.unwrap_or_default();
    let delete = delete.unwrap_or_default();
    if remotes.is_empty() {
        Ok(client()?
            .update_folder(&folder, &updater, &delete, digest.map(Into::into))
            .await?)
    } else {
        if updater.comment.is_some() || !delete.is_empty() || digest.is_some() {
            bail!("cannot update folder properties and move remotes in the same request");
        }
        Ok(client()?
            .file_remotes(
                &folder,
                pdm_client::FileRemotes {
                    remotes: &remotes,
                    acl_digest: None,
                    remotes_digest: None,
                },
            )
            .await?)
    }
}

#[api(
    input: {
        properties: {
            folder: { schema: FOLDER_PATH_SCHEMA },
            digest: {
                schema: PROXMOX_CONFIG_DIGEST_SCHEMA,
                optional: true,
            },
        }
    }
)]
/// Delete an empty remote folder, its permission entries, and its notes.
async fn delete_folder(folder: String, digest: Option<String>) -> Result<(), Error> {
    Ok(client()?
        .delete_folder(&folder, digest.map(Into::into))
        .await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    use proxmox_client::{HttpApiClient, HttpApiResponse, HttpApiResponseStream};
    use serde_json::json;
    use std::future::{Ready, ready};

    /// Answers a folder read and expects an update with the given parameters.
    struct FolderApi(serde_json::Value);

    impl HttpApiClient for FolderApi {
        type Body = ();
        type ResponseFuture<'a> = Ready<Result<HttpApiResponse, proxmox_client::Error>>;
        type ResponseStreamFuture<'a> =
            Ready<Result<HttpApiResponseStream<()>, proxmox_client::Error>>;

        fn request<'a, T: serde::Serialize + 'a>(
            &'a self,
            method: http::Method,
            path: &'a str,
            params: Option<T>,
        ) -> Self::ResponseFuture<'a> {
            let response = match method {
                http::Method::GET => {
                    assert_eq!(path, "/api2/extjs/config/folders?folder=europe%2Fwest");
                    json!({"success": true, "digest": "abc", "data": [
                        {"folder": "europe/west", "ancestor-only": false},
                    ]})
                }
                http::Method::PUT => {
                    assert_eq!(path, "/api2/extjs/config/folders");
                    assert_eq!(serde_json::to_value(params.unwrap()).unwrap(), self.0);
                    json!({"success":true, "data":null})
                }
                _ => panic!("unexpected method {method}"),
            };
            ready(Ok(HttpApiResponse {
                status: 200,
                content_type: Some("application/json".into()),
                body: serde_json::to_vec(&response).unwrap(),
            }))
        }

        fn streaming_request<'a, T: serde::Serialize + 'a>(
            &'a self,
            _: http::Method,
            _: &'a str,
            _: Option<T>,
        ) -> Self::ResponseStreamFuture<'a> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn pass_the_displayed_revision_back_to_update() -> Result<(), Error> {
        let client = pdm_client::PdmClient(FolderApi(
            json!({"folder": "europe/west", "digest":"abc", "comment":"new"}),
        ));
        let (folder, digest) = client.read_folder("europe/west").await?;
        let output = json_result(&folder, digest, true)?;
        let updater = FolderUpdater {
            comment: Some("new".into()),
        };
        client
            .update_folder(
                &folder.path,
                &updater,
                &[],
                Some(output["digest"].as_str().unwrap().to_string().into()),
            )
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn moving_remotes_in_is_one_update() -> Result<(), Error> {
        let client = pdm_client::PdmClient(FolderApi(json!({
            "folder": "europe/west",
            "remotes": ["pve-a", "pve-b"],
            "acl-digest": "rev",
            "remotes-digest": "rem-rev",
        })));
        client
            .file_remotes(
                "europe/west",
                pdm_client::FileRemotes {
                    remotes: &["pve-a".into(), "pve-b".into()],
                    acl_digest: Some("rev".to_string().into()),
                    remotes_digest: Some("rem-rev".to_string().into()),
                },
            )
            .await?;
        Ok(())
    }

    #[test]
    fn revisions_are_opt_in_and_navigation_rows_are_labeled() {
        let entry = pdm_api_types::folders::FolderListEntry {
            folder: Folder {
                path: "europe/west".into(),
                comment: None,
            },
            ancestor_only: true,
        };
        let digest = Some(pdm_client::ConfigDigest::from("abc".to_owned()));
        assert_eq!(list_row(&entry), "europe/west\t(ancestor only)");
        assert_eq!(digest_line(digest.clone()), "Digest: abc");
        let data = [entry];
        let plain = json_result(&data, digest.clone(), false).unwrap();
        assert_eq!(plain, serde_json::json!(data));
        assert_eq!(
            json_result(&data, digest, true).unwrap(),
            serde_json::json!({"data": plain, "digest": "abc"})
        );
    }
}
