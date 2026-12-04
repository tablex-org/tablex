# Vendored rust-oracledb 26.0.0-beta.6

A copy of `oracledb` 26.0.0-beta.6 from crates.io (UPL-1.0 OR Apache-2.0, `LICENSE.txt` and
`NOTICE.txt` in this directory; the upstream project is `github.com/oracle/rust-oracledb`) minus
its tests, examples, helper binaries, test configuration and user guide, with these changes. The
Oracle driver (`dbengine-oracle`) depends on it by path.

1. **No aws-lc.** `rustls` was used with its default features, which pull `aws-lc-sys` (a C library
   built with CMake) into the driver, and the TLS provider fell back to aws-lc-rs. The copy asks
   for `rustls` with `std`, `tls12` and `ring`, like every other driver, and falls back to the
   `ring` provider (`Cargo.toml`, `src/transport.rs`, `CustomClientCertResolver::new`). A provider
   installed by the application is still used first.
2. **Interrupt from another thread.** The library has no way to stop a call that is waiting for the
   database: only a call timeout, which is a socket timeout of the thread that waits. The copy
   makes every read wake every 100 ms; `Connection::interrupt_handle()` returns an `AtomicBool`
   that another thread sets, and a woken read that finds it set fails as a call timeout does, which
   makes the client send the interrupt marker and reset the session (`src/transport.rs`,
   `Transport::read_packet`; `src/client/mod.rs`, `src/connection/*`). The session keeps its state
   and its transaction. The call timeout is now counted by the transport, and the socket's write
   timeout still carries it. The client only sends the interrupt in band (the library has no
   out-of-band break), which the database sees while it runs a statement but not while the call
   waits (a lock, `DBMS_SESSION.SLEEP`, `DBMS_PIPE`): the wait for the reset is bounded to ten
   seconds, after which the connection is declared lost (`Transport::set_reset_deadline`).
3. **A CA file as the wallet.** `Config::set_wallet_location` took a directory with an
   `ewallet.pem`; it also takes the path of a PEM file, whose certificates are trusted for the
   server's certificate (a private CA, a self-signed server).

4. **No panic on a bad TLS server name.** `Transport::upgrade_to_tls` unwrapped the conversion of
   the host to a `ServerName`; it returns an error now (`src/transport.rs`).

All of these are small and could go upstream; drop this directory when they do.
