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
    #[cfg(any(windows, target_os = "macos"))]
    let startup_activation = explorer_integration::prepare_explorer_activation(
        explorer_integration::parse_explorer_activation(std::env::args_os()),
    );
    #[cfg(not(any(windows, target_os = "macos")))]
    let startup_activation = explorer_integration::ExplorerActivation::None;

    let copy_aggregation =
        explorer_integration::ExplorerCopyAggregationState::new(&startup_activation);
    let builder = tauri::Builder::default().manage(copy_aggregation).manage(
        explorer_integration::ExplorerPendingState::new(startup_activation),
    );

    #[cfg(any(windows, target_os = "macos"))]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
        explorer_integration::handle_secondary_instance(app, args);
    }));

    builder
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(copy_engine::JobRegistry::default())
        .setup(|app| {
            disks::start_watcher(app.handle().clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::list_disks,
            commands::get_volume_signature,
            commands::cancel_copy,
            commands::resolve_broken_media,
            commands::start_transfer_group,
            commands::start_media_scan,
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
