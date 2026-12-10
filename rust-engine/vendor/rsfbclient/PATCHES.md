# Vendored rsfbclient 0.30.0 (rsfbclient, rsfbclient-core, rsfbclient-rust)

Three copies, side by side in `vendor/`, of the crates of the Rust Firebird client at version 0.30.0
(`v0.30.0` of `fernandobatels/rsfbclient`, MIT, `LICENSE.txt` in each directory) minus their tests,
examples, native client, services API, derive macros, events tests and connection-string parser. The
Firebird driver (`dbengine-firebird`) depends on `rsfbclient` by path, with the pure Rust protocol only
(no `fbclient` library, no embedded mode). The patches below are in the three copies:

| copy | what it is |
|---|---|
| `vendor/rsfbclient-core` | types, traits, charsets, constants |
| `vendor/rsfbclient-rust` | the wire protocol (Srp / Srp256 login, Arc4 wire encryption, statements, blobs, arrays, cancel) |
| `vendor/rsfbclient` | the high-level API (connections, transactions, statement cache, paged cursors) |

Upstream has no release after 0.30.0 (2026-11-30), so the copy is the tag, and the one upstream
change we take is taken from `master` (patch 3); the other patches have no upstream commit. The
`Legacy_Auth` answer of `master` (#242, 2026-12-09) is not taken: Firebird 3 and later only.

1. **The user name in the attach request is normalised** (`rsfbclient-rust`, `client.rs`,
   `attach_database` and `create_database`). The user was upper-cased only in the connect packet, which
   is what the server reads with wire encryption on; with it off the server reads the name of the attach
   request, and a lower-case user failed (`login` refused). The same rule as in the connect packet is
   applied: upper case, unless the name is in double quotes.
2. **Text is read to its end whatever it holds, and a reply that could not be read closes the
   connection** (`rsfbclient-core` `Charset::decode_lossy`, `rsfbclient-rust` `wire.rs`, `xsqlda.rs`,
   `client.rs`). A text column of `CHARACTER SET NONE` carries the bytes as they were stored, which need
   not be valid in the connection's charset: the strict decode failed in the middle of a row and left
   the rest of the row on the stream, where the next call read it as its own reply (an endless row of
   misread op codes). Now text and the names of columns are decoded lossily (a byte that is no text
   is U+FFFD), `OCTETS` columns stay bytes (`SqlType::Octets`), and `NONE` is a connection charset of
   its own (`charset::NONE`). Any failure of `fetch`, `execute2` and `stream_raw` other than an error
   the server reported (a whole reply, `FbError::Sql`) closes the client
   (`RustFbClient::drop_if_out_of_step`): every later call fails with "Client not connected" instead
   of misreading the stream. `RustFbClient::is_attached` and `SimpleConnection::is_attached` tell a caller
   that it did. Tests: `wire::tests::text_that_is_no_utf8_is_read_lossily_and_octets_stay_bytes`,
   `client::out_of_step_tests`, `charset::tests`.
3. **Connect and I/O timeouts** (`rsfbclient-core` `FirebirdClientDbOps::set_io_timeout`,
   `rsfbclient-rust` `client.rs`, `rsfbclient` `Connection::set_io_timeout`,
   `SimpleConnection::set_io_timeout`). Taken from upstream's `master`, the change of 2026-12-09
   ("Bounded connect, tuned keep-alive and an opt-in I/O timeout for the pure-Rust client", #244,
   `eefed6c`), applied to the tag: the TCP connect is bounded for each address, keep-alive probes after
   30 s idle (a dead peer ends a long wait within about a minute), and `set_io_timeout` bounds every read
   and write of an attachment. Beyond upstream: the connect timeout is a setting
   (`RustFbClientAttachmentConfig::connect_timeout`, `builder.connect_timeout(..)`, default 15 s) and
   also bounds every read and write of the login, until the attachment is made. Adds the `socket2`
   dependency.
4. **The plan of a statement** (`rsfbclient-core` `FirebirdClientSqlOps::info_sql`, `StatementPlan`,
   `read_statement_plan`; `rsfbclient-rust` `info_sql`; `rsfbclient` `Statement::info_sql`,
   `Statement::plan`, `Connection::statement_plan`, `SimpleConnection::statement_plan`). A generic
   `isc_dsql_sql_info` call on a prepared statement, and the plan read with it: the legacy plan and,
   when the server answers the item (Firebird 3 and later), the explained plan. The explained plan is
   asked for apart, so a server without it does not cost the legacy plan. Test:
   `statement_info::plan_tests`.
5. **`TIME` is a time of day** (`rsfbclient-core` `SqlType::Time`, `rsfbclient-rust` `xsqlda.rs`,
   `wire.rs`, `blr.rs`, `raw.rs`). A `TIME` column was asked for as a timestamp, so the server added
   the date of the day (`2026-12-10 23:59:59.1234`). It is asked for as a `TIME` now and decoded to
   `SqlType::Time(NaiveTime)`. A `Time` parameter is sent as a timestamp on 1970-01-01, which the server
   cuts down to the time. Test: `wire::tests::a_time_column_is_a_time_of_day_without_a_date`.
6. **Fewer dependencies.** `url` and `percent-encoding` (with `idna` and the ICU crates) are gone: the
   connection-string parser (`conn_string.rs`, `from_string`) is removed, the driver parses its own URI.
   `pwhash` (and with it `blowfish`, `md5` and the rest of crypt(3)) is gone: the legacy wire protocols 10
   to 12 (plain or crypt(3) password) are no longer offered (`ProtocolVersion::OFFERED` starts at 13,
   Firebird 3), so there is no `Legacy_Auth`; a server that speaks nothing newer is told so. `rand` is
   replaced by `getrandom` for the login's key. `rsfbclient-derive` (the `IntoParams` macro), `regex`
   (not used), `rsfbclient-native` and the services API (native client only) are not part of the copy;
   the features `linking`, `dynamic_loading` and `native_client` are declared empty so the code that
   names them still reads, and stay off. Tests that need a live server (`mk_tests_default!`) are
   removed; the self-contained ones are kept (94 tests).
7. **ChaCha and ChaCha64 wire encryption are not implemented.** The client speaks Arc4 only. A server
   that offers wire encryption without Arc4 (`WireCryptPlugin = ChaCha` or `ChaCha64` only) refuses
   the connection; the error now says what to change on the server (`client.rs`, `srp_auth`). A
   server with `WireCrypt = Disabled`, `Enabled` or `Required` with Arc4 in the list works.
8. **Paged cursors are public on `SimpleConnection` and carry the column descriptors**
   (`rsfbclient`, `connection/simple.rs`, `connection/paged.rs`). `query_paged` and `resume_paged_query`
   were compiled for tests only; `PagedQuery::column_descriptors()` returns what the server says about
   each output column (type, subtype, scale, length) read when the cursor was opened, so a result with
   no row still has its types.
9. **The client's wire encryption level is a setting** (`rsfbclient-rust` `WireCrypt`,
   `RustFbClientAttachmentConfig::wire_crypt`, `builder.wire_crypt(..)`). The connect packet always said
   "enabled"; it says `Disabled`, `Enabled` (the default) or `Required` now, and the server refuses a
   pair that cannot agree. Not working: `Disabled` against a Firebird 3
   server, and a Firebird 3 server with `WireCrypt = Disabled`, whatever the client says: the proof of the
   login that goes in the attach request is refused there ("unavailable database"); Firebird 4 and 5 take it.
10. **A `BLOB` of any subtype can be read** (`rsfbclient-rust` `xsqlda.rs`, `wire.rs`). Only subtypes 0
    and 1 were, and a statement with another (`SELECT * FROM RDB$PROCEDURES` has `RDB$PROCEDURE_BLR`,
    subtype 2) failed to prepare with "Unsupported column type". Subtype 1 reads as text, every other
    as bytes.
11. **A status code the client has no message for shows its code** (`rsfbclient-rust` `wire.rs`): "Error
    message not found (gds code 335544351)" instead of a bare "Error message not found".
12. **Lints.** The three crates allow the style lints and the deprecated chrono calls their code had
   before (crate-level `#![allow(..)]` in each `lib.rs`), so `cargo clippy -D warnings` passes without
   rewriting upstream code.

All of this is small and could go upstream; drop these directories when upstream has it.
