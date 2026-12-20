//! Pure-Rust local image renderer for QR Codes (`/qr`) and Text Canvas
//! (`/brat`, `/bratvid`, `/iqc`, `/canvas nokia|wmp1|wmp2|fakeff|fakeffduo`).
//!
//! Zero external API dependency, works completely offline with zero extra native libs.

use anyhow::{anyhow, bail, Context, Result};
use qrcode::{Color, QrCode};

use crate::tiiezhu::CanvasKind;

// ============================================================================
// Pure-Rust Minimal PNG Encoder (RGB & Grayscale, uncompressed DEFLATE store)
// ============================================================================

fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in data {
        a = (a + u32::from(byte)) % MOD;
        b = (b + a) % MOD;
    }
    (b << 16) | a
}

fn zlib_store(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + (raw.len() / 65535 + 1) * 5 + 6);
    out.push(0x78);
    out.push(0x01);
    let mut offset = 0usize;
    while offset < raw.len() {
        let end = (offset + 65535).min(raw.len());
        let chunk = &raw[offset..end];
        let is_final = end == raw.len();
        out.push(u8::from(is_final));
        let len = chunk.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(chunk);
        offset = end;
    }
    if raw.is_empty() {
        out.extend_from_slice(&[0x01, 0x00, 0x00, 0xFF, 0xFF]);
    }
    out.extend_from_slice(&adler32(raw).to_be_bytes());
    out
}

fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn encode_png_raw(
    width: u32,
    height: u32,
    color_type: u8,
    bpp: usize,
    pixels: &[u8],
) -> Result<Vec<u8>> {
    let row_bytes = (width as usize)
        .checked_mul(bpp)
        .ok_or_else(|| anyhow!("Dimensi PNG overflow"))?;
    let expected = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| anyhow!("Dimensi PNG overflow"))?;
    if width == 0 || height == 0 || pixels.len() != expected {
        bail!("Buffer piksel PNG tidak cocok dengan dimensi.");
    }
    let mut raw = Vec::with_capacity(expected + height as usize);
    for y in 0..height as usize {
        raw.push(0); // filter type 0 (None)
        let row_start = y * row_bytes;
        raw.extend_from_slice(&pixels[row_start..row_start + row_bytes]);
    }
    let compressed = zlib_store(&raw);

    let mut png = Vec::with_capacity(compressed.len() + 64);
    png.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // 8-bit depth
    ihdr[9] = color_type;
    ihdr[10] = 0;
    ihdr[11] = 0;
    ihdr[12] = 0;
    png_chunk(&mut png, b"IHDR", &ihdr);
    png_chunk(&mut png, b"IDAT", &compressed);
    png_chunk(&mut png, b"IEND", &[]);
    Ok(png)
}

pub fn encode_grayscale_png(width: u32, height: u32, pixels: &[u8]) -> Result<Vec<u8>> {
    encode_png_raw(width, height, 0, 1, pixels)
}

pub fn encode_rgb_png(width: u32, height: u32, pixels: &[u8]) -> Result<Vec<u8>> {
    encode_png_raw(width, height, 2, 3, pixels)
}

// ============================================================================
// Pure-Rust Local QR Code Generator
// ============================================================================

pub fn generate_qr_png(raw_text: &str) -> Result<(Vec<u8>, u32, u32)> {
    let text = raw_text.trim();
    if text.is_empty() {
        bail!("Teks atau tautan untuk QR Code tidak boleh kosong.");
    }
    if text.len() > 1000 {
        bail!("Teks QR terlalu panjang (maksimal 1000 karakter).");
    }
    if text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        bail!("Teks QR mengandung karakter kontrol tidak valid.");
    }

    let code = QrCode::new(text.as_bytes()).context("Gagal membuat matriks QR Code")?;
    let modules = code.width();
    let quiet = 4usize;
    let total_mods = modules + quiet * 2;
    let scale = (512 / total_mods).clamp(4, 16);
    let side = (total_mods * scale) as u32;
    let mut pixels = vec![255u8; (side as usize) * (side as usize)];

    for my in 0..modules {
        for mx in 0..modules {
            if code[(mx, my)] == Color::Dark {
                let x0 = (mx + quiet) * scale;
                let y0 = (my + quiet) * scale;
                for dy in 0..scale {
                    let row = (y0 + dy) * (side as usize);
                    for dx in 0..scale {
                        pixels[row + x0 + dx] = 0;
                    }
                }
            }
        }
    }

    let png = encode_grayscale_png(side, side, &pixels)?;
    Ok((png, side, side))
}

// ============================================================================
// Minimal RGB Framebuffer + Crisp 5x7 Bitmap Font
// ============================================================================

type Rgb = [u8; 3];

struct CanvasBuf {
    w: usize,
    h: usize,
    data: Vec<u8>,
}

impl CanvasBuf {
    fn new(w: usize, h: usize, bg: Rgb) -> Self {
        let mut data = Vec::with_capacity(w * h * 3);
        for _ in 0..(w * h) {
            data.extend_from_slice(&bg);
        }
        Self { w, h, data }
    }

    fn set_px(&mut self, x: usize, y: usize, color: Rgb) {
        if x < self.w && y < self.h {
            let idx = (y * self.w + x) * 3;
            self.data[idx..idx + 3].copy_from_slice(&color);
        }
    }

    fn fill_rect(&mut self, x: usize, y: usize, rw: usize, rh: usize, color: Rgb) {
        let x_end = (x + rw).min(self.w);
        let y_end = (y + rh).min(self.h);
        for py in y..y_end {
            for px in x..x_end {
                self.set_px(px, py, color);
            }
        }
    }

    fn fill_rounded_rect(
        &mut self,
        x: usize,
        y: usize,
        rw: usize,
        rh: usize,
        radius: usize,
        color: Rgb,
    ) {
        let r = radius.min(rw / 2).min(rh / 2);
        let r_sq = (r * r) as isize;
        for dy in 0..rh {
            for dx in 0..rw {
                let in_corner = (dx < r || dx >= rw - r) && (dy < r || dy >= rh - r);
                if in_corner {
                    let cx = if dx < r {
                        r as isize - 1 - dx as isize
                    } else {
                        (dx - (rw - r)) as isize
                    };
                    let cy = if dy < r {
                        r as isize - 1 - dy as isize
                    } else {
                        (dy - (rh - r)) as isize
                    };
                    if cx * cx + cy * cy > r_sq {
                        continue;
                    }
                }
                self.set_px(x + dx, y + dy, color);
            }
        }
    }

    fn draw_border(&mut self, x: usize, y: usize, rw: usize, rh: usize, thick: usize, color: Rgb) {
        self.fill_rect(x, y, rw, thick, color);
        self.fill_rect(x, y + rh.saturating_sub(thick), rw, thick, color);
        self.fill_rect(x, y, thick, rh, color);
        self.fill_rect(x + rw.saturating_sub(thick), y, thick, rh, color);
    }

    fn draw_char(&mut self, ch: char, x: usize, y: usize, scale: usize, color: Rgb) {
        let glyph = glyph_5x7(ch);
        for (row_idx, &bits) in glyph.iter().enumerate() {
            for col in 0..5usize {
                if (bits & (1 << (4 - col))) != 0 {
                    self.fill_rect(x + col * scale, y + row_idx * scale, scale, scale, color);
                }
            }
        }
    }

    fn draw_line(&mut self, line: &str, x: usize, y: usize, scale: usize, color: Rgb) {
        let step = 6 * scale;
        for (i, ch) in line.chars().enumerate() {
            self.draw_char(ch, x + i * step, y, scale, color);
        }
    }

    fn draw_centered_line(
        &mut self,
        line: &str,
        box_x: usize,
        box_w: usize,
        y: usize,
        scale: usize,
        color: Rgb,
    ) {
        let char_count = line.chars().count();
        if char_count == 0 {
            return;
        }
        let line_w = char_count * 6 * scale - scale;
        let x = box_x + box_w.saturating_sub(line_w) / 2;
        self.draw_line(line, x, y, scale, color);
    }

    fn encode_png(&self) -> Result<Vec<u8>> {
        encode_rgb_png(self.w as u32, self.h as u32, &self.data)
    }
}

fn sanitize_canvas_text(raw: &str) -> Result<String> {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| match c {
            '\n' | '\r' | '\t' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        bail!("Teks untuk canvas tidak boleh kosong.");
    }
    if collapsed.chars().count() > 240 {
        bail!("Teks terlalu panjang (maksimal 240 karakter).");
    }
    Ok(collapsed)
}

fn wrap_text(text: &str, max_cols: usize, max_lines: usize) -> Vec<String> {
    let max_cols = max_cols.max(4);
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();

    for word in text.split_whitespace() {
        let wlen = word.chars().count();
        if cur.is_empty() {
            if wlen <= max_cols {
                cur.push_str(word);
            } else {
                let mut rest = word;
                while !rest.is_empty() && lines.len() < max_lines {
                    let take: String = rest.chars().take(max_cols).collect();
                    let consumed = take.len();
                    rest = &rest[consumed..];
                    if rest.is_empty() {
                        cur = take;
                    } else {
                        lines.push(take);
                    }
                }
            }
        } else if cur.chars().count() + 1 + wlen <= max_cols {
            cur.push(' ');
            cur.push_str(word);
        } else {
            lines.push(std::mem::take(&mut cur));
            if lines.len() >= max_lines {
                break;
            }
            if wlen <= max_cols {
                cur.push_str(word);
            } else {
                cur = word.chars().take(max_cols).collect();
            }
        }
    }
    if !cur.is_empty() && lines.len() < max_lines {
        lines.push(cur);
    }
    if lines.is_empty() {
        lines.push(" ".into());
    }
    lines
}

fn choose_scale_and_wrap(
    text: &str,
    box_w: usize,
    box_h: usize,
    min_scale: usize,
    max_scale: usize,
) -> (usize, Vec<String>) {
    for scale in (min_scale..=max_scale).rev() {
        let max_cols = (box_w / (6 * scale)).max(1);
        let line_h = 10 * scale;
        let max_lines = (box_h / line_h).max(1);
        let lines = wrap_text(text, max_cols, max_lines + 1);
        if lines.len() <= max_lines {
            return (scale, lines);
        }
    }
    let max_cols = (box_w / (6 * min_scale)).max(1);
    let max_lines = (box_h / (10 * min_scale)).max(1);
    (min_scale, wrap_text(text, max_cols, max_lines))
}

fn render_brat_frame(text: &str) -> Result<Vec<u8>> {
    // Classic Charli XCX Brat lime green (#8ACE00) with crisp centered black text.
    let mut buf = CanvasBuf::new(600, 600, [0x8A, 0xCE, 0x00]);
    let lower = text.to_lowercase();
    let pad = 48usize;
    let box_w = 600 - pad * 2;
    let box_h = 600 - pad * 2;
    let (scale, lines) = choose_scale_and_wrap(&lower, box_w, box_h, 3, 9);
    let line_h = 10 * scale;
    let total_h = lines.len() * line_h;
    let start_y = (600usize).saturating_sub(total_h) / 2;
    for (i, line) in lines.iter().enumerate() {
        buf.draw_centered_line(
            line,
            pad,
            box_w,
            start_y + i * line_h,
            scale,
            [0x0A, 0x0A, 0x0A],
        );
    }
    buf.encode_png()
}

pub fn render_bratvid_frames(raw_text: &str) -> Result<Vec<Vec<u8>>> {
    let text = sanitize_canvas_text(raw_text)?;
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut frames = Vec::new();
    let step = (words.len() / 16).max(1);
    let mut acc = Vec::new();
    for (idx, w) in words.iter().enumerate() {
        acc.push(*w);
        if (idx + 1) % step == 0 || idx + 1 == words.len() {
            frames.push(render_brat_frame(&acc.join(" "))?);
        }
    }
    if frames.is_empty() {
        frames.push(render_brat_frame(&text)?);
    }
    Ok(frames)
}

pub fn render_canvas_png(kind: CanvasKind, raw_text: &str) -> Result<Vec<u8>> {
    let text = sanitize_canvas_text(raw_text)?;
    match kind {
        CanvasKind::Brat | CanvasKind::BratVid => render_brat_frame(&text),
        CanvasKind::Iqc => {
            // iPhone dark quoted chat card.
            let mut buf = CanvasBuf::new(640, 420, [0x0D, 0x0D, 0x10]);
            buf.fill_rounded_rect(28, 28, 584, 364, 28, [0x1C, 0x1C, 0x1E]);
            // Top iOS status bar
            buf.draw_line("9:41", 56, 48, 2, [0xEE, 0xEE, 0xF0]);
            buf.draw_line("5G  100%", 478, 48, 2, [0xAE, 0xAE, 0xB2]);
            buf.fill_rect(44, 78, 552, 2, [0x2C, 0x2C, 0x2E]);
            // Blue iMessage bubble
            buf.fill_rounded_rect(54, 108, 532, 212, 24, [0x0A, 0x84, 0xFF]);
            let (scale, lines) = choose_scale_and_wrap(&text, 484, 172, 2, 4);
            let line_h = 10 * scale;
            let total_h = lines.len() * line_h;
            let start_y = 108 + (212usize).saturating_sub(total_h) / 2;
            for (i, line) in lines.iter().enumerate() {
                buf.draw_line(line, 78, start_y + i * line_h, scale, [0xFF, 0xFF, 0xFF]);
            }
            buf.draw_line("Delivered", 470, 340, 2, [0x8E, 0x8E, 0x93]);
            buf.encode_png()
        }
        CanvasKind::Nokia => {
            // Classic Nokia 3310 monochrome green LCD.
            let mut buf = CanvasBuf::new(560, 400, [0x2B, 0x33, 0x42]);
            buf.fill_rounded_rect(20, 20, 520, 360, 24, [0x1B, 0x22, 0x2E]);
            buf.fill_rect(44, 52, 472, 296, [0x9B, 0xBC, 0x0F]);
            buf.draw_border(44, 52, 472, 296, 6, [0x0F, 0x38, 0x0F]);
            buf.fill_rect(44, 52, 472, 38, [0x0F, 0x38, 0x0F]);
            buf.draw_line("NOKIA 3310    SMS", 64, 62, 3, [0x9B, 0xBC, 0x0F]);
            let upper = text.to_uppercase();
            let (scale, lines) = choose_scale_and_wrap(&upper, 432, 190, 2, 4);
            let line_h = 10 * scale;
            for (i, line) in lines.iter().enumerate() {
                buf.draw_line(line, 64, 108 + i * line_h, scale, [0x0F, 0x38, 0x0F]);
            }
            buf.fill_rect(44, 306, 472, 4, [0x0F, 0x38, 0x0F]);
            buf.draw_centered_line("OPTIONS   BACK", 44, 472, 318, 2, [0x0F, 0x38, 0x0F]);
            buf.encode_png()
        }
        CanvasKind::Wmp1 | CanvasKind::Wmp2 => {
            let dark = kind == CanvasKind::Wmp2;
            let outer = if dark {
                [0x11, 0x16, 0x22]
            } else {
                [0xC5, 0xD3, 0xE8]
            };
            let bar = if dark {
                [0x1D, 0x4E, 0xD8]
            } else {
                [0x0A, 0x56, 0xC4]
            };
            let screen = if dark {
                [0x06, 0x09, 0x13]
            } else {
                [0x0B, 0x12, 0x24]
            };
            let accent = if dark {
                [0x38, 0xBD, 0xF8]
            } else {
                [0x7D, 0xD3, 0xFC]
            };
            let mut buf = CanvasBuf::new(640, 420, outer);
            buf.draw_border(8, 8, 624, 404, 4, bar);
            buf.fill_rect(12, 12, 616, 40, bar);
            buf.draw_line(
                if dark {
                    "WINDOWS MEDIA PLAYER - DARK"
                } else {
                    "WINDOWS MEDIA PLAYER"
                },
                26,
                24,
                2,
                [0xFF, 0xFF, 0xFF],
            );
            buf.fill_rect(28, 68, 584, 260, screen);
            buf.draw_border(28, 68, 584, 260, 3, accent);
            // Visualizer bars at bottom of screen
            for b in 0..24usize {
                let bh = ((b * 17 + 13) % 44) + 12;
                buf.fill_rect(44 + b * 23, 322 - bh, 14, bh, [0x22, 0xC5, 0x5E]);
            }
            let (scale, lines) = choose_scale_and_wrap(&text, 540, 180, 2, 4);
            let line_h = 10 * scale;
            let total_h = lines.len() * line_h;
            let start_y = 78 + (180usize).saturating_sub(total_h) / 2;
            for (i, line) in lines.iter().enumerate() {
                buf.draw_centered_line(
                    line,
                    44,
                    552,
                    start_y + i * line_h,
                    scale,
                    [0xF8, 0xFA, 0xFC],
                );
            }
            // Control strip
            buf.fill_rect(
                28,
                344,
                584,
                52,
                if dark {
                    [0x1E, 0x29, 0x3B]
                } else {
                    [0xE2, 0xE8, 0xF0]
                },
            );
            buf.draw_centered_line(
                "<<   PLAY   ||   >>   01:24 / 03:45",
                28,
                584,
                362,
                2,
                if dark {
                    [0xE2, 0xE8, 0xF0]
                } else {
                    [0x1E, 0x29, 0x3B]
                },
            );
            buf.encode_png()
        }
        CanvasKind::FakeFf | CanvasKind::FakeFfDuo => {
            let duo = kind == CanvasKind::FakeFfDuo;
            let mut buf = CanvasBuf::new(640, 380, [0x12, 0x10, 0x16]);
            buf.fill_rect(0, 0, 640, 68, [0xD9, 0x77, 0x06]);
            buf.fill_rect(0, 68, 640, 6, [0xFB, 0xBF, 0x24]);
            buf.draw_centered_line(
                if duo {
                    "FREE FIRE - DUO LOBBY"
                } else {
                    "FREE FIRE - SOLO LOBBY"
                },
                0,
                640,
                24,
                3,
                [0x12, 0x10, 0x16],
            );
            if duo {
                let (p1, p2) = text
                    .split_once('|')
                    .or_else(|| text.split_once(','))
                    .map(|(a, b)| (a.trim(), b.trim()))
                    .unwrap_or((text.as_str(), "PARTNER"));
                buf.fill_rounded_rect(28, 102, 280, 220, 16, [0x1F, 0x1B, 0x24]);
                buf.draw_border(28, 102, 280, 220, 3, [0xF5, 0x9E, 0x0B]);
                buf.draw_centered_line("PLAYER 1", 28, 280, 124, 2, [0xFB, 0xBF, 0x24]);
                let (s1, l1) = choose_scale_and_wrap(p1, 240, 120, 2, 3);
                for (i, line) in l1.iter().enumerate() {
                    buf.draw_centered_line(
                        line,
                        40,
                        256,
                        174 + i * 10 * s1,
                        s1,
                        [0xFF, 0xFF, 0xFF],
                    );
                }

                buf.fill_rounded_rect(332, 102, 280, 220, 16, [0x1F, 0x1B, 0x24]);
                buf.draw_border(332, 102, 280, 220, 3, [0xF5, 0x9E, 0x0B]);
                buf.draw_centered_line("PLAYER 2", 332, 280, 124, 2, [0xFB, 0xBF, 0x24]);
                let (s2, l2) = choose_scale_and_wrap(p2, 240, 120, 2, 3);
                for (i, line) in l2.iter().enumerate() {
                    buf.draw_centered_line(
                        line,
                        344,
                        256,
                        174 + i * 10 * s2,
                        s2,
                        [0xFF, 0xFF, 0xFF],
                    );
                }
            } else {
                buf.fill_rounded_rect(48, 102, 544, 220, 18, [0x1F, 0x1B, 0x24]);
                buf.draw_border(48, 102, 544, 220, 4, [0xF5, 0x9E, 0x0B]);
                buf.draw_centered_line("BOOYAH READY", 48, 544, 124, 2, [0xFB, 0xBF, 0x24]);
                let (scale, lines) = choose_scale_and_wrap(&text, 496, 136, 2, 4);
                let line_h = 10 * scale;
                let total_h = lines.len() * line_h;
                let start_y = 160 + (140usize).saturating_sub(total_h) / 2;
                for (i, line) in lines.iter().enumerate() {
                    buf.draw_centered_line(
                        line,
                        68,
                        504,
                        start_y + i * line_h,
                        scale,
                        [0xFF, 0xFF, 0xFF],
                    );
                }
            }
            buf.draw_centered_line(
                "RANK: HEROIC  |  MODE: BR-RANKED",
                0,
                640,
                342,
                2,
                [0xD1, 0xD5, 0xDB],
            );
            buf.encode_png()
        }
    }
}

/// Compact 5x7 pixel font for printable ASCII (uppercase, lowercase, digits, punctuation).
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        ' ' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        '!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        '"' => [0x0A, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00],
        '#' => [0x0A, 0x1F, 0x0A, 0x0A, 0x1F, 0x0A, 0x00],
        '$' => [0x04, 0x0F, 0x14, 0x0E, 0x05, 0x1E, 0x04],
        '%' => [0x18, 0x19, 0x02, 0x04, 0x08, 0x13, 0x03],
        '&' => [0x0C, 0x12, 0x14, 0x08, 0x15, 0x12, 0x0D],
        '\'' => [0x04, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '*' => [0x00, 0x04, 0x15, 0x0E, 0x15, 0x04, 0x00],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x04, 0x04, 0x08],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x06, 0x06],
        '/' => [0x01, 0x01, 0x02, 0x04, 0x08, 0x10, 0x10],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x06, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        ':' => [0x00, 0x06, 0x06, 0x00, 0x06, 0x06, 0x00],
        ';' => [0x00, 0x06, 0x06, 0x00, 0x06, 0x04, 0x08],
        '<' => [0x02, 0x04, 0x08, 0x10, 0x08, 0x04, 0x02],
        '=' => [0x00, 0x00, 0x1F, 0x00, 0x1F, 0x00, 0x00],
        '>' => [0x08, 0x04, 0x02, 0x01, 0x02, 0x04, 0x08],
        '?' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x00, 0x04],
        '@' => [0x0E, 0x11, 0x17, 0x15, 0x17, 0x10, 0x0E],
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '[' => [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E],
        '\\' => [0x10, 0x10, 0x08, 0x04, 0x02, 0x01, 0x01],
        ']' => [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E],
        '^' => [0x04, 0x0A, 0x11, 0x00, 0x00, 0x00, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        'a' => [0x00, 0x00, 0x0E, 0x01, 0x0F, 0x11, 0x0F],
        'b' => [0x10, 0x10, 0x1E, 0x11, 0x11, 0x11, 0x1E],
        'c' => [0x00, 0x00, 0x0E, 0x10, 0x10, 0x11, 0x0E],
        'd' => [0x01, 0x01, 0x0F, 0x11, 0x11, 0x11, 0x0F],
        'e' => [0x00, 0x00, 0x0E, 0x11, 0x1F, 0x10, 0x0E],
        'f' => [0x06, 0x08, 0x1E, 0x08, 0x08, 0x08, 0x08],
        'g' => [0x00, 0x00, 0x0F, 0x11, 0x0F, 0x01, 0x0E],
        'h' => [0x10, 0x10, 0x1E, 0x11, 0x11, 0x11, 0x11],
        'i' => [0x04, 0x00, 0x0C, 0x04, 0x04, 0x04, 0x0E],
        'j' => [0x02, 0x00, 0x06, 0x02, 0x02, 0x12, 0x0C],
        'k' => [0x10, 0x10, 0x12, 0x14, 0x18, 0x14, 0x12],
        'l' => [0x0C, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'm' => [0x00, 0x00, 0x1A, 0x15, 0x15, 0x15, 0x11],
        'n' => [0x00, 0x00, 0x1E, 0x11, 0x11, 0x11, 0x11],
        'o' => [0x00, 0x00, 0x0E, 0x11, 0x11, 0x11, 0x0E],
        'p' => [0x00, 0x00, 0x1E, 0x11, 0x1E, 0x10, 0x10],
        'q' => [0x00, 0x00, 0x0F, 0x11, 0x0F, 0x01, 0x01],
        'r' => [0x00, 0x00, 0x16, 0x19, 0x10, 0x10, 0x10],
        's' => [0x00, 0x00, 0x0F, 0x10, 0x0E, 0x01, 0x1E],
        't' => [0x08, 0x08, 0x1E, 0x08, 0x08, 0x09, 0x06],
        'u' => [0x00, 0x00, 0x11, 0x11, 0x11, 0x13, 0x0D],
        'v' => [0x00, 0x00, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'w' => [0x00, 0x00, 0x11, 0x11, 0x15, 0x15, 0x0A],
        'x' => [0x00, 0x00, 0x11, 0x0A, 0x04, 0x0A, 0x11],
        'y' => [0x00, 0x00, 0x11, 0x11, 0x0F, 0x01, 0x0E],
        'z' => [0x00, 0x00, 0x1F, 0x02, 0x04, 0x08, 0x1F],
        '|' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        _ => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x00, 0x04], // '?'
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_valid_png(bytes: &[u8]) {
        assert!(bytes.len() > 64, "PNG terlalu kecil: {} byte", bytes.len());
        assert_eq!(
            &bytes[..8],
            &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
            "Signature PNG tidak valid"
        );
        assert_eq!(&bytes[12..16], b"IHDR");
    }

    #[test]
    fn generates_local_qr_png_and_validates_input() {
        let (png, w, h) = generate_qr_png("https://example.com/tiiezhu").unwrap();
        assert_valid_png(&png);
        assert_eq!(w, h);
        assert!(w >= 200);
        assert!(generate_qr_png("").is_err());
        assert!(generate_qr_png(&"x".repeat(1001)).is_err());
    }

    #[test]
    fn renders_all_canvas_styles_locally() {
        let kinds = [
            CanvasKind::Brat,
            CanvasKind::BratVid,
            CanvasKind::Iqc,
            CanvasKind::Nokia,
            CanvasKind::Wmp1,
            CanvasKind::Wmp2,
            CanvasKind::FakeFf,
            CanvasKind::FakeFfDuo,
        ];
        for kind in kinds {
            let png = render_canvas_png(kind, "Halo Dunia | Free Tools v16").unwrap();
            assert_valid_png(&png);
        }
        let frames = render_bratvid_frames("halo dunia free tools").unwrap();
        assert_eq!(frames.len(), 4);
        for f in frames {
            assert_valid_png(&f);
        }
        assert!(render_canvas_png(CanvasKind::Brat, "   ").is_err());
        assert!(render_canvas_png(CanvasKind::Brat, &"a".repeat(241)).is_err());
    }
}
