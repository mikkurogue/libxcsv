//! Cell references and cell value conversion.

use crate::error::Result;
use crate::shared_strings::SharedStringResolver;
use crate::styles::StyleInfo;

/// A resolved cell coordinate. Columns are 1-based (`A1` → col 1).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CellRef {
    pub col: u32,
    pub row: u32,
}

pub(crate) fn col_to_index(col: &str) -> u32 {
    let mut n: u32 = 0;

    col.bytes().for_each(|b: u8| {
        if !b.is_ascii_uppercase() {
            return;
        }
        n = n * 26 + ((b - b'A' + 1) as u32);
    });

    n
}

pub(crate) fn parse_cell_ref(s: &str) -> Option<CellRef> {
    let mut col = String::new();
    let mut row = String::new();

    s.chars().for_each(|c| {
        if c.is_ascii_alphabetic() {
            col.push(c.to_ascii_uppercase());
        } else {
            row.push(c);
        }
    });

    if col.is_empty() || row.is_empty() {
        return None;
    }

    Some(CellRef {
        col: col_to_index(&col),
        row: row.parse().ok()?,
    })
}

// Excel date/time utilities
// Excel stores dates as serial numbers: days since 1900-01-01 (with 1900 incorrectly treated as leap year)

const SECONDS_PER_DAY: f64 = 86400.0;

pub(crate) fn excel_serial_to_iso_date(serial: f64, is_1904: bool) -> Option<String> {
    let excel_epoch_days = if is_1904 {
        24107 // Days from 1970-01-01 to 1904-01-01
    } else {
        25569 // Days from 1970-01-01 to 1900-01-01
    };

    let days = serial.floor() as i32;
    let time_fraction = serial - days as f64;

    // In the 1900 system, Excel incorrectly treats 1900 as a leap year.
    // This means any date after Feb 28, 1900, is off by one.
    // Serial numbers 1-59 are unaffected. 60 is "Feb 29, 1900". 61 is Mar 1, 1900.
    // Our epoch calculation for 1900 already accounts for this by starting from 1899-12-30,
    // so we don't need a special adjustment here if using a correct epoch day count.
    // The constant 25569 = days between 1970-01-01 and 1899-12-30.

    let unix_days = days - excel_epoch_days;
    let unix_seconds =
        (unix_days as f64 * SECONDS_PER_DAY) + (time_fraction * SECONDS_PER_DAY).round();

    let datetime = chrono::DateTime::from_timestamp(unix_seconds as i64, 0)?;
    Some(datetime.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
}

/// Converts the accumulated text of a worksheet cell into its final CSV field
/// value, applying cell-type and style (date) rules.
pub(crate) fn convert_cell_value(
    cell_type: Option<&str>,
    cell_val: &str,
    cell_style_idx: Option<u32>,
    styles: &[StyleInfo],
    shared_strings: &dyn SharedStringResolver,
    is_1904: bool,
) -> Result<String> {
    let v = match cell_type {
        Some("s") => {
            // Out-of-range or unparseable indexes resolve to "" (lenient,
            // preserved from 0.1.x); genuine resolver errors propagate.
            match cell_val.trim().parse::<u32>() {
                Ok(idx) => shared_strings.resolve(idx)?.into_owned(),
                Err(_) => String::new(),
            }
        }
        Some("b") => {
            if cell_val.trim() == "1" {
                "TRUE"
            } else {
                "FALSE"
            }
            .to_string()
        }
        Some("inlineStr") | Some("str") => cell_val.to_string(),
        Some("e") => {
            format!("#ERROR:{}", cell_val)
        }
        _ => {
            // Numeric value
            match cell_val.trim().parse::<f64>() {
                Ok(num) => {
                    let is_date_style = cell_style_idx
                        .and_then(|idx| styles.get(idx as usize))
                        .is_some_and(|style_info| style_info.is_date);

                    if is_date_style {
                        excel_serial_to_iso_date(num, is_1904)
                            .unwrap_or_else(|| cell_val.to_string())
                    } else {
                        cell_val.to_string()
                    }
                }
                Err(_) => cell_val.to_string(),
            }
        }
    };
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared_strings::InMemorySharedStrings;

    #[test]
    fn parses_cell_references() {
        assert_eq!(parse_cell_ref("A1"), Some(CellRef { col: 1, row: 1 }));
        assert_eq!(parse_cell_ref("AB12"), Some(CellRef { col: 28, row: 12 }));
        assert_eq!(parse_cell_ref("ab12"), Some(CellRef { col: 28, row: 12 }));
        assert_eq!(parse_cell_ref("12"), None);
        assert_eq!(parse_cell_ref("AB"), None);
    }

    #[test]
    fn converts_boolean_and_error_values() {
        let empty = InMemorySharedStrings::empty();
        assert_eq!(
            convert_cell_value(Some("b"), "1", None, &[], &empty, false).unwrap(),
            "TRUE"
        );
        assert_eq!(
            convert_cell_value(Some("b"), "0", None, &[], &empty, false).unwrap(),
            "FALSE"
        );
        assert_eq!(
            convert_cell_value(Some("e"), "#N/A", None, &[], &empty, false).unwrap(),
            "#ERROR:#N/A"
        );
    }

    #[test]
    fn converts_date_serial_with_style() {
        let styles = vec![StyleInfo { is_date: true }];
        // 44927 = 2023-01-01 in the 1900 system.
        assert_eq!(
            convert_cell_value(None, "44927", Some(0), &styles, &InMemorySharedStrings::empty(), false)
                .unwrap(),
            "2023-01-01T00:00:00.000Z"
        );
    }

    #[test]
    fn resolves_shared_strings_leniently() {
        let strings = InMemorySharedStrings::from_table(vec!["hello".to_string()]);
        // Valid index resolves; out-of-range indexes become an empty string.
        assert_eq!(
            convert_cell_value(Some("s"), "0", None, &[], &strings, false).unwrap(),
            "hello"
        );
        assert_eq!(convert_cell_value(Some("s"), "99", None, &[], &strings, false).unwrap(), "");
        assert_eq!(convert_cell_value(Some("s"), "abc", None, &[], &strings, false).unwrap(), "");
    }
}
