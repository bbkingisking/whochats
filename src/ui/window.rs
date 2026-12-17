use super::{
    ChatWindow,
    login::{LoginWindow, Source},
};
use gpui_kit::{component::Root, *};
use std::{cell::RefCell, rc::Rc};
use whochats::worker::Connection;

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("Could not load UI fonts")]
    Fonts(#[source] anyhow::Error),
    #[error("Could not open Whochats window")]
    Window(#[source] anyhow::Error),
}

pub(crate) fn open(
    connection: Connection,
    preferences: crate::settings::Preferences,
    cx: &mut gpui_kit::App,
) -> Task<Result<(), Error>> {
    log::debug!("Initializing fonts and UI components");
    if let Err(error) = crate::fonts::init(cx) {
        return Task::ready(Err(Error::Fonts(error)));
    }
    gpui_kit::init(cx);
    cx.bind_keys([KeyBinding::new(
        "escape",
        super::CloseContactSearch,
        Some("ContactSearch > Input"),
    )]);
    cx.bind_keys([
        KeyBinding::new(
            "escape",
            super::CancelQuoteNavigation,
            Some("QuoteNavigation"),
        ),
        KeyBinding::new(
            "escape",
            super::CancelQuoteNavigation,
            Some("QuoteNavigation > Input"),
        ),
    ]);
    cx.bind_keys([KeyBinding::new(
        if cfg!(target_os = "macos") {
            "cmd-v"
        } else {
            "ctrl-v"
        },
        super::PasteImage,
        Some("Composer > Input"),
    )]);
    cx.bind_keys([
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-f"
            } else {
                "ctrl-f"
            },
            super::OpenFind,
            Some("Composer > Input"),
        ),
        KeyBinding::new("escape", super::CloseFind, Some("ConversationFind > Input")),
        KeyBinding::new("escape", super::CloseFind, Some("ConversationFind")),
        KeyBinding::new(
            "escape",
            super::CloseFind,
            Some("ConversationFindActive > Composer > Input"),
        ),
        KeyBinding::new("enter", super::NextFind, Some("ConversationFind > Input")),
        KeyBinding::new(
            "shift-enter",
            super::PreviousFind,
            Some("ConversationFind > Input"),
        ),
    ]);
    cx.set_app_identity(crate::app::ID, crate::app::NAME);
    whochats::theme::install(cx);
    crate::settings::install(preferences, cx);
    crate::settings_window::init(cx);
    crate::updates::init(cx);
    super::lifecycle::init(connection.updates.listener(), cx);
    crate::notifications::init(cx);
    cx.spawn(async move |cx| {
        let first = connection.updates.recv().await.unwrap_or_default();
        if first.cached_startup || first.account.as_ref().is_some_and(|a| a.authenticated) {
            return cx
                .update(|cx| open_conversations(move |_| connection, first, None, cx))
                .await;
        }
        let opening = cx.update(|cx| open_sign_in(Source::Startup(connection, first), cx));
        opening.await?;
        cx.update(|cx| cx.activate(true));
        Ok(())
    })
}

pub(super) fn open_sign_in(
    source: Source,
    cx: &mut App,
) -> Task<Result<(WindowHandle<Root>, Entity<LoginWindow>), Error>> {
    let active = match &source {
        Source::Reauthenticate { active, .. } => Some(active.clone()),
        Source::Startup(..) => None,
    };
    let view = Rc::new(RefCell::new(None));
    let created_view = view.clone();
    let mut sign_in_options = options(
        "Whochats · Sign in",
        size(px(420.), px(500.)),
        size(px(380.), px(480.)),
        cx,
    );
    sign_in_options.kind = WindowKind::Dialog;
    sign_in_options.is_minimizable = false;
    let handle = cx.open_window(sign_in_options, move |window, cx| {
        if active
            .as_ref()
            .is_some_and(|active| !active.load(std::sync::atomic::Ordering::Acquire))
        {
            window.remove_window();
        }
        window.on_window_should_close(cx, |_, cx| {
            cx.quit();
            true
        });
        let login = cx.new(|cx| LoginWindow::new(source, window, cx));
        *created_view.borrow_mut() = Some(login.clone());
        cx.new(|cx| Root::new(login, window, cx))
    });
    cx.spawn(async move |_| {
        let handle = handle.await.map_err(Error::Window)?;
        let login = view
            .borrow_mut()
            .take()
            .expect("window builder creates the sign-in view");
        Ok((handle, login))
    })
}

pub(super) fn open_conversations(
    connection: impl FnOnce(&mut App) -> Connection + 'static,
    snapshot: whochats::worker::Snapshot,
    sign_in: Option<AnyWindowHandle>,
    cx: &mut App,
) -> Task<Result<(), Error>> {
    let opening = cx.open_window(
        options(
            crate::app::NAME,
            size(px(1080.), px(760.)),
            size(px(720.), px(480.)),
            cx,
        ),
        move |window, cx| {
            let view = cx.new(|cx| {
                let connection = connection(cx);
                let mut view = ChatWindow::new(connection, window, cx);
                view.apply(snapshot, window, cx);
                view
            });
            super::lifecycle::attach(&view, window, cx);
            // Keep a window alive throughout the handoff so closing the sign-in
            // window cannot trigger the last-window quit handler.
            if let Some(sign_in) = sign_in {
                window.on_next_frame(move |_, cx| {
                    let _ = sign_in.update(cx, |_, window, _| window.remove_window());
                });
            }
            cx.new(|cx| Root::new(view, window, cx))
        },
    );
    cx.spawn(async move |cx| {
        opening.await.map_err(Error::Window)?;
        cx.update(|cx| cx.activate(true));
        Ok(())
    })
}

pub(super) fn reopen_conversations(cx: &mut App) -> Task<Result<(), Error>> {
    let opening = cx.open_window(
        options(
            crate::app::NAME,
            size(px(1080.), px(760.)),
            size(px(720.), px(480.)),
            cx,
        ),
        |window, cx| {
            let retained = super::lifecycle::take_hidden(cx);
            let view = cx.new(|cx| retained.build(window, cx));
            super::lifecycle::attach(&view, window, cx);
            cx.new(|cx| Root::new(view, window, cx))
        },
    );
    cx.spawn(async move |cx| {
        opening.await.map_err(Error::Window)?;
        cx.update(|cx| cx.activate(true));
        Ok(())
    })
}

fn options(
    title: &'static str,
    dimensions: Size<Pixels>,
    minimum: Size<Pixels>,
    cx: &App,
) -> WindowOptions {
    WindowOptions {
        app_id: Some(crate::app::ID.into()),
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None, dimensions, cx,
        ))),
        window_min_size: Some(minimum),
        titlebar: Some(TitlebarOptions {
            title: Some(title.into()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        time::Duration,
    };
    use whochats::{model::Account, worker::Snapshot};

    #[::core::prelude::v1::test]
    #[ignore = "requires a desktop session; uses synthetic snapshots only"]
    fn sign_in_hands_off_and_reauthentication_preserves_the_main_window() {
        let dir = tempfile::tempdir().unwrap();
        let preferences =
            crate::settings::Preferences::open(dir.path().join("settings.yaml")).unwrap();
        let completed = Arc::new(AtomicBool::new(false));
        let done = completed.clone();
        let (updates, receiver) = whochats::worker::updates::channel(8);
        let (commands, _receiver) = mpsc::sync_channel(8);
        let connection = Connection {
            commands,
            updates: receiver,
            drafts: Default::default(),
        };
        gpui_kit::application()
            .with_assets(crate::assets::Assets)
            .run(move |cx| {
                updates.send(Snapshot::default()).unwrap();
                let opening = open(connection, preferences, cx);
                cx.spawn(async move |cx| {
                    opening.await.unwrap();
                    cx.background_executor()
                        .timer(Duration::from_millis(300))
                        .await;
                    let sign_in = cx.update(|cx| {
                        assert_eq!(cx.windows().len(), 1);
                        cx.windows()[0]
                    });
                    let mut snapshot = Snapshot::default();
                    snapshot.account = Some(Account {
                        own_username: None,
                        id: "synthetic".into(),
                        authenticated: false,
                        connection: "reconnecting".into(),
                    });
                    for state in ["resuming", "awaiting_approval"] {
                        snapshot.login.operation = Some(whochats::login::Operation {
                            id: "dummy-login".into(),
                            account_id: "synthetic".into(),
                            kind: "login".into(),
                            state: state.into(),
                            result: Default::default(),
                        });
                        updates.send(snapshot.clone()).unwrap();
                        cx.background_executor()
                            .timer(Duration::from_millis(300))
                            .await;
                        cx.update(|cx| assert_eq!(cx.windows(), vec![sign_in]));
                    }
                    snapshot.account.as_mut().unwrap().authenticated = true;
                    snapshot.login.operation = None;
                    updates.send(snapshot.clone()).unwrap();
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    let main = cx.update(|cx| {
                        assert_eq!(cx.windows().len(), 1);
                        assert_ne!(cx.windows()[0], sign_in);
                        cx.windows()[0]
                    });
                    snapshot.account.as_mut().unwrap().authenticated = false;
                    updates.send(snapshot.clone()).unwrap();
                    cx.background_executor()
                        .timer(Duration::from_millis(500))
                        .await;
                    cx.update(|cx| {
                        assert_eq!(cx.windows().len(), 2);
                        assert!(cx.windows().contains(&main));
                    });
                    snapshot.account.as_mut().unwrap().authenticated = true;
                    updates.send(snapshot).unwrap();
                    cx.background_executor()
                        .timer(Duration::from_millis(500))
                        .await;
                    cx.update(|cx| {
                        assert_eq!(cx.windows(), vec![main]);
                        done.store(true, Ordering::Release);
                        cx.quit();
                    });
                })
                .detach();
            });
        assert!(completed.load(Ordering::Acquire));
    }
}
