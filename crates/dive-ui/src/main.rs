mod app;
mod icons;
mod ipc_client;
mod text_input;

use app::DiveApp;
use gpui::{
    App, Bounds, KeyBinding, TitlebarOptions, WindowBounds, WindowOptions, actions, point,
    prelude::*, px, size,
};
use gpui_platform::application;
use ipc_client::IpcClient;
use std::path::PathBuf;

actions!(dive_app, [Quit, HideApp]);

fn resolve_data_dir() -> PathBuf {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--data-dir" {
            if let Some(dir) = args.next() {
                return PathBuf::from(dir);
            }
        }
    }
    if let Ok(env_dir) = std::env::var("DIVE_DATA_DIR") {
        if !env_dir.trim().is_empty() {
            return PathBuf::from(env_dir);
        }
    }
    PathBuf::from(".dive")
}

fn main() {
    let data_dir = resolve_data_dir();
    let ipc = IpcClient::new(data_dir);

    application().run(move |cx: &mut App| {
        text_input::bind_input_keys(cx);
        app::bind_workspace_keys(cx);
        cx.bind_keys([
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("cmd-h", HideApp, None),
        ]);
        cx.on_action(|_: &Quit, cx| cx.quit());
        cx.on_action(|_: &HideApp, cx| cx.hide());

        let bounds = Bounds::centered(None, size(px(1220.0), px(790.0)), cx);
        let ipc_clone = ipc.clone();
        let opening = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: None,
                    appears_transparent: true,
                    traffic_light_position: Some(point(px(16.0), px(16.0))),
                }),
                ..Default::default()
            },
            move |window, cx| cx.new(|cx| DiveApp::new(ipc_clone, window, cx)),
        );

        cx.spawn(async move |cx| {
            let window = opening.await?;
            cx.update(|cx| {
                let _ = window.update(cx, |app, window, cx| {
                    app.focus_prompt(window, cx);
                    cx.activate(true);
                });
            });
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    });
}
