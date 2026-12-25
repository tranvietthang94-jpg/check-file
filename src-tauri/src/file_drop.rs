//! The real paths behind files dropped from Explorer or Finder.
//!
//! The webview hides them from the page. Tauri's own drop event would give
//! them, but on Windows it replaces the HTML5 drags the app uses for disks.

use std::path::PathBuf;

/// The paths of the drop the page has just received. Windows answers through
/// `answer_dropped_files` instead, because there only the page holds the files.
#[tauri::command]
pub fn dropped_paths() -> Result<Vec<PathBuf>, String> {
    #[cfg(target_os = "macos")]
    return crate::explorer_integration::read_drag_paths().map_err(|error| error.to_string());
    #[cfg(not(target_os = "macos"))]
    Err("this webview cannot read dropped paths".to_string())
}

/// Replies `{ droppedPaths }` to every message the page sends with `File`
/// objects attached.
#[cfg(windows)]
pub fn answer_dropped_files(window: &tauri::WebviewWindow) -> tauri::Result<()> {
    window.with_webview(|webview| {
        if let Err(error) = unsafe { windows_webview::listen(&webview.controller()) } {
            eprintln!("cannot read files dropped from Explorer: {error}");
        }
    })
}

#[cfg(windows)]
mod windows_webview {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2Controller, ICoreWebView2File, ICoreWebView2ObjectCollectionView,
        ICoreWebView2WebMessageReceivedEventArgs2,
    };
    use webview2_com::{take_pwstr, WebMessageReceivedEventHandler};
    use windows_core::{Interface, Result, HSTRING, PWSTR};

    pub unsafe fn listen(controller: &ICoreWebView2Controller) -> Result<()> {
        let handler = WebMessageReceivedEventHandler::create(Box::new(|webview, args| {
            let (Some(webview), Some(args)) = (webview, args) else {
                return Ok(());
            };
            let args = args.cast::<ICoreWebView2WebMessageReceivedEventArgs2>()?;
            // Tauri's own messages carry no objects.
            let Ok(files) = args.AdditionalObjects() else {
                return Ok(());
            };
            // An empty list still answers, so the page can say it did not work.
            let paths = paths_of(&files).unwrap_or_default();
            let reply = serde_json::json!({ "droppedPaths": paths }).to_string();
            webview.PostWebMessageAsJson(&HSTRING::from(reply))
        }));
        controller
            .CoreWebView2()?
            .add_WebMessageReceived(&handler, &mut 0)
    }

    unsafe fn paths_of(files: &ICoreWebView2ObjectCollectionView) -> Result<Vec<String>> {
        let mut count = 0;
        files.Count(&mut count)?;
        (0..count)
            .map(|index| {
                let file = files.GetValueAtIndex(index)?.cast::<ICoreWebView2File>()?;
                let mut path = PWSTR::null();
                file.Path(&mut path)?;
                Ok(take_pwstr(path))
            })
            .collect()
    }
}
