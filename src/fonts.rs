use gpui_kit::{App, Font, FontFallbacks, Global, component::Theme, font};
#[cfg(feature = "bundled-fonts")]
use std::borrow::Cow;

struct UiFont(Font);

impl Global for UiFont {}

#[cfg(feature = "bundled-fonts")]
fn load_bundled_fonts(cx: &mut App) -> anyhow::Result<()> {
    macro_rules! embedded {
        ($directory:literal, $family:literal; $($weight:literal),+ $(,)?) => {
            vec![$(Cow::Borrowed(include_bytes!(concat!(
                "../assets/fonts/", $directory, "/", $family, "-", $weight, ".otf"
            )).as_slice())),+]
        };
    }
    let mut fonts = embedded!["pretendard", "Pretendard";
        "Regular", "Medium", "SemiBold",
    ];
    // Pinned upstream releases: @ibm/plex-sans-sc@1.1.0 and @ibm/plex-sans-tc@1.1.1.
    fonts.extend(embedded!["ibm-plex-sans-sc", "IBMPlexSansSC";
        "Regular", "Medium", "SemiBold",
    ]);
    fonts.extend(embedded!["ibm-plex-sans-tc", "IBMPlexSansTC";
        "Regular", "Medium", "SemiBold",
    ]);
    cx.text_system().add_fonts(fonts)
}

pub fn init(cx: &mut App) -> anyhow::Result<()> {
    #[cfg(feature = "bundled-fonts")]
    load_bundled_fonts(cx)?;

    let installed = cx.text_system().all_font_names();
    let available = |family: &str| installed.iter().any(|name| name == family);
    let family = if available("Pretendard") {
        "Pretendard"
    } else {
        ".SystemUIFont"
    };
    let mut ui_font = font(family);
    // Preserve color emoji, then prefer the requested Chinese families when available.
    // SC is the default for untagged chat text; TC covers its remaining gaps.
    let fallbacks: Vec<String> = [
        "Apple Color Emoji",
        "Noto Color Emoji",
        "Segoe UI Emoji",
        "IBM Plex Sans SC",
        "IBM Plex Sans TC",
    ]
    .into_iter()
    .filter(|family| available(family))
    .map(str::to_owned)
    .collect();
    if !fallbacks.is_empty() {
        ui_font.fallbacks = Some(FontFallbacks::from_fonts(fallbacks));
    }
    cx.set_global(UiFont(ui_font));

    // Seed the theme before component initialization probes its defaults.
    let mut theme = Theme::default();
    theme.font_family = family.into();
    theme.mono_font_family = [
        "IBM Plex Mono",
        "Noto Sans Mono",
        "DejaVu Sans Mono",
        "Liberation Mono",
        "Menlo",
        "Consolas",
    ]
    .into_iter()
    .find(|family| available(family))
    .map(Into::into)
    .unwrap_or_else(|| theme.mono_font_family.clone());
    cx.set_global(theme);
    Ok(())
}

pub fn ui_font(cx: &App) -> Font {
    cx.global::<UiFont>().0.clone()
}
