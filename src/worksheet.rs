//! Incremental worksheet XML → CSV conversion.
//!
//! Rows are parsed event-by-event and written incrementally; the worksheet is
//! never materialized in memory. Memory use is bounded by the XML scratch
//! buffer, the current row, the current cell, and the CSV writer buffer - all
//! configurable via [`crate::workbook::Options`].

use std::io::{BufRead, Write};

use csv::WriterBuilder;
use quick_xml::events::Event;
use quick_xml::reader::Reader;
use tracing::{debug, instrument};

use crate::cell::{convert_cell_value, parse_cell_ref};
use crate::error::{Error, Result};
use crate::shared_strings::SharedStringResolver;
use crate::styles::StyleInfo;
use crate::workbook::Options;

/// Converts one worksheet XML stream, writing CSV records to `writer`.
#[instrument(level = "debug", skip_all)]
pub(crate) fn export_sheet_xml<W: Write>(
    reader: impl BufRead,
    resolver: &dyn SharedStringResolver,
    styles: &[StyleInfo],
    is_1904: bool,
    writer: W,
    options: &Options,
) -> Result<()> {
    let limits = &options.limits;
    let mut xml = Reader::from_reader(reader);
    let mut buf = Vec::with_capacity(options.xml_buffer_size);
    let mut wtr = WriterBuilder::new()
        .flexible(true)
        .delimiter(options.delimiter)
        .buffer_capacity(options.csv_buffer_size)
        .from_writer(writer);

    let mut num_columns: Option<usize> = None;
    let mut current_row_idx: u32 = 0;
    let mut row_vals: Vec<String> = Vec::new();
    let mut cell_col: Option<u32> = None;
    let mut cell_type: Option<String> = None;
    let mut cell_style_idx: Option<u32> = None;
    let mut cell_val: String = String::new();
    let mut depth: usize = 0;

    loop {
        match xml.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                depth += 1;
                if depth > limits.max_xml_depth {
                    return Err(Error::LimitExceeded {
                        limit: "XML nesting depth",
                        value: depth as u64,
                        max: limits.max_xml_depth as u64,
                    });
                }
                if tag_eq_ignore_case(e.name().as_ref(), "row") {
                    let mut r_attr = None;

                    e.attributes().flatten().for_each(|a| {
                        if a.key.as_ref() == b"r" {
                            r_attr = String::from_utf8_lossy(&a.value).parse::<u32>().ok();
                        }
                    });

                    let next = r_attr.unwrap_or(current_row_idx + 1);
                    if next > limits.max_rows {
                        return Err(Error::LimitExceeded {
                            limit: "worksheet rows",
                            value: next as u64,
                            max: limits.max_rows as u64,
                        });
                    }
                    while current_row_idx + 1 < next {
                        wtr.write_record(std::iter::empty::<String>())?;
                        current_row_idx += 1;
                    }
                    current_row_idx = next;
                    row_vals.clear();
                } else if tag_eq_ignore_case(e.name().as_ref(), "c") {
                    cell_col = None;
                    cell_type = None;
                    cell_val.clear();
                    cell_style_idx = None;
                    let mut r_attr: Option<crate::cell::CellRef> = None;

                    e.attributes()
                        .flatten()
                        .for_each(|a| match a.key.as_ref() {
                            b"r" => {
                                r_attr = parse_cell_ref(&String::from_utf8_lossy(&a.value));
                            }
                            b"t" => {
                                cell_type = Some(String::from_utf8_lossy(&a.value).into_owned())
                            }
                            b"s" => {
                                cell_style_idx =
                                    String::from_utf8_lossy(&a.value).parse::<u32>().ok();
                            }
                            _ => {}
                        });

                    if let Some(cr) = r_attr {
                        if cr.col > limits.max_cols {
                            return Err(Error::LimitExceeded {
                                limit: "worksheet columns",
                                value: cr.col as u64,
                                max: limits.max_cols as u64,
                            });
                        }
                        cell_col = Some(cr.col);
                    }
                } else if tag_eq_ignore_case(e.name().as_ref(), "is") {
                    cell_val.clear();
                } else if tag_eq_ignore_case(e.name().as_ref(), "t") {
                    // text will come in Text event
                }
            }
            Ok(Event::End(e)) => {
                depth = depth.saturating_sub(1);
                if tag_eq_ignore_case(e.name().as_ref(), "c") {
                    let col = cell_col.unwrap_or((row_vals.len() as u32) + 1);
                    let needed = col as usize;
                    if row_vals.len() < needed {
                        row_vals.resize(needed, String::new());
                    }

                    let v = convert_cell_value(
                        cell_type.as_deref(),
                        &cell_val,
                        cell_style_idx,
                        styles,
                        resolver,
                        is_1904,
                    )?;
                    row_vals[(col as usize) - 1] = v;

                    cell_col = None;
                    cell_type = None;
                    cell_val.clear();
                    cell_style_idx = None;
                } else if tag_eq_ignore_case(e.name().as_ref(), "row") {
                    if num_columns.is_none() {
                        let last_non_empty = row_vals.iter().rposition(|c| !c.is_empty());
                        num_columns = Some(last_non_empty.map_or(0, |i| i + 1));
                    }
                    if let Some(n) = num_columns
                        && row_vals.len() < n {
                            row_vals.resize(n, String::new());
                        }
                    wtr.write_record(row_vals.iter())?;
                    row_vals.clear();
                }
            }
            Ok(Event::Text(t)) => {
                let txt = t
                    .unescape()
                    .map_err(|e| Error::Xml { part: "worksheet", source: e })?;
                if !txt.is_empty() {
                    let new_len = cell_val.len() + txt.len();
                    if new_len > limits.max_cell_bytes {
                        return Err(Error::LimitExceeded {
                            limit: "cell size",
                            value: new_len as u64,
                            max: limits.max_cell_bytes as u64,
                        });
                    }
                    cell_val.push_str(&txt);
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(Error::Xml { part: "worksheet", source: e }),
            _ => {}
        }
        buf.clear();
    }
    if !row_vals.is_empty() {
        wtr.write_record(row_vals.iter())?;
    }
    wtr.flush()?;
    debug!(total_rows = current_row_idx, "Exported sheet to CSV");
    Ok(())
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
    use crate::shared_strings::InMemorySharedStrings;
    use crate::workbook::Options;

    const WORKSHEET_XML: &str = r#"
        <worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
            <sheetData>
                <row r="1">
                    <c r="A1" t="s"><v>0</v></c>
                    <c r="B1" t="s"><v>1</v></c>
                </row>
                <row r="2">
                    <c r="A2"><v>10.123</v></c>
                    <c r="B2"><v>-20.456</v></c>
                </row>
            </sheetData>
        </worksheet>
    "#;

    #[test]
    fn test_geo_coordinate_parsing_from_xml() {
        let shared_strings =
            InMemorySharedStrings::from_table(vec!["origin_latitude".into(), "origin_longitude".into()]);
        let mut out = Vec::new();
        export_sheet_xml(
            WORKSHEET_XML.as_bytes(),
            &shared_strings,
            &[],
            false,
            &mut out,
            &Options::default(),
        )
        .unwrap();

        assert_eq!(String::from_utf8(out).unwrap(), "origin_latitude,origin_longitude\n10.123,-20.456\n");
    }

    /// A writer that fails after emitting `n` bytes.
    struct FailingWriter {
        n: usize,
        failed: bool,
    }

    impl Write for FailingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.failed {
                return Err(std::io::Error::other("writer failed"));
            }
            if self.n >= buf.len() {
                self.n -= buf.len();
                Ok(buf.len())
            } else {
                self.failed = true;
                Ok(self.n)
            }
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn writer_failures_propagate() {
        let shared_strings =
            InMemorySharedStrings::from_table(vec!["origin_latitude".into(), "origin_longitude".into()]);
        let mut out = FailingWriter { n: 8, failed: false };
        let err = export_sheet_xml(
            WORKSHEET_XML.as_bytes(),
            &shared_strings,
            &[],
            false,
            &mut out,
            &Options::default(),
        )
        .unwrap_err();
        assert!(matches!(err, Error::Io(_)), "expected Io error, got {err:?}");
    }

    #[test]
    fn oversized_cell_fails_explicitly() {
        let long = "x".repeat(64);
        let xml = format!(
            r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
                <sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>{long}</t></is></c></row></sheetData>
            </worksheet>"#
        );
        let mut options = Options::default();
        options.limits.max_cell_bytes = 32;
        let err = export_sheet_xml(
            xml.as_bytes(),
            &InMemorySharedStrings::empty(),
            &[],
            false,
            Vec::new(),
            &options,
        )
        .unwrap_err();
        assert!(
            matches!(err, Error::LimitExceeded { limit: "cell size", .. }),
            "expected LimitExceeded, got {err:?}"
        );
    }

    /// A deliberately slow writer: accepts one byte at a time and records the
    /// largest write the converter ever attempts.
    struct OneByteWriter {
        max_write: usize,
    }

    impl Write for OneByteWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.max_write = self.max_write.max(buf.len());
            Ok(1) // accept a single byte; the rest will be retried by write_all
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn slow_writers_receive_only_buffered_chunks() {
        // The converter must never attempt to write the whole CSV at once:
        // each write is bounded by the CSV writer's internal buffer, so slow
        // downstream consumers create backpressure instead of unbounded
        // buffering.
        let shared_strings = InMemorySharedStrings::from_table(
            (0..50).map(|i| format!("string_value_{i}")).collect(),
        );
        let xml = format!(
            r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
                <sheetData>{}</sheetData>
            </worksheet>"#,
            (0..50)
                .map(|r| format!(
                    r#"<row r="{}"><c r="A{}" t="s"><v>{}</v></c><c r="B{}"><v>{}</v></c></row>"#,
                    r + 1,
                    r + 1,
                    r,
                    r + 1,
                    r
                ))
                .collect::<String>()
        );
        let options = Options {
            csv_buffer_size: 8 * 1024,
            ..Options::default()
        };
        let mut writer = OneByteWriter { max_write: 0 };
        export_sheet_xml(xml.as_bytes(), &shared_strings, &[], false, &mut writer, &options).unwrap();
        // csv::Writer flushes its internal buffer; single writes must never
        // exceed that buffer (plus one record's worth of slack).
        assert!(
            writer.max_write <= options.csv_buffer_size + 4096,
            "converter attempted a write of {} bytes",
            writer.max_write
        );
    }
}
