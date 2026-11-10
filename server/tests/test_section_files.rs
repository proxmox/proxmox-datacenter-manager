use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

use anyhow::Error;
use pdm_api_types::folders::{Folder, FolderEntry};
use pdm_api_types::{ConfigDigest, views::ViewConfig};
use pdm_config::folders::{self, FolderTree};
use proxmox_product_config::{ApiLockGuard, ProductConfig};
use server::context::ContextFactory;

pub mod common;

fn check_lock(path: &Path, guard: ApiLockGuard) -> Result<(), Error> {
    let mut file = File::open(path)?;
    let mut try_lock = || proxmox_sys::fs::lock_file(&mut file, true, Some(Duration::ZERO));
    assert_eq!(try_lock().unwrap_err().kind(), ErrorKind::WouldBlock);
    drop(guard);
    try_lock()?;
    Ok(())
}

fn check_file_owner(path: &Path, product: &ProductConfig) -> Result<(), Error> {
    let stat = fs::metadata(path)?;
    assert_eq!(stat.mode() & 0o777, 0o640);
    assert_eq!(stat.uid(), product.api_user().uid.as_raw());
    assert_eq!(stat.gid(), product.api_user().gid.as_raw());
    Ok(())
}

#[tokio::test]
async fn folder_storage_validates_manual_edits() -> Result<(), Error> {
    common::test_setup();
    let factory = common::TestApplication::new();
    let app = factory.make_pdm_application()?;
    let product = app.product_config();
    let path = product.config_dir().join("folders.cfg");
    let (tree, digest) = folders::config(product)?;
    assert!(tree.entries().is_empty());
    assert_eq!(digest, ConfigDigest::from_slice([]));
    check_lock(
        &product.config_dir().join(".folders.lock"),
        folders::lock_config(product)?,
    )?;

    let mut entries = tree.into_entries();
    for folder in ["west", "west/vienna"] {
        let entry = Folder {
            path: folder.into(),
            comment: Some(format!("{folder} site")),
        };
        entries.insert(folder, FolderEntry::Folder(entry));
    }
    folders::save_config(product, &FolderTree::try_from(entries)?)?;
    assert!(
        fs::read_to_string(&path)?.contains("folder: west/vienna\n\tcomment west/vienna site\n")
    );
    let (tree, digest) = folders::config(product)?;
    assert_eq!(
        tree.get("west/vienna").unwrap().comment.as_deref(),
        Some("west/vienna site")
    );
    check_file_owner(&path, product)?;
    assert_eq!(digest, ConfigDigest::from_slice(fs::read(&path)?));
    fs::write(&path, "folder: west/vienna\n")?;
    assert!(folders::config(product).is_err());
    Ok(())
}

#[tokio::test]
async fn view_writes_use_the_application_directory_and_original_digest() -> Result<(), Error> {
    common::test_setup();
    let factory = common::TestApplication::new();
    let app = factory.make_pdm_application()?;
    let product = app.product_config();
    let path = product.config_dir().join("views.cfg");
    let (empty, missing) = pdm_config::views::config(product)?;
    assert!(empty.is_empty());
    assert_eq!(missing, ConfigDigest::from_slice([]));
    check_lock(
        &product.config_dir().join(".views.lock"),
        pdm_config::views::lock_config(product)?,
    )?;

    let original = "\nview: west\n    comment West site\n\n";
    fs::write(&path, original)?;
    let (_, digest) = pdm_config::views::config(product)?;
    assert_eq!(digest, ConfigDigest::from_slice(original));
    let mut env = proxmox_router::cli::CliEnvironment::new();
    proxmox_router::RpcEnvironment::set_auth_id(&mut env, Some("root@pam".into()));
    let view = ViewConfig {
        id: "east".into(),
        ..Default::default()
    };
    assert!(
        server::api::config::views::add_view(app.clone(), view.clone(), Some(missing), &mut env)
            .is_err()
    );
    assert_eq!(fs::read_to_string(&path)?, original);
    server::api::config::views::add_view(app.clone(), view, Some(digest), &mut env)?;
    let (views, digest) = pdm_config::views::config(product)?;
    assert!(views.contains_key("east") && views.contains_key("west"));
    assert_eq!(digest, ConfigDigest::from_slice(fs::read(&path)?));
    check_file_owner(&path, product)?;
    Ok(())
}
