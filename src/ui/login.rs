use super::*;
use whochats::sign_in_visual::{Visual, element};

pub(super) enum Source {
    Startup(Connection, Snapshot),
    Reauthenticate {
        commands: SyncSender<Command>,
        snapshot: Snapshot,
        active: std::sync::Arc<std::sync::atomic::AtomicBool>,
    },
}

pub(super) struct LoginWindow {
    pub(super) connection: Option<Connection>,
    opening: Option<Task<()>>,
    tx: SyncSender<Command>,
    view: Snapshot,
    fallback_image: Option<std::sync::Arc<RenderImage>>,
    _pump: Option<Task<()>>,
    _preferences: Subscription,
    visual: Visual,
}

impl LoginWindow {
    pub(super) fn new(source: Source, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (connection, tx, snapshot) = match source {
            Source::Startup(connection, snapshot) => {
                let tx = connection.commands.clone();
                (Some(connection), tx, snapshot)
            }
            Source::Reauthenticate {
                commands, snapshot, ..
            } => (None, commands, snapshot),
        };
        let pump = connection.as_ref().map(|connection| {
            let mut updates = connection.updates.listener();
            cx.spawn_in(window, async move |this, cx| {
                loop {
                    updates.borrow_and_update();
                    if this
                        .update_in(cx, |this, window, cx| this.drain(window, cx))
                        .is_err()
                    {
                        break;
                    }
                    if updates.changed().await.is_err() {
                        let _ = this.update_in(cx, |this, window, cx| this.drain(window, cx));
                        break;
                    }
                }
            })
        });
        let mut view = Self {
            connection,
            opening: None,
            tx,
            view: Snapshot::default(),
            fallback_image: None,
            _pump: pump,
            _preferences: cx.observe_window_activation(window, |_, window, cx| {
                if window.is_window_active() {
                    crate::settings::reload(cx);
                }
            }),
            visual: Visual::default(),
        };
        view.set_snapshot(snapshot, cx);
        view
    }

    pub(super) fn set_snapshot(&mut self, snapshot: Snapshot, cx: &mut Context<Self>) {
        let challenge = snapshot.login.qr.as_ref().map(|_| {
            (
                snapshot
                    .login
                    .operation
                    .as_ref()
                    .map(|op| op.id.clone())
                    .unwrap_or_default(),
                snapshot.login.generation,
            )
        });
        self.visual.update(
            challenge,
            snapshot.login.qr_matrix.as_deref(),
            waiting_for_sign_in(&snapshot) && !waiting_for_sign_in(&self.view),
        );
        self.fallback_image = if snapshot.login.qr_matrix.is_none() {
            snapshot
                .login
                .qr
                .as_ref()
                .and_then(|pixels| pixels.frames.first().cloned())
        } else {
            None
        };
        self.view = snapshot;
        cx.notify();
    }

    fn command(&mut self, command: Command) {
        if self.tx.try_send(command).is_err() {
            self.view.error = Some("Sign-in worker is busy or stopped. Please try again.".into());
        }
    }

    fn drain(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        loop {
            let Some(connection) = &self.connection else {
                return;
            };
            match connection.updates.try_recv() {
                Ok(snapshot) => self.set_snapshot(snapshot, cx),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.view.error.get_or_insert_with(|| {
                        "Sign-in worker stopped. Close and reopen Whochats to retry.".into()
                    });
                    cx.notify();
                    return;
                }
            }
        }
        if self
            .view
            .account
            .as_ref()
            .is_some_and(|account| account.authenticated)
        {
            if self.opening.is_none() {
                let login = cx.entity();
                let opening = super::window::open_conversations(
                    move |cx| {
                        login.update(cx, |login, _| {
                            login.connection.take().expect("startup owns connection")
                        })
                    },
                    self.view.clone(),
                    Some(window.window_handle()),
                    cx,
                );
                self.opening = Some(cx.spawn(async move |this, cx| {
                    if let Err(error) = opening.await {
                        let _ = this.update(cx, |this, cx| {
                            this.opening = None;
                            this.view.error = Some(error.to_string());
                            cx.notify();
                        });
                    }
                }));
            }
        }
    }
}

impl Render for LoginWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(colors().background)
            .text_color(colors().text)
            .font(crate::fonts::ui_font(cx))
            .text_base()
            .child(self.login_panel(window, cx))
            .child(
                div().absolute().top_2().right_2().child(
                    Button::new("login-settings")
                        .ghost()
                        .icon(gpui_kit::assets::IconName::Settings)
                        .tooltip("Settings")
                        .accessibility_label("Settings")
                        .on_click(|_, window, cx| crate::settings_window::open(window, cx)),
                ),
            )
    }
}
impl LoginWindow {
    fn login_panel(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let operation = self.view.login.operation.as_ref();
        let reconnecting = reconnecting(&self.view);
        let busy = operation.is_some_and(|op| !op.terminal());
        let uncertain = self
            .view
            .local
            .login
            .as_ref()
            .is_some_and(|a| a.operation.is_none());
        let mut panel = div()
            .w_full()
            .min_h_full()
            .p_6()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_4()
            .child(div().text_2xl().child("Sign in to WeChat"));
        if let Some(qr) = &self.fallback_image {
            panel = panel.child(
                div().p_4().bg(colors().qr_background).child(
                    img(qr.clone())
                        .w(px(288.))
                        .h(px(288.))
                        .object_fit(ObjectFit::Contain),
                ),
            );
        }
        if waiting_for_sign_in(&self.view) || self.view.login.qr_matrix.is_some() {
            let frame = self.visual.frame(cx.reduce_motion());
            panel = panel.child(
                div()
                    .w(px(320.))
                    .h(px(320.))
                    .child(element(frame, window, cx)),
            );
        }
        if let Some(operation) = operation
            .filter(|op| (!reconnecting && op.terminal()) || op.state == "awaiting_approval")
        {
            panel = panel.child(div().text_sm().text_center().child(operation.label()));
        }
        if uncertain && retry_available(&self.view) {
            panel = panel.child(
                div()
                    .text_sm()
                    .text_center()
                    .child("Sign-in needs another attempt."),
            );
        }
        if self.view.logout_operation.is_some() {
            panel = panel.child("Logging out…");
        } else if self.view.logout_unconfirmed {
            panel = panel.child(
                div()
                    .text_sm()
                    .text_center()
                    .child("Signed out on this device. WeChat couldn’t confirm remote logout."),
            );
        }
        if retry_available(&self.view) {
            let qr = operation.is_some_and(|op| {
                matches!(
                    op.state.as_str(),
                    "expired" | "rejected" | "cancelled" | "needs_login"
                )
            });
            panel = panel.child(
                button(
                    "login-retry",
                    if self.view.local.signed_out {
                        "Sign in"
                    } else if uncertain {
                        "Resume sign-in"
                    } else if qr {
                        "Get a new QR code"
                    } else {
                        "Try again"
                    },
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.command(Command::Login { qr });
                    cx.notify();
                })),
            );
        }
        if busy {
            panel = panel.child(
                button("login-cancel", "Cancel sign-in").on_click(cx.listener(|this, _, _, cx| {
                    this.command(Command::CancelLogin);
                    cx.notify();
                })),
            );
        }
        let panel = panel.when_some(self.view.error.clone(), |panel, error| {
            panel.child(Alert::error("login-error", error).banner().max_w(px(480.)))
        });
        div()
            .id("login-scroll")
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_y_scroll()
            .child(panel)
            .into_any_element()
    }
}

fn reconnecting(snapshot: &Snapshot) -> bool {
    snapshot
        .account
        .as_ref()
        .is_some_and(|account| !account.authenticated && account.connection == "reconnecting")
}

fn retry_available(snapshot: &Snapshot) -> bool {
    snapshot.logout_operation.is_none()
        && !reconnecting(snapshot)
        && snapshot.account.as_ref().is_some_and(|a| !a.authenticated)
        && snapshot
            .login
            .operation
            .as_ref()
            .is_none_or(|op| op.terminal())
}

pub(super) fn needs_login(snapshot: &Snapshot) -> bool {
    if !snapshot.account.as_ref().is_some_and(|a| !a.authenticated) {
        return false;
    }
    if !snapshot.cached_startup || snapshot.local.signed_out || snapshot.login.qr.is_some() {
        return true;
    }
    match &snapshot.login.operation {
        Some(op) if op.state == "succeeded" => false,
        Some(op)
            if op.terminal()
                || matches!(op.state.as_str(), "awaiting_scan" | "awaiting_approval") =>
        {
            true
        }
        _ => !waiting_for_sign_in(snapshot),
    }
}

fn waiting_for_sign_in(snapshot: &Snapshot) -> bool {
    if reconnecting(snapshot) {
        return true;
    }
    !snapshot.local.signed_out
        && snapshot.login.qr.is_none()
        && snapshot.error.is_none()
        && !(snapshot.login.operation.is_none()
            && snapshot
                .local
                .login
                .as_ref()
                .is_some_and(|attempt| attempt.operation.is_none()))
        && snapshot
            .account
            .as_ref()
            .is_none_or(|account| !account.authenticated)
        && snapshot
            .login
            .operation
            .as_ref()
            .is_none_or(|operation| !operation.terminal())
}

#[cfg(test)]
mod tests {
    use super::{retry_available, waiting_for_sign_in};
    use whochats::{login::Operation, model::Account, worker::Snapshot};

    #[test]
    fn reconnecting_hides_retry_for_an_unadmitted_login() {
        let mut snapshot = Snapshot::default();
        snapshot.account = Some(Account {
            own_username: None,
            id: "dummy".into(),
            authenticated: false,
            connection: "reconnecting".into(),
        });
        snapshot.local.login = Some(whochats::login::Attempt {
            account: "dummy".into(),
            key: "retained".into(),
            qr: false,
            operation: None,
        });
        assert!(waiting_for_sign_in(&snapshot));
        assert!(!retry_available(&snapshot));
        snapshot.account.as_mut().unwrap().connection = "disconnected".into();
        assert!(!waiting_for_sign_in(&snapshot));
        assert!(retry_available(&snapshot));
        snapshot.account.as_mut().unwrap().authenticated = true;
        assert!(!waiting_for_sign_in(&snapshot));
        assert!(!retry_available(&snapshot));
    }

    #[test]
    fn startup_and_saved_session_sign_in_use_the_idle_loader() {
        let mut snapshot = Snapshot::default();
        assert!(waiting_for_sign_in(&snapshot));
        snapshot.account = Some(Account {
            own_username: None,
            id: "dummy".into(),
            authenticated: false,
            connection: "reconnecting".into(),
        });
        for state in [
            "starting",
            "resuming",
            "authenticating",
            "awaiting_scan",
            "awaiting_approval",
        ] {
            snapshot.login.operation = Some(Operation {
                id: "dummy-login".into(),
                account_id: "dummy".into(),
                kind: "login".into(),
                state: state.into(),
                result: Default::default(),
            });
            assert!(waiting_for_sign_in(&snapshot), "missing loader in {state}");
            snapshot.cached_startup = true;
            assert_eq!(
                super::needs_login(&snapshot),
                matches!(state, "awaiting_scan" | "awaiting_approval")
            );
            snapshot.cached_startup = false;
        }
        snapshot.account.as_mut().unwrap().authenticated = true;
        assert!(!waiting_for_sign_in(&snapshot));
    }

    #[test]
    fn a_ready_qr_or_failure_stops_the_loader() {
        let mut snapshot = Snapshot::default();
        snapshot.login.qr = Some(std::sync::Arc::new(whochats::stickers::Pixels {
            frames: vec![],
            bytes: 0,
            still_only: true,
        }));
        assert!(!waiting_for_sign_in(&snapshot));
        snapshot.login.qr = None;
        snapshot.error = Some("offline".into());
        assert!(!waiting_for_sign_in(&snapshot));
        snapshot.error = None;
        snapshot.local.login = Some(whochats::login::Attempt {
            account: "dummy".into(),
            key: "uncertain".into(),
            qr: false,
            operation: None,
        });
        assert!(!waiting_for_sign_in(&snapshot));
        snapshot.local.login = None;
        for state in [
            "succeeded",
            "failed",
            "expired",
            "rejected",
            "cancelled",
            "needs_login",
        ] {
            snapshot.login.operation = Some(Operation {
                id: "dummy-login".into(),
                account_id: "dummy".into(),
                kind: "login".into(),
                state: state.into(),
                result: Default::default(),
            });
            assert!(
                !waiting_for_sign_in(&snapshot),
                "loader running after {state}"
            );
        }
    }
}
