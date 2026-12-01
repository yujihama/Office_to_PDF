//! Embedded image handling with a strong bias towards *not* decoding pixels.
//!
//! * JPEG  -> embedded byte-for-byte (`/DCTDecode`), only the header is read.
//! * PNG without alpha -> the compressed IDAT data is embedded as-is (`/FlateDecode` + PNG predictor).
//! * PNG with alpha / interlacing -> decoded once and split into colour + soft mask.
//! * BMP / GIF -> decoded with small built-in decoders.
//! * EMF / WMF / TIFF and anything else -> reported as unsupported (drawn as a placeholder).

use crate::flate::{compress_zlib as compress_to_vec_zlib, inflate_zlib};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ImageKind {
    Jpeg,
    Png,
    Gif,
    Bmp,
    Unsupported,
}

/// Raw bytes of an embedded picture plus the little that is known without decoding it.
#[derive(Debug)]
pub struct ImageSource {
    pub data: Vec<u8>,
    pub kind: ImageKind,
    /// Pixel dimensions (0 when unknown).
    pub width: u32,
    pub height: u32,
    /// Pixels per inch when the file declares it, else 96.
    pub dpi: (f32, f32),
}

impl ImageSource {
    pub fn new(data: Vec<u8>) -> ImageSource {
        let mut img = ImageSource { kind: ImageKind::Unsupported, width: 0, height: 0, dpi: (96.0, 96.0), data };
        let d = &img.data;
        if d.len() > 4 && d[0] == 0xFF && d[1] == 0xD8 {
            if let Some(info) = jpeg_info(d) {
                img.kind = ImageKind::Jpeg;
                img.width = info.width;
                img.height = info.height;
                if let Some(dpi) = info.dpi {
                    img.dpi = dpi;
                }
            }
        } else if d.len() > 33 && d.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
            if let Some(p) = png_parse(d, false) {
                img.kind = ImageKind::Png;
                img.width = p.width;
                img.height = p.height;
                if let Some(dpi) = p.dpi {
                    img.dpi = dpi;
                }
            }
        } else if d.len() > 13 && (d.starts_with(b"GIF87a") || d.starts_with(b"GIF89a")) {
            img.kind = ImageKind::Gif;
            img.width = u16::from_le_bytes([d[6], d[7]]) as u32;
            img.height = u16::from_le_bytes([d[8], d[9]]) as u32;
        } else if d.len() > 30 && d.starts_with(b"BM") {
            img.kind = ImageKind::Bmp;
            img.width = i32::from_le_bytes([d[18], d[19], d[20], d[21]]).unsigned_abs();
            img.height = i32::from_le_bytes([d[22], d[23], d[24], d[25]]).unsigned_abs();
        }
        if img.width == 0 || img.height == 0 {
            img.kind = ImageKind::Unsupported;
        }
        img
    }

    /// Natural size in points (pixels scaled by the declared resolution).
    pub fn natural_size_pt(&self) -> Option<(f32, f32)> {
        if self.kind == ImageKind::Unsupported {
            return None;
        }
        Some((self.width as f32 * 72.0 / self.dpi.0.max(1.0), self.height as f32 * 72.0 / self.dpi.1.max(1.0)))
    }
}

/// Fully decoded image: premultiplied RGBA, 8 bits per channel.
pub struct Rgba {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// Decode any supported image to premultiplied RGBA (used for image output; PDF output never decodes).
/// Images larger than `max_pixels` are rejected.
pub fn decode_rgba(src: &ImageSource, max_pixels: u64) -> Option<Rgba> {
    if src.kind == ImageKind::Unsupported || (src.width as u64) * (src.height as u64) > max_pixels {
        return None;
    }
    let premul = |w: u32, h: u32, color: &[u8], ch: usize, alpha: Option<&[u8]>| -> Rgba {
        let n = (w * h) as usize;
        let mut data = Vec::with_capacity(n * 4);
        for i in 0..n {
            let (r, g, b) = if ch == 1 { (color[i], color[i], color[i]) } else { (color[i * 3], color[i * 3 + 1], color[i * 3 + 2]) };
            let a = alpha.map(|a| a[i]).unwrap_or(255);
            if a == 255 {
                data.extend_from_slice(&[r, g, b, 255]);
            } else {
                let m = |c: u8| ((c as u16 * a as u16 + 127) / 255) as u8;
                data.extend_from_slice(&[m(r), m(g), m(b), a]);
            }
        }
        Rgba { width: w, height: h, data }
    };
    match src.kind {
        ImageKind::Jpeg => {
            use zune_jpeg::zune_core::colorspace::ColorSpace;
            use zune_jpeg::zune_core::options::DecoderOptions;
            let opts = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB).set_max_width(1 << 15).set_max_height(1 << 15);
            let mut dec = zune_jpeg::JpegDecoder::new_with_options(src.data.as_slice(), opts);
            let pixels = dec.decode().ok()?;
            let (w, h) = dec.dimensions().map(|(w, h)| (w as u32, h as u32))?;
            if pixels.len() < (w * h * 3) as usize {
                return None;
            }
            Some(premul(w, h, &pixels, 3, None))
        }
        ImageKind::Png => {
            let p = png_parse(&src.data, true)?;
            let (color, ch, alpha) = png_decode_samples(&p)?;
            Some(premul(p.width, p.height, &color, ch, Some(&alpha)))
        }
        ImageKind::Bmp => {
            let (w, h, rgb) = decode_bmp(&src.data)?;
            Some(premul(w, h, &rgb, 3, None))
        }
        ImageKind::Gif => {
            let (w, h, rgb, alpha) = decode_gif(&src.data)?;
            Some(premul(w, h, &rgb, 3, alpha.as_deref()))
        }
        ImageKind::Unsupported => None,
    }
}

/// An image stream ready to be written as a PDF XObject.
pub struct PdfImage {
    pub width: u32,
    pub height: u32,
    /// e.g. `/DeviceRGB` or `[/Indexed /DeviceRGB 15 <...>]`
    pub colorspace: String,
    pub bits: u8,
    /// `/DCTDecode` or `/FlateDecode`
    pub filter: &'static str,
    /// Extra dictionary entries (`/DecodeParms`, `/Decode`).
    pub extra: String,
    pub data: Vec<u8>,
    /// Flate-compressed 8-bit alpha channel (PNG "Up" predictor), if any.
    pub smask: Option<Vec<u8>>,
}

/// Convert an image into PDF form. `level` is the deflate level used when pixels must be re-compressed.
pub fn to_pdf_image(src: &ImageSource, level: u8) -> Option<PdfImage> {
    match src.kind {
        ImageKind::Jpeg => {
            let info = jpeg_info(&src.data)?;
            let (cs, extra) = match info.components {
                1 => ("/DeviceGray", ""),
                3 => ("/DeviceRGB", ""),
                // Photoshop-style CMYK JPEGs store inverted values.
                4 => ("/DeviceCMYK", if info.adobe { "/Decode [1 0 1 0 1 0 1 0]" } else { "" }),
                _ => return None,
            };
            Some(PdfImage { width: info.width, height: info.height, colorspace: cs.into(), bits: 8, filter: "/DCTDecode", extra: extra.into(), data: src.data.clone(), smask: None })
        }
        ImageKind::Png => png_to_pdf(&src.data, level),
        ImageKind::Bmp => {
            let (w, h, rgb) = decode_bmp(&src.data)?;
            Some(raw_rgb_to_pdf(w, h, &rgb, None, level))
        }
        ImageKind::Gif => {
            let (w, h, rgb, alpha) = decode_gif(&src.data)?;
            Some(raw_rgb_to_pdf(w, h, &rgb, alpha.as_deref(), level))
        }
        ImageKind::Unsupported => None,
    }
}

// ---------------------------------------------------------------- JPEG

struct JpegInfo {
    width: u32,
    height: u32,
    components: u8,
    adobe: bool,
    dpi: Option<(f32, f32)>,
}

fn jpeg_info(d: &[u8]) -> Option<JpegInfo> {
    let mut i = 2usize;
    let mut adobe = false;
    let mut dpi = None;
    while i + 4 <= d.len() {
        if d[i] != 0xFF {
            i += 1;
            continue;
        }
        let m = d[i + 1];
        if m == 0xFF {
            i += 1;
            continue;
        }
        if m == 0xD8 || (0xD0..=0xD7).contains(&m) || m == 0x01 {
            i += 2;
            continue;
        }
        let len = u16::from_be_bytes([d[i + 2], d[i + 3]]) as usize;
        if len < 2 || i + 2 + len > d.len() {
            return None;
        }
        let seg = &d[i + 4..i + 2 + len];
        match m {
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF => {
                if seg.len() < 6 {
                    return None;
                }
                let height = u16::from_be_bytes([seg[1], seg[2]]) as u32;
                let width = u16::from_be_bytes([seg[3], seg[4]]) as u32;
                return Some(JpegInfo { width, height, components: seg[5], adobe, dpi });
            }
            0xE0 if seg.len() >= 12 && seg.starts_with(b"JFIF\0") => {
                let units = seg[7];
                let xd = u16::from_be_bytes([seg[8], seg[9]]) as f32;
                let yd = u16::from_be_bytes([seg[10], seg[11]]) as f32;
                if xd > 0.0 && yd > 0.0 {
                    dpi = match units {
                        1 => Some((xd, yd)),
                        2 => Some((xd * 2.54, yd * 2.54)),
                        _ => None,
                    };
                }
            }
            0xEE if seg.starts_with(b"Adobe") => adobe = true,
            0xDA => return None,
            _ => {}
        }
        i += 2 + len;
    }
    None
}

// ---------------------------------------------------------------- PNG

struct Png<'a> {
    width: u32,
    height: u32,
    depth: u8,
    color_type: u8,
    interlace: u8,
    palette: &'a [u8],
    trns: Option<&'a [u8]>,
    idat: Vec<u8>,
    dpi: Option<(f32, f32)>,
}

fn png_parse(d: &[u8], collect_idat: bool) -> Option<Png<'_>> {
    let mut p = Png { width: 0, height: 0, depth: 0, color_type: 0, interlace: 0, palette: &[], trns: None, idat: Vec::new(), dpi: None };
    let mut i = 8usize;
    let mut seen_ihdr = false;
    while i + 8 <= d.len() {
        let len = u32::from_be_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]]) as usize;
        let typ = &d[i + 4..i + 8];
        let start = i + 8;
        let end = start.checked_add(len)?;
        if end > d.len() {
            break;
        }
        let body = &d[start..end];
        match typ {
            b"IHDR" if len >= 13 => {
                p.width = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                p.height = u32::from_be_bytes([body[4], body[5], body[6], body[7]]);
                p.depth = body[8];
                p.color_type = body[9];
                p.interlace = body[12];
                seen_ihdr = true;
            }
            b"PLTE" => p.palette = body,
            b"tRNS" => p.trns = Some(body),
            b"pHYs" if len >= 9 && body[8] == 1 => {
                let x = u32::from_be_bytes([body[0], body[1], body[2], body[3]]) as f32 * 0.0254;
                let y = u32::from_be_bytes([body[4], body[5], body[6], body[7]]) as f32 * 0.0254;
                if x > 1.0 && y > 1.0 {
                    p.dpi = Some((x, y));
                }
            }
            b"IDAT" => {
                if !collect_idat {
                    break;
                }
                p.idat.extend_from_slice(body);
            }
            b"IEND" => break,
            _ => {}
        }
        i = end + 4;
    }
    if !seen_ihdr || p.width == 0 || p.height == 0 || p.width > 65535 || p.height > 65535 {
        return None;
    }
    Some(p)
}

fn png_channels(color_type: u8) -> Option<usize> {
    Some(match color_type {
        0 => 1,
        2 => 3,
        3 => 1,
        4 => 2,
        6 => 4,
        _ => return None,
    })
}

/// Decode a parsed PNG to 8-bit samples: (colour samples, channels (1 or 3), alpha per pixel).
fn png_decode_samples(p: &Png) -> Option<(Vec<u8>, usize, Vec<u8>)> {
    let channels = png_channels(p.color_type)?;
    let (w, h) = (p.width as usize, p.height as usize);
    let bits_pp = channels * p.depth as usize;
    let bpp = bits_pp.div_ceil(8);
    let row_bytes = (w * bits_pp).div_ceil(8);
    let raw = if p.interlace == 0 {
        let expected = (row_bytes + 1).checked_mul(h)?;
        let mut raw = inflate_zlib(&p.idat, expected, expected.checked_add(64)?)?;
        if raw.len() < expected {
            return None;
        }
        png_unfilter(&mut raw, row_bytes, h, bpp)?;
        raw
    } else {
        png_deinterlace(&p, bits_pp, bpp, row_bytes)?
    };
    // `raw` = h rows of (filter byte + row_bytes). Expand to RGB/Gray + alpha.
    let is_gray = matches!(p.color_type, 0 | 4);
    let out_ch = if is_gray { 1 } else { 3 };
    let mut color = Vec::with_capacity(w * h * out_ch);
    let mut alpha: Vec<u8> = Vec::with_capacity(w * h);
    let step = if p.depth == 16 { 2 } else { 1 };
    for y in 0..h {
        let row = &raw[y * (row_bytes + 1) + 1..(y + 1) * (row_bytes + 1)];
        match p.color_type {
            3 => {
                for x in 0..w {
                    let idx = sample_bits(row, x, p.depth) as usize;
                    let o = idx * 3;
                    if o + 2 < p.palette.len() {
                        color.extend_from_slice(&p.palette[o..o + 3]);
                    } else {
                        color.extend_from_slice(&[0, 0, 0]);
                    }
                    alpha.push(p.trns.and_then(|t| t.get(idx).copied()).unwrap_or(255));
                }
            }
            0 => {
                let key = p.trns.filter(|t| t.len() >= 2).map(|t| u16::from_be_bytes([t[0], t[1]]) as u32);
                let maxv = (1u32 << p.depth.min(8)) - 1;
                for x in 0..w {
                    let (v8, raw_v) = if p.depth == 16 {
                        (row[x * 2], u16::from_be_bytes([row[x * 2], row[x * 2 + 1]]) as u32)
                    } else {
                        let v = sample_bits(row, x, p.depth);
                        ((v * 255 / maxv) as u8, v)
                    };
                    color.push(v8);
                    alpha.push(if key == Some(raw_v) { 0 } else { 255 });
                }
            }
            2 => {
                let key = p.trns.filter(|t| t.len() >= 6).map(|t| [t[1], t[3], t[5]]);
                for x in 0..w {
                    let o = x * 3 * step;
                    let px = [row[o], row[o + step], row[o + 2 * step]];
                    color.extend_from_slice(&px);
                    alpha.push(if p.depth == 8 && key == Some(px) { 0 } else { 255 });
                }
            }
            4 => {
                for x in 0..w {
                    let o = x * 2 * step;
                    color.push(row[o]);
                    alpha.push(row[o + step]);
                }
            }
            _ => {
                for x in 0..w {
                    let o = x * 4 * step;
                    color.extend_from_slice(&[row[o], row[o + step], row[o + 2 * step]]);
                    alpha.push(row[o + 3 * step]);
                }
            }
        }
    }
    Some((color, out_ch, alpha))
}

fn png_to_pdf(d: &[u8], level: u8) -> Option<PdfImage> {
    let p = png_parse(d, true)?;
    png_channels(p.color_type)?;
    if p.idat.is_empty() || !matches!(p.depth, 1 | 2 | 4 | 8 | 16) {
        return None;
    }
    // Fast path: no alpha, not interlaced -> reuse the PNG's own compressed stream.
    if p.interlace == 0 && matches!(p.color_type, 0 | 2 | 3) && p.trns.is_none() {
        let (colorspace, colors) = match p.color_type {
            0 => ("/DeviceGray".to_string(), 1),
            2 => ("/DeviceRGB".to_string(), 3),
            _ => {
                if p.palette.len() < 3 {
                    return None;
                }
                let n = (p.palette.len() / 3).min(256);
                let mut cs = format!("[/Indexed /DeviceRGB {} <", n - 1);
                for b in &p.palette[..n * 3] {
                    cs.push_str(&format!("{:02X}", b));
                }
                cs.push_str(">]");
                (cs, 1)
            }
        };
        let extra = format!("/DecodeParms << /Predictor 15 /Colors {} /BitsPerComponent {} /Columns {} >>", colors, p.depth, p.width);
        return Some(PdfImage { width: p.width, height: p.height, colorspace, bits: p.depth, filter: "/FlateDecode", extra, data: p.idat, smask: None });
    }

    // Slow path: decode to 8-bit samples.
    let w = p.width as usize;
    let (color, out_ch, alpha) = png_decode_samples(&p)?;
    let opaque = alpha.iter().all(|a| *a == 255);
    let mut img = raw_to_pdf(p.width, p.height, &color, out_ch, level);
    if !opaque {
        img.smask = Some(compress_with_up_predictor(&alpha, w, 1, level));
    }
    Some(img)
}

fn sample_bits(row: &[u8], x: usize, depth: u8) -> u32 {
    match depth {
        8 => row[x] as u32,
        16 => row[x * 2] as u32,
        d => {
            let d = d as usize;
            let bit = x * d;
            let byte = row[bit / 8];
            ((byte >> (8 - d - (bit % 8))) & ((1u8 << d) - 1)) as u32
        }
    }
}

/// Reverse PNG row filters in place. `raw` holds `h` rows of `1 + row_bytes` bytes.
fn png_unfilter(raw: &mut [u8], row_bytes: usize, h: usize, bpp: usize) -> Option<()> {
    let stride = row_bytes + 1;
    for y in 0..h {
        let (before, rest) = raw.split_at_mut(y * stride);
        let cur = &mut rest[..stride];
        let ft = cur[0];
        let cur = &mut cur[1..];
        let prev: Option<&[u8]> = if y > 0 { Some(&before[(y - 1) * stride + 1..(y - 1) * stride + 1 + row_bytes]) } else { None };
        match ft {
            0 => {}
            1 => {
                for i in bpp..row_bytes {
                    cur[i] = cur[i].wrapping_add(cur[i - bpp]);
                }
            }
            2 => {
                if let Some(prev) = prev {
                    for i in 0..row_bytes {
                        cur[i] = cur[i].wrapping_add(prev[i]);
                    }
                }
            }
            3 => {
                for i in 0..row_bytes {
                    let a = if i >= bpp { cur[i - bpp] as u16 } else { 0 };
                    let b = prev.map(|p| p[i] as u16).unwrap_or(0);
                    cur[i] = cur[i].wrapping_add(((a + b) / 2) as u8);
                }
            }
            4 => {
                for i in 0..row_bytes {
                    let a = if i >= bpp { cur[i - bpp] as i32 } else { 0 };
                    let b = prev.map(|p| p[i] as i32).unwrap_or(0);
                    let c = if i >= bpp { prev.map(|p| p[i - bpp] as i32).unwrap_or(0) } else { 0 };
                    let pa = (b - c).abs();
                    let pb = (a - c).abs();
                    let pc = (a + b - 2 * c).abs();
                    let pred = if pa <= pb && pa <= pc {
                        a
                    } else if pb <= pc {
                        b
                    } else {
                        c
                    };
                    cur[i] = cur[i].wrapping_add(pred as u8);
                }
            }
            _ => return None,
        }
    }
    Some(())
}

/// Decode an Adam7-interlaced PNG into the same "filter byte + row" layout as a normal one.
fn png_deinterlace(p: &Png, bits_pp: usize, bpp: usize, row_bytes: usize) -> Option<Vec<u8>> {
    if bits_pp < 8 {
        return None; // sub-byte interlaced images are too rare to be worth the code
    }
    let (w, h) = (p.width as usize, p.height as usize);
    const X0: [usize; 7] = [0, 4, 0, 2, 0, 1, 0];
    const Y0: [usize; 7] = [0, 0, 4, 0, 2, 0, 1];
    const DX: [usize; 7] = [8, 8, 4, 4, 2, 2, 1];
    const DY: [usize; 7] = [8, 8, 8, 4, 4, 2, 2];
    let mut total = 0usize;
    let mut dims = [(0usize, 0usize); 7];
    for i in 0..7 {
        let pw = if w > X0[i] { (w - X0[i]).div_ceil(DX[i]) } else { 0 };
        let ph = if h > Y0[i] { (h - Y0[i]).div_ceil(DY[i]) } else { 0 };
        dims[i] = (pw, ph);
        if pw > 0 && ph > 0 {
            total += (pw * bpp + 1) * ph;
        }
    }
    let mut data = inflate_zlib(&p.idat, total, total + 64)?;
    if data.len() < total {
        return None;
    }
    let mut out = vec![0u8; (row_bytes + 1) * h];
    let mut off = 0usize;
    for i in 0..7 {
        let (pw, ph) = dims[i];
        if pw == 0 || ph == 0 {
            continue;
        }
        let prow = pw * bpp;
        let len = (prow + 1) * ph;
        png_unfilter(&mut data[off..off + len], prow, ph, bpp)?;
        for py in 0..ph {
            let src = &data[off + py * (prow + 1) + 1..off + (py + 1) * (prow + 1)];
            let y = Y0[i] + py * DY[i];
            let dst_row = &mut out[y * (row_bytes + 1) + 1..(y + 1) * (row_bytes + 1)];
            for px in 0..pw {
                let x = X0[i] + px * DX[i];
                dst_row[x * bpp..(x + 1) * bpp].copy_from_slice(&src[px * bpp..(px + 1) * bpp]);
            }
        }
        off += len;
    }
    Some(out)
}

/// Deflate 8-bit samples using the PNG "Up" row predictor (cheap, and very effective on screenshots).
fn compress_with_up_predictor(samples: &[u8], width: usize, channels: usize, level: u8) -> Vec<u8> {
    let row = width * channels;
    if row == 0 {
        return compress_to_vec_zlib(&[], level);
    }
    let h = samples.len() / row;
    let mut filtered = Vec::with_capacity((row + 1) * h);
    for y in 0..h {
        filtered.push(2u8);
        let cur = &samples[y * row..(y + 1) * row];
        if y == 0 {
            filtered.extend_from_slice(cur);
        } else {
            let prev = &samples[(y - 1) * row..y * row];
            filtered.extend(cur.iter().zip(prev).map(|(c, p)| c.wrapping_sub(*p)));
        }
    }
    compress_to_vec_zlib(&filtered, level)
}

fn raw_to_pdf(width: u32, height: u32, samples: &[u8], channels: usize, level: u8) -> PdfImage {
    let data = compress_with_up_predictor(samples, width as usize, channels, level);
    PdfImage {
        width,
        height,
        colorspace: if channels == 1 { "/DeviceGray".into() } else { "/DeviceRGB".into() },
        bits: 8,
        filter: "/FlateDecode",
        extra: format!("/DecodeParms << /Predictor 15 /Colors {} /BitsPerComponent 8 /Columns {} >>", channels, width),
        data,
        smask: None,
    }
}

fn raw_rgb_to_pdf(width: u32, height: u32, rgb: &[u8], alpha: Option<&[u8]>, level: u8) -> PdfImage {
    let mut img = raw_to_pdf(width, height, rgb, 3, level);
    if let Some(a) = alpha {
        if a.iter().any(|v| *v != 255) {
            img.smask = Some(compress_with_up_predictor(a, width as usize, 1, level));
        }
    }
    img
}

/// PNG-predictor parameters used for soft masks produced by this module.
pub fn smask_decode_parms(width: u32) -> String {
    format!("/DecodeParms << /Predictor 15 /Colors 1 /BitsPerComponent 8 /Columns {} >>", width)
}

// ---------------------------------------------------------------- BMP

fn decode_bmp(d: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if d.len() < 54 {
        return None;
    }
    let off = u32::from_le_bytes([d[10], d[11], d[12], d[13]]) as usize;
    let hdr = u32::from_le_bytes([d[14], d[15], d[16], d[17]]) as usize;
    let w = i32::from_le_bytes([d[18], d[19], d[20], d[21]]);
    let h_raw = i32::from_le_bytes([d[22], d[23], d[24], d[25]]);
    let bpp = u16::from_le_bytes([d[28], d[29]]) as usize;
    let comp = u32::from_le_bytes([d[30], d[31], d[32], d[33]]);
    if w <= 0 || h_raw == 0 || w > 30000 || h_raw.unsigned_abs() > 30000 || !(comp == 0 || comp == 3 && bpp == 32) {
        return None;
    }
    let (w, h) = (w as usize, h_raw.unsigned_abs() as usize);
    let top_down = h_raw < 0;
    let stride = (w * bpp).div_ceil(32) * 4;
    if off + stride * h > d.len() {
        return None;
    }
    let pal_off = 14 + hdr;
    let mut rgb = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        let sy = if top_down { y } else { h - 1 - y };
        let row = &d[off + sy * stride..off + (sy + 1) * stride];
        for x in 0..w {
            match bpp {
                24 => rgb.extend_from_slice(&[row[x * 3 + 2], row[x * 3 + 1], row[x * 3]]),
                32 => rgb.extend_from_slice(&[row[x * 4 + 2], row[x * 4 + 1], row[x * 4]]),
                1 | 4 | 8 => {
                    let idx = if bpp == 8 { row[x] as usize } else { sample_bits(row, x, bpp as u8) as usize };
                    let o = pal_off + idx * 4;
                    if o + 2 < d.len() {
                        rgb.extend_from_slice(&[d[o + 2], d[o + 1], d[o]]);
                    } else {
                        rgb.extend_from_slice(&[0, 0, 0]);
                    }
                }
                16 => {
                    let v = u16::from_le_bytes([row[x * 2], row[x * 2 + 1]]);
                    let c = |s: u16| (((v >> s) & 0x1F) as u32 * 255 / 31) as u8;
                    rgb.extend_from_slice(&[c(10), c(5), c(0)]);
                }
                _ => return None,
            }
        }
    }
    Some((w as u32, h as u32, rgb))
}

// ---------------------------------------------------------------- GIF (first frame)

fn decode_gif(d: &[u8]) -> Option<(u32, u32, Vec<u8>, Option<Vec<u8>>)> {
    if d.len() < 13 {
        return None;
    }
    let sw = u16::from_le_bytes([d[6], d[7]]) as usize;
    let sh = u16::from_le_bytes([d[8], d[9]]) as usize;
    if sw == 0 || sh == 0 || sw * sh > 100_000_000 {
        return None;
    }
    let flags = d[10];
    let mut i = 13usize;
    let mut global: &[u8] = &[];
    if flags & 0x80 != 0 {
        let n = 3usize << ((flags & 7) + 1);
        global = d.get(i..i + n)?;
        i += n;
    }
    let mut transparent: Option<u8> = None;
    loop {
        match *d.get(i)? {
            0x21 => {
                let label = *d.get(i + 1)?;
                i += 2;
                if label == 0xF9 && *d.get(i)? == 4 {
                    if d.get(i + 1)? & 1 != 0 {
                        transparent = Some(*d.get(i + 4)?);
                    }
                }
                loop {
                    let n = *d.get(i)? as usize;
                    i += 1 + n;
                    if n == 0 {
                        break;
                    }
                }
            }
            0x2C => {
                let fx = u16::from_le_bytes([*d.get(i + 1)?, *d.get(i + 2)?]) as usize;
                let fy = u16::from_le_bytes([*d.get(i + 3)?, *d.get(i + 4)?]) as usize;
                let fw = u16::from_le_bytes([*d.get(i + 5)?, *d.get(i + 6)?]) as usize;
                let fh = u16::from_le_bytes([*d.get(i + 7)?, *d.get(i + 8)?]) as usize;
                let lflags = *d.get(i + 9)?;
                i += 10;
                let mut pal = global;
                if lflags & 0x80 != 0 {
                    let n = 3usize << ((lflags & 7) + 1);
                    pal = d.get(i..i + n)?;
                    i += n;
                }
                let min_code = *d.get(i)? as u32;
                i += 1;
                let mut comp = Vec::new();
                loop {
                    let n = *d.get(i)? as usize;
                    i += 1;
                    if n == 0 {
                        break;
                    }
                    comp.extend_from_slice(d.get(i..i + n)?);
                    i += n;
                }
                let idx = gif_lzw(&comp, min_code, fw * fh)?;
                let mut rgb = vec![255u8; sw * sh * 3];
                let mut alpha = vec![0u8; sw * sh];
                let interlaced = lflags & 0x40 != 0;
                let mut rows: Vec<usize> = Vec::with_capacity(fh);
                if interlaced {
                    for (start, step) in [(0, 8), (4, 8), (2, 4), (1, 2)] {
                        let mut y = start;
                        while y < fh {
                            rows.push(y);
                            y += step;
                        }
                    }
                } else {
                    rows.extend(0..fh);
                }
                for (src_y, &dst_y) in rows.iter().enumerate() {
                    let y = fy + dst_y;
                    if y >= sh {
                        continue;
                    }
                    for x in 0..fw {
                        let px = fx + x;
                        if px >= sw {
                            break;
                        }
                        let Some(&ci) = idx.get(src_y * fw + x) else { continue };
                        if Some(ci) == transparent {
                            continue;
                        }
                        let o = ci as usize * 3;
                        if o + 2 < pal.len() {
                            rgb[(y * sw + px) * 3..(y * sw + px) * 3 + 3].copy_from_slice(&pal[o..o + 3]);
                        }
                        alpha[y * sw + px] = 255;
                    }
                }
                return Some((sw as u32, sh as u32, rgb, Some(alpha)));
            }
            _ => return None,
        }
    }
}

fn gif_lzw(data: &[u8], min_code: u32, expected: usize) -> Option<Vec<u8>> {
    if !(2..=8).contains(&min_code) {
        return None;
    }
    let clear = 1u32 << min_code;
    let end = clear + 1;
    let mut prefix = vec![0u16; 4096];
    let mut suffix = vec![0u8; 4096];
    let mut out: Vec<u8> = Vec::with_capacity(expected);
    let mut stack: Vec<u8> = Vec::with_capacity(4096);
    let (mut bits, mut nbits) = (0u32, 0u32);
    let mut size = min_code + 1;
    let mut next = end + 1;
    let mut prev: Option<u32> = None;
    let mut first = 0u8;
    for &byte in data {
        bits |= (byte as u32) << nbits;
        nbits += 8;
        while nbits >= size {
            let code = bits & ((1 << size) - 1);
            bits >>= size;
            nbits -= size;
            if code == clear {
                size = min_code + 1;
                next = end + 1;
                prev = None;
                continue;
            }
            if code == end {
                return Some(out);
            }
            let Some(p) = prev else {
                if code >= clear {
                    return None;
                }
                out.push(code as u8);
                first = code as u8;
                prev = Some(code);
                continue;
            };
            let mut cur = code;
            if code >= next {
                if code > next {
                    return None;
                }
                stack.push(first);
                cur = p;
            }
            while cur >= clear {
                if cur as usize >= 4096 || stack.len() > 4096 {
                    return None;
                }
                stack.push(suffix[cur as usize]);
                cur = prefix[cur as usize] as u32;
            }
            first = cur as u8;
            stack.push(first);
            while let Some(b) = stack.pop() {
                out.push(b);
            }
            if next < 4096 {
                prefix[next as usize] = p as u16;
                suffix[next as usize] = first;
                next += 1;
                if next == (1 << size) && size < 12 {
                    size += 1;
                }
            }
            prev = Some(code);
            if out.len() >= expected {
                return Some(out);
            }
        }
    }
    Some(out)
}
