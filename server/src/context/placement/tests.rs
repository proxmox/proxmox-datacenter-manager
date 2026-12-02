use std::cell::Cell;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use pdm_config::remotes::config_stamped;
use proxmox_product_config::{ApiLockGuard, ProductConfigParams};

use super::*;

const FOLDERS: &str = "folder: eu\n\nfolder: eu/at\n\nfolder: north\n";
const REMOTES: &str = concat!(
    "pve: filed\n    authid root@pam!api\n    nodes localhost\n    token -\n    folder eu/at\n",
    "    disable true\n\npve: direct\n    authid root@pam!api\n    nodes localhost\n    token -\n",
);

type RemoteRead = pdm_config::StampedRead<(SectionConfigData<Remote>, ConfigDigest)>;
type ReadHook = fn(&Path) -> RemoteRead;

struct SourceFile {
    path: PathBuf,
    tracked: bool,
    reads: Cell<usize>,
    next_read: Cell<Option<ReadHook>>,
}

impl RemoteConfig for SourceFile {
    fn config_path(&self) -> Option<&Path> {
        self.tracked.then_some(&self.path)
    }

    fn read(&self) -> Result<(SectionConfigData<Remote>, ConfigDigest), Error> {
        self.read_stamped().data
    }

    fn read_stamped(&self) -> RemoteRead {
        self.reads.set(self.reads.get() + 1);
        let read = self.next_read.take().unwrap_or(config_stamped);
        let mut result = read(&self.path);
        if !self.tracked {
            result.stamp = Stamp::Untracked;
        }
        result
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
            next_read: Cell::new(None),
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
    remotes.next_read.set(Some(|path| {
        let read = config_stamped(path);
        replace(path, "", 42).unwrap();
        read
    }));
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

#[test]
fn missing_key_cannot_retain_present_file_placement() -> Result<(), Error> {
    let (_tmp, product, remotes) = sources()?;
    fs::remove_file(&remotes.path)?;
    // The file exists only while it is being read. Both path checks see a missing file.
    remotes.next_read.set(Some(|path| {
        fs::write(path, REMOTES).unwrap();
        let read = config_stamped(path);
        fs::remove_file(path).unwrap();
        read
    }));
    let cache = PlacementCache::default();
    let first = cache.get(&product, &remotes)?;
    assert!(first.remotes()?.0.is_empty());
    assert_eq!(remotes.reads.get(), 2);
    let second = cache.get(&product, &remotes)?;
    assert!(second.remotes()?.0.is_empty());
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(remotes.reads.get(), 2);
    Ok(())
}

#[test]
fn unstable_read_is_retried_even_if_the_path_stamp_matches() -> Result<(), Error> {
    let (_tmp, product, remotes) = sources()?;
    remotes.next_read.set(Some(|path| {
        let mut read = config_stamped(path);
        read.stable = false;
        read
    }));
    let cache = PlacementCache::default();
    assert_eq!(
        cache.get(&product, &remotes)?.home("direct")?,
        Home::Unfiled
    );
    assert_eq!(remotes.reads.get(), 2);
    Ok(())
}

#[test]
fn transient_io_error_is_not_negatively_cached() -> Result<(), Error> {
    let (_tmp, product, remotes) = sources()?;
    // Reading the directory fails without changing the file or its stamp.
    remotes
        .next_read
        .set(Some(|path| config_stamped(path.parent().unwrap())));
    let cache = PlacementCache::default();

    // Transient I/O failure on an unchanged file surfaces immediately as `PlacementError::Remotes`
    // (not `Changing`), and is not retained: the next lookup recovers without any stamp change.
    let failed = cache.get(&product, &remotes)?;
    assert_eq!(failed.home("direct"), Err(PlacementError::Remotes));
    assert_eq!(remotes.reads.get(), 1);

    let recovered = cache.get(&product, &remotes)?;
    assert_eq!(recovered.home("direct")?, Home::Unfiled);
    assert_eq!(remotes.reads.get(), 2);

    let cached = cache.get(&product, &remotes)?;
    assert!(Arc::ptr_eq(&recovered, &cached));
    assert_eq!(remotes.reads.get(), 2);
    Ok(())
}

#[test]
fn stable_parse_error_is_negatively_cached_until_repaired() -> Result<(), Error> {
    let (_tmp, product, remotes) = sources()?;
    let folders_path = product.config_dir().join(folders::FILENAME);
    replace(&folders_path, "folder: eu/at\n", 10)?;

    let cache = PlacementCache::default();
    let broken_1 = cache.get(&product, &remotes)?;
    assert_eq!(broken_1.home("filed"), Err(PlacementError::Folders));
    assert_eq!(remotes.reads.get(), 1);

    let broken_2 = cache.get(&product, &remotes)?;
    assert!(Arc::ptr_eq(&broken_1, &broken_2));
    assert_eq!(remotes.reads.get(), 1);

    // Repairing folders.cfg changes its stamp and immediately invalidates the negative cache.
    replace(&folders_path, FOLDERS, 11)?;
    let repaired = cache.get(&product, &remotes)?;
    assert!(!Arc::ptr_eq(&broken_1, &repaired));
    assert_eq!(repaired.home("filed")?, Home::Filed("eu/at"));
    assert_eq!(remotes.reads.get(), 2);
    Ok(())
}
