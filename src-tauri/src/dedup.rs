use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// FAT32/exFAT (common on camera cards) store modified time with coarse
/// granularity (commonly ~2s), while NTFS uses 100ns -- comparing
/// `SystemTime` for exact equality would treat a genuinely identical file
/// as different after crossing filesystems. Treat mtimes within this
/// window as the same moment.
const MTIME_TOLERANCE: Duration = Duration::from_secs(2);

pub enum DuplicateAction {
    /// No existing file at the destination path -- copy normally.
    Copy,
    /// This file (same name, size, and modified time) was already offloaded
    /// to this path; don't copy it again.
    Skip(PathBuf),
    /// A file exists with the same name but different size/time -- a
    /// different file that happens to share a name (e.g. two cards that
    /// both start clip numbering at C0001). Copy to this new path instead.
    Rename(PathBuf),
}

pub(crate) fn mtimes_close(a: SystemTime, b: SystemTime) -> bool {
    let diff = a.duration_since(b).or_else(|_| b.duration_since(a));
    matches!(diff, Ok(d) if d <= MTIME_TOLERANCE)
}

/// Decides what to do about a source file that would land at `dest_path`.
/// `skip_modification_check` drops modified-time out of the comparison
/// entirely (name + size only) -- for workflows where an intermediate copy
/// step or a coarse filesystem means a genuinely-identical file's timestamp
/// can't be trusted to still match.
///
/// Every `name 2.ext`, `name 3.ext`, ... is checked too: a file an earlier run
/// had to rename must be recognised there, not copied again under yet another
/// number. `is_same` has the final say on a cheap match (Source & Destination
/// mode compares checksums there).
pub fn resolve_duplicate(
    dest_path: &Path,
    source_size: u64,
    source_modified: SystemTime,
    skip_modification_check: bool,
    mut is_same: impl FnMut(&Path) -> io::Result<bool>,
) -> io::Result<DuplicateAction> {
    let mut candidate = dest_path.to_path_buf();
    let mut counter = 1u32;
    // `try_exists`, not `exists`: a path that cannot be checked is not free.
    while candidate.try_exists()? {
        let meta = fs::metadata(&candidate)?;
        // A numbered name proves less than the file's own name, so its time
        // must always match.
        let modified_matches = (counter == 1 && skip_modification_check)
            || mtimes_close(meta.modified()?, source_modified);
        if meta.is_file()
            && meta.len() == source_size
            && modified_matches
            && is_same(&candidate)?
        {
            return Ok(DuplicateAction::Skip(candidate));
        }
        counter += 1;
        candidate = numbered_name(dest_path, counter);
    }
    Ok(if counter == 1 {
        DuplicateAction::Copy
    } else {
        DuplicateAction::Rename(candidate)
    })
}

/// `name.ext` -> `name <counter>.ext`, in the same folder.
fn numbered_name(path: &Path, counter: u32) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let name = match path.extension() {
        Some(ext) => format!("{stem} {counter}.{}", ext.to_string_lossy()),
        None => format!("{stem} {counter}"),
    };
    path.with_file_name(name)
}

/// Moves a finished file to `target`, or -- if something took that name since
/// it was checked, such as another card copying to the same folder -- to the
/// first free numbered variant of `original`. Never replaces a file. Returns
/// the path actually used.
pub(crate) fn place_without_replacing(
    from: &Path,
    target: &Path,
    original: &Path,
) -> io::Result<PathBuf> {
    let mut target = target.to_path_buf();
    let mut counter = 1u32;
    loop {
        match crate::atomic_file::rename_no_replace(from, &target) {
            Ok(()) => return Ok(target),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                counter += 1;
                target = numbered_name(original, counter);
            }
            Err(err) => return Err(err),
        }
    }
}

/// Key for "has this job already used this destination name": lowercased,
/// since Windows and default macOS volumes are case-insensitive.
pub(crate) fn name_key(relative: &Path) -> String {
    relative.to_string_lossy().to_lowercase()
}

/// Returns `relative`, or its first `name 2.ext`, `name 3.ext`, ... that this
/// job has not used yet, and records the result in `used`.
pub(crate) fn claim_unique_name(relative: PathBuf, used: &mut HashSet<String>) -> PathBuf {
    let mut candidate = relative.clone();
    let mut counter = 2u32;
    while !used.insert(name_key(&candidate)) {
        candidate = numbered_name(&relative, counter);
        counter += 1;
    }
    candidate
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_when_destination_does_not_exist() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("clip.mp4");
        let action = resolve_duplicate(&dest, 1234, SystemTime::now(), false, |_| Ok(true)).unwrap();
        assert!(matches!(action, DuplicateAction::Copy));
    }

    #[test]
    fn skips_when_size_and_mtime_match() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("clip.mp4");
        fs::write(&dest, b"same content").unwrap();
        let meta = fs::metadata(&dest).unwrap();

        let action = resolve_duplicate(&dest, meta.len(), meta.modified().unwrap(), false, |_| Ok(true)).unwrap();
        assert!(matches!(action, DuplicateAction::Skip(_)));
    }

    #[test]
    fn skips_when_mtime_differs_within_fat_rounding_tolerance() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("clip.mp4");
        fs::write(&dest, b"same content").unwrap();
        let meta = fs::metadata(&dest).unwrap();

        let nudged = meta.modified().unwrap() + Duration::from_millis(500);
        let action = resolve_duplicate(&dest, meta.len(), nudged, false, |_| Ok(true)).unwrap();
        assert!(matches!(action, DuplicateAction::Skip(_)));
    }

    #[test]
    fn renames_when_size_differs() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("clip.mp4");
        fs::write(&dest, b"existing content").unwrap();
        let meta = fs::metadata(&dest).unwrap();

        let action =
            resolve_duplicate(&dest, meta.len() + 1, meta.modified().unwrap(), false, |_| Ok(true)).unwrap();
        match action {
            DuplicateAction::Rename(path) => assert_eq!(path, dir.path().join("clip 2.mp4")),
            _ => panic!("expected Rename"),
        }
    }

    #[test]
    fn renames_when_mtime_differs_beyond_tolerance() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("clip.mp4");
        fs::write(&dest, b"existing content").unwrap();
        let meta = fs::metadata(&dest).unwrap();

        let far_off = meta.modified().unwrap() + Duration::from_secs(60);
        let action = resolve_duplicate(&dest, meta.len(), far_off, false, |_| Ok(true)).unwrap();
        assert!(matches!(action, DuplicateAction::Rename(_)));
    }

    #[test]
    fn skip_modification_check_ignores_a_stale_mtime_but_still_catches_a_size_change() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("clip.mp4");
        fs::write(&dest, b"existing content").unwrap();
        let meta = fs::metadata(&dest).unwrap();

        let far_off = meta.modified().unwrap() + Duration::from_secs(3600);
        let action = resolve_duplicate(&dest, meta.len(), far_off, true, |_| Ok(true)).unwrap();
        assert!(
            matches!(action, DuplicateAction::Skip(_)),
            "with the check skipped, a matching name+size must be treated as the same file \
             regardless of how far off its mtime is"
        );

        let action = resolve_duplicate(&dest, meta.len() + 1, far_off, true, |_| Ok(true)).unwrap();
        assert!(
            matches!(action, DuplicateAction::Rename(_)),
            "skipping the modification-date check must not also skip the size comparison"
        );
    }

    #[test]
    fn rename_finds_the_next_free_counter() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("clip.mp4"), b"a").unwrap();
        fs::write(dir.path().join("clip 2.mp4"), b"b").unwrap();

        let action = resolve_duplicate(
            &dir.path().join("clip.mp4"),
            99,
            SystemTime::now(),
            false,
            |_| Ok(true),
        )
        .unwrap();
        match action {
            DuplicateAction::Rename(path) => assert_eq!(path, dir.path().join("clip 3.mp4")),
            _ => panic!("expected Rename"),
        }
    }

    #[test]
    fn a_file_renamed_by_an_earlier_run_is_recognised_under_its_number() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("C0001.MP4");
        fs::write(&dest, b"card A").unwrap();
        let earlier = dir.path().join("C0001 2.MP4");
        fs::write(&earlier, b"card B footage").unwrap();
        let modified = fs::metadata(&earlier).unwrap().modified().unwrap();

        match resolve_duplicate(&dest, 14, modified, false, |_| Ok(true)).unwrap() {
            DuplicateAction::Skip(path) => assert_eq!(path, earlier),
            _ => panic!("expected Skip"),
        }
        // Same size and time but different bytes: not this file.
        match resolve_duplicate(&dest, 14, modified, false, |_| Ok(false)).unwrap() {
            DuplicateAction::Rename(path) => assert_eq!(path, dir.path().join("C0001 3.MP4")),
            _ => panic!("expected Rename"),
        }
    }

    #[test]
    fn placing_a_file_never_replaces_a_name_taken_in_the_meantime() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("README.partial");
        fs::write(&staging, b"mine").unwrap();
        let dest = dir.path().join("README");
        fs::write(&dest, b"theirs").unwrap();

        let placed = place_without_replacing(&staging, &dest, &dest).unwrap();
        assert_eq!(placed, dir.path().join("README 2"));
        assert_eq!(fs::read(&dest).unwrap(), b"theirs");
        assert_eq!(fs::read(&placed).unwrap(), b"mine");
    }
}
