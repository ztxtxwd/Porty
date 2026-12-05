#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

//! Porty desktop entry point.
//!
//! Owns the Tokio runtime that powers `pw-core` and bridges it into GPUI's
//! foreground executor. The runtime is moved into the application callback so
//! it stays alive for the entire UI session.

mod app;
mod ports_view;
mod theme;

use std::borrow::Cow;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use gpui::{
    px, size, App, AppContext as _, Application, AssetSource, Bounds, SharedString, WindowBounds,
    WindowOptions,
};
use gpui_component::{Root, TitleBar};
use pw_core::{config, Porty};

/// Embedded Lucide icon set, keyed by gpui-component's `icons/<name>.svg` paths.
struct Assets;

macro_rules! embedded_icons {
    ($($name:literal),* $(,)?) => {
        fn embedded_icon(path: &str) -> Option<&'static [u8]> {
            match path {
                $(
                    concat!("icons/", $name, ".svg") => {
                        Some(include_bytes!(concat!(
                            "../../../assets/icons/",
                            $name,
                            ".svg"
                        )) as &'static [u8])
                    }
                )*
                _ => None,
            }
        }
    };
}

embedded_icons![
    "arrow-down",
    "arrow-left",
    "arrow-right",
    "arrow-up",
    "check",
    "chevron-down",
    "chevron-left",
    "chevron-right",
    "chevron-up",
    "chevrons-up-down",
    "circle-check",
    "circle-x",
    "close",
    "copy",
    "ellipsis",
    "ellipsis-vertical",
    "external-link",
    "globe",
    "inbox",
    "info",
    "loader-circle",
    "minus",
    "moon",
    "pause",
    "play",
    "plus",
    "refresh-cw",
    "search",
    "settings",
    "settings-2",
    "sort-ascending",
    "sort-descending",
    "sun",
    "trash-2",
    "triangle-alert",
    "user",
];

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        Ok(embedded_icon(path).map(Cow::Borrowed))
    }

    fn list(&self, _path: &str) -> Result<Vec<SharedString>> {
        // Icons are addressed directly by gpui-component; no directory listing
        // is needed at runtime.
        Ok(Vec::new())
    }
}

fn main() {
    let (log_path, _log_guard) = init_logging();
    install_panic_hook(log_path.clone());

    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        os = std::env::consts::OS,
        arch = std::env::consts::ARCH,
        log = %log_path.display(),
        "Porty starting"
    );

    // GPUI invokes the `Application::run` closure once and drops it right
    // after, so a runtime owned by that closure would be shut down as soon as
    // the window opens and every later `spawn` would be silently discarded.
    // The network runtime must live for the whole process, hence the leak.
    let runtime: &'static tokio::runtime::Runtime = Box::leak(Box::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("porty-net")
            .enable_all()
            .build()
            .expect("failed to start the Porty network runtime"),
    ));

    let settings_path = config::default_settings_path();
    tracing::info!(settings = %settings_path.display(), "loading settings");
    let service = runtime
        .block_on(async { Porty::open(runtime.handle().clone(), settings_path.clone()) })
        .expect("failed to initialize Porty");
    tracing::info!(hosts = service.hosts().len(), "engine ready");

    let application = Application::new().with_assets(Assets);
    let theme_preference = service.theme_preference();

    // macOS does not start a second process when an already-running app is
    // launched again (Dock icon, Finder, `open`): AppKit asks the running
    // instance to reopen instead. Closing the last window does not quit GPUI,
    // so without this handler the app would linger in the Dock with no way to
    // get its window back until the process was killed.
    application.on_reopen({
        let service = service.clone();
        let runtime_handle = runtime.handle().clone();
        move |cx| {
            let _runtime_guard = runtime_handle.enter();
            reopen_main_window(cx, service.clone());
        }
    });

    application.run(move |cx| {
        // Keep the Tokio runtime alive and make it the thread-local context.
        // UI callbacks run on this thread; code that needs to spawn must find
        // the runtime here (the engine also spawns via an explicit handle).
        let _runtime_guard = runtime.enter();

        gpui_component::init(cx);
        theme::apply_at_startup(theme_preference, cx);
        app::init(cx);

        if let Err(err) = open_main_window(cx, service.clone()) {
            tracing::error!("could not open the main window: {err:#}");
        }
    });
}

/// Window options shared by the first launch and later reopens.
fn main_window_options(cx: &App) -> WindowOptions {
    let bounds = Bounds::centered(None, size(px(1200.), px(780.)), cx);
    #[allow(unused_mut)]
    let mut options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitleBar::title_bar_options()),
        window_min_size: Some(size(px(940.), px(560.))),
        app_id: Some("porty".to_string()),
        ..Default::default()
    };
    // On Linux the custom TitleBar draws the window controls itself.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        options.window_decorations = Some(gpui::WindowDecorations::Client);
    }
    options
}

/// Open the workspace window and bring the application to the front. The
/// engine lives outside the window, so a reopened window keeps every active
/// forwarding rule and SSH session.
fn open_main_window(cx: &mut App, service: Arc<Porty>) -> Result<()> {
    let options = main_window_options(cx);
    let handle = cx.open_window(options, move |window, cx| {
        let service = service.clone();
        let view = cx.new(|cx| app::PortyApp::new(service, window, cx));
        cx.new(|cx| Root::new(view, window, cx))
    })?;
    cx.activate(true);
    tracing::info!(window = ?handle.window_id(), "main window opened");
    Ok(())
}

/// Handle a reopen request from the Dock or Finder. When a window still
/// exists (e.g. it was minimized) bring it forward; otherwise build a fresh
/// one on top of the running engine.
fn reopen_main_window(cx: &mut App, service: Arc<Porty>) {
    if let Some(handle) = cx.windows().first().copied() {
        if handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
        {
            cx.activate(true);
            return;
        }
    }

    tracing::info!("no window left; reopening the main window");
    if let Err(err) = open_main_window(cx, service) {
        tracing::error!("could not reopen the main window: {err:#}");
    }
}

/// Log to `Porty/logs/porty.log` because GUI-subsystem builds have no visible
/// stderr when launched from Explorer or Finder. Override verbosity with
/// `RUST_LOG=debug`. The guard must live for the whole process so the writer
/// flushes on exit.
fn init_logging() -> (PathBuf, tracing_appender::non_blocking::WorkerGuard) {
    let base = config::config_dir().join("logs");
    let dir = match std::fs::create_dir_all(&base) {
        Ok(()) => base,
        Err(err) => {
            eprintln!("could not create {}: {err}", base.display());
            std::env::temp_dir()
        }
    };

    let appender = tracing_appender::rolling::never(&dir, "porty.log");
    let (writer, guard) = tracing_appender::non_blocking(appender);
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(writer)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "porty=info,pw_core=info,info".into()),
        )
        .init();
    (dir.join("porty.log"), guard)
}

/// Record panics (message, source location, backtrace) before the process
/// exits. A release build has no console, so this is the only diagnostic that
/// survives a crash.
fn install_panic_hook(log_path: PathBuf) {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let report = format!(
            "\n===== PANIC =====\nthread: {}\n{}\n\n{}\n===== END PANIC =====\n",
            std::thread::current().name().unwrap_or("<unnamed>"),
            info,
            std::backtrace::Backtrace::force_capture()
        );
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
        {
            let _ = file.write_all(report.as_bytes());
            let _ = file.flush();
        }
        default_hook(info);
    }));
}
