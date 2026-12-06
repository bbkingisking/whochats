mod appearance;
mod assets;
mod fonts;
#[cfg(target_os = "linux")]
mod tray;
mod ui;
use anyhow::{Context, Result};
use gpui_kit::{
    component::{Root, Theme, ThemeMode},
    *,
};
use std::path::PathBuf;
use whochats::worker::{self, Settings};

fn open_engine() -> Result<(whochats::backend::Engine, PathBuf)> {
    #[cfg(feature = "simulator")]
    {
        let directory = std::env::var_os("WHOCHATS_SIMULATOR_DATA_DIR").map(PathBuf::from);
        let engine = whochats::backend::Engine::preview(directory.as_deref())?;
        let state_file = engine
            .simulator_directory()
            .context("Simulator workspace is missing")?
            .join("frontend-state.json");
        Ok((engine, state_file))
    }
    #[cfg(not(feature = "simulator"))]
    {
        let data_dir = whochats::backend::default_data_dir()?;
        let state_file = std::env::var_os("WHOCHATS_STATE_FILE")
            .map(PathBuf::from)
            .map(Ok)
            .unwrap_or_else(whochats::state::default_path)?;
        let engine = whochats::backend::Engine::open(&data_dir)
            .with_context(|| format!("Could not open backend at {}", data_dir.display()))?;
        Ok((engine, state_file))
    }
}
fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    anyhow::ensure!(
        std::env::args_os().len() == 1,
        "Whochats does not accept command-line arguments"
    );
    let colors = appearance::PALETTE;
    let (engine, state_file) = open_engine()?;
    let (connection, session) = worker::start(Settings {
        backend: engine.backend(),
        state_file,
    })?;
    #[cfg(target_os = "linux")]
    let _tray = match tray::Service::start() {
        Ok(service) => Some(service),
        Err(error) => {
            eprintln!("Could not start Whochats tray: {error:#}");
            None
        }
    };
    #[cfg(target_os = "linux")]
    let unread = _tray.as_ref().map(tray::Service::unread);
    let application = gpui_kit::application().with_assets(assets::Assets);
    application.run(move |cx| {
        if let Err(error) = fonts::init(cx) {
            eprintln!("Could not load bundled fonts: {error:#}");
            cx.quit();
            return;
        }
        gpui_kit::init(cx);
        #[cfg(target_os = "linux")]
        if let Some(unread) = unread {
            cx.set_global(unread);
        }
        cx.set_app_identity("org.whochats", "Whochats");
        Theme::change(ThemeMode::Dark, None, cx);
        Theme::update(cx, |theme| {
            theme.colors.background = rgb(0x181616).into();
            theme.colors.foreground = rgb(0xffffff).into();
            theme.colors.border = rgb(0x302d2d).into();
            theme.colors.input = rgb(0x211f1f).into();
            theme.colors.caret = rgb(0xffffff).into();
            theme.colors.selection = rgb(colors.accent).into();
            theme.colors.primary = rgb(colors.accent).into();
            theme.colors.ring = rgb(colors.accent).into();
            theme.colors.popover = rgb(0x0d0c0c).into();
            theme.colors.popover_foreground = rgb(0xffffff).into();
            theme.colors.accent = rgb(colors.selected_message).into();
            theme.colors.accent_foreground = rgb(0xffffff).into();
            theme.colors.muted_foreground = rgb(0xffffff).into();
            theme.colors.scrollbar = rgba(0x18161600).into();
            theme.colors.scrollbar_thumb = rgb(0x4b4844).into();
            theme.colors.scrollbar_thumb_hover = rgb(0x716e61).into();
        });
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        let options = WindowOptions {
            app_id: Some("org.whochats".into()),
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(1080.), px(760.)),
                cx,
            ))),
            window_min_size: Some(size(px(720.), px(480.))),
            titlebar: Some(TitlebarOptions {
                title: Some("Whochats".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        if let Err(error) = cx.open_window(options, move |window, cx| {
            let view = cx.new(|cx| ui::ChatWindow::new(connection, colors, window, cx));
            cx.new(|cx| Root::new(view, window, cx))
        }) {
            eprintln!("Could not open Whochats: {error}");
            cx.quit();
        }
        cx.activate(true);
    });
    drop(session);
    drop(engine);
    Ok(())
}
