use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Rejects any existing symlink or junction component between `root` and
/// `relative`, so writes cannot escape through filesystem links. Reparse
/// points that are not links (OneDrive and other cloud-synced folders) pass:
/// on Windows `is_symlink()` is true only for symlinks and junctions.
pub fn safe_destination(root: &Path, relative: &Path) -> io::Result<PathBuf> {
    guarded_path(root, relative, "destination")
}

/// Rechecks an already-built destination pathname immediately before a
/// filesystem operation. This narrows pathname races but cannot make separate
/// path validation and mutation atomic on every supported platform.
pub fn revalidate_destination(root: &Path, path: &Path) -> io::Result<()> {
    revalidate_path(root, path, "destination")
}

/// Rechecks an already-scanned source pathname immediately before opening or
/// mutating it. Selected Explorer paths use this after scanning so a swapped
/// link or reparse point fails closed instead of being followed.
pub fn revalidate_source(root: &Path, path: &Path) -> io::Result<()> {
    revalidate_path(root, path, "source")
}

fn revalidate_path(root: &Path, path: &Path, kind: &str) -> io::Result<()> {
    let relative = path.strip_prefix(root).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{kind} path escaped its root"),
        )
    })?;
    guarded_path(root, relative, kind).map(|_| ())
}

fn guarded_path(root: &Path, relative: &Path, kind: &str) -> io::Result<PathBuf> {
    let mut current = root.to_path_buf();
    reject_link(&current, kind)?;
    for component in relative.components() {
        use std::path::Component;
        match component {
            Component::Normal(part) => current.push(part),
            Component::CurDir => continue,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{kind} path must be relative and cannot contain parent segments"),
                ))
            }
        }
        reject_link(&current, kind)?;
    }
    Ok(current)
}

fn reject_link(path: &Path, kind: &str) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if metadata.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "filesystem link is not allowed in {kind} path: {}",
                path.display()
            ),
        ));
    }
    Ok(())
}


/// Links the folder `link` to `target`: a junction on Windows, where a symlink
/// needs a privilege most accounts lack.
#[cfg(test)]
pub(crate) fn link_dir(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap();
        assert!(made.status.success(), "mklink /J failed: {made:?}");
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// A junction is how a Windows folder is redirected without admin rights,
    /// so it must stay rejected now that other reparse points (OneDrive and
    /// similar cloud folders) are let through.
    #[test]
    fn a_junction_in_the_destination_is_still_rejected() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        link_dir(outside.path(), &root.path().join("linked"));

        let error = safe_destination(root.path(), Path::new("linked/clip.mov")).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(safe_destination(root.path(), Path::new("plain/clip.mov")).is_ok());
    }
}
