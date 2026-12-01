//! Imagine Me Here Please - desktop app.
//!
//! A Tauri shell around the same UI and API as `imhp serve`, without a server:
//! the window loads `imhp://localhost/` and every request to that private
//! scheme is handed straight to the shared axum router in-process. Nothing
//! listens on a network port, so no access token is needed.
//!
//! Desktop extras: native Save dialog for GPX export, a tray menu (pause /
//! resume / stop / quit), closing the window keeps a running spoof going in the
//! tray, and quitting always returns the phone to its real GPS.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![forbid(unsafe_code)]

use std::sync::Arc;

use axum::Router;
use imhp_core::api::{self, Access, App, AppConfig, Saver};
use imhp_core::{device, library, session};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder, WindowEvent};
use tauri_plugin_dialog::DialogExt;
use tower::ServiceExt;

const SCHEME: &str = "imhp";
const MAIN: &str = "main";

/// The page's URL under our private scheme (Tauri's per-platform convention).
fn start_url() -> tauri::Url {
    #[cfg(windows)]
    let url = "https://imhp.localhost/";
    #[cfg(not(windows))]
    let url = "imhp://localhost/";
    url.parse().expect("static URL")
}

/// Shared state managed by Tauri.
struct State {
    app: Arc<App>,
    router: Router,
}

fn main() {
    let filter = tracing_subscriber::EnvFilter::try_from_env("IMHP_LOG").unwrap_or_else(|_| "warn".into());
    tracing_subscriber::fmt().with_env_filter(filter).with_target(false).init();

    let tauri_app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .register_asynchronous_uri_scheme_protocol(SCHEME, |ctx, request, responder| {
            let Some(state) = ctx.app_handle().try_state::<State>() else {
                return responder.respond(error_response(503, "starting up"));
            };
            let router = state.router.clone();
            tauri::async_runtime::spawn(async move {
                responder.respond(handle(router, request).await);
            });
        })
        .setup(|tauri_app| {
            let handle = tauri_app.handle().clone();
            let app = App::new(AppConfig {
                selector: device::Selector::default(),
                opts: session::Options::default(),
                library_path: library::default_path()?,
                access: Access::Desktop,
                saver: Some(native_saver(handle.clone())),
            })?;
            tauri_app.manage(State { router: api::router(app.clone()), app });

            WebviewWindowBuilder::new(tauri_app, MAIN, WebviewUrl::CustomProtocol(start_url()))
                .title("Imagine Me Here Please")
                .inner_size(1280.0, 820.0)
                .min_inner_size(720.0, 480.0)
                .use_https_scheme(true)
                .build()?;

            build_tray(&handle)?;
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window while a phone is being spoofed keeps it going in the tray.
            if let WindowEvent::CloseRequested { api, .. } = event
                && let Some(state) = window.try_state::<State>()
                && tauri::async_runtime::block_on(state.app.any_spoofing())
            {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .build(tauri::generate_context!())
        .expect("failed to build the app");

    tauri_app.run(|handle, event| match event {
        // Always return phones to real GPS before exiting.
        RunEvent::Exit => {
            if let Some(state) = handle.try_state::<State>() {
                tauri::async_runtime::block_on(state.app.shutdown());
            }
        }
        #[cfg(target_os = "macos")]
        RunEvent::Reopen { .. } => show_main(handle),
        _ => {}
    });
}

/// Hands a webview request to the shared router and converts the response back.
async fn handle(router: Router, request: tauri::http::Request<Vec<u8>>) -> tauri::http::Response<Vec<u8>> {
    let (parts, body) = request.into_parts();
    // Path only: never log query strings.
    let (method, path) = (parts.method.clone(), parts.uri.path().to_owned());
    let req = axum::http::Request::from_parts(parts, axum::body::Body::from(body));
    let Ok(res) = router.oneshot(req).await;
    tracing::debug!("{method} {path} -> {}", res.status());
    let (parts, body) = res.into_parts();
    match axum::body::to_bytes(body, 64 * 1024 * 1024).await {
        Ok(bytes) => tauri::http::Response::from_parts(parts, bytes.to_vec()),
        Err(_) => error_response(500, "response too large"),
    }
}

fn error_response(status: u16, msg: &str) -> tauri::http::Response<Vec<u8>> {
    tauri::http::Response::builder()
        .status(status)
        .header("content-type", "text/plain; charset=utf-8")
        .body(msg.as_bytes().to_vec())
        .expect("static response")
}

/// GPX export via the OS Save dialog (webview "downloads" don't work in apps).
fn native_saver(handle: AppHandle) -> Saver {
    Arc::new(move |name, bytes| {
        let handle = handle.clone();
        Box::pin(async move {
            let picked = tauri::async_runtime::spawn_blocking(move || {
                handle.dialog().file().set_file_name(name).add_filter("GPX route", &["gpx"]).blocking_save_file()
            })
            .await?;
            let Some(file) = picked else { return Ok(None) };
            let path = file.into_path()?;
            tokio::fs::write(&path, bytes).await?;
            Ok(Some(path))
        })
    })
}

fn show_main(handle: &AppHandle) {
    if let Some(w) = handle.get_webview_window(MAIN) {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

fn build_tray(handle: &AppHandle) -> tauri::Result<()> {
    let show = MenuItem::with_id(handle, "show", "Show window", true, None::<&str>)?;
    let pause = MenuItem::with_id(handle, "pause", "Pause all", true, None::<&str>)?;
    let resume = MenuItem::with_id(handle, "resume", "Resume all", true, None::<&str>)?;
    let stop = MenuItem::with_id(handle, "stop", "Stop spoofing (real GPS)", true, None::<&str>)?;
    let quit = MenuItem::with_id(handle, "quit", "Quit", true, None::<&str>)?;
    let sep = || PredefinedMenuItem::separator(handle);
    let menu = Menu::with_items(handle, &[&show, &sep()?, &pause, &resume, &stop, &sep()?, &quit])?;

    let mut tray = TrayIconBuilder::with_id("imhp")
        .tooltip("Imagine Me Here Please")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(|handle, event| {
            let app = handle.state::<State>().app.clone();
            match event.id().as_ref() {
                "show" => show_main(handle),
                "pause" => {
                    tauri::async_runtime::spawn(async move { app.pause_all(true).await });
                }
                "resume" => {
                    tauri::async_runtime::spawn(async move { app.pause_all(false).await });
                }
                "stop" => {
                    tauri::async_runtime::spawn(async move { app.stop_all().await });
                }
                // Exit runs RunEvent::Exit, which restores real GPS.
                "quit" => handle.exit(0),
                _ => {}
            }
        });
    if let Some(icon) = handle.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(handle)?;
    Ok(())
}
