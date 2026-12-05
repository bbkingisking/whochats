mod appearance;
mod assets;
mod fonts;
#[cfg(target_os = "linux")]
mod tray;
mod ui;
use anyhow::Result;
use clap::Parser;
use gpui_kit::{
    component::{Root, Theme, ThemeMode},
    *,
};
use std::path::PathBuf;
use whochats::worker::{self, Settings};

#[derive(Parser)]
#[command(version, about = "A personal native WeChat client")]
struct Args {
    /// Kanagawa Dragon accent.
    #[arg(long, value_enum, default_value_t = appearance::Accent::Rose)]
    accent: appearance::Accent,
    /// Multiply accent saturation while preserving hue and lightness (0 to 3).
    #[arg(long, default_value_t = 1.6, value_parser = parse_saturation)]
    accent_saturation: f32,
    /// Weight of message body text; surrounding interface typography stays unchanged.
    #[arg(long, default_value_t = 500, value_parser = clap::value_parser!(u16).range(100..=900))]
    message_font_weight: u16,
    /// Narrow sidebar and smaller minimum window size for compact desktops.
    #[arg(long)]
    compact: bool,
    #[arg(long, default_value = if cfg!(feature = "simulator") { "Whochats Simulator" } else { "Whochats" })]
    window_title: String,
    #[cfg(not(feature = "simulator"))]
    /// Override this client's private draft and recovery journal.
    #[arg(long, env = "WHOCHATS_STATE_FILE")]
    state_file: Option<PathBuf>,
    #[cfg(not(feature = "simulator"))]
    /// Directory holding the account registry, encrypted profiles, and backend keys.
    #[arg(long, env = "WHOCHATS_DATA_DIR")]
    data_dir: Option<PathBuf>,
    #[cfg_attr(feature = "simulator", arg(default_value = "preview"))]
    #[arg(long, env = "WHOCHATS_ACCOUNT")]
    account: Option<String>,
    /// Numeric loopback address of an externally running wx-dev upstream.
    #[cfg(feature = "simulator")]
    #[arg(long, env = "WHOCHATS_SIMULATOR_ADDRESS",
        requires_all = ["simulator_token_file", "simulator_data_dir"])]
    simulator_address: Option<std::net::SocketAddr>,
    /// File containing the upstream's simulator-token (not its hub-token).
    #[cfg(feature = "simulator")]
    #[arg(
        long,
        env = "WHOCHATS_SIMULATOR_TOKEN_FILE",
        requires = "simulator_address"
    )]
    simulator_token_file: Option<PathBuf>,
    /// Number of synthetic direct conversations to populate in the self-contained preview.
    #[cfg(feature = "simulator")]
    #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u32).range(0..=500), conflicts_with = "simulator_address")]
    simulator_contacts: u32,
    /// Preserve simulator data here; otherwise the self-contained preview uses a temporary workspace.
    #[cfg(feature = "simulator")]
    #[arg(long, env = "WHOCHATS_SIMULATOR_DATA_DIR")]
    simulator_data_dir: Option<PathBuf>,
}

fn open_engine(args: &Args) -> Result<(whochats::backend::Engine, PathBuf)> {
    #[cfg(feature = "simulator")]
    if let Some(address) = args.simulator_address {
        let directory = args
            .simulator_data_dir
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("--simulator-data-dir is required"))?;
        let token = args
            .simulator_token_file
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("--simulator-token-file is required"))?;
        let engine = whochats::backend::Engine::open_simulator(directory, address, token)?;
        return Ok((engine, directory.join("frontend-state.json")));
    }
    #[cfg(feature = "simulator")]
    {
        let engine = whochats::backend::Engine::preview(
            args.simulator_data_dir.as_deref(),
            args.account.as_deref().unwrap_or("preview"),
        )?;
        engine.seed_preview_contacts(
            args.account.as_deref().unwrap_or("preview"),
            args.simulator_contacts,
        )?;
        let state_file = engine
            .simulator_directory()
            .unwrap()
            .join("frontend-state.json");
        Ok((engine, state_file))
    }
    #[cfg(not(feature = "simulator"))]
    {
        let data_dir = args
            .data_dir
            .clone()
            .map(Ok)
            .unwrap_or_else(whochats::backend::default_data_dir)?;
        let state_file = args
            .state_file
            .clone()
            .map(Ok)
            .unwrap_or_else(whochats::state::default_path)?;
        Ok((whochats::backend::Engine::open(&data_dir)?, state_file))
    }
}
fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let args = Args::parse();
    let colors = args.accent.palette(args.accent_saturation);
    let (engine, state_file) = open_engine(&args)?;
    let (connection, session) = worker::start(Settings {
        backend: engine.backend(),
        state_file,
        account: args.account,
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
                if args.compact {
                    size(px(560.), px(490.))
                } else {
                    size(px(1080.), px(760.))
                },
                cx,
            ))),
            window_min_size: Some(if args.compact {
                size(px(500.), px(350.))
            } else {
                size(px(720.), px(480.))
            }),
            titlebar: Some(TitlebarOptions {
                title: Some(args.window_title.clone().into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        if let Err(error) = cx.open_window(options, move |window, cx| {
            let view = cx.new(|cx| {
                ui::ChatWindow::new(
                    connection,
                    colors,
                    FontWeight(args.message_font_weight as f32),
                    args.compact,
                    args.window_title.clone(),
                    window,
                    cx,
                )
            });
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

fn parse_saturation(value: &str) -> std::result::Result<f32, String> {
    let saturation: f32 = value.parse().map_err(|_| "expected a number from 0 to 3")?;
    if saturation.is_finite() && (0.0..=3.0).contains(&saturation) {
        Ok(saturation)
    } else {
        Err("expected a number from 0 to 3".into())
    }
}

#[cfg(test)]
mod tests {
    use super::Args;
    use clap::Parser;

    #[test]
    fn simulator_cli_is_available_only_when_enabled() {
        let parsed = Args::try_parse_from([
            "whochats",
            "--simulator-address",
            "127.0.0.1:19090",
            "--simulator-token-file",
            "/tmp/token",
            "--simulator-data-dir",
            "/tmp/preview",
        ]);
        assert_eq!(parsed.is_ok(), cfg!(feature = "simulator"));
    }

    #[cfg(feature = "simulator")]
    #[test]
    fn simulator_defaults_to_a_temporary_preview_and_accepts_persistent_data() {
        let args = Args::try_parse_from(["whochats"]).unwrap();
        assert!(args.simulator_address.is_none());
        assert!(args.simulator_data_dir.is_none());
        assert_eq!(args.account.as_deref(), Some("preview"));
        assert_eq!(args.window_title, "Whochats Simulator");
        assert!(
            Args::try_parse_from([
                "whochats",
                "--simulator-data-dir",
                "/tmp/persistent-preview",
            ])
            .is_ok()
        );
        assert!(
            Args::try_parse_from(["whochats", "--simulator-token-file", "/tmp/token",]).is_err()
        );
    }

    #[cfg(feature = "simulator")]
    #[test]
    fn simulator_cli_requires_complete_configuration_and_isolated_paths() {
        assert!(
            Args::try_parse_from(["whochats", "--simulator-address", "127.0.0.1:19090",]).is_err()
        );
        for option in ["--data-dir", "--state-file"] {
            assert!(
                Args::try_parse_from([
                    "whochats",
                    "--simulator-address",
                    "127.0.0.1:19090",
                    "--simulator-token-file",
                    "/tmp/token",
                    "--simulator-data-dir",
                    "/tmp/preview",
                    option,
                    "/tmp/real-data",
                ])
                .is_err()
            );
        }
    }
}
