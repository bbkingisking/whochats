mod app;
mod appearance;
mod assets;
mod fonts;
#[cfg(target_os = "linux")]
mod instance;
mod notifications;
mod settings;
mod settings_window;
#[cfg(target_os = "linux")]
mod tray;
mod ui;

fn main() -> std::process::ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    match app::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            let mut source = std::error::Error::source(&error);
            while let Some(cause) = source {
                eprintln!("  caused by: {cause}");
                source = cause.source();
            }
            std::process::ExitCode::FAILURE
        }
    }
}
