// Adapted from rockchat's settings window: searchable pages, descriptive rows,
// and per-setting default resets. Only Whochats' preferences live here.
use crate::settings::{self, Closing, FONT_SIZES, Preferences, ReduceMotion, Settings};
use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme, Disableable, Icon, Selectable, Sizable,
        button::{Button, ButtonGroup, ButtonVariants},
        input::{Input, InputEvent, InputState},
    },
    prelude::FluentBuilder,
    *,
};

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
        window_min_size: Some(size(px(680.), px(360.))),
        kind: if cfg!(target_os = "macos") {
            WindowKind::Normal
        } else {
            WindowKind::Floating
        },
        app_id: Some(crate::app::ID.into()),
        is_minimizable: false,
        ..Default::default()
    };
    let opening = gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| SettingsWindow::new(window, cx))
    });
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
            cx.update_global::<Preferences, _>(|preferences, _| {
                preferences.problem = Some(format!("Could not open settings: {error}").into())
            });
        }),
    })
    .detach();
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Appearance,
    Window,
}
impl Page {
    const ALL: [Self; 2] = [Self::Appearance, Self::Window];
    fn name(self) -> &'static str {
        match self {
            Self::Appearance => "Appearance",
            Self::Window => "Window",
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Setting {
    FontSize,
    ReduceMotion,
    Closing,
}
impl Setting {
    const ALL: [Self; 3] = [Self::FontSize, Self::ReduceMotion, Self::Closing];
    fn page(self) -> Page {
        match self {
            Self::Closing => Page::Window,
            _ => Page::Appearance,
        }
    }
    fn title(self) -> &'static str {
        match self {
            Self::FontSize => "Text size",
            Self::ReduceMotion => "Reduce motion",
            Self::Closing => "Closing the window",
        }
    }
    fn description(self) -> &'static str {
        match self {
            Self::FontSize => "The base size of text throughout the application, in pixels.",
            Self::ReduceMotion => {
                "Follow the system preference, keep animations still, or allow motion."
            }
            Self::Closing => {
                "Keep running in the background when a tray or reopen path is available, or quit."
            }
        }
    }
    fn matches(self, query: &str) -> bool {
        format!(
            "{} {} {}",
            self.title(),
            self.description(),
            self.page().name()
        )
        .to_lowercase()
        .contains(query)
    }
    fn modified(self, settings: &Settings) -> bool {
        let defaults = Settings::defaults();
        match self {
            Self::FontSize => settings.font_size != defaults.font_size,
            Self::ReduceMotion => settings.reduce_motion != defaults.reduce_motion,
            Self::Closing => settings.closing != defaults.closing,
        }
    }
    fn reset(self, settings: &mut Settings) {
        let defaults = Settings::defaults();
        match self {
            Self::FontSize => settings.font_size = defaults.font_size,
            Self::ReduceMotion => settings.reduce_motion = defaults.reduce_motion,
            Self::Closing => settings.closing = defaults.closing,
        }
    }
}

struct SettingsWindow {
    page: Page,
    search: Entity<InputState>,
    query: String,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl SettingsWindow {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search settings…"));
        let subscriptions = vec![
            cx.subscribe_in(&search, window, |this, search, event, _, cx| {
                if let InputEvent::Change = event {
                    this.query = search.read(cx).value().trim().to_lowercase();
                    cx.notify();
                }
            }),
            cx.observe_global::<Preferences>(|_, cx| cx.notify()),
            cx.observe_window_activation(window, |_, window, cx| {
                if window.is_window_active() {
                    settings::reload(cx);
                }
            }),
        ];
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        Self {
            page: Page::Appearance,
            search,
            query: String::new(),
            focus,
            _subscriptions: subscriptions,
        }
    }

    fn shown(&self) -> Vec<Setting> {
        Setting::ALL
            .into_iter()
            .filter(|setting| {
                if self.query.is_empty() {
                    setting.page() == self.page
                } else {
                    setting.matches(&self.query)
                }
            })
            .collect()
    }

    fn control(&self, setting: Setting, cx: &mut Context<Self>) -> AnyElement {
        let settings = Settings::get(cx);
        match setting {
            Setting::FontSize => div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    Button::new("smaller")
                        .ghost()
                        .small()
                        .icon(IconName::Minus)
                        .tooltip("Smaller text")
                        .disabled(settings.font_size <= *FONT_SIZES.start())
                        .on_click(|_, _, cx| {
                            Settings::update(cx, |settings| {
                                settings.font_size = settings.font_size.saturating_sub(1)
                            })
                        }),
                )
                .child(
                    div()
                        .w(px(40.))
                        .text_center()
                        .text_sm()
                        .child(format!("{} px", settings.font_size)),
                )
                .child(
                    Button::new("larger")
                        .ghost()
                        .small()
                        .icon(IconName::Plus)
                        .tooltip("Larger text")
                        .disabled(settings.font_size >= *FONT_SIZES.end())
                        .on_click(|_, _, cx| {
                            Settings::update(cx, |settings| {
                                settings.font_size = settings.font_size.saturating_add(1)
                            })
                        }),
                )
                .into_any_element(),
            Setting::ReduceMotion => ButtonGroup::new("reduce-motion")
                .w(px(216.))
                .small()
                .children(
                    [
                        ("System", ReduceMotion::System),
                        ("On", ReduceMotion::On),
                        ("Off", ReduceMotion::Off),
                    ]
                    .into_iter()
                    .map(|(name, value)| {
                        Button::new(name)
                            .label(name)
                            .flex_1()
                            .min_w_0()
                            .selected(settings.reduce_motion == value)
                            .on_click(move |_, _, cx| {
                                Settings::update(cx, |settings| settings.reduce_motion = value)
                            })
                    }),
                )
                .into_any_element(),
            Setting::Closing => ButtonGroup::new("closing")
                .w(px(216.))
                .small()
                .children(
                    [
                        ("Keep running", Closing::KeepRunning),
                        ("Quit", Closing::Quit),
                    ]
                    .into_iter()
                    .map(|(name, value)| {
                        Button::new(name)
                            .label(name)
                            .flex_1()
                            .min_w_0()
                            .selected(settings.closing == value)
                            .on_click(move |_, _, cx| {
                                Settings::update(cx, |settings| settings.closing = value)
                            })
                    }),
                )
                .into_any_element(),
        }
    }

    fn row(&self, setting: Setting, cx: &mut Context<Self>) -> Div {
        let modified = setting.modified(Settings::get(cx));
        let theme = cx.theme();
        let title = div()
            .flex()
            .items_center()
            .gap_1()
            .h(px(24.))
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .child(setting.title()),
            )
            .when(modified, |title| {
                title.child(
                    Button::new(SharedString::from(format!("reset-{setting:?}")))
                        .ghost()
                        .xsmall()
                        .icon(IconName::RotateCcw)
                        .tooltip("Reset to default")
                        .on_click(move |_, _, cx| {
                            Settings::update(cx, |settings| setting.reset(settings))
                        }),
                )
            });
        div()
            .py_3()
            .border_b_1()
            .border_color(theme.border)
            .flex()
            .items_center()
            .justify_between()
            .gap_6()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .flex_1()
                    .min_w_0()
                    .child(title)
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(setting.description()),
                    ),
            )
            .child(div().flex_none().child(self.control(setting, cx)))
    }

    fn sidebar(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let shown = self.shown();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .w(px(204.))
            .h_full()
            .flex_none()
            .p_3()
            .bg(whochats::theme::colors().panel)
            .border_r_1()
            .border_color(theme.border)
            .child(
                div().pb_2().child(
                    Input::new(&self.search).small().cleanable(true).prefix(
                        Icon::new(IconName::Search)
                            .small()
                            .text_color(theme.muted_foreground),
                    ),
                ),
            )
            .children(
                Page::ALL
                    .into_iter()
                    .filter(|page| {
                        self.query.is_empty() || shown.iter().any(|setting| setting.page() == *page)
                    })
                    .map(|page| {
                        let selected = self.query.is_empty() && page == self.page;
                        div()
                            .id(page.name())
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .text_sm()
                            .cursor_pointer()
                            .when(selected, |item| {
                                item.bg(whochats::theme::colors().selected_chat)
                            })
                            .hover(|item| item.bg(whochats::theme::colors().selected_message))
                            .child(page.name())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.page = page;
                                this.query.clear();
                                this.search
                                    .update(cx, |search, cx| search.set_value("", window, cx));
                                cx.notify();
                            }))
                    })
                    .collect::<Vec<_>>(),
            )
            .child(div().flex_1())
            .child(
                Button::new("edit-file")
                    .ghost()
                    .small()
                    .icon(IconName::FileText)
                    .label("Edit settings.yaml")
                    .on_click(|_, _, cx| settings::edit_file(cx)),
            )
            .child(
                Button::new("default-file")
                    .ghost()
                    .small()
                    .icon(IconName::File)
                    .label("Default settings")
                    .on_click(|_, _, cx| settings::open_defaults(cx)),
            )
    }

    fn content(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = cx.theme();
        let problem = cx.global::<Preferences>().problem.clone();
        let shown = self.shown();
        let mut content = div()
            .id("settings-page")
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_y_scroll()
            .px_6()
            .pb_8()
            .flex()
            .flex_col()
            .children(problem.map(|problem| {
                div()
                    .mt_4()
                    .p_3()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.danger)
                    .text_sm()
                    .text_color(theme.danger)
                    .child(format!(
                        "Your last usable preferences remain active.\n{problem}"
                    ))
            }));
        if shown.is_empty() {
            return content.child(
                div()
                    .pt_8()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(format!("No settings match “{}”.", self.query)),
            );
        }
        for page in Page::ALL {
            let found: Vec<_> = shown
                .iter()
                .filter(|setting| setting.page() == page)
                .collect();
            if found.is_empty() {
                continue;
            }
            content = content.child(
                div()
                    .pt_4()
                    .pb_1()
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(page.name()),
            );
            for setting in found {
                content = content.child(self.row(*setting, cx));
            }
        }
        content
    }
}

impl Render for SettingsWindow {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(|_, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
                    cx.stop_propagation();
                    window.remove_window();
                }
            }))
            .size_full()
            .font(crate::fonts::ui_font(cx))
            .text_base()
            .flex()
            .overflow_hidden()
            .bg(whochats::theme::colors().background)
            .text_color(whochats::theme::colors().text)
            .child(self.sidebar(cx))
            .child(self.content(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::{Page, Setting};

    #[test]
    fn every_setting_is_discoverable_on_its_page_and_by_search() {
        for setting in Setting::ALL {
            assert!(Page::ALL.contains(&setting.page()));
            assert!(setting.matches(&setting.title().to_lowercase()));
        }
    }
}
