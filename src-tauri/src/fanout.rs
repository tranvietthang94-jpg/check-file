use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use crate::checksum::{self, ChecksumAlgorithm};
use crate::copy_engine::{
    self, CopyOutcome, FailedFile, ProgressPayload, ProgressSink, RenamedFile, SkippedFile,
    TransferOptions, VerifiedFile,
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
pub fn run_fanout_core(
    sinks: &[&dyn ProgressSink],
    lanes_in: &[FanoutLane],
    source: &Path,
    selection: Option<&SourceSelection>,
    options: &TransferOptions,
) -> Vec<CopyOutcome> {
    if sinks.len() != lanes_in.len() || lanes_in.is_empty() {
        return lanes_in
            .iter()
            .map(|lane| {
                empty_failure(
                    lane.destination.display().to_string(),
                    "fan-out lanes and progress sinks do not match".to_string(),
                )
            })
            .collect();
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
    let scanned = match selection.map_or_else(
        || copy_engine::scan_source(source, &mut scan_failures),
        copy_engine::scan_source_selection,
    ) {
        Ok(entries) => entries,
        Err(err) => {
            return lanes
                .iter()
                .map(|_| empty_failure(source.display().to_string(), err.to_string()))
                .collect();
        }
    };

    for lane in lanes.iter_mut() {
        lane.failed_files.extend(scan_failures.iter().cloned());
    }

    let organize = &options.organize;
    let mut entries = scanned;
    if let Some(rule) = &organize.bundle_ignore {
        let ignored_dirs = organize::find_ignored_bundle_dirs(source, rule);
        if !ignored_dirs.is_empty() {
            entries.retain(|entry| {
                !ignored_dirs
                    .iter()
                    .any(|dir| entry.absolute.starts_with(dir))
            });
        }
    }
    entries.retain(|entry| {
        organize::passes_selective_filter(&entry.relative, &organize.selective_copy)
    });
    entries.retain(|entry| !organize::is_os_junk_file(&entry.relative));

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
    if !broken_media_files.is_empty()
        && !organize.auto_continue_on_broken_media
        && !sinks[0].on_broken_media(&broken_media_files)
    {
        return lanes
            .into_iter()
            .map(|lane| CopyOutcome {
                cancelled: true,
                files_copied: 0,
                bytes_copied: 0,
                failed_files: lane.failed_files,
                verified_files: Vec::new(),
                skipped_files: Vec::new(),
                renamed_files: Vec::new(),
                mhl_entries: Vec::new(),
                deleted_source_files: Vec::new(),
                move_delete_failed: Vec::new(),
                broken_media_files: broken_media_files.clone(),
                missing_files: Vec::new(),
            })
            .collect();
    }

    let job_started = organize::effective_job_date(SystemTime::now(), &organize.date_override);
    let content_oldest = organize::compute_content_oldest_date(
        &entries
            .iter()
            .map(|entry| (entry.relative.clone(), entry.modified))
            .collect::<Vec<_>>(),
        &organize.content_date_excluded_extensions,
    );
    let compute_hash = options.verification_mode != copy_engine::VerificationMode::Transfer;
    // See copy_engine: a source MHL is only trusted when the destination is
    // read back and compared against it.
    let source_mhl_index = if options.verification_mode
        == copy_engine::VerificationMode::SourceAndDestination
    {
        mhl::load_source_mhl_index(source)
    } else {
        std::collections::HashMap::new()
    };
    let mut buffer = vec![0u8; 8 * 1024 * 1024];
    let dirs_with_files: std::collections::HashSet<PathBuf> = entries
        .iter()
        .filter_map(|entry| entry.relative.parent().map(|parent| parent.to_path_buf()))
        .filter(|path| !path.as_os_str().is_empty())
        .collect();

    // See `dedup::claim_unique_name`: names this job has already used.
    let mut produced: std::collections::HashSet<String> = std::collections::HashSet::new();

    for (file_index, entry) in entries.iter().enumerate() {
        if lanes.iter().all(|lane| lane.cancelled || lane.blocked) {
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
        let mut dest_paths: Vec<Option<PathBuf>> = Vec::with_capacity(lanes.len());

        for (lane_index, lane) in lanes.iter_mut().enumerate() {
            if lane.blocked {
                dest_paths.push(None);
                continue;
            }
            if lane.cancel_flag.load(Ordering::SeqCst) {
                lane.cancelled = true;
                dest_paths.push(None);
                continue;
            }
            let mut dest_path = match crate::path_safety::safe_destination(
                &lane.destination,
                &organized_relative,
            ) {
                Ok(path) => path,
                Err(err) => {
                    lane.failed_files.push(FailedFile {
                        path: relative_display.clone(),
                        message: err.to_string(),
                    });
                    dest_paths.push(None);
                    continue;
                }
            };
            if let Some(parent) = dest_path.parent() {
                if let Err(err) = std::fs::create_dir_all(parent) {
                    lane.failed_files.push(FailedFile {
                        path: relative_display.clone(),
                        message: err.to_string(),
                    });
                    dest_paths.push(None);
                    continue;
                }
            }
            match dedup::resolve_duplicate(
                &dest_path,
                entry.size,
                entry.modified,
                organize.skip_modification_date_check,
            ) {
                Ok(DuplicateAction::Skip) => {
                    add_bytes(
                        lane,
                        sinks[lane_index],
                        entry.size,
                        &relative_display,
                        total_bytes,
                        total_files,
                    );
                    lane.files_copied += 1;
                    lane.skipped_files.push(SkippedFile {
                        path: relative_display.clone(),
                    });
                    dest_paths.push(None);
                }
                Ok(DuplicateAction::Rename(new_path)) => {
                    let renamed_to = organized_relative
                        .parent()
                        .unwrap_or_else(|| Path::new(""))
                        .join(new_path.file_name().unwrap_or_default())
                        .display()
                        .to_string();
                    produced.insert(dedup::name_key(Path::new(&renamed_to)));
                    lane.renamed_files.push(RenamedFile {
                        original_path: relative_display.clone(),
                        renamed_to,
                    });
                    dest_path = new_path;
                    dest_paths.push(Some(dest_path));
                }
                Ok(DuplicateAction::Copy) => dest_paths.push(Some(dest_path)),
                Err(err) => {
                    lane.failed_files.push(FailedFile {
                        path: relative_display.clone(),
                        message: format!("could not check for duplicates: {err}"),
                    });
                    dest_paths.push(None);
                }
            }
        }

        let active: Vec<usize> = dest_paths
            .iter()
            .enumerate()
            .filter_map(|(index, path)| path.as_ref().map(|_| index))
            .collect();
        if active.is_empty() {
            continue;
        }

        let known_hash = mhl::reusable_checksum(
            &source_mhl_index,
            &entry.relative,
            entry.size,
            entry.modified,
            options.checksum_algorithm,
        );
        let stagings: Vec<(usize, PathBuf)> = active
            .iter()
            .map(|index| {
                (
                    *index,
                    copy_engine::staging_path_for(
                        dest_paths[*index].as_ref().unwrap(),
                        &lanes[*index].job_id,
                    ),
                )
            })
            .collect();
        let lane_refs: Vec<(&Path, &Path)> = stagings
            .iter()
            .map(|(index, staging)| (lanes[*index].destination.as_path(), staging.as_path()))
            .collect();

        let mut attempt = 1u32;
        let shared = loop {
            let result = copy_engine::read_once_write_many(
                source,
                &entry.absolute,
                &lane_refs,
                &mut buffer,
                || {
                    active
                        .iter()
                        .all(|index| lanes[*index].cancel_flag.load(Ordering::SeqCst))
                },
                options.checksum_algorithm,
                compute_hash && known_hash.is_none(),
                options.legacy_checksum_algorithm,
                entry.modified,
            );
            if result.is_err()
                && attempt < 3
                && active
                    .iter()
                    .any(|index| !lanes[*index].cancel_flag.load(Ordering::SeqCst))
            {
                for (index, staging) in &stagings {
                    copy_engine::remove_staging_file(&lanes[*index].destination, staging);
                }
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(200));
                continue;
            }
            break result;
        };

        match shared {
            Ok(shared) if shared.cancelled => {
                for (index, staging) in &stagings {
                    copy_engine::remove_staging_file(&lanes[*index].destination, staging);
                    lanes[*index].cancelled = true;
                }
                break;
            }
            Ok(shared) => {
                let source_hash = shared.source_hash.clone().or(known_hash);
                for ((index, staging), lane_error) in stagings.iter().zip(&shared.lane_errors) {
                    // This lane's own destination failed; the others carry on.
                    if let Some(message) = lane_error {
                        copy_engine::remove_staging_file(&lanes[*index].destination, staging);
                        lanes[*index].failed_files.push(FailedFile {
                            path: relative_display.clone(),
                            message: message.clone(),
                        });
                        continue;
                    }
                    let dest_path = dest_paths[*index].as_ref().unwrap().clone();
                    // Duplicate Detection may have renamed this lane's copy:
                    // everything recorded below must use the name on disk.
                    let relative_display = organized_relative
                        .with_file_name(dest_path.file_name().unwrap_or_default())
                        .display()
                        .to_string();
                    let verified_ok = verify_lane(
                        &mut lanes[*index],
                        staging,
                        &source_hash,
                        &relative_display,
                        options,
                    );
                    if !verified_ok {
                        copy_engine::remove_staging_file(&lanes[*index].destination, staging);
                        continue;
                    }
                    if let Err(err) = std::fs::rename(staging, &dest_path) {
                        lanes[*index].failed_files.push(FailedFile {
                            path: relative_display.clone(),
                            message: format!("copied file could not be moved into place: {err}"),
                        });
                        copy_engine::remove_staging_file(&lanes[*index].destination, staging);
                        continue;
                    }
                    let lane = &mut lanes[*index];
                    add_bytes(
                        lane,
                        sinks[*index],
                        entry.size,
                        &relative_display,
                        total_bytes,
                        total_files,
                    );
                    lane.files_copied += 1;
                    if let Some(hash) = &source_hash {
                        lane.verified_files.push(VerifiedFile {
                            path: relative_display.clone(),
                            checksum: hash.clone(),
                            algorithm: options.checksum_algorithm,
                            legacy_checksum: shared.legacy_hash.clone(),
                            legacy_algorithm: shared
                                .legacy_hash
                                .as_ref()
                                .and(options.legacy_checksum_algorithm),
                        });
                    }
                    lane.mhl_entries.push(MhlFileEntry {
                        relative_path: relative_display.clone(),
                        size: entry.size,
                        modified: entry.modified,
                        checksum: source_hash.clone(),
                        algorithm: options.checksum_algorithm,
                        hashed_at: SystemTime::now(),
                        legacy_checksum: shared.legacy_hash.clone(),
                        legacy_algorithm: options.legacy_checksum_algorithm,
                    });
                }
            }
            Err(err) => {
                for (index, staging) in &stagings {
                    copy_engine::remove_staging_file(&lanes[*index].destination, staging);
                    lanes[*index].failed_files.push(FailedFile {
                        path: relative_display.clone(),
                        message: if attempt > 1 {
                            format!("{err} (failed after {attempt} attempts)")
                        } else {
                            err.to_string()
                        },
                    });
                }
            }
        }
    }

    if !organize.ignore_empty_folders && !organize.flatten && organize.folder_template.is_none() {
        for lane in lanes.iter().filter(|lane| !lane.blocked && !lane.cancelled) {
            if let Some(selection) = selection {
                for selected in selection.selected_paths() {
                    if selected.is_dir() {
                        let relative = selected
                            .strip_prefix(selection.common_root())
                            .unwrap_or(selected);
                        let _ = std::fs::create_dir_all(lane.destination.join(relative));
                    }
                }
            } else {
                let _ =
                    organize::mirror_empty_source_dirs(source, &lane.destination, &dirs_with_files);
            }
        }
    }

    for (index, lane) in lanes.iter_mut().enumerate() {
        if !lane.cancelled {
            emit_progress(lane, sinks[index], "", total_bytes, total_files);
        }
    }

    lanes
        .into_iter()
        .map(|lane| {
            let missing_files = if lane.cancelled {
                Vec::new()
            } else {
                copy_engine::find_missing_files(
                    &lane.destination,
                    &lane.mhl_entries,
                    &lane.skipped_files,
                )
            };
            CopyOutcome {
                cancelled: lane.cancelled,
                files_copied: lane.files_copied,
                bytes_copied: lane.bytes_copied,
                failed_files: lane.failed_files,
                verified_files: lane.verified_files,
                skipped_files: lane.skipped_files,
                renamed_files: lane.renamed_files,
                mhl_entries: lane.mhl_entries,
                deleted_source_files: Vec::new(),
                move_delete_failed: Vec::new(),
                broken_media_files: broken_media_files.clone(),
                missing_files,
            }
        })
        .collect()
}

fn verify_lane(
    lane: &mut LaneRun,
    staging: &Path,
    source_hash: &Option<String>,
    relative_display: &str,
    options: &TransferOptions,
) -> bool {
    let Some(hash) = source_hash else {
        return true;
    };
    if options.verification_mode != copy_engine::VerificationMode::SourceAndDestination {
        return true;
    }
    match checksum::verify_file_hash(staging, hash, options.checksum_algorithm) {
        Ok(true) => true,
        Ok(false) => {
            lane.failed_files.push(FailedFile {
                path: relative_display.to_string(),
                message: "checksum mismatch: source and destination differ after copy".to_string(),
            });
            false
        }
        Err(err) => {
            lane.failed_files.push(FailedFile {
                path: relative_display.to_string(),
                message: format!("could not re-read destination for verification: {err}"),
            });
            false
        }
    }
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
            checksum_algorithm: ChecksumAlgorithm::Xxh64,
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
        let outcomes = run_fanout_core(&sinks, &lanes, source.path(), None, &options);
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
            checksum_algorithm: ChecksumAlgorithm::Xxh64,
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
        let outcomes = run_fanout_core(&sinks, &lanes, source.path(), None, &options);

        assert_eq!(fs::read(left.path().join("clip.mov")).unwrap(), b"card A");
        assert_eq!(outcomes[0].mhl_entries[0].relative_path, "clip 2.mov");
        assert_eq!(outcomes[0].verified_files[0].path, "clip 2.mov");
        assert!(outcomes[0].missing_files.is_empty());
        assert_eq!(outcomes[1].mhl_entries[0].relative_path, "clip.mov");
    }
}
