use gpui_kit::{AssetSource, Result, SharedString};
use std::borrow::Cow;

gpui_kit::assets::icon_assets!(
    AppIcons,
    [
        Sticker,
        Send,
        CircleCheck,
        Reply,
        Copy,
        X,
        EyeOff,
        Image,
        RotateCw
    ]
);

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if path == "icons/xiaohongshu.png" {
            return Ok(Some(Cow::Borrowed(include_bytes!(
                "../assets/icons/xiaohongshu.png"
            ))));
        }
        // The default component bundle omits these application-specific icons.
        if let Some(bytes) = AppIcons.load(path)? {
            return Ok(Some(bytes));
        }
        gpui_kit::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = gpui_kit::assets::Assets.list(path)?;
        paths.extend(AppIcons.list(path)?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}
