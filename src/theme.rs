//! whochats' look: one dark theme, in `themes/whochats.json`.
//!
//! The file is a GPUI Kit theme set. Each theme's `colors` are GPUI Kit's own
//! slots, which its widgets read; its `whochats` section holds the colours
//! GPUI Kit has no slot for: message bubbles, badges, find highlights, the
//! sign-in animation. Code reads every colour,
//! both kinds, through [`colors`].

use std::{rc::Rc, sync::LazyLock};

use gpui_kit::{
    App, Hsla, Rgba,
    component::{Theme, ThemeConfig, ThemeMode, ThemeRegistry, ThemeSet},
};
use serde::Deserialize;

const THEMES: &str = include_str!("../themes/whochats.json");

/// Every colour whochats draws with, by role.
#[derive(Clone, Copy, Debug)]
pub struct Colors {
    pub background: Hsla,
    pub panel: Hsla,
    pub border: Hsla,
    pub text: Hsla,
    pub muted: Hsla,
    pub accent: Hsla,
    pub accent_ink: Hsla,
    pub logo: Hsla,
    pub incoming: Hsla,
    pub pending: Hsla,
    pub pending_border: Hsla,
    pub warning: Hsla,
    pub error: Hsla,
    pub unread: Hsla,
    pub find_match: Hsla,
    pub find_current: Hsla,
    pub sticker_hover: Hsla,
    pub qr_background: Hsla,
    pub sign_in_ink: Hsla,
    pub sign_in_logo: Hsla,
}

/// The `whochats` section of a theme.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Own {
    logo: String,
    panel: String,
    #[serde(rename = "bubble.incoming")]
    incoming: String,
    #[serde(rename = "bubble.pending")]
    pending: String,
    #[serde(rename = "bubble.pending.border")]
    pending_border: String,
    warning: String,
    error: String,
    unread: String,
    #[serde(rename = "find.match")]
    find_match: String,
    #[serde(rename = "find.current")]
    find_current: String,
    #[serde(rename = "sticker.hover")]
    sticker_hover: String,
    #[serde(rename = "qr.background")]
    qr_background: String,
    #[serde(rename = "sign_in.ink")]
    sign_in_ink: String,
    #[serde(rename = "sign_in.logo")]
    sign_in_logo: String,
}

#[derive(Deserialize)]
struct File {
    themes: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    mode: ThemeMode,
    whochats: Own,
}

struct Loaded {
    dark: ThemeConfig,
    colors: Colors,
}

fn color(value: &str) -> Result<Hsla, String> {
    Rgba::try_from(value)
        .map(Into::into)
        .map_err(|error| format!("{value}: {error}"))
}

fn load() -> Result<Loaded, String> {
    let set: ThemeSet = serde_json::from_str(THEMES).map_err(|e| e.to_string())?;
    let file: File = serde_json::from_str(THEMES).map_err(|e| e.to_string())?;
    let mut dark = set
        .themes
        .into_iter()
        .find(|theme| theme.mode.is_dark())
        .ok_or("no dark theme")?;
    let own = file
        .themes
        .into_iter()
        .find(|theme| theme.mode.is_dark())
        .ok_or("no dark theme")?
        .whochats;
    // GPUI Kit's own slots, as the theme names them.
    let slot = |name: &str, value: &Option<gpui_kit::SharedString>| {
        value
            .as_deref()
            .ok_or_else(|| format!("{name} is not set"))
            .and_then(color)
    };
    let kit = &mut dark.colors;
    let accent = slot("primary.background", &kit.primary)?;
    // Lighten the accent for text and focus outlines on dark surfaces.
    let accent_ink = Hsla { l: 0.76, ..accent };
    kit.accent_foreground = kit.primary_foreground.clone();
    kit.accent = kit.primary.clone();
    kit.list_active = kit.primary.clone();
    kit.button_primary = kit.primary.clone();
    kit.primary_hover = Some(hex(Hsla { l: 0.26, ..accent }).into());
    kit.primary_active = Some(hex(Hsla { l: 0.32, ..accent }).into());
    kit.button_primary_hover = kit.primary_hover.clone();
    kit.button_primary_active = kit.primary_active.clone();
    kit.button_primary_foreground = kit.primary_foreground.clone();
    kit.ring = Some(hex(accent_ink).into());
    kit.selection = Some(hex(Hsla { l: 0.4, ..accent }).into());
    let colors = Colors {
        background: slot("background", &kit.background)?,
        panel: color(&own.panel)?,
        border: slot("border", &kit.border)?,
        text: slot("foreground", &kit.foreground)?,
        muted: slot("muted.foreground", &kit.muted_foreground)?,
        accent,
        accent_ink,
        logo: color(&own.logo)?,
        incoming: color(&own.incoming)?,
        pending: color(&own.pending)?,
        pending_border: color(&own.pending_border)?,
        warning: color(&own.warning)?,
        error: color(&own.error)?,
        unread: color(&own.unread)?,
        find_match: color(&own.find_match)?,
        find_current: color(&own.find_current)?,
        sticker_hover: color(&own.sticker_hover)?,
        qr_background: color(&own.qr_background)?,
        sign_in_ink: color(&own.sign_in_ink)?,
        sign_in_logo: color(&own.sign_in_logo)?,
    };
    Ok(Loaded { dark, colors })
}

/// The theme file is built in and tested, so it always reads.
static LOADED: LazyLock<Loaded> =
    LazyLock::new(|| load().unwrap_or_else(|error| panic!("themes/whochats.json: {error}")));

pub fn colors() -> &'static Colors {
    &LOADED.colors
}

/// `#RRGGBB`, for colours that go into SVG.
pub fn hex(color: Hsla) -> String {
    let rgba = Rgba::from(color);
    let byte = |value: f32| (value.clamp(0., 1.) * 255.).round() as u8;
    format!(
        "#{:02x}{:02x}{:02x}",
        byte(rgba.r),
        byte(rgba.g),
        byte(rgba.b)
    )
}

/// `theme` laid over `base`: what `theme` sets, and `base` for the rest.
/// GPUI Kit fills a theme's unset colours from bare defaults, not from its
/// built-in dark theme, so the file is laid over that theme first: it sets
/// only what whochats changes.
fn over(base: &ThemeConfig, theme: &ThemeConfig) -> ThemeConfig {
    let mut merged = serde_json::to_value(base).expect("a theme serializes");
    let theme = serde_json::to_value(theme).expect("a theme serializes");
    if let (Some(into), Some(from)) = (
        merged.get_mut("colors").and_then(|c| c.as_object_mut()),
        theme.get("colors").and_then(|c| c.as_object()),
    ) {
        for (key, value) in from {
            if !value.is_null() {
                into.insert(key.clone(), value.clone());
            }
        }
    }
    for key in ["name", "mode"] {
        merged[key] = theme[key].clone();
    }
    serde_json::from_value(merged).expect("a merged theme reads")
}

/// Makes the file's dark theme GPUI Kit's, and switches to it.
/// Call after GPUI Kit's `init`.
pub fn install(cx: &mut App) {
    // `fonts::init` creates the theme before GPUI Kit's `init`, so GPUI Kit
    // never fills in its built-in themes. Switching mode applies the mode's
    // theme, and the empty one in its place is a light theme that would
    // switch the mode back, so both slots get a real theme first.
    let registry = ThemeRegistry::global(cx);
    let light = registry.default_light_theme().clone();
    let dark = Rc::new(over(registry.default_dark_theme(), &LOADED.dark));
    // A theme's fonts would replace the ones `fonts::init` picked; ours
    // names none, but keep them regardless.
    let fonts = Theme::update(cx, |theme| {
        theme.light_theme = light;
        theme.dark_theme = dark;
        (theme.font_family.clone(), theme.mono_font_family.clone())
    });
    Theme::change(ThemeMode::Dark, None, cx);
    Theme::update(cx, |theme| {
        (theme.font_family, theme.mono_font_family) = fonts;
        // Not a colour, so not in the file: the open conversation stays lit.
        theme.list.active_highlight = true;
        // GPUI Kit draws a theme file's list highlight at 20% at most;
        // whochats' is solid.
        theme.colors.list_active = colors().accent;
        theme.colors.sidebar = colors().panel;
        theme.colors.sidebar_accent = colors().accent;
        theme.colors.sidebar_foreground = colors().text;
        theme.colors.sidebar_accent_foreground = colors().text;
        theme.colors.sidebar_border = theme.colors.border;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_theme_file_reads() {
        let palette = load().unwrap().colors;
        assert_eq!(hex(palette.accent), "#3f2422");
        assert_eq!(hex(palette.logo), "#de5e54");
    }

    #[test]
    fn hex_round_trips() {
        for value in ["#c4746e", "#07c160", "#ffffff", "#000000"] {
            assert_eq!(hex(color(value).unwrap()), value);
        }
    }

    // The app's `fonts::init` creates the theme before GPUI Kit's `init`,
    // as the test does. Without the
    // built-in themes installed, the switch to dark flipped back to light,
    // and widgets whochats doesn't colour itself drew dark text on its dark
    // background (ghost buttons use `secondary_foreground`).
    #[gpui_kit::test]
    fn widgets_get_the_file_s_dark_theme(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(Theme::default());
            gpui_kit::init(cx);
            install(cx);
            let theme = Theme::global(cx);
            assert!(theme.mode.is_dark());
            for color in [theme.secondary_foreground, theme.button_foreground] {
                assert!(color.l > 0.8, "light text expected, got {color:?}");
            }
            assert_eq!(theme.background, colors().background);
            assert_eq!(theme.foreground, colors().text);
            assert_eq!(theme.primary, colors().accent);
            assert_eq!(theme.button_primary, colors().accent);
            assert_eq!(theme.accent, colors().accent);
            assert_eq!(theme.sidebar_accent, colors().accent);
            assert_eq!(theme.list_active, colors().accent);
            assert!(theme.list.active_highlight);
        });
    }
}
