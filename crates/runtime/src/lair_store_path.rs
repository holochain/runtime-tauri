//! Keeps the lair config's `storeFile` inside the directory the config is in.
//!
//! Holochain writes `lair-keystore-config.yaml` once, with the absolute path of
//! the sqlcipher store, and reads it back verbatim on every later start
//! (`holochain_keystore::lair_keystore::spawn_lair_keystore_in_proc`). iOS does
//! not keep an app's data container at one path: the simulator moves it on
//! every `simctl install`, and Apple documents that a device can move it on an
//! update. After a move the saved `storeFile` names a directory that no longer
//! exists, and lair fails with `NotFound`.
//!
//! The config cannot be deleted and recreated, because it holds the salts that
//! unlock the store. So the repair rewrites `storeFile` alone, through lair's
//! own config type, to `<config dir>/store_file`. That is where
//! `LairServerConfigInner::new` puts it, and the runtime always spawns lair
//! with the data root as its root (phase (a) of
//! `Runtime::new_with_boot_config`).
//!
//! The corrected config is written back to disk, not only held in memory,
//! because `spawn_lair_keystore_in_proc` takes a path and reads the file
//! itself. The write goes to a temporary file beside the config, which is then
//! renamed over it, so a crash leaves either the old or the new config.
//!
//! `connectionUrl` is left alone: the in-process keystore binds no socket.

use std::path::{Path, PathBuf};

use lair_keystore_api::config::LairServerConfigInner;

use crate::{RuntimeError, RuntimeResult};

/// The store file name lair uses inside its root (`STORE_FILE_NAME` in
/// `lair_keystore_api::config`, which lair does not export).
const STORE_FILE_NAME: &str = "store_file";

/// Repoints the config at `config_path` so its `storeFile` is in the config's
/// own directory. Returns the path it replaced, or `None` when there is no
/// config yet or it already points there.
pub(crate) fn repair_lair_store_path(config_path: &Path) -> RuntimeResult<Option<PathBuf>> {
    let bytes = match std::fs::read(config_path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(RuntimeError::Lair(e.into())),
    };
    let Some(dir) = config_path.parent() else {
        return Ok(None);
    };
    let wanted = dir.join(STORE_FILE_NAME);

    // A config lair cannot read is left to holochain, which handles it as it
    // did before this repair existed.
    let Ok(mut config) = LairServerConfigInner::from_bytes(&bytes) else {
        log::warn!("lair config at {config_path:?} did not parse; store path not checked");
        return Ok(None);
    };
    if config.store_file == wanted {
        return Ok(None);
    }
    let previous = std::mem::replace(&mut config.store_file, wanted);

    let tmp = config_path.with_extension("yaml.tmp");
    std::fs::write(&tmp, config.to_string()).map_err(|e| RuntimeError::Lair(e.into()))?;
    std::fs::rename(&tmp, config_path).map_err(|e| RuntimeError::Lair(e.into()))?;
    Ok(Some(previous))
}

#[cfg(test)]
mod tests {
    use super::*;
    use holochain_keystore::lair_keystore::spawn_lair_keystore_in_proc;
    use lair_keystore_api::types::SharedLockedArray;
    use sodoken::LockedArray;
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;

    const CONFIG: &str = "lair-keystore-config.yaml";
    const TAG: &str = "before-the-move";

    fn passphrase() -> SharedLockedArray {
        Arc::new(Mutex::new(LockedArray::from(vec![1, 2, 3, 4])))
    }

    /// A keystore created in `<tmp>/old`, holding one seed, whose directory is
    /// then renamed to `<tmp>/new`, as iOS does with an app container.
    async fn moved_keystore() -> (TempDir, PathBuf, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let old = tmp.path().join("old");
        let new = tmp.path().join("new");
        std::fs::create_dir_all(&old).unwrap();
        let client = spawn_lair_keystore_in_proc(&old.join(CONFIG), passphrase())
            .await
            .unwrap();
        client
            .lair_client()
            .new_seed(TAG.into(), None, false)
            .await
            .unwrap();
        // The old process is gone before iOS moves its container. Here the
        // keystore must be shut down so it releases the store's file lock.
        client.shutdown().await.unwrap();
        drop(client);
        std::fs::rename(&old, &new).unwrap();
        (tmp, old, new)
    }

    /// The negative control: without the repair, the keystore does not open
    /// from the moved directory. This is the iOS `Lair NotFound`.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_moved_keystore_does_not_open_without_the_repair() {
        let (_tmp, _old, new) = moved_keystore().await;
        let err = spawn_lair_keystore_in_proc(&new.join(CONFIG), passphrase())
            .await
            .err()
            .expect("the keystore opened from a moved directory");
        assert!(err.to_string().contains("NotFound"), "{err}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_moved_keystore_opens_after_the_repair_with_its_keys() {
        let (_tmp, old, new) = moved_keystore().await;
        let config_path = new.join(CONFIG);

        let previous = repair_lair_store_path(&config_path).unwrap();
        assert_eq!(previous, Some(old.join(STORE_FILE_NAME)));

        let client = spawn_lair_keystore_in_proc(&config_path, passphrase())
            .await
            .unwrap();
        assert!(client.lair_client().get_entry(TAG.into()).await.is_ok());

        // Only storeFile changed: the salts still unlock the store (above),
        // and a second repair finds nothing to do.
        assert_eq!(repair_lair_store_path(&config_path).unwrap(), None);
    }

    #[test]
    fn no_config_yet_is_not_an_error() {
        let tmp = TempDir::new().unwrap();
        assert_eq!(
            repair_lair_store_path(&tmp.path().join(CONFIG)).unwrap(),
            None
        );
    }

    #[test]
    fn a_config_lair_cannot_parse_is_left_alone() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join(CONFIG);
        std::fs::write(&path, "not: [a lair config").unwrap();
        assert_eq!(repair_lair_store_path(&path).unwrap(), None);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "not: [a lair config"
        );
    }
}
