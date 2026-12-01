use pdm_api_types::folders::{DeletableFolderProperty, Folder, FolderListEntry, FolderUpdater};
use proxmox_client::{ApiPathBuilder, Error, HttpApiClient};

use super::{ConfigDigest, PdmClient, decode_with_digest, request_params};

const FOLDERS: &str = "/api2/extjs/config/folders";

/// Parameters for moving existing remotes into a folder.
#[derive(Clone, Debug)]
pub struct FileRemotes<'a> {
    pub remotes: &'a [String],
    pub acl_digest: Option<ConfigDigest>,
    pub remotes_digest: Option<ConfigDigest>,
}

impl<T: HttpApiClient> PdmClient<T> {
    pub async fn list_folders(
        &self,
    ) -> Result<(Vec<FolderListEntry>, Option<ConfigDigest>), Error> {
        decode_with_digest(self.0.get(FOLDERS).await?)
    }

    pub async fn read_folder(&self, path: &str) -> Result<(Folder, Option<ConfigDigest>), Error> {
        let query = ApiPathBuilder::new(FOLDERS).arg("folder", path).build();
        let (entries, digest): (Vec<FolderListEntry>, _) =
            decode_with_digest(self.0.get(&query).await?)?;
        let entry = entries
            .into_iter()
            .next()
            .ok_or(Error::Other("folder missing from the response"))?;
        Ok((entry.folder, digest))
    }

    pub async fn add_folder(
        &self,
        folder: &Folder,
        digest: Option<ConfigDigest>,
    ) -> Result<(), Error> {
        let mut params = request_params(folder)?;
        if let Some(digest) = digest {
            params["digest"] = digest.into();
        }
        self.0.post(FOLDERS, &params).await?.nodata()
    }

    pub async fn update_folder(
        &self,
        path: &str,
        updater: &FolderUpdater,
        delete: &[DeletableFolderProperty],
        digest: Option<ConfigDigest>,
    ) -> Result<(), Error> {
        let mut params = request_params(updater)?;
        params["folder"] = path.into();
        if !delete.is_empty() {
            params["delete"] = request_params(&delete)?;
        }
        if let Some(digest) = digest {
            params["digest"] = digest.into();
        }
        self.0.put(FOLDERS, &params).await?.nodata()
    }

    /// Move `filing.remotes` into `folder`, all or none. `acl_digest` guards against concurrent
    /// ACL changes and `remotes_digest` guards against concurrent remote placement changes since
    /// review.
    pub async fn file_remotes(&self, folder: &str, filing: FileRemotes<'_>) -> Result<(), Error> {
        let mut params = serde_json::json!({
            "folder": folder,
            "remotes": filing.remotes,
        });
        if let Some(digest) = filing.acl_digest {
            params["acl-digest"] = digest.into();
        }
        if let Some(digest) = filing.remotes_digest {
            params["remotes-digest"] = digest.into();
        }
        self.0.put(FOLDERS, &params).await?.nodata()
    }

    pub async fn delete_folder(
        &self,
        path: &str,
        digest: Option<ConfigDigest>,
    ) -> Result<(), Error> {
        let digest = digest
            .as_ref()
            .map(|d| {
                d.0.as_str()
                    .ok_or(Error::Other("invalid folder configuration digest"))
            })
            .transpose()?;
        let query = ApiPathBuilder::new(FOLDERS)
            .arg("folder", path)
            .maybe_arg("digest", &digest)
            .build();
        self.0.delete(&query).await?.nodata()
    }
}
