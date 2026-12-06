//! Login attempts are journaled before admission and resumed using their original key.
use crate::stickers::Pixels;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Attempt {
    pub account: String,
    pub key: String,
    pub qr: bool,
    pub operation: Option<String>,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Operation {
    pub id: String,
    pub account_id: String,
    pub kind: String,
    pub state: String,
    pub result: Value,
}
impl Operation {
    pub fn terminal(&self) -> bool {
        matches!(
            self.state.as_str(),
            "succeeded" | "failed" | "expired" | "rejected" | "cancelled" | "needs_login"
        )
    }
    pub fn label(&self) -> &'static str {
        match self.state.as_str() {
            "awaiting_scan" => "Scan with WeChat on your phone",
            "awaiting_approval" => "Confirm sign-in on your phone",
            "succeeded" => "Signed in · loading conversations…",
            "expired" => "QR code expired. Start a new sign-in when ready.",
            "rejected" => "Sign-in was declined on your phone.",
            "cancelled" => "Sign-in cancelled.",
            "failed" | "needs_login" => "Sign-in did not finish. You can try again.",
            "resuming" => "Signing in…",
            _ => "Preparing sign-in…",
        }
    }
}
#[derive(Clone, Default)]
pub struct Login {
    pub operation: Option<Operation>,
    pub qr: Option<Arc<Pixels>>,
    pub native_qr: Option<Arc<crate::loading_animation::PreparedQr>>,
    pub generation: Option<u64>,
}

impl Login {
    pub(crate) fn clear_qr(&mut self) {
        self.qr = None;
        self.native_qr = None;
        self.generation = None;
    }
}

/// Recover exact QR payload bytes, without URL normalization or UTF-8 conversion.
/// Called once per generation by the background worker; the PNG remains the fallback.
pub(crate) fn prepare_qr_png(bytes: &[u8]) -> anyhow::Result<crate::loading_animation::PreparedQr> {
    crate::loading_animation::PreparedQr::from_payload(&recover_qr_payload(bytes)?)
}

fn recover_qr_payload(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    use anyhow::{Context, ensure};
    use image::{ImageFormat, ImageReader};
    ensure!(bytes.len() <= 8 * 1024 * 1024, "QR PNG exceeds size limit");
    let mut reader = ImageReader::with_format(std::io::Cursor::new(bytes), ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(2048);
    limits.max_image_height = Some(2048);
    limits.max_alloc = Some(16 * 1024 * 1024);
    reader.limits(limits);
    let image = reader
        .decode()
        .context("Could not decode QR PNG")?
        .to_luma8();
    let mut prepared = rqrr::PreparedImage::prepare(image);
    let grids = prepared.detect_grids();
    ensure!(grids.len() == 1, "Expected exactly one QR code");
    let mut payload = Vec::new();
    grids[0]
        .decode_to(&mut payload)
        .context("Could not recover QR payload")?;
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{GrayImage, ImageFormat, Luma};
    use qrcodegen::{QrCode, QrCodeEcc, QrSegment, Version};

    fn png(image: &GrayImage) -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image.write_to(&mut bytes, ImageFormat::Png).unwrap();
        bytes.into_inner()
    }

    #[test]
    fn qr_payload_is_recovered_as_exact_bytes_without_utf8_or_url_normalization() {
        for payload in [
            b"http://weixin.qq.com/x/a%2Fb+C?x=%00".as_slice(),
            &[0, 255, 128, b'+', b'%', b'/'],
        ] {
            let code = QrCode::encode_segments_advanced(
                &[QrSegment::make_bytes(payload)],
                QrCodeEcc::High,
                Version::MIN,
                Version::MAX,
                None,
                false,
            )
            .unwrap();
            let edge = (code.size() + 8) * 6;
            let image = GrayImage::from_fn(edge as u32, edge as u32, |x, y| {
                Luma([if code.get_module(x as i32 / 6 - 4, y as i32 / 6 - 4) {
                    0
                } else {
                    255
                }])
            });
            let bytes = png(&image);
            assert_eq!(recover_qr_payload(&bytes).unwrap(), payload);
            let prepared = prepare_qr_png(&bytes).unwrap();
            let mut animation = crate::loading_animation::Animation::default();
            animation.handoff(Arc::new(prepared), std::time::Duration::ZERO);
            assert!(animation.frame(std::time::Duration::ZERO, true).complete);
        }
    }

    #[test]
    fn non_qr_and_oversized_images_are_rejected_for_native_conversion() {
        assert!(prepare_qr_png(b"invalid PNG").is_err());
        assert!(prepare_qr_png(&png(&GrayImage::from_pixel(64, 64, Luma([255])))).is_err());
        assert!(prepare_qr_png(&png(&GrayImage::new(2049, 1))).is_err());
    }
}
