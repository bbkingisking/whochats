use anyhow::{Context, Result, bail, ensure};
use std::{io::Read, path::Path, process::Command};

#[derive(Debug, PartialEq)]
pub enum Kind {
    Image,
    Video,
}

/// Route by content so renamed files use the same dialog as picker and drop inputs.
pub fn kind(path: &Path) -> Result<Kind> {
    let mut file = std::fs::File::open(path).context("Cannot open attachment")?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "Choose an image or video file");
    let mut header = [0; 32];
    let length = file.read(&mut header)?;
    if matches!(
        image::guess_format(&header[..length]),
        Ok(image::ImageFormat::Png | image::ImageFormat::Jpeg | image::ImageFormat::WebP)
    ) {
        return Ok(Kind::Image);
    }
    if wechat_media::inspect_video_reader(&mut file, metadata.len()).is_ok() {
        ensure!(metadata.len() <= 512 * 1024 * 1024, "Video exceeds 512 MiB");
        return Ok(Kind::Video);
    }
    bail!("Choose a PNG, JPEG, WebP image or MP4 / MOV video")
}

pub fn image_thumbnail(path: &Path) -> Result<image::Frame> {
    let mut reader = image::ImageReader::open(path)?.with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16384);
    limits.max_image_height = Some(16384);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let mut pixels = reader.decode()?.thumbnail(640, 360).into_rgba8();
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Ok(image::Frame::new(pixels))
}

/// Use the same FFmpeg dependency as backend video preparation, off the UI thread.
pub fn video_thumbnail(path: &Path) -> Result<image::Frame> {
    let output = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-threads", "1", "-i"])
        .arg(path)
        .args([
            "-map",
            "0:v:0",
            "-frames:v",
            "1",
            "-vf",
            "scale=640:360:force_original_aspect_ratio=decrease",
            "-an",
            "-threads",
            "1",
            "-f",
            "image2pipe",
            "-c:v",
            "mjpeg",
            "pipe:1",
        ])
        .output()
        .context("Cannot generate video thumbnail; FFmpeg is required")?;
    ensure!(
        output.status.success(),
        "Could not generate video thumbnail: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let mut pixels = image::load_from_memory(&output.stdout)
        .context("Cannot decode video thumbnail")?
        .into_rgba8();
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Ok(image::Frame::new(pixels))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_preview_preserves_aspect_ratio_and_converts_to_gpui_channels() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("red.png");
        image::RgbImage::from_pixel(1200, 300, image::Rgb([255, 0, 0]))
            .save(&path)
            .unwrap();
        let frame = image_thumbnail(&path).unwrap();
        assert_eq!(frame.buffer().dimensions(), (640, 160));
        assert_eq!(frame.buffer().get_pixel(0, 0).0, [0, 0, 255, 255]);
    }

    #[test]
    fn thumbnail_decodes_a_real_video_into_bounded_gpui_pixels() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("red.mp4");
        let output = Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=1280x720:d=0.1",
                "-frames:v",
                "1",
                "-c:v",
                "mpeg4",
                "-threads",
                "1",
            ])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(kind(&path).unwrap(), Kind::Video);
        let frame = video_thumbnail(&path).unwrap();
        assert_eq!(frame.buffer().dimensions(), (640, 360));
        let pixel = frame.buffer().get_pixel(320, 180).0;
        assert!(pixel[0] < 15 && pixel[1] < 15 && pixel[2] > 240);
        assert_eq!(pixel[3], 255);
    }

    #[test]
    fn routes_by_content_even_when_extensions_disagree() {
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("image.mp4");
        image::DynamicImage::new_rgb8(2, 2)
            .save_with_format(&image, image::ImageFormat::Png)
            .unwrap();
        assert_eq!(kind(&image).unwrap(), Kind::Image);
        let video = directory.path().join("video.png");
        let mut bytes = Vec::new();
        for (box_type, body) in [
            (b"ftyp", b"isom\0\0\0\0".as_slice()),
            (b"moov", b"metadata".as_slice()),
            (b"mdat", b"media".as_slice()),
        ] {
            bytes.extend_from_slice(&((body.len() + 8) as u32).to_be_bytes());
            bytes.extend_from_slice(box_type);
            bytes.extend_from_slice(body);
        }
        std::fs::write(&video, bytes).unwrap();
        assert_eq!(kind(&video).unwrap(), Kind::Video);
        std::fs::write(&video, b"not media").unwrap();
        assert!(kind(&video).is_err());
        assert!(kind(directory.path()).is_err());
    }
}
