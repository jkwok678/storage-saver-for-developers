// Prevents an extra console window on Windows in release.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod ai;
mod backend;
mod browse;
mod crumbs;
mod developer;
mod disclaimer;
mod diskmap;
mod folder_scan;
mod format;
mod icons;
mod largest;
mod locale;
mod paths;
mod settings;
mod shell;
mod state;
#[cfg(test)]
mod test_support;
mod theme;
mod updates;

use std::sync::Arc;

use gpui_kit::{
    App, Bounds, KeyBinding, Menu, MenuItem, TitlebarOptions, WindowBounds, WindowOptions, actions,
    prelude::*, px, size,
};

use backend::CoreBackend;
use shell::Shell;
use state::AppState;
use updates::{GitHubReleases, Updates};

actions!(storage_saver, [OpenSettings, Quit]);

const TITLE: &str = "Storage Saver";
const QUIT_KEY: &str = if cfg!(target_os = "macos") {
    "cmd-q"
} else {
    "ctrl-q"
};
const SETTINGS_KEY: &str = if cfg!(target_os = "macos") {
    "cmd-,"
} else {
    "ctrl-,"
};

fn main() {
    // A folder to open can be given as the first argument.
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| paths::Os::current().start_path().into());

    gpui_kit::application()
        .with_assets(icons::Assets)
        .run(move |cx: &mut App| {
            init(cx);
            let bounds = Bounds::centered(None, size(px(960.0), px(720.0)), cx);
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some(TITLE.into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let state = cx.new(|cx| AppState::new(Arc::new(CoreBackend), path, cx));
                    let source = Arc::new(GitHubReleases::default());
                    let updates = cx.new(|cx| Updates::new(source, state.clone(), cx));
                    cx.new(|cx| Shell::new(state, updates, window, cx))
                },
            )
            .detach_and_log_err(cx);
            cx.activate(true);
        });
}

/// Everything the app sets up before its window opens.
fn init(cx: &mut App) {
    set_macos_dock_icon();
    gpui_kit::init(cx);
    theme::init(cx);
    cx.on_action(|_: &Quit, cx| cx.quit());
    cx.bind_keys([
        KeyBinding::new(QUIT_KEY, Quit, None),
        KeyBinding::new(SETTINGS_KEY, OpenSettings, None),
    ]);
    cx.set_menus([Menu::new(TITLE).items([
        MenuItem::action("Settings…", OpenSettings),
        MenuItem::separator(),
        MenuItem::action("Quit Storage Saver", Quit),
    ])]);
    cx.on_window_closed(|cx, _| {
        if cx.windows().is_empty() {
            cx.quit();
        }
    })
    .detach();
}

/// Set the macOS Dock icon when running as a bare binary (e.g. `cargo run`) outside a `.app`
/// bundle, where macOS otherwise shows the generic `exec` icon.
#[cfg(target_os = "macos")]
fn set_macos_dock_icon() {
    use objc2::{AnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;

    if is_bundled_macos_app() {
        return;
    }
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    const ICON_PNG: &[u8] = include_bytes!("../assets/app-icons/icon.png");
    let data = NSData::with_bytes(ICON_PNG);
    let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    // SAFETY: `image` is a valid `NSImage` and we are on the main thread.
    unsafe {
        app.setApplicationIconImage(Some(&image));
    }
}

#[cfg(target_os = "macos")]
fn is_bundled_macos_app() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(macos_dir) = exe.parent() else {
        return false;
    };
    let Some(contents_dir) = macos_dir.parent() else {
        return false;
    };
    let Some(bundle_dir) = contents_dir.parent() else {
        return false;
    };
    macos_dir.file_name().is_some_and(|n| n == "MacOS")
        && contents_dir.file_name().is_some_and(|n| n == "Contents")
        && bundle_dir.extension().is_some_and(|e| e == "app")
}

#[cfg(not(target_os = "macos"))]
fn set_macos_dock_icon() {}
