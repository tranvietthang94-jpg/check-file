use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, Runtime};
use uuid::Uuid;

use crate::checksum::ChecksumAlgorithm;
use crate::copy_engine::{
    self, CopyOutcome, ExpectedChecksums, FailedFile, JobRegistry, VerificationMode,
};
use crate::organize::OrganizeSettings;
use crate::source_selection::SourceSelection;

pub const GROUP_JOB_ADDED_EVENT: &str = "transfer-group-job-added";

/// How a source fans out to multiple destinations.
/// - `Parallel`: every destination is written from one shared read of the
///   source, unless queue mode is Single Destination (those jobs must run
///   one after another, so each re-reads).
/// - `Cascade`: the source is read once into the first ("primary") destination,
///   then the remaining destinations copy from that primary instead of the
///   original source -- useful when the source is a slow card reader and the
///   primary destination is a fast local disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TransferGroupMode {
    Parallel,
    Cascade,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct GroupJobAddedPayload {
    pub group_id: String,
    pub job_id: String,
    pub source: String,
    pub destination: String,
    /// 1 = copies from the original source. 2 = relayed from the primary
    /// destination (Cascade mode only, spawned after hop 1 succeeds).
    pub hop: u8,
    /// The physical volume backing `source` at the moment this job started
    /// (see `disks::volume_signature`), recorded so a later Resume can
    /// confirm the same disk is still the one plugged in before it
    /// re-reads from `source`. `None` when it can't be determined -- the
    /// frontend treats that as "can't verify" rather than blocking Resume.
    pub source_volume_signature: Option<String>,
    pub selected_paths: Option<Vec<String>>,
    /// What this job really runs with, so Resume repeats this job and not
    /// whatever the settings happen to be by then.
    pub verification_mode: VerificationMode,
    pub checksum_algorithm: ChecksumAlgorithm,
    pub source_name: String,
    pub organize: OrganizeSettings,
}

/// A relay hop should only run if the file(s) it depends on are actually
/// intact on disk. Pure decision, no I/O, so it's trivially unit-testable
/// without touching Tauri.
fn should_cascade_continue(hop1_outcome: &CopyOutcome) -> bool {
    !hop1_outcome.cancelled
        && hop1_outcome.failed_files.is_empty()
        && hop1_outcome.missing_files.is_empty()
}

/// Exactly what hop 1 left on the primary, and nothing else: the primary is
/// often a drive with older projects on it. `None` when hop 1 had nothing to
/// copy.
fn selection_for_relay(
    source: &Path,
    selection: Option<&SourceSelection>,
    primary: &Path,
    organize: &OrganizeSettings,
    hop1_outcome: &CopyOutcome,
) -> std::io::Result<Option<SourceSelection>> {
    let mut output_paths: Vec<PathBuf> = hop1_outcome
        .mhl_entries
        .iter()
        .map(|entry| &entry.relative_path)
        .chain(hop1_outcome.skipped_files.iter().map(|entry| &entry.path))
        .map(|relative| primary.join(relative))
        .collect();
    output_paths.extend(empty_folders_on_primary(
        source, selection, primary, organize,
    ));
    if output_paths.is_empty() {
        return Ok(None);
    }
    SourceSelection::new(primary.to_path_buf(), output_paths).map(Some)
}

/// The empty folders hop 1 recreated, which no file path would bring along.
fn empty_folders_on_primary(
    source: &Path,
    selection: Option<&SourceSelection>,
    primary: &Path,
    organize: &OrganizeSettings,
) -> Vec<PathBuf> {
    if organize.ignore_empty_folders || organize.flatten || organize.folder_template.is_some() {
        return Vec::new();
    }
    let roots = selection.map_or_else(
        || vec![source.to_path_buf()],
        |selection| selection.selected_paths().to_vec(),
    );
    roots
        .iter()
        .flat_map(|root| walkdir::WalkDir::new(root).into_iter().flatten())
        .filter(|entry| entry.file_type().is_dir() && entry.path() != source)
        .filter_map(|entry| Some(entry.path().strip_prefix(source).ok()?.to_path_buf()))
        .map(|relative| primary.join(crate::organize::with_underscores(relative, organize)))
        .filter(|folder| {
            std::fs::read_dir(folder).is_ok_and(|mut items| items.next().is_none())
        })
        .collect()
}

/// The checksums hop 1 read from the card, so a relay can tell that the
/// primary copy it reads from is still the same footage.
fn expected_checksums(hop1_outcome: &CopyOutcome) -> ExpectedChecksums {
    hop1_outcome
        .mhl_entries
        .iter()
        .filter_map(|entry| {
            let key = crate::dedup::name_key(Path::new(&entry.relative_path));
            Some((key, entry.checksum.clone()?))
        })
        .collect()
}

fn without_move(mut options: copy_engine::TransferOptions) -> copy_engine::TransferOptions {
    options.move_after_transfer = false;
    options.move_same_volume = false;
    options
}

/// Hop 1 may only delete the source when the primary is the sole destination.
/// With relays still to run, the card would be wiped while only one copy
/// exists -- and a failed relay could then never be retried from the source.
fn hop1_options(
    options: &copy_engine::TransferOptions,
    relay_count: usize,
) -> copy_engine::TransferOptions {
    if relay_count == 0 {
        options.clone()
    } else {
        without_move(options.clone())
    }
}

/// Hop 2's "source" is the primary destination we just wrote and verified:
/// it must never be deleted, and it is already renamed and filed, so the
/// relay mirrors it as-is instead of applying the templates or the filters a
/// second time (a filter may no longer match the renamed files).
/// The paper-trail settings aren't destructive, so hop 2 still honors them.
fn relay_options(options: &copy_engine::TransferOptions) -> copy_engine::TransferOptions {
    let mut relay = without_move(options.clone());
    relay.organize.rename_template = None;
    relay.organize.folder_template = None;
    relay.organize.flatten = false;
    relay.organize.selective_copy = Default::default();
    relay.organize.bundle_ignore = None;
    relay
}

/// Registers a new job, takes its place in the queue and tells the frontend
/// about it.
fn announce_job<R: Runtime>(
    app_handle: &AppHandle<R>,
    group_id: &str,
    source: &Path,
    source_selection: Option<&SourceSelection>,
    destination: &Path,
    hop: u8,
    options: &copy_engine::TransferOptions,
) -> (String, Arc<AtomicBool>) {
    let job_id = Uuid::new_v4().to_string();
    // Looked up before the job joins the queue: an offline drive can take a
    // while to answer, and the jobs behind this one would wait for it.
    let source_volume_signature = crate::disks::volume_signature(&source.display().to_string());
    let registry = app_handle.state::<JobRegistry>();
    let cancel_flag = registry.register(job_id.clone());
    registry.enqueue(&job_id, group_id);
    let _ = app_handle.emit(
        GROUP_JOB_ADDED_EVENT,
        GroupJobAddedPayload {
            group_id: group_id.to_string(),
            job_id: job_id.clone(),
            source: source.display().to_string(),
            destination: destination.display().to_string(),
            hop,
            source_volume_signature,
            selected_paths: source_selection.map(|selection| {
                selection
                    .selected_paths()
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect()
            }),
            verification_mode: options.verification_mode,
            checksum_algorithm: options.checksum_algorithm,
            source_name: options.source_name.clone(),
            organize: options.organize.clone(),
        },
    );
    (job_id, cancel_flag)
}

/// Ends a job that was stopped before it copied anything.
fn finish_unstarted<R: Runtime>(app_handle: &AppHandle<R>, job_id: &str) {
    let _ = app_handle.emit(
        copy_engine::CANCELLED_EVENT,
        copy_engine::CancelledPayload {
            job_id: job_id.to_string(),
        },
    );
    app_handle.state::<JobRegistry>().remove(job_id);
}

/// Why the relays of a cascade did not run.
enum RelaysNotRun {
    /// The user stopped the first copy.
    Cancelled,
    /// The first copy had nothing to copy, so neither do the relays.
    NothingToCopy,
    Failed(String),
}

/// Reports every relay destination that got nothing as a job of its own, from
/// the original source, so the missing copy is visible and Resume can make it.
#[allow(clippy::too_many_arguments)]
fn report_relays_not_run<R: Runtime>(
    app_handle: &AppHandle<R>,
    group_id: &str,
    source: &Path,
    source_selection: Option<&SourceSelection>,
    destinations: &[PathBuf],
    options: &copy_engine::TransferOptions,
    reason: &RelaysNotRun,
) {
    let options = without_move(options.clone());
    for destination in destinations {
        let (job_id, _) = announce_job(
            app_handle,
            group_id,
            source,
            source_selection,
            destination,
            2,
            &options,
        );
        if matches!(reason, RelaysNotRun::Cancelled) {
            finish_unstarted(app_handle, &job_id);
            continue;
        }
        let failed_files = match reason {
            RelaysNotRun::Failed(message) => vec![FailedFile {
                path: destination.display().to_string(),
                message: message.clone(),
            }],
            _ => Vec::new(),
        };
        let now = std::time::SystemTime::now();
        copy_engine::finish_job(
            app_handle,
            &job_id,
            source,
            destination,
            &options,
            now,
            now,
            &CopyOutcome {
                failed_files,
                ..CopyOutcome::default()
            },
        );
    }
}

struct SpawnJobRequest {
    source: PathBuf,
    source_selection: Option<SourceSelection>,
    destination: PathBuf,
    hop: u8,
    options: copy_engine::TransferOptions,
    expected_checksums: Option<Arc<ExpectedChecksums>>,
}

fn spawn_job<R: Runtime>(app_handle: &AppHandle<R>, group_id: &str, request: SpawnJobRequest) {
    let SpawnJobRequest {
        source,
        source_selection,
        destination,
        hop,
        options,
        expected_checksums,
    } = request;
    let (job_id, cancel_flag) = announce_job(
        app_handle,
        group_id,
        &source,
        source_selection.as_ref(),
        &destination,
        hop,
        &options,
    );

    let app_handle = app_handle.clone();
    let group_id = group_id.to_string();
    std::thread::spawn(move || {
        let registry = app_handle.state::<JobRegistry>();
        if !registry.wait_for_turn(&job_id, &group_id, &cancel_flag) {
            finish_unstarted(&app_handle, &job_id);
            return;
        }
        copy_engine::run_copy_job(
            app_handle.clone(),
            copy_engine::CopyJobRequest {
                job_id,
                source,
                source_selection,
                destination,
                cancel_flag,
                options,
                expected_checksums,
            },
        );
    });
}

fn spawn_fanout<R: Runtime>(
    app_handle: &AppHandle<R>,
    group_id: &str,
    source: &Path,
    source_selection: Option<SourceSelection>,
    destinations: Vec<PathBuf>,
    options: copy_engine::TransferOptions,
) {
    let mut lanes: Vec<crate::fanout::FanoutLane> = destinations
        .into_iter()
        .map(|destination| {
            let (job_id, cancel_flag) = announce_job(
                app_handle,
                group_id,
                source,
                source_selection.as_ref(),
                &destination,
                1,
                &options,
            );
            crate::fanout::FanoutLane {
                job_id,
                destination,
                cancel_flag,
            }
        })
        .collect();

    let app_handle = app_handle.clone();
    let group_id = group_id.to_string();
    let source = source.to_path_buf();
    std::thread::spawn(move || {
        let registry = app_handle.state::<JobRegistry>();
        // The first lane waits for the whole group. Stopping it must not stop
        // the others, so the next one takes over.
        while let Some(leader) = lanes.first() {
            if registry.wait_for_turn(&leader.job_id, &group_id, &leader.cancel_flag) {
                break;
            }
            finish_unstarted(&app_handle, &leader.job_id);
            lanes.remove(0);
        }
        if lanes.is_empty() {
            return;
        }
        for lane in lanes.iter().skip(1) {
            registry.admit_alongside(&lane.job_id, &group_id);
        }

        let started_at = std::time::SystemTime::now();
        let sinks: Vec<copy_engine::TauriProgressSink<'_, R>> = lanes
            .iter()
            .map(|lane| copy_engine::TauriProgressSink {
                app_handle: &app_handle,
                job_id: lane.job_id.clone(),
                cancel_flag: lane.cancel_flag.clone(),
            })
            .collect();
        let sink_refs: Vec<&dyn copy_engine::ProgressSink> = sinks
            .iter()
            .map(|sink| sink as &dyn copy_engine::ProgressSink)
            .collect();
        crate::fanout::run_fanout_core(
            &sink_refs,
            &lanes,
            &source,
            source_selection.as_ref(),
            &options,
            &mut |index, outcome| {
                copy_engine::finish_job(
                    &app_handle,
                    &lanes[index].job_id,
                    &source,
                    &lanes[index].destination,
                    &options,
                    started_at,
                    std::time::SystemTime::now(),
                    outcome,
                );
            },
        );
    });
}

/// The first copy of a cascade, then its relays.
fn spawn_cascade<R: Runtime>(
    app_handle: &AppHandle<R>,
    group_id: &str,
    source: PathBuf,
    source_selection: Option<SourceSelection>,
    primary: PathBuf,
    rest: Vec<PathBuf>,
    options: copy_engine::TransferOptions,
) {
    let hop1 = hop1_options(&options, rest.len());
    let (job_id, cancel_flag) = announce_job(
        app_handle,
        group_id,
        &source,
        source_selection.as_ref(),
        &primary,
        1,
        &hop1,
    );

    let app_handle = app_handle.clone();
    let group_id = group_id.to_string();
    std::thread::spawn(move || {
        let not_run = |reason: RelaysNotRun| {
            report_relays_not_run(
                &app_handle,
                &group_id,
                &source,
                source_selection.as_ref(),
                &rest,
                &options,
                &reason,
            );
        };
        let registry = app_handle.state::<JobRegistry>();
        if !registry.wait_for_turn(&job_id, &group_id, &cancel_flag) {
            finish_unstarted(&app_handle, &job_id);
            not_run(RelaysNotRun::Cancelled);
            return;
        }
        // Keeps the source's turn between the first copy ending and its
        // relays being queued; the next source would start in that gap.
        let slot = format!("{job_id}-relays");
        registry.admit_alongside(&slot, &group_id);

        let outcome = copy_engine::run_copy_job(
            app_handle.clone(),
            copy_engine::CopyJobRequest {
                job_id,
                source: source.clone(),
                source_selection: source_selection.clone(),
                destination: primary.clone(),
                cancel_flag,
                options: hop1,
                expected_checksums: None,
            },
        );

        if outcome.cancelled {
            not_run(RelaysNotRun::Cancelled);
        } else if !should_cascade_continue(&outcome) {
            not_run(RelaysNotRun::Failed(
                "not copied: the first copy did not finish cleanly".to_string(),
            ));
        } else {
            match selection_for_relay(
                &source,
                source_selection.as_ref(),
                &primary,
                &options.organize,
                &outcome,
            ) {
                Ok(None) => not_run(RelaysNotRun::NothingToCopy),
                Err(err) => not_run(RelaysNotRun::Failed(format!(
                    "not copied: the first copy could not be read back: {err}"
                ))),
                Ok(relay_selection) => {
                    let expected = Arc::new(expected_checksums(&outcome));
                    for destination in &rest {
                        spawn_job(
                            &app_handle,
                            &group_id,
                            SpawnJobRequest {
                                source: primary.clone(),
                                source_selection: relay_selection.clone(),
                                destination: destination.clone(),
                                hop: 2,
                                options: relay_options(&options),
                                expected_checksums: Some(expected.clone()),
                            },
                        );
                    }
                }
            }
        }
        registry.release_slot(&slot);
    });
}

/// Kicks off a source -> many-destinations transfer. Returns immediately with
/// a group id; individual jobs (including cascade hop 2, which doesn't exist
/// yet when this returns) announce themselves via `GROUP_JOB_ADDED_EVENT` so
/// the frontend can start tracking each one as it's created.
pub struct TransferGroupRequest {
    pub source: PathBuf,
    pub source_selection: Option<SourceSelection>,
    pub destinations: Vec<PathBuf>,
    pub mode: TransferGroupMode,
    pub options: copy_engine::TransferOptions,
}

pub fn start_transfer_group<R: Runtime>(
    app_handle: AppHandle<R>,
    request: TransferGroupRequest,
) -> String {
    let TransferGroupRequest {
        source,
        source_selection,
        destinations,
        mode,
        options,
    } = request;
    let group_id = Uuid::new_v4().to_string();

    match mode {
        TransferGroupMode::Parallel => {
            // More than one destination shares a single read of the card,
            // unless the queue is Single Destination — that mode must not
            // write every lane at once, so it keeps one job (and one read)
            // per destination. Move is only safe with exactly one destination.
            let single_destination = destinations.len() == 1;
            let queue_serializes_destinations = app_handle.state::<JobRegistry>().queue_mode()
                == crate::queue::QueueMode::SingleDestination;
            let mut job_options = options.clone();
            job_options.move_after_transfer = options.move_after_transfer && single_destination;
            job_options.move_same_volume = options.move_same_volume && single_destination;
            if destinations.len() > 1 && !queue_serializes_destinations {
                spawn_fanout(
                    &app_handle,
                    &group_id,
                    &source,
                    source_selection.clone(),
                    destinations,
                    job_options,
                );
            } else {
                for destination in destinations {
                    spawn_job(
                        &app_handle,
                        &group_id,
                        SpawnJobRequest {
                            source: source.clone(),
                            source_selection: source_selection.clone(),
                            destination,
                            hop: 1,
                            options: job_options.clone(),
                            expected_checksums: None,
                        },
                    );
                }
            }
        }
        TransferGroupMode::Cascade => {
            let mut destinations = destinations.into_iter();
            if let Some(primary) = destinations.next() {
                spawn_cascade(
                    &app_handle,
                    &group_id,
                    source,
                    source_selection,
                    primary,
                    destinations.collect(),
                    options,
                );
            }
        }
    }

    group_id
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checksum::ChecksumAlgorithm;
    use crate::copy_engine::VerificationMode;
    use crate::copy_engine::{run_copy_core, FailedFile, ProgressPayload, ProgressSink};
    use crate::organize::OrganizeSettings;
    use crate::source_selection::SourceSelection;
    use std::fs;
    use std::sync::atomic::AtomicBool;

    struct NoopSink;
    impl ProgressSink for NoopSink {
        fn on_scan(&self, _total_files: u64, _total_bytes: u64) {}
        fn on_progress(&self, _payload: ProgressPayload) {}
    }

    /// Exercises the concept a cascade relies on -- source -> primary ->
    /// secondary -- using the Tauri-agnostic copy core directly (two calls),
    /// without going through cascade.rs's threading/event orchestration.
    #[test]
    fn chaining_two_copies_relays_content_correctly() {
        let source_dir = tempfile::tempdir().unwrap();
        let primary_dir = tempfile::tempdir().unwrap();
        let secondary_dir = tempfile::tempdir().unwrap();

        fs::write(source_dir.path().join("clip.mov"), b"camera card footage").unwrap();

        let cancel_flag = AtomicBool::new(false);
        let hop1 = run_copy_core(
            &NoopSink,
            "hop1".to_string(),
            source_dir.path(),
            primary_dir.path(),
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
        assert!(should_cascade_continue(&hop1));

        let hop2 = run_copy_core(
            &NoopSink,
            "hop2".to_string(),
            primary_dir.path(),
            secondary_dir.path(),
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

        assert!(hop2.failed_files.is_empty());
        assert_eq!(
            fs::read(secondary_dir.path().join("clip.mov")).unwrap(),
            b"camera card footage"
        );
    }

    fn test_options(
        organize: OrganizeSettings,
        move_after_transfer: bool,
    ) -> copy_engine::TransferOptions {
        copy_engine::TransferOptions {
            verification_mode: VerificationMode::SourceAndDestination,
            checksum_algorithm: ChecksumAlgorithm::Xxh64,
            source_name: "A-Cam".to_string(),
            organize,
            move_after_transfer,
            move_same_volume: move_after_transfer,
            legacy_checksum_algorithm: None,
            save_log_to_destination: false,
            create_per_file_mhl: false,
        }
    }

    #[test]
    fn move_only_deletes_the_source_when_the_primary_is_the_last_copy_to_make() {
        let options = test_options(OrganizeSettings::default(), true);

        let alone = hop1_options(&options, 0);
        assert!(alone.move_after_transfer && alone.move_same_volume);

        let with_relays = hop1_options(&options, 2);
        assert!(!with_relays.move_after_transfer && !with_relays.move_same_volume);
    }

    fn run_job(
        source: &Path,
        selection: Option<&SourceSelection>,
        destination: &Path,
        options: copy_engine::CopyOptions<'_>,
    ) -> CopyOutcome {
        let flag = AtomicBool::new(false);
        let id = Uuid::new_v4().to_string();
        match selection {
            Some(selection) => copy_engine::run_copy_core_with_selection(
                &NoopSink,
                id,
                selection,
                destination,
                &flag,
                options,
            ),
            None => run_copy_core(&NoopSink, id, source, destination, &flag, options),
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// The primary already holds an older project, and the filter only matches
    /// the names the files had on the card.
    #[test]
    fn a_relay_copies_exactly_what_hop_one_wrote() {
        let card = tempfile::tempdir().unwrap();
        fs::write(card.path().join("C0001.MP4"), b"footage").unwrap();
        fs::create_dir(card.path().join("EMPTY")).unwrap();
        for rename_template in [None, Some("{Source Name}_{Counter}".to_string())] {
            let primary = tempfile::tempdir().unwrap();
            let secondary = tempfile::tempdir().unwrap();
            fs::write(primary.path().join("C00_OLD.mov"), b"unrelated").unwrap();
            fs::create_dir(primary.path().join("OLD_EMPTY")).unwrap();
            let mut organize = OrganizeSettings {
                rename_template,
                ignore_empty_folders: false,
                ..OrganizeSettings::default()
            };
            organize.selective_copy.mode = crate::organize::SelectiveCopyMode::Include;
            organize.selective_copy.patterns = vec!["C00".to_string()];
            let options = test_options(organize, false);

            let hop1 = run_job(card.path(), None, primary.path(), options.copy_options());
            assert!(should_cascade_continue(&hop1), "{:?}", hop1.failed_files);
            let relay = selection_for_relay(
                card.path(),
                None,
                primary.path(),
                &options.organize,
                &hop1,
            )
            .unwrap()
            .expect("hop 1 copied a file");
            let hop2 = run_job(
                primary.path(),
                Some(&relay),
                secondary.path(),
                relay_options(&options).copy_options(),
            );

            assert!(hop2.failed_files.is_empty(), "{:?}", hop2.failed_files);
            assert_eq!(
                names(secondary.path()),
                [hop1.mhl_entries[0].relative_path.clone(), "EMPTY".to_string()]
            );
        }
    }

    #[test]
    fn a_relay_keeps_nested_and_renamed_empty_folders() {
        let card = tempfile::tempdir().unwrap();
        let day = card.path().join("Day 1");
        fs::create_dir_all(day.join("empty dir")).unwrap();
        fs::write(day.join("clip.mov"), b"footage").unwrap();
        let organize = OrganizeSettings {
            force_underscores: true,
            ignore_empty_folders: false,
            ..OrganizeSettings::default()
        };
        let options = test_options(organize, false);
        let selection = SourceSelection::new(card.path().to_path_buf(), vec![day]).unwrap();
        for selection in [None, Some(&selection)] {
            let primary = tempfile::tempdir().unwrap();
            let hop1 = run_job(
                card.path(),
                selection,
                primary.path(),
                options.copy_options(),
            );
            assert!(hop1.failed_files.is_empty(), "{:?}", hop1.failed_files);
            assert_eq!(names(primary.path()), ["Day_1"]);
            assert_eq!(
                empty_folders_on_primary(
                    card.path(),
                    selection,
                    primary.path(),
                    &options.organize
                ),
                [primary.path().join("Day_1").join("empty_dir")]
            );
        }
    }

    /// Such as a RAID volume mounted to a folder instead of a drive letter.
    #[test]
    fn a_primary_below_a_folder_link_can_still_be_relayed() {
        let card = tempfile::tempdir().unwrap();
        let volume = tempfile::tempdir().unwrap();
        let mounts = tempfile::tempdir().unwrap();
        let secondary = tempfile::tempdir().unwrap();
        fs::write(card.path().join("clip.mov"), b"footage").unwrap();
        fs::create_dir(volume.path().join("Backup")).unwrap();
        crate::path_safety::link_dir(volume.path(), &mounts.path().join("RAID"));
        let primary = mounts.path().join("RAID").join("Backup");
        let options = test_options(OrganizeSettings::default(), false);

        let hop1 = run_job(card.path(), None, &primary, options.copy_options());
        let relay = selection_for_relay(card.path(), None, &primary, &options.organize, &hop1)
            .unwrap()
            .unwrap();
        let hop2 = run_job(
            &primary,
            Some(&relay),
            secondary.path(),
            relay_options(&options).copy_options(),
        );
        assert!(hop2.failed_files.is_empty(), "{:?}", hop2.failed_files);
        assert_eq!(names(secondary.path()), ["clip.mov"]);
    }

    #[test]
    fn a_relay_notices_damage_on_the_primary_since_hop_one() {
        let card = tempfile::tempdir().unwrap();
        let primary = tempfile::tempdir().unwrap();
        let secondary = tempfile::tempdir().unwrap();
        fs::write(card.path().join("clip.mov"), b"footage").unwrap();
        let mut options = test_options(OrganizeSettings::default(), false);
        options.verification_mode = VerificationMode::Source;
        let hop1 = run_job(card.path(), None, primary.path(), options.copy_options());
        fs::write(primary.path().join("clip.mov"), b"damaged").unwrap();

        let expected = expected_checksums(&hop1);
        let copy_options = options.copy_options().expecting(Some(&expected));
        let hop2 = run_job(primary.path(), None, secondary.path(), copy_options);

        assert_eq!(hop2.failed_files.len(), 1);
        assert!(names(secondary.path()).is_empty());
    }

    #[test]
    fn nothing_is_relayed_when_hop_one_had_nothing_to_copy() {
        let card = tempfile::tempdir().unwrap();
        let primary = tempfile::tempdir().unwrap();
        fs::write(primary.path().join("old.mov"), b"unrelated").unwrap();
        let options = test_options(OrganizeSettings::default(), false);
        let hop1 = run_job(card.path(), None, primary.path(), options.copy_options());
        let relay = selection_for_relay(
            card.path(),
            None,
            primary.path(),
            &options.organize,
            &hop1,
        )
        .unwrap();
        assert!(relay.is_none());
    }

    #[test]
    fn cascade_stops_if_a_file_vanished_from_the_primary() {
        let mut outcome = test_outcome(false, 3, Vec::new());
        outcome.missing_files.push("clip.mov".to_string());
        assert!(!should_cascade_continue(&outcome));
    }

    #[test]
    fn selected_cascade_rebases_the_same_layout_onto_the_primary() {
        let source = tempfile::tempdir().unwrap();
        let primary = tempfile::tempdir().unwrap();
        let selected_folder = source.path().join("CARD_A");
        fs::create_dir_all(&selected_folder).unwrap();
        fs::write(selected_folder.join("clip.mov"), b"footage").unwrap();
        let selection =
            SourceSelection::new(source.path().to_path_buf(), vec![selected_folder]).unwrap();

        let outcome = crate::copy_engine::run_copy_core_with_selection(
            &NoopSink,
            "relay-layout".to_string(),
            &selection,
            primary.path(),
            &AtomicBool::new(false),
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
        let relay = selection_for_relay(
            source.path(),
            Some(&selection),
            primary.path(),
            &OrganizeSettings::default(),
            &outcome,
        )
        .unwrap();

        let relay = relay.expect("selected cascades must stay selected on hop 2");
        assert_eq!(relay.common_root(), primary.path());
        assert_eq!(
            relay.selected_paths(),
            &[primary.path().join("CARD_A").join("clip.mov")]
        );
    }

    #[test]
    fn selected_cascade_relays_actual_flattened_output_paths() {
        let source = tempfile::tempdir().unwrap();
        let primary = tempfile::tempdir().unwrap();
        let selected_folder = source.path().join("CARD_A");
        fs::create_dir_all(selected_folder.join("DCIM")).unwrap();
        fs::write(selected_folder.join("DCIM").join("clip.mov"), b"footage").unwrap();
        let selection =
            SourceSelection::new(source.path().to_path_buf(), vec![selected_folder]).unwrap();
        let organize = OrganizeSettings {
            flatten: true,
            ..OrganizeSettings::default()
        };
        let outcome = crate::copy_engine::run_copy_core_with_selection(
            &NoopSink,
            "flatten-hop1".to_string(),
            &selection,
            primary.path(),
            &AtomicBool::new(false),
            crate::copy_engine::CopyOptions::new(
                VerificationMode::SourceAndDestination,
                ChecksumAlgorithm::Xxh64,
                "Source",
                &organize,
                false,
                false,
                None,
            ),
        );

        let relay = selection_for_relay(
            source.path(),
            Some(&selection),
            primary.path(),
            &organize,
            &outcome,
        )
        .unwrap();

        let relay = relay.expect("selected cascade relay");
        assert_eq!(relay.selected_paths(), &[primary.path().join("clip.mov")]);
    }

    fn test_outcome(
        cancelled: bool,
        files_copied: u64,
        failed_files: Vec<FailedFile>,
    ) -> CopyOutcome {
        CopyOutcome {
            cancelled,
            files_copied,
            bytes_copied: 0,
            failed_files,
            verified_files: Vec::new(),
            skipped_files: Vec::new(),
            renamed_files: Vec::new(),
            mhl_entries: Vec::new(),
            deleted_source_files: Vec::new(),
            move_delete_failed: Vec::new(),
            broken_media_files: Vec::new(),
            missing_files: Vec::new(),
        }
    }

    #[test]
    fn cascade_continues_after_a_clean_hop() {
        let outcome = test_outcome(false, 3, Vec::new());
        assert!(should_cascade_continue(&outcome));
    }

    #[test]
    fn cascade_stops_if_hop_one_was_cancelled() {
        let outcome = test_outcome(true, 0, Vec::new());
        assert!(!should_cascade_continue(&outcome));
    }

    #[test]
    fn cascade_stops_if_hop_one_had_failures() {
        let outcome = test_outcome(
            false,
            2,
            vec![FailedFile {
                path: "bad.mov".to_string(),
                message: "checksum mismatch".to_string(),
            }],
        );
        assert!(
            !should_cascade_continue(&outcome),
            "relaying from a primary with a known-bad file would propagate the corruption"
        );
    }
}
