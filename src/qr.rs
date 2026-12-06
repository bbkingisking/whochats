//! QR encoding independent of presentation geometry.
use qrcodegen::{QrCode, QrCodeEcc, QrSegment, Version};

pub struct Matrix(QrCode);

impl Matrix {
    pub fn from_payload(payload: &[u8]) -> anyhow::Result<Self> {
        anyhow::ensure!(!payload.is_empty(), "QR payload cannot be empty");
        // Preserve payload bytes and use the smallest version at error correction level H.
        QrCode::encode_segments_advanced(
            &[QrSegment::make_bytes(payload)],
            QrCodeEcc::High,
            Version::MIN,
            Version::MAX,
            None,
            false,
        )
        .map(Self)
        .map_err(|error| anyhow::anyhow!("QR payload does not fit: {error}"))
    }

    pub fn size(&self) -> i32 {
        self.0.size()
    }

    pub fn get_module(&self, x: i32, y: i32) -> bool {
        self.0.get_module(x, y)
    }
}

/// Recover exact QR payload bytes, without URL normalization or UTF-8 conversion.
/// Called once per generation by the background worker; the PNG remains the fallback.
pub(crate) fn prepare_png(bytes: &[u8]) -> anyhow::Result<Matrix> {
    Matrix::from_payload(&recover_qr_payload(bytes)?)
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
            let prepared = prepare_png(&bytes).unwrap();
            assert_eq!(prepared.size(), code.size());
            for y in 0..code.size() {
                for x in 0..code.size() {
                    assert_eq!(prepared.get_module(x, y), code.get_module(x, y));
                }
            }
        }
    }

    #[test]
    fn non_qr_and_oversized_images_are_rejected_for_native_conversion() {
        assert!(prepare_png(b"invalid PNG").is_err());
        assert!(prepare_png(&png(&GrayImage::from_pixel(64, 64, Luma([255])))).is_err());
        assert!(prepare_png(&png(&GrayImage::new(2049, 1))).is_err());
    }
}
