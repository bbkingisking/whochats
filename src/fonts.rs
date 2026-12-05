use gpui_kit::{App, Font, FontFallbacks, Global, component::Theme, font};
use std::borrow::Cow;

struct UiFont(Font);

impl Global for UiFont {}

pub fn init(cx: &mut App) -> anyhow::Result<()> {
    macro_rules! embedded {
        ($($weight:literal),+ $(,)?) => {
            vec![$(Cow::Borrowed(include_bytes!(concat!(
                "../assets/fonts/pretendard/Pretendard-", $weight, ".otf"
            )).as_slice())),+]
        };
    }
    cx.text_system().add_fonts(embedded![
        "Thin",
        "ExtraLight",
        "Light",
        "Regular",
        "Medium",
        "SemiBold",
        "Bold",
        "ExtraBold",
        "Black",
    ])?;

    let installed = cx.text_system().all_font_names();
    let mut ui_font = font("Pretendard");
    // Prefer Apple's bitmap emoji when available; other scripts still use
    // the platform shaper's automatic fallback through installed fonts.
    let emoji = ["Apple Color Emoji", "Noto Color Emoji", "Segoe UI Emoji"]
        .into_iter()
        .filter(|family| installed.iter().any(|name| name == family))
        .map(str::to_owned)
        .collect();
    ui_font.fallbacks = Some(FontFallbacks::from_fonts(emoji));
    cx.set_global(UiFont(ui_font));

    // Seed the theme before component initialization probes its defaults.
    let mut theme = Theme::default();
    theme.font_family = "Pretendard".into();
    theme.mono_font_family = [
        "IBM Plex Mono",
        "Noto Sans Mono",
        "DejaVu Sans Mono",
        "Liberation Mono",
        "Menlo",
        "Consolas",
    ]
    .into_iter()
    .find(|family| installed.iter().any(|name| name == family))
    .unwrap_or("Pretendard")
    .into();
    cx.set_global(theme);
    Ok(())
}

pub fn ui_font(cx: &App) -> Font {
    cx.global::<UiFont>().0.clone()
}
