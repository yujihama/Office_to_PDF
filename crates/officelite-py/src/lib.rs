//! Python extension module `officelite_pdf._native`.
//!
//! Thin, GIL-releasing wrappers around `officelite-core`. The public Python API lives in
//! the pure-Python package `officelite_pdf`, which adds pools, dataclasses and the CLI.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use officelite_core::fonts::FontSystem;
use officelite_core::raster::{ImageFormat, ImageOptions};
use officelite_core::{Converter, Error, Options};
use pyo3::create_exception;
use pyo3::exceptions::{PyOSError, PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::PyBytes;

create_exception!(_native, UnsupportedOfficeFormatError, PyValueError, "Input is not a supported .docx / .xlsx / .pptx document.");
create_exception!(_native, ConversionError, PyRuntimeError, "The document could not be converted.");

static FONT_SYSTEMS: Mutex<Vec<(Vec<String>, Arc<FontSystem>)>> = Mutex::new(Vec::new());

/// Font system for a set of extra font directories (cached; the scan happens once per distinct set).
fn font_system(font_dirs: &[String]) -> Arc<FontSystem> {
    if font_dirs.is_empty() {
        return FontSystem::global();
    }
    let mut cache = FONT_SYSTEMS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, fs)) = cache.iter().find(|(k, _)| k == font_dirs) {
        return fs.clone();
    }
    let extra: Vec<PathBuf> = font_dirs.iter().map(PathBuf::from).collect();
    let fs = Arc::new(FontSystem::with_extra_dirs(&extra));
    cache.push((font_dirs.to_vec(), fs.clone()));
    fs
}

fn to_py_err(e: Error) -> PyErr {
    match e {
        Error::NotOffice(_) | Error::Unsupported(_) => UnsupportedOfficeFormatError::new_err(e.to_string()),
        Error::Malformed(_) => ConversionError::new_err(e.to_string()),
        Error::Io(io) => PyOSError::new_err(io.to_string()),
    }
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
fn make_options(compress_level: u8, gridlines: Option<bool>, fit_width: bool, max_pages: usize, language: Option<String>, sheet_layout: &str, min_font: f32, sheet_rules: &[String]) -> PyResult<Options> {
    let layout = officelite_core::SheetLayout::parse(sheet_layout)
        .ok_or_else(|| PyValueError::new_err(format!("unknown sheet_layout {:?} (use \"print\", \"auto\", \"one-page\", \"content\", \"rows\", \"columns\" or \"flow\")", sheet_layout)))?;
    let rules = sheet_rules.iter().map(|r| officelite_core::sheet_rules::SheetRule::parse(r)).collect::<Result<Vec<_>, _>>().map_err(PyValueError::new_err)?;
    if !(1.0..=72.0).contains(&min_font) {
        return Err(PyValueError::new_err("sheet_min_font must be between 1 and 72 points"));
    }
    Ok(Options { compress_level: compress_level.min(9), sheet_gridlines: gridlines, sheet_fit_width: fit_width, max_pages, language, sheet_layout: layout, sheet_min_font: min_font, sheet_rules: rules, ..Options::default() })
}

fn image_options(format: &str, dpi: f32, jpeg_quality: u8, threads: usize, compress_level: u8) -> PyResult<ImageOptions> {
    let format = ImageFormat::parse(format).ok_or_else(|| PyValueError::new_err(format!("unknown image format {:?} (use \"png\" or \"jpeg\")", format)))?;
    if !(1.0..=2400.0).contains(&dpi) {
        return Err(PyValueError::new_err("dpi must be between 1 and 2400"));
    }
    Ok(ImageOptions { format, dpi, jpeg_quality: jpeg_quality.clamp(1, 100), threads, compress_level: compress_level.min(9), ..ImageOptions::default() })
}

#[pymodule]
mod _native {
    use super::*;

    #[pymodule_export]
    use super::ConversionError;
    #[pymodule_export]
    use super::UnsupportedOfficeFormatError;

    /// Convert document bytes to PDF bytes. Returns `(pdf_bytes, format, pages)`.
    /// The GIL is released for the whole conversion.
    #[pyfunction]
    #[pyo3(signature = (data, name_hint=None, compress_level=3, gridlines=None, fit_width=false, max_pages=0, font_dirs=Vec::new(), language=None, sheet_layout="print", min_font=7.0, sheet_rules=Vec::new()))]
    #[allow(clippy::too_many_arguments)]
    fn convert_bytes<'py>(
        py: Python<'py>,
        data: &[u8],
        name_hint: Option<&str>,
        compress_level: u8,
        gridlines: Option<bool>,
        fit_width: bool,
        max_pages: usize,
        font_dirs: Vec<String>,
        language: Option<String>,
        sheet_layout: &str,
        min_font: f32,
        sheet_rules: Vec<String>,
    ) -> PyResult<(Bound<'py, PyBytes>, &'static str, usize)> {
        let opts = make_options(compress_level, gridlines, fit_width, max_pages, language, sheet_layout, min_font, &sheet_rules)?;
        let result = py.detach(|| {
            let conv = Converter::with_fonts(font_system(&font_dirs), opts);
            conv.convert_to_vec(data, name_hint)
        });
        let (pdf, stats) = result.map_err(to_py_err)?;
        Ok((PyBytes::new(py, &pdf), stats.format.as_str(), stats.pages))
    }

    /// Convert a file on disk. Returns `(format, pages, pdf_size_bytes)`.
    #[pyfunction]
    #[pyo3(signature = (input, output, compress_level=3, gridlines=None, fit_width=false, max_pages=0, font_dirs=Vec::new(), language=None, sheet_layout="print", min_font=7.0, sheet_rules=Vec::new()))]
    #[allow(clippy::too_many_arguments)]
    fn convert_file(
        py: Python<'_>,
        input: PathBuf,
        output: PathBuf,
        compress_level: u8,
        gridlines: Option<bool>,
        fit_width: bool,
        max_pages: usize,
        font_dirs: Vec<String>,
        language: Option<String>,
        sheet_layout: &str,
        min_font: f32,
        sheet_rules: Vec<String>,
    ) -> PyResult<(&'static str, usize, u64)> {
        let opts = make_options(compress_level, gridlines, fit_width, max_pages, language, sheet_layout, min_font, &sheet_rules)?;
        let result = py.detach(|| {
            let conv = Converter::with_fonts(font_system(&font_dirs), opts);
            conv.convert_file(&input, &output)
        });
        let stats = result.map_err(to_py_err)?;
        Ok((stats.format.as_str(), stats.pages, stats.pdf_bytes))
    }

    /// Convert document bytes to page images. Returns `(list_of_image_bytes, format, pages)`.
    #[pyfunction]
    #[pyo3(signature = (data, name_hint=None, image_format="png", dpi=150.0, jpeg_quality=90, threads=0, compress_level=3, gridlines=None, fit_width=false, max_pages=0, font_dirs=Vec::new(), language=None, sheet_layout="print", min_font=7.0, sheet_rules=Vec::new()))]
    #[allow(clippy::too_many_arguments)]
    fn convert_bytes_to_images<'py>(
        py: Python<'py>,
        data: &[u8],
        name_hint: Option<&str>,
        image_format: &str,
        dpi: f32,
        jpeg_quality: u8,
        threads: usize,
        compress_level: u8,
        gridlines: Option<bool>,
        fit_width: bool,
        max_pages: usize,
        font_dirs: Vec<String>,
        language: Option<String>,
        sheet_layout: &str,
        min_font: f32,
        sheet_rules: Vec<String>,
    ) -> PyResult<(Vec<Bound<'py, PyBytes>>, &'static str, usize)> {
        let img = image_options(image_format, dpi, jpeg_quality, threads, compress_level)?;
        let opts = make_options(compress_level, gridlines, fit_width, max_pages, language, sheet_layout, min_font, &sheet_rules)?;
        let result = py.detach(|| {
            let conv = Converter::with_fonts(font_system(&font_dirs), opts);
            let mut pages: Vec<Vec<u8>> = Vec::new();
            conv.convert_to_images(data, name_hint, &img, &mut |_, bytes| {
                pages.push(bytes);
                Ok(())
            })
            .map(|stats| (pages, stats))
        });
        let (pages, stats) = result.map_err(to_py_err)?;
        Ok((pages.iter().map(|p| PyBytes::new(py, p)).collect(), stats.format.as_str(), stats.pages))
    }

    /// Convert a file to page images `<base>-1.<ext>`, `<base>-2.<ext>`, ...
    /// Returns `(format, pages, total_bytes, paths)`.
    #[pyfunction]
    #[pyo3(signature = (input, base, image_format="png", dpi=150.0, jpeg_quality=90, threads=0, compress_level=3, gridlines=None, fit_width=false, max_pages=0, font_dirs=Vec::new(), language=None, sheet_layout="print", min_font=7.0, sheet_rules=Vec::new()))]
    #[allow(clippy::too_many_arguments)]
    fn convert_file_to_images(
        py: Python<'_>,
        input: PathBuf,
        base: PathBuf,
        image_format: &str,
        dpi: f32,
        jpeg_quality: u8,
        threads: usize,
        compress_level: u8,
        gridlines: Option<bool>,
        fit_width: bool,
        max_pages: usize,
        font_dirs: Vec<String>,
        language: Option<String>,
        sheet_layout: &str,
        min_font: f32,
        sheet_rules: Vec<String>,
    ) -> PyResult<(&'static str, usize, u64, Vec<PathBuf>)> {
        let img = image_options(image_format, dpi, jpeg_quality, threads, compress_level)?;
        let opts = make_options(compress_level, gridlines, fit_width, max_pages, language, sheet_layout, min_font, &sheet_rules)?;
        let result = py.detach(|| {
            let conv = Converter::with_fonts(font_system(&font_dirs), opts);
            conv.convert_file_to_images(&input, &base, &img)
        });
        let (stats, paths) = result.map_err(to_py_err)?;
        Ok((stats.format.as_str(), stats.pages, stats.pdf_bytes, paths))
    }

    /// Detect the document type ("docx" / "xlsx" / "pptx") from the package contents.
    /// How each sheet of a workbook is laid out, as JSON text (see `Converter::describe_sheets`).
    /// `image_format` set: page ranges as for image output at `dpi`.
    #[pyfunction]
    #[pyo3(signature = (data, name_hint=None, image_format=None, dpi=150.0, sheet_layout="print", min_font=7.0, sheet_rules=Vec::new(), font_dirs=Vec::new()))]
    #[allow(clippy::too_many_arguments)]
    fn describe_sheets(py: Python<'_>, data: &[u8], name_hint: Option<&str>, image_format: Option<&str>, dpi: f32, sheet_layout: &str, min_font: f32, sheet_rules: Vec<String>, font_dirs: Vec<String>) -> PyResult<String> {
        let opts = make_options(3, None, false, 0, None, sheet_layout, min_font, &sheet_rules)?;
        let img = match image_format {
            Some(f) => Some(image_options(f, dpi, 90, 1, 3)?),
            None => None,
        };
        let result = py.detach(|| Converter::with_fonts(font_system(&font_dirs), opts).describe_sheets(data, name_hint, img.as_ref()));
        Ok(officelite_core::sheet_rules::reports_to_json(&result.map_err(to_py_err)?))
    }

    /// Check per-sheet rules (`"Sheet1:layout=rows"`); raises ValueError with the reason.
    #[pyfunction]
    fn check_sheet_rules(rules: Vec<String>) -> PyResult<()> {
        for r in &rules {
            officelite_core::sheet_rules::SheetRule::parse(r).map_err(PyValueError::new_err)?;
        }
        Ok(())
    }

    #[pyfunction]
    #[pyo3(signature = (data, name_hint=None))]
    fn detect_format(data: &[u8], name_hint: Option<&str>) -> PyResult<&'static str> {
        if data.starts_with(&[0xD0, 0xCF, 0x11, 0xE0]) {
            return Err(UnsupportedOfficeFormatError::new_err("legacy binary (.doc/.xls/.ppt) or password-protected file"));
        }
        let zip = officelite_core::zip::Zip::open(data).map_err(to_py_err)?;
        officelite_core::detect_format(&zip, name_hint).map(|f| f.as_str()).map_err(to_py_err)
    }

    /// Normalised names of the font families available for rendering.
    #[pyfunction]
    #[pyo3(signature = (font_dirs=Vec::new()))]
    fn font_families(py: Python<'_>, font_dirs: Vec<String>) -> Vec<String> {
        py.detach(|| font_system(&font_dirs).families())
    }

    /// Version of the native engine.
    #[pyfunction]
    fn version() -> &'static str {
        env!("CARGO_PKG_VERSION")
    }
}
