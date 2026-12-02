//! Read/write remotes configuration
//!
//! Make sure to call [`init`] to inject a concrete `RemoteConfig` instance
//! before calling the [`lock_config`], [`lock_remote`], [`config`] or [`save_config`] functions.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use anyhow::{Error, bail};

use proxmox_config_digest::ConfigDigest;
use proxmox_product_config::{ApiLockGuard, open_api_lockfile, replace_config};
use proxmox_section_config::typed::{ApiSectionDataEntry, SectionConfigData};

use pdm_api_types::remotes::{REMOTE_ID_SCHEMA, Remote, RemoteShadow};

use pdm_buildcfg::configdir;

use crate::{FileStamp, StampedRead};

pub const REMOTES_CFG_FILENAME: &str = configdir!("/remotes.cfg");
const REMOTES_SHADOW_FILENAME: &str = configdir!("/remotes.shadow");
pub const REMOTES_CFG_LOCKFILE: &str = configdir!("/.remotes.lock");

fn remote_lockfile_path(id: &str) -> Result<PathBuf, Error> {
    REMOTE_ID_SCHEMA.parse_simple_value(id)?;

    let lock_dir = Path::new(REMOTES_CFG_LOCKFILE)
        .parent()
        .expect("remotes config lock has no parent directory");
    Ok(lock_dir.join(format!(".remote-{id}.lock")))
}

static INSTANCE: OnceLock<Box<dyn RemoteConfig + Send + Sync>> = OnceLock::new();

pub fn instance() -> &'static (dyn RemoteConfig + Send + Sync) {
    // Not initializing the remote config instance is
    // entirely in our responsibility and not something we can recover from,
    // so it should be okay to panic in this case.
    INSTANCE
        .get()
        .expect("remote config not initialized")
        .as_ref()
}

/// Lock the remotes config
///
/// Will panic if the the remote config instance has not been set before.
pub fn lock_config() -> Result<ApiLockGuard, Error> {
    instance().lock()
}

/// Lock mutations for one remote.
///
/// Callers must acquire this before [`lock_config`] to keep lock ordering consistent. The lock is
/// file-backed so API daemons and command-line invocations serialize mutations across processes.
pub fn lock_remote(id: &str) -> Result<ApiLockGuard, Error> {
    REMOTE_ID_SCHEMA.parse_simple_value(id)?;
    instance().lock_remote(id)
}

/// Return contents of the remotes config
///
/// Will panic if the the remote config instance has not been set before.
pub fn config() -> Result<(SectionConfigData<Remote>, ConfigDigest), Error> {
    instance().read()
}

pub fn get_secret_token(remote: &Remote) -> Result<String, Error> {
    instance().read_secret_token(remote)
}

/// Replace the currently persisted remotes config
///
/// Will panic if the the remote config instance has not been set before.
pub fn save_config(config: SectionConfigData<Remote>) -> Result<(), Error> {
    instance().write(config)
}

/// Read the public remote configuration and record which file was opened.
pub fn config_stamped(path: &Path) -> StampedRead<(SectionConfigData<Remote>, ConfigDigest)> {
    StampedRead::read(path, |content| {
        let remotes = Remote::parse_section_config(path, content)?;
        Ok((remotes, ConfigDigest::from_slice(content)))
    })
}

pub trait RemoteConfig {
    /// File whose metadata tracks the public configuration, if backed by one.
    fn config_path(&self) -> Option<&Path> {
        None
    }

    /// Return contents of the remotes config
    fn read(&self) -> Result<(SectionConfigData<Remote>, ConfigDigest), Error>;

    /// Only the reader knows which file it opened. File-backed sources can use
    /// [`config_stamped`] to allow caching. Other sources are untracked by default.
    fn read_stamped(&self) -> StampedRead<(SectionConfigData<Remote>, ConfigDigest)> {
        StampedRead {
            stamp: FileStamp::Untracked,
            data: self.read(),
            stable: true,
        }
    }
    /// Return contents of the remotes shadow config
    fn read_secret_token(&self, remote: &Remote) -> Result<String, Error>;
    /// Lock the remotes config
    fn lock(&self) -> Result<ApiLockGuard, Error>;
    /// Lock mutations for one remote.
    fn lock_remote(&self, id: &str) -> Result<ApiLockGuard, Error> {
        open_api_lockfile(remote_lockfile_path(id)?, None, true)
    }
    /// Replace the currently persisted remotes config
    fn write(&self, remotes: SectionConfigData<Remote>) -> Result<(), Error>;
}

/// Default, production implementation for reading/writing the `remotes.cfg`
/// config file.
pub struct DefaultRemoteConfig;

impl RemoteConfig for DefaultRemoteConfig {
    fn config_path(&self) -> Option<&Path> {
        Some(Path::new(REMOTES_CFG_FILENAME))
    }

    fn lock(&self) -> Result<ApiLockGuard, Error> {
        open_api_lockfile(REMOTES_CFG_LOCKFILE, None, true)
    }

    fn read(&self) -> Result<(SectionConfigData<Remote>, ConfigDigest), Error> {
        self.read_stamped().data
    }

    fn read_stamped(&self) -> StampedRead<(SectionConfigData<Remote>, ConfigDigest)> {
        config_stamped(Path::new(REMOTES_CFG_FILENAME))
    }

    fn write(&self, mut config: SectionConfigData<Remote>) -> Result<(), Error> {
        let shadow_content = proxmox_sys::fs::file_read_optional_string(REMOTES_SHADOW_FILENAME)?
            .unwrap_or_default();

        let mut shadow_config =
            RemoteShadow::parse_section_config(REMOTES_SHADOW_FILENAME, &shadow_content)?;

        // collect valid remotes
        let mut remote_ids = HashSet::new();

        // collect any remotes which are not yet shadowed
        let new_shadow_entries = config.iter().fold(Vec::new(), |mut entries, (id, remote)| {
            if remote.token != "-" {
                entries.push(RemoteShadow {
                    ty: remote.ty,
                    id: remote.id.clone(),
                    token: remote.token.clone(),
                });
            }
            remote_ids.insert(id.to_string());
            entries
        });

        // remove leftover shadow entries
        let shadow_ids = shadow_config.keys().cloned().collect::<Vec<String>>();
        for id in shadow_ids.iter() {
            if !remote_ids.contains(id) {
                shadow_config.remove(id);
            }
        }

        // add new shadow entries
        for entry in new_shadow_entries.into_iter() {
            if let Some(remote) = config.get_mut(&entry.id) {
                remote.token = "-".to_string();
            }
            shadow_config.insert(entry.id.clone(), entry);
        }

        // write out shadow config
        let raw_shadow =
            RemoteShadow::write_section_config(REMOTES_SHADOW_FILENAME, &shadow_config)?;
        replace_config(REMOTES_SHADOW_FILENAME, raw_shadow.as_bytes())?;

        // write out remotes.cfg *only after shadow config has been written*
        let raw = Remote::write_section_config(REMOTES_CFG_FILENAME, &config)?;
        replace_config(REMOTES_CFG_FILENAME, raw.as_bytes())
    }

    fn read_secret_token(&self, remote: &Remote) -> Result<String, Error> {
        // not yet rewritten into shadow config
        if remote.token != "-" {
            return Ok(remote.token.clone());
        }

        let shadow_content = proxmox_sys::fs::file_read_optional_string(REMOTES_SHADOW_FILENAME)?
            .unwrap_or_default();

        let shadow_config =
            RemoteShadow::parse_section_config(REMOTES_SHADOW_FILENAME, &shadow_content)?;

        if let Some(shadow_entry) = shadow_config.get(&remote.id) {
            Ok(shadow_entry.token.clone())
        } else {
            bail!("No shadow entry found for remote {id}", id = remote.id);
        }
    }
}

/// Initialize the [`RemoteConfig`] instance.
///
/// Will panic if the instance has already been set.
pub fn init(instance: Box<dyn RemoteConfig + Send + Sync>) {
    if INSTANCE.set(instance).is_err() {
        panic!("remote config instance already set");
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{ApiSectionDataEntry, REMOTES_CFG_LOCKFILE, Remote, remote_lockfile_path};

    #[test]
    fn disable_round_trips() -> Result<(), anyhow::Error> {
        const CONFIG: &str =
            "pve: site-1\n\tauthid admin@test!token\n\tnodes 10.0.0.1\n\ttoken -\n";

        for (property, expected) in [
            ("", None),
            ("\tdisable false\n", Some(false)),
            ("\tdisable true\n", Some(true)),
        ] {
            let config = Remote::parse_section_config("test", &format!("{CONFIG}{property}"))?;
            let remote = config.get("site-1").unwrap();
            assert_eq!(remote.disable, expected);
            assert_eq!(remote.is_disabled(), expected == Some(true));

            let written = Remote::write_section_config("test", &config)?;
            assert_eq!(written.contains("\tdisable "), expected.is_some());
            let read_back = Remote::parse_section_config("test", &written)?;
            assert_eq!(read_back.get("site-1"), Some(remote));
        }
        Ok(())
    }

    #[test]
    fn remote_lockfile_stays_in_config_directory() {
        let path = remote_lockfile_path("site-1").expect("valid remote ID");

        assert_eq!(path.file_name().unwrap(), ".remote-site-1.lock");
        assert_eq!(path.parent(), Path::new(REMOTES_CFG_LOCKFILE).parent());

        assert!(remote_lockfile_path("../outside").is_err());
        assert!(remote_lockfile_path("site/other").is_err());
    }
}
