//! Fitting images to Claude's limits, after the Go proxy's `claude_image_limits_test.go`.

use std::io::Cursor;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use image::{DynamicImage, ImageFormat, Rgb, RgbImage, Rgba, RgbaImage};
use pool_proxy::claude_image::{block, fit, MAX_BASE64};
use pool_proxy::translation::{responses_request_to_claude, ClaudeTarget, Thinking};
use serde_json::{json, Value};

/// Red above, white below.
fn picture(format: ImageFormat, width: u32, height: u32) -> String {
    let paint = |_, y| {
        if y < height / 2 {
            Rgb([200, 30, 30])
        } else {
            Rgb([255; 3])
        }
    };
    encode(
        DynamicImage::ImageRgb8(RgbImage::from_fn(width, height, paint)),
        format,
    )
}

/// Noise that no compression helps, with a transparent corner.
fn noise(width: u32, height: u32) -> String {
    let mut state = 1u32;
    let picture = RgbaImage::from_fn(width, height, |x, y| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        let [r, g, b, _] = state.to_le_bytes();
        if x < width / 10 && y < height / 10 {
            Rgba([0; 4])
        } else {
            Rgba([r, g, b, 255])
        }
    });
    encode(DynamicImage::ImageRgba8(picture), ImageFormat::Png)
}

fn encode(picture: DynamicImage, format: ImageFormat) -> String {
    let picture = if format == ImageFormat::Gif {
        DynamicImage::ImageRgba8(picture.into_rgba8())
    } else {
        picture
    };
    let mut out = Cursor::new(Vec::new());
    picture.write_to(&mut out, format).unwrap();
    STANDARD.encode(out.into_inner())
}

fn decode(data: &str) -> (RgbImage, ImageFormat) {
    let bytes = STANDARD.decode(data).unwrap();
    let format = image::guess_format(&bytes).unwrap();
    (image::load_from_memory(&bytes).unwrap().into_rgb8(), format)
}

#[test]
fn a_long_side_is_shrunk_in_every_format() {
    for (format, media_type, encoded) in [
        (ImageFormat::Png, "image/png", ImageFormat::Png),
        (ImageFormat::Jpeg, "image/jpeg", ImageFormat::Jpeg),
        (ImageFormat::Gif, "image/png", ImageFormat::Png),
        (ImageFormat::WebP, "image/png", ImageFormat::Png),
    ] {
        let fitted = fit(&picture(format, 6000, 40)).unwrap();
        let (small, found) = decode(&fitted.data);
        assert_eq!(
            (fitted.media_type, found, small.dimensions()),
            (media_type, encoded, (3000, 20)),
            "{format:?}"
        );
        let Rgb([r, g, _]) = *small.get_pixel(1500, 2);
        assert!(r > 180 && g < 60, "{format:?}: {r} {g}");
    }
    // A side never reaches zero.
    assert_eq!(
        decode(&fit(&picture(ImageFormat::Png, 7000, 1)).unwrap().data)
            .0
            .dimensions(),
        (3000, 1)
    );
}

#[test]
fn what_fits_or_cannot_be_read_is_left_alone() {
    let mut cut = picture(ImageFormat::Png, 390, 5393);
    cut.truncate(400);
    for data in [
        &picture(ImageFormat::Png, 1280, 3000),
        "iVBORw0KGgo=",
        "not base64!",
        &cut,
    ] {
        assert_eq!(fit(data), None);
        assert_eq!(
            block("image/png", data)["source"],
            json!({"type": "base64", "media_type": "image/png", "data": data})
        );
    }
}

#[test]
fn a_photo_keeps_its_orientation() {
    let raw = STANDARD
        .decode(picture(ImageFormat::Jpeg, 4000, 100))
        .unwrap();
    let exif = [&[0xff, 0xe1, 0, 16][..], b"Exif\0\0rotated!"].concat();
    let photo = STANDARD.encode([&raw[..2], &exif, &raw[2..]].concat());
    let fitted = fit(&photo).unwrap();
    assert_eq!(decode(&fitted.data).0.width(), 3000);
    assert!(STANDARD.decode(&fitted.data).unwrap()[2..].starts_with(&exif));
}

fn converted(images: &[&str]) -> Value {
    let part = |data: &&str| json!({"type": "input_image", "image_url": format!("data:image/png;base64,{data}")});
    let parts: Vec<Value> = images.iter().map(part).collect();
    let body = json!({"input": [
        {"type": "message", "role": "user", "content": parts},
        {"type": "function_call", "call_id": "c1", "name": "view_image", "arguments": "{}"},
        {"type": "function_call_output", "call_id": "c1", "output": parts},
    ]});
    let target = ClaudeTarget {
        model: "claude-opus-5-6",
        output_limit: None,
        thinking: Thinking::Unknown,
        stream: true,
    };
    responses_request_to_claude(&body, target).unwrap()
}

/// Full-page screenshots, attached and read by a tool.
#[test]
fn a_codex_history_with_a_tall_screenshot_is_fitted_the_same_way_every_turn() {
    let (tall, fits) = (
        picture(ImageFormat::Png, 390, 5393),
        picture(ImageFormat::Png, 1280, 3000),
    );
    let out = converted(&[&tall, &fits]);
    for content in [
        &out["messages"][0]["content"],
        &out["messages"][2]["content"][0]["content"],
    ] {
        assert_eq!(
            decode(content[0]["source"]["data"].as_str().unwrap())
                .0
                .dimensions(),
            (216, 3000)
        );
        assert_eq!(content[1]["source"]["data"], fits.as_str());
    }
    assert_eq!(converted(&[&tall, &fits]).to_string(), out.to_string());
}

#[test]
fn an_image_over_the_byte_limit_is_re_encoded_or_left_out_with_a_note() {
    let heavy = noise(1800, 1700);
    assert!(heavy.len() > MAX_BASE64);
    let out = converted(&[&heavy, &"AAAA".repeat(3 << 20)]);
    let content = &out["messages"][0]["content"];
    assert_eq!(content[0]["source"]["media_type"], "image/jpeg");
    let data = content[0]["source"]["data"].as_str().unwrap();
    assert!(data.len() <= MAX_BASE64);
    let (small, format) = decode(data);
    assert_eq!(
        (format, small.dimensions()),
        (ImageFormat::Jpeg, (1800, 1700))
    );
    // JPEG has no transparency; the corner must turn white and not black.
    assert!(
        small.get_pixel(20, 20).0.iter().all(|c| *c > 240),
        "{:?}",
        small.get_pixel(20, 20)
    );
    assert_eq!(content[1]["type"], "text");
    assert!(content[1]["text"].as_str().unwrap().contains("10 MB"));
}
