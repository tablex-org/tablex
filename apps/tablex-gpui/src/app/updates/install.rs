//! Installing an update without any UI: the signed update manifest, the bundle the running app
//! lives in, the download, the checks of the unpacked bundle, the swap with its rollback and the
//! clean-up. The network sits behind [`UpdateSource`], so tests feed canned answers.
//!
//! Windows: the release ships a per-user Inno Setup installer (scripts/windows/tablex.iss) that upgrades in
//! place. The signed manifest names it like the macOS zip (a target of `*-pc-windows-msvc`), so it is
//! downloaded and checked by the same code. "Download in Background" only downloads and checks it; nothing
//! is installed until "Restart & Update", which quits, and a hidden PowerShell waits for the exit, runs the
//! verified installer silently (which relaunches tablex) and removes it.
//!
//! Trust: `app-update.json` is signed (a detached base64 ed25519 signature over the exact bytes) in
//! up to two files: `app-update.json.app-key.sig` by the app-update key, and `app-update.json.sig` by
//! the key that signs the driver catalog (the only one apps up to 0.1.13 know). The app verifies
//! them with the keys pinned for app updates (`crate::drivers::app_update_trust`: the app-update key
//! and, for the transition, the catalog keys) and accepts the manifest when either file verifies,
//! before it reads a field.
//! The manifest names the zip of the bundle by size and SHA-256. Nothing here removes or adds a
//! quarantine attribute, and nothing calls `spctl` or `xattr`: the zip never goes through a browser
//! and the bundle is checked by `codesign` and by its own Info.plist.

use super::check::Version;
use engine_driver_host::{DownloadError, DownloadedArtifact, ManifestTrust, ProgressSink};
use serde::Deserialize;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// Where release assets are downloaded from (the release of tag `v<version>`).
const DOWNLOAD_BASE: &str = "https://github.com/tablex-org/tablex/releases/download";
pub(in crate::app) const MANIFEST_NAME: &str = "app-update.json";
/// The manifest is a few hundred bytes of JSON; the signature is 88 characters of base64.
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_SIGNATURE_BYTES: u64 = 1024;
/// Suffixes of the two signature files beside the manifest, the app-update key's first.
const SIGNATURE_SUFFIXES: [&str; 2] = [".app-key.sig", ".sig"];
/// A zipped app is tens of MiB; the manifest cannot ask for more than this.
const MAX_ARTIFACT_BYTES: u64 = 1024 * 1024 * 1024;
const SCHEMA: u64 = 1;
/// The `kind` every update manifest carries (a driver catalog never does), so that a signed document of
/// another kind cannot be taken for one.
pub(in crate::app) const KIND: &str = "tablex-app-update";
const DITTO: &str = "/usr/bin/ditto";
const CODESIGN: &str = "/usr/bin/codesign";
const PLUTIL: &str = "/usr/bin/plutil";
const OPEN: &str = "/usr/bin/open";
const PS: &str = "/bin/ps";
const LSREGISTER: &str =
    "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";
/// The suffix of the previous bundle, kept beside the new one until the new version has launched.
const BACKUP_INFIX: &str = ".old-";
/// Prefix of the directory next to the bundle the new bundle is unpacked into.
const STAGING_PREFIX: &str = ".tablex-update-";
/// What earlier releases called it; a launch removes what they left.
const LEGACY_STAGING_PREFIX: &str = ".TableX-update-";

/// The target triple of this build, as the manifest names it; empty where the app cannot update itself.
pub(in crate::app) fn current_target() -> &'static str {
    target_for(std::env::consts::OS, std::env::consts::ARCH)
}

/// The manifest target of an operating system and CPU (`std::env::consts` names).
pub(in crate::app) fn target_for(os: &str, arch: &str) -> &'static str {
    match (os, arch) {
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("windows", "aarch64") => "aarch64-pc-windows-msvc",
        ("windows", "x86_64") => "x86_64-pc-windows-msvc",
        _ => "",
    }
}

// --- the network ----------------------------------------------------------------------------

/// What an update needs from the network.
pub(in crate::app) trait UpdateSource: Send + Sync {
    /// The body at `url`, at most `max_bytes` long.
    fn fetch(&self, url: &str, max_bytes: u64) -> Result<Vec<u8>, String>;
    /// Streams `url` into the new file `destination` (size capped at `size`, hashed on the way).
    fn download(
        &self,
        url: &str,
        destination: &Path,
        size: u64,
        cancel: &Arc<AtomicBool>,
        progress: &dyn ProgressSink,
    ) -> Result<DownloadedArtifact, DownloadError>;
}

/// The production source: the driver pipeline's HTTPS client (https only, every redirect hop checked,
/// idle timeout, cancellable).
pub(in crate::app) struct HttpSource;

impl UpdateSource for HttpSource {
    fn fetch(&self, url: &str, max_bytes: u64) -> Result<Vec<u8>, String> {
        crate::drivers::fetch_bytes(url, max_bytes)
    }

    fn download(
        &self,
        url: &str,
        destination: &Path,
        size: u64,
        cancel: &Arc<AtomicBool>,
        progress: &dyn ProgressSink,
    ) -> Result<DownloadedArtifact, DownloadError> {
        crate::drivers::download_artifact(
            url,
            destination,
            size,
            engine_driver_host::TrustPolicy::Strict,
            cancel,
            progress,
        )
    }
}

/// Scenarios and tests never reach the network.
pub(in crate::app) struct OfflineSource;

impl UpdateSource for OfflineSource {
    fn fetch(&self, _: &str, _: u64) -> Result<Vec<u8>, String> {
        Err("offline".into())
    }

    fn download(
        &self,
        _: &str,
        _: &Path,
        _: u64,
        _: &Arc<AtomicBool>,
        _: &dyn ProgressSink,
    ) -> Result<DownloadedArtifact, DownloadError> {
        Err(DownloadError::Io(io::Error::other("offline")))
    }
}

// --- the manifest ---------------------------------------------------------------------------

/// The zip of a bundle, as the signed manifest describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) struct Artifact {
    pub(in crate::app) url: String,
    pub(in crate::app) size: u64,
    /// Lower-case hex.
    pub(in crate::app) sha256: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(in crate::app) enum ManifestError {
    /// The manifest or its signature could not be fetched.
    Fetch(String),
    /// The signature is missing, malformed, or not by a pinned key.
    Signature(String),
    Malformed(String),
    Schema(u64),
    /// The manifest is signed, but for another version than the release it came with.
    VersionMismatch { manifest: String, release: String },
    /// Not newer than this build: never a downgrade, never a reinstall.
    NotNewer { manifest: String, current: String },
    NoArtifact(String),
    BadArtifact(&'static str),
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fetch(error) => write!(f, "update manifest not available ({error})"),
            Self::Signature(error) => write!(f, "update manifest signature rejected ({error})"),
            Self::Malformed(error) => write!(f, "update manifest unreadable ({error})"),
            Self::Schema(schema) => write!(f, "update manifest schema {schema} is not supported"),
            Self::VersionMismatch { manifest, release } => {
                write!(f, "update manifest is for {manifest}, the release is {release}")
            }
            Self::NotNewer { manifest, current } => {
                write!(f, "update manifest {manifest} is not newer than {current}")
            }
            Self::NoArtifact(target) => write!(f, "update manifest has no build for {target}"),
            Self::BadArtifact(why) => write!(f, "update manifest artifact is invalid ({why})"),
        }
    }
}

/// `https://github.com/<repo>/releases/download/v<version>/app-update.json`.
pub(in crate::app) fn manifest_url(version: &Version) -> String {
    format!("{DOWNLOAD_BASE}/v{version}/{MANIFEST_NAME}")
}

/// Checks the signature first, then reads `body`: the schema, the version (the release's, and newer
/// than `current`) and the artifact of `target`. The app itself checks both signature files
/// ([`verify_manifest_signed_by_any`]); this one-file form is for the tests.
#[cfg(test)]
pub(in crate::app) fn verify_manifest(
    trust: &ManifestTrust,
    body: &[u8],
    signature: &[u8],
    release: &Version,
    current: &Version,
    target: &str,
) -> Result<Artifact, ManifestError> {
    verify_manifest_signed_by_any(trust, body, &[signature], release, current, target)
}

/// [`verify_manifest`] with several signature files: the manifest is read when at least one of them
/// verifies under `trust`.
pub(in crate::app) fn verify_manifest_signed_by_any(
    trust: &ManifestTrust,
    body: &[u8],
    signatures: &[&[u8]],
    release: &Version,
    current: &Version,
    target: &str,
) -> Result<Artifact, ManifestError> {
    #[derive(Deserialize)]
    struct Wire {
        kind: String,
        schema: u64,
        version: String,
        #[serde(default)]
        artifacts: Vec<WireArtifact>,
    }
    #[derive(Deserialize)]
    struct WireArtifact {
        target: String,
        url: String,
        size: u64,
        sha256: String,
    }
    let mut failure = None;
    let verified = signatures.iter().any(|signature| match trust.verify_signature(body, Some(signature)) {
        Ok(()) => true,
        Err(error) => {
            failure.get_or_insert(error);
            false
        }
    });
    if !verified {
        let error = failure.unwrap_or(engine_driver_host::ManifestTrustError::SignatureMissing);
        return Err(ManifestError::Signature(error.to_string()));
    }
    let wire: Wire =
        serde_json::from_slice(body).map_err(|error| ManifestError::Malformed(error.to_string()))?;
    if wire.kind != KIND {
        return Err(ManifestError::Malformed(format!("kind {:?}", wire.kind)));
    }
    if wire.schema != SCHEMA {
        return Err(ManifestError::Schema(wire.schema));
    }
    let version = Version::parse(&wire.version)
        .ok_or_else(|| ManifestError::Malformed(format!("version {:?}", wire.version)))?;
    if version != *release {
        return Err(ManifestError::VersionMismatch {
            manifest: version.to_string(),
            release: release.to_string(),
        });
    }
    if version <= *current {
        return Err(ManifestError::NotNewer {
            manifest: version.to_string(),
            current: current.to_string(),
        });
    }
    let artifact = wire
        .artifacts
        .into_iter()
        .find(|artifact| artifact.target == target)
        .ok_or_else(|| ManifestError::NoArtifact(target.to_owned()))?;
    let https = url::Url::parse(&artifact.url).is_ok_and(|url| url.scheme() == "https");
    if !https {
        return Err(ManifestError::BadArtifact("the address is not https"));
    }
    if artifact.size == 0 || artifact.size > MAX_ARTIFACT_BYTES {
        return Err(ManifestError::BadArtifact("the size"));
    }
    let hex = artifact.sha256.len() == 64 && artifact.sha256.bytes().all(|b| b.is_ascii_hexdigit());
    if !hex {
        return Err(ManifestError::BadArtifact("the SHA-256"));
    }
    Ok(Artifact {
        url: artifact.url,
        size: artifact.size,
        sha256: artifact.sha256.to_ascii_lowercase(),
    })
}

/// Fetches `app-update.json` and its signature for `release` and verifies them.
pub(in crate::app) fn fetch_artifact(
    source: &dyn UpdateSource,
    trust: &ManifestTrust,
    release: &Version,
    current: &Version,
    target: &str,
) -> Result<Artifact, ManifestError> {
    let url = manifest_url(release);
    let body = source.fetch(&url, MAX_MANIFEST_BYTES).map_err(ManifestError::Fetch)?;
    // A signature file that is not there (a release signed by one key only) is not an error by
    // itself: the manifest is refused when no file at all verifies.
    let mut signatures = Vec::with_capacity(SIGNATURE_SUFFIXES.len());
    let mut missing = None;
    for suffix in SIGNATURE_SUFFIXES {
        match source.fetch(&format!("{url}{suffix}"), MAX_SIGNATURE_BYTES) {
            Ok(signature) => signatures.push(signature),
            Err(error) => {
                missing.get_or_insert(error);
            }
        }
    }
    if let (true, Some(error)) = (signatures.is_empty(), missing) {
        return Err(ManifestError::Fetch(error));
    }
    let signatures: Vec<&[u8]> = signatures.iter().map(Vec::as_slice).collect();
    verify_manifest_signed_by_any(trust, &body, &signatures, release, current, target)
}

// --- the running bundle ---------------------------------------------------------------------

/// The `.app` the running executable lives in, in a folder this user can write to; on Windows the folder
/// the installer put the program in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) struct Bundle {
    pub(in crate::app) path: PathBuf,
}

impl Bundle {
    fn name(&self) -> &std::ffi::OsStr {
        self.path.file_name().unwrap_or_default()
    }

    fn parent(&self) -> &Path {
        self.path.parent().unwrap_or(Path::new("/"))
    }

    fn info_plist(&self) -> PathBuf {
        self.path.join("Contents/Info.plist")
    }
}

/// Why this run cannot replace itself: the notice offers Download instead.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::app) enum Unavailable {
    DebugBuild,
    /// A bundle of another identifier than the release's (a local build made with `TABLEX_BUNDLE_ID`): the
    /// release is a different app, so it could not replace this one.
    DevBundle,
    /// A development run: the executable is not inside an `.app`.
    NotBundle,
    /// The folder holding the app (`/Applications` for a standard user, a read-only disk image,
    /// Gatekeeper's translocation) cannot be written.
    NotWritable(PathBuf),
    /// Windows: not installed by the installer (the portable zip, or a development run).
    Portable,
}

impl Unavailable {
    /// What the notice says; none for a development run, which nobody needs told.
    pub(in crate::app) fn note(&self) -> Option<String> {
        match self {
            Self::DebugBuild | Self::NotBundle => None,
            Self::DevBundle => Some(t!("updates.dev_build_cannot_update").into_owned()),
            Self::Portable => Some(t!("updates.portable_copy_cannot_update").into_owned()),
            // A disk image or a translocated launch (Gatekeeper's read-only copy) is not where the app lives.
            Self::NotWritable(folder)
                if folder.starts_with("/Volumes") || folder.components().any(|part| part.as_os_str() == "AppTranslocation") =>
            {
                Some(t!("updates.move_tablex_to_applications_to_update").into_owned())
            }
            Self::NotWritable(folder) => Some(t!("updates.tablex_can_t_update_itself_is_not", p1 = folder.display()).into_owned()),
        }
    }
}

/// The bundle identifier of the release builds (`scripts/bundle-macos.sh`); a build with another one is a local build.
const RELEASE_BUNDLE_IDENTIFIER: &str = "org.tablex.TableX";

/// The bundle of the executable `exe` (`<name>.app/Contents/MacOS/<exe>`), when an update may replace it.
pub(in crate::app) fn locate_bundle(exe: Option<&Path>, debug_build: bool) -> Result<Bundle, Unavailable> {
    locate_bundle_as(exe, debug_build, |bundle| plist_string(&bundle.info_plist(), "CFBundleIdentifier").ok())
}

/// `locate_bundle`, with `identifier` reading the bundle identifier of the running bundle (none: unreadable).
fn locate_bundle_as(
    exe: Option<&Path>,
    debug_build: bool,
    identifier: impl FnOnce(&Bundle) -> Option<String>,
) -> Result<Bundle, Unavailable> {
    if debug_build {
        return Err(Unavailable::DebugBuild);
    }
    if cfg!(windows) {
        return locate_installed(exe);
    }
    let bundle = exe
        .filter(|exe| exe.parent().and_then(Path::file_name).is_some_and(|dir| dir == "MacOS"))
        .and_then(|exe| exe.parent()?.parent())
        .filter(|contents| contents.file_name().is_some_and(|dir| dir == "Contents"))
        .and_then(Path::parent)
        .filter(|bundle| bundle.extension().is_some_and(|extension| extension == "app"))
        .ok_or(Unavailable::NotBundle)?;
    let bundle = Bundle { path: bundle.to_path_buf() };
    if identifier(&bundle).is_some_and(|identifier| identifier != RELEASE_BUNDLE_IDENTIFIER) {
        return Err(Unavailable::DevBundle);
    }
    if !directory_writable(bundle.parent()) {
        return Err(Unavailable::NotWritable(bundle.parent().to_path_buf()));
    }
    Ok(bundle)
}

/// The uninstaller Inno Setup writes beside the program it installs (`unins000.exe`; the portable zip has
/// none). Its presence is the marker of an installer-managed copy: the installer upgrades that location in
/// place, whatever folder the user chose, and needs neither the registry nor administrator rights.
const UNINSTALLER: &str = "unins000.exe";

/// The folder of the executable `exe` when the installer put it there.
pub(in crate::app) fn locate_installed(exe: Option<&Path>) -> Result<Bundle, Unavailable> {
    let folder = exe.and_then(Path::parent).ok_or(Unavailable::Portable)?;
    folder
        .join(UNINSTALLER)
        .is_file()
        .then(|| Bundle { path: folder.to_path_buf() })
        .ok_or(Unavailable::Portable)
}

#[cfg(unix)]
fn directory_writable(directory: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(directory.as_os_str().as_bytes())
        // SAFETY: `path` is a NUL-terminated string that outlives the call.
        .is_ok_and(|path| unsafe { libc::access(path.as_ptr(), libc::W_OK | libc::X_OK) } == 0)
}

#[cfg(not(unix))]
fn directory_writable(_: &Path) -> bool {
    false
}

// --- the plan the notice acts on --------------------------------------------------------------

/// What an available release lets the notice offer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) enum Plan {
    /// A verified artifact and a bundle that can be replaced: Download in Background.
    Install { artifact: Artifact, bundle: Bundle },
    /// Download (the release page). `note` is shown to the user; `problem` only goes to the log.
    Download { note: Option<String>, problem: Option<String> },
}

/// Decides what to offer for `release` (blocking: fetches the manifest). The bundle is looked at
/// first, so a development run never touches the network.
pub(in crate::app) fn plan(
    source: &dyn UpdateSource,
    trust: Option<&ManifestTrust>,
    exe: Option<&Path>,
    debug_build: bool,
    release: &Version,
    current: &str,
    target: &str,
) -> Plan {
    let bundle = match locate_bundle(exe, debug_build) {
        Ok(bundle) => bundle,
        Err(unavailable) => return Plan::Download { note: unavailable.note(), problem: None },
    };
    let (Some(trust), Some(current)) = (trust, Version::parse(current)) else {
        return Plan::Download { note: None, problem: Some("this build cannot verify an update".into()) };
    };
    match fetch_artifact(source, trust, release, &current, target) {
        Ok(artifact) => Plan::Install { artifact, bundle },
        Err(error) => Plan::Download { note: None, problem: Some(error.to_string()) },
    }
}

// --- download and unpack --------------------------------------------------------------------

#[derive(Debug)]
pub(in crate::app) enum InstallError {
    Cancelled,
    Download(String),
    /// The download is not the file the signed manifest describes.
    Checksum(String),
    Unpack(String),
    /// The unpacked bundle is not this app's next version.
    Bundle(String),
    Swap(String),
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("cancelled"),
            Self::Download(error) => write!(f, "download failed ({error})"),
            Self::Checksum(error) => write!(f, "the download is not the signed file ({error})"),
            Self::Unpack(error) => write!(f, "could not unpack the update ({error})"),
            Self::Bundle(error) => write!(f, "the update is not valid ({error})"),
            Self::Swap(error) => write!(f, "could not replace the app ({error})"),
        }
    }
}

/// Where an install is, for the notice. Written by the installing thread, read by the UI.
#[derive(Default)]
pub(in crate::app) struct Progress {
    done: AtomicU64,
    total: AtomicU64,
    stage: AtomicU8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum Stage {
    Downloading,
    Verifying,
    Installing,
}

impl Progress {
    /// A download that is `fraction` done, for the capture scenarios.
    #[cfg(any(test, feature = "ui-scenarios"))]
    pub(in crate::app) fn seeded(stage: Stage, fraction: f32) -> Self {
        let progress = Self::default();
        progress.enter(stage);
        progress.total.store(1000, Ordering::Relaxed);
        progress.done.store((fraction * 1000.0) as u64, Ordering::Relaxed);
        progress
    }

    pub(in crate::app) fn enter(&self, stage: Stage) {
        self.stage.store(stage as u8, Ordering::Release);
    }

    pub(in crate::app) fn stage(&self) -> Stage {
        match self.stage.load(Ordering::Acquire) {
            0 => Stage::Downloading,
            1 => Stage::Verifying,
            _ => Stage::Installing,
        }
    }

    /// 0.0 to 1.0 of the download.
    pub(in crate::app) fn fraction(&self) -> f32 {
        let total = self.total.load(Ordering::Relaxed);
        if total == 0 {
            return 0.0;
        }
        (self.done.load(Ordering::Relaxed) as f32 / total as f32).clamp(0.0, 1.0)
    }
}

impl ProgressSink for Progress {
    fn report(&self, progress: engine_driver_host::InstallProgress) {
        self.total.store(progress.bytes_total, Ordering::Relaxed);
        self.done.store(progress.bytes_done, Ordering::Relaxed);
    }
}

/// An unpacked and checked bundle, waiting to be swapped in.
#[derive(Debug)]
pub(in crate::app) struct Staged {
    /// The new bundle, inside `staging_dir`.
    pub(in crate::app) bundle: PathBuf,
    /// Removed once the bundle has been moved out of it.
    pub(in crate::app) staging_dir: PathBuf,
}

/// `<data dir>/updates`: where downloads wait. Windows: under the local app data (a download is a cache,
/// not roaming data), see [`roaming_downloads_dir`] for where earlier releases put them.
pub(in crate::app) fn default_downloads_dir() -> PathBuf {
    #[cfg(windows)]
    if let Some(local) = engine_storage::paths::data_dir_override().or_else(dirs::data_local_dir) {
        return local.join("tablex").join("updates");
    }
    engine_storage::app_db::default_path().parent().unwrap_or(Path::new(".")).join("updates")
}

/// Windows: the roaming `updates` folder earlier releases downloaded to, cleaned on a launch; none when it
/// is the folder in use.
pub(in crate::app) fn roaming_downloads_dir() -> Option<PathBuf> {
    let roaming = engine_storage::app_db::default_path().parent()?.join("updates");
    (cfg!(windows) && roaming != default_downloads_dir()).then_some(roaming)
}

/// Suffix of a download that is not finished (or not yet checked): removed by the next launch's clean-up.
const PART_SUFFIX: &str = ".part";

/// Where the checked download of `version` stays until it is installed (or replaced by a newer one):
/// the zip of a bundle (macOS), or the setup program (Windows; the manifest's address ends in `.exe`).
pub(in crate::app) fn update_file(downloads: &Path, artifact: &Artifact, version: &Version) -> PathBuf {
    downloads.join(if artifact.url.ends_with(".exe") {
        format!("tablex-{version}-setup.exe")
    } else {
        format!("tablex-{version}.zip")
    })
}

/// The version a finished download in the updates folder is for, from its name.
/// Only the exact names [`update_file`] makes, for a release version: anything else (a `.part` file, the
/// `<version>-<uuid>` names of earlier releases, which read as prerelease versions) is not one.
fn downloaded_version(name: &str) -> Option<Version> {
    let stem = name
        .strip_prefix("tablex-")
        .and_then(|rest| rest.strip_suffix(".zip"))
        .or_else(|| name.strip_prefix("tablex-").and_then(|rest| rest.strip_suffix("-setup.exe")))?;
    let version = Version::parse(stem).filter(|version| !version.is_prerelease())?;
    let exact = name == format!("tablex-{version}.zip") || name == format!("tablex-{version}-setup.exe");
    exact.then_some(version)
}

/// Whether the updates folder holds a finished download of a version newer than `current`.
pub(in crate::app) fn has_newer_download(downloads: &Path, current: &Version) -> bool {
    std::fs::read_dir(downloads)
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| downloaded_version(&entry.file_name().to_string_lossy()).is_some_and(|version| version > *current))
}

/// Removes the finished downloads of every version but `keep` (a newer release has come out, or the
/// version was skipped). Unfinished ones are left: another download may be writing them.
pub(in crate::app) fn remove_downloads_except(downloads: &Path, keep: Option<&Version>) {
    for entry in std::fs::read_dir(downloads).into_iter().flatten().flatten() {
        let finished = downloaded_version(&entry.file_name().to_string_lossy());
        if finished.is_some_and(|version| keep != Some(&version)) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Downloads `artifact` into `downloads`, checks it against the signed manifest and keeps it as
/// [`update_file`], replacing any earlier download. Nothing is unpacked or installed. A file that fails
/// the check (or a cancel) leaves nothing behind.
pub(in crate::app) fn download_update(
    source: &dyn UpdateSource,
    artifact: &Artifact,
    version: &Version,
    downloads: &Path,
    cancel: &Arc<AtomicBool>,
    progress: &Progress,
) -> Result<PathBuf, InstallError> {
    std::fs::create_dir_all(downloads).map_err(|error| InstallError::Download(error.to_string()))?;
    let part = downloads.join(format!("{version}-{}{PART_SUFFIX}", uuid::Uuid::new_v4()));
    if let Err(error) = download_checked(source, artifact, &part, cancel, progress) {
        let _ = std::fs::remove_file(&part);
        return Err(error);
    }
    // Only the newest download is kept (another one in flight is a `.part` file and is left alone).
    for entry in std::fs::read_dir(downloads).into_iter().flatten().flatten() {
        if !entry.file_name().to_string_lossy().ends_with(PART_SUFFIX) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let file = update_file(downloads, artifact, version);
    std::fs::rename(&part, &file).map_err(|error| {
        let _ = std::fs::remove_file(&part);
        InstallError::Download(error.to_string())
    })?;
    Ok(file)
}

/// The download of `version` that an earlier run left, when it is still, byte for byte, the file
/// `artifact` describes; a file that is not is removed.
pub(in crate::app) fn downloaded_update(downloads: &Path, artifact: &Artifact, version: &Version) -> Option<PathBuf> {
    let file = update_file(downloads, artifact, version);
    recheck_setup(&file, artifact).ok().map(|()| file)
}

/// Checks the download again against the manifest (it waited on disk): a file that differs is removed.
pub(in crate::app) fn recheck_download(file: &Path, artifact: &Artifact, progress: &Progress) -> Result<(), InstallError> {
    progress.enter(Stage::Installing);
    recheck_setup(file, artifact).map_err(|error| InstallError::Checksum(error.to_string()))
}

/// macOS: checks the download again against the manifest (it waited on disk), unpacks it next to
/// `bundle` and verifies the new bundle. The download is left in place; the caller removes it once the
/// bundle is swapped in.
pub(in crate::app) fn stage_downloaded(
    file: &Path,
    artifact: &Artifact,
    bundle: &Bundle,
    version: &Version,
    target: &str,
    progress: &Progress,
) -> Result<Staged, InstallError> {
    recheck_download(file, artifact, progress)?;
    stage(file, bundle, version, target)
}

/// Downloads `artifact` to the new file `file` and checks size and SHA-256 against the signed manifest.
/// Any failure (or a cancel) leaves the caller to remove `file`.
fn download_checked(
    source: &dyn UpdateSource,
    artifact: &Artifact,
    file: &Path,
    cancel: &Arc<AtomicBool>,
    progress: &Progress,
) -> Result<(), InstallError> {
    progress.enter(Stage::Downloading);
    let downloaded = source
        .download(&artifact.url, file, artifact.size, cancel, progress)
        .map_err(|error| match error {
            DownloadError::Cancelled => InstallError::Cancelled,
            _ if cancel.load(Ordering::Acquire) => InstallError::Cancelled,
            error => InstallError::Download(error.to_string()),
        })?;
    progress.enter(Stage::Verifying);
    check_download(&downloaded, artifact)?;
    if cancel.load(Ordering::Acquire) {
        return Err(InstallError::Cancelled);
    }
    Ok(())
}

fn check_download(downloaded: &DownloadedArtifact, artifact: &Artifact) -> Result<(), InstallError> {
    if downloaded.size_bytes != artifact.size {
        return Err(InstallError::Checksum(format!(
            "size {} instead of {}",
            downloaded.size_bytes, artifact.size
        )));
    }
    if !downloaded.sha256.eq_ignore_ascii_case(&artifact.sha256) {
        return Err(InstallError::Checksum("SHA-256 differs".into()));
    }
    Ok(())
}

/// Unpacks `zip` with `ditto` into a new directory beside `bundle` (the same folder, so the swap is a
/// rename on one volume) and verifies what came out.
pub(in crate::app) fn stage(
    zip: &Path,
    bundle: &Bundle,
    version: &Version,
    target: &str,
) -> Result<Staged, InstallError> {
    let staging_dir = bundle.parent().join(format!("{STAGING_PREFIX}{}", uuid::Uuid::new_v4()));
    let unpack = |error: String| InstallError::Unpack(error);
    std::fs::create_dir(&staging_dir).map_err(|error| unpack(error.to_string()))?;
    let result = (|| {
        let output = Command::new(DITTO)
            .args(["-x", "-k"])
            .arg(zip)
            .arg(&staging_dir)
            .stdin(Stdio::null())
            .output()
            .map_err(|error| unpack(error.to_string()))?;
        if !output.status.success() {
            return Err(unpack(String::from_utf8_lossy(&output.stderr).trim().to_owned()));
        }
        let mut apps = std::fs::read_dir(&staging_dir)
            .map_err(|error| unpack(error.to_string()))?
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|extension| extension == "app"))
            .map(|entry| entry.path());
        let (Some(new), None) = (apps.next(), apps.next()) else {
            return Err(InstallError::Bundle("the archive does not hold exactly one app".into()));
        };
        let is_directory = std::fs::symlink_metadata(&new).is_ok_and(|metadata| metadata.is_dir());
        if !is_directory {
            return Err(InstallError::Bundle("the app in the archive is not a bundle".into()));
        }
        verify_bundle(&new, bundle, version, target)?;
        Ok(new)
    })();
    match result {
        Ok(bundle) => Ok(Staged { bundle, staging_dir }),
        Err(error) => {
            let _ = std::fs::remove_dir_all(&staging_dir);
            Err(error)
        }
    }
}

/// `key` of an Info.plist in any format (XML or binary).
fn plist_string(plist: &Path, key: &str) -> Result<String, String> {
    let output = Command::new(PLUTIL)
        .args(["-extract", key, "raw", "-o", "-"])
        .arg(plist)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(format!("no {key} in the Info.plist"));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// The new bundle `new` is this app (same identifier as `running`), at the manifest's version, runs
/// on this CPU and carries a valid code signature.
pub(in crate::app) fn verify_bundle(
    new: &Path,
    running: &Bundle,
    version: &Version,
    target: &str,
) -> Result<(), InstallError> {
    let invalid = |why: String| InstallError::Bundle(why);
    let plist = new.join("Contents/Info.plist");
    let identifier = plist_string(&plist, "CFBundleIdentifier").map_err(invalid)?;
    let expected = plist_string(&running.info_plist(), "CFBundleIdentifier").map_err(invalid)?;
    if identifier != expected {
        return Err(invalid(format!("bundle identifier {identifier}, expected {expected}")));
    }
    let shown = plist_string(&plist, "CFBundleShortVersionString").map_err(invalid)?;
    if Version::parse(&shown).as_ref() != Some(version) {
        return Err(invalid(format!("version {shown}, expected {version}")));
    }
    let executable = plist_string(&plist, "CFBundleExecutable").map_err(invalid)?;
    if executable.contains('/') || executable.is_empty() {
        return Err(invalid("executable name".into()));
    }
    let executable = new.join("Contents/MacOS").join(executable);
    match executable_runs_on(&executable, target) {
        Ok(true) => {}
        Ok(false) => return Err(invalid(format!("the executable is not built for {target}"))),
        Err(error) => return Err(invalid(format!("the executable: {error}"))),
    }
    let output = Command::new(CODESIGN)
        .args(["--verify", "--deep", "--strict"])
        .arg(new)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| invalid(error.to_string()))?;
    if !output.status.success() {
        let reason = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(invalid(format!("code signature: {reason}")));
    }
    // An app signed with the release certificate takes only an update signed with it too: never one
    // signed by anyone else or ad hoc. (An ad-hoc build, before the certificate, takes either.)
    let requirement = release_requirement(&expected);
    if satisfies(&running.path, &requirement) && !satisfies(new, &requirement) {
        return Err(invalid("the update is not signed with the tablex release certificate".into()));
    }
    Ok(())
}

/// SHA-1 of the tablex release certificate (self-signed, see scripts/release-signing.sh); the same
/// value as scripts/release-signing.sha1.
pub(in crate::app) const RELEASE_CERTIFICATE_SHA1: &str = "e9c5169be47d243df33356bf151b83d2a025f726";

/// The designated requirement of a release build of the bundle `identifier`.
pub(in crate::app) fn release_requirement(identifier: &str) -> String {
    // The identifier comes from an Info.plist: only plain bundle-identifier characters are put in.
    let identifier: String = identifier
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
        .collect();
    format!("identifier \"{identifier}\" and certificate root = H\"{RELEASE_CERTIFICATE_SHA1}\"")
}

/// Whether the code at `path` is validly signed and meets `requirement`.
fn satisfies(path: &Path, requirement: &str) -> bool {
    Command::new(CODESIGN)
        .args(["--verify", "--deep", "--strict"])
        .arg(format!("-R={requirement}"))
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Whether the Mach-O at `path` (thin or universal) has a slice for `target`.
fn executable_runs_on(path: &Path, target: &str) -> io::Result<bool> {
    use std::io::Read as _;
    const ARM64: u32 = 0x0100_000C;
    const X86_64: u32 = 0x0100_0007;
    let cpu = match target {
        "aarch64-apple-darwin" => ARM64,
        "x86_64-apple-darwin" => X86_64,
        _ => return Ok(false),
    };
    let mut head = [0_u8; 8 + 20 * 16];
    let read = std::fs::File::open(path)?.read(&mut head)?;
    let head = &head[..read];
    let word = |at: usize, big: bool| {
        head.get(at..at + 4).map(|bytes| {
            let bytes = [bytes[0], bytes[1], bytes[2], bytes[3]];
            if big { u32::from_be_bytes(bytes) } else { u32::from_le_bytes(bytes) }
        })
    };
    match word(0, true) {
        // A thin 64-bit Mach-O (stored little-endian): the CPU follows the magic.
        Some(0xCFFA_EDFE) => Ok(word(4, false) == Some(cpu)),
        // A universal file: a count, then one record (CPU first) per slice.
        Some(magic @ (0xCAFE_BABE | 0xCAFE_BABF)) => {
            let record = if magic == 0xCAFE_BABE { 20 } else { 32 };
            let count = word(4, true).unwrap_or(0).min(16) as usize;
            Ok((0..count).any(|index| word(8 + index * record, true) == Some(cpu)))
        }
        _ => Err(io::Error::other("not a 64-bit Mach-O file")),
    }
}

// --- the swap -----------------------------------------------------------------------------

/// `<folder>/<name>.app.old-<version>`: where the running bundle waits until the new one has launched.
pub(in crate::app) fn backup_path(bundle: &Bundle, current_version: &str) -> PathBuf {
    let mut name = bundle.name().to_owned();
    name.push(format!("{BACKUP_INFIX}{current_version}"));
    bundle.parent().join(name)
}

/// Written inside a backup when it is made: the pid of the process that runs from it.
const BACKUP_MARKER: &str = ".tablex-update-pid";
/// How long a new version must have run before the backup it came from goes: the first launch that
/// gets this far is the proof that the update works. Until then the backup is the way back.
pub(in crate::app) const STARTED_OK_AFTER: Duration = Duration::from_secs(30);

/// Whether the process that wrote `backup`'s marker is alive (a backup without a readable marker is
/// not "in use").
fn backup_in_use(backup: &Path) -> bool {
    std::fs::read_to_string(backup.join(BACKUP_MARKER))
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
        .is_some_and(process_alive)
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) }
}

#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ACCESS_DENIED};
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    const STILL_ACTIVE: u32 = 259;
    // SAFETY: the handle is checked before use and closed once; `code` outlives the call.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            // A process of another user exists but is not open to us; no such pid does not.
            return GetLastError() == ERROR_ACCESS_DENIED;
        }
        let mut code = 0;
        let known = GetExitCodeProcess(handle, &mut code) != 0;
        CloseHandle(handle);
        !known || code == STILL_ACTIVE
    }
}

/// Moves the running bundle aside (with a marker naming this process, which runs from it) and the
/// staged one into its place, then removes the (now empty) staging directory. A failure of the second
/// step puts the first back. `rename` is `fs::rename`; tests make it fail. A backup of this version that
/// a live process still runs from is never replaced.
#[cfg(test)]
pub(in crate::app) fn swap(
    bundle: &Bundle,
    staged: &Staged,
    current_version: &str,
    rename: &dyn Fn(&Path, &Path) -> io::Result<()>,
) -> Result<PathBuf, InstallError> {
    swap_with(bundle, staged, current_version, rename, None)
}

/// Exchanges two paths in one step, so that no moment has no app at `a` or `b`: macOS
/// `renamex_np(RENAME_SWAP)` (APFS and HFS+). Where the volume cannot, it fails and [`swap_with`]
/// falls back to the two renames.
#[cfg(target_os = "macos")]
fn exchange_paths(a: &Path, b: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = |path: &Path| std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other);
    let (a, b) = (c_path(a)?, c_path(b)?);
    // SAFETY: both are NUL-terminated strings that outlive the call.
    if unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// The exchange production uses (see [`exchange_paths`]); none off macOS.
fn platform_exchange() -> Option<fn(&Path, &Path) -> io::Result<()>> {
    #[cfg(target_os = "macos")]
    return Some(exchange_paths);
    #[cfg(not(target_os = "macos"))]
    None
}

/// [`swap`] that first tries `exchange` (the staged bundle and the running one trade places at once,
/// and the old one, now at the staged path, moves to the backup): if the exchange fails, the two
/// renames of [`swap`] are used.
fn swap_with(
    bundle: &Bundle,
    staged: &Staged,
    current_version: &str,
    rename: &dyn Fn(&Path, &Path) -> io::Result<()>,
    exchange: Option<fn(&Path, &Path) -> io::Result<()>>,
) -> Result<PathBuf, InstallError> {
    let backup = backup_path(bundle, current_version);
    let swap = |error: String| InstallError::Swap(error);
    if backup.exists() {
        if backup_in_use(&backup) {
            return Err(swap("another tablex is still running from the previous update".into()));
        }
        // A backup of this very version left by an earlier try is stale.
        std::fs::remove_dir_all(&backup).map_err(|error| swap(error.to_string()))?;
    }
    let exchanged = exchange.filter(|exchange| exchange(&staged.bundle, &bundle.path).is_ok());
    if let Some(exchange) = exchanged {
        // The new app is in place; the old one is at the staged path and goes to the backup.
        if let Err(error) = rename(&staged.bundle, &backup) {
            return Err(match exchange(&staged.bundle, &bundle.path) {
                Ok(()) => swap(error.to_string()),
                Err(restore) => swap(format!(
                    "{error}; the old app could not be put back ({restore}), it is at {}",
                    staged.bundle.display()
                )),
            });
        }
    } else {
        rename(&bundle.path, &backup).map_err(|error| swap(error.to_string()))?;
        if let Err(error) = rename(&staged.bundle, &bundle.path) {
            return Err(match rename(&backup, &bundle.path) {
                Ok(()) => swap(error.to_string()),
                Err(restore) => swap(format!(
                    "{error}; the old app could not be put back ({restore}), it is at {}",
                    backup.display()
                )),
            });
        }
    }
    // Best effort: without it only the age protects the backup.
    let _ = std::fs::write(backup.join(BACKUP_MARKER), std::process::id().to_string());
    let _ = std::fs::remove_dir_all(&staged.staging_dir);
    Ok(backup)
}

/// The last step of an install, off the UI thread: the swap, unless the install was cancelled meanwhile.
/// After a swap `refresh` is called with the installed bundle (production: [`refresh_launch_services`]).
/// The staging directory does not outlive a failure.
pub(in crate::app) fn install_staged(
    bundle: &Bundle,
    staged: Staged,
    current_version: &str,
    cancel: &AtomicBool,
    refresh: &dyn Fn(&Path),
) -> Result<(), InstallError> {
    let result = if cancel.load(Ordering::Acquire) {
        Err(InstallError::Cancelled)
    } else {
        swap_with(bundle, &staged, current_version, &|from, to| std::fs::rename(from, to), platform_exchange()).map(drop)
    };
    match &result {
        Ok(()) => refresh(&bundle.path),
        Err(_) => {
            let _ = std::fs::remove_dir_all(&staged.staging_dir);
        }
    }
    result
}

/// Makes the Dock and Finder show the icon of the bundle that has just been put in place (they keep the
/// previous release's until LaunchServices looks again): the bundle's modification time moves to now and
/// LaunchServices registers it again. Best effort, a failure never fails the update. macOS only.
pub(in crate::app) fn refresh_launch_services(bundle: &Path) {
    if cfg!(target_os = "macos") {
        refresh_with(bundle, LSREGISTER);
    }
}

fn refresh_with(bundle: &Path, lsregister: &str) {
    let results = [touch(bundle), register_with(bundle, lsregister, LSREGISTER_TIMEOUT)];
    for error in results.into_iter().filter_map(Result::err) {
        if cfg!(debug_assertions) {
            eprintln!("update: refreshing {} failed: {error}", bundle.display());
        }
    }
}

/// Sets the modification time of `path` (a directory too) to now.
fn touch(path: &Path) -> io::Result<()> {
    std::fs::File::open(path)?.set_modified(SystemTime::now())
}

/// How long `lsregister` may take before it is killed.
const LSREGISTER_TIMEOUT: Duration = Duration::from_secs(10);

/// `<lsregister> -f <bundle>`: registers the bundle again, as it is on disk now. A run that outlasts
/// `timeout` is killed.
fn register_with(bundle: &Path, lsregister: &str, timeout: Duration) -> io::Result<()> {
    let mut child = Command::new(lsregister)
        .arg("-f")
        .arg(bundle)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return status.success().then_some(()).ok_or_else(|| io::Error::other(format!("lsregister: {status}")));
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other("lsregister timed out"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Removes what an update leaves behind, on a launch: staging directories beside the running bundle,
/// unfinished downloads and other files in the updates folder older than `min_age` (an install in another
/// instance is younger), and a finished download of a version that is not newer than `current` (this one is
/// installed already). A finished download of a newer version stays: the next check offers it as ready.
/// Best effort. The previous bundle is not touched here, see [`remove_backups`].
pub(in crate::app) fn clean_up(
    bundle: &Bundle,
    downloads: Option<&Path>,
    current: Option<&Version>,
    min_age: Duration,
    now: SystemTime,
) {
    let age_at_least = |path: &Path, age: Duration| {
        std::fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| now.duration_since(modified).unwrap_or_default() >= age)
    };
    for entry in std::fs::read_dir(bundle.parent()).into_iter().flatten().flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if (name.starts_with(STAGING_PREFIX) || name.starts_with(LEGACY_STAGING_PREFIX)) && age_at_least(&path, min_age) {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
    for entry in downloads.and_then(|dir| std::fs::read_dir(dir).ok()).into_iter().flatten().flatten() {
        let path = entry.path();
        let finished = downloaded_version(&entry.file_name().to_string_lossy());
        let remove = match (finished, current) {
            (Some(version), Some(current)) => version <= *current,
            (Some(_), None) => false,
            (None, _) => age_at_least(&path, min_age),
        };
        if remove {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// The executable of every live process (`ps` prints full paths for `comm`); none when they cannot be listed.
pub(in crate::app) fn running_executables() -> Option<Vec<PathBuf>> {
    let output = Command::new(PS).args(["-axo", "comm="]).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    output.status.success().then(|| {
        String::from_utf8_lossy(&output.stdout).lines().map(|line| PathBuf::from(line.trim())).collect()
    })
}

/// Removes the previous bundles an update left beside the running one, once this version has started
/// successfully: each `<name>.app.old-*` directory with this app's bundle identifier that no live process
/// runs from (by its marker, or by the executables of the running processes, listed by `running`; a
/// backup is kept when they cannot be listed, and the next launch tries again). Nothing else is touched.
pub(in crate::app) fn remove_backups(bundle: &Bundle, running: &dyn Fn() -> Option<Vec<PathBuf>>) {
    let Ok(identifier) = plist_string(&bundle.info_plist(), "CFBundleIdentifier") else {
        return;
    };
    let prefix = format!("{}{BACKUP_INFIX}", bundle.name().to_string_lossy());
    let mut executables = None;
    for entry in std::fs::read_dir(bundle.parent()).into_iter().flatten().flatten() {
        let path = entry.path();
        let is_backup = entry.file_name().to_string_lossy().starts_with(&prefix)
            && entry.file_type().is_ok_and(|kind| kind.is_dir());
        if !is_backup
            || backup_in_use(&path)
            || !plist_string(&path.join("Contents/Info.plist"), "CFBundleIdentifier").is_ok_and(|id| id == identifier)
        {
            continue;
        }
        let Some(executables) = executables.get_or_insert_with(running) else {
            return;
        };
        let real = path.canonicalize().unwrap_or_else(|_| path.clone());
        if executables.iter().any(|exe| exe.starts_with(&path) || exe.starts_with(&real)) {
            continue;
        }
        let _ = std::fs::remove_dir_all(&path);
    }
}

/// Starts the new app once this process has exited (so its settings and session are on disk by
/// then): `open -n <bundle>` from a detached shell that waits for `pid` (at most 120 seconds).
/// Windows: `path` is the downloaded installer, which is run only if it is still the file `artifact`
/// describes (see [`spawn_installer`]).
pub(in crate::app) fn spawn_relaunch(path: &Path, pid: u32, artifact: &Artifact) -> io::Result<()> {
    #[cfg(windows)]
    return spawn_installer(path, pid, artifact);
    #[cfg(not(windows))]
    {
        let _ = artifact;
        relaunch_with(path, pid, OPEN)
    }
}

/// Fails unless `file` is, byte for byte, the file `artifact` describes (size and SHA-256 of the signed
/// manifest). The setup program waits on disk until the app quits, so it is checked again right before it
/// is run; a file that fails is removed.
fn recheck_setup(file: &Path, artifact: &Artifact) -> io::Result<()> {
    use sha2::{Digest, Sha256};
    let refuse = |why: &str| {
        let _ = std::fs::remove_file(file);
        Err(io::Error::new(io::ErrorKind::InvalidData, format!("{}: {why}", file.display())))
    };
    let mut reader = std::fs::File::open(file)?;
    let mut hasher = Sha256::new();
    let size = io::copy(&mut reader, &mut hasher)?;
    if size != artifact.size {
        return refuse("the size changed since the download");
    }
    if !hex::encode(hasher.finalize()).eq_ignore_ascii_case(&artifact.sha256) {
        return refuse("the SHA-256 changed since the download");
    }
    Ok(())
}

/// Windows: once `pid` has exited, runs the installer `setup` silently, which relaunches tablex (the
/// `/RELAUNCH=1` task of scripts/windows/tablex.iss, or this program again when the install does not happen); a hidden window, detached from this process. The file is
/// checked against the signed manifest here and again by the script just before it starts it; neither
/// run happens for a file that changed.
#[cfg(windows)]
fn spawn_installer(setup: &Path, pid: u32, artifact: &Artifact) -> io::Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    recheck_setup(setup, artifact)?;
    installer_command(setup, &artifact.sha256, pid, &std::env::current_exe()?)
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .map(drop)
}

/// What the installer is run with: silent, no restart of the machine, the running tablex closed if it
/// is still there, and tablex started again when the install is done.
#[cfg_attr(not(windows), allow(dead_code))]
const INSTALLER_ARGS: [&str; 5] = ["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/CLOSEAPPLICATIONS", "/RELAUNCH=1"];

/// The paths and the expected SHA-256 travel in the environment, not in the script text, so none can alter
/// the script; the script clears them before it starts the installer, after it has checked the file once more
/// (PowerShell compares hex digits without regard to case). It waits for the installer itself, not for
/// `-Wait`, which in Windows PowerShell also waits for every process the installer started (tablex). It waits at most 120 seconds for the exit of this process.
/// When the update does not happen (this process did not exit in time, the file changed, the installer
/// could not start or exited with an error) it starts the app at `TABLEX_UPDATE_APP` again, so
/// tablex does not just disappear; on success the installer relaunches it (`/RELAUNCH=1`).
#[cfg_attr(not(windows), allow(dead_code))]
fn installer_script() -> String {
    let args = INSTALLER_ARGS.map(|arg| format!("'{arg}'")).join(",");
    format!(
        "$p=$env:TABLEX_UPDATE_PID;$s=$env:TABLEX_UPDATE_SETUP;$h=$env:TABLEX_UPDATE_SHA256;$a=$env:TABLEX_UPDATE_APP;\
         Remove-Item Env:TABLEX_UPDATE_PID,Env:TABLEX_UPDATE_SETUP,Env:TABLEX_UPDATE_SHA256,Env:TABLEX_UPDATE_APP;\
         Wait-Process -Id $p -Timeout 120 -ErrorAction SilentlyContinue;\
         if (Get-Process -Id $p -ErrorAction SilentlyContinue) {{ Start-Process -FilePath $a; exit 1 }};\
         if ((Get-FileHash -Algorithm SHA256 -LiteralPath $s).Hash -ne $h) {{ Remove-Item -LiteralPath $s -Force; Start-Process -FilePath $a; exit 2 }};\
         $ok=$false;try {{ $i=Start-Process -FilePath $s -ArgumentList {args} -PassThru;$i.WaitForExit();$ok=($i.ExitCode -eq 0) }} catch {{ }};\
         Remove-Item -LiteralPath $s -Force -ErrorAction SilentlyContinue;\
         if (-not $ok) {{ Start-Process -FilePath $a; exit 3 }}"
    )
}

/// The Windows PowerShell under `system_root`. A relative or missing `SystemRoot` falls back to
/// `C:\Windows`, so the program is never resolved through the working folder. Mirrors `taskkill_in` in
/// engine-driver-host's `sql_format.rs`, which is private to that crate.
#[cfg_attr(not(windows), allow(dead_code))]
fn powershell_in(system_root: Option<std::ffi::OsString>) -> PathBuf {
    system_root
        .map(PathBuf::from)
        .filter(|root| root.is_absolute())
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join(r"System32\WindowsPowerShell\v1.0\powershell.exe")
}

/// The command that waits for `pid` and then runs the installer `setup`, by the Windows PowerShell of this
/// machine (an absolute path, not a search of the PATH); `app` is this program, started again if the
/// update does not happen.
#[cfg_attr(not(windows), allow(dead_code))]
fn installer_command(setup: &Path, sha256: &str, pid: u32, app: &Path) -> Command {
    let mut command = Command::new(powershell_in(std::env::var_os("SystemRoot")));
    command
        .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command"])
        .arg(installer_script())
        .env("TABLEX_UPDATE_PID", pid.to_string())
        .env("TABLEX_UPDATE_SETUP", setup)
        .env("TABLEX_UPDATE_SHA256", sha256)
        .env("TABLEX_UPDATE_APP", app)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

/// [`spawn_relaunch`] with the program that opens the bundle named (a test stands in for `open`).
#[cfg(unix)]
fn relaunch_with(bundle: &Path, pid: u32, open: &str) -> io::Result<()> {
    use std::os::unix::process::CommandExt;
    const SCRIPT: &str = r#"n=0; while kill -0 "$0" 2>/dev/null; do n=$((n+1)); [ "$n" -gt 1200 ] && exit 1; sleep 0.1; done; exec "$2" -n "$1""#;
    Command::new("/bin/sh")
        .args(["-c", SCRIPT])
        .arg(pid.to_string())
        .arg(bundle)
        .arg(open)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map(drop)
}

#[cfg(test)]
#[path = "install_tests.rs"]
pub(in crate::app) mod tests;
