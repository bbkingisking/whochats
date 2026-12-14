//! Compare lossless storage formats for decoded 192 px animations.
//! WHOCHATS_ANIMATION_SAMPLE=<images-v1.sqlite3> cargo test --release --lib
//!   animation_storage_formats -- --ignored --nocapture
use super::*;
use std::time::{Duration, Instant};

struct Animation {
    width: u32,
    height: u32,
    frames: Vec<Vec<u8>>,
    original: usize,
    decode: Duration,
}

type Encode = fn(&Animation) -> Vec<u8>;
type Decode = fn(&[u8], &Animation) -> Vec<Vec<u8>>;

fn concat(a: &Animation, delta: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(a.frames.iter().map(Vec::len).sum());
    for (i, frame) in a.frames.iter().enumerate() {
        match i.checked_sub(1).map(|p| &a.frames[p]) {
            Some(prev) if delta => out.extend(frame.iter().zip(prev).map(|(x, y)| x ^ y)),
            _ => out.extend_from_slice(frame),
        }
    }
    out
}

fn split(mut data: Vec<u8>, a: &Animation, delta: bool) -> Vec<Vec<u8>> {
    let len = (a.width * a.height * 4) as usize;
    if delta {
        for i in len..data.len() {
            data[i] ^= data[i - len];
        }
    }
    data.chunks(len).map(<[u8]>::to_vec).collect()
}

fn per_frame(a: &Animation, f: impl Fn(&[u8]) -> Vec<u8>) -> Vec<u8> {
    let mut out = vec![];
    for frame in &a.frames {
        let c = f(frame);
        out.extend((c.len() as u32).to_le_bytes());
        out.extend(c);
    }
    out
}

fn frames_of(mut data: &[u8], f: impl Fn(&[u8]) -> Vec<u8>) -> Vec<Vec<u8>> {
    let mut out = vec![];
    while !data.is_empty() {
        let n = u32::from_le_bytes(data[..4].try_into().unwrap()) as usize;
        out.push(f(&data[4..4 + n]));
        data = &data[4 + n..];
    }
    out
}

fn zstd_whole(a: &Animation, level: i32, delta: bool) -> Vec<u8> {
    zstd::bulk::compress(&concat(a, delta), level).unwrap()
}
fn unzstd(b: &[u8], a: &Animation, delta: bool) -> Vec<Vec<u8>> {
    let len = (a.width * a.height * 4) as usize * a.frames.len();
    split(zstd::bulk::decompress(b, len).unwrap(), a, delta)
}

fn formats() -> Vec<(&'static str, Encode, Decode)> {
    vec![
        (
            "raw BGRA",
            |a| concat(a, false),
            |b, a| split(b.to_vec(), a, false),
        ),
        (
            "lz4 whole",
            |a| lz4_flex::compress_prepend_size(&concat(a, false)),
            |b, a| split(lz4_flex::decompress_size_prepended(b).unwrap(), a, false),
        ),
        (
            "lz4 xor-delta",
            |a| lz4_flex::compress_prepend_size(&concat(a, true)),
            |b, a| split(lz4_flex::decompress_size_prepended(b).unwrap(), a, true),
        ),
        (
            "zstd-1 per frame",
            |a| per_frame(a, |f| zstd::bulk::compress(f, 1).unwrap()),
            |b, a| {
                let len = (a.width * a.height * 4) as usize;
                frames_of(b, |f| zstd::bulk::decompress(f, len).unwrap())
            },
        ),
        (
            "zstd-1 whole",
            |a| zstd_whole(a, 1, false),
            |b, a| unzstd(b, a, false),
        ),
        (
            "zstd-1 xor-delta",
            |a| zstd_whole(a, 1, true),
            |b, a| unzstd(b, a, true),
        ),
        (
            "zstd-3 xor-delta",
            |a| zstd_whole(a, 3, true),
            |b, a| unzstd(b, a, true),
        ),
        (
            "zstd-9 xor-delta",
            |a| zstd_whole(a, 9, true),
            |b, a| unzstd(b, a, true),
        ),
        (
            "qoi per frame",
            |a| per_frame(a, |f| qoi::encode_to_vec(f, a.width, a.height).unwrap()),
            |b, _| frames_of(b, |f| qoi::decode_to_vec(f).unwrap().1),
        ),
        (
            "png-fast per frame",
            |a| {
                per_frame(a, |f| {
                    let mut out = vec![];
                    image::ImageEncoder::write_image(
                        image::codecs::png::PngEncoder::new_with_quality(
                            &mut out,
                            image::codecs::png::CompressionType::Fast,
                            image::codecs::png::FilterType::Adaptive,
                        ),
                        f,
                        a.width,
                        a.height,
                        image::ExtendedColorType::Rgba8,
                    )
                    .unwrap();
                    out
                })
            },
            |b, _| {
                frames_of(b, |f| {
                    image::load_from_memory_with_format(f, image::ImageFormat::Png)
                        .unwrap()
                        .into_rgba8()
                        .into_raw()
                })
            },
        ),
    ]
}

fn best(mut f: impl FnMut() -> Duration) -> Duration {
    (0..3).map(|_| f()).min().unwrap()
}

fn pct(sorted: &[Duration], p: usize) -> Duration {
    sorted[(sorted.len() - 1) * p / 100]
}

fn mib(n: usize) -> f64 {
    n as f64 / 1048576.0
}

#[test]
#[ignore = "needs WHOCHATS_ANIMATION_SAMPLE; release-mode format probe"]
fn animation_storage_formats() {
    let path = std::env::var("WHOCHATS_ANIMATION_SAMPLE").expect("WHOCHATS_ANIMATION_SAMPLE");
    let db = rusqlite::Connection::open_with_flags(
        format!("file:{path}?immutable=1"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )
    .unwrap();
    let mut stmt = db
        .prepare("SELECT bytes FROM images WHERE substr(bytes,1,4)=x'47494638'")
        .unwrap();
    let mut animations = vec![];
    let mut skipped = 0;
    for bytes in stmt.query_map([], |r| r.get::<_, Vec<u8>>(0)).unwrap() {
        let bytes = bytes.unwrap();
        let mut pixels = None;
        let decode = best(|| {
            let t = Instant::now();
            pixels = decode(&bytes, true).ok();
            t.elapsed()
        });
        let Some(p) = pixels.filter(|p| p.frames.len() > 1) else {
            skipped += 1;
            continue;
        };
        let (width, height) = p.dimensions();
        let frames: Vec<_> = p
            .frames
            .iter()
            .map(|f| f.as_bytes(0).unwrap().to_vec())
            .collect();
        assert!(
            frames
                .iter()
                .all(|f| f.len() == (width * height * 4) as usize)
        );
        animations.push(Animation {
            width,
            height,
            frames,
            original: bytes.len(),
            decode,
        });
    }
    let n = animations.len();
    let frames: usize = animations.iter().map(|a| a.frames.len()).sum();
    let originals: usize = animations.iter().map(|a| a.original).sum();
    let mut decodes: Vec<_> = animations.iter().map(|a| a.decode).collect();
    decodes.sort();
    eprintln!(
        "{n} animations ({skipped} still or undecodable GIFs skipped), {frames} frames, \
         median {} frames",
        {
            let mut f: Vec<_> = animations.iter().map(|a| a.frames.len()).collect();
            f.sort();
            f[n / 2]
        }
    );
    eprintln!(
        "{:<20} {:>9} {:>7} {:>9} {:>11} {:>11} {:>11}",
        "format", "MiB", "ratio", "fit 128M", "median", "p95", "encode tot"
    );
    let raw: usize = animations
        .iter()
        .flat_map(|a| &a.frames)
        .map(Vec::len)
        .sum();
    eprintln!(
        "{:<20} {:>9.2} {:>7.3} {:>9.0} {:>11.2?} {:>11.2?} {:>11}",
        "GIF original+decode",
        mib(originals),
        originals as f64 / raw as f64,
        n as f64 * 128.0 / mib(originals),
        pct(&decodes, 50),
        pct(&decodes, 95),
        "-"
    );
    for (name, encode, restore) in formats() {
        let mut size = 0;
        let mut encoding = Duration::ZERO;
        let mut times = vec![];
        for a in &animations {
            let t = Instant::now();
            let blob = encode(a);
            encoding += t.elapsed();
            size += blob.len();
            let mut out = vec![];
            times.push(best(|| {
                let t = Instant::now();
                out = restore(&blob, a);
                t.elapsed()
            }));
            assert!(out == a.frames, "{name} round trip differs");
        }
        times.sort();
        eprintln!(
            "{:<20} {:>9.2} {:>7.3} {:>9.0} {:>11.2?} {:>11.2?} {:>11.2?}",
            name,
            mib(size),
            size as f64 / raw as f64,
            n as f64 * 128.0 / mib(size),
            pct(&times, 50),
            pct(&times, 95),
            encoding
        );
    }
}

#[test]
#[ignore = "needs WHOCHATS_ANIMATION_SAMPLE; release-mode end-to-end probe"]
fn stored_animations_end_to_end() {
    use std::sync::atomic::AtomicBool;
    let path = std::env::var("WHOCHATS_ANIMATION_SAMPLE").expect("WHOCHATS_ANIMATION_SAMPLE");
    let db = rusqlite::Connection::open_with_flags(
        format!("file:{path}?immutable=1"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )
    .unwrap();
    let gifs: Vec<Vec<u8>> = db
        .prepare("SELECT bytes FROM images WHERE substr(bytes,1,4)=x'47494638'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let backend = Backend::stub(|name, _| panic!("unexpected {name}"));
    let key = |n: usize| ImageKey {
        account: "probe".into(),
        target: ImageTarget::Sticker(StickerSource::Saved {
            sticker_id: n.to_string(),
        }),
        animated: true,
    };
    let mut cache = cache::Cache::open(dir.path()).unwrap();
    let (mut cold, mut animated) = (vec![], vec![]);
    for (n, bytes) in gifs.iter().enumerate() {
        let id = media_identity(&backend, &key(n)).unwrap();
        let t = Instant::now();
        let p = still::load(&backend, &key(n), &id, Some(&mut cache), |_| {
            decode(bytes, true).map(Arc::new)
        });
        cold.push(t.elapsed());
        if p.is_ok_and(|p| p.frames.len() > 1) {
            animated.push(n);
        }
    }
    let used = cache.used();
    drop(cache);
    let mut warm = vec![];
    let stopped = AtomicBool::new(false);
    for _ in 0..3 {
        let mut cache = cache::Cache::open(dir.path()).unwrap();
        for &n in &animated {
            let t = Instant::now();
            let p = load_cached(&backend, &key(n), &stopped, Some(&mut cache)).unwrap();
            warm.push(t.elapsed());
            assert!(p.frames.len() > 1);
        }
    }
    cold.sort();
    warm.sort();
    eprintln!(
        "{} GIFs, {} animated; media db used {:.1} MiB\n\
         cold decode+store median={:?} p95={:?}\n\
         warm restore after reopen median={:?} p95={:?} max={:?}",
        gifs.len(),
        animated.len(),
        used as f64 / 1048576.0,
        pct(&cold, 50),
        pct(&cold, 95),
        pct(&warm, 50),
        pct(&warm, 95),
        warm.last().unwrap()
    );
}
