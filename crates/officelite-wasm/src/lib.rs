//! WebAssembly entry points for running the converter in a browser.
//!
//! The interface is a plain C ABI so no JavaScript glue generator is needed:
//!
//! 1. `ol_alloc(len)` -> pointer; copy bytes into memory; `ol_add_font(ptr, len)` hands a font
//!    over (ownership moves to the module). Repeat per font, then `ol_init_fonts()`.
//! 2. Copy the document the same way and call `ol_convert(...)`; it returns 0 on success.
//! 3. Read the results with `ol_out_count`, `ol_out_ptr(i)`, `ol_out_len(i)` (one PDF, or one
//!    image per page) and the JSON summary or error message with `ol_info_ptr` / `ol_info_len`.
//! 4. `ol_free(ptr, len)` releases a buffer obtained from `ol_alloc` that was not handed over.
//!
//! Spreadsheets: `ol_set_sheet_layout` picks the layout, `ol_set_sheet_rules` sets per-sheet
//! rules and `ol_describe` reports sheet names, patterns and the cell range of every page.

use std::sync::{Arc, Mutex};

use officelite_core::fonts::FontSystem;
use officelite_core::raster::{ImageFormat, ImageOptions};
use officelite_core::sheet_rules::{reports_to_json, SheetRule};
use officelite_core::{Converter, Options, SheetLayout};

static FONTS: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
static SYSTEM: Mutex<Option<Arc<FontSystem>>> = Mutex::new(None);
static OUT: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
static INFO: Mutex<String> = Mutex::new(String::new());
/// Spreadsheet layout for the following conversions: (mode, smallest typical text size in points).
static SHEET: Mutex<(u32, f32)> = Mutex::new((0, 7.0));

/// Per-sheet rules for the following conversions.
static RULES: Mutex<Vec<SheetRule>> = Mutex::new(Vec::new());

/// Spreadsheet page layout for later `ol_convert` calls: 0 = print settings (default), 1 = auto
/// (one readable page, else readable pages split at natural boundaries), 2 = always one page,
/// 3 = one page as large as the content, 4 = long table (split by rows), 5 = wide table (split by
/// columns), 6 = diagram (overlapping tiles). `min_font` = smallest typical text size (points).
#[no_mangle]
pub extern "C" fn ol_set_sheet_layout(mode: u32, min_font: f32) {
    *SHEET.lock().unwrap() = (mode.min(6), if min_font.is_finite() { min_font.clamp(1.0, 72.0) } else { 7.0 });
}

/// Per-sheet rules as UTF-8 text, one rule per line (`Sheet1:layout=rows,repeat-rows=1:2`).
/// Returns 0 when all rules are valid (they replace the previous ones), 1 otherwise with the
/// reason in `ol_info_*` (the previous rules stay). The caller keeps ownership of the text.
///
/// # Safety
/// `text` must point to `len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn ol_set_sheet_rules(text: *const u8, len: usize) -> u32 {
    let text = String::from_utf8_lossy(std::slice::from_raw_parts(text, len));
    match SheetRule::parse_lines(&text) {
        Ok(r) => {
            *RULES.lock().unwrap() = r;
            0
        }
        Err(e) => {
            *INFO.lock().unwrap() = format!("{{\"error\":\"{}\"}}", json_escape(&e));
            1
        }
    }
}

fn options(max_pages: u32, lang: u32) -> Options {
    let language = match lang {
        1 => Some("ja".to_string()),
        2 => Some("zh-CN".to_string()),
        3 => Some("zh-TW".to_string()),
        4 => Some("ko".to_string()),
        _ => None,
    };
    let (sheet_mode, min_font) = *SHEET.lock().unwrap();
    let sheet_layout = match sheet_mode {
        1 => SheetLayout::Auto,
        2 => SheetLayout::OnePage,
        3 => SheetLayout::Content,
        4 => SheetLayout::Rows,
        5 => SheetLayout::Columns,
        6 => SheetLayout::Flow,
        _ => SheetLayout::Print,
    };
    let sheet_rules = RULES.lock().unwrap().clone();
    Options { max_pages: max_pages as usize, language, sheet_layout, sheet_min_font: min_font, sheet_rules, ..Options::default() }
}

fn image_options(format: u32, dpi: f32, quality: u32) -> ImageOptions {
    ImageOptions {
        format: if format == 2 { ImageFormat::Jpeg } else { ImageFormat::Png },
        dpi: dpi.clamp(10.0, 600.0),
        jpeg_quality: quality.clamp(1, 100) as u8,
        // No threads in a plain WebAssembly module.
        threads: 1,
        ..ImageOptions::default()
    }
}

#[no_mangle]
pub extern "C" fn ol_alloc(len: usize) -> *mut u8 {
    let mut v: Vec<u8> = Vec::with_capacity(len.max(1));
    let p = v.as_mut_ptr();
    std::mem::forget(v);
    p
}

/// # Safety
/// `ptr` / `len` must come from `ol_alloc(len)` and not have been handed over.
#[no_mangle]
pub unsafe extern "C" fn ol_free(ptr: *mut u8, len: usize) {
    drop(Vec::from_raw_parts(ptr, 0, len.max(1)));
}

/// Hand a font file (TrueType / OpenType / collection) to the module. Takes ownership.
///
/// # Safety
/// `ptr` / `len` must come from `ol_alloc(len)` and be fully written.
#[no_mangle]
pub unsafe extern "C" fn ol_add_font(ptr: *mut u8, len: usize) {
    let v = Vec::from_raw_parts(ptr, len, len.max(1));
    FONTS.lock().unwrap().push(v);
}

/// Build the font index from the fonts added so far. Returns the number of usable font faces.
#[no_mangle]
pub extern "C" fn ol_init_fonts() -> u32 {
    let fonts = std::mem::take(&mut *FONTS.lock().unwrap());
    let sys = FontSystem::from_memory(fonts);
    let n = sys.face_count() as u32;
    *SYSTEM.lock().unwrap() = Some(Arc::new(sys));
    n
}

fn json_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    for ch in s.chars() {
        match ch {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o
}

/// Describe how each sheet of a workbook is laid out with the current settings, without
/// converting: `ol_info_*` receives `{"sheets":[{"index","name","hidden","layout","pattern",
/// "repeat_rows","repeat_cols","pages":[{"page","range"}]}]}` (empty for Word / PowerPoint).
/// `format` / `dpi` as for `ol_convert` (image pages may be cut smaller). Returns 0 or 1 (error).
///
/// # Safety
/// `data`/`name` must point to `data_len`/`name_len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn ol_describe(data: *const u8, data_len: usize, name: *const u8, name_len: usize, format: u32, dpi: f32) -> u32 {
    let data = std::slice::from_raw_parts(data, data_len);
    let name = std::str::from_utf8(std::slice::from_raw_parts(name, name_len)).ok().filter(|s| !s.is_empty());
    let sys = SYSTEM.lock().unwrap().clone().unwrap_or_else(|| Arc::new(FontSystem::from_memory(Vec::new())));
    let conv = Converter::with_fonts(sys, options(0, 0));
    let img = (format != 0).then(|| image_options(format, dpi, 90));
    let mut info = INFO.lock().unwrap();
    match conv.describe_sheets(data, name, img.as_ref()) {
        Ok(r) => {
            *info = format!("{{\"sheets\":{}}}", reports_to_json(&r));
            0
        }
        Err(e) => {
            *info = format!("{{\"error\":\"{}\"}}", json_escape(&e.to_string()));
            1
        }
    }
}

/// Convert a document.
/// `format`: 0 = PDF, 1 = PNG, 2 = JPEG. `lang`: 0 = detect, 1 = ja, 2 = zh-CN, 3 = zh-TW, 4 = ko.
/// `now_secs`: current time for date fields. Returns 0 on success, 1 on error (see `ol_info_*`).
///
/// # Safety
/// `data`/`name` must point to `data_len`/`name_len` readable bytes.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn ol_convert(data: *const u8, data_len: usize, name: *const u8, name_len: usize, format: u32, dpi: f32, quality: u32, max_pages: u32, lang: u32, now_secs: f64) -> u32 {
    let data = std::slice::from_raw_parts(data, data_len);
    let name = std::str::from_utf8(std::slice::from_raw_parts(name, name_len)).ok().filter(|s| !s.is_empty());
    officelite_core::set_clock(now_secs.max(0.0) as u64);
    let sys = SYSTEM.lock().unwrap().clone().unwrap_or_else(|| Arc::new(FontSystem::from_memory(Vec::new())));
    let opts = options(max_pages, lang);
    let conv = Converter::with_fonts(sys, opts);
    let mut out = OUT.lock().unwrap();
    out.clear();
    let result = match format {
        0 => conv.convert_to_vec(data, name).map(|(pdf, stats)| {
            out.push(pdf);
            stats
        }),
        _ => {
            let img = image_options(format, dpi, quality);
            conv.convert_to_images(data, name, &img, &mut |_, bytes| {
                out.push(bytes);
                Ok(())
            })
        }
    };
    let mut info = INFO.lock().unwrap();
    match result {
        Ok(s) => {
            *info = format!("{{\"format\":\"{}\",\"pages\":{},\"bytes\":{}}}", s.format.as_str(), s.pages, s.pdf_bytes);
            0
        }
        Err(e) => {
            out.clear();
            *info = format!("{{\"error\":\"{}\"}}", json_escape(&e.to_string()));
            1
        }
    }
}

#[no_mangle]
pub extern "C" fn ol_out_count() -> u32 {
    OUT.lock().unwrap().len() as u32
}

#[no_mangle]
pub extern "C" fn ol_out_ptr(i: u32) -> *const u8 {
    OUT.lock().unwrap().get(i as usize).map(|v| v.as_ptr()).unwrap_or(std::ptr::null())
}

#[no_mangle]
pub extern "C" fn ol_out_len(i: u32) -> usize {
    OUT.lock().unwrap().get(i as usize).map(|v| v.len()).unwrap_or(0)
}

#[no_mangle]
pub extern "C" fn ol_info_ptr() -> *const u8 {
    INFO.lock().unwrap().as_ptr()
}

#[no_mangle]
pub extern "C" fn ol_info_len() -> usize {
    INFO.lock().unwrap().len()
}

/// Release the results of the last conversion.
#[no_mangle]
pub extern "C" fn ol_clear() {
    OUT.lock().unwrap().clear();
}
