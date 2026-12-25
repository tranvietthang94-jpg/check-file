use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, Runtime};
use uuid::Uuid;
use walkdir::WalkDir;

use crate::metadata::{self, MediaKind, MediaMetadata};

pub const SCAN_ITEM_EVENT: &str = "media-scan-item";
pub const SCAN_COMPLETE_EVENT: &str = "media-scan-complete";

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct MediaEntry {
    pub path: String,
    pub size: u64,
    pub kind: MediaKind,
    pub metadata: Option<MediaMetadata>,
    pub thumbnail_base64: Option<String>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct MediaScanItemPayload {
    pub scan_id: String,
    pub entry: MediaEntry,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct MediaScanCompletePayload {
    pub scan_id: String,
    pub total: u64,
}

/// Ids of the scans still allowed to run. A scan's id is removed by a cancel
/// or by the scan ending, whichever comes first.
static RUNNING: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn is_running(scan_id: &str) -> bool {
    RUNNING.lock().unwrap().iter().any(|id| id == scan_id)
}

/// Asks the scan with this id to stop. It ends once the file it is reading is
/// done, and emits nothing more. A no-op for a scan that already ended.
pub fn cancel_media_scan(scan_id: &str) {
    RUNNING.lock().unwrap().retain(|id| id != scan_id);
}

fn build_entry(path: &Path, relative: &Path, cache_dir: Option<&Path>) -> MediaEntry {
    let meta = fs::metadata(path).ok();
    let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let modified = meta
        .as_ref()
        .and_then(|m| m.modified().ok())
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let kind = metadata::classify(path);

    let thumbnail_base64 = cache_dir
        .and_then(|dir| metadata::get_or_create_thumbnail_base64(path, kind, size, modified, dir));

    MediaEntry {
        path: relative.display().to_string(),
        size,
        kind,
        metadata: metadata::extract_metadata(path, kind),
        thumbnail_base64,
    }
}

/// Hands every file below `folder` to `on_entry`. Returns how many there were,
/// or `None` when `keep_going` turned false before the end.
fn scan_folder(
    folder: &Path,
    cache_dir: Option<&Path>,
    keep_going: impl Fn() -> bool,
    mut on_entry: impl FnMut(MediaEntry),
) -> Option<u64> {
    let mut total = 0u64;
    for entry in WalkDir::new(folder).into_iter().filter_map(|e| e.ok()) {
        if !keep_going() {
            return None;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let relative = path.strip_prefix(folder).unwrap_or(path);
        let media_entry = build_entry(path, relative, cache_dir);
        // Reading that file may have taken a while.
        if !keep_going() {
            return None;
        }
        total += 1;
        on_entry(media_entry);
    }
    keep_going().then_some(total)
}

/// Walks `folder` and emits one `media-scan-item` event per file as its
/// metadata/thumbnail become available, then a final `media-scan-complete`
/// (not sent for a cancelled scan, whose total would be wrong).
/// Runs on its own thread since ffprobe/ffmpeg subprocess calls per file
/// make this too slow to do inline with a command's return value.
pub fn start_media_scan<R: Runtime>(app_handle: AppHandle<R>, folder: PathBuf) -> String {
    let scan_id = Uuid::new_v4().to_string();
    let scan_id_thread = scan_id.clone();
    RUNNING.lock().unwrap().push(scan_id.clone());

    std::thread::spawn(move || {
        let cache_dir = app_handle
            .path()
            .app_cache_dir()
            .ok()
            .and_then(|base| metadata::thumbnail_cache_dir(&base).ok());

        let total = scan_folder(
            &folder,
            cache_dir.as_deref(),
            || is_running(&scan_id_thread),
            |entry| {
                let _ = app_handle.emit(
                    SCAN_ITEM_EVENT,
                    MediaScanItemPayload {
                        scan_id: scan_id_thread.clone(),
                        entry,
                    },
                );
            },
        );
        cancel_media_scan(&scan_id_thread);

        if let Some(total) = total {
            let _ = app_handle.emit(
                SCAN_COMPLETE_EVENT,
                MediaScanCompletePayload {
                    scan_id: scan_id_thread,
                    total,
                },
            );
        }
    });

    scan_id
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder_with_three_files() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.txt", "b.txt", "c.txt"] {
            fs::write(dir.path().join(name), b"x").unwrap();
        }
        dir
    }

    #[test]
    fn a_cancelled_scan_stops_before_the_next_file_and_reports_no_total() {
        let dir = folder_with_three_files();
        let scan_id = "cancelled-scan";
        RUNNING.lock().unwrap().push(scan_id.to_string());
        let mut entries = 0;

        let total = scan_folder(dir.path(), None, || is_running(scan_id), |_| {
            entries += 1;
            cancel_media_scan(scan_id);
        });

        assert_eq!(entries, 1);
        assert_eq!(total, None);
        assert!(!is_running(scan_id));
    }

    #[test]
    fn an_uninterrupted_scan_reports_every_file() {
        let dir = folder_with_three_files();
        let mut entries = 0;

        let total = scan_folder(dir.path(), None, || true, |_| entries += 1);

        assert_eq!((entries, total), (3, Some(3)));
    }
}
