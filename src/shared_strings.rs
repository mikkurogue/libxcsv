//! Shared-string resolution.
//!
//! Shared strings live in `xl/sharedStrings.xml`; worksheet cells of type
//! `t="s"` reference entries by index. Streaming worksheet XML alone does not
//! bound memory: the table must be resolved somehow. This module defines the
//! [`SharedStringResolver`] abstraction so the conversion engine never depends
//! on a concrete `Vec<String>`, plus two implementations:
//!
//! - [`InMemorySharedStrings`] (default) holds the **entire** table in memory:
//!   peak memory grows with the total size of all unique strings. Fastest
//!   lookups; matches libxcsv 0.1.x behaviour.
//! - [`StreamingSharedStrings`] spills the decoded strings to a
//!   `Read + Write + Seek` store (a temporary file by default) and keeps only a
//!   compact offset index in memory (4 bytes per string, 8 past 4 GiB of
//!   string data). Lookups seek and read on demand.
//!
//! Select between them with [`crate::Options::shared_strings`], or supply
//! your own via [`crate::Workbook::with_shared_strings`] (see
//! [`crate::Workbook::for_each_shared_string`] for feeding it).
//!
//! Why spill instead of seeking inside the archive? `sharedStrings.xml` is
//! almost always deflate-compressed, and a deflate stream cannot be seeked
//! into: every on-demand lookup would have to decompress from the start of
//! the part. Decoding once into a seekable store makes each lookup O(1).

use std::borrow::Cow;
use std::cell::RefCell;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use quick_xml::events::Event;
use quick_xml::reader::Reader;
use tracing::{debug, instrument};

use crate::error::{Error, Result};

/// Resolves shared-string indexes to their text.
///
/// Implementations define their own memory strategy; the conversion engine
/// only relies on this trait. Out-of-range indexes should resolve to an empty
/// string rather than an error (lenient behaviour, preserved from libxcsv
/// 0.1.x so malformed workbooks still convert the same way). Genuine failures
/// (e.g. I/O errors from a backing store) should be returned as errors; they
/// abort the export.
///
/// `resolve` takes `&self`; implementations that need to mutate state (a
/// file cursor, a cache) use interior mutability such as [`RefCell`].
pub trait SharedStringResolver {
    /// Resolves the cell value for shared-string index `index`.
    fn resolve(&self, index: u32) -> Result<Cow<'_, str>>;
}

/// How [`crate::Workbook`] loads `xl/sharedStrings.xml` when no resolver was
/// supplied via [`crate::Workbook::with_shared_strings`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum SharedStringsMode {
    /// Load the whole table into memory ([`InMemorySharedStrings`]).
    /// Fastest lookups; memory grows with total unique string size.
    #[default]
    InMemory,
    /// Spill strings to a temporary file and resolve them on demand
    /// ([`StreamingSharedStrings`]). Memory grows with the string *count*
    /// (4 bytes each), not their size.
    Streaming,
}

// ---------------------------------------------------------------------------
// In-memory resolver
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// Streaming (Read + Seek) resolver
// ---------------------------------------------------------------------------

/// Read-ahead window for [`StreamingSharedStrings`], used only for sequential
/// runs of lookups (common - Excel numbers strings in order of first use).
const STREAM_READ_BUFFER: usize = 16 * 1024;
/// Write-side buffer used while spilling strings to the store.
const STREAM_WRITE_BUFFER: usize = 256 * 1024;
/// Sentinel cursor position: unknown, the next lookup does an absolute seek.
const POS_UNKNOWN: u64 = u64::MAX;

/// End offsets of each string within the store, relative to the store's
/// starting position. `u32` until the data passes 4 GiB, then widened once.
#[derive(Debug)]
enum OffsetIndex {
    Narrow(Vec<u32>),
    Wide(Vec<u64>),
}

impl OffsetIndex {
    fn len(&self) -> usize {
        match self {
            Self::Narrow(v) => v.len(),
            Self::Wide(v) => v.len(),
        }
    }

    fn get(&self, i: usize) -> Option<u64> {
        match self {
            Self::Narrow(v) => v.get(i).map(|&e| e as u64),
            Self::Wide(v) => v.get(i).copied(),
        }
    }

    fn push(&mut self, end: u64) {
        match self {
            Self::Narrow(v) => match u32::try_from(end) {
                Ok(e) => v.push(e),
                Err(_) => {
                    let mut wide: Vec<u64> = v.iter().map(|&e| e as u64).collect();
                    wide.push(end);
                    *self = Self::Wide(wide);
                }
            },
            Self::Wide(v) => v.push(end),
        }
    }

    fn shrink_to_fit(&mut self) {
        match self {
            Self::Narrow(v) => v.shrink_to_fit(),
            Self::Wide(v) => v.shrink_to_fit(),
        }
    }

    fn heap_bytes(&self) -> usize {
        match self {
            Self::Narrow(v) => v.capacity() * 4,
            Self::Wide(v) => v.capacity() * 8,
        }
    }
}

/// Read side of the store with an adaptive read-ahead window.
///
/// A lookup served from the window costs a `memcpy`. On a miss, a lookup
/// that continues right where the previous one ended (sequential access)
/// refills the whole window; any other miss reads exactly the requested
/// bytes, so random lookups never pay for read-ahead they throw away.
#[derive(Debug)]
struct StoreCursor<S> {
    inner: S,
    /// Position of `inner`, or [`POS_UNKNOWN`] after an error.
    inner_pos: u64,
    window: Vec<u8>,
    /// Store position of `window[0]`.
    window_start: u64,
    /// End position of the previous lookup.
    last_end: u64,
}

impl<S: Read + Seek> StoreCursor<S> {
    fn new(inner: S, pos: u64) -> Self {
        Self {
            inner,
            inner_pos: pos,
            window: Vec::new(),
            window_start: 0,
            last_end: pos,
        }
    }

    fn seek_inner(&mut self, pos: u64) -> io::Result<()> {
        if self.inner_pos != pos {
            self.inner_pos = POS_UNKNOWN;
            self.inner.seek(SeekFrom::Start(pos))?;
            self.inner_pos = pos;
        }
        Ok(())
    }

    /// Reads `len` bytes at store position `pos` into `out`.
    fn read_at(&mut self, pos: u64, len: usize, out: &mut Vec<u8>) -> io::Result<()> {
        let end = pos + len as u64;
        let sequential = pos == self.last_end;
        self.last_end = end;

        let window_end = self.window_start + self.window.len() as u64;
        if pos >= self.window_start && end <= window_end {
            let from = (pos - self.window_start) as usize;
            out.extend_from_slice(&self.window[from..from + len]);
            return Ok(());
        }

        self.seek_inner(pos)?;
        self.inner_pos = POS_UNKNOWN;
        if sequential && len < STREAM_READ_BUFFER {
            // Refill the window; it may come back short near the end of the
            // store, which is fine as long as it covers this lookup.
            self.window.resize(STREAM_READ_BUFFER, 0);
            let mut filled = 0;
            while filled < len {
                match self.inner.read(&mut self.window[filled..]) {
                    Ok(0) => {
                        self.window.clear();
                        return Err(io::ErrorKind::UnexpectedEof.into());
                    }
                    Ok(n) => filled += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => {
                        self.window.clear();
                        return Err(e);
                    }
                }
            }
            self.window.truncate(filled);
            self.window_start = pos;
            self.inner_pos = pos + filled as u64;
            out.extend_from_slice(&self.window[..len]);
        } else {
            let start = out.len();
            out.resize(start + len, 0);
            self.inner.read_exact(&mut out[start..])?;
            self.inner_pos = end;
        }
        Ok(())
    }
}

/// A shared-string resolver backed by any `Read + Seek` store.
///
/// Strings are decoded once from `xl/sharedStrings.xml` and written
/// back-to-back into the store; only an offset index stays in memory
/// (4 bytes per string; 8 once the store passes 4 GiB) plus a 16 KiB
/// read-ahead window. Each lookup is served from the window (sequential runs)
/// or by one seek + exact-length read (random access), returning an owned
/// `String`.
///
/// The default store is a [`SpillFile`] - a temporary file deleted on drop.
/// Any `Read + Write + Seek` works: a file on a specific volume, a
/// memory-mapped region, or a `Cursor<Vec<u8>>` in tests.
///
/// # Examples
///
/// Usually selected through [`crate::Options`]:
///
/// ```
/// use libxcsv::{Options, SharedStringsMode, Workbook};
///
/// let options = Options {
///     shared_strings: SharedStringsMode::Streaming,
///     ..Options::default()
/// };
/// let file = std::fs::File::open("tests/fixtures/simple.xlsx")?;
/// let mut workbook = Workbook::open_with(file, options)?;
/// workbook.export_sheet(0, std::io::sink())?;
/// # Ok::<(), libxcsv::Error>(())
/// ```
///
/// Or built explicitly with a store of your choosing:
///
/// ```
/// use libxcsv::{SpillFile, StreamingSharedStrings, Workbook};
///
/// let file = std::fs::File::open("tests/fixtures/simple.xlsx")?;
/// let mut workbook = Workbook::open(file)?;
///
/// let mut builder = StreamingSharedStrings::builder(SpillFile::new_in(std::env::temp_dir())?)?;
/// workbook.for_each_shared_string(|s| builder.push(s))?;
/// workbook.with_shared_strings(Box::new(builder.finish()?));
///
/// workbook.export_sheet(0, std::io::sink())?;
/// # Ok::<(), libxcsv::Error>(())
/// ```
#[derive(Debug)]
pub struct StreamingSharedStrings<S = SpillFile> {
    cursor: RefCell<StoreCursor<S>>,
    ends: OffsetIndex,
    base: u64,
}

impl StreamingSharedStrings<SpillFile> {
    /// Parses `xl/sharedStrings.xml` from `reader`, spilling strings to a new
    /// temporary [`SpillFile`].
    pub fn from_xml<R: BufRead>(reader: R, max_string_bytes: usize) -> Result<Self> {
        Self::from_xml_in(reader, SpillFile::new()?, max_string_bytes)
    }
}

impl<S: Read + Write + Seek> StreamingSharedStrings<S> {
    /// Starts an empty table that spills into `store`, beginning at the
    /// store's current position. Feed it with
    /// [`StreamingSharedStringsBuilder::push`].
    pub fn builder(mut store: S) -> Result<StreamingSharedStringsBuilder<S>> {
        let base = store.stream_position()?;
        Ok(StreamingSharedStringsBuilder {
            writer: BufWriter::with_capacity(STREAM_WRITE_BUFFER, store),
            ends: OffsetIndex::Narrow(Vec::new()),
            written: 0,
            base,
        })
    }

    /// Parses `xl/sharedStrings.xml` from `reader`, spilling strings into
    /// `store`.
    pub fn from_xml_in<R: BufRead>(reader: R, store: S, max_string_bytes: usize) -> Result<Self> {
        let mut builder = Self::builder(store)?;
        parse_shared_strings(reader, max_string_bytes, |s| builder.push(s))?;
        builder.finish()
    }
}

impl<S> StreamingSharedStrings<S> {
    /// Number of strings in the table.
    pub fn len(&self) -> usize {
        self.ends.len()
    }

    /// Whether the table is empty.
    pub fn is_empty(&self) -> bool {
        self.ends.len() == 0
    }

    /// Heap memory held by the offset index, in bytes.
    pub fn index_heap_bytes(&self) -> usize {
        self.ends.heap_bytes()
    }
}

impl<S: Read + Seek> SharedStringResolver for StreamingSharedStrings<S> {
    fn resolve(&self, index: u32) -> Result<Cow<'_, str>> {
        let i = index as usize;
        let Some(end) = self.ends.get(i) else {
            return Ok(Cow::Borrowed(""));
        };
        let start = if i == 0 { 0 } else { self.ends.get(i - 1).unwrap_or(0) };
        let len = (end - start) as usize;
        if len == 0 {
            return Ok(Cow::Borrowed(""));
        }

        let mut bytes = Vec::with_capacity(len);
        self.cursor
            .borrow_mut()
            .read_at(self.base + start, len, &mut bytes)?;

        String::from_utf8(bytes)
            .map(Cow::Owned)
            .map_err(|e| Error::Io(io::Error::new(io::ErrorKind::InvalidData, e)))
    }
}

/// Incrementally fills a [`StreamingSharedStrings`] table.
///
/// Created by [`StreamingSharedStrings::builder`]; typically fed from
/// [`crate::Workbook::for_each_shared_string`].
#[derive(Debug)]
pub struct StreamingSharedStringsBuilder<S: Write> {
    writer: BufWriter<S>,
    ends: OffsetIndex,
    written: u64,
    base: u64,
}

impl<S: Read + Write + Seek> StreamingSharedStringsBuilder<S> {
    /// Appends the next string (index = number of strings pushed so far).
    pub fn push(&mut self, s: &str) -> Result<()> {
        self.writer.write_all(s.as_bytes())?;
        self.written += s.len() as u64;
        self.ends.push(self.written);
        Ok(())
    }

    /// Flushes the store and returns the finished resolver.
    pub fn finish(self) -> Result<StreamingSharedStrings<S>> {
        let Self { writer, mut ends, base, .. } = self;
        let mut store = writer.into_inner().map_err(|e| Error::Io(e.into_error()))?;
        store.flush()?;
        store.seek(SeekFrom::Start(base))?;
        ends.shrink_to_fit();
        debug!(
            string_count = ends.len(),
            index_bytes = ends.heap_bytes(),
            "Spilled shared strings to store"
        );
        Ok(StreamingSharedStrings {
            cursor: RefCell::new(StoreCursor::new(store, base)),
            ends,
            base,
        })
    }
}

/// A temporary file used as the default [`StreamingSharedStrings`] store.
///
/// Created with a unique name in [`std::env::temp_dir`] (or a directory you
/// choose) and removed automatically: on Unix the path is unlinked right after
/// creation, so nothing is left behind even if the process crashes; elsewhere
/// it is deleted on drop.
#[derive(Debug)]
pub struct SpillFile {
    file: File,
    /// Path still to delete on drop (non-Unix only).
    path: Option<PathBuf>,
}

impl SpillFile {
    /// Creates a spill file in the system temporary directory.
    pub fn new() -> io::Result<Self> {
        Self::new_in(std::env::temp_dir())
    }

    /// Creates a spill file in `dir`.
    pub fn new_in(dir: impl AsRef<Path>) -> io::Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = dir.as_ref();
        loop {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let name = format!(
                "libxcsv-sst-{}-{}-{}.tmp",
                std::process::id(),
                nanos,
                COUNTER.fetch_add(1, Ordering::Relaxed)
            );
            let path = dir.join(name);
            match OpenOptions::new().read(true).write(true).create_new(true).open(&path) {
                Ok(file) => {
                    #[cfg(unix)]
                    {
                        std::fs::remove_file(&path)?;
                        return Ok(Self { file, path: None });
                    }
                    #[cfg(not(unix))]
                    return Ok(Self { file, path: Some(path) });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }
}

impl Drop for SpillFile {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Read for SpillFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.file.read(buf)
    }
}

impl Write for SpillFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl Seek for SpillFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

/// Parses `xl/sharedStrings.xml` into an [`InMemorySharedStrings`] resolver.
pub(crate) fn read_shared_strings<R: BufRead>(
    reader: R,
    max_string_bytes: usize,
) -> Result<InMemorySharedStrings> {
    let mut strings = Vec::new();
    parse_shared_strings(reader, max_string_bytes, |s| {
        strings.push(s.to_owned());
        Ok(())
    })?;
    Ok(InMemorySharedStrings::from_table(strings))
}

/// Streams each `<si>` entry of `xl/sharedStrings.xml` to `f`, in index
/// order. Returns the number of entries.
///
/// `max_string_bytes` bounds the size of a single entry; larger entries fail
/// with [`Error::LimitExceeded`] rather than being truncated.
#[instrument(level = "debug", skip(reader, f))]
pub(crate) fn parse_shared_strings<R: BufRead>(
    reader: R,
    max_string_bytes: usize,
    mut f: impl FnMut(&str) -> Result<()>,
) -> Result<usize> {
    let mut xml = Reader::from_reader(reader);
    let mut buf = Vec::new();
    let mut count = 0usize;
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
            Ok(Event::Empty(e)) => {
                // `<si/>` is a valid (empty) entry and still takes an index.
                if tag_eq_ignore_case(e.name().as_ref(), "si") {
                    f("")?;
                    count += 1;
                }
            }
            Ok(Event::End(e)) => {
                if tag_eq_ignore_case(e.name().as_ref(), "si") {
                    f(&current)?;
                    count += 1;
                    in_si = false;
                }
            }
            Ok(Event::Text(t)) => {
                if in_si {
                    // Due to quick-xml 0.38.3 (i assume 0.37+)
                    // The config is unescaping everything way too early.
                    // So we have reverted to 0.31.0 to have a functioning parser
                    // to show correct characters like angle brackets.
                    let text = t
                        .unescape()
                        .map_err(|e| Error::Xml { part: "sharedStrings", source: e })?;
                    let new_len = current.len() + text.len();
                    if new_len > max_string_bytes {
                        return Err(Error::LimitExceeded {
                            limit: "shared string size",
                            value: new_len as u64,
                            max: max_string_bytes as u64,
                        });
                    }
                    current.push_str(&text);
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(Error::Xml { part: "sharedStrings", source: e }),
            _ => {}
        }
        buf.clear();
    }
    debug!(string_count = count, "Parsed shared strings");
    Ok(count)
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
    use std::io::Cursor;

    const SST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="5" uniqueCount="5">
    <si><t>hello</t></si>
    <si><t></t></si>
    <si/>
    <si><r><t>rich </t></r><r><t>text &amp; &lt;tags&gt;</t></r></si>
    <si><t>ünïcødé ✓</t></si>
</sst>"#;

    #[test]
    fn resolves_leniently() {
        let table = InMemorySharedStrings::from_table(vec!["hello".to_string()]);
        assert_eq!(table.resolve(0).unwrap(), "hello");
        assert_eq!(table.resolve(99).unwrap(), "");
    }

    fn assert_table(r: &dyn SharedStringResolver) {
        assert_eq!(r.resolve(0).unwrap(), "hello");
        assert_eq!(r.resolve(1).unwrap(), "");
        assert_eq!(r.resolve(2).unwrap(), "");
        assert_eq!(r.resolve(3).unwrap(), "rich text & <tags>");
        assert_eq!(r.resolve(4).unwrap(), "ünïcødé ✓");
        assert_eq!(r.resolve(5).unwrap(), "");
        assert_eq!(r.resolve(u32::MAX).unwrap(), "");
    }

    #[test]
    fn in_memory_and_streaming_agree() {
        let mem = read_shared_strings(SST.as_bytes(), 1024).unwrap();
        assert_eq!(mem.len(), 5);
        assert_table(&mem);

        let stream = StreamingSharedStrings::from_xml(SST.as_bytes(), 1024).unwrap();
        assert_eq!(stream.len(), 5);
        assert_table(&stream);
    }

    #[test]
    fn streaming_handles_random_and_repeated_access() {
        let strings: Vec<String> = (0..2_000).map(|i| format!("value-{i}-{}", "x".repeat(i % 97))).collect();
        let mut builder = StreamingSharedStrings::builder(Cursor::new(Vec::new())).unwrap();
        for s in &strings {
            builder.push(s).unwrap();
        }
        let table = builder.finish().unwrap();
        // Forward, backward, strided and repeated lookups.
        let order = (0..2_000)
            .chain((0..2_000).rev())
            .chain((0..2_000).step_by(37))
            .chain(std::iter::repeat_n(1_234, 3));
        for i in order {
            assert_eq!(table.resolve(i as u32).unwrap(), strings[i], "index {i}");
        }
        assert_eq!(table.index_heap_bytes(), 2_000 * 4);
    }

    #[test]
    fn streaming_respects_store_start_offset() {
        let mut store = Cursor::new(b"preamble".to_vec());
        store.seek(SeekFrom::End(0)).unwrap();
        let table = StreamingSharedStrings::from_xml_in(SST.as_bytes(), store, 1024).unwrap();
        assert_table(&table);
    }

    #[test]
    fn oversized_entry_fails_explicitly() {
        let err = StreamingSharedStrings::from_xml(SST.as_bytes(), 8).unwrap_err();
        assert!(
            matches!(err, Error::LimitExceeded { limit: "shared string size", .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn offset_index_widens_past_4gib() {
        let mut index = OffsetIndex::Narrow(vec![10, u32::MAX]);
        index.push(u32::MAX as u64 + 5);
        assert!(matches!(index, OffsetIndex::Wide(_)));
        assert_eq!(index.get(0), Some(10));
        assert_eq!(index.get(1), Some(u32::MAX as u64));
        assert_eq!(index.get(2), Some(u32::MAX as u64 + 5));
    }
}
