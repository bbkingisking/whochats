use crate::settings::{self, Closing, FONT_SIZES, ReduceMotion, Settings};
use gpui_kit::*;
use lucille_settings::field;
use lucille_settings_gpui::{Page, Row, SettingsView};

fn pages() -> [Page<Settings>; 2] {
    [
        Page::new("Appearance")
            .row(
                Row::stepper("Text size", field!(Settings, font_size), FONT_SIZES, " px")
                    .description("The base size of text throughout the application, in pixels."),
            )
            .row(
                Row::choices(
                    "Reduce motion",
                    field!(Settings, reduce_motion),
                    &[
                        ("System", ReduceMotion::System),
                        ("On", ReduceMotion::On),
                        ("Off", ReduceMotion::Off),
                    ],
                )
                .description(
                    "Follow the system preference, keep animations still, or allow motion.",
                ),
            ),
        Page::new("Window").row(
            Row::choices(
                "Closing the window",
                field!(Settings, closing),
                &[
                    ("Keep running", Closing::KeepRunning),
                    ("Quit", Closing::Quit),
                ],
            )
            .description(
                "Keep running in the background when a tray or reopen path is available, or quit.",
            ),
        ),
    ]
}

fn view(window: &mut Window, cx: &mut App) -> Entity<SettingsView<Settings>> {
    let store = settings::store(cx).clone();
    cx.new(|cx| SettingsView::new(store, pages(), window, cx))
}

#[derive(Default)]
struct Open {
    request: Option<uuid::Uuid>,
    child: Option<AnyWindowHandle>,
    parent: Option<AnyWindowHandle>,
    return_focus: Option<FocusHandle>,
}
impl Global for Open {}

pub fn init(cx: &mut App) {
    cx.set_global(Open::default());
    cx.on_window_closed(|cx, closed| {
        let open = cx.global::<Open>();
        if open
            .child
            .is_some_and(|handle| handle.window_id() == closed)
        {
            let parent = open.parent;
            let focus = open.return_focus.clone();
            cx.set_global(Open::default());
            cx.defer(move |cx| {
                if let Some(parent) = parent {
                    let _ = parent.update(cx, |_, window, cx| {
                        window.activate_window();
                        if let Some(focus) = focus {
                            focus.focus(window, cx);
                        }
                    });
                }
            });
        } else if open
            .parent
            .is_some_and(|handle| handle.window_id() == closed)
        {
            let child = open.child;
            cx.set_global(Open::default());
            if let Some(child) = child {
                cx.defer(move |cx| {
                    let _ = child.update(cx, |_, window, _| window.remove_window());
                });
            }
        }
    })
    .detach();
}

pub(crate) fn is_settings_window(handle: AnyWindowHandle, cx: &App) -> bool {
    cx.try_global::<Open>()
        .is_some_and(|open| open.child == Some(handle))
}

pub fn open(parent: &mut Window, cx: &mut App) {
    if let Some(handle) = cx.global::<Open>().child {
        if handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
        {
            return;
        }
        cx.set_global(Open::default());
    }
    if cx.global::<Open>().request.is_some() {
        return;
    }
    settings::reload(cx);
    let request = uuid::Uuid::new_v4();
    let parent_handle = parent.window_handle();
    let return_focus = parent.focused(cx);
    cx.set_global(Open {
        request: Some(request),
        child: None,
        parent: Some(parent_handle),
        return_focus,
    });
    // GPUI's Linux backend parents Floating windows to the focused native
    // window. Open from the originating window's event and keep it active.
    parent.activate_window();
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(820.), px(560.)),
            cx,
        ))),
        titlebar: Some(TitlebarOptions {
            title: Some("Whochats · Settings".into()),
            ..Default::default()
        }),
        window_min_size: Some(size(px(560.), px(360.))),
        kind: if cfg!(target_os = "macos") {
            WindowKind::Normal
        } else {
            WindowKind::Floating
        },
        app_id: Some(crate::app::ID.into()),
        is_minimizable: false,
        ..Default::default()
    };
    let opening = gpui_kit::open_window(options, cx, view);
    cx.spawn(async move |cx| match opening.await {
        Ok((handle, _)) => cx.update(|cx| {
            if cx.global::<Open>().request == Some(request)
                && cx.windows().contains(&parent_handle)
                && cx.windows().contains(&handle)
            {
                cx.update_global::<Open, _>(|open, _| open.child = Some(handle));
            } else {
                if cx.global::<Open>().request == Some(request) {
                    cx.set_global(Open::default());
                }
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
        }),
        Err(error) => cx.update(|cx| {
            if cx.global::<Open>().request == Some(request) {
                cx.set_global(Open::default());
            }
            log::error!("Could not open settings: {error}");
        }),
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::{Closing, ReduceMotion, Settings, settings, view};
    use gpui_kit as gpui;
    use gpui_kit::{
        Modifiers, TestAppContext, VisualTestContext,
        component::{Root, Theme, WindowExt as _},
        px, size,
    };

    #[gpui::test]
    fn navigation_and_resets_at_minimum_size(cx: &mut TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.yaml");
        cx.update(|cx| {
            crate::fonts::init(cx).unwrap();
            gpui_kit::init(cx);
            whochats::theme::install(cx);
            settings::install(settings::Preferences::open(&path).unwrap(), cx);
        });
        let (_, window) = cx.add_window_view(|window, cx| {
            let view = view(window, cx);
            Root::new(view, window, cx)
        });
        window.simulate_resize(size(px(560.), px(360.)));
        let click = |window: &mut VisualTestContext, selector| {
            window.update(|window, cx| window.draw(cx).clear(cx));
            let bounds = window
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("missing {selector}"));
            assert!(
                bounds.right() <= px(560.) && bounds.bottom() <= px(360.),
                "{selector}: {bounds:?}"
            );
            window.simulate_click(bounds.center(), Modifiers::default());
        };
        let initial = std::fs::read_to_string(&path).unwrap();
        click(window, "Window");
        click(window, "Appearance");
        click(window, "Increase");
        assert_ne!(std::fs::read_to_string(&path).unwrap(), initial);
        click(window, "reset-field");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), initial);
        click(window, "Increase");
        click(window, "On");
        click(window, "Window");
        click(window, "Quit");
        window.update(|_, cx| {
            assert_eq!(Settings::get(cx).reduce_motion, ReduceMotion::On);
            assert_eq!(Settings::get(cx).closing, Closing::Quit);
            assert_eq!(Theme::global(cx).font_size, px(15.));
        });
        click(window, "Reset to defaults");
        window.update(|window, cx| {
            assert!(window.has_active_dialog(cx));
            assert_eq!(Settings::get(cx).closing, Closing::Quit);
        });
        window.simulate_keystrokes("enter");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), initial);
        window.update(|_, cx| assert_eq!(Theme::global(cx).font_size, px(14.)));
        std::fs::write(&path, "font_size: 17").unwrap();
        window.update(|_, cx| settings::reload(cx));
        window.update(|_, cx| assert_eq!(Theme::global(cx).font_size, px(17.)));
    }
}
