pub(crate) const BG: u32 = 0x181616;
pub(crate) const PANEL: u32 = 0x0d0c0c;
pub(crate) const BORDER: u32 = 0x302d2d;
pub(crate) const TEXT: u32 = 0xffffff;
pub(crate) const MUTED: u32 = 0xffffff;

#[derive(Clone, Copy)]
pub struct Palette {
    pub accent: u32,
    pub outgoing: u32,
    pub selected_chat: u32,
    pub selected_message: u32,
    pub pending: u32,
    pub pending_border: u32,
}

pub const PALETTE: Palette = Palette {
    accent: 0xde5e54,
    outgoing: 0x3f2422,
    selected_chat: 0x3f1f1d,
    selected_message: 0x2f1e1d,
    pending: 0x2b1d1c,
    pending_border: 0x713631,
};

pub(crate) fn init(cx: &mut gpui_kit::App) {
    use gpui_kit::{
        component::{Theme, ThemeMode, ThemeRegistry},
        rgb, rgba,
    };
    let colors = PALETTE;
    // `fonts::init` creates the theme before GPUI Kit's `init`, so GPUI Kit
    // never fills in its built-in light and dark themes. Install them before
    // switching mode: switching applies the mode's theme, and the empty one
    // in its place is a light theme that would switch the mode back.
    let registry = ThemeRegistry::global(cx);
    let (light, dark) = (
        registry.default_light_theme().clone(),
        registry.default_dark_theme().clone(),
    );
    // Their fonts would replace the ones `fonts::init` picked.
    let fonts = Theme::update(cx, |theme| {
        theme.light_theme = light;
        theme.dark_theme = dark;
        (theme.font_family.clone(), theme.mono_font_family.clone())
    });
    Theme::change(ThemeMode::Dark, None, cx);
    Theme::update(cx, |theme| {
        (theme.font_family, theme.mono_font_family) = fonts;
        theme.colors.background = rgb(BG).into();
        theme.colors.foreground = rgb(TEXT).into();
        theme.colors.border = rgb(BORDER).into();
        theme.colors.input = rgb(0x211f1f).into();
        theme.colors.caret = rgb(TEXT).into();
        theme.colors.selection = rgb(colors.accent).into();
        theme.colors.primary = rgb(colors.accent).into();
        theme.colors.ring = rgb(colors.accent).into();
        theme.colors.popover = rgb(PANEL).into();
        theme.colors.popover_foreground = rgb(TEXT).into();
        theme.colors.accent = rgb(colors.selected_message).into();
        theme.colors.accent_foreground = rgb(TEXT).into();
        theme.colors.muted_foreground = rgb(MUTED).into();
        theme.list.active_highlight = true;
        theme.colors.list_active = rgb(colors.selected_chat).into();
        theme.colors.list_hover = rgb(0x252323).into();
        theme.colors.scrollbar = rgba(0x18161600).into();
        theme.colors.scrollbar_thumb = rgb(0x4b4844).into();
        theme.colors.scrollbar_thumb_hover = rgb(0x716e61).into();
    });
}

#[cfg(test)]
mod tests {
    use gpui_kit::component::Theme;

    // `fonts::init` creates the theme before GPUI Kit's `init`. Without the
    // built-in themes installed, the switch to dark flipped back to light,
    // and widgets whochats doesn't colour itself drew dark text on its dark
    // background (ghost buttons use `secondary_foreground`).
    #[gpui_kit::test]
    fn widgets_get_dark_theme_colors(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            crate::fonts::init(cx).unwrap();
            gpui_kit::init(cx);
            super::init(cx);
            let theme = Theme::global(cx);
            assert!(theme.mode.is_dark());
            for color in [theme.secondary_foreground, theme.button_foreground] {
                assert!(color.l > 0.8, "light text expected, got {color:?}");
            }
            assert!(theme.secondary.l < 0.3);
        });
    }
}
