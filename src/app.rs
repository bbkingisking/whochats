use std::path::PathBuf;
use std::{cell::RefCell, rc::Rc};
use whochats::{
    backend::Engine,
    worker::{self, Connection, Session, Settings},
};

type Result<T> = std::result::Result<T, Error>;

pub(crate) const ID: &str = "org.whochats";
pub(crate) const NAME: &str = "Whochats";

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("Usage: whochats [--print-default-settings]")]
    Arguments,
    #[error("Could not write default settings")]
    Export(#[source] std::io::Error),
    #[error("An absolute XDG_CONFIG_HOME or HOME is required to locate settings.yaml")]
    ConfigDirectory,
    #[error("Could not initialize Whochats preferences")]
    Preferences(#[from] lucille_settings::Error),
    #[cfg(target_os = "linux")]
    #[error("Could not coordinate with the running Whochats instance")]
    Instance(#[from] std::io::Error),
    #[cfg(not(feature = "simulator"))]
    #[error("Could not resolve the default storage paths")]
    Storage(#[source] anyhow::Error),
    #[cfg(not(feature = "simulator"))]
    #[error("Could not resolve the default backend directory")]
    DataDirectory(#[source] whochats::backend::Error),
    #[cfg(not(feature = "simulator"))]
    #[error("Could not open backend at {path}")]
    Backend {
        path: PathBuf,
        #[source]
        source: whochats::backend::Error,
    },
    #[cfg(feature = "simulator")]
    #[error("Could not start simulator")]
    Simulator(#[source] whochats::backend::Error),
    #[cfg(feature = "simulator")]
    #[error("Simulator workspace is missing")]
    SimulatorWorkspace,
    #[error("Could not start worker")]
    Worker(#[from] whochats::worker::Error),
    #[error(transparent)]
    Ui(#[from] crate::ui::Error),
}

pub(crate) fn run() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    if let Some(arg) = args.next() {
        if arg != "--print-default-settings" || args.next().is_some() {
            return Err(Error::Arguments);
        }
        use lucille_settings::Settings as _;
        use std::io::Write;
        let yaml = crate::settings::Settings::defaults_yaml()?;
        return std::io::stdout()
            .lock()
            .write_all(yaml.as_bytes())
            .map_err(Error::Export);
    }
    let settings_path = crate::settings::path().ok_or(Error::ConfigDirectory)?;
    #[cfg(target_os = "linux")]
    let instance = match crate::instance::start()? {
        crate::instance::Start::Primary(instance) => {
            log::debug!("Primary instance acquired");
            instance
        }
        crate::instance::Start::Activated => {
            log::debug!("Activated existing instance; this process will exit");
            return Ok(());
        }
    };
    let preferences = crate::settings::Preferences::open(settings_path)?;
    let (app, connection) = App::open(
        #[cfg(target_os = "linux")]
        instance,
    )?;
    app.run(connection, preferences)
}

pub(crate) struct App {
    #[cfg(target_os = "linux")]
    tray: Option<crate::tray::Service>,
    // The worker retains the engine and stops it after draining local edits.
    _session: Session,
    // Field order keeps ownership until the worker/engine have fully stopped.
    #[cfg(target_os = "linux")]
    instance: Option<crate::instance::Instance>,
}

impl App {
    pub(crate) fn open(
        #[cfg(target_os = "linux")] instance: Option<crate::instance::Instance>,
    ) -> Result<(Self, Connection)> {
        log::debug!("Starting application services");
        let (connection, session) = worker::start_embedded(|| {
            let (engine, state_file) = open_engine()?;
            let settings = Settings {
                backend: engine.backend(),
                state_file,
            };
            Ok((settings, engine))
        })?;
        Ok((
            Self {
                #[cfg(target_os = "linux")]
                tray: crate::tray::Service::start_optional(),
                _session: session,
                #[cfg(target_os = "linux")]
                instance,
            },
            connection,
        ))
    }

    fn run(self, connection: Connection, preferences: crate::settings::Preferences) -> Result<()> {
        let error = Rc::new(RefCell::new(None));
        let startup_error = error.clone();
        #[cfg(target_os = "linux")]
        let unread = self.tray.as_ref().map(crate::tray::Service::unread);
        #[cfg(target_os = "linux")]
        let listener = self
            .instance
            .as_ref()
            .map(crate::instance::Instance::listener)
            .transpose()?;
        log::debug!("Entering UI event loop");
        gpui_kit::application()
            .with_assets(crate::assets::Assets)
            .run(move |cx| {
                #[cfg(target_os = "linux")]
                crate::tray::install(unread, cx);
                let opening = crate::ui::open(connection, preferences, cx);
                #[cfg(target_os = "linux")]
                if let Some(listener) = listener {
                    crate::instance::install(listener, cx);
                }
                cx.spawn(async move |cx| {
                    if let Err(error) = opening.await {
                        *startup_error.borrow_mut() = Some(Error::Ui(error));
                        cx.update(|cx| cx.quit());
                    }
                })
                .detach();
            });
        #[cfg(target_os = "linux")]
        if let Some(instance) = &self.instance {
            instance.stop_activation();
        }
        log::debug!("UI event loop stopped");
        match error.take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

fn open_engine() -> Result<(Engine, PathBuf)> {
    #[cfg(feature = "simulator")]
    {
        let directory = std::env::var_os("WHOCHATS_SIMULATOR_DATA_DIR").map(PathBuf::from);
        let engine = Engine::preview(directory.as_deref()).map_err(Error::Simulator)?;
        let state_file = engine
            .simulator_directory()
            .ok_or(Error::SimulatorWorkspace)?
            .join("frontend-state.json");
        Ok((engine, state_file))
    }
    #[cfg(not(feature = "simulator"))]
    {
        let data_dir = whochats::backend::default_data_dir().map_err(Error::DataDirectory)?;
        let state_file = state_file()?;
        let engine = Engine::open(&data_dir).map_err(|source| Error::Backend {
            path: data_dir,
            source,
        })?;
        Ok((engine, state_file))
    }
}

#[cfg(not(feature = "simulator"))]
pub(crate) fn state_file() -> Result<PathBuf> {
    std::env::var_os("WHOCHATS_STATE_FILE")
        .map(PathBuf::from)
        .map(Ok)
        .unwrap_or_else(whochats::state::default_path)
        .map_err(Error::Storage)
}
