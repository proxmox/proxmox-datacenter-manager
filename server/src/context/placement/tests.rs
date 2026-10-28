use std::cell::Cell;
use std::fs::File;
use std::path::PathBuf;
use std::time::{Duration, UNIX_EPOCH};

use proxmox_product_config::{ApiLockGuard, ProductConfigParams};
use proxmox_section_config::typed::ApiSectionDataEntry;

use super::*;

const FOLDERS: &str = "folder: eu\n\nfolder: eu/at\n\nfolder: north\n";
const REMOTES: &str = concat!(
    "pve: filed\n    authid root@pam!api\n    nodes localhost\n    token -\n    folder eu/at\n",
    "    disable true\n\npve: direct\n    authid root@pam!api\n    nodes localhost\n    token -\n",
);

struct SourceFile {
    path: PathBuf,
    tracked: bool,
    reads: Cell<usize>,
    replacement: Cell<Option<&'static str>>,
}

impl RemoteConfig for SourceFile {
    fn config_path(&self) -> Option<&Path> {
        self.tracked.then_some(&self.path)
    }

    fn read(&self) -> Result<(SectionConfigData<Remote>, ConfigDigest), Error> {
        self.reads.set(self.reads.get() + 1);
        let data = fs::read_to_string(&self.path)?;
        if let Some(replacement) = self.replacement.take() {
            replace(&self.path, replacement, 42)?;
        }
        Ok((
            Remote::parse_section_config(&self.path, &data)?,
            ConfigDigest::from_slice(data),
        ))
    }

    fn read_secret_token(&self, _: &Remote) -> Result<String, Error> {
        panic!("placement must not read secrets")
    }
    fn lock(&self) -> Result<ApiLockGuard, Error> {
        unreachable!()
    }
    fn write(&self, _: SectionConfigData<Remote>) -> Result<(), Error> {
        unreachable!()
    }
}

fn replace(path: &Path, content: &str, nanos: u32) -> Result<(), Error> {
    let tmp = path.with_extension("new");
    fs::write(&tmp, content)?;
    File::open(&tmp)?.set_modified(UNIX_EPOCH + Duration::new(1_000_000, nanos))?;
    fs::rename(tmp, path)?;
    Ok(())
}

fn sources() -> Result<(tempfile::TempDir, ProductConfig, SourceFile), Error> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    let user = nix::unistd::User::from_uid(nix::unistd::Uid::current())?.unwrap();
    let product = ProductConfig::new(ProductConfigParams {
        api_user: user.clone(),
        priv_user: user,
        config_dir: dir.into(),
        state_dir: dir.into(),
        run_dir: dir.into(),
        cache_dir: dir.into(),
    });
    let path = dir.join("remotes.cfg");
    replace(&path, REMOTES, 1)?;
    Ok((
        tmp,
        product,
        SourceFile {
            path,
            tracked: true,
            reads: Cell::new(0),
            replacement: Cell::new(None),
        },
    ))
}

#[test]
fn independent_caches_follow_folder_replacement_and_repair() -> Result<(), Error> {
    let (_tmp, product, remotes) = sources()?;
    let first = PlacementCache::default();
    let second = PlacementCache::default();
    let path = product.config_dir().join(folders::FILENAME);
    let missing = first.get(&product, &remotes)?;
    assert_eq!(missing.home("filed")?, Home::Unknown);
    assert_eq!(missing.home("direct")?, Home::Unfiled);
    assert!(missing.members("eu")?.is_none());
    replace(&path, FOLDERS, 10)?;
    for cache in [&first, &second] {
        let index = cache.get(&product, &remotes)?;
        assert_eq!(index.home("filed")?, Home::Filed("eu/at"));
        assert_eq!(
            index.members("eu")?.unwrap().as_ref(),
            &HashSet::from(["filed".into()])
        );
        assert!(index.members("north")?.unwrap().is_empty());
        assert!(index.members("at")?.is_none());
        assert!(Arc::ptr_eq(&index, &cache.get(&product, &remotes)?));
    }
    replace(&path, "folder: eu/at\n", 11)?;
    for cache in [&first, &second] {
        let index = cache.get(&product, &remotes)?;
        assert_eq!(index.home("filed"), Err(PlacementError::Folders));
        assert_eq!(index.home("direct")?, Home::Unfiled);
        assert!(index.members("at").is_err());
    }
    replace(&path, "folder: eu\n\nfolder: eu/at\n", 12)?;
    for cache in [&first, &second] {
        let index = cache.get(&product, &remotes)?;
        assert_eq!(index.home("filed")?, Home::Filed("eu/at"));
        assert!(index.members("north")?.is_none());
    }
    Ok(())
}

#[test]
fn changed_remote_revision_is_not_published_with_old_contents() -> Result<(), Error> {
    let (_tmp, product, remotes) = sources()?;
    let cache = PlacementCache::default();
    remotes.replacement.set(Some(""));
    let index = cache.get(&product, &remotes)?;
    assert!(index.remotes()?.0.is_empty());
    assert_eq!(remotes.reads.get(), 2);
    assert!(Arc::ptr_eq(&index, &cache.get(&product, &remotes)?));
    replace(&remotes.path, "bad", 43)?;
    let broken = cache.get(&product, &remotes)?;
    assert!(broken.remotes().is_err());
    assert_eq!(broken.home("direct"), Err(PlacementError::Remotes));
    replace(&remotes.path, REMOTES, 44)?;
    assert_eq!(
        cache.get(&product, &remotes)?.home("direct")?,
        Home::Unfiled
    );
    Ok(())
}

#[test]
fn untracked_sources_and_inline_tokens_do_not_warm_the_cache() -> Result<(), Error> {
    let (_tmp, product, mut remotes) = sources()?;
    let cache = PlacementCache::default();
    remotes.tracked = false;
    assert!(!Arc::ptr_eq(
        &cache.get(&product, &remotes)?,
        &cache.get(&product, &remotes)?
    ));
    remotes.tracked = true;
    replace(
        &remotes.path,
        &REMOTES.replace("token -", "token inline"),
        2,
    )?;
    assert!(!Arc::ptr_eq(
        &cache.get(&product, &remotes)?,
        &cache.get(&product, &remotes)?
    ));
    Ok(())
}

#[test]
fn replacement_with_equal_time_and_size_is_a_new_revision() -> Result<(), Error> {
    let (_tmp, product, remotes) = sources()?;
    replace(&product.config_dir().join(folders::FILENAME), FOLDERS, 10)?;
    let cache = PlacementCache::default();
    assert_eq!(
        cache.get(&product, &remotes)?.home("filed")?,
        Home::Filed("eu/at")
    );
    replace(
        &remotes.path,
        &REMOTES.replace("folder eu/at", "folder north"),
        1,
    )?;
    assert_eq!(
        cache.get(&product, &remotes)?.home("filed")?,
        Home::Filed("north")
    );
    Ok(())
}
