mod app;
mod assets;
mod fonts;
#[cfg(target_os = "linux")]
mod instance;
mod logo;
mod notifications;
mod settings;
mod settings_window;
#[cfg(target_os = "linux")]
mod tray;
mod ui;
mod updates;

fn main() -> std::process::ExitCode {
    use std::io::Write;
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn"))
        .format(|buffer, record| {
            let thread = std::thread::current();
            writeln!(
                buffer,
                "[{} {:5} {} {}] {}",
                buffer.timestamp_millis(),
                record.level(),
                thread.name().unwrap_or("unnamed"),
                record.target(),
                record.args()
            )
        })
        .init();
    log::debug!(
        "Starting Whochats {} (simulator={})",
        env!("CARGO_PKG_VERSION"),
        cfg!(feature = "simulator")
    );
    match app::run() {
        Ok(()) => {
            log::debug!("Whochats exited normally");
            std::process::ExitCode::SUCCESS
        }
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
