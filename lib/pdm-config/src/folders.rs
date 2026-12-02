use anyhow::{Context, Error, bail};
use proxmox_product_config::{ApiLockGuard, ProductConfig};
use proxmox_section_config::typed::{ApiSectionDataEntry, SectionConfigData};

use pdm_api_types::ConfigDigest;
use pdm_api_types::folders::{FOLDER_PATH_SCHEMA, Folder, FolderEntry, folder_parent};

use crate::{StampedRead, section_file};

pub const FILENAME: &str = "folders.cfg";
pub type FolderConfig = SectionConfigData<FolderEntry>;

/// Folder sections whose parents all exist.
#[derive(Debug, Default)]
pub struct FolderTree {
    entries: FolderConfig,
}

impl FolderTree {
    pub fn entries(&self) -> &FolderConfig {
        &self.entries
    }

    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(String::as_str)
    }

    pub fn into_entries(self) -> FolderConfig {
        self.entries
    }

    pub fn get(&self, path: &str) -> Option<&Folder> {
        self.entries
            .get(path)
            .map(|FolderEntry::Folder(folder)| folder)
    }

    pub fn contains(&self, path: &str) -> bool {
        self.entries.contains_key(path)
    }
}

impl TryFrom<FolderConfig> for FolderTree {
    type Error = Error;

    fn try_from(entries: FolderConfig) -> Result<Self, Error> {
        for (path, FolderEntry::Folder(folder)) in entries.iter() {
            if path != folder.path {
                bail!("folder '{}' does not match section '{path}'", folder.path);
            }
            FOLDER_PATH_SCHEMA
                .parse_simple_value(path)
                .with_context(|| format!("invalid folder '{path}'"))?;
            if let Some(parent) = folder_parent(path) {
                if !entries.contains_key(parent) {
                    bail!("parent folder '{parent}' of '{path}' does not exist");
                }
            }
        }
        Ok(Self { entries })
    }
}

pub fn config(product: &ProductConfig) -> Result<(FolderTree, ConfigDigest), Error> {
    let (entries, digest) = section_file::read(product, FILENAME)?;
    let tree = FolderTree::try_from(entries).with_context(|| format!("invalid {FILENAME}"))?;
    Ok((tree, digest))
}

/// Read the folder tree and record which file was opened.
pub fn config_stamped(product: &ProductConfig) -> StampedRead<(FolderTree, ConfigDigest)> {
    let path = product.config_dir().join(FILENAME);
    StampedRead::read(&path, |content| {
        let entries = FolderEntry::parse_section_config(&path, content)?;
        let tree = FolderTree::try_from(entries).with_context(|| format!("invalid {FILENAME}"))?;
        Ok((tree, ConfigDigest::from_slice(content)))
    })
}

pub fn lock_config(product: &ProductConfig) -> Result<ApiLockGuard, Error> {
    section_file::lock(product, ".folders.lock")
}

pub fn save_config(product: &ProductConfig, tree: &FolderTree) -> Result<(), Error> {
    section_file::write(product, FILENAME, tree.entries())
}

#[cfg(test)]
mod tests {
    use proxmox_section_config::typed::ApiSectionDataEntry;

    use super::*;

    fn tree(raw: &str) -> Result<FolderTree, Error> {
        FolderEntry::parse_section_config(FILENAME, raw)?.try_into()
    }

    #[test]
    fn parents_must_exist() {
        assert!(tree("folder: vienna\n\nfolder: vienna/test\n").is_ok());
        assert!(
            tree("folder: vienna/test\n")
                .unwrap_err()
                .to_string()
                .contains("parent folder 'vienna' of 'vienna/test' does not exist")
        );
        assert!(
            tree("folder: europe\n\nfolder: europe/austria/vienna\n")
                .unwrap_err()
                .to_string()
                .contains("parent folder 'europe/austria'")
        );
    }

    #[test]
    fn invalid_paths() {
        for raw in ["folder: a/\n", "folder: a//b\n", "folder: a/b/c/d\n"] {
            assert!(tree(raw).is_err(), "{raw}");
        }
        let mut entries = tree("folder: a\n").unwrap().into_entries();
        let FolderEntry::Folder(folder) = entries.get_mut("a").unwrap();
        folder.path = "b".into();
        assert!(FolderTree::try_from(entries).is_err());
    }

    #[test]
    fn same_name_under_two_parents() -> Result<(), Error> {
        let tree = tree(
            "folder: vienna\n\nfolder: vienna/test\n\nfolder: berlin\n\nfolder: berlin/test\n",
        )?;
        assert!(tree.contains("vienna/test") && tree.contains("berlin/test"));
        assert!(!tree.contains("test"));
        Ok(())
    }
}
