use std::sync::Arc;

use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_opener::OpenerExt;
use uuid::Uuid;

use crate::{
    engine::DownloadManager,
    model::{CompletionOptions, DownloadRecord, DownloadStatus},
};

pub const PROGRESS_WINDOW: &str = "progress-";

#[tauri::command]
pub async fn get_download(
    manager: State<'_, Arc<DownloadManager>>,
    id: Uuid,
) -> Result<DownloadRecord, String> {
    manager
        .get_download(id)
        .await
        .map(DownloadRecord::public_view)
}

#[tauri::command]
pub async fn show_download_progress(
    app: AppHandle,
    manager: State<'_, Arc<DownloadManager>>,
    id: Uuid,
) -> Result<(), String> {
    let record = manager.watch_progress(id).await?;
    show_progress(&app, &record).await
}

/// The progress window's width and height, then its smallest width and height. It fits the
/// transfer and its controls, and is taller while it shows connection details.
fn progress_size(details: bool) -> [f64; 4] {
    if details {
        [500.0, 756.0, 440.0, 420.0]
    } else {
        [500.0, 520.0, 440.0, 420.0]
    }
}

async fn show_progress(app: &AppHandle, record: &DownloadRecord) -> Result<(), String> {
    if crate::shutdown_started(app) {
        return Err("The app is shutting down.".into());
    }
    let id = record.id;
    let label = format!("{PROGRESS_WINDOW}{id}");
    if let Some(window) = app.get_webview_window(&label) {
        window.show().map_err(|error| error.to_string())?;
        window.unminimize().map_err(|error| error.to_string())?;
        return window.set_focus().map_err(|error| error.to_string());
    }
    // A torrent's file list and peers need more room.
    let [width, height, min_width, min_height] = if record.torrent.is_some() {
        [640.0, 800.0, 540.0, 470.0]
    } else {
        progress_size(
            app.state::<Arc<DownloadManager>>()
                .settings()
                .await
                .progress_details,
        )
    };
    let _creation =
        crate::begin_window_creation(app).ok_or_else(|| "The app is shutting down.".to_string())?;
    let window = tauri::WebviewWindowBuilder::new(
        app,
        label,
        tauri::WebviewUrl::App(format!("index.html?progress={id}").into()),
    )
    .title(&record.file_name)
    .inner_size(width, height)
    .min_inner_size(min_width, min_height)
    .center()
    .build()
    .map_err(|error| error.to_string())?;
    if crate::shutdown_started(app) {
        window.destroy().map_err(|error| error.to_string())?;
        return Err("The app is shutting down.".into());
    }
    Ok(())
}

/// Grows or shrinks the calling progress window for its details, and opens later ones the same way.
#[tauri::command]
pub async fn set_progress_details(
    window: tauri::WebviewWindow,
    manager: State<'_, Arc<DownloadManager>>,
    details: bool,
) -> Result<(), String> {
    let [width, height, min_width, min_height] = progress_size(details);
    window
        .set_min_size(Some(tauri::LogicalSize::new(min_width, min_height)))
        .map_err(|error| error.to_string())?;
    window
        .set_size(tauri::LogicalSize::new(width, height))
        .map_err(|error| error.to_string())?;
    manager
        .patch_settings(serde_json::json!({"progressDetails":details}))
        .await
        .map(|_| ())
}

#[tauri::command]
pub async fn set_download_completion_options(
    manager: State<'_, Arc<DownloadManager>>,
    id: Uuid,
    options: CompletionOptions,
) -> Result<DownloadRecord, String> {
    manager
        .set_completion_options(id, options)
        .await
        .map(DownloadRecord::public_view)
}

#[tauri::command]
pub async fn open_download(
    app: AppHandle,
    manager: State<'_, Arc<DownloadManager>>,
    id: Uuid,
) -> Result<(), String> {
    let record = manager.get_download(id).await?;
    if record.status != DownloadStatus::Completed
        && !record.torrent.as_ref().is_some_and(|t| t.selected_ready)
    {
        return Err("Wait for the download to finish before opening the file.".into());
    }
    let destination =
        crate::platform::normalize_shell_path(std::path::Path::new(&record.destination));
    app.opener()
        .open_path(destination.to_string_lossy().into_owned(), None::<&str>)
        .map_err(|error| error.to_string())
}

pub async fn on_completion(app: &AppHandle, record: &DownloadRecord) {
    let manager = app.state::<Arc<DownloadManager>>();
    let _completion = manager.completion_guard().await;
    let options = record.completion_options.clone();
    let paused = if options.turn_off_computer {
        match manager.prepare_power_action().await {
            Ok(paused) => paused,
            Err(message) => {
                let _ = app.emit(
                    "fetchrail://completion-error",
                    serde_json::json!({"id":record.id,"message":message}),
                );
                return;
            }
        }
    } else {
        Vec::new()
    };
    #[cfg(windows)]
    let result = tauri::async_runtime::spawn_blocking(move || completion_actions(&options)).await;
    #[cfg(target_os = "linux")]
    let result: Result<Result<(), String>, String> =
        Ok(crate::platform::completion_actions(&options).await);
    let error = match result {
        Ok(Ok(())) => None,
        Ok(Err(error)) => Some(error),
        Err(error) => Some(error.to_string()),
    };
    if let Some(message) = error {
        if record.completion_options.turn_off_computer {
            manager.recover_power_action(paused).await;
        }
        let _ = app.emit(
            "fetchrail://completion-error",
            serde_json::json!({ "id": record.id, "message": message }),
        );
    }
    if record.completion_options.show_complete_dialog && record.progress_requested {
        if let Err(message) = show_progress(app, record).await {
            let _ = app.emit(
                "fetchrail://completion-error",
                serde_json::json!({ "id": record.id, "message": message }),
            );
        }
    } else if !record.completion_options.show_complete_dialog {
        if let Some(window) = app.get_webview_window(&format!("{PROGRESS_WINDOW}{}", record.id)) {
            let _ = window.destroy();
        }
    }
    if record.completion_options.exit_app {
        app.exit(0);
    }
}

#[cfg(windows)]
fn completion_actions(options: &CompletionOptions) -> Result<(), String> {
    use std::os::windows::process::CommandExt;

    if !options.hang_up && !options.turn_off_computer {
        return Ok(());
    }
    if crate::platform::test_root()?.is_some() {
        return Err("Machine actions are disabled in isolated application fixtures.".into());
    }
    let system = std::path::PathBuf::from(
        std::env::var_os("SystemRoot").ok_or("Windows system directory was not found.")?,
    )
    .join("System32");
    if options.hang_up {
        let output = std::process::Command::new(system.join("rasdial.exe"))
            .arg("/disconnect")
            .creation_flags(0x08000000)
            .output()
            .map_err(|error| format!("Could not disconnect the modem: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "Could not disconnect the modem: {}",
                String::from_utf8_lossy(&output.stdout).trim()
            ));
        }
    }
    if options.turn_off_computer {
        let mut command = std::process::Command::new(system.join("shutdown.exe"));
        command.args(["/s", "/t", "0"]).creation_flags(0x08000000);
        if options.force_shutdown {
            command.arg("/f");
        }
        let output = command
            .output()
            .map_err(|error| format!("Could not shut down Windows: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "Could not shut down Windows: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
    }
    Ok(())
}
