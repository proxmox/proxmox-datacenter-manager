use anyhow::Error;
use serde::{Serialize, de::DeserializeOwned};

use proxmox_config_digest::ConfigDigest;
use proxmox_product_config::{ApiLockGuard, ProductConfig, open_api_lockfile};
use proxmox_section_config::typed::{ApiSectionDataEntry, SectionConfigData};
use proxmox_sys::fs::{file_read_optional_string, replace_file};

pub(crate) fn read<T: ApiSectionDataEntry + DeserializeOwned>(
    product: &ProductConfig,
    filename: &str,
) -> Result<(SectionConfigData<T>, ConfigDigest), Error> {
    let path = product.config_dir().join(filename);
    let content = file_read_optional_string(&path)?.unwrap_or_default();
    let data = T::parse_section_config(path, &content)?;
    Ok((data, ConfigDigest::from_slice(content)))
}

pub(crate) fn write<T: ApiSectionDataEntry + Serialize>(
    product: &ProductConfig,
    filename: &str,
    config: &SectionConfigData<T>,
) -> Result<(), Error> {
    let path = product.config_dir().join(filename);
    let content = T::write_section_config(&path, config)?;
    replace_file(
        path,
        content.as_bytes(),
        product.default_file_create_options(),
        true,
    )
}

pub(crate) fn lock(product: &ProductConfig, filename: &str) -> Result<ApiLockGuard, Error> {
    open_api_lockfile(product.config_dir().join(filename), None, true)
}
