//! The master password end to end on the real encrypted store and key home, with an in-memory OS
//! store and a temporary data directory: turning it on, locking, unlocking, changing, turning it
//! off, "forgot it", and the idle lock with a clock the test holds.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use engine_connect::credentials::fake::SyncMemoryStore;
use engine_connect::credentials::{CredentialError, CredentialStore, SecretKind, VaultStatus};
use engine_connect::key_home::{KeyHomeStore, KEY_FILE, VAULT_FILE};
use engine_connect::secret_store::EncryptedStore;
use engine_connect::vault::KdfParams;

const DB: SecretKind = SecretKind::Database;
const PASSWORD: &str = "correct horse battery";

struct Rig {
    dir: tempfile::TempDir,
    os: Arc<SyncMemoryStore>,
}

impl Rig {
    fn new() -> Self {
        Self { dir: tempfile::tempdir().unwrap(), os: Arc::new(SyncMemoryStore::default()) }
    }

    fn path(&self) -> PathBuf {
        self.dir.path().to_owned()
    }

    /// A fresh process: new key home and new encrypted store over the same files and OS store.
    fn start(&self) -> EncryptedStore {
        let homes = KeyHomeStore::new(Arc::clone(&self.os), Some(self.path()), true).with_vault_params(KdfParams::FOR_TESTS);
        EncryptedStore::new(Box::new(Arc::new(homes)), Some(self.path().join(engine_storage::app_db::FILE_NAME)))
    }

    fn has_os_key(&self) -> bool {
        self.os.items().keys().any(|(kind, _)| *kind == SecretKind::MasterKey)
    }

    fn vault_file(&self) -> PathBuf {
        self.path().join(VAULT_FILE)
    }
}

fn locked_error(result: Result<Option<String>, CredentialError>) -> bool {
    matches!(result, Err(CredentialError::Locked))
}

#[test]
fn turning_it_on_moves_the_key_into_the_vault_and_the_secrets_stay_readable() {
    let rig = Rig::new();
    let store = rig.start();
    store.write(DB, "c1", "secret-one").unwrap();
    store.write(SecretKind::AiApiKey, "anthropic", "sk-ai").unwrap();
    // An item of an earlier version for a secret that is in the table, and one that is not.
    rig.os.items().insert((DB, "c1".into()), "old-one".into());
    rig.os.items().insert((DB, "c2".into()), "old-two".into());
    assert!(rig.has_os_key());
    assert_eq!(store.vault_status(), VaultStatus::Off);

    let leftovers = store.vault_enable(PASSWORD).unwrap();

    assert!(leftovers.is_empty(), "{leftovers:?}");
    assert_eq!(store.vault_status(), VaultStatus::Unlocked);
    assert!(rig.vault_file().is_file());
    assert!(!rig.has_os_key(), "the OS keeps nothing of the key");
    assert!(!rig.os.items().contains_key(&(DB, "c1".into())), "a copied legacy item goes");
    assert!(rig.os.items().contains_key(&(DB, "c2".into())), "an item never copied is left alone");
    assert_eq!(store.load(DB, "c1").unwrap().as_deref(), Some("secret-one"));
    assert_eq!(store.load(SecretKind::AiApiKey, "anthropic").unwrap().as_deref(), Some("sk-ai"));
    // New secrets are written under the same key.
    store.write(DB, "c3", "secret-three").unwrap();
    assert_eq!(store.load(DB, "c3").unwrap().as_deref(), Some("secret-three"));
}

#[test]
fn the_vault_file_holds_neither_the_password_nor_the_key_nor_a_secret() {
    let rig = Rig::new();
    let store = rig.start();
    store.write(DB, "c1", "very-secret-value").unwrap();
    store.vault_enable(PASSWORD).unwrap();
    for entry in std::fs::read_dir(rig.path()).unwrap() {
        let bytes = std::fs::read(entry.unwrap().path()).unwrap_or_default();
        for needle in [PASSWORD.as_bytes(), b"very-secret-value".as_slice()] {
            assert!(!bytes.windows(needle.len()).any(|window| window == needle));
        }
    }
    assert!(!rig.path().join(KEY_FILE).exists());
}

#[test]
fn a_locked_store_refuses_reads_and_writes_and_a_wrong_password_leaves_it_locked() {
    let rig = Rig::new();
    let store = rig.start();
    store.write(DB, "c1", "secret-one").unwrap();
    store.vault_enable(PASSWORD).unwrap();

    store.vault_lock();
    assert_eq!(store.vault_status(), VaultStatus::Locked);
    assert!(locked_error(store.load(DB, "c1")));
    assert_eq!(store.write(DB, "c9", "x").unwrap_err(), CredentialError::Locked);
    assert_eq!(store.vault_unlock("not the password").unwrap_err(), CredentialError::WrongPassword);
    assert_eq!(store.vault_status(), VaultStatus::Locked);
    assert!(locked_error(store.load(DB, "c1")));

    store.vault_unlock(PASSWORD).unwrap();
    assert_eq!(store.vault_status(), VaultStatus::Unlocked);
    assert_eq!(store.load(DB, "c1").unwrap().as_deref(), Some("secret-one"));
}

#[test]
fn a_new_process_starts_locked_and_a_missing_secret_needs_no_unlock() {
    let rig = Rig::new();
    let first = rig.start();
    first.write(DB, "c1", "secret-one").unwrap();
    first.vault_enable(PASSWORD).unwrap();
    drop(first);

    let second = rig.start();
    assert_eq!(second.vault_status(), VaultStatus::Locked);
    assert!(locked_error(second.load(DB, "c1")), "connect would ask");
    assert_eq!(second.load(DB, "nothing-saved").unwrap(), None);
    second.vault_unlock(PASSWORD).unwrap();
    assert_eq!(second.load(DB, "c1").unwrap().as_deref(), Some("secret-one"));
}

#[test]
fn a_legacy_os_item_is_not_read_while_the_vault_is_on() {
    let rig = Rig::new();
    let store = rig.start();
    store.write(DB, "c1", "secret-one").unwrap();
    store.vault_enable(PASSWORD).unwrap();
    rig.os.items().insert((DB, "late".into()), "from an older tablex".into());
    assert_eq!(store.load(DB, "late").unwrap(), None);
}

#[test]
fn changing_the_password_re_encrypts_and_the_old_one_stops_working() {
    let rig = Rig::new();
    let store = rig.start();
    store.write(DB, "c1", "secret-one").unwrap();
    store.vault_enable(PASSWORD).unwrap();
    let before = std::fs::read(rig.vault_file()).unwrap();

    assert_eq!(store.vault_change("wrong old one", "another long one").unwrap_err(), CredentialError::WrongPassword);
    assert_eq!(std::fs::read(rig.vault_file()).unwrap(), before, "a refused change touches nothing");
    assert!(store.vault_change(PASSWORD, "short").is_err());
    assert_eq!(std::fs::read(rig.vault_file()).unwrap(), before);

    store.vault_change(PASSWORD, "another long one").unwrap();
    assert_ne!(std::fs::read(rig.vault_file()).unwrap(), before);
    store.vault_lock();
    assert_eq!(store.vault_unlock(PASSWORD).unwrap_err(), CredentialError::WrongPassword);
    store.vault_unlock("another long one").unwrap();
    assert_eq!(store.load(DB, "c1").unwrap().as_deref(), Some("secret-one"));
}

#[test]
fn turning_it_off_puts_the_key_back_in_the_os_store_after_the_right_password() {
    let rig = Rig::new();
    let store = rig.start();
    store.write(DB, "c1", "secret-one").unwrap();
    store.vault_enable(PASSWORD).unwrap();
    store.vault_lock();

    assert_eq!(store.vault_disable("nope nope nope").unwrap_err(), CredentialError::WrongPassword);
    assert!(rig.vault_file().is_file() && !rig.has_os_key(), "a refused turn-off changes nothing");

    store.vault_disable(PASSWORD).unwrap();
    assert_eq!(store.vault_status(), VaultStatus::Off);
    assert!(!rig.vault_file().exists());
    assert!(rig.has_os_key());
    // A fresh process reads the secret as before the master password existed.
    assert_eq!(rig.start().load(DB, "c1").unwrap().as_deref(), Some("secret-one"));
}

#[test]
fn a_vault_that_cannot_be_written_changes_nothing() {
    let rig = Rig::new();
    let store = rig.start();
    store.write(DB, "c1", "secret-one").unwrap();
    // Something is in the vault's place already: refused, and left alone.
    std::fs::create_dir(rig.vault_file()).unwrap();
    assert!(store.vault_enable(PASSWORD).is_err());
    std::fs::remove_dir(rig.vault_file()).unwrap();

    assert!(store.vault_enable("short").is_err(), "too short");
    assert_eq!(store.vault_status(), VaultStatus::Off);
    assert!(rig.has_os_key(), "the key is still where it was");
    assert_eq!(store.load(DB, "c1").unwrap().as_deref(), Some("secret-one"));
}

#[test]
fn an_old_key_copy_that_cannot_be_removed_is_named_in_the_answer_and_the_vault_is_on() {
    let rig = Rig::new();
    let store = rig.start();
    store.write(DB, "c1", "secret-one").unwrap();
    rig.os.failing_delete.store(true, std::sync::atomic::Ordering::SeqCst);
    let leftovers = store.vault_enable(PASSWORD).unwrap();
    assert!(leftovers.iter().any(|item| item.contains("the key in the")), "{leftovers:?}");
    assert_eq!(store.vault_status(), VaultStatus::Unlocked);
    assert_eq!(store.load(DB, "c1").unwrap().as_deref(), Some("secret-one"));
}

#[test]
fn forgetting_the_password_deletes_the_vault_and_the_secrets_and_starts_clean() {
    let rig = Rig::new();
    let store = rig.start();
    store.write(DB, "c1", "secret-one").unwrap();
    store.vault_enable(PASSWORD).unwrap();
    store.vault_lock();

    store.reset().unwrap();

    assert_eq!(store.vault_status(), VaultStatus::Off);
    assert!(!rig.vault_file().exists());
    assert_eq!(store.load(DB, "c1").unwrap(), None, "connections ask for their passwords again");
    store.write(DB, "c1", "typed again").unwrap();
    assert_eq!(rig.start().load(DB, "c1").unwrap().as_deref(), Some("typed again"));
    assert!(rig.has_os_key(), "a fresh key in the OS store");
}

#[test]
fn the_idle_lock_follows_the_clock_it_is_given_and_a_use_restarts_it() {
    let rig = Rig::new();
    let store = rig.start();
    store.write(DB, "c1", "secret-one").unwrap();
    store.vault_enable(PASSWORD).unwrap();
    let idle = Duration::from_secs(5 * 60);
    let start = Instant::now();

    assert!(!store.vault_lock_if_idle(start + Duration::from_secs(4 * 60), idle));
    assert_eq!(store.vault_status(), VaultStatus::Unlocked);
    assert!(store.vault_lock_if_idle(start + Duration::from_secs(6 * 60), idle));
    assert_eq!(store.vault_status(), VaultStatus::Locked);
    assert!(locked_error(store.load(DB, "c1")));
    assert!(!store.vault_lock_if_idle(start + Duration::from_secs(60 * 60), idle), "already locked");

    // A use after the unlock counts: the key is asked for again, so the idle time starts over.
    store.vault_unlock(PASSWORD).unwrap();
    assert_eq!(store.load(DB, "c1").unwrap().as_deref(), Some("secret-one"));
    let used = Instant::now();
    assert!(!store.vault_lock_if_idle(used + Duration::from_secs(60), idle));
    assert!(store.vault_lock_if_idle(used + Duration::from_secs(10 * 60), idle));
}

#[test]
fn a_store_that_does_not_save_passwords_cannot_get_a_master_password() {
    let rig = Rig::new();
    std::fs::write(rig.path().join(engine_connect::key_home::CHOICE_FILE), "none").unwrap();
    let store = rig.start();
    assert!(store.vault_enable(PASSWORD).is_err());
    assert_eq!(store.vault_status(), VaultStatus::Off);
}

#[test]
fn a_vault_from_a_newer_tablex_is_refused_by_name_and_left_alone() {
    let rig = Rig::new();
    let store = rig.start();
    store.write(DB, "c1", "secret-one").unwrap();
    store.vault_enable(PASSWORD).unwrap();
    store.vault_lock();
    let mut bytes = std::fs::read(rig.vault_file()).unwrap();
    bytes[8] = 9;
    std::fs::write(rig.vault_file(), &bytes).unwrap();
    let error = store.vault_unlock(PASSWORD).unwrap_err().to_string();
    assert!(error.contains("newer tablex"), "{error}");
    assert_eq!(std::fs::read(rig.vault_file()).unwrap(), bytes);
    // A damaged file is damage, not a wrong password.
    bytes[8] = 1;
    std::fs::write(rig.vault_file(), &bytes[..30]).unwrap();
    let error = store.vault_unlock(PASSWORD).unwrap_err().to_string();
    assert!(error.contains("damaged"), "{error}");
}

#[test]
fn the_key_cannot_be_moved_to_a_file_while_the_vault_holds_it() {
    use engine_connect::key_home::{Home, Need};
    let rig = Rig::new();
    let homes = Arc::new(KeyHomeStore::new(Arc::clone(&rig.os), Some(rig.path()), true).with_vault_params(KdfParams::FOR_TESTS));
    let store = EncryptedStore::new(Box::new(Arc::clone(&homes)), Some(rig.path().join(engine_storage::app_db::FILE_NAME)));
    store.write(DB, "c1", "secret-one").unwrap();
    store.vault_enable(PASSWORD).unwrap();
    let error = homes.switch(Home::File).unwrap_err().to_string();
    assert!(error.contains("turn the master password off"), "{error}");
    assert!(!rig.path().join(KEY_FILE).exists(), "no key file was written");
    assert_eq!(homes.need(), Need::Nothing, "the keyring questions are not asked");
    store.vault_disable(PASSWORD).unwrap();
    homes.switch(Home::File).unwrap();
    assert!(rig.path().join(KEY_FILE).is_file(), "off again: the choice works as before");
}
