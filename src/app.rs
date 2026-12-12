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
    #[error("Whochats does not accept command-line arguments")]
    Arguments,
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
    if std::env::args_os().len() != 1 {
        return Err(Error::Arguments);
    }
    let (app, connection) = App::open()?;
    app.run(connection)
}

pub(crate) struct App {
    #[cfg(target_os = "linux")]
    tray: Option<crate::tray::Service>,
    // The worker retains the engine and stops it after draining local edits.
    _session: Session,
}

impl App {
    pub(crate) fn open() -> Result<(Self, Connection)> {
        let (connection, session) = worker::start_with(|| {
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
            },
            connection,
        ))
    }

    fn run(self, connection: Connection) -> Result<()> {
        let error = Rc::new(RefCell::new(None));
        let startup_error = error.clone();
        #[cfg(target_os = "linux")]
        let unread = self.tray.as_ref().map(crate::tray::Service::unread);
        gpui_kit::application()
            .with_assets(crate::assets::Assets)
            .run(move |cx| {
                #[cfg(target_os = "linux")]
                crate::tray::install(unread, cx);
                let opening = crate::ui::open(connection, cx);
                cx.spawn(async move |cx| {
                    if let Err(error) = opening.await {
                        *startup_error.borrow_mut() = Some(Error::Ui(error));
                        cx.update(|cx| cx.quit());
                    }
                })
                .detach();
            });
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
        let state_file = std::env::var_os("WHOCHATS_STATE_FILE")
            .map(PathBuf::from)
            .map(Ok)
            .unwrap_or_else(whochats::state::default_path)
            .map_err(Error::Storage)?;
        let engine = Engine::open(&data_dir).map_err(|source| Error::Backend {
            path: data_dir,
            source,
        })?;
        Ok((engine, state_file))
    }
}
