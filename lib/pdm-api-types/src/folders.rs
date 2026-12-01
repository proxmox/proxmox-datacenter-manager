use std::cmp::Ordering;
use std::sync::LazyLock;

use anyhow::{Error, bail};
use proxmox_schema::{ApiStringFormat, ApiType, ArraySchema, Schema, StringSchema, Updater, api};
use proxmox_section_config::{SectionConfig, SectionConfigPlugin, typed::ApiSectionDataEntry};
use serde::{Deserialize, Serialize};

use crate::{PROXMOX_SAFE_ID_FORMAT, SINGLE_LINE_COMMENT_SCHEMA};

pub const MAX_FOLDER_DEPTH: usize = 3;
pub const MAX_FOLDER_PATH_LEN: usize = 120;
/// Maximum number of remotes moved in a single folder update; each locked remote holds a file
/// descriptor during the batch update.
pub const MAX_FOLDER_MOVE_REMOTES: usize = 256;

pub const FOLDER_NAME_SCHEMA: Schema =
    StringSchema::new("Name of a remote folder, the last segment of its path.")
        .format(&PROXMOX_SAFE_ID_FORMAT)
        .min_length(1)
        .max_length(64)
        .schema();

fn verify_folder_path(path: &str) -> Result<(), Error> {
    let names = FOLDER_NAME_SCHEMA.unwrap_string_schema();
    for (depth, name) in path.split('/').enumerate() {
        if name.is_empty() {
            bail!(
                "expected folder names joined by a single '/', without a leading or trailing '/'"
            );
        }
        if depth == MAX_FOLDER_DEPTH {
            bail!("folders can be nested at most {MAX_FOLDER_DEPTH} levels deep");
        }
        if let Err(err) = names.check_constraints(name) {
            bail!("invalid folder name '{name}': {err}");
        }
    }
    Ok(())
}

pub const FOLDER_PATH_FORMAT: ApiStringFormat = ApiStringFormat::VerifyFn(verify_folder_path);

/// Short enough for `/folder/<path>` to fit an ACL path.
pub const FOLDER_PATH_SCHEMA: Schema = StringSchema::new(
    "Path of a remote folder: the names of its parent folders and its own, joined by '/'.",
)
.format(&FOLDER_PATH_FORMAT)
.min_length(1)
.max_length(MAX_FOLDER_PATH_LEN)
.schema();

pub const FOLDER_REMOTES_SCHEMA: Schema = ArraySchema::new(
    "Remotes to move into the folder, all or none.",
    &crate::remotes::REMOTE_ID_SCHEMA,
)
.max_length(MAX_FOLDER_MOVE_REMOTES)
.schema();

/// The parent of the folder at `path`, `None` for a top-level folder.
pub fn folder_parent(path: &str) -> Option<&str> {
    path.rsplit_once('/').map(|(parent, _)| parent)
}

/// The name of the folder at `path`, its last segment.
pub fn folder_name(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

/// The paths of the folder at `path` and its parents, outermost first.
pub fn folder_ancestry(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/')
        .map(|(end, _)| &path[..end])
        .chain(std::iter::once(path))
}

/// The path of `path` below the folder at `folder`: empty for the folder itself, `None` if `path`
/// is not in the folder's subtree.
pub fn folder_relative<'a>(folder: &str, path: &'a str) -> Option<&'a str> {
    match path.strip_prefix(folder)? {
        "" => Some(""),
        rest => rest.strip_prefix('/'),
    }
}

/// Whether a folder at `path` can still have a subfolder below the depth and path length limits.
pub fn folder_can_have_subfolders(path: &str) -> bool {
    path.split('/').count() < MAX_FOLDER_DEPTH && path.len() + 2 <= MAX_FOLDER_PATH_LEN
}

/// Whether `path` is a subfolder of the folder at `folder`, at any depth.
pub fn folder_is_below(folder: &str, path: &str) -> bool {
    folder_relative(folder, path).is_some_and(|rest| !rest.is_empty())
}

/// The ACL path of the folder at `path`.
pub fn folder_acl_path(path: &str) -> String {
    format!("/folder/{path}")
}

/// The order of a folder tree: a folder before its subfolders, siblings by name.
pub fn folder_order(a: &str, b: &str) -> Ordering {
    a.split('/').cmp(b.split('/'))
}

#[api(properties: {
    folder: { schema: FOLDER_PATH_SCHEMA },
    comment: { schema: SINGLE_LINE_COMMENT_SCHEMA, optional: true },
})]
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, Updater)]
/// A remote folder. Its path is also its access control path below `/folder`.
pub struct Folder {
    #[serde(rename = "folder")]
    #[updater(skip)]
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[updater(serde(skip_serializing_if = "Option::is_none"))]
    pub comment: Option<String>,
}

#[api(properties: { folder: { flatten: true, type: Folder } })]
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
/// A folder in the caller's navigation tree.
pub struct FolderListEntry {
    #[serde(flatten)]
    pub folder: Folder,
    /// Only the path is visible, to reach an accessible subfolder.
    pub ancestor_only: bool,
}

#[api]
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
/// Folder property to clear.
pub enum DeletableFolderProperty {
    /// Remove the comment.
    Comment,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FolderEntry {
    Folder(Folder),
}

impl ApiSectionDataEntry for FolderEntry {
    fn section_config() -> &'static SectionConfig {
        static CONFIG: LazyLock<SectionConfig> = LazyLock::new(|| {
            let mut config = SectionConfig::new(&FOLDER_PATH_SCHEMA);
            config.register_plugin(SectionConfigPlugin::new(
                "folder".into(),
                Some("folder".into()),
                Folder::API_SCHEMA.unwrap_object_schema(),
            ));
            config
        });
        &CONFIG
    }

    fn section_type(&self) -> &'static str {
        "folder"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_have_one_to_three_valid_names() {
        let valid = |path: &str| FOLDER_PATH_SCHEMA.parse_simple_value(path).is_ok();
        for path in [
            "vienna",
            "vienna/test",
            "europe/austria/vienna",
            "_a/b.c/d-e",
        ] {
            assert!(valid(path), "{path}");
        }
        for path in [
            "", "/vienna", "vienna/", "a//b", "a/b/c/d", "a/-b", "a/b c", "a+b",
        ] {
            assert!(!valid(path), "{path}");
        }
        let long = "a".repeat(64);
        assert!(valid(&long) && !valid(&format!("{long}a")));
        let acl_path = format!("/folder/{long}/{}", "b".repeat(55));
        let tail = &acl_path["/folder/".len()..];
        assert!(valid(tail) && !valid(&format!("{tail}b")));
        assert!(crate::ACL_PATH_SCHEMA.parse_simple_value(&acl_path).is_ok());
    }

    #[test]
    fn path_relations_respect_name_boundaries() {
        assert_eq!(folder_parent("europe/austria"), Some("europe"));
        assert_eq!(folder_parent("europe"), None);
        assert_eq!(folder_name("europe/austria"), "austria");
        assert_eq!(
            folder_ancestry("europe/austria/vienna").collect::<Vec<_>>(),
            ["europe", "europe/austria", "europe/austria/vienna"]
        );
        assert!(folder_is_below("vienna", "vienna/test"));
        assert!(folder_is_below("vienna", "vienna/test/lab"));
        assert!(!folder_is_below("vienna", "vienna"));
        assert!(!folder_is_below("vienna", "vienna2/test"));
        assert!(!folder_is_below("vienna/test", "vienna"));
        assert_eq!(folder_relative("eu", "eu"), Some(""));
        assert_eq!(folder_relative("eu", "eu/at/vie"), Some("at/vie"));
        assert_eq!(folder_relative("eu", "eu-west/at"), None);
        assert_eq!(folder_relative("eu/at", "eu"), None);
        assert_eq!(folder_acl_path("eu/at"), "/folder/eu/at");
        assert!(folder_can_have_subfolders(&format!(
            "{}/{}",
            "a".repeat(64),
            "b".repeat(53)
        )));
        assert!(!folder_can_have_subfolders(&format!(
            "{}/{}",
            "a".repeat(64),
            "b".repeat(54)
        )));
        assert!(!folder_can_have_subfolders("a/b/c"));
    }

    #[test]
    fn paths_sort_as_a_tree() {
        let mut paths = [
            "europe-west",
            "europe/austria",
            "europe",
            "europe.x",
            "berlin/test",
        ];
        paths.sort_by(|a, b| folder_order(a, b));
        assert_eq!(
            paths,
            [
                "berlin/test",
                "europe",
                "europe/austria",
                "europe-west",
                "europe.x"
            ]
        );
    }
}
