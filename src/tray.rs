use crate::logo;
use ksni::blocking::TrayMethods;
use std::{
    cell::Cell,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
        mpsc,
    },
    thread,
};
use whochats::model::Chat;

type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Could not allocate a {0}px tray icon")]
    Allocation(u32),
    #[error("Could not start tray service: {0}")]
    Service(#[from] ksni::Error),
    #[error("Could not spawn tray thread: {0}")]
    Thread(#[from] std::io::Error),
}
const ICON_SIZES: [u32; 5] = [16, 24, 32, 48, 64];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Request {
    Open,
    Quit,
}

/// Host changes and user requests wake the application without a tray poll.
pub(crate) struct Availability {
    state: AtomicU8,
    wake: tokio::sync::watch::Sender<()>,
}
impl Availability {
    fn new(state: u8) -> Self {
        Self {
            state: AtomicU8::new(state),
            wake: tokio::sync::watch::channel(()).0,
        }
    }
    fn load(&self, order: Ordering) -> u8 {
        self.state.load(order)
    }
    pub(crate) fn store(&self, state: u8, order: Ordering) {
        self.state.store(state, order);
        self.wake.send_replace(());
    }
    fn compare_exchange(
        &self,
        current: u8,
        new: u8,
        success: Ordering,
        failure: Ordering,
    ) -> std::result::Result<u8, u8> {
        let result = self.state.compare_exchange(current, new, success, failure);
        self.wake.send_replace(());
        result
    }
}

#[derive(Clone)]
struct Bridge {
    available: Arc<Availability>,
    requests: Arc<Mutex<mpsc::Receiver<Request>>>,
}
impl Bridge {
    fn channel() -> (Self, mpsc::Sender<Request>) {
        let (sender, receiver) = mpsc::channel();
        (
            Self {
                available: Arc::new(Availability::new(0)),
                requests: Arc::new(Mutex::new(receiver)),
            },
            sender,
        )
    }
}

pub struct Service {
    updates: mpsc::Sender<Option<bool>>,
    thread: Option<thread::JoinHandle<()>>,
    bridge: Bridge,
}

pub struct Unread {
    updates: mpsc::Sender<Option<bool>>,
    needs_attention: Cell<bool>,
    bridge: Bridge,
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
        let mut updates = unread.bridge.available.wake.subscribe();
        cx.set_global(unread);
        cx.spawn(async move |cx| {
            loop {
                updates.borrow_and_update();
                cx.update(crate::ui::lifecycle::wake);
                if updates.changed().await.is_err() {
                    break;
                }
            }
        })
        .detach();
    }
}

#[cfg(test)]
pub(crate) fn install_test_bridge(cx: &mut gpui_kit::App) -> Arc<Availability> {
    let (bridge, _) = Bridge::channel();
    bridge.available.store(1, Ordering::Release);
    let available = bridge.available.clone();
    install(
        Some(Unread {
            updates: mpsc::channel().0,
            needs_attention: Cell::new(false),
            bridge,
        }),
        cx,
    );
    available
}

pub(crate) fn usable(cx: &gpui_kit::App) -> bool {
    cx.try_global::<Unread>()
        .is_some_and(|unread| unread.bridge.available.load(Ordering::Acquire) == 1)
}

pub(crate) fn requests(cx: &gpui_kit::App) -> Vec<Request> {
    cx.try_global::<Unread>()
        .and_then(|unread| unread.bridge.requests.lock().ok())
        .map(|receiver| receiver.try_iter().collect())
        .unwrap_or_default()
}

impl Service {
    pub(crate) fn start_optional() -> Option<Self> {
        match Self::spawn(false) {
            Ok(service) => Some(service),
            Err(error) => {
                eprintln!("Could not start Whochats tray: {error}");
                None
            }
        }
    }

    #[cfg(test)]
    pub fn start() -> Result<Self> {
        Self::spawn(true)
    }

    fn spawn(assume_available: bool) -> Result<Self> {
        log::debug!("Starting tray service");
        let (updates, receiver) = mpsc::channel();
        let (bridge, requests) = Bridge::channel();
        let available = bridge.available.clone();
        let thread = thread::Builder::new()
            .name("whochats-tray".into())
            .spawn(move || {
                let result = (|| -> Result<()> {
                    let tray = Tray {
                        icons: rasterize([255; 3])?,
                        unread_icons: rasterize(logo_color())?,
                        needs_attention: false,
                        requests,
                        available: available.clone(),
                    };
                    // A successful real watcher registration is a usable reopen path.
                    // Merely exporting SNI on a bus without a host is not one.
                    let handle = tray.assume_sni_available(assume_available).spawn()?;
                    if !assume_available {
                        // An offline callback racing registration must win.
                        let _ =
                            available.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire);
                    }
                    while let Ok(Some(needs_attention)) = receiver.recv() {
                        handle.update(|tray| tray.needs_attention = needs_attention);
                    }
                    handle.shutdown().wait();
                    Ok(())
                })();
                available.store(2, Ordering::Release);
                if let Err(error) = result {
                    eprintln!("Could not start Whochats tray: {error}");
                }
            })?;
        Ok(Self {
            updates,
            thread: Some(thread),
            bridge,
        })
    }

    pub fn unread(&self) -> Unread {
        Unread {
            updates: self.updates.clone(),
            needs_attention: Cell::new(false),
            bridge: self.bridge.clone(),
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
    unread_icons: Vec<ksni::Icon>,
    needs_attention: bool,
    requests: mpsc::Sender<Request>,
    available: Arc<Availability>,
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

    fn activate(&mut self, _: i32, _: i32) {
        let _ = self.requests.send(Request::Open);
        self.available.wake.send_replace(());
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        vec![
            ksni::menu::StandardItem {
                label: "Open Whochats".into(),
                activate: Box::new(|tray: &mut Self| {
                    let _ = tray.requests.send(Request::Open);
                    tray.available.wake.send_replace(());
                }),
                ..Default::default()
            }
            .into(),
            ksni::MenuItem::Separator,
            ksni::menu::StandardItem {
                label: "Quit".into(),
                activate: Box::new(|tray: &mut Self| {
                    let _ = tray.requests.send(Request::Quit);
                    tray.available.wake.send_replace(());
                }),
                ..Default::default()
            }
            .into(),
        ]
    }

    fn watcher_online(&self) {
        log::debug!("Tray host online");
        self.available.store(1, Ordering::Release);
    }
    fn watcher_offline(&self, _: ksni::OfflineReason) -> bool {
        log::debug!("Tray host offline");
        self.available.store(2, Ordering::Release);
        true
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        // Bars that ignore NeedsAttention still need a visible unread state.
        if self.needs_attention {
            self.unread_icons.clone()
        } else {
            self.icons.clone()
        }
    }

    fn attention_icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.unread_icons.clone()
    }

    fn status(&self) -> ksni::Status {
        if self.needs_attention {
            ksni::Status::NeedsAttention
        } else {
            ksni::Status::Active
        }
    }
}

fn logo_color() -> [u8; 3] {
    let color = gpui_kit::Rgba::from(whochats::theme::colors().logo);
    [color.r, color.g, color.b].map(|v| (v * 255.).round() as u8)
}

fn rasterize([r, g, b]: [u8; 3]) -> Result<Vec<ksni::Icon>> {
    use tiny_skia::*;
    let rear = logo::bubble(false);
    let front = logo::bubble(true);
    // Crop the sidebar canvas to the artwork, leaving about 1/60 of
    // the icon on each side along the longer axis, like Rockchat.
    let bounds = rear.bounds().join(&front.bounds()).unwrap();
    let extent = bounds.width().max(bounds.height());
    let center_x = bounds.left() + bounds.width() / 2.;
    let center_y = bounds.top() + bounds.height() / 2.;
    let fill = Paint::default();
    let clear = Paint {
        blend_mode: BlendMode::Clear,
        ..Default::default()
    };
    let stroke = Stroke {
        width: logo::GAP_STROKE,
        line_join: LineJoin::Round,
        ..Default::default()
    };
    ICON_SIZES
        .into_iter()
        .map(|size| {
            let mut pixmap = Pixmap::new(size, size).ok_or(Error::Allocation(size))?;
            let scale = size as f32 * (1. - 2. / 60.) / extent;
            let half = size as f32 / 2.;
            let transform = Transform::from_translate(half, half)
                .pre_scale(scale, scale)
                .pre_translate(-center_x, -center_y);
            pixmap.fill_path(&rear, &fill, FillRule::Winding, transform, None);
            pixmap.stroke_path(&front, &clear, &stroke, transform, None);
            pixmap.fill_path(&front, &fill, FillRule::Winding, transform, None);
            for (x, y, radius) in logo::EYES {
                let eye = PathBuilder::from_circle(x, y, radius).unwrap();
                pixmap.fill_path(&eye, &clear, FillRule::Winding, transform, None);
            }
            // SNI uses straight ARGB, even at partially covered edges.
            let data = pixmap
                .pixels()
                .iter()
                .flat_map(|p| [p.alpha(), r, g, b])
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
    fn tray_activation_menu_and_host_lifecycle_use_the_app_bridge() {
        let (bridge, requests) = Bridge::channel();
        let mut tray = Tray {
            icons: Vec::new(),
            unread_icons: Vec::new(),
            needs_attention: false,
            requests,
            available: bridge.available.clone(),
        };
        tray.activate(0, 0);
        let menu = tray.menu();
        let ksni::MenuItem::Standard(open) = &menu[0] else {
            panic!("Open menu item")
        };
        let ksni::MenuItem::Standard(quit) = &menu[2] else {
            panic!("Quit menu item")
        };
        (open.activate)(&mut tray);
        (quit.activate)(&mut tray);
        assert_eq!(
            bridge
                .requests
                .lock()
                .unwrap()
                .try_iter()
                .collect::<Vec<_>>(),
            vec![Request::Open, Request::Open, Request::Quit]
        );
        tray.watcher_online();
        assert_eq!(bridge.available.load(Ordering::Acquire), 1);
        assert!(tray.watcher_offline(ksni::OfflineReason::No));
        // Registration completion cannot override a concurrent offline event.
        assert!(
            bridge
                .available
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        );
        assert_eq!(bridge.available.load(Ordering::Acquire), 2);
    }

    #[test]
    fn embedded_icon_has_visible_pixels_at_every_advertised_size() {
        let tray = Tray {
            icons: rasterize([255; 3]).unwrap(),
            unread_icons: rasterize(logo_color()).unwrap(),
            needs_attention: false,
            requests: mpsc::channel().0,
            available: Arc::new(Availability::new(0)),
        };
        assert!(tray.icon_name().is_empty());
        for (icon, size) in tray.icon_pixmap().iter().zip(ICON_SIZES) {
            assert_eq!((icon.width, icon.height), (size as i32, size as i32));
            assert_eq!(icon.data.len(), (size * size * 4) as usize);
            assert!(icon.data.chunks_exact(4).any(|p| p[0] == 255));
            assert!(icon.data.chunks_exact(4).any(|p| p[0] == 0));
            let width = size as usize;
            let occupied = |x: usize| icon.data.chunks_exact(width * 4).any(|row| row[x * 4] > 0);
            let margin = width / 60;
            assert_eq!((0..width).find(|&x| occupied(x)), Some(margin));
            assert_eq!((0..width).rfind(|&x| occupied(x)), Some(width - margin - 1));
        }
    }

    #[test]
    fn attention_recolors_the_entire_logo_without_changing_coverage() {
        let normal = rasterize([255; 3]).unwrap();
        let unread = rasterize(logo_color()).unwrap();
        for (normal, unread) in normal.iter().zip(&unread) {
            for (a, b) in normal.data.chunks_exact(4).zip(unread.data.chunks_exact(4)) {
                assert_eq!(a[0], b[0]);
                if a[0] != 0 {
                    assert_eq!(a[1..], [255; 3]);
                    assert_eq!(b[1..], [0xde, 0x5e, 0x54]);
                }
            }
        }
        let icon = normal.iter().find(|i| i.width == 64).unwrap();
        let alpha = |x: usize, y: usize| icon.data[(y * 64 + x) * 4];
        for (x, y) in [(17, 20), (35, 20), (35, 40), (51, 40)] {
            assert_eq!(alpha(x, y), 0);
        }
        assert_eq!(alpha(39, 25), 0);
        assert_eq!(alpha(15, 30), 255);
        assert_eq!(alpha(42, 43), 255);
    }

    #[test]
    fn attention_tracks_all_chats_without_duplicate_updates() {
        let (updates, receiver) = mpsc::channel();
        let unread = Unread {
            updates,
            needs_attention: Cell::new(false),
            bridge: Bridge::channel().0,
        };
        let mut chats: Vec<Chat> = serde_json::from_value(serde_json::json!([
            {"id": "first", "unreadCount": 0},
            {"id": "second", "unreadCount": 2}
        ]))
        .unwrap();
        let mut tray = Tray {
            icons: rasterize([255; 3]).unwrap(),
            unread_icons: rasterize(logo_color()).unwrap(),
            needs_attention: false,
            requests: mpsc::channel().0,
            available: Arc::new(Availability::new(0)),
        };
        let pixels = |tray: &Tray| {
            tray.icon_pixmap()
                .into_iter()
                .map(|icon| icon.data)
                .collect::<Vec<_>>()
        };
        let normal = pixels(&tray);
        assert_eq!(tray.status(), ksni::Status::Active);
        unread.update(&chats);
        tray.needs_attention = receiver.try_recv().unwrap().unwrap();
        assert_eq!(tray.status(), ksni::Status::NeedsAttention);
        assert_ne!(pixels(&tray), normal);
        assert_eq!(
            pixels(&tray),
            tray.attention_icon_pixmap()
                .into_iter()
                .map(|icon| icon.data)
                .collect::<Vec<_>>()
        );
        chats[0].unread_count = 1;
        chats[1].unread_count = 0;
        unread.update(&chats);
        assert!(receiver.try_recv().is_err());
        chats[0].unread_count = 0;
        unread.update(&chats);
        tray.needs_attention = receiver.try_recv().unwrap().unwrap();
        assert_eq!(tray.status(), ksni::Status::Active);
        assert_eq!(pixels(&tray), normal);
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
        // Service::start returns before the tray thread registers its bus name.
        let prefix = format!("org.kde.StatusNotifierItem-{}-", std::process::id());
        let name = (0..100)
            .find_map(|_| {
                let names = Command::new("busctl")
                    .args(["--user", "--no-legend", "list"])
                    .output()
                    .unwrap();
                assert!(names.status.success());
                let names = String::from_utf8(names.stdout).unwrap();
                let name = names
                    .lines()
                    .filter_map(|line| line.split_whitespace().next())
                    .find(|name| name.starts_with(&prefix));
                if name.is_none() {
                    thread::sleep(Duration::from_millis(10));
                }
                name.map(str::to_owned)
            })
            .expect("tray never registered its bus name");
        let assert_status = |expected: &str| {
            for _ in 0..100 {
                let result = Command::new("busctl")
                    .args([
                        "--user",
                        "--json=short",
                        "get-property",
                        &name,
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
