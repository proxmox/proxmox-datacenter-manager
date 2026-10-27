use anyhow::Error;

use proxmox_product_config::{ApiLockGuard, ProductConfig};
use proxmox_section_config::typed::SectionConfigData;

use pdm_api_types::{ConfigDigest, views::ViewConfigEntry};

use crate::section_file;

const FILENAME: &str = "views.cfg";

pub fn config(
    product: &ProductConfig,
) -> Result<(SectionConfigData<ViewConfigEntry>, ConfigDigest), Error> {
    section_file::read(product, FILENAME)
}

pub fn lock_config(product: &ProductConfig) -> Result<ApiLockGuard, Error> {
    section_file::lock(product, ".views.lock")
}

pub fn save_config(
    product: &ProductConfig,
    config: &SectionConfigData<ViewConfigEntry>,
) -> Result<(), Error> {
    section_file::write(product, FILENAME, config)
}
