use crate::progress::{InstallStep, ProgressSink, ThrottledProgress};
use crate::{
    DownloadedArtifact, DriverArtifact, DriverHandle, DriverLoader, DriverManifestEntry,
    DriverOwners, DriverTarget, DriverVerificationError, DriverVerifier, InstallSource,
    InstalledDriverRecord, InstalledDriverStore, LoaderError, NoProgress, SignerConfig, TargetOs, TrustPolicy,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

static STAGE_SEQUENCE: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Error)]
pub enum InstallError {
    #[error(transparent)]
    Verification(#[from] DriverVerificationError),
    #[error("install I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Loader(#[from] crate::LoaderError),
    #[error(transparent)]
    Store(crate::StoreError),
}

pub struct DriverInstaller<'a> {
    verifier: DriverVerifier,
    store: &'a InstalledDriverStore,
    verify_signature: bool,
    policy: TrustPolicy,
    windows_publisher: String,
    /// What the record says about how the driver came: the policy's own unless set.
    source: Option<InstallSource>,
}

/// Result of [`DriverInstaller::try_uninstall`].
// One value per uninstall click; boxing the record would only hurt the API.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UninstallOutcome {
    NotInstalled,
    Removed(InstalledDriverRecord),
    /// Sessions or in-flight work still use the driver. Nothing was changed;
    /// the app lists its connections, asks "Disconnect and uninstall", drops
    /// them, and calls again.
    InUse(DriverOwners),
}

/// A freshly loaded driver generation.
pub struct ActivatedDriver {
    pub handle: Arc<DriverHandle>,
    /// Version directories garbage collected after the load (older than the
    /// previous version and not held by any owner), or why that failed.
    pub collected: Result<Vec<PathBuf>, InstallError>,
}

impl<'a> DriverInstaller<'a> {
    pub fn new(target: DriverTarget, store: &'a InstalledDriverStore) -> Self {
        Self {
            verifier: DriverVerifier::new(target),
            store,
            verify_signature: true,
            policy: TrustPolicy::Strict,
            windows_publisher: String::new(),
            source: None,
        }
    }

    /// Record installs as `source` instead of what the trust policy implies. A file the user
    /// picked is [`InstallSource::Local`], never [`InstallSource::Catalog`].
    pub fn with_source(mut self, source: InstallSource) -> Self {
        self.source = Some(source);
        self
    }

    /// Pin the Authenticode publisher Windows libraries must carry. The macOS
    /// Team ID comes from each manifest entry.
    pub fn with_windows_publisher(mut self, publisher: impl Into<String>) -> Self {
        self.windows_publisher = publisher.into();
        self
    }

    /// Skip the native OS signature check (codesign/Team ID, Authenticode).
    /// Only for tests using locally built, ad-hoc signed fixture libraries.
    pub fn with_signature_verification(mut self, enabled: bool) -> Self {
        self.verify_signature = enabled;
        self
    }

    /// Under [`TrustPolicy::Developer`] ad-hoc signed dylibs (no Team ID) pass
    /// the signature step; they must still be validly signed.
    pub fn with_trust_policy(mut self, policy: TrustPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Verify and atomically install a downloaded artifact file.
    ///
    /// Verification order: size, checksum, architecture, code signature,
    /// ABI version. Only after all checks pass is the file staged and
    /// renamed into the versioned destination, and the installed record
    /// written under the store lock.
    pub fn install_from_file(
        &self,
        entry: &DriverManifestEntry,
        artifact: &Path,
    ) -> Result<InstalledDriverRecord, InstallError> {
        self.install_from_file_with_progress(entry, artifact, &NoProgress)
    }

    /// [`Self::install_from_file`] reporting `VerifyingChecksum`,
    /// `VerifyingSignature` and `VerifyingAbi` to `sink`.
    pub fn install_from_file_with_progress(
        &self,
        entry: &DriverManifestEntry,
        artifact: &Path,
        sink: &dyn ProgressSink,
    ) -> Result<InstalledDriverRecord, InstallError> {
        let meta = self.artifact_meta(entry)?;
        let mut progress = ThrottledProgress::new(sink);
        progress.report(
            InstallStep::VerifyingChecksum,
            0,
            meta.size_bytes,
            Instant::now(),
        );
        self.verifier.verify_size(artifact, meta.size_bytes)?;
        let digest = crate::verifier::sha256_file(artifact)?;
        self.verifier.verify_digest(&digest, &meta.sha256)?;
        self.install_checked(entry, artifact, digest, meta.size_bytes, progress)
    }

    /// Install an artifact received through [`crate::stream_to_file`]. The
    /// bytes were hashed while streaming, so the file is not read again for
    /// the checksum. The caller still owns (and deletes) `downloaded.path`.
    pub fn install_downloaded(
        &self,
        entry: &DriverManifestEntry,
        downloaded: &DownloadedArtifact,
        sink: &dyn ProgressSink,
    ) -> Result<InstalledDriverRecord, InstallError> {
        let meta = self.artifact_meta(entry)?;
        let mut progress = ThrottledProgress::new(sink);
        progress.report(
            InstallStep::VerifyingChecksum,
            meta.size_bytes,
            meta.size_bytes,
            Instant::now(),
        );
        if downloaded.size_bytes != meta.size_bytes {
            return Err(DriverVerificationError::SizeMismatch {
                expected: meta.size_bytes,
                actual: downloaded.size_bytes,
            }
            .into());
        }
        self.verifier
            .verify_digest(&downloaded.sha256, &meta.sha256)?;
        self.install_checked(
            entry,
            &downloaded.path,
            downloaded.sha256.clone(),
            meta.size_bytes,
            progress,
        )
    }

    /// Load the installed version (new connections use it from now on) and
    /// garbage collect version directories older than the previous one that no
    /// owner holds. Older generations with open sessions stay loaded and their
    /// files stay on disk until the last owner drops.
    pub fn activate(
        &self,
        record: &InstalledDriverRecord,
        sink: &dyn ProgressSink,
    ) -> Result<ActivatedDriver, InstallError> {
        let size = std::fs::metadata(&record.path).map_or(0, |meta| meta.len());
        ThrottledProgress::new(sink).report(InstallStep::Loading, size, size, Instant::now());
        let handle = DriverLoader.load_verified(&record.path, &record.sha256)?;
        Ok(ActivatedDriver {
            handle,
            collected: self.gc_versions(&record.id),
        })
    }

    /// Make the previous version current again. Returns the new current
    /// record; call [`Self::activate`] with it. Fails with
    /// `StoreError::NoPreviousVersion` when there is nothing to go back to.
    pub fn rollback(&self, id: &str) -> Result<InstalledDriverRecord, InstallError> {
        Ok(self.store.rollback(id)?)
    }

    /// Delete version directories of `id` that are neither the current nor the
    /// previous version and are not held by a live generation. Returns the
    /// removed directories.
    pub fn gc_versions(&self, id: &str) -> Result<Vec<PathBuf>, InstallError> {
        let Some(record) = self.store.record(id)? else {
            return Ok(Vec::new());
        };
        let mut removed = Vec::new();
        for directory in self.version_directories(id)? {
            let kept = [Some(&record.path), record.previous_path.as_ref()]
                .into_iter()
                .flatten()
                .any(|path| path.starts_with(&directory));
            let artifact = directory.join(self.verifier.target().library_file_name(id));
            if kept || DriverLoader.is_loaded(&artifact) {
                continue;
            }
            self.store.discard(&directory)?;
            removed.push(directory);
        }
        Ok(removed)
    }

    /// Sessions and in-flight work across every loaded version of `id`. Use it
    /// to gate disable; empty when the driver is unknown or not loaded.
    pub fn driver_owners(&self, id: &str) -> Result<DriverOwners, InstallError> {
        let Some(record) = self.store.record(id)? else {
            return Ok(DriverOwners::default());
        };
        let handles = self.loaded_handles(&record)?;
        Ok(handles.iter().fold(DriverOwners::default(), |sum, handle| {
            sum.combine(handle.owners())
        }))
    }

    /// Remove an installed driver (every version) after shutting down its
    /// generations. Refuses with an error while owners remain; use
    /// [`Self::try_uninstall`] to get the owners as a typed result.
    pub fn uninstall(
        &self,
        id: &str,
        active_handle: Option<&crate::DriverHandle>,
    ) -> Result<Option<InstalledDriverRecord>, InstallError> {
        match self.try_uninstall(id, active_handle)? {
            UninstallOutcome::NotInstalled => Ok(None),
            UninstallOutcome::Removed(record) => Ok(Some(record)),
            UninstallOutcome::InUse(owners) => Err(LoaderError::from(owners).into()),
        }
    }

    pub fn try_uninstall(
        &self,
        id: &str,
        active_handle: Option<&crate::DriverHandle>,
    ) -> Result<UninstallOutcome, InstallError> {
        let Some(record) = self.store.record(id)? else {
            return Ok(UninstallOutcome::NotInstalled);
        };
        let loaded = self.loaded_handles(&record)?;
        let mut handles: Vec<&DriverHandle> = loaded.iter().map(Arc::as_ref).collect();
        if let Some(active) = active_handle {
            if !handles.iter().any(|handle| std::ptr::eq(*handle, active)) {
                handles.push(active);
            }
        }
        let owners = handles.iter().fold(DriverOwners::default(), |sum, handle| {
            sum.combine(handle.owners())
        });
        if !owners.is_empty() {
            return Ok(UninstallOutcome::InUse(owners));
        }
        for handle in handles {
            match handle.shutdown() {
                Ok(()) | Err(LoaderError::Shutdown) => {}
                Err(LoaderError::ActiveOwners { .. }) => {
                    // An owner appeared between the check and the shutdown.
                    return Ok(UninstallOutcome::InUse(handle.owners()));
                }
                Err(error) => return Err(error.into()),
            }
        }
        let root = self.driver_root(id)?;
        // From the first discard to the record's removal: a purge must not see the files moved
        // aside while the record still names them (it would put them back). Park lock, then store
        // lock, as the purge takes them.
        let _park = self.store.park_lock()?;
        if root.exists() {
            self.store.discard(&root)?;
        }
        if !record.path.starts_with(&root) && record.path.exists() {
            self.store.discard(&record.path)?;
        }
        self.store.remove_record(id)?;
        Ok(UninstallOutcome::Removed(record))
    }

    fn artifact_meta<'e>(
        &self,
        entry: &'e DriverManifestEntry,
    ) -> Result<&'e DriverArtifact, InstallError> {
        let target = self.verifier.target();
        entry.artifact_for_target(target).ok_or_else(|| {
            DriverVerificationError::ArchUnsupported(format!("no build for {target}")).into()
        })
    }

    fn driver_root(&self, id: &str) -> Result<PathBuf, InstallError> {
        crate::verifier::validate_driver_id(id)?;
        Ok(self
            .store
            .base_directory()
            .join("Drivers")
            .join("v2")
            .join(id))
    }

    fn version_directories(&self, id: &str) -> Result<Vec<PathBuf>, InstallError> {
        let entries = match std::fs::read_dir(self.driver_root(id)?) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut directories = Vec::new();
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                directories.push(entry.path());
            }
        }
        Ok(directories)
    }

    /// Live generations of every version of the record (current, previous and
    /// any other version directory).
    fn loaded_handles(
        &self,
        record: &InstalledDriverRecord,
    ) -> Result<Vec<Arc<DriverHandle>>, InstallError> {
        let mut paths = vec![record.path.clone()];
        paths.extend(record.previous_path.clone());
        paths.extend(
            self.version_directories(&record.id)?
                .into_iter()
                .map(|directory| {
                    directory.join(self.verifier.target().library_file_name(&record.id))
                }),
        );
        paths.sort();
        paths.dedup();
        Ok(paths
            .iter()
            .filter_map(|path| DriverLoader.loaded_handle(path))
            .collect())
    }

    fn install_checked(
        &self,
        entry: &DriverManifestEntry,
        artifact: &Path,
        artifact_sha256: String,
        size_bytes: u64,
        progress: ThrottledProgress<'_>,
    ) -> Result<InstalledDriverRecord, InstallError> {
        let (prepared, cleanup) = self.prepare_artifact(artifact)?;
        let sha256 = if prepared == artifact {
            Ok(artifact_sha256)
        } else {
            crate::verifier::sha256_file(&prepared)
        };
        let result = sha256.map_err(InstallError::from).and_then(|sha256| {
            self.install_prepared(entry, &prepared, sha256, size_bytes, progress)
        });
        if let Some(directory) = cleanup {
            let _ = std::fs::remove_dir_all(directory);
        }
        result
    }

    fn install_prepared(
        &self,
        entry: &DriverManifestEntry,
        artifact: &Path,
        installed_sha256: String,
        size_bytes: u64,
        mut progress: ThrottledProgress<'_>,
    ) -> Result<InstalledDriverRecord, InstallError> {
        progress.report(
            InstallStep::VerifyingSignature,
            size_bytes,
            size_bytes,
            Instant::now(),
        );
        self.verifier.verify_architecture(artifact)?;
        if self.verify_signature {
            let signers = SignerConfig {
                macos_team_id: entry.team_id.clone(),
                windows_publisher: self.windows_publisher.clone(),
                // A file the user picked has no signed manifest behind it.
                manifest_attested: self.source != Some(InstallSource::Local),
            };
            self.verifier
                .verify_native_signature(artifact, &signers, self.policy)?;
        }
        progress.report(
            InstallStep::VerifyingAbi,
            size_bytes,
            size_bytes,
            Instant::now(),
        );
        self.verifier.probe_abi(artifact, entry.app_abi_version)?;

        let destination = self.destination_for(entry, &installed_sha256)?;
        self.stage_and_rename(artifact, &destination)?;

        let record = InstalledDriverRecord {
            id: entry.id.clone(),
            version: entry.version.clone(),
            path: destination,
            sha256: installed_sha256,
            team_id: entry.team_id.clone(),
            installed_at: iso8601_now(),
            app_abi_version: entry.app_abi_version,
            uri_schemes: entry.uri_schemes.clone(),
            license: entry.license.clone(),
            source_repo: entry.source_repo.clone(),
            source: Some(self.source.unwrap_or(match self.policy {
                TrustPolicy::Strict => InstallSource::Catalog,
                TrustPolicy::Developer => InstallSource::Developer,
            })),
            ..Default::default()
        };
        self.store.save_installed(record.clone())?;
        // The stored record carries previous_* computed under the store lock.
        Ok(self.store.record(&record.id)?.unwrap_or(record))
    }

    /// `Drivers/v2/<id>/<version>/…`. A version directory is never overwritten
    /// with different bytes (a live generation may map it): when the same
    /// version is reinstalled with other content the directory gets a short
    /// digest suffix instead.
    fn destination_for(
        &self,
        entry: &DriverManifestEntry,
        sha256: &str,
    ) -> Result<PathBuf, InstallError> {
        let base = self.store.base_directory();
        let preferred = self.verifier.install_destination(entry, base)?;
        let differs = match crate::verifier::sha256_file(&preferred) {
            Ok(existing) => existing != sha256,
            Err(DriverVerificationError::Io(error))
                if error.kind() == std::io::ErrorKind::NotFound =>
            {
                false
            }
            Err(error) => return Err(error.into()),
        };
        if !differs {
            return Ok(preferred);
        }
        let suffixed = format!("{}-{}", entry.version, &sha256[..8]);
        Ok(crate::verifier::versioned_artifact_path(
            base,
            self.verifier.target(),
            &entry.id,
            &suffixed,
        )?)
    }

    fn prepare_artifact(
        &self,
        artifact: &Path,
    ) -> Result<(PathBuf, Option<PathBuf>), InstallError> {
        if artifact
            .extension()
            .and_then(|extension| extension.to_str())
            != Some("zip")
        {
            return Ok((artifact.to_path_buf(), None));
        }

        // TODO(cross-platform): unpack zips with a Rust zip reader off macOS;
        // until then Linux and Windows artifacts are published as bare libraries.
        if self.verifier.target().os != TargetOs::Macos {
            return Err(InstallError::Io(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                format!(
                    "zip artifacts are only unpacked on macOS; {} artifacts must be bare libraries",
                    self.verifier.target()
                ),
            )));
        }
        // Before anything is extracted: no name that leaves the target folder, no link, bounded size.
        check_zip_listing(artifact)?;
        let directory = std::env::temp_dir().join(format!(
            "tablex-driver-unpack-{}-{}",
            std::process::id(),
            STAGE_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&directory)?;
        let status = std::process::Command::new("/usr/bin/ditto")
            .args(["-x", "-k"])
            .arg(artifact)
            .arg(&directory)
            .status();
        let status = match status {
            Ok(status) => status,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&directory);
                return Err(InstallError::Io(error));
            }
        };
        if !status.success() {
            let _ = std::fs::remove_dir_all(&directory);
            return Err(InstallError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("ditto exited with status {status}"),
            )));
        }
        let dylib = find_library(&directory, self.verifier.target().os.library_extension())
            .inspect_err(|_| {
                let _ = std::fs::remove_dir_all(&directory);
            })?;
        Ok((dylib, Some(directory)))
    }

    fn stage_and_rename(&self, artifact: &Path, destination: &Path) -> Result<(), InstallError> {
        let directory = destination.parent().ok_or_else(|| {
            DriverVerificationError::InvalidDriverId(destination.display().to_string())
        })?;
        std::fs::create_dir_all(directory)?;
        let file_name = destination
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                DriverVerificationError::InvalidDriverId(destination.display().to_string())
            })?;
        let sequence = STAGE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let staging = directory.join(format!(
            ".{file_name}.{}-{sequence}.staging",
            std::process::id()
        ));
        let result = (|| {
            std::fs::copy(artifact, &staging)?;
            crate::os_fs::sync_file(&staging)?;
            if let Err(error) = std::fs::rename(&staging, destination) {
                // Windows cannot replace a library a loaded driver maps, but can rename it away.
                if !(cfg!(windows) && destination.exists()) {
                    return Err(error.into());
                }
                self.store.replace_by_parking(&staging, destination)?;
            }
            crate::os_fs::sync_directory(directory)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&staging);
        }
        result
    }
}

/// Most entries an extracted driver archive may hold (a library, its resource forks, folders).
const MAX_ARCHIVE_ENTRIES: usize = 256;
/// Most bytes an extracted driver archive may hold.
const MAX_UNPACKED_BYTES: u64 = 1 << 30;
const MAX_TREE_DEPTH: usize = 8;

fn unsafe_archive(reason: impl std::fmt::Display) -> InstallError {
    InstallError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("unsafe driver archive: {reason}"),
    ))
}

/// The one regular library file of an extracted archive. Nothing is followed: a symbolic link
/// anywhere in the tree (a loop, or a way out to a library elsewhere) refuses the archive, as do too
/// many entries, too many bytes, a folder tree that is too deep and more or less than one library.
/// AppleDouble `._*` files (resource forks) are not libraries.
fn find_library(directory: &Path, extension: &str) -> Result<PathBuf, InstallError> {
    let mut found = Vec::new();
    let (mut entries, mut bytes) = (0usize, 0u64);
    let mut pending = vec![(directory.to_path_buf(), 0usize)];
    while let Some((folder, depth)) = pending.pop() {
        if depth > MAX_TREE_DEPTH {
            return Err(unsafe_archive("folders nested too deep"));
        }
        for entry in std::fs::read_dir(&folder)? {
            let entry = entry?;
            entries += 1;
            if entries > MAX_ARCHIVE_ENTRIES {
                return Err(unsafe_archive("too many entries"));
            }
            let path = entry.path();
            let metadata = std::fs::symlink_metadata(&path)?;
            let kind = metadata.file_type();
            if kind.is_symlink() {
                return Err(unsafe_archive(format!("{} is a symbolic link", path.display())));
            }
            if kind.is_dir() {
                pending.push((path, depth + 1));
                continue;
            }
            if !kind.is_file() {
                return Err(unsafe_archive(format!("{} is not a regular file", path.display())));
            }
            bytes = bytes.saturating_add(metadata.len());
            if bytes > MAX_UNPACKED_BYTES {
                return Err(unsafe_archive("unpacked size is too large"));
            }
            let resource_fork = entry.file_name().to_string_lossy().starts_with("._");
            if !resource_fork && path.extension().and_then(|found| found.to_str()) == Some(extension)
            {
                found.push(path);
            }
        }
    }
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => Err(InstallError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "driver archive did not contain a driver library",
        ))),
        _ => Err(unsafe_archive("more than one library file")),
    }
}

/// Reads the central directory of the zip at `path` (without extracting) and refuses an archive
/// with an entry that is absolute or climbs out of the folder it is extracted into (`..`), a
/// symbolic link, too many entries or too many unpacked bytes. Zip64 archives are refused: a driver
/// is far below 4 GiB.
fn check_zip_listing(path: &Path) -> Result<(), InstallError> {
    use std::io::{Read, Seek, SeekFrom};
    const EOCD: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
    const CENTRAL: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
    let le16 = |bytes: &[u8], at: usize| usize::from(u16::from_le_bytes([bytes[at], bytes[at + 1]]));
    let le32 = |bytes: &[u8], at: usize| {
        u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
    };

    let mut file = std::fs::File::open(path)?;
    let length = file.metadata()?.len();
    let tail_length = length.min(22 + 0xFFFF);
    file.seek(SeekFrom::Start(length - tail_length))?;
    let mut tail = vec![0u8; tail_length as usize];
    file.read_exact(&mut tail)?;
    let eocd = tail
        .windows(4)
        .rposition(|window| window == EOCD)
        .filter(|at| tail.len() - at >= 22)
        .ok_or_else(|| unsafe_archive("not a zip file"))?;
    let (count, size, offset) = (le16(&tail, eocd + 10), le32(&tail, eocd + 12), le32(&tail, eocd + 16));
    if count == 0xFFFF || size == u32::MAX || offset == u32::MAX {
        return Err(unsafe_archive("zip64 archives are not supported"));
    }
    if count > MAX_ARCHIVE_ENTRIES {
        return Err(unsafe_archive("too many entries"));
    }
    if u64::from(offset) + u64::from(size) > length {
        return Err(unsafe_archive("the central directory is out of range"));
    }
    file.seek(SeekFrom::Start(u64::from(offset)))?;
    let mut directory = vec![0u8; size as usize];
    file.read_exact(&mut directory)?;

    let (mut at, mut unpacked) = (0usize, 0u64);
    for _ in 0..count {
        if directory.len() < at + 46 || directory[at..at + 4] != CENTRAL {
            return Err(unsafe_archive("the central directory is damaged"));
        }
        let (made_by, name_length) = (le16(&directory, at + 4), le16(&directory, at + 28));
        let (extra_length, comment_length) = (le16(&directory, at + 30), le16(&directory, at + 32));
        let (external, uncompressed) = (le32(&directory, at + 38), le32(&directory, at + 24));
        let name_end = at + 46 + name_length;
        if directory.len() < name_end + extra_length + comment_length {
            return Err(unsafe_archive("the central directory is damaged"));
        }
        let name = String::from_utf8_lossy(&directory[at + 46..name_end]);
        // Unix host (3): the high half of the external attributes is st_mode; 0o120000 is a link.
        if made_by >> 8 == 3 && (external >> 16) & 0o170000 == 0o120000 {
            return Err(unsafe_archive(format!("{name} is a symbolic link")));
        }
        let escapes = name.is_empty()
            || name.contains('\0')
            || name.starts_with(['/', '\\'])
            || name.as_bytes().get(1) == Some(&b':')
            || name.split(['/', '\\']).any(|part| part == "..");
        if escapes {
            return Err(unsafe_archive(format!("{name} leaves the extraction folder")));
        }
        unpacked += u64::from(uncompressed);
        if unpacked > MAX_UNPACKED_BYTES {
            return Err(unsafe_archive("unpacked size is too large"));
        }
        at = name_end + extra_length + comment_length;
    }
    Ok(())
}

impl From<crate::StoreError> for InstallError {
    fn from(error: crate::StoreError) -> Self {
        match error {
            crate::StoreError::Io(io) => InstallError::Io(io),
            other => InstallError::Store(other),
        }
    }
}

pub(crate) fn iso8601_now() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    // Package metadata only needs whole-second UTC timestamps after 1970.
    let seconds = now.as_secs() as i64;
    let (year, month, day, hour, minute, second) = civil_from_unix(seconds);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

pub(crate) fn civil_from_unix(seconds: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = seconds.div_euclid(86_400);
    let time_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = (time_of_day / 3600) as u32;
    let minute = ((time_of_day % 3600) / 60) as u32;
    let second = (time_of_day % 60) as u32;
    (year, month, day, hour, minute, second)
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    // Howard Hinnant's civil_from_days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 - doe / 36524 + doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d)
}

use thiserror::Error;

// Used by tests to locate fixture artifacts.
#[allow(dead_code)]
pub(crate) fn debug_paths(base: &Path) -> PathBuf {
    base.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A zip of stored (uncompressed) entries `(name, unix mode, bytes)`, written by hand so a name
    /// or a link no archiver would produce can be put in.
    fn zip_of(entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, mode, data) in entries {
            let offset = out.len() as u32;
            let size = data.len() as u32;
            out.extend([0x50, 0x4b, 0x03, 0x04, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            out.extend(0u32.to_le_bytes());
            out.extend(size.to_le_bytes());
            out.extend(size.to_le_bytes());
            out.extend((name.len() as u16).to_le_bytes());
            out.extend(0u16.to_le_bytes());
            out.extend(name.as_bytes());
            out.extend(*data);
            central.extend([0x50, 0x4b, 0x01, 0x02, 20, 3, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            central.extend(0u32.to_le_bytes());
            central.extend(size.to_le_bytes());
            central.extend(size.to_le_bytes());
            central.extend((name.len() as u16).to_le_bytes());
            central.extend([0u8; 8]);
            central.extend((mode << 16).to_le_bytes());
            central.extend(offset.to_le_bytes());
            central.extend(name.as_bytes());
        }
        let (start, count) = (out.len() as u32, entries.len() as u16);
        out.extend(&central);
        out.extend([0x50, 0x4b, 0x05, 0x06, 0, 0, 0, 0]);
        out.extend(count.to_le_bytes());
        out.extend(count.to_le_bytes());
        out.extend((central.len() as u32).to_le_bytes());
        out.extend(start.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out
    }

    fn listing_error(entries: &[(&str, u32, &[u8])]) -> Option<String> {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("driver.zip");
        std::fs::write(&path, zip_of(entries)).unwrap();
        check_zip_listing(&path).err().map(|error| error.to_string())
    }

    #[test]
    fn a_zip_listing_refuses_escapes_links_and_floods() {
        const FILE: u32 = 0o100644;
        assert_eq!(listing_error(&[("libdbengine_x.dylib", FILE, b"lib")]), None);
        assert_eq!(
            listing_error(&[("__MACOSX/._libdbengine_x.dylib", FILE, b"fork"), ("libdbengine_x.dylib", FILE, b"lib")]),
            None
        );
        for name in ["../evil.dylib", "a/../../evil.dylib", "/etc/evil.dylib", "..\\evil.dylib", "C:evil.dylib", ""] {
            let error = listing_error(&[(name, FILE, b"lib")]).unwrap_or_default();
            assert!(error.contains("leaves the extraction folder"), "{name:?}: {error}");
        }
        let error = listing_error(&[("lib.dylib", 0o120755, b"/etc/passwd")]).unwrap_or_default();
        assert!(error.contains("symbolic link"), "{error}");
        let many: Vec<(String, u32, &[u8])> =
            (0..=MAX_ARCHIVE_ENTRIES).map(|index| (format!("f{index}"), FILE, &b""[..])).collect();
        let many: Vec<(&str, u32, &[u8])> = many.iter().map(|(name, mode, data)| (name.as_str(), *mode, *data)).collect();
        assert!(listing_error(&many).unwrap_or_default().contains("too many entries"));
        // Not a zip at all.
        assert!(listing_error(&[]).is_none());
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("x.zip"), b"plain bytes, no central directory").unwrap();
        assert!(check_zip_listing(&temp.path().join("x.zip")).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_crafted_zip_is_refused_before_anything_is_extracted() {
        let temp = tempfile::tempdir().unwrap();
        let store = InstalledDriverStore::new(temp.path());
        let artifact = temp.path().join("libdbengine_evil.dylib.zip");
        std::fs::write(&artifact, zip_of(&[("../escaped.dylib", 0o100644, b"lib")])).unwrap();
        let target = DriverTarget::current();
        let entry = DriverManifestEntry {
            id: "evil".into(),
            version: "1.0.0".into(),
            artifacts: vec![crate::DriverArtifact {
                target: Some(target.id()),
                sha256: crate::verifier::sha256_file(&artifact).unwrap(),
                size_bytes: std::fs::metadata(&artifact).unwrap().len(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let error = DriverInstaller::new(target, &store)
            .with_signature_verification(false)
            .install_from_file(&entry, &artifact)
            .unwrap_err();
        assert!(error.to_string().contains("leaves the extraction folder"), "{error}");
        assert!(!temp.path().join("escaped.dylib").exists());
        assert!(store.record("evil").unwrap().is_none());
    }

    #[test]
    fn find_library_wants_exactly_one_regular_library_and_follows_no_link() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("tree");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let error = |root: &Path| find_library(root, "dylib").unwrap_err().to_string();
        assert!(error(&root).contains("did not contain"), "{}", error(&root));

        std::fs::write(root.join("sub").join("libdbengine_x.dylib"), b"lib").unwrap();
        std::fs::write(root.join("sub").join("._libdbengine_x.dylib"), b"fork").unwrap();
        assert_eq!(find_library(&root, "dylib").unwrap(), root.join("sub").join("libdbengine_x.dylib"));

        std::fs::write(root.join("other.dylib"), b"lib").unwrap();
        assert!(error(&root).contains("more than one"), "{}", error(&root));
        std::fs::remove_file(root.join("other.dylib")).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            // A loop back to the root: refused, not followed until the stack overflows.
            symlink(&root, root.join("sub").join("loop")).unwrap();
            assert!(error(&root).contains("symbolic link"), "{}", error(&root));
            std::fs::remove_file(root.join("sub").join("loop")).unwrap();
            // A link to a library outside the tree.
            let outside = temp.path().join("foreign.dylib");
            std::fs::write(&outside, b"foreign").unwrap();
            std::fs::remove_file(root.join("sub").join("libdbengine_x.dylib")).unwrap();
            symlink(&outside, root.join("libdbengine_x.dylib")).unwrap();
            assert!(error(&root).contains("symbolic link"), "{}", error(&root));
        }
    }

    #[test]
    fn an_uninstall_holds_the_park_lock_until_the_record_is_gone() {
        let temp = tempfile::tempdir().unwrap();
        let store = InstalledDriverStore::with_lock_timeout(temp.path(), Duration::from_millis(60));
        let library = temp.path().join("Drivers").join("v2").join("mock").join("1").join("libmock.so");
        std::fs::create_dir_all(library.parent().unwrap()).unwrap();
        std::fs::write(&library, b"driver").unwrap();
        store
            .save(InstalledDriverRecord { id: "mock".into(), version: "1".into(), path: library.clone(), ..Default::default() })
            .unwrap();
        let installer = DriverInstaller::new(DriverTarget::current(), &store);

        // A purge (or an install) of another process holds the park lock: nothing is touched.
        let held = store.park_lock().unwrap();
        assert!(matches!(
            installer.try_uninstall("mock", None),
            Err(InstallError::Store(crate::StoreError::LockTimeout { .. }))
        ));
        assert!(library.exists() && store.record("mock").unwrap().is_some());
        drop(held);

        assert!(matches!(installer.try_uninstall("mock", None), Ok(UninstallOutcome::Removed(_))));
        assert!(!library.exists() && store.record("mock").unwrap().is_none());
        // The lock is free again.
        drop(store.park_lock().unwrap());
    }
}
