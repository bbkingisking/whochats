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
