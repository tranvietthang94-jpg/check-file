use serde::{Deserialize, Serialize};
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use std::{collections::HashSet, collections::VecDeque};
use tauri::{AppHandle, Emitter, Manager, State};

use crate::source_selection::SourceSelection;

const MAX_EXPLORER_PATHS: usize = 100;
// Explorer starts one process per selected item, and each has to boot and
// hand off to the running app. On a cold start those arrive well over a
// quarter second apart, which used to drop all but the last item. Two separate
// Copies inside the window are joined too: an extra item beats a lost one.
const COPY_AGGREGATION_WINDOW: Duration = Duration::from_secs(2);
// Source waits for a multi-selection to stop arriving, so keep it short. An
// item later than this becomes a Source of its own; it is not lost.
const SOURCE_QUIET_TIME: Duration = Duration::from_millis(600);
pub const EXPLORER_REQUEST_EVENT: &str = "explorer://request";
pub const EXPLORER_ERROR_EVENT: &str = "explorer://error";

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ExplorerAction {
    SetSource,
    SetDestination,
    Copy,
    Paste,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExplorerRequest {
    pub id: String,
    pub action: ExplorerAction,
    pub paths: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_selection: Option<SourceSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_path: Option<PathBuf>,
}

impl ExplorerRequest {
    fn new(action: ExplorerAction, paths: Vec<PathBuf>) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            action,
            paths,
            source_selection: None,
            destination_path: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExplorerErrorPayload {
    pub id: String,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExplorerIntegrationStatus {
    pub supported: bool,
    pub installed: bool,
    pub healthy: bool,
    pub executable_path: String,
    pub expected_commands: usize,
    pub matching_commands: usize,
    pub problems: Vec<String>,
    pub message: Option<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExplorerIntegrationError {
    pub code: String,
    pub message: String,
}

impl ExplorerIntegrationError {
    fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

#[derive(Clone, Copy)]
struct ExplorerVerb {
    key: &'static str,
    label: &'static str,
    action: ExplorerAction,
    single_selection: bool,
}

struct ExplorerMenu {
    key: &'static str,
    subcommands: &'static str,
}

/// One visible "OffloadKit" parent per target. `ExtendedSubCommandsKey` points at
/// a per-user Classes key, so the cascade does not need a COM handler or HKLM.
const EXPLORER_MENUS: [ExplorerMenu; 4] = [
    ExplorerMenu {
        key: r"Software\Classes\*\shell\OffloadKit",
        subcommands: "OffloadKit.FileMenu",
    },
    ExplorerMenu {
        key: r"Software\Classes\Directory\shell\OffloadKit",
        subcommands: "OffloadKit.DirectoryMenu",
    },
    // A card in This PC is a Drive, which the Directory class does not cover.
    ExplorerMenu {
        key: r"Software\Classes\Drive\shell\OffloadKit",
        subcommands: "OffloadKit.DirectoryMenu",
    },
    ExplorerMenu {
        key: r"Software\Classes\Directory\Background\shell\OffloadKit",
        subcommands: "OffloadKit.BackgroundMenu",
    },
];

const EXPLORER_MENU_ROOTS: [&str; 3] = [
    r"Software\Classes\OffloadKit.FileMenu",
    r"Software\Classes\OffloadKit.DirectoryMenu",
    r"Software\Classes\OffloadKit.BackgroundMenu",
];

const LEGACY_EXPLORER_KEYS: [&str; 9] = [
    r"Software\Classes\*\shell\OffloadKit.SetSource",
    r"Software\Classes\*\shell\OffloadKit.Copy",
    r"Software\Classes\Directory\shell\OffloadKit.SetSource",
    r"Software\Classes\Directory\shell\OffloadKit.SetDestination",
    r"Software\Classes\Directory\shell\OffloadKit.Copy",
    r"Software\Classes\Directory\shell\OffloadKit.Paste",
    r"Software\Classes\Directory\Background\shell\OffloadKit.SetSource",
    r"Software\Classes\Directory\Background\shell\OffloadKit.SetDestination",
    r"Software\Classes\Directory\Background\shell\OffloadKit.Paste",
];

const EXPLORER_VERBS: [ExplorerVerb; 9] = [
    ExplorerVerb {
        key: r"Software\Classes\OffloadKit.FileMenu\shell\SetSource",
        label: "Đặt làm Source",
        action: ExplorerAction::SetSource,
        single_selection: false,
    },
    ExplorerVerb {
        key: r"Software\Classes\OffloadKit.FileMenu\shell\Copy",
        label: "Copy",
        action: ExplorerAction::Copy,
        single_selection: false,
    },
    ExplorerVerb {
        key: r"Software\Classes\OffloadKit.DirectoryMenu\shell\SetSource",
        label: "Đặt làm Source",
        action: ExplorerAction::SetSource,
        single_selection: false,
    },
    ExplorerVerb {
        key: r"Software\Classes\OffloadKit.DirectoryMenu\shell\SetDestination",
        label: "Đặt làm Destination",
        action: ExplorerAction::SetDestination,
        single_selection: true,
    },
    ExplorerVerb {
        key: r"Software\Classes\OffloadKit.DirectoryMenu\shell\Copy",
        label: "Copy",
        action: ExplorerAction::Copy,
        single_selection: false,
    },
    ExplorerVerb {
        key: r"Software\Classes\OffloadKit.DirectoryMenu\shell\Paste",
        label: "Paste và bắt đầu transfer",
        action: ExplorerAction::Paste,
        single_selection: true,
    },
    ExplorerVerb {
        key: r"Software\Classes\OffloadKit.BackgroundMenu\shell\SetSource",
        label: "Đặt thư mục hiện tại làm Source",
        action: ExplorerAction::SetSource,
        single_selection: false,
    },
    ExplorerVerb {
        key: r"Software\Classes\OffloadKit.BackgroundMenu\shell\SetDestination",
        label: "Đặt thư mục hiện tại làm Destination",
        action: ExplorerAction::SetDestination,
        single_selection: true,
    },
    ExplorerVerb {
        key: r"Software\Classes\OffloadKit.BackgroundMenu\shell\Paste",
        label: "Paste và bắt đầu transfer",
        action: ExplorerAction::Paste,
        single_selection: true,
    },
];

fn explorer_verbs() -> &'static [ExplorerVerb] {
    &EXPLORER_VERBS
}

fn explorer_menus() -> &'static [ExplorerMenu] {
    &EXPLORER_MENUS
}

/// Every key tree this app creates or once created. The uninstaller hook in
/// windows/installer-hooks.nsh removes the same list.
fn owned_registry_keys() -> impl Iterator<Item = &'static str> {
    explorer_menus()
        .iter()
        .map(|menu| menu.key)
        .chain(EXPLORER_MENU_ROOTS)
        .chain(LEGACY_EXPLORER_KEYS)
}

/// Without a value Explorer assumes "Document" and hides the verb as soon as
/// more than 15 items are selected; "Player" allows 100.
const MULTI_SELECT_MODEL: &str = "MultiSelectModel";
const MULTI_SELECTION: &str = "Player";

fn multi_select_model(verb: &ExplorerVerb) -> &'static str {
    if verb.single_selection {
        "Single"
    } else {
        MULTI_SELECTION
    }
}

#[derive(Clone)]
struct RegistryScope {
    base: String,
}

impl RegistryScope {
    fn new(base: impl Into<String>) -> Self {
        Self { base: base.into() }
    }

    fn production() -> Self {
        Self::new("")
    }

    fn qualify(&self, relative: &str) -> String {
        if self.base.is_empty() {
            relative.to_owned()
        } else {
            format!("{}\\{relative}", self.base.trim_end_matches('\\'))
        }
    }
}

#[derive(Clone, Debug)]
enum RegistryAccessError {
    NotFound,
    Other(String),
}

impl fmt::Display for RegistryAccessError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => formatter.write_str("registry key or value was not found"),
            Self::Other(message) => formatter.write_str(message),
        }
    }
}

trait RegistryAccess {
    fn key_exists(&self, key: &str) -> Result<bool, RegistryAccessError>;
    fn create_key(&self, key: &str) -> Result<(), RegistryAccessError>;
    fn set_string(
        &self,
        key: &str,
        value_name: Option<&str>,
        value: &str,
    ) -> Result<(), RegistryAccessError>;
    fn get_string(
        &self,
        key: &str,
        value_name: Option<&str>,
    ) -> Result<String, RegistryAccessError>;
    fn delete_tree(&self, key: &str) -> Result<(), RegistryAccessError>;
}

fn build_registry_command(
    executable: &Path,
    action: &ExplorerAction,
) -> Result<String, ExplorerIntegrationError> {
    let executable = executable.to_str().ok_or_else(|| {
        ExplorerIntegrationError::new(
            "invalidExecutablePath",
            "OffloadKit executable path is not valid Unicode",
        )
    })?;
    let action = match action {
        ExplorerAction::SetSource => "set-source",
        ExplorerAction::SetDestination => "set-destination",
        ExplorerAction::Copy => "copy",
        ExplorerAction::Paste => "paste",
    };
    Ok(format!(
        "{} --explorer-action {action} --path \"%V\"",
        quote_windows_argument(executable)
    ))
}

fn quote_windows_argument(value: &str) -> String {
    let mut quoted = String::from("\"");
    let mut backslashes = 0usize;
    for character in value.chars() {
        match character {
            '\\' => backslashes += 1,
            '"' => {
                quoted.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
            }
            _ => {
                quoted.extend(std::iter::repeat_n('\\', backslashes));
                quoted.push(character);
                backslashes = 0;
            }
        }
    }
    quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
    quoted.push('"');
    quoted
}

fn integration_status_with_registry<R: RegistryAccess>(
    registry: &R,
    scope: &RegistryScope,
    executable: &Path,
) -> Result<ExplorerIntegrationStatus, ExplorerIntegrationError> {
    let executable_text = executable
        .to_str()
        .ok_or_else(|| {
            ExplorerIntegrationError::new(
                "invalidExecutablePath",
                "OffloadKit executable path is not valid Unicode",
            )
        })?
        .to_owned();
    let mut matching_commands = 0;
    let mut problems = Vec::new();

    for verb in explorer_verbs() {
        let expected = build_registry_command(executable, &verb.action)?;
        let command_key = scope.qualify(&format!("{}\\command", verb.key));
        match registry.get_string(&command_key, None) {
            Ok(actual) if actual == expected => matching_commands += 1,
            Ok(_) => problems.push(format!("Registry command does not match: {}", verb.key)),
            Err(RegistryAccessError::NotFound) => {
                problems.push(format!("Registry command is missing: {}", verb.key));
            }
            Err(error) => {
                return Err(ExplorerIntegrationError::new(
                    "registryReadFailed",
                    format!("Cannot read {}: {error}", verb.key),
                ));
            }
        }
    }

    let expected_values = explorer_menus()
        .iter()
        .flat_map(|menu| {
            [
                (menu.key, "ExtendedSubCommandsKey", menu.subcommands),
                (menu.key, MULTI_SELECT_MODEL, MULTI_SELECTION),
            ]
        })
        .chain(
            explorer_verbs()
                .iter()
                .map(|verb| (verb.key, MULTI_SELECT_MODEL, multi_select_model(verb))),
        );
    for (key, name, expected) in expected_values {
        match registry.get_string(&scope.qualify(key), Some(name)) {
            Ok(actual) if actual == expected => {}
            Ok(_) | Err(RegistryAccessError::NotFound) => {
                problems.push(format!("Registry value is missing or wrong: {key} {name}"));
            }
            Err(error) => {
                return Err(ExplorerIntegrationError::new(
                    "registryReadFailed",
                    format!("Cannot read {key}: {error}"),
                ));
            }
        }
    }

    let mut installed = false;
    for key in owned_registry_keys() {
        installed |= registry.key_exists(&scope.qualify(key)).map_err(|error| {
            ExplorerIntegrationError::new(
                "registryReadFailed",
                format!("Cannot inspect {key}: {error}"),
            )
        })?;
    }

    let healthy = problems.is_empty();
    let message = (!healthy).then(|| problems.join("; "));
    Ok(ExplorerIntegrationStatus {
        supported: cfg!(windows),
        installed,
        healthy,
        executable_path: executable_text,
        expected_commands: explorer_verbs().len(),
        matching_commands,
        problems,
        message,
    })
}

fn install_with_registry<R: RegistryAccess>(
    registry: &R,
    scope: &RegistryScope,
    executable: &Path,
) -> Result<ExplorerIntegrationStatus, ExplorerIntegrationError> {
    let icon = executable.to_str().ok_or_else(|| {
        ExplorerIntegrationError::new(
            "invalidExecutablePath",
            "OffloadKit executable path is not valid Unicode",
        )
    })?;
    let mut created_keys = Vec::new();

    for menu in explorer_menus() {
        let key = scope.qualify(menu.key);
        create_tracked(registry, &mut created_keys, &key, menu.key)?;
        for (name, value) in [
            (None, "OffloadKit"),
            (Some("MUIVerb"), "OffloadKit"),
            (Some("Icon"), icon),
            (Some("Position"), "Bottom"),
            (Some("ExtendedSubCommandsKey"), menu.subcommands),
            (Some(MULTI_SELECT_MODEL), MULTI_SELECTION),
        ] {
            write_tracked(registry, &created_keys, &key, name, value, menu.key)?;
        }
    }

    for verb in explorer_verbs() {
        let key = scope.qualify(verb.key);
        create_tracked(registry, &mut created_keys, &key, verb.key)?;
        let command = build_registry_command(executable, &verb.action)?;
        write_tracked(registry, &created_keys, &key, None, verb.label, verb.key)?;
        write_tracked(registry, &created_keys, &key, Some("Icon"), icon, verb.key)?;
        write_tracked(
            registry,
            &created_keys,
            &key,
            Some(MULTI_SELECT_MODEL),
            multi_select_model(verb),
            verb.key,
        )?;
        let command_key = format!("{key}\\command");
        create_tracked(registry, &mut created_keys, &command_key, verb.key)?;
        write_tracked(
            registry,
            &created_keys,
            &command_key,
            None,
            &command,
            verb.key,
        )?;
    }

    let status = integration_status_with_registry(registry, scope, executable)?;
    if !status.healthy {
        return Err(rollback_install(
            registry,
            &created_keys,
            "read-back",
            RegistryAccessError::Other(status.problems.join("; ")),
        ));
    }
    remove_registry_keys(
        registry,
        scope,
        LEGACY_EXPLORER_KEYS,
        "registryInstallFailed",
    )?;
    Ok(status)
}

fn create_tracked<R: RegistryAccess>(
    registry: &R,
    created_keys: &mut Vec<String>,
    key: &str,
    failed_key: &str,
) -> Result<(), ExplorerIntegrationError> {
    let existed = registry
        .key_exists(key)
        .map_err(|error| rollback_install(registry, created_keys, failed_key, error))?;
    if let Err(error) = registry.create_key(key) {
        return Err(rollback_install(registry, created_keys, failed_key, error));
    }
    if !existed {
        created_keys.push(key.to_owned());
    }
    Ok(())
}

fn write_tracked<R: RegistryAccess>(
    registry: &R,
    created_keys: &[String],
    key: &str,
    name: Option<&str>,
    value: &str,
    failed_key: &str,
) -> Result<(), ExplorerIntegrationError> {
    if let Err(error) = registry.set_string(key, name, value) {
        return Err(rollback_install(registry, created_keys, failed_key, error));
    }
    Ok(())
}

fn remove_registry_keys<R: RegistryAccess>(
    registry: &R,
    scope: &RegistryScope,
    keys: impl IntoIterator<Item = &'static str>,
    code: &str,
) -> Result<(), ExplorerIntegrationError> {
    for key in keys {
        registry.delete_tree(&scope.qualify(key)).map_err(|error| {
            ExplorerIntegrationError::new(code, format!("Cannot remove {key}: {error}"))
        })?;
    }
    Ok(())
}

fn rollback_install<R: RegistryAccess>(
    registry: &R,
    created_keys: &[String],
    failed_key: &str,
    failure: RegistryAccessError,
) -> ExplorerIntegrationError {
    let mut rollback_errors = Vec::new();
    for key in created_keys.iter().rev() {
        if let Err(error) = registry.delete_tree(key) {
            rollback_errors.push(format!("{key}: {error}"));
        }
    }
    let rollback = if rollback_errors.is_empty() {
        "created keys were rolled back".to_owned()
    } else {
        format!("rollback also failed: {}", rollback_errors.join("; "))
    };
    ExplorerIntegrationError::new(
        "registryInstallFailed",
        format!("Cannot install {failed_key}: {failure}; {rollback}"),
    )
}

fn uninstall_with_registry<R: RegistryAccess>(
    registry: &R,
    scope: &RegistryScope,
    executable: &Path,
) -> Result<ExplorerIntegrationStatus, ExplorerIntegrationError> {
    remove_registry_keys(
        registry,
        scope,
        owned_registry_keys(),
        "registryUninstallFailed",
    )?;
    integration_status_with_registry(registry, scope, executable)
}

#[cfg(windows)]
pub fn install_explorer_integration_for_current_user(
) -> Result<ExplorerIntegrationStatus, ExplorerIntegrationError> {
    let executable = std::env::current_exe().map_err(|error| {
        ExplorerIntegrationError::new(
            "currentExecutableUnavailable",
            format!("Cannot resolve the OffloadKit executable: {error}"),
        )
    })?;
    install_with_registry(&WindowsRegistry, &RegistryScope::production(), &executable)
}

#[cfg(not(windows))]
pub fn install_explorer_integration_for_current_user(
) -> Result<ExplorerIntegrationStatus, ExplorerIntegrationError> {
    Err(ExplorerIntegrationError::new(
        "unsupportedPlatform",
        "Windows Explorer integration is only available on Windows",
    ))
}

#[cfg(windows)]
pub fn uninstall_explorer_integration_for_current_user(
) -> Result<ExplorerIntegrationStatus, ExplorerIntegrationError> {
    let executable = std::env::current_exe().map_err(|error| {
        ExplorerIntegrationError::new(
            "currentExecutableUnavailable",
            format!("Cannot resolve the OffloadKit executable: {error}"),
        )
    })?;
    uninstall_with_registry(&WindowsRegistry, &RegistryScope::production(), &executable)
}

#[cfg(not(windows))]
pub fn uninstall_explorer_integration_for_current_user(
) -> Result<ExplorerIntegrationStatus, ExplorerIntegrationError> {
    Err(ExplorerIntegrationError::new(
        "unsupportedPlatform",
        "Windows Explorer integration is only available on Windows",
    ))
}

#[cfg(windows)]
pub fn explorer_integration_status_for_current_user(
) -> Result<ExplorerIntegrationStatus, ExplorerIntegrationError> {
    let executable = std::env::current_exe().map_err(|error| {
        ExplorerIntegrationError::new(
            "currentExecutableUnavailable",
            format!("Cannot resolve the OffloadKit executable: {error}"),
        )
    })?;
    integration_status_with_registry(&WindowsRegistry, &RegistryScope::production(), &executable)
}

#[cfg(not(windows))]
pub fn explorer_integration_status_for_current_user(
) -> Result<ExplorerIntegrationStatus, ExplorerIntegrationError> {
    Ok(ExplorerIntegrationStatus {
        supported: false,
        installed: false,
        healthy: false,
        executable_path: String::new(),
        expected_commands: 0,
        matching_commands: 0,
        problems: vec!["Windows Explorer integration is only available on Windows".to_owned()],
        message: Some("Windows Explorer integration is only available on Windows".to_owned()),
    })
}

#[tauri::command]
pub fn install_explorer_integration() -> Result<ExplorerIntegrationStatus, ExplorerIntegrationError>
{
    install_explorer_integration_for_current_user()
}

#[tauri::command]
pub fn uninstall_explorer_integration(
) -> Result<ExplorerIntegrationStatus, ExplorerIntegrationError> {
    uninstall_explorer_integration_for_current_user()
}

#[tauri::command]
pub fn explorer_integration_status() -> Result<ExplorerIntegrationStatus, ExplorerIntegrationError>
{
    explorer_integration_status_for_current_user()
}

#[cfg(windows)]
struct WindowsRegistry;

#[cfg(windows)]
impl RegistryAccess for WindowsRegistry {
    fn key_exists(&self, key: &str) -> Result<bool, RegistryAccessError> {
        windows_registry::key_exists(key)
    }

    fn create_key(&self, key: &str) -> Result<(), RegistryAccessError> {
        windows_registry::create_key(key)
    }

    fn set_string(
        &self,
        key: &str,
        value_name: Option<&str>,
        value: &str,
    ) -> Result<(), RegistryAccessError> {
        windows_registry::set_string(key, value_name, value)
    }

    fn get_string(
        &self,
        key: &str,
        value_name: Option<&str>,
    ) -> Result<String, RegistryAccessError> {
        windows_registry::get_string(key, value_name)
    }

    fn delete_tree(&self, key: &str) -> Result<(), RegistryAccessError> {
        windows_registry::delete_tree(key)
    }
}

#[cfg(windows)]
mod windows_registry {
    use super::RegistryAccessError;
    use std::ffi::c_void;
    use std::ptr;

    type Hkey = *mut c_void;
    const HKEY_CURRENT_USER: Hkey = 0x80000001usize as Hkey;
    const ERROR_SUCCESS: i32 = 0;
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const KEY_QUERY_VALUE: u32 = 0x0001;
    const KEY_SET_VALUE: u32 = 0x0002;
    const KEY_CREATE_SUB_KEY: u32 = 0x0004;
    const KEY_READ: u32 = 0x20019;
    const REG_OPTION_NON_VOLATILE: u32 = 0;
    const REG_SZ: u32 = 1;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(
            hkey: Hkey,
            sub_key: *const u16,
            options: u32,
            desired_access: u32,
            result: *mut Hkey,
        ) -> i32;
        fn RegCreateKeyExW(
            hkey: Hkey,
            sub_key: *const u16,
            reserved: u32,
            class: *mut u16,
            options: u32,
            desired_access: u32,
            security_attributes: *const c_void,
            result: *mut Hkey,
            disposition: *mut u32,
        ) -> i32;
        fn RegSetValueExW(
            hkey: Hkey,
            value_name: *const u16,
            reserved: u32,
            value_type: u32,
            data: *const u8,
            data_size: u32,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: Hkey,
            value_name: *const u16,
            reserved: *mut u32,
            value_type: *mut u32,
            data: *mut u8,
            data_size: *mut u32,
        ) -> i32;
        fn RegDeleteTreeW(hkey: Hkey, sub_key: *const u16) -> i32;
        fn RegCloseKey(hkey: Hkey) -> i32;
    }

    struct OpenKey(Hkey);

    impl Drop for OpenKey {
        fn drop(&mut self) {
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }

    pub fn key_exists(key: &str) -> Result<bool, RegistryAccessError> {
        let key = wide(key);
        let mut handle = ptr::null_mut();
        let status =
            unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, key.as_ptr(), 0, KEY_READ, &mut handle) };
        match status {
            ERROR_SUCCESS => {
                drop(OpenKey(handle));
                Ok(true)
            }
            ERROR_FILE_NOT_FOUND => Ok(false),
            _ => Err(os_error("open registry key", status)),
        }
    }

    pub fn create_key(key: &str) -> Result<(), RegistryAccessError> {
        open_or_create(key).map(drop)
    }

    pub fn set_string(
        key: &str,
        value_name: Option<&str>,
        value: &str,
    ) -> Result<(), RegistryAccessError> {
        let handle = open_or_create(key)?;
        let value_name = value_name.map(wide);
        let value_name_pointer = value_name
            .as_ref()
            .map_or(ptr::null(), |name| name.as_ptr());
        let value = wide(value);
        let status = unsafe {
            RegSetValueExW(
                handle.0,
                value_name_pointer,
                0,
                REG_SZ,
                value.as_ptr().cast(),
                (value.len() * size_of::<u16>()) as u32,
            )
        };
        if status == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(os_error("write registry string", status))
        }
    }

    pub fn get_string(key: &str, value_name: Option<&str>) -> Result<String, RegistryAccessError> {
        let key_wide = wide(key);
        let mut raw_handle = ptr::null_mut();
        let open_status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                key_wide.as_ptr(),
                0,
                KEY_QUERY_VALUE,
                &mut raw_handle,
            )
        };
        if open_status == ERROR_FILE_NOT_FOUND {
            return Err(RegistryAccessError::NotFound);
        }
        if open_status != ERROR_SUCCESS {
            return Err(os_error("open registry key for reading", open_status));
        }
        let handle = OpenKey(raw_handle);
        let value_name = value_name.map(wide);
        let value_name_pointer = value_name
            .as_ref()
            .map_or(ptr::null(), |name| name.as_ptr());
        let mut value_type = 0u32;
        let mut byte_count = 0u32;
        let size_status = unsafe {
            RegQueryValueExW(
                handle.0,
                value_name_pointer,
                ptr::null_mut(),
                &mut value_type,
                ptr::null_mut(),
                &mut byte_count,
            )
        };
        if size_status == ERROR_FILE_NOT_FOUND {
            return Err(RegistryAccessError::NotFound);
        }
        if size_status != ERROR_SUCCESS {
            return Err(os_error("query registry string size", size_status));
        }
        if value_type != REG_SZ {
            return Err(RegistryAccessError::Other(format!(
                "registry value at {key} is not REG_SZ"
            )));
        }

        let mut buffer = vec![0u16; (byte_count as usize).div_ceil(size_of::<u16>())];
        let read_status = unsafe {
            RegQueryValueExW(
                handle.0,
                value_name_pointer,
                ptr::null_mut(),
                &mut value_type,
                buffer.as_mut_ptr().cast(),
                &mut byte_count,
            )
        };
        if read_status != ERROR_SUCCESS {
            return Err(os_error("read registry string", read_status));
        }
        if buffer.last() == Some(&0) {
            buffer.pop();
        }
        String::from_utf16(&buffer).map_err(|error| {
            RegistryAccessError::Other(format!("registry string is invalid UTF-16: {error}"))
        })
    }

    pub fn delete_tree(key: &str) -> Result<(), RegistryAccessError> {
        let key = wide(key);
        let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, key.as_ptr()) };
        match status {
            ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => Ok(()),
            _ => Err(os_error("delete registry tree", status)),
        }
    }

    fn open_or_create(key: &str) -> Result<OpenKey, RegistryAccessError> {
        let key = wide(key);
        let mut handle = ptr::null_mut();
        let mut disposition = 0u32;
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                0,
                ptr::null_mut(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE | KEY_CREATE_SUB_KEY,
                ptr::null(),
                &mut handle,
                &mut disposition,
            )
        };
        if status == ERROR_SUCCESS {
            Ok(OpenKey(handle))
        } else {
            Err(os_error("create registry key", status))
        }
    }

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(Some(0)).collect()
    }

    fn os_error(operation: &str, status: i32) -> RegistryAccessError {
        RegistryAccessError::Other(format!(
            "{operation} failed with Windows error {status}: {}",
            std::io::Error::from_raw_os_error(status)
        ))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExplorerActivation {
    None,
    Request(ExplorerRequest),
    Error(ExplorerErrorPayload),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExplorerEvent {
    Request(ExplorerRequest),
    Error(ExplorerErrorPayload),
}

#[derive(Default)]
struct ExplorerPendingInner {
    frontend_ready: bool,
    pending: VecDeque<ExplorerEvent>,
    seen_request_ids: HashSet<String>,
    in_flight_request_ids: HashSet<String>,
    consumed_request_ids: VecDeque<String>,
}

#[derive(Default)]
pub struct ExplorerPendingState {
    inner: Mutex<ExplorerPendingInner>,
}

impl ExplorerPendingState {
    fn frontend_is_ready(&self) -> bool {
        self.inner.lock().unwrap().frontend_ready
    }

    pub fn enqueue(&self, activation: ExplorerActivation) -> Vec<ExplorerEvent> {
        let mut inner = self.inner.lock().unwrap();
        let event = match activation {
            ExplorerActivation::None => return Vec::new(),
            ExplorerActivation::Request(request) => {
                if !inner.seen_request_ids.insert(request.id.clone()) {
                    return Vec::new();
                }
                ExplorerEvent::Request(request)
            }
            ExplorerActivation::Error(error) => ExplorerEvent::Error(error),
        };

        if inner.frontend_ready {
            if let ExplorerEvent::Request(request) = &event {
                inner.in_flight_request_ids.insert(request.id.clone());
            }
            vec![event]
        } else {
            inner.pending.push_back(event);
            Vec::new()
        }
    }

    pub fn mark_frontend_ready(&self) -> Vec<ExplorerEvent> {
        let mut inner = self.inner.lock().unwrap();
        inner.frontend_ready = true;
        let events: Vec<ExplorerEvent> = inner.pending.drain(..).collect();
        for event in &events {
            if let ExplorerEvent::Request(request) = event {
                inner.in_flight_request_ids.insert(request.id.clone());
            }
        }
        events
    }

    pub fn requeue_after_emit_failure(&self, event: ExplorerEvent) {
        let mut inner = self.inner.lock().unwrap();
        if let ExplorerEvent::Request(request) = &event {
            inner.in_flight_request_ids.remove(&request.id);
        }
        inner.pending.push_front(event);
    }

    pub fn acknowledge(&self, request_id: &str) -> bool {
        let mut inner = self.inner.lock().unwrap();
        if !inner.in_flight_request_ids.remove(request_id) {
            return false;
        }
        inner.consumed_request_ids.push_back(request_id.to_owned());
        true
    }

    #[cfg(test)]
    fn pending_request_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap()
            .pending
            .iter()
            .filter(|event| matches!(event, ExplorerEvent::Request(_)))
            .count()
    }

    #[cfg(test)]
    fn in_flight_request_count(&self) -> usize {
        self.inner.lock().unwrap().in_flight_request_ids.len()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExplorerRequestError {
    message: String,
}

impl ExplorerRequestError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ExplorerRequestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for ExplorerRequestError {}

trait FileDropClipboard {
    fn read_paths(&self) -> Result<Vec<PathBuf>, ExplorerRequestError>;
    fn write_paths(&self, paths: &[PathBuf]) -> Result<(), ExplorerRequestError>;
}

#[derive(Default)]
struct ExplorerCopyAggregation {
    paths: Vec<PathBuf>,
    last_update: Option<Instant>,
}

impl ExplorerCopyAggregation {
    fn merge_at(
        &mut self,
        mut request: ExplorerRequest,
        now: Instant,
        starting_up: bool,
    ) -> ExplorerRequest {
        if !matches!(request.action, ExplorerAction::Copy) {
            return request;
        }
        let same_selection = self.last_update.is_some_and(|last_update| {
            starting_up || now.duration_since(last_update) <= COPY_AGGREGATION_WINDOW
        });
        if same_selection {
            let mut combined = std::mem::take(&mut self.paths);
            combined.extend(request.paths);
            request.paths = combined;
        }
        self.paths = request.paths.clone();
        self.last_update = Some(now);
        request
    }
}

struct SourceBatch {
    paths: Vec<PathBuf>,
    last_arrival: Instant,
}

/// Puts a Windows multi-selection back together: Explorer starts one process
/// per item. While the app is starting up, items wait for its window to pump
/// messages, so then the time between them says nothing.
#[derive(Default)]
struct ExplorerIntake {
    copies: ExplorerCopyAggregation,
    sources: Option<SourceBatch>,
}

impl ExplorerIntake {
    /// Returns what is ready to run now, in order.
    fn accept(
        &mut self,
        activation: ExplorerActivation,
        arrived: Instant,
        starting_up: bool,
    ) -> Vec<ExplorerActivation> {
        match activation {
            ExplorerActivation::Request(request)
                if matches!(request.action, ExplorerAction::SetSource) =>
            {
                if let Some(batch) = &mut self.sources {
                    if starting_up
                        || arrived.duration_since(batch.last_arrival) <= SOURCE_QUIET_TIME
                    {
                        batch.paths.extend(request.paths);
                        batch.last_arrival = arrived;
                        return Vec::new();
                    }
                }
                let ready = self.take_sources();
                self.sources = Some(SourceBatch {
                    paths: request.paths,
                    last_arrival: arrived,
                });
                ready
            }
            ExplorerActivation::Request(request) => {
                let mut ready = self.take_sources();
                ready.push(ExplorerActivation::Request(self.copies.merge_at(
                    request,
                    arrived,
                    starting_up,
                )));
                ready
            }
            // One bad item must not split the rest of its selection.
            other => vec![other],
        }
    }

    fn quiet_time_left(&self, now: Instant) -> Option<Duration> {
        self.sources
            .as_ref()
            .map(|batch| (batch.last_arrival + SOURCE_QUIET_TIME).saturating_duration_since(now))
    }

    fn flush_if_quiet(&mut self, now: Instant, starting_up: bool) -> Vec<ExplorerActivation> {
        if starting_up {
            if let Some(batch) = &mut self.sources {
                batch.last_arrival = now;
            }
            return Vec::new();
        }
        if self.quiet_time_left(now) == Some(Duration::ZERO) {
            self.take_sources()
        } else {
            Vec::new()
        }
    }

    /// One request per volume: two cards selected together share no root.
    fn take_sources(&mut self) -> Vec<ExplorerActivation> {
        let mut requests: Vec<ExplorerRequest> = Vec::new();
        for path in self.sources.take().map(|batch| batch.paths).unwrap_or_default() {
            let volume = path.components().next();
            match requests
                .iter_mut()
                .find(|request| request.paths[0].components().next() == volume)
            {
                Some(request) => request.paths.push(path),
                None => requests.push(ExplorerRequest::new(
                    ExplorerAction::SetSource,
                    vec![path],
                )),
            }
        }
        requests
            .into_iter()
            .map(ExplorerActivation::Request)
            .collect()
    }
}

struct NativeFileDropClipboard;

impl FileDropClipboard for NativeFileDropClipboard {
    fn read_paths(&self) -> Result<Vec<PathBuf>, ExplorerRequestError> {
        native_file_drop::read_paths().map_err(|error| {
            ExplorerRequestError::new(format!(
                "Cannot read {}: {error}",
                native_file_drop::DESCRIPTION
            ))
        })
    }

    fn write_paths(&self, paths: &[PathBuf]) -> Result<(), ExplorerRequestError> {
        native_file_drop::write_paths(paths).map_err(|error| {
            ExplorerRequestError::new(format!(
                "Cannot write {}: {error}",
                native_file_drop::DESCRIPTION
            ))
        })
    }
}

#[cfg(test)]
#[derive(Default)]
struct MemoryFileDropClipboard {
    paths: Mutex<Vec<PathBuf>>,
}

#[cfg(test)]
impl MemoryFileDropClipboard {
    fn with_paths(paths: Vec<PathBuf>) -> Self {
        Self {
            paths: Mutex::new(paths),
        }
    }

    fn paths(&self) -> Vec<PathBuf> {
        self.paths.lock().unwrap().clone()
    }
}

#[cfg(test)]
impl FileDropClipboard for MemoryFileDropClipboard {
    fn read_paths(&self) -> Result<Vec<PathBuf>, ExplorerRequestError> {
        Ok(self.paths())
    }

    fn write_paths(&self, paths: &[PathBuf]) -> Result<(), ExplorerRequestError> {
        *self.paths.lock().unwrap() = paths.to_vec();
        Ok(())
    }
}

fn build_file_drop_payload(paths: &[&Path]) -> io::Result<Vec<u8>> {
    if paths.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "File Drop clipboard requires at least one path",
        ));
    }

    let mut payload = vec![0u8; 20];
    payload[0..4].copy_from_slice(&20u32.to_le_bytes());
    payload[16..20].copy_from_slice(&1i32.to_le_bytes());
    for path in paths {
        let encoded = encode_path_wide(path);
        if encoded.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "clipboard path contains a NUL character: {}",
                    path.display()
                ),
            ));
        }
        for unit in encoded {
            payload.extend_from_slice(&unit.to_le_bytes());
        }
        payload.extend_from_slice(&0u16.to_le_bytes());
    }
    payload.extend_from_slice(&0u16.to_le_bytes());
    Ok(payload)
}

#[cfg(windows)]
fn encode_path_wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().collect()
}

#[cfg(not(windows))]
fn encode_path_wide(path: &Path) -> Vec<u16> {
    path.to_string_lossy().encode_utf16().collect()
}

fn prepare_request_with_clipboard<C: FileDropClipboard>(
    mut request: ExplorerRequest,
    clipboard: &C,
) -> Result<ExplorerRequest, ExplorerRequestError> {
    match request.action {
        ExplorerAction::Copy => {
            request.paths = dedupe_paths(request.paths)?;
            clipboard.write_paths(&request.paths)?;
        }
        ExplorerAction::Paste => {
            let clipboard_paths = clipboard.read_paths()?;
            if clipboard_paths.is_empty() {
                return Err(ExplorerRequestError::new(
                    "Windows clipboard does not contain any File Drop paths",
                ));
            }
            if clipboard_paths.len() > MAX_EXPLORER_PATHS {
                return Err(ExplorerRequestError::new(
                    "Windows File Drop clipboard cannot contain more than 100 paths",
                ));
            }
            let selection = SourceSelection::from_paths(clipboard_paths)
                .map_err(|error| ExplorerRequestError::new(error.to_string()))?;
            let destination = request.paths.first().cloned().ok_or_else(|| {
                ExplorerRequestError::new("Explorer paste destination is missing")
            })?;
            validate_paste_destination_with_probe(
                &selection,
                &destination,
                probe_destination_writable,
            )?;
            request.source_selection = Some(selection);
            request.destination_path = Some(destination);
        }
        ExplorerAction::SetSource => {
            request.paths = dedupe_paths(request.paths)?;
            let is_file = request.paths.len() == 1
                && fs::metadata(&request.paths[0])
                    .map(|metadata| metadata.is_file())
                    .unwrap_or(false);
            if request.paths.len() > 1 || is_file {
                request.source_selection = Some(
                    SourceSelection::from_paths(request.paths.clone())
                        .map_err(|error| ExplorerRequestError::new(error.to_string()))?,
                );
            }
        }
        ExplorerAction::SetDestination => {}
    }
    Ok(request)
}

fn dedupe_paths(paths: Vec<PathBuf>) -> Result<Vec<PathBuf>, ExplorerRequestError> {
    let mut seen = HashSet::new();
    let mut deduped = Vec::new();
    for path in paths {
        if !path.is_absolute() {
            return Err(ExplorerRequestError::new(format!(
                "Explorer path must be absolute: {}",
                path.display()
            )));
        }
        let canonical = fs::canonicalize(&path).map_err(|error| {
            ExplorerRequestError::new(format!(
                "Cannot resolve Explorer path {}: {error}",
                path.display()
            ))
        })?;
        let key = path_key(&canonical);
        if seen.insert(key) {
            deduped.push(path);
        }
    }
    if deduped.len() > MAX_EXPLORER_PATHS {
        return Err(ExplorerRequestError::new(
            "Explorer request cannot contain more than 100 unique paths",
        ));
    }
    Ok(deduped)
}

fn validate_paste_destination_with_probe<F>(
    selection: &SourceSelection,
    destination: &Path,
    writable_probe: F,
) -> Result<(), ExplorerRequestError>
where
    F: FnOnce(&Path) -> io::Result<()>,
{
    let metadata = fs::metadata(destination).map_err(|error| {
        ExplorerRequestError::new(format!(
            "Cannot inspect Explorer paste destination {}: {error}",
            destination.display()
        ))
    })?;
    if !metadata.is_dir() {
        return Err(ExplorerRequestError::new(
            "Explorer paste destination must be a directory",
        ));
    }
    reject_filesystem_links(destination)?;
    let destination = fs::canonicalize(destination).map_err(|error| {
        ExplorerRequestError::new(format!(
            "Cannot resolve Explorer paste destination: {error}"
        ))
    })?;
    for selected in selection.selected_paths() {
        let selected = fs::canonicalize(selected).map_err(|error| {
            ExplorerRequestError::new(format!("Cannot resolve selected source path: {error}"))
        })?;
        if paths_overlap(&selected, &destination) {
            return Err(ExplorerRequestError::new(
                "Explorer paste source and destination must not overlap",
            ));
        }
    }
    writable_probe(&destination).map_err(|error| {
        ExplorerRequestError::new(format!(
            "Explorer paste destination is not writable: {error}"
        ))
    })?;
    Ok(())
}

fn probe_destination_writable(destination: &Path) -> io::Result<()> {
    let probe = destination.join(format!(".offloadkit-write-probe-{}", uuid::Uuid::new_v4()));
    let result = (|| {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)?;
        file.sync_all()?;
        drop(file);
        fs::remove_file(&probe)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&probe);
    }
    result
}

fn paths_overlap(left: &Path, right: &Path) -> bool {
    paths_overlap_platform(left, right)
}

#[cfg(windows)]
fn paths_overlap_platform(left: &Path, right: &Path) -> bool {
    let left = path_key(left);
    let right = path_key(right);
    left == right
        || left.starts_with(&format!("{right}\\"))
        || right.starts_with(&format!("{left}\\"))
}

#[cfg(not(windows))]
fn paths_overlap_platform(left: &Path, right: &Path) -> bool {
    left == right || left.starts_with(right) || right.starts_with(left)
}

#[cfg(windows)]
fn path_key(path: &Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase()
}

#[cfg(not(windows))]
fn path_key(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_owned()
}

/// Every launch brings the window up except Copy, which only fills the clipboard.
fn launch_requires_focus(args: &[OsString]) -> bool {
    !args
        .windows(2)
        .any(|pair| is_action_flag(&pair[0]) && pair[1] == OsStr::new("copy"))
}

fn is_action_flag(value: &OsStr) -> bool {
    value == OsStr::new("--explorer-action") || value == OsStr::new("--finder-action")
}

fn prepare_explorer_activation(activation: ExplorerActivation) -> ExplorerActivation {
    match activation {
        ExplorerActivation::Request(request) => {
            let id = request.id.clone();
            match prepare_request_with_clipboard(request, &NativeFileDropClipboard) {
                Ok(request) => ExplorerActivation::Request(request),
                Err(error) => ExplorerActivation::Error(ExplorerErrorPayload {
                    id,
                    message: error.to_string(),
                }),
            }
        }
        other => other,
    }
}

#[cfg(windows)]
mod native_file_drop {
    use super::build_file_drop_payload;
    use std::ffi::{c_void, OsString};
    use std::io;
    use std::os::windows::ffi::OsStringExt;
    use std::path::{Path, PathBuf};
    use std::ptr;
    use std::time::Duration;

    type Handle = *mut c_void;
    const CF_HDROP: u32 = 15;
    const GMEM_MOVEABLE: u32 = 0x0002;
    const GMEM_ZEROINIT: u32 = 0x0040;
    const DRAG_QUERY_FILE_COUNT: u32 = 0xFFFF_FFFF;
    pub const DESCRIPTION: &str = "Windows File Drop clipboard";

    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(owner: Handle) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(format: u32, memory: Handle) -> Handle;
        fn GetClipboardData(format: u32) -> Handle;
        fn IsClipboardFormatAvailable(format: u32) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalAlloc(flags: u32, bytes: usize) -> Handle;
        fn GlobalLock(memory: Handle) -> *mut c_void;
        fn GlobalUnlock(memory: Handle) -> i32;
        fn GlobalFree(memory: Handle) -> Handle;
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn DragQueryFileW(
            drop_handle: Handle,
            file_index: u32,
            file_name: *mut u16,
            file_name_size: u32,
        ) -> u32;
    }

    struct ClipboardGuard;

    impl ClipboardGuard {
        fn open() -> io::Result<Self> {
            for _ in 0..10 {
                if unsafe { OpenClipboard(ptr::null_mut()) } != 0 {
                    return Ok(Self);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(io::Error::last_os_error())
        }
    }

    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                CloseClipboard();
            }
        }
    }

    struct GlobalMemory(Handle);

    impl Drop for GlobalMemory {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    GlobalFree(self.0);
                }
            }
        }
    }

    pub fn write_paths(paths: &[PathBuf]) -> io::Result<()> {
        let path_refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
        let payload = build_file_drop_payload(&path_refs)?;
        let _clipboard = ClipboardGuard::open()?;
        if unsafe { EmptyClipboard() } == 0 {
            return Err(io::Error::last_os_error());
        }

        let memory =
            GlobalMemory(unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, payload.len()) });
        if memory.0.is_null() {
            return Err(io::Error::last_os_error());
        }
        let target = unsafe { GlobalLock(memory.0) };
        if target.is_null() {
            return Err(io::Error::last_os_error());
        }
        unsafe {
            ptr::copy_nonoverlapping(payload.as_ptr(), target.cast::<u8>(), payload.len());
            GlobalUnlock(memory.0);
        }

        if unsafe { SetClipboardData(CF_HDROP, memory.0) }.is_null() {
            return Err(io::Error::last_os_error());
        }
        std::mem::forget(memory);
        Ok(())
    }

    pub fn read_paths() -> io::Result<Vec<PathBuf>> {
        let _clipboard = ClipboardGuard::open()?;
        if unsafe { IsClipboardFormatAvailable(CF_HDROP) } == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "clipboard does not contain Windows File Drop data",
            ));
        }
        let handle = unsafe { GetClipboardData(CF_HDROP) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let count = unsafe { DragQueryFileW(handle, DRAG_QUERY_FILE_COUNT, ptr::null_mut(), 0) };
        let mut paths = Vec::with_capacity(count as usize);
        for index in 0..count {
            let length = unsafe { DragQueryFileW(handle, index, ptr::null_mut(), 0) };
            let mut buffer = vec![0u16; length as usize + 1];
            let written =
                unsafe { DragQueryFileW(handle, index, buffer.as_mut_ptr(), buffer.len() as u32) };
            if written == 0 && length != 0 {
                return Err(io::Error::last_os_error());
            }
            buffer.truncate(written as usize);
            paths.push(PathBuf::from(OsString::from_wide(&buffer)));
        }
        Ok(paths)
    }
}

#[cfg(target_os = "macos")]
pub(crate) use native_file_drop::read_drag_paths;

#[cfg(target_os = "macos")]
mod native_file_drop {
    use objc2::rc::Retained;
    use objc2::runtime::ProtocolObject;
    use objc2::ClassType;
    use objc2_app_kit::{NSPasteboard, NSPasteboardNameDrag, NSPasteboardWriting};
    use objc2_foundation::{NSArray, NSURL};
    use std::io;
    use std::path::PathBuf;

    pub const DESCRIPTION: &str = "macOS file URL pasteboard";

    pub fn write_paths(paths: &[PathBuf]) -> io::Result<()> {
        write_paths_to(&NSPasteboard::generalPasteboard(), paths)
    }

    pub fn read_paths() -> io::Result<Vec<PathBuf>> {
        read_paths_from(&NSPasteboard::generalPasteboard())
    }

    /// Finder's files stay on this pasteboard after the drop, until the next drag.
    pub fn read_drag_paths() -> io::Result<Vec<PathBuf>> {
        read_paths_from(&NSPasteboard::pasteboardWithName(unsafe {
            NSPasteboardNameDrag
        }))
    }

    pub(super) fn write_paths_to(pasteboard: &NSPasteboard, paths: &[PathBuf]) -> io::Result<()> {
        if paths.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "macOS file URL pasteboard requires at least one path",
            ));
        }

        let urls = paths
            .iter()
            .map(|path| {
                if !path.is_absolute() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("pasteboard path must be absolute: {}", path.display()),
                    ));
                }
                let url = if path.is_dir() {
                    NSURL::from_directory_path(path)
                } else {
                    NSURL::from_file_path(path)
                };
                url.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("cannot create a local file URL for {}", path.display()),
                    )
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        let writers: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> = urls
            .into_iter()
            .map(ProtocolObject::from_retained)
            .collect();
        let objects = NSArray::from_retained_slice(&writers);

        pasteboard.clearContents();
        if !pasteboard.writeObjects(&objects) {
            return Err(io::Error::other(
                "macOS refused the local file URL pasteboard write",
            ));
        }
        Ok(())
    }

    pub(super) fn read_paths_from(pasteboard: &NSPasteboard) -> io::Result<Vec<PathBuf>> {
        let classes = NSArray::from_slice(&[NSURL::class()]);
        let objects = unsafe { pasteboard.readObjectsForClasses_options(&classes, None) }
            .ok_or_else(no_local_file_urls)?;
        let urls = unsafe { objects.cast_unchecked::<NSURL>() };
        if urls.count() == 0 {
            return Err(no_local_file_urls());
        }

        let mut paths = Vec::with_capacity(urls.count());
        for index in 0..urls.count() {
            let url = urls.objectAtIndex(index);
            if !url.isFileURL() || !has_local_file_host(&url) {
                return Err(no_local_file_urls());
            }
            let path = url.to_file_path().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "macOS pasteboard contains a malformed file URL",
                )
            })?;
            if !path.is_absolute() {
                return Err(no_local_file_urls());
            }
            paths.push(path);
        }
        Ok(paths)
    }

    fn has_local_file_host(url: &NSURL) -> bool {
        url.host().is_none_or(|host| {
            let host = host.to_string();
            host.is_empty() || host.eq_ignore_ascii_case("localhost")
        })
    }

    fn no_local_file_urls() -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "macOS pasteboard does not contain local file URLs",
        )
    }
}

#[cfg(all(not(windows), not(target_os = "macos")))]
mod native_file_drop {
    use std::io;
    use std::path::PathBuf;

    pub const DESCRIPTION: &str = "file-list clipboard";

    pub fn write_paths(_paths: &[PathBuf]) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Windows File Drop clipboard is only available on Windows",
        ))
    }

    pub fn read_paths() -> io::Result<Vec<PathBuf>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Windows File Drop clipboard is only available on Windows",
        ))
    }
}

pub fn parse_explorer_request<I>(args: I) -> Result<ExplorerRequest, ExplorerRequestError>
where
    I: IntoIterator<Item = OsString>,
{
    let mut args = args.into_iter();
    let _executable = args.next();
    let remaining: Vec<OsString> = args.collect();
    let mut action = None;
    let mut paths = Vec::new();
    let mut index = 0;

    while index < remaining.len() {
        match remaining[index].as_os_str() {
            value if is_action_flag(value) => {
                if action.is_some() {
                    return Err(ExplorerRequestError::new(
                        "Explorer action may only be specified once",
                    ));
                }
                let value = remaining
                    .get(index + 1)
                    .ok_or_else(|| ExplorerRequestError::new("Explorer action value is missing"))?;
                action = Some(parse_action(value)?);
                index += 2;
            }
            value if value == OsStr::new("--path") => {
                let value = remaining
                    .get(index + 1)
                    .ok_or_else(|| ExplorerRequestError::new("Explorer path value is missing"))?;
                if value.is_empty() {
                    return Err(ExplorerRequestError::new("Explorer path cannot be empty"));
                }
                paths.push(explorer_path(value));
                if paths.len() > MAX_EXPLORER_PATHS {
                    return Err(ExplorerRequestError::new(
                        "Explorer request cannot contain more than 100 paths",
                    ));
                }
                index += 2;
            }
            value => {
                return Err(ExplorerRequestError::new(format!(
                    "Unknown Explorer argument: {}",
                    value.to_string_lossy()
                )));
            }
        }
    }

    let action = action.ok_or_else(|| ExplorerRequestError::new("Explorer action is missing"))?;
    validate_paths(&action, &paths)?;

    Ok(ExplorerRequest::new(action, paths))
}

/// Explorer passes a drive root as `"D:\"`, and Windows argument parsing reads
/// that `\"` as an escaped quote, delivering `D:"`. A quote can never be part
/// of a Windows path, so a trailing one is that eaten backslash.
/// (Windows only: on macOS a file name may really end in a quote.)
fn explorer_path(value: &OsStr) -> PathBuf {
    match value.to_str().and_then(|text| text.strip_suffix('"')) {
        Some(root) if cfg!(windows) => PathBuf::from(format!("{root}\\")),
        _ => PathBuf::from(value),
    }
}

pub fn parse_explorer_activation<I>(args: I) -> ExplorerActivation
where
    I: IntoIterator<Item = OsString>,
{
    let args: Vec<OsString> = args.into_iter().collect();
    let is_explorer_invocation = args.iter().any(|arg| {
        is_action_flag(arg) || arg == OsStr::new("--path")
    });
    if !is_explorer_invocation {
        return ExplorerActivation::None;
    }

    match parse_explorer_request(args) {
        Ok(request) => ExplorerActivation::Request(request),
        Err(error) => ExplorerActivation::Error(ExplorerErrorPayload {
            id: uuid::Uuid::new_v4().to_string(),
            message: error.to_string(),
        }),
    }
}

/// The command line of one process start, with the time it reached this app.
pub struct ExplorerLaunch {
    args: Vec<OsString>,
    arrived: Instant,
}

pub struct ExplorerLaunchQueue(Sender<ExplorerLaunch>);

impl ExplorerLaunchQueue {
    /// Only queues this process's own command line. A second instance exits
    /// before the worker starts, so it never touches the clipboard or a card.
    pub fn new(
        startup_args: impl IntoIterator<Item = OsString>,
    ) -> (Self, Receiver<ExplorerLaunch>) {
        let (sender, launches) = mpsc::channel();
        let queue = Self(sender);
        queue.push(startup_args.into_iter().collect());
        (queue, launches)
    }

    fn push(&self, args: Vec<OsString>) {
        let launch = ExplorerLaunch {
            args,
            arrived: Instant::now(),
        };
        if self.0.send(launch).is_err() {
            eprintln!("Explorer worker is not running; launch request dropped");
        }
    }
}

/// Handles launches one at a time, away from the window thread: Paste walks
/// the whole card before it starts.
pub fn spawn_explorer_worker(app: AppHandle, launches: Receiver<ExplorerLaunch>) {
    std::thread::spawn(move || {
        let state = app.state::<ExplorerPendingState>();
        let mut intake = ExplorerIntake::default();
        loop {
            let launch = match intake.quiet_time_left(Instant::now()) {
                None => match launches.recv() {
                    Ok(launch) => Some(launch),
                    Err(_) => return,
                },
                Some(wait) => match launches.recv_timeout(wait) {
                    Ok(launch) => Some(launch),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                },
            };
            let starting_up = !state.frontend_is_ready();
            let ready = match launch {
                Some(launch) => {
                    let activation = parse_explorer_activation(launch.args);
                    // Finder passes a whole selection to one process.
                    if cfg!(windows) {
                        intake.accept(activation, launch.arrived, starting_up)
                    } else {
                        vec![activation]
                    }
                }
                None => intake.flush_if_quiet(Instant::now(), starting_up),
            };
            for activation in ready {
                deliver(&app, &state, prepare_explorer_activation(activation));
            }
        }
    });
}

fn deliver(app: &AppHandle, state: &ExplorerPendingState, activation: ExplorerActivation) {
    if matches!(activation, ExplorerActivation::Error(_)) {
        focus_main_window(app);
    }
    let events = state.enqueue(activation);
    if let Err(error) = emit_events(app, state, events) {
        eprintln!("Failed to forward Explorer activation: {error}");
    }
}

#[cfg(any(windows, target_os = "macos"))]
pub fn handle_secondary_instance(app: &AppHandle, args: Vec<String>) {
    let args: Vec<OsString> = args.into_iter().map(OsString::from).collect();
    if launch_requires_focus(&args) {
        focus_main_window(app);
    }
    app.state::<ExplorerLaunchQueue>().push(args);
}

#[tauri::command]
pub fn explorer_frontend_ready(
    app: AppHandle,
    state: State<'_, ExplorerPendingState>,
) -> Result<(), String> {
    let events = state.mark_frontend_ready();
    emit_events(&app, &state, events)
}

#[tauri::command]
pub fn acknowledge_explorer_request(
    request_id: String,
    state: State<'_, ExplorerPendingState>,
) -> Result<(), String> {
    if state.acknowledge(&request_id) {
        Ok(())
    } else {
        Err(format!(
            "Explorer request is not awaiting acknowledgement: {request_id}"
        ))
    }
}

fn emit_events(
    app: &AppHandle,
    state: &ExplorerPendingState,
    events: Vec<ExplorerEvent>,
) -> Result<(), String> {
    for (index, event) in events.iter().enumerate() {
        let result = match event {
            ExplorerEvent::Request(request) => app.emit(EXPLORER_REQUEST_EVENT, request),
            ExplorerEvent::Error(error) => app.emit(EXPLORER_ERROR_EVENT, error),
        };
        if let Err(error) = result {
            for unreported in events[index..].iter().rev() {
                state.requeue_after_emit_failure(unreported.clone());
            }
            return Err(error.to_string());
        }
    }
    Ok(())
}

fn focus_main_window(app: &AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let _ = window.show();
    let _ = window.unminimize();
    let _ = window.set_focus();
}

fn parse_action(value: &OsStr) -> Result<ExplorerAction, ExplorerRequestError> {
    if value == OsStr::new("set-source") {
        Ok(ExplorerAction::SetSource)
    } else if value == OsStr::new("set-destination") {
        Ok(ExplorerAction::SetDestination)
    } else if value == OsStr::new("copy") {
        Ok(ExplorerAction::Copy)
    } else if value == OsStr::new("paste") {
        Ok(ExplorerAction::Paste)
    } else {
        Err(ExplorerRequestError::new("Unknown Explorer action"))
    }
}

fn validate_paths(action: &ExplorerAction, paths: &[PathBuf]) -> Result<(), ExplorerRequestError> {
    if paths.is_empty() {
        return Err(ExplorerRequestError::new(
            "Explorer request requires at least one path",
        ));
    }
    if matches!(
        action,
        ExplorerAction::SetDestination | ExplorerAction::Paste
    ) && paths.len() != 1
    {
        return Err(ExplorerRequestError::new(
            "Explorer destination or paste action requires exactly one path",
        ));
    }

    for path in paths {
        let metadata = fs::metadata(path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                ExplorerRequestError::new(format!(
                    "Explorer path does not exist: {}",
                    path.display()
                ))
            } else {
                ExplorerRequestError::new(format!(
                    "Cannot inspect Explorer path {}: {error}",
                    path.display()
                ))
            }
        })?;
        reject_filesystem_links(path)?;
        if matches!(
            action,
            ExplorerAction::SetDestination | ExplorerAction::Paste
        ) && !metadata.is_dir()
        {
            return Err(ExplorerRequestError::new(
                "Explorer destination path must be a directory",
            ));
        }
    }

    Ok(())
}

fn reject_filesystem_links(path: &Path) -> Result<(), ExplorerRequestError> {
    for component_path in path.ancestors() {
        let metadata = fs::symlink_metadata(component_path).map_err(|error| {
            ExplorerRequestError::new(format!(
                "Cannot inspect Explorer path {}: {error}",
                component_path.display()
            ))
        })?;
        if metadata.file_type().is_symlink() {
            return Err(ExplorerRequestError::new(format!(
                "Filesystem link or reparse point is not allowed: {}",
                component_path.display()
            )));
        }
    }
    Ok(())
}


#[cfg(test)]
#[derive(Default)]
struct MemoryRegistry {
    values: Mutex<std::collections::HashMap<(String, String), String>>,
    fail_on_write: Option<usize>,
    fail_on_inspect: Option<String>,
    writes: Mutex<usize>,
}
#[cfg(test)]
impl MemoryRegistry {
    fn failing_on_write(write: usize) -> Self {
        Self {
            fail_on_write: Some(write),
            ..Self::default()
        }
    }
}
#[cfg(test)]
impl RegistryAccess for MemoryRegistry {
    fn key_exists(&self, key: &str) -> Result<bool, RegistryAccessError> {
        if self.fail_on_inspect.as_deref() == Some(key) {
            return Err(RegistryAccessError::Other("simulated denial".into()));
        }
        Ok(self
            .values
            .lock()
            .unwrap()
            .keys()
            .any(|(candidate, _)| candidate == key || candidate.starts_with(&format!("{key}\\"))))
    }
    fn create_key(&self, _key: &str) -> Result<(), RegistryAccessError> {
        Ok(())
    }
    fn set_string(
        &self,
        key: &str,
        name: Option<&str>,
        value: &str,
    ) -> Result<(), RegistryAccessError> {
        let mut writes = self.writes.lock().unwrap();
        *writes += 1;
        if self.fail_on_write == Some(*writes) {
            return Err(RegistryAccessError::Other("simulated failure".into()));
        }
        self.values
            .lock()
            .unwrap()
            .insert((key.into(), name.unwrap_or("").into()), value.into());
        Ok(())
    }
    fn get_string(&self, key: &str, name: Option<&str>) -> Result<String, RegistryAccessError> {
        self.values
            .lock()
            .unwrap()
            .get(&(key.into(), name.unwrap_or("").into()))
            .cloned()
            .ok_or(RegistryAccessError::NotFound)
    }
    fn delete_tree(&self, key: &str) -> Result<(), RegistryAccessError> {
        self.values.lock().unwrap().retain(|(candidate, _), _| {
            candidate != key && !candidate.starts_with(&format!("{key}\\"))
        });
        Ok(())
    }
}

#[cfg(all(test, windows))]
struct TestRegistryNamespace {
    registry: WindowsRegistry,
    scope: RegistryScope,
}
#[cfg(all(test, windows))]
impl TestRegistryNamespace {
    fn new() -> Self {
        Self {
            registry: WindowsRegistry,
            scope: RegistryScope::new(format!(
                r"Software\OffloadKit\Phase13ATest\{}",
                uuid::Uuid::new_v4()
            )),
        }
    }
}
#[cfg(all(test, windows))]
impl Drop for TestRegistryNamespace {
    fn drop(&mut self) {
        let _ = RegistryAccess::delete_tree(&self.registry, &self.scope.base);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_file_drop_payload, build_registry_command, explorer_menus, explorer_verbs,
        install_with_registry, integration_status_with_registry, launch_requires_focus,
        owned_registry_keys, parse_explorer_activation, parse_explorer_request,
        prepare_request_with_clipboard, uninstall_with_registry,
        validate_paste_destination_with_probe, ExplorerAction, ExplorerActivation,
        ExplorerCopyAggregation, ExplorerEvent, ExplorerIntake, ExplorerLaunchQueue,
        ExplorerPendingState, ExplorerRequest, MemoryFileDropClipboard, MemoryRegistry,
        RegistryAccess, RegistryScope, SOURCE_QUIET_TIME,
    };
    #[cfg(windows)]
    use super::{NativeFileDropClipboard, TestRegistryNamespace};
    use std::ffi::OsString;
    use std::fs;
    use std::path::Path;
    use tempfile::tempdir;

    fn explorer_args(action: &str, paths: &[&Path]) -> Vec<OsString> {
        let mut args = vec![
            OsString::from("OffloadKit.exe"),
            OsString::from("--explorer-action"),
            OsString::from(action),
        ];
        for path in paths {
            args.push(OsString::from("--path"));
            args.push(path.as_os_str().to_owned());
        }
        args
    }

    fn finder_args(action: &str, paths: &[&Path]) -> Vec<OsString> {
        let mut args = vec![
            OsString::from("offloadkit"),
            OsString::from("--finder-action"),
            OsString::from(action),
        ];
        for path in paths {
            args.push(OsString::from("--path"));
            args.push(path.as_os_str().to_owned());
        }
        args
    }

    #[test]
    fn finder_actions_use_the_shared_request_model_and_preserve_unicode_paths() {
        let source = tempdir().unwrap();
        let destination = tempdir().unwrap();
        let selected = source.path().join("Thẻ nhớ A Việt Nam");
        fs::create_dir(&selected).unwrap();

        let cases = [
            ("set-source", ExplorerAction::SetSource, selected.as_path()),
            (
                "set-destination",
                ExplorerAction::SetDestination,
                destination.path(),
            ),
            ("copy", ExplorerAction::Copy, selected.as_path()),
            ("paste", ExplorerAction::Paste, destination.path()),
        ];

        let state = ExplorerPendingState::default();
        state.mark_frontend_ready();
        for (action, expected, path) in cases {
            let activation = parse_explorer_activation(finder_args(action, &[path]));
            let request = match &activation {
                ExplorerActivation::Request(request) => request,
                other => panic!("expected Finder request, got {other:?}"),
            };
            assert_eq!(request.action, expected);
            assert_eq!(request.paths, vec![path.to_path_buf()]);
            assert_eq!(state.enqueue(activation).len(), 1);
        }
    }

    #[test]
    fn finder_action_rejects_missing_path_and_malformed_action() {
        let missing = parse_explorer_request([
            OsString::from("offloadkit"),
            OsString::from("--finder-action"),
            OsString::from("set-source"),
        ])
        .unwrap_err();
        let temp = tempdir().unwrap();
        let malformed = parse_explorer_request(finder_args("launch", &[temp.path()])).unwrap_err();

        assert!(missing.to_string().contains("path"));
        assert!(malformed.to_string().contains("action"));
    }

    #[test]
    fn parses_set_source_with_unicode_and_spaces_exactly() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("Adobe Premiere Pro Tự động lưu");
        fs::create_dir(&path).unwrap();

        let request = parse_explorer_request(explorer_args("set-source", &[&path])).unwrap();

        assert_eq!(request.action, ExplorerAction::SetSource);
        assert_eq!(request.paths, vec![path]);
        assert!(!request.id.is_empty());
    }

    #[test]
    fn parses_set_destination() {
        let temp = tempdir().unwrap();

        let request =
            parse_explorer_request(explorer_args("set-destination", &[temp.path()])).unwrap();

        assert_eq!(request.action, ExplorerAction::SetDestination);
        assert_eq!(request.paths, vec![temp.path().to_path_buf()]);
    }

    #[test]
    fn parses_copy_and_paste_actions() {
        let temp = tempdir().unwrap();
        let file = temp.path().join("A001.mov");
        fs::write(&file, b"clip").unwrap();

        let copy = parse_explorer_request(explorer_args("copy", &[&file])).unwrap();
        let paste = parse_explorer_request(explorer_args("paste", &[temp.path()])).unwrap();

        assert_eq!(copy.action, ExplorerAction::Copy);
        assert_eq!(paste.action, ExplorerAction::Paste);
    }

    #[test]
    fn copy_preparation_deduplicates_paths_and_writes_file_drop_without_a_selection_payload() {
        let temp = tempdir().unwrap();
        let file = temp.path().join("A001.mov");
        fs::write(&file, b"clip").unwrap();
        let clipboard = MemoryFileDropClipboard::default();
        let request = parse_explorer_request(explorer_args("copy", &[&file, &file])).unwrap();

        let prepared = prepare_request_with_clipboard(request, &clipboard).unwrap();

        assert_eq!(prepared.action, ExplorerAction::Copy);
        assert_eq!(prepared.paths, vec![file.clone()]);
        assert!(prepared.source_selection.is_none());
        assert_eq!(clipboard.paths(), vec![file]);
    }

    #[test]
    fn paste_preparation_reads_file_drop_prunes_nested_paths_and_sets_destination() {
        let source = tempdir().unwrap();
        let destination = tempdir().unwrap();
        let folder = source.path().join("CARD_A");
        let nested = folder.join("DCIM").join("A001.mov");
        fs::create_dir_all(nested.parent().unwrap()).unwrap();
        fs::write(&nested, b"clip").unwrap();
        let clipboard = MemoryFileDropClipboard::with_paths(vec![folder.clone(), nested]);
        let request =
            parse_explorer_request(explorer_args("paste", &[destination.path()])).unwrap();

        let prepared = prepare_request_with_clipboard(request, &clipboard).unwrap();

        assert_eq!(prepared.action, ExplorerAction::Paste);
        assert_eq!(
            prepared.destination_path.as_deref(),
            Some(destination.path())
        );
        let selection = prepared.source_selection.unwrap();
        assert_eq!(selection.common_root(), source.path());
        assert_eq!(selection.selected_paths(), &[folder]);
    }

    #[test]
    fn paste_preparation_rejects_empty_file_drop_without_producing_a_request() {
        let destination = tempdir().unwrap();
        let clipboard = MemoryFileDropClipboard::default();
        let request =
            parse_explorer_request(explorer_args("paste", &[destination.path()])).unwrap();

        let error = prepare_request_with_clipboard(request, &clipboard).unwrap_err();

        assert!(error.to_string().contains("empty") || error.to_string().contains("File Drop"));
    }

    #[test]
    fn paste_destination_rejects_overlap_and_a_failed_write_probe() {
        let source = tempdir().unwrap();
        let selected = source.path().join("CARD_A");
        let nested_destination = selected.join("backup");
        fs::create_dir_all(&nested_destination).unwrap();
        let selection = crate::source_selection::SourceSelection::new(
            source.path().to_path_buf(),
            vec![selected],
        )
        .unwrap();

        let overlap =
            validate_paste_destination_with_probe(&selection, &nested_destination, |_| Ok(()))
                .unwrap_err();
        let destination = tempdir().unwrap();
        let unwritable =
            validate_paste_destination_with_probe(&selection, destination.path(), |_| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "simulated read-only destination",
                ))
            })
            .unwrap_err();

        assert!(overlap.to_string().contains("overlap"));
        assert!(unwritable.to_string().contains("writable"));
    }

    #[test]
    fn file_drop_payload_is_utf16_double_nul_terminated() {
        let paths = [Path::new(r"C:\Footage Việt\A001.mov")];
        let payload = build_file_drop_payload(&paths).unwrap();

        assert_eq!(u32::from_le_bytes(payload[0..4].try_into().unwrap()), 20);
        assert_eq!(i32::from_le_bytes(payload[16..20].try_into().unwrap()), 1);
        assert_eq!(&payload[payload.len() - 4..], &[0, 0, 0, 0]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_file_url_pasteboard_round_trips_and_rejects_non_file_content() {
        use objc2_app_kit::{NSPasteboard, NSPasteboardTypeFileURL, NSPasteboardTypeURL};
        use objc2_foundation::NSString;

        let temp = tempdir().unwrap();
        let first = temp.path().join("Thẻ nhớ A 001.mov");
        let second = temp.path().join("Âm thanh.wav");
        fs::write(&first, b"video").unwrap();
        fs::write(&second, b"audio").unwrap();
        let pasteboard = NSPasteboard::pasteboardWithUniqueName();

        super::native_file_drop::write_paths_to(&pasteboard, &[first.clone(), second.clone()])
            .unwrap();
        let read_back = super::native_file_drop::read_paths_from(&pasteboard).unwrap();
        assert_eq!(read_back.len(), 2);
        assert_eq!(
            fs::canonicalize(&read_back[0]).unwrap(),
            fs::canonicalize(&first).unwrap()
        );
        assert_eq!(
            fs::canonicalize(&read_back[1]).unwrap(),
            fs::canonicalize(&second).unwrap()
        );

        pasteboard.clearContents();
        assert!(pasteboard.setString_forType(
            &NSString::from_str("https://example.invalid/not-local"),
            unsafe { NSPasteboardTypeURL },
        ));
        let remote = super::native_file_drop::read_paths_from(&pasteboard).unwrap_err();
        assert!(remote.to_string().contains("file URL"));

        pasteboard.clearContents();
        assert!(pasteboard
            .setString_forType(&NSString::from_str(":// malformed local URL"), unsafe {
                NSPasteboardTypeFileURL
            },));
        let malformed = super::native_file_drop::read_paths_from(&pasteboard).unwrap_err();
        assert!(malformed.to_string().contains("file URL"));

        pasteboard.clearContents();
        let empty = super::native_file_drop::read_paths_from(&pasteboard).unwrap_err();
        assert!(empty.to_string().contains("file URL"));
    }

    #[test]
    fn copy_is_the_only_launch_that_does_not_bring_up_the_window() {
        let path = Path::new("copy");
        assert!(!launch_requires_focus(&explorer_args("copy", &[path])));
        assert!(!launch_requires_focus(&finder_args("copy", &[path])));
        for action in ["paste", "set-source", "set-destination"] {
            assert!(launch_requires_focus(&explorer_args(action, &[path])));
        }
        // An ordinary second launch, e.g. the desktop shortcut.
        assert!(launch_requires_focus(&[OsString::from("OffloadKit.exe")]));
    }

    fn source_request(path: &str) -> ExplorerActivation {
        ExplorerActivation::Request(ExplorerRequest::new(
            ExplorerAction::SetSource,
            vec![path.into()],
        ))
    }

    fn paths_of(activations: &[ExplorerActivation]) -> Vec<Vec<std::path::PathBuf>> {
        activations
            .iter()
            .map(|activation| match activation {
                ExplorerActivation::Request(request) => request.paths.clone(),
                other => panic!("expected request, got {other:?}"),
            })
            .collect()
    }

    #[test]
    fn multi_selected_source_is_emitted_once_after_the_selection_goes_quiet() {
        let mut intake = ExplorerIntake::default();
        let start = std::time::Instant::now();
        let gap = SOURCE_QUIET_TIME / 2;

        assert!(intake.quiet_time_left(start).is_none());
        for (index, name) in ["/card/a", "/card/b", "/card/c"].into_iter().enumerate() {
            let arrived = start + gap * index as u32;
            assert!(intake
                .accept(source_request(name), arrived, false)
                .is_empty());
            assert!(intake.flush_if_quiet(arrived + gap, false).is_empty());
        }
        let quiet = start + gap * 2 + SOURCE_QUIET_TIME;
        assert_eq!(intake.quiet_time_left(quiet), Some(std::time::Duration::ZERO));
        let ready = intake.flush_if_quiet(quiet, false);

        assert_eq!(
            paths_of(&ready),
            [["/card/a", "/card/b", "/card/c"].map(std::path::PathBuf::from)]
        );
        assert!(intake.quiet_time_left(quiet).is_none());
    }

    #[test]
    fn separate_source_requests_and_other_actions_do_not_join_the_batch() {
        let mut intake = ExplorerIntake::default();
        let start = std::time::Instant::now();
        intake.accept(source_request("/card/a"), start, false);

        // Queued behind a long Paste: handled late, but it arrived much later.
        let later = start + SOURCE_QUIET_TIME * 2;
        let first = intake.accept(source_request("/card/b"), later, false);
        let error = intake.accept(
            ExplorerActivation::Error(super::ExplorerErrorPayload {
                id: "bad-item".into(),
                message: "bad".into(),
            }),
            later,
            false,
        );
        let destination = ExplorerActivation::Request(ExplorerRequest::new(
            ExplorerAction::SetDestination,
            vec!["/backup".into()],
        ));
        let flushed = intake.accept(destination, later, false);

        assert_eq!(paths_of(&first), [[Path::new("/card/a")]]);
        assert!(matches!(error[..], [ExplorerActivation::Error(_)]));
        assert_eq!(
            paths_of(&flushed),
            [[Path::new("/card/b")], [Path::new("/backup")]]
        );
    }

    #[test]
    fn a_selection_is_kept_together_while_the_app_is_starting_up() {
        let mut intake = ExplorerIntake::default();
        let start = std::time::Instant::now();
        let slow = start + std::time::Duration::from_secs(10);
        intake.accept(source_request("/card/a"), start, true);
        assert!(intake.flush_if_quiet(slow, true).is_empty());
        intake.accept(source_request("/card/b"), slow, true);
        assert_eq!(
            paths_of(&intake.flush_if_quiet(slow + SOURCE_QUIET_TIME, false)),
            [[Path::new("/card/a"), Path::new("/card/b")]]
        );

        let copy = |path: &str| {
            ExplorerActivation::Request(ExplorerRequest::new(
                ExplorerAction::Copy,
                vec![path.into()],
            ))
        };
        intake.accept(copy("/card/a"), start, true);
        assert_eq!(
            paths_of(&intake.accept(copy("/card/b"), slow, true)),
            [[Path::new("/card/a"), Path::new("/card/b")]]
        );
    }

    #[cfg(windows)]
    #[test]
    fn two_cards_selected_together_become_one_source_each() {
        let mut intake = ExplorerIntake::default();
        let start = std::time::Instant::now();
        for path in [r"E:\", r"F:\", r"E:\DCIM"] {
            intake.accept(source_request(path), start, false);
        }

        let ready = intake.flush_if_quiet(start + SOURCE_QUIET_TIME, false);

        assert_eq!(
            paths_of(&ready),
            [
                vec![Path::new(r"E:\"), Path::new(r"E:\DCIM")],
                vec![Path::new(r"F:\")]
            ]
        );
    }

    #[test]
    fn launches_only_wait_in_the_queue_until_the_worker_takes_them() {
        let missing = Path::new("/definitely/missing");
        let (queue, launches) = ExplorerLaunchQueue::new(explorer_args("paste", &[missing]));
        queue.push(explorer_args("copy", &[missing]));

        let startup = launches.try_recv().unwrap();
        let second = launches.try_recv().unwrap();

        assert_eq!(startup.args, explorer_args("paste", &[missing]));
        assert_eq!(second.args, explorer_args("copy", &[missing]));
        assert!(matches!(
            parse_explorer_activation(startup.args),
            ExplorerActivation::Error(_)
        ));
    }

    #[test]
    fn startup_error_reaches_the_frontend_whichever_side_is_ready_first() {
        let error = || {
            ExplorerActivation::Error(super::ExplorerErrorPayload {
                id: "startup".into(),
                message: "bad path".into(),
            })
        };
        let prepared_first = ExplorerPendingState::default();
        assert!(prepared_first.enqueue(error()).is_empty());
        assert_eq!(prepared_first.mark_frontend_ready().len(), 1);

        let frontend_first = ExplorerPendingState::default();
        assert!(frontend_first.mark_frontend_ready().is_empty());
        assert_eq!(frontend_first.enqueue(error()).len(), 1);
    }

    #[test]
    fn rapid_copy_invocations_aggregate_and_later_copy_starts_a_new_selection() {
        let temp = tempdir().unwrap();
        let first_path = temp.path().join("A001.mov");
        let second_path = temp.path().join("A002.mov");
        fs::write(&first_path, b"one").unwrap();
        fs::write(&second_path, b"two").unwrap();
        let first = parse_explorer_request(explorer_args("copy", &[&first_path])).unwrap();
        let second = parse_explorer_request(explorer_args("copy", &[&second_path])).unwrap();
        let later = parse_explorer_request(explorer_args("copy", &[&second_path])).unwrap();
        let mut state = ExplorerCopyAggregation::default();
        let started = std::time::Instant::now();

        let first = state.merge_at(first, started, false);
        let combined = state.merge_at(
            second,
            started + std::time::Duration::from_millis(50),
            false,
        );
        let reset = state.merge_at(later, started + std::time::Duration::from_secs(5), false);

        assert_eq!(first.paths, vec![first_path.clone()]);
        assert_eq!(combined.paths, vec![first_path, second_path.clone()]);
        assert_eq!(reset.paths, vec![second_path]);
    }

    #[test]
    fn rejects_missing_path_argument() {
        let args = vec![
            OsString::from("OffloadKit.exe"),
            OsString::from("--explorer-action"),
            OsString::from("set-source"),
        ];

        let error = parse_explorer_request(args).unwrap_err();

        assert!(error.to_string().contains("path"));
    }

    #[test]
    fn rejects_unknown_action() {
        let temp = tempdir().unwrap();

        let error = parse_explorer_request(explorer_args("launch", &[temp.path()])).unwrap_err();

        assert!(error.to_string().contains("action"));
    }

    #[test]
    fn accepts_repeated_paths_up_to_one_hundred() {
        let temp = tempdir().unwrap();
        let paths = vec![temp.path(); 100];

        let request = parse_explorer_request(explorer_args("set-source", &paths)).unwrap();

        assert_eq!(request.paths.len(), 100);
    }

    #[test]
    fn rejects_more_than_one_hundred_paths() {
        let temp = tempdir().unwrap();
        let paths = vec![temp.path(); 101];

        let error = parse_explorer_request(explorer_args("set-source", &paths)).unwrap_err();

        assert!(error.to_string().contains("100"));
    }

    #[cfg(windows)]
    #[test]
    fn drive_root_from_explorer_gets_its_backslash_back() {
        use std::ffi::OsStr;
        assert_eq!(super::explorer_path(OsStr::new("D:\"")), Path::new("D:\\"));
        assert_eq!(
            super::explorer_path(OsStr::new("D:\\DCIM")),
            Path::new("D:\\DCIM")
        );
    }

    #[test]
    fn rejects_empty_path() {
        let args = vec![
            OsString::from("OffloadKit.exe"),
            OsString::from("--explorer-action"),
            OsString::from("set-source"),
            OsString::from("--path"),
            OsString::new(),
        ];

        let error = parse_explorer_request(args).unwrap_err();

        assert!(error.to_string().contains("empty"));
    }

    #[test]
    fn rejects_nonexistent_path() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("missing");

        let error = parse_explorer_request(explorer_args("set-source", &[&path])).unwrap_err();

        assert!(error.to_string().contains("does not exist"));
    }

    #[test]
    fn destination_requires_exactly_one_directory() {
        let temp = tempdir().unwrap();
        let other = tempdir().unwrap();
        let file = temp.path().join("clip.mov");
        fs::write(&file, b"test").unwrap();

        let file_error =
            parse_explorer_request(explorer_args("set-destination", &[&file])).unwrap_err();
        let count_error = parse_explorer_request(explorer_args(
            "set-destination",
            &[temp.path(), other.path()],
        ))
        .unwrap_err();

        assert!(file_error.to_string().contains("directory"));
        assert!(count_error.to_string().contains("exactly one"));
    }

    #[test]
    fn rejects_filesystem_links() {
        let temp = tempdir().unwrap();
        let target = temp.path().join("target");
        let link = temp.path().join("link");
        fs::create_dir(&target).unwrap();
        crate::path_safety::link_dir(&target, &link);

        let error = parse_explorer_request(explorer_args("set-source", &[&link])).unwrap_err();

        assert!(error.to_string().contains("link") || error.to_string().contains("reparse"));
    }

    #[test]
    fn non_explorer_startup_args_produce_no_event() {
        let activation = parse_explorer_activation([
            OsString::from("OffloadKit.exe"),
            OsString::from("--ordinary-flag"),
        ]);

        assert_eq!(activation, ExplorerActivation::None);
    }

    #[test]
    fn valid_secondary_args_produce_one_request_event() {
        let temp = tempdir().unwrap();

        let activation = parse_explorer_activation(explorer_args("set-source", &[temp.path()]));
        let state = ExplorerPendingState::default();
        assert!(state.mark_frontend_ready().is_empty());
        let events = state.enqueue(activation);

        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], ExplorerEvent::Request(_)));
    }

    #[test]
    fn duplicate_request_id_is_never_dispatched_twice() {
        let temp = tempdir().unwrap();
        let request = parse_explorer_request(explorer_args("set-source", &[temp.path()])).unwrap();
        let state = ExplorerPendingState::default();
        state.mark_frontend_ready();

        let first = state.enqueue(ExplorerActivation::Request(request.clone()));
        let duplicate_while_in_flight = state.enqueue(ExplorerActivation::Request(request.clone()));
        assert!(state.acknowledge(&request.id));
        let duplicate_after_ack = state.enqueue(ExplorerActivation::Request(request));

        assert_eq!(first.len(), 1);
        assert!(duplicate_while_in_flight.is_empty());
        assert!(duplicate_after_ack.is_empty());
    }

    #[test]
    fn invalid_secondary_args_produce_error_without_pending_request() {
        let activation = parse_explorer_activation([
            OsString::from("OffloadKit.exe"),
            OsString::from("--explorer-action"),
            OsString::from("copy"),
        ]);
        let state = ExplorerPendingState::default();
        state.mark_frontend_ready();

        let events = state.enqueue(activation);

        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], ExplorerEvent::Error(_)));
        assert_eq!(state.pending_request_count(), 0);
        assert_eq!(state.in_flight_request_count(), 0);
    }

    #[test]
    fn startup_request_waits_for_ready_and_acknowledgement() {
        let temp = tempdir().unwrap();
        let activation =
            parse_explorer_activation(explorer_args("set-destination", &[temp.path()]));
        let request_id = match &activation {
            ExplorerActivation::Request(request) => request.id.clone(),
            _ => panic!("expected request"),
        };
        let state = ExplorerPendingState::default();
        assert!(state.enqueue(activation).is_empty());

        assert_eq!(state.pending_request_count(), 1);
        let events = state.mark_frontend_ready();
        assert_eq!(events.len(), 1);
        assert_eq!(state.in_flight_request_count(), 1);
        assert!(state.acknowledge(&request_id));
        assert_eq!(state.in_flight_request_count(), 0);
    }

    #[test]
    fn registry_command_quotes_spaces_ampersand_unicode_and_quotes() {
        let executable = Path::new(r#"C:\Program Files\OffloadKit Việt & Test\Offload"Kit.exe"#);

        let command = build_registry_command(executable, &ExplorerAction::SetSource).unwrap();

        assert_eq!(
            command,
            r#""C:\Program Files\OffloadKit Việt & Test\Offload\"Kit.exe" --explorer-action set-source --path "%V""#
        );
    }

    #[test]
    fn registry_defines_copy_for_files_and_folders_and_paste_for_folder_targets() {
        let keys: Vec<&str> = explorer_verbs().iter().map(|verb| verb.key).collect();

        assert_eq!(keys.len(), 9);
        assert!(keys.contains(&r"Software\Classes\OffloadKit.FileMenu\shell\Copy"));
        assert!(keys.contains(&r"Software\Classes\OffloadKit.DirectoryMenu\shell\Copy"));
        assert!(keys.contains(&r"Software\Classes\OffloadKit.DirectoryMenu\shell\Paste"));
        assert!(keys.contains(&r"Software\Classes\OffloadKit.BackgroundMenu\shell\Paste"));
        let menus: Vec<&str> = explorer_menus().iter().map(|menu| menu.key).collect();
        assert!(menus.contains(&r"Software\Classes\*\shell\OffloadKit"));
        assert!(menus.contains(&r"Software\Classes\Directory\shell\OffloadKit"));
        assert!(menus.contains(&r"Software\Classes\Directory\Background\shell\OffloadKit"));
        assert!(menus.contains(&r"Software\Classes\Drive\shell\OffloadKit"));
    }

    #[test]
    fn multi_select_verbs_and_menus_stay_visible_above_fifteen_items() {
        let registry = MemoryRegistry::default();
        let scope = RegistryScope::new(r"Software\OffloadKit\Phase13AFake");
        install_with_registry(&registry, &scope, Path::new(r"C:\OffloadKit\OffloadKit.exe"))
            .unwrap();
        let model = |key: &str| {
            registry
                .get_string(&scope.qualify(key), Some("MultiSelectModel"))
                .unwrap()
        };

        for menu in explorer_menus() {
            assert_eq!(model(menu.key), "Player");
        }
        for verb in explorer_verbs() {
            let expected = if verb.single_selection {
                "Single"
            } else {
                "Player"
            };
            assert_eq!(model(verb.key), expected);
        }
    }

    #[test]
    fn status_reports_an_old_or_incomplete_menu_as_installed_but_unhealthy() {
        let registry = MemoryRegistry::default();
        let scope = RegistryScope::new(r"Software\OffloadKit\Phase13AFake");
        let executable = Path::new(r"C:\OffloadKit\OffloadKit.exe");
        let status = |executable| {
            let status = integration_status_with_registry(&registry, &scope, executable).unwrap();
            (status.installed, status.healthy)
        };
        assert_eq!(status(executable), (false, false));
        install_with_registry(&registry, &scope, executable).unwrap();
        assert_eq!(status(executable), (true, true));

        assert_eq!(
            status(Path::new(r"D:\Moved\OffloadKit.exe")),
            (true, false)
        );
        registry
            .delete_tree(&scope.qualify(r"Software\Classes\Drive\shell\OffloadKit"))
            .unwrap();
        assert_eq!(status(executable), (true, false));
    }

    #[test]
    fn uninstaller_hook_removes_exactly_the_keys_the_app_owns() {
        let hook = include_str!("../windows/installer-hooks.nsh");
        let mut removed: Vec<&str> = hook
            .lines()
            .filter_map(|line| line.trim().strip_prefix("DeleteRegKey HKCU \""))
            .map(|key| key.trim_end_matches('"'))
            .collect();
        let mut owned: Vec<&str> = owned_registry_keys().collect();
        removed.sort_unstable();
        owned.sort_unstable();

        assert_eq!(removed, owned);
        assert_eq!(hook.matches("DeleteReg").count(), owned.len());
    }

    #[test]
    fn registry_install_groups_commands_under_one_menu_and_removes_legacy_verbs() {
        let registry = MemoryRegistry::default();
        let scope = RegistryScope::new(r"Software\OffloadKit\Phase13AFake");
        let executable = Path::new(r"C:\OffloadKit\OffloadKit.exe");
        let legacy = scope.qualify(r"Software\Classes\*\shell\OffloadKit.Copy");
        registry
            .set_string(&legacy, None, "old flat command")
            .unwrap();

        let status = install_with_registry(&registry, &scope, executable).unwrap();

        assert!(status.healthy);
        assert_eq!(status.matching_commands, 9);
        assert!(registry.get_string(&legacy, None).is_err());
        let parent = scope.qualify(r"Software\Classes\*\shell\OffloadKit");
        assert_eq!(registry.get_string(&parent, None).unwrap(), "OffloadKit");
        assert_eq!(
            registry
                .get_string(&parent, Some("ExtendedSubCommandsKey"))
                .unwrap(),
            "OffloadKit.FileMenu"
        );
        let command = scope.qualify(r"Software\Classes\OffloadKit.FileMenu\shell\Copy\command");
        assert_eq!(
            registry.get_string(&command, None).unwrap(),
            build_registry_command(executable, &ExplorerAction::Copy).unwrap()
        );

        uninstall_with_registry(&registry, &scope, executable).unwrap();
        assert!(registry.get_string(&parent, None).is_err());
        assert!(registry.get_string(&command, None).is_err());
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "replaces the real Windows clipboard and leaves an inspectable temp smoke tree"]
    fn phase13b_real_windows_file_drop_and_selected_copy_smoke() {
        use crate::checksum::{hash_file, ChecksumAlgorithm};
        use crate::copy_engine::{
            run_copy_core_with_selection, ProgressPayload, ProgressSink, VerificationMode,
        };
        use crate::organize::OrganizeSettings;
        use std::sync::atomic::AtomicBool;

        struct NoopSink;
        impl ProgressSink for NoopSink {
            fn on_scan(&self, _total_files: u64, _total_bytes: u64) {}
            fn on_progress(&self, _payload: ProgressPayload) {}
        }

        let smoke_root = std::env::temp_dir().join(format!(
            "OffloadKit-Phase13B-Smoke-{}",
            uuid::Uuid::new_v4()
        ));
        let source = smoke_root.join("source");
        let destination = smoke_root.join("destination");
        let selected_folder = source.join("CARD_A");
        let selected_video = selected_folder.join("DCIM").join("A001.mov");
        let selected_audio = source.join("AUDIO").join("A001.wav");
        let unselected = source.join("PRIVATE").join("leave.txt");
        fs::create_dir_all(selected_video.parent().unwrap()).unwrap();
        fs::create_dir_all(selected_audio.parent().unwrap()).unwrap();
        fs::create_dir_all(unselected.parent().unwrap()).unwrap();
        fs::create_dir_all(&destination).unwrap();
        fs::write(&selected_video, b"phase13b selected video bytes").unwrap();
        fs::write(&selected_audio, b"phase13b selected audio bytes").unwrap();
        fs::write(&unselected, b"must remain source-only").unwrap();

        let copy =
            parse_explorer_request(explorer_args("copy", &[&selected_folder, &selected_audio]))
                .unwrap();
        let copy = prepare_request_with_clipboard(copy, &NativeFileDropClipboard).unwrap();
        assert_eq!(copy.paths.len(), 2);

        let paste = parse_explorer_request(explorer_args("paste", &[&destination])).unwrap();
        let paste = prepare_request_with_clipboard(paste, &NativeFileDropClipboard).unwrap();
        let selection = paste.source_selection.unwrap();
        let outcome = run_copy_core_with_selection(
            &NoopSink,
            "phase13b-real-smoke".to_string(),
            &selection,
            &destination,
            &AtomicBool::new(false),
            crate::copy_engine::CopyOptions::new(
                VerificationMode::SourceAndDestination,
                ChecksumAlgorithm::Sha1,
                "Phase13B Smoke",
                &OrganizeSettings::default(),
                false,
                false,
                None,
            ),
        );

        let destination_video = destination.join("CARD_A").join("DCIM").join("A001.mov");
        let destination_audio = destination.join("AUDIO").join("A001.wav");
        let source_video_hash = hash_file(&selected_video, ChecksumAlgorithm::Sha1).unwrap();
        let destination_video_hash =
            hash_file(&destination_video, ChecksumAlgorithm::Sha1).unwrap();
        let source_audio_hash = hash_file(&selected_audio, ChecksumAlgorithm::Sha1).unwrap();
        let destination_audio_hash =
            hash_file(&destination_audio, ChecksumAlgorithm::Sha1).unwrap();

        assert!(!outcome.cancelled);
        assert!(outcome.failed_files.is_empty());
        assert_eq!(outcome.files_copied, 2);
        assert_eq!(outcome.verified_files.len(), 2);
        assert_eq!(outcome.mhl_entries.len(), 2);
        assert!(outcome.missing_files.is_empty());
        assert_eq!(source_video_hash, destination_video_hash);
        assert_eq!(source_audio_hash, destination_audio_hash);
        assert!(selected_video.exists());
        assert!(selected_audio.exists());
        assert!(unselected.exists());
        assert!(!destination.join("PRIVATE").exists());

        println!("SMOKE_ROOT={}", smoke_root.display());
        println!("SOURCE_VIDEO={}", selected_video.display());
        println!("DESTINATION_VIDEO={}", destination_video.display());
        println!("VIDEO_SHA1={source_video_hash}");
        println!("SOURCE_AUDIO={}", selected_audio.display());
        println!("DESTINATION_AUDIO={}", destination_audio.display());
        println!("AUDIO_SHA1={source_audio_hash}");
        println!("SOURCE_PRESERVED=true");
        println!("UNSELECTED_DESTINATION_ABSENT=true");
    }

    #[cfg(windows)]
    #[test]
    fn registry_install_writes_all_verbs_and_reads_back_healthy() {
        let namespace = TestRegistryNamespace::new();
        let executable = Path::new(r"C:\Program Files\OffloadKit Việt & Test\OffloadKit.exe");

        let installed = install_with_registry(&namespace.registry, &namespace.scope, executable)
            .expect("install should succeed");
        let status =
            integration_status_with_registry(&namespace.registry, &namespace.scope, executable)
                .expect("status should succeed");

        assert!(installed.installed);
        assert!(status.healthy);
        assert_eq!(status.matching_commands, 9);
        for verb in explorer_verbs() {
            let command_key = namespace.scope.qualify(&format!("{}\\command", verb.key));
            let command = namespace.registry.get_string(&command_key, None).unwrap();
            assert_eq!(
                command,
                build_registry_command(executable, &verb.action).unwrap()
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn partial_registry_install_is_unhealthy() {
        let namespace = TestRegistryNamespace::new();
        let executable = Path::new(r"C:\OffloadKit\OffloadKit.exe");
        install_with_registry(&namespace.registry, &namespace.scope, executable).unwrap();
        let missing = namespace
            .scope
            .qualify(r"Software\Classes\OffloadKit.DirectoryMenu\shell\SetDestination\command");
        namespace.registry.delete_tree(&missing).unwrap();

        let status =
            integration_status_with_registry(&namespace.registry, &namespace.scope, executable)
                .unwrap();

        assert!(status.installed);
        assert!(!status.healthy);
        assert_eq!(status.matching_commands, 8);
    }

    #[test]
    fn failed_registry_install_rolls_back_keys_created_by_that_attempt() {
        let registry = MemoryRegistry::failing_on_write(7);
        let scope = RegistryScope::new("Software\\OffloadKit\\Phase13AFake");
        let executable = Path::new(r"C:\OffloadKit\OffloadKit.exe");

        let error = install_with_registry(&registry, &scope, executable).unwrap_err();

        assert!(error.message.contains("rolled back"));
        for verb in explorer_verbs() {
            assert!(!registry.key_exists(&scope.qualify(verb.key)).unwrap());
        }
        for menu in explorer_menus() {
            assert!(!registry.key_exists(&scope.qualify(menu.key)).unwrap());
        }
    }

    #[test]
    fn install_that_cannot_inspect_a_key_rolls_back_too() {
        let scope = RegistryScope::new("Software\\OffloadKit\\Phase13AFake");
        let registry = MemoryRegistry {
            fail_on_inspect: Some(scope.qualify(explorer_verbs()[2].key)),
            ..MemoryRegistry::default()
        };

        let error =
            install_with_registry(&registry, &scope, Path::new(r"C:\OffloadKit\OffloadKit.exe"))
                .unwrap_err();

        assert!(error.message.contains("rolled back"));
        assert!(registry.values.lock().unwrap().is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn registry_uninstall_is_idempotent_and_preserves_unrelated_keys() {
        let namespace = TestRegistryNamespace::new();
        let executable = Path::new(r"C:\OffloadKit\OffloadKit.exe");
        let unrelated = namespace
            .scope
            .qualify(r"Software\Classes\Directory\shell\AnotherApp.Command");
        namespace
            .registry
            .set_string(&unrelated, None, "Keep me")
            .unwrap();
        install_with_registry(&namespace.registry, &namespace.scope, executable).unwrap();

        let first = uninstall_with_registry(&namespace.registry, &namespace.scope, executable)
            .expect("first uninstall should succeed");
        let second = uninstall_with_registry(&namespace.registry, &namespace.scope, executable)
            .expect("second uninstall should succeed");

        assert!(!first.installed);
        assert!(!second.installed);
        assert_eq!(
            namespace.registry.get_string(&unrelated, None).unwrap(),
            "Keep me"
        );
    }
}
