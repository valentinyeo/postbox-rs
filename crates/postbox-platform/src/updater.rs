//! Self-updater: stage, verify, swap atomically, roll back, relaunch.
//!
//! The product invariant is **the installed app always keeps a runnable executable**. That
//! is why the sequence is split into two halves:
//!
//! `stage` (background, no user action):
//! 1. download the release zip to `*.staged` beside the live binary,
//! 2. verify its SHA-256 against the manifest,
//! 3. extract the new binary to `*.staged.exe` beside the live binary.
//!
//! `commit` (the restart click):
//! 4. rename the live binary to `*.old`,
//! 5. move the staged binary into the now-vacant live path using `MoveFileExW`
//!    (`REPLACE_EXISTING | WRITE_THROUGH`) on Windows, `rename` on Unix,
//! 6. if step 5 fails, move the backup back and report the error.
//!
//! Steps 1-3 never touch the live binary. During the swap, the previous executable stays
//! runnable at the backup path until the new binary takes its place. A later launch removes
//! the leftover backup on a best-effort basis.
//!
//! The zip reader, the installer and the relaunch hook are traits so the whole sequence runs
//! on Linux CI with real files and a fake relaunch. [`stage_release`] picks the reader from
//! the download (zip magic or a `.zip` asset, otherwise a ready executable), so a manifest
//! that serves a plain binary stages the same way on every OS.

use crate::PlatformError;
use crate::zip::{CTL_ASSET_NAME, extract_entry, find_zip_entry};
use postbox_core::update::{UpdateAsset, digest_matches};
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// Best-effort diagnostics; an oversized log is replaced on the next write.
pub fn append_updater_log(data_dir: &Path, line: &str) {
    let path = data_dir.join("updater.log");
    let truncate = std::fs::metadata(&path).is_ok_and(|meta| meta.len() > 64 * 1024);
    let file = if truncate {
        std::fs::File::create(&path)
    } else {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
    };
    if let Ok(mut file) = file {
        let unix_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let line = line.replace(['\r', '\n'], " ");
        let _ = writeln!(file, "{unix_secs} {line}");
    }
}

/// Suffix of the download before verification.
pub const STAGED_SUFFIX: &str = ".staged";
/// Suffix of the extracted replacement binary.
pub const PENDING_SUFFIX: &str = ".staged.exe";
/// Suffix of the live binary moved aside just before the swap.
pub const BACKUP_SUFFIX: &str = ".old";
/// Prefix of the fallback backup used while `*.old` is still locked.
pub const BACKUP_FALLBACK_PREFIX: &str = ".old.";
/// How many PID-tagged fallback names `commit` tries before giving up.
const BACKUP_FALLBACK_ATTEMPTS: usize = 16;
/// Name of the executable inside the release zip and of the installed binary.
pub const EXE_ASSET_NAME: &str = "postbox.exe";

/// Moves executables between the live, pending and backup paths.
pub trait AtomicReplacer: Send + Sync {
    /// Replaces `target` with `staged` in one step, leaving `target` untouched on failure.
    fn replace(&self, staged: &Path, target: &Path) -> Result<(), PlatformError>;
}

/// Extracts the executable from a release archive.
pub trait ArchiveExtractor: Send + Sync {
    /// Writes the bundled executable to `dest` and returns its path.
    fn extract_executable(&self, archive: &Path, dest: &Path) -> Result<PathBuf, PlatformError>;
}

/// Starts the freshly installed binary.
pub trait Relauncher: Send + Sync {
    fn relaunch(&self, exe: &Path, args: &[String]) -> Result<(), PlatformError>;
}

/// Files the updater touched, so a caller can clean up or report progress.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallReport {
    pub staged_archive: Option<PathBuf>,
    pub verified_sha256: String,
    pub backup: Option<PathBuf>,
    pub installed_exe: PathBuf,
}

/// Fails with the reason the download was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateError {
    /// The bytes on disk do not match the manifest digest.
    DigestMismatch { expected: String, actual: String },
    /// The archive carried no executable we recognise.
    MissingExecutable,
    /// The download was empty or over the manifest size.
    SizeMismatch { expected: u64, actual: u64 },
    /// Anything else, already stringified at the boundary.
    Io(String),
    /// The swap failed and the original binary was put back.
    SwapFailedRolledBack(String),
    /// The swap failed and the rollback failed too. The backup path is reported.
    SwapFailedRollbackFailed {
        error: String,
        rollback: String,
        backup: Option<PathBuf>,
    },
}

impl std::fmt::Display for UpdateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DigestMismatch { expected, actual } => {
                write!(
                    f,
                    "update download did not match its SHA-256 (expected {expected}, got {actual})"
                )
            }
            Self::MissingExecutable => write!(f, "the release archive contained no executable"),
            Self::SizeMismatch { expected, actual } => {
                write!(f, "update download was {actual} bytes, expected {expected}")
            }
            Self::Io(err) => write!(f, "{err}"),
            Self::SwapFailedRolledBack(err) => {
                write!(
                    f,
                    "could not swap in the update ({err}); the previous version is still installed"
                )
            }
            Self::SwapFailedRollbackFailed {
                error,
                rollback,
                backup,
            } => write!(
                f,
                "could not swap in the update ({error}) and could not restore the backup ({rollback}){}",
                backup
                    .as_ref()
                    .map(|p| format!("; the backup is at {}", p.display()))
                    .unwrap_or_default()
            ),
        }
    }
}

impl std::error::Error for UpdateError {}

impl From<std::io::Error> for UpdateError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

impl From<PlatformError> for UpdateError {
    fn from(err: PlatformError) -> Self {
        Self::Io(err.to_string())
    }
}

/// `postbox.exe.staged` beside the live binary, so the swap never crosses a volume.
pub fn staged_archive_path(install_dir: &Path, asset_name: &str) -> PathBuf {
    let stem = Path::new(asset_name)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "update.zip".to_owned());
    install_dir.join(format!("{stem}{STAGED_SUFFIX}"))
}

pub fn pending_exe_path(install_dir: &Path, exe_name: &str) -> PathBuf {
    install_dir.join(format!("{exe_name}{PENDING_SUFFIX}"))
}

pub fn backup_exe_path(install_dir: &Path, exe_name: &str) -> PathBuf {
    install_dir.join(format!("{exe_name}{BACKUP_SUFFIX}"))
}

/// Best-effort cleanup of the previous executable after an update relaunch.
///
/// A backup a still-exiting process or an AV scanner holds open stays on disk, which is why
/// every removal here ignores errors. The PID-tagged fallbacks left by a run that could not
/// use `postbox.exe.old` are removed too, so they never pile up beside the install.
pub fn cleanup_backup(install_dir: &Path, exe_name: &str) {
    let _ = std::fs::remove_file(backup_exe_path(install_dir, exe_name));
    for path in fallback_backup_paths(install_dir, exe_name) {
        let _ = std::fs::remove_file(path);
    }
}

/// Every `postbox.exe.old.*` fallback backup beside the live binary.
fn fallback_backup_paths(install_dir: &Path, exe_name: &str) -> Vec<PathBuf> {
    let prefix = format!("{exe_name}{BACKUP_FALLBACK_PREFIX}");
    let Ok(entries) = std::fs::read_dir(install_dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&prefix))
        })
        .collect()
}

/// A `postbox.exe.old.<pid>` path that does not exist yet, plus a counted suffix if needed.
fn unique_backup_path(install_dir: &Path, exe_name: &str, pid: u32) -> Option<PathBuf> {
    for attempt in 0..BACKUP_FALLBACK_ATTEMPTS {
        let name = if attempt == 0 {
            format!("{exe_name}{BACKUP_FALLBACK_PREFIX}{pid}")
        } else {
            format!("{exe_name}{BACKUP_FALLBACK_PREFIX}{pid}.{attempt}")
        };
        let candidate = install_dir.join(name);
        if !candidate.exists() {
            return Some(candidate);
        }
    }
    None
}

/// Verifies downloaded bytes against the manifest before anything is extracted.
pub fn verify_download(bytes: &[u8], asset: &UpdateAsset) -> Result<(), UpdateError> {
    if asset.size > 0 && bytes.len() as u64 != asset.size {
        return Err(UpdateError::SizeMismatch {
            expected: asset.size,
            actual: bytes.len() as u64,
        });
    }
    if !digest_matches(bytes, &asset.sha256) {
        return Err(UpdateError::DigestMismatch {
            expected: asset.sha256.clone(),
            actual: postbox_core::update::digest_hex(bytes),
        });
    }
    Ok(())
}

/// Replaces the live binary with `pending`, restoring `backup` if the swap fails.
pub fn swap_with_rollback(
    replacer: &dyn AtomicReplacer,
    pending: &Path,
    live: &Path,
    backup: &Path,
) -> Result<(), UpdateError> {
    let Err(err) = replacer.replace(pending, live) else {
        return Ok(());
    };
    let message = err.to_string();
    // A replace that failed before touching the live file leaves the app runnable as it is.
    if live.exists() {
        return Err(UpdateError::SwapFailedRolledBack(message));
    }
    // The live binary is gone; the backup is the only runnable copy left.
    match replacer.replace(backup, live) {
        Ok(()) => Err(UpdateError::SwapFailedRolledBack(message)),
        Err(rollback) => Err(UpdateError::SwapFailedRollbackFailed {
            error: message,
            rollback: rollback.to_string(),
            backup: backup.exists().then(|| backup.to_path_buf()),
        }),
    }
}

/// A check that found nothing to install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpToDate {
    pub current: String,
}

/// A verified download extracted beside the live binary, waiting for the restart click.
///
/// Nothing here has touched the installed executable: `commit` is the only function that
/// swaps it, so the app stays runnable while the card waits for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedUpdate {
    pub tag: String,
    pub version: postbox_core::update::Version,
    pub sha256: String,
    /// The verified release archive, kept until `commit` removes it.
    pub staged_archive: PathBuf,
    /// The extracted replacement executable beside the live one.
    pub pending_exe: PathBuf,
    /// The extracted `postboxctl.exe`, when the release zip carries one.
    pub pending_ctl: Option<PathBuf>,
    pub install_dir: PathBuf,
    pub exe_name: String,
}

/// Steps 1-3 of the install: write the download, verify its SHA-256 and extract the new
/// executable beside the live binary.
///
/// A digest mismatch deletes the download and returns an error before anything is extracted,
/// which is what keeps a bad hash from ever offering a restart card.
pub fn stage(
    asset: &UpdateAsset,
    archive_bytes: &[u8],
    install_dir: &Path,
    exe_name: &str,
    extractor: &dyn ArchiveExtractor,
) -> Result<StagedUpdate, UpdateError> {
    let staged = staged_archive_path(install_dir, &asset_asset_name(asset));
    std::fs::create_dir_all(install_dir)?;
    std::fs::write(&staged, archive_bytes)?;

    // Refuse a bad download before anything is extracted or replaced.
    if let Err(err) = verify_download(archive_bytes, asset) {
        let _ = std::fs::remove_file(&staged);
        return Err(err);
    }

    let pending = pending_exe_path(install_dir, exe_name);
    let _ = std::fs::remove_file(&pending);
    let extracted = match extractor.extract_executable(&staged, &pending) {
        Ok(path) => path,
        Err(err) => {
            let _ = std::fs::remove_file(&staged);
            return Err(err.into());
        }
    };
    if !extracted.exists() {
        let _ = std::fs::remove_file(&staged);
        return Err(UpdateError::MissingExecutable);
    }

    Ok(StagedUpdate {
        tag: asset.tag.clone(),
        version: asset.version,
        sha256: asset.sha256.clone(),
        staged_archive: staged,
        pending_exe: extracted,
        pending_ctl: None,
        install_dir: install_dir.to_path_buf(),
        exe_name: exe_name.to_owned(),
    })
}

/// Stages a downloaded release, choosing the archive reader from the download itself.
///
/// A release archive is the only thing the zip reader may see, and a real one always starts
/// with the zip local-header magic. A payload that does not is taken as a ready executable
/// and copied. Picking the reader from the build target instead meant the same download
/// staged on Linux and failed on Windows, because the Windows build always used the zip
/// reader. The digest check in [`stage`] has already proved the bytes match the manifest, so
/// this only decides how to unpack them.
pub fn stage_release(
    asset: &UpdateAsset,
    archive_bytes: &[u8],
    install_dir: &Path,
    exe_name: &str,
) -> Result<StagedUpdate, UpdateError> {
    if is_zip_payload(archive_bytes) {
        let mut staged = stage(
            asset,
            archive_bytes,
            install_dir,
            exe_name,
            &crate::zip::ZipExtractor,
        )?;
        staged.pending_ctl = stage_ctl(archive_bytes, install_dir);
        Ok(staged)
    } else {
        stage(
            asset,
            archive_bytes,
            install_dir,
            exe_name,
            &PlainFileExtractor,
        )
    }
}

/// Extracts the bundled `postboxctl.exe` beside the live one. Best effort: the app update must
/// never fail over its command line tool, so any problem here only means no new tool.
fn stage_ctl(archive_bytes: &[u8], install_dir: &Path) -> Option<PathBuf> {
    let pending = pending_exe_path(install_dir, CTL_ASSET_NAME);
    let _ = std::fs::remove_file(&pending);
    let entry = find_zip_entry(archive_bytes, CTL_ASSET_NAME)?;
    let payload = extract_entry(archive_bytes, &entry).ok()?;
    if std::fs::write(&pending, payload).is_err() {
        let _ = std::fs::remove_file(&pending);
        return None;
    }
    Some(pending)
}

/// `true` when the download is a zip, so it must go through the zip reader.
fn is_zip_payload(archive_bytes: &[u8]) -> bool {
    archive_bytes.starts_with(b"PK\x03\x04")
}

/// Deletes a staged download and its extracted executable, for a release that a newer one
/// has replaced. The live binary is never touched.
pub fn discard(staged: &StagedUpdate) {
    let _ = std::fs::remove_file(&staged.staged_archive);
    let _ = std::fs::remove_file(&staged.pending_exe);
    if let Some(pending_ctl) = &staged.pending_ctl {
        let _ = std::fs::remove_file(pending_ctl);
    }
}

/// Deletes the files of a superseded staged release, skipping any path the new release now
/// owns.
///
/// Both releases usually live at the same names beside the install directory, and the newer
/// one has already overwritten them, so removing by name would delete the fresh download.
pub fn discard_replaced(previous: &StagedUpdate, current: &StagedUpdate) {
    let previous_paths = [&previous.staged_archive, &previous.pending_exe];
    for path in previous_paths.into_iter().chain(&previous.pending_ctl) {
        if path == &current.staged_archive
            || path == &current.pending_exe
            || Some(path) == current.pending_ctl.as_ref()
        {
            continue;
        }
        let _ = std::fs::remove_file(path);
    }
}

/// Steps 4-6: move the live binary aside, move the staged one in and clean up.
///
/// A failed swap restores the backup. If restoring also fails, the error reports the backup
/// path so the previous executable can be recovered.
///
/// Moving the running binary to `postbox.exe.old` needs that name free. When an earlier
/// `postbox.exe.old` is still held by the process that is exiting, or by an AV scanner, the
/// move fails and so would the install, so the live binary goes to a PID-tagged fallback
/// beside it instead and the swap carries on.
pub fn commit(
    staged: &StagedUpdate,
    replacer: &dyn AtomicReplacer,
) -> Result<InstallReport, UpdateError> {
    if !staged.pending_exe.exists() {
        return Err(UpdateError::MissingExecutable);
    }
    let live = staged.install_dir.join(&staged.exe_name);
    let mut backup = backup_exe_path(&staged.install_dir, &staged.exe_name);
    if live.exists() {
        backup = move_aside(replacer, staged, &live, &backup)?;
    }

    swap_with_rollback(replacer, &staged.pending_exe, &live, &backup)?;

    // A `postboxctl.exe` that is running right now keeps its old build until the next update.
    if let Some(pending_ctl) = &staged.pending_ctl {
        let live_ctl = staged.install_dir.join(CTL_ASSET_NAME);
        if replacer.replace(pending_ctl, &live_ctl).is_err() {
            let _ = std::fs::remove_file(pending_ctl);
        }
    }

    let _ = std::fs::remove_file(&staged.staged_archive);

    Ok(InstallReport {
        staged_archive: None,
        verified_sha256: staged.sha256.clone(),
        backup: backup.exists().then_some(backup),
        installed_exe: live,
    })
}

/// Moves the live binary to `backup`, falling back to a unique name when that one is taken.
fn move_aside(
    replacer: &dyn AtomicReplacer,
    staged: &StagedUpdate,
    live: &Path,
    backup: &Path,
) -> Result<PathBuf, UpdateError> {
    let _ = std::fs::remove_file(backup);
    let first = replacer.replace(live, backup);
    match first {
        Ok(()) => Ok(backup.to_path_buf()),
        // A stale backup still on disk is the only reason to look for another name: without
        // one, the failure is real and the install reports it instead of swapping blind.
        Err(err) if backup.exists() => {
            let fallback =
                unique_backup_path(&staged.install_dir, &staged.exe_name, std::process::id())
                    .ok_or_else(|| UpdateError::Io(err.to_string()))?;
            let _ = std::fs::remove_file(&fallback);
            replacer.replace(live, &fallback)?;
            Ok(fallback)
        }
        Err(err) => Err(err.into()),
    }
}

/// Runs the whole install with injected pieces and no network.
///
/// `download` returns the archive bytes; every side effect goes through a trait so tests
/// drive real files on Linux.
pub fn install(
    asset: &UpdateAsset,
    archive_bytes: &[u8],
    install_dir: &Path,
    exe_name: &str,
    extractor: &dyn ArchiveExtractor,
    replacer: &dyn AtomicReplacer,
) -> Result<InstallReport, UpdateError> {
    let staged = stage(asset, archive_bytes, install_dir, exe_name, extractor)?;
    commit(&staged, replacer)
}

fn asset_asset_name(asset: &UpdateAsset) -> String {
    asset
        .url
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(postbox_core::update::WINDOWS_ASSET)
        .to_owned()
}

// ---------------------------------------------------------------------------
// Portable implementations
// ---------------------------------------------------------------------------

/// `MoveFileExW(..., REPLACE_EXISTING | WRITE_THROUGH)` on Windows, `rename` elsewhere.
#[derive(Debug, Default, Clone, Copy)]
pub struct NativeReplacer;

impl AtomicReplacer for NativeReplacer {
    fn replace(&self, staged: &Path, target: &Path) -> Result<(), PlatformError> {
        #[cfg(windows)]
        {
            crate::win::updater::move_replace(staged, target)
        }
        #[cfg(not(windows))]
        {
            std::fs::rename(staged, target).map_err(PlatformError::Io)
        }
    }
}

impl ArchiveExtractor for Box<dyn ArchiveExtractor> {
    fn extract_executable(&self, archive: &Path, dest: &Path) -> Result<PathBuf, PlatformError> {
        (**self).extract_executable(archive, dest)
    }
}

impl AtomicReplacer for Box<dyn AtomicReplacer> {
    fn replace(&self, staged: &Path, target: &Path) -> Result<(), PlatformError> {
        (**self).replace(staged, target)
    }
}

/// Plain `std::fs` extractor for a directory of files, used by tests and by the non-Windows
/// build. The Windows build uses `crate::win::updater::ZipExtractor`.
#[derive(Debug, Default, Clone, Copy)]
pub struct PlainFileExtractor;

impl ArchiveExtractor for PlainFileExtractor {
    fn extract_executable(&self, archive: &Path, dest: &Path) -> Result<PathBuf, PlatformError> {
        // The archive is a single file here, which keeps the tests honest about the copy step
        // without needing a zip writer in the test path.
        std::fs::copy(archive, dest)?;
        Ok(dest.to_path_buf())
    }
}

/// Records the relaunch instead of spawning, for tests and for headless checks.
#[derive(Debug, Default)]
pub struct MockRelauncher {
    calls: std::sync::Mutex<Vec<(PathBuf, Vec<String>)>>,
}

impl MockRelauncher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn calls(&self) -> Vec<(PathBuf, Vec<String>)> {
        self.calls.lock().map(|c| c.clone()).unwrap_or_default()
    }
}

impl Relauncher for MockRelauncher {
    fn relaunch(&self, exe: &Path, args: &[String]) -> Result<(), PlatformError> {
        self.calls
            .lock()
            .map_err(|_| PlatformError::OsUnavailable)?
            .push((exe.to_path_buf(), args.to_vec()));
        Ok(())
    }
}

/// Spawns the installed binary detached, so the old process can exit.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcessRelauncher;

impl Relauncher for ProcessRelauncher {
    fn relaunch(&self, exe: &Path, args: &[String]) -> Result<(), PlatformError> {
        std::process::Command::new(exe)
            .args(args)
            .spawn()
            .map(|_| ())
            .map_err(PlatformError::Io)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use postbox_core::update::{Version, digest_hex};
    use std::sync::Mutex;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "postbox-update-{tag}-{}-{}",
            std::process::id(),
            postbox_core::update::digest_hex(tag.as_bytes())
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn updater_log_creates_appends_and_replaces_an_oversized_file() {
        let dir = temp_dir("log");
        let path = dir.join("updater.log");
        append_updater_log(&dir, "first check");
        let first = std::fs::read_to_string(&path).unwrap();
        let (timestamp, message) = first.trim_end().split_once(' ').unwrap();
        assert!(timestamp.parse::<u64>().unwrap() > 0);
        assert_eq!(message, "first check");

        append_updater_log(&dir, "second check\nwith a newline");
        let appended = std::fs::read_to_string(&path).unwrap();
        assert!(appended.starts_with(&first));
        assert_eq!(appended.lines().count(), 2);
        assert!(appended.ends_with(" second check with a newline\n"));

        std::fs::write(&path, vec![b'x'; 64 * 1024 + 1]).unwrap();
        append_updater_log(&dir, "after truncation");
        let truncated = std::fs::read_to_string(&path).unwrap();
        assert_eq!(truncated.lines().count(), 1);
        assert!(truncated.ends_with(" after truncation\n"));
        assert!(truncated.len() < 64 * 1024);

        // A bad data directory must never turn logging into an updater failure.
        append_updater_log(&path, "not a directory");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), truncated);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn asset_for(bytes: &[u8]) -> UpdateAsset {
        UpdateAsset {
            tag: "v0.2.0".into(),
            version: Version::new(0, 2, 0),
            url: "https://example.invalid/postbox-windows-x64.zip".into(),
            sha256: digest_hex(bytes),
            size: bytes.len() as u64,
            notes: String::new(),
        }
    }

    struct FailingReplacer {
        calls: Mutex<Vec<(PathBuf, PathBuf)>>,
        fail_calls: Vec<usize>,
    }

    impl FailingReplacer {
        fn new(fail_calls: &[usize]) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                fail_calls: fail_calls.to_vec(),
            }
        }
    }

    impl AtomicReplacer for FailingReplacer {
        fn replace(&self, staged: &Path, target: &Path) -> Result<(), PlatformError> {
            let should_fail = {
                let mut calls = self.calls.lock().unwrap();
                calls.push((staged.to_path_buf(), target.to_path_buf()));
                self.fail_calls.contains(&calls.len())
            };
            if should_fail {
                return Err(PlatformError::OsUnavailable);
            }
            assert!(
                !target.exists(),
                "the running exe must be moved aside first"
            );
            std::fs::rename(staged, target)?;
            Ok(())
        }
    }

    /// Refuses to move onto `locked`, the way Windows refuses a backup an exiting process or
    /// an AV scanner still holds, and records every call it was asked to make.
    struct LockedBackupReplacer {
        calls: Mutex<Vec<(PathBuf, PathBuf)>>,
        locked: PathBuf,
    }

    impl LockedBackupReplacer {
        fn new(locked: &Path) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                locked: locked.to_path_buf(),
            }
        }
    }

    impl AtomicReplacer for LockedBackupReplacer {
        fn replace(&self, staged: &Path, target: &Path) -> Result<(), PlatformError> {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push((staged.to_path_buf(), target.to_path_buf()));
            }
            if target == self.locked {
                return Err(PlatformError::OsUnavailable);
            }
            assert!(
                !target.exists(),
                "the running exe must be moved aside first"
            );
            std::fs::rename(staged, target)?;
            Ok(())
        }
    }

    #[test]
    fn staging_verifies_the_download_and_never_touches_the_live_binary() {
        let dir = temp_dir("stage");
        let live = dir.join("postbox.exe");
        std::fs::write(&live, b"installed build").unwrap();
        let bytes = b"downloaded build";

        let staged = stage(
            &asset_for(bytes),
            bytes,
            &dir,
            "postbox.exe",
            &PlainFileExtractor,
        )
        .expect("staging succeeds");

        assert_eq!(staged.tag, "v0.2.0");
        assert_eq!(staged.sha256, digest_hex(bytes));
        assert!(staged.staged_archive.exists(), "the archive waits on disk");
        assert_eq!(std::fs::read(&staged.pending_exe).unwrap(), bytes);
        assert_eq!(
            std::fs::read(&live).unwrap(),
            b"installed build",
            "the running binary is untouched until the restart click"
        );
        assert!(!backup_exe_path(&dir, "postbox.exe").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn staging_a_bad_hash_fails_closed_and_leaves_no_pending_binary() {
        let dir = temp_dir("stagebad");
        let live = dir.join("postbox.exe");
        std::fs::write(&live, b"installed build").unwrap();
        let mut asset = asset_for(b"expected bytes");
        asset.size = 0; // exercise the digest check on its own

        let err = stage(
            &asset,
            b"tampered bytes",
            &dir,
            "postbox.exe",
            &PlainFileExtractor,
        )
        .expect_err("a bad digest is refused");

        assert!(matches!(err, UpdateError::DigestMismatch { .. }), "{err:?}");
        assert_eq!(std::fs::read(&live).unwrap(), b"installed build");
        assert!(!pending_exe_path(&dir, "postbox.exe").exists());
        let archive = staged_archive_path(&dir, "postbox-windows-x64.zip");
        assert!(!archive.exists(), "the refused archive is cleaned up");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn committing_a_staged_update_swaps_it_in_and_cleans_the_archive() {
        let dir = temp_dir("commit");
        let live = dir.join("postbox.exe");
        std::fs::write(&live, b"old build").unwrap();
        let bytes = b"new build bytes";
        let staged = stage(
            &asset_for(bytes),
            bytes,
            &dir,
            "postbox.exe",
            &PlainFileExtractor,
        )
        .unwrap();

        let backup = backup_exe_path(&dir, "postbox.exe");
        std::fs::write(&backup, b"stale backup").unwrap();
        let replacer = FailingReplacer::new(&[]);
        let report = commit(&staged, &replacer).expect("the restart click commits");

        assert_eq!(
            *replacer.calls.lock().unwrap(),
            vec![
                (live.clone(), backup),
                (staged.pending_exe.clone(), live.clone()),
            ]
        );

        assert_eq!(std::fs::read(&live).unwrap(), bytes);
        assert_eq!(report.installed_exe, live);
        assert_eq!(report.verified_sha256, digest_hex(bytes));
        assert!(!staged.staged_archive.exists(), "the archive is cleaned up");
        assert!(!staged.pending_exe.exists(), "the pending exe was moved");
        let backup = report.backup.expect("the previous build is kept");
        assert_eq!(std::fs::read(&backup).unwrap(), b"old build");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn committing_a_staged_update_whose_pending_exe_vanished_fails_closed() {
        let dir = temp_dir("commitgone");
        let live = dir.join("postbox.exe");
        std::fs::write(&live, b"old build").unwrap();
        let bytes = b"new build bytes";
        let staged = stage(
            &asset_for(bytes),
            bytes,
            &dir,
            "postbox.exe",
            &PlainFileExtractor,
        )
        .unwrap();
        std::fs::remove_file(&staged.pending_exe).unwrap();

        let err = commit(&staged, &NativeReplacer).expect_err("nothing to swap in");
        assert!(matches!(err, UpdateError::MissingExecutable), "{err:?}");
        assert_eq!(std::fs::read(&live).unwrap(), b"old build");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_good_update_installs_and_keeps_a_backup() {
        let dir = temp_dir("good");
        let live = dir.join("postbox.exe");
        std::fs::write(&live, b"old build").unwrap();
        let bytes = b"new build bytes";

        let report = install(
            &asset_for(bytes),
            bytes,
            &dir,
            "postbox.exe",
            &PlainFileExtractor,
            &NativeReplacer,
        )
        .expect("install succeeds");

        assert_eq!(std::fs::read(&live).unwrap(), bytes);
        assert_eq!(report.installed_exe, live);
        assert_eq!(report.verified_sha256, digest_hex(bytes));
        let backup = report.backup.expect("a backup of the old build exists");
        assert_eq!(std::fs::read(&backup).unwrap(), b"old build");
        assert!(!dir.join("postbox.exe.staged").exists());
        assert!(!pending_exe_path(&dir, "postbox.exe").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bad_hash_is_refused_and_the_installed_binary_is_untouched() {
        let dir = temp_dir("badhash");
        let live = dir.join("postbox.exe");
        std::fs::write(&live, b"installed build").unwrap();
        let mut asset = asset_for(b"expected bytes");
        asset.size = 0; // exercise the digest check on its own
        let err = install(
            &asset,
            b"tampered bytes",
            &dir,
            "postbox.exe",
            &PlainFileExtractor,
            &NativeReplacer,
        )
        .expect_err("a bad digest is refused");
        assert!(matches!(err, UpdateError::DigestMismatch { .. }), "{err:?}");
        assert_eq!(
            std::fs::read(&live).unwrap(),
            b"installed build",
            "the live binary must not change"
        );
        assert!(
            !dir.join("postbox.exe.staged").exists(),
            "the refused download is cleaned up"
        );
        assert!(!backup_exe_path(&dir, "postbox.exe").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_short_download_is_refused_before_any_files_are_written() {
        let dir = temp_dir("size");
        let mut asset = asset_for(b"12345678");
        asset.size = 9_999;
        let err = install(
            &asset,
            b"1234",
            &dir,
            "postbox.exe",
            &PlainFileExtractor,
            &NativeReplacer,
        )
        .expect_err("a truncated download is refused");
        assert!(
            matches!(
                err,
                UpdateError::SizeMismatch {
                    expected: 9_999,
                    actual: 4
                }
            ),
            "{err:?}"
        );
        assert!(!dir.join("postbox.exe").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_second_move_restores_the_backup() {
        let dir = temp_dir("rollback");
        let live = dir.join("postbox.exe");
        std::fs::write(&live, b"installed build").unwrap();
        let bytes = b"new build";
        let replacer = FailingReplacer::new(&[2]);

        let err = install(
            &asset_for(bytes),
            bytes,
            &dir,
            "postbox.exe",
            &PlainFileExtractor,
            &replacer,
        )
        .expect_err("the swap fails");

        match err {
            UpdateError::SwapFailedRolledBack(_) => {}
            other => panic!("expected a rollback, got {other:?}"),
        }
        assert_eq!(
            std::fs::read(&live).unwrap(),
            b"installed build",
            "the previous build is restored"
        );
        let backup = backup_exe_path(&dir, "postbox.exe");
        let pending = pending_exe_path(&dir, "postbox.exe");
        assert_eq!(
            *replacer.calls.lock().unwrap(),
            vec![
                (live.clone(), backup.clone()),
                (pending.clone(), live.clone()),
                (backup.clone(), live),
            ]
        );
        assert!(!backup.exists());
        assert_eq!(std::fs::read(pending).unwrap(), bytes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_backup_move_leaves_the_live_binary_untouched() {
        let dir = temp_dir("untouched");
        let live = dir.join("postbox.exe");
        std::fs::write(&live, b"installed build").unwrap();
        let bytes = b"new build";
        let replacer = FailingReplacer::new(&[1, 2]);

        let err = install(
            &asset_for(bytes),
            bytes,
            &dir,
            "postbox.exe",
            &PlainFileExtractor,
            &replacer,
        )
        .expect_err("a failed backup move is reported");
        assert!(matches!(err, UpdateError::Io(_)), "{err:?}");
        assert_eq!(std::fs::read(&live).unwrap(), b"installed build");
        assert_eq!(
            *replacer.calls.lock().unwrap(),
            vec![(live, backup_exe_path(&dir, "postbox.exe"))]
        );
        assert_eq!(
            std::fs::read(pending_exe_path(&dir, "postbox.exe")).unwrap(),
            bytes
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_rollback_that_also_fails_reports_where_the_backup_is() {
        let dir = temp_dir("rollbackfail");
        let live = dir.join("postbox.exe");
        std::fs::write(&live, b"installed build").unwrap();
        let bytes = b"new build";
        let replacer = FailingReplacer::new(&[1, 2]);
        // Delete the live binary to simulate a replace that removed it and then failed.
        let pending = pending_exe_path(&dir, "postbox.exe");
        std::fs::write(&pending, bytes).unwrap();
        let backup = backup_exe_path(&dir, "postbox.exe");
        std::fs::write(&backup, b"installed build").unwrap();
        std::fs::remove_file(&live).unwrap();

        let err =
            swap_with_rollback(&replacer, &pending, &live, &backup).expect_err("both steps fail");
        match err {
            UpdateError::SwapFailedRollbackFailed { backup: path, .. } => {
                assert_eq!(path.as_deref(), Some(backup.as_path()));
            }
            other => panic!("expected a failed rollback, got {other:?}"),
        }
        assert!(backup.exists(), "the backup is still on disk");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_successful_swap_leaves_exactly_one_runnable_binary() {
        let dir = temp_dir("oneswap");
        let live = dir.join("postbox.exe");
        std::fs::write(&live, b"installed build").unwrap();
        let pending = pending_exe_path(&dir, "postbox.exe");
        std::fs::write(&pending, b"new build").unwrap();
        let backup = backup_exe_path(&dir, "postbox.exe");
        std::fs::write(&backup, b"installed build").unwrap();

        swap_with_rollback(&NativeReplacer, &pending, &live, &backup).unwrap();
        assert_eq!(std::fs::read(&live).unwrap(), b"new build");
        assert!(!pending.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_backup_removes_only_the_old_binary_and_is_repeatable() {
        let dir = temp_dir("cleanup");
        let live = dir.join("postbox.exe");
        let backup = dir.join("postbox.exe.old");
        let pending = pending_exe_path(&dir, "postbox.exe");
        std::fs::write(&live, b"new build").unwrap();
        std::fs::write(&backup, b"old build").unwrap();
        std::fs::write(&pending, b"pending build").unwrap();

        cleanup_backup(&dir, "postbox.exe");
        cleanup_backup(&dir, "postbox.exe");

        assert!(!backup.exists());
        assert_eq!(std::fs::read(&live).unwrap(), b"new build");
        assert_eq!(std::fs::read(&pending).unwrap(), b"pending build");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_backup_ignores_removal_errors() {
        let dir = temp_dir("cleanup-error");
        let backup = dir.join("postbox.exe.old");
        std::fs::create_dir(&backup).unwrap();

        cleanup_backup(&dir, "postbox.exe");

        assert!(backup.is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn staging_paths_stay_beside_the_install_directory() {
        let dir = Path::new(r"C:\Program Files\Postbox");
        let staged = staged_archive_path(dir, "postbox-windows-x64.zip");
        assert_eq!(staged, dir.join("postbox-windows-x64.zip.staged"));
        assert_eq!(
            pending_exe_path(dir, "postbox.exe"),
            dir.join("postbox.exe.staged.exe")
        );
        assert_eq!(
            backup_exe_path(dir, "postbox.exe"),
            dir.join("postbox.exe.old")
        );
        assert_eq!(staged.parent(), Some(dir), "same volume as the live binary");
    }

    #[test]
    fn the_relaunch_hook_receives_the_installed_binary() {
        let launcher = MockRelauncher::new();
        let exe = Path::new(r"C:\Program Files\Postbox\postbox.exe");
        launcher.relaunch(exe, &["--restored".into()]).unwrap();
        let calls = launcher.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, exe);
        assert_eq!(calls[0].1, vec!["--restored".to_owned()]);
    }

    /// A one-entry stored zip, so this module needs no archive builder from the zip tests.
    fn stored_zip(name: &str, payload: &[u8]) -> Vec<u8> {
        stored_zip_of(&[(name, payload)])
    }

    fn stored_zip_of(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, payload) in files {
            let crc = crc32fast::hash(payload);
            let local_offset = out.len() as u32;
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes()); // version needed
            out.extend_from_slice(&0u16.to_le_bytes()); // flags: sizes are in the header
            out.extend_from_slice(&0u16.to_le_bytes()); // method: stored
            out.extend_from_slice(&[0u8; 4]); // time, date
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(payload);

            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&[0u8; 4]);
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            central.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&[0u8; 12]);
            central.extend_from_slice(&local_offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }

        let central_offset = out.len();
        out.extend_from_slice(&central);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&[0u8; 4]);
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(central.len() as u32).to_le_bytes());
        out.extend_from_slice(&(central_offset as u32).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn a_release_zip_updates_postboxctl_only_when_it_carries_one() {
        for with_ctl in [true, false] {
            let dir = temp_dir(&format!("ctl-{with_ctl}"));
            std::fs::write(dir.join("postbox.exe"), b"old app").unwrap();
            std::fs::write(dir.join("postboxctl.exe"), b"old ctl").unwrap();
            let mut files = vec![("postbox.exe", b"new app".as_slice())];
            if with_ctl {
                files.push(("postboxctl.exe", b"new ctl"));
            }
            let archive = stored_zip_of(&files);
            let asset = asset_for(&archive);

            let staged = stage_release(&asset, &archive, &dir, "postbox.exe").unwrap();
            assert_eq!(staged.pending_ctl.is_some(), with_ctl);
            let live_ctl = || std::fs::read(dir.join("postboxctl.exe")).unwrap();
            assert_eq!(live_ctl(), b"old ctl", "staging leaves the live tool alone");

            commit(&staged, &NativeReplacer).unwrap();
            assert_eq!(std::fs::read(dir.join("postbox.exe")).unwrap(), b"new app");
            let expected: &[u8] = if with_ctl { b"new ctl" } else { b"old ctl" };
            assert_eq!(live_ctl(), expected);
            assert!(!pending_exe_path(&dir, "postboxctl.exe").exists());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_busy_postboxctl_never_fails_the_app_update() {
        let dir = temp_dir("ctlbusy");
        std::fs::write(dir.join("postbox.exe"), b"old app").unwrap();
        let archive = stored_zip_of(&[("postbox.exe", b"new app"), ("postboxctl.exe", b"ctl")]);
        let asset = asset_for(&archive);
        let staged = stage_release(&asset, &archive, &dir, "postbox.exe").unwrap();
        // Moves: the live app aside, the new app in, then the tool, which fails.
        let replacer = FailingReplacer::new(&[3]);

        commit(&staged, &replacer).expect("the app update still succeeds");

        assert_eq!(std::fs::read(dir.join("postbox.exe")).unwrap(), b"new app");
        assert!(!dir.join("postboxctl.exe").exists());
        assert!(!pending_exe_path(&dir, "postboxctl.exe").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_zip_payload_is_unpacked_on_every_os() {
        // The regression: this decision used to follow the build target, so the same real
        // release archive staged on Linux and failed on Windows.
        let dir = temp_dir("stagezip");
        std::fs::write(dir.join("postbox.exe"), b"installed build").unwrap();
        let payload = b"the new build inside the release zip";
        let archive = stored_zip("postbox.exe", payload);
        let asset = asset_for(&archive);

        let staged = stage_release(&asset, &archive, &dir, "postbox.exe").expect("zip stages");

        assert_eq!(std::fs::read(&staged.pending_exe).unwrap(), payload);
        assert_eq!(
            std::fs::read(dir.join("postbox.exe")).unwrap(),
            b"installed build",
            "the live binary is still untouched"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_plain_payload_is_copied_on_every_os() {
        // A manifest may serve the executable itself rather than a zip. The digest check
        // already proved the bytes, so the reader must not refuse them for lacking a zip
        // header, which is what the Windows-only extractor used to do.
        let dir = temp_dir("stageplain");
        std::fs::write(dir.join("postbox.exe"), b"installed build").unwrap();
        let bytes = b"a plain release binary";
        let asset = asset_for(bytes);

        let staged = stage_release(&asset, bytes, &dir, "postbox.exe").expect("plain stages");

        assert_eq!(std::fs::read(&staged.pending_exe).unwrap(), bytes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_locked_backup_falls_back_to_a_unique_pid_tagged_copy() {
        // An older `postbox.exe.old` still held by the process that is exiting (or by an AV
        // scanner) cannot be removed and cannot be replaced, which is what fails the install.
        // The live binary must go to a unique fallback beside it instead.
        let dir = temp_dir("backupfallback");
        let live = dir.join("postbox.exe");
        let backup = backup_exe_path(&dir, "postbox.exe");
        let bytes = b"new build bytes";
        std::fs::write(&live, b"old build").unwrap();
        // A directory stands in for a file another process holds open: `remove_file` fails.
        std::fs::create_dir(&backup).unwrap();
        let staged = stage(
            &asset_for(bytes),
            bytes,
            &dir,
            "postbox.exe",
            &PlainFileExtractor,
        )
        .unwrap();

        let replacer = LockedBackupReplacer::new(&backup);
        let report = commit(&staged, &replacer).expect("the install still commits");

        assert_eq!(std::fs::read(&live).unwrap(), bytes);
        let fallback = report.backup.expect("the previous build is kept");
        assert_ne!(fallback, backup, "it never overwrites the locked backup");
        let name = fallback.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with("postbox.exe.old."),
            "the fallback is PID tagged beside the live binary: {name}"
        );
        assert_eq!(fallback.parent(), Some(dir.as_path()));
        assert_eq!(std::fs::read(&fallback).unwrap(), b"old build");
        assert!(
            backup.exists(),
            "the locked backup is left where it was, never deleted"
        );

        cleanup_backup(&dir, "postbox.exe");
        assert!(
            !fallback.exists(),
            "the PID-tagged fallback is cleaned up too"
        );
        assert_eq!(std::fs::read(&live).unwrap(), bytes);
        let _ = std::fs::remove_dir(&backup);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_backup_removes_both_backup_names_and_touches_nothing_else() {
        let dir = temp_dir("cleanupboth");
        let live = dir.join("postbox.exe");
        let backup = backup_exe_path(&dir, "postbox.exe");
        let fallback = dir.join("postbox.exe.old.4321");
        let second_fallback = dir.join("postbox.exe.old.1234.2");
        let unrelated = dir.join("postboxctl.exe");
        let notes = dir.join("notes.txt");
        for (path, body) in [
            (&live, b"new build".as_slice()),
            (&backup, b"old build".as_slice()),
            (&fallback, b"fallback".as_slice()),
            (&second_fallback, b"second fallback".as_slice()),
            (&unrelated, b"ctl".as_slice()),
            (&notes, b"read me".as_slice()),
        ] {
            std::fs::write(path, body).unwrap();
        }

        cleanup_backup(&dir, "postbox.exe");

        assert!(!backup.exists(), "the plain backup is removed");
        assert!(!fallback.exists(), "a PID-tagged backup is removed");
        assert!(!second_fallback.exists(), "a counted backup is removed");
        assert_eq!(std::fs::read(&live).unwrap(), b"new build");
        assert_eq!(std::fs::read(&unrelated).unwrap(), b"ctl");
        assert_eq!(std::fs::read(&notes).unwrap(), b"read me");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_backup_move_that_fails_without_a_stale_backup_is_still_an_error() {
        // The fallback exists for a locked older backup, not for swallowing real failures.
        let dir = temp_dir("backupnofallback");
        let live = dir.join("postbox.exe");
        let bytes = b"new build bytes";
        std::fs::write(&live, b"old build").unwrap();
        let staged = stage(
            &asset_for(bytes),
            bytes,
            &dir,
            "postbox.exe",
            &PlainFileExtractor,
        )
        .unwrap();
        let replacer = FailingReplacer::new(&[1]);

        let err = commit(&staged, &replacer).expect_err("the failed backup move is reported");
        assert!(matches!(err, UpdateError::Io(_)), "{err:?}");
        assert_eq!(std::fs::read(&live).unwrap(), b"old build");
        assert!(fallback_backup_paths(&dir, "postbox.exe").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_never_looks_outside_the_install_directory() {
        // A missing directory is a no-op, not an error: the first launch after an update can
        // happen after the install folder moved.
        let dir = temp_dir("cleanupmissing");
        cleanup_backup(&dir, "postbox.exe");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_download_accepts_the_manifest_digest_form() {
        let bytes = b"payload";
        let mut asset = asset_for(bytes);
        asset.sha256 = digest_hex(bytes);
        assert!(verify_download(bytes, &asset).is_ok());
        asset.sha256 = format!("sha256:{}", digest_hex(bytes));
        assert!(verify_download(bytes, &asset).is_ok());
        asset.sha256 = "0".repeat(64);
        assert!(verify_download(bytes, &asset).is_err());
    }
}
