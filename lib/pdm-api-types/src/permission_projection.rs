use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use proxmox_schema::api;
use serde::{Deserialize, Serialize};

#[api(type: String)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
/// Decimal privilege mask. A JSON number cannot represent every 64-bit mask in a browser.
pub struct PrivilegeMask(pub u64);

impl fmt::Display for PrivilegeMask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl FromStr for PrivilegeMask {
    type Err = std::num::ParseIntError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value.parse().map(Self)
    }
}

proxmox_serde::forward_deserialize_to_from_str!(PrivilegeMask);
proxmox_serde::forward_serialize_to_display!(PrivilegeMask);

#[api]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
/// Privileges at an ACL change point.
pub struct PathMasks {
    /// Effective privileges on this exact path.
    pub effective: PrivilegeMask,
    /// Effective privileges on an unspecified child.
    pub descendants: PrivilegeMask,
    /// Privileges available below this path, excluding grants confined to the path itself.
    pub any_below: PrivilegeMask,
}

#[api]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
/// A placement configuration file that could not be read.
pub enum PlacementSource {
    /// The remote configuration, which privileges on all remotes depend on.
    Remotes,
    /// The folder configuration, which privileges on folders and filed remotes depend on.
    Folders,
}

#[api(
    properties: {
        paths: {
            type: Object,
            properties: {},
            additional_properties: true,
        },
        unavailable: {
            type: Array,
            optional: true,
            items: { type: PlacementSource },
        },
    },
)]
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
/// Effective privileges of the authenticated ticket session, without ACL entries or role names.
pub struct PermissionProjection {
    /// Canonical path to exact, child and subtree masks.
    pub paths: BTreeMap<String, PathMasks>,
    /// Sources whose dependent privileges are missing from the paths.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unavailable: Vec<PlacementSource>,
}

impl PermissionProjection {
    /// Resolve a component path. An unlisted remote or folder gets nothing, not the grant its
    /// parent path passes on. Every path below `/folder` is a folder.
    fn resolve(&self, parts: &[&str], below: bool) -> u64 {
        let parts = crate::acl_path_components(parts);
        let boundary = match parts.as_ref() {
            ["resource", _, ..] => 2,
            ["folder", _, ..] => parts.len(),
            _ => 0,
        };
        let mut path = format!("/{}", parts.join("/"));
        for depth in (boundary..=parts.len()).rev() {
            if let Some(masks) = self.paths.get(&path) {
                return if depth != parts.len() {
                    masks.descendants.0
                } else if below {
                    masks.any_below.0
                } else {
                    masks.effective.0
                };
            }
            path.truncate(path.rfind('/').unwrap_or(0).max(1));
        }
        0
    }

    pub fn effective(&self, parts: &[&str]) -> u64 {
        self.resolve(parts, false)
    }

    pub fn any_below(&self, parts: &[&str]) -> u64 {
        self.resolve(parts, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_round_trips_above_the_javascript_integer_limit() {
        let mask = PrivilegeMask((1 << 63) | 1);
        let wire = serde_json::to_string(&mask).unwrap();
        assert_eq!(wire, "\"9223372036854775809\"");
        assert_eq!(serde_json::from_str::<PrivilegeMask>(&wire).unwrap(), mask);
    }

    #[test]
    fn unlisted_remotes_and_folders_inherit_nothing() {
        let masks = |mask| PathMasks {
            effective: PrivilegeMask(mask),
            descendants: PrivilegeMask(mask),
            any_below: PrivilegeMask(mask),
        };
        let projection = PermissionProjection {
            paths: [("/", 1), ("/folder/west", 2), ("/resource/site", 4)]
                .map(|(path, mask)| (path.to_string(), masks(mask)))
                .into(),
            unavailable: Vec::new(),
        };
        assert_eq!(projection.effective(&["system"]), 1);
        assert_eq!(projection.effective(&["folder", "west"]), 2);
        assert_eq!(projection.effective(&["folder/east"]), 0);
        assert_eq!(projection.effective(&["folder/west/hidden"]), 0);
        assert_eq!(projection.effective(&["resource/site/guest/100"]), 4);
        assert_eq!(projection.any_below(&["resource", "other"]), 0);
    }
}
