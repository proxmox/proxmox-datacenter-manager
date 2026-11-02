//! Shared schemas for Proxmox VE guest settings.

use proxmox_schema::{ApiStringFormat, Schema, StringSchema, const_regex};

const_regex! {
    /// Regex for the guest tags Proxmox VE accepts.
    pub PVE_TAG_REGEX = r"^(?i)[a-z0-9_][a-z0-9_\-+.]*$";
}

pub const PVE_TAG_FORMAT: ApiStringFormat = ApiStringFormat::Pattern(&PVE_TAG_REGEX);

pub const PVE_TAG_SCHEMA: Schema = StringSchema::new("A tag of a guest.")
    .format(&PVE_TAG_FORMAT)
    .schema();

pub const PVE_CONFIG_DIGEST_SCHEMA: Schema = StringSchema::new(
    "Prevent changes if the configuration file has a different digest, to avoid overwriting \
    concurrent modifications.",
)
.max_length(40)
.schema();

/// Splits a Proxmox VE tag list (`;`, `,`, or spaces) into non-empty tags.
pub fn split_pve_tags(tags: &str) -> Vec<String> {
    tags.split([';', ',', ' '])
        .filter(|tag| !tag.is_empty())
        .map(String::from)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{PVE_TAG_SCHEMA, split_pve_tags};

    #[test]
    fn tags_like_pve() {
        for tag in ["prod", "C++", "_internal", "v1.2-beta"] {
            assert!(PVE_TAG_SCHEMA.parse_simple_value(tag).is_ok(), "{tag}");
        }
        for tag in ["", "+tag", "-tag", ".tag", "some tag", "a;b", "a,b"] {
            assert!(PVE_TAG_SCHEMA.parse_simple_value(tag).is_err(), "{tag}");
        }
    }

    #[test]
    fn splits_tag_lists() {
        assert_eq!(split_pve_tags(""), Vec::<String>::new());
        assert_eq!(split_pve_tags(" ; , "), Vec::<String>::new());
        assert_eq!(
            split_pve_tags("prod;web, tier-1  db"),
            vec!["prod", "web", "tier-1", "db"]
        );
    }
}
