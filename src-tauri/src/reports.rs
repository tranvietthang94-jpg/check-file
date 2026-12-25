use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use chrono::Local;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, Runtime};

use crate::checksum::ChecksumAlgorithm;
use crate::metadata;
use crate::pdf_font::noto_sans;
use crate::transfer_log::TransferLogEntry;

/// Which file the Reports window writes. Missing values stay HTML so older
/// clients and saved requests keep the previous behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum ReportFormat {
    #[default]
    Html,
    Csv,
    Pdf,
    Json,
}

/// What the user fills in when building a Report from one or more Transfer
/// Logs -- mirrors OffShoot's Reports feature (logo/title/notes over a
/// Summary + per-transfer breakdown), scoped to Standard tier: no
/// Color-Awareness/EditReady stills, no Pro metadata-as-JSON export.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportRequest {
    /// Which `TransferLogEntry.job_id`s to include, in the order they should
    /// appear in the report.
    pub job_ids: Vec<String>,
    pub title: String,
    pub notes: String,
    /// A data: URL (e.g. `data:image/png;base64,...`) embedded verbatim into
    /// an `<img>` tag -- the caller is responsible for encoding it, so this
    /// module never needs to know an image format.
    pub logo_data_url: Option<String>,
    /// Re-extracts a thumbnail for every checksummed or skipped clip still
    /// present at its destination (a size-only transfer's log doesn't name the
    /// files it copied). Off by default since it can be slow (spawns ffmpeg
    /// per file) for a large card.
    pub include_thumbnails: bool,
    /// `#[serde(default)]` so a request saved before CSV/PDF/JSON existed
    /// still renders the HTML report.
    #[serde(default)]
    pub format: ReportFormat,
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

fn format_timestamp(iso: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(iso)
        .map(|dt| {
            dt.with_timezone(&Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|_| iso.to_string())
}

struct Summary {
    sources: usize,
    destinations: usize,
    clips: u64,
    bytes: u64,
    failed: usize,
    missing: usize,
    move_delete_failed: usize,
    broken_media: usize,
    stopped: usize,
}

impl Summary {
    fn problems(&self) -> [(&'static str, usize); 5] {
        [
            ("Failed", self.failed),
            ("Missing", self.missing),
            ("Move-delete failed", self.move_delete_failed),
            ("0-byte clips", self.broken_media),
            ("Stopped transfers", self.stopped),
        ]
    }
}

fn summarize(entries: &[TransferLogEntry]) -> Summary {
    let mut sources = HashSet::new();
    let mut destinations = HashSet::new();
    let mut clips = 0u64;
    let mut bytes = 0u64;
    let mut failed = 0usize;
    let mut missing = 0usize;
    let mut move_delete_failed = 0usize;
    let mut broken_media = HashSet::new();
    let mut stopped = 0usize;
    for e in entries {
        sources.insert(&e.source);
        destinations.insert(&e.destination);
        clips += e.files_copied;
        bytes += e.bytes_copied;
        failed += e.failed_files.len();
        missing += e.missing_files.len();
        move_delete_failed += e.move_delete_failed.len();
        // Source-side, so each destination of one card lists the same clips.
        broken_media.extend(e.broken_media_files.iter().map(|path| (&e.source, path)));
        stopped += usize::from(e.cancelled);
    }
    Summary {
        sources: sources.len(),
        destinations: destinations.len(),
        clips,
        bytes,
        failed,
        missing,
        move_delete_failed,
        broken_media: broken_media.len(),
        stopped,
    }
}

/// One thumbnail-able clip, resolved from a log entry's destination + a
/// relative path recorded as either verified or skipped.
struct ClipRef<'a> {
    source_name: &'a str,
    absolute: PathBuf,
    relative: &'a str,
}

fn clip_refs(entries: &[TransferLogEntry]) -> Vec<ClipRef<'_>> {
    let mut seen = HashSet::new();
    let mut clips = Vec::new();
    for entry in entries {
        let destination = Path::new(&entry.destination);
        let paths = entry
            .verified_files
            .iter()
            .map(|f| f.path.as_str())
            .chain(entry.skipped_files.iter().map(|f| f.path.as_str()));
        for relative in paths {
            let key = (entry.destination.as_str(), relative);
            if !seen.insert(key) {
                continue;
            }
            clips.push(ClipRef {
                source_name: &entry.source_name,
                absolute: destination.join(relative),
                relative,
            });
        }
    }
    clips
}

fn render_summary(summary: &Summary) -> String {
    let problem_stats: String = summary
        .problems()
        .iter()
        .filter(|(_, count)| *count > 0)
        .map(|(label, count)| {
            format!(
                r#"<div class="stat stat-failed"><span class="stat-value">{count}</span><span class="stat-label">{label}</span></div>"#
            )
        })
        .collect();
    format!(
        r#"<section class="summary">
  <h2>Summary</h2>
  <div class="stat-grid">
    <div class="stat"><span class="stat-value">{sources}</span><span class="stat-label">Sources</span></div>
    <div class="stat"><span class="stat-value">{destinations}</span><span class="stat-label">Destinations</span></div>
    <div class="stat"><span class="stat-value">{clips}</span><span class="stat-label">Clips</span></div>
    <div class="stat"><span class="stat-value">{bytes}</span><span class="stat-label">Total Size</span></div>
    {problem_stats}
  </div>
</section>"#,
        sources = summary.sources,
        destinations = summary.destinations,
        clips = summary.clips,
        bytes = format_bytes(summary.bytes),
    )
}

fn render_transfers_table(entries: &[TransferLogEntry]) -> String {
    let rows: String = entries
        .iter()
        .map(|e| {
            format!(
                r#"<tr>
      <td>{source_name}<br><span class="muted">{source}</span></td>
      <td>{destination}</td>
      <td>{verification}</td>
      <td>{started}</td>
      <td>{finished}</td>
      <td>{files} file(s)<br><span class="muted">{bytes}</span></td>
      <td>{issues}</td>
    </tr>"#,
                source_name = escape_html(&e.source_name),
                source = escape_html(&e.source),
                destination = escape_html(&e.destination),
                verification = verification_label(e),
                started = format_timestamp(&e.started_at),
                finished = format_timestamp(&e.finished_at),
                files = e.files_copied,
                bytes = format_bytes(e.bytes_copied),
                issues = render_issue_summary(e),
            )
        })
        .collect();

    format!(
        r#"<section class="transfers">
  <h2>Transfers</h2>
  <table>
    <thead>
      <tr><th>Source</th><th>Destination</th><th>Verification</th><th>Started</th><th>Finished</th><th>Copied</th><th>Issues</th></tr>
    </thead>
    <tbody>
      {rows}
    </tbody>
  </table>
</section>"#
    )
}

fn verification_label(e: &TransferLogEntry) -> &'static str {
    match e.verification_mode {
        crate::copy_engine::VerificationMode::Transfer => "Size check only",
        crate::copy_engine::VerificationMode::Source => "Source hash",
        crate::copy_engine::VerificationMode::SourceAndDestination => "Source + destination hash",
    }
}

fn render_issue_summary(e: &TransferLogEntry) -> String {
    let mut parts = Vec::new();
    if e.cancelled {
        parts.push(r#"<span class="badge badge-failed">Stopped, incomplete</span>"#.to_string());
    }
    if !e.failed_files.is_empty() {
        parts.push(format!(
            r#"<span class="badge badge-failed">{} failed</span>"#,
            e.failed_files.len()
        ));
    }
    if !e.skipped_files.is_empty() {
        parts.push(format!(
            r#"<span class="badge">{} skipped</span>"#,
            e.skipped_files.len()
        ));
    }
    if !e.renamed_files.is_empty() {
        parts.push(format!(
            r#"<span class="badge">{} renamed</span>"#,
            e.renamed_files.len()
        ));
    }
    if !e.deleted_source_files.is_empty() {
        parts.push(format!(
            r#"<span class="badge">{} moved</span>"#,
            e.deleted_source_files.len()
        ));
    }
    if !e.move_delete_failed.is_empty() {
        parts.push(format!(
            r#"<span class="badge badge-failed">{} move-delete failed</span>"#,
            e.move_delete_failed.len()
        ));
    }
    if !e.missing_files.is_empty() {
        parts.push(format!(
            r#"<span class="badge badge-failed">{} missing</span>"#,
            e.missing_files.len()
        ));
    }
    if !e.broken_media_files.is_empty() {
        parts.push(format!(
            r#"<span class="badge badge-failed">{} 0-byte</span>"#,
            e.broken_media_files.len()
        ));
    }
    if parts.is_empty() {
        r#"<span class="muted">None</span>"#.to_string()
    } else {
        parts.join(" ")
    }
}

/// A detailed per-file breakdown, but only for entries that have something
/// worth calling out -- a clean transfer doesn't need its own section.
fn render_files_section(entries: &[TransferLogEntry]) -> String {
    let sections: String = entries
        .iter()
        .filter(|e| {
            !e.failed_files.is_empty()
                || !e.skipped_files.is_empty()
                || !e.renamed_files.is_empty()
                || !e.move_delete_failed.is_empty()
                || !e.missing_files.is_empty()
                || !e.broken_media_files.is_empty()
        })
        .map(|e| {
            let failed: String = e
                .failed_files
                .iter()
                .map(|f| {
                    format!(
                        "<li><span class=\"badge badge-failed\">Failed</span> {} -- {}</li>",
                        escape_html(&f.path),
                        escape_html(&f.message)
                    )
                })
                .collect();
            let skipped: String = e
                .skipped_files
                .iter()
                .map(|f| format!("<li><span class=\"badge\">Skipped</span> {}</li>", escape_html(&f.path)))
                .collect();
            let renamed: String = e
                .renamed_files
                .iter()
                .map(|f| {
                    format!(
                        "<li><span class=\"badge\">Renamed</span> {} &rarr; {}</li>",
                        escape_html(&f.original_path),
                        escape_html(&f.renamed_to)
                    )
                })
                .collect();
            let move_delete_failed: String = e
                .move_delete_failed
                .iter()
                .map(|f| {
                    format!(
                        "<li><span class=\"badge badge-failed\">Move failed</span> {} -- {}</li>",
                        escape_html(&f.path),
                        escape_html(&f.message)
                    )
                })
                .collect();
            let missing: String = e
                .missing_files
                .iter()
                .map(|path| {
                    format!(
                        "<li><span class=\"badge badge-failed\">Missing</span> {}</li>",
                        escape_html(path)
                    )
                })
                .collect();
            let broken: String = e
                .broken_media_files
                .iter()
                .map(|path| {
                    format!(
                        "<li><span class=\"badge badge-failed\">0-byte</span> {}</li>",
                        escape_html(path)
                    )
                })
                .collect();
            format!(
                "<h3>{}</h3><ul class=\"file-list\">{failed}{skipped}{renamed}{move_delete_failed}{missing}{broken}</ul>",
                escape_html(&e.source_name)
            )
        })
        .collect();

    if sections.is_empty() {
        String::new()
    } else {
        format!("<section class=\"files\"><h2>Files</h2>{sections}</section>")
    }
}

fn render_clips_section(entries: &[TransferLogEntry], cache_dir: Option<&Path>) -> String {
    let Some(cache_dir) = cache_dir else {
        return String::new();
    };
    let refs = clip_refs(entries);
    if refs.is_empty() {
        return String::new();
    }

    let cards: String = refs
        .iter()
        .filter_map(|clip| {
            let meta = fs::metadata(&clip.absolute).ok()?;
            let modified = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            let kind = metadata::classify(&clip.absolute);
            let thumbnail = metadata::get_or_create_thumbnail_base64(
                &clip.absolute,
                kind,
                meta.len(),
                modified,
                cache_dir,
            )?;
            let caption = metadata::extract_metadata(&clip.absolute, kind)
                .and_then(|m| match (m.width, m.height, m.duration_secs) {
                    (Some(w), Some(h), Some(d)) => Some(format!("{w}x{h} &middot; {d:.1}s")),
                    (Some(w), Some(h), None) => Some(format!("{w}x{h}")),
                    (None, None, Some(d)) => Some(format!("{d:.1}s")),
                    _ => None,
                })
                .unwrap_or_default();
            Some(format!(
                r#"<figure class="clip">
      <img src="data:image/jpeg;base64,{thumbnail}" alt="{alt}">
      <figcaption>{name}<br><span class="muted">{source} &middot; {caption}</span></figcaption>
    </figure>"#,
                alt = escape_html(clip.relative),
                name = escape_html(clip.relative),
                source = escape_html(clip.source_name),
            ))
        })
        .collect();

    if cards.is_empty() {
        String::new()
    } else {
        format!(
            r#"<section class="clips"><h2>Clips</h2><div class="clip-grid">{cards}</div></section>"#
        )
    }
}

const STYLE: &str = r#"
  body { font-family: -apple-system, Segoe UI, Helvetica, Arial, sans-serif; color: #1a1a1a; background: #fff; margin: 0; padding: 2rem; }
  .report { max-width: 960px; margin: 0 auto; }
  header { display: flex; align-items: center; gap: 1rem; border-bottom: 2px solid #1a1a1a; padding-bottom: 1rem; margin-bottom: 1.5rem; flex-wrap: wrap; }
  header img.logo { max-height: 64px; max-width: 200px; object-fit: contain; }
  header h1 { margin: 0; font-size: 1.5rem; }
  .generated { color: #666; font-size: 0.85rem; margin: 0.25rem 0 0; }
  .notes { white-space: pre-wrap; background: #f5f5f5; border-radius: 6px; padding: 0.75rem 1rem; margin: 1rem 0 0; font-size: 0.9rem; }
  h2 { font-size: 1.1rem; border-bottom: 1px solid #ddd; padding-bottom: 0.4rem; margin-top: 2rem; }
  .stat-grid { display: flex; flex-wrap: wrap; gap: 1rem; }
  .stat { background: #f5f5f5; border-radius: 8px; padding: 0.75rem 1.25rem; min-width: 100px; text-align: center; }
  .stat-value { display: block; font-size: 1.4rem; font-weight: 600; }
  .stat-label { display: block; font-size: 0.75rem; color: #666; text-transform: uppercase; letter-spacing: 0.03em; }
  .stat-failed .stat-value { color: #b3261e; }
  table { width: 100%; border-collapse: collapse; font-size: 0.85rem; }
  th, td { text-align: left; padding: 0.5rem 0.6rem; border-bottom: 1px solid #eee; vertical-align: top; }
  th { color: #666; font-weight: 600; font-size: 0.75rem; text-transform: uppercase; }
  .muted { color: #888; font-size: 0.8rem; }
  .badge { display: inline-block; background: #eee; border-radius: 4px; padding: 0.1rem 0.4rem; font-size: 0.75rem; margin-right: 0.25rem; }
  .badge-failed { background: #fbe9e7; color: #b3261e; }
  .file-list { list-style: none; padding: 0; margin: 0.5rem 0 1.5rem; font-size: 0.85rem; }
  .file-list li { padding: 0.15rem 0; }
  .clip-grid { display: grid; grid-template-columns: repeat(auto-fill, minmax(160px, 1fr)); gap: 1rem; }
  .clip img { width: 100%; aspect-ratio: 16 / 9; object-fit: cover; border-radius: 6px; background: #eee; }
  .clip figcaption { font-size: 0.75rem; margin-top: 0.25rem; word-break: break-all; }
  @media print { body { padding: 0; } .clip-grid { grid-template-columns: repeat(3, 1fr); } }
"#;

/// Builds a self-contained HTML report (inline CSS, embedded base64 images)
/// from a set of Transfer Logs. The PDF is a separate, shorter text summary.
pub fn generate_report_html(
    entries: &[TransferLogEntry],
    request: &ReportRequest,
    thumbnail_cache_dir: Option<&Path>,
) -> String {
    let title = if request.title.trim().is_empty() {
        "Transfer Report".to_string()
    } else {
        escape_html(request.title.trim())
    };
    let logo = request
        .logo_data_url
        .as_deref()
        .filter(|url| url.starts_with("data:image/") && !url.contains(['"', '\'', '<', '>']))
        .map(|url| format!(r#"<img class="logo" src="{url}" alt="Logo">"#))
        .unwrap_or_default();
    let notes = if request.notes.trim().is_empty() {
        String::new()
    } else {
        format!(
            r#"<p class="notes">{}</p>"#,
            escape_html(request.notes.trim())
        )
    };
    let generated = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();

    let summary = render_summary(&summarize(entries));
    let transfers = render_transfers_table(entries);
    let files = render_files_section(entries);
    let clips = if request.include_thumbnails {
        render_clips_section(entries, thumbnail_cache_dir)
    } else {
        String::new()
    };

    format!(
        r#"<!doctype html>
<html>
<head>
<meta charset="utf-8">
<title>{title}</title>
<style>{STYLE}</style>
</head>
<body>
<div class="report">
  <header>
    {logo}
    <div>
      <h1>{title}</h1>
      <p class="generated">Generated {generated}</p>
    </div>
  </header>
  {notes}
  {summary}
  {transfers}
  {files}
  {clips}
</div>
</body>
</html>"#
    )
}

pub fn reports_dir<R: Runtime>(app_handle: &AppHandle<R>) -> io::Result<PathBuf> {
    let base = app_handle
        .path()
        .app_data_dir()
        .map_err(|e| io::Error::other(e.to_string()))?;
    Ok(base.join("reports"))
}

/// Renders and writes the report to a timestamped file under the app's
/// reports directory, returning the path so the caller can open it.
pub fn save_report<R: Runtime>(
    app_handle: &AppHandle<R>,
    entries: &[TransferLogEntry],
    request: &ReportRequest,
) -> io::Result<PathBuf> {
    let dir = reports_dir(app_handle)?;
    fs::create_dir_all(&dir)?;

    let cache_dir = app_handle
        .path()
        .app_cache_dir()
        .ok()
        .and_then(|base| metadata::thumbnail_cache_dir(&base).ok());

    let stamp = Local::now().format("%Y%m%d_%H%M%S");
    let (bytes, extension) = match request.format {
        ReportFormat::Html => {
            let html = generate_report_html(entries, request, cache_dir.as_deref());
            (html.into_bytes(), "html")
        }
        ReportFormat::Csv => (generate_report_csv(entries).into_bytes(), "csv"),
        ReportFormat::Pdf => (generate_report_pdf(entries, request), "pdf"),
        ReportFormat::Json => (generate_report_json(entries, request).into_bytes(), "json"),
    };
    let path = dir.join(format!("report_{stamp}.{extension}"));
    fs::write(&path, bytes)?;
    Ok(path)
}

fn hash_key(algorithm: ChecksumAlgorithm) -> &'static str {
    match algorithm {
        ChecksumAlgorithm::Xxh64 => "xxhash64",
        ChecksumAlgorithm::Xxh3 => "xxhash3",
        ChecksumAlgorithm::Xxh128 => "xxhash128",
        ChecksumAlgorithm::Md5 => "md5",
        ChecksumAlgorithm::Sha1 => "sha1",
        ChecksumAlgorithm::C4 => "c4",
    }
}

fn csv_cell(value: &str) -> String {
    // A file or folder name starting with one of these would run as a
    // formula when the report is opened in Excel; a leading ' makes it text.
    let value = if value.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{value}")
    } else {
        value.to_string()
    };
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value
    }
}

fn append_csv_row(
    csv: &mut String,
    entry: &TransferLogEntry,
    relative: &str,
    status: &str,
    checksum: &str,
    algorithm: &str,
    message: &str,
) {
    csv.push_str(&csv_cell(&entry.source_name));
    csv.push(',');
    csv.push_str(&csv_cell(&entry.source));
    csv.push(',');
    csv.push_str(&csv_cell(&entry.destination));
    csv.push(',');
    csv.push_str(&csv_cell(relative));
    csv.push(',');
    csv.push_str(&csv_cell(status));
    csv.push(',');
    csv.push_str(&csv_cell(checksum));
    csv.push(',');
    csv.push_str(&csv_cell(algorithm));
    csv.push(',');
    csv.push_str(&csv_cell(message));
    csv.push(',');
    csv.push_str(&csv_cell(&entry.started_at));
    csv.push(',');
    csv.push_str(&csv_cell(&entry.finished_at));
    csv.push('\n');
}

/// UTF-8 CSV with a leading BOM so Excel keeps non-ASCII paths intact. Every
/// transfer starts with one row for the whole job (no relative path): a
/// size-only transfer has no other record of what it copied, and a stopped one
/// must not look complete.
pub fn generate_report_csv(entries: &[TransferLogEntry]) -> String {
    let mut csv = String::from("\u{feff}");
    csv.push_str(
        "source_name,source,destination,relative_path,status,checksum,algorithm,message,started_at,finished_at\n",
    );
    for entry in entries {
        let status = match document_status(std::slice::from_ref(entry)) {
            "CompletedWithoutErrors" => "Completed",
            other => other,
        };
        let message = format!(
            "{} file(s) copied, {}, {}",
            entry.files_copied,
            format_bytes(entry.bytes_copied),
            verification_label(entry)
        );
        append_csv_row(&mut csv, entry, "", status, "", "", &message);
        for file in &entry.verified_files {
            append_csv_row(
                &mut csv,
                entry,
                &file.path,
                "Verified",
                &file.checksum,
                hash_key(file.algorithm),
                "",
            );
        }
        for file in &entry.skipped_files {
            append_csv_row(&mut csv, entry, &file.path, "Skipped", "", "", "");
        }
        for file in &entry.renamed_files {
            append_csv_row(
                &mut csv,
                entry,
                &file.renamed_to,
                "Renamed",
                "",
                "",
                &file.original_path,
            );
        }
        for file in &entry.failed_files {
            append_csv_row(&mut csv, entry, &file.path, "Failed", "", "", &file.message);
        }
        for file in &entry.move_delete_failed {
            append_csv_row(&mut csv, entry, &file.path, "Failed", "", "", &file.message);
        }
        for path in &entry.missing_files {
            append_csv_row(&mut csv, entry, path, "Missing", "", "", "");
        }
        for path in &entry.broken_media_files {
            append_csv_row(
                &mut csv,
                entry,
                path,
                "BrokenMedia",
                "",
                "",
                "0-byte file on the source",
            );
        }
    }
    csv
}

#[derive(Serialize)]
struct TransferLogDocument {
    project: ReportProject,
    sources: Vec<ReportSource>,
    destinations: Vec<ReportDestination>,
    transfers: Vec<ReportTransfer>,
    files: Vec<ReportFile>,
    summary: ReportSummary,
}

#[derive(Serialize)]
struct ReportProject {
    title: String,
    timestamp: String,
    operator: String,
    notes: String,
}

#[derive(Serialize)]
struct ReportSource {
    name: String,
    path: String,
    total_files: u64,
    total_bytes: u64,
}

#[derive(Serialize)]
struct ReportDestination {
    name: String,
    path: String,
}

/// One log entry. The only place a size-only transfer's copies are counted:
/// its log doesn't name them, so they can't appear in `files`.
#[derive(Serialize)]
struct ReportTransfer {
    source: String,
    destination: String,
    status: String,
    verification: String,
    files_copied: u64,
    bytes_copied: u64,
}

#[derive(Serialize)]
struct ReportFile {
    relative_path: String,
    bytes: u64,
    modified_date: Option<String>,
    hashes: BTreeMap<String, String>,
    status: String,
    duration_seconds: Option<f64>,
    stills: Vec<String>,
}

#[derive(Serialize)]
struct ReportSummary {
    status: String,
    elapsed_seconds: f64,
    average_mb_per_second: f64,
}

fn destination_label(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| path.to_string())
}

/// Time during which at least one transfer ran. Parallel destinations overlap,
/// so their times are merged instead of added.
fn elapsed_seconds(entries: &[TransferLogEntry]) -> f64 {
    let mut ranges: Vec<_> = entries
        .iter()
        .filter_map(|entry| {
            let start = chrono::DateTime::parse_from_rfc3339(&entry.started_at).ok()?;
            let end = chrono::DateTime::parse_from_rfc3339(&entry.finished_at).ok()?;
            Some((start, end))
        })
        .collect();
    ranges.sort();
    let mut milliseconds = 0;
    let mut covered_until = None;
    for (start, end) in ranges {
        let from = covered_until.map_or(start, |covered| start.max(covered));
        if end > from {
            milliseconds += end.signed_duration_since(from).num_milliseconds();
            covered_until = Some(end);
        }
    }
    milliseconds as f64 / 1000.0
}

fn document_status(entries: &[TransferLogEntry]) -> &'static str {
    let trouble = entries.iter().any(|entry| {
        entry.cancelled
            || !entry.failed_files.is_empty()
            || !entry.missing_files.is_empty()
            || !entry.move_delete_failed.is_empty()
    });
    if entries.iter().all(|entry| entry.cancelled) && !entries.is_empty() {
        "Cancelled"
    } else if trouble {
        "CompletedWithErrors"
    } else {
        "CompletedWithoutErrors"
    }
}

/// JSON shaped like the researched `transfer_log.json`: project, sources,
/// destinations, files, and summary, plus one `transfers` item per log entry. Per-file byte size and modified time are
/// not stored on a transfer log, so those fields stay zero / null instead of
/// being invented.
pub fn generate_report_json(entries: &[TransferLogEntry], request: &ReportRequest) -> String {
    let title = if request.title.trim().is_empty() {
        "Transfer Report".to_string()
    } else {
        request.title.trim().to_string()
    };
    let mut sources: Vec<ReportSource> = Vec::new();
    let mut destinations: Vec<ReportDestination> = Vec::new();
    let mut transfers = Vec::new();
    let mut files = Vec::new();
    let elapsed = elapsed_seconds(entries);
    let mut bytes = 0u64;
    // What each card read (one source at one start time) already added to its
    // source: parallel destinations share that read.
    let mut counted: HashMap<(&str, &str), (u64, u64)> = HashMap::new();
    for entry in entries {
        bytes += entry.bytes_copied;
        let (counted_files, counted_bytes) = counted
            .entry((&entry.source, &entry.started_at))
            .or_default();
        let new_files = entry.files_copied.saturating_sub(*counted_files);
        let new_bytes = entry.bytes_copied.saturating_sub(*counted_bytes);
        *counted_files += new_files;
        *counted_bytes += new_bytes;
        transfers.push(ReportTransfer {
            source: entry.source.clone(),
            destination: entry.destination.clone(),
            status: document_status(std::slice::from_ref(entry)).to_string(),
            verification: verification_label(entry).to_string(),
            files_copied: entry.files_copied,
            bytes_copied: entry.bytes_copied,
        });
        if let Some(source) = sources
            .iter_mut()
            .find(|source| source.path == entry.source)
        {
            source.total_files += new_files;
            source.total_bytes += new_bytes;
        } else {
            sources.push(ReportSource {
                name: entry.source_name.clone(),
                path: entry.source.clone(),
                total_files: entry.files_copied,
                total_bytes: entry.bytes_copied,
            });
        }
        if !destinations
            .iter()
            .any(|destination| destination.path == entry.destination)
        {
            destinations.push(ReportDestination {
                name: destination_label(&entry.destination),
                path: entry.destination.clone(),
            });
        }
        for file in &entry.verified_files {
            let mut hashes = BTreeMap::new();
            if !file.checksum.is_empty() {
                hashes.insert(hash_key(file.algorithm).to_string(), file.checksum.clone());
            }
            if let (Some(legacy), Some(algorithm)) = (&file.legacy_checksum, file.legacy_algorithm)
            {
                hashes.insert(hash_key(algorithm).to_string(), legacy.clone());
            }
            files.push(report_file(&file.path, "Verified", hashes));
        }
        for file in &entry.skipped_files {
            files.push(report_file(&file.path, "Skipped", BTreeMap::new()));
        }
        for file in &entry.renamed_files {
            files.push(report_file(&file.renamed_to, "Renamed", BTreeMap::new()));
        }
        for file in &entry.failed_files {
            files.push(report_file(&file.path, "Failed", BTreeMap::new()));
        }
        for file in &entry.move_delete_failed {
            files.push(report_file(&file.path, "Failed", BTreeMap::new()));
        }
        for path in &entry.missing_files {
            files.push(report_file(path, "Missing", BTreeMap::new()));
        }
        for path in &entry.broken_media_files {
            files.push(report_file(path, "BrokenMedia", BTreeMap::new()));
        }
    }
    let average = if elapsed > 0.0 {
        (bytes as f64) / 1_000_000.0 / elapsed
    } else {
        0.0
    };
    let document = TransferLogDocument {
        project: ReportProject {
            title,
            timestamp: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            operator: String::new(),
            notes: request.notes.trim().to_string(),
        },
        sources,
        destinations,
        transfers,
        files,
        summary: ReportSummary {
            status: document_status(entries).to_string(),
            elapsed_seconds: elapsed,
            average_mb_per_second: average,
        },
    };
    serde_json::to_string_pretty(&document).unwrap_or_else(|_| "{}".to_string())
}

fn report_file(path: &str, status: &str, hashes: BTreeMap<String, String>) -> ReportFile {
    ReportFile {
        relative_path: path.to_string(),
        bytes: 0,
        modified_date: None,
        hashes,
        status: status.to_string(),
        duration_seconds: None,
        stills: Vec::new(),
    }
}

const PDF_FONT_SIZE: i32 = 11;
const PDF_MARGIN: i32 = 48;
const PDF_PAGE_WIDTH: i32 = 612;

/// The glyph drawn for `character` and the code point it stands for: `?` when
/// the font can't draw it, `None` when not even that is possible.
fn pdf_glyph(font: &crate::pdf_font::EmbeddedFont, character: char) -> Option<(u16, u32)> {
    [character as u32, '?' as u32]
        .into_iter()
        .map(|codepoint| (font.glyph_id(codepoint), codepoint))
        .find(|(glyph, _)| *glyph != 0)
}

fn wrap_pdf_line(line: &str) -> Vec<String> {
    // Glyph widths are in thousandths of the font size.
    const MAX_WIDTH: i32 = (PDF_PAGE_WIDTH - 2 * PDF_MARGIN) * 1000 / PDF_FONT_SIZE;
    let font = noto_sans();
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut width = 0;
    for ch in line.chars() {
        let advance = pdf_glyph(font, ch).map_or(0, |(glyph, _)| font.width(glyph));
        if width + advance > MAX_WIDTH && !current.is_empty() {
            lines.push(std::mem::take(&mut current));
            width = 0;
        }
        current.push(ch);
        width += advance;
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines
}

/// Problem files listed per transfer before the PDF only counts the rest.
const PDF_PROBLEMS_SHOWN: usize = 12;

fn pdf_text_lines(entries: &[TransferLogEntry], request: &ReportRequest) -> Vec<String> {
    let title = if request.title.trim().is_empty() {
        "Transfer Report".to_string()
    } else {
        request.title.trim().to_string()
    };
    let summary = summarize(entries);
    let mut lines = wrap_pdf_line(&title);
    lines.push(format!(
        "Generated {}",
        Local::now().format("%Y-%m-%d %H:%M:%S")
    ));
    lines.push(String::new());
    if !request.notes.trim().is_empty() {
        for note in request.notes.trim().lines() {
            lines.extend(wrap_pdf_line(note));
        }
        lines.push(String::new());
    }
    lines.extend(wrap_pdf_line(&format!(
        "Sources: {}  Destinations: {}  Clips: {}  Size: {}",
        summary.sources,
        summary.destinations,
        summary.clips,
        format_bytes(summary.bytes),
    )));
    let problems = summary
        .problems()
        .map(|(label, count)| format!("{label}: {count}"));
    lines.extend(wrap_pdf_line(&problems.join("  ")));
    lines.push(String::new());
    for entry in entries {
        lines.extend(wrap_pdf_line(&format!(
            "{} -> {}",
            entry.source_name, entry.destination
        )));
        lines.push(format!(
            "{} file(s), {}, {}",
            entry.files_copied,
            format_bytes(entry.bytes_copied),
            verification_label(entry)
        ));
        if entry.cancelled {
            lines.push("STOPPED before it finished: this copy is incomplete".to_string());
        }
        let problems: Vec<String> = entry
            .failed_files
            .iter()
            .map(|file| format!("FAILED {}", file.path))
            .chain(
                entry
                    .missing_files
                    .iter()
                    .map(|path| format!("MISSING {path}")),
            )
            .chain(
                entry
                    .move_delete_failed
                    .iter()
                    .map(|file| format!("MOVE FAILED {}", file.path)),
            )
            .chain(
                entry
                    .broken_media_files
                    .iter()
                    .map(|path| format!("0-BYTE {path}")),
            )
            .collect();
        for problem in problems.iter().take(PDF_PROBLEMS_SHOWN) {
            lines.extend(wrap_pdf_line(problem));
        }
        if problems.len() > PDF_PROBLEMS_SHOWN {
            lines.push(format!(
                "... and {} more, listed in the HTML, CSV and JSON reports",
                problems.len() - PDF_PROBLEMS_SHOWN
            ));
        }
        lines.push(String::new());
    }
    lines
}

enum PdfPart {
    Dict(String),
    Stream { extra: String, bytes: Vec<u8> },
}

/// A real PDF with the embedded OFL Noto Sans face, so Vietnamese text is
/// stored as glyph ids plus a ToUnicode map instead of WinAnsi `?`.
pub fn generate_report_pdf(entries: &[TransferLogEntry], request: &ReportRequest) -> Vec<u8> {
    let font = noto_sans();
    let lines = pdf_text_lines(entries, request);
    let pages: Vec<&[String]> = if lines.is_empty() {
        vec![&[]]
    } else {
        lines.chunks(46).collect()
    };
    let mut used: BTreeMap<u16, u32> = BTreeMap::new();
    let mut streams = Vec::with_capacity(pages.len());
    for page_lines in &pages {
        let mut stream = format!("BT\n/F1 {PDF_FONT_SIZE} Tf\n{PDF_MARGIN} 760 Td\n14 TL\n");
        for (index, line) in page_lines.iter().enumerate() {
            if index > 0 {
                stream.push_str("T*\n");
            }
            stream.push_str(&pdf_glyph_show(font, line, &mut used));
        }
        stream.push_str("ET\n");
        streams.push(stream);
    }

    let page_count = streams.len();
    let first_page_id = 8;
    let mut kids = String::from("[");
    for index in 0..page_count {
        if index > 0 {
            kids.push(' ');
        }
        kids.push_str(&format!("{} 0 R", first_page_id + index * 2));
    }
    kids.push(']');

    let mut widths = String::from("[");
    for (glyph, _) in &used {
        widths.push_str(&format!(" {glyph} [{}]", font.width(*glyph)));
    }
    widths.push_str(" ]");
    let bbox = font.bbox();
    let font_bytes = font.bytes();

    let mut parts = vec![
        PdfPart::Dict("<< /Type /Catalog /Pages 2 0 R >>".to_string()),
        PdfPart::Dict(format!(
            "<< /Type /Pages /Kids {kids} /Count {page_count} >>"
        )),
        PdfPart::Dict(
            "<< /Type /Font /Subtype /Type0 /BaseFont /NotoSans-Identity-H /Encoding /Identity-H /DescendantFonts [4 0 R] /ToUnicode 7 0 R >>"
                .to_string(),
        ),
        PdfPart::Dict(format!(
            "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /NotoSans /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> /FontDescriptor 5 0 R /CIDToGIDMap /Identity /DW 500 /W {widths} >>"
        )),
        PdfPart::Dict(format!(
            "<< /Type /FontDescriptor /FontName /NotoSans /Flags 32 /FontBBox [{} {} {} {}] /ItalicAngle 0 /Ascent {} /Descent {} /CapHeight {} /StemV 80 /FontFile2 6 0 R >>",
            bbox[0], bbox[1], bbox[2], bbox[3], font.ascent(), font.descent(), font.ascent()
        )),
        PdfPart::Stream {
            extra: format!(" /Length1 {}", font_bytes.len()),
            bytes: font_bytes.to_vec(),
        },
        PdfPart::Stream {
            extra: String::new(),
            bytes: to_unicode_cmap(&used).into_bytes(),
        },
    ];
    for (index, stream) in streams.iter().enumerate() {
        let content_id = first_page_id + index * 2 + 1;
        parts.push(PdfPart::Dict(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {PDF_PAGE_WIDTH} 792] /Contents {content_id} 0 R /Resources << /Font << /F1 3 0 R >> >> >>"
        )));
        parts.push(PdfPart::Stream {
            extra: String::new(),
            bytes: stream.as_bytes().to_vec(),
        });
    }
    write_pdf(&parts)
}

fn pdf_glyph_show(
    font: &crate::pdf_font::EmbeddedFont,
    line: &str,
    used: &mut BTreeMap<u16, u32>,
) -> String {
    let mut hex = String::from("<");
    for character in line.chars() {
        let Some((glyph, codepoint)) = pdf_glyph(font, character) else {
            continue;
        };
        used.entry(glyph).or_insert(codepoint);
        hex.push_str(&format!("{glyph:04X}"));
    }
    hex.push_str("> Tj\n");
    hex
}

fn to_unicode_cmap(used: &BTreeMap<u16, u32>) -> String {
    let mut cmap = String::from(
        "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n/CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n",
    );
    let pairs: Vec<(u16, u32)> = used.iter().map(|(glyph, code)| (*glyph, *code)).collect();
    for chunk in pairs.chunks(100) {
        cmap.push_str(&format!("{} beginbfchar\n", chunk.len()));
        for (glyph, codepoint) in chunk {
            cmap.push_str(&format!("<{glyph:04X}> <{}>\n", utf16_hex(*codepoint)));
        }
        cmap.push_str("endbfchar\n");
    }
    cmap.push_str("endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n");
    cmap
}

fn utf16_hex(codepoint: u32) -> String {
    if codepoint <= 0xFFFF {
        return format!("{codepoint:04X}");
    }
    let value = codepoint - 0x10000;
    let high = 0xD800 + ((value >> 10) & 0x3FF);
    let low = 0xDC00 + (value & 0x3FF);
    format!("{high:04X}{low:04X}")
}

fn write_pdf(parts: &[PdfPart]) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");
    let mut offsets = Vec::with_capacity(parts.len());
    for (index, part) in parts.iter().enumerate() {
        offsets.push(buf.len());
        buf.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
        match part {
            PdfPart::Dict(text) => {
                buf.extend_from_slice(text.as_bytes());
                buf.extend_from_slice(b"\n");
            }
            PdfPart::Stream { extra, bytes } => {
                let header = format!("<< /Length {}{extra} >>\nstream\n", bytes.len());
                buf.extend_from_slice(header.as_bytes());
                buf.extend_from_slice(bytes);
                buf.extend_from_slice(b"\nendstream\n");
            }
        }
        buf.extend_from_slice(b"endobj\n");
    }
    let xref_at = buf.len();
    let size = parts.len() + 1;
    let mut xref = format!("xref\n0 {size}\n0000000000 65535 f \n");
    for offset in offsets {
        xref.push_str(&format!("{offset:010} 00000 n \n"));
    }
    xref.push_str(&format!(
        "trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref_at}\n%%EOF\n"
    ));
    buf.extend_from_slice(xref.as_bytes());
    buf
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checksum::ChecksumAlgorithm;
    use crate::copy_engine::{
        FailedFile, RenamedFile, SkippedFile, VerificationMode, VerifiedFile,
    };

    fn sample_entry(job_id: &str, source: &str, destination: &str) -> TransferLogEntry {
        TransferLogEntry {
            job_id: job_id.to_string(),
            source_name: format!("{job_id}-Cam"),
            source: source.to_string(),
            destination: destination.to_string(),
            verification_mode: VerificationMode::SourceAndDestination,
            checksum_algorithm: ChecksumAlgorithm::Xxh64,
            started_at: "2026-07-04T20:00:00Z".to_string(),
            finished_at: "2026-07-04T20:05:00Z".to_string(),
            files_copied: 2,
            bytes_copied: 2_000_000,
            failed_files: Vec::new(),
            verified_files: vec![VerifiedFile {
                path: "C0001.MP4".to_string(),
                checksum: "abc".to_string(),
                algorithm: ChecksumAlgorithm::Xxh64,
                legacy_checksum: None,
                legacy_algorithm: None,
            }],
            skipped_files: Vec::new(),
            renamed_files: Vec::new(),
            deleted_source_files: Vec::new(),
            move_delete_failed: Vec::new(),
            broken_media_files: Vec::new(),
            missing_files: Vec::new(),
            mhl_path: None,
            cancelled: false,
        }
    }

    fn default_request() -> ReportRequest {
        ReportRequest {
            job_ids: vec!["job-1".to_string()],
            title: String::new(),
            notes: String::new(),
            logo_data_url: None,
            include_thumbnails: false,
            format: ReportFormat::Html,
        }
    }

    #[test]
    fn summary_aggregates_across_multiple_entries() {
        let entries = vec![
            sample_entry("job-1", "G:\\", "D:\\Offload1"),
            sample_entry("job-2", "G:\\", "D:\\Offload2"),
        ];
        let summary = summarize(&entries);
        assert_eq!(summary.sources, 1, "same source path counted once");
        assert_eq!(summary.destinations, 2);
        assert_eq!(summary.clips, 4);
        assert_eq!(summary.bytes, 4_000_000);
        assert_eq!(summary.failed, 0);
    }

    #[test]
    fn blank_title_falls_back_to_a_default() {
        let entries = vec![sample_entry("job-1", "G:\\", "D:\\Offload")];
        let html = generate_report_html(&entries, &default_request(), None);
        assert!(html.contains("Transfer Report"));
    }

    #[test]
    fn custom_title_and_notes_are_escaped_and_included() {
        let entries = vec![sample_entry("job-1", "G:\\", "D:\\Offload")];
        let mut request = default_request();
        request.title = "<Wedding> Day 1".to_string();
        request.notes = "Card A & B, all good".to_string();
        let html = generate_report_html(&entries, &request, None);
        assert!(html.contains("&lt;Wedding&gt; Day 1"));
        assert!(html.contains("Card A &amp; B, all good"));
        assert!(!html.contains("<Wedding>"));
    }

    #[test]
    fn failed_files_render_in_both_the_transfer_row_and_the_files_section() {
        let mut entry = sample_entry("job-1", "G:\\", "D:\\Offload");
        entry.failed_files.push(FailedFile {
            path: "C0002.MP4".to_string(),
            message: "I/O error".to_string(),
        });
        let html = generate_report_html(&[entry], &default_request(), None);
        assert!(html.contains("1 failed"));
        assert!(html.contains("C0002.MP4"));
        assert!(html.contains("I/O error"));
    }

    #[test]
    fn a_clean_transfer_has_no_files_section() {
        let entries = vec![sample_entry("job-1", "G:\\", "D:\\Offload")];
        let html = generate_report_html(&entries, &default_request(), None);
        assert!(!html.contains("class=\"files\""));
    }

    #[test]
    fn rejects_non_image_or_attribute_breaking_logo_urls() {
        let entries = [sample_entry("job-1", "G:\\", "D:\\Offload")];
        let mut request = default_request();
        request.logo_data_url = Some("x\" onerror=\"alert(1)".to_string());

        let html = generate_report_html(&entries, &request, None);

        assert!(!html.contains("onerror="));
        assert!(!html.contains("<img class=\"logo\""));
    }

    #[test]
    fn renamed_and_skipped_files_are_listed_in_the_files_section() {
        let mut entry = sample_entry("job-1", "G:\\", "D:\\Offload");
        entry.skipped_files.push(SkippedFile {
            path: "C0003.MP4".to_string(),
        });
        entry.renamed_files.push(RenamedFile {
            original_path: "C0004.MP4".to_string(),
            renamed_to: "C0004_1.MP4".to_string(),
        });
        let html = generate_report_html(&[entry], &default_request(), None);
        assert!(html.contains("class=\"files\""));
        assert!(html.contains("C0003.MP4"));
        assert!(html.contains("C0004.MP4"));
        assert!(html.contains("C0004_1.MP4"));
    }

    #[test]
    fn moved_files_render_a_badge_but_no_files_section_entry() {
        let mut entry = sample_entry("job-1", "G:\\", "D:\\Offload");
        entry.deleted_source_files = vec!["C0001.MP4".to_string()];
        let html = generate_report_html(&[entry], &default_request(), None);
        assert!(html.contains("1 moved"));
        // A successful move isn't a problem worth its own Files-section row --
        // only a failure to delete is.
        assert!(!html.contains("class=\"files\""));
    }

    #[test]
    fn a_move_delete_failure_renders_in_both_the_transfer_row_and_the_files_section() {
        let mut entry = sample_entry("job-1", "G:\\", "D:\\Offload");
        entry.move_delete_failed.push(FailedFile {
            path: "C0005.MP4".to_string(),
            message: "access denied".to_string(),
        });
        let html = generate_report_html(&[entry], &default_request(), None);
        assert!(html.contains("1 move-delete failed"));
        assert!(html.contains("class=\"files\""));
        assert!(html.contains("C0005.MP4"));
        assert!(html.contains("access denied"));
    }

    #[test]
    fn missing_files_render_in_both_the_transfer_row_and_the_files_section() {
        let mut entry = sample_entry("job-1", "G:\\", "D:\\Offload");
        entry.missing_files.push("C0006.MP4".to_string());
        let html = generate_report_html(&[entry], &default_request(), None);
        assert!(html.contains("1 missing"));
        assert!(html.contains("class=\"files\""));
        assert!(html.contains("C0006.MP4"));
    }

    #[test]
    fn clips_section_is_absent_without_a_cache_dir_even_if_requested() {
        let entries = vec![sample_entry("job-1", "G:\\", "D:\\Offload")];
        let mut request = default_request();
        request.include_thumbnails = true;
        let html = generate_report_html(&entries, &request, None);
        assert!(!html.contains("class=\"clips\""));
    }

    #[test]
    fn clip_refs_deduplicates_the_same_destination_path() {
        let mut a = sample_entry("job-1", "G:\\", "D:\\Offload");
        let mut b = sample_entry("job-2", "G:\\", "D:\\Offload");
        a.verified_files = vec![VerifiedFile {
            path: "C0001.MP4".to_string(),
            checksum: "x".to_string(),
            algorithm: ChecksumAlgorithm::Xxh64,
            legacy_checksum: None,
            legacy_algorithm: None,
        }];
        b.verified_files = a.verified_files.clone();
        let entries = [a, b];
        let refs = clip_refs(&entries);
        assert_eq!(
            refs.len(),
            1,
            "same destination+path across two logs should only produce one clip"
        );
    }

    #[test]
    fn format_defaults_to_html_when_the_field_is_absent() {
        let raw = r#"{"jobIds":["job-1"],"title":"","notes":"","logoDataUrl":null,"includeThumbnails":false}"#;
        let request: ReportRequest = serde_json::from_str(raw).unwrap();
        assert_eq!(request.format, ReportFormat::Html);
    }

    #[test]
    fn csv_starts_with_a_bom_and_lists_the_verified_file() {
        let csv = generate_report_csv(&[sample_entry("job-1", "G:\\", "D:\\Offload")]);
        assert!(csv.starts_with('\u{feff}'));
        assert!(csv.contains("relative_path"));
        assert!(csv.contains("C0001.MP4"));
        assert!(csv.contains("Verified"));
        assert!(csv.contains("xxhash64"));
    }

    #[test]
    fn csv_does_not_let_a_file_name_run_as_a_formula() {
        assert_eq!(csv_cell("=HYPERLINK(\"x\")"), "\"'=HYPERLINK(\"\"x\"\")\"");
        assert_eq!(csv_cell("C0001.MP4"), "C0001.MP4");
    }

    #[test]
    fn csv_quotes_a_comma_or_quote_in_a_failure_message() {
        let mut entry = sample_entry("job-1", "G:\\", "D:\\Offload");
        entry.failed_files.push(FailedFile {
            path: "C0002.MP4".to_string(),
            message: "disk full, say \"retry\"".to_string(),
        });
        let csv = generate_report_csv(&[entry]);
        assert!(csv.contains("\"disk full, say \"\"retry\"\"\""));
    }

    fn all_text_reports(entry: &TransferLogEntry) -> [String; 4] {
        let entries = std::slice::from_ref(entry);
        let request = default_request();
        [
            generate_report_html(entries, &request, None),
            generate_report_csv(entries),
            generate_report_json(entries, &request),
            pdf_text_lines(entries, &request).join("\n"),
        ]
    }

    #[test]
    fn a_stopped_transfer_never_reads_as_a_complete_one() {
        let mut entry = sample_entry("job-1", "G:\\", "D:\\Offload");
        entry.cancelled = true;
        let [html, csv, json, pdf] = all_text_reports(&entry);
        assert!(html.contains("Stopped, incomplete"));
        assert!(!html.contains("<span class=\"muted\">None</span>"));
        assert!(csv.contains(",,Cancelled,"));
        assert!(json.contains("\"Cancelled\""));
        assert!(pdf.contains("STOPPED"));
        assert!(pdf.contains("Stopped transfers: 1"));
    }

    #[test]
    fn a_size_only_transfer_still_reports_what_it_copied() {
        let mut entry = sample_entry("job-1", "G:\\", "D:\\Offload");
        entry.verification_mode = VerificationMode::Transfer;
        entry.verified_files.clear();
        entry.files_copied = 501;
        entry.skipped_files.push(SkippedFile {
            path: "C0003.MP4".to_string(),
        });
        let [_, csv, json, pdf] = all_text_reports(&entry);
        assert!(csv.contains("\"501 file(s) copied, 1.91 MB, Size check only\""));
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["transfers"][0]["files_copied"], 501);
        assert_eq!(value["transfers"][0]["verification"], "Size check only");
        assert!(pdf.contains("501 file(s), 1.91 MB, Size check only"));
    }

    #[test]
    fn every_kind_of_problem_is_counted_and_listed() {
        let mut entry = sample_entry("job-1", "G:\\", "D:\\Offload");
        entry.missing_files.push("MISSING.MP4".to_string());
        entry.broken_media_files.push("EMPTY.MP4".to_string());
        entry.move_delete_failed.push(FailedFile {
            path: "LOCKED.MP4".to_string(),
            message: "access denied".to_string(),
        });
        for report in all_text_reports(&entry) {
            for name in ["MISSING.MP4", "EMPTY.MP4", "LOCKED.MP4"] {
                assert!(report.contains(name), "{name} is absent from {report}");
            }
        }
        let summary = summarize(&[entry.clone(), entry]);
        assert_eq!(
            summary.problems().map(|(_, count)| count),
            [0, 2, 2, 1, 0],
            "0-byte clips belong to the card, not to each destination"
        );
    }

    #[test]
    fn the_pdf_says_how_many_problems_it_left_out() {
        let mut entry = sample_entry("job-1", "G:\\", "D:\\Offload");
        entry.missing_files = (0..15).map(|n| format!("C{n:04}.MP4")).collect();
        let text = pdf_text_lines(&[entry], &default_request()).join("\n");
        assert!(text.contains("C0011.MP4") && !text.contains("C0012.MP4"));
        assert!(text.contains("... and 3 more"));
    }

    #[test]
    fn pdf_lines_stay_inside_the_page() {
        let mut request = default_request();
        request.title = "WWWWWWWWWW".repeat(12);
        let mut entry = sample_entry("job-1", "G:\\", "D:\\Offload");
        entry
            .missing_files
            .push("DAY_01/CAMERA_A/".repeat(12) + "C0001.MP4");

        let font = noto_sans();
        let lines = pdf_text_lines(&[entry], &request);
        for line in &lines {
            let width: i32 = line
                .chars()
                .map(|c| font.width(font.glyph_id(c as u32)))
                .sum();
            assert!(width * 11 / 1000 <= 612 - 2 * 48, "too wide: {line}");
        }
        assert!(lines.concat().contains(&request.title));
        assert!(lines.concat().contains("C0001.MP4"));
    }

    #[test]
    fn parallel_destinations_do_not_multiply_the_card_or_the_time() {
        let first = sample_entry("job-1", "G:\\", "D:\\Offload");
        let second = sample_entry("job-1", "G:\\", "E:\\Offload");
        let mut later_card = sample_entry("job-1", "G:\\", "D:\\Offload");
        later_card.started_at = "2026-07-04T21:00:00Z".to_string();
        later_card.finished_at = "2026-07-04T21:01:00Z".to_string();

        let json = generate_report_json(&[later_card, first, second], &default_request());
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["summary"]["elapsed_seconds"], 360.0);
        assert_eq!(value["sources"][0]["total_files"], 4);
        assert_eq!(value["sources"][0]["total_bytes"], 4_000_000);
    }

    #[test]
    fn json_matches_the_researched_transfer_log_shape() {
        let mut request = default_request();
        request.notes = "Backup to SSD".to_string();
        let json = generate_report_json(&[sample_entry("job-1", "G:\\", "D:\\Offload")], &request);
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["project"]["title"], "Transfer Report");
        assert_eq!(value["project"]["notes"], "Backup to SSD");
        assert_eq!(value["project"]["operator"], "");
        assert_eq!(value["sources"][0]["name"], "job-1-Cam");
        assert_eq!(value["sources"][0]["path"], "G:\\");
        assert_eq!(value["sources"][0]["total_files"], 2);
        assert_eq!(value["destinations"][0]["path"], "D:\\Offload");
        assert_eq!(value["files"][0]["relative_path"], "C0001.MP4");
        assert_eq!(value["files"][0]["status"], "Verified");
        assert_eq!(value["files"][0]["hashes"]["xxhash64"], "abc");
        assert_eq!(value["files"][0]["bytes"], 0);
        assert!(value["files"][0]["modified_date"].is_null());
        assert_eq!(value["summary"]["status"], "CompletedWithoutErrors");
        assert!(value["summary"]["elapsed_seconds"].as_f64().unwrap() > 0.0);
    }

    #[test]
    fn pdf_is_a_document_and_keeps_vietnamese_text() {
        let mut request = default_request();
        request.title = "Ngày đơ 1".to_string();
        let pdf = generate_report_pdf(&[sample_entry("job-1", "G:\\", "D:\\Offload")], &request);
        assert!(pdf.starts_with(b"%PDF-1.4"));
        let text = String::from_utf8_lossy(&pdf);
        assert!(text.contains("/FontFile2"));
        assert!(text.contains("/BaseFont /NotoSans"));
        assert!(!text.contains("/BaseFont /Helvetica"));
        assert!(!text.contains("(Ng?y"));
        assert!(text.contains("%%EOF"));
        assert!(pdf_unicode_text(&pdf).contains("Ngày đơ 1"));
    }

    fn pdf_unicode_text(pdf: &[u8]) -> String {
        let cmap_at = find_bytes(pdf, b"/CMapName /Adobe-Identity-UCS").expect("ToUnicode");
        let cmap_end = find_bytes(&pdf[cmap_at..], b"endcmap").expect("endcmap") + cmap_at;
        let cmap = String::from_utf8_lossy(&pdf[cmap_at..cmap_end]);
        let mut glyphs = BTreeMap::new();
        for line in cmap.lines() {
            let line = line.trim();
            let Some(rest) = line.strip_prefix('<') else {
                continue;
            };
            let Some((glyph_hex, remainder)) = rest.split_once("> <") else {
                continue;
            };
            let Some(unicode_hex) = remainder.strip_suffix('>') else {
                continue;
            };
            let Ok(glyph) = u16::from_str_radix(glyph_hex, 16) else {
                continue;
            };
            glyphs.insert(glyph, decode_utf16_hex(unicode_hex));
        }
        let mut decoded = String::new();
        let mut cursor = 0;
        while let Some(relative) = find_bytes(&pdf[cursor..], b"14 TL\n") {
            let start = cursor + relative + b"14 TL\n".len();
            let Some(end_relative) = find_bytes(&pdf[start..], b"ET\n") else {
                break;
            };
            let content = String::from_utf8_lossy(&pdf[start..start + end_relative]);
            let mut rest = content.as_ref();
            while let Some(open) = rest.find('<') {
                rest = &rest[open + 1..];
                let Some(close) = rest.find('>') else { break };
                let hex = &rest[..close];
                rest = &rest[close + 1..];
                if !rest.trim_start().starts_with("Tj") || hex.len() % 4 != 0 {
                    continue;
                }
                for chunk in hex.as_bytes().chunks(4) {
                    let Ok(chunk) = std::str::from_utf8(chunk) else {
                        continue;
                    };
                    let Ok(glyph) = u16::from_str_radix(chunk, 16) else {
                        continue;
                    };
                    if let Some(text) = glyphs.get(&glyph) {
                        decoded.push_str(text);
                    }
                }
            }
            cursor = start + end_relative;
        }
        decoded
    }

    fn decode_utf16_hex(hex: &str) -> String {
        let mut units = Vec::new();
        let bytes = hex.as_bytes();
        let mut index = 0;
        while index + 4 <= bytes.len() {
            let Ok(unit) = u16::from_str_radix(&hex[index..index + 4], 16) else {
                break;
            };
            units.push(unit);
            index += 4;
        }
        String::from_utf16(&units).unwrap_or_default()
    }

    fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }
}
