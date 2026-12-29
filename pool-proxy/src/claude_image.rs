//! Fits images to Claude's limits.
//!
//! Codex sends the whole history again every turn, so one image that Claude refuses would end the
//! thread. An image that is too large is shrunk, and one that cannot be is replaced with a note.
//! The oldest images are left out when all of them together are too large for one request.
//!
//! Shrinking can take seconds of CPU time on the calling thread, once per image: the results are
//! cached. The same image always gives the same bytes, which Claude's prompt cache needs.

use std::collections::VecDeque;
use std::io::{self, Cursor, Write};
use std::sync::{Mutex, MutexGuard, PoisonError};

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
use image::imageops::{self, FilterType};
use image::{DynamicImage, ImageFormat, ImageReader, Rgb, RgbImage};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// Claude refuses a request with more than 20 images when a side of any of them exceeds this. It
/// applies whatever their number: shrinking only from the 21st on would change earlier images and
/// lose the prompt cache. Claude itself scales images to at most 2576 px.
pub const MAX_SIDE: u32 = 3000;
/// Claude's limit for one image, base64-encoded.
pub const MAX_BASE64: usize = 10 << 20;
/// The most a whole request may take. Claude refuses one over 128 MB; the rest is room for what is
/// added after the translation.
pub const MAX_REQUEST: usize = 120 << 20;
/// Images are left out by this many bytes at a time. Leaving out one more each turn would change the
/// start of the history, and lose the prompt cache, each turn.
const LEAVE_OUT_STEP: usize = 40 << 20;
/// Larger images are not decoded: 8000x8000 takes 256 MB.
const MAX_DECODED_PIXELS: u64 = 8000 * 8000;
const CACHE_BYTES: usize = 64 << 20;
/// Base64 characters that nearly always hold an image's size. A multiple of four.
const HEADER_BASE64: usize = 128 << 10;

const LEFT_OUT: &str =
    "[An image was left out here: it is over the 10 MB limit and could not be shrunk. \
Save it smaller, or as JPEG, to view it.]";
const OLDER_LEFT_OUT: &str =
    "[An older image was left out here: this conversation's images are together over the size limit \
of one request. Open it again if you need to see it.]";

/// A content block with the image, or with a note in its place.
pub fn block(media_type: &str, data: &str) -> Value {
    let fitted = fit(data);
    let (media_type, data) = fitted
        .as_ref()
        .map_or((media_type, data), |f| (f.media_type, f.data.as_str()));
    if data.len() > MAX_BASE64 {
        return json!({"type": "text", "text": LEFT_OUT});
    }
    json!({"type": "image", "source": {"type": "base64", "media_type": media_type, "data": data}})
}

/// Replaces the oldest images of a Messages request with notes when it is over [`MAX_REQUEST`].
pub fn fit_request(body: &mut Value) {
    fit_to(body, MAX_REQUEST, LEAVE_OUT_STEP);
}

fn fit_to(body: &mut Value, limit: usize, step: usize) {
    let over = encoded_len(body).saturating_sub(limit);
    if over == 0 {
        return;
    }
    let mut excess = over.div_ceil(step) * step;
    let messages = body["messages"].as_array_mut().into_iter().flatten();
    for block in messages.filter_map(|m| m["content"].as_array_mut()).flatten() {
        // A tool's images are inside its result.
        let blocks = if block["type"] == "tool_result" {
            match block["content"].as_array_mut() {
                Some(blocks) => blocks.as_mut_slice(),
                None => continue,
            }
        } else {
            std::slice::from_mut(block)
        };
        for block in blocks.iter_mut().filter(|b| b["type"] == "image") {
            let Some(size) = block["source"]["data"].as_str().map(str::len) else {
                continue;
            };
            *block = json!({"type": "text", "text": OLDER_LEFT_OUT});
            excess = excess.saturating_sub(size);
            if excess == 0 {
                return;
            }
        }
    }
}

/// The length of `value` as JSON, without holding a copy of it.
fn encoded_len(value: &Value) -> usize {
    struct Count(usize);
    impl Write for Count {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    // Neither a `Value` nor the counter can fail.
    let _ = serde_json::to_writer(&mut count, value);
    count.0
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fitted {
    pub media_type: &'static str,
    pub data: String,
}

/// The shrunk image; `None` when it fits as it is or cannot be read.
pub fn fit(data: &str) -> Option<Fitted> {
    let (width, height) = dimensions(data)?;
    let fits = width.max(height) <= MAX_SIDE && data.len() <= MAX_BASE64;
    if fits || u64::from(width) * u64::from(height) > MAX_DECODED_PIXELS {
        return None;
    }
    let key: Key = Sha256::digest(data.as_bytes()).into();
    if let Some(fitted) = lock(&CACHE).get(&key) {
        return Some(fitted);
    }
    // One at a time, which bounds memory and lets a concurrent request find the result.
    let _turn = lock(&SHRINKING);
    if let Some(fitted) = lock(&CACHE).get(&key) {
        return Some(fitted);
    }
    let fitted = shrink(&decode(data)?)?;
    lock(&CACHE).put(key, fitted.clone());
    Some(fitted)
}

fn decode(data: &str) -> Option<Vec<u8>> {
    if data.contains(['\r', '\n']) {
        return STANDARD.decode(data.replace(['\r', '\n'], "")).ok();
    }
    STANDARD.decode(data).ok()
}

fn dimensions(data: &str) -> Option<(u32, u32)> {
    let read = |bytes: Vec<u8>| {
        ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .ok()?
            .into_dimensions()
            .ok()
    };
    // The history is read again every turn, so do not decode all of it for a few bytes.
    let header = data.get(..HEADER_BASE64).and_then(decode).and_then(read);
    header.or_else(|| read(decode(data)?))
}

fn shrink(raw: &[u8]) -> Option<Fitted> {
    let reader = ImageReader::new(Cursor::new(raw))
        .with_guessed_format()
        .ok()?;
    let format = reader.format()?;
    let mut picture = reader.decode().ok()?.into_rgba8();
    let (width, height) = picture.dimensions();
    let longest = width.max(height);
    if longest > MAX_SIDE {
        let scaled =
            |side: u32| (u64::from(side) * u64::from(MAX_SIDE) / u64::from(longest)).max(1) as u32;
        picture = imageops::resize(
            &picture,
            scaled(width),
            scaled(height),
            FilterType::CatmullRom,
        );
    }
    // JPEG has no transparency, which would turn black.
    let flat = RgbImage::from_fn(picture.width(), picture.height(), |x, y| {
        let [r, g, b, a] = picture.get_pixel(x, y).0.map(u32::from);
        Rgb([r, g, b].map(|c| ((c * a + 255 * (255 - a) + 127) / 255) as u8))
    });
    if format != ImageFormat::Jpeg {
        let opaque = picture.pixels().all(|pixel| pixel.0[3] == u8::MAX);
        let mut out = Vec::new();
        let encoder =
            PngEncoder::new_with_quality(&mut out, CompressionType::Default, PngFilter::Adaptive);
        if opaque {
            flat.write_with_encoder(encoder).ok()?;
        } else {
            DynamicImage::ImageRgba8(picture)
                .write_with_encoder(encoder)
                .ok()?;
        }
        if let Some(fitted) = fitted("image/png", &out) {
            return Some(fitted);
        }
        // A photo or a dense sheet is still too large as PNG.
    }
    [90, 75, 60, 40].into_iter().find_map(|quality| {
        let mut out = Vec::new();
        flat.write_with_encoder(JpegEncoder::new_with_quality(&mut out, quality))
            .ok()?;
        if format == ImageFormat::Jpeg {
            out = with_exif(out, raw);
        }
        fitted("image/jpeg", &out)
    })
}

fn fitted(media_type: &'static str, bytes: &[u8]) -> Option<Fitted> {
    let data = STANDARD.encode(bytes);
    (data.len() <= MAX_BASE64).then_some(Fitted { media_type, data })
}

/// Carries the Exif segment over, which holds a photo's orientation.
fn with_exif(encoded: Vec<u8>, original: &[u8]) -> Vec<u8> {
    let mut at = 2;
    while let Some([0xff, marker, high, low]) = original.get(at..at + 4) {
        let end = at + 2 + usize::from(u16::from_be_bytes([*high, *low]));
        if *marker == 0xda || end < at + 4 {
            break;
        }
        let Some(segment) = original.get(at..end) else {
            break;
        };
        if *marker == 0xe1 && segment[4..].starts_with(b"Exif\0\0") {
            return [&encoded[..2], segment, &encoded[2..]].concat();
        }
        at = end;
    }
    encoded
}

type Key = [u8; 32];

static CACHE: Mutex<Cache> = Mutex::new(Cache {
    bytes: 0,
    entries: VecDeque::new(),
});
static SHRINKING: Mutex<()> = Mutex::new(());

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Shrunk images, the most recently used first.
struct Cache {
    bytes: usize,
    entries: VecDeque<(Key, Fitted)>,
}

impl Cache {
    fn get(&mut self, key: &Key) -> Option<Fitted> {
        let at = self.entries.iter().position(|(known, _)| known == key)?;
        let entry = self.entries.remove(at)?;
        let fitted = entry.1.clone();
        self.entries.push_front(entry);
        Some(fitted)
    }

    fn put(&mut self, key: Key, fitted: Fitted) {
        self.bytes += fitted.data.len();
        self.entries.push_front((key, fitted));
        while self.bytes > CACHE_BYTES {
            let Some((_, oldest)) = self.entries.pop_back() else {
                break;
            };
            self.bytes -= oldest.data.len();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The images still there, by their first letter, of a history of `count` 1000-byte images:
    /// attached ones and ones a tool read, in turn.
    fn kept(count: usize) -> String {
        let image = |i: usize| {
            let name = char::from(b'a' + i as u8);
            json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": name.to_string().repeat(1000)}})
        };
        let message = |i: usize| match i % 2 {
            0 => json!({"role": "user", "content": [image(i), {"type": "text", "text": "look"}]}),
            _ => json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": [image(i)]}]}),
        };
        let mut body = json!({"messages": (0..count).map(message).collect::<Vec<_>>()});
        fit_to(&mut body, 10_000, 3_000);
        let text = body.to_string();
        assert!(text.len() <= 10_000, "{count}: {}", text.len());
        let kept: String = (0..count)
            .map(|i| char::from(b'a' + i as u8))
            .filter(|name| text.contains(&name.to_string().repeat(1000)))
            .collect();
        assert_eq!(text.matches(OLDER_LEFT_OUT).count(), count - kept.len());
        kept
    }

    #[test]
    fn the_oldest_images_are_left_out_a_step_at_a_time() {
        assert_eq!(kept(8), "abcdefgh");
        // The start of the history stays the same for some turns, for the prompt cache.
        assert_eq!(kept(9), "defghi");
        assert_eq!(kept(10), "defghij");
        assert_eq!(kept(11), "defghijk");
        assert_eq!(kept(12), "ghijkl");
    }

    #[test]
    fn a_request_without_images_to_leave_out_stays_as_it_is() {
        let body = json!({"messages": [
            {"role": "user", "content": "x".repeat(200)},
            {"role": "user", "content": [{"type": "image", "source": {"type": "url", "url": "https://example.test/a.png"}}]},
        ]});
        let mut fitted = body.clone();
        fit_to(&mut fitted, 100, 50);
        assert_eq!(fitted, body);
        assert_eq!(encoded_len(&body), body.to_string().len());
    }

    #[test]
    fn the_cache_stays_bounded_and_drops_the_least_recently_used() {
        let mut cache = Cache {
            bytes: 0,
            entries: VecDeque::new(),
        };
        let big = Fitted {
            media_type: "image/png",
            data: "a".repeat(CACHE_BYTES / 2),
        };
        cache.put([1; 32], big.clone());
        cache.put([2; 32], big.clone());
        assert!(cache.get(&[1; 32]).is_some());
        cache.put([3; 32], big);
        assert_eq!((cache.entries.len(), cache.bytes), (2, CACHE_BYTES));
        assert!(cache.get(&[2; 32]).is_none());
        assert!(cache.get(&[1; 32]).is_some());
    }
}
