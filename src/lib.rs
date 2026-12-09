//! `libxcsv` is a streaming XLSX→CSV conversion engine.
//!
//! It converts Excel `.xlsx` workbooks to CSV with bounded memory: worksheet
//! XML is parsed event-by-event and CSV records are written incrementally, so
//! neither the worksheet nor the CSV output is ever materialized in full.
//!
//! The library is storage-agnostic and synchronous. It accepts any
//! `Read + Seek` input and any `Write` output - no filesystem assumption, no
//! async runtime, no cloud SDKs. Applications adapt their storage (files,
//! buffers, S3/Azure-backed readers, bounded-channel writers) to std I/O
//! traits.
//!
//! # Quick start
//!
//! ```
//! // From any seekable reader - a file here, but a Cursor or custom
//! // Read + Seek implementation works identically:
//! let file = std::fs::File::open("tests/fixtures/simple.xlsx")?;
//! let mut workbook = libxcsv::Workbook::open(file)?;
//!
//! // To any writer - an in-memory buffer here:
//! let mut out = Vec::new();
//! workbook.export_sheet(0, &mut out)?;
//!
//! assert_eq!(workbook.sheets().len(), 1);
//! assert_eq!(workbook.sheets()[0].name, "Sheet1");
//! # Ok::<(), libxcsv::Error>(())
//! ```
//!
//! See `Workbook::open_with` and `Options` for delimiter, buffer, and
//! resource-limit configuration.

mod cell;
pub mod error;
mod shared_strings;
mod styles;
mod workbook;
mod worksheet;

pub use error::{Error, Result};
pub use shared_strings::{
    InMemorySharedStrings, SharedStringResolver, SharedStringsMode, SpillFile,
    StreamingSharedStrings, StreamingSharedStringsBuilder,
};
pub use styles::StyleInfo;
pub use workbook::{export_xlsx_to_path, Limits, Options, SheetInfo, Workbook};

/// Derives a CSV filename stem from a sheet name: lowercased ASCII
/// alphanumerics, every other character mapped to `_`.
pub fn to_lowercase_filename(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();

    if s.is_empty() {
        "sheet".to_string()
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::to_lowercase_filename;

    #[test]
    fn normalizes_sheet_names() {
        assert_eq!(to_lowercase_filename("Financial Sheet & Stuff!"), "financial_sheet___stuff_");
        assert_eq!(to_lowercase_filename(""), "sheet");
        assert_eq!(to_lowercase_filename("data-2024_v2"), "data-2024_v2");
    }
}
