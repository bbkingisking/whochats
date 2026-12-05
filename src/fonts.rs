use gpui_kit::{App, Font, FontFallbacks, Global, component::Theme, font};
use std::borrow::Cow;

struct UiFont(Font);

impl Global for UiFont {}

pub fn init(cx: &mut App) -> anyhow::Result<()> {
    macro_rules! embedded {
        ($directory:literal, $family:literal; $($weight:literal),+ $(,)?) => {
            vec![$(Cow::Borrowed(include_bytes!(concat!(
                "../assets/fonts/", $directory, "/", $family, "-", $weight, ".otf"
            )).as_slice())),+]
        };
    }
    let mut fonts = embedded!["pretendard", "Pretendard";
        "Thin", "ExtraLight", "Light", "Regular", "Medium", "SemiBold",
        "Bold", "ExtraBold", "Black",
    ];
    // Pinned upstream releases: @ibm/plex-sans-sc@1.1.0 and @ibm/plex-sans-tc@1.1.1.
    fonts.extend(embedded!["ibm-plex-sans-sc", "IBMPlexSansSC";
        "Thin", "ExtraLight", "Light", "Regular", "Text", "Medium", "SemiBold", "Bold",
    ]);
    fonts.extend(embedded!["ibm-plex-sans-tc", "IBMPlexSansTC";
        "Thin", "ExtraLight", "Light", "Regular", "Text", "Medium", "SemiBold", "Bold",
    ]);
    cx.text_system().add_fonts(fonts)?;

    let installed = cx.text_system().all_font_names();
    let mut ui_font = font("Pretendard");
    // Preserve color emoji, then prefer bundled Chinese faces over host fonts.
    // SC is the default for untagged chat text; TC covers its remaining gaps.
    let mut fallbacks: Vec<String> = ["Apple Color Emoji", "Noto Color Emoji", "Segoe UI Emoji"]
        .into_iter()
        .filter(|family| installed.iter().any(|name| name == family))
        .map(str::to_owned)
        .collect();
    fallbacks.extend(["IBM Plex Sans SC".to_owned(), "IBM Plex Sans TC".to_owned()]);
    ui_font.fallbacks = Some(FontFallbacks::from_fonts(fallbacks));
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
