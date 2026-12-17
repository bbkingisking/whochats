use crate::settings::{Settings, Updates};
use gpui_kit::{component::button::Button, *};
use std::time::Duration;

#[cfg(all(
    target_os = "linux",
    target_arch = "aarch64",
    not(feature = "simulator")
))]
mod install;

enum Status {
    Idle,
    Checking,
    Ready(String),
    Message(String),
}

struct Updater {
    status: Status,
    requested: bool,
}
impl Global for Updater {}

const REPO: Option<&str> = option_env!("WHOCHATS_RELEASES_REPO");

pub fn init(cx: &mut App) {
    cx.set_global(Updater {
        status: Status::Idle,
        requested: false,
    });
    if REPO.is_none()
        || !cfg!(all(
            target_os = "linux",
            target_arch = "aarch64",
            not(feature = "simulator")
        ))
    {
        return;
    }
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor()
                .timer(Duration::from_secs(3600))
                .await;
            cx.update(|cx| {
                if Settings::get(cx).updates != Updates::Off {
                    check(false, cx);
                }
            });
        }
    })
    .detach();
}

pub fn label(cx: &App) -> &'static str {
    match cx.try_global::<Updater>().map(|u| &u.status) {
        Some(Status::Ready(_)) => "Restart to update",
        _ => "Check for Updates",
    }
}

pub fn ask(cx: &mut App) {
    if matches!(cx.global::<Updater>().status, Status::Ready(_)) {
        cx.restart();
    } else {
        check(true, cx);
    }
}

pub fn banner(cx: &App) -> Option<Button> {
    let updater = cx.try_global::<Updater>()?;
    let text = match &updater.status {
        Status::Ready(version)
            if updater.requested || Settings::get(cx).updates == Updates::Notify =>
        {
            format!("Restart to update to {version}")
        }
        Status::Message(text) => text.clone(),
        Status::Checking if updater.requested => "Checking for updates…".into(),
        _ => return None,
    };
    Some(
        Button::new("update-status")
            .label(text)
            .on_click(|_, _, cx| match cx.global::<Updater>().status {
                Status::Ready(_) => cx.restart(),
                Status::Message(_) => {
                    cx.global_mut::<Updater>().status = Status::Idle;
                    cx.refresh_windows();
                }
                _ => {}
            }),
    )
}

fn check(manual: bool, cx: &mut App) {
    let updater = cx.global_mut::<Updater>();
    if matches!(updater.status, Status::Ready(_)) {
        return;
    }
    if matches!(updater.status, Status::Checking) {
        updater.requested |= manual;
        cx.refresh_windows();
        return;
    }
    updater.requested = manual;
    updater.status = Status::Checking;
    cx.refresh_windows();
    let path = std::env::current_exe();
    if let Ok(path) = &path {
        cx.set_restart_path(path.clone());
    }
    let task = cx.background_executor().spawn(async move {
        #[cfg(all(
            target_os = "linux",
            target_arch = "aarch64",
            not(feature = "simulator")
        ))]
        if let Some(repo) = REPO {
            return install::run(repo, path?);
        }
        Ok::<_, anyhow::Error>(Status::Message("Updates unavailable in this build".into()))
    });
    cx.spawn(async move |cx| {
        let result = task.await;
        cx.update(|cx| {
            let updater = cx.global_mut::<Updater>();
            updater.status = match result {
                Ok(Status::Idle) if updater.requested => Status::Message(format!(
                    "Whochats {} is up to date",
                    env!("CARGO_PKG_VERSION")
                )),
                Ok(status) => status,
                Err(error) => {
                    log::warn!("Update failed: {error:#}");
                    if updater.requested {
                        Status::Message("Update failed. Check the log.".into())
                    } else {
                        Status::Idle
                    }
                }
            };
            cx.refresh_windows();
        });
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::{REPO, Status, Updater, ask, banner, init};
    use gpui_kit as gpui;
    use gpui_kit::TestAppContext;

    #[gpui::test]
    fn manual_check_explains_local_builds(cx: &mut TestAppContext) {
        if REPO.is_some() {
            return;
        }
        cx.update(|cx| {
            init(cx);
            ask(cx);
        });
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(matches!(cx.global::<Updater>().status, Status::Message(_)));
            assert!(banner(cx).is_some());
        });
    }
}
