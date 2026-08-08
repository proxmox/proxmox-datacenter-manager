use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;

use anyhow::{Error, bail, format_err};
use nix::sys::stat::Mode;

use proxmox_config_digest::ConfigDigest;
use proxmox_product_config::{ApiLockGuard, open_api_lockfile};
use proxmox_sys::error::SysError;
use proxmox_sys::fs::CreateOptions;

pub use proxmox_tfa::api::{
    TfaConfig, TfaResponse, UserChallengeAccess, WebauthnConfig, WebauthnConfigUpdater,
};

use pdm_buildcfg::configdir;

const CONF_FILE: &str = configdir!("/auth/tfa.json");
const LOCK_FILE: &str = configdir!("/auth/.tfa.json.lock");

const CHALLENGE_BASE_PATH: &str = pdm_buildcfg::rundir!("/tfa");
const CHALLENGE_DATA_PATH: &str = pdm_buildcfg::rundir!("/tfa/challenges");

pub fn read_lock() -> Result<ApiLockGuard, Error> {
    open_api_lockfile(LOCK_FILE, None, false)
}

pub fn write_lock() -> Result<ApiLockGuard, Error> {
    open_api_lockfile(LOCK_FILE, None, true)
}

/// Read the TFA entries.
pub fn read() -> Result<TfaConfig, Error> {
    let file = match File::open(CONF_FILE) {
        Ok(file) => file,
        Err(ref err) if err.not_found() => return Ok(TfaConfig::default()),
        Err(err) => return Err(err.into()),
    };

    Ok(serde_json::from_reader(io::BufReader::new(file))?)
}

pub(crate) fn webauthn_config_digest(config: &WebauthnConfig) -> Result<ConfigDigest, Error> {
    let digest_data = proxmox_serde::json::to_canonical_json(&serde_json::to_value(config)?)?;
    Ok(ConfigDigest::from_slice(&digest_data))
}

/// Get the webauthn config with a digest.
///
/// This is meant only for configuration updates, which currently only means webauthn updates.
/// Since this is meant to be done only once (since changes will lock out users), this should be
/// used rarely, since the digest calculation is currently a bit more involved.
pub fn webauthn_config() -> Result<Option<(WebauthnConfig, ConfigDigest)>, Error> {
    Ok(match read()?.webauthn {
        Some(wa) => {
            let digest = webauthn_config_digest(&wa)?;
            Some((wa, digest))
        }
        None => None,
    })
}

/// Requires the write lock to be held.
pub fn write(data: &TfaConfig) -> Result<(), Error> {
    let options = CreateOptions::new().perm(Mode::from_bits_truncate(0o0600));

    let json = serde_json::to_vec(data)?;
    proxmox_sys::fs::replace_file(CONF_FILE, &json, options, true)
}

/// Container of `TfaUserChallenges` with the corresponding file lock guard.
///
/// TODO: Implement a general file lock guarded struct container in the `proxmox` crate.
pub struct TfaUserChallengeData {
    inner: proxmox_tfa::api::TfaUserChallenges,
    path: PathBuf,
    lock: File,
}

fn challenge_data_path_str(userid: &str) -> PathBuf {
    PathBuf::from(format!("{}/{}", CHALLENGE_DATA_PATH, userid))
}

/// Create the directories for the TFA challenge data, or check the existing ones.
///
/// The API user can create entries in the run directory, so it could create these directories
/// before the privileged daemon does and place symlinks in them. As the challenge data is written
/// by the privileged user, only accept directories owned by that user that nobody else can write.
pub fn create_challenge_dir() -> Result<(), Error> {
    let priv_uid = pdm_config::priv_user()?.uid.as_raw();

    for dir in [CHALLENGE_BASE_PATH, CHALLENGE_DATA_PATH] {
        match nix::unistd::mkdir(dir, Mode::S_IRWXU) {
            Ok(()) | Err(nix::errno::Errno::EEXIST) => (),
            Err(err) => bail!("failed to create TFA challenge directory {dir:?} - {err}"),
        }

        let stat = nix::sys::stat::lstat(dir)
            .map_err(|err| format_err!("failed to stat TFA challenge directory {dir:?} - {err}"))?;

        if stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
            bail!("TFA challenge directory {dir:?} is not a directory");
        }
        if stat.st_uid != priv_uid || stat.st_mode & 0o022 != 0 {
            bail!("TFA challenge directory {dir:?} has an unexpected owner or mode");
        }
    }

    Ok(())
}

impl TfaUserChallengeData {
    /// Rewind & truncate the file for an update.
    fn rewind(&mut self) -> Result<(), Error> {
        let pos = self.lock.seek(SeekFrom::Start(0))?;
        if pos != 0 {
            bail!(
                "unexpected result trying to rewind file, position is {}",
                pos
            );
        }

        proxmox_sys::c_try!(unsafe { libc::ftruncate(self.lock.as_raw_fd(), 0) });

        Ok(())
    }

    /// Save the current data. Note that we do not replace the file here since we lock the file
    /// itself, as it is in `/run`, and the typical error case for this particular situation
    /// (machine loses power) simply prevents some login, but that'll probably fail anyway for
    /// other reasons then...
    ///
    /// This currently consumes selfe as we never perform more than 1 insertion/removal, and this
    /// way also unlocks early.
    fn save(&mut self) -> Result<(), Error> {
        self.rewind()?;

        serde_json::to_writer(io::BufWriter::new(&mut &self.lock), &self.inner).map_err(|err| {
            format_err!("failed to update challenge file {:?}: {}", self.path, err)
        })?;

        Ok(())
    }
}

#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct UserAccess;

/// Build th
impl proxmox_tfa::api::OpenUserChallengeData for UserAccess {
    /// Load the user's current challenges with the intent to create a challenge (create the file
    /// if it does not exist), and keep a lock on the file.
    fn open(&self, userid: &str) -> Result<Box<dyn UserChallengeAccess>, Error> {
        create_challenge_dir()?;

        let path = challenge_data_path_str(userid);

        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|err| format_err!("failed to create challenge file {:?}: {}", path, err))?;

        proxmox_sys::fs::lock_file(&mut file, true, None)?;

        // the file may be empty, so read to a temporary buffer first:
        let mut data = Vec::with_capacity(4096);

        file.read_to_end(&mut data).map_err(|err| {
            format_err!("failed to read challenge data for user {}: {}", userid, err)
        })?;

        let inner = if data.is_empty() {
            Default::default()
        } else {
            match serde_json::from_slice(&data) {
                Ok(inner) => inner,
                Err(err) => {
                    eprintln!(
                        "failed to parse challenge data for user {}: {}",
                        userid, err
                    );
                    Default::default()
                }
            }
        };

        Ok(Box::new(TfaUserChallengeData {
            inner,
            path,
            lock: file,
        }))
    }

    /// `open` without creating the file if it doesn't exist, to finish WA authentications.
    fn open_no_create(&self, userid: &str) -> Result<Option<Box<dyn UserChallengeAccess>>, Error> {
        create_challenge_dir()?;

        let path = challenge_data_path_str(userid);
        let mut file = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };

        proxmox_sys::fs::lock_file(&mut file, true, None)?;

        let inner = serde_json::from_reader(io::BufReader::new(&mut file)).map_err(|err| {
            format_err!("failed to read challenge data for user {}: {}", userid, err)
        })?;

        Ok(Some(Box::new(TfaUserChallengeData {
            inner,
            path,
            lock: file,
        })))
    }

    /// `remove` user data if it exists.
    fn remove(&self, userid: &str) -> Result<bool, Error> {
        create_challenge_dir()?;

        let path = challenge_data_path_str(userid);
        match std::fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(err) if err.not_found() => Ok(false),
            Err(err) => Err(err.into()),
        }
    }
}

impl UserChallengeAccess for TfaUserChallengeData {
    fn get_mut(&mut self) -> &mut proxmox_tfa::api::TfaUserChallenges {
        &mut self.inner
    }

    fn save(&mut self) -> Result<(), Error> {
        TfaUserChallengeData::save(self)
    }
}
