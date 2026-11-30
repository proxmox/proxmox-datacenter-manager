use std::fmt;

use anyhow::{Error, bail};

use proxmox_schema::api_types::SAFE_ID_REGEX;
use proxmox_schema::{ApiType, Schema, StringSchema};

use crate::remotes::RemoteType;

pub const REMOTE_UPID_SCHEMA: Schema = StringSchema::new("A remote UPID")
    .min_length("abc:C!UPID:N:12345678:12345678:12345678:::".len())
    .schema();

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
/// A UPID type for tasks on a specific remote.
pub struct RemoteUpid {
    remote: String,
    remote_type: RemoteType,
    // This can either be a PVE UPID or a PBS UPID, both have distinct, incompatible formats.
    upid: String,
}

/// Type containing the parsed, native UPID for each type of remote.
pub enum NativeUpid {
    PveUpid(pve_api_types::PveUpid),
    PbsUpid(pbs_api_types::UPID),
}

impl NativeUpid {
    /// The node in the resource inventory. PBS task IDs carry the hostname instead of `localhost`.
    pub fn inventory_node(&self) -> &str {
        match self {
            NativeUpid::PveUpid(upid) => &upid.node,
            NativeUpid::PbsUpid(_) => "localhost",
        }
    }

    /// Convenience getter to query the 'node' property of a task.
    pub fn node(&self) -> &str {
        match self {
            NativeUpid::PveUpid(upid) => upid.node.as_str(),
            NativeUpid::PbsUpid(upid) => upid.node.as_str(),
        }
    }
}

/// Types of the power, migration, configuration and snapshot tasks of a guest, for which Proxmox VE
/// uses the VMID of the guest as worker ID.
const GUEST_TASK_TYPES: &[&str] = &[
    "hamigrate",
    "hastart",
    "hastop",
    "qmconfig",
    "qmdelsnapshot",
    "qmigrate",
    "qmpause",
    "qmreboot",
    "qmreset",
    "qmresume",
    "qmrollback",
    "qmshutdown",
    "qmsnapshot",
    "qmstart",
    "qmstop",
    "qmsuspend",
    "vzdelsnapshot",
    "vzmigrate",
    "vzreboot",
    "vzrollback",
    "vzshutdown",
    "vzsnapshot",
    "vzstart",
    "vzstop",
];

/// Get the VMID of the guest a task acted on, if it is one of the guest tasks listed above.
pub fn guest_task_vmid(task: &pve_api_types::PveUpid) -> Option<u32> {
    if !GUEST_TASK_TYPES.contains(&task.worker_type.as_str()) {
        return None;
    }
    let id = task.worker_id.as_deref()?;
    let vmid: u32 = id.parse().ok()?;
    (vmid.to_string() == id).then_some(vmid)
}

/// Check read access to a task using Resource.Audit on its guest or inventory node.
pub fn may_read_task(
    remote: &str,
    raw: &str,
    parsed: &NativeUpid,
    allows: impl FnOnce(&[&str]) -> bool,
) -> bool {
    if let NativeUpid::PveUpid(task) = parsed {
        // Only authorize the spelling used by PVE to look up the task.
        if task.to_string() != raw {
            return false;
        }
        if let Some(vmid) = guest_task_vmid(task) {
            return allows(&["resource", remote, "guest", &vmid.to_string()]);
        }
    }
    allows(&["resource", remote, "node", parsed.inventory_node()])
}

impl RemoteUpid {
    /// Create a new remote UPID.
    pub fn new(remote: String, remote_type: RemoteType, upid: String) -> Self {
        Self {
            remote,
            upid,
            remote_type,
        }
    }
    /// Get the remote for this UPID.
    pub fn remote(&self) -> &str {
        &self.remote
    }

    /// Get the remote for this UPID, consuming self.
    pub fn into_remote(self) -> String {
        self.remote
    }

    /// Get the raw UPID.
    pub fn upid(&self) -> &str {
        &self.upid
    }

    /// Get the raw UPID, consuming self.
    pub fn into_upid(self) -> String {
        self.upid
    }

    /// Return the type of the remote which corresponds to this UPID.
    pub fn remote_type(&self) -> RemoteType {
        self.remote_type
    }

    /// Get the parsed, native UPID type.
    ///
    /// This function will return an error if the UPID could not be parsed.
    pub fn native_upid(&self) -> Result<NativeUpid, Error> {
        Ok(match self.remote_type() {
            RemoteType::Pve => NativeUpid::PveUpid(self.upid.parse()?),
            RemoteType::Pbs => NativeUpid::PbsUpid(self.upid.parse()?),
        })
    }

    /// Get the parsed PVE UPID.
    ///
    /// If the UPID could not be parsed, or has an unexpected format (PBS),
    /// an error is returned.
    pub fn pve_upid(&self) -> Result<pve_api_types::PveUpid, Error> {
        match self.native_upid()? {
            NativeUpid::PveUpid(pve_upid) => Ok(pve_upid),
            NativeUpid::PbsUpid(_) => bail!("got a PBS UPID when expecting a PVE UPID"),
        }
    }

    /// Get the parsed PBS UPID.
    ///
    /// If the UPID could not be parsed, or has an unexpected format (PVE),
    /// an error is returned.
    pub fn pbs_upid(&self) -> Result<pbs_api_types::UPID, Error> {
        match self.native_upid()? {
            NativeUpid::PveUpid(_) => bail!("got a PVE UPID when expecting a PBS UPID"),
            NativeUpid::PbsUpid(pbs_upid) => Ok(pbs_upid),
        }
    }

    fn deduce_type(raw_upid: &str) -> Result<RemoteType, Error> {
        if raw_upid.parse::<pve_api_types::PveUpid>().is_ok() {
            Ok(RemoteType::Pve)
        } else if raw_upid.parse::<pbs_api_types::UPID>().is_ok() {
            Ok(RemoteType::Pbs)
        } else {
            bail!("invalid upid: {raw_upid}");
        }
    }
}

impl ApiType for RemoteUpid {
    const API_SCHEMA: Schema = REMOTE_UPID_SCHEMA;
}

impl TryFrom<(String, String)> for RemoteUpid {
    type Error = Error;

    fn try_from((remote, upid): (String, String)) -> Result<Self, Error> {
        if !SAFE_ID_REGEX.is_match(&remote) {
            bail!("bad remote id in remote upid");
        }

        let ty = Self::deduce_type(&upid)?;

        Ok(Self {
            remote,
            upid,
            remote_type: ty,
        })
    }
}

impl TryFrom<(String, &str)> for RemoteUpid {
    type Error = Error;

    fn try_from((remote, upid): (String, &str)) -> Result<Self, Error> {
        if !SAFE_ID_REGEX.is_match(&remote) {
            bail!("bad remote id in remote upid");
        }

        let ty = Self::deduce_type(upid)?;

        Ok(Self {
            remote,
            upid: upid.to_string(),
            remote_type: ty,
        })
    }
}

impl TryFrom<(&str, &str)> for RemoteUpid {
    type Error = Error;

    fn try_from((remote, upid): (&str, &str)) -> Result<Self, Error> {
        if !SAFE_ID_REGEX.is_match(remote) {
            bail!("bad remote id in remote upid");
        }

        let ty = Self::deduce_type(upid)?;

        Ok(Self {
            remote: remote.to_string(),
            upid: upid.to_string(),
            remote_type: ty,
        })
    }
}

impl TryFrom<(&str, &str, &str)> for RemoteUpid {
    type Error = Error;

    fn try_from((ty, remote, upid): (&str, &str, &str)) -> Result<Self, Error> {
        if !SAFE_ID_REGEX.is_match(remote) {
            bail!("bad remote id in remote upid");
        }

        let ty = ty.parse()?;

        Ok(Self {
            remote: remote.to_string(),
            upid: upid.to_string(),
            remote_type: ty,
        })
    }
}

impl std::str::FromStr for RemoteUpid {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Error> {
        match s.split_once('!') {
            None => bail!("missing '!' separator in remote upid"),
            Some((remote_and_type, upid)) => match remote_and_type.split_once(':') {
                Some((ty, remote)) => (ty, remote, upid).try_into(),
                None => (remote_and_type, upid).try_into(),
            },
        }
    }
}

impl fmt::Display for RemoteUpid {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}:{}!{}", self.remote_type, self.remote, self.upid)
    }
}

serde_plain::derive_deserialize_from_fromstr!(RemoteUpid, "valid remote upid");
serde_plain::derive_serialize_from_display!(RemoteUpid);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_from_str_old_format() {
        let pve_upid: RemoteUpid =
            "pve-remote!UPID:pve:00039E4D:002638B8:67B4A9D1:stopall::root@pam:"
                .parse()
                .unwrap();

        assert_eq!(pve_upid.remote(), "pve-remote");
        assert_eq!(pve_upid.remote_type(), RemoteType::Pve);
        assert_eq!(
            pve_upid.upid(),
            "UPID:pve:00039E4D:002638B8:67B4A9D1:stopall::root@pam:"
        );

        let pbs_upid: RemoteUpid =
            "pbs-remote!UPID:pbs:000002B2:00000158:00000000:674D828C:logrotate::root@pam:"
                .parse()
                .unwrap();

        assert_eq!(pbs_upid.remote(), "pbs-remote");
        assert_eq!(pbs_upid.remote_type(), RemoteType::Pbs);
        assert_eq!(
            pbs_upid.upid(),
            "UPID:pbs:000002B2:00000158:00000000:674D828C:logrotate::root@pam:"
        );
    }

    #[test]
    fn test_from_str_new_format() {
        let pve_upid: RemoteUpid =
            "pve:pve-remote!UPID:pve:00039E4D:002638B8:67B4A9D1:stopall::root@pam:"
                .parse()
                .unwrap();

        assert_eq!(pve_upid.remote(), "pve-remote");
        assert_eq!(pve_upid.remote_type(), RemoteType::Pve);
        assert_eq!(
            pve_upid.upid(),
            "UPID:pve:00039E4D:002638B8:67B4A9D1:stopall::root@pam:"
        );

        let pbs_upid: RemoteUpid =
            "pbs:pbs-remote!UPID:pbs:000002B2:00000158:00000000:674D828C:logrotate::root@pam:"
                .parse()
                .unwrap();

        assert_eq!(pbs_upid.remote(), "pbs-remote");
        assert_eq!(pbs_upid.remote_type(), RemoteType::Pbs);
        assert_eq!(
            pbs_upid.upid(),
            "UPID:pbs:000002B2:00000158:00000000:674D828C:logrotate::root@pam:"
        );
    }

    #[test]
    fn test_display() {
        let pve_upid = RemoteUpid::new(
            "pve-remote".to_string(),
            RemoteType::Pve,
            "UPID:pve:00039E4D:002638B8:67B4A9D1:stopall::root@pam:".to_string(),
        );

        assert_eq!(
            pve_upid.to_string(),
            "pve:pve-remote!UPID:pve:00039E4D:002638B8:67B4A9D1:stopall::root@pam:"
        );

        let pbs_upid = RemoteUpid::new(
            "pbs-remote".to_string(),
            RemoteType::Pbs,
            "UPID:pbs:000002B2:00000158:00000000:674D828C:logrotate::root@pam:".to_string(),
        );

        assert_eq!(
            pbs_upid.to_string(),
            "pbs:pbs-remote!UPID:pbs:000002B2:00000158:00000000:674D828C:logrotate::root@pam:"
        );
    }
}

#[cfg(test)]
mod audit_tests {
    use crate::{PRIV_RESOURCE_AUDIT, PRIV_RESOURCE_MODIFY};

    fn guest_task_vmid(raw: &str) -> Option<u32> {
        super::guest_task_vmid(&raw.parse().unwrap())
    }

    fn may_read_task(remote: &str, raw: &str, privs: impl Fn(&[&str]) -> u64) -> bool {
        raw.parse().is_ok_and(|task| {
            super::may_read_task(remote, raw, &super::NativeUpid::PveUpid(task), |path| {
                privs(path) & PRIV_RESOURCE_AUDIT != 0
            })
        })
    }

    fn upid(worker_type: &str, worker_id: &str) -> String {
        format!("UPID:pve1:0012ABCD:0A1B2C3D:6AFA9280:{worker_type}:{worker_id}:root@pam!pdm:")
    }

    #[test]
    fn guest_tasks_are_identified_by_type_and_vmid() {
        assert_eq!(guest_task_vmid(&upid("qmstart", "100")), Some(100));
        assert_eq!(guest_task_vmid(&upid("vzmigrate", "4321")), Some(4321));
        assert_eq!(guest_task_vmid(&upid("hastop", "100")), Some(100));

        // tasks of other kinds, even if their ID is a VMID
        assert_eq!(guest_task_vmid(&upid("vzdump", "100")), None);
        assert_eq!(guest_task_vmid(&upid("qmclone", "100")), None);
        assert_eq!(guest_task_vmid(&upid("aptupdate", "")), None);

        // IDs that are not written as a VMID
        assert_eq!(guest_task_vmid(&upid("qmstart", "")), None);
        assert_eq!(guest_task_vmid(&upid("qmstart", "0100")), None);
        assert_eq!(guest_task_vmid(&upid("qmstart", "vm100")), None);
        assert_eq!(guest_task_vmid(&upid("qmstart", r"1\x300")), None);
    }

    #[test]
    fn pbs_task_uses_the_localhost_inventory_node() {
        let raw = "UPID:backup:000002B2:00000158:00000000:674D828C:logrotate::root@pam:";
        let task = super::NativeUpid::PbsUpid(raw.parse().unwrap());
        assert!(super::may_read_task("remote", raw, &task, |path| path
            == ["resource", "remote", "node", "localhost"]));
    }

    #[test]
    fn malformed_and_noncanonical_pve_upids_are_not_readable() {
        for raw in [
            "UPID:pve1:0012abcd:0A1B2C3D:6AFA9280:qmstart:100:root@pam:",
            "UPID:pve1:qmstart:100:",
            "UPID:pve1:FFFFFFFF:0A1B2C3D:6AFA9280:qmstart:100:root@pam:",
        ] {
            assert!(!may_read_task("remote", raw, |_| PRIV_RESOURCE_AUDIT));
        }
    }

    #[test]
    fn guest_auditors_read_only_the_guest_tasks_of_their_guest() {
        let guest_auditor = |path: &[&str]| match path {
            ["resource", "remote", "guest", "100"] => PRIV_RESOURCE_AUDIT,
            _ => 0,
        };
        assert!(may_read_task(
            "remote",
            &upid("qmstart", "100"),
            guest_auditor
        ));
        assert!(!may_read_task(
            "remote",
            &upid("qmstart", "101"),
            guest_auditor
        ));
        assert!(!may_read_task(
            "remote",
            &upid("vzdump", "100"),
            guest_auditor
        ));
        assert!(!may_read_task(
            "other",
            &upid("qmstart", "100"),
            guest_auditor
        ));

        let remote_auditor = |path: &[&str]| match path {
            ["resource", "remote", ..] => PRIV_RESOURCE_AUDIT,
            _ => 0,
        };
        assert!(may_read_task("remote", &upid("vzdump", ""), remote_auditor));
        assert!(may_read_task(
            "remote",
            &upid("qmstart", "101"),
            remote_auditor
        ));

        let restricted = |path: &[&str]| match path {
            ["resource", "remote", "guest", "100"] | ["resource", "remote", "node", "pve1"] => 0,
            _ => PRIV_RESOURCE_AUDIT,
        };
        assert!(!may_read_task(
            "remote",
            &upid("qmstart", "100"),
            restricted
        ));
        assert!(may_read_task("remote", &upid("qmstart", "101"), restricted));
        assert!(!may_read_task("remote", &upid("aptupdate", ""), restricted));

        let no_audit = |_: &[&str]| PRIV_RESOURCE_MODIFY;
        assert!(!may_read_task("remote", &upid("qmstart", "100"), no_audit));
    }
}
