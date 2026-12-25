use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use crate::copy_engine::{
    self, CopyOutcome, FailedFile, LaneTarget, LaneWrite, ProgressPayload, ProgressSink,
    RenamedFile, SharedReadOptions, SkippedFile, TransferOptions, VerificationMode, VerifiedFile,
};
use crate::dedup::{self, DuplicateAction};
use crate::mhl::{self, MhlFileEntry};
use crate::organize::{self, TokenContext};
use crate::source_selection::SourceSelection;

pub struct FanoutLane {
    pub job_id: String,
    pub destination: PathBuf,
    pub cancel_flag: Arc<AtomicBool>,
}

struct LaneRun {
    job_id: String,
    destination: PathBuf,
    cancel_flag: Arc<AtomicBool>,
    failed_files: Vec<FailedFile>,
    verified_files: Vec<VerifiedFile>,
    skipped_files: Vec<SkippedFile>,
    renamed_files: Vec<RenamedFile>,
    mhl_entries: Vec<MhlFileEntry>,
    bytes_copied: u64,
    files_copied: u64,
    last_emit: Instant,
    last_emit_bytes: u64,
    cancelled: bool,
    blocked: bool,
    /// Names (see `dedup::name_key`) this lane has already used in this job.
    taken: HashSet<String>,
    /// Set once the lane has been reported through `on_finished`.
    outcome: Option<CopyOutcome>,
}

impl LaneRun {
    fn is_active(&self) -> bool {
        !self.cancelled && !self.blocked
    }

    fn fail(&mut self, path: &str, message: String) {
        self.failed_files.push(FailedFile {
            path: path.to_string(),
            message,
        });
    }

    /// Lists a file that is safely on this lane's destination.
    fn record(
        &mut self,
        path: &str,
        entry: &copy_engine::FileEntry,
        hash: Option<&String>,
        legacy_hash: Option<&String>,
        options: &TransferOptions,
    ) {
        let legacy_algorithm = legacy_hash.and(options.legacy_checksum_algorithm);
        if let Some(hash) = hash {
            self.verified_files.push(VerifiedFile {
                path: path.to_string(),
                checksum: hash.clone(),
                algorithm: options.checksum_algorithm,
                legacy_checksum: legacy_hash.cloned(),
                legacy_algorithm,
            });
        }
        self.mhl_entries.push(MhlFileEntry {
            relative_path: path.to_string(),
            size: entry.size,
            modified: entry.modified,
            checksum: hash.cloned(),
            algorithm: options.checksum_algorithm,
            hashed_at: SystemTime::now(),
            legacy_checksum: legacy_hash.cloned(),
            legacy_algorithm,
        });
    }

    fn take_outcome(&mut self, broken_media_files: &[String]) -> CopyOutcome {
        let missing_files = if self.cancelled {
            Vec::new()
        } else {
            copy_engine::find_missing_files(
                &self.destination,
                &self.mhl_entries,
                &self.skipped_files,
            )
        };
        CopyOutcome {
            cancelled: self.cancelled,
            files_copied: self.files_copied,
            bytes_copied: self.bytes_copied,
            failed_files: std::mem::take(&mut self.failed_files),
            verified_files: std::mem::take(&mut self.verified_files),
            skipped_files: std::mem::take(&mut self.skipped_files),
            renamed_files: std::mem::take(&mut self.renamed_files),
            mhl_entries: std::mem::take(&mut self.mhl_entries),
            deleted_source_files: Vec::new(),
            move_delete_failed: Vec::new(),
            broken_media_files: broken_media_files.to_vec(),
            missing_files,
        }
    }
}

/// Reports every lane that was stopped and not reported yet, so its disk is
/// released now rather than when the other lanes are done.
/// shortcut: runs between files, so a lane stopped inside a very large file is
/// reported when that file ends; close its staging file mid-read if that is
/// ever too slow.
fn finish_cancelled(
    lanes: &mut [LaneRun],
    broken_media_files: &[String],
    on_finished: &mut dyn FnMut(usize, &CopyOutcome),
) {
    for (index, lane) in lanes.iter_mut().enumerate() {
        if lane.cancelled && lane.outcome.is_none() {
            let outcome = lane.take_outcome(broken_media_files);
            on_finished(index, &outcome);
            lane.outcome = Some(outcome);
        }
    }
}

/// One lane's part of the file being copied.
struct LaneCopy {
    lane: usize,
    /// Path without any Duplicate Detection number.
    original: PathBuf,
    target: PathBuf,
    staging: PathBuf,
    bytes_before: u64,
}

const PROGRESS_THROTTLE: std::time::Duration = std::time::Duration::from_millis(200);

fn empty_failure(path: String, message: String) -> CopyOutcome {
    CopyOutcome {
        cancelled: false,
        files_copied: 0,
        bytes_copied: 0,
        failed_files: vec![FailedFile { path, message }],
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

fn paths_overlap(source: &Path, destination: &Path) -> bool {
    source.starts_with(destination) || destination.starts_with(source)
}

/// One source read, one write per destination. Each lane still reports its own
/// job outcome so the per-destination progress UI does not change.
/// `on_finished` is called exactly once per lane, as soon as that lane is done.
pub fn run_fanout_core(
    sinks: &[&dyn ProgressSink],
    lanes_in: &[FanoutLane],
    source: &Path,
    selection: Option<&SourceSelection>,
    options: &TransferOptions,
    on_finished: &mut dyn FnMut(usize, &CopyOutcome),
) -> Vec<CopyOutcome> {
    let mut finish_all = |outcomes: Vec<CopyOutcome>| {
        for (index, outcome) in outcomes.iter().enumerate() {
            on_finished(index, outcome);
        }
        outcomes
    };
    if sinks.len() != lanes_in.len() || lanes_in.is_empty() {
        return finish_all(
            lanes_in
                .iter()
                .map(|lane| {
                    empty_failure(
                        lane.destination.display().to_string(),
                        "fan-out lanes and progress sinks do not match".to_string(),
                    )
                })
                .collect(),
        );
    }

    let mut lanes: Vec<LaneRun> = lanes_in
        .iter()
        .map(|lane| LaneRun {
            job_id: lane.job_id.clone(),
            destination: lane.destination.clone(),
            cancel_flag: lane.cancel_flag.clone(),
            failed_files: Vec::new(),
            verified_files: Vec::new(),
            skipped_files: Vec::new(),
            renamed_files: Vec::new(),
            mhl_entries: Vec::new(),
            bytes_copied: 0,
            files_copied: 0,
            last_emit: Instant::now(),
            last_emit_bytes: 0,
            cancelled: false,
            blocked: false,
            taken: HashSet::new(),
            outcome: None,
        })
        .collect();

    for lane in lanes.iter_mut() {
        let Ok(destination_root) = std::fs::canonicalize(&lane.destination) else {
            continue;
        };
        let overlaps = match selection {
            Some(selection) => selection.selected_paths().iter().any(|selected| {
                std::fs::canonicalize(selected)
                    .map(|selected| paths_overlap(&selected, &destination_root))
                    .unwrap_or(false)
            }),
            None => std::fs::canonicalize(source)
                .map(|source_root| paths_overlap(&source_root, &destination_root))
                .unwrap_or(false),
        };
        if overlaps {
            lane.blocked = true;
            lane.failed_files.push(FailedFile {
                path: lane.destination.display().to_string(),
                message: "source and destination must not overlap".to_string(),
            });
        }
    }

    let mut scan_failures = Vec::new();
    let organize = &options.organize;
    let entries = match copy_engine::scan_for_copy(source, selection, organize, &mut scan_failures)
    {
        Ok(entries) => entries,
        Err(err) => {
            return finish_all(
                lanes
                    .iter()
                    .map(|_| empty_failure(source.display().to_string(), err.to_string()))
                    .collect(),
            );
        }
    };

    for lane in lanes.iter_mut() {
        lane.failed_files.extend(scan_failures.iter().cloned());
    }

    let total_files = entries.len() as u64;
    let total_bytes: u64 = entries.iter().map(|entry| entry.size).sum();
    for sink in sinks {
        sink.on_scan(total_files, total_bytes);
    }

    let broken_media_files: Vec<String> = entries
        .iter()
        .filter(|entry| entry.size == 0)
        .map(|entry| entry.relative.display().to_string())
        .collect();
    if !broken_media_files.is_empty() && !organize.auto_continue_on_broken_media {
        // One answer covers the shared source. A lane stopped while its alert
        // is open only stops itself; the next lane asks again.
        let mut proceed = false;
        for (index, lane) in lanes.iter_mut().enumerate() {
            if lane.blocked {
                continue;
            }
            proceed = sinks[index].on_broken_media(&broken_media_files);
            if proceed || !lane.cancel_flag.load(Ordering::SeqCst) {
                break;
            }
            lane.cancelled = true;
        }
        if !proceed {
            for lane in lanes.iter_mut().filter(|lane| !lane.blocked) {
                lane.cancelled = true;
            }
        }
        finish_cancelled(&mut lanes, &broken_media_files, on_finished);
    }

    let job_started = organize::effective_job_date(SystemTime::now(), &organize.date_override);
    let content_oldest = organize::compute_content_oldest_date(
        &entries
            .iter()
            .map(|entry| (entry.relative.clone(), entry.modified))
            .collect::<Vec<_>>(),
        &organize.content_date_excluded_extensions,
    );
    let compute_hash = options.verification_mode != VerificationMode::Transfer;
    // See copy_engine: a source MHL is only trusted when the destination is
    // read back and compared against it.
    let read_back = options.verification_mode == VerificationMode::SourceAndDestination;
    let source_mhl_index = if read_back {
        mhl::load_source_mhl_index(source)
    } else {
        std::collections::HashMap::new()
    };
    let mut buffer = vec![0u8; 8 * 1024 * 1024];
    let dirs_with_files: HashSet<PathBuf> = entries
        .iter()
        .filter_map(|entry| entry.relative.parent().map(|parent| parent.to_path_buf()))
        .filter(|path| !path.as_os_str().is_empty())
        .collect();

    // See `dedup::claim_unique_name`: names this job has already used.
    let mut produced: HashSet<String> = HashSet::new();

    for (file_index, entry) in entries.iter().enumerate() {
        if !lanes.iter().any(LaneRun::is_active) {
            break;
        }
        let file_stem = entry
            .relative
            .file_stem()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let file_extension = entry
            .relative
            .extension()
            .map(|ext| ext.to_string_lossy().into_owned())
            .unwrap_or_default();
        let (reel, camera) = organize::infer_reel_and_camera(&entry.relative, &options.source_name);
        let ctx = TokenContext {
            source_name: options.source_name.clone(),
            job_started,
            counter: (file_index + 1) as u32,
            counter_padding: organize.counter_padding,
            file_stem,
            file_extension,
            file_modified: entry.modified,
            content_oldest,
            elements: organize.elements.clone(),
            reel,
            camera,
        };
        let organized_relative = dedup::claim_unique_name(
            organize::build_destination_path(&entry.relative, &ctx, organize),
            &mut produced,
        );
        let relative_display = organized_relative.display().to_string();
        let display_of = |path: &Path| {
            organized_relative
                .with_file_name(path.file_name().unwrap_or_default())
                .display()
                .to_string()
        };
        let mut copies: Vec<LaneCopy> = Vec::with_capacity(lanes.len());
        let mut source_hash_for_skip: Option<String> = None;

        for (lane_index, lane) in lanes.iter_mut().enumerate() {
            if !lane.is_active() {
                continue;
            }
            let cancel_flag = lane.cancel_flag.clone();
            let stopped = || cancel_flag.load(Ordering::SeqCst);
            if stopped() {
                lane.cancelled = true;
                continue;
            }
            let original = match crate::path_safety::safe_destination(
                &lane.destination,
                &organized_relative,
            )
            .and_then(|path| {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                Ok(path)
            }) {
                Ok(path) => path,
                Err(err) => {
                    lane.fail(&relative_display, err.to_string());
                    continue;
                }
            };
            let duplicate = dedup::resolve_duplicate(
                &original,
                entry.size,
                entry.modified,
                organize.skip_modification_date_check,
                |candidate| {
                    // A numbered name this lane already used is another clip.
                    if candidate != original
                        && lane
                            .taken
                            .contains(&dedup::name_key(Path::new(&display_of(candidate))))
                    {
                        return Ok(false);
                    }
                    if !read_back {
                        return Ok(true);
                    }
                    crate::path_safety::revalidate_source(source, &entry.absolute)?;
                    crate::path_safety::revalidate_destination(&lane.destination, candidate)?;
                    copy_engine::same_bytes(
                        &entry.absolute,
                        candidate,
                        options.checksum_algorithm,
                        &mut source_hash_for_skip,
                        &stopped,
                    )
                },
            );
            let target = match duplicate {
                Ok(DuplicateAction::Copy) => original.clone(),
                Ok(DuplicateAction::Rename(numbered)) => numbered,
                Ok(DuplicateAction::Skip(existing)) => {
                    let existing_display = display_of(&existing);
                    let key = dedup::name_key(Path::new(&existing_display));
                    lane.taken.insert(key.clone());
                    produced.insert(key);
                    lane.files_copied += 1;
                    add_bytes(
                        lane,
                        sinks[lane_index],
                        entry.size,
                        &existing_display,
                        total_bytes,
                        total_files,
                    );
                    if read_back {
                        if let Some(hash) = &source_hash_for_skip {
                            lane.record(&existing_display, entry, Some(hash), None, options);
                        }
                    }
                    lane.skipped_files.push(SkippedFile {
                        path: existing_display,
                    });
                    continue;
                }
                Err(_) if stopped() => {
                    lane.cancelled = true;
                    continue;
                }
                Err(err) => {
                    lane.fail(
                        &relative_display,
                        format!("could not check for duplicates: {err}"),
                    );
                    continue;
                }
            };
            copies.push(LaneCopy {
                lane: lane_index,
                staging: copy_engine::staging_path_for(&target, &lane.job_id),
                bytes_before: lane.bytes_copied,
                original,
                target,
            });
        }

        let known_hash = mhl::reusable_checksum(
            &source_mhl_index,
            &entry.relative,
            entry.size,
            entry.modified,
            options.checksum_algorithm,
        );

        // Lanes that could not be written are tried again, without making
        // the ones that already have the file write it twice.
        let mut attempt = 1u32;
        while !copies.is_empty() {
            let targets: Vec<LaneTarget<'_>> = copies
                .iter()
                .map(|copy| LaneTarget {
                    destination_root: &lanes_in[copy.lane].destination,
                    staging: &copy.staging,
                    cancel_flag: &lanes_in[copy.lane].cancel_flag,
                })
                .collect();
            let shared = copy_engine::read_once_write_many(
                source,
                &entry.absolute,
                &targets,
                &mut buffer,
                SharedReadOptions {
                    checksum_algorithm: options.checksum_algorithm,
                    compute_hash: compute_hash && known_hash.is_none(),
                    legacy_checksum_algorithm: options.legacy_checksum_algorithm,
                    source_size: entry.size,
                    source_modified: entry.modified,
                },
                |bytes| {
                    for copy in &copies {
                        let lane = &mut lanes[copy.lane];
                        if !lane.cancel_flag.load(Ordering::SeqCst) {
                            add_bytes(
                                lane,
                                sinks[copy.lane],
                                bytes,
                                &relative_display,
                                total_bytes,
                                total_files,
                            );
                        }
                    }
                },
            );
            let (writes, source_hash, legacy_hash) = match shared {
                Ok(shared) => (
                    shared.lanes,
                    shared.source_hash.or_else(|| known_hash.clone()),
                    shared.legacy_hash,
                ),
                Err(err) => (
                    vec![LaneWrite::Failed(err.to_string()); copies.len()],
                    None,
                    None,
                ),
            };

            // Reading back every destination side by side: each is its own disk.
            let results: Vec<(LaneCopy, Result<PathBuf, LaneWrite>)> =
                std::thread::scope(|scope| {
                    let running: Vec<_> = copies
                        .drain(..)
                        .zip(writes)
                        .map(|(copy, write)| {
                            let lane = &lanes_in[copy.lane];
                            let expected = source_hash.as_deref().filter(|_| read_back);
                            scope.spawn(move || {
                                if write != LaneWrite::Written {
                                    return (copy, Err(write));
                                }
                                let stopped = || lane.cancel_flag.load(Ordering::SeqCst);
                                let placed = copy_engine::verify_and_place(
                                    &lane.destination,
                                    &copy.staging,
                                    &copy.target,
                                    &copy.original,
                                    expected,
                                    options.checksum_algorithm,
                                    &stopped,
                                );
                                let result = match placed {
                                    Ok(path) => Ok(path),
                                    Err(_) if stopped() => Err(LaneWrite::Cancelled),
                                    Err(message) => Err(LaneWrite::Rejected(message)),
                                };
                                (copy, result)
                            })
                        })
                        .collect();
                    running
                        .into_iter()
                        .map(|thread| thread.join().expect("a lane check panicked"))
                        .collect()
                });

            for (copy, result) in results {
                let lane = &mut lanes[copy.lane];
                let failure = match result {
                    Ok(placed) => {
                        let copy_display = display_of(&placed);
                        let key = dedup::name_key(Path::new(&copy_display));
                        lane.taken.insert(key.clone());
                        produced.insert(key);
                        if placed != copy.original {
                            lane.renamed_files.push(RenamedFile {
                                original_path: relative_display.clone(),
                                renamed_to: copy_display.clone(),
                            });
                        }
                        lane.files_copied += 1;
                        lane.record(
                            &copy_display,
                            entry,
                            source_hash.as_ref(),
                            legacy_hash.as_ref(),
                            options,
                        );
                        continue;
                    }
                    Err(failure) => failure,
                };
                copy_engine::remove_staging_file(&lane.destination, &copy.staging);
                lane.bytes_copied = copy.bytes_before;
                match failure {
                    _ if lane.cancel_flag.load(Ordering::SeqCst) => lane.cancelled = true,
                    LaneWrite::Failed(_) if attempt < copy_engine::MAX_COPY_ATTEMPTS => copies.push(copy),
                    LaneWrite::Failed(message) => lane.fail(
                        &relative_display,
                        format!("{message} (failed after {attempt} attempts)"),
                    ),
                    LaneWrite::Rejected(message) => {
                        lane.fail(&display_of(&copy.target), message);
                    }
                    LaneWrite::Cancelled | LaneWrite::Written => lane.cancelled = true,
                }
            }
            attempt += 1;
            if !copies.is_empty() {
                std::thread::sleep(copy_engine::RETRY_DELAY);
            }
        }
        finish_cancelled(&mut lanes, &broken_media_files, on_finished);
    }

    let mirrors_empty_folders =
        !organize.ignore_empty_folders && !organize.flatten && organize.folder_template.is_none();
    for (index, lane) in lanes.iter_mut().enumerate() {
        if lane.outcome.is_some() {
            continue;
        }
        if !lane.blocked {
            if mirrors_empty_folders {
                let mirrored = match selection {
                    Some(selection) => {
                        copy_engine::mirror_selected_directories(
                            selection,
                            &lane.destination,
                            organize,
                        )
                    }
                    None => organize::mirror_empty_source_dirs(
                        source,
                        &lane.destination,
                        &dirs_with_files,
                        organize,
                    ),
                };
                if let Err(err) = mirrored {
                    let path = lane.destination.display().to_string();
                    lane.fail(&path, format!("could not recreate every empty folder: {err}"));
                }
            }
            copy_engine::remove_stale_partials(&lane.destination, &lane.mhl_entries);
        }
        emit_progress(lane, sinks[index], "", total_bytes, total_files);
        let outcome = lane.take_outcome(&broken_media_files);
        on_finished(index, &outcome);
        lane.outcome = Some(outcome);
    }

    lanes.into_iter().filter_map(|lane| lane.outcome).collect()
}

fn add_bytes(
    lane: &mut LaneRun,
    sink: &dyn ProgressSink,
    bytes: u64,
    current_file: &str,
    total_bytes: u64,
    total_files: u64,
) {
    lane.bytes_copied += bytes;
    if lane.last_emit.elapsed() >= PROGRESS_THROTTLE || lane.bytes_copied >= total_bytes {
        emit_progress(lane, sink, current_file, total_bytes, total_files);
    }
}

fn emit_progress(
    lane: &mut LaneRun,
    sink: &dyn ProgressSink,
    current_file: &str,
    total_bytes: u64,
    total_files: u64,
) {
    let elapsed = lane.last_emit.elapsed().as_secs_f64().max(0.001);
    let delta = lane.bytes_copied.saturating_sub(lane.last_emit_bytes);
    sink.on_progress(ProgressPayload {
        job_id: lane.job_id.clone(),
        current_file: current_file.to_string(),
        bytes_copied: lane.bytes_copied,
        total_bytes,
        files_copied: lane.files_copied,
        total_files,
        bytes_per_sec: (delta as f64 / elapsed) as u64,
    });
    lane.last_emit = Instant::now();
    lane.last_emit_bytes = lane.bytes_copied;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::AtomicBool;

    struct Noop;
    impl ProgressSink for Noop {
        fn on_scan(&self, _total_files: u64, _total_bytes: u64) {}
        fn on_progress(&self, _payload: ProgressPayload) {}
    }

    #[test]
    fn parallel_lanes_receive_the_same_bytes_from_one_copy() {
        let source = tempfile::tempdir().unwrap();
        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        fs::write(source.path().join("clip.mov"), vec![9u8; 20_000]).unwrap();
        let lanes = vec![
            FanoutLane {
                job_id: "left".to_string(),
                destination: left.path().to_path_buf(),
                cancel_flag: Arc::new(AtomicBool::new(false)),
            },
            FanoutLane {
                job_id: "right".to_string(),
                destination: right.path().to_path_buf(),
                cancel_flag: Arc::new(AtomicBool::new(false)),
            },
        ];
        let options = TransferOptions {
            verification_mode: copy_engine::VerificationMode::SourceAndDestination,
            checksum_algorithm: crate::checksum::ChecksumAlgorithm::Xxh64,
            source_name: "A-Cam".to_string(),
            organize: organize::OrganizeSettings::default(),
            move_after_transfer: false,
            move_same_volume: false,
            legacy_checksum_algorithm: None,
            save_log_to_destination: false,
            create_per_file_mhl: false,
        };
        let noop = Noop;
        let sinks: [&dyn ProgressSink; 2] = [&noop, &noop];
        let outcomes = run_fanout_core(
            &sinks,
            &lanes,
            source.path(),
            None,
            &options,
            &mut |_, _| {},
        );
        assert!(
            outcomes
                .iter()
                .all(|outcome| outcome.failed_files.is_empty()),
            "{:?}",
            outcomes[0].failed_files
        );
        assert_eq!(outcomes[0].files_copied, 1);
        assert_eq!(outcomes[1].files_copied, 1);
        let source_bytes = fs::read(source.path().join("clip.mov")).unwrap();
        assert_eq!(
            fs::read(left.path().join("clip.mov")).unwrap(),
            source_bytes
        );
        assert_eq!(
            fs::read(right.path().join("clip.mov")).unwrap(),
            source_bytes
        );
        assert_eq!(
            outcomes[0].verified_files[0].checksum,
            outcomes[1].verified_files[0].checksum
        );
    }

    #[test]
    fn a_renamed_copy_is_recorded_under_its_new_name_in_that_lane_only() {
        let source = tempfile::tempdir().unwrap();
        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        fs::write(source.path().join("clip.mov"), b"card B footage").unwrap();
        // `left` already holds a different file of the same name.
        fs::write(left.path().join("clip.mov"), b"card A").unwrap();
        let lanes = vec![
            FanoutLane {
                job_id: "left".to_string(),
                destination: left.path().to_path_buf(),
                cancel_flag: Arc::new(AtomicBool::new(false)),
            },
            FanoutLane {
                job_id: "right".to_string(),
                destination: right.path().to_path_buf(),
                cancel_flag: Arc::new(AtomicBool::new(false)),
            },
        ];
        let options = TransferOptions {
            verification_mode: copy_engine::VerificationMode::SourceAndDestination,
            checksum_algorithm: crate::checksum::ChecksumAlgorithm::Xxh64,
            source_name: "B-Cam".to_string(),
            organize: organize::OrganizeSettings::default(),
            move_after_transfer: false,
            move_same_volume: false,
            legacy_checksum_algorithm: None,
            save_log_to_destination: false,
            create_per_file_mhl: false,
        };
        let noop = Noop;
        let sinks: [&dyn ProgressSink; 2] = [&noop, &noop];
        let outcomes = run_fanout_core(
            &sinks,
            &lanes,
            source.path(),
            None,
            &options,
            &mut |_, _| {},
        );

        assert_eq!(fs::read(left.path().join("clip.mov")).unwrap(), b"card A");
        assert_eq!(outcomes[0].mhl_entries[0].relative_path, "clip 2.mov");
        assert_eq!(outcomes[0].verified_files[0].path, "clip 2.mov");
        assert!(outcomes[0].missing_files.is_empty());
        assert_eq!(outcomes[1].mhl_entries[0].relative_path, "clip.mov");
    }

    fn lane(id: &str, destination: &Path) -> FanoutLane {
        FanoutLane {
            job_id: id.to_string(),
            destination: destination.to_path_buf(),
            cancel_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    fn checked_options() -> TransferOptions {
        TransferOptions {
            verification_mode: VerificationMode::SourceAndDestination,
            checksum_algorithm: crate::checksum::ChecksumAlgorithm::Xxh64,
            source_name: "Card".to_string(),
            organize: organize::OrganizeSettings::default(),
            move_after_transfer: false,
            move_same_volume: false,
            legacy_checksum_algorithm: None,
            save_log_to_destination: false,
            create_per_file_mhl: false,
        }
    }

    /// Stops its own lane as soon as that lane reports copying `file`.
    struct StopOn<'a> {
        file: &'a str,
        flag: Arc<AtomicBool>,
    }
    impl ProgressSink for StopOn<'_> {
        // The pauses let every lane report every file instead of one per 200 ms.
        fn on_scan(&self, _total_files: u64, _total_bytes: u64) {
            std::thread::sleep(PROGRESS_THROTTLE);
        }
        fn on_progress(&self, payload: ProgressPayload) {
            std::thread::sleep(PROGRESS_THROTTLE);
            if payload.current_file == self.file {
                self.flag.store(true, Ordering::SeqCst);
            }
        }
        fn on_broken_media(&self, _files: &[String]) -> bool {
            self.flag.store(true, Ordering::SeqCst);
            false
        }
    }

    /// The other lane skips the very file during which the first is stopped,
    /// so for that file no lane is left to write.
    #[test]
    fn stopping_one_lane_never_ends_the_others_early() {
        let source = tempfile::tempdir().unwrap();
        let stopped = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        for index in 1..=4u8 {
            fs::write(
                source.path().join(format!("C000{index}.MP4")),
                vec![index; 1000],
            )
            .unwrap();
        }
        fs::copy(
            source.path().join("C0002.MP4"),
            other.path().join("C0002.MP4"),
        )
        .unwrap();
        let modified = fs::metadata(source.path().join("C0002.MP4"))
            .unwrap()
            .modified()
            .unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(other.path().join("C0002.MP4"))
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let lanes = [
            lane("stopped", stopped.path()),
            lane("other", other.path()),
        ];

        let stop = StopOn {
            file: "C0002.MP4",
            flag: lanes[0].cancel_flag.clone(),
        };
        let keep_going = StopOn {
            file: "no such file",
            flag: lanes[1].cancel_flag.clone(),
        };
        let sinks: [&dyn ProgressSink; 2] = [&stop, &keep_going];
        let mut finished = Vec::new();
        let outcomes = run_fanout_core(
            &sinks,
            &lanes,
            source.path(),
            None,
            &checked_options(),
            &mut |index, outcome| finished.push((index, outcome.cancelled)),
        );

        assert!(outcomes[0].cancelled);
        assert!(!outcomes[1].cancelled);
        assert_eq!(outcomes[1].files_copied, 4);
        assert!(outcomes[1].failed_files.is_empty());
        for index in 1..=4u8 {
            assert_eq!(
                fs::read(other.path().join(format!("C000{index}.MP4"))).unwrap(),
                vec![index; 1000]
            );
        }
        // The stopped lane was let go first, and each lane exactly once.
        assert_eq!(finished, [(0, true), (1, false)]);
    }

    #[test]
    fn stopping_a_lane_at_the_broken_media_alert_only_stops_that_lane() {
        let source = tempfile::tempdir().unwrap();
        let stopped = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        fs::write(source.path().join("empty.mov"), b"").unwrap();
        fs::write(source.path().join("clip.mov"), b"footage").unwrap();
        let lanes = [
            lane("stopped", stopped.path()),
            lane("other", other.path()),
        ];
        let stop = StopOn {
            file: "",
            flag: lanes[0].cancel_flag.clone(),
        };
        let noop = Noop;
        let sinks: [&dyn ProgressSink; 2] = [&stop, &noop];
        let outcomes = run_fanout_core(
            &sinks,
            &lanes,
            source.path(),
            None,
            &checked_options(),
            &mut |_, _| {},
        );
        assert!(outcomes[0].cancelled);
        assert!(!outcomes[1].cancelled);
        assert_eq!(outcomes[1].files_copied, 2);
    }

    #[test]
    fn a_second_run_recognises_every_lanes_renamed_copy() {
        let source = tempfile::tempdir().unwrap();
        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        fs::write(source.path().join("clip.mov"), b"card B footage").unwrap();
        for destination in [&left, &right] {
            fs::write(destination.path().join("clip.mov"), b"card A").unwrap();
        }
        let lanes = [lane("left", left.path()), lane("right", right.path())];
        let noop = Noop;
        let sinks: [&dyn ProgressSink; 2] = [&noop, &noop];
        let run = || {
            run_fanout_core(
                &sinks,
                &lanes,
                source.path(),
                None,
                &checked_options(),
                &mut |_, _| {},
            )
        };
        assert!(run().iter().all(|lane| lane.renamed_files.len() == 1));
        for outcome in run() {
            assert_eq!(outcome.skipped_files[0].path, "clip 2.mov");
            assert_eq!(outcome.bytes_copied, 14);
        }
        for destination in [&left, &right] {
            assert_eq!(fs::read_dir(destination.path()).unwrap().count(), 2);
        }
    }
}
