//! Spreadsheet number formatting.
//!
//! Public contract (used by the xlsx parser and by chart data labels):
//! `format_number(value, format_code)` renders a number with an Excel format code.

/// Format `value` with an Excel number format code such as `"General"`, `"#,##0.00"` or `"0.0%"`.
/// (Minimal placeholder: only General / percent; replaced by the full implementation.)
pub fn format_number(value: f64, format_code: &str) -> String {
    if format_code.contains('%') {
        let decimals = format_code.split('%').next().and_then(|s| s.split('.').nth(1)).map(|d| d.chars().filter(|c| *c == '0').count()).unwrap_or(0);
        return format!("{:.*}%", decimals, value * 100.0);
    }
    crate::chart::fmt_general(value)
}
