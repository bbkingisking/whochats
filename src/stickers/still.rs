//! Persistent display pixels only. The key distinguishes a one-frame picker
//! tile from the full-size sticker, even when both use the same local asset.
use super::{decoded::Profile, *};
use std::time::{SystemTime, UNIX_EPOCH};

const AVATAR_LIFETIME: u64 = 3600;
// Little-endian trailer after tightly packed BGRA8: width, height, avatar
// timestamp, CRC32. Truncating the trailer lets GPUI take the buffer as-is.
const TRAILER: usize = 4 + 4 + 8 + 4;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn encode(pixels: &Pixels, stamp: u64) -> Vec<u8> {
    let (width, height) = pixels.dimensions();
    let mut bytes = Vec::with_capacity(pixels.bytes + TRAILER);
    bytes.extend_from_slice(pixels.frames[0].as_bytes(0).expect("decoded frame"));
    bytes.extend(width.to_le_bytes());
    bytes.extend(height.to_le_bytes());
    bytes.extend(stamp.to_le_bytes());
    bytes.extend(crc32fast::hash(&bytes).to_le_bytes());
    bytes
}

fn restore(mut bytes: Vec<u8>, edge: u32, avatar: bool) -> Result<(Frame, bool)> {
    let len = bytes.len().checked_sub(TRAILER).context("Short still")?;
    let tail = &bytes[len..];
    let w = u32::from_le_bytes(tail[..4].try_into()?);
    let h = u32::from_le_bytes(tail[4..8].try_into()?);
    let stamp = u64::from_le_bytes(tail[8..16].try_into()?);
    let crc = u32::from_le_bytes(tail[16..].try_into()?);
    anyhow::ensure!(
        (1..=edge).contains(&w) && (1..=edge).contains(&h) && len == (w * h * 4) as usize,
        "Invalid still dimensions"
    );
    let stale = avatar
        && now()
            .checked_sub(stamp)
            .context("Future avatar timestamp")?
            >= AVATAR_LIFETIME;
    anyhow::ensure!(crc32fast::hash(&bytes[..len + 16]) == crc, "Damaged still");
    bytes.truncate(len);
    Ok((
        Frame::new(image::RgbaImage::from_raw(w, h, bytes).context("Invalid still")?),
        stale,
    ))
}

pub(crate) struct DisplayPixels {
    pub pixels: Arc<Pixels>,
    pub stale: bool,
}

struct Entry {
    edge: u32,
    lookup: String,
    moving: Option<String>,
}

impl Entry {
    fn new(key: &ImageKey, identity: &str) -> Option<Self> {
        let profile = key.profile();
        let edge = match profile {
            Profile::Avatar => 96,
            Profile::Tile => 112,
            Profile::Animation => 192,
            Profile::Thumbnail => 320,
            Profile::Photo(false) => 640,
            Profile::Photo(true) => return None,
        };

        let lookup = format!("bgra-v1/{edge}/{identity}");
        // Only hover and message playback ask for frames. A picker tile never
        // reads an animation entry and an animation entry never answers a tile.
        let moving =
            (profile == Profile::Animation).then(|| format!("zstd-bgra-v1/{edge}/{identity}"));

        Some(Self {
            edge,
            lookup,
            moving,
        })
    }

    fn read(
        &self,
        namespace: &str,
        key: &ImageKey,
        db: &cache::Cache,
    ) -> Result<Option<DisplayPixels>> {
        let edge = self.edge;
        let lookup = &self.lookup;
        let profile = key.profile();
        let avatar = profile == Profile::Avatar;
        let started = Instant::now();
        if let Some(moving) = &self.moving
            && let Ok(Some((data, digest))) = db.object(moving, animation::max_bytes(edge))
        {
            match animation::restore(&data, edge) {
                Ok(frames) => {
                    let pixels = decoded::intern(namespace, key, b"animation", &digest, || {
                        Ok(Arc::new(Pixels::from_frames(frames, false)))
                    })?;
                    log::debug!(
                        "animation hit frames={} bytes={} stored={} elapsed_us={}",
                        pixels.frames.len(),
                        pixels.bytes,
                        data.len(),
                        started.elapsed().as_micros()
                    );
                    return Ok(Some(DisplayPixels {
                        pixels,
                        stale: false,
                    }));
                }
                Err(_) => log::debug!("stored animation invalid, decoding original"),
            }
        }
        if let Ok(Some((data, digest))) =
            db.object(lookup, (edge * edge * 4) as u64 + TRAILER as u64)
        {
            if let Ok((frame, stale)) = restore(data, edge, avatar) {
                let pixels = decoded::intern(namespace, key, b"still", &digest, || {
                    Ok(Arc::new(Pixels::from_frames(vec![frame], false)))
                })?;
                log::debug!(
                    "still hit profile={profile:?} stale={stale} bytes={} elapsed_us={}",
                    pixels.bytes,
                    started.elapsed().as_micros()
                );
                return Ok(Some(DisplayPixels { pixels, stale }));
            }
            log::debug!("still invalid profile={profile:?}");
        }

        Ok(None)
    }
}

pub(super) fn read(
    namespace: &str,
    key: &ImageKey,
    identity: &str,
    db: &cache::Cache,
) -> Result<Option<DisplayPixels>> {
    let Some(entry) = Entry::new(key, identity) else {
        return Ok(None);
    };
    entry.read(namespace, key, db)
}

pub(super) fn load(
    backend: &Backend,
    key: &ImageKey,
    identity: &str,
    cache: Option<&mut cache::Cache>,
    original: impl FnOnce(Option<&mut cache::Cache>) -> Result<Arc<Pixels>>,
) -> Result<Arc<Pixels>> {
    load_with_preview(backend, key, identity, cache, |_| {}, original)
}

pub(super) fn load_with_preview(
    backend: &Backend,
    key: &ImageKey,
    identity: &str,
    cache: Option<&mut cache::Cache>,
    preview: impl FnOnce(Arc<Pixels>),
    original: impl FnOnce(Option<&mut cache::Cache>) -> Result<Arc<Pixels>>,
) -> Result<Arc<Pixels>> {
    let Some(db) = cache else {
        return original(None);
    };
    let Some(entry) = Entry::new(key, identity) else {
        return original(Some(db));
    };
    let namespace = backend.cache_namespace();
    if let Some(hit) = entry.read(namespace, key, db)? {
        if !hit.stale {
            return Ok(hit.pixels);
        }
        preview(hit.pixels);
    }
    let Entry { lookup, moving, .. } = entry;
    let profile = key.profile();
    let avatar = profile == Profile::Avatar;
    let pixels = original(Some(db))?;
    // A real animation and a safety-truncated animation must both go
    // through the animation decoder on the next cold request.
    if pixels.frames.len() == 1 && !pixels.still_only {
        let start = Instant::now();
        let data = encode(&pixels, if avatar { now() } else { 0 });
        match db.write(&lookup, &data) {
            Ok(digest) => {
                log::debug!(
                    "still stored profile={profile:?} bytes={} elapsed_us={}",
                    pixels.bytes,
                    start.elapsed().as_micros()
                );
                return decoded::intern(namespace, key, b"still", &digest, || Ok(pixels));
            }
            Err(_) => log::warn!("Could not store display pixels profile={profile:?}"),
        }
    } else if let Some(moving) = moving
        && pixels.frames.len() > 1
        && !pixels.still_only
    {
        let start = Instant::now();
        let stored = animation::encode(&pixels).and_then(|data| {
            let len = data.len();
            db.write(&moving, &data).map(|digest| (digest, len))
        });
        match stored {
            Ok((digest, len)) => {
                log::debug!(
                    "animation stored frames={} bytes={} stored={len} elapsed_us={}",
                    pixels.frames.len(),
                    pixels.bytes,
                    start.elapsed().as_micros()
                );
                return decoded::intern(namespace, key, b"animation", &digest, || Ok(pixels));
            }
            Err(_) => log::warn!("Could not store animation frames"),
        }
    }
    Ok(pixels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn pixels(w: u32, h: u32, seed: u8) -> Arc<Pixels> {
        let frame = Frame::new(image::RgbaImage::from_pixel(
            w,
            h,
            image::Rgba([seed, 33, 19, 128]),
        ));
        Arc::new(Pixels::from_frames(vec![frame], false))
    }

    fn tile(id: usize) -> ImageKey {
        ImageKey {
            account: "fixture".into(),
            target: ImageTarget::Sticker(StickerSource::Saved {
                sticker_id: id.to_string(),
            }),
            animated: false,
        }
    }

    #[test]
    fn bgra_round_trip_validates_pixels_and_reports_avatar_freshness() {
        let original = pixels(96, 72, 17);
        let data = encode(&original, now());
        let ptr = data.as_ptr();
        let (frame, stale) = restore(data.clone(), 96, true).unwrap();
        assert!(!stale);
        assert_eq!(
            frame.buffer().as_raw(),
            original.frames[0].as_bytes(0).unwrap()
        );
        assert!(restore(data.clone(), 95, true).is_err());
        assert!(restore(vec![1; 10], 96, true).is_err());
        let mut damaged = data.clone();
        damaged[0] ^= 1;
        assert!(restore(damaged, 96, true).is_err());
        assert!(
            restore(encode(&original, now() - AVATAR_LIFETIME), 96, true)
                .unwrap()
                .1
        );
        assert!(restore(encode(&original, now() + 3600), 96, true).is_err());
        assert_eq!(restore(data, 96, true).unwrap().0.buffer().as_ptr(), ptr);
    }

    #[test]
    fn reopened_stills_share_pixels_and_do_not_mask_animation_or_cross_accounts() {
        let dir = tempfile::tempdir().unwrap();
        let backend = Backend::stub(|name, _| panic!("unexpected {name}"));
        let mut db = cache::Cache::open(dir.path()).unwrap();
        for n in 0..2 {
            let key = tile(n);
            let id = media_identity(&backend, &key).unwrap();
            load(&backend, &key, &id, Some(&mut db), |_| {
                Ok(pixels(112, 100, 2))
            })
            .unwrap();
        }
        drop(db);
        let mut db = cache::Cache::open(dir.path()).unwrap();
        let stopped = AtomicBool::new(false);
        let a = load_cached(&backend, &tile(0), &stopped, Some(&mut db)).unwrap();
        let b = load_cached(&backend, &tile(1), &stopped, Some(&mut db)).unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        for key in [
            ImageKey {
                animated: true,
                ..tile(0)
            },
            ImageKey {
                account: "other".into(),
                ..tile(0)
            },
        ] {
            let id = media_identity(&backend, &key).unwrap();
            let result = load(&backend, &key, &id, Some(&mut db), |_| Ok(pixels(1, 1, 1))).unwrap();
            assert_eq!(result.dimensions(), (1, 1));
        }
    }

    #[test]
    fn corrupt_and_expired_entries_are_repaired_and_write_failures_are_nonfatal() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = cache::Cache::open(dir.path()).unwrap();
        let backend = Backend::stub(|name, _| panic!("unexpected {name}"));
        let key = ImageKey {
            target: ImageTarget::Avatar("contact".into()),
            ..tile(0)
        };
        let id = media_identity(&backend, &key).unwrap();
        let lookup = format!("bgra-v1/96/{id}");
        db.write(&lookup, &encode(&pixels(96, 96, 7), now() - 7200))
            .unwrap();
        let previewed = std::cell::Cell::new(false);
        let failed = load_with_preview(
            &backend,
            &key,
            &id,
            Some(&mut db),
            |old| {
                assert_eq!(old.frames[0].as_bytes(0).unwrap()[0], 7);
                previewed.set(true);
            },
            |_| {
                assert!(previewed.get());
                anyhow::bail!("offline")
            },
        );
        assert!(failed.is_err());
        assert!(
            read(backend.cache_namespace(), &key, &id, &db)
                .unwrap()
                .unwrap()
                .stale
        );
        for invalid in [
            vec![0; 7],
            vec![0; 96 * 96 * 4 + TRAILER + 1],
            encode(&pixels(96, 96, 0), now() - 7200),
        ] {
            db.write(&lookup, &invalid).unwrap();
            let first = load(&backend, &key, &id, Some(&mut db), |_| {
                Ok(pixels(96, 96, 1))
            })
            .unwrap();
            assert_eq!(first.frames[0].as_bytes(0).unwrap()[0], 1);
            drop(first);
            let hit = load_cached(&backend, &key, &AtomicBool::new(false), Some(&mut db)).unwrap();
            assert_eq!(hit.frames[0].as_bytes(0).unwrap()[0], 1);
        }
        db.make_read_only();
        let result = load(&backend, &tile(1), "fresh", Some(&mut db), |_| {
            Ok(pixels(1, 1, 2))
        })
        .unwrap();
        assert_eq!(result.bytes, 4);
    }

    fn frames(n: usize, seed: u8, still_only: bool) -> Arc<Pixels> {
        let frames = (0..n)
            .map(|i| {
                Frame::from_parts(
                    image::RgbaImage::from_pixel(150, 120, image::Rgba([seed, i as u8, 3, 255])),
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(70, 1),
                )
            })
            .collect();
        Arc::new(Pixels::from_frames(frames, still_only))
    }

    #[test]
    fn animations_survive_reopen_without_answering_tiles_and_repair_damage() {
        let dir = tempfile::tempdir().unwrap();
        let backend = Backend::stub(|name, _| panic!("unexpected {name}"));
        let moving = ImageKey {
            animated: true,
            ..tile(0)
        };
        let id = media_identity(&backend, &moving).unwrap();
        let mut db = cache::Cache::open(dir.path()).unwrap();
        let first = load(&backend, &moving, &id, Some(&mut db), |_| {
            Ok(frames(4, 9, false))
        })
        .unwrap();
        assert_eq!(first.frames.len(), 4);
        drop((first, db));
        let mut db = cache::Cache::open(dir.path()).unwrap();
        let stopped = AtomicBool::new(false);
        let warm = load_cached(&backend, &moving, &stopped, Some(&mut db)).unwrap();
        assert_eq!(warm.frames.len(), 4);
        assert_eq!(warm.frames[3].as_bytes(0).unwrap()[..2], [9, 3]);
        assert_eq!(warm.frames[3].delay(0).numer_denom_ms(), (70, 1));
        drop(warm);
        // The idle tile of the same sticker still needs its own still.
        let still = load(&backend, &tile(0), &id, Some(&mut db), |_| {
            Ok(pixels(112, 90, 5))
        })
        .unwrap();
        assert_eq!(still.frames.len(), 1);
        drop(still);
        // A damaged entry falls back to the original and is replaced.
        let lookup = format!("zstd-bgra-v1/192/{id}");
        db.write(&lookup, b"WCA1 damaged").unwrap();
        let repaired = load(&backend, &moving, &id, Some(&mut db), |_| {
            Ok(frames(3, 1, false))
        })
        .unwrap();
        assert_eq!(repaired.frames.len(), 3);
        drop(repaired);
        assert_eq!(
            load_cached(&backend, &moving, &stopped, Some(&mut db))
                .unwrap()
                .frames
                .len(),
            3
        );
        // Safety-truncated decodes are never persisted, as frames or still.
        let other = ImageKey {
            animated: true,
            ..tile(1)
        };
        let other_id = media_identity(&backend, &other).unwrap();
        load(&backend, &other, &other_id, Some(&mut db), |_| {
            Ok(frames(1, 2, true))
        })
        .unwrap();
        for prefix in ["zstd-bgra-v1", "bgra-v1"] {
            assert!(
                db.object(&format!("{prefix}/192/{other_id}"), 1 << 30)
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    #[ignore = "release-mode warm picker probe"]
    fn warm_picker_workload() {
        let dir = tempfile::tempdir().unwrap();
        let backend = Backend::stub(|name, _| panic!("warm picker contacted backend: {name}"));
        let mut db = cache::Cache::open(dir.path()).unwrap();
        for id in 0..156 {
            let key = tile(id);
            let identity = media_identity(&backend, &key).unwrap();
            load(&backend, &key, &identity, Some(&mut db), |_| {
                Ok(pixels(112, 100, id as u8))
            })
            .unwrap();
        }
        drop(db);
        let mut durations = vec![];
        let mut batches = vec![];
        for _ in 0..5 {
            let mut db = cache::Cache::open(dir.path()).unwrap();
            let mut resident = vec![];
            let batch = Instant::now();
            for id in 0..156 {
                let started = Instant::now();
                let p = load_cached(&backend, &tile(id), &AtomicBool::new(false), Some(&mut db))
                    .unwrap();
                durations.push(started.elapsed());
                assert_eq!(p.frames[0].as_bytes(0).unwrap()[0], id as u8);
                resident.push(p);
            }
            batches.push(batch.elapsed());
        }
        batches.sort();
        durations.sort();
        eprintln!(
            "156 warm picker stills, 5 reopens, per tile median={:?} p95={:?}, median batch={:?}",
            durations[390], durations[741], batches[2]
        );
    }
}
