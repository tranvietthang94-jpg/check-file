use std::env;

/// Maps or disconnects a Windows network drive with `net use`.
///
/// Arguments are passed as a separate argv list, never through a shell.
/// The command does not accept or store a password: Windows uses the
/// current user's existing credentials, and the mapping is not persistent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkDriveTarget {
    pub letter: char,
    pub unc_path: String,
}

pub fn system_drive_letter() -> char {
    env::var("SystemDrive")
        .ok()
        .and_then(|value| value.chars().next())
        .filter(|ch| ch.is_ascii_alphabetic())
        .map(|ch| ch.to_ascii_uppercase())
        .unwrap_or('C')
}

pub fn map_network_drive(drive_letter: &str, unc_path: &str) -> Result<(), String> {
    let target = validate_map(drive_letter, unc_path, system_drive_letter())?;
    map_validated(&target)
}

pub fn disconnect_network_drive(drive_letter: &str) -> Result<(), String> {
    let letter = validate_disconnect(drive_letter, system_drive_letter())?;
    disconnect_validated(letter)
}

pub(crate) fn validate_map(
    drive_letter: &str,
    unc_path: &str,
    system_drive: char,
) -> Result<NetworkDriveTarget, String> {
    let letter = validate_disconnect(drive_letter, system_drive)?;
    let unc_path = validate_unc(unc_path)?;
    Ok(NetworkDriveTarget { letter, unc_path })
}

pub(crate) fn validate_disconnect(drive_letter: &str, system_drive: char) -> Result<char, String> {
    let letter = parse_drive_letter(drive_letter)?;
    if letter == system_drive.to_ascii_uppercase() {
        return Err(format!("Không ánh xạ hoặc ngắt ổ hệ thống {letter}:."));
    }
    Ok(letter)
}

fn parse_drive_letter(drive_letter: &str) -> Result<char, String> {
    let trimmed = drive_letter.trim().trim_end_matches([':', '\\', '/']);
    let mut chars = trimmed.chars();
    let Some(letter) = chars.next() else {
        return Err("Thiếu ký tự ổ đĩa.".to_string());
    };
    if chars.next().is_some() || !letter.is_ascii_alphabetic() {
        return Err("Ký tự ổ đĩa phải là một chữ cái (A-Z).".to_string());
    }
    Ok(letter.to_ascii_uppercase())
}

fn validate_unc(unc_path: &str) -> Result<String, String> {
    if unc_path
        .chars()
        .any(|ch| ch.is_control() || matches!(ch, '"' | '\''))
    {
        return Err("Đường dẫn mạng không được chứa dấu nháy hoặc ký tự điều khiển.".to_string());
    }
    let unc = unc_path.trim();
    if !unc.starts_with(r"\\") {
        return Err(r"Đường dẫn mạng phải bắt đầu bằng \\máy\thư mục chia sẻ.".to_string());
    }
    let mut parts = unc[2..].split('\\').filter(|part| !part.is_empty());
    if parts.next().is_none() || parts.next().is_none() {
        return Err(
            r"Đường dẫn mạng phải có cả tên máy và thư mục chia sẻ (\\máy\share).".to_string(),
        );
    }
    Ok(unc.to_string())
}

#[cfg(windows)]
fn map_validated(target: &NetworkDriveTarget) -> Result<(), String> {
    let drive = format!("{}:", target.letter);
    run_net(&["use", &drive, &target.unc_path, "/persistent:no"])
}

#[cfg(windows)]
fn disconnect_validated(letter: char) -> Result<(), String> {
    let drive = format!("{letter}:");
    run_net(&["use", &drive, "/delete", "/y"])
}

#[cfg(not(windows))]
fn map_validated(_target: &NetworkDriveTarget) -> Result<(), String> {
    Err("Ánh xạ ổ mạng chỉ hỗ trợ trên Windows.".to_string())
}

#[cfg(not(windows))]
fn disconnect_validated(_letter: char) -> Result<(), String> {
    Err("Ngắt ổ mạng chỉ hỗ trợ trên Windows.".to_string())
}

#[cfg(windows)]
fn run_net(args: &[&str]) -> Result<(), String> {
    let output = std::process::Command::new("net")
        .args(args)
        .output()
        .map_err(|err| format!("Không chạy được net use: {err}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    if detail.is_empty() {
        Err("net use thất bại.".to_string())
    } else {
        Err(format!("net use thất bại: {detail}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_accepts_a_drive_letter_and_unc_share() {
        let target = validate_map("z", r"\\nas\media", 'C').unwrap();
        assert_eq!(target.letter, 'Z');
        assert_eq!(target.unc_path, r"\\nas\media");
    }

    #[test]
    fn map_accepts_a_trailing_colon_and_a_deeper_share() {
        let target = validate_map("Y:", r"\\server\share\day 1", 'C').unwrap();
        assert_eq!(target.letter, 'Y');
        assert_eq!(target.unc_path, r"\\server\share\day 1");
    }

    #[test]
    fn map_rejects_the_system_drive_quotes_and_a_bare_path() {
        assert!(validate_map("C", r"\\nas\media", 'C').is_err());
        assert!(validate_map("c:", r"\\nas\media", 'C').is_err());
        assert!(validate_map("Z", r"\\nas\media&calc", 'C').is_ok());
        assert!(validate_map("Z", "\"\\\\nas\\media\"", 'C').is_err());
        assert!(validate_map("Z", "\\\\nas\\media\n", 'C').is_err());
        assert!(validate_map("Z", r"Z:\already-local", 'C').is_err());
        assert!(validate_map("Z", r"\\nas", 'C').is_err());
        assert!(validate_map("ZZ", r"\\nas\media", 'C').is_err());
        assert!(validate_disconnect("C", 'C').is_err());
    }
}
