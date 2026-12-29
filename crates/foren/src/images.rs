use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;

use eframe::egui::{self, ColorImage, TextureHandle, TextureId, TextureOptions, Vec2};
use foren_core::net;
use foren_core::url::Url;

#[derive(Debug)]
struct DecodedImage {
    width: usize,
    height: usize,
    rgba: Vec<u8>,
}

enum State {
    Loading {
        rx: Receiver<Result<DecodedImage, String>>,
        /// True when a worker thread has actually been spawned for this load.
        active: bool,
    },
    Ready { texture: TextureHandle, size: Vec2 },
    Failed,
}

/// One queued (not yet spawned) HTTP(S) image fetch.
struct PendingLoad {
    url: String,
    parsed: Url,
    tx: Sender<Result<DecodedImage, String>>,
}

const MAX_CACHED_IMAGES: usize = 300;
/// Maximum number of image downloads decoded on background threads at once.
/// Additional requests wait in a FIFO queue until an active load finishes.
const MAX_CONCURRENT_LOADS: usize = 6;
/// Upper bound on queued loads so a page with thousands of images cannot grow
/// the queue without bound; requests past this limit fail cleanly.
const MAX_QUEUED_LOADS: usize = 256;
/// Largest texture edge we will hand to egui; larger decoded images are
/// downsampled rather than triggering egui's oversized-texture panic.
const MAX_UPLOAD_SIDE: usize = 4096;
/// Hard cap on decoded SVG/raster pixels accepted for a single image.
const MAX_DECODED_PIXELS: usize = 32 * 1024 * 1024;

#[derive(Default)]
pub struct ImageCache {
    entries: HashMap<String, State>,
    last_used: HashMap<String, u64>,
    tick: u64,
    queue: VecDeque<PendingLoad>,
    active_loads: usize,
    pending_loads: usize,
}

impl ImageCache {
    /// Get (or start loading) an image, returning its texture and pixel size once ready.
    pub fn image(&mut self, ctx: &egui::Context, url: &str) -> Option<(TextureId, Vec2)> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        self.last_used.insert(url.to_string(), tick);
        self.poll_loads(ctx);
        self.evict_if_needed();

        if !self.entries.contains_key(url) {
            if let Some(bytes) = decode_data_url(url) {
                let state = match decode_image_bytes(&bytes) {
                    Ok(img) => {
                        let texture = load_texture(ctx, url, img);
                        let size = texture.resolution_vec2();
                        State::Ready { texture, size }
                    }
                    Err(_) => State::Failed,
                };
                self.entries.insert(url.to_string(), state);
            } else {
                match Url::parse(url) {
                    Ok(parsed) if matches!(parsed.scheme.as_str(), "http" | "https") => {
                        let (tx, rx) = mpsc::channel();
                        let can_start = self.active_loads < MAX_CONCURRENT_LOADS;
                        if can_start {
                            let repaint_ctx = ctx.clone();
                            let parsed_for_thread = parsed.clone();
                            let spawned = thread::Builder::new()
                                .name("foren-image".into())
                                .stack_size(8 * 1024 * 1024)
                                .spawn(move || {
                                    let result = fetch_and_decode(&parsed_for_thread);
                                    let _ = tx.send(result);
                                    repaint_ctx.request_repaint();
                                })
                                .is_ok();
                            self.pending_loads += 1;
                            if spawned {
                                self.active_loads += 1;
                                self.entries.insert(
                                    url.to_string(),
                                    State::Loading { rx, active: true },
                                );
                            } else {
                                // `tx` was dropped with the failed spawn closure; the
                                // receiver disconnects and the next poll marks Failed.
                                self.entries.insert(
                                    url.to_string(),
                                    State::Loading { rx, active: false },
                                );
                            }
                        } else if self.queue.len() < MAX_QUEUED_LOADS {
                            self.queue.push_back(PendingLoad {
                                url: url.to_string(),
                                parsed,
                                tx,
                            });
                            self.pending_loads += 1;
                            self.entries.insert(
                                url.to_string(),
                                State::Loading { rx, active: false },
                            );
                        } else {
                            self.entries.insert(url.to_string(), State::Failed);
                        }
                    }
                    _ => {
                        self.entries.insert(url.to_string(), State::Failed);
                    }
                }
            }
        }

        self.poll_loads(ctx);
        self.start_queued_loads(ctx);

        match self.entries.get(url) {
            Some(State::Ready { texture, size }) => Some((texture.id(), *size)),
            _ => None,
        }
    }

    /// Whether `url` is present in the cache in the failed/broken state.
    pub fn failed(&self, url: &str) -> bool {
        matches!(self.entries.get(url), Some(State::Failed))
    }

    /// Whether `url` is still loading (queued or active).
    pub fn is_loading(&self, url: &str) -> bool {
        matches!(self.entries.get(url), Some(State::Loading { .. }))
    }

    /// Drain completed background loads, upload their textures and free their
    /// concurrency slots. Polling every loading entry (not just the one being
    /// painted) is what lets off-screen images release slots for queued ones.
    fn poll_loads(&mut self, ctx: &egui::Context) {
        if self.pending_loads == 0 {
            return;
        }
        let mut transitions: Vec<(String, Result<DecodedImage, String>, bool)> = Vec::new();
        for (url, state) in self.entries.iter_mut() {
            if let State::Loading { rx, active } = state {
                let result = match rx.try_recv() {
                    Ok(result) => Some(result),
                    Err(TryRecvError::Empty) => None,
                    Err(TryRecvError::Disconnected) => Some(Err("image task stopped".into())),
                };
                if let Some(result) = result {
                    transitions.push((url.clone(), result, *active));
                }
            }
        }
        for (url, result, was_active) in transitions {
            self.pending_loads = self.pending_loads.saturating_sub(1);
            if was_active {
                self.active_loads = self.active_loads.saturating_sub(1);
            }
            let new_state = match result {
                Ok(img) => {
                    let texture = load_texture(ctx, &url, img);
                    let size = texture.resolution_vec2();
                    State::Ready { texture, size }
                }
                Err(_) => State::Failed,
            };
            self.entries.insert(url, new_state);
        }
    }

    fn start_queued_loads(&mut self, ctx: &egui::Context) {
        while self.active_loads < MAX_CONCURRENT_LOADS {
            let Some(pending) = self.queue.pop_front() else {
                break;
            };
            let repaint_ctx = ctx.clone();
            let url_for_thread = pending.url.clone();
            let PendingLoad { parsed, tx, .. } = pending;
            let spawned = thread::Builder::new()
                .name("foren-image".into())
                .stack_size(8 * 1024 * 1024)
                .spawn(move || {
                    let result = fetch_and_decode(&parsed);
                    let _ = tx.send(result);
                    repaint_ctx.request_repaint();
                })
                .is_ok();
            if spawned {
                self.active_loads += 1;
                if let Some(State::Loading { active, .. }) = self.entries.get_mut(&url_for_thread) {
                    *active = true;
                }
            } else if let Some(State::Loading { active, .. }) = self.entries.get_mut(&url_for_thread)
            {
                // Sender dropped with the failed spawn; mark inactive so the
                // disconnected receiver is not counted against `active_loads`.
                *active = false;
            }
        }
    }

    fn evict_if_needed(&mut self) {
        if self.entries.len() <= MAX_CACHED_IMAGES {
            return;
        }
        // Never evict in-flight loads: dropping their receiver would throw away
        // the downloaded image and allow a duplicate request to be started.
        let mut loaded: Vec<(String, u64)> = self
            .entries
            .iter()
            .filter_map(|(k, state)| match state {
                State::Loading { .. } => None,
                _ => self.last_used.get(k).map(|t| (k.clone(), *t)),
            })
            .collect();
        loaded.sort_by_key(|(_, tick)| *tick);
        let remove_count = self.entries.len().saturating_sub(MAX_CACHED_IMAGES / 2);
        for (key, _) in loaded.into_iter().take(remove_count) {
            self.entries.remove(&key);
            self.last_used.remove(&key);
        }
    }
}

fn load_texture(ctx: &egui::Context, url: &str, img: DecodedImage) -> TextureHandle {
    let max_side = ctx
        .input(|i| i.max_texture_side)
        .clamp(1, MAX_UPLOAD_SIDE);
    let (w, h, rgba) = fit_image_to_side(img.width, img.height, &img.rgba, max_side);
    let color_image = ColorImage::from_rgba_unmultiplied([w, h], &rgba);
    ctx.load_texture(
        format!("img:{url}"),
        color_image,
        TextureOptions::LINEAR,
    )
}

/// Scale `(w, h)` down (preserving aspect ratio) until both edges fit `max_side`.
/// Never scales up; invalid inputs collapse to 1x1.
pub(crate) fn fit_dimensions(w: usize, h: usize, max_side: usize) -> (usize, usize) {
    let max_side = max_side.max(1);
    if w == 0 || h == 0 {
        return (1, 1);
    }
    if w <= max_side && h <= max_side {
        return (w, h);
    }
    let scale = (max_side as f64 / w as f64).min(max_side as f64 / h as f64);
    let nw = ((w as f64 * scale).round() as usize).clamp(1, max_side);
    let nh = ((h as f64 * scale).round() as usize).clamp(1, max_side);
    (nw, nh)
}

/// Downsample straight-alpha RGBA8 using nearest-neighbour sampling when it
/// exceeds `max_side`. Returns the original buffer untouched when it already fits.
pub(crate) fn fit_image_to_side(
    w: usize,
    h: usize,
    rgba: &[u8],
    max_side: usize,
) -> (usize, usize, Vec<u8>) {
    let Some(expected) = w.checked_mul(h).and_then(|n| n.checked_mul(4)) else {
        return (1, 1, vec![0, 0, 0, 0]);
    };
    if w == 0 || h == 0 || rgba.len() < expected {
        return (1, 1, vec![0, 0, 0, 0]);
    }
    let (nw, nh) = fit_dimensions(w, h, max_side);
    if (nw, nh) == (w, h) {
        return (w, h, rgba[..expected].to_vec());
    }
    let mut out = vec![0u8; nw * nh * 4];
    for y in 0..nh {
        let sy = ((y as u64 * h as u64) / nh as u64).min((h - 1) as u64) as usize;
        for x in 0..nw {
            let sx = ((x as u64 * w as u64) / nw as u64).min((w - 1) as u64) as usize;
            let si = (sy * w + sx) * 4;
            let di = (y * nw + x) * 4;
            out[di..di + 4].copy_from_slice(&rgba[si..si + 4]);
        }
    }
    (nw, nh, out)
}

fn decode_data_url(url: &str) -> Option<Vec<u8>> {
    let lower = url.get(..5).unwrap_or("");
    if !lower.eq_ignore_ascii_case("data:") {
        return None;
    }
    let rest = &url[5..];
    let comma = rest.find(',')?;
    let meta = &rest[..comma];
    let data = &rest[comma + 1..];
    let is_base64 = meta
        .to_ascii_lowercase()
        .split(';')
        .any(|token| token.trim() == "base64");
    if is_base64 {
        decode_base64(data)
    } else {
        Some(percent_decode_bytes(data))
    }
}

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' | b'-' => Some(62),
            b'/' | b'_' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for &b in input.as_bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            break;
        }
        let v = val(b)? as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    Some(out)
}

fn percent_decode_bytes(input: &str) -> Vec<u8> {
    fn hex(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn fetch_and_decode(url: &Url) -> Result<DecodedImage, String> {
    let response = net::fetch(url).map_err(|e| e.to_string())?;
    if !(200..300).contains(&response.status) {
        return Err(format!("HTTP {}", response.status));
    }
    if response.body.is_empty() || response.body.len() > 15 * 1024 * 1024 {
        return Err("image is empty or too large".to_string());
    }
    let content_type = response
        .header("content-type")
        .unwrap_or("")
        .to_ascii_lowercase();
    decode_image_bytes_with_type(&response.body, &content_type)
}

fn decode_image_bytes(bytes: &[u8]) -> Result<DecodedImage, String> {
    decode_image_bytes_with_type(bytes, "")
}

fn decode_image_bytes_with_type(bytes: &[u8], content_type: &str) -> Result<DecodedImage, String> {
    if bytes.is_empty() || bytes.len() > 15 * 1024 * 1024 {
        return Err("image is empty or too large".to_string());
    }
    let ct = content_type.to_ascii_lowercase();
    let head_text = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]);
    let head_trimmed = head_text
        .trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    let looks_svg = ct.contains("svg")
        || head_trimmed.starts_with("<svg")
        || (head_trimmed.starts_with("<?xml") && head_trimmed.contains("<svg"));
    if looks_svg {
        return decode_svg(bytes);
    }
    if is_ico(bytes) {
        return decode_ico(bytes);
    }
    if is_avif(bytes) || ct.contains("avif") {
        return Err("AVIF images are not supported by this build".to_string());
    }
    let decoded = image::load_from_memory(bytes).map_err(|e| e.to_string())?;
    let rgba = decoded.to_rgba8();
    let (width, height) = rgba.dimensions();
    let pixels = (width as usize).checked_mul(height as usize);
    if width == 0
        || height == 0
        || width > 8192
        || height > 8192
        || pixels.map_or(true, |n| n > MAX_DECODED_PIXELS)
    {
        return Err("unsupported image dimensions".to_string());
    }
    Ok(DecodedImage {
        width: width as usize,
        height: height as usize,
        rgba: rgba.into_raw(),
    })
}

/// True for an AVIF/AVIS file (ISO-BMFF `ftyp` brand).
fn is_avif(bytes: &[u8]) -> bool {
    bytes.len() >= 12
        && &bytes[4..8] == b"ftyp"
        && matches!(&bytes[8..12], b"avif" | b"avis" | b"mif1" | b"heic" | b"heix")
}

/// True for a Windows icon container (`ICONDIR`: reserved 0, type 1, count > 0).
fn is_ico(bytes: &[u8]) -> bool {
    bytes.len() >= 6
        && u16::from_le_bytes([bytes[0], bytes[1]]) == 0
        && u16::from_le_bytes([bytes[2], bytes[3]]) == 1
        && u16::from_le_bytes([bytes[4], bytes[5]]) > 0
}

struct IcoEntry {
    width: usize,
    height: usize,
    bpp: u16,
    size: usize,
    offset: usize,
}

fn parse_ico_entries(bytes: &[u8]) -> Vec<IcoEntry> {
    if !is_ico(bytes) {
        return Vec::new();
    }
    let count = u16::from_le_bytes([bytes[4], bytes[5]]) as usize;
    let max_entries = ((bytes.len() - 6) / 16).min(256);
    let mut entries = Vec::new();
    for i in 0..count.min(max_entries) {
        let base = 6 + i * 16;
        let raw_w = bytes[base];
        let raw_h = bytes[base + 1];
        let width = if raw_w == 0 { 256 } else { raw_w as usize };
        let height = if raw_h == 0 { 256 } else { raw_h as usize };
        let bpp = u16::from_le_bytes([bytes[base + 6], bytes[base + 7]]);
        let size = u32::from_le_bytes([
            bytes[base + 8],
            bytes[base + 9],
            bytes[base + 10],
            bytes[base + 11],
        ]) as usize;
        let offset = u32::from_le_bytes([
            bytes[base + 12],
            bytes[base + 13],
            bytes[base + 14],
            bytes[base + 15],
        ]) as usize;
        if size == 0 || offset.checked_add(size).map_or(true, |end| end > bytes.len()) {
            continue;
        }
        if width == 0 || height == 0 || width > 8192 || height > 8192 {
            continue;
        }
        entries.push(IcoEntry {
            width,
            height,
            bpp,
            size,
            offset,
        });
    }
    entries
}

/// Sort icon entries best-first: largest pixel area, then highest bit depth,
/// then largest payload.
fn sorted_ico_entries(entries: &mut [IcoEntry]) {
    entries.sort_by(|a, b| {
        (b.width * b.height, b.bpp, b.size)
            .cmp(&(a.width * a.height, a.bpp, a.size))
            .then_with(|| a.offset.cmp(&b.offset))
    });
}

fn decode_ico(bytes: &[u8]) -> Result<DecodedImage, String> {
    let mut entries = parse_ico_entries(bytes);
    sorted_ico_entries(&mut entries);
    let mut last_err = "invalid ICO file".to_string();
    for entry in &entries {
        let payload = &bytes[entry.offset..entry.offset + entry.size];
        let result = if payload.len() >= 8 && &payload[..8] == b"\x89PNG\r\n\x1a\n" {
            decode_image_bytes_with_type(payload, "image/png")
        } else {
            decode_ico_dib(payload)
        };
        match result {
            Ok(img) => return Ok(img),
            Err(err) => last_err = err,
        }
    }
    Err(last_err)
}

fn read_u16_le(bytes: &[u8], off: usize) -> Option<u16> {
    bytes
        .get(off..off + 2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
}

fn read_u32_le(bytes: &[u8], off: usize) -> Option<u32> {
    bytes
        .get(off..off + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn read_i32_le(bytes: &[u8], off: usize) -> Option<i32> {
    bytes
        .get(off..off + 4)
        .map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn decode_ico_dib(payload: &[u8]) -> Result<DecodedImage, String> {
    let header_size = read_u32_le(payload, 0).ok_or("truncated ICO bitmap")? as usize;
    if header_size < 40 || header_size > payload.len() {
        return Err("unsupported ICO bitmap header".to_string());
    }
    let raw_width = read_i32_le(payload, 4).ok_or("truncated ICO bitmap")?;
    let raw_height = read_i32_le(payload, 8).ok_or("truncated ICO bitmap")?;
    let bpp = read_u16_le(payload, 14).ok_or("truncated ICO bitmap")?;
    let compression = read_u32_le(payload, 16).ok_or("truncated ICO bitmap")?;
    if compression != 0 && compression != 3 {
        return Err("compressed ICO bitmaps are not supported".to_string());
    }
    let width = raw_width.unsigned_abs() as usize;
    let full_height = raw_height.unsigned_abs() as usize;
    let height = full_height / 2;
    if width == 0 || height == 0 || width > 8192 || height > 8192 {
        return Err("unsupported ICO dimensions".to_string());
    }
    if width
        .checked_mul(height)
        .map_or(true, |n| n > MAX_DECODED_PIXELS)
    {
        return Err("ICO image too large".to_string());
    }
    let colors_used = read_u32_le(payload, 32).unwrap_or(0) as usize;
    let palette_count = if bpp <= 8 {
        if colors_used == 0 {
            1usize << bpp
        } else {
            colors_used.min(1usize << bpp)
        }
    } else {
        0
    };
    let palette_bytes = palette_count * 4;
    let mut data_offset = header_size;
    if compression == 3 && header_size == 40 {
        data_offset += 12; // RGB bitfield masks
    }
    let palette_start = data_offset;
    let xor_offset = palette_start + palette_bytes;
    if xor_offset > payload.len() {
        return Err("truncated ICO palette".to_string());
    }
    let row_stride = ((width * bpp as usize + 31) / 32) * 4;
    let xor_len = row_stride
        .checked_mul(height)
        .ok_or("ICO bitmap overflow")?;
    if xor_offset + xor_len > payload.len() {
        return Err("truncated ICO pixel data".to_string());
    }
    let and_offset = xor_offset + xor_len;
    let and_stride = ((width + 31) / 32) * 4;
    let has_and = and_offset + and_stride * height <= payload.len();
    let palette_has_alpha = palette_count > 0
        && (0..palette_count).any(|i| payload[palette_start + i * 4 + 3] != 0);

    // 32bpp icons normally carry a real alpha channel; only when every alpha
    // byte is zero is the legacy 1-bit AND mask used for transparency.
    let xor_has_alpha = bpp == 32
        && (0..height).any(|row| {
            let row_src = xor_offset + row * row_stride;
            (0..width).any(|x| payload[row_src + x * 4 + 3] != 0)
        });
    let mut rgba = vec![0u8; width * height * 4];
    let mut any_alpha = false;
    for row in 0..height {
        let src_y = height - 1 - row;
        let row_src = xor_offset + src_y * row_stride;
        let and_row = and_offset + src_y * and_stride;
        for x in 0..width {
            let (r, g, b, mut a) = match bpp {
                32 => {
                    let p = row_src + x * 4;
                    let mut alpha = payload[p + 3];
                    if alpha == 0 && has_and && !xor_has_alpha {
                        let bit = (payload[and_row + x / 8] >> (7 - (x % 8))) & 1;
                        alpha = if bit == 1 { 0 } else { 255 };
                    }
                    (payload[p + 2], payload[p + 1], payload[p], alpha)
                }
                24 => {
                    let p = row_src + x * 3;
                    (payload[p + 2], payload[p + 1], payload[p], 255)
                }
                8 | 4 => {
                    let idx = if bpp == 8 {
                        payload[row_src + x] as usize
                    } else {
                        let byte = payload[row_src + x / 2];
                        (if x % 2 == 0 { byte >> 4 } else { byte & 0x0F }) as usize
                    };
                    let idx = idx.min(palette_count.saturating_sub(1));
                    let p = palette_start + idx * 4;
                    let pal_a = if palette_has_alpha { payload[p + 3] } else { 255 };
                    (payload[p + 2], payload[p + 1], payload[p], pal_a)
                }
                _ => {
                    return Err(format!("unsupported ICO bit depth {bpp}"));
                }
            };
            if matches!(bpp, 24 | 8 | 4) && has_and {
                let bit = (payload[and_row + x / 8] >> (7 - (x % 8))) & 1;
                if bit == 1 {
                    a = 0;
                }
            }
            any_alpha |= a != 0;
            let dst = (row * width + x) * 4;
            rgba[dst] = r;
            rgba[dst + 1] = g;
            rgba[dst + 2] = b;
            rgba[dst + 3] = a;
        }
    }
    if !any_alpha && !has_and {
        // Legacy 32bpp icons with an all-zero alpha channel and no mask are
        // opaque rather than fully transparent.
        for px in rgba.chunks_exact_mut(4) {
            px[3] = 255;
        }
    }
    Ok(DecodedImage {
        width,
        height,
        rgba,
    })
}

fn decode_svg(bytes: &[u8]) -> Result<DecodedImage, String> {
    let options = resvg::usvg::Options::default();
    let tree = resvg::usvg::Tree::from_data(bytes, &options, &resvg::usvg::Resolvers::default())
        .map_err(|e| format!("invalid SVG: {e}"))?;
    let size = tree.size();
    let (w, h) = (size.width(), size.height());
    if !(w.is_finite() && h.is_finite()) || w <= 0.0 || h <= 0.0 {
        return Err("SVG has no size".to_string());
    }
    let max_dim = w.max(h);
    // Preserve aspect ratio, render up to 2x for crispness, capped at 1024px
    // on the longest edge (and never exceeding the decoded pixel budget).
    let scale = (2048.0 / max_dim)
        .clamp(1.0, 2.0)
        .min(1024.0 / max_dim)
        .min((MAX_DECODED_PIXELS as f32 / (w * h).max(1.0)).sqrt());
    let pw = ((w * scale).round() as u32).max(1);
    let ph = ((h * scale).round() as u32).max(1);
    if pw > 2048
        || ph > 2048
        || (pw as usize)
            .checked_mul(ph as usize)
            .map_or(true, |n| n > MAX_DECODED_PIXELS)
    {
        return Err("SVG too large".to_string());
    }
    let mut pixmap = resvg::tiny_skia::Pixmap::new(pw, ph)
        .ok_or_else(|| "could not allocate SVG pixmap".to_string())?;
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    let mut data = pixmap.take();
    // tiny-skia outputs premultiplied RGBA; convert to straight alpha for egui.
    for px in data.chunks_exact_mut(4) {
        let a = px[3] as u32;
        if a > 0 && a < 255 {
            px[0] = ((px[0] as u32 * 255) / a).min(255) as u8;
            px[1] = ((px[1] as u32 * 255) / a).min(255) as u8;
            px[2] = ((px[2] as u32 * 255) / a).min(255) as u8;
        }
    }
    Ok(DecodedImage {
        width: pw as usize,
        height: ph as usize,
        rgba: data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_base64_data_url() {
        let png_1x1 = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
        let bytes = decode_data_url(png_1x1).expect("data url");
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        let img = decode_image_bytes(&bytes).expect("decode");
        assert_eq!((img.width, img.height), (1, 1));
    }

    #[test]
    fn decodes_percent_and_svg_data_url() {
        let svg = "data:image/svg+xml,%3Csvg%20xmlns%3D'http%3A%2F%2Fwww.w3.org%2F2000%2Fsvg'%20width%3D'4'%20height%3D'4'%3E%3Crect%20width%3D'4'%20height%3D'4'%20fill%3D'red'%2F%3E%3C%2Fsvg%3E";
        let bytes = decode_data_url(svg).expect("data url");
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.starts_with("<svg"));
        let img = decode_image_bytes(text.as_bytes()).expect("svg decode");
        assert!(img.width > 0 && img.height > 0);
    }

    #[test]
    fn ignores_non_data_urls() {
        assert!(decode_data_url("https://example.com/a.png").is_none());
        assert!(decode_data_url("data:image/png;charset=utf-8,abc").is_some());
    }

    fn build_ico(entries: &[(&[u8], u8, u8, u16)]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        let mut offset = 6 + entries.len() * 16;
        for (payload, w, h, bpp) in entries {
            out.push(*w);
            out.push(*h);
            out.push(0);
            out.push(0);
            out.extend_from_slice(&1u16.to_le_bytes());
            out.extend_from_slice(&bpp.to_le_bytes());
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&(offset as u32).to_le_bytes());
            offset += payload.len();
        }
        for (payload, _, _, _) in entries {
            out.extend_from_slice(payload);
        }
        out
    }

    fn ico_dib_32(rgba: &[[u8; 4]], w: usize, h: usize) -> Vec<u8> {
        let mut dib = Vec::new();
        dib.extend_from_slice(&40u32.to_le_bytes());
        dib.extend_from_slice(&(w as i32).to_le_bytes());
        dib.extend_from_slice(&((h * 2) as i32).to_le_bytes());
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&32u16.to_le_bytes());
        dib.extend_from_slice(&0u32.to_le_bytes());
        dib.extend_from_slice(&((w * h * 4) as u32).to_le_bytes());
        dib.extend_from_slice(&[0u8; 16]);
        // Bottom-up rows of BGRA.
        for y in (0..h).rev() {
            for x in 0..w {
                let p = rgba[y * w + x];
                dib.extend_from_slice(&[p[2], p[1], p[0], p[3]]);
            }
        }
        let and_stride = ((w + 31) / 32) * 4;
        dib.extend(std::iter::repeat(0u8).take(and_stride * h));
        dib
    }

    fn ico_dib_24(rgb: &[[u8; 3]], w: usize, h: usize, transparent: &[bool]) -> Vec<u8> {
        let mut dib = Vec::new();
        dib.extend_from_slice(&40u32.to_le_bytes());
        dib.extend_from_slice(&(w as i32).to_le_bytes());
        dib.extend_from_slice(&((h * 2) as i32).to_le_bytes());
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&24u16.to_le_bytes());
        dib.extend_from_slice(&0u32.to_le_bytes());
        dib.extend_from_slice(&0u32.to_le_bytes());
        dib.extend_from_slice(&[0u8; 16]);
        let row_stride = ((w * 3 + 3) / 4) * 4;
        for y in (0..h).rev() {
            let mut row = vec![0u8; row_stride];
            for x in 0..w {
                let p = rgb[y * w + x];
                row[x * 3] = p[2];
                row[x * 3 + 1] = p[1];
                row[x * 3 + 2] = p[0];
            }
            dib.extend_from_slice(&row);
        }
        let and_stride = ((w + 31) / 32) * 4;
        for y in (0..h).rev() {
            let mut row = vec![0u8; and_stride];
            for x in 0..w {
                if transparent[y * w + x] {
                    row[x / 8] |= 1 << (7 - (x % 8));
                }
            }
            dib.extend_from_slice(&row);
        }
        dib
    }

    #[test]
    fn decodes_ico_32bpp_24bpp_and_png_entries() {
        let px = [
            [255, 0, 0, 128],
            [0, 255, 0, 255],
            [0, 0, 255, 0],
            [10, 20, 30, 255],
        ];
        let dib32 = ico_dib_32(&px, 2, 2);
        let ico32 = build_ico(&[(dib32.as_slice(), 2, 2, 32)]);
        assert!(is_ico(&ico32));
        let img = decode_image_bytes(&ico32).expect("ico32");
        assert_eq!((img.width, img.height), (2, 2));
        // Top-left row first after the bottom-up flip, straight alpha preserved.
        assert_eq!(&img.rgba[0..4], &[255, 0, 0, 128]);
        assert_eq!(&img.rgba[4..8], &[0, 255, 0, 255]);
        assert_eq!(&img.rgba[12..16], &[10, 20, 30, 255]);
        assert_eq!(img.rgba[11], 0, "transparent pixel keeps zero alpha");

        let rgb = [[255, 255, 255], [0, 0, 0]];
        let transparent = [true, false];
        let dib24 = ico_dib_24(&rgb, 2, 1, &transparent);
        let ico24 = build_ico(&[(dib24.as_slice(), 2, 1, 24)]);
        let img = decode_image_bytes(&ico24).expect("ico24");
        assert_eq!((img.width, img.height), (2, 1));
        assert_eq!(&img.rgba[0..4], &[255, 255, 255, 0]);
        assert_eq!(&img.rgba[4..8], &[0, 0, 0, 255]);

        // PNG-compressed entry inside an ICO.
        let png = decode_data_url("data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==").unwrap();
        let ico_png = build_ico(&[(png.as_slice(), 1, 1, 32)]);
        let img = decode_image_bytes_with_type(&ico_png, "image/x-icon").expect("ico png");
        assert_eq!((img.width, img.height), (1, 1));

        // Highest-resolution entry wins regardless of ordering.
        let small = ico_dib_32(&[[1, 2, 3, 255]], 1, 1);
        let mixed = build_ico(&[(small.as_slice(), 1, 1, 32), (dib32.as_slice(), 2, 2, 32)]);
        let img = decode_image_bytes(&mixed).expect("best ico entry");
        assert_eq!((img.width, img.height), (2, 2));

        // Truncated/malformed containers fail cleanly.
        assert!(decode_image_bytes(&ico32[..20]).is_err());
        let mut bad_count = ico32.clone();
        bad_count[4] = 0;
        assert!(!is_ico(&bad_count));
    }

    #[test]
    fn avif_is_rejected_without_panicking() {
        let mut avif = Vec::from(&b"\x00\x00\x00\x1cftypavif"[..]);
        avif.extend_from_slice(&[0u8; 16]);
        assert!(is_avif(&avif));
        let err = decode_image_bytes(&avif).unwrap_err();
        assert!(err.to_ascii_lowercase().contains("avif"), "{err}");
        assert!(decode_image_bytes_with_type(b"not an image", "image/avif").is_err());
    }

    #[test]
    fn animated_gif_decodes_first_frame() {
        use image::codecs::gif::GifEncoder;
        use image::{Delay, Frame, Rgba, RgbaImage};
        let mut bytes = Vec::new();
        {
            let mut encoder = GifEncoder::new(&mut bytes);
            let mut first = RgbaImage::new(2, 1);
            first.put_pixel(0, 0, Rgba([255, 0, 0, 255]));
            first.put_pixel(1, 0, Rgba([255, 0, 0, 255]));
            let mut second = RgbaImage::new(2, 1);
            second.put_pixel(0, 0, Rgba([0, 0, 255, 255]));
            second.put_pixel(1, 0, Rgba([0, 0, 255, 255]));
            encoder
                .encode_frame(Frame::from_parts(first, 0, 0, Delay::from_numer_denom_ms(100, 1)))
                .unwrap();
            encoder
                .encode_frame(Frame::from_parts(second, 0, 0, Delay::from_numer_denom_ms(100, 1)))
                .unwrap();
        }
        let img = decode_image_bytes_with_type(&bytes, "image/gif").expect("gif");
        assert_eq!((img.width, img.height), (2, 1));
        assert_eq!(&img.rgba[0..4], &[255, 0, 0, 255], "first frame is red");
    }

    #[test]
    fn svg_decode_preserves_aspect_and_renders_capped() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="100" viewBox="0 0 200 100"><rect width="200" height="100" fill="#ff0000"/></svg>"##;
        let img = decode_image_bytes(svg).expect("svg");
        assert_eq!((img.width, img.height), (400, 200));
        assert!(img.rgba[3] == 255 && img.rgba[0] > 240);
        let wide = br##"<svg xmlns="http://www.w3.org/2000/svg" width="4000" height="2000"><rect width="4000" height="2000" fill="blue"/></svg>"##;
        let img = decode_image_bytes(wide).expect("wide svg");
        assert!(img.width <= 1024 && img.height <= 1024);
        assert_eq!(img.width, img.height * 2);
        assert!(decode_image_bytes(b"<svg xmlns='http://www.w3.org/2000/svg' width='0' height='10'/>").is_err());
        assert!(decode_image_bytes(b"<svg this is not valid").is_err());
    }

    #[test]
    fn fit_dimensions_and_downscale_preserve_aspect_and_bounds() {
        assert_eq!(fit_dimensions(100, 50, 4096), (100, 50));
        assert_eq!(fit_dimensions(4096, 4096, 4096), (4096, 4096));
        assert_eq!(fit_dimensions(8192, 4096, 4096), (4096, 2048));
        assert_eq!(fit_dimensions(4096, 8192, 4096), (2048, 4096));
        assert_eq!(fit_dimensions(10000, 1, 4096), (4096, 1));
        assert_eq!(fit_dimensions(0, 5, 4096), (1, 1));

        let rgba = vec![7u8; 8 * 4 * 4];
        let (w, h, same) = fit_image_to_side(8, 4, &rgba, 4096);
        assert_eq!((w, h), (8, 4));
        assert_eq!(same, rgba);
        let (w, h, small) = fit_image_to_side(8, 4, &rgba, 4);
        assert_eq!((w, h), (4, 2));
        assert_eq!(small.len(), 4 * 2 * 4);
        assert!(small.iter().all(|b| *b == 7));

        let mut striped = vec![0u8; 4 * 1 * 4];
        striped[0..4].copy_from_slice(&[1, 2, 3, 4]);
        striped[8..12].copy_from_slice(&[9, 8, 7, 6]);
        let (w, h, out) = fit_image_to_side(4, 1, &striped, 2);
        assert_eq!((w, h), (2, 1));
        assert_eq!(&out[0..4], &[1, 2, 3, 4]);
        assert_eq!(&out[4..8], &[9, 8, 7, 6]);

        // Malformed buffers never panic.
        let (w, h, out) = fit_image_to_side(10, 10, &[1, 2, 3], 4);
        assert_eq!((w, h), (1, 1));
        assert_eq!(out, vec![0, 0, 0, 0]);
    }

    #[test]
    fn eviction_skips_loading_entries_and_keeps_lru() {
        let mut cache = ImageCache::default();
        let mut keep_senders = Vec::new();
        for i in 0..(MAX_CACHED_IMAGES + 20) {
            let key = format!("img-{i}");
            let (tx, rx) = mpsc::channel::<Result<DecodedImage, String>>();
            if i % 5 == 0 {
                cache.entries.insert(key.clone(), State::Loading { rx, active: false });
                keep_senders.push(tx);
            } else {
                drop(tx);
                cache.entries.insert(key.clone(), State::Failed);
            }
            cache.last_used.insert(key, i as u64);
        }
        let loading_before = cache
            .entries
            .values()
            .filter(|s| matches!(s, State::Loading { .. }))
            .count();
        cache.evict_if_needed();
        assert!(cache.entries.len() <= MAX_CACHED_IMAGES);
        let loading_after = cache
            .entries
            .values()
            .filter(|s| matches!(s, State::Loading { .. }))
            .count();
        assert_eq!(loading_before, loading_after, "in-flight loads are never evicted");
        assert!(cache.entries.contains_key("img-0"));
        // Most recently used non-loading entries survive; oldest are dropped.
        assert!(cache.entries.contains_key(&format!("img-{}", MAX_CACHED_IMAGES + 19)));
        assert!(!cache.entries.contains_key("img-1"));
        drop(keep_senders);
    }
    #[test]
    fn image_cache_decodes_data_urls_and_marks_failures() {
        let ctx = eframe::egui::Context::default();
        let mut raw = eframe::egui::RawInput::default();
        raw.screen_rect = Some(eframe::egui::Rect::from_min_size(
            eframe::egui::pos2(0.0, 0.0),
            eframe::egui::vec2(200.0, 200.0),
        ));
        let output = ctx.run_pass(raw, |ctx| {
            let mut cache = ImageCache::default();
            let png = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
            let (id, size) = cache.image(ctx, png).expect("decoded data url");
            assert_eq!(size, eframe::egui::vec2(1.0, 1.0));
            assert!(!cache.failed(png));
            assert!(!cache.is_loading(png));
            // Cached hit returns the same texture.
            let (id2, _) = cache.image(ctx, png).expect("cached");
            assert_eq!(id, id2);

            let broken = "data:image/png;base64,AAAA";
            assert!(cache.image(ctx, broken).is_none());
            assert!(cache.failed(broken));
            assert!(!cache.is_loading(broken));

            let unsupported = "ftp://example.test/a.png";
            assert!(cache.image(ctx, unsupported).is_none());
            assert!(cache.failed(unsupported));
        });
        output.drop_without_applying_deltas();
    }
}
