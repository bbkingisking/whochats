# whochats

Unofficial WeChat client built on [agent-wechat](https://github.com/thisnick/agent-wechat)'s backend.

Focused on lightweight, basic functionality. Full feature parity with the official client is not a goal.

## Screenshot

![Whochats simulator showing multilingual conversations, a sticker, and a shared Xiaohongshu post](assets/screenshots/whochats-demo.png)

## Features

Below is the feature roadmap. If something is not listed, it is probably out of the scope of this project. If you need a more feature-rich client, consider [agent-wechat](https://github.com/thisnick/agent-wechat).

| Feature              | Status | Notes                                                      |
| -------------------- | :----: | ---------------------------------------------------------- |
| QR login             |   ✅   |                                                            |
| Text messages        |   ✅   |                                                            |
| Image attachments    |   ✅   |                                                            |
| Video attachments    |   ✅   | Videos play in your system's default video player          |
| Embeds               |   ✅   |                                                            |
| Stickers             |   🟨   | GIF stickers work. Native .wxgf stickers not supported yet |
| Voice messages       |   ❌   | Planned                                                    |
| Voice calls          |   ❌   | Planned                                                    |
| Mini programs        |   ➖   | Out of scope                                               |
| Payments/red packets |   ➖   | Out of scope                                               |
| Video calls          |   ➖   | Out of scope                                               |
| Moments              |   ➖   | Out of scope                                               | 

## Font bundling

Pretendard, IBM Plex Sans SC, and IBM Plex Sans TC are bundled by default in Regular, Medium, and SemiBold weights. To build without bundled fonts, run `cargo build --release --no-default-features`. The application still looks for these families among installed fonts at startup, using system fallbacks where they are unavailable.
