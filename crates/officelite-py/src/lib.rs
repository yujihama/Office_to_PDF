//! Python extension module `officelite_pdf._native`.
//!
//! Thin, GIL-releasing wrappers around `officelite-core`. The public Python API lives in
//! the pure-Python package `officelite_pdf`, which adds pools, dataclasses and the CLI.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use officelite_core::fonts::FontSystem;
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

fn make_options(compress_level: u8, gridlines: Option<bool>, fit_width: bool, max_pages: usize, language: Option<String>) -> Options {
    Options { compress_level: compress_level.min(9), sheet_gridlines: gridlines, sheet_fit_width: fit_width, max_pages, language, ..Options::default() }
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
    #[pyo3(signature = (data, name_hint=None, compress_level=3, gridlines=None, fit_width=false, max_pages=0, font_dirs=Vec::new(), language=None))]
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
    ) -> PyResult<(Bound<'py, PyBytes>, &'static str, usize)> {
        let opts = make_options(compress_level, gridlines, fit_width, max_pages, language);
        let result = py.detach(|| {
            let conv = Converter::with_fonts(font_system(&font_dirs), opts);
            conv.convert_to_vec(data, name_hint)
        });
        let (pdf, stats) = result.map_err(to_py_err)?;
        Ok((PyBytes::new(py, &pdf), stats.format.as_str(), stats.pages))
    }

    /// Convert a file on disk. Returns `(format, pages, pdf_size_bytes)`.
    #[pyfunction]
    #[pyo3(signature = (input, output, compress_level=3, gridlines=None, fit_width=false, max_pages=0, font_dirs=Vec::new(), language=None))]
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
    ) -> PyResult<(&'static str, usize, u64)> {
        let opts = make_options(compress_level, gridlines, fit_width, max_pages, language);
        let result = py.detach(|| {
            let conv = Converter::with_fonts(font_system(&font_dirs), opts);
            conv.convert_file(&input, &output)
        });
        let stats = result.map_err(to_py_err)?;
        Ok((stats.format.as_str(), stats.pages, stats.pdf_bytes))
    }

    /// Detect the document type ("docx" / "xlsx" / "pptx") from the package contents.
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
