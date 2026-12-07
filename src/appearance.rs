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
        component::{Theme, ThemeMode},
        rgb, rgba,
    };
    let colors = PALETTE;
    Theme::change(ThemeMode::Dark, None, cx);
    Theme::update(cx, |theme| {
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
