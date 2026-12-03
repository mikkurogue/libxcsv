//! Style table parsing: determines which cell styles carry date values.

use std::collections::BTreeMap;

use quick_xml::events::Event;
use quick_xml::reader::Reader;
use tracing::{debug, instrument};

use crate::error::{Error, Result};

/// Style metadata relevant to CSV conversion.
#[derive(Debug, Clone, Default)]
pub struct StyleInfo {
    pub is_date: bool,
}

#[instrument(level = "debug", skip(reader))]
pub fn parse_styles<R: std::io::BufRead>(reader: R) -> Result<Vec<StyleInfo>> {
    let mut xml = Reader::from_reader(reader);
    let mut buf = Vec::new();
    let mut styles = Vec::new();
    let mut num_fmts = BTreeMap::new();
    let mut in_cell_xfs = false;

    // Helper closure to process attributes of an <xf> tag
    let process_xf = |attrs: quick_xml::events::attributes::Attributes,
                      num_fmts: &BTreeMap<u32, String>|
     -> Result<StyleInfo> {
        let mut style = StyleInfo::default();
        let mut num_fmt_id_attr = None;
        let mut apply_num_fmt = true;

        attrs.flatten().for_each(|a| match a.key.as_ref() {
            b"numFmtId" => {
                num_fmt_id_attr = String::from_utf8_lossy(&a.value).parse::<u32>().ok();
            }
            b"applyNumberFormat" => {
                apply_num_fmt = String::from_utf8_lossy(&a.value).parse::<u32>().ok() == Some(1);
            }
            _ => {}
        });

        if apply_num_fmt
            && let Some(id) = num_fmt_id_attr {
                // Check built-in formats
                let is_builtin_date =
                    matches!(id, 14..=22 | 27..=36 | 45..=47 | 50..=58 | 67..=71 | 75..=81);
                if is_builtin_date {
                    style.is_date = true;
                } else if let Some(format_code) = num_fmts.get(&id) {
                    // Check custom formats
                    let lower = format_code.to_lowercase();
                    if (lower.contains('y') || lower.contains('d') || lower.contains('m'))
                        && !lower.contains('#')
                    {
                        style.is_date = true;
                    }
                }
            }
        Ok(style)
    };

    loop {
        match xml.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.name().as_ref() {
                b"numFmt" => {
                    let mut num_fmt_id = None;
                    let mut format_code = None;

                    e.attributes().flatten().for_each(|a| match a.key.as_ref() {
                        b"numFmtId" => {
                            num_fmt_id = String::from_utf8_lossy(&a.value).parse::<u32>().ok();
                        }
                        b"formatCode" => {
                            format_code = Some(String::from_utf8_lossy(&a.value).into_owned());
                        }
                        _ => {}
                    });

                    if let (Some(id), Some(code)) = (num_fmt_id, format_code) {
                        num_fmts.insert(id, code);
                    }
                    xml.read_to_end_into(e.name(), &mut Vec::new())
                        .map_err(|e| Error::Xml { part: "styles", source: e })?;
                }
                b"cellXfs" => in_cell_xfs = true,
                b"xf" if in_cell_xfs => {
                    styles.push(process_xf(e.attributes(), &num_fmts)?);
                    xml.read_to_end_into(e.name(), &mut Vec::new())
                        .map_err(|e| Error::Xml { part: "styles", source: e })?;
                }
                _ => {}
            },
            Ok(Event::Empty(e)) => match e.name().as_ref() {
                b"numFmt" => {
                    let mut num_fmt_id = None;
                    let mut format_code = None;

                    e.attributes().flatten().for_each(|a| match a.key.as_ref() {
                        b"numFmtId" => {
                            num_fmt_id = String::from_utf8_lossy(&a.value).parse::<u32>().ok();
                        }
                        b"formatCode" => {
                            format_code = Some(String::from_utf8_lossy(&a.value).into_owned());
                        }
                        _ => {}
                    });

                    if let (Some(id), Some(code)) = (num_fmt_id, format_code) {
                        num_fmts.insert(id, code);
                    }
                }
                b"xf" if in_cell_xfs => {
                    styles.push(process_xf(e.attributes(), &num_fmts)?);
                }
                _ => {}
            },
            Ok(Event::End(e)) => {
                if e.name().as_ref() == b"cellXfs" {
                    in_cell_xfs = false;
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(Error::Xml { part: "styles", source: e }),
            _ => {}
        }
        buf.clear();
    }
    debug!(style_count = styles.len(), "Parsed styles");
    Ok(styles)
}
