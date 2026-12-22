mod app;
mod appearance;
mod browser;
mod composer_triggers;
mod diff;
mod environments;
mod icons;
mod ipc_client;
mod keybindings;
mod markdown;
mod selectable_text;
mod ssh_setup;
mod terminal;
mod text_input;

use app::DiveApp;
use gpui::{
    App, Bounds, TitlebarOptions, WindowBounds, WindowOptions, actions, point, prelude::*, px, size,
};
use gpui_platform::application;
use ipc_client::IpcClient;
use keybindings::KeybindingStore;
use std::path::PathBuf;

actions!(dive_app, [Quit, HideApp]);

fn resolve_data_dir() -> PathBuf {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--data-dir"
            && let Some(dir) = args.next()
        {
            return PathBuf::from(dir);
        }
    }
    if let Ok(env_dir) = std::env::var("DIVE_DATA_DIR")
        && !env_dir.trim().is_empty()
    {
        return PathBuf::from(env_dir);
    }
    PathBuf::from(".dive")
}

fn main() {
    let data_dir = resolve_data_dir();
    let keybindings = KeybindingStore::load(&data_dir);
    let ipc = IpcClient::new(data_dir);

    application().run(move |cx: &mut App| {
        keybindings.apply_all(cx);
        cx.on_action(|_: &Quit, cx| cx.quit());
        cx.on_action(|_: &HideApp, cx| cx.hide());

        let bounds = Bounds::centered(None, size(px(1260.0), px(810.0)), cx);
        let ipc_clone = ipc.clone();
        let kb_clone = keybindings.clone();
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
            move |window, cx| cx.new(|cx| DiveApp::new(ipc_clone, kb_clone, window, cx)),
        );

        cx.spawn(async move |cx| {
            let window = opening.await?;
            cx.update(|cx| {
                let win_esc = window;
                cx.on_action(move |action: &app::EscapeAction, cx| {
                    let _ = win_esc.update(cx, |app, window, cx| {
                        app.on_escape(action, window, cx);
                    });
                });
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
