//! Persistent display-sized animations: decoded BGRA frames compressed as one
//! zstd stream. Level 1 restores 9-19x faster than decoding the backend's GIF
//! at about the GIF's size (see animation_probe). zstd's checksum covers
//! the delays and pixels; the plain header is validated against the payload.
use super::*;

const MAGIC: &[u8; 4] = b"WCA1";
const HEADER: usize = 4 + 4 + 4 + 4;
const MAX_FRAMES: u32 = 200;
const MAX_PIXELS: usize = 32 * 1024 * 1024;

/// Largest stored record worth reading for the given edge.
pub(super) fn max_bytes(edge: u32) -> u64 {
    let raw = (edge as usize * edge as usize * 4 + 8) * MAX_FRAMES as usize;
    (HEADER + zstd::zstd_safe::compress_bound(raw.min(MAX_PIXELS + 8 * 200))) as u64
}

pub(super) fn encode(pixels: &Pixels) -> Result<Vec<u8>> {
    let (w, h) = pixels.dimensions();
    let n = u32::try_from(pixels.frames.len())?;
    let mut payload = Vec::with_capacity(pixels.bytes + 8 * n as usize);
    for frame in &pixels.frames {
        let (numer, denom) = frame.delay(0).numer_denom_ms();
        payload.extend(numer.to_le_bytes());
        payload.extend(denom.to_le_bytes());
    }
    for frame in &pixels.frames {
        let bytes = frame.as_bytes(0).context("Missing frame")?;
        anyhow::ensure!(bytes.len() == (w * h * 4) as usize, "Uneven frames");
        payload.extend_from_slice(bytes);
    }
    let mut compressor = zstd::bulk::Compressor::new(1)?;
    compressor.set_parameter(zstd::stream::raw::CParameter::ChecksumFlag(true))?;
    let mut out = Vec::with_capacity(HEADER + payload.len() / 3);
    out.extend_from_slice(MAGIC);
    out.extend(w.to_le_bytes());
    out.extend(h.to_le_bytes());
    out.extend(n.to_le_bytes());
    out.extend(compressor.compress(&payload)?);
    Ok(out)
}

pub(super) fn restore(bytes: &[u8], edge: u32) -> Result<Vec<Frame>> {
    anyhow::ensure!(
        bytes.len() > HEADER && &bytes[..4] == MAGIC,
        "Not a stored animation"
    );
    let field = |i: usize| u32::from_le_bytes(bytes[4 + i * 4..8 + i * 4].try_into().unwrap());
    let (w, h, n) = (field(0), field(1), field(2));
    anyhow::ensure!(
        (1..=edge).contains(&w) && (1..=edge).contains(&h) && (2..=MAX_FRAMES).contains(&n),
        "Invalid animation header"
    );
    let frame = (w * h * 4) as usize;
    let delays = 8 * n as usize;
    anyhow::ensure!(frame * n as usize <= MAX_PIXELS, "Oversized animation");
    let expected = delays + frame * n as usize;
    let payload = zstd::bulk::decompress(&bytes[HEADER..], expected)?;
    anyhow::ensure!(payload.len() == expected, "Truncated animation");
    let (timing, pixels) = payload.split_at(delays);
    timing
        .as_chunks::<8>()
        .0
        .iter()
        .zip(pixels.chunks_exact(frame))
        .map(|(delay, data)| {
            let numer = u32::from_le_bytes(delay[..4].try_into().unwrap());
            let denom = u32::from_le_bytes(delay[4..].try_into().unwrap());
            anyhow::ensure!(denom > 0, "Invalid frame delay");
            Ok(Frame::from_parts(
                image::RgbaImage::from_raw(w, h, data.to_vec()).context("Invalid frame")?,
                0,
                0,
                image::Delay::from_numer_denom_ms(numer, denom),
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn animation(w: u32, h: u32, n: usize, seed: u8) -> Arc<Pixels> {
        let frames = (0..n)
            .map(|i| {
                Frame::from_parts(
                    image::RgbaImage::from_fn(w, h, |x, y| {
                        image::Rgba([seed, (x / 8) as u8, (y / 8) as u8, i as u8])
                    }),
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(40 + i as u32 * 10, 1),
                )
            })
            .collect();
        Arc::new(Pixels::from_frames(frames, false))
    }

    #[test]
    fn round_trip_preserves_pixels_and_delays_and_rejects_damage() {
        let original = animation(120, 96, 5, 7);
        let data = encode(&original).unwrap();
        assert!(data.len() < original.bytes / 2);
        assert!((data.len() as u64) < max_bytes(192));
        let frames = restore(&data, 192).unwrap();
        assert_eq!(frames.len(), 5);
        for (restored, frame) in frames.iter().zip(&original.frames) {
            assert_eq!(restored.buffer().as_raw(), frame.as_bytes(0).unwrap());
            assert_eq!(
                restored.delay().numer_denom_ms(),
                frame.delay(0).numer_denom_ms()
            );
        }
        // Too large for the requested edge, damaged payload, lying header.
        assert!(restore(&data, 112).is_err());
        let mut damaged = data.clone();
        *damaged.last_mut().unwrap() ^= 1;
        assert!(restore(&damaged, 192).is_err());
        let mid = HEADER + (data.len() - HEADER) / 2;
        let mut damaged = data.clone();
        damaged[mid] ^= 0x55;
        assert!(restore(&damaged, 192).is_err());
        for (offset, value) in [(12, 6u32), (12, 4), (12, 1), (4, 121)] {
            let mut lying = data.clone();
            lying[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            assert!(restore(&lying, 192).is_err(), "{offset}={value}");
        }
        assert!(restore(&data[..HEADER], 192).is_err());
        assert!(restore(b"WCA0rest-of-it-here", 192).is_err());
    }
}
