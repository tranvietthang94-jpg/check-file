use serde::Serialize;
use std::thread;
use std::time::Duration;
use sysinfo::Disks;
use tauri::{AppHandle, Emitter};

const DISKS_CHANGED_EVENT: &str = "disks-changed";
const POLL_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DiskInfo {
    pub id: String,
    pub name: String,
    pub mount_point: String,
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub is_removable: bool,
    pub file_system: String,
}

pub fn enumerate_disks() -> Vec<DiskInfo> {
    let disks = Disks::new_with_refreshed_list();
    let local = disks
        .list()
        .iter()
        .map(|d| {
            let mount_point = d.mount_point().to_string_lossy().to_string();
            let name = {
                let n = d.name().to_string_lossy().to_string();
                if n.trim().is_empty() {
                    mount_point.clone()
                } else {
                    n
                }
            };
            DiskInfo {
                id: mount_point.clone(),
                name,
                mount_point,
                total_bytes: d.total_space(),
                available_bytes: d.available_space(),
                is_removable: d.is_removable(),
                file_system: d.file_system().to_string_lossy().to_string(),
            }
        })
        .collect::<Vec<_>>();
    // sysinfo lists local volumes only on Windows.
    #[cfg(target_os = "windows")]
    let local = [local, network::mapped_drives()].concat();
    local
}

/// True when `mount_point` is a mapped network drive. Never contacts the
/// server, so it is safe to call for an offline share.
pub fn is_network_drive(mount_point: &str) -> bool {
    #[cfg(target_os = "windows")]
    return windows_volume_root(mount_point)
        .and_then(|root| network::share_of(root.chars().next()?))
        .is_some();
    #[cfg(not(target_os = "windows"))]
    {
        let _ = mount_point;
        false
    }
}

#[cfg(target_os = "windows")]
mod network {
    use super::DiskInfo;
    use std::iter::once;
    use std::ptr;
    use std::sync::{Condvar, Mutex};
    use std::time::{Duration, Instant};

    #[link(name = "kernel32")]
    extern "system" {
        fn GetLogicalDrives() -> u32;
        fn QueryDosDeviceW(device: *const u16, target: *mut u16, max: u32) -> u32;
        fn GetDiskFreeSpaceExW(
            directory: *const u16,
            available_to_caller: *mut u64,
            total: *mut u64,
            free: *mut u64,
        ) -> i32;
        fn GetVolumeInformationW(
            root: *const u16,
            name: *mut u16,
            name_size: u32,
            serial: *mut u32,
            max_component: *mut u32,
            flags: *mut u32,
            file_system: *mut u16,
            file_system_size: u32,
        ) -> i32;
    }

    /// How long a newly mapped share may hold up the disk list. One that has
    /// not answered by then is listed without its capacity.
    const FIRST_ANSWER_WAIT: Duration = Duration::from_millis(500);

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(once(0)).collect()
    }

    /// The share in a mapped letter's device name, e.g.
    /// `\Device\LanmanRedirector\;Z:000000000003e7a1\nas\media` -> `\\nas\media`.
    /// `None` for a local volume.
    fn share_from_device(letter: char, device: &str) -> Option<String> {
        let (_, session_and_share) = device.split_once(&format!("\\;{letter}:"))?;
        let (_, share) = session_and_share.split_once('\\')?;
        Some(format!("\\\\{share}"))
    }

    /// Reads the local device table only, so it returns at once even when the
    /// server is gone (`GetDriveTypeW` gives no such promise).
    pub fn share_of(letter: char) -> Option<String> {
        let mut target = [0u16; 1024];
        let device = wide(&format!("{letter}:"));
        // SAFETY: `device` is NUL-terminated and `target` is writable for the
        // length passed.
        let length =
            unsafe { QueryDosDeviceW(device.as_ptr(), target.as_mut_ptr(), target.len() as u32) };
        if length == 0 {
            return None;
        }
        let end = target.iter().position(|c| *c == 0)?;
        share_from_device(letter, &String::from_utf16_lossy(&target[..end]))
    }

    #[derive(Clone, Default)]
    struct Details {
        total_bytes: u64,
        available_bytes: u64,
        file_system: String,
    }

    /// Asks the server, which can block for a minute when it is offline.
    fn read_details(letter: char) -> Option<Details> {
        let root = wide(&format!("{letter}:\\"));
        let mut details = Details::default();
        let mut file_system = [0u16; 32];
        // SAFETY: `root` is NUL-terminated, every out-pointer is valid for the
        // call, and unused ones may be NULL.
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                root.as_ptr(),
                &mut details.available_bytes,
                &mut details.total_bytes,
                ptr::null_mut(),
            ) != 0
                && GetVolumeInformationW(
                    root.as_ptr(),
                    ptr::null_mut(),
                    0,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    file_system.as_mut_ptr(),
                    file_system.len() as u32,
                ) != 0
        };
        let end = file_system.iter().position(|c| *c == 0)?;
        details.file_system = String::from_utf16_lossy(&file_system[..end]);
        ok.then_some(details)
    }

    struct Share {
        letter: char,
        path: String,
        details: Details,
        mapped_at: Instant,
        answered: bool,
        reading: bool,
    }

    /// The last answer of every mapped share. Each poll lists the shares with
    /// what is known and asks again in the background, one thread per share at
    /// most, so an offline server neither blocks the list nor makes its drive
    /// come and go.
    struct Shares {
        known: Mutex<Vec<Share>>,
        answer: Condvar,
    }

    static SHARES: Shares = Shares::new();

    impl Shares {
        const fn new() -> Self {
            Self {
                known: Mutex::new(Vec::new()),
                answer: Condvar::new(),
            }
        }

        fn list(
            &'static self,
            mapped: Vec<(char, String)>,
            read: fn(char) -> Option<Details>,
        ) -> Vec<DiskInfo> {
            let is_mapped = |share: &Share| {
                mapped
                    .iter()
                    .any(|(letter, path)| *letter == share.letter && *path == share.path)
            };
            let mut known = self.known.lock().unwrap();
            known.retain(is_mapped);
            for (letter, path) in &mapped {
                if !known.iter().any(|share| share.letter == *letter) {
                    known.push(Share {
                        letter: *letter,
                        path: path.clone(),
                        details: Details::default(),
                        mapped_at: Instant::now(),
                        answered: false,
                        reading: false,
                    });
                }
            }
            known.sort_by_key(|share| share.letter);

            for share in known.iter_mut().filter(|share| !share.reading) {
                share.reading = true;
                let (letter, path) = (share.letter, share.path.clone());
                std::thread::spawn(move || {
                    let details = read(letter);
                    let mut known = self.known.lock().unwrap();
                    if let Some(share) = known
                        .iter_mut()
                        .find(|share| share.letter == letter && share.path == path)
                    {
                        share.reading = false;
                        share.answered = true;
                        if let Some(details) = details {
                            share.details = details;
                        }
                    }
                    self.answer.notify_all();
                });
            }

            while let Some(left) = known
                .iter()
                .filter(|share| !share.answered)
                .map(|share| FIRST_ANSWER_WAIT.saturating_sub(share.mapped_at.elapsed()))
                .max()
                .filter(|left| !left.is_zero())
            {
                known = self.answer.wait_timeout(known, left).unwrap().0;
            }

            known
                .iter()
                .filter(|share| is_mapped(share))
                .map(|share| {
                    let mount_point = format!("{}:\\", share.letter);
                    DiskInfo {
                        id: mount_point.clone(),
                        name: share.path.clone(),
                        mount_point,
                        total_bytes: share.details.total_bytes,
                        available_bytes: share.details.available_bytes,
                        // Also keeps Eject, Auto Source and Auto Eject off it.
                        is_removable: false,
                        file_system: share.details.file_system.clone(),
                    }
                })
                .collect()
        }
    }

    pub fn mapped_drives() -> Vec<DiskInfo> {
        // SAFETY: takes no arguments and only reads the drive table.
        let letters = unsafe { GetLogicalDrives() };
        let mapped = ('A'..='Z')
            .enumerate()
            .filter(|(index, _)| letters & (1 << index) != 0)
            .filter_map(|(_, letter)| Some((letter, share_of(letter)?)))
            .collect();
        SHARES.list(mapped, read_details)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn nas(letter: char) -> Vec<(char, String)> {
            vec![(letter, r"\\nas\media".to_string())]
        }

        #[test]
        fn a_mapped_letter_is_told_apart_from_a_local_volume() {
            for device in [
                r"\Device\LanmanRedirector\;Z:000000000003e7a1\nas\media",
                r"\Device\Mup\;LanmanRedirector\;Z:000000000003e7a1\nas\media",
            ] {
                assert_eq!(share_from_device('Z', device).as_deref(), Some(r"\\nas\media"));
            }
            assert_eq!(share_from_device('C', r"\Device\HarddiskVolume3"), None);
            assert!(!super::super::is_network_drive("C:\\"));
        }

        #[test]
        fn a_share_that_answers_is_listed_with_its_capacity_and_is_not_removable() {
            static SHARES: Shares = Shares::new();
            let disks = SHARES.list(nas('Z'), |_| {
                Some(Details {
                    total_bytes: 100,
                    available_bytes: 40,
                    file_system: "NTFS".to_string(),
                })
            });

            assert_eq!(disks.len(), 1);
            assert_eq!(disks[0].mount_point, "Z:\\");
            assert_eq!(disks[0].name, r"\\nas\media");
            assert_eq!((disks[0].total_bytes, disks[0].available_bytes), (100, 40));
            assert!(!disks[0].is_removable);
        }

        #[test]
        fn an_offline_share_stays_listed_without_holding_up_later_polls() {
            static SHARES: Shares = Shares::new();
            fn offline(_: char) -> Option<Details> {
                std::thread::sleep(Duration::from_secs(20));
                None
            }

            let started = Instant::now();
            let first = SHARES.list(nas('Z'), offline);
            assert!(started.elapsed() < Duration::from_secs(5));

            let started = Instant::now();
            for _ in 0..50 {
                assert_eq!(SHARES.list(nas('Z'), offline), first);
            }
            assert!(started.elapsed() < Duration::from_secs(5));
            assert_eq!(first.len(), 1);
        }

        #[test]
        fn a_share_that_goes_offline_keeps_its_last_known_capacity() {
            static SHARES: Shares = Shares::new();
            let online = SHARES.list(nas('Z'), |_| {
                Some(Details {
                    total_bytes: 100,
                    ..Details::default()
                })
            });
            for _ in 0..3 {
                assert_eq!(SHARES.list(nas('Z'), |_| None), online);
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(SHARES.list(Vec::new(), |_| None).is_empty());
        }
    }
}

/// Polls the OS disk list on a background thread and emits `disks-changed`
/// to the frontend whenever the mounted volumes differ from the last poll.
/// Covers newly inserted SD cards / USB drives without a manual refresh.
pub fn start_watcher(app_handle: AppHandle) {
    thread::spawn(move || {
        let mut last = enumerate_disks();
        let _ = app_handle.emit(DISKS_CHANGED_EVENT, &last);
        loop {
            thread::sleep(POLL_INTERVAL);
            let current = enumerate_disks();
            if current != last {
                if app_handle.emit(DISKS_CHANGED_EVENT, &current).is_err() {
                    // Window/app has closed; stop polling.
                    break;
                }
                last = current;
            }
        }
    });
}

/// `C:\Users\...` -> `C:\` -- `GetVolumeInformationW` needs the volume's
/// root path (trailing backslash required), not an arbitrary path under it,
/// but a Source's path can be any folder on the card (the per-endpoint
/// "Folder Path" override). Pulled out of the Windows-only FFI module so
/// it's testable on every platform, same split `eject.rs` uses for its own
/// device-path helper.
fn windows_volume_root(path: &str) -> Option<String> {
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        Some(format!("{}:\\", (bytes[0] as char).to_ascii_uppercase()))
    } else {
        None
    }
}

#[cfg(target_os = "windows")]
mod volume_signature_imp {
    use super::windows_volume_root;
    use std::ffi::OsStr;
    use std::iter::once;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    // Signature verified against Microsoft Learn's fileapi.h reference
    // before use: `BOOL GetVolumeInformationW(LPCWSTR, LPWSTR, DWORD,
    // LPDWORD, LPDWORD, LPDWORD, LPWSTR, DWORD)`, exported from
    // Kernel32.dll. Only the serial number output is needed here, so every
    // other out-parameter is passed as NULL/0, which the docs say is valid
    // ("This parameter can be NULL if ... is not required").
    #[link(name = "kernel32")]
    extern "system" {
        fn GetVolumeInformationW(
            lpRootPathName: *const u16,
            lpVolumeNameBuffer: *mut u16,
            nVolumeNameSize: u32,
            lpVolumeSerialNumber: *mut u32,
            lpMaximumComponentLength: *mut u32,
            lpFileSystemFlags: *mut u32,
            lpFileSystemNameBuffer: *mut u16,
            nFileSystemNameSize: u32,
        ) -> i32;
    }

    fn wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(once(0)).collect()
    }

    /// The OS-assigned volume serial number for whichever disk backs
    /// `path` -- reformatted on every real format/reformat of that volume,
    /// so it changes if a different card ends up mounted at the same drive
    /// letter between a job's original run and a later Resume.
    pub fn volume_signature(path: &str) -> Option<String> {
        let root = windows_volume_root(path)?;
        let wide_root = wide(&root);
        let mut serial: u32 = 0;
        let ok = unsafe {
            GetVolumeInformationW(
                wide_root.as_ptr(),
                ptr::null_mut(),
                0,
                &mut serial,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                0,
            )
        };
        if ok != 0 {
            Some(format!("{serial:08X}"))
        } else {
            None
        }
    }
}

#[cfg(target_os = "macos")]
mod volume_signature_imp {
    use std::process::Command;

    /// Shells out to `diskutil info <path>` and reads the "Volume UUID"
    /// line -- same reasoning as `eject.rs`'s macOS path: a stable,
    /// documented CLI tool chosen over a DiskArbitration/IOKit FFI binding
    /// this project has no way to verify without real Mac hardware.
    pub fn volume_signature(path: &str) -> Option<String> {
        // diskutil only knows volumes, not folders inside them, so the
        // folder is first resolved to the device that holds it.
        let df = Command::new("df").arg("-P").arg(path).output().ok()?;
        if !df.status.success() {
            return None;
        }
        let df_text = String::from_utf8_lossy(&df.stdout);
        let device = df_text.lines().last()?.split_whitespace().next()?;
        let output = Command::new("diskutil")
            .arg("info")
            .arg(device)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        for line in text.lines() {
            if let Some(rest) = line.trim().strip_prefix("Volume UUID:") {
                let uuid = rest.trim();
                if !uuid.is_empty() {
                    return Some(uuid.to_string());
                }
            }
        }
        None
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod volume_signature_imp {
    pub fn volume_signature(_path: &str) -> Option<String> {
        None
    }
}

/// A stable identifier for whichever physical volume backs `path` right
/// now (Windows: volume serial number; macOS: Volume UUID) -- used to
/// detect "a different disk is now mounted at this same path" between a
/// job's original run and a Resume of it. `None` when it can't be
/// determined (unsupported platform, or a path that isn't under a
/// recognizable local drive letter/volume); callers should treat that as
/// "can't verify" and fail open rather than block Resume on ambiguity.
pub fn volume_signature(path: &str) -> Option<String> {
    volume_signature_imp::volume_signature(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_volume_root_extracts_the_drive_letter_root() {
        assert_eq!(
            windows_volume_root("C:\\Users\\tranv\\Desktop"),
            Some("C:\\".to_string())
        );
        assert_eq!(
            windows_volume_root("g:\\PRIVATE\\M4ROOT"),
            Some("G:\\".to_string())
        );
    }

    #[test]
    fn windows_volume_root_rejects_a_non_drive_letter_path() {
        assert_eq!(windows_volume_root("\\\\server\\share"), None);
        assert_eq!(windows_volume_root(""), None);
        assert_eq!(windows_volume_root("relative/path"), None);
    }
}
