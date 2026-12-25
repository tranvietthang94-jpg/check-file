use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;

/// Writes a complete file through a same-directory temporary path, flushes it
/// to the storage device, then renames it into place. Readers therefore see
/// either the previous complete file or the new complete file, never a
/// partially-written JSON/XML document.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_through_temp(path, bytes, replace_file)
}

/// Like [`write_atomic`], but fails with `AlreadyExists` instead of replacing
/// a file that is already there.
pub fn write_atomic_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_through_temp(path, bytes, rename_no_replace)
}

fn write_through_temp(
    path: &Path,
    bytes: &[u8],
    place: fn(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    let file_name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    // Unique per call: two jobs writing the same name must not share one
    // temporary file.
    let mut temp_name = file_name.to_os_string();
    temp_name.push(format!(".{}.tmp", uuid::Uuid::new_v4()));
    let temp_path = path.with_file_name(temp_name);

    let result = (|| {
        let mut file = File::create(&temp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        place(&temp_path, path)
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

/// Renames `source` over `destination`, replacing it if it exists.
pub fn replace_file(source: &Path, destination: &Path) -> io::Result<()> {
    #[cfg(windows)]
    return move_file(source, destination, true);
    #[cfg(not(windows))]
    {
        fs::rename(source, destination)?;
        sync_parent(destination);
        Ok(())
    }
}

/// Renames `source` to `destination`, failing with `AlreadyExists` if that
/// name is taken. `fs::rename` silently replaces on every platform, so two
/// jobs that both saw a free name would overwrite each other's footage.
pub fn rename_no_replace(source: &Path, destination: &Path) -> io::Result<()> {
    #[cfg(windows)]
    return move_file(source, destination, false);
    #[cfg(not(windows))]
    {
        rename_exclusive(source, destination)?;
        sync_parent(destination);
        Ok(())
    }
}

#[cfg(windows)]
fn move_file(source: &Path, destination: &Path, replace: bool) -> io::Result<()> {
    #[link(name = "Kernel32")]
    extern "system" {
        fn MoveFileExW(existing: *const u16, new_name: *const u16, flags: u32) -> i32;
    }

    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    let source = verbatim_wide(source)?;
    let destination = verbatim_wide(destination)?;
    let flags = MOVEFILE_WRITE_THROUGH | if replace { MOVEFILE_REPLACE_EXISTING } else { 0 };
    // SAFETY: both buffers are NUL-terminated UTF-16 and outlive the call.
    let ok = unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), flags) };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// NUL-terminated `\\?\` form of `path`. `std::fs` adds this prefix itself; a
/// direct Win32 call without it fails for paths of about 260 characters.
#[cfg(windows)]
fn verbatim_wide(path: &Path) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;

    let absolute: Vec<u16> = std::path::absolute(path)?
        .as_os_str()
        .encode_wide()
        .collect();
    let wide = |text: &str| text.encode_utf16().collect::<Vec<u16>>();
    let mut result = if absolute.starts_with(&wide(r"\\?\")) || absolute.starts_with(&wide(r"\\.\")) {
        absolute
    } else if absolute.starts_with(&wide(r"\\")) {
        [wide(r"\\?\UNC\"), absolute[2..].to_vec()].concat()
    } else {
        [wide(r"\\?\"), absolute].concat()
    };
    result.push(0);
    Ok(result)
}

#[cfg(target_os = "macos")]
fn rename_exclusive(source: &Path, destination: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::raw::{c_char, c_int, c_uint};
    use std::os::unix::ffi::OsStrExt;

    extern "C" {
        fn renamex_np(from: *const c_char, to: *const c_char, flags: c_uint) -> c_int;
    }
    const RENAME_EXCL: c_uint = 0x4;
    const ENOTSUP: i32 = 45;
    const EINVAL: i32 = 22;

    let from = CString::new(source.as_os_str().as_bytes())?;
    let to = CString::new(destination.as_os_str().as_bytes())?;
    // SAFETY: both strings are NUL-terminated and outlive the call.
    if unsafe { renamex_np(from.as_ptr(), to.as_ptr(), RENAME_EXCL) } == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        // Not every volume format supports the exclusive flag.
        Some(ENOTSUP) | Some(EINVAL) => rename_onto_placeholder(source, destination),
        _ => Err(error),
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn rename_exclusive(source: &Path, destination: &Path) -> io::Result<()> {
    rename_onto_placeholder(source, destination)
}

/// Claims the name with an exclusively created empty file, then renames over
/// that file, so only one job can ever own the name.
#[cfg(unix)]
fn rename_onto_placeholder(source: &Path, destination: &Path) -> io::Result<()> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)?;
    fs::rename(source, destination).inspect_err(|_| {
        let _ = fs::remove_file(destination);
    })
}

/// Makes a rename survive a power cut. Best effort: some network and FAT
/// volumes refuse to sync a directory.
#[cfg(not(windows))]
fn sync_parent(path: &Path) {
    if let Some(parent) = path.parent() {
        let _ = File::open(parent).and_then(|dir| dir.sync_all());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_replacement_keeps_the_previous_complete_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record.json");
        fs::write(&path, b"old complete data").unwrap();
        let missing = dir.path().join("missing.tmp");

        assert!(replace_file(&missing, &path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"old complete data");
    }

    #[test]
    fn replaces_existing_content_and_removes_the_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record.json");
        fs::write(&path, b"old").unwrap();

        write_atomic(&path, b"new complete data").unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"new complete data");
        assert!(!dir.path().join("record.json.tmp").exists());
    }

    #[test]
    fn rename_no_replace_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("a"), dir.path().join("b"));
        fs::write(&from, b"new").unwrap();
        fs::write(&to, b"existing").unwrap();

        let error = rename_no_replace(&from, &to).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&to).unwrap(), b"existing");
        assert_eq!(fs::read(&from).unwrap(), b"new");

        fs::remove_file(&to).unwrap();
        rename_no_replace(&from, &to).unwrap();
        assert_eq!(fs::read(&to).unwrap(), b"new");
        assert!(!from.exists());
    }

    #[test]
    fn write_atomic_new_keeps_the_existing_file_and_leaves_no_temporary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record.mhl");
        write_atomic_new(&path, b"first").unwrap();
        assert_eq!(
            write_atomic_new(&path, b"second").unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&path).unwrap(), b"first");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn writes_below_a_path_longer_than_260_characters() {
        let dir = tempfile::tempdir().unwrap();
        let mut deep = dir.path().to_path_buf();
        while deep.as_os_str().len() < 300 {
            deep.push("a-long-folder-name-from-a-camera-card");
        }
        fs::create_dir_all(&deep).unwrap();
        write_atomic(&deep.join("clip.mhl"), b"data").unwrap();
        assert_eq!(fs::read(deep.join("clip.mhl")).unwrap(), b"data");
    }
}
