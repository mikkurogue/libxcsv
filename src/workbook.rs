//! Workbook input: generic seekable XLSX opening, metadata, and CSV export.
//!
//! [`Workbook::open`] accepts any `R: Read + Seek` - local files, in-memory
//! cursors, or custom seekable readers over remote storage. The ZIP archive is
//! operated on directly; libxcsv never assumes a filesystem.
//!
//! `sharedStrings.xml` and `styles.xml` are loaded lazily on the first export
//! and cached, so listing sheets never pays for them.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufReader, Read, Seek, Write};
use std::path::{Path, PathBuf};

use tracing::{debug, instrument};
use zip::read::{ZipArchive, ZipFile};
use zip::result::ZipError;

use crate::error::{Error, Result};
use crate::shared_strings::{
    InMemorySharedStrings, SharedStringResolver, SharedStringsMode, StreamingSharedStrings,
    parse_shared_strings, read_shared_strings,
};
use crate::styles::{StyleInfo, parse_styles};
use crate::worksheet::{export_sheet_xml, find_columns};
use crate::xml::attr_value;

fn tag_eq_ignore_case(actual: &str, expect: &str) -> bool {
    actual.eq_ignore_ascii_case(expect)
        || actual.ends_with(expect)
        || actual.ends_with(&expect.to_ascii_lowercase())
        || actual.ends_with(&expect.to_ascii_uppercase())
}

/// Maps `r:Id` to the full ZIP path of the target part.
#[instrument(level = "debug", skip(reader))]
pub(crate) fn parse_workbook_rels<R: std::io::BufRead>(
    reader: R,
) -> Result<std::collections::BTreeMap<String, String>> {
    let mut xml = quick_xml::reader::Reader::from_reader(reader);
    let mut buf = Vec::new();
    let mut map = std::collections::BTreeMap::new();
    loop {
        match xml.read_event_into(&mut buf) {
            Ok(quick_xml::events::Event::Empty(e)) | Ok(quick_xml::events::Event::Start(e)) => {
                if tag_eq_ignore_case(e.name().as_ref(), "Relationship") {
                    let mut id = None;
                    let mut target = None;

                    e.attributes().flatten().for_each(|a| match a.key.as_ref() {
                        "Id" | "r:Id" => id = Some(attr_value(&a).into_owned()),
                        "Target" => target = Some(attr_value(&a).into_owned()),
                        _ => {}
                    });

                    if let (Some(id), Some(target)) = (id, target) {
                        map.insert(id, resolve_target(&target));
                    }
                }
            }
            Ok(quick_xml::events::Event::Eof) => break,
            Err(e) => {
                return Err(Error::Xml {
                    part: "workbook.rels",
                    source: e,
                });
            }
            _ => {}
        }
        buf.clear();
    }
    debug!(rel_count = map.len(), "Parsed workbook relationships");
    Ok(map)
}

/// ZIP path of a relationship target. A leading `/` means the package root,
/// which openpyxl uses; anything else is relative to `xl/`.
fn resolve_target(target: &str) -> String {
    match target.strip_prefix('/') {
        Some(absolute) => absolute.to_string(),
        None => format!("xl/{}", target.trim_start_matches("./")),
    }
}

/// Extracts sheets and the date-system flag from `xl/workbook.xml`.
#[instrument(level = "debug", skip(reader, rels))]
pub(crate) fn parse_workbook<R: std::io::BufRead>(
    reader: R,
    rels: &std::collections::BTreeMap<String, String>,
) -> Result<(Vec<SheetInfo>, bool)> {
    let mut xml = quick_xml::reader::Reader::from_reader(reader);
    let mut buf = Vec::new();
    let mut sheets = Vec::new();
    let mut is_1904 = false;
    loop {
        match xml.read_event_into(&mut buf) {
            Ok(quick_xml::events::Event::Empty(e)) | Ok(quick_xml::events::Event::Start(e)) => {
                match e.name().as_ref() {
                    "sheet" => {
                        let mut name = None;
                        let mut r_id = None;

                        e.attributes().flatten().for_each(|a| match a.key.as_ref() {
                            "name" => name = Some(attr_value(&a).into_owned()),
                            "id" | "r:id" => r_id = Some(attr_value(&a).into_owned()),
                            _ => {}
                        });

                        if let (Some(name), Some(rid)) = (name, r_id)
                            && let Some(target) = rels.get(&rid)
                        {
                            sheets.push(SheetInfo {
                                name,
                                path_in_zip: target.clone(),
                            });
                        }
                    }
                    "workbookPr" => {
                        e.attributes().flatten().for_each(|a| {
                            if a.key.as_ref() == "date1904" {
                                let val = attr_value(&a);
                                is_1904 = val == "1" || val == "true";
                            }
                        });
                    }
                    _ => {}
                }
            }
            Ok(quick_xml::events::Event::Eof) => break,
            Err(e) => {
                return Err(Error::Xml {
                    part: "workbook",
                    source: e,
                });
            }
            _ => {}
        }
        buf.clear();
    }
    debug!(sheet_count = sheets.len(), is_1904, "Parsed workbook");
    Ok((sheets, is_1904))
}

/// A worksheet entry from `xl/workbook.xml`, resolved to its ZIP path.
///
/// `path_in_zip` is an implementation detail; callers address sheets by index.
#[derive(Debug, Clone)]
pub struct SheetInfo {
    pub name: String,
    pub path_in_zip: String,
}

/// Resource limits applied during conversion.
///
/// Limits fail explicitly with [`Error::LimitExceeded`] - data is never
/// silently truncated. Defaults are generous multiples of Excel's own maximums
/// (1,048,576 rows × 16,384 columns; 32,767 characters per cell), so ordinary
/// workbooks never hit them while zip bombs and malformed files fail fast.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Maximum decompressed size of a single ZIP part (e.g. a worksheet or
    /// the shared-string table), checked up front and enforced while reading.
    pub max_unpacked_part_bytes: u64,
    /// Maximum accumulated text of one cell.
    pub max_cell_bytes: usize,
    /// Maximum size of a single shared-string entry.
    pub max_shared_string_bytes: usize,
    /// Maximum row index accepted in a worksheet.
    pub max_rows: u32,
    /// Maximum column index accepted in a worksheet.
    pub max_cols: u32,
    /// Maximum XML element nesting depth.
    pub max_xml_depth: usize,
    /// Maximum number of worksheets in a workbook.
    pub max_sheets: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_unpacked_part_bytes: 2 * 1024 * 1024 * 1024, // 2 GiB
            max_cell_bytes: 1024 * 1024,                     // 1 MiB
            max_shared_string_bytes: 1024 * 1024,            // 1 MiB
            max_rows: 2_097_152,
            max_cols: 32_768,
            max_xml_depth: 256,
            max_sheets: 4_096,
        }
    }
}

/// Configuration for opening a workbook and converting it to CSV.
///
/// Defaults target ~256 KiB per streaming stage: the ZIP entry read buffer,
/// the quick-xml scratch buffer, and the CSV writer buffer.
#[derive(Debug, Clone)]
pub struct Options {
    /// CSV field delimiter (`,` or `;`).
    pub delimiter: u8,
    /// Resource limits.
    pub limits: Limits,
    /// Capacity of the reader buffering decompressed ZIP entry bytes.
    pub read_buffer_size: usize,
    /// Initial capacity of the quick-xml scratch buffer.
    pub xml_buffer_size: usize,
    /// Capacity of the CSV writer's internal buffer.
    pub csv_buffer_size: usize,
    /// How the shared-string table is loaded when no resolver was supplied
    /// via [`Workbook::with_shared_strings`]. Defaults to
    /// [`SharedStringsMode::InMemory`].
    pub shared_strings: SharedStringsMode,
}

impl Default for Options {
    fn default() -> Self {
        const KIB: usize = 1024;
        Self {
            delimiter: b',',
            limits: Limits::default(),
            read_buffer_size: 256 * KIB,
            xml_buffer_size: 256 * KIB,
            csv_buffer_size: 256 * KIB,
            shared_strings: SharedStringsMode::default(),
        }
    }
}

/// A workbook opened from any seekable reader.
pub struct Workbook<R: Read + Seek> {
    zip: ZipArchive<R>,
    options: Options,
    sheets: Vec<SheetInfo>,
    is_1904: bool,
    shared_strings: Option<Box<dyn SharedStringResolver>>,
    styles: Option<Vec<StyleInfo>>,
}

impl<R: Read + Seek> Workbook<R> {
    /// Opens a workbook with default [`Options`].
    ///
    /// Parses `xl/_rels/workbook.xml.rels` and `xl/workbook.xml` only;
    /// shared strings and styles load lazily on first export.
    #[instrument(level = "debug", skip(reader))]
    pub fn open(reader: R) -> Result<Self> {
        Self::open_with(reader, Options::default())
    }

    /// Opens a workbook with explicit [`Options`].
    #[instrument(level = "debug", skip(reader, options))]
    pub fn open_with(reader: R, options: Options) -> Result<Self> {
        let mut zip = ZipArchive::new(reader)?;
        let rels = {
            let reader = open_part(&mut zip, "xl/_rels/workbook.xml.rels", &options)?;
            parse_workbook_rels(reader)?
        };
        let (sheets, is_1904) = {
            let reader = open_part(&mut zip, "xl/workbook.xml", &options)?;
            parse_workbook(reader, &rels)?
        };
        if sheets.len() > options.limits.max_sheets {
            return Err(Error::LimitExceeded {
                limit: "worksheet count",
                value: sheets.len() as u64,
                max: options.limits.max_sheets as u64,
            });
        }
        debug!(sheet_count = sheets.len(), is_1904, "Opened workbook");
        Ok(Self {
            zip,
            options,
            sheets,
            is_1904,
            shared_strings: None,
            styles: None,
        })
    }

    /// All worksheets, in workbook order.
    pub fn sheets(&self) -> &[SheetInfo] {
        &self.sheets
    }

    /// The worksheet at `index`, if any.
    pub fn sheet(&self, index: usize) -> Option<&SheetInfo> {
        self.sheets.get(index)
    }

    /// Whether the workbook uses the 1904 date system.
    pub fn is_1904(&self) -> bool {
        self.is_1904
    }

    /// Replaces the shared-string resolver with a custom implementation
    /// (e.g. disk-backed). Takes precedence over
    /// [`Options::shared_strings`]; any previously loaded resolver is dropped.
    pub fn with_shared_strings(&mut self, resolver: Box<dyn SharedStringResolver>) -> &mut Self {
        self.shared_strings = Some(resolver);
        self
    }

    /// Streams every entry of `xl/sharedStrings.xml` to `f`, in index order
    /// (the first call is index 0, and so on). Workbooks without a
    /// shared-string part make no calls.
    ///
    /// This is the building block for custom resolvers: feed each string into
    /// your own store, then install it with [`Workbook::with_shared_strings`].
    /// Part-size and [`Limits::max_shared_string_bytes`] limits apply; an
    /// error returned by `f` aborts parsing and is returned as-is.
    pub fn for_each_shared_string<F>(&mut self, f: F) -> Result<()>
    where
        F: FnMut(&str) -> Result<()>,
    {
        let max = self.options.limits.max_shared_string_bytes;
        if let Some(reader) = open_optional_part(&mut self.zip, SHARED_STRINGS_PART, &self.options)?
        {
            parse_shared_strings(reader, max, f)?;
        }
        Ok(())
    }

    /// Exports the worksheet at `index` as CSV to `writer`.
    ///
    /// Records are written incrementally; the CSV output is never materialized
    /// in memory. Backpressure is whatever `writer` provides: a writer that
    /// blocks on a full channel or socket stops the conversion.
    ///
    /// The start of the sheet is read twice, to find its columns. That can be
    /// the whole sheet if `<dimension>` is missing or larger than the data.
    /// Nothing is written for a sheet without values.
    pub fn export_sheet<W: Write>(&mut self, index: usize, writer: W) -> Result<()> {
        let sheet = match self.sheets.get(index) {
            Some(sheet) => sheet.clone(),
            None => {
                return Err(Error::UnknownSheet {
                    index,
                    count: self.sheets.len(),
                });
            }
        };
        self.ensure_shared_strings()?;
        self.ensure_styles()?;

        let reader = open_part(&mut self.zip, &sheet.path_in_zip, &self.options)?;
        let Some(columns) = find_columns(reader, &self.options)? else {
            return Ok(());
        };
        let reader = open_part(&mut self.zip, &sheet.path_in_zip, &self.options)?;
        let resolver: &dyn SharedStringResolver = self
            .shared_strings
            .as_deref()
            .expect("ensure_shared_strings loaded a resolver");
        let styles: &[StyleInfo] = self.styles.as_deref().expect("ensure_styles loaded styles");
        export_sheet_xml(
            reader,
            columns,
            resolver,
            styles,
            self.is_1904,
            writer,
            &self.options,
        )
    }

    /// Unique CSV filenames in worksheet order. When sheet names normalize to
    /// the same stem, append a numeric suffix without taking another sheet's stem.
    pub fn csv_filenames(&self) -> Vec<String> {
        let stems: Vec<String> = self
            .sheets()
            .iter()
            .map(|sheet| crate::to_lowercase_filename(&sheet.name))
            .collect();
        let reserved: HashSet<&str> = stems.iter().map(String::as_str).collect();
        let mut used = HashSet::new();
        stems
            .iter()
            .map(|stem| {
                let mut name = stem.clone();
                let mut suffix = 2;
                while used.contains(&name) || (&name != stem && reserved.contains(name.as_str())) {
                    name = format!("{stem}_{suffix}");
                    suffix += 1;
                }
                used.insert(name.clone());
                format!("{name}.csv")
            })
            .collect()
    }

    /// Exports the worksheet at `index` to a CSV file at `path`.
    pub fn export_sheet_to_path(&mut self, index: usize, path: &Path) -> Result<()> {
        let file = File::create(path)?;
        self.export_sheet(index, file)
    }

    fn ensure_shared_strings(&mut self) -> Result<()> {
        if self.shared_strings.is_some() {
            return Ok(());
        }
        let max = self.options.limits.max_shared_string_bytes;
        let resolver: Box<dyn SharedStringResolver> =
            match open_optional_part(&mut self.zip, SHARED_STRINGS_PART, &self.options)? {
                None => Box::new(InMemorySharedStrings::empty()),
                Some(reader) => match self.options.shared_strings {
                    SharedStringsMode::InMemory => Box::new(read_shared_strings(reader, max)?),
                    SharedStringsMode::Streaming => {
                        Box::new(StreamingSharedStrings::from_xml(reader, max)?)
                    }
                },
            };
        self.shared_strings = Some(resolver);
        Ok(())
    }

    fn ensure_styles(&mut self) -> Result<()> {
        if self.styles.is_none() {
            let styles = match self.zip.by_name("xl/styles.xml") {
                Ok(entry) => parse_styles(BufReader::with_capacity(
                    self.options.read_buffer_size,
                    LimitedReader::new(entry, self.options.limits.max_unpacked_part_bytes),
                ))?,
                Err(ZipError::FileNotFound) => Vec::new(),
                Err(e) => return Err(e.into()),
            };
            self.styles = Some(styles);
        }
        Ok(())
    }
}

const SHARED_STRINGS_PART: &str = "xl/sharedStrings.xml";

type PartReader<'a, R> = BufReader<LimitedReader<ZipFile<'a, R>>>;

/// Opens a required ZIP part; a missing part is [`Error::MissingPart`].
fn open_part<'a, R: Read + Seek>(
    zip: &'a mut ZipArchive<R>,
    name: &str,
    options: &Options,
) -> Result<PartReader<'a, R>> {
    open_optional_part(zip, name, options)?.ok_or_else(|| Error::MissingPart {
        name: name.to_string(),
    })
}

/// Opens a ZIP part, enforcing the unpacked-size limit, wrapped in a bounded
/// buffered reader. A missing part is `Ok(None)`.
fn open_optional_part<'a, R: Read + Seek>(
    zip: &'a mut ZipArchive<R>,
    name: &str,
    options: &Options,
) -> Result<Option<PartReader<'a, R>>> {
    let entry = match zip.by_name(name) {
        Ok(entry) => entry,
        Err(ZipError::FileNotFound) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let declared = entry.size();
    if declared > options.limits.max_unpacked_part_bytes {
        return Err(Error::LimitExceeded {
            limit: "decompressed part size",
            value: declared,
            max: options.limits.max_unpacked_part_bytes,
        });
    }
    Ok(Some(BufReader::with_capacity(
        options.read_buffer_size,
        LimitedReader::new(entry, options.limits.max_unpacked_part_bytes),
    )))
}

/// Guards against decompressed data exceeding the configured limit, even if
/// the ZIP central directory lies about sizes.
struct LimitedReader<R> {
    inner: R,
    remaining: u64,
}

impl<R> LimitedReader<R> {
    fn new(inner: R, max_bytes: u64) -> Self {
        Self {
            inner,
            remaining: max_bytes,
        }
    }
}

impl<R: Read> Read for LimitedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == 0 {
            return Err(std::io::Error::other(
                "decompressed part exceeds the configured limit",
            ));
        }
        let cap = buf.len().min(self.remaining as usize);
        let n = self.inner.read(&mut buf[..cap])?;
        self.remaining -= n as u64;
        Ok(n)
    }
}

/// Converts an entire XLSX file to CSV files (one per sheet) in `out_dir`.
///
/// Convenience wrapper over [`Workbook::open`] and
/// [`Workbook::export_sheet_to_path`]; it maintains no separate conversion
/// implementation. Filenames are derived via [`Workbook::csv_filenames`].
pub fn export_xlsx_to_path(
    input_path: impl AsRef<Path>,
    out_dir: impl AsRef<Path>,
    delimiter: u8,
) -> Result<Vec<PathBuf>> {
    let input_path = input_path.as_ref();
    let out_dir = out_dir.as_ref();
    let file = File::open(input_path)?;
    let options = Options {
        delimiter,
        ..Options::default()
    };
    let mut workbook = Workbook::open_with(BufReader::new(file), options)?;

    let names = workbook.csv_filenames();
    let mut written = Vec::with_capacity(names.len());
    for (index, name) in names.iter().enumerate() {
        let out_path = out_dir.join(name);
        workbook.export_sheet_to_path(index, &out_path)?;
        written.push(out_path);
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a minimal in-memory XLSX with the given parts.
    fn build_xlsx(parts: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            for (name, data) in parts {
                zip.start_file(*name, options).unwrap();
                zip.write_all(data).unwrap();
            }
            zip.finish().unwrap();
        }
        buf.into_inner()
    }

    const RELS: &[u8] = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
    <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#;

    const WORKBOOK: &[u8] = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
    <sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#;

    const SHEET: &[u8] = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
    <sheetData>
        <row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c></row>
        <row r="2"><c r="A2"><v>10.123</v></c><c r="B2"><v>-20.456</v></c></row>
    </sheetData>
</worksheet>"#;

    const SHARED_STRINGS: &[u8] = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="2" uniqueCount="2">
    <si><t>origin_latitude</t></si>
    <si><t>origin_longitude</t></si>
</sst>"#;

    fn fixture() -> Vec<u8> {
        build_xlsx(&[
            ("xl/_rels/workbook.xml.rels", RELS),
            ("xl/workbook.xml", WORKBOOK),
            ("xl/worksheets/sheet1.xml", SHEET),
            ("xl/sharedStrings.xml", SHARED_STRINGS),
        ])
    }

    #[test]
    fn opens_from_memory_cursor() {
        let workbook = Workbook::open(std::io::Cursor::new(fixture())).unwrap();
        assert_eq!(workbook.sheets().len(), 1);
        assert_eq!(workbook.sheets()[0].name, "Sheet1");
        assert!(!workbook.is_1904());
    }

    #[test]
    fn exports_to_memory_buffer() {
        let mut workbook = Workbook::open(std::io::Cursor::new(fixture())).unwrap();
        let mut out = Vec::new();
        workbook.export_sheet(0, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "origin_latitude,origin_longitude\n10.123,-20.456\n"
        );
    }

    #[test]
    fn missing_parts_fail_explicitly() {
        let minimal = build_xlsx(&[("xl/workbook.xml", WORKBOOK)]);
        let err = match Workbook::open(std::io::Cursor::new(minimal)) {
            Err(err) => err,
            Ok(_) => panic!("expected MissingPart error"),
        };
        assert!(
            matches!(err, Error::MissingPart { ref name } if name == "xl/_rels/workbook.xml.rels"),
            "got {err:?}"
        );
    }

    #[test]
    fn unknown_sheet_index_fails() {
        let mut workbook = Workbook::open(std::io::Cursor::new(fixture())).unwrap();
        let err = workbook.export_sheet(7, Vec::new()).unwrap_err();
        assert!(
            matches!(err, Error::UnknownSheet { index: 7, count: 1 }),
            "got {err:?}"
        );
    }

    #[test]
    fn streaming_mode_matches_in_memory() {
        let options = Options {
            shared_strings: SharedStringsMode::Streaming,
            ..Options::default()
        };
        let mut workbook = Workbook::open_with(std::io::Cursor::new(fixture()), options).unwrap();
        let mut out = Vec::new();
        workbook.export_sheet(0, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "origin_latitude,origin_longitude\n10.123,-20.456\n"
        );
    }

    #[test]
    fn for_each_shared_string_feeds_custom_resolvers() {
        let mut workbook = Workbook::open(std::io::Cursor::new(fixture())).unwrap();
        let mut seen = Vec::new();
        workbook
            .for_each_shared_string(|s| {
                seen.push(s.to_uppercase());
                Ok(())
            })
            .unwrap();
        assert_eq!(seen, ["ORIGIN_LATITUDE", "ORIGIN_LONGITUDE"]);
        workbook.with_shared_strings(Box::new(InMemorySharedStrings::from_table(seen)));
        let mut out = Vec::new();
        workbook.export_sheet(0, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "ORIGIN_LATITUDE,ORIGIN_LONGITUDE\n10.123,-20.456\n"
        );
    }

    #[test]
    fn custom_resolver_is_used() {
        struct Shouty;
        impl SharedStringResolver for Shouty {
            fn resolve(&self, _index: u32) -> Result<std::borrow::Cow<'_, str>> {
                Ok(std::borrow::Cow::Borrowed("LOUD"))
            }
        }
        let mut workbook = Workbook::open(std::io::Cursor::new(fixture())).unwrap();
        workbook.with_shared_strings(Box::new(Shouty));
        let mut out = Vec::new();
        workbook.export_sheet(0, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "LOUD,LOUD\n10.123,-20.456\n"
        );
    }
}
