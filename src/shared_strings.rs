//! Shared-string resolution.
//!
//! Shared strings live in `xl/sharedStrings.xml`; worksheet cells of type
//! `t="s"` reference entries by index. Streaming worksheet XML alone does not
//! bound memory: the table must be resolved somehow. This module defines the
//! [`SharedStringResolver`] abstraction so the conversion engine never depends
//! on a concrete `Vec<String>`, plus the in-memory implementation used by
//! default.
//!
//! # Memory characteristics
//!
//! [`InMemorySharedStrings`] loads the **entire** table into memory: peak
//! memory grows with the total size of all unique strings in the workbook.
//! This matches the behaviour of libxcsv 0.1.x. Applications with very large
//! shared-string tables can supply their own resolver (e.g. disk-backed) via
//! [`crate::workbook::Workbook::with_shared_strings`].

use std::borrow::Cow;

use quick_xml::events::Event;
use quick_xml::reader::Reader;
use tracing::{debug, instrument};

use crate::error::{Error, Result};

/// Resolves shared-string indexes to their text.
///
/// Implementations define their own memory strategy; the conversion engine
/// only relies on this trait. Out-of-range indexes resolve to an empty string
/// rather than an error (lenient behaviour, preserved from libxcsv 0.1.x so
/// malformed workbooks still convert the same way).
pub trait SharedStringResolver {
    /// Resolves the cell value for shared-string index `index`.
    fn resolve(&self, index: u32) -> Result<Cow<'_, str>>;
}

/// The default resolver: the whole table held in memory as `Vec<String>`.
#[derive(Debug, Clone, Default)]
pub struct InMemorySharedStrings {
    strings: Vec<String>,
}

impl InMemorySharedStrings {
    /// Builds a resolver from an already-parsed table.
    pub fn from_table(strings: Vec<String>) -> Self {
        Self { strings }
    }

    /// An empty table (workbooks without `xl/sharedStrings.xml`).
    pub fn empty() -> Self {
        Self { strings: Vec::new() }
    }

    /// Number of strings in the table.
    pub fn len(&self) -> usize {
        self.strings.len()
    }

    /// Whether the table is empty.
    pub fn is_empty(&self) -> bool {
        self.strings.is_empty()
    }
}

impl SharedStringResolver for InMemorySharedStrings {
    fn resolve(&self, index: u32) -> Result<Cow<'_, str>> {
        Ok(self
            .strings
            .get(index as usize)
            .map(|s| Cow::Borrowed(s.as_str()))
            .unwrap_or_default())
    }
}

/// Parses `xl/sharedStrings.xml` into an [`InMemorySharedStrings`] resolver.
///
/// `max_string_bytes` bounds the size of a single `<si>` entry; larger entries
/// fail with [`Error::LimitExceeded`] rather than being truncated.
#[instrument(level = "debug", skip(reader))]
pub(crate) fn read_shared_strings<R: std::io::BufRead>(
    reader: R,
    max_string_bytes: usize,
) -> Result<InMemorySharedStrings> {
    let mut xml = Reader::from_reader(reader);
    // xml.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut strings = Vec::new();
    let mut in_si = false;
    let mut current = String::new();
    loop {
        match xml.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                if tag_eq_ignore_case(e.name().as_ref(), "si") {
                    in_si = true;
                    current.clear();
                }
            }
            Ok(Event::End(e)) => {
                if tag_eq_ignore_case(e.name().as_ref(), "si") {
                    if current.len() > max_string_bytes {
                        return Err(Error::LimitExceeded {
                            limit: "shared string size",
                            value: current.len() as u64,
                            max: max_string_bytes as u64,
                        });
                    }
                    strings.push(current.clone());
                    in_si = false;
                }
            }
            Ok(Event::Text(t)) => {
                if in_si {
                    // Due to quick-xml 0.38.3 (i assume 0.37+)
                    // The config is unescaping everything way too early.
                    // So we have reverted to 0.31.0 to have a functioning parser
                    // to show correct characters like angle brackets.
                    current.push_str(
                        &t.unescape()
                            .map_err(|e| Error::Xml { part: "sharedStrings", source: e })?,
                    );
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(Error::Xml { part: "sharedStrings", source: e }),
            _ => {}
        }
        buf.clear();
    }
    debug!(string_count = strings.len(), "Parsed shared strings");
    Ok(InMemorySharedStrings::from_table(strings))
}

fn tag_eq_ignore_case(actual: &[u8], expect: &str) -> bool {
    actual.eq_ignore_ascii_case(expect.as_bytes())
        || actual.ends_with(expect.as_bytes())
        || actual.ends_with(expect.to_ascii_lowercase().as_bytes())
        || actual.ends_with(expect.to_ascii_uppercase().as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_leniently() {
        let table = InMemorySharedStrings::from_table(vec!["hello".to_string()]);
        assert_eq!(table.resolve(0).unwrap(), "hello");
        assert_eq!(table.resolve(99).unwrap(), "");
    }
}
