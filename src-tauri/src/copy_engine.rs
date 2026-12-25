use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Instant, SystemTime};

use tauri::{AppHandle, Emitter, Manager, Runtime};
use walkdir::WalkDir;

use crate::checksum::{self, ChecksumAlgorithm, StreamingHasher};
use crate::dedup::{self, DuplicateAction};
use crate::mhl::{self, MhlFileEntry};
use crate::organize::{self, OrganizeSettings, TokenContext};
use crate::source_selection::SourceSelection;
use crate::transfer_log::{self, TransferLogEntry};

/// How thoroughly a transfer is checked for integrity.
/// - `Transfer`: no hashing, relies on the OS copy completing without an I/O error.
/// - `Source`: hash the source while streaming it (no extra read pass) and record it.
/// - `SourceAndDestination`: additionally re-reads the destination afterwards and
///   compares its hash to the source hash, catching corruption introduced during write.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VerificationMode {
    Transfer,
    Source,
    #[default]
    SourceAndDestination,
}

pub const SCAN_EVENT: &str = "copy-scan";
pub const PROGRESS_EVENT: &str = "copy-progress";
pub const COMPLETE_EVENT: &str = "copy-complete";
pub const CANCELLED_EVENT: &str = "copy-cancelled";
pub const BROKEN_MEDIA_EVENT: &str = "copy-broken-media";

/// OffShoot's transfer lanes use a 4–16 MB chunk. 8 MB is the research
/// default: large enough for sequential card reads, small enough to keep
/// one buffer per in-flight fan-out.
const CHUNK_SIZE: usize = 8 * 1024 * 1024;
const PROGRESS_THROTTLE: std::time::Duration = std::time::Duration::from_millis(200);
/// A file gets this many attempts total (1 initial + retries) before it's
/// reported as failed -- a transient read/write error (e.g. a flaky card
/// reader) often clears up if the source is simply read again.
pub(crate) const MAX_COPY_ATTEMPTS: u32 = 3;
pub(crate) const RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(200);

/// Pure decision extracted for testability -- never retries a cancelled
/// copy (the user asked it to stop, retrying would ignore that) or once
/// the attempt budget is spent.
fn should_retry_copy(attempt: u32, cancelled: bool) -> bool {
    attempt < MAX_COPY_ATTEMPTS && !cancelled
}

/// Deletes one source file once its copy is confirmed safe at the
/// destination (verified or an identical skip). A deletion failure (e.g. a
/// read-only card, or the file still open elsewhere) is recorded rather than
/// treated as a copy failure -- the destination copy is already good either way.
/// Returns false when the job was stopped before the source was deleted.
#[allow(clippy::too_many_arguments)]
fn try_move_delete_source(
    source_root: &Path,
    absolute: &Path,
    relative_display: &str,
    algorithm: ChecksumAlgorithm,
    expected_checksum: &str,
    cancel_flag: &AtomicBool,
    deleted_source_files: &mut Vec<String>,
    move_delete_failed: &mut Vec<FailedFile>,
) -> bool {
    match delete_verified_source(
        source_root,
        absolute,
        algorithm,
        expected_checksum,
        cancel_flag,
    ) {
        Ok(true) => deleted_source_files.push(relative_display.to_string()),
        Ok(false) => return false,
        Err(message) => move_delete_failed.push(FailedFile {
            path: relative_display.to_string(),
            message,
        }),
    }
    true
}

/// Re-hashes the source under its own name, then moves it aside for the brief
/// moment between the last check and the delete. The long read must not
/// happen under the temporary name: pulling the card then would strand the
/// clip under a name nobody recognises. Returns `false`, with the source
/// untouched, if the job was stopped first.
fn delete_verified_source(
    source_root: &Path,
    absolute: &Path,
    algorithm: ChecksumAlgorithm,
    expected_checksum: &str,
    cancel_flag: &AtomicBool,
) -> Result<bool, String> {
    let stopped = || cancel_flag.load(Ordering::SeqCst);
    if stopped() {
        return Ok(false);
    }
    let size_and_time = |path: &Path| {
        fs::metadata(path).and_then(|meta| Ok((meta.len(), meta.modified()?)))
    };
    let before = crate::path_safety::revalidate_source(source_root, absolute)
        .and_then(|()| size_and_time(absolute))
        .map_err(|err| format!("could not revalidate source before deletion: {err}"))?;
    match checksum::hash_file_dual_cancellable(absolute, algorithm, None, &stopped) {
        Ok((hash, _)) if hash.eq_ignore_ascii_case(expected_checksum) => {}
        Ok(_) => return Err("source changed after verification; refusing to delete it".to_string()),
        Err(_) if stopped() => return Ok(false),
        Err(err) => return Err(format!("could not re-verify source before deletion: {err}")),
    }
    if stopped() {
        return Ok(false);
    }

    let quarantine = absolute.with_file_name(format!(
        "{}.{}.ofkit-move-check",
        absolute.file_name().unwrap_or_default().to_string_lossy(),
        uuid::Uuid::new_v4()
    ));
    crate::path_safety::revalidate_source(source_root, &quarantine)
        .and_then(|()| fs::rename(absolute, &quarantine))
        .map_err(|err| format!("could not secure source before deletion: {err}"))?;
    let removed = crate::path_safety::revalidate_source(source_root, &quarantine)
        .and_then(|()| size_and_time(&quarantine))
        .and_then(|after| {
            if after == before {
                fs::remove_file(&quarantine)
            } else {
                Err(std::io::Error::other(
                    "source changed after verification; refusing to delete it",
                ))
            }
        });
    let Err(err) = removed else {
        return Ok(true);
    };
    match restore_quarantined_source(source_root, &quarantine, absolute) {
        Ok(()) => Err(format!("could not delete the source: {err}")),
        Err(restore_err) => Err(format!(
            "could not delete the source: {err}; it could not be renamed back either \
             ({restore_err}) and is now named {}",
            quarantine.display()
        )),
    }
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ProgressPayload {
    pub job_id: String,
    pub current_file: String,
    pub bytes_copied: u64,
    pub total_bytes: u64,
    pub files_copied: u64,
    pub total_files: u64,
    pub bytes_per_sec: u64,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct FailedFile {
    pub path: String,
    pub message: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct VerifiedFile {
    pub path: String,
    pub checksum: String,
    pub algorithm: ChecksumAlgorithm,
    pub legacy_checksum: Option<String>,
    pub legacy_algorithm: Option<ChecksumAlgorithm>,
}

/// A file that already existed at the destination with the same name, size,
/// and modified time -- treated as already offloaded and not copied again.
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SkippedFile {
    pub path: String,
}

/// A file that collided on name with a different file already at the
/// destination (different size or modified time), so it was copied under a
/// new name instead of overwriting.
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct RenamedFile {
    pub original_path: String,
    pub renamed_to: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ScanPayload {
    pub job_id: String,
    pub total_files: u64,
    pub total_bytes: u64,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct CompletePayload {
    pub job_id: String,
    pub files_copied: u64,
    pub bytes_copied: u64,
    pub failed_files: Vec<FailedFile>,
    pub verified_files: Vec<VerifiedFile>,
    pub skipped_files: Vec<SkippedFile>,
    pub renamed_files: Vec<RenamedFile>,
    pub deleted_source_files: Vec<String>,
    pub move_delete_failed: Vec<FailedFile>,
    /// Source-relative paths of every 0-byte file found on the source,
    /// whether or not the job actually paused on them (empty when
    /// `auto_continue_on_broken_media` was on or none were found).
    pub broken_media_files: Vec<String>,
    /// OffShoot's "Missing Files Detection": destination-relative paths this
    /// job copied or skipped-as-duplicate, but that a final presence sweep
    /// couldn't find on disk after a clean (non-cancelled) transfer. Distinct
    /// from `failed_files` (already-known copy errors) and from a manual
    /// Verify MHL pass -- this is a pure presence check, not a re-hash.
    pub missing_files: Vec<String>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct CancelledPayload {
    pub job_id: String,
}

/// Emitted once, right before the copy loop starts, when one or more 0-byte
/// files are found on the source -- a common symptom of a card that dropped
/// out mid-recording. The job blocks (see `JobRegistry::wait_for_broken_media_decision`)
/// until the frontend resolves it, unless `auto_continue_on_broken_media` skips
/// the alert entirely.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct BrokenMediaPayload {
    pub job_id: String,
    pub files: Vec<String>,
}

/// Result of a finished (or cancelled) copy job, Tauri-agnostic so it can be
/// asserted on directly in unit tests.
#[derive(Clone, Default)]
pub struct CopyOutcome {
    pub cancelled: bool,
    pub files_copied: u64,
    pub bytes_copied: u64,
    pub failed_files: Vec<FailedFile>,
    pub verified_files: Vec<VerifiedFile>,
    pub skipped_files: Vec<SkippedFile>,
    pub renamed_files: Vec<RenamedFile>,
    /// One entry per successfully (and, when verification ran, successfully
    /// verified) copied file -- feeds the MHL written at the destination root.
    pub mhl_entries: Vec<MhlFileEntry>,
    /// Source-relative paths removed from `source` after `move_after_transfer`
    /// confirmed each one was safely verified (or already identical) at the
    /// destination.
    pub deleted_source_files: Vec<String>,
    /// A file whose copy succeeded (and was verified) but whose *source* copy
    /// could not be deleted -- e.g. the card is read-only or the file is
    /// still open elsewhere. Never treated as a copy failure: the data is
    /// safely at the destination either way.
    pub move_delete_failed: Vec<FailedFile>,
    /// Source-relative paths of every 0-byte file found on the source. See
    /// `BrokenMediaPayload`.
    pub broken_media_files: Vec<String>,
    /// See `CompletePayload::missing_files`.
    pub missing_files: Vec<String>,
}

/// Destination for scan/progress notifications. Kept separate from Tauri so
/// the copy core can be unit tested without spinning up an app runtime.
pub trait ProgressSink {
    fn on_scan(&self, total_files: u64, total_bytes: u64);
    fn on_progress(&self, payload: ProgressPayload);
    /// Called once, before the copy loop starts, when broken (0-byte) source
    /// files were found and the job isn't set to auto-continue past them.
    /// Returns `true` to proceed with the copy, `false` to abort it. The
    /// default (used by every sink that doesn't need real gating, e.g. tests)
    /// always continues.
    fn on_broken_media(&self, _files: &[String]) -> bool {
        true
    }
}

/// Blocks a job past a Broken Media alert until the frontend resolves it
/// (Continue/Cancel), or its cancel flag fires while still waiting. Mirrors
/// `crate::queue::JobQueue`'s condvar-gate shape, just keyed by decision
/// instead of admission.
#[derive(Default)]
struct BrokenMediaGate {
    decisions: Mutex<HashMap<String, Option<bool>>>,
    condvar: Condvar,
}

impl BrokenMediaGate {
    fn wait_for_decision(&self, job_id: &str, cancel_flag: &AtomicBool) -> bool {
        let mut decisions = self.decisions.lock().unwrap();
        decisions.insert(job_id.to_string(), None);
        loop {
            if cancel_flag.load(Ordering::SeqCst) {
                decisions.remove(job_id);
                return false;
            }
            if let Some(decision) = decisions.get(job_id).copied().flatten() {
                decisions.remove(job_id);
                return decision;
            }
            decisions = self.condvar.wait(decisions).unwrap();
        }
    }

    fn resolve(&self, job_id: &str, proceed: bool) {
        let mut decisions = self.decisions.lock().unwrap();
        if let Some(slot) = decisions.get_mut(job_id) {
            *slot = Some(proceed);
        }
        self.condvar.notify_all();
    }

    fn notify_all(&self) {
        // Holding the lock closes the gap between a waiter checking its cancel
        // flag and going to sleep, where a wake-up would be lost.
        let _decisions = self.decisions.lock().unwrap();
        self.condvar.notify_all();
    }
}

/// Tracks cancellation flags for in-flight copy jobs, keyed by job id,
/// keeps the system awake for as long as any of them are running, and gates
/// when each one's copy work may actually begin per the configured queue mode.
#[derive(Default)]
pub struct JobRegistry {
    cancel_flags: Mutex<HashMap<String, Arc<AtomicBool>>>,
    sleep_guard: crate::power::SleepGuard,
    job_queue: crate::queue::JobQueue,
    broken_media_gate: BrokenMediaGate,
}

impl JobRegistry {
    pub fn register(&self, job_id: String) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        self.cancel_flags
            .lock()
            .unwrap()
            .insert(job_id, flag.clone());
        self.sleep_guard.job_started();
        flag
    }

    /// Returns true if a job with this id was found and signalled to stop.
    pub fn cancel(&self, job_id: &str) -> bool {
        match self.cancel_flags.lock().unwrap().get(job_id) {
            Some(flag) => {
                flag.store(true, Ordering::SeqCst);
                // Wakes it immediately if it's still waiting in the queue or
                // blocked on a Broken Media alert, instead of only noticing
                // the cancellation once admitted / resolved.
                self.job_queue.notify_all();
                self.broken_media_gate.notify_all();
                true
            }
            None => false,
        }
    }

    pub fn remove(&self, job_id: &str) {
        // Only release sleep prevention/queue state for a job that
        // genuinely existed -- an unmatched call would decrement past zero.
        if self.cancel_flags.lock().unwrap().remove(job_id).is_some() {
            self.sleep_guard.job_finished();
            self.job_queue.job_finished(job_id);
        }
    }

    /// True while any job is queued or running.
    pub fn has_active_jobs(&self) -> bool {
        !self.cancel_flags.lock().unwrap().is_empty()
    }

    pub fn set_sleep_prevention_enabled(&self, enabled: bool) {
        self.sleep_guard.set_enabled(enabled);
    }

    pub fn set_queue_mode(&self, mode: crate::queue::QueueMode) {
        self.job_queue.set_mode(mode);
    }

    pub fn queue_mode(&self) -> crate::queue::QueueMode {
        self.job_queue.mode()
    }

    /// Marks a fan-out sibling as active without waiting for its own queue
    /// slot. The leader already passed `wait_for_turn`; the siblings share
    /// that one read.
    pub fn admit_alongside(&self, job_id: &str, group_id: &str) {
        self.job_queue.force_admit(job_id, group_id);
    }

    /// Takes a place in the queue; call it when the job is created so jobs
    /// start in the order they were added.
    pub fn enqueue(&self, job_id: &str, group_id: &str) {
        self.job_queue.enqueue(job_id, group_id);
    }

    /// Releases a slot taken with [`Self::admit_alongside`] under an id that
    /// is not a registered job.
    pub fn release_slot(&self, slot_id: &str) {
        self.job_queue.job_finished(slot_id);
    }

    /// Blocks until `job_id` (part of `group_id`) is allowed to start
    /// copying, or returns `false` early if cancelled while still waiting.
    pub fn wait_for_turn(&self, job_id: &str, group_id: &str, cancel_flag: &AtomicBool) -> bool {
        self.job_queue.wait_for_turn(job_id, group_id, cancel_flag)
    }

    /// Blocks until the frontend resolves the Broken Media alert for `job_id`
    /// (via `resolve_broken_media`) or `cancel_flag` fires while still
    /// waiting, in which case it returns `false` as if the user chose to abort.
    pub fn wait_for_broken_media_decision(&self, job_id: &str, cancel_flag: &AtomicBool) -> bool {
        self.broken_media_gate
            .wait_for_decision(job_id, cancel_flag)
    }

    /// Resolves a pending Broken Media alert: `true` continues the copy,
    /// `false` aborts it. A no-op if no job is currently waiting under this id.
    pub fn resolve_broken_media(&self, job_id: &str, proceed: bool) {
        self.broken_media_gate.resolve(job_id, proceed);
    }
}

pub(crate) struct FileEntry {
    pub(crate) absolute: PathBuf,
    pub(crate) relative: PathBuf,
    pub(crate) size: u64,
    pub(crate) modified: SystemTime,
}

/// Emits throttled progress notifications so the UI isn't flooded on fast local copies.
struct ProgressTracker<'a> {
    sink: &'a dyn ProgressSink,
    job_id: String,
    total_bytes: u64,
    total_files: u64,
    bytes_copied: u64,
    files_copied: u64,
    last_emit: Instant,
    last_emit_bytes: u64,
}

impl<'a> ProgressTracker<'a> {
    fn new(sink: &'a dyn ProgressSink, job_id: String, total_bytes: u64, total_files: u64) -> Self {
        Self {
            sink,
            job_id,
            total_bytes,
            total_files,
            bytes_copied: 0,
            files_copied: 0,
            last_emit: Instant::now(),
            last_emit_bytes: 0,
        }
    }

    fn add_bytes(&mut self, n: u64, current_file: &str) {
        self.bytes_copied += n;
        // The last byte is always reported: checking the last file can take long.
        if self.last_emit.elapsed() >= PROGRESS_THROTTLE || self.bytes_copied >= self.total_bytes {
            self.emit(current_file);
        }
    }

    fn finish_file(&mut self) {
        self.files_copied += 1;
    }

    fn emit(&mut self, current_file: &str) {
        let elapsed_secs = self.last_emit.elapsed().as_secs_f64().max(0.001);
        let delta_bytes = self.bytes_copied.saturating_sub(self.last_emit_bytes);
        let bytes_per_sec = (delta_bytes as f64 / elapsed_secs) as u64;
        self.sink.on_progress(ProgressPayload {
            job_id: self.job_id.clone(),
            current_file: current_file.to_string(),
            bytes_copied: self.bytes_copied,
            total_bytes: self.total_bytes,
            files_copied: self.files_copied,
            total_files: self.total_files,
            bytes_per_sec,
        });
        self.last_emit = Instant::now();
        self.last_emit_bytes = self.bytes_copied;
    }
}

/// A copy still being written, or left behind by a crash: never footage.
fn is_partial_copy(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "ofkit-partial")
}

/// Everything one job has to copy, after the user's filters. Folders that
/// could not be read, and links that are not followed, go to `failures`
/// instead of being dropped, so the job does not finish "clean" with footage
/// missing.
pub(crate) fn scan_for_copy(
    source: &Path,
    selection: Option<&SourceSelection>,
    organize: &OrganizeSettings,
    failures: &mut Vec<FailedFile>,
) -> std::io::Result<Vec<FileEntry>> {
    let mut links = Vec::new();
    let mut entries = match selection {
        Some(selection) => scan_source_selection(selection)?,
        None => scan_source(source, failures, &mut links)?,
    };
    let ignored_dirs = organize
        .bundle_ignore
        .as_ref()
        .map(|rule| organize::find_ignored_bundle_dirs(source, rule))
        .unwrap_or_default();
    let is_wanted = |relative: &Path| {
        !ignored_dirs
            .iter()
            .any(|dir| source.join(relative).starts_with(dir))
            && organize::passes_selective_filter(relative, &organize.selective_copy)
            && !organize::is_os_junk_file(relative)
    };
    entries.retain(|entry| is_wanted(&entry.relative));
    failures.extend(
        links
            .iter()
            .filter(|link| is_wanted(link))
            .map(|link| FailedFile {
                path: link.display().to_string(),
                message: "not copied: this is a link to another location".to_string(),
            }),
    );
    Ok(entries)
}

/// Folders the walk could not read are pushed to `unreadable`, links it does
/// not follow to `links` (relative to `source`).
fn scan_source(
    source: &Path,
    unreadable: &mut Vec<FailedFile>,
    links: &mut Vec<PathBuf>,
) -> std::io::Result<Vec<FileEntry>> {
    crate::path_safety::revalidate_source(source, source)?;
    if !source.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("source path not found: {}", source.display()),
        ));
    }
    if source.is_file() {
        let meta = fs::metadata(source)?;
        let relative = PathBuf::from(source.file_name().unwrap_or_default());
        return Ok(vec![FileEntry {
            absolute: source.to_path_buf(),
            relative,
            size: meta.len(),
            modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
        }]);
    }

    let mut entries = Vec::new();
    // OS housekeeping folders (e.g. `System Volume Information`) are never
    // copied and are routinely access-denied, so they are not descended into.
    let walker = WalkDir::new(source).into_iter().filter_entry(|e| {
        e.depth() == 0
            || !organize::is_os_junk_file(e.path().strip_prefix(source).unwrap_or(e.path()))
    });
    for entry in walker {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                unreadable.push(FailedFile {
                    path: err
                        .path()
                        .map(|p| p.strip_prefix(source).unwrap_or(p).display().to_string())
                        .unwrap_or_else(|| source.display().to_string()),
                    message: format!("could not read source folder: {err}"),
                });
                continue;
            }
        };
        if entry.file_type().is_symlink() {
            let path = entry.path();
            links.push(path.strip_prefix(source).unwrap_or(path).to_path_buf());
            continue;
        }
        if entry.file_type().is_file() && !is_partial_copy(entry.path()) {
            let absolute = entry.path().to_path_buf();
            crate::path_safety::revalidate_source(source, &absolute)?;
            let relative = absolute
                .strip_prefix(source)
                .unwrap_or(&absolute)
                .to_path_buf();
            let meta = entry.metadata().ok();
            let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let modified = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            entries.push(FileEntry {
                absolute,
                relative,
                size,
                modified,
            });
        }
    }
    Ok(entries)
}

pub(crate) fn scan_source_selection(
    selection: &SourceSelection,
) -> std::io::Result<Vec<FileEntry>> {
    let mut entries = Vec::new();
    for selected in selection.selected_paths() {
        crate::path_safety::revalidate_source(selection.common_root(), selected)?;
        let metadata = fs::metadata(selected)?;
        if metadata.is_file() {
            entries.push(FileEntry {
                absolute: selected.clone(),
                relative: selected
                    .strip_prefix(selection.common_root())
                    .map_err(|_| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "selected file escaped its common root",
                        )
                    })?
                    .to_path_buf(),
                size: metadata.len(),
                modified: metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            });
            continue;
        }

        for entry in WalkDir::new(selected).follow_links(false) {
            let entry = entry.map_err(|error| std::io::Error::other(error.to_string()))?;
            crate::path_safety::revalidate_source(selection.common_root(), entry.path())?;
            let metadata = fs::symlink_metadata(entry.path())?;
            if metadata.file_type().is_symlink() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "filesystem link or reparse point is not allowed in source selection: {}",
                        entry.path().display()
                    ),
                ));
            }
            if metadata.is_file() && !is_partial_copy(entry.path()) {
                entries.push(FileEntry {
                    absolute: entry.path().to_path_buf(),
                    relative: entry
                        .path()
                        .strip_prefix(selection.common_root())
                        .map_err(|_| {
                            std::io::Error::new(
                                std::io::ErrorKind::InvalidInput,
                                "selected file escaped its common root",
                            )
                        })?
                        .to_path_buf(),
                    size: metadata.len(),
                    modified: metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                });
            }
        }
    }
    Ok(entries)
}

pub(crate) fn mirror_selected_directories(
    selection: &SourceSelection,
    destination: &Path,
    organize: &OrganizeSettings,
) -> std::io::Result<()> {
    for selected in selection.selected_paths() {
        crate::path_safety::revalidate_source(selection.common_root(), selected)?;
        if !fs::metadata(selected)?.is_dir() {
            continue;
        }
        for entry in WalkDir::new(selected).follow_links(false) {
            let entry = entry.map_err(|error| std::io::Error::other(error.to_string()))?;
            crate::path_safety::revalidate_source(selection.common_root(), entry.path())?;
            let metadata = fs::symlink_metadata(entry.path())?;
            if metadata.file_type().is_symlink() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "filesystem link or reparse point is not allowed in source selection: {}",
                        entry.path().display()
                    ),
                ));
            }
            if !metadata.is_dir() {
                continue;
            }
            let relative = entry
                .path()
                .strip_prefix(selection.common_root())
                .map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "selected directory escaped its common root",
                    )
                })?;
            if relative.as_os_str().is_empty() {
                continue;
            }
            let relative = organize::with_underscores(relative.to_path_buf(), organize);
            let target = crate::path_safety::safe_destination(destination, &relative)?;
            crate::path_safety::revalidate_destination(destination, &target)?;
            fs::create_dir_all(&target)?;
            crate::path_safety::revalidate_destination(destination, &target)?;
        }
    }
    Ok(())
}


fn paths_overlap(left: &Path, right: &Path) -> bool {
    left == right || left.starts_with(right) || right.starts_with(left)
}

/// Outcome of copying a single file.
enum CopyFileOutcome {
    Cancelled,
    /// `source_hash` is `Some` only when verification requested it (Transfer
    /// mode skips hashing entirely to stay as fast as a plain OS copy).
    /// `legacy_hash` is `Some` only when a legacy checksum algorithm was
    /// also requested (OffShoot's "Also generate legacy checksums").
    Completed {
        source_hash: Option<String>,
        legacy_hash: Option<String>,
    },
}

/// The path a file is streamed into while its copy (and, for Source &
/// Destination mode, its verification) is still in progress. Never renamed
/// to `dest_path` until the copy -- and, when applicable, the destination
/// re-read -- has actually succeeded, so an interrupted copy (cancelled,
/// crashed, or a plain I/O failure) never leaves anything behind under the
/// final name for Duplicate Detection to later mistake for a genuinely
/// different, unrelated file of the same name. The job id keeps two jobs from
/// writing one staging file; what a crash leaves behind is removed by
/// [`remove_stale_partials`] once the same file has been copied successfully.
pub(crate) fn staging_path_for(dest_path: &Path, job_id: &str) -> PathBuf {
    let mut name = dest_path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{job_id}.ofkit-partial"));
    dest_path.with_file_name(name)
}

struct CopyFilePaths<'a> {
    source_root: &'a Path,
    source: &'a Path,
    destination_root: &'a Path,
    staging: &'a Path,
}

#[derive(Clone, Copy)]
struct CopyFileOptions<'a> {
    relative_display: &'a str,
    checksum_algorithm: ChecksumAlgorithm,
    compute_hash: bool,
    legacy_checksum_algorithm: Option<ChecksumAlgorithm>,
    source_size: u64,
    source_modified: SystemTime,
}

/// How long a staging file must have existed before it counts as abandoned:
/// another computer may be copying to the same network folder right now.
const STALE_PARTIAL_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Deletes staging files that a crashed earlier job left next to files this
/// job has just put in place. Only names this app generates for exactly those
/// files are touched, so nothing that exists only as a partial copy is lost.
pub(crate) fn remove_stale_partials(destination: &Path, copied: &[MhlFileEntry]) {
    let mut names_by_folder: HashMap<PathBuf, HashSet<String>> = HashMap::new();
    for entry in copied {
        let path = destination.join(&entry.relative_path);
        if let (Some(folder), Some(name)) = (path.parent(), path.file_name()) {
            names_by_folder
                .entry(folder.to_path_buf())
                .or_default()
                .insert(name.to_string_lossy().into_owned());
        }
    }
    for (folder, names) in names_by_folder {
        let Ok(items) = fs::read_dir(&folder) else {
            continue;
        };
        for item in items.flatten() {
            let file_name = item.file_name().to_string_lossy().into_owned();
            let is_leftover = file_name
                .strip_suffix(".ofkit-partial")
                .and_then(|rest| rest.rsplit_once('.'))
                .is_some_and(|(name, job_id)| {
                    uuid::Uuid::parse_str(job_id).is_ok() && names.contains(name)
                });
            // Creation time, because the modified time is set to the clip's.
            let is_old = || {
                item.metadata()
                    .and_then(|meta| meta.created())
                    .ok()
                    .and_then(|created| created.elapsed().ok())
                    .is_some_and(|age| age > STALE_PARTIAL_AGE)
            };
            if is_leftover && is_old() {
                remove_staging_file(destination, &item.path());
            }
        }
    }
}

/// Fails when the source is not, byte count and time, the file the scan saw:
/// a card reader that stops early or a clip still being recorded must never
/// be reported as a complete copy.
fn ensure_source_unchanged(
    file: &fs::File,
    bytes_read: u64,
    size: u64,
    modified: SystemTime,
) -> std::io::Result<()> {
    let meta = file.metadata()?;
    // The scan records the epoch when the file system gave it no time.
    let same_time = modified == SystemTime::UNIX_EPOCH
        || meta
            .modified()
            .map_or(true, |now| dedup::mtimes_close(now, modified));
    if bytes_read == size && meta.len() == size && same_time {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "the source changed while it was being copied: expected {size} bytes, read {bytes_read}"
        )))
    }
}

/// Whether `existing` holds the same bytes as `source`. `source_hash` is
/// filled on the first call so the source is read once however many
/// candidates are compared.
pub(crate) fn same_bytes(
    source: &Path,
    existing: &Path,
    algorithm: ChecksumAlgorithm,
    source_hash: &mut Option<String>,
    cancelled: &dyn Fn() -> bool,
) -> std::io::Result<bool> {
    if source_hash.is_none() {
        *source_hash =
            Some(checksum::hash_file_dual_cancellable(source, algorithm, None, cancelled)?.0);
    }
    let expected = source_hash.as_deref().unwrap_or_default();
    checksum::verify_written_file(existing, expected, algorithm, cancelled)
}

pub(crate) fn remove_staging_file(destination_root: &Path, staging_path: &Path) {
    if crate::path_safety::revalidate_destination(destination_root, staging_path).is_ok() {
        let _ = fs::remove_file(staging_path);
    }
}

fn restore_quarantined_source(
    source_root: &Path,
    quarantine: &Path,
    original: &Path,
) -> std::io::Result<()> {
    crate::path_safety::revalidate_source(source_root, quarantine)?;
    crate::path_safety::revalidate_source(source_root, original)?;
    crate::atomic_file::rename_no_replace(quarantine, original)
}

/// Copies one file in fixed-size chunks (streaming, not loaded fully into RAM),
/// checking the cancel flag between chunks and optionally hashing the source
/// bytes as they're read (no extra I/O pass). Returns `Cancelled` if cancelled
/// mid-file, in which case the partial destination file is removed so it can
/// never be mistaken for a completed copy.
fn copy_file_chunked(
    paths: CopyFilePaths<'_>,
    buffer: &mut [u8],
    cancel_flag: &AtomicBool,
    tracker: &mut ProgressTracker,
    options: CopyFileOptions<'_>,
) -> std::io::Result<CopyFileOutcome> {
    crate::path_safety::revalidate_source(paths.source_root, paths.source)?;
    let mut src_file = fs::File::open(paths.source)?;
    crate::path_safety::revalidate_destination(paths.destination_root, paths.staging)?;
    let dst_file = fs::File::create(paths.staging)?;
    checksum::bypass_cache(&dst_file);
    let mut copied = 0u64;
    let mut hasher = options
        .compute_hash
        .then(|| StreamingHasher::new(options.checksum_algorithm));
    let mut legacy_hasher = options
        .compute_hash
        .then_some(options.legacy_checksum_algorithm)
        .flatten()
        .map(StreamingHasher::new);

    loop {
        if cancel_flag.load(Ordering::SeqCst) {
            drop(dst_file);
            remove_staging_file(paths.destination_root, paths.staging);
            return Ok(CopyFileOutcome::Cancelled);
        }
        let n = src_file.read(buffer)?;
        if n == 0 {
            break;
        }
        (&dst_file).write_all(&buffer[..n])?;
        if let Some(h) = hasher.as_mut() {
            h.update(&buffer[..n]);
        }
        if let Some(h) = legacy_hasher.as_mut() {
            h.update(&buffer[..n]);
        }
        copied += n as u64;
        tracker.add_bytes(n as u64, options.relative_display);
    }
    ensure_source_unchanged(
        &src_file,
        copied,
        options.source_size,
        options.source_modified,
    )?;

    // Mirror the source's modified time onto the destination. Without this,
    // every destination file gets "now" as its mtime, which would make
    // duplicate detection (name + size + mtime) misfire as a rename on any
    // second offload of the same card instead of recognizing it as already
    // copied.
    let _ = dst_file.set_modified(options.source_modified);
    dst_file.sync_all()?;

    Ok(CopyFileOutcome::Completed {
        source_hash: hasher.map(|h| h.finalize_hex()),
        legacy_hash: legacy_hasher.map(|h| h.finalize_hex()),
    })
}

/// One destination of a shared read.
pub(crate) struct LaneTarget<'a> {
    pub destination_root: &'a Path,
    pub staging: &'a Path,
    pub cancel_flag: &'a AtomicBool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum LaneWrite {
    Written,
    /// This lane was stopped. Its staging file is left for the caller.
    Cancelled,
    /// This lane's staging file could not be opened, written or flushed.
    Failed(String),
    /// Written, but the copy did not pass its check or could not be put in
    /// place. Not worth another attempt.
    Rejected(String),
}

pub(crate) struct SharedRead {
    pub source_hash: Option<String>,
    pub legacy_hash: Option<String>,
    /// One result per lane, in lane order.
    pub lanes: Vec<LaneWrite>,
}

#[derive(Clone, Copy)]
pub(crate) struct SharedReadOptions {
    pub checksum_algorithm: ChecksumAlgorithm,
    pub compute_hash: bool,
    pub legacy_checksum_algorithm: Option<ChecksumAlgorithm>,
    pub source_size: u64,
    pub source_modified: SystemTime,
}

/// Reads `reader` once and writes every chunk to every writer. `reads` of the
/// source do not multiply by the writer count — that is the single-read
/// multi-write lane. The writers of one chunk run side by side, so a chunk
/// takes as long as the slowest destination, not the sum of them. `on_chunk`
/// sees each chunk once, after it has been written, so a hasher can cover the
/// bytes that actually went out.
///
/// A writer that fails (full or unplugged destination) or is stopped keeps
/// that result and is skipped from then on; the remaining writers keep
/// receiving every chunk. Only a source read error is `Err`.
pub(crate) fn copy_chunks_to_writers(
    reader: &mut dyn Read,
    writers: &mut [&mut (dyn Write + Send)],
    buffer: &mut [u8],
    stopped: &dyn Fn(usize) -> bool,
    mut on_chunk: impl FnMut(&[u8]),
) -> std::io::Result<(u64, Vec<LaneWrite>)> {
    let mut bytes = 0u64;
    let mut results: Vec<LaneWrite> = writers.iter().map(|_| LaneWrite::Written).collect();
    loop {
        for (index, result) in results.iter_mut().enumerate() {
            if *result == LaneWrite::Written && stopped(index) {
                *result = LaneWrite::Cancelled;
            }
        }
        // No writer left to feed.
        if results.iter().all(|result| *result != LaneWrite::Written) {
            return Ok((bytes, results));
        }
        let n = reader.read(buffer)?;
        if n == 0 {
            return Ok((bytes, results));
        }
        let chunk = &buffer[..n];
        std::thread::scope(|scope| {
            for (writer, result) in writers.iter_mut().zip(results.iter_mut()) {
                if *result == LaneWrite::Written {
                    scope.spawn(move || {
                        if let Err(err) = writer.write_all(chunk) {
                            *result = LaneWrite::Failed(err.to_string());
                        }
                    });
                }
            }
        });
        on_chunk(chunk);
        bytes += n as u64;
    }
}

/// Opens one source file and one staging file per lane, then streams the
/// source once into every lane. Each lane is flushed and given the source
/// mtime. Staging files are left in place for the caller, whatever the result.
pub(crate) fn read_once_write_many(
    source_root: &Path,
    source_file: &Path,
    lanes: &[LaneTarget<'_>],
    buffer: &mut [u8],
    options: SharedReadOptions,
    mut on_bytes: impl FnMut(u64),
) -> std::io::Result<SharedRead> {
    crate::path_safety::revalidate_source(source_root, source_file)?;
    let mut src_file = fs::File::open(source_file)?;
    let mut results: Vec<LaneWrite> = Vec::with_capacity(lanes.len());
    // (lane index, staging file) for every lane that could be opened.
    let mut staging_files: Vec<(usize, fs::File)> = Vec::with_capacity(lanes.len());
    for (lane_index, lane) in lanes.iter().enumerate() {
        match crate::path_safety::revalidate_destination(lane.destination_root, lane.staging)
            .and_then(|()| fs::File::create(lane.staging))
        {
            Ok(file) => {
                checksum::bypass_cache(&file);
                staging_files.push((lane_index, file));
                results.push(LaneWrite::Written);
            }
            Err(err) => results.push(LaneWrite::Failed(err.to_string())),
        }
    }
    let mut hasher = options
        .compute_hash
        .then(|| StreamingHasher::new(options.checksum_algorithm));
    let mut legacy_hasher = options
        .compute_hash
        .then_some(options.legacy_checksum_algorithm)
        .flatten()
        .map(StreamingHasher::new);
    let opened: Vec<usize> = staging_files.iter().map(|(index, _)| *index).collect();
    let mut writers: Vec<&mut (dyn Write + Send)> = staging_files
        .iter_mut()
        .map(|(_, file)| file as &mut (dyn Write + Send))
        .collect();
    let (bytes, writes) = copy_chunks_to_writers(
        &mut src_file,
        &mut writers,
        buffer,
        &|writer| lanes[opened[writer]].cancel_flag.load(Ordering::SeqCst),
        |chunk| {
            if let Some(h) = hasher.as_mut() {
                h.update(chunk);
            }
            if let Some(h) = legacy_hasher.as_mut() {
                h.update(chunk);
            }
            on_bytes(chunk.len() as u64);
        },
    )?;
    drop(writers);
    // With every lane failed or stopped the read ended early on purpose.
    if writes.contains(&LaneWrite::Written) {
        ensure_source_unchanged(
            &src_file,
            bytes,
            options.source_size,
            options.source_modified,
        )?;
    }
    for ((lane_index, _), write) in staging_files.iter().zip(writes) {
        results[*lane_index] = write;
    }
    let flushed: Vec<(usize, std::io::Result<()>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = staging_files
            .iter()
            .filter(|(lane_index, _)| results[*lane_index] == LaneWrite::Written)
            .map(|(lane_index, file)| {
                let flush = scope.spawn(move || {
                    let _ = file.set_modified(options.source_modified);
                    file.sync_all()
                });
                (*lane_index, flush)
            })
            .collect();
        handles
            .into_iter()
            .map(|(lane_index, flush)| {
                let result = flush
                    .join()
                    .unwrap_or_else(|_| Err(std::io::Error::other("flushing the copy failed")));
                (lane_index, result)
            })
            .collect()
    });
    for (lane_index, result) in flushed {
        if let Err(err) = result {
            results[lane_index] = LaneWrite::Failed(err.to_string());
        }
    }
    Ok(SharedRead {
        source_hash: hasher.map(|h| h.finalize_hex()),
        legacy_hash: legacy_hasher.map(|h| h.finalize_hex()),
        lanes: results,
    })
}

/// Checksums an earlier hop recorded, by [`dedup::name_key`] of the path
/// relative to that hop's destination.
pub(crate) type ExpectedChecksums = HashMap<String, String>;

#[derive(Clone, Copy)]
pub struct CopyOptions<'a> {
    verification_mode: VerificationMode,
    checksum_algorithm: ChecksumAlgorithm,
    source_name: &'a str,
    organize: &'a OrganizeSettings,
    move_after_transfer: bool,
    move_same_volume: bool,
    legacy_checksum_algorithm: Option<ChecksumAlgorithm>,
    /// Cascade relays: what each source file's checksum must be, as read from
    /// the original card by the first hop.
    expected_checksums: Option<&'a ExpectedChecksums>,
}

impl<'a> CopyOptions<'a> {
    pub fn new(
        verification_mode: VerificationMode,
        checksum_algorithm: ChecksumAlgorithm,
        source_name: &'a str,
        organize: &'a OrganizeSettings,
        move_after_transfer: bool,
        move_same_volume: bool,
        legacy_checksum_algorithm: Option<ChecksumAlgorithm>,
    ) -> Self {
        Self {
            verification_mode,
            checksum_algorithm,
            source_name,
            organize,
            move_after_transfer,
            move_same_volume,
            legacy_checksum_algorithm,
            expected_checksums: None,
        }
    }

    pub(crate) fn expecting(mut self, checksums: Option<&'a ExpectedChecksums>) -> Self {
        self.expected_checksums = checksums;
        self
    }
}

/// Tauri-agnostic copy core: walks `source`, streams every file to the mirrored
/// path under `destination`, and reports progress through `sink`. Safe to unit
/// test directly with a stub sink and no app runtime.
pub fn run_copy_core(
    sink: &dyn ProgressSink,
    job_id: String,
    source: &Path,
    destination: &Path,
    cancel_flag: &AtomicBool,
    options: CopyOptions<'_>,
) -> CopyOutcome {
    run_copy_core_inner(
        sink,
        job_id,
        source,
        None,
        destination,
        cancel_flag,
        options,
    )
}

pub fn run_copy_core_with_selection(
    sink: &dyn ProgressSink,
    job_id: String,
    selection: &SourceSelection,
    destination: &Path,
    cancel_flag: &AtomicBool,
    options: CopyOptions<'_>,
) -> CopyOutcome {
    run_copy_core_inner(
        sink,
        job_id,
        selection.common_root(),
        Some(selection),
        destination,
        cancel_flag,
        options,
    )
}

fn run_copy_core_inner(
    sink: &dyn ProgressSink,
    job_id: String,
    source: &Path,
    selection: Option<&SourceSelection>,
    destination: &Path,
    cancel_flag: &AtomicBool,
    options: CopyOptions<'_>,
) -> CopyOutcome {
    let CopyOptions {
        verification_mode,
        checksum_algorithm,
        source_name,
        organize,
        move_after_transfer,
        move_same_volume,
        legacy_checksum_algorithm,
        expected_checksums,
    } = options;
    let stopped = || cancel_flag.load(Ordering::SeqCst);
    let destination_root = fs::canonicalize(destination);
    if let Ok(destination_root) = &destination_root {
        let overlaps = match selection {
            Some(selection) => selection.selected_paths().iter().any(|selected| {
                fs::canonicalize(selected)
                    .map(|selected| paths_overlap(&selected, destination_root))
                    .unwrap_or(false)
            }),
            None => fs::canonicalize(source)
                .map(|source_root| paths_overlap(&source_root, destination_root))
                .unwrap_or(false),
        };
        if overlaps {
            return CopyOutcome {
                cancelled: false,
                files_copied: 0,
                bytes_copied: 0,
                failed_files: vec![FailedFile {
                    path: destination.display().to_string(),
                    message: "source and destination must not overlap".to_string(),
                }],
                verified_files: Vec::new(),
                skipped_files: Vec::new(),
                renamed_files: Vec::new(),
                mhl_entries: Vec::new(),
                deleted_source_files: Vec::new(),
                move_delete_failed: Vec::new(),
                broken_media_files: Vec::new(),
                missing_files: Vec::new(),
            };
        }
    }

    // OffShoot's "Don't copy but move data when a Source and Destination are
    // located on the same volume": when both resolve to the same physical
    // disk, an `fs::rename` relocates the file instantly with no byte
    // duplication -- there's nothing to "copy" since it's already the same
    // bytes on the same filesystem. Checked once per job, not per file, since
    // the source/destination roots don't change mid-job.
    let same_volume_move_active = move_same_volume
        && crate::disks::volume_signature(&source.display().to_string())
            .zip(crate::disks::volume_signature(
                &destination.display().to_string(),
            ))
            .is_some_and(|(a, b)| a == b);
    let mut scan_failures = Vec::new();
    let entries = match scan_for_copy(source, selection, organize, &mut scan_failures) {
        Ok(e) => e,
        Err(err) => {
            return CopyOutcome {
                cancelled: false,
                files_copied: 0,
                bytes_copied: 0,
                failed_files: vec![FailedFile {
                    path: source.display().to_string(),
                    message: err.to_string(),
                }],
                verified_files: Vec::new(),
                skipped_files: Vec::new(),
                renamed_files: Vec::new(),
                mhl_entries: Vec::new(),
                deleted_source_files: Vec::new(),
                move_delete_failed: Vec::new(),
                broken_media_files: Vec::new(),
                missing_files: Vec::new(),
            };
        }
    };

    let total_files = entries.len() as u64;
    let total_bytes: u64 = entries.iter().map(|e| e.size).sum();
    sink.on_scan(total_files, total_bytes);

    // Broken Media Detection: a 0-byte file is almost always a card that
    // dropped out mid-recording. Checked once up front (not that it would
    // matter mid-loop -- an empty file copies instantly either way), so the
    // alert can't be missed by copying past it before the user notices.
    let broken_media_files: Vec<String> = entries
        .iter()
        .filter(|e| e.size == 0)
        .map(|e| e.relative.display().to_string())
        .collect();
    if !broken_media_files.is_empty()
        && !organize.auto_continue_on_broken_media
        && !sink.on_broken_media(&broken_media_files)
    {
        return CopyOutcome {
            cancelled: true,
            files_copied: 0,
            bytes_copied: 0,
            failed_files: Vec::new(),
            verified_files: Vec::new(),
            skipped_files: Vec::new(),
            renamed_files: Vec::new(),
            mhl_entries: Vec::new(),
            deleted_source_files: Vec::new(),
            move_delete_failed: Vec::new(),
            broken_media_files,
            missing_files: Vec::new(),
        };
    }

    let job_started = organize::effective_job_date(SystemTime::now(), &organize.date_override);
    let content_oldest = organize::compute_content_oldest_date(
        &entries
            .iter()
            .map(|e| (e.relative.clone(), e.modified))
            .collect::<Vec<_>>(),
        &organize.content_date_excluded_extensions,
    );
    // Source folders that still have at least one (post-filter) file in them
    // -- anything not in here is empty and, unless `ignore_empty_folders` is
    // disabled, never gets created at the destination.
    let dirs_with_files: HashSet<PathBuf> = entries
        .iter()
        .filter_map(|e| e.relative.parent().map(|p| p.to_path_buf()))
        .filter(|p| !p.as_os_str().is_empty())
        .collect();

    let compute_hash = verification_mode != VerificationMode::Transfer;
    // Move deletes the source, so it only runs when the destination has been
    // read back and compared (Source & Destination). Source mode hashes the
    // source alone and would delete it without ever checking what was written.
    let can_move =
        move_after_transfer && verification_mode == VerificationMode::SourceAndDestination;
    // MHL Awareness: if the source already carries an MHL (e.g. from a camera
    // system or a prior offload) recording a matching size/mtime for this
    // exact checksum algorithm, its checksum can stand in for hashing the
    // source again -- the file itself still gets copied and, in
    // Source & Destination mode, the destination is still independently
    // re-read and compared, so no integrity guarantee is weakened.
    // Only reused where the destination is still read back and compared
    // against it. In Source mode nothing would ever read real bytes, so a
    // file that rotted since the MHL was written would be recorded as verified.
    let source_mhl_index = if verification_mode == VerificationMode::SourceAndDestination {
        mhl::load_source_mhl_index(source)
    } else {
        HashMap::new()
    };
    let mut tracker = ProgressTracker::new(sink, job_id.clone(), total_bytes, total_files);
    let mut buffer = vec![0u8; CHUNK_SIZE];
    let mut failed_files = scan_failures;
    let mut verified_files = Vec::new();
    let mut skipped_files = Vec::new();
    let mut renamed_files = Vec::new();
    let mut mhl_entries = Vec::new();
    let mut deleted_source_files = Vec::new();
    let mut move_delete_failed = Vec::new();
    let mut cancelled = false;
    // Destination-relative names this job has already used (lowercased:
    // Windows and default macOS volumes are case-insensitive).
    let mut produced: HashSet<String> = HashSet::new();

    for (index, entry) in entries.iter().enumerate() {
        if cancel_flag.load(Ordering::SeqCst) {
            cancelled = true;
            break;
        }

        let file_stem = entry
            .relative
            .file_stem()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let file_extension = entry
            .relative
            .extension()
            .map(|e| e.to_string_lossy().into_owned())
            .unwrap_or_default();
        let (reel, camera) = organize::infer_reel_and_camera(&entry.relative, source_name);
        let ctx = TokenContext {
            source_name: source_name.to_string(),
            job_started,
            counter: (index + 1) as u32,
            counter_padding: organize.counter_padding,
            file_stem,
            file_extension,
            file_modified: entry.modified,
            content_oldest,
            elements: organize.elements.clone(),
            reel,
            camera,
        };
        // Two source files can render to one name (Flatten, or a template
        // without a counter). Without this, Duplicate Detection would take the
        // first one -- just written by this very job -- for "already offloaded"
        // and silently skip the second.
        let organized_relative = dedup::claim_unique_name(
            organize::build_destination_path(&entry.relative, &ctx, organize),
            &mut produced,
        );

        let mut dest_path =
            match crate::path_safety::safe_destination(destination, &organized_relative) {
                Ok(path) => path,
                Err(err) => {
                    failed_files.push(FailedFile {
                        path: organized_relative.display().to_string(),
                        message: err.to_string(),
                    });
                    continue;
                }
            };
        if let Some(parent) = dest_path.parent() {
            if let Err(err) = crate::path_safety::revalidate_destination(destination, parent) {
                failed_files.push(FailedFile {
                    path: organized_relative.display().to_string(),
                    message: err.to_string(),
                });
                continue;
            }
            if let Err(err) = fs::create_dir_all(parent) {
                failed_files.push(FailedFile {
                    path: organized_relative.display().to_string(),
                    message: err.to_string(),
                });
                continue;
            }
            if let Err(err) = crate::path_safety::revalidate_destination(destination, parent) {
                failed_files.push(FailedFile {
                    path: organized_relative.display().to_string(),
                    message: err.to_string(),
                });
                continue;
            }
        }

        // The path without any Duplicate Detection number, which later
        // numbering starts from.
        let original_path = dest_path.clone();
        let display_of = |path: &Path| {
            organized_relative
                .with_file_name(path.file_name().unwrap_or_default())
                .display()
                .to_string()
        };
        // In a cascade the "source" is the primary copy. It must still be what
        // the first hop read from the card, or damage on the primary would be
        // passed on with a fresh, matching checksum.
        let expected_checksum =
            expected_checksums.and_then(|known| known.get(&dedup::name_key(&entry.relative)));
        let differs_from_card = |hash: &str| {
            expected_checksum.is_some_and(|expected| !expected.eq_ignore_ascii_case(hash))
        };
        const DIFFERS_FROM_CARD: &str =
            "checksum mismatch: the first copy no longer matches the original source";

        let mut source_hash_for_skip: Option<String> = None;
        let duplicate = dedup::resolve_duplicate(
            &dest_path,
            entry.size,
            entry.modified,
            organize.skip_modification_date_check,
            |candidate| {
                // A numbered name this job already used is another clip.
                if candidate != original_path
                    && produced.contains(&dedup::name_key(
                        &organized_relative
                            .with_file_name(candidate.file_name().unwrap_or_default()),
                    ))
                {
                    return Ok(false);
                }
                // Size and time are only a cheap candidate match. A mode that
                // promises a checked destination -- and Move, which deletes
                // the source -- needs the bytes compared.
                if verification_mode != VerificationMode::SourceAndDestination {
                    return Ok(true);
                }
                crate::path_safety::revalidate_source(source, &entry.absolute)?;
                crate::path_safety::revalidate_destination(destination, candidate)?;
                same_bytes(
                    &entry.absolute,
                    candidate,
                    checksum_algorithm,
                    &mut source_hash_for_skip,
                    &stopped,
                )
            },
        );
        match duplicate {
            Ok(DuplicateAction::Copy) => {}
            Ok(DuplicateAction::Skip(existing)) => {
                let existing_display = display_of(&existing);
                produced.insert(dedup::name_key(Path::new(&existing_display)));
                if source_hash_for_skip.as_deref().is_some_and(differs_from_card) {
                    failed_files.push(FailedFile {
                        path: existing_display,
                        message: DIFFERS_FROM_CARD.to_string(),
                    });
                    continue;
                }
                tracker.add_bytes(entry.size, &existing_display);
                tracker.finish_file();
                if let Some(hash) = source_hash_for_skip {
                    verified_files.push(VerifiedFile {
                        path: existing_display.clone(),
                        checksum: hash.clone(),
                        algorithm: checksum_algorithm,
                        legacy_checksum: None,
                        legacy_algorithm: None,
                    });
                    mhl_entries.push(MhlFileEntry {
                        relative_path: existing_display.clone(),
                        size: entry.size,
                        modified: entry.modified,
                        checksum: Some(hash.clone()),
                        algorithm: checksum_algorithm,
                        hashed_at: SystemTime::now(),
                        legacy_checksum: None,
                        legacy_algorithm: None,
                    });
                    if can_move {
                        cancelled |= !try_move_delete_source(
                            source,
                            &entry.absolute,
                            &existing_display,
                            checksum_algorithm,
                            &hash,
                            cancel_flag,
                            &mut deleted_source_files,
                            &mut move_delete_failed,
                        );
                    }
                }
                skipped_files.push(SkippedFile {
                    path: existing_display,
                });
                continue;
            }
            Ok(DuplicateAction::Rename(new_path)) => dest_path = new_path,
            Err(_) if stopped() => {
                cancelled = true;
                break;
            }
            Err(err) => {
                failed_files.push(FailedFile {
                    path: organized_relative.display().to_string(),
                    message: format!("could not check for duplicates: {err}"),
                });
                continue;
            }
        }
        // The path the file is being written to. The final rename may still
        // have to pick another one (see `place_without_replacing`), so what is
        // recorded afterwards is taken from the path it returns.
        let copy_display = display_of(&dest_path);

        // A Duplicate Detection rename also takes a name later files must avoid.
        produced.insert(dedup::name_key(Path::new(&copy_display)));

        let known_hash = mhl::reusable_checksum(
            &source_mhl_index,
            &entry.relative,
            entry.size,
            entry.modified,
            checksum_algorithm,
        );
        let compute_hash_for_this_file = compute_hash && known_hash.is_none();

        if same_volume_move_active {
            // Still hash the file first (a plain read, same as any other
            // verification mode would do) so Reports/MHLs get a real
            // checksum -- only the write side skips the redundant
            // copy-then-delete dance a cross-volume Move needs.
            // Never reuses a source-MHL checksum: a rename has no destination
            // re-read to check that checksum against.
            let (hash, legacy_hash) = if compute_hash {
                if let Err(err) = crate::path_safety::revalidate_source(source, &entry.absolute) {
                    failed_files.push(FailedFile {
                        path: copy_display.clone(),
                        message: format!("could not revalidate file before hashing: {err}"),
                    });
                    continue;
                }
                match checksum::hash_file_dual_cancellable(
                    &entry.absolute,
                    checksum_algorithm,
                    legacy_checksum_algorithm,
                    &stopped,
                ) {
                    Ok((h, legacy)) => (Some(h), legacy),
                    Err(_) if stopped() => {
                        cancelled = true;
                        break;
                    }
                    Err(err) => {
                        failed_files.push(FailedFile {
                            path: copy_display.clone(),
                            message: format!("could not hash file before moving: {err}"),
                        });
                        continue;
                    }
                }
            } else {
                (known_hash.clone(), None)
            };
            if let Err(err) = crate::path_safety::revalidate_source(source, &entry.absolute)
                .and_then(|()| crate::path_safety::revalidate_destination(destination, &dest_path))
            {
                failed_files.push(FailedFile {
                    path: copy_display,
                    message: err.to_string(),
                });
                continue;
            }
            match dedup::place_without_replacing(&entry.absolute, &dest_path, &original_path) {
                Ok(placed) => {
                    let copy_display = display_of(&placed);
                    note_rename(
                        &placed,
                        &original_path,
                        &display_of,
                        &mut renamed_files,
                        &mut produced,
                    );
                    tracker.add_bytes(entry.size, &copy_display);
                    tracker.finish_file();
                    if let Some(h) = &hash {
                        verified_files.push(VerifiedFile {
                            path: copy_display.clone(),
                            checksum: h.clone(),
                            algorithm: checksum_algorithm,
                            legacy_checksum: legacy_hash.clone(),
                            legacy_algorithm: legacy_hash.as_ref().and(legacy_checksum_algorithm),
                        });
                    }
                    mhl_entries.push(MhlFileEntry {
                        relative_path: copy_display.clone(),
                        size: entry.size,
                        modified: entry.modified,
                        checksum: hash,
                        algorithm: checksum_algorithm,
                        hashed_at: SystemTime::now(),
                        legacy_checksum: legacy_hash,
                        legacy_algorithm: legacy_checksum_algorithm,
                    });
                    deleted_source_files.push(copy_display);
                }
                Err(err) => {
                    failed_files.push(FailedFile {
                        path: copy_display,
                        message: format!("could not move file on the same volume: {err}"),
                    });
                }
            }
            continue;
        }

        let staging_path = staging_path_for(&dest_path, &job_id);
        // Bytes of a file that does not make it must not count as copied.
        let bytes_before_file = tracker.bytes_copied;

        let mut attempt = 1;
        let copy_result = loop {
            let result = copy_file_chunked(
                CopyFilePaths {
                    source_root: source,
                    source: &entry.absolute,
                    destination_root: destination,
                    staging: &staging_path,
                },
                &mut buffer,
                cancel_flag,
                &mut tracker,
                CopyFileOptions {
                    relative_display: &copy_display,
                    checksum_algorithm,
                    compute_hash: compute_hash_for_this_file,
                    legacy_checksum_algorithm,
                    source_size: entry.size,
                    source_modified: entry.modified,
                },
            );
            if result.is_err() && should_retry_copy(attempt, cancel_flag.load(Ordering::SeqCst)) {
                tracker.bytes_copied = bytes_before_file;
                attempt += 1;
                std::thread::sleep(RETRY_DELAY);
                continue;
            }
            break result;
        };

        match copy_result {
            Ok(CopyFileOutcome::Completed {
                source_hash,
                legacy_hash,
            }) => {
                // Falls back to the MHL-Awareness checksum when this file's
                // hashing was skipped because it was already known-good.
                // MHL Awareness never carries a legacy checksum forward
                // (the reused entry only recorded the primary algorithm),
                // so a known-good file simply has no legacy hash this run.
                let source_hash = source_hash.or_else(|| known_hash.clone());

                // Only a Source & Destination re-read proves the bytes landed
                // intact -- every other path (Transfer's size-only check,
                // Source's stream-time-only hash) treats the streaming copy
                // finishing without an I/O error as all the proof its mode
                // ever promised. Either way, nothing is renamed into its
                // final name until this check passes.
                let placed = match &source_hash {
                    Some(hash) if differs_from_card(hash) => Err(DIFFERS_FROM_CARD.to_string()),
                    _ => verify_and_place(
                        destination,
                        &staging_path,
                        &dest_path,
                        &original_path,
                        source_hash
                            .as_deref()
                            .filter(|_| verification_mode == VerificationMode::SourceAndDestination),
                        checksum_algorithm,
                        &stopped,
                    ),
                };
                let placed = match placed {
                    Ok(placed) => placed,
                    Err(message) => {
                        remove_staging_file(destination, &staging_path);
                        tracker.bytes_copied = bytes_before_file;
                        if stopped() {
                            cancelled = true;
                            break;
                        }
                        failed_files.push(FailedFile {
                            path: copy_display,
                            message,
                        });
                        continue;
                    }
                };
                tracker.finish_file();
                let copy_display = display_of(&placed);
                note_rename(
                    &placed,
                    &original_path,
                    &display_of,
                    &mut renamed_files,
                    &mut produced,
                );
                if let Some(hash) = &source_hash {
                    verified_files.push(VerifiedFile {
                        path: copy_display.clone(),
                        checksum: hash.clone(),
                        algorithm: checksum_algorithm,
                        legacy_checksum: legacy_hash.clone(),
                        legacy_algorithm: legacy_hash.as_ref().and(legacy_checksum_algorithm),
                    });
                    if can_move {
                        cancelled |= !try_move_delete_source(
                            source,
                            &entry.absolute,
                            &copy_display,
                            checksum_algorithm,
                            hash,
                            cancel_flag,
                            &mut deleted_source_files,
                            &mut move_delete_failed,
                        );
                    }
                }
                // `checksum: None` means Transfer mode: a size-only entry.
                mhl_entries.push(MhlFileEntry {
                    relative_path: copy_display,
                    size: entry.size,
                    modified: entry.modified,
                    checksum: source_hash,
                    algorithm: checksum_algorithm,
                    hashed_at: SystemTime::now(),
                    legacy_checksum: legacy_hash,
                    legacy_algorithm: legacy_checksum_algorithm,
                });
            }
            Ok(CopyFileOutcome::Cancelled) => {
                tracker.bytes_copied = bytes_before_file;
                cancelled = true;
                break;
            }
            Err(err) => {
                // The streaming copy never finished -- nothing under the
                // final `dest_path` name to worry about, but the staging
                // file it was writing into could still be sitting there
                // partially written.
                remove_staging_file(destination, &staging_path);
                tracker.bytes_copied = bytes_before_file;
                failed_files.push(FailedFile {
                    path: copy_display,
                    message: if attempt > 1 {
                        format!("{err} (failed after {attempt} attempts)")
                    } else {
                        err.to_string()
                    },
                });
            }
        }
    }

    if !cancelled {
        tracker.emit(""); // final flush so the UI can reach 100%

        if !organize.ignore_empty_folders && !organize.flatten && organize.folder_template.is_none()
        {
            let mirrored = match selection {
                Some(selection) => mirror_selected_directories(selection, destination, organize),
                None => organize::mirror_empty_source_dirs(
                    source,
                    destination,
                    &dirs_with_files,
                    organize,
                ),
            };
            if let Err(err) = mirrored {
                failed_files.push(FailedFile {
                    path: destination.display().to_string(),
                    message: format!("could not recreate every empty folder: {err}"),
                });
            }
        }
        remove_stale_partials(destination, &mhl_entries);
    }

    // OffShoot's "Missing Files Detection": skipped for a cancelled job (an
    // incomplete transfer is expected to be missing files -- that's not a
    // surprise worth alerting on).
    let missing_files = if cancelled {
        Vec::new()
    } else {
        find_missing_files(destination, &mhl_entries, &skipped_files)
    };

    CopyOutcome {
        cancelled,
        files_copied: tracker.files_copied,
        bytes_copied: tracker.bytes_copied,
        failed_files,
        verified_files,
        skipped_files,
        renamed_files,
        mhl_entries,
        deleted_source_files,
        move_delete_failed,
        broken_media_files,
        missing_files,
    }
}

/// Moves a finished staging file to its final name, after reading it back and
/// comparing it with `expected_hash` when one is given. Returns the path
/// actually used. The staging file is left for the caller on failure.
pub(crate) fn verify_and_place(
    destination: &Path,
    staging: &Path,
    dest_path: &Path,
    original_path: &Path,
    expected_hash: Option<&str>,
    algorithm: ChecksumAlgorithm,
    cancelled: &dyn Fn() -> bool,
) -> Result<PathBuf, String> {
    let revalidate = |path: &Path| crate::path_safety::revalidate_destination(destination, path);
    if let Some(hash) = expected_hash {
        let matches = revalidate(staging)
            .and_then(|()| checksum::verify_written_file(staging, hash, algorithm, cancelled))
            .map_err(|err| format!("could not re-read destination for verification: {err}"))?;
        if !matches {
            return Err("checksum mismatch: source and destination differ after copy".to_string());
        }
    }
    revalidate(staging)
        .and_then(|()| revalidate(dest_path))
        .and_then(|()| dedup::place_without_replacing(staging, dest_path, original_path))
        .map_err(|err| format!("copied file could not be moved into place: {err}"))
}

/// Records a file that ended up under another name than the one it was meant
/// to have, and takes that name out of use for the rest of the job.
fn note_rename(
    placed: &Path,
    original: &Path,
    display_of: &dyn Fn(&Path) -> String,
    renamed_files: &mut Vec<RenamedFile>,
    produced: &mut HashSet<String>,
) {
    if placed == original {
        return;
    }
    let renamed_to = display_of(placed);
    produced.insert(dedup::name_key(Path::new(&renamed_to)));
    renamed_files.push(RenamedFile {
        original_path: display_of(original),
        renamed_to,
    });
}

/// OffShoot's "Missing Files Detection": at the end of a transfer, checks
/// that every file this job believes it left on the destination -- anything
/// actually copied/moved into place (`mhl_entries`) plus anything skipped as
/// an already-present duplicate (`skipped_files`) -- still exists there. A
/// pure presence check (no re-read/re-hash), so it also catches a file
/// vanishing between being written and the job finishing (another process,
/// a flaky removable disk) that per-file verification during copy can't see.
pub(crate) fn find_missing_files(
    destination: &Path,
    mhl_entries: &[MhlFileEntry],
    skipped_files: &[SkippedFile],
) -> Vec<String> {
    // A skipped file whose checksum was compared is in both lists.
    let mut seen = HashSet::new();
    mhl_entries
        .iter()
        .map(|e| &e.relative_path)
        .chain(skipped_files.iter().map(|s| &s.path))
        .filter(|relative| seen.insert(*relative) && !destination.join(relative).exists())
        .cloned()
        .collect()
}

pub(crate) struct TauriProgressSink<'a, R: Runtime> {
    pub(crate) app_handle: &'a AppHandle<R>,
    pub(crate) job_id: String,
    pub(crate) cancel_flag: Arc<AtomicBool>,
}

impl<'a, R: Runtime> ProgressSink for TauriProgressSink<'a, R> {
    fn on_scan(&self, total_files: u64, total_bytes: u64) {
        let _ = self.app_handle.emit(
            SCAN_EVENT,
            ScanPayload {
                job_id: self.job_id.clone(),
                total_files,
                total_bytes,
            },
        );
    }

    fn on_progress(&self, payload: ProgressPayload) {
        let _ = self.app_handle.emit(PROGRESS_EVENT, payload);
    }

    fn on_broken_media(&self, files: &[String]) -> bool {
        let _ = self.app_handle.emit(
            BROKEN_MEDIA_EVENT,
            BrokenMediaPayload {
                job_id: self.job_id.clone(),
                files: files.to_vec(),
            },
        );
        self.app_handle
            .state::<JobRegistry>()
            .wait_for_broken_media_decision(&self.job_id, &self.cancel_flag)
    }
}

/// Runs a single source -> destination transfer to completion (or cancellation),
/// emitting `copy-scan`, `copy-progress`, and a terminal `copy-complete` /
/// `copy-cancelled` event. Intended to run on its own thread. Returns the
/// outcome so callers orchestrating multiple jobs (e.g. cascading transfers)
/// can decide whether to proceed based on how this one went.
#[derive(Clone)]
pub struct TransferOptions {
    pub verification_mode: VerificationMode,
    pub checksum_algorithm: ChecksumAlgorithm,
    pub source_name: String,
    pub organize: OrganizeSettings,
    pub move_after_transfer: bool,
    pub move_same_volume: bool,
    pub legacy_checksum_algorithm: Option<ChecksumAlgorithm>,
    pub save_log_to_destination: bool,
    pub create_per_file_mhl: bool,
}

impl TransferOptions {
    pub(crate) fn copy_options(&self) -> CopyOptions<'_> {
        CopyOptions::new(
            self.verification_mode,
            self.checksum_algorithm,
            &self.source_name,
            &self.organize,
            self.move_after_transfer,
            self.move_same_volume,
            self.legacy_checksum_algorithm,
        )
    }
}

pub struct CopyJobRequest {
    pub job_id: String,
    pub source: PathBuf,
    pub source_selection: Option<SourceSelection>,
    pub destination: PathBuf,
    pub cancel_flag: Arc<AtomicBool>,
    pub options: TransferOptions,
    pub(crate) expected_checksums: Option<Arc<ExpectedChecksums>>,
}

pub fn run_copy_job<R: Runtime>(app_handle: AppHandle<R>, request: CopyJobRequest) -> CopyOutcome {
    let CopyJobRequest {
        job_id,
        source,
        source_selection,
        destination,
        cancel_flag,
        options,
        expected_checksums,
    } = request;
    let copy_options = options
        .copy_options()
        .expecting(expected_checksums.as_deref());
    let sink = TauriProgressSink {
        app_handle: &app_handle,
        job_id: job_id.clone(),
        cancel_flag: cancel_flag.clone(),
    };
    let started_at = SystemTime::now();
    let outcome = match source_selection.as_ref() {
        Some(selection) => run_copy_core_with_selection(
            &sink,
            job_id.clone(),
            selection,
            &destination,
            &cancel_flag,
            copy_options,
        ),
        None => run_copy_core(
            &sink,
            job_id.clone(),
            &source,
            &destination,
            &cancel_flag,
            copy_options,
        ),
    };
    let finished_at = SystemTime::now();
    finish_job(
        &app_handle,
        &job_id,
        &source,
        &destination,
        &options,
        started_at,
        finished_at,
        &outcome,
    );
    outcome
}

/// Writes the combined MHL (and the per-file ones when asked). Returns the
/// MHL path plus the job's failures with any manifest that could not be
/// written added, so a job never reports clean while its proof is missing.
fn write_manifests(
    destination: &Path,
    options: &TransferOptions,
    started_at: SystemTime,
    finished_at: SystemTime,
    outcome: &CopyOutcome,
) -> (Option<String>, Vec<FailedFile>) {
    let mut failed_files = outcome.failed_files.clone();
    let mhl_path = match mhl::write_mhl(destination, &outcome.mhl_entries, started_at, finished_at)
    {
        Ok(path) => path.map(|p| p.display().to_string()),
        Err(err) => {
            failed_files.push(FailedFile {
                path: destination.display().to_string(),
                message: format!("could not write the MHL: {err}"),
            });
            None
        }
    };
    if options.create_per_file_mhl {
        let unwritten =
            mhl::write_per_file_mhls(destination, &outcome.mhl_entries, started_at, finished_at);
        failed_files.extend(unwritten.into_iter().map(|path| FailedFile {
            path: path.display().to_string(),
            message: "could not write this file's own MHL".to_string(),
        }));
    }
    (mhl_path, failed_files)
}

/// Writes the MHL and transfer log, then emits the terminal event. Shared by
/// the single-destination job and the parallel fan-out so both leave the same
/// audit trail. The complete/cancelled event is emitted only after the files
/// are written, so Auto Eject cannot unmount a volume mid-write.
pub(crate) fn finish_job<R: Runtime>(
    app_handle: &AppHandle<R>,
    job_id: &str,
    source: &Path,
    destination: &Path,
    options: &TransferOptions,
    started_at: SystemTime,
    finished_at: SystemTime,
    outcome: &CopyOutcome,
) {
    let (mhl_path, mut failed_files) =
        write_manifests(destination, options, started_at, finished_at, outcome);

    let mut log_entry = TransferLogEntry {
        job_id: job_id.to_string(),
        source_name: options.source_name.clone(),
        source: source.display().to_string(),
        destination: destination.display().to_string(),
        verification_mode: options.verification_mode,
        checksum_algorithm: options.checksum_algorithm,
        started_at: mhl::iso8601(started_at),
        finished_at: mhl::iso8601(finished_at),
        files_copied: outcome.files_copied,
        bytes_copied: outcome.bytes_copied,
        failed_files: failed_files.clone(),
        verified_files: outcome.verified_files.clone(),
        skipped_files: outcome.skipped_files.clone(),
        renamed_files: outcome.renamed_files.clone(),
        deleted_source_files: outcome.deleted_source_files.clone(),
        move_delete_failed: outcome.move_delete_failed.clone(),
        broken_media_files: outcome.broken_media_files.clone(),
        missing_files: outcome.missing_files.clone(),
        mhl_path,
        cancelled: outcome.cancelled,
    };
    // The destination copy goes first so that, if it fails, the app's own
    // log (written next) still records that it is missing.
    if options.save_log_to_destination {
        if let Err(err) = transfer_log::save_log_to_dir(destination, &log_entry) {
            failed_files.push(FailedFile {
                path: destination.display().to_string(),
                message: format!("could not save the transfer log to the destination: {err}"),
            });
            log_entry.failed_files = failed_files.clone();
        }
    }
    if let Err(err) = transfer_log::save_log(app_handle, &log_entry) {
        failed_files.push(FailedFile {
            path: job_id.to_string(),
            message: format!("could not save the transfer log: {err}"),
        });
    }

    if outcome.cancelled {
        let _ = app_handle.emit(
            CANCELLED_EVENT,
            CancelledPayload {
                job_id: job_id.to_string(),
            },
        );
    } else {
        let _ = app_handle.emit(
            COMPLETE_EVENT,
            CompletePayload {
                job_id: job_id.to_string(),
                files_copied: outcome.files_copied,
                bytes_copied: outcome.bytes_copied,
                failed_files,
                verified_files: outcome.verified_files.clone(),
                skipped_files: outcome.skipped_files.clone(),
                renamed_files: outcome.renamed_files.clone(),
                deleted_source_files: outcome.deleted_source_files.clone(),
                move_delete_failed: outcome.move_delete_failed.clone(),
                broken_media_files: outcome.broken_media_files.clone(),
                missing_files: outcome.missing_files.clone(),
            },
        );
    }

    app_handle.state::<JobRegistry>().remove(job_id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    struct NoopSink;
    impl ProgressSink for NoopSink {
        fn on_scan(&self, _total_files: u64, _total_bytes: u64) {}
        fn on_progress(&self, _payload: ProgressPayload) {}
    }

    struct CountingReader {
        data: Vec<u8>,
        pos: usize,
        reads: u32,
    }

    impl Read for CountingReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.pos >= self.data.len() {
                return Ok(0);
            }
            self.reads += 1;
            let n = (self.data.len() - self.pos).min(buf.len());
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    #[test]
    fn one_read_is_written_to_every_lane() {
        let mut reader = CountingReader {
            data: vec![7u8; 10],
            pos: 0,
            reads: 0,
        };
        let mut first = Vec::new();
        let mut second = Vec::new();
        let mut buffer = [0u8; 4];
        let mut writers: [&mut (dyn Write + Send); 2] = [&mut first, &mut second];
        let (bytes, results) =
            copy_chunks_to_writers(&mut reader, &mut writers, &mut buffer, &|_| false, |_| {})
                .unwrap();
        assert_eq!(results, vec![LaneWrite::Written; 2]);
        assert_eq!(bytes, 10);
        assert_eq!(first, vec![7u8; 10]);
        assert_eq!(second, first);
        assert_eq!(
            reader.reads, 3,
            "three source reads, not three per destination"
        );
    }

    #[test]
    fn a_manifest_that_cannot_be_written_fails_the_job() {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        fs::write(source.path().join("clip.mov"), b"footage").unwrap();
        let options = TransferOptions {
            verification_mode: VerificationMode::SourceAndDestination,
            checksum_algorithm: ChecksumAlgorithm::Xxh64,
            source_name: "A-Cam".to_string(),
            organize: OrganizeSettings::default(),
            move_after_transfer: false,
            move_same_volume: false,
            legacy_checksum_algorithm: None,
            save_log_to_destination: false,
            create_per_file_mhl: true,
        };
        let outcome = run_copy_core(
            &NoopSink,
            "manifest".to_string(),
            source.path(),
            destination.path(),
            &AtomicBool::new(false),
            options.copy_options(),
        );
        assert!(outcome.failed_files.is_empty());
        let now = SystemTime::now();

        let (mhl_path, failed) = write_manifests(destination.path(), &options, now, now, &outcome);
        assert!(mhl_path.is_some());
        assert!(failed.is_empty());

        // A destination that is gone (here: a plain file where the folder
        // should be) cannot take either manifest.
        let unwritable = destination.path().join("clip.mov");
        let (mhl_path, failed) = write_manifests(&unwritable, &options, now, now, &outcome);
        assert!(mhl_path.is_none());
        assert_eq!(failed.len(), 2, "combined MHL and per-file MHL: {failed:?}");
    }

    struct FullDisk;
    impl Write for FullDisk {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("disk full"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_failing_lane_does_not_stop_the_other_lanes() {
        let mut reader = CountingReader {
            data: vec![7u8; 10],
            pos: 0,
            reads: 0,
        };
        let mut good = Vec::new();
        let mut full = FullDisk;
        let mut buffer = [0u8; 4];
        let mut writers: [&mut (dyn Write + Send); 2] = [&mut full, &mut good];
        let (bytes, results) =
            copy_chunks_to_writers(&mut reader, &mut writers, &mut buffer, &|_| false, |_| {})
                .unwrap();
        assert_eq!(bytes, 10);
        assert!(matches!(results[0], LaneWrite::Failed(_)));
        assert_eq!(results[1], LaneWrite::Written);
        assert_eq!(good, vec![7u8; 10]);
    }

    struct SwapSelectedFileForLinkOnScan {
        selected_file: PathBuf,
        outside_file: PathBuf,
    }

    impl ProgressSink for SwapSelectedFileForLinkOnScan {
        fn on_scan(&self, _total_files: u64, _total_bytes: u64) {
            fs::remove_file(&self.selected_file).unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink(&self.outside_file, &self.selected_file).unwrap();
            #[cfg(windows)]
            std::os::windows::fs::symlink_file(&self.outside_file, &self.selected_file).unwrap();
        }

        fn on_progress(&self, _payload: ProgressPayload) {}
    }

    #[test]
    fn overlapping_source_and_destination_are_rejected_without_deleting_source() {
        let root = tempfile::tempdir().unwrap();
        let source_file = root.path().join("clip.mov");
        fs::write(&source_file, b"only copy").unwrap();

        let cancel_flag = AtomicBool::new(false);
        let outcome = run_copy_core(
            &NoopSink,
            "overlap".to_string(),
            root.path(),
            root.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::SourceAndDestination,
                ChecksumAlgorithm::Xxh64,
                "CARD",
                &OrganizeSettings::default(),
                true,
                false,
                None,
            ),
        );

        assert!(source_file.exists());
        assert_eq!(outcome.failed_files.len(), 1);
        assert_eq!(outcome.files_copied, 0);
    }

    #[test]
    fn move_keeps_the_source_when_the_destination_was_not_read_back() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        let source_file = src_dir.path().join("clip.mov");
        fs::write(&source_file, b"footage").unwrap();

        let outcome = run_copy_core(
            &NoopSink,
            "move-source-mode".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &AtomicBool::new(false),
            crate::copy_engine::CopyOptions::new(
                VerificationMode::Source,
                ChecksumAlgorithm::Xxh64,
                "CARD",
                &OrganizeSettings::default(),
                true,
                false,
                None,
            ),
        );

        assert!(outcome.failed_files.is_empty());
        assert!(dst_dir.path().join("clip.mov").exists());
        assert!(source_file.exists(), "Source mode never checked the copy");
        assert!(outcome.deleted_source_files.is_empty());
    }

    #[test]
    fn same_named_files_in_one_job_are_both_copied_when_flattened() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        // Same name, same size, written within the mtime tolerance.
        fs::create_dir_all(src_dir.path().join("a")).unwrap();
        fs::create_dir_all(src_dir.path().join("b")).unwrap();
        fs::write(src_dir.path().join("a").join("clip.mov"), b"AAAA").unwrap();
        fs::write(src_dir.path().join("b").join("clip.mov"), b"BBBB").unwrap();
        let organize = OrganizeSettings {
            flatten: true,
            ..OrganizeSettings::default()
        };

        let outcome = run_copy_core(
            &NoopSink,
            "flatten-collision".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &AtomicBool::new(false),
            crate::copy_engine::CopyOptions::new(
                VerificationMode::SourceAndDestination,
                ChecksumAlgorithm::Xxh64,
                "CARD",
                &organize,
                false,
                false,
                None,
            ),
        );

        assert!(outcome.failed_files.is_empty());
        assert!(outcome.skipped_files.is_empty(), "nothing may be skipped");
        assert_eq!(outcome.files_copied, 2);
        let mut copied = vec![
            fs::read(dst_dir.path().join("clip.mov")).unwrap(),
            fs::read(dst_dir.path().join("clip 2.mov")).unwrap(),
        ];
        copied.sort();
        assert_eq!(copied, vec![b"AAAA".to_vec(), b"BBBB".to_vec()]);
        assert!(outcome.missing_files.is_empty());
    }

    #[test]
    fn renamed_file_is_recorded_in_its_organized_folder() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(src_dir.path().join("DCIM")).unwrap();
        fs::write(src_dir.path().join("DCIM").join("clip.mov"), b"new footage").unwrap();
        // A different file already sits at the flattened destination name.
        fs::write(dst_dir.path().join("clip.mov"), b"old").unwrap();
        let organize = OrganizeSettings {
            flatten: true,
            ..OrganizeSettings::default()
        };

        let outcome = run_copy_core(
            &NoopSink,
            "flatten-rename".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &AtomicBool::new(false),
            crate::copy_engine::CopyOptions::new(
                VerificationMode::SourceAndDestination,
                ChecksumAlgorithm::Xxh64,
                "CARD",
                &organize,
                false,
                false,
                None,
            ),
        );

        assert!(outcome.failed_files.is_empty());
        assert_eq!(outcome.mhl_entries[0].relative_path, "clip 2.mov");
        assert_eq!(outcome.renamed_files[0].renamed_to, "clip 2.mov");
        assert!(outcome.missing_files.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_source_folder_is_reported_not_dropped() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("clip.mov"), b"footage").unwrap();
        fs::write(dir.path().join("ok.mov"), b"footage").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        // root ignores permission bits, so there is nothing to observe there
        let enforced = fs::read_dir(&locked).is_err();

        let mut unreadable = Vec::new();
        let entries = scan_source(dir.path(), &mut unreadable, &mut Vec::new()).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

        if enforced {
            assert_eq!(entries.len(), 1);
            assert_eq!(unreadable.len(), 1);
            assert!(unreadable[0].path.contains("locked"));
        }
    }

    #[test]
    fn source_scan_ignores_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("outside.mov"), b"must not copy").unwrap();
        fs::write(dir.path().join("inside.mov"), b"copy me").unwrap();

        #[cfg(unix)]
        std::os::unix::fs::symlink(
            outside.path().join("outside.mov"),
            dir.path().join("link.mov"),
        )
        .unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(
            outside.path().join("outside.mov"),
            dir.path().join("link.mov"),
        )
        .unwrap();

        let mut reported = Vec::new();
        let entries = scan_for_copy(dir.path(), None, &OrganizeSettings::default(), &mut reported).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].relative, Path::new("inside.mov"));
        assert_eq!(reported.len(), 1, "a link that is not followed is reported");
    }

    #[test]
    fn a_folder_link_in_the_source_is_reported_not_silently_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("clip.mov"), b"footage").unwrap();
        fs::write(dir.path().join("inside.mov"), b"copy me").unwrap();
        crate::path_safety::link_dir(outside.path(), &dir.path().join("linked"));

        let mut reported = Vec::new();
        let entries = scan_for_copy(dir.path(), None, &OrganizeSettings::default(), &mut reported).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(reported.len(), 1);
        assert_eq!(reported[0].path, "linked");

        // A link the user filtered out is not a missing file.
        let mut organize = OrganizeSettings::default();
        organize.selective_copy.patterns = vec!["linked".to_string()];
        let mut reported = Vec::new();
        let entries = scan_for_copy(dir.path(), None, &organize, &mut reported).unwrap();
        assert_eq!((entries.len(), reported.len()), (1, 0));
    }

    #[test]
    fn partial_copies_are_never_offloaded_as_footage() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("clip.mov"), b"footage").unwrap();
        fs::write(dir.path().join("clip.mov.1234.ofkit-partial"), b"foo").unwrap();
        let entries = scan_source(dir.path(), &mut Vec::new(), &mut Vec::new()).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].relative, Path::new("clip.mov"));
    }

    #[test]
    fn a_source_that_is_not_what_the_scan_saw_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.mov");
        fs::write(&path, b"0123456789").unwrap();
        let file = fs::File::open(&path).unwrap();
        let modified = file.metadata().unwrap().modified().unwrap();
        let later = modified + std::time::Duration::from_secs(60);
        assert!(ensure_source_unchanged(&file, 10, 10, modified).is_ok());
        assert!(ensure_source_unchanged(&file, 10, 10, SystemTime::UNIX_EPOCH).is_ok());
        assert!(ensure_source_unchanged(&file, 7, 10, modified).is_err());
        assert!(ensure_source_unchanged(&file, 10, 20, modified).is_err());
        assert!(ensure_source_unchanged(&file, 10, 10, later).is_err());
    }

    /// Two cards that both start at C0001, offloaded to one folder at once.
    #[test]
    fn two_jobs_writing_the_same_name_never_lose_a_clip() {
        /// Holds each job after its scan so both see the name as free.
        struct StartTogether<'a>(&'a std::sync::Barrier);
        impl ProgressSink for StartTogether<'_> {
            fn on_scan(&self, _total_files: u64, _total_bytes: u64) {
                self.0.wait();
            }
            fn on_progress(&self, _payload: ProgressPayload) {}
        }

        for move_after_transfer in [false, true] {
            let card_a = tempfile::tempdir().unwrap();
            let card_b = tempfile::tempdir().unwrap();
            let destination = tempfile::tempdir().unwrap();
            fs::write(card_a.path().join("C0001.MP4"), vec![b'A'; 4 << 20]).unwrap();
            fs::write(card_b.path().join("C0001.MP4"), vec![b'B'; 5 << 20]).unwrap();
            let barrier = std::sync::Barrier::new(2);
            let run = |source: &Path, id: &str| {
                run_copy_core(
                    &StartTogether(&barrier),
                    id.to_string(),
                    source,
                    destination.path(),
                    &AtomicBool::new(false),
                    CopyOptions::new(
                        VerificationMode::SourceAndDestination,
                        ChecksumAlgorithm::Xxh64,
                        id,
                        &OrganizeSettings::default(),
                        move_after_transfer,
                        false,
                        None,
                    ),
                )
            };
            let (a, b) = std::thread::scope(|scope| {
                let a = scope.spawn(|| run(card_a.path(), "A"));
                let b = scope.spawn(|| run(card_b.path(), "B"));
                (a.join().unwrap(), b.join().unwrap())
            });

            for (outcome, byte, size) in [(&a, b'A', 4usize << 20), (&b, b'B', 5 << 20)] {
                assert!(outcome.failed_files.is_empty(), "{:?}", outcome.failed_files);
                // Each job's record points at its own clip.
                let recorded = destination.path().join(&outcome.mhl_entries[0].relative_path);
                assert_eq!(fs::read(recorded).unwrap(), vec![byte; size]);
            }
            assert_eq!(a.renamed_files.len() + b.renamed_files.len(), 1);
        }
    }

    #[test]
    fn a_skipped_file_is_compared_and_recorded_in_source_and_destination_mode() {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        fs::write(source.path().join("clip.mov"), b"footage").unwrap();
        let organize = OrganizeSettings::default();
        let run = || {
            run_copy_core(
                &NoopSink,
                "again".to_string(),
                source.path(),
                destination.path(),
                &AtomicBool::new(false),
                CopyOptions::new(
                    VerificationMode::SourceAndDestination,
                    ChecksumAlgorithm::Xxh64,
                    "Source",
                    &organize,
                    false,
                    false,
                    None,
                ),
            )
        };
        run();
        let second = run();
        assert_eq!(second.skipped_files.len(), 1);
        assert_eq!(second.mhl_entries.len(), 1);
        assert!(second.mhl_entries[0].checksum.is_some());

        // The same size and time, but damaged: not a copy of this clip.
        let copy = destination.path().join("clip.mov");
        let modified = fs::metadata(&copy).unwrap().modified().unwrap();
        fs::write(&copy, b"damaged").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&copy)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let third = run();
        assert!(third.skipped_files.is_empty());
        assert_eq!(third.renamed_files.len(), 1);
        assert_eq!(
            fs::read(destination.path().join("clip 2.mov")).unwrap(),
            b"footage"
        );
    }

    #[test]
    fn only_old_leftovers_of_copied_files_are_removed() {
        let destination = tempfile::tempdir().unwrap();
        let id = uuid::Uuid::new_v4();
        let recent = destination
            .path()
            .join(format!("clip.mov.{id}.ofkit-partial"));
        fs::write(&recent, b"half").unwrap();
        let entry = MhlFileEntry {
            relative_path: "clip.mov".to_string(),
            size: 4,
            modified: SystemTime::now(),
            checksum: None,
            algorithm: ChecksumAlgorithm::Xxh64,
            hashed_at: SystemTime::now(),
            legacy_checksum: None,
            legacy_algorithm: None,
        };
        remove_stale_partials(destination.path(), &[entry]);
        assert!(recent.exists(), "another job may still be writing it");
    }

    /// Stops the job when the last byte of the last file has been copied.
    struct StopAtTheEnd<'a>(&'a AtomicBool);
    impl ProgressSink for StopAtTheEnd<'_> {
        fn on_scan(&self, _total_files: u64, _total_bytes: u64) {}
        fn on_progress(&self, payload: ProgressPayload) {
            if payload.bytes_copied >= payload.total_bytes {
                self.0.store(true, Ordering::SeqCst);
            }
        }
    }

    #[test]
    fn stopping_in_the_middle_of_a_file_removes_its_staging_file() {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        fs::write(source.path().join("clip.mov"), vec![7u8; 1 << 20]).unwrap();
        let flag = AtomicBool::new(false);
        let outcome = run_copy_core(
            &StopAtTheEnd(&flag),
            "stop-mid-file".to_string(),
            source.path(),
            destination.path(),
            &flag,
            CopyOptions::new(
                VerificationMode::SourceAndDestination,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                false,
                false,
                None,
            ),
        );
        assert!(outcome.cancelled);
        assert_eq!(outcome.bytes_copied, 0);
        assert_eq!(fs::read_dir(destination.path()).unwrap().count(), 0);
    }

    #[test]
    fn stopping_a_move_while_its_last_source_is_checked_is_not_a_complete_move() {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        fs::write(source.path().join("clip.mov"), b"footage").unwrap();
        fs::copy(
            source.path().join("clip.mov"),
            destination.path().join("clip.mov"),
        )
        .unwrap();
        let modified = fs::metadata(source.path().join("clip.mov"))
            .unwrap()
            .modified()
            .unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(destination.path().join("clip.mov"))
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let flag = AtomicBool::new(false);
        // The file is already there, so its progress is reported right before
        // the source would be deleted.
        let outcome = run_copy_core(
            &StopAtTheEnd(&flag),
            "stop-move".to_string(),
            source.path(),
            destination.path(),
            &flag,
            CopyOptions::new(
                VerificationMode::SourceAndDestination,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                true,
                false,
                None,
            ),
        );
        assert!(source.path().join("clip.mov").exists());
        assert!(outcome.cancelled);
    }

    #[test]
    fn stopping_a_move_before_the_delete_keeps_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("clip.mov");
        fs::write(&source, b"verified bytes").unwrap();
        let expected = checksum::hash_file(&source, ChecksumAlgorithm::Xxh64).unwrap();
        let deleted = delete_verified_source(
            dir.path(),
            &source,
            ChecksumAlgorithm::Xxh64,
            &expected,
            &AtomicBool::new(true),
        );
        assert_eq!(deleted, Ok(false));
        assert!(source.exists());
    }

    #[test]
    fn selected_copy_preserves_common_root_layout_and_excludes_unselected_files() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(src_dir.path().join("CARD_A").join("DCIM")).unwrap();
        fs::create_dir_all(src_dir.path().join("CARD_B")).unwrap();
        let selected_file = src_dir.path().join("CARD_A").join("DCIM").join("A001.mov");
        let selected_folder = src_dir.path().join("CARD_B");
        fs::write(&selected_file, b"selected file").unwrap();
        fs::write(selected_folder.join("B001.wav"), b"selected folder file").unwrap();
        fs::write(src_dir.path().join("not-selected.mov"), b"leave behind").unwrap();

        let selection = SourceSelection::new(
            src_dir.path().to_path_buf(),
            vec![selected_file, selected_folder],
        )
        .unwrap();
        let outcome = run_copy_core_with_selection(
            &NoopSink,
            "selected-copy".to_string(),
            &selection,
            dst_dir.path(),
            &AtomicBool::new(false),
            crate::copy_engine::CopyOptions::new(
                VerificationMode::SourceAndDestination,
                ChecksumAlgorithm::Xxh64,
                "Selection",
                &OrganizeSettings::default(),
                false,
                false,
                None,
            ),
        );

        assert!(outcome.failed_files.is_empty());
        assert_eq!(outcome.files_copied, 2);
        assert_eq!(
            fs::read(dst_dir.path().join("CARD_A").join("DCIM").join("A001.mov")).unwrap(),
            b"selected file"
        );
        assert_eq!(
            fs::read(dst_dir.path().join("CARD_B").join("B001.wav")).unwrap(),
            b"selected folder file"
        );
        assert!(!dst_dir.path().join("not-selected.mov").exists());
        assert_eq!(outcome.verified_files.len(), 2);
        assert_eq!(outcome.mhl_entries.len(), 2);
        assert!(outcome.missing_files.is_empty());
    }

    #[test]
    fn selected_copy_mirrors_only_selected_empty_directories_when_enabled() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        let selected = src_dir.path().join("selected");
        fs::create_dir_all(selected.join("empty").join("nested")).unwrap();
        fs::create_dir_all(src_dir.path().join("unselected").join("empty")).unwrap();
        let selection = SourceSelection::new(src_dir.path().to_path_buf(), vec![selected]).unwrap();
        let organize = OrganizeSettings {
            ignore_empty_folders: false,
            ..OrganizeSettings::default()
        };

        let outcome = run_copy_core_with_selection(
            &NoopSink,
            "selected-empty-folders".to_string(),
            &selection,
            dst_dir.path(),
            &AtomicBool::new(false),
            crate::copy_engine::CopyOptions::new(
                VerificationMode::SourceAndDestination,
                ChecksumAlgorithm::Xxh64,
                "Selection",
                &organize,
                false,
                false,
                None,
            ),
        );

        assert!(outcome.failed_files.is_empty());
        assert!(dst_dir
            .path()
            .join("selected")
            .join("empty")
            .join("nested")
            .is_dir());
        assert!(!dst_dir.path().join("unselected").exists());
    }

    #[test]
    fn selected_copy_allows_a_destination_sibling_inside_the_common_root() {
        let root = tempfile::tempdir().unwrap();
        let selected = root.path().join("CARD_A");
        let destination = root.path().join("BACKUP");
        fs::create_dir_all(&selected).unwrap();
        fs::create_dir_all(&destination).unwrap();
        fs::write(selected.join("clip.mov"), b"footage").unwrap();
        let selection =
            SourceSelection::new(root.path().to_path_buf(), vec![selected.clone()]).unwrap();

        let outcome = run_copy_core_with_selection(
            &NoopSink,
            "selected-sibling-destination".to_string(),
            &selection,
            &destination,
            &AtomicBool::new(false),
            crate::copy_engine::CopyOptions::new(
                VerificationMode::SourceAndDestination,
                ChecksumAlgorithm::Xxh64,
                "Selection",
                &OrganizeSettings::default(),
                false,
                false,
                None,
            ),
        );

        assert!(outcome.failed_files.is_empty());
        assert_eq!(
            fs::read(destination.join("CARD_A").join("clip.mov")).unwrap(),
            b"footage"
        );
        assert!(selected.join("clip.mov").exists());
    }

    #[test]
    fn source_selection_deduplicates_and_prunes_children_of_selected_folders() {
        let src_dir = tempfile::tempdir().unwrap();
        let folder = src_dir.path().join("CARD");
        let nested = folder.join("DCIM").join("clip.mov");
        fs::create_dir_all(nested.parent().unwrap()).unwrap();
        fs::write(&nested, b"clip").unwrap();

        let selection =
            SourceSelection::from_paths(vec![folder.clone(), nested, folder.clone()]).unwrap();

        assert_eq!(selection.common_root(), src_dir.path());
        assert_eq!(selection.selected_paths(), &[folder]);
    }

    #[test]
    fn source_selection_rejects_parent_traversal_and_paths_outside_common_root() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let inside = root.path().join("inside.mov");
        let outside_file = outside.path().join("outside.mov");
        fs::write(&inside, b"inside").unwrap();
        fs::write(&outside_file, b"outside").unwrap();

        let outside_error =
            SourceSelection::new(root.path().to_path_buf(), vec![outside_file]).unwrap_err();
        let traversal = root.path().join("folder").join("..").join("inside.mov");
        let traversal_error =
            SourceSelection::new(root.path().to_path_buf(), vec![traversal]).unwrap_err();

        assert!(outside_error.to_string().contains("common root"));
        assert!(traversal_error.to_string().contains("parent"));
    }

    #[test]
    fn source_selection_rejects_links_inside_a_selected_folder() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let selected = root.path().join("selected");
        fs::create_dir(&selected).unwrap();
        crate::path_safety::link_dir(outside.path(), &selected.join("linked"));

        let error = SourceSelection::from_paths(vec![selected]).unwrap_err();

        assert!(error.to_string().contains("link") || error.to_string().contains("reparse"));
    }

    #[test]
    fn selected_file_replaced_by_link_after_scan_is_not_copied() {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let selected_file = source.path().join("clip.mov");
        let outside_file = outside.path().join("outside.mov");
        fs::write(&selected_file, b"selected bytes").unwrap();
        fs::write(&outside_file, b"outside bytes").unwrap();
        let selection = SourceSelection::from_paths(vec![selected_file.clone()]).unwrap();
        let sink = SwapSelectedFileForLinkOnScan {
            selected_file,
            outside_file,
        };

        let outcome = run_copy_core_with_selection(
            &sink,
            "selected-link-swap".to_string(),
            &selection,
            destination.path(),
            &AtomicBool::new(false),
            crate::copy_engine::CopyOptions::new(
                VerificationMode::SourceAndDestination,
                ChecksumAlgorithm::Xxh64,
                "CARD",
                &OrganizeSettings::default(),
                false,
                false,
                None,
            ),
        );

        assert_eq!(outcome.files_copied, 0);
        assert_eq!(outcome.failed_files.len(), 1);
        assert!(!destination.path().join("clip.mov").exists());
        assert!(!destination
            .path()
            .join("clip.mov.selected-link-swap.ofkit-partial")
            .exists());
    }

    #[test]
    fn retries_up_to_the_attempt_budget_then_gives_up() {
        assert!(should_retry_copy(1, false));
        assert!(should_retry_copy(2, false));
        assert!(
            !should_retry_copy(MAX_COPY_ATTEMPTS, false),
            "the last allotted attempt must not trigger yet another retry"
        );
    }

    #[test]
    fn never_retries_a_cancelled_copy() {
        assert!(
            !should_retry_copy(1, true),
            "retrying after cancellation would ignore the user's request to stop"
        );
    }

    #[test]
    fn copies_nested_files_and_preserves_bytes() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();

        fs::write(src_dir.path().join("a.txt"), b"hello world").unwrap();
        fs::create_dir_all(src_dir.path().join("nested")).unwrap();
        fs::write(src_dir.path().join("nested").join("b.bin"), vec![7u8; 5000]).unwrap();

        let cancel_flag = AtomicBool::new(false);
        let outcome = run_copy_core(
            &NoopSink,
            "test-job".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::Transfer,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                false,
                false,
                None,
            ),
        );

        assert!(!outcome.cancelled);
        assert_eq!(outcome.files_copied, 2);
        assert!(outcome.failed_files.is_empty());
        assert_eq!(outcome.bytes_copied, 11 + 5000);

        assert_eq!(
            fs::read(dst_dir.path().join("a.txt")).unwrap(),
            b"hello world"
        );
        assert_eq!(
            fs::read(dst_dir.path().join("nested").join("b.bin")).unwrap(),
            vec![7u8; 5000]
        );
    }

    #[test]
    fn find_missing_files_flags_a_gone_file_but_not_a_present_one() {
        let dst_dir = tempfile::tempdir().unwrap();
        fs::write(dst_dir.path().join("present.mp4"), b"data").unwrap();
        // "gone.mp4" is deliberately never created on disk.

        let entry = |relative_path: &str| MhlFileEntry {
            relative_path: relative_path.to_string(),
            size: 4,
            modified: SystemTime::now(),
            checksum: Some("abc".to_string()),
            algorithm: ChecksumAlgorithm::Xxh64,
            hashed_at: SystemTime::now(),
            legacy_checksum: None,
            legacy_algorithm: None,
        };
        let mhl_entries = vec![entry("present.mp4"), entry("gone.mp4")];

        let missing = find_missing_files(dst_dir.path(), &mhl_entries, &[]);
        assert_eq!(missing, vec!["gone.mp4".to_string()]);
    }

    #[test]
    fn find_missing_files_also_checks_skipped_duplicate_files() {
        let dst_dir = tempfile::tempdir().unwrap();
        // "existing.mp4" is deliberately never created, simulating it
        // vanishing after being scanned as an already-present duplicate to skip.
        let skipped = vec![SkippedFile {
            path: "existing.mp4".to_string(),
        }];

        let missing = find_missing_files(dst_dir.path(), &[], &skipped);
        assert_eq!(missing, vec!["existing.mp4".to_string()]);
    }

    #[test]
    fn a_clean_transfer_reports_no_missing_files() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        fs::write(src_dir.path().join("a.txt"), b"hello world").unwrap();

        let cancel_flag = AtomicBool::new(false);
        let outcome = run_copy_core(
            &NoopSink,
            "job-clean-missing".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::Transfer,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                false,
                false,
                None,
            ),
        );

        assert!(outcome.missing_files.is_empty());
    }

    #[test]
    fn a_cancelled_job_never_reports_missing_files() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        fs::write(src_dir.path().join("big.bin"), vec![1u8; 5 * 1024 * 1024]).unwrap();

        let cancel_flag = AtomicBool::new(true); // pre-cancelled
        let outcome = run_copy_core(
            &NoopSink,
            "job-cancel-missing".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::Transfer,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                false,
                false,
                None,
            ),
        );

        assert!(outcome.cancelled);
        assert!(
            outcome.missing_files.is_empty(),
            "an incomplete/cancelled transfer is expected to be missing files -- not a Missing Files alert"
        );
    }

    #[test]
    fn cancelling_removes_partial_destination_file() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();

        // Large enough to span multiple 1 MiB chunks so cancellation lands mid-file.
        fs::write(src_dir.path().join("big.bin"), vec![1u8; 5 * 1024 * 1024]).unwrap();

        let cancel_flag = AtomicBool::new(true); // pre-cancelled
        let outcome = run_copy_core(
            &NoopSink,
            "test-job-cancel".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::Transfer,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                false,
                false,
                None,
            ),
        );

        assert!(outcome.cancelled);
        assert!(!dst_dir.path().join("big.bin").exists());
        assert!(
            fs::read_dir(dst_dir.path()).unwrap().next().is_none(),
            "the staging file it was streaming into must be cleaned up too, or it would sit \
             there forever under a name Duplicate Detection never even looks at"
        );
    }

    #[test]
    fn a_stale_staging_leftover_from_a_previous_crash_is_silently_overwritten() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        fs::write(src_dir.path().join("clip.mov"), b"camera footage").unwrap();

        // Simulates the app being killed mid-copy on a previous run: a
        // half-written staging file left behind under the same name this
        // run will also pick for its own staging path.
        fs::write(
            dst_dir
                .path()
                .join("clip.mov.job-stale-staging.ofkit-partial"),
            b"GARBAGE-FROM-A-CRASHED-RUN",
        )
        .unwrap();

        let cancel_flag = AtomicBool::new(false);
        let outcome = run_copy_core(
            &NoopSink,
            "job-stale-staging".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::SourceAndDestination,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                false,
                false,
                None,
            ),
        );

        assert!(outcome.failed_files.is_empty());
        assert_eq!(
            fs::read(dst_dir.path().join("clip.mov")).unwrap(),
            b"camera footage",
            "a stale leftover staging file must not corrupt or block a fresh retry"
        );
        assert!(!dst_dir
            .path()
            .join("clip.mov.job-stale-staging.ofkit-partial")
            .exists());
    }

    #[test]
    fn checksum_mismatch_in_source_and_destination_mode_leaves_no_file_under_any_name() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        let src_file = src_dir.path().join("clip.mov");
        fs::write(&src_file, b"camera footage").unwrap();
        let meta = fs::metadata(&src_file).unwrap();

        // A source MHL claiming a checksum that doesn't match the real bytes
        // (MHL Awareness reuses it instead of rehashing) deterministically
        // forces the Source & Destination re-read below to detect a
        // mismatch, without needing to corrupt anything mid-write.
        let bogus_entry = MhlFileEntry {
            relative_path: "clip.mov".to_string(),
            size: meta.len(),
            modified: meta.modified().unwrap(),
            checksum: Some("0000000000000000".to_string()),
            algorithm: ChecksumAlgorithm::Xxh64,
            hashed_at: SystemTime::now(),
            legacy_checksum: None,
            legacy_algorithm: None,
        };
        mhl::write_mhl(
            src_dir.path(),
            &[bogus_entry],
            SystemTime::now(),
            SystemTime::now(),
        )
        .unwrap();

        let cancel_flag = AtomicBool::new(false);
        let outcome = run_copy_core(
            &NoopSink,
            "job-mismatch".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::SourceAndDestination,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                false,
                false,
                None,
            ),
        );

        // `write_mhl` drops the source MHL directly into `src_dir`, so the
        // scan also picks up that `.mhl` file itself as an ordinary (and
        // perfectly verifiable) file to copy -- assertions below are scoped
        // to `clip.mov` specifically rather than the whole outcome.
        assert_eq!(outcome.failed_files.len(), 1);
        assert_eq!(outcome.failed_files[0].path, "clip.mov");
        assert!(!outcome.verified_files.iter().any(|f| f.path == "clip.mov"));
        assert!(!outcome
            .mhl_entries
            .iter()
            .any(|e| e.relative_path == "clip.mov"));
        assert!(
            !dst_dir.path().join("clip.mov").exists(),
            "an unverified copy must never be renamed into its final, trusted-looking name"
        );
        assert!(
            !fs::read_dir(dst_dir.path())
                .unwrap()
                .any(|item| is_partial_copy(&item.unwrap().path())),
            "the failed staging attempt must be cleaned up, not left behind indefinitely"
        );
    }

    #[test]
    fn missing_source_reports_failure_without_panicking() {
        let dst_dir = tempfile::tempdir().unwrap();
        let cancel_flag = AtomicBool::new(false);

        let outcome = run_copy_core(
            &NoopSink,
            "test-job-missing".to_string(),
            Path::new("Z:\\this\\path\\does\\not\\exist"),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::Transfer,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                false,
                false,
                None,
            ),
        );

        assert_eq!(outcome.files_copied, 0);
        assert_eq!(outcome.failed_files.len(), 1);
    }

    #[test]
    fn progress_events_report_growing_byte_count() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        fs::write(src_dir.path().join("f.bin"), vec![9u8; 200]).unwrap();

        struct RecordingSink {
            calls: Mutex<Vec<u64>>,
        }
        impl ProgressSink for RecordingSink {
            fn on_scan(&self, _total_files: u64, _total_bytes: u64) {}
            fn on_progress(&self, payload: ProgressPayload) {
                self.calls.lock().unwrap().push(payload.bytes_copied);
            }
        }

        let sink = RecordingSink {
            calls: Mutex::new(Vec::new()),
        };
        let cancel_flag = AtomicBool::new(false);
        run_copy_core(
            &sink,
            "job".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::Transfer,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                false,
                false,
                None,
            ),
        );

        // The final flush always emits at least one progress event.
        let calls = sink.calls.lock().unwrap();
        assert!(!calls.is_empty());
        assert_eq!(*calls.last().unwrap(), 200);
    }

    #[test]
    fn transfer_mode_skips_hashing() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        fs::write(src_dir.path().join("a.txt"), b"hello").unwrap();

        let cancel_flag = AtomicBool::new(false);
        let outcome = run_copy_core(
            &NoopSink,
            "job-transfer".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::Transfer,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                false,
                false,
                None,
            ),
        );

        assert!(!outcome.cancelled);
        assert!(outcome.failed_files.is_empty());
        assert!(
            outcome.verified_files.is_empty(),
            "Transfer mode must not compute checksums"
        );
    }

    #[test]
    fn source_mode_records_checksum_without_rereading_destination() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        fs::write(src_dir.path().join("a.txt"), b"hello").unwrap();

        let cancel_flag = AtomicBool::new(false);
        let outcome = run_copy_core(
            &NoopSink,
            "job-source".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::Source,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                false,
                false,
                None,
            ),
        );

        assert!(outcome.failed_files.is_empty());
        assert_eq!(outcome.verified_files.len(), 1);
        assert_eq!(outcome.verified_files[0].path, "a.txt");
        assert_eq!(
            outcome.verified_files[0].checksum,
            checksum::hash_file(&src_dir.path().join("a.txt"), ChecksumAlgorithm::Xxh64).unwrap()
        );
    }

    #[test]
    fn source_and_destination_mode_verifies_successful_copy() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        fs::write(src_dir.path().join("a.txt"), vec![42u8; 10_000]).unwrap();

        let cancel_flag = AtomicBool::new(false);
        let outcome = run_copy_core(
            &NoopSink,
            "job-verify".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::SourceAndDestination,
                ChecksumAlgorithm::Md5,
                "Source",
                &OrganizeSettings::default(),
                false,
                false,
                None,
            ),
        );

        assert!(outcome.failed_files.is_empty());
        assert_eq!(outcome.verified_files.len(), 1);
        assert_eq!(outcome.verified_files[0].algorithm, ChecksumAlgorithm::Md5);
        // Confirms the recorded checksum really is the destination's checksum,
        // not just an unchecked copy of whatever the source hasher produced.
        let dest_hash =
            checksum::hash_file(&dst_dir.path().join("a.txt"), ChecksumAlgorithm::Md5).unwrap();
        assert_eq!(outcome.verified_files[0].checksum, dest_hash);
    }

    #[test]
    fn re_running_the_same_transfer_skips_already_offloaded_files() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        fs::write(src_dir.path().join("clip.mp4"), b"camera footage").unwrap();

        let run = |cancel: &AtomicBool| {
            run_copy_core(
                &NoopSink,
                "job-dedup".to_string(),
                src_dir.path(),
                dst_dir.path(),
                cancel,
                crate::copy_engine::CopyOptions::new(
                    VerificationMode::Transfer,
                    ChecksumAlgorithm::Xxh64,
                    "Source",
                    &OrganizeSettings::default(),
                    false,
                    false,
                    None,
                ),
            )
        };

        let first = run(&AtomicBool::new(false));
        assert_eq!(first.files_copied, 1);
        assert!(first.skipped_files.is_empty());

        // Re-offloading the same card to the same destination (a real DIT
        // workflow: verifying a card offloaded correctly before formatting
        // it) must not re-copy or corrupt what's already there.
        let second = run(&AtomicBool::new(false));
        assert_eq!(second.skipped_files.len(), 1);
        assert_eq!(second.skipped_files[0].path, "clip.mp4");
        assert_eq!(
            fs::read(dst_dir.path().join("clip.mp4")).unwrap(),
            b"camera footage"
        );
    }

    #[test]
    fn matching_size_and_mtime_but_different_bytes_are_not_skipped_or_deleted_on_move() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        let src_path = src_dir.path().join("clip.mov");
        let dst_path = dst_dir.path().join("clip.mov");
        fs::write(&src_path, b"SOURCE-CONTENT").unwrap();
        fs::write(&dst_path, b"DESTIN-CONTENT").unwrap();
        assert_eq!(
            fs::metadata(&src_path).unwrap().len(),
            fs::metadata(&dst_path).unwrap().len()
        );
        let source_modified = fs::metadata(&src_path).unwrap().modified().unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&dst_path)
            .unwrap()
            .set_modified(source_modified)
            .unwrap();

        let outcome = run_copy_core(
            &NoopSink,
            "job-safe-duplicate-move".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &AtomicBool::new(false),
            crate::copy_engine::CopyOptions::new(
                VerificationMode::SourceAndDestination,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                true,
                false,
                None,
            ),
        );

        assert!(!src_path.exists(), "Move may delete the source only after the different bytes were copied and verified under a new name");
        assert_eq!(fs::read(&dst_path).unwrap(), b"DESTIN-CONTENT");
        assert!(outcome.skipped_files.is_empty());
        assert_eq!(outcome.deleted_source_files, vec!["clip 2.mov".to_string()]);
        assert_eq!(outcome.renamed_files.len(), 1);
        assert_eq!(
            fs::read(dst_dir.path().join("clip 2.mov")).unwrap(),
            b"SOURCE-CONTENT"
        );
    }

    #[test]
    fn name_collision_with_different_content_is_renamed_not_overwritten() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();

        // Two different cards that both start clip numbering at C0001.mp4.
        fs::write(src_dir.path().join("C0001.mp4"), b"card A footage").unwrap();
        fs::write(
            dst_dir.path().join("C0001.mp4"),
            b"card B footage, already offloaded",
        )
        .unwrap();

        let cancel_flag = AtomicBool::new(false);
        let outcome = run_copy_core(
            &NoopSink,
            "job-collision".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::Transfer,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                false,
                false,
                None,
            ),
        );

        assert!(outcome.failed_files.is_empty());
        assert!(outcome.skipped_files.is_empty());
        assert_eq!(outcome.renamed_files.len(), 1);
        assert_eq!(outcome.renamed_files[0].original_path, "C0001.mp4");
        assert_eq!(outcome.renamed_files[0].renamed_to, "C0001 2.mp4");

        // The pre-existing file must survive untouched, and the new one
        // lands under the renamed path with the new card's actual content.
        assert_eq!(
            fs::read(dst_dir.path().join("C0001.mp4")).unwrap(),
            b"card B footage, already offloaded"
        );
        assert_eq!(
            fs::read(dst_dir.path().join("C0001 2.mp4")).unwrap(),
            b"card A footage"
        );
    }

    #[test]
    fn copy_preserves_the_source_modified_time() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();

        let src_path = src_dir.path().join("clip.mp4");
        fs::write(&src_path, b"camera footage").unwrap();

        // Simulate camera footage recorded years ago, not just-now test
        // fixture data -- a same-second mtime wouldn't be able to tell
        // "preserved the source's time" apart from "defaulted to now".
        let years_ago = SystemTime::now() - std::time::Duration::from_secs(5 * 365 * 24 * 3600);
        fs::OpenOptions::new()
            .write(true)
            .open(&src_path)
            .unwrap()
            .set_modified(years_ago)
            .unwrap();

        let cancel_flag = AtomicBool::new(false);
        run_copy_core(
            &NoopSink,
            "job-mtime".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::Transfer,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                false,
                false,
                None,
            ),
        );

        let dest_modified = fs::metadata(dst_dir.path().join("clip.mp4"))
            .unwrap()
            .modified()
            .unwrap();
        let source_modified = fs::metadata(&src_path).unwrap().modified().unwrap();
        assert_eq!(
            dest_modified, source_modified,
            "destination mtime must mirror the source's, or a second offload of the \
             same card would misdetect every file as a rename-worthy collision instead \
             of an already-copied duplicate"
        );
    }

    #[test]
    fn organize_rename_and_folder_templates_control_the_destination_layout() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        fs::write(src_dir.path().join("C0001.MP4"), b"footage").unwrap();

        let organize = OrganizeSettings {
            rename_template: Some("{Source Name}_{File Counter}".to_string()),
            folder_template: Some("{File Extension}".to_string()),
            ..OrganizeSettings::default()
        };

        let cancel_flag = AtomicBool::new(false);
        let outcome = run_copy_core(
            &NoopSink,
            "job-organize-rename".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::Transfer,
                ChecksumAlgorithm::Xxh64,
                "A-Cam",
                &organize,
                false,
                false,
                None,
            ),
        );

        assert!(outcome.failed_files.is_empty());
        assert_eq!(
            fs::read(dst_dir.path().join("MP4").join("A-Cam_00001.MP4")).unwrap(),
            b"footage"
        );
    }

    #[test]
    fn organize_selective_filter_excludes_matching_files_from_the_copy() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        fs::write(src_dir.path().join("clip.mp4"), b"footage").unwrap();
        fs::write(src_dir.path().join("clip.xml"), b"sidecar").unwrap();

        let mut organize = OrganizeSettings::default();
        organize.selective_copy = crate::organize::SelectiveCopyFilter {
            mode: crate::organize::SelectiveCopyMode::Exclude,
            patterns: vec![".xml".to_string()],
        };

        let cancel_flag = AtomicBool::new(false);
        let outcome = run_copy_core(
            &NoopSink,
            "job-organize-filter".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::Transfer,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &organize,
                false,
                false,
                None,
            ),
        );

        assert_eq!(outcome.files_copied, 1);
        assert!(dst_dir.path().join("clip.mp4").exists());
        assert!(!dst_dir.path().join("clip.xml").exists());
    }

    #[test]
    fn organize_bundle_ignore_skips_a_small_bundle_but_keeps_a_populated_one() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();

        let empty_bundle = src_dir.path().join("PRIVATE");
        fs::create_dir_all(&empty_bundle).unwrap();
        fs::write(empty_bundle.join("stub.bin"), vec![0u8; 10]).unwrap();
        fs::write(src_dir.path().join("clip.mp4"), vec![0u8; 10_000]).unwrap();

        let mut organize = OrganizeSettings::default();
        organize.bundle_ignore = Some(crate::organize::BundleIgnoreRule {
            name: "PRIVATE".to_string(),
            max_size_bytes: 100,
        });

        let cancel_flag = AtomicBool::new(false);
        let outcome = run_copy_core(
            &NoopSink,
            "job-organize-bundle".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::Transfer,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &organize,
                false,
                false,
                None,
            ),
        );

        assert_eq!(outcome.files_copied, 1);
        assert!(dst_dir.path().join("clip.mp4").exists());
        assert!(!dst_dir.path().join("PRIVATE").exists());
    }

    #[test]
    fn os_junk_files_are_never_copied() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        fs::write(src_dir.path().join("clip.mp4"), b"footage").unwrap();
        fs::write(src_dir.path().join(".DS_Store"), b"finder metadata").unwrap();
        fs::write(src_dir.path().join("Thumbs.db"), b"thumbnail cache").unwrap();
        fs::create_dir_all(src_dir.path().join("System Volume Information")).unwrap();
        fs::write(
            src_dir
                .path()
                .join("System Volume Information/IndexerVolumeGuid"),
            b"junk",
        )
        .unwrap();

        let cancel_flag = AtomicBool::new(false);
        let outcome = run_copy_core(
            &NoopSink,
            "job-junk".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::Transfer,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                false,
                false,
                None,
            ),
        );

        assert_eq!(outcome.files_copied, 1);
        assert!(dst_dir.path().join("clip.mp4").exists());
        assert!(!dst_dir.path().join(".DS_Store").exists());
        assert!(!dst_dir.path().join("Thumbs.db").exists());
        assert!(!dst_dir.path().join("System Volume Information").exists());
    }

    #[test]
    fn verified_copies_populate_mhl_entries_with_the_matching_checksum() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        fs::write(src_dir.path().join("clip.mp4"), b"camera footage").unwrap();

        let cancel_flag = AtomicBool::new(false);
        let outcome = run_copy_core(
            &NoopSink,
            "job-mhl".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::SourceAndDestination,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                false,
                false,
                None,
            ),
        );

        assert_eq!(outcome.mhl_entries.len(), 1);
        assert_eq!(outcome.mhl_entries[0].relative_path, "clip.mp4");
        assert_eq!(
            outcome.mhl_entries[0].checksum.as_deref(),
            Some(outcome.verified_files[0].checksum.as_str()),
        );
    }

    #[test]
    fn a_legacy_checksum_algorithm_is_computed_alongside_the_primary_one() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        let src_file = src_dir.path().join("clip.mp4");
        fs::write(&src_file, b"camera footage").unwrap();

        let cancel_flag = AtomicBool::new(false);
        let outcome = run_copy_core(
            &NoopSink,
            "job-legacy-checksum".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::SourceAndDestination,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                false,
                false,
                Some(ChecksumAlgorithm::Sha1),
            ),
        );

        let expected_legacy = checksum::hash_file(&src_file, ChecksumAlgorithm::Sha1).unwrap();
        assert_eq!(
            outcome.verified_files[0].legacy_checksum.as_deref(),
            Some(expected_legacy.as_str())
        );
        assert_eq!(
            outcome.verified_files[0].legacy_algorithm,
            Some(ChecksumAlgorithm::Sha1)
        );
        assert_eq!(
            outcome.mhl_entries[0].legacy_checksum.as_deref(),
            Some(expected_legacy.as_str())
        );

        let xml = mhl::render_mhl(&outcome.mhl_entries, SystemTime::now(), SystemTime::now());
        assert!(xml.contains(&format!("<sha1>{expected_legacy}</sha1>")));
    }

    #[test]
    fn transfer_mode_copies_still_populate_mhl_entries_without_a_checksum() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        fs::write(src_dir.path().join("clip.mp4"), b"camera footage").unwrap();

        let cancel_flag = AtomicBool::new(false);
        let outcome = run_copy_core(
            &NoopSink,
            "job-mhl-transfer".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::Transfer,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                false,
                false,
                None,
            ),
        );

        assert_eq!(outcome.mhl_entries.len(), 1);
        assert!(
            outcome.mhl_entries[0].checksum.is_none(),
            "Transfer mode never computes a hash, so the MHL entry must be size-only"
        );
    }

    #[test]
    fn mhl_awareness_reuses_a_source_checksum_only_when_the_destination_is_checked() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        let src_file = src_dir.path().join("clip.mp4");
        fs::write(&src_file, b"camera footage").unwrap();
        let meta = fs::metadata(&src_file).unwrap();

        // Plants a source MHL recording a deliberately *wrong* checksum: if
        // the copy engine's MHL Awareness reuses it instead of rehashing the
        // real bytes, the recorded checksum will be this bogus value rather
        // than the file's true XXH64.
        let fake_entry = MhlFileEntry {
            relative_path: "clip.mp4".to_string(),
            size: meta.len(),
            modified: meta.modified().unwrap(),
            checksum: Some("deadbeefdeadbeef".to_string()),
            algorithm: ChecksumAlgorithm::Xxh64,
            hashed_at: SystemTime::now(),
            legacy_checksum: None,
            legacy_algorithm: None,
        };
        mhl::write_mhl(
            src_dir.path(),
            &[fake_entry],
            SystemTime::now(),
            SystemTime::now(),
        )
        .unwrap();

        let run = |mode: VerificationMode, destination: &Path| {
            run_copy_core(
                &NoopSink,
                "job-mhl-awareness".to_string(),
                src_dir.path(),
                destination,
                &AtomicBool::new(false),
                crate::copy_engine::CopyOptions::new(
                    mode,
                    ChecksumAlgorithm::Xxh64,
                    "Source",
                    &OrganizeSettings::default(),
                    false,
                    false,
                    None,
                ),
            )
        };

        // Source mode never reads the destination, so it must hash for real.
        let outcome = run(VerificationMode::Source, dst_dir.path());
        assert!(outcome.failed_files.is_empty());
        let clip_verification = outcome
            .verified_files
            .iter()
            .find(|f| f.path == "clip.mp4")
            .expect("clip.mp4 should have been copied and verified");
        assert_eq!(
            clip_verification.checksum,
            checksum::hash_file(&src_file, ChecksumAlgorithm::Xxh64).unwrap(),
            "Source mode must not record a checksum it never computed"
        );

        // Source & Destination reuses it, and the destination re-read then
        // catches that the bytes do not match the bogus value.
        let second_dst = tempfile::tempdir().unwrap();
        let outcome = run(VerificationMode::SourceAndDestination, second_dst.path());
        assert!(
            outcome.failed_files.iter().any(|f| f.path == "clip.mp4"),
            "the reused checksum must be checked against the destination"
        );
        assert!(!second_dst.path().join("clip.mp4").exists());
    }

    #[test]
    fn mhl_awareness_ignores_a_source_mhl_entry_whose_size_no_longer_matches() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        let src_file = src_dir.path().join("clip.mp4");
        fs::write(&src_file, b"camera footage").unwrap();
        let meta = fs::metadata(&src_file).unwrap();

        // The MHL's recorded size no longer matches the live file, so its
        // (bogus) checksum must be ignored and the real content rehashed.
        let stale_entry = MhlFileEntry {
            relative_path: "clip.mp4".to_string(),
            size: meta.len() + 1,
            modified: meta.modified().unwrap(),
            checksum: Some("deadbeefdeadbeef".to_string()),
            algorithm: ChecksumAlgorithm::Xxh64,
            hashed_at: SystemTime::now(),
            legacy_checksum: None,
            legacy_algorithm: None,
        };
        mhl::write_mhl(
            src_dir.path(),
            &[stale_entry],
            SystemTime::now(),
            SystemTime::now(),
        )
        .unwrap();

        let cancel_flag = AtomicBool::new(false);
        let outcome = run_copy_core(
            &NoopSink,
            "job-mhl-awareness-stale".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::Source,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                false,
                false,
                None,
            ),
        );

        let clip_verification = outcome
            .verified_files
            .iter()
            .find(|f| f.path == "clip.mp4")
            .expect("clip.mp4 should have been copied and verified");
        assert_eq!(
            clip_verification.checksum,
            checksum::hash_file(&src_file, ChecksumAlgorithm::Xxh64).unwrap(),
            "a stale MHL entry must never override a freshly computed checksum"
        );
    }

    #[test]
    fn move_delete_refuses_a_source_that_changed_after_verification() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("clip.mov");
        fs::write(&source, b"verified bytes").unwrap();
        let expected = checksum::hash_file(&source, ChecksumAlgorithm::Xxh64).unwrap();
        fs::write(&source, b"replacement bytes").unwrap();
        let mut deleted = Vec::new();
        let mut failed = Vec::new();

        try_move_delete_source(
            dir.path(),
            &source,
            "clip.mov",
            ChecksumAlgorithm::Xxh64,
            &expected,
            &AtomicBool::new(false),
            &mut deleted,
            &mut failed,
        );

        assert!(source.exists());
        assert!(deleted.is_empty());
        assert_eq!(failed.len(), 1);
    }

    #[test]
    fn move_deletes_the_source_once_verified() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        let src_file = src_dir.path().join("clip.mp4");
        fs::write(&src_file, b"camera footage").unwrap();

        let cancel_flag = AtomicBool::new(false);
        let outcome = run_copy_core(
            &NoopSink,
            "job-move".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::SourceAndDestination,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                true,
                false,
                None,
            ),
        );

        assert!(outcome.failed_files.is_empty());
        assert_eq!(outcome.deleted_source_files, vec!["clip.mp4".to_string()]);
        assert!(outcome.move_delete_failed.is_empty());
        assert!(
            !src_file.exists(),
            "the source copy should be gone once verified"
        );
        assert_eq!(
            fs::read(dst_dir.path().join("clip.mp4")).unwrap(),
            b"camera footage",
            "the destination copy must still be intact"
        );
    }

    #[test]
    fn same_volume_move_renames_instead_of_copying_and_still_records_a_checksum() {
        // Both tempdirs land under the OS temp root, i.e. the same real
        // volume in any normal test environment -- exercising the actual
        // `disks::volume_signature` comparison, not a stub.
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        let src_file = src_dir.path().join("clip.mp4");
        fs::write(&src_file, b"camera footage").unwrap();

        let cancel_flag = AtomicBool::new(false);
        let outcome = run_copy_core(
            &NoopSink,
            "job-same-volume-move".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::Source,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                false,
                true,
                None,
            ),
        );

        assert!(outcome.failed_files.is_empty());
        assert!(
            !src_file.exists(),
            "the source file should have been renamed away"
        );
        assert_eq!(outcome.deleted_source_files, vec!["clip.mp4".to_string()]);
        assert_eq!(
            fs::read(dst_dir.path().join("clip.mp4")).unwrap(),
            b"camera footage"
        );
        assert_eq!(
            outcome.verified_files.first().map(|f| &f.checksum),
            Some(
                &checksum::hash_file(
                    dst_dir.path().join("clip.mp4").as_path(),
                    ChecksumAlgorithm::Xxh64
                )
                .unwrap()
            ),
            "a checksum should still be recorded even though the write side was a rename"
        );
    }

    #[test]
    fn same_volume_move_is_a_noop_fast_path_when_disabled() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        let src_file = src_dir.path().join("clip.mp4");
        fs::write(&src_file, b"camera footage").unwrap();

        let cancel_flag = AtomicBool::new(false);
        let outcome = run_copy_core(
            &NoopSink,
            "job-same-volume-move-disabled".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::Source,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                false,
                false,
                None,
            ),
        );

        assert!(outcome.failed_files.is_empty());
        assert!(
            src_file.exists(),
            "with the setting off, a same-volume transfer must still copy (not move) the source"
        );
        assert!(outcome.deleted_source_files.is_empty());
    }

    #[test]
    fn move_never_deletes_anything_in_transfer_mode() {
        // Transfer mode never hashes, so there's no cryptographic proof the
        // copy is intact -- Move must refuse to delete the only copy of a
        // file on that basis alone, regardless of the caller's setting.
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        let src_file = src_dir.path().join("clip.mp4");
        fs::write(&src_file, b"camera footage").unwrap();

        let cancel_flag = AtomicBool::new(false);
        let outcome = run_copy_core(
            &NoopSink,
            "job-move-transfer".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::Transfer,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                true,
                false,
                None,
            ),
        );

        assert!(outcome.deleted_source_files.is_empty());
        assert!(
            src_file.exists(),
            "Transfer mode gives no verification to delete on"
        );
    }

    #[test]
    fn move_deletes_the_source_of_an_already_offloaded_skip() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        let src_file = src_dir.path().join("clip.mp4");
        fs::write(&src_file, b"camera footage").unwrap();

        // First offload leaves an identical file at the destination.
        run_copy_core(
            &NoopSink,
            "job-move-skip-1".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &AtomicBool::new(false),
            crate::copy_engine::CopyOptions::new(
                VerificationMode::Transfer,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                false,
                false,
                None,
            ),
        );
        assert!(src_file.exists());

        // Re-running with Move on should still remove the source even though
        // this pass only *skips* the file (dedup, not a fresh verified copy)
        // -- the data is already safely and identically at the destination.
        let outcome = run_copy_core(
            &NoopSink,
            "job-move-skip-2".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &AtomicBool::new(false),
            crate::copy_engine::CopyOptions::new(
                VerificationMode::SourceAndDestination,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                true,
                false,
                None,
            ),
        );

        assert_eq!(outcome.skipped_files.len(), 1);
        assert_eq!(outcome.deleted_source_files, vec!["clip.mp4".to_string()]);
        assert!(!src_file.exists());
    }

    #[test]
    fn broken_media_is_detected_and_still_copied_when_the_sink_allows_it() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        fs::write(src_dir.path().join("good.mp4"), b"footage").unwrap();
        fs::write(src_dir.path().join("dropped.mp4"), b"").unwrap();

        let cancel_flag = AtomicBool::new(false);
        // NoopSink's default `on_broken_media` continues, mirroring
        // `auto_continue_on_broken_media` being on from the sink's point of view.
        let outcome = run_copy_core(
            &NoopSink,
            "job-broken-media".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::Transfer,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                false,
                false,
                None,
            ),
        );

        assert_eq!(outcome.broken_media_files, vec!["dropped.mp4".to_string()]);
        // Still copied -- Broken Media Detection is an alert, not a filter.
        assert_eq!(outcome.files_copied, 2);
        assert!(dst_dir.path().join("dropped.mp4").exists());
    }

    #[test]
    fn broken_media_alert_can_abort_the_job_before_anything_is_copied() {
        struct AbortingSink;
        impl ProgressSink for AbortingSink {
            fn on_scan(&self, _total_files: u64, _total_bytes: u64) {}
            fn on_progress(&self, _payload: ProgressPayload) {}
            fn on_broken_media(&self, _files: &[String]) -> bool {
                false
            }
        }

        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        fs::write(src_dir.path().join("good.mp4"), b"footage").unwrap();
        fs::write(src_dir.path().join("dropped.mp4"), b"").unwrap();

        let cancel_flag = AtomicBool::new(false);
        let outcome = run_copy_core(
            &AbortingSink,
            "job-broken-media-abort".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::Transfer,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                false,
                false,
                None,
            ),
        );

        assert!(outcome.cancelled);
        assert_eq!(outcome.files_copied, 0);
        assert_eq!(outcome.broken_media_files, vec!["dropped.mp4".to_string()]);
        assert!(
            !dst_dir.path().join("good.mp4").exists(),
            "aborting on the alert must happen before any file (even a healthy one) is copied"
        );
    }

    #[test]
    fn auto_continue_on_broken_media_skips_the_alert_entirely() {
        struct PanicsIfAskedSink;
        impl ProgressSink for PanicsIfAskedSink {
            fn on_scan(&self, _total_files: u64, _total_bytes: u64) {}
            fn on_progress(&self, _payload: ProgressPayload) {}
            fn on_broken_media(&self, _files: &[String]) -> bool {
                panic!("must not be called when auto_continue_on_broken_media is set");
            }
        }

        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        fs::write(src_dir.path().join("dropped.mp4"), b"").unwrap();

        let organize = OrganizeSettings {
            auto_continue_on_broken_media: true,
            ..OrganizeSettings::default()
        };

        let cancel_flag = AtomicBool::new(false);
        let outcome = run_copy_core(
            &PanicsIfAskedSink,
            "job-broken-media-auto".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &cancel_flag,
            crate::copy_engine::CopyOptions::new(
                VerificationMode::Transfer,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &organize,
                false,
                false,
                None,
            ),
        );

        // Still recorded for the transfer log/report even though nobody was asked.
        assert_eq!(outcome.broken_media_files, vec!["dropped.mp4".to_string()]);
        assert_eq!(outcome.files_copied, 1);
    }

    #[test]
    fn move_never_deletes_a_file_that_failed_to_copy() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(src_dir.path().join("sub")).unwrap();
        let src_file = src_dir.path().join("sub").join("clip.mp4");
        fs::write(&src_file, b"camera footage").unwrap();

        // A plain file already sitting where the destination's parent
        // directory needs to go forces `create_dir_all` to fail -- portable
        // and independent of any real disk-full/permission error.
        fs::write(dst_dir.path().join("sub"), b"not a directory").unwrap();

        let outcome = run_copy_core(
            &NoopSink,
            "job-move-failed".to_string(),
            src_dir.path(),
            dst_dir.path(),
            &AtomicBool::new(false),
            crate::copy_engine::CopyOptions::new(
                VerificationMode::SourceAndDestination,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &OrganizeSettings::default(),
                true,
                false,
                None,
            ),
        );

        assert_eq!(outcome.failed_files.len(), 1);
        assert!(outcome.deleted_source_files.is_empty());
        assert!(
            src_file.exists(),
            "a failed copy must never delete the only remaining copy"
        );
    }
}
