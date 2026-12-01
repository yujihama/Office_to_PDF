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
pub mod script;
pub mod text;
pub mod xlsx;
pub mod zip;

use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use fonts::{FontCtx, FontSystem};
use ir::Page;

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
}

impl Default for Options {
    fn default() -> Self {
        Options { compress_level: 3, sheet_gridlines: None, sheet_fit_width: false, max_pages: 0, max_part_size: 1 << 30, language: None }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Stats {
    pub format: Format,
    pub pages: usize,
    pub pdf_bytes: u64,
}

/// Signature shared by the three format parsers: read the package, emit pages one at a time.
pub type EmitFn<'a> = dyn FnMut(&mut FontCtx, Page) + 'a;

/// Lets parsers find out that enough pages were produced (`Options::max_pages`).
pub struct ParseCtl {
    pub max_pages: usize,
    pub emitted: std::cell::Cell<usize>,
}

impl ParseCtl {
    /// Parsers may poll this to stop early.
    pub fn done(&self) -> bool {
        self.max_pages != 0 && self.emitted.get() >= self.max_pages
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

    fn convert_inner<W: Write>(&self, data: &[u8], name_hint: Option<&str>, out: W) -> Result<Stats, Error> {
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
        let counter = CountingWriter { inner: out, n: 0 };
        let mut pdf = pdf::PdfWriter::new(counter, pdf::PdfOptions { compress_level: self.options.compress_level, title });
        let max_pages = self.options.max_pages;
        let ctl = ParseCtl { max_pages, emitted: std::cell::Cell::new(0) };
        {
            let mut emit = |ctx: &mut FontCtx, page: Page| {
                if !ctl.done() {
                    pdf.add_page(&page, ctx);
                    ctl.emitted.set(ctl.emitted.get() + 1);
                }
            };
            match format {
                Format::Docx => docx::convert(&zip, &mut ctx, &self.options, &ctl, &mut emit)?,
                Format::Xlsx => xlsx::convert(&zip, &mut ctx, &self.options, &ctl, &mut emit)?,
                Format::Pptx => pptx::convert(&zip, &mut ctx, &self.options, &ctl, &mut emit)?,
            }
        }
        let pages = pdf.page_count().max(1);
        let counter = pdf.finish()?;
        Ok(Stats { format, pages, pdf_bytes: counter.n })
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
