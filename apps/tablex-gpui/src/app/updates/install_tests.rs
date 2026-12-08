use super::*;
use base64::Engine as _;
use sha2::Digest as _;
use ed25519_dalek::{Signer as _, SigningKey};
use engine_driver_host::TrustPolicy;
use std::collections::HashMap;
use std::sync::Mutex;

const AARCH64: &str = "aarch64-apple-darwin";
const X86_64: &str = "x86_64-apple-darwin";

pub(in crate::app) fn v(text: &str) -> Version {
    Version::parse(text).unwrap()
}

pub(in crate::app) fn key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

pub(in crate::app) fn trust(key: &SigningKey) -> ManifestTrust {
    ManifestTrust::new(&[key.verifying_key().to_bytes()], TrustPolicy::Strict).unwrap()
}

pub(in crate::app) fn sign(key: &SigningKey, body: &[u8]) -> Vec<u8> {
    let signature = base64::engine::general_purpose::STANDARD.encode(key.sign(body).to_bytes());
    format!("{signature}\n").into_bytes()
}

const URL: &str = "https://github.com/tablex-org/tablex/releases/download/v0.2.0/tablex-0.2.0-macos-apple-silicon.app.zip";
const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn manifest_json(version: &str) -> serde_json::Value {
    serde_json::json!({
        "kind": KIND,
        "schema": 1,
        "version": version,
        "generatedAt": "2026-11-11T00:00:00Z",
        "artifacts": [
            {"target": AARCH64, "url": URL, "size": 1234, "sha256": SHA.to_uppercase()},
            {"target": X86_64, "url": "https://example.com/intel.zip", "size": 99, "sha256": SHA},
        ],
    })
}

fn verify(key_used: &SigningKey, json: &serde_json::Value, release: &str, current: &str, target: &str) -> Result<Artifact, ManifestError> {
    let body = json.to_string().into_bytes();
    let signature = sign(key_used, &body);
    verify_manifest(&trust(&key(1)), &body, &signature, &v(release), &v(current), target)
}

// --- the manifest -----------------------------------------------------------------------------

#[test]
fn a_manifest_signed_by_the_pinned_key_gives_the_artifact_of_this_target() {
    let artifact = verify(&key(1), &manifest_json("0.2.0"), "0.2.0", "0.1.4", AARCH64).unwrap();
    assert_eq!(artifact, Artifact { url: URL.into(), size: 1234, sha256: SHA.into() }, "the hash is normalized to lower case");
    let intel = verify(&key(1), &manifest_json("0.2.0"), "0.2.0", "0.1.4", X86_64).unwrap();
    assert_eq!(intel.url, "https://example.com/intel.zip");
}

#[test]
fn a_signature_by_another_key_or_over_other_bytes_is_rejected() {
    let error = verify(&key(2), &manifest_json("0.2.0"), "0.2.0", "0.1.4", AARCH64).unwrap_err();
    assert!(matches!(error, ManifestError::Signature(_)), "{error}");

    let body = manifest_json("0.2.0").to_string().into_bytes();
    let signature = sign(&key(1), &body);
    let mut tampered = body.clone();
    tampered.extend_from_slice(b" ");
    let error = verify_manifest(&trust(&key(1)), &tampered, &signature, &v("0.2.0"), &v("0.1.4"), AARCH64).unwrap_err();
    assert!(matches!(error, ManifestError::Signature(_)), "{error}");

    for missing in [&b""[..], b"not base64 !!"] {
        let error = verify_manifest(&trust(&key(1)), &body, missing, &v("0.2.0"), &v("0.1.4"), AARCH64).unwrap_err();
        assert!(matches!(error, ManifestError::Signature(_)), "{error}");
    }
}

#[test]
fn nothing_of_an_unsigned_manifest_is_read() {
    // Garbage with a bad signature is a signature failure, not a parse failure: the fields come second.
    let signature = sign(&key(2), b"{}");
    let error = verify_manifest(&trust(&key(1)), b"not json", &signature, &v("0.2.0"), &v("0.1.4"), AARCH64).unwrap_err();
    assert!(matches!(error, ManifestError::Signature(_)), "{error}");
    // A build that pins no key trusts nothing.
    let none = ManifestTrust::new(&[], TrustPolicy::Strict).unwrap();
    let body = manifest_json("0.2.0").to_string().into_bytes();
    let signature = sign(&key(1), &body);
    let error = verify_manifest(&none, &body, &signature, &v("0.2.0"), &v("0.1.4"), AARCH64).unwrap_err();
    assert!(matches!(error, ManifestError::Signature(_)), "{error}");
}

#[test]
fn a_signed_manifest_for_another_version_is_refused() {
    let error = verify(&key(1), &manifest_json("0.3.0"), "0.2.0", "0.1.4", AARCH64).unwrap_err();
    assert_eq!(error, ManifestError::VersionMismatch { manifest: "0.3.0".into(), release: "0.2.0".into() });
}

#[test]
fn an_equal_or_older_version_is_never_installed() {
    let same = verify(&key(1), &manifest_json("0.2.0"), "0.2.0", "0.2.0", AARCH64).unwrap_err();
    assert!(matches!(same, ManifestError::NotNewer { .. }), "{same}");
    let older = verify(&key(1), &manifest_json("0.1.0"), "0.1.0", "0.2.0", AARCH64).unwrap_err();
    assert!(matches!(older, ManifestError::NotNewer { .. }), "{older}");
}

#[test]
fn a_manifest_without_a_build_for_this_target_is_refused() {
    let error = verify(&key(1), &manifest_json("0.2.0"), "0.2.0", "0.1.4", "aarch64-unknown-linux-gnu").unwrap_err();
    assert_eq!(error, ManifestError::NoArtifact("aarch64-unknown-linux-gnu".into()));
}

#[test]
fn a_signed_manifest_of_another_kind_or_with_a_bad_artifact_is_refused() {
    let mut driver_catalog = manifest_json("0.2.0");
    driver_catalog["schema"] = 2.into();
    assert_eq!(verify(&key(1), &driver_catalog, "0.2.0", "0.1.4", AARCH64).unwrap_err(), ManifestError::Schema(2));
    // The driver catalog (signed by the same key) has no `kind` and no `schema` at all.
    let catalog = serde_json::json!({"schemaVersion": 2, "drivers": [], "tools": []});
    let error = verify(&key(1), &catalog, "0.2.0", "0.1.4", AARCH64).unwrap_err();
    assert!(matches!(error, ManifestError::Malformed(_)), "{error}");

    for kind in [serde_json::json!("tablex-driver-catalog"), serde_json::json!(7), serde_json::Value::Null] {
        let mut other = manifest_json("0.2.0");
        other["kind"] = kind;
        let error = verify(&key(1), &other, "0.2.0", "0.1.4", AARCH64).unwrap_err();
        assert!(matches!(error, ManifestError::Malformed(_)), "{error}");
    }
    let mut without_kind = manifest_json("0.2.0");
    without_kind.as_object_mut().unwrap().remove("kind");
    assert!(matches!(verify(&key(1), &without_kind, "0.2.0", "0.1.4", AARCH64).unwrap_err(), ManifestError::Malformed(_)));

    for (field, value) in [
        ("url", serde_json::json!("http://example.com/a.zip")),
        ("url", serde_json::json!("file:///tmp/a.zip")),
        ("size", serde_json::json!(0)),
        ("size", serde_json::json!(MAX_ARTIFACT_BYTES + 1)),
        ("sha256", serde_json::json!("abc")),
        ("sha256", serde_json::json!("zz".repeat(32))),
    ] {
        let mut json = manifest_json("0.2.0");
        json["artifacts"][0][field] = value;
        let error = verify(&key(1), &json, "0.2.0", "0.1.4", AARCH64).unwrap_err();
        assert!(matches!(error, ManifestError::BadArtifact(_)), "{field}: {error}");
    }
}

/// Serves canned bodies by address and records what was asked.
#[derive(Default)]
pub(in crate::app) struct Fake {
    files: Mutex<HashMap<String, Vec<u8>>>,
    asked: Mutex<Vec<String>>,
    /// While set, a download waits (until it is cancelled).
    pub(in crate::app) hold: AtomicBool,
}

impl Fake {
    pub(in crate::app) fn serve(&self, url: &str, body: Vec<u8>) {
        self.files.lock().unwrap().insert(url.to_owned(), body);
    }

    pub(in crate::app) fn publish(&self, key: &SigningKey, json: &serde_json::Value) {
        let url = manifest_url(&v("0.2.0"));
        let body = json.to_string().into_bytes();
        self.serve(&format!("{url}.sig"), sign(key, &body));
        self.serve(&url, body);
    }

#[cfg_attr(not(unix), allow(dead_code))]
    fn asked(&self) -> usize {
        self.asked.lock().unwrap().len()
    }
}

impl UpdateSource for Fake {
    fn fetch(&self, url: &str, max_bytes: u64) -> Result<Vec<u8>, String> {
        self.asked.lock().unwrap().push(url.to_owned());
        let body = self.files.lock().unwrap().get(url).cloned().ok_or("HTTP 404")?;
        (body.len() as u64 <= max_bytes).then_some(body).ok_or_else(|| "too long".into())
    }

    fn download(
        &self,
        url: &str,
        destination: &Path,
        size: u64,
        cancel: &Arc<AtomicBool>,
        progress: &dyn ProgressSink,
    ) -> Result<DownloadedArtifact, DownloadError> {
        while self.hold.load(Ordering::Acquire) {
            if cancel.load(Ordering::Acquire) {
                return Err(DownloadError::Cancelled);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let body = self.files.lock().unwrap().get(url).cloned().ok_or_else(|| DownloadError::Io(io::Error::other("HTTP 404")))?;
        engine_driver_host::stream_to_file(&mut io::Cursor::new(body), destination, size, cancel, progress)
    }
}

fn temp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tablex-update-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Removed at the end of a test.
pub(in crate::app) struct Scratch(pub(in crate::app) PathBuf);

impl Scratch {
    pub(in crate::app) fn new() -> Self {
        Self(temp_dir())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // Folders a test made read-only must be removable.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
        }
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn the_manifest_and_its_signature_are_fetched_from_the_release_of_that_version() {
    let fake = Fake::default();
    fake.publish(&key(1), &manifest_json("0.2.0"));
    let artifact = fetch_artifact(&fake, &trust(&key(1)), &v("0.2.0"), &v("0.1.4"), AARCH64).unwrap();
    assert_eq!(artifact.size, 1234);
    assert_eq!(
        *fake.asked.lock().unwrap(),
        [
            "https://github.com/tablex-org/tablex/releases/download/v0.2.0/app-update.json",
            "https://github.com/tablex-org/tablex/releases/download/v0.2.0/app-update.json.app-key.sig",
            "https://github.com/tablex-org/tablex/releases/download/v0.2.0/app-update.json.sig",
        ]
    );
    let error = fetch_artifact(&Fake::default(), &trust(&key(1)), &v("0.2.0"), &v("0.1.4"), AARCH64).unwrap_err();
    assert!(matches!(error, ManifestError::Fetch(_)), "{error}");
}

// --- the two signing keys -----------------------------------------------------------------------

/// Trust of an app that pins `keys` for updates.
fn trust_of(keys: &[&SigningKey]) -> ManifestTrust {
    let keys: Vec<[u8; 32]> = keys.iter().map(|key| key.verifying_key().to_bytes()).collect();
    ManifestTrust::new(&keys, TrustPolicy::Strict).unwrap()
}

/// Publishes the manifest with the signature files named: `legacy` (the catalog key, the only file
/// apps up to 0.1.13 read) and/or `app` (the app-update key).
fn publish_signed(fake: &Fake, legacy: Option<&SigningKey>, app: Option<&SigningKey>) {
    let url = manifest_url(&v("0.2.0"));
    let body = manifest_json("0.2.0").to_string().into_bytes();
    if let Some(key) = legacy {
        fake.serve(&format!("{url}.sig"), sign(key, &body));
    }
    if let Some(key) = app {
        fake.serve(&format!("{url}.app-key.sig"), sign(key, &body));
    }
    fake.serve(&url, body);
}

fn fetch(fake: &Fake, trust: &ManifestTrust) -> Result<Artifact, ManifestError> {
    fetch_artifact(fake, trust, &v("0.2.0"), &v("0.1.4"), AARCH64)
}

#[test]
fn during_the_transition_either_signature_file_installs_the_update() {
    let (catalog, app) = (key(1), key(2));
    let pinned = trust_of(&[&app, &catalog]);
    for (legacy, app_key, what) in [
        (Some(&catalog), Some(&app), "both files"),
        (Some(&catalog), None, "a release signed by the catalog key only (before the app-update key exists)"),
        (None, Some(&app), "a release signed by the app-update key only"),
    ] {
        let fake = Fake::default();
        publish_signed(&fake, legacy, app_key);
        assert_eq!(fetch(&fake, &pinned).unwrap().size, 1234, "{what}");
    }
}

#[test]
fn an_app_that_pins_only_the_catalog_key_reads_the_legacy_file_and_ignores_the_new_one() {
    // 0.1.13: one key, one file. The release's dual-signed manifest must still verify for it.
    let (catalog, app) = (key(1), key(2));
    let fake = Fake::default();
    publish_signed(&fake, Some(&catalog), Some(&app));
    let url = manifest_url(&v("0.2.0"));
    let body = fake.fetch(&url, 1 << 20).unwrap();
    let legacy_file = fake.fetch(&format!("{url}.sig"), 1 << 20).unwrap();
    assert_eq!(legacy_file.iter().filter(|byte| **byte == b'\n').count(), 1, "one base64 line, as before");
    assert!(verify_manifest(&trust_of(&[&catalog]), &body, &legacy_file, &v("0.2.0"), &v("0.1.4"), AARCH64).is_ok());
}

#[test]
fn once_the_catalog_key_is_dropped_it_can_no_longer_ship_an_update() {
    let (catalog, app) = (key(1), key(2));
    let after_transition = trust_of(&[&app]);
    let fake = Fake::default();
    publish_signed(&fake, Some(&catalog), None);
    let error = fetch(&fake, &after_transition).unwrap_err();
    assert!(matches!(error, ManifestError::Signature(_)), "{error}");
    publish_signed(&fake, Some(&catalog), Some(&app));
    assert!(fetch(&fake, &after_transition).is_ok(), "the app-update key alone is enough");
}

#[test]
fn a_manifest_no_signature_file_vouches_for_is_refused_and_none_at_all_is_a_fetch_error() {
    let (catalog, app, stranger) = (key(1), key(2), key(9));
    let pinned = trust_of(&[&app, &catalog]);
    let fake = Fake::default();
    publish_signed(&fake, Some(&stranger), Some(&stranger));
    assert!(matches!(fetch(&fake, &pinned).unwrap_err(), ManifestError::Signature(_)));
    // A valid file does not rescue a manifest whose bytes differ from what was signed.
    let fake = Fake::default();
    publish_signed(&fake, Some(&catalog), Some(&app));
    let url = manifest_url(&v("0.2.0"));
    fake.serve(&url, manifest_json("0.2.1").to_string().into_bytes());
    assert!(matches!(fetch(&fake, &pinned).unwrap_err(), ManifestError::Signature(_)));
    let fake = Fake::default();
    fake.serve(&url, manifest_json("0.2.0").to_string().into_bytes());
    assert!(matches!(fetch(&fake, &pinned).unwrap_err(), ManifestError::Fetch(_)));
}

// --- where the app runs -------------------------------------------------------------------------

#[cfg_attr(not(unix), allow(dead_code))]
pub(in crate::app) fn fake_app_layout(root: &Path, name: &str) -> PathBuf {
    let exe = root.join(name).join("Contents/MacOS/TableX");
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    std::fs::write(&exe, b"x").unwrap();
    exe
}

// Installing in place is macOS-only: directory_writable is false on Windows, so no Install is ever offered there.
#[cfg(unix)]
#[test]
fn the_bundle_is_found_from_the_executable_and_dev_runs_and_debug_builds_are_not_installable() {
    let scratch = Scratch::new();
    let exe = fake_app_layout(&scratch.0, "tablex.app");
    assert_eq!(locate_bundle(Some(&exe), false), Ok(Bundle { path: scratch.0.join("tablex.app") }));
    assert_eq!(locate_bundle(Some(&exe), true), Err(Unavailable::DebugBuild));
    assert_eq!(locate_bundle(Some(Path::new("/repo/target/debug/tablex-gpui")), false), Err(Unavailable::NotBundle));
    assert_eq!(locate_bundle(Some(&fake_app_layout(&scratch.0, "Folder")), false), Err(Unavailable::NotBundle));
    assert_eq!(locate_bundle(None, false), Err(Unavailable::NotBundle));
}

#[cfg(unix)]
#[test]
fn a_local_build_with_its_own_bundle_identifier_is_not_installable_and_says_so() {
    let scratch = Scratch::new();
    let exe = fake_app_layout(&scratch.0, "tablex.app");
    let found = |identifier: Option<&'static str>| locate_bundle_as(Some(&exe), false, |_| identifier.map(str::to_owned));
    assert_eq!(found(Some("org.tablex.TableX")), Ok(Bundle { path: scratch.0.join("tablex.app") }));
    assert_eq!(found(Some("org.tablex.TableX.dev")), Err(Unavailable::DevBundle));
    // An identifier that cannot be read is left to the checks of the install.
    assert_eq!(found(None), Ok(Bundle { path: scratch.0.join("tablex.app") }));
    let note = Unavailable::DevBundle.note().unwrap();
    assert!(note.contains("development build") && note.contains("release page"), "{note}");
}

#[cfg(unix)]
#[test]
fn a_folder_that_cannot_be_written_is_not_installable_and_says_so() {
    use std::os::unix::fs::PermissionsExt as _;
    let scratch = Scratch::new();
    let exe = fake_app_layout(&scratch.0, "tablex.app");
    std::fs::set_permissions(&scratch.0, std::fs::Permissions::from_mode(0o555)).unwrap();
    let result = locate_bundle(Some(&exe), false);
    // Root writes anywhere.
    if directory_writable(&scratch.0) {
        return;
    }
    assert_eq!(result, Err(Unavailable::NotWritable(scratch.0.clone())));
    let note = result.unwrap_err().note().unwrap();
    assert!(note.contains("not writable") && note.contains(scratch.0.to_str().unwrap()), "{note}");
}

#[test]
fn a_disk_image_or_a_translocated_launch_is_told_to_move_the_app() {
    for folder in ["/Volumes/TableX", "/private/var/folders/x/AppTranslocation/ABC/d"] {
        let note = Unavailable::NotWritable(PathBuf::from(folder)).note().unwrap();
        assert_eq!(note, "Move tablex to Applications to update it.", "{folder}");
    }
    let note = Unavailable::NotWritable(PathBuf::from("/Applications")).note().unwrap();
    assert!(note.contains("/Applications") && note.contains("not writable"), "{note}");
}

// Installing in place is macOS-only: directory_writable is false on Windows, so no Install is ever offered there.
#[cfg(unix)]
#[test]
fn the_plan_is_install_only_with_a_verified_manifest_and_a_bundle_and_download_otherwise() {
    let scratch = Scratch::new();
    let exe = fake_app_layout(&scratch.0, "tablex.app");
    let fake = Fake::default();
    let trust_key = trust(&key(1));
    let plan = |fake: &Fake, trust: Option<&ManifestTrust>, exe: Option<&Path>, debug: bool| {
        plan(fake, trust, exe, debug, &v("0.2.0"), "0.1.4", AARCH64)
    };

    // No manifest published: Download, with the reason for the log only.
    match plan(&fake, Some(&trust_key), Some(&exe), false) {
        Plan::Download { note: None, problem: Some(problem) } => assert!(problem.contains("not available"), "{problem}"),
        other => panic!("{other:?}"),
    }
    // Signed by another key: Download.
    fake.publish(&key(2), &manifest_json("0.2.0"));
    assert!(matches!(plan(&fake, Some(&trust_key), Some(&exe), false), Plan::Download { problem: Some(_), .. }));
    // A build that cannot verify anything: Download.
    assert!(matches!(plan(&fake, None, Some(&exe), false), Plan::Download { problem: Some(_), .. }));

    fake.publish(&key(1), &manifest_json("0.2.0"));
    match plan(&fake, Some(&trust_key), Some(&exe), false) {
        Plan::Install { artifact, bundle } => {
            assert_eq!(artifact.size, 1234);
            assert_eq!(bundle.path, scratch.0.join("tablex.app"));
        }
        other => panic!("{other:?}"),
    }

    // A debug build or a run outside a bundle never asks the network and offers Download.
    let asked = fake.asked();
    for (exe, debug) in [(Some(exe.as_path()), true), (None, false), (Some(Path::new("/repo/target/release/tablex-gpui")), false)] {
        assert_eq!(plan(&fake, Some(&trust_key), exe, debug), Plan::Download { note: None, problem: None });
    }
    assert_eq!(fake.asked(), asked);
}

// --- the unpacked bundle -------------------------------------------------------------------------

/// A thin or universal Mach-O header.
fn macho(cpus: &[u32], universal: bool) -> Vec<u8> {
    let mut bytes = Vec::new();
    if universal {
        bytes.extend_from_slice(&0xCAFE_BABE_u32.to_be_bytes());
        bytes.extend_from_slice(&(cpus.len() as u32).to_be_bytes());
        for cpu in cpus {
            bytes.extend_from_slice(&cpu.to_be_bytes());
            bytes.extend_from_slice(&[0; 16]);
        }
    } else {
        bytes.extend_from_slice(&0xFEED_FACF_u32.to_le_bytes());
        bytes.extend_from_slice(&cpus[0].to_le_bytes());
        bytes.extend_from_slice(&[0; 24]);
    }
    bytes
}

#[test]
fn the_executable_must_have_a_slice_for_this_cpu() {
    let scratch = Scratch::new();
    let (arm, intel) = (0x0100_000C, 0x0100_0007);
    let check = |name: &str, bytes: Vec<u8>, target: &str| {
        let path = scratch.0.join(name);
        std::fs::write(&path, bytes).unwrap();
        executable_runs_on(&path, target)
    };
    assert!(check("thin-arm", macho(&[arm], false), AARCH64).unwrap());
    assert!(!check("thin-arm2", macho(&[arm], false), X86_64).unwrap());
    assert!(!check("thin-intel", macho(&[intel], false), AARCH64).unwrap());
    assert!(check("fat", macho(&[intel, arm], true), AARCH64).unwrap());
    assert!(check("fat2", macho(&[intel, arm], true), X86_64).unwrap());
    assert!(!check("fat-intel", macho(&[intel], true), AARCH64).unwrap());
    assert!(check("script", b"#!/bin/sh\n".to_vec(), AARCH64).is_err());
    assert!(!check("other", macho(&[arm], false), "aarch64-unknown-linux-gnu").unwrap());
}

/// A bundle with the identifier, version and a copy of a real (universal) executable, ad-hoc signed
/// as `bundle-macos.sh` does.
#[cfg(target_os = "macos")]
pub(in crate::app) fn make_bundle(root: &Path, name: &str, identifier: &str, version: &str) -> PathBuf {
    let app = root.join(name);
    let macos = app.join("Contents/MacOS");
    std::fs::create_dir_all(&macos).unwrap();
    std::fs::copy("/usr/bin/true", macos.join("TableX")).unwrap();
    std::fs::write(
        app.join("Contents/Info.plist"),
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>{identifier}</string>
<key>CFBundleExecutable</key><string>TableX</string>
<key>CFBundleShortVersionString</key><string>{version}</string>
</dict></plist>
"#
        ),
    )
    .unwrap();
    let signed = Command::new(CODESIGN).args(["--force", "--deep", "--sign", "-"]).arg(&app).output().unwrap();
    assert!(signed.status.success(), "{}", String::from_utf8_lossy(&signed.stderr));
    app
}

#[cfg(target_os = "macos")]
pub(in crate::app) fn zip_of(app: &Path, zip: &Path) {
    let status = Command::new(DITTO).args(["-c", "-k", "--keepParent"]).arg(app).arg(zip).status().unwrap();
    assert!(status.success());
}

#[cfg(target_os = "macos")]
pub(in crate::app) fn running(root: &Path) -> Bundle {
    Bundle { path: make_bundle(root, "tablex.app", "org.tablex.TableX", "0.1.4") }
}

#[cfg(target_os = "macos")]
#[test]
fn a_bundle_of_this_app_at_the_manifest_version_verifies() {
    let scratch = Scratch::new();
    let running = running(&scratch.0);
    let other = scratch.0.join("new");
    let new = make_bundle(&other, "tablex.app", "org.tablex.TableX", "0.2.0");
    verify_bundle(&new, &running, &v("0.2.0"), AARCH64).unwrap();
    verify_bundle(&new, &running, &v("0.2.0"), X86_64).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn a_bundle_with_another_identifier_or_version_or_cpu_or_a_broken_signature_is_refused() {
    let scratch = Scratch::new();
    let running = running(&scratch.0);
    let dir = |name: &str| scratch.0.join(name);
    let message = |result: Result<(), InstallError>| match result.unwrap_err() {
        InstallError::Bundle(message) => message,
        other => panic!("{other}"),
    };

    let wrong_id = make_bundle(&dir("a"), "tablex.app", "com.example.Other", "0.2.0");
    let text = message(verify_bundle(&wrong_id, &running, &v("0.2.0"), AARCH64));
    assert!(text.contains("com.example.Other") && text.contains("org.tablex.TableX"), "{text}");

    let wrong_version = make_bundle(&dir("b"), "tablex.app", "org.tablex.TableX", "0.9.0");
    let text = message(verify_bundle(&wrong_version, &running, &v("0.2.0"), AARCH64));
    assert!(text.contains("0.9.0") && text.contains("0.2.0"), "{text}");

    let wrong_cpu = make_bundle(&dir("c"), "tablex.app", "org.tablex.TableX", "0.2.0");
    std::fs::write(wrong_cpu.join("Contents/MacOS/TableX"), macho(&[0x0100_0007], false)).unwrap();
    let text = message(verify_bundle(&wrong_cpu, &running, &v("0.2.0"), AARCH64));
    assert!(text.contains("not built for"), "{text}");

    // Changed after it was signed.
    let tampered = make_bundle(&dir("d"), "tablex.app", "org.tablex.TableX", "0.2.0");
    std::fs::write(tampered.join("Contents/Resources-extra"), b"added").unwrap();
    let text = message(verify_bundle(&tampered, &running, &v("0.2.0"), AARCH64));
    assert!(text.contains("code signature"), "{text}");
}

#[cfg(target_os = "macos")]
#[test]
fn a_download_is_checked_unpacked_and_verified_beside_the_running_bundle() {
    let scratch = Scratch::new();
    let running = running(&scratch.0);
    let packed = scratch.0.join("packed");
    let new = make_bundle(&packed, "tablex.app", "org.tablex.TableX", "0.2.0");
    let zip = scratch.0.join("release.zip");
    zip_of(&new, &zip);
    let bytes = std::fs::read(&zip).unwrap();
    let artifact = Artifact { url: URL.into(), size: bytes.len() as u64, sha256: hex::encode(sha2::Sha256::digest(&bytes)) };
    let fake = Fake::default();
    fake.serve(URL, bytes.clone());
    let downloads = scratch.0.join("downloads");
    let (cancel, progress) = (Arc::new(AtomicBool::new(false)), Progress::default());

    // The download only downloads: the checked zip waits in the updates folder, nothing is unpacked.
    let before_download = std::fs::read_dir(&scratch.0).unwrap().count();
    let file = download_update(&fake, &artifact, &v("0.2.0"), &downloads, &cancel, &progress).unwrap();
    assert_eq!(file, downloads.join("tablex-0.2.0.zip"));
    assert_eq!(std::fs::read_dir(&downloads).unwrap().count(), 1, "the zip, and no partial file");
    assert_eq!(std::fs::read_dir(&scratch.0).unwrap().count(), before_download + 1, "only the downloads folder is new: nothing was unpacked");
    assert!((progress.fraction() - 1.0).abs() < f32::EPSILON);
    assert_eq!(downloaded_update(&downloads, &artifact, &v("0.2.0")), Some(file.clone()), "a later launch finds it again");

    let staged = stage_downloaded(&file, &artifact, &running, &v("0.2.0"), AARCH64, &progress).unwrap();
    assert_eq!(staged.bundle.parent().unwrap(), staged.staging_dir);
    assert_eq!(staged.staging_dir.parent().unwrap(), scratch.0, "next to the running bundle: one volume");
    assert!(staged.bundle.join("Contents/Info.plist").is_file());
    assert!(file.is_file(), "the zip stays until the swap has happened");
    assert_eq!(progress.stage(), Stage::Installing);

    // The same file offered as a different version is not installed, and nothing is left behind.
    let before = std::fs::read_dir(&scratch.0).unwrap().count();
    let error = stage_downloaded(&file, &artifact, &running, &v("0.3.0"), AARCH64, &progress).unwrap_err();
    assert!(matches!(error, InstallError::Bundle(_)), "{error}");
    assert_eq!(std::fs::read_dir(&scratch.0).unwrap().count(), before, "the staging directory is removed");

    // The zip changed on disk after the download: refused before anything is unpacked, and removed.
    std::fs::write(&file, b"changed").unwrap();
    let error = stage_downloaded(&file, &artifact, &running, &v("0.2.0"), AARCH64, &progress).unwrap_err();
    assert!(matches!(error, InstallError::Checksum(_)), "{error}");
    assert!(!file.exists());
}

#[cfg(target_os = "macos")]
#[test]
fn an_archive_without_exactly_one_app_is_refused() {
    let scratch = Scratch::new();
    let running = running(&scratch.0);
    let empty = scratch.0.join("empty");
    std::fs::create_dir_all(empty.join("docs")).unwrap();
    std::fs::write(empty.join("docs/readme"), b"x").unwrap();
    let zip = scratch.0.join("none.zip");
    zip_of(&empty.join("docs"), &zip);
    let error = stage(&zip, &running, &v("0.2.0"), AARCH64).unwrap_err();
    assert!(matches!(error, InstallError::Bundle(_)), "{error}");
    let error = stage(&scratch.0.join("missing.zip"), &running, &v("0.2.0"), AARCH64).unwrap_err();
    assert!(matches!(error, InstallError::Unpack(_)), "{error}");
}

// --- download checks --------------------------------------------------------------------------

#[test]
fn a_download_that_is_not_the_signed_file_is_refused_and_removed() {
    let scratch = Scratch::new();
    let body = b"the update".to_vec();
    let artifact = Artifact { url: URL.into(), size: body.len() as u64, sha256: hex::encode(sha2::Sha256::digest(&body)) };
    let downloads = scratch.0.join("downloads");
    let run = |served: Vec<u8>, cancel: bool| {
        let fake = Fake::default();
        fake.serve(URL, served);
        let (cancel, progress) = (Arc::new(AtomicBool::new(cancel)), Progress::default());
        download_update(&fake, &artifact, &v("0.2.0"), &downloads, &cancel, &progress)
    };

    // Same size, other bytes: the SHA-256 differs.
    let error = run(b"the UPDATE".to_vec(), false).unwrap_err();
    assert!(matches!(error, InstallError::Checksum(_)), "{error}");
    // Other size: the size cap of the download itself.
    let error = run(b"a longer update".to_vec(), false).unwrap_err();
    assert!(matches!(error, InstallError::Download(_)), "{error}");
    let error = run(b"short".to_vec(), false).unwrap_err();
    assert!(matches!(error, InstallError::Download(_)), "{error}");
    // Nothing is served.
    let error = download_update(
        &Fake::default(),
        &artifact,
        &v("0.2.0"),
        &downloads,
        &Arc::new(AtomicBool::new(false)),
        &Progress::default(),
    )
    .unwrap_err();
    assert!(matches!(error, InstallError::Download(_)), "{error}");
    // Cancelled.
    let error = run(body, true).unwrap_err();
    assert!(matches!(error, InstallError::Cancelled), "{error}");

    assert_eq!(std::fs::read_dir(&downloads).unwrap().count(), 0, "no partial or refused file stays");
    assert_eq!(std::fs::read_dir(&scratch.0).unwrap().count(), 1, "only the downloads folder: nothing was unpacked");
}

// --- the swap -----------------------------------------------------------------------------------

/// `tablex.app` holding `old` and a staged bundle holding `new`, in one folder.
fn swap_fixture(root: &Path) -> (Bundle, Staged) {
    let bundle = Bundle { path: root.join("tablex.app") };
    std::fs::create_dir_all(&bundle.path).unwrap();
    std::fs::write(bundle.path.join("version"), "old").unwrap();
    let staging_dir = root.join(format!("{STAGING_PREFIX}1"));
    std::fs::create_dir_all(staging_dir.join("tablex.app")).unwrap();
    std::fs::write(staging_dir.join("tablex.app/version"), "new").unwrap();
    (bundle, Staged { bundle: staging_dir.join("tablex.app"), staging_dir })
}

fn version_of(app: &Path) -> String {
    std::fs::read_to_string(app.join("version")).unwrap()
}

fn real_rename(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::rename(from, to)
}

#[test]
fn the_swap_moves_the_running_bundle_aside_and_the_new_one_into_place() {
    let scratch = Scratch::new();
    let (bundle, staged) = swap_fixture(&scratch.0);
    let backup = swap(&bundle, &staged, "0.1.4", &real_rename).unwrap();
    assert_eq!(backup, scratch.0.join("tablex.app.old-0.1.4"));
    assert_eq!(version_of(&bundle.path), "new");
    assert_eq!(version_of(&backup), "old");
    assert!(!staged.staging_dir.exists());
}

#[test]
fn a_bundle_with_another_name_is_swapped_and_backed_up_under_its_own_name() {
    // An older install may have called its app TableX.app.
    let scratch = Scratch::new();
    let bundle = Bundle { path: scratch.0.join("TableX.app") };
    std::fs::create_dir_all(&bundle.path).unwrap();
    std::fs::write(bundle.path.join("version"), "old").unwrap();
    let staging_dir = scratch.0.join(format!("{STAGING_PREFIX}1"));
    std::fs::create_dir_all(staging_dir.join("tablex.app")).unwrap();
    std::fs::write(staging_dir.join("tablex.app/version"), "new").unwrap();
    let staged = Staged { bundle: staging_dir.join("tablex.app"), staging_dir };
    let backup = swap(&bundle, &staged, "0.1.4", &real_rename).unwrap();
    assert_eq!(backup, scratch.0.join("TableX.app.old-0.1.4"));
    assert_eq!(version_of(&bundle.path), "new", "the new one is at the old name");
    assert_eq!(version_of(&backup), "old");
}

#[test]
fn a_stale_backup_of_the_same_version_does_not_block_the_swap() {
    let scratch = Scratch::new();
    let (bundle, staged) = swap_fixture(&scratch.0);
    let stale = scratch.0.join("tablex.app.old-0.1.4");
    std::fs::create_dir_all(stale.join("deep")).unwrap();
    swap(&bundle, &staged, "0.1.4", &real_rename).unwrap();
    assert_eq!(version_of(&stale), "old");
}

#[cfg(target_os = "macos")]
#[test]
fn the_swap_exchanges_the_bundles_in_one_step_on_macos() {
    let scratch = Scratch::new();
    let (bundle, staged) = swap_fixture(&scratch.0);
    let backup = swap_with(&bundle, &staged, "0.1.4", &real_rename, Some(exchange_paths)).unwrap();
    assert_eq!(version_of(&bundle.path), "new");
    assert_eq!(version_of(&backup), "old");
    assert!(!staged.staging_dir.exists());
    // The exchange itself leaves no moment without an app at either path.
    let (a, b) = (scratch.0.join("a"), scratch.0.join("b"));
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    std::fs::write(a.join("version"), "a").unwrap();
    std::fs::write(b.join("version"), "b").unwrap();
    exchange_paths(&a, &b).unwrap();
    assert_eq!((version_of(&a), version_of(&b)), ("b".into(), "a".into()));
}

#[test]
fn an_exchange_that_fails_falls_back_to_the_two_renames() {
    let scratch = Scratch::new();
    let (bundle, staged) = swap_fixture(&scratch.0);
    let unsupported: fn(&Path, &Path) -> io::Result<()> = |_, _| Err(io::Error::other("not supported"));
    let backup = swap_with(&bundle, &staged, "0.1.4", &real_rename, Some(unsupported)).unwrap();
    assert_eq!(version_of(&bundle.path), "new");
    assert_eq!(version_of(&backup), "old");
}

#[test]
fn a_failure_to_move_the_old_bundle_aside_after_an_exchange_puts_it_back() {
    let scratch = Scratch::new();
    let (bundle, staged) = swap_fixture(&scratch.0);
    // The "exchange" is a real swap of the two folders' contents by renames through a temp name.
    let trade: fn(&Path, &Path) -> io::Result<()> = |a, b| {
        let tmp = a.with_extension("trade");
        std::fs::rename(a, &tmp)?;
        std::fs::rename(b, a)?;
        std::fs::rename(&tmp, b)
    };
    let failing = |_: &Path, _: &Path| Err(io::Error::other("disk on fire"));
    let error = swap_with(&bundle, &staged, "0.1.4", &failing, Some(trade)).unwrap_err();
    assert!(error.to_string().contains("disk on fire"), "{error}");
    assert_eq!(version_of(&bundle.path), "old", "the running app is back in place");
}

#[test]
fn a_failure_to_move_the_new_bundle_in_puts_the_old_one_back() {
    let scratch = Scratch::new();
    let (bundle, staged) = swap_fixture(&scratch.0);
    let calls = Mutex::new(0);
    let failing_second = |from: &Path, to: &Path| {
        let mut calls = calls.lock().unwrap();
        *calls += 1;
        if *calls == 2 {
            return Err(io::Error::other("disk on fire"));
        }
        std::fs::rename(from, to)
    };
    let error = swap(&bundle, &staged, "0.1.4", &failing_second).unwrap_err();
    assert!(matches!(&error, InstallError::Swap(text) if text.contains("disk on fire")), "{error}");
    assert_eq!(*calls.lock().unwrap(), 3, "aside, in (failed), back");
    assert_eq!(version_of(&bundle.path), "old", "the running app is where it was");
    assert!(!scratch.0.join("tablex.app.old-0.1.4").exists());
    assert_eq!(version_of(&staged.bundle), "new", "the staged bundle is untouched");
}

#[test]
fn when_the_old_bundle_cannot_be_put_back_the_error_names_the_backup() {
    let scratch = Scratch::new();
    let (bundle, staged) = swap_fixture(&scratch.0);
    let calls = Mutex::new(0);
    let failing = |from: &Path, to: &Path| {
        let mut calls = calls.lock().unwrap();
        *calls += 1;
        if *calls >= 2 {
            return Err(io::Error::other("nope"));
        }
        std::fs::rename(from, to)
    };
    let error = swap(&bundle, &staged, "0.1.4", &failing).unwrap_err().to_string();
    assert!(error.contains("could not be put back") && error.contains("tablex.app.old-0.1.4"), "{error}");
}

#[test]
fn a_failure_to_move_the_old_bundle_aside_changes_nothing() {
    let scratch = Scratch::new();
    let (bundle, staged) = swap_fixture(&scratch.0);
    let failing = |_: &Path, _: &Path| Err(io::Error::other("busy"));
    let error = swap(&bundle, &staged, "0.1.4", &failing).unwrap_err();
    assert!(matches!(error, InstallError::Swap(_)));
    assert_eq!(version_of(&bundle.path), "old");
    assert_eq!(version_of(&staged.bundle), "new");
}

// --- clean-up -----------------------------------------------------------------------------------

#[test]
fn a_launch_removes_old_leftovers_but_never_a_backup() {
    let scratch = Scratch::new();
    let bundle = Bundle { path: scratch.0.join("tablex.app") };
    let downloads = scratch.0.join("updates");
    for dir in ["tablex.app", "tablex.app.old-0.1.4", ".tablex-update-abc", ".TableX-update-old", "Other.app", "Other.app.old-1.0.0", "notes"] {
        std::fs::create_dir_all(scratch.0.join(dir)).unwrap();
    }
    std::fs::create_dir_all(&downloads).unwrap();
    // An unfinished download, a download of the running version and of an older one, and one of a newer one.
    // Names of earlier releases (`<version>-<uuid>`) read as prerelease versions: they are not finished downloads.
    // Capitalised names are earlier releases' (and a dev build's `TableX-<version>.zip`): not finished downloads either.
    let old_scheme = [
        "tablex-0.3.0-8f14e45f-ceea-4f2b-9d57-1c1a5b2f3d4e.zip",
        "tablex-0.3.0-8f14e45f-ceea-4f2b-9d57-1c1a5b2f3d4e-setup.exe",
        "TableX-0.5.0-8f14e45f-ceea-4f2b-9d57-1c1a5b2f3d4e.zip",
        "TableX-0.5.0.zip",
    ];
    for name in old_scheme.iter().copied().chain(["0.2.0-x.part", "tablex-0.1.9.zip", "tablex-0.2.0.zip", "tablex-0.1.0-setup.exe", "tablex-0.3.0.zip", "tablex-0.3.1-setup.exe", "tablex-0.4.0-rc.1.zip"]) {
        std::fs::write(downloads.join(name), b"x").unwrap();
    }
    let left = |name: &str| scratch.0.join(name).exists();
    let kept = |name: &str| downloads.join(name).exists();
    let hour = Duration::from_secs(3600);
    let current = v("0.2.0");

    // Just made: a staging directory and an unfinished download may belong to an install that runs. A
    // download of a version that is installed already goes at once; a newer one waits for its restart.
    let now = SystemTime::now();
    clean_up(&bundle, Some(&downloads), Some(&current), hour, now);
    assert!(left(".tablex-update-abc") && left(".TableX-update-old") && kept("0.2.0-x.part") && old_scheme.iter().all(|name| kept(name)), "too young to go");
    assert!(!kept("tablex-0.1.9.zip") && !kept("tablex-0.2.0.zip") && !kept("tablex-0.1.0-setup.exe"));
    assert!(kept("tablex-0.3.0.zip") && kept("tablex-0.3.1-setup.exe"));

    clean_up(&bundle, Some(&downloads), Some(&current), hour, now + 2 * hour);
    assert!(!left(".tablex-update-abc") && !left(".TableX-update-old") && !kept("0.2.0-x.part"), "old ones go");
    assert!(old_scheme.iter().all(|name| !kept(name)) && !kept("tablex-0.4.0-rc.1.zip"), "names that are not a finished download go by age");
    assert!(kept("tablex-0.3.0.zip") && kept("tablex-0.3.1-setup.exe"), "however old, a newer download is kept");
    // The backup is the way back until this version has started: the clean-up of a launch keeps it.
    assert!(left("tablex.app") && left("tablex.app.old-0.1.4") && left("Other.app") && left("Other.app.old-1.0.0") && left("notes"));
}

#[test]
fn only_a_newer_finished_download_counts_and_the_others_can_be_removed() {
    let scratch = Scratch::new();
    let downloads = scratch.0.join("updates");
    assert!(!has_newer_download(&downloads, &v("0.1.0")), "no folder, nothing waits");
    std::fs::create_dir_all(&downloads).unwrap();
    for name in ["tablex-0.1.9.zip", "tablex-0.2.0-x.zip", "0.3.0-x.part", "tablex-0.3.0-uuid-setup.exe", "notes.txt"] {
        std::fs::write(downloads.join(name), b"x").unwrap();
    }
    assert!(!has_newer_download(&downloads, &v("0.1.9")), "not newer, or not a finished download");
    std::fs::write(downloads.join("tablex-0.2.0-setup.exe"), b"x").unwrap();
    assert!(has_newer_download(&downloads, &v("0.1.9")));
    assert!(!has_newer_download(&downloads, &v("0.2.0")));

    // The release just found is 0.2.0: the other finished downloads go, the rest is left alone.
    remove_downloads_except(&downloads, Some(&v("0.2.0")));
    let left = |name: &str| downloads.join(name).exists();
    assert!(left("tablex-0.2.0-setup.exe") && !left("tablex-0.1.9.zip"));
    assert!(left("tablex-0.2.0-x.zip") && left("0.3.0-x.part") && left("notes.txt"));
    remove_downloads_except(&downloads, None);
    assert!(!left("tablex-0.2.0-setup.exe"));
}

/// A bundle directory that has only an Info.plist with `identifier`.
#[cfg(target_os = "macos")]
fn plist_only_bundle(root: &Path, name: &str, identifier: &str) -> PathBuf {
    let app = root.join(name);
    std::fs::create_dir_all(app.join("Contents")).unwrap();
    std::fs::write(
        app.join("Contents/Info.plist"),
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>CFBundleIdentifier</key><string>{identifier}</string></dict></plist>
"#
        ),
    )
    .unwrap();
    app
}

#[cfg(target_os = "macos")]
#[test]
fn the_backup_stays_until_the_new_version_has_started_and_then_only_backups_of_this_app_go() {
    let scratch = Scratch::new();
    let root = &scratch.0;
    // The update: swap, then the new version's launch clean-up (which keeps the backup).
    let running = plist_only_bundle(root, "tablex.app", "org.tablex.TableX");
    std::fs::write(running.join("version"), "old").unwrap();
    let staging = root.join(format!("{STAGING_PREFIX}1"));
    plist_only_bundle(&staging, "tablex.app", "org.tablex.TableX");
    std::fs::write(staging.join("tablex.app/version"), "new").unwrap();
    let bundle = Bundle { path: running };
    let staged = Staged { bundle: staging.join("tablex.app"), staging_dir: staging };
    let backup = swap(&bundle, &staged, "0.1.4", &real_rename).unwrap();
    // An older backup, one of another app, one that is not a bundle, a file and a symlink of the same name.
    let older = plist_only_bundle(root, "tablex.app.old-0.1.3", "org.tablex.TableX");
    let other_app = plist_only_bundle(root, "tablex.app.old-0.0.1", "com.example.Other");
    let no_plist = root.join("tablex.app.old-notes");
    std::fs::create_dir_all(&no_plist).unwrap();
    std::fs::write(root.join("tablex.app.old-file"), b"x").unwrap();
    let elsewhere = plist_only_bundle(&root.join("elsewhere"), "Target.app", "org.tablex.TableX");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&elsewhere, root.join("tablex.app.old-link")).unwrap();
    let unrelated = plist_only_bundle(root, "Other.app.old-1.0.0", "org.tablex.TableX");
    std::fs::create_dir_all(root.join("notes")).unwrap();

    // Before the new version has started: the way back is intact.
    clean_up(&bundle, None, None, Duration::from_secs(3600), SystemTime::now() + Duration::from_secs(86_400));
    assert_eq!(version_of(&backup), "old");
    assert_eq!(version_of(&bundle.path), "new");
    std::fs::rename(&bundle.path, root.join("failed")).unwrap();
    std::fs::rename(&backup, &bundle.path).unwrap();
    assert_eq!(version_of(&bundle.path), "old", "a failed start can be rolled back to the backup");
    std::fs::rename(&bundle.path, &backup).unwrap();
    std::fs::rename(root.join("failed"), &bundle.path).unwrap();

    // The new version has started (the process that made the backup has exited: its marker names a dead pid).
    let mut child = Command::new("/usr/bin/true").spawn().unwrap();
    std::fs::write(backup.join(BACKUP_MARKER), child.id().to_string()).unwrap();
    child.wait().unwrap();
    remove_backups(&bundle, &|| Some(Vec::new()));
    assert!(!backup.exists() && !older.exists(), "the backups of this app go");
    assert_eq!(version_of(&bundle.path), "new");
    assert!(other_app.exists() && no_plist.exists() && unrelated.exists(), "nothing else is touched");
    assert!(root.join("tablex.app.old-file").exists() && root.join("notes").exists());
    assert!(elsewhere.exists(), "a link is not followed");
    #[cfg(unix)]
    assert!(root.join("tablex.app.old-link").symlink_metadata().is_ok());
}

#[cfg(target_os = "macos")]
#[test]
fn a_backup_with_the_executable_of_a_live_process_stays_and_so_does_everything_when_the_list_fails() {
    let scratch = Scratch::new();
    let bundle = Bundle { path: plist_only_bundle(&scratch.0, "tablex.app", "org.tablex.TableX") };
    let running = plist_only_bundle(&scratch.0, "tablex.app.old-0.1.4", "org.tablex.TableX");
    let idle = plist_only_bundle(&scratch.0, "tablex.app.old-0.1.3", "org.tablex.TableX");
    let sibling = plist_only_bundle(&scratch.0, "tablex.app.old-0.1.4-extra", "org.tablex.TableX");

    // The list cannot be made: nothing is removed.
    remove_backups(&bundle, &|| None);
    assert!(running.exists() && idle.exists() && sibling.exists());

    // A process runs from `old-0.1.4` (another from the new bundle, another elsewhere).
    let listed = vec![
        bundle.path.join("Contents/MacOS/TableX"),
        running.join("Contents/MacOS/TableX"),
        PathBuf::from("/usr/bin/true"),
    ];
    remove_backups(&bundle, &|| Some(listed.clone()));
    assert!(running.exists(), "a live process runs from it");
    assert!(!idle.exists() && !sibling.exists(), "the others go (a longer name is not the same bundle)");

    // The process has exited: the next launch removes it.
    remove_backups(&bundle, &|| Some(Vec::new()));
    assert!(!running.exists());
}

#[cfg(unix)]
#[test]
fn lsregister_is_killed_when_it_overruns_its_time() {
    use std::os::unix::fs::PermissionsExt as _;
    let scratch = Scratch::new();
    let pid_file = scratch.0.join("pid");
    let slow = scratch.0.join("slow-lsregister");
    std::fs::write(&slow, format!("#!/bin/sh\necho $$ > '{}'\nexec /bin/sleep 30\n", pid_file.display())).unwrap();
    std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).unwrap();
    let started = std::time::Instant::now();
    let error = register_with(&scratch.0, slow.to_str().unwrap(), Duration::from_millis(500)).unwrap_err();
    assert!(error.to_string().contains("timed out"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(10));
    let pid: u32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
    assert!(!process_alive(pid), "the child is killed and reaped");
}

#[cfg(all(target_os = "macos", unix))]
#[test]
fn a_backup_that_a_live_process_runs_from_is_never_removed() {
    let scratch = Scratch::new();
    let bundle = Bundle { path: plist_only_bundle(&scratch.0, "tablex.app", "org.tablex.TableX") };
    let live = plist_only_bundle(&scratch.0, "tablex.app.old-0.1.4", "org.tablex.TableX");
    let dead = plist_only_bundle(&scratch.0, "tablex.app.old-0.1.3", "org.tablex.TableX");
    std::fs::write(live.join(BACKUP_MARKER), std::process::id().to_string()).unwrap();
    // The pid of a process that has exited.
    let mut child = Command::new("/usr/bin/true").spawn().unwrap();
    let gone = child.id();
    child.wait().unwrap();
    std::fs::write(dead.join(BACKUP_MARKER), gone.to_string()).unwrap();

    remove_backups(&bundle, &|| Some(Vec::new()));
    assert!(live.exists(), "this process runs from it");
    assert!(!dead.exists());
}

#[test]
fn the_swap_leaves_a_marker_naming_the_process_that_runs_from_the_backup() {
    let scratch = Scratch::new();
    let (bundle, staged) = swap_fixture(&scratch.0);
    let backup = swap(&bundle, &staged, "0.1.4", &real_rename).unwrap();
    let pid = std::fs::read_to_string(backup.join(BACKUP_MARKER)).unwrap();
    assert_eq!(pid, std::process::id().to_string());
    assert!(!bundle.path.join(BACKUP_MARKER).exists(), "not in the new bundle");
}

#[cfg(unix)]
#[test]
fn the_swap_does_not_replace_a_backup_that_a_live_process_runs_from() {
    let scratch = Scratch::new();
    let (bundle, staged) = swap_fixture(&scratch.0);
    let backup = scratch.0.join("tablex.app.old-0.1.4");
    std::fs::create_dir_all(&backup).unwrap();
    std::fs::write(backup.join(BACKUP_MARKER), std::process::id().to_string()).unwrap();
    let error = swap(&bundle, &staged, "0.1.4", &real_rename).unwrap_err();
    assert!(matches!(&error, InstallError::Swap(text) if text.contains("still running")), "{error}");
    assert!(backup.join(BACKUP_MARKER).exists());
    assert_eq!(version_of(&bundle.path), "old");
}

#[test]
fn the_last_step_swaps_unless_cancelled_and_never_leaves_the_staging_directory_behind() {
    let scratch = Scratch::new();
    let (bundle, staged) = swap_fixture(&scratch.0);
    let staging = staged.staging_dir.clone();
    let error = install_staged(&bundle, staged, "0.1.4", &AtomicBool::new(true), &|_| panic!("nothing was installed")).unwrap_err();
    assert!(matches!(error, InstallError::Cancelled));
    assert!(!staging.exists(), "a cancelled install removes what it unpacked");
    assert_eq!(version_of(&bundle.path), "old");

    let (_, staged) = swap_fixture(&scratch.0);
    let refreshed = std::cell::RefCell::new(Vec::new());
    install_staged(&bundle, staged, "0.1.4", &AtomicBool::new(false), &|path| {
        // The new bundle is in place when the refresh runs.
        refreshed.borrow_mut().push((path.to_owned(), version_of(path)));
    })
    .unwrap();
    assert_eq!(version_of(&bundle.path), "new");
    assert_eq!(*refreshed.borrow(), [(bundle.path.clone(), "new".to_owned())], "refreshed once, after the swap");

    // A failing swap (the backup name is taken by a backup a live process runs from): the staging
    // directory still goes.
    let (_, staged) = swap_fixture(&scratch.0);
    let staging = staged.staging_dir.clone();
    std::fs::create_dir_all(scratch.0.join("tablex.app.old-9.9.9")).unwrap();
    std::fs::write(scratch.0.join("tablex.app.old-9.9.9").join(BACKUP_MARKER), std::process::id().to_string()).unwrap();
    let error = install_staged(&bundle, staged, "9.9.9", &AtomicBool::new(false), &|_| panic!("the swap failed")).unwrap_err();
    assert!(matches!(error, InstallError::Swap(_)), "{error}");
    assert!(!staging.exists());
}

// --- the icon refresh -----------------------------------------------------------------------------

// The icon refresh is macOS-only (LaunchServices); a directory cannot be opened for its mtime on Windows.
#[cfg(unix)]
#[test]
fn touching_a_bundle_moves_its_modification_time_to_now() {
    let scratch = Scratch::new();
    let app = scratch.0.join("tablex.app");
    std::fs::create_dir_all(&app).unwrap();
    let long_ago = SystemTime::now() - Duration::from_secs(30 * 86_400);
    std::fs::File::open(&app).unwrap().set_modified(long_ago).unwrap();
    touch(&app).unwrap();
    let modified = std::fs::metadata(&app).unwrap().modified().unwrap();
    assert!(modified.duration_since(long_ago).unwrap() > Duration::from_secs(29 * 86_400));
    assert!(SystemTime::now().duration_since(modified).unwrap_or_default() < Duration::from_secs(60));
}

#[cfg(unix)]
#[test]
fn the_refresh_touches_the_bundle_and_registers_it_with_lsregister_and_survives_its_failure() {
    use std::os::unix::fs::PermissionsExt as _;
    let scratch = Scratch::new();
    let app = scratch.0.join("Some App.app");
    std::fs::create_dir_all(&app).unwrap();
    let long_ago = SystemTime::now() - Duration::from_secs(86_400);
    std::fs::File::open(&app).unwrap().set_modified(long_ago).unwrap();
    // Stands in for `lsregister`: records its arguments.
    let record = scratch.0.join("registered");
    let fake = scratch.0.join("fake-lsregister");
    std::fs::write(&fake, format!("#!/bin/sh\necho \"$@\" > '{}'\n", record.display())).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

    refresh_with(&app, fake.to_str().unwrap());
    assert_eq!(std::fs::read_to_string(&record).unwrap().trim(), format!("-f {}", app.display()));
    assert!(std::fs::metadata(&app).unwrap().modified().unwrap() > long_ago + Duration::from_secs(3600));

    // A missing or failing lsregister, or a missing bundle, is no error to the caller.
    refresh_with(&app, "/nonexistent/lsregister");
    refresh_with(&app, "/usr/bin/false");
    refresh_with(&scratch.0.join("gone.app"), fake.to_str().unwrap());
}

// --- the restart ----------------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn the_relaunch_waits_for_the_process_to_exit_then_opens_the_bundle() {
    use std::os::unix::fs::PermissionsExt as _;
    let scratch = Scratch::new();
    let marker = scratch.0.join("opened");
    // Stands in for `/usr/bin/open`: records its arguments (`printf`, since `echo -n` is a flag in
    // some `sh`s).
    let open = scratch.0.join("fake-open");
    std::fs::write(&open, format!("#!/bin/sh\nprintf '%s %s\\n' \"$@\" > '{}'\n", marker.display())).unwrap();
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
    // A process that is still alive for a moment.
    let mut sleeper = Command::new("/bin/sleep").arg("1").spawn().unwrap();
    relaunch_with(Path::new("/tmp/Some App.app"), sleeper.id(), open.to_str().unwrap()).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(!marker.exists(), "not while the old process is alive");
    sleeper.wait().unwrap();
    for _ in 0..100 {
        if marker.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), "-n /tmp/Some App.app");
}

// --- Windows: the installer ------------------------------------------------------------------------

const WIN_X64: &str = "x86_64-pc-windows-msvc";
const WIN_ARM64: &str = "aarch64-pc-windows-msvc";
const SETUP_X64: &str = "https://github.com/tablex-org/tablex/releases/download/v0.2.0/tablex-0.2.0-windows-x86_64-setup.exe";
const SETUP_ARM64: &str = "https://github.com/tablex-org/tablex/releases/download/v0.2.0/tablex-0.2.0-windows-aarch64-setup.exe";

#[test]
fn the_target_is_chosen_by_the_os_and_the_cpu() {
    for (os, arch, target) in [
        ("macos", "aarch64", AARCH64),
        ("macos", "x86_64", X86_64),
        ("windows", "x86_64", WIN_X64),
        ("windows", "aarch64", WIN_ARM64),
        ("linux", "x86_64", ""),
        ("linux", "aarch64", ""),
        ("windows", "x86", ""),
    ] {
        assert_eq!(target_for(os, arch), target, "{os} {arch}");
    }
    assert_eq!(current_target(), target_for(std::env::consts::OS, std::env::consts::ARCH));
}

#[test]
fn the_signed_manifest_gives_the_setup_of_this_cpu_and_nothing_for_a_release_without_one() {
    let mut json = manifest_json("0.2.0");
    json["artifacts"].as_array_mut().unwrap().extend([
        serde_json::json!({"target": WIN_X64, "url": SETUP_X64, "size": 11, "sha256": SHA}),
        serde_json::json!({"target": WIN_ARM64, "url": SETUP_ARM64, "size": 12, "sha256": SHA}),
    ]);
    let x64 = verify(&key(1), &json, "0.2.0", "0.1.4", WIN_X64).unwrap();
    assert_eq!((x64.url.as_str(), x64.size), (SETUP_X64, 11));
    let arm = verify(&key(1), &json, "0.2.0", "0.1.4", WIN_ARM64).unwrap();
    assert_eq!((arm.url.as_str(), arm.size), (SETUP_ARM64, 12));
    // A release made before Windows was in the manifest: no artifact, so the plan is Download.
    let error = verify(&key(1), &manifest_json("0.2.0"), "0.2.0", "0.1.4", WIN_X64).unwrap_err();
    assert_eq!(error, ManifestError::NoArtifact(WIN_X64.into()));
}

#[test]
fn only_a_copy_the_installer_put_there_is_updated_in_place() {
    let scratch = Scratch::new();
    let installed = scratch.0.join("Programs").join("tablex");
    std::fs::create_dir_all(&installed).unwrap();
    let exe = installed.join("tablex.exe");
    std::fs::write(&exe, b"x").unwrap();
    // The portable zip: no uninstaller beside the program.
    assert_eq!(locate_installed(Some(&exe)), Err(Unavailable::Portable));
    assert_eq!(locate_installed(None), Err(Unavailable::Portable));
    assert_eq!(locate_installed(Some(Path::new("tablex.exe"))), Err(Unavailable::Portable));
    // A folder named unins000.exe is not the uninstaller.
    std::fs::create_dir(installed.join("unins000.exe")).unwrap();
    assert_eq!(locate_installed(Some(&exe)), Err(Unavailable::Portable));
    std::fs::remove_dir(installed.join("unins000.exe")).unwrap();
    std::fs::write(installed.join("unins000.exe"), b"x").unwrap();
    assert_eq!(locate_installed(Some(&exe)), Ok(Bundle { path: installed }));

    let note = Unavailable::Portable.note().unwrap();
    assert!(note.contains("portable"), "{note}");
}

fn setup_fixture(body: &[u8]) -> (Artifact, Fake) {
    let artifact = Artifact { url: SETUP_X64.into(), size: body.len() as u64, sha256: hex::encode(sha2::Sha256::digest(body)) };
    (artifact, Fake::default())
}

#[test]
fn a_verified_setup_is_returned_and_a_tampered_one_never_is() {
    let scratch = Scratch::new();
    let downloads = scratch.0.join("downloads");
    let body = b"MZ the real setup".to_vec();
    let (artifact, fake) = setup_fixture(&body);
    let run = |served: Vec<u8>, cancelled: bool| {
        fake.serve(SETUP_X64, served);
        download_update(&fake, &artifact, &v("0.2.0"), &downloads, &Arc::new(AtomicBool::new(cancelled)), &Progress::default())
    };

    let setup = run(body.clone(), false).unwrap();
    assert_eq!(std::fs::read(&setup).unwrap(), body);
    assert_eq!(setup, downloads.join("tablex-0.2.0-setup.exe"));
    // A newer download replaces it.
    let newer = download_update(&fake, &artifact, &v("0.2.1"), &downloads, &Arc::new(AtomicBool::new(false)), &Progress::default()).unwrap();
    assert!(!setup.exists() && newer.is_file());
    std::fs::remove_file(&newer).unwrap();

    // Same size, other bytes: refused on the SHA-256, and the file is gone.
    let mut tampered = body.clone();
    tampered[3] ^= 1;
    let error = run(tampered, false).unwrap_err();
    assert!(matches!(error, InstallError::Checksum(_)), "{error}");
    // Another size, nothing served, cancelled: no file either.
    assert!(matches!(run(b"short".to_vec(), false).unwrap_err(), InstallError::Download(_)));
    assert!(matches!(download_update(&Fake::default(), &artifact, &v("0.2.0"), &downloads, &Arc::new(AtomicBool::new(false)), &Progress::default()), Err(InstallError::Download(_))));
    assert!(matches!(run(body, true).unwrap_err(), InstallError::Cancelled));
    assert_eq!(std::fs::read_dir(&downloads).unwrap().count(), 0, "no refused or partial setup stays");
}

#[test]
fn the_installer_runs_silently_after_the_exit_with_the_paths_in_the_environment() {
    let setup = Path::new(r"C:\Users\O'Brien\AppData\Roaming\tablex\updates\tablex-0.2.0-1-setup.exe");
    let app = Path::new(r"C:\Users\O'Brien\AppData\Local\Programs\tablex\tablex.exe");
    let command = installer_command(setup, SHA, 4242, app);
    let program = command.get_program().to_string_lossy();
    assert!(program.ends_with(r"WindowsPowerShell\v1.0\powershell.exe"), "{program}");
    let args: Vec<String> = command.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect();
    assert_eq!(args[..5], ["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command"]);
    assert_eq!(args.len(), 6);
    let script = &args[5];
    // The installer's command line: silent, no machine restart, the running tablex closed, relaunch asked for.
    for flag in ["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/CLOSEAPPLICATIONS", "/RELAUNCH=1"] {
        assert!(script.contains(&format!("'{flag}'")), "{flag} in {script}");
    }
    // It waits for the exit of this process before the installer starts, and drops the setup afterwards.
    let wait = script.find("Wait-Process -Id $p").unwrap();
    assert!(wait < script.find("Start-Process").unwrap());
    // It waits for the installer process only: `Start-Process -Wait` would also wait for the relaunched tablex.
    assert!(script.contains("-PassThru;$i.WaitForExit()") && !script.contains("-Wait"));
    assert!(script.contains("Remove-Item -LiteralPath $s"));
    // No path or pid in the script text: they cannot change what it does.
    assert!(!script.contains("O'Brien") && !script.contains("4242") && !script.contains(SHA));
    // The environment is cleared before anything runs, the app's path included.
    assert!(script.find("Remove-Item Env:").unwrap() < wait && script.contains("Env:TABLEX_UPDATE_APP"));
    // tablex starts again from every way the update can fail: the wait times out, the hash differs,
    // the installer cannot start or exits with a code other than 0. A success leaves that to the installer.
    let relaunch = "Start-Process -FilePath $a";
    assert_eq!(script.matches(relaunch).count(), 3, "{script}");
    let first = script.find(relaunch).unwrap();
    let hash = script.find("Get-FileHash").unwrap();
    let setup_run = script.find("Start-Process -FilePath $s").unwrap();
    let last = script.rfind(relaunch).unwrap();
    // After the wait times out; after the hash differs, before the setup starts; after the setup failed.
    let mismatch = hash + script[hash..].find(relaunch).unwrap();
    assert!(wait < first && first < hash && mismatch < setup_run);
    assert!(script.contains("$ok=($i.ExitCode -eq 0)") && script.contains("catch { }"), "{script}");
    assert!(script.find("$i.WaitForExit()").unwrap() < last && script.contains("if (-not $ok) { Start-Process -FilePath $a"), "{script}");
    // The file is hashed again by the script, after the wait and before the installer starts.
    let check = script.find("Get-FileHash").unwrap();
    assert!(wait < check && check < script.find("Start-Process -FilePath $s").unwrap());
    let env: Vec<_> = command.get_envs().map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|v| v.to_owned()))).collect();
    assert!(env.contains(&("TABLEX_UPDATE_PID".into(), Some("4242".into()))), "{env:?}");
    assert!(env.contains(&("TABLEX_UPDATE_SETUP".into(), Some(setup.as_os_str().to_owned()))), "{env:?}");
    assert!(env.contains(&("TABLEX_UPDATE_SHA256".into(), Some(SHA.into()))), "{env:?}");
    assert!(env.contains(&("TABLEX_UPDATE_APP".into(), Some(app.as_os_str().to_owned()))), "{env:?}");
}

#[test]
fn powershell_comes_from_an_absolute_system_root_or_the_default_one() {
    let root = std::env::temp_dir();
    assert!(root.is_absolute());
    let path = powershell_in(Some(root.clone().into_os_string()));
    assert!(path.starts_with(&root), "{path:?}");
    assert!(path.to_string_lossy().ends_with(r"System32\WindowsPowerShell\v1.0\powershell.exe"), "{path:?}");
    // A relative or missing SystemRoot never resolves through the working folder or the PATH.
    for root in [None, Some(".".into()), Some("evil".into()), Some("".into())] {
        let path = powershell_in(root);
        assert!(path.starts_with(r"C:\Windows"), "{path:?}");
        assert!(path.to_string_lossy().ends_with("powershell.exe"), "{path:?}");
    }
}

#[test]
fn a_setup_changed_after_the_download_is_refused_and_removed_before_it_can_run() {
    let scratch = Scratch::new();
    let body = b"MZ the real setup".to_vec();
    let (artifact, _) = setup_fixture(&body);
    let file = scratch.0.join("tablex-0.2.0-setup.exe");

    std::fs::write(&file, &body).unwrap();
    recheck_setup(&file, &artifact).expect("the file as downloaded is accepted");
    assert!(file.exists());

    // Same size, one byte flipped (another program wrote to the file while the app was open).
    let mut flipped = body.clone();
    flipped[3] ^= 1;
    std::fs::write(&file, &flipped).unwrap();
    let error = recheck_setup(&file, &artifact).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
    assert!(!file.exists(), "a changed setup is removed");

    // Another size.
    std::fs::write(&file, [body.as_slice(), b"+"].concat()).unwrap();
    assert!(recheck_setup(&file, &artifact).is_err());
    assert!(!file.exists());

    // Gone: nothing to run either.
    assert!(recheck_setup(&file, &artifact).is_err());
}

/// The real spawn refuses the changed file before any process is started (Windows only: elsewhere the
/// relaunch is `open`, which must not run in a test).
#[cfg(windows)]
#[test]
fn spawn_relaunch_does_not_start_a_changed_setup() {
    let scratch = Scratch::new();
    let body = b"MZ the real setup".to_vec();
    let (artifact, _) = setup_fixture(&body);
    let file = scratch.0.join("tablex-0.2.0-setup.exe");
    std::fs::write(&file, b"MZ not the real one").unwrap();
    assert!(spawn_relaunch(&file, std::process::id(), &artifact).is_err());
    assert!(!file.exists());
}

#[test]
fn a_process_is_alive_until_it_has_exited() {
    assert!(process_alive(std::process::id()));
    let mut child = if cfg!(windows) {
        let mut command = Command::new("cmd");
        command.args(["/C", "exit 0"]);
        command
    } else {
        Command::new("/usr/bin/true")
    }
    .stdin(Stdio::null())
    .spawn()
    .unwrap();
    let pid = child.id();
    child.wait().unwrap();
    assert!(!process_alive(pid), "an exited, reaped process is gone");
}

/// Hands the installer in `TABLEX_E2E_SETUP` to the real relaunch, waiting for the process `TABLEX_E2E_PID`;
/// scripts of the Windows check drive it (the app itself cannot be pointed at a local release).
#[cfg(windows)]
#[test]
#[ignore = "driven by a script: needs TABLEX_E2E_SETUP and TABLEX_E2E_PID"]
fn windows_relaunch_runs_the_installer_after_the_process_has_exited() {
    let setup = std::env::var_os("TABLEX_E2E_SETUP").expect("TABLEX_E2E_SETUP");
    let pid: u32 = std::env::var("TABLEX_E2E_PID").unwrap().parse().unwrap();
    let bytes = std::fs::read(&setup).unwrap();
    let artifact = Artifact { url: SETUP_X64.into(), size: bytes.len() as u64, sha256: hex::encode(sha2::Sha256::digest(&bytes)) };
    spawn_relaunch(Path::new(&setup), pid, &artifact).unwrap();
}

// --- the real release ---------------------------------------------------------------------------

/// Reads the manifest of the latest published release with the keys of this build. Releases made
/// before the manifest existed have none: the test then says so and passes.
/// `cargo test -p tablex-gpui live_latest_release_manifest -- --ignored --nocapture`
#[test]
#[ignore = "needs the network and a release that publishes app-update.json"]
fn live_latest_release_manifest_verifies_with_the_pinned_keys() {
    use super::super::check::{parse_latest, ReleaseFetcher as _};
    let body = super::super::check::HttpReleaseFetcher.fetch().expect("the latest release");
    let release = parse_latest(&body).unwrap().expect("an app release");
    let trust = crate::drivers::app_update_trust(TrustPolicy::Strict).expect("pinned keys");
    match fetch_artifact(&HttpSource, &trust, &release.version, &v("0.0.0"), current_target()) {
        Ok(artifact) => println!("{}: {} bytes, sha256 {}", release.version, artifact.size, artifact.sha256),
        Err(error @ ManifestError::Fetch(_)) => println!("SKIPPED: {} has no app-update.json yet ({error})", release.version),
        Err(error) => panic!("{} has a manifest this build refuses: {error}", release.version),
    }
}

#[test]
fn the_pinned_release_certificate_is_the_one_the_release_scripts_sign_with() {
    let pinned = include_str!("../../../../../scripts/release-signing.sha1").trim().to_ascii_lowercase();
    assert_eq!(pinned, RELEASE_CERTIFICATE_SHA1);
    assert_eq!(
        release_requirement("org.tablex.TableX"),
        format!("identifier \"org.tablex.TableX\" and certificate root = H\"{pinned}\"")
    );
    // Nothing but bundle-identifier characters reaches the requirement text.
    assert!(release_requirement("a\" or anchor apple").starts_with("identifier \"aoranchorapple\" and"));
}
