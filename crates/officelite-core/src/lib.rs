//! officelite-core: convert Office Open XML documents (`.docx`, `.xlsx`, `.pptx`) to PDF
//! without LibreOffice.
//!
//! The pipeline is deliberately short:
//!
//! ```text
//! bytes -> zip (inflate on demand) -> format parser -> ir::Page stream -> pdf::PdfWriter
//! ```
//!
//! Everything runs in-process on the calling thread, nothing touches the disk except the
//! system fonts, and all dependencies are MIT / Apache-2.0 licensed.

pub mod chart;
pub mod docx;
pub mod flate;
pub mod fonts;
pub mod formula;
pub mod image;
pub mod ir;
pub mod numfmt;
pub mod ooxml;
pub mod pdf;
pub mod pptx;
pub mod raster;
pub mod script;
pub mod sheet_rules;
pub mod text;
pub mod xlsx;
pub mod zip;

use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use fonts::{FontCtx, FontSystem};
use ir::Page;

static CLOCK_OVERRIDE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Set the current time (seconds since 1970) used for date fields, e.g. a spreadsheet's `&D`
/// header. Needed on platforms without a system clock (WebAssembly in a browser).
pub fn set_clock(unix_secs: u64) {
    CLOCK_OVERRIDE.store(unix_secs, std::sync::atomic::Ordering::Relaxed);
}

/// Current time in seconds since 1970 (the override from [`set_clock`] if one was set).
pub fn now_unix_secs() -> u64 {
    let o = CLOCK_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed);
    if o != 0 {
        return o;
    }
    #[cfg(target_family = "wasm")]
    {
        0
    }
    #[cfg(not(target_family = "wasm"))]
    {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
    }
}

#[derive(Debug)]
pub enum Error {
    /// The input is not an OOXML package at all (wrong file type, legacy binary format, encrypted...).
    NotOffice(String),
    /// A ZIP package, but not a Word / Excel / PowerPoint document.
    Unsupported(String),
    /// The document is damaged in a way that prevents conversion.
    Malformed(String),
    Io(std::io::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::NotOffice(m) => write!(f, "not an Office Open XML file: {}", m),
            Error::Unsupported(m) => write!(f, "unsupported document: {}", m),
            Error::Malformed(m) => write!(f, "malformed document: {}", m),
            Error::Io(e) => write!(f, "I/O error: {}", e),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Format {
    Docx,
    Xlsx,
    Pptx,
}

impl Format {
    pub fn as_str(self) -> &'static str {
        match self {
            Format::Docx => "docx",
            Format::Xlsx => "xlsx",
            Format::Pptx => "pptx",
        }
    }

    /// Guess from a file name extension.
    pub fn from_name(name: &str) -> Option<Format> {
        let low = name.to_ascii_lowercase();
        let ext = low.rsplit('.').next()?;
        match ext {
            "docx" | "docm" | "dotx" | "dotm" => Some(Format::Docx),
            "xlsx" | "xlsm" | "xltx" | "xltm" => Some(Format::Xlsx),
            "pptx" | "pptm" | "potx" | "potm" | "ppsx" | "ppsm" => Some(Format::Pptx),
            _ => None,
        }
    }
}

/// Conversion settings. `Default` mirrors what Office / LibreOffice would print.
#[derive(Clone, Debug)]
pub struct Options {
    /// Deflate level 0..=9 for PDF streams. Lower = less CPU, larger files. Default 3.
    pub compress_level: u8,
    /// Spreadsheets: `Some(true/false)` forces cell gridlines on/off; `None` follows the sheet's print setting.
    pub sheet_gridlines: Option<bool>,
    /// Spreadsheets: shrink sheets that are wider than the page so all columns fit on one page width
    /// (ignored when the sheet defines its own scaling).
    pub sheet_fit_width: bool,
    /// Stop after this many pages (0 = unlimited). Useful for previews.
    pub max_pages: usize,
    /// Largest accepted size of a single unpacked part in bytes (zip-bomb guard).
    pub max_part_size: u64,
    /// Language used to choose glyph styles for Chinese characters shared by Chinese, Japanese and
    /// Korean (BCP-47 tag such as `ja`, `zh-CN`, `zh-TW`, `ko`). `None` = detect from the document.
    pub language: Option<String>,
    /// Spreadsheets: how sheets are laid out on pages (default: the workbook's print settings).
    pub sheet_layout: SheetLayout,
    /// Spreadsheets, automatic layout: smallest acceptable size (points) of the sheet's typical text
    /// after shrinking. Default 7 pt (about 15 pixels at 150 dpi).
    pub sheet_min_font: f32,
    /// Largest page side in points for page sizes derived from content (`SheetLayout::Content`).
    /// Default 14400 (200 inches, the PDF viewer limit); image output lowers it so no image side
    /// exceeds about 16000 pixels.
    pub max_page_side: f32,
    /// Spreadsheets: settings for particular sheets (layout, range, repeated headings, ...), see
    /// [`sheet_rules`]. Matching rules override the options above for that sheet.
    pub sheet_rules: Vec<sheet_rules::SheetRule>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            compress_level: 3,
            sheet_gridlines: None,
            sheet_fit_width: false,
            max_pages: 0,
            max_part_size: 1 << 30,
            language: None,
            sheet_layout: SheetLayout::Print,
            sheet_min_font: 7.0,
            max_page_side: 14400.0,
            sheet_rules: Vec::new(),
        }
    }
}

/// Page layout of spreadsheets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SheetLayout {
    /// Follow the workbook's print settings (paper, scaling, print areas, page breaks).
    #[default]
    Print,
    /// One page when the sheet stays readable at that size, otherwise readable pages split at
    /// natural boundaries (blank rows, table ends, headings, gaps between shapes). Paper (A4, or A3
    /// when needed) and orientation are chosen automatically.
    Auto,
    /// Always one page: the whole sheet shrunk onto A4 (best orientation).
    OnePage,
    /// One page exactly as large as the sheet's content, not shrunk (large PDF page / image).
    Content,
    /// Long table: every column on the page width, split by rows only, heading rows repeated.
    Rows,
    /// Wide table (schedules, calendars): every row on the page height, split by columns only,
    /// leading key columns repeated.
    Columns,
    /// Diagram: one page when readable, otherwise readable tiles that overlap a little, cut in the
    /// gaps between shapes, with no repeated headings.
    Flow,
}

impl SheetLayout {
    pub fn parse(s: &str) -> Option<SheetLayout> {
        match s.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "print" | "default" => Some(SheetLayout::Print),
            "auto" => Some(SheetLayout::Auto),
            "one-page" | "onepage" | "fit" => Some(SheetLayout::OnePage),
            "content" | "full" => Some(SheetLayout::Content),
            "rows" | "tall" | "long" | "vertical" => Some(SheetLayout::Rows),
            "columns" | "cols" | "wide" | "horizontal" => Some(SheetLayout::Columns),
            "flow" | "diagram" | "flowchart" => Some(SheetLayout::Flow),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SheetLayout::Print => "print",
            SheetLayout::Auto => "auto",
            SheetLayout::OnePage => "one-page",
            SheetLayout::Content => "content",
            SheetLayout::Rows => "rows",
            SheetLayout::Columns => "columns",
            SheetLayout::Flow => "flow",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Stats {
    pub format: Format,
    pub pages: usize,
    /// Total bytes written (the PDF, or all page images together).
    pub pdf_bytes: u64,
}

/// Signature shared by the three format parsers: read the package, emit pages one at a time.
pub type EmitFn<'a> = dyn FnMut(&mut FontCtx, Page) + 'a;

/// Lets parsers find out that enough pages were produced (`Options::max_pages`).
pub struct ParseCtl {
    pub max_pages: usize,
    pub emitted: std::cell::Cell<usize>,
    /// Set when the page consumer failed (e.g. a write error): parsers should stop.
    pub abort: std::cell::Cell<bool>,
}

impl ParseCtl {
    /// Parsers may poll this to stop early.
    pub fn done(&self) -> bool {
        self.abort.get() || (self.max_pages != 0 && self.emitted.get() >= self.max_pages)
    }
}

/// Detect the document type from the package contents (file names lie more often than content).
pub fn detect_format(zip: &zip::Zip, name_hint: Option<&str>) -> Result<Format, Error> {
    if zip.contains("word/document.xml") {
        return Ok(Format::Docx);
    }
    if zip.contains("xl/workbook.xml") {
        return Ok(Format::Xlsx);
    }
    if zip.contains("ppt/presentation.xml") {
        return Ok(Format::Pptx);
    }
    // Non-standard part names: consult the root relationships.
    let rels = ooxml::Rels::load(zip, "");
    if let Some(target) = rels.first_of_type("/officeDocument") {
        if target.starts_with("word/") {
            return Ok(Format::Docx);
        }
        if target.starts_with("xl/") {
            return Ok(Format::Xlsx);
        }
        if target.starts_with("ppt/") {
            return Ok(Format::Pptx);
        }
    }
    if let Some(f) = name_hint.and_then(Format::from_name) {
        return Ok(f);
    }
    Err(Error::Unsupported("the archive contains no Word, Excel or PowerPoint document".into()))
}

/// Language for Han characters: explicit language settings of the document first, then the text itself.
pub fn detect_cjk_lang(zip: &zip::Zip, format: Format) -> script::CjkLang {
    use script::CjkLang;
    // 1. Text sample: kana means Japanese and hangul Korean, whatever the settings say.
    let sample_parts: Vec<String> = match format {
        Format::Docx => vec!["word/document.xml".into()],
        Format::Xlsx => vec!["xl/sharedStrings.xml".into()],
        Format::Pptx => {
            let mut v: Vec<String> = zip.names().filter(|n| n.starts_with("ppt/slides/slide") && n.ends_with(".xml")).map(|s| s.to_string()).collect();
            v.sort();
            v.truncate(5);
            v
        }
    };
    let mut text = String::new();
    for part in &sample_parts {
        if zip.size_of(part).unwrap_or(u64::MAX) > 8 << 20 {
            continue;
        }
        if let Some(t) = zip.read_text(part) {
            text.push_str(&t);
        }
        if text.len() > 2 << 20 {
            break;
        }
    }
    let sniffed = CjkLang::sniff(&text);
    if matches!(sniffed, Some(CjkLang::Ja) | Some(CjkLang::Ko)) {
        return sniffed.unwrap();
    }
    // 2. Explicit East Asian language of the document defaults.
    let explicit = match format {
        Format::Docx => zip.read_text("word/styles.xml").and_then(|t| attr_value_after(&t, "w:eastAsia=\"")),
        Format::Pptx => zip.read_text("ppt/presentation.xml").and_then(|t| attr_value_after(&t, "altLang=\"").or_else(|| attr_value_after(&t, " lang=\""))),
        Format::Xlsx => None,
    }
    .and_then(|tag| CjkLang::from_tag(&tag));
    // Han-only text: Chinese unless the document says otherwise.
    match (explicit, sniffed) {
        (Some(e), Some(s)) if e == CjkLang::Ja || e == CjkLang::Ko => {
            let _ = s;
            e
        }
        (_, Some(s)) => s,
        (Some(e), None) => e,
        (None, None) => CjkLang::Ja,
    }
}

/// Value of the first attribute starting with `prefix` (e.g. `w:eastAsia="`) whose value is a CJK language tag.
fn attr_value_after(xml: &str, prefix: &str) -> Option<String> {
    let mut rest = xml;
    while let Some(i) = rest.find(prefix) {
        rest = &rest[i + prefix.len()..];
        let end = rest.find('"')?;
        let v = &rest[..end];
        if script::CjkLang::from_tag(v).is_some() {
            return Some(v.to_string());
        }
    }
    None
}

/// Reusable, thread-safe converter. Create one and share it (`&Converter` is `Sync`).
pub struct Converter {
    fonts: Arc<FontSystem>,
    pub options: Options,
}

impl Default for Converter {
    fn default() -> Self {
        Converter::new(Options::default())
    }
}

impl Converter {
    /// Converter using the system fonts (scanned once per process).
    pub fn new(options: Options) -> Converter {
        Converter { fonts: FontSystem::global(), options }
    }

    pub fn with_fonts(fonts: Arc<FontSystem>, options: Options) -> Converter {
        Converter { fonts, options }
    }

    pub fn fonts(&self) -> &Arc<FontSystem> {
        &self.fonts
    }

    /// Convert an in-memory document, streaming the PDF into `out`.
    pub fn convert<W: Write>(&self, data: &[u8], name_hint: Option<&str>, out: W) -> Result<Stats, Error> {
        // A broken document must never take the host process down.
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.convert_inner(data, name_hint, out))) {
            Ok(r) => r,
            Err(p) => {
                let msg = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "unknown".into());
                Err(Error::Malformed(format!("internal error while converting ({})", msg)))
            }
        }
    }

    /// Open the package and set up fonts: (zip, format, font context, document title).
    fn prepare<'d>(&self, data: &'d [u8], name_hint: Option<&str>) -> Result<(zip::Zip<'d>, Format, FontCtx, Option<String>), Error> {
        if data.starts_with(&[0xD0, 0xCF, 0x11, 0xE0]) {
            return Err(Error::NotOffice("legacy binary (.doc/.xls/.ppt) or password-protected file".into()));
        }
        let zip = zip::Zip::open_with_limits(data, self.options.max_part_size, self.options.max_part_size.saturating_mul(4))?;
        let format = detect_format(&zip, name_hint)?;
        let title = zip.read_text("docProps/core.xml").and_then(|t| {
            let doc = ooxml::parse_xml(&t)?;
            let n = ooxml::descendant(doc.root_element(), "title")?;
            n.text().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
        });
        let mut ctx = FontCtx::new(self.fonts.clone());
        let lang = self.options.language.as_deref().and_then(script::CjkLang::from_tag).unwrap_or_else(|| detect_cjk_lang(&zip, format));
        ctx.set_cjk_lang(lang);
        Ok((zip, format, ctx, title))
    }

    /// Run the format parser, handing every page to `sink`. Returns the number of pages delivered.
    fn parse(&self, zip: &zip::Zip, format: Format, ctx: &mut FontCtx, sink: &mut dyn FnMut(&mut FontCtx, Page) -> Result<(), Error>) -> Result<usize, Error> {
        let ctl = ParseCtl { max_pages: self.options.max_pages, emitted: std::cell::Cell::new(0), abort: std::cell::Cell::new(false) };
        let mut failure: Option<Error> = None;
        {
            let mut emit = |ctx: &mut FontCtx, page: Page| {
                if ctl.done() {
                    return;
                }
                match sink(ctx, page) {
                    Ok(()) => ctl.emitted.set(ctl.emitted.get() + 1),
                    Err(e) => {
                        failure = Some(e);
                        ctl.abort.set(true);
                    }
                }
            };
            match format {
                Format::Docx => docx::convert(zip, ctx, &self.options, &ctl, &mut emit)?,
                Format::Xlsx => xlsx::convert(zip, ctx, &self.options, &ctl, &mut emit)?,
                Format::Pptx => pptx::convert(zip, ctx, &self.options, &ctl, &mut emit)?,
            }
        }
        if let Some(e) = failure {
            return Err(e);
        }
        Ok(ctl.emitted.get())
    }

    fn convert_inner<W: Write>(&self, data: &[u8], name_hint: Option<&str>, out: W) -> Result<Stats, Error> {
        let (zip, format, mut ctx, title) = self.prepare(data, name_hint)?;
        let counter = CountingWriter { inner: out, n: 0 };
        let mut pdf = pdf::PdfWriter::new(counter, pdf::PdfOptions { compress_level: self.options.compress_level, title });
        self.parse(&zip, format, &mut ctx, &mut |ctx, page| {
            pdf.add_page(&page, ctx);
            Ok(())
        })?;
        let pages = pdf.page_count().max(1);
        let counter = pdf.finish()?;
        Ok(Stats { format, pages, pdf_bytes: counter.n })
    }

    /// How each sheet of a spreadsheet would be laid out with the current options, without
    /// rendering: sheet names, the pattern used (`rows`, `columns`, `grid`, `flow`, ...), repeated
    /// headings and the cell range of every output page. Useful to show a sheet list in a UI, to
    /// write per-sheet rules, or to tell an AI which cells each page image shows.
    /// Word and PowerPoint documents return an empty list. Pass the image options when the pages
    /// will be images (very large pages are cut smaller for images).
    pub fn describe_sheets(&self, data: &[u8], name_hint: Option<&str>, image: Option<&raster::ImageOptions>) -> Result<Vec<sheet_rules::SheetReport>, Error> {
        if let Some(img) = image {
            let side = 16000.0 * 72.0 / img.dpi.max(1.0);
            if side < self.options.max_page_side {
                let mut options = self.options.clone();
                options.max_page_side = side;
                return Converter { fonts: self.fonts.clone(), options }.describe_sheets(data, name_hint, None);
            }
        }
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let (zip, format, mut ctx, _) = self.prepare(data, name_hint)?;
            match format {
                Format::Xlsx => xlsx::describe(&zip, &mut ctx, &self.options),
                _ => Ok(Vec::new()),
            }
        })) {
            Ok(r) => r,
            Err(_) => Err(Error::Malformed("internal error while reading the workbook".into())),
        }
    }

    /// Convert a document to one image per page. `on_page(index, encoded_image)` receives the pages
    /// in order as soon as each one is rendered (index starts at 0). A document without content
    /// yields one blank page, as with PDF output.
    pub fn convert_to_images(&self, data: &[u8], name_hint: Option<&str>, img: &raster::ImageOptions, on_page: &mut dyn FnMut(usize, Vec<u8>) -> Result<(), Error>) -> Result<Stats, Error> {
        // Pages sized from content must not turn into images too large to open (~16000 px a side).
        let side = 16000.0 * 72.0 / img.dpi.max(1.0);
        if side < self.options.max_page_side {
            let mut options = self.options.clone();
            options.max_page_side = side;
            return Converter { fonts: self.fonts.clone(), options }.convert_to_images(data, name_hint, img, on_page);
        }
        let threads = match img.threads {
            0 => std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1),
            n => n,
        }
        .clamp(1, 16);
        let run = || -> Result<Stats, Error> {
            let (zip, format, mut ctx, _) = self.prepare(data, name_hint)?;
            let mut ras = raster::Rasterizer::new();
            if threads <= 1 {
                // Draw and encode on this thread.
                let mut index = 0usize;
                let mut bytes = 0u64;
                let mut render = |ctx: &mut FontCtx, page: &Page, index: &mut usize, bytes: &mut u64| -> Result<(), Error> {
                    let enc = ras.render(page, ctx, img.dpi, img.max_pixels).encode(img);
                    *bytes += enc.len() as u64;
                    on_page(*index, enc)?;
                    *index += 1;
                    Ok(())
                };
                self.parse(&zip, format, &mut ctx, &mut |ctx, page| render(ctx, &page, &mut index, &mut bytes))?;
                if index == 0 {
                    render(&mut ctx, &Page::new(ir::A4_W, ir::A4_H), &mut index, &mut bytes)?;
                }
                return Ok(Stats { format, pages: index, pdf_bytes: bytes });
            }
            // Pipeline: this thread parses and draws; encoder threads compress (the most expensive
            // step); finished pages are handed to `on_page` strictly in order.
            use std::collections::BTreeMap;
            use std::sync::mpsc;
            let (job_tx, job_rx) = mpsc::sync_channel::<(usize, raster::RgbImage)>(threads);
            let job_rx = std::sync::Mutex::new(job_rx);
            let (done_tx, done_rx) = mpsc::channel::<(usize, Vec<u8>)>();
            std::thread::scope(|scope| -> Result<Stats, Error> {
                for _ in 0..threads {
                    let done_tx = done_tx.clone();
                    let job_rx = &job_rx;
                    scope.spawn(move || loop {
                        let job = match job_rx.lock() {
                            Ok(rx) => rx.recv(),
                            Err(_) => break,
                        };
                        let Ok((i, pixels)) = job else { break };
                        if done_tx.send((i, pixels.encode(img))).is_err() {
                            break;
                        }
                    });
                }
                drop(done_tx);
                let mut pending: BTreeMap<usize, Vec<u8>> = BTreeMap::new();
                let mut next = 0usize;
                let mut bytes = 0u64;
                let mut sent = 0usize;
                let mut deliver = |pending: &mut BTreeMap<usize, Vec<u8>>, next: &mut usize, bytes: &mut u64| -> Result<(), Error> {
                    while let Some(enc) = pending.remove(next) {
                        *bytes += enc.len() as u64;
                        on_page(*next, enc)?;
                        *next += 1;
                    }
                    Ok(())
                };
                let mut result: Result<(), Error> = Ok(());
                {
                    let mut submit = |ctx: &mut FontCtx, page: &Page| -> Result<(), Error> {
                        let pixels = ras.render(page, ctx, img.dpi, img.max_pixels);
                        if job_tx.send((sent, pixels)).is_err() {
                            return Err(Error::Malformed("image encoder stopped".into()));
                        }
                        sent += 1;
                        // Hand over whatever is finished so memory stays bounded.
                        while let Ok((i, enc)) = done_rx.try_recv() {
                            pending.insert(i, enc);
                        }
                        deliver(&mut pending, &mut next, &mut bytes)
                    };
                    match self.parse(&zip, format, &mut ctx, &mut |ctx, page| submit(ctx, &page)) {
                        Ok(0) => result = submit(&mut ctx, &Page::new(ir::A4_W, ir::A4_H)),
                        Ok(_) => {}
                        Err(e) => result = Err(e),
                    }
                }
                drop(job_tx);
                for (i, enc) in done_rx.iter() {
                    pending.insert(i, enc);
                    if result.is_ok() {
                        result = deliver(&mut pending, &mut next, &mut bytes);
                    }
                }
                result?;
                Ok(Stats { format, pages: next, pdf_bytes: bytes })
            })
        };
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)) {
            Ok(r) => r,
            Err(p) => {
                let msg = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "unknown".into());
                Err(Error::Malformed(format!("internal error while converting ({})", msg)))
            }
        }
    }

    /// Convert a file to page images named `<base>-1.<ext>`, `<base>-2.<ext>`, ... (`base` is a path
    /// without extension). Each file appears atomically; on failure the pages written so far are removed.
    pub fn convert_file_to_images(&self, input: &Path, base: &Path, img: &raster::ImageOptions) -> Result<(Stats, Vec<std::path::PathBuf>), Error> {
        let file = std::fs::File::open(input)?;
        // SAFETY: read-only mapping; the usual caveat (another process truncating the file) applies.
        let map = unsafe { memmap2::Mmap::map(&file) }?;
        if let Some(parent) = base.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let name = input.file_name().and_then(|n| n.to_str());
        let stem = base.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "page".into());
        let mut written: Vec<std::path::PathBuf> = Vec::new();
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let result = self.convert_to_images(&map, name, img, &mut |i, bytes| {
            let path = base.with_file_name(format!("{}-{}.{}", stem, i + 1, img.format.extension()));
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let tmp = path.with_extension(format!("{}.tmp{}-{}", img.format.extension(), std::process::id(), seq));
            std::fs::write(&tmp, &bytes)?;
            std::fs::rename(&tmp, &path)?;
            written.push(path);
            Ok(())
        });
        match result {
            Ok(stats) => Ok((stats, written)),
            Err(e) => {
                for p in &written {
                    let _ = std::fs::remove_file(p);
                }
                Err(e)
            }
        }
    }

    /// Convert an in-memory document to PDF bytes.
    pub fn convert_to_vec(&self, data: &[u8], name_hint: Option<&str>) -> Result<(Vec<u8>, Stats), Error> {
        let mut out = Vec::with_capacity(data.len() / 2 + 4096);
        let stats = self.convert(data, name_hint, &mut out)?;
        Ok((out, stats))
    }

    /// Convert a file on disk. The output is written to a temporary sibling and renamed into place,
    /// so readers never observe a half-written PDF.
    pub fn convert_file(&self, input: &Path, output: &Path) -> Result<Stats, Error> {
        let file = std::fs::File::open(input)?;
        // SAFETY: read-only mapping; the usual caveat (another process truncating the file) applies.
        let map = unsafe { memmap2::Mmap::map(&file) }?;
        if let Some(parent) = output.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        // Unique per call: several threads may write the same output name at the same time.
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = output.with_extension(format!("pdf.tmp{}-{}", std::process::id(), seq));
        let name = input.file_name().and_then(|n| n.to_str());
        let result = (|| -> Result<Stats, Error> {
            let out = std::fs::File::create(&tmp)?;
            let stats = self.convert(&map, name, out)?;
            std::fs::rename(&tmp, output)?;
            Ok(stats)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }
}

struct CountingWriter<W: Write> {
    inner: W,
    n: u64,
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.n += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}
