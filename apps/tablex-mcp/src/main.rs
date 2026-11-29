//! `tablex-mcp`: see the library docs. This file is the process shell: arguments, the panic hook,
//! the runtime, and the exit code.

use std::io::Write;
use std::process::ExitCode;
use std::sync::Arc;

use tablex_mcp::cli::{self, Command};
use tablex_mcp::keychain;
use tablex_mcp::server::{McpServer, MAX_CONCURRENT_CALLS};
use tablex_mcp::setup;
use tablex_mcp::transport::Signals;

#[cfg(feature = "http")]
mod http_mode;
#[cfg(feature = "http")]
use http_mode::{print_token, serve_http, Plan};

/// What `--http` prepared; a build without the `http` feature has none.
#[cfg(not(feature = "http"))]
type Plan = std::convert::Infallible;

#[cfg(not(feature = "http"))]
fn serve_http(_: cli::HttpArgs) -> ExitCode {
    fail(NO_HTTP)
}

#[cfg(not(feature = "http"))]
fn print_token() -> ExitCode {
    fail(NO_HTTP)
}

#[cfg(not(feature = "http"))]
const NO_HTTP: &str = "this build has no HTTP transport (it was built without the `http` feature)";

fn main() -> ExitCode {
    install_panic_hook();
    // Only the app moves the old files into the app database: until it has, this reads them, so
    // an older tablex running beside this one keeps one truth (see `engine_storage::legacy`).
    engine_storage::legacy::set_import_allowed(false);
    match Command::parse(std::env::args_os().skip(1)) {
        Ok(Command::Serve) => {
            private_dirs();
            serve(None)
        }
        Ok(Command::ServeHttp(args)) => {
            private_dirs();
            serve_http(args)
        }
        Ok(Command::PrintToken) => print_token(),
        Ok(Command::Version) => print_and_exit(&cli::version_line()),
        Ok(Command::Help) => print_and_exit(cli::USAGE),
        Ok(Command::PrintConfig) => match cli::current_client_config() {
            Ok(config) => print_and_exit(&config),
            Err(error) => fail(&error.to_string()),
        },
        Ok(Command::AuthorizeKeychain) => keychain::authorize(&setup::production_connector()),
        Ok(Command::VerifyKeychainAccess) => keychain::verify(&setup::production_connector()),
        Err(error) => {
            eprintln!("tablex-mcp: {error}\n\n{}", cli::USAGE);
            ExitCode::from(2)
        }
    }
}

/// The data dirs are owner-only (0700 on Unix) before the audit log or the stores write in them.
fn private_dirs() {
    if let Err(error) = engine_connect::platform::ensure_private_dirs() {
        eprintln!("tablex-mcp: could not make the data directory private: {error}");
    }
}

/// The three informational commands are the only code that writes to stdout besides the MCP
/// transport, and they never run together with it.
fn print_and_exit(text: &str) -> ExitCode {
    // A closed pipe (`tablex-mcp --help | head -1`) is not an error worth a panic.
    let _ = std::io::stdout().write_all(text.as_bytes());
    ExitCode::SUCCESS
}

fn fail(message: &str) -> ExitCode {
    eprintln!("tablex-mcp: {message}");
    ExitCode::FAILURE
}

/// stdout is the protocol, so nothing may be printed to it, and a panic message can carry
/// connection text: log the location only, to stderr. (A panic inside a tool call is caught on
/// its blocking thread and answered as an error result; the protocol task never writes half a
/// frame because a frame is written in one `write_all` + flush after it is fully encoded.)
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let place = info
            .location()
            .map_or_else(String::new, |at| format!(" at {}:{}", at.file(), at.line()));
        let _ = writeln!(
            std::io::stderr(),
            "tablex-mcp: internal error (panic){place}"
        );
    }));
}

/// The blocking pool is shared by everything that blocks: up to [`MAX_CONCURRENT_CALLS`] tool
/// calls (16), the stdin read (tokio reads stdin on this pool), the stdout write (one at a time),
/// `close_all` at shutdown, and the idle-transaction sweep (one at a time): 16 + 1 + 1 + 1 + 1 = 20
/// threads at most, so 32 can never be exhausted
/// and the protocol never starves behind running statements. (Left alone it is 512, which more
/// than 512 calls could exhaust.)
const MAX_BLOCKING_THREADS: usize = 32;
const _: () = assert!(MAX_CONCURRENT_CALLS + 4 <= MAX_BLOCKING_THREADS);

fn serve(http: Option<Plan>) -> ExitCode {
    // Serving never raises a Keychain dialog (process-wide, until this returns): the user would not
    // see it behind the MCP client, and the agent would hang. A secret macOS would have to ask
    // about is an error that names `--authorize-keychain` (`credentials.keychain_access_needed`).
    #[cfg(target_os = "macos")]
    let _no_prompt = security_framework::os::macos::keychain::SecKeychain::disable_user_interaction()
        .map_err(|error| eprintln!("tablex-mcp: cannot turn the Keychain prompt off: {error}"));
    for notice in setup::startup_notices() {
        eprintln!("tablex-mcp: {notice}");
    }
    // After "Don't save passwords" in the app, saved-password connections ask for a password here
    // too, as the app's do, instead of failing on a store that is not there.
    engine_connect::credentials::apply_saved_choice();
    let (layer, audit) = match setup::production_layer() {
        Ok(parts) => parts,
        Err(error) => return fail(&error.to_string()),
    };
    let server = match McpServer::new(Arc::new(layer)) {
        Ok(server) => server,
        Err(error) => return fail(&error.to_string()),
    };
    // One protocol task and a few short-lived blocking threads (each tool call, the stdin read):
    // a current-thread runtime is enough and keeps the process light. The calls themselves run
    // on tokio's blocking pool, not on this thread.
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(MAX_BLOCKING_THREADS)
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => return fail(&format!("cannot start the runtime: {error}")),
    };
    let result = runtime.block_on(async {
        let mut signals = Signals::install();
        match http {
            None => {
                server
                    .serve(tokio::io::stdin(), tokio::io::stdout(), async || {
                        signals.next().await;
                    })
                    .await
            }
            #[cfg(feature = "http")]
            Some(plan) => http_mode::run(server, plan, &mut signals).await,
            #[cfg(not(feature = "http"))]
            Some(never) => match never {},
        }
    });
    // Queued audit lines reach the file even when a hung call still holds the layer.
    audit.flush();
    // A blocking read of stdin (or a driver call that hangs) may still be pending after a
    // signal; do not wait for it. Returning from `main` ends the process whatever other threads
    // are blocked, so no `process::exit` is needed.
    runtime.shutdown_background();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => fail(&error.to_string()),
    }
}
