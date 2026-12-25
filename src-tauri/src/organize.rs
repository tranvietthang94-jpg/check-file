use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, Datelike, Local, NaiveDate, NaiveTime, TimeZone, Timelike};
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

/// Whether a selective-copy filter list keeps only the matches, or keeps
/// everything except the matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SelectiveCopyMode {
    Exclude,
    Include,
}

/// Extension (leading `.`) or partial-filename patterns that decide which
/// files are copied. An empty pattern list always passes everything,
/// regardless of mode, so leaving this unconfigured never blocks a transfer.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectiveCopyFilter {
    pub mode: SelectiveCopyMode,
    pub patterns: Vec<String>,
}

impl Default for SelectiveCopyFilter {
    fn default() -> Self {
        Self {
            mode: SelectiveCopyMode::Exclude,
            patterns: Vec::new(),
        }
    }
}

/// Whether the "shoot date" fed into `{YYYY}{MM}{DD}` etc. tokens tracks the
/// real system clock or a manually pinned date.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DateOverrideMode {
    Automatic,
    Manual,
}

/// Lets a job's shoot date diverge from the computer's real clock -- e.g. to
/// keep offloading "yesterday's" overnight footage without having to change
/// the system date, or to give a whole multi-day festival dump one shoot date.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DateTimeOverride {
    pub mode: DateOverrideMode,
    /// ISO `YYYY-MM-DD` date used verbatim (with the real time-of-day kept)
    /// when `mode` is `Manual`. Ignored in `Automatic` mode. An unparsable or
    /// absent value falls back to the real date rather than failing the
    /// transfer, matching `render_template`'s "degrade, don't error" policy.
    pub manual_date: Option<String>,
    /// Only meaningful in `Automatic` mode: treats times between midnight and
    /// 4am as still belonging to the previous calendar day, so footage from
    /// an overnight shoot keeps a consistent shoot-day date instead of
    /// rolling over right at midnight.
    pub rollover_at_4am: bool,
}

/// Auto-generates a Source's label from a template as it's added, instead of
/// requiring the user to type one -- purely persisted configuration here
/// (mirrors OffShoot's "part of the active Preset" behavior); the actual
/// rendering happens in the frontend alongside the rest of the token engine,
/// since a label is attached to a `disksStore` endpoint, not a transferred
/// file, and never reaches this Rust engine.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoLabelSettings {
    pub enabled: bool,
    /// Renders the label -- typically `{Source Name}` and/or `{Counter}`.
    pub template: String,
    /// First value the per-source counter renders as.
    pub start_counter: u32,
    pub counter_padding: u8,
}

impl Default for AutoLabelSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            template: "{Source Name}_{Counter}".to_string(),
            start_counter: 1,
            counter_padding: 3,
        }
    }
}

impl Default for DateTimeOverride {
    fn default() -> Self {
        Self {
            mode: DateOverrideMode::Automatic,
            manual_date: None,
            rollover_at_4am: false,
        }
    }
}

/// `date` at `time` in the computer's time zone. A daylight-saving change can
/// repeat or skip that time of day; the date matters more, so it falls back to
/// noon rather than losing the date.
fn local_date_time(date: NaiveDate, time: NaiveTime) -> Option<SystemTime> {
    [date.and_time(time), date.and_hms_opt(12, 0, 0)?]
        .iter()
        .find_map(|naive| Local.from_local_datetime(naive).earliest())
        .map(Into::into)
}

/// Resolves the real `now` against a `DateTimeOverride`, producing the
/// timestamp that should feed the plain (non-`File`/`Content`) date tokens.
pub fn effective_job_date(now: SystemTime, date_override: &DateTimeOverride) -> SystemTime {
    let now_local: DateTime<Local> = now.into();

    if date_override.mode == DateOverrideMode::Manual {
        if let Some(date_str) = &date_override.manual_date {
            if let Ok(date) = NaiveDate::parse_from_str(date_str, "%Y-%m-%d") {
                return local_date_time(date, now_local.time()).unwrap_or(now);
            }
        }
        return now;
    }

    if date_override.rollover_at_4am && now_local.hour() < 4 {
        let rolled_date = now_local.date_naive() - chrono::Duration::days(1);
        return local_date_time(rolled_date, now_local.time()).unwrap_or(now);
    }
    now
}

/// Ignores a whole folder (e.g. an empty camera-generated bundle) by name,
/// but only when its total recursive size is at or below `max_size_bytes` --
/// a populated folder that happens to share the name is protected from
/// being silently skipped.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleIgnoreRule {
    pub name: String,
    pub max_size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrganizeSettings {
    /// Renders the destination file name. `None` keeps the original file name
    /// (including extension) untouched.
    pub rename_template: Option<String>,
    /// Renders the destination subfolder path (segments separated by `/`).
    /// `None` preserves the source's original relative directory structure.
    pub folder_template: Option<String>,
    /// Leading-zero width for `{Counter}`. `{File Counter}` always uses 5.
    pub counter_padding: u8,
    pub selective_copy: SelectiveCopyFilter,
    pub bundle_ignore: Option<BundleIgnoreRule>,
    /// When true (the default), source folders that end up with no files to
    /// copy are never created at the destination. When false, they're
    /// mirrored as empty folders -- only meaningful while the original
    /// directory structure is otherwise preserved (no folder template, not flattened).
    pub ignore_empty_folders: bool,
    /// Copies every file directly into the destination root, discarding the
    /// source's directory hierarchy. `folder_template` is ignored while this is on.
    pub flatten: bool,
    /// Extensions (leading `.` optional) excluded when finding the oldest
    /// file date for `{Content *}` tokens, e.g. sidecar XML/metadata files
    /// that would otherwise skew the shoot day.
    pub content_date_excluded_extensions: Vec<String>,
    /// Overrides the shoot date fed into the plain `{YYYY}{MM}{DD}` etc.
    /// tokens. `#[serde(default)]` so presets saved before this field existed
    /// still load, falling back to "follow the system clock".
    #[serde(default)]
    pub date_override: DateTimeOverride,
    /// User-defined custom tokens ("Elements") usable in the rename/folder
    /// templates, on top of the built-in ones. `#[serde(default)]` so
    /// presets saved before this field existed still load.
    #[serde(default)]
    pub elements: Vec<ElementDefinition>,
    /// Auto-generates each new Source's label from a template. `#[serde(default)]`
    /// so presets saved before this field existed still load.
    #[serde(default)]
    pub auto_label: AutoLabelSettings,
    /// When true, Duplicate Detection only compares name + size, ignoring
    /// modified time -- for workflows where an intermediate copy step (e.g.
    /// re-wrapping, or a filesystem with coarse/unreliable mtimes) means a
    /// genuinely-identical file's timestamp can't be trusted to match.
    /// `#[serde(default)]` so presets saved before this field existed still load.
    #[serde(default)]
    pub skip_modification_date_check: bool,
    /// When a 0-byte ("broken") file is found on the source, the job normally
    /// pauses and waits for the user to confirm before copying anything --
    /// when true, it proceeds automatically instead. `#[serde(default)]` so
    /// presets saved before this field existed still load (defaulting to the
    /// safer "ask first" behavior).
    #[serde(default)]
    pub auto_continue_on_broken_media: bool,
    /// Replaces spaces with `_` in the rendered destination path, matching
    /// OffShoot's `ForceUnderscores` (Linux / NAS names).
    #[serde(default)]
    pub force_underscores: bool,
}

impl Default for OrganizeSettings {
    fn default() -> Self {
        Self {
            rename_template: None,
            folder_template: None,
            counter_padding: 3,
            selective_copy: SelectiveCopyFilter::default(),
            bundle_ignore: None,
            ignore_empty_folders: true,
            flatten: false,
            content_date_excluded_extensions: Vec::new(),
            date_override: DateTimeOverride::default(),
            elements: Vec::new(),
            auto_label: AutoLabelSettings::default(),
            skip_modification_date_check: false,
            auto_continue_on_broken_media: false,
            force_underscores: false,
        }
    }
}

/// Filenames that are OS/filesystem housekeeping rather than shoot media
/// (compared case-insensitively, since Windows and exFAT/FAT32 names are
/// case-preserving but not case-sensitive).
const JUNK_FILE_NAMES: &[&str] = &[".ds_store", "thumbs.db", "desktop.ini", ".apdisk"];

/// Directory names whose entire contents are OS/filesystem housekeeping --
/// matched against any path component, not just the top level, since these
/// can appear nested under a source's own subfolders too.
const JUNK_DIR_NAMES: &[&str] = &[
    "system volume information",
    "$recycle.bin",
    ".spotlight-v100",
    ".trashes",
    ".fseventsd",
    ".temporaryitems",
    "__macosx",
];

/// True for OS/filesystem housekeeping entries (Windows' `Thumbs.db` /
/// `System Volume Information`, macOS' `.DS_Store` / Time Machine's local
/// snapshot folders, etc.) that should never be copied as if they were shoot
/// media. Unlike Selective Copy, this isn't user-configurable -- it's always
/// applied, the same way OffShoot itself never surfaces these as a setting.
pub fn is_os_junk_file(relative: &Path) -> bool {
    let is_junk_file_name = relative
        .file_name()
        .map(|n| JUNK_FILE_NAMES.contains(&n.to_string_lossy().to_lowercase().as_str()))
        == Some(true);
    if is_junk_file_name {
        return true;
    }
    relative
        .components()
        .any(|c| JUNK_DIR_NAMES.contains(&c.as_os_str().to_string_lossy().to_lowercase().as_str()))
}

/// A user-defined custom token (e.g. `{Location}`, `{Project}`) with the
/// value to substitute for it in this job's rename/folder templates --
/// OffShoot calls these "Elements". Unlike the built-in tokens, both the
/// name and value are entered by the user rather than derived from the file
/// or job.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ElementDefinition {
    /// Token name without braces, e.g. `"Location"` for `{Location}`.
    pub name: String,
    pub value: String,
}

/// Values available to the token engine while rendering one file's rename
/// and/or folder template.
pub struct TokenContext {
    pub source_name: String,
    pub job_started: SystemTime,
    pub counter: u32,
    pub counter_padding: u8,
    pub file_stem: String,
    pub file_extension: String,
    pub file_modified: SystemTime,
    /// Oldest modified time among the files being organized in this job
    /// (after excluded extensions), used by `{Content *}` tokens. Falls back
    /// to `job_started` when there's nothing to compute it from.
    pub content_oldest: Option<SystemTime>,
    /// User-defined custom tokens for this job. Same for every file.
    pub elements: Vec<ElementDefinition>,
    /// Card/reel id inferred from the clip or folder name (`A001`).
    pub reel: String,
    /// Camera letter inferred from the reel or source label (`A`).
    pub camera: String,
}

/// Pulls a reel id and camera letter out of a camera-card path.
///
/// ARRI / RED style names start with a camera letter and three reel digits
/// (`A001C001`, `B012_C003`, `A001R1AB`). A fourth digit makes it a plain clip
/// number instead (Sony `C0001`). The first such component wins. When
/// the card has no reel folder, the reel falls back to the source label and
/// the camera to that label's leading letter (`A-Cam` -> `A`), or `A`.
pub fn infer_reel_and_camera(relative: &Path, source_name: &str) -> (String, String) {
    let mut reel = None;
    let mut camera = None;
    for component in relative.components() {
        let Component::Normal(raw) = component else {
            continue;
        };
        let name = raw.to_string_lossy();
        let stem = name.split('.').next().unwrap_or(&name);
        if let Some((found_reel, found_camera)) = reel_camera_from_stem(stem) {
            if reel.is_none() {
                reel = Some(found_reel);
            }
            if camera.is_none() {
                camera = Some(found_camera);
            }
        }
    }
    let reel = reel.unwrap_or_else(|| sanitize_token_value(source_name));
    let camera = camera.unwrap_or_else(|| {
        camera_letter_from_label(source_name).unwrap_or_else(|| "A".to_string())
    });
    (reel, camera)
}

fn reel_camera_from_stem(stem: &str) -> Option<(String, String)> {
    let bytes = stem.as_bytes();
    if bytes.len() >= 4
        && bytes[0].is_ascii_alphabetic()
        && bytes[1].is_ascii_digit()
        && bytes[2].is_ascii_digit()
        && bytes[3].is_ascii_digit()
        && !bytes.get(4).is_some_and(u8::is_ascii_digit)
    {
        let camera = (bytes[0] as char).to_ascii_uppercase().to_string();
        let reel = format!(
            "{camera}{}{}{}",
            bytes[1] as char, bytes[2] as char, bytes[3] as char
        );
        return Some((reel, camera));
    }
    None
}

fn camera_letter_from_label(name: &str) -> Option<String> {
    let trimmed = name.trim();
    let mut chars = trimmed.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    match chars.next() {
        None => Some(first.to_ascii_uppercase().to_string()),
        Some(next) if next == '-' || next == ' ' || next == '_' => {
            Some(first.to_ascii_uppercase().to_string())
        }
        Some(_) => None,
    }
}

fn pad(n: u32, width: u8) -> String {
    format!("{n:0width$}", width = width as usize)
}

fn date_tokens(prefix: &str, t: SystemTime) -> Vec<(String, String)> {
    let dt: DateTime<Local> = t.into();
    vec![
        (format!("{{{prefix}YYYY}}"), format!("{:04}", dt.year())),
        (format!("{{{prefix}YY}}"), format!("{:02}", dt.year() % 100)),
        (format!("{{{prefix}MM}}"), format!("{:02}", dt.month())),
        (format!("{{{prefix}DD}}"), format!("{:02}", dt.day())),
        (format!("{{{prefix}hh}}"), format!("{:02}", dt.hour())),
        (format!("{{{prefix}mm}}"), format!("{:02}", dt.minute())),
        (format!("{{{prefix}ss}}"), format!("{:02}", dt.second())),
    ]
}

/// Strips characters a rendered token value could use to break out of its
/// single path component -- a Windows path separator (`/` or `\`) or drive
/// prefix colon (`:`). A value can be a disk's display name like `"C:\"` for an
/// unlabeled drive, a free-typed Element, or a macOS file name containing `\`:
/// without this, `{Source Name}` rendering to
/// `"C:\"` makes the file name itself look like an absolute Windows path,
/// and `Path::join` silently discards everything before an absolute
/// component -- the file lands at the *drive's root* instead of inside the
/// chosen destination folder (caught via a real "Access is denied" trying to
/// write to `C:\`'s root, but a drive that doesn't require elevation would
/// silently misplace the file with no error at all).
fn sanitize_token_value(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect()
}

/// Substitutes every known token in `template` with its rendered value.
/// Unknown `{...}` placeholders are left as-is rather than erroring, so a
/// typo degrades to a visibly wrong (but harmless) file name instead of
/// failing the whole transfer.
pub fn render_template(template: &str, ctx: &TokenContext) -> String {
    let mut tokens: Vec<(String, String)> = vec![
        (
            "{Source Name}".to_string(),
            sanitize_token_value(&ctx.source_name),
        ),
        (
            "{Counter}".to_string(),
            pad(ctx.counter, ctx.counter_padding),
        ),
        (
            "{Filename}".to_string(),
            sanitize_token_value(&ctx.file_stem),
        ),
        ("{File Counter}".to_string(), pad(ctx.counter, 5)),
        (
            "{File Extension}".to_string(),
            sanitize_token_value(&ctx.file_extension),
        ),
        ("{Reel}".to_string(), sanitize_token_value(&ctx.reel)),
        ("{Camera}".to_string(), sanitize_token_value(&ctx.camera)),
        ("{reel}".to_string(), sanitize_token_value(&ctx.reel)),
        ("{camera}".to_string(), sanitize_token_value(&ctx.camera)),
        (
            "{source}".to_string(),
            sanitize_token_value(&ctx.source_name),
        ),
        (
            "{counter}".to_string(),
            pad(ctx.counter, ctx.counter_padding),
        ),
    ];
    let job_local: DateTime<Local> = ctx.job_started.into();
    // The dated form contains the shorter `{date}` prefix, so it has to be
    // replaced first or `{date:YYYY-MM-DD}` becomes `2020-09-13:YYYY-MM-DD`.
    tokens.push((
        "{date:YYYY-MM-DD}".to_string(),
        job_local.format("%Y-%m-%d").to_string(),
    ));
    tokens.push((
        "{date}".to_string(),
        job_local.format("%Y-%m-%d").to_string(),
    ));
    tokens.push(("{year}".to_string(), format!("{:04}", job_local.year())));
    tokens.push(("{month}".to_string(), format!("{:02}", job_local.month())));
    tokens.extend(date_tokens("", ctx.job_started));
    tokens.extend(date_tokens("File ", ctx.file_modified));
    tokens.extend(date_tokens(
        "Content ",
        ctx.content_oldest.unwrap_or(ctx.job_started),
    ));
    for element in &ctx.elements {
        let name = element.name.trim();
        if name.is_empty() {
            continue;
        }
        tokens.push((format!("{{{name}}}"), sanitize_token_value(&element.value)));
    }

    let mut rendered = template.to_string();
    for (token, value) in tokens {
        rendered = rendered.replace(&token, &value);
    }
    rendered
}

/// Turns a rendered template into a relative path that every supported volume
/// can store. `/` and `\` separate folders. In each segment, surrounding
/// whitespace and trailing dots are dropped (Windows strips them only from the
/// last segment, so the folder it creates is not the one the file is written
/// to) and illegal characters become `_` (`:` would open a hidden NTFS stream).
/// Empty segments, which includes `.` and `..`, disappear.
fn clean_template_path(rendered: &str) -> PathBuf {
    rendered
        .split(['/', '\\'])
        .map(|segment| segment.trim().trim_end_matches(['.', ' ']))
        .filter(|segment| !segment.is_empty())
        .map(sanitize_token_value)
        .collect()
}

pub(crate) fn with_underscores(path: PathBuf, settings: &OrganizeSettings) -> PathBuf {
    if settings.force_underscores {
        PathBuf::from(path.to_string_lossy().replace(' ', "_"))
    } else {
        path
    }
}

fn build_file_name(
    ext: &str,
    ctx: &TokenContext,
    template: Option<&str>,
    original_name: &str,
) -> String {
    let Some(template) = template else {
        return original_name.to_string();
    };
    let rendered = render_template(template, ctx);
    // A name with nothing but an extension would be a hidden, unnamed file.
    if rendered.trim().is_empty() {
        return original_name.to_string();
    }
    if ext.is_empty() || template.contains("{File Extension}") {
        rendered
    } else {
        format!("{rendered}.{ext}")
    }
}

/// Renders the final destination path (folder + file name) for one source
/// file, relative to the destination root. Falls back to the original
/// relative path unchanged when no organize options are configured, so this
/// is a no-op by default.
pub fn build_destination_path(
    relative: &Path,
    ctx: &TokenContext,
    settings: &OrganizeSettings,
) -> PathBuf {
    let original_name = relative
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    let mut file_name = PathBuf::from(&original_name);
    if let Some(template) = settings.rename_template.as_deref() {
        let renamed = clean_template_path(&build_file_name(
            &ctx.file_extension,
            ctx,
            Some(template),
            &original_name,
        ));
        if !renamed.as_os_str().is_empty() {
            file_name = renamed;
        }
    }

    let folder = if settings.flatten {
        PathBuf::new()
    } else if let Some(folder_template) = &settings.folder_template {
        clean_template_path(&render_template(folder_template, ctx))
    } else {
        relative
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_default()
    };

    with_underscores(folder.join(file_name), settings)
        .components()
        .filter_map(|component| match component {
            Component::Normal(value) => Some(PathBuf::from(value)),
            Component::CurDir => None,
            Component::ParentDir => Some(PathBuf::from("_")),
            Component::Prefix(_) | Component::RootDir => None,
        })
        .collect()
}

/// Extension match (pattern starts with `.`) or case-insensitive partial
/// filename match otherwise.
fn matches_pattern(relative: &Path, pattern: &str) -> bool {
    let pattern = pattern.trim().to_lowercase();
    if pattern.is_empty() {
        return false;
    }
    let file_name = relative
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_lowercase();

    match pattern.strip_prefix('.') {
        Some(ext) => file_name.ends_with(&format!(".{ext}")),
        None => file_name.contains(&pattern),
    }
}

pub fn passes_selective_filter(relative: &Path, filter: &SelectiveCopyFilter) -> bool {
    if filter.patterns.is_empty() {
        return true;
    }
    let matched = filter.patterns.iter().any(|p| matches_pattern(relative, p));
    match filter.mode {
        SelectiveCopyMode::Exclude => !matched,
        SelectiveCopyMode::Include => matched,
    }
}

fn dir_size(dir: &Path) -> u64 {
    WalkDir::new(dir)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

/// Finds every directory under `source` matching the bundle's name whose
/// total recursive size is at or below the configured threshold. Callers
/// should exclude any file whose path starts with one of these.
pub fn find_ignored_bundle_dirs(source: &Path, rule: &BundleIgnoreRule) -> Vec<PathBuf> {
    let target = rule.name.trim().to_lowercase();
    if target.is_empty() {
        return Vec::new();
    }

    WalkDir::new(source)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_dir())
        .filter(|e| {
            e.file_name()
                .to_str()
                .map(|n| n.to_lowercase() == target)
                .unwrap_or(false)
        })
        .filter(|e| dir_size(e.path()) <= rule.max_size_bytes)
        .map(|e| e.path().to_path_buf())
        .collect()
}

/// Oldest modified time among `files`, skipping any whose extension is in
/// `excluded_extensions` (leading `.` optional, case-insensitive).
pub fn compute_content_oldest_date(
    files: &[(PathBuf, SystemTime)],
    excluded_extensions: &[String],
) -> Option<SystemTime> {
    let excluded: Vec<String> = excluded_extensions
        .iter()
        .map(|e| e.trim_start_matches('.').to_lowercase())
        .collect();

    files
        .iter()
        .filter(|(path, _)| {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_lowercase();
            !excluded.contains(&ext)
        })
        .map(|(_, modified)| *modified)
        .min()
}

/// Creates empty destination directories for every source directory that
/// isn't in `dirs_with_files` -- used to mirror empty folders when
/// `ignore_empty_folders` is disabled. Folders the copy leaves out on purpose
/// (OS housekeeping, ignored bundles) are left out here too. Only meaningful
/// when the destination otherwise mirrors the source's original structure (no
/// folder template, not flattened); callers are responsible for only calling
/// this then. One folder that can't be created doesn't stop the rest; the
/// first such error is returned at the end.
pub fn mirror_empty_source_dirs(
    source: &Path,
    destination: &Path,
    dirs_with_files: &HashSet<PathBuf>,
    organize: &OrganizeSettings,
) -> io::Result<()> {
    let ignored_dirs = organize
        .bundle_ignore
        .as_ref()
        .map(|rule| find_ignored_bundle_dirs(source, rule))
        .unwrap_or_default();
    let mut first_error = None;
    let walker = WalkDir::new(source).into_iter().filter_entry(|entry| {
        let relative = entry
            .path()
            .strip_prefix(source)
            .unwrap_or_else(|_| entry.path());
        !is_os_junk_file(relative) && !ignored_dirs.iter().any(|dir| dir == entry.path())
    });
    for entry in walker.filter_map(|e| e.ok()) {
        if !entry.file_type().is_dir() || entry.path() == source {
            continue;
        }
        let relative = match entry.path().strip_prefix(source) {
            Ok(r) => r.to_path_buf(),
            Err(_) => continue,
        };
        if dirs_with_files.contains(&relative) {
            continue;
        }
        let target = destination.join(with_underscores(relative, organize));
        if let Err(err) = fs::create_dir_all(target) {
            first_error.get_or_insert(err);
        }
    }
    first_error.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::time::Duration;

    fn local_time(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> SystemTime {
        Local.with_ymd_and_hms(y, mo, d, h, mi, s).unwrap().into()
    }

    fn ctx(overrides: impl FnOnce(&mut TokenContext)) -> TokenContext {
        let mut ctx = TokenContext {
            source_name: "A-Cam".to_string(),
            job_started: local_time(2020, 9, 13, 12, 0, 0),
            counter: 1,
            counter_padding: 3,
            file_stem: "C0001".to_string(),
            file_extension: "MP4".to_string(),
            file_modified: local_time(2020, 9, 2, 8, 0, 0),
            content_oldest: None,
            elements: Vec::new(),
            reel: "A001".to_string(),
            camera: "A".to_string(),
        };
        overrides(&mut ctx);
        ctx
    }

    #[test]
    fn default_settings_keep_the_original_relative_path_unchanged() {
        let relative = Path::new("CLIP").join("C0001.MP4");
        let path = build_destination_path(&relative, &ctx(|_| {}), &OrganizeSettings::default());
        assert_eq!(path, relative);
    }

    #[test]
    fn renders_source_name_and_padded_counter() {
        let rendered = render_template("{Source Name}_{Counter}", &ctx(|c| c.counter = 7));
        assert_eq!(rendered, "A-Cam_007");
    }

    #[test]
    fn offshoot_aliases_render_reel_camera_date_and_source() {
        let rendered = render_template("{date}/{source}/{reel}/{camera}/{counter}", &ctx(|_| {}));
        assert_eq!(rendered, "2020-09-13/A-Cam/A001/A/001");
        let dated = render_template("{date:YYYY-MM-DD}/{year}/{month}", &ctx(|_| {}));
        assert_eq!(dated, "2020-09-13/2020/09");
    }

    #[test]
    fn reel_and_camera_come_from_arri_style_names() {
        let (reel, camera) = infer_reel_and_camera(Path::new("B012C003_220101_R1AB.mov"), "Card");
        assert_eq!(reel, "B012");
        assert_eq!(camera, "B");
        let (reel, camera) = infer_reel_and_camera(Path::new("CLIP/no-reel.mov"), "A-Cam");
        assert_eq!(camera, "A");
        assert_eq!(reel, "A-Cam");
    }

    #[test]
    fn a_four_digit_clip_number_is_not_a_reel() {
        for name in ["C0001.MP4", "C0001M01.XML", "P1000001.MP4"] {
            let relative = Path::new("PRIVATE/M4ROOT/CLIP").join(name);
            let (reel, camera) = infer_reel_and_camera(&relative, "B-Cam");
            assert_eq!((reel.as_str(), camera.as_str()), ("B-Cam", "B"), "{name}");
        }
        let (reel, _) = infer_reel_and_camera(Path::new("A001/C0001.MP4"), "Card");
        assert_eq!(reel, "A001");
    }

    #[test]
    fn literal_template_text_is_made_safe_for_a_windows_path() {
        let build = |folder: &str, rename: &str| {
            let settings = OrganizeSettings {
                folder_template: Some(folder.to_string()),
                rename_template: Some(rename.to_string()),
                ..OrganizeSettings::default()
            };
            let context = ctx(|c| {
                c.elements = vec![ElementDefinition {
                    name: "Location".to_string(),
                    value: "Paris ".to_string(),
                }]
            });
            build_destination_path(Path::new("CLIP/C0001.MP4"), &context, &settings)
        };
        let expected = |parts: &[&str]| parts.iter().collect::<PathBuf>();

        assert_eq!(
            build("{date} / {source}/{Location}/Day 1.", "{Filename}"),
            expected(&["2020-09-13", "A-Cam", "Paris", "Day 1", "C0001.MP4"])
        );
        assert_eq!(
            build("Cards", "{Camera}:{Filename}"),
            expected(&["Cards", "A_C0001.MP4"]),
            "a drive prefix must not discard the folder"
        );
        assert_eq!(
            build("Cards", "{hh}:{mm}_{Filename}"),
            expected(&["Cards", "12_00_C0001.MP4"])
        );
        assert_eq!(
            build("Cards/../ . /x", "{Reel}/{Filename}"),
            expected(&["Cards", "x", "A001", "C0001.MP4"])
        );
    }

    #[test]
    fn a_rename_template_that_renders_to_nothing_keeps_the_original_name() {
        let settings = OrganizeSettings {
            rename_template: Some("{Location}".to_string()),
            ..OrganizeSettings::default()
        };
        let unfilled = |c: &mut TokenContext| {
            c.elements = vec![ElementDefinition {
                name: "Location".to_string(),
                value: String::new(),
            }]
        };
        let relative = Path::new("CLIP").join("C0001.MP4");
        assert_eq!(
            build_destination_path(&relative, &ctx(unfilled), &settings),
            relative
        );
    }

    #[test]
    fn names_from_the_source_are_untouched_without_a_template() {
        let relative = Path::new(" CLIP .d").join(" C0001 .MP4");
        assert_eq!(
            build_destination_path(&relative, &ctx(|_| {}), &OrganizeSettings::default()),
            relative
        );
    }

    #[test]
    fn force_underscores_replaces_spaces_in_the_destination_path() {
        let mut settings = OrganizeSettings::default();
        settings.folder_template = Some("{source}".to_string());
        settings.force_underscores = true;
        let path = build_destination_path(
            Path::new("my clip.mov"),
            &ctx(|c| c.source_name = "Day Cam".to_string()),
            &settings,
        );
        assert_eq!(path, PathBuf::from("Day_Cam").join("my_clip.mov"));
    }

    #[test]
    fn an_unlabeled_drive_source_name_is_sanitized_instead_of_breaking_the_path() {
        // An unlabeled Windows drive's display name is literally "C:\" --
        // rendering that raw into a file name used to make `Path::join`
        // treat the result as absolute and discard the destination root.
        let rendered = render_template(
            "{Source Name}_{Counter}",
            &ctx(|c| {
                c.source_name = "C:\\".to_string();
                c.counter = 1;
            }),
        );
        assert!(
            !rendered.contains(':'),
            "rendered {rendered:?} still has a colon"
        );
        assert!(
            !rendered.contains('\\'),
            "rendered {rendered:?} still has a backslash"
        );
    }

    #[test]
    fn build_destination_path_never_escapes_the_destination_via_a_drive_letter_source_name() {
        let relative = Path::new("clip.mp4");
        let settings = OrganizeSettings {
            rename_template: Some("{Source Name}_{Filename}".to_string()),
            ..OrganizeSettings::default()
        };
        let path = build_destination_path(
            relative,
            &ctx(|c| c.source_name = "C:\\".to_string()),
            &settings,
        );
        assert!(
            !path.is_absolute(),
            "path {path:?} escaped to an absolute location"
        );
    }

    #[test]
    fn a_free_typed_element_value_cannot_inject_a_path_separator_either() {
        let rendered = render_template(
            "{Filename}_{Location}",
            &ctx(|c| {
                c.elements = vec![ElementDefinition {
                    name: "Location".to_string(),
                    value: "..\\..\\evil".to_string(),
                }];
            }),
        );
        assert!(
            !rendered.contains('\\'),
            "rendered {rendered:?} still has a backslash"
        );
    }

    #[test]
    fn file_counter_always_uses_five_digits_regardless_of_counter_padding() {
        let rendered = render_template(
            "{File Counter}",
            &ctx(|c| {
                c.counter = 7;
                c.counter_padding = 2;
            }),
        );
        assert_eq!(rendered, "00007");
    }

    #[test]
    fn custom_elements_render_alongside_built_in_tokens() {
        let rendered = render_template(
            "{Source Name}_{Location}_{Project}",
            &ctx(|c| {
                c.elements = vec![
                    ElementDefinition {
                        name: "Location".to_string(),
                        value: "Paris".to_string(),
                    },
                    ElementDefinition {
                        name: "Project".to_string(),
                        value: "Ad Shoot".to_string(),
                    },
                ];
            }),
        );
        assert_eq!(rendered, "A-Cam_Paris_Ad Shoot");
    }

    #[test]
    fn an_unfilled_element_renders_as_an_empty_string() {
        let rendered = render_template(
            "{Filename}-{Location}",
            &ctx(|c| {
                c.elements = vec![ElementDefinition {
                    name: "Location".to_string(),
                    value: String::new(),
                }];
            }),
        );
        assert_eq!(rendered, "C0001-");
    }

    #[test]
    fn an_element_with_a_blank_name_is_ignored() {
        let rendered = render_template(
            "{Filename}",
            &ctx(|c| {
                c.elements = vec![ElementDefinition {
                    name: "   ".to_string(),
                    value: "x".to_string(),
                }];
            }),
        );
        assert_eq!(rendered, "C0001");
    }

    #[test]
    fn job_started_and_file_modified_tokens_render_independently() {
        let rendered = render_template(
            "{YYYY}-{MM}-{DD}_shot-{File YYYY}-{File MM}-{File DD}",
            &ctx(|_| {}),
        );
        assert_eq!(rendered, "2020-09-13_shot-2020-09-02");
    }

    #[test]
    fn rename_template_auto_appends_original_extension() {
        let name = build_file_name(
            "MP4",
            &ctx(|_| {}),
            Some("{Filename}_{Counter}"),
            "C0001.MP4",
        );
        assert_eq!(name, "C0001_001.MP4");
    }

    #[test]
    fn rename_template_does_not_double_append_extension_when_token_used_explicitly() {
        let name = build_file_name(
            "MP4",
            &ctx(|_| {}),
            Some("{Filename}.{File Extension}"),
            "C0001.MP4",
        );
        assert_eq!(name, "C0001.MP4");
    }

    #[test]
    fn literal_parent_segments_cannot_escape_the_destination() {
        let relative = PathBuf::from("C0001.MP4");
        let settings = OrganizeSettings {
            folder_template: Some("../../outside".to_string()),
            ..Default::default()
        };

        let path = build_destination_path(&relative, &ctx(|_| {}), &settings);

        assert!(!path
            .components()
            .any(|component| matches!(component, Component::ParentDir)));
        assert!(!path.is_absolute());
    }

    #[test]
    fn folder_template_sorts_by_file_extension() {
        let relative = Path::new("CLIP").join("C0001.MP4");
        let settings = OrganizeSettings {
            folder_template: Some("{File Extension}".to_string()),
            ..OrganizeSettings::default()
        };
        let path = build_destination_path(&relative, &ctx(|_| {}), &settings);
        assert_eq!(path, Path::new("MP4").join("C0001.MP4"));
    }

    #[test]
    fn folder_template_supports_nested_date_segments() {
        let relative = Path::new("CLIP").join("C0001.MP4");
        let settings = OrganizeSettings {
            folder_template: Some("{File YYYY}/{File MM}/{File DD}".to_string()),
            ..OrganizeSettings::default()
        };
        let path = build_destination_path(&relative, &ctx(|_| {}), &settings);
        assert_eq!(
            path,
            Path::new("2020").join("09").join("02").join("C0001.MP4")
        );
    }

    #[test]
    fn flatten_discards_original_subdirectories() {
        let relative = Path::new("CLIP").join("nested").join("C0001.MP4");
        let settings = OrganizeSettings {
            flatten: true,
            ..OrganizeSettings::default()
        };
        let path = build_destination_path(&relative, &ctx(|_| {}), &settings);
        assert_eq!(path, Path::new("C0001.MP4"));
    }

    #[test]
    fn empty_pattern_list_passes_everything() {
        let filter = SelectiveCopyFilter::default();
        assert!(passes_selective_filter(Path::new("a.xml"), &filter));
    }

    #[test]
    fn exclude_mode_blocks_matching_extension() {
        let filter = SelectiveCopyFilter {
            mode: SelectiveCopyMode::Exclude,
            patterns: vec![".xml".to_string()],
        };
        assert!(!passes_selective_filter(Path::new("clip.XML"), &filter));
        assert!(passes_selective_filter(Path::new("clip.mp4"), &filter));
    }

    #[test]
    fn include_mode_keeps_only_matching_partial_name() {
        let filter = SelectiveCopyFilter {
            mode: SelectiveCopyMode::Include,
            patterns: vec!["proxy".to_string()],
        };
        assert!(passes_selective_filter(
            Path::new("clip_proxy.mov"),
            &filter
        ));
        assert!(!passes_selective_filter(Path::new("clip.mov"), &filter));
    }

    #[test]
    fn bundle_below_threshold_is_ignored_but_populated_one_is_protected() {
        let dir = tempfile::tempdir().unwrap();
        let small_bundle = dir.path().join("PRIVATE");
        fs::create_dir_all(&small_bundle).unwrap();
        fs::write(small_bundle.join("stub.bin"), vec![0u8; 10]).unwrap();

        let populated = dir.path().join("keep").join("PRIVATE");
        fs::create_dir_all(&populated).unwrap();
        fs::write(populated.join("real.mp4"), vec![0u8; 10_000]).unwrap();

        let rule = BundleIgnoreRule {
            name: "PRIVATE".to_string(),
            max_size_bytes: 100,
        };
        let ignored = find_ignored_bundle_dirs(dir.path(), &rule);

        assert!(ignored.contains(&small_bundle));
        assert!(
            !ignored.contains(&populated),
            "a populated bundle must not be silently skipped"
        );
    }

    #[test]
    fn content_oldest_date_excludes_configured_extensions() {
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let newer_sidecar = SystemTime::UNIX_EPOCH + Duration::from_secs(500); // older than `old`, but excluded
        let files = vec![
            (PathBuf::from("clip.mp4"), old),
            (PathBuf::from("clip.xml"), newer_sidecar),
        ];
        let oldest = compute_content_oldest_date(&files, &["xml".to_string()]);
        assert_eq!(oldest, Some(old));
    }

    #[test]
    fn automatic_mode_without_rollover_returns_now_unchanged() {
        let now = local_time(2020, 9, 13, 2, 30, 0);
        let result = effective_job_date(now, &DateTimeOverride::default());
        assert_eq!(result, now);
    }

    #[test]
    fn rollover_pushes_early_morning_times_back_to_the_previous_day() {
        let now = local_time(2020, 9, 13, 2, 30, 0); // 2:30am
        let date_override = DateTimeOverride {
            mode: DateOverrideMode::Automatic,
            manual_date: None,
            rollover_at_4am: true,
        };
        let result = effective_job_date(now, &date_override);
        let dt: DateTime<Local> = result.into();
        assert_eq!((dt.year(), dt.month(), dt.day()), (2020, 9, 12));
        assert_eq!((dt.hour(), dt.minute(), dt.second()), (2, 30, 0));
    }

    #[test]
    fn rollover_leaves_times_at_or_after_4am_on_the_real_day() {
        let now = local_time(2020, 9, 13, 4, 0, 0);
        let date_override = DateTimeOverride {
            mode: DateOverrideMode::Automatic,
            manual_date: None,
            rollover_at_4am: true,
        };
        let result = effective_job_date(now, &date_override);
        assert_eq!(result, now);
    }

    #[test]
    fn manual_mode_pins_the_date_but_keeps_the_real_time_of_day() {
        let now = local_time(2020, 9, 13, 14, 5, 30);
        let date_override = DateTimeOverride {
            mode: DateOverrideMode::Manual,
            manual_date: Some("2019-01-01".to_string()),
            rollover_at_4am: false,
        };
        let result = effective_job_date(now, &date_override);
        let dt: DateTime<Local> = result.into();
        assert_eq!((dt.year(), dt.month(), dt.day()), (2019, 1, 1));
        assert_eq!((dt.hour(), dt.minute(), dt.second()), (14, 5, 30));
    }

    #[test]
    fn manual_mode_with_unparsable_date_falls_back_to_now() {
        let now = local_time(2020, 9, 13, 14, 5, 30);
        let date_override = DateTimeOverride {
            mode: DateOverrideMode::Manual,
            manual_date: Some("not-a-date".to_string()),
            rollover_at_4am: false,
        };
        assert_eq!(effective_job_date(now, &date_override), now);
    }

    #[test]
    fn manual_mode_with_no_date_set_falls_back_to_now() {
        let now = local_time(2020, 9, 13, 14, 5, 30);
        let date_override = DateTimeOverride {
            mode: DateOverrideMode::Manual,
            manual_date: None,
            rollover_at_4am: false,
        };
        assert_eq!(effective_job_date(now, &date_override), now);
    }

    #[test]
    fn mirrors_only_directories_without_copied_files() {
        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        fs::create_dir_all(source.path().join("has_files")).unwrap();
        fs::create_dir_all(source.path().join("empty_dir")).unwrap();

        let mut dirs_with_files = HashSet::new();
        dirs_with_files.insert(PathBuf::from("has_files"));

        mirror_empty_source_dirs(
            source.path(),
            dest.path(),
            &dirs_with_files,
            &OrganizeSettings::default(),
        )
        .unwrap();

        assert!(!dest.path().join("has_files").exists());
        assert!(dest.path().join("empty_dir").exists());
    }

    #[test]
    fn mirrored_folders_follow_the_same_exclusions_as_the_copy() {
        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        for dir in [
            "System Volume Information",
            "$RECYCLE.BIN/S-1-5-21",
            "Bundle/inner",
            "My Card/Empty Dir",
        ] {
            fs::create_dir_all(source.path().join(dir)).unwrap();
        }
        let organize = OrganizeSettings {
            bundle_ignore: Some(BundleIgnoreRule {
                name: "bundle".to_string(),
                max_size_bytes: 10,
            }),
            force_underscores: true,
            ..OrganizeSettings::default()
        };

        mirror_empty_source_dirs(source.path(), dest.path(), &HashSet::new(), &organize).unwrap();

        let created: Vec<_> = fs::read_dir(dest.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(created, ["My_Card"]);
        assert!(dest.path().join("My_Card/Empty_Dir").is_dir());
    }

    #[test]
    fn one_folder_that_cannot_be_mirrored_does_not_stop_the_rest() {
        let source = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        fs::create_dir(source.path().join("a")).unwrap();
        fs::create_dir(source.path().join("b")).unwrap();
        fs::write(dest.path().join("a"), b"a file is in the way").unwrap();

        let result = mirror_empty_source_dirs(
            source.path(),
            dest.path(),
            &HashSet::new(),
            &OrganizeSettings::default(),
        );

        assert!(result.is_err());
        assert!(dest.path().join("b").is_dir());
    }

    #[test]
    fn os_junk_file_names_are_flagged_regardless_of_case() {
        assert!(is_os_junk_file(Path::new(".DS_Store")));
        assert!(is_os_junk_file(Path::new("Thumbs.db")));
        assert!(is_os_junk_file(Path::new("THUMBS.DB")));
        assert!(is_os_junk_file(Path::new("desktop.ini")));
        assert!(is_os_junk_file(Path::new("CLIP/C0001/Thumbs.db")));
    }

    #[test]
    fn files_nested_under_a_junk_directory_are_flagged() {
        assert!(is_os_junk_file(Path::new(
            "System Volume Information/IndexerVolumeGuid"
        )));
        assert!(is_os_junk_file(Path::new("$RECYCLE.BIN/S-1-5-21/file.mp4")));
    }

    #[test]
    fn macosx_zip_artifact_directory_is_flagged() {
        assert!(is_os_junk_file(Path::new("__MACOSX/CLIP/._C0001.MP4")));
        assert!(is_os_junk_file(Path::new("__macosx/._C0001.MP4")));
    }

    #[test]
    fn ordinary_shoot_media_is_never_flagged() {
        assert!(!is_os_junk_file(Path::new("CLIP/C0001.MP4")));
        assert!(!is_os_junk_file(Path::new("A-Cam/desktop_notes.txt")));
    }
}
