use anyhow::{Context, Result, bail, ensure};
use std::{io::Read, path::Path, process::Command};

pub const MAX_CLIPBOARD_BYTES: usize = 32 * 1024 * 1024;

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
    ensure!(metadata.len() <= 512 * 1024 * 1024, "Video exceeds 512 MiB");
    if video_mime(path).is_ok() {
        return Ok(Kind::Video);
    }
    bail!("Choose a PNG, JPEG, WebP image or MP4 / MOV video")
}

/// Probe container and video stream together; the backend validates again on upload.
pub fn video_mime(path: &Path) -> Result<&'static str> {
    let metadata = std::fs::metadata(path).context("Cannot open video")?;
    ensure!(metadata.is_file(), "Choose a video file");
    ensure!(metadata.len() <= 512 * 1024 * 1024, "Video exceeds 512 MiB");
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_type:format=format_name:format_tags=major_brand",
            "-of",
            "json",
        ])
        .arg("-i")
        .arg(path)
        .output()
        .context("Cannot inspect video; FFprobe is required")?;
    ensure!(output.status.success(), "Choose a valid MP4 or MOV video");
    let probe: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    ensure!(
        probe["streams"]
            .as_array()
            .is_some_and(|streams| streams.iter().any(|stream| stream["codec_type"] == "video")),
        "Choose a video file"
    );
    let format = probe["format"]["format_name"].as_str().unwrap_or_default();
    ensure!(
        format.split(',').any(|name| matches!(name, "mov" | "mp4")),
        "Choose an MP4 or MOV video"
    );
    Ok(
        if probe["format"]["tags"]["major_brand"]
            .as_str()
            .is_some_and(|brand| brand.trim() == "qt")
        {
            "video/quicktime"
        } else {
            "video/mp4"
        },
    )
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

/// Shared ownership spans preview closures and the bounded worker queue. Once the
/// journal owns the path, dropping UI copies must no longer remove recovery data.
#[derive(Clone, Debug)]
pub struct StagedImage(std::sync::Arc<StagedFile>);
#[derive(Debug)]
struct StagedFile {
    path: std::path::PathBuf,
    journaled: std::sync::atomic::AtomicBool,
}
impl Drop for StagedFile {
    fn drop(&mut self) {
        if !self.journaled.load(std::sync::atomic::Ordering::Acquire) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}
impl StagedImage {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let directory = crate::state::default_path()?
            .parent()
            .context("State path needs a parent")?
            .join("pasted-images");
        Self::from_bytes_in(bytes, &directory)
    }
    pub(crate) fn from_bytes_in(bytes: &[u8], directory: &Path) -> Result<Self> {
        ensure!(
            bytes.len() <= MAX_CLIPBOARD_BYTES,
            "Clipboard image exceeds 32 MiB"
        );
        let mut reader =
            image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()?;
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(16384);
        limits.max_image_height = Some(16384);
        limits.max_alloc = Some(128 * 1024 * 1024);
        reader.limits(limits);
        let pixels = reader.decode().context("Cannot decode clipboard image")?;
        let mut output = std::io::Cursor::new(Vec::new());
        pixels.write_to(&mut output, image::ImageFormat::Png)?;
        ensure!(
            output.get_ref().len() <= 8 * 1024 * 1024,
            "Clipboard photo exceeds 8 MiB"
        );
        std::fs::create_dir_all(&directory)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
        }
        let mut file = tempfile::Builder::new()
            .prefix("Screenshot-")
            .suffix(".png")
            .tempfile_in(directory)?;
        use std::io::Write;
        file.write_all(output.get_ref())?;
        file.as_file().sync_all()?;
        let (_, path) = file.keep()?;
        let staged = Self(std::sync::Arc::new(StagedFile {
            path,
            journaled: std::sync::atomic::AtomicBool::new(false),
        }));
        std::fs::File::open(directory)?.sync_all()?;
        Ok(staged)
    }
    pub fn path(&self) -> &Path {
        &self.0.path
    }
    pub fn retain_for_recovery(&self) {
        self.0
            .journaled
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn clipboard_png() -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(4, 3)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    #[test]
    fn clipboard_staging_survives_queue_rejection_and_cleans_only_after_last_owner() {
        let directory = tempfile::tempdir().unwrap();
        let image = StagedImage::from_bytes_in(&clipboard_png(), directory.path()).unwrap();
        let path = image.path().to_owned();
        assert_eq!(kind(&path).unwrap(), Kind::Image);
        assert_eq!(image::image_dimensions(&path).unwrap(), (4, 3));
        let (sender, receiver) = std::sync::mpsc::sync_channel(0);
        assert!(sender.try_send(image.clone()).is_err());
        assert!(path.exists());
        let dialog = image.clone();
        drop(image);
        assert!(path.exists());
        drop(dialog);
        assert!(!path.exists());
        drop(receiver);
        assert!(StagedImage::from_bytes_in(b"invalid", directory.path()).is_err());
    }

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
        assert!(kind(&video).is_err());
        std::fs::write(&video, b"not media").unwrap();
        assert!(kind(&video).is_err());
        assert!(kind(directory.path()).is_err());
    }
}
