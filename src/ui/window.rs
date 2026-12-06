use super::ChatWindow;
use gpui_kit::{component::Root, *};
use whochats::worker::Connection;

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("Could not load UI fonts")]
    Fonts(#[source] anyhow::Error),
    #[error("Could not open Whochats window")]
    Window(#[source] anyhow::Error),
}

pub(crate) fn open(connection: Connection, cx: &mut gpui_kit::App) -> Result<(), Error> {
    crate::fonts::init(cx).map_err(Error::Fonts)?;
    gpui_kit::init(cx);
    cx.set_app_identity(crate::app::ID, crate::app::NAME);
    crate::appearance::init(cx);
    cx.on_window_closed(|cx, _| {
        if cx.windows().is_empty() {
            cx.quit();
        }
    })
    .detach();
    let options = WindowOptions {
        app_id: Some(crate::app::ID.into()),
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(1080.), px(760.)),
            cx,
        ))),
        window_min_size: Some(size(px(720.), px(480.))),
        titlebar: Some(TitlebarOptions {
            title: Some(crate::app::NAME.into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    cx.open_window(options, move |window, cx| {
        let view = cx.new(|cx| ChatWindow::new(connection, crate::appearance::PALETTE, window, cx));
        cx.new(|cx| Root::new(view, window, cx))
    })
    .map_err(Error::Window)?;
    cx.activate(true);
    Ok(())
}
