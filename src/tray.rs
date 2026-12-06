use ksni::blocking::TrayMethods;
use resvg::{tiny_skia, usvg};
use std::{cell::Cell, sync::mpsc, thread};
use whochats::model::Chat;

type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Could not parse embedded tray icon: {0}")]
    Icon(#[from] usvg::Error),
    #[error("Could not allocate a {0}px tray icon")]
    Allocation(u32),
    #[error("Could not start tray service: {0}")]
    Service(#[from] ksni::Error),
    #[error("Could not spawn tray thread: {0}")]
    Thread(#[from] std::io::Error),
}
const SVG: &[u8] = include_bytes!("../assets/icons/wechat.svg");
const ICON_SIZES: [u32; 5] = [16, 24, 32, 48, 64];

pub struct Service {
    updates: mpsc::Sender<Option<bool>>,
    thread: Option<thread::JoinHandle<()>>,
}

pub struct Unread {
    updates: mpsc::Sender<Option<bool>>,
    needs_attention: Cell<bool>,
}

impl gpui_kit::Global for Unread {}

impl Unread {
    pub fn update(&self, chats: &[Chat]) {
        let needs_attention = chats.iter().any(|chat| chat.unread_count > 0);
        if self.needs_attention.replace(needs_attention) != needs_attention {
            let _ = self.updates.send(Some(needs_attention));
        }
    }
}

pub(crate) fn install(unread: Option<Unread>, cx: &mut gpui_kit::App) {
    if let Some(unread) = unread {
        cx.set_global(unread);
    }
}

impl Service {
    pub(crate) fn start_optional() -> Option<Self> {
        // D-Bus registration is optional and must never delay the first window.
        match Self::spawn(|receiver| match Self::open_handle() {
            Ok(handle) => Self::listen(handle, receiver),
            Err(error) => eprintln!("Could not start Whochats tray: {error}"),
        }) {
            Ok(service) => Some(service),
            Err(error) => {
                eprintln!("Could not start Whochats tray: {error}");
                None
            }
        }
    }

    #[cfg(test)]
    pub fn start() -> Result<Self> {
        let handle = Self::open_handle()?;
        Self::spawn(move |receiver| Self::listen(handle, receiver))
    }

    fn open_handle() -> Result<ksni::blocking::Handle<Tray>> {
        let tray = Tray {
            icons: rasterize(SVG, &ICON_SIZES)?,
            needs_attention: false,
        };
        // Keep listening if the bar starts after us or is restarted.
        Ok(tray.assume_sni_available(true).spawn()?)
    }

    fn listen(handle: ksni::blocking::Handle<Tray>, receiver: mpsc::Receiver<Option<bool>>) {
        while let Ok(Some(needs_attention)) = receiver.recv() {
            handle.update(|tray| tray.needs_attention = needs_attention);
        }
        handle.shutdown().wait();
    }

    fn spawn(run: impl FnOnce(mpsc::Receiver<Option<bool>>) + Send + 'static) -> Result<Self> {
        let (updates, receiver) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("whochats-tray".into())
            .spawn(move || run(receiver))?;
        Ok(Self {
            updates,
            thread: Some(thread),
        })
    }

    pub fn unread(&self) -> Unread {
        Unread {
            updates: self.updates.clone(),
            needs_attention: Cell::new(false),
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.updates.send(None);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Tray {
    icons: Vec<ksni::Icon>,
    needs_attention: bool,
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        crate::app::ID.into()
    }

    fn title(&self) -> String {
        crate::app::NAME.into()
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::Communications
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.icons.clone()
    }

    fn status(&self) -> ksni::Status {
        if self.needs_attention {
            ksni::Status::NeedsAttention
        } else {
            ksni::Status::Active
        }
    }
}

fn rasterize(svg: &[u8], sizes: &[u32]) -> Result<Vec<ksni::Icon>> {
    let tree = usvg::Tree::from_data(svg, &usvg::Options::default())?;
    sizes
        .iter()
        .map(|&size| {
            let mut pixmap = tiny_skia::Pixmap::new(size, size).ok_or(Error::Allocation(size))?;
            let scale = size as f32 / tree.size().width().max(tree.size().height());
            let transform = tiny_skia::Transform::from_translate(
                (size as f32 - tree.size().width() * scale) / 2.,
                (size as f32 - tree.size().height() * scale) / 2.,
            )
            .pre_scale(scale, scale);
            resvg::render(&tree, transform, &mut pixmap.as_mut());
            // tiny-skia stores premultiplied RGBA; SNI needs straight ARGB,
            // in network byte order, including at the antialiased edges.
            let data = pixmap
                .pixels()
                .iter()
                .flat_map(|pixel| {
                    let pixel = pixel.demultiply();
                    [pixel.alpha(), pixel.red(), pixel.green(), pixel.blue()]
                })
                .collect();
            Ok(ksni::Icon {
                width: size as i32,
                height: size as i32,
                data,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ksni::Tray as _;

    #[test]
    fn embedded_icon_has_visible_pixels_at_every_advertised_size() {
        let tray = Tray {
            icons: rasterize(SVG, &ICON_SIZES).unwrap(),
            needs_attention: false,
        };
        assert!(tray.icon_name().is_empty());
        for (icon, size) in tray.icon_pixmap().iter().zip(ICON_SIZES) {
            assert_eq!((icon.width, icon.height), (size as i32, size as i32));
            assert_eq!(icon.data.len(), (size * size * 4) as usize);
            assert!(icon.data.chunks_exact(4).any(|p| p[0] == 255));
            assert!(icon.data.chunks_exact(4).any(|p| p[0] == 0));
        }
    }

    #[test]
    fn dbus_pixels_use_straight_alpha_and_argb_byte_order() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"><path fill="#804020" fill-opacity="0.5" d="M0 0h1v1H0z"/></svg>"##;
        let icon = rasterize(svg, &[1]).unwrap().remove(0);
        assert_eq!(icon.data, [128, 128, 64, 32]);
    }

    #[test]
    fn attention_tracks_all_chats_without_duplicate_updates() {
        let (updates, receiver) = mpsc::channel();
        let unread = Unread {
            updates,
            needs_attention: Cell::new(false),
        };
        let mut chats: Vec<Chat> = serde_json::from_value(serde_json::json!([
            {"id": "first", "unreadCount": 0},
            {"id": "second", "unreadCount": 2}
        ]))
        .unwrap();
        let mut tray = Tray {
            icons: Vec::new(),
            needs_attention: false,
        };
        assert_eq!(tray.status(), ksni::Status::Active);
        unread.update(&chats);
        tray.needs_attention = receiver.try_recv().unwrap().unwrap();
        assert_eq!(tray.status(), ksni::Status::NeedsAttention);
        chats[0].unread_count = 1;
        chats[1].unread_count = 0;
        unread.update(&chats);
        assert!(receiver.try_recv().is_err());
        chats[0].unread_count = 0;
        unread.update(&chats);
        tray.needs_attention = receiver.try_recv().unwrap().unwrap();
        assert_eq!(tray.status(), ksni::Status::Active);
        unread.update(&chats);
        assert!(receiver.try_recv().is_err());
        chats[0].unread_count = 1;
        unread.update(&chats);
        assert_eq!(receiver.try_recv().unwrap(), Some(true));
        unread.update(&[]);
        assert_eq!(receiver.try_recv().unwrap(), Some(false));
    }

    #[test]
    #[ignore = "requires dbus-run-session and busctl"]
    fn unread_transitions_are_exported_over_dbus() {
        use std::{process::Command, time::Duration};

        let service = Service::start().unwrap();
        let unread = service.unread();
        let names = Command::new("busctl")
            .args(["--user", "--no-legend", "list"])
            .output()
            .unwrap();
        assert!(names.status.success());
        let names = String::from_utf8(names.stdout).unwrap();
        let prefix = format!("org.kde.StatusNotifierItem-{}-", std::process::id());
        let name = names
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .find(|name| name.starts_with(&prefix))
            .unwrap();
        let assert_status = |expected: &str| {
            for _ in 0..100 {
                let result = Command::new("busctl")
                    .args([
                        "--user",
                        "--json=short",
                        "get-property",
                        name,
                        "/StatusNotifierItem",
                        "org.kde.StatusNotifierItem",
                        "Status",
                    ])
                    .output()
                    .unwrap();
                assert!(result.status.success());
                let value: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
                if value["data"] == expected {
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
            panic!("tray never reported {expected}");
        };
        assert_status("Active");
        let chats: Vec<Chat> = serde_json::from_value(serde_json::json!([
            {"id": "unread-chat", "unreadCount": 3}
        ]))
        .unwrap();
        unread.update(&chats);
        assert_status("NeedsAttention");
        unread.update(&[]);
        assert_status("Active");
        // Shutdown must finish even while the UI still holds its publisher.
        drop(service);
    }
}
