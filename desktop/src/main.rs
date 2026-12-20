#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(any(windows, target_os = "linux"))]
mod tun_launcher;

use std::{sync::Arc, time::Duration};
use tauri::{
    Manager, WebviewUrl, WebviewWindowBuilder,
    menu::{Menu, MenuItem},
    tray::TrayIconBuilder,
};

fn main() {
    let args = std::env::args().collect::<Vec<_>>();
    if args.get(1).is_some_and(|arg| arg == "mcp-bridge") {
        let url = args
            .windows(2)
            .find(|pair| pair[0] == "--url")
            .map(|pair| pair[1].as_str())
            .unwrap_or("http://127.0.0.1:19081/mcp");
        let token = std::env::var("EASEGRESS_TASK_TOKEN").expect("set EASEGRESS_TASK_TOKEN");
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(eg_gateway::discovery::bridge(url, &token))
            .expect("MCP bridge failed");
        return;
    }
    tauri::Builder::default()
        .setup(|app| {
            let directory = std::env::var_os("EASEGRESS_DATA_DIR")
                .map(std::path::PathBuf::from)
                .unwrap_or(app.path().app_local_data_dir()?);
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            std::fs::create_dir_all(&directory)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
            }
            let path = directory.join("admin.token");
            let token = if path.exists() {
                std::fs::read_to_string(&path)?.trim().to_owned()
            } else {
                let token = format!(
                    "{}{}",
                    uuid::Uuid::new_v4().simple(),
                    uuid::Uuid::new_v4().simple()
                );
                use std::io::Write;
                let mut options = std::fs::OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600);
                }
                let mut file = options.open(&path)?;
                file.write_all(token.as_bytes())?;
                file.sync_all()?;
                token
            };
            let storage = Arc::new(eg_storage::Storage::open(&directory.join("easegress.db"))?);
            let snapshot = storage
                .active_snapshot()?
                .unwrap_or_else(eg_core::Snapshot::empty);
            let runtime =
                eg_gateway::Runtime::new(snapshot, storage, token.clone(), None, false, false)?;
            runtime.enable_system_proxy()?;
            #[cfg(any(windows, target_os = "linux"))]
            tun_launcher::configure(&runtime)?;
            let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
            app.manage(stop_tx);
            let mut events = runtime.events.subscribe();
            app.manage(runtime.clone());
            let event_runtime = runtime.clone();
            let gateway_app = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                if let Err(error) = eg_gateway::serve(
                    runtime,
                    "127.0.0.1:19080".parse().unwrap(),
                    "127.0.0.1:19081".parse().unwrap(),
                    stop_rx,
                )
                .await
                {
                    eprintln!("Easegress failed to start: {error}");
                    gateway_app.exit(1);
                }
            });
            let url = url::Url::parse(&format!("http://127.0.0.1:19080/#token={token}"))?;
            let open = MenuItem::with_id(app, "open", "Open control tower", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit Easegress", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open, &quit])?;
            let pixels = (0..32)
                .flat_map(|y| {
                    (0..32).flat_map(move |x| {
                        let ink = (8..=24).contains(&x)
                            && ((6..=9).contains(&y)
                                || (14..=17).contains(&y)
                                || (23..=26).contains(&y))
                            || (6..=10).contains(&x) && (6..=26).contains(&y);
                        if ink {
                            [255, 255, 255, 255]
                        } else {
                            [0, 0, 0, 0]
                        }
                    })
                })
                .collect::<Vec<u8>>();
            TrayIconBuilder::new()
                .icon_templated(tauri::image::Image::new_owned(pixels, 32, 32))
                .tooltip("Easegress · AI traffic gateway")
                .menu(&menu)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "open" => {
                        if let Some(window) = app.get_webview_window("main") {
                            let _ = window.show();
                            let _ = window.set_focus();
                        }
                    }
                    "quit" => {
                        if let Some(runtime) = app.try_state::<Arc<eg_gateway::Runtime>>() {
                            if let Some(tun) = runtime.desktop_tun.get() {
                                tun.stop();
                            }
                            if let Err(error) = eg_gateway::system_proxy::restore_platform(&runtime)
                            {
                                eprintln!("System proxy restoration: {}", error.1);
                            }
                        }
                        if let Some(stop) = app.try_state::<tokio::sync::watch::Sender<bool>>() {
                            let _ = stop.send(true);
                        }
                        app.exit(0);
                    }
                    _ => {}
                })
                .build(app)?;
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                // Give the embedded server a chance to bind before loading its first page.
                for _ in 0..100 {
                    if tokio::net::TcpStream::connect("127.0.0.1:19080")
                        .await
                        .is_ok()
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                let window = WebviewWindowBuilder::new(&handle, "main", WebviewUrl::External(url))
                    .title("Easegress")
                    .inner_size(1280.0, 860.0)
                    .min_inner_size(720.0, 600.0)
                    .on_navigation(|url| {
                        url.scheme() == "http"
                            && url.host_str() == Some("127.0.0.1")
                            && url.port() == Some(19080)
                    })
                    .build();
                if let Ok(window) = window {
                    let on_close = window.clone();
                    window.on_window_event(move |event| {
                        if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                            api.prevent_close();
                            let _ = on_close.hide();
                        }
                    });
                }
                while let Ok(event) = events.recv().await {
                    if event["kind"] == "approval" && event["approval"]["state"] == "pending" {
                        if let Some(window) = handle.get_webview_window("approval") {
                            let _ = window.show();
                            let _ = window.set_focus();
                        } else {
                            let url = url::Url::parse(&format!(
                                "http://127.0.0.1:19080/?approval=1#token={token}"
                            ))
                            .unwrap();
                            let _ = WebviewWindowBuilder::new(
                                &handle,
                                "approval",
                                WebviewUrl::External(url),
                            )
                            .title("Easegress · approval required")
                            .inner_size(580.0, 620.0)
                            .resizable(true)
                            .always_on_top(true)
                            .on_navigation(|url| {
                                url.scheme() == "http"
                                    && url.host_str() == Some("127.0.0.1")
                                    && url.port() == Some(19080)
                            })
                            .build();
                        }
                    }
                    if event["kind"] == "approval_decided" {
                        if event_runtime.storage.approvals().is_ok_and(|approvals| {
                            !approvals
                                .iter()
                                .any(|approval| approval["state"] == "pending")
                        }) {
                            if let Some(window) = handle.get_webview_window("approval") {
                                let _ = window.close();
                            }
                        }
                    }
                }
            });
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("Easegress desktop runtime failed");
}
