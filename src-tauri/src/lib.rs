mod atomic_file;
mod cascade;
mod checksum;
mod commands;
mod copy_engine;
mod dedup;
mod disks;
mod eject;
pub mod explorer_integration;
mod fanout;
mod file_drop;
pub mod finder_integration;
mod media_scan;
mod metadata;
mod mhl;
mod network_drive;
mod organize;
mod path_safety;
mod pdf_font;
mod power;
mod presets;
mod queue;
mod reports;
mod source_selection;
mod transfer_log;
mod volume_rename;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let (launch_queue, launches) =
        explorer_integration::ExplorerLaunchQueue::new(std::env::args_os());
    let builder = tauri::Builder::default()
        .manage(launch_queue)
        .manage(explorer_integration::ExplorerPendingState::default());

    #[cfg(any(windows, target_os = "macos"))]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
        explorer_integration::handle_secondary_instance(app, args);
    }));

    #[cfg(target_os = "macos")]
    let builder = builder.menu(menu_with_guarded_quit).on_menu_event(quit_from_menu);

    builder
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(copy_engine::JobRegistry::default())
        .setup(|app| {
            explorer_integration::spawn_explorer_worker(app.handle().clone(), launches);
            disks::start_watcher(app.handle().clone());
            #[cfg(windows)]
            if let Some(window) = tauri::Manager::get_webview_window(app, "main") {
                file_drop::answer_dropped_files(&window)?;
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                confirm_close_during_transfer(window, api);
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::list_disks,
            commands::get_volume_signature,
            commands::cancel_copy,
            commands::resolve_broken_media,
            commands::start_transfer_group,
            commands::start_media_scan,
            commands::cancel_media_scan,
            commands::save_preset,
            commands::list_presets,
            commands::delete_preset,
            commands::list_transfer_logs,
            commands::eject_disk,
            commands::rename_disk,
            commands::map_network_drive,
            commands::disconnect_network_drive,
            commands::set_prevent_sleep,
            commands::set_queue_mode,
            commands::generate_report,
            commands::verify_mhl,
            commands::plan_mhl_repair,
            commands::repair_mhl_entry,
            commands::verify_mhls_in_folder,
            file_drop::dropped_paths,
            explorer_integration::explorer_frontend_ready,
            explorer_integration::acknowledge_explorer_request,
            explorer_integration::install_explorer_integration,
            explorer_integration::uninstall_explorer_integration,
            explorer_integration::explorer_integration_status,
            finder_integration::install_finder_integration,
            finder_integration::uninstall_finder_integration,
            finder_integration::finder_integration_status
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(any(target_os = "macos", test))]
const QUIT_MENU_ID: &str = "guarded-quit";

/// The standard menu, except that Quit closes the window. The system's own
/// Quit item (Cmd+Q) ends the app without `CloseRequested`, and so without
/// asking about a running transfer.
#[cfg(any(target_os = "macos", test))]
#[cfg_attr(test, allow(dead_code))]
fn menu_with_guarded_quit<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> tauri::Result<tauri::menu::Menu<R>> {
    use tauri::menu::{Menu, MenuItem};

    let menu = Menu::default(app)?;
    let items = menu.items()?;
    if let Some(app_menu) = items.first().and_then(|item| item.as_submenu()) {
        // Quit is the last entry of the application menu.
        let count = app_menu.items()?.len();
        app_menu.remove_at(count.saturating_sub(1))?;
        app_menu.append(&MenuItem::with_id(
            app,
            QUIT_MENU_ID,
            "Thoát OffloadKit",
            true,
            Some("Cmd+Q"),
        )?)?;
    }
    Ok(menu)
}

#[cfg(any(target_os = "macos", test))]
#[cfg_attr(test, allow(dead_code))]
fn quit_from_menu<R: tauri::Runtime>(app: &tauri::AppHandle<R>, event: tauri::menu::MenuEvent) {
    use tauri::Manager;

    if event.id() == QUIT_MENU_ID {
        for window in app.webview_windows().values() {
            let _ = window.close();
        }
    }
}

/// Closing the window ends the process and every running copy with it, so ask
/// first while a job is queued or running.
fn confirm_close_during_transfer(window: &tauri::Window, api: &tauri::CloseRequestApi) {
    use tauri::Manager;
    use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

    if !window
        .state::<copy_engine::JobRegistry>()
        .has_active_jobs()
    {
        return;
    }
    api.prevent_close();
    let window = window.clone();
    window
        .dialog()
        .message("Đang có lượt truyền chưa xong. Đóng ứng dụng sẽ dừng ngay các lượt truyền này.")
        .title("OffloadKit")
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom(
            "Vẫn đóng".to_string(),
            "Tiếp tục truyền".to_string(),
        ))
        .show({
            let window = window.clone();
            move |close| {
                if close {
                    let _ = window.destroy();
                }
            }
        });
}
