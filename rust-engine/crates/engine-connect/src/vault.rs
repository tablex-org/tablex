//! The master password vault: the file that holds the master key of the encrypted secrets table
//! ([`crate::secret_store`]) when the user turned the master password on. The secrets stay in the
//! `secrets` table, sealed with that key as ever; the key leaves the OS credential store and
//! lives here instead, wrapped by a key derived from the password, so nothing can read a saved
//! secret until the password was typed (see [`crate::key_home`] for how it is wired in).
//!
//! File `<app data dir>/master.vault`, all integers big-endian:
//!
//! | bytes | what |
//! |---|---|
//! | 8 | magic `TXVAULT\0` |
//! | 1 | format version ([`VERSION`]) |
//! | 1 | key derivation: 1 = Argon2id 1.3 |
//! | 4 + 4 + 4 | Argon2 memory (KiB), iterations, lanes: the parameters this file was made with |
//! | 16 | random salt |
//! | 32 | verifier: the second half of the Argon2 output, so a wrong password is told from damage |
//! | 12 | random AES-256-GCM nonce |
//! | 32 + 16 | the master key, sealed; the bytes above are the associated data |
//!
//! Argon2id (`argon2`, RustCrypto) derives 64 bytes from password and salt: the first 32 are the
//! AES key, the last 32 the verifier. A verifier that does not match is [`VaultError::WrongPassword`];
//! one that matches with a ciphertext that does not open is [`VaultError::Corrupt`]. A file made by
//! a newer tablex (version above [`VERSION`]) is [`VaultError::Unsupported`], never read as damage.
//! The parameters are read from the file (and bounded), so they can be raised later without
//! locking anyone out. Keys and derived bytes live in wiped buffers; nothing here logs or prints
//! a password or a key.

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use argon2::{Algorithm, Argon2, Params, Version};
use zeroize::Zeroizing;

pub const MAGIC: &[u8; 8] = b"TXVAULT\0";
pub const VERSION: u8 = 1;
const KDF_ARGON2ID: u8 = 1;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const VERIFIER_LEN: usize = 32;
pub const KEY_LEN: usize = 32;
const TAG_LEN: usize = 16;
/// Everything before the nonce: the associated data.
const AAD_LEN: usize = 8 + 1 + 1 + 12 + SALT_LEN + VERIFIER_LEN;
const FILE_LEN: usize = AAD_LEN + NONCE_LEN + KEY_LEN + TAG_LEN;

/// Where the master password stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultStatus {
    /// Not in use (the default): the key lives in the OS credential store (or a key file).
    Off,
    /// On, and the key is not in memory.
    Locked,
    /// On, and the key is in memory.
    Unlocked,
}

/// What the password has to be at least (in characters) when it is chosen.
pub const MIN_PASSWORD_CHARS: usize = 8;

/// The key of the secrets table: 32 random bytes, wiped when dropped.
pub type Key = Zeroizing<[u8; KEY_LEN]>;

/// Argon2id cost, stored in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KdfParams {
    pub memory_kib: u32,
    pub iterations: u32,
    pub lanes: u32,
}

impl Default for KdfParams {
    /// 64 MiB, 3 passes, 1 lane: well above the usual interactive minimum, about a fifth of a
    /// second on a laptop.
    fn default() -> Self {
        Self { memory_kib: 64 * 1024, iterations: 3, lanes: 1 }
    }
}

impl KdfParams {
    /// Cheap parameters so tests do not spend seconds on every unlock.
    #[cfg(any(test, feature = "testing"))]
    pub const FOR_TESTS: Self = Self { memory_kib: 64, iterations: 1, lanes: 1 };

    /// A file asking for more than this is refused as damaged instead of exhausting the machine.
    fn within_limits(self) -> bool {
        (8..=1024 * 1024).contains(&self.memory_kib)
            && (1..=32).contains(&self.iterations)
            && (1..=16).contains(&self.lanes)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultError {
    /// The password is not the one that made the file.
    WrongPassword,
    /// The file is not a vault, is cut short, or was changed.
    Corrupt(&'static str),
    /// The file was made by a newer tablex.
    Unsupported(u8),
    /// A new password that is too short.
    TooShort,
    /// The key derivation or the random source failed.
    Failed(String),
}

impl std::fmt::Display for VaultError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WrongPassword => f.write_str("the master password is not right"),
            Self::Corrupt(why) => write!(f, "the master password vault is damaged ({why})"),
            Self::Unsupported(version) => write!(
                f,
                "the master password vault is version {version}, made by a newer tablex than this one"
            ),
            Self::TooShort => write!(f, "the master password needs at least {MIN_PASSWORD_CHARS} characters"),
            Self::Failed(why) => write!(f, "the master password vault could not be made: {why}"),
        }
    }
}

impl std::error::Error for VaultError {}

/// A new password: long enough.
pub fn check_new_password(password: &str) -> Result<(), VaultError> {
    if password.chars().count() < MIN_PASSWORD_CHARS {
        Err(VaultError::TooShort)
    } else {
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strength {
    Weak,
    Fair,
    Strong,
}

/// A rough hint for the field that asks for a new password (length and variety only; it never
/// blocks, [`check_new_password`] does).
pub fn strength(password: &str) -> Strength {
    let len = password.chars().count();
    let distinct = password.chars().collect::<std::collections::HashSet<_>>().len();
    let classes = [
        password.chars().any(char::is_lowercase),
        password.chars().any(char::is_uppercase),
        password.chars().any(|c| c.is_ascii_digit()),
        password.chars().any(|c| !c.is_alphanumeric()),
    ]
    .into_iter()
    .filter(|present| *present)
    .count();
    if len < MIN_PASSWORD_CHARS || distinct < 5 || (classes < 2 && len < 12) {
        Strength::Weak
    } else if len >= 14 || (len >= 10 && classes >= 3) {
        Strength::Strong
    } else {
        Strength::Fair
    }
}

/// A fresh random master key.
pub fn new_key() -> Result<Key, VaultError> {
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    random(&mut key[..])?;
    Ok(key)
}

fn random(bytes: &mut [u8]) -> Result<(), VaultError> {
    getrandom::getrandom(bytes).map_err(|e| VaultError::Failed(format!("no random bytes: {e}")))
}

fn derive(password: &str, salt: &[u8], params: KdfParams) -> Result<Zeroizing<[u8; KEY_LEN + VERIFIER_LEN]>, VaultError> {
    let argon_params = Params::new(params.memory_kib, params.iterations, params.lanes, Some(KEY_LEN + VERIFIER_LEN))
        .map_err(|e| VaultError::Failed(e.to_string()))?;
    let mut out = Zeroizing::new([0u8; KEY_LEN + VERIFIER_LEN]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, argon_params)
        .hash_password_into(password.as_bytes(), salt, &mut out[..])
        .map_err(|e| VaultError::Failed(e.to_string()))?;
    Ok(out)
}

fn cipher(derived: &[u8]) -> Aes256Gcm {
    Aes256Gcm::new(aes_gcm::Key::<Aes256Gcm>::from_slice(&derived[..KEY_LEN]))
}

/// The vault file's bytes holding `key`, locked by `password` under `params`, with a fresh salt
/// and nonce.
pub fn seal(password: &str, key: &Key, params: KdfParams) -> Result<Vec<u8>, VaultError> {
    let mut salt = [0u8; SALT_LEN];
    let mut nonce = [0u8; NONCE_LEN];
    random(&mut salt)?;
    random(&mut nonce)?;
    let derived = derive(password, &salt, params)?;
    let mut file = Vec::with_capacity(FILE_LEN);
    file.extend_from_slice(MAGIC);
    file.extend_from_slice(&[VERSION, KDF_ARGON2ID]);
    for value in [params.memory_kib, params.iterations, params.lanes] {
        file.extend_from_slice(&value.to_be_bytes());
    }
    file.extend_from_slice(&salt);
    file.extend_from_slice(&derived[KEY_LEN..]);
    debug_assert_eq!(file.len(), AAD_LEN);
    let sealed = cipher(&derived[..])
        .encrypt(Nonce::from_slice(&nonce), Payload { msg: &key[..], aad: &file })
        .map_err(|_| VaultError::Failed("encryption failed".into()))?;
    file.extend_from_slice(&nonce);
    file.extend_from_slice(&sealed);
    Ok(file)
}

/// The header's version and parameters, checked: what [`open`] would use.
fn header(bytes: &[u8]) -> Result<KdfParams, VaultError> {
    if bytes.len() < MAGIC.len() + 1 || &bytes[..MAGIC.len()] != MAGIC {
        return Err(VaultError::Corrupt("not a tablex vault"));
    }
    let version = bytes[MAGIC.len()];
    if version > VERSION {
        return Err(VaultError::Unsupported(version));
    }
    if version == 0 || bytes.len() != FILE_LEN {
        return Err(VaultError::Corrupt("the file is cut short or has extra bytes"));
    }
    if bytes[MAGIC.len() + 1] != KDF_ARGON2ID {
        return Err(VaultError::Corrupt("unknown key derivation"));
    }
    let number = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap_or_default());
    let params = KdfParams { memory_kib: number(10), iterations: number(14), lanes: number(18) };
    if params.within_limits() {
        Ok(params)
    } else {
        Err(VaultError::Corrupt("the key derivation settings are out of range"))
    }
}

/// The parameters `bytes` was made with.
pub fn params_of(bytes: &[u8]) -> Result<KdfParams, VaultError> {
    header(bytes)
}

/// Whether two byte strings are equal, in a time that does not depend on where they first differ.
fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |difference, (x, y)| difference | (x ^ y)) == 0
}

/// The master key in `bytes`, if `password` is the one that locked it.
pub fn open(bytes: &[u8], password: &str) -> Result<Key, VaultError> {
    let params = header(bytes)?;
    let salt = &bytes[22..22 + SALT_LEN];
    let verifier = &bytes[22 + SALT_LEN..AAD_LEN];
    let derived = derive(password, salt, params)?;
    if !same_bytes(&derived[KEY_LEN..], verifier) {
        return Err(VaultError::WrongPassword);
    }
    let plain = Zeroizing::new(
        cipher(&derived[..])
            .decrypt(
                Nonce::from_slice(&bytes[AAD_LEN..AAD_LEN + NONCE_LEN]),
                Payload { msg: &bytes[AAD_LEN + NONCE_LEN..], aad: &bytes[..AAD_LEN] },
            )
            .map_err(|_| VaultError::Corrupt("the sealed key does not open"))?,
    );
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    if plain.len() != KEY_LEN {
        return Err(VaultError::Corrupt("the sealed key has the wrong size"));
    }
    key.copy_from_slice(&plain);
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAST: KdfParams = KdfParams::FOR_TESTS;

    fn key(byte: u8) -> Key {
        Zeroizing::new([byte; KEY_LEN])
    }

    #[test]
    fn the_verifier_comparison_tells_equal_from_different_bytes_and_lengths() {
        assert!(same_bytes(b"abc", b"abc") && same_bytes(b"", b""));
        assert!(!same_bytes(b"abc", b"abd") && !same_bytes(b"abc", b"xbc") && !same_bytes(b"abc", b"ab"));
    }

    #[test]
    fn a_vault_opens_with_its_password_and_gives_the_key_back() {
        let bytes = seal("correct horse", &key(7), FAST).unwrap();
        assert_eq!(bytes.len(), FILE_LEN);
        assert_eq!(&bytes[..8], MAGIC);
        assert_eq!(*open(&bytes, "correct horse").unwrap(), [7u8; KEY_LEN]);
    }

    #[test]
    fn a_wrong_password_is_told_from_damage() {
        let bytes = seal("correct horse", &key(7), FAST).unwrap();
        assert_eq!(open(&bytes, "wrong horse").unwrap_err(), VaultError::WrongPassword);
        assert_eq!(open(&bytes, "").unwrap_err(), VaultError::WrongPassword);
        // The ciphertext damaged with the verifier intact: not a wrong password.
        let mut damaged = bytes.clone();
        *damaged.last_mut().unwrap() ^= 1;
        assert!(matches!(open(&damaged, "correct horse"), Err(VaultError::Corrupt(_))));
        // The associated data damaged (a flipped salt bit changes the derived key: wrong password).
        let mut other_salt = bytes.clone();
        other_salt[22] ^= 1;
        assert_eq!(open(&other_salt, "correct horse").unwrap_err(), VaultError::WrongPassword);
    }

    #[test]
    fn a_truncated_extended_or_foreign_file_is_corrupt() {
        let bytes = seal("correct horse", &key(1), FAST).unwrap();
        for len in [0, 5, 9, 40, bytes.len() - 1] {
            assert!(matches!(open(&bytes[..len], "correct horse"), Err(VaultError::Corrupt(_))), "{len}");
        }
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(matches!(open(&longer, "correct horse"), Err(VaultError::Corrupt(_))));
        assert!(matches!(open(&[0u8; FILE_LEN], "correct horse"), Err(VaultError::Corrupt(_))));
        assert!(matches!(open(b"just some text, not a vault at all", "x"), Err(VaultError::Corrupt(_))));
    }

    #[test]
    fn a_newer_version_is_unsupported_not_damaged() {
        let mut bytes = seal("correct horse", &key(1), FAST).unwrap();
        bytes[8] = VERSION + 1;
        assert_eq!(open(&bytes, "correct horse").unwrap_err(), VaultError::Unsupported(VERSION + 1));
        bytes[8] = 0;
        assert!(matches!(open(&bytes, "correct horse"), Err(VaultError::Corrupt(_))));
    }

    #[test]
    fn the_parameters_are_stored_and_read_back_and_a_hostile_file_cannot_ask_for_the_moon() {
        let params = KdfParams { memory_kib: 128, iterations: 2, lanes: 2 };
        let bytes = seal("correct horse", &key(1), params).unwrap();
        assert_eq!(params_of(&bytes).unwrap(), params);
        assert_eq!(*open(&bytes, "correct horse").unwrap(), [1u8; KEY_LEN]);
        let mut huge = bytes.clone();
        huge[10..14].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(matches!(open(&huge, "correct horse"), Err(VaultError::Corrupt(_))));
        assert_eq!(KdfParams::default().memory_kib, 65_536);
    }

    #[test]
    fn two_vaults_of_the_same_key_and_password_differ() {
        let a = seal("correct horse", &key(1), FAST).unwrap();
        let b = seal("correct horse", &key(1), FAST).unwrap();
        assert_ne!(a, b, "fresh salt and nonce each time");
    }

    #[test]
    fn the_key_is_not_in_the_file_in_the_clear() {
        let bytes = seal("correct horse", &key(0xAB), FAST).unwrap();
        assert!(!bytes.windows(8).any(|window| window == [0xABu8; 8]));
        assert!(!bytes.windows(13).any(|window| window == b"correct horse"));
    }

    #[test]
    fn a_new_password_needs_eight_characters_and_the_hint_follows_length_and_variety() {
        assert_eq!(check_new_password("short"), Err(VaultError::TooShort));
        assert_eq!(check_new_password("1234567"), Err(VaultError::TooShort));
        assert!(check_new_password("12345678").is_ok());
        // Characters, not bytes: eight accented letters are long enough.
        assert!(check_new_password("éééééééé").is_ok());
        assert_eq!(strength("abc"), Strength::Weak);
        assert_eq!(strength("aaaaaaaaaaaa"), Strength::Weak);
        assert_eq!(strength("abcdefgh"), Strength::Weak);
        assert_eq!(strength("abcdefgh1"), Strength::Fair);
        assert_eq!(strength("Abcdefgh12"), Strength::Strong);
        assert_eq!(strength("a long passphrase of words"), Strength::Strong);
    }
}
