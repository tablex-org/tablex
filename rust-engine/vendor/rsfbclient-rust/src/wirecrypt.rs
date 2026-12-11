//! The ciphers of the firebird wire encryption (Wire Protocol 13): Arc4, ChaCha (a 12-byte IV and a
//! 32-bit block counter) and ChaCha64 (an 8-byte IV and a 64-bit counter), and the stream that
//! applies one.

use chacha20::{
    cipher::{KeyIvInit, StreamCipher, StreamCipherSeek},
    ChaCha20, ChaCha20Legacy,
};
use rsfbclient_core::FbError;
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    sync::{Arc, Mutex, MutexGuard, TryLockError},
    time::{Duration, Instant},
};

/// How long a cancel waits for the writer of the wire: a write that is stuck (a peer that does not
/// read) holds it, and the cancel must not wait with it.
pub(crate) const WRITER_LOCK_WAIT: Duration = Duration::from_secs(2);

/// Locks `mutex`, giving up after `wait`.
pub(crate) fn lock_within<T>(
    mutex: &Mutex<T>,
    wait: Duration,
) -> std::io::Result<MutexGuard<'_, T>> {
    let deadline = Instant::now() + wait;
    loop {
        match mutex.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(_)) => return Err(writer_lock_error()),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(TryLockError::WouldBlock) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "the wire is busy with a write that has not finished",
                ))
            }
        }
    }
}

#[derive(Clone)]
pub struct Arc4 {
    i: u8,
    j: u8,
    state: [u8; 256],
}

impl Arc4 {
    pub fn new(key: &[u8]) -> Arc4 {
        assert!(!key.is_empty() && key.len() <= 256);
        let mut rc4 = Arc4 {
            i: 0,
            j: 0,
            state: [0; 256],
        };
        for (i, x) in rc4.state.iter_mut().enumerate() {
            *x = i as u8;
        }
        let mut j: u8 = 0;
        for i in 0..256 {
            j = j
                .wrapping_add(rc4.state[i])
                .wrapping_add(key[i % key.len()]);
            rc4.state.swap(i, j as usize);
        }
        rc4
    }

    fn next(&mut self) -> u8 {
        self.i = self.i.wrapping_add(1);
        self.j = self.j.wrapping_add(self.state[self.i as usize]);
        self.state.swap(self.i as usize, self.j as usize);

        self.state[(self.state[self.i as usize].wrapping_add(self.state[self.j as usize])) as usize]
    }

    fn process(&mut self, input: &[u8], output: &mut [u8]) {
        assert!(input.len() == output.len());
        for (x, y) in input.iter().zip(output.iter_mut()) {
            *y = *x ^ self.next();
        }
    }
}

/// The cipher of one direction of an encrypted wire, as the server and the client named it in
/// `op_crypt`. Both directions start from the same key (and IV); each keeps its own position.
pub enum WireCipher {
    Arc4(Arc4),
    /// IETF ChaCha20: 12-byte IV, a 32-bit block counter (256 GiB of a direction).
    ChaCha(ChaCha20),
    /// The original ChaCha20: 8-byte IV, a 64-bit block counter.
    ChaCha64(ChaCha20Legacy),
}

impl WireCipher {
    /// Arc4 keyed with the session key of the login.
    pub fn arc4(session_key: &[u8]) -> Self {
        Self::Arc4(Arc4::new(session_key))
    }

    /// ChaCha (`iv` of 12 bytes) or ChaCha64 (`iv` of 8 bytes); the key is the SHA-256 of the
    /// session key of the login.
    pub fn chacha(session_key: &[u8], iv: &[u8], wide_counter: bool) -> Result<Self, FbError> {
        let key = <[u8; 32]>::from(Sha256::digest(session_key));
        let bad_iv = || FbError::from("the server sent a wire encryption IV of the wrong size");
        Ok(if wide_counter {
            Self::ChaCha64(ChaCha20Legacy::new(&key.into(), &iv.try_into().map_err(|_| bad_iv())?))
        } else {
            Self::ChaCha(ChaCha20::new(&key.into(), &iv.try_into().map_err(|_| bad_iv())?))
        })
    }

    /// XORs `input` with the keystream into `output`. A ChaCha direction that has used up its
    /// counter is an error (the connection must not go on, or the keystream would repeat).
    fn process(&mut self, input: &[u8], output: &mut [u8]) -> std::io::Result<()> {
        match self {
            Self::Arc4(cipher) => cipher.process(input, output),
            Self::ChaCha(cipher) => cipher.try_apply_keystream_b2b(input, output).map_err(exhausted)?,
            Self::ChaCha64(cipher) => cipher.try_apply_keystream_b2b(input, output).map_err(exhausted)?,
        }
        Ok(())
    }

    /// Encrypts `plaintext` into `encrypted` and gives it to `send`, which returns how many bytes it
    /// took. The cipher moves on by that many bytes only (none if `send` fails): the rest is
    /// encrypted again, from the same place, by the next call.
    fn encrypt_and_send(
        &mut self,
        plaintext: &[u8],
        encrypted: &mut [u8],
        send: impl FnOnce(&[u8]) -> std::io::Result<usize>,
    ) -> std::io::Result<usize> {
        match self {
            Self::Arc4(cipher) => {
                let mut next = cipher.clone();
                next.process(plaintext, encrypted);
                let len = send(encrypted)?;
                if len == plaintext.len() {
                    *cipher = next;
                } else {
                    cipher.process(&plaintext[..len], &mut encrypted[..len]);
                }
                Ok(len)
            }
            Self::ChaCha(cipher) => send_seekable(cipher, plaintext, encrypted, send),
            Self::ChaCha64(cipher) => send_seekable(cipher, plaintext, encrypted, send),
        }
    }
}

/// `WireCipher::encrypt_and_send` for a cipher that can go back to a place of its keystream.
fn send_seekable<C: StreamCipher + StreamCipherSeek>(
    cipher: &mut C,
    plaintext: &[u8],
    encrypted: &mut [u8],
    send: impl FnOnce(&[u8]) -> std::io::Result<usize>,
) -> std::io::Result<usize> {
    let start: u64 = cipher.current_pos();
    cipher.try_apply_keystream_b2b(plaintext, encrypted).map_err(exhausted)?;
    let sent = send(encrypted).and_then(|len| {
        if len > plaintext.len() {
            return Err(std::io::Error::other("a write took more bytes than it was given"));
        }
        Ok(len)
    });
    // Back to where the accepted bytes end (the start, when none were). A write that took it all
    // is where the cipher already is, even at the very end of the keystream.
    let accepted = *sent.as_ref().unwrap_or(&0);
    if accepted != plaintext.len() {
        cipher.try_seek(start + accepted as u64).map_err(exhausted)?;
    }
    sent
}

/// The ciphers of the two directions of a wire.
pub struct CipherPair {
    read: WireCipher,
    write: WireCipher,
}

impl CipherPair {
    pub fn arc4(session_key: &[u8]) -> Self {
        Self {
            read: WireCipher::arc4(session_key),
            write: WireCipher::arc4(session_key),
        }
    }

    pub fn chacha(session_key: &[u8], iv: &[u8], wide_counter: bool) -> Result<Self, FbError> {
        Ok(Self {
            read: WireCipher::chacha(session_key, iv, wide_counter)?,
            write: WireCipher::chacha(session_key, iv, wide_counter)?,
        })
    }
}

fn exhausted(_: chacha20::cipher::StreamCipherError) -> std::io::Error {
    std::io::Error::other("the wire encryption keystream is used up")
}

/// The ciphers this client speaks, by the name the server lists them under.
const SPOKEN: [&str; 3] = ["ChaCha64", "ChaCha", "Arc4"];

/// The cipher of the wire after a login with `session_key`, and the name `op_crypt` gives it: the
/// first of the server's `WireCryptPlugin` list (the data of its reply to the proof: items of a tag
/// byte and a length byte; tag 1 is the list, tag 3 the IV of a plugin, after its name and a NUL)
/// that this client speaks. A reply without a list (Firebird 3) is Arc4.
pub fn pick_cipher(
    offer: &[u8],
    session_key: &[u8],
) -> Result<(&'static str, CipherPair), FbError> {
    let (mut names, mut ivs, mut rest) = (&[][..], Vec::new(), offer);
    while let [tag, len, tail @ ..] = rest {
        let Some((value, after)) = tail.split_at_checked(usize::from(*len)) else {
            break;
        };
        match tag {
            1 => names = value,
            3 => ivs.push(value),
            _ => {}
        }
        rest = after;
    }
    if names.is_empty() {
        return Ok(("Arc4", CipherPair::arc4(session_key)));
    }
    // The IV of a plugin: after its name and a NUL, the first `size` bytes of its data (the server
    // pads the IV of ChaCha to 16 bytes).
    let iv_of = |name: &str, size: usize| {
        ivs.iter().find_map(|iv| iv.strip_prefix(name.as_bytes())?.strip_prefix(&[0])?.get(..size))
    };
    for name in String::from_utf8_lossy(names).split([' ', ',']) {
        match name {
            "Arc4" => return Ok(("Arc4", CipherPair::arc4(session_key))),
            "ChaCha64" => {
                if let Some(iv) = iv_of(name, 8) {
                    return Ok(("ChaCha64", CipherPair::chacha(session_key, iv, true)?));
                }
            }
            "ChaCha" => {
                if let Some(iv) = iv_of(name, 12) {
                    return Ok(("ChaCha", CipherPair::chacha(session_key, iv, false)?));
                }
            }
            _ => {}
        }
    }
    Err(FbError::Other(format!(
        "the server offers the wire encryption plugins \"{}\" and this client speaks {}: \
         add one of them to WireCryptPlugin or set WireCrypt = Enabled or Disabled on the server",
        String::from_utf8_lossy(names),
        SPOKEN.join(", ")
    )))
}

/// Wraps a stream, encoding / decoding the data
pub struct CryptStream<S> {
    read_cipher: Box<WireCipher>,
    write_cipher: Arc<Mutex<WireCipher>>,
    enc_buf: Box<[u8]>,
    stream: S,
}

impl<S> CryptStream<S> {
    pub fn new(stream: S, ciphers: CipherPair, buf_len: usize) -> Self {
        Self {
            read_cipher: Box::new(ciphers.read),
            write_cipher: Arc::new(Mutex::new(ciphers.write)),
            enc_buf: vec![0; buf_len].into_boxed_slice(),
            stream,
        }
    }
}

impl CryptStream<TcpStream> {
    /// Address of the server the wrapped stream is connected to
    pub fn peer_addr(&self) -> std::io::Result<SocketAddr> {
        self.stream.peer_addr()
    }
    /// The socket itself, for the options that belong to it (timeouts): a clone does not carry them
    /// everywhere (on Windows a timeout set on a duplicated handle does not reach the original).
    pub(crate) fn socket(&self) -> &TcpStream {
        &self.stream
    }
    pub(crate) fn clone_socket(&self) -> std::io::Result<TcpStream> {
        self.stream.try_clone()
    }

    pub(crate) fn cancellation_sender(
        &self,
        packet: [u8; 8],
    ) -> std::io::Result<impl Fn() -> std::io::Result<()> + Send + 'static> {
        let cipher = self.write_cipher.clone();
        let socket = self.clone_socket()?;
        Ok(move || {
            let mut cipher = lock_within(&cipher, WRITER_LOCK_WAIT)?;
            write_encrypted_all(&mut &socket, &mut cipher, &mut [0; 8], &packet)
        })
    }
}

impl<S: Read> Read for CryptStream<S> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let Self {
            read_cipher,
            enc_buf,
            stream,
            ..
        } = self;

        let max_len = buf.len().min(enc_buf.len());
        // Read to the encrypted buffer
        let len = stream.read(&mut enc_buf[..max_len])?;
        // Decrypt
        read_cipher.process(&enc_buf[..len], &mut buf[..len])?;

        Ok(len)
    }
}

impl<S: Write> Write for CryptStream<S> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let Self {
            write_cipher,
            enc_buf,
            stream,
            ..
        } = self;

        let mut cipher = write_cipher.lock().map_err(|_| writer_lock_error())?;
        write_encrypted(stream, &mut cipher, enc_buf, buf)
    }

    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        // Reserve the writer for the complete packet, including short writes.
        let mut cipher = self.write_cipher.lock().map_err(|_| writer_lock_error())?;
        write_encrypted_all(&mut self.stream, &mut cipher, &mut self.enc_buf, buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

fn writer_lock_error() -> std::io::Error {
    std::io::Error::other("Wire writer lock is unavailable")
}

fn write_encrypted(
    stream: &mut impl Write,
    cipher: &mut WireCipher,
    encrypted: &mut [u8],
    plaintext: &[u8],
) -> std::io::Result<usize> {
    let max_len = plaintext.len().min(encrypted.len());
    cipher.encrypt_and_send(&plaintext[..max_len], &mut encrypted[..max_len], |bytes| {
        stream.write(bytes)
    })
}

fn write_encrypted_all(
    stream: &mut impl Write,
    cipher: &mut WireCipher,
    encrypted: &mut [u8],
    mut plaintext: &[u8],
) -> std::io::Result<()> {
    while !plaintext.is_empty() {
        match write_encrypted(stream, cipher, encrypted, plaintext) {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(len) => plaintext = &plaintext[len..],
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[test]
fn arc4_test() {
    let mut a1 = Arc4::new(b"a key");

    let enc = &mut [0; 10];

    a1.process(b"plain text", enc);
    assert_eq!(enc, b"\x4b\x4b\xdc\x65\x02\xb3\x08\x17\x48\x82");

    let mut a2 = Arc4::new(b"a key");

    let plain = &mut [0; 10];

    a2.process(enc, plain);
    assert_eq!(plain, b"plain text");
}

/// The first bytes of the ChaCha20 keystream of an all-zero key and IV (the reference vector of
/// the original construction, which the IETF one shares for a zero IV and counter).
const ZERO_KEYSTREAM: [u8; 16] = [
    0x76, 0xb8, 0xe0, 0xad, 0xa0, 0xf1, 0x3d, 0x90, 0x40, 0x5d, 0x6a, 0xe5, 0x53, 0x86, 0xbd, 0x28,
];

#[test]
fn chacha_ciphers_start_at_the_reference_keystream() {
    let key = [0u8; 32].into();
    let mut out = [0u8; 16];
    ChaCha20Legacy::new(&key, &[0u8; 8].into()).apply_keystream(&mut out);
    assert_eq!(out, ZERO_KEYSTREAM);
    let mut out = [0u8; 16];
    ChaCha20::new(&key, &[0u8; 12].into()).apply_keystream(&mut out);
    assert_eq!(out, ZERO_KEYSTREAM);
}

/// The data of the server's reply to the proof: a list and the IV of each plugin.
fn offer(list: &str, ivs: &[(&str, &[u8])]) -> Vec<u8> {
    let mut data = vec![1, list.len() as u8];
    data.extend_from_slice(list.as_bytes());
    for (name, iv) in ivs {
        data.extend_from_slice(&[3, (name.len() + 1 + iv.len()) as u8]);
        data.extend_from_slice(name.as_bytes());
        data.push(0);
        data.extend_from_slice(iv);
    }
    data
}

fn picked(offer: &[u8]) -> Result<&'static str, String> {
    pick_cipher(offer, b"session key").map(|(name, _)| name).map_err(|e| e.to_string())
}

#[test]
fn the_first_cipher_of_the_servers_list_that_this_client_speaks_is_picked() {
    let ivs: [(&str, &[u8]); 2] = [("ChaCha64", &[7; 8]), ("ChaCha", &[9; 12])];
    for (list, want) in [
        ("ChaCha64 ChaCha Arc4", "ChaCha64"),
        ("ChaCha64,ChaCha,Arc4", "ChaCha64"),
        ("ChaCha ChaCha64 Arc4", "ChaCha"),
        ("Arc4 ChaCha64", "Arc4"),
        ("Chacha20poly Arc4", "Arc4"),
    ] {
        assert_eq!(picked(&offer(list, &ivs)), Ok(want), "{list}");
    }
    // A cipher without its IV (or with one that is too short) is passed over.
    assert_eq!(picked(&offer("ChaCha64 ChaCha Arc4", &[("ChaCha", &[9; 12])])), Ok("ChaCha"));
    assert_eq!(picked(&offer("ChaCha64 Arc4", &[("ChaCha64", &[7; 4])])), Ok("Arc4"));
    // The IV of ChaCha comes padded to 16 bytes.
    assert_eq!(picked(&offer("ChaCha Arc4", &[("ChaCha", &[9; 16])])), Ok("ChaCha"));
    assert_eq!(picked(&offer("ChaCha64 Arc4", &[])), Ok("Arc4"));
    // No list at all (Firebird 3): Arc4. A list with nothing in common: an error that says so.
    assert_eq!(picked(&[]), Ok("Arc4"));
    let error = picked(&offer("Xyz Abc", &[])).unwrap_err();
    assert!(error.contains("Xyz Abc") && error.contains("ChaCha64, ChaCha, Arc4"), "{error}");
}

#[test]
fn a_cut_offer_does_not_panic() {
    let full = offer("ChaCha64 ChaCha Arc4", &[("ChaCha64", &[7; 8])]);
    for len in 0..full.len() {
        let _ = picked(&full[..len]);
    }
}

/// A pair of every cipher, keyed the same way each time it is called with the same index.
fn all_ciphers() -> Vec<fn() -> CipherPair> {
    vec![
        || CipherPair::arc4(b"transport test key"),
        || CipherPair::chacha(b"transport test key", &[1; 12], false).unwrap(),
        || CipherPair::chacha(b"transport test key", &[1; 8], true).unwrap(),
    ]
}

#[test]
fn every_cipher_round_trips_through_a_stream() {
    for make in all_ciphers() {
        let mut writer = CryptStream::new(Vec::new(), make(), 5);
        let message: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
        writer.write_all(&message[..300]).unwrap();
        writer.write_all(&message[300..]).unwrap();
        let wire = writer.stream.clone();
        assert_ne!(wire, message);
        let mut reader = CryptStream::new(std::io::Cursor::new(wire), make(), 7);
        let mut back = Vec::new();
        reader.read_to_end(&mut back).unwrap();
        assert_eq!(back, message);
    }
}

#[test]
fn a_chacha_direction_that_used_up_its_counter_stops() {
    let mut cipher = WireCipher::chacha(b"k", &[1; 12], false).unwrap();
    let WireCipher::ChaCha(inner) = &mut cipher else { unreachable!() };
    StreamCipherSeek::try_seek(inner, (u64::from(u32::MAX) - 1) * 64).unwrap();
    // At most two blocks (128 bytes) are left: more than that is refused and changes nothing, and
    // the blocks that are left run out.
    let mut out = [0u8; 129];
    assert!(cipher.process(&[0; 129], &mut out).is_err());
    let blocks = (0..4).filter(|_| cipher.process(&[0; 64], &mut out[..64]).is_ok()).count();
    assert!((1..=2).contains(&blocks), "{blocks}");
}

#[test]
fn a_write_that_takes_the_last_bytes_of_the_keystream_is_not_an_error() {
    let mut ciphers = CipherPair::chacha(b"k", &[1; 12], false).unwrap();
    let WireCipher::ChaCha(inner) = &mut ciphers.write else { unreachable!() };
    StreamCipherSeek::try_seek(inner, (u64::from(u32::MAX) - 1) * 64).unwrap();
    let mut stream = CryptStream::new(Vec::new(), ciphers, 64);
    stream.write_all(&[0; 64]).unwrap();
    assert!(stream.write_all(&[0; 1]).is_err());
}

#[test]
fn short_writes_and_interrupted_writes_preserve_the_cipher_position() {
    struct ShortWriter {
        data: Vec<u8>,
        calls: usize,
    }
    impl Write for ShortWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.calls += 1;
            if self.calls % 3 == 1 {
                return Err(std::io::ErrorKind::Interrupted.into());
            }
            let count = bytes.len().min(2);
            self.data.extend_from_slice(&bytes[..count]);
            Ok(count)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    for make in all_ciphers() {
        for buffer in [3, 16] {
            let mut stream = CryptStream::new(
                ShortWriter {
                    data: Vec::new(),
                    calls: 0,
                },
                make(),
                buffer,
            );
            stream.write_all(b"first packet").unwrap();
            stream.write_all(b"second packet").unwrap();
            let encrypted = stream.stream.data;
            let mut decoded = Vec::new();
            CryptStream::new(std::io::Cursor::new(encrypted), make(), 64)
                .read_to_end(&mut decoded)
                .unwrap();
            assert_eq!(decoded, b"first packetsecond packet");
        }
    }
}

#[test]
fn failed_and_zero_writes_leave_unconsumed_cipher_bytes_available() {
    struct RetryWriter {
        data: Vec<u8>,
        attempt: usize,
    }
    impl Write for RetryWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.attempt += 1;
            match self.attempt {
                1 => Err(std::io::ErrorKind::WouldBlock.into()),
                2 => Ok(0),
                _ => {
                    self.data.extend_from_slice(bytes);
                    Ok(bytes.len())
                }
            }
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    for make in all_ciphers() {
        let mut stream = CryptStream::new(
            RetryWriter {
                data: Vec::new(),
                attempt: 0,
            },
            make(),
            16,
        );
        assert_eq!(
            stream.write(b"payload").unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert_eq!(stream.write(b"payload").unwrap(), 0);
        stream.write_all(b"payload").unwrap();
        let mut decoded = Vec::new();
        CryptStream::new(std::io::Cursor::new(stream.stream.data), make(), 64)
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, b"payload");
    }
}

#[test]
fn a_cancel_waits_a_bounded_time_for_a_writer_that_is_stuck() {
    let writer = Mutex::new(());
    let _stuck = writer.lock().unwrap();
    let started = Instant::now();
    let error = lock_within(&writer, Duration::from_millis(100)).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert!(started.elapsed() >= Duration::from_millis(100));
    assert!(started.elapsed() < Duration::from_secs(5));
    // A free writer is taken at once.
    drop(_stuck);
    assert!(lock_within(&writer, Duration::from_millis(100)).is_ok());
}
