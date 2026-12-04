use clap::ValueEnum;

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub enum Accent {
    Green,
    Purple,
    Blue,
    Teal,
    Gold,
    #[default]
    Rose,
}

#[derive(Clone, Copy)]
pub struct Palette {
    pub accent: u32,
    pub outgoing: u32,
    pub selected_chat: u32,
    pub selected_message: u32,
    pub pending: u32,
    pub pending_border: u32,
}

impl Accent {
    pub fn palette(self, saturation: f32) -> Palette {
        // Keep the existing green appearance as the comparison baseline.
        if matches!(self, Self::Green) && saturation == 1.0 {
            return Palette {
                accent: 0x8a9a7b,
                outgoing: 0x2c3630,
                selected_chat: 0x2d3530,
                selected_message: 0x252d27,
                pending: 0x222b26,
                pending_border: 0x52604f,
            };
        }
        let accent = match self {
            Self::Green => 0x8a9a7b,
            Self::Purple => 0xa292a3,
            Self::Blue => 0x8ba4b0,
            Self::Teal => 0x7aa89f,
            Self::Gold => 0xc4b28a,
            Self::Rose => 0xc4746e,
        };
        let accent = saturate(accent, saturation);
        Palette {
            accent,
            outgoing: blend(0x181616, accent, 20),
            selected_chat: blend(0x0d0c0c, accent, 24),
            selected_message: blend(0x181616, accent, 12),
            pending: blend(0x181616, accent, 10),
            pending_border: blend(0x181616, accent, 45),
        }
    }
}

fn blend(base: u32, tint: u32, percent: u32) -> u32 {
    [16, 8, 0].into_iter().fold(0, |color, shift| {
        let channel =
            (((base >> shift) & 255) * (100 - percent) + ((tint >> shift) & 255) * percent) / 100;
        color | (channel << shift)
    })
}

// Scale HSL saturation while preserving hue and lightness.
fn saturate(color: u32, factor: f32) -> u32 {
    let channels = [16, 8, 0].map(|shift| ((color >> shift) & 255) as f32 / 255.0);
    let lo = channels.into_iter().fold(1.0_f32, f32::min);
    let hi = channels.into_iter().fold(0.0_f32, f32::max);
    let midpoint = (lo + hi) / 2.0;
    let chroma = hi - lo;
    if chroma == 0.0 {
        return color;
    }
    let scale = factor.min((1.0 - (2.0 * midpoint - 1.0).abs()) / chroma);
    channels.into_iter().fold(0, |result, channel| {
        let adjusted = ((midpoint + (channel - midpoint) * scale) * 255.0).round() as u32;
        (result << 8) | adjusted.min(255)
    })
}
