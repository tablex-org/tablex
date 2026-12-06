//! Encrypted authentication (SECMEC 9, EUSRIDPWD): the user id and the password are encrypted with a key
//! both sides derive from a Diffie-Hellman exchange, with AES-256 or (older servers) DES. The client's
//! public key goes in ACCSEC, the server's comes back in ACCSECRD, and the two encrypted values travel
//! in SECCHK.

use aes::Aes256;
use cbc::cipher::block_padding::Pkcs7;
use cbc::cipher::{BlockModeEncrypt, KeyIvInit};
#[cfg(test)]
use cbc::cipher::BlockModeDecrypt;
use des::Des;
use num_bigint::BigUint;
use ring::digest;
use ring::rand::{SecureRandom, SystemRandom};

use crate::ddm::Text;
use crate::error::{protocol, Error, Result};

/// The two ciphers the exchange can run with, each with its own Diffie-Hellman group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cipher {
    /// AES-256-CBC with a 512-bit exchange.
    Aes,
    /// DES-CBC with a 256-bit exchange, for servers that do not offer AES.
    Des,
}

const AES_PRIME: [u8; 64] = [
    0xF2, 0x4F, 0x63, 0x15, 0x0E, 0xAA, 0x97, 0xCC, 0xE7, 0x8F, 0x57, 0x10, 0xC4, 0x5F, 0xAF, 0xBE, 0xB7, 0x1C, 0xF6, 0xA8, 0x72, 0x4F, 0x63, 0x14,
    0x0E, 0xAA, 0x97, 0xCC, 0xE7, 0x8F, 0x57, 0x10, 0xC4, 0x5F, 0xAF, 0xBE, 0xB7, 0x1C, 0xF6, 0xA8, 0x72, 0x4F, 0x63, 0x13, 0x08, 0xE3, 0x2B, 0x26,
    0xEA, 0x15, 0x94, 0x88, 0x9C, 0xBB, 0xFC, 0x91, 0xF6, 0xDF, 0x75, 0x24, 0x35, 0x2E, 0xF9, 0x79,
];
const AES_GENERATOR: [u8; 64] = [
    0xE8, 0xCE, 0x9E, 0x08, 0x44, 0xC6, 0x7A, 0x00, 0x9F, 0xB7, 0x84, 0x3C, 0xD9, 0x45, 0xA0, 0x58, 0x93, 0x5D, 0xA5, 0x1B, 0x02, 0x8A, 0x49, 0xE5,
    0xA9, 0x1F, 0x83, 0x1B, 0x78, 0x36, 0x44, 0x91, 0xCD, 0x0E, 0x0A, 0x8F, 0x72, 0x34, 0x5D, 0xF8, 0x07, 0x69, 0x54, 0x99, 0x26, 0xFD, 0x16, 0xEC,
    0xD6, 0xF6, 0x85, 0x94, 0x81, 0x64, 0x7C, 0xA9, 0xEF, 0xB2, 0xBA, 0xAC, 0x7B, 0xC0, 0x9A, 0x92,
];
const DES_PRIME: [u8; 32] = [
    0xC6, 0x21, 0x12, 0xD7, 0x3E, 0xE6, 0x13, 0xF0, 0x94, 0x7A, 0xB3, 0x1F, 0x0F, 0x68, 0x46, 0xA1,
    0xBF, 0xF5, 0xB3, 0xA4, 0xCA, 0x0D, 0x60, 0xBC, 0x1E, 0x4C, 0x7A, 0x0D, 0x8C, 0x16, 0xB3, 0xE3,
];
const DES_GENERATOR: [u8; 32] = [
    0x46, 0x90, 0xFA, 0x1F, 0x7B, 0x9E, 0x1D, 0x44, 0x42, 0xC8, 0x6C, 0x91, 0x14, 0x60, 0x3F, 0xDE,
    0xCF, 0x07, 0x1E, 0xDC, 0xEC, 0x5F, 0x62, 0x6E, 0x21, 0xE2, 0x56, 0xAE, 0xD9, 0xEA, 0x34, 0xE4,
];

impl Cipher {
    fn prime(self) -> &'static [u8] {
        match self {
            Cipher::Aes => &AES_PRIME,
            Cipher::Des => &DES_PRIME,
        }
    }

    fn generator(self) -> &'static [u8] {
        match self {
            Cipher::Aes => &AES_GENERATOR,
            Cipher::Des => &DES_GENERATOR,
        }
    }

    /// Size of public and shared keys in bytes.
    pub(crate) fn key_len(self) -> usize {
        self.prime().len()
    }

    /// The ENCALG of ACCSEC.
    pub(crate) fn encalg(self) -> u16 {
        match self {
            Cipher::Aes => 2,
            Cipher::Des => 1,
        }
    }
}

/// This side of one key exchange: a random private exponent and the public key made from it.
pub(crate) struct Exchange {
    cipher: Cipher,
    private: BigUint,
    pub(crate) public: Vec<u8>,
}

impl Exchange {
    pub(crate) fn new(cipher: Cipher) -> Result<Exchange> {
        let mut exponent = vec![0u8; cipher.key_len()];
        SystemRandom::new().fill(&mut exponent).map_err(|_| protocol("no random numbers for the key exchange"))?;
        if cipher == Cipher::Des {
            exponent[0] &= 0x7F; // 255 bits
        }
        Ok(Self::with_exponent(cipher, &exponent))
    }

    fn with_exponent(cipher: Cipher, exponent: &[u8]) -> Exchange {
        let private = BigUint::from_bytes_be(exponent);
        let public = pad(&BigUint::from_bytes_be(cipher.generator()).modpow(&private, &BigUint::from_bytes_be(cipher.prime())), cipher.key_len());
        Exchange { cipher, private, public }
    }

    /// The key and the IV both sides use for the credentials, from the server's public key.
    pub(crate) fn credentials_key(&self, server_public: &[u8]) -> Result<Key> {
        let len = self.cipher.key_len();
        if server_public.len() != len {
            return Err(protocol(format!("the server's key for the encrypted exchange has {} bytes, not {len}", server_public.len())));
        }
        let prime = BigUint::from_bytes_be(self.cipher.prime());
        let theirs = BigUint::from_bytes_be(server_public);
        // 1 and p - 1 would make the shared key one of two known values
        if theirs <= BigUint::from(1u8) || theirs >= &prime - 1u8 {
            return Err(protocol("the server's key for the encrypted exchange is out of range"));
        }
        let shared = pad(&theirs.modpow(&self.private, &prime), len);
        Ok(match self.cipher {
            Cipher::Aes => Key::Aes { key: aes_key(&shared), iv: server_public[24..40].try_into().unwrap() },
            // the middle 8 bytes of the shared key (DES ignores the parity bits), the middle 8 of the server's key as IV
            Cipher::Des => Key::Des { key: shared[12..20].try_into().unwrap(), iv: server_public[12..20].try_into().unwrap() },
        })
    }
}

/// The cipher key and IV of one exchange.
pub(crate) enum Key {
    Aes { key: [u8; 32], iv: [u8; 16] },
    Des { key: [u8; 8], iv: [u8; 8] },
}

impl Key {
    pub(crate) fn encrypt(&self, plain: &[u8]) -> Vec<u8> {
        match self {
            Key::Aes { key, iv } => cbc::Encryptor::<Aes256>::new(key.into(), iv.into()).encrypt_padded_vec::<Pkcs7>(plain),
            Key::Des { key, iv } => cbc::Encryptor::<Des>::new(key.into(), iv.into()).encrypt_padded_vec::<Pkcs7>(plain),
        }
    }

    #[cfg(test)]
    fn decrypt(&self, cipher: &[u8]) -> Option<Vec<u8>> {
        match self {
            Key::Aes { key, iv } => cbc::Decryptor::<Aes256>::new(key.into(), iv.into()).decrypt_padded_vec::<Pkcs7>(cipher).ok(),
            Key::Des { key, iv } => cbc::Decryptor::<Des>::new(key.into(), iv.into()).decrypt_padded_vec::<Pkcs7>(cipher).ok(),
        }
    }
}

fn pad(n: &BigUint, len: usize) -> Vec<u8> {
    let bytes = n.to_bytes_be();
    let mut out = vec![0u8; len];
    out[len - bytes.len()..].copy_from_slice(&bytes);
    out
}

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut out = [0u8; 20];
    out.copy_from_slice(digest::digest(&digest::SHA1_FOR_LEGACY_USE_ONLY, data).as_ref());
    out
}

/// The AES-256 key from the 64-byte shared key: the halves are hashed with SHA-1 and the 32 bytes are the
/// first 12 of the first hash, the two hashes' overlapping 8 bytes combined by XOR, and the last 12 of the
/// second.
fn aes_key(shared: &[u8]) -> [u8; 32] {
    let (s1, s2) = (sha1(&shared[..32]), sha1(&shared[32..]));
    let mut key = [0u8; 32];
    key[..12].copy_from_slice(&s1[..12]);
    for i in 0..8 {
        key[12 + i] = s1[12 + i] ^ s2[i];
    }
    key[20..].copy_from_slice(&s2[8..]);
    key
}

/// The text of the user id or the password as the server reads it after decrypting: EBCDIC (CCSID 500).
/// Only printable ASCII is carried; anything else is refused rather than changed.
pub(crate) fn ebcdic(text: &str, what: &str) -> Result<Vec<u8>> {
    if !text.chars().all(|c| c.is_ascii_graphic() || c == ' ') {
        return Err(Error::Config(format!(
            "the {what} has characters that encrypted authentication cannot carry (printable ASCII only): use TLS with Security::Plain"
        )));
    }
    Ok(Text::Ebcdic500.encode(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_random_and_blocks_are_padded() {
        for cipher in [Cipher::Aes, Cipher::Des] {
            let (a, b) = (Exchange::new(cipher).unwrap(), Exchange::new(cipher).unwrap());
            assert_ne!(a.public, b.public);
            assert_eq!(a.public.len(), cipher.key_len());
            let key = a.credentials_key(&b.public).unwrap();
            let block = if cipher == Cipher::Aes { 16 } else { 8 };
            assert_eq!(key.encrypt(b"").len(), block);
            assert_eq!(key.encrypt(&vec![7u8; block]).len(), 2 * block);
            assert_eq!(key.encrypt(&vec![7u8; block - 1]).len(), block);
        }
    }

    #[test]
    fn the_key_is_built_from_the_two_hashes() {
        let shared: [u8; 64] = std::array::from_fn(|i| i as u8);
        let (s1, s2) = (sha1(&shared[..32]), sha1(&shared[32..]));
        let key = aes_key(&shared);
        assert_eq!(&key[..12], &s1[..12]);
        assert_eq!(&key[20..], &s2[8..]);
        assert_eq!(key[12], s1[12] ^ s2[0]);
        assert_eq!(key[19], s1[19] ^ s2[7]);
        // SHA-1 of "abc" (a known answer) through the same helper
        assert_eq!(sha1(b"abc"), [0xA9, 0x99, 0x3E, 0x36, 0x47, 0x06, 0x81, 0x6A, 0xBA, 0x3E, 0x25, 0x71, 0x78, 0x50, 0xC2, 0x6C, 0x9C, 0xD0, 0xD8, 0x9D][..]);
    }

    #[test]
    fn credentials_travel_as_ebcdic_ascii() {
        assert_eq!(ebcdic("db2inst1", "user id").unwrap(), [0x84, 0x82, 0xF2, 0x89, 0x95, 0xA2, 0xA3, 0xF1]);
        assert_eq!(ebcdic("p@ss w0rd!", "password").unwrap().len(), 10);
        assert_eq!(ebcdic("", "password").unwrap(), b"");
        for bad in ["m\u{1EBF}t", "tab\t", "nul\0", "caf\u{e9}"] {
            assert!(matches!(ebcdic(bad, "password"), Err(Error::Config(m)) if m.contains("password")), "{bad:?}");
        }
    }

    #[test]
    fn keys_out_of_range_are_refused() {
        for cipher in [Cipher::Aes, Cipher::Des] {
            let a = Exchange::new(cipher).unwrap();
            let len = cipher.key_len();
            assert!(a.credentials_key(&vec![0u8; len]).is_err());
            let mut one = vec![0u8; len];
            one[len - 1] = 1;
            assert!(a.credentials_key(&one).is_err());
            assert!(a.credentials_key(cipher.prime()).is_err());
            let mut minus_one = cipher.prime().to_vec();
            minus_one[len - 1] -= 1;
            assert!(a.credentials_key(&minus_one).is_err());
            assert!(a.credentials_key(&[1, 2, 3]).is_err());
        }
    }

    #[test]
    fn a_fixed_exponent_gives_a_fixed_public_key() {
        for cipher in [Cipher::Aes, Cipher::Des] {
            let mut e = vec![0u8; cipher.key_len()];
            *e.last_mut().unwrap() = 1; // g^1
            assert_eq!(Exchange::with_exponent(cipher, &e).public, cipher.generator());
        }
    }

    #[test]
    fn the_server_side_decrypts_what_the_client_sealed() {
        // both sides run the same derivation on the other's public key; the IV is the server's key
        // slice for both, so the client's ciphertext opens with the server's view of the key
        for cipher in [Cipher::Aes, Cipher::Des] {
            let (client, server) = (Exchange::new(cipher).unwrap(), Exchange::new(cipher).unwrap());
            let client_view = client.credentials_key(&server.public).unwrap();
            let server_shared_view = {
                // the server's view: shared key from the client's public key, the IV from its own public key
                let k = server.credentials_key(&client.public).unwrap();
                match (k, &client_view) {
                    (Key::Aes { key, .. }, Key::Aes { iv, .. }) => Key::Aes { key, iv: *iv },
                    (Key::Des { key, .. }, Key::Des { iv, .. }) => Key::Des { key, iv: *iv },
                    _ => unreachable!(),
                }
            };
            let sealed = client_view.encrypt(b"correct horse battery staple");
            assert_eq!(server_shared_view.decrypt(&sealed).unwrap(), b"correct horse battery staple");
        }
    }
}
