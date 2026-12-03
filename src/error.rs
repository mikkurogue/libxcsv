//! Library error types.

use thiserror::Error;

/// Errors produced by the XLSX parsing and CSV conversion engine.
#[derive(Debug, Error)]
pub enum Error {
    /// A required OOXML part is missing from the archive.
    #[error("required part not found in archive: {name}")]
    MissingPart {
        /// The part name, e.g. `xl/workbook.xml`.
        name: String,
    },

    /// The requested worksheet index does not exist.
    #[error("worksheet index {index} out of range (workbook has {count} sheets)")]
    UnknownSheet {
        /// The requested index.
        index: usize,
        /// Number of sheets in the workbook.
        count: usize,
    },

    /// A configured resource limit was exceeded.
    #[error("{limit} limit exceeded: {value} > maximum {max}")]
    LimitExceeded {
        /// Human-readable limit name, e.g. `"cell size"`.
        limit: &'static str,
        /// The observed value.
        value: u64,
        /// The configured maximum.
        max: u64,
    },

    /// An XML part could not be parsed.
    #[error("XML error in {part}: {source}")]
    Xml {
        /// Which document part failed (e.g. `"styles"`, `"worksheet"`).
        part: &'static str,
        /// The underlying quick-xml error.
        #[source]
        source: quick_xml::Error,
    },

    /// A ZIP archive operation failed.
    #[error("ZIP archive error: {0}")]
    Zip(#[from] zip::result::ZipError),

    /// CSV serialization failed.
    #[error("CSV error: {0}")]
    Csv(#[from] csv::Error),

    /// An I/O operation failed.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Convenience alias used throughout the library.
pub type Result<T> = std::result::Result<T, Error>;
