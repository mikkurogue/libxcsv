# libxcsv

[![build](https://github.com/mikkurogue/libxcsv/actions/workflows/rust.yml/badge.svg)](https://github.com/mikkurogue/libxcsv/actions/workflows/rust.yml)

**A streaming XLSX→CSV conversion engine.** `Read + Seek` in, `Write` out, bounded memory, synchronous - no async runtime, no cloud SDKs.

libxcsv does one job and does it at scale: convert Excel `.xlsx` worksheets to CSV without ever materializing a worksheet or a CSV file in memory. The [`xcsv` CLI](#cli) is a thin consumer of the same library - it exists to prove the API is pleasant.

## Why libxcsv

- **Streaming end to end.** Worksheet XML is parsed event-by-event and CSV records are written incrementally. Neither the worksheet nor the CSV output is ever built in memory: converting a 30 MB CSV costs about a megabyte of RAM ([benchmarks](BENCHMARKS.md)).
- **Storage-agnostic.** Open a workbook from any `Read + Seek` - a file, an in-memory `Cursor`, or your own seekable reader over S3, Azure Blob, or HTTP. Export to any `Write` - files, buffers, sockets, bounded-channel upload streams. Storage adapters live in *your* application, not in this crate.
- **Synchronous and runtime-free.** No Tokio, no async traits, no executor. Drop it into `spawn_blocking`, a thread pool, or plain `main()`.
- **Backpressure is native.** Conversion writes through your `Write` implementation. When your writer blocks - a full channel, a slow socket - conversion stops. A slow consumer can never grow an unbounded queue.
- **Configurable resource limits.** Decompressed part size, cell size, shared-string size, XML nesting depth, worksheet dimensions, and sheet count are all bounded. Limits fail explicitly; data is never silently truncated.
- **Small dependency tree.** `zip`, `quick-xml`, `csv`, `chrono`, `thiserror`. Nothing else.

## Quick start

```toml
[dependencies]
libxcsv = "0.4"
```

Convert an entire workbook, one CSV per sheet:

```rust
use libxcsv::export_xlsx_to_path;

let written = export_xlsx_to_path("input.xlsx", "out/", b',')?;
```

Or drive it yourself - from any seekable reader, to any writer:

```rust
use libxcsv::Workbook;

// From a file (a Cursor<Vec<u8>> or custom Read + Seek works identically):
let file = std::fs::File::open("input.xlsx")?;
let mut workbook = Workbook::open(std::io::BufReader::new(file))?;

// To an in-memory buffer:
let mut csv_bytes = Vec::new();
workbook.export_sheet(0, &mut csv_bytes)?;
```

The workbook API exposes sheets by index, loads shared strings and styles lazily (listing sheets never pays for them), and accepts configuration:

```rust
use libxcsv::{Limits, Options, Workbook};

let options = Options {
    delimiter: b';',
    limits: Limits {
        max_cell_bytes: 256 * 1024, // tighten or loosen any limit
        ..Limits::default()
    },
    ..Options::default()
};

let mut workbook = Workbook::open_with(std::io::BufReader::new(file), options)?;
workbook.export_sheet(0, std::io::stdout())?;
```

## Memory characteristics

libxcsv does not claim constant memory for arbitrary XLSX files - that would be dishonest. Here is what actually scales with what:

| Component | Scales with |
|---|---|
| ZIP central directory | Number of archive entries |
| Worksheet conversion | Configured buffers (256 KiB/stage by default) + the current row and cell - **not** sheet or CSV size |
| Shared strings, `InMemory` (default) | **Total size of all unique strings in the workbook** |
| Shared strings, `Streaming` | Number of unique strings (4 bytes each) + a 16 KiB read window - **not** their size |
| CSV output | Never materialized - written incrementally |

The shared-string table (`xl/sharedStrings.xml`) is the one cost that can dominate, so how it is resolved is pluggable via the [`SharedStringResolver`] trait. See [BENCHMARKS.md](BENCHMARKS.md) for measured numbers.

## Shared strings

There are three ways to resolve shared strings. All three produce identical output.

### In memory (default)

The whole table is loaded into RAM. Lookups are the fastest, and memory grows with the total size of the strings. Nothing to configure:

```rust
let mut workbook = libxcsv::Workbook::open(reader)?; // SharedStringsMode::InMemory
```

### Streaming (`Read + Seek`)

Strings are decoded once and spilled to a temporary file. Only a 4-byte offset per string stays in memory, and each lookup seeks to the string and reads it on demand. On a 200 MB string table this cuts peak memory from ~219 MB to ~8 MB, at 1.0-1.7x the conversion time depending on access pattern.

```rust
use libxcsv::{Options, SharedStringsMode, Workbook};

let options = Options {
    shared_strings: SharedStringsMode::Streaming,
    ..Options::default()
};
let mut workbook = Workbook::open_with(reader, options)?;
workbook.export_sheet(0, writer)?;
```

The CLI equivalent is `xcsv input.xlsx export --low-memory`.

The spill file goes to the system temp directory and is deleted automatically. If your temp directory is RAM-backed (e.g. `tmpfs`), or you want the spill on a specific volume, pick the store yourself. Any `Read + Write + Seek` works:

```rust
use libxcsv::{SpillFile, StreamingSharedStrings};

let mut builder = StreamingSharedStrings::builder(SpillFile::new_in("/mnt/scratch")?)?;
workbook.for_each_shared_string(|s| builder.push(s))?;
workbook.with_shared_strings(Box::new(builder.finish()?));
```

> Why not seek inside the `.xlsx` directly? `sharedStrings.xml` is almost always deflate-compressed, and a deflate stream cannot be seeked into - every lookup would have to decompress from the start of the part. Decoding once into a seekable store makes each lookup O(1).

### Custom resolver

Implement [`SharedStringResolver`], fill it from `Workbook::for_each_shared_string` (which streams every entry in index order, with limits applied), and install it with `Workbook::with_shared_strings`. `resolve` takes `&self`, so use interior mutability (`RefCell`) for file handles or caches.

A store-on-disk example that keeps the offset index on disk too, so it uses no per-string memory at all:

```rust
use std::{borrow::Cow, cell::RefCell, fs::File, io::{BufWriter, Read, Seek, SeekFrom, Write}};
use libxcsv::SharedStringResolver;

struct DiskSharedStrings {
    data: RefCell<File>,  // strings, back to back
    index: RefCell<File>, // u64 LE end offset per string
    count: u32,
}

impl SharedStringResolver for DiskSharedStrings {
    fn resolve(&self, i: u32) -> libxcsv::Result<Cow<'_, str>> {
        if i >= self.count {
            return Ok(Cow::Borrowed("")); // out of range: lenient, like the built-ins
        }
        let mut idx = self.index.borrow_mut();
        let mut buf = [0u8; 8];
        let start = if i == 0 { 0 } else {
            idx.seek(SeekFrom::Start((i as u64 - 1) * 8))?;
            idx.read_exact(&mut buf)?;
            u64::from_le_bytes(buf)
        };
        idx.seek(SeekFrom::Start(i as u64 * 8))?;
        idx.read_exact(&mut buf)?;
        let end = u64::from_le_bytes(buf);

        let mut bytes = vec![0u8; (end - start) as usize];
        let mut data = self.data.borrow_mut();
        data.seek(SeekFrom::Start(start))?;
        data.read_exact(&mut bytes)?;
        String::from_utf8(bytes)
            .map(Cow::Owned)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e).into())
    }
}

// Fill both files from the workbook, then install the resolver.
let (mut data, mut index) = (BufWriter::new(data_file), BufWriter::new(index_file));
let (mut end, mut count) = (0u64, 0u32);
workbook.for_each_shared_string(|s| {
    data.write_all(s.as_bytes())?;
    end += s.len() as u64;
    index.write_all(&end.to_le_bytes())?;
    count += 1;
    Ok(())
})?;
workbook.with_shared_strings(Box::new(DiskSharedStrings {
    data: RefCell::new(data.into_inner().map_err(|e| e.into_error())?),
    index: RefCell::new(index.into_inner().map_err(|e| e.into_error())?),
    count,
}));
workbook.export_sheet(0, writer)?;
```

The complete, runnable version is [`examples/disk_resolver.rs`](examples/disk_resolver.rs).

## Async integration

libxcsv is synchronous; async systems integrate it with `spawn_blocking` and a bounded channel. `examples/channel_writer.rs` is a complete, runnable bridge:

```text
tokio runtime ── upload task ── bounded mpsc receiver
                                     │
                     spawn_blocking worker
                                     │
                              ChannelWriter (fills 256 KiB chunks)
                                     │
                       Workbook::export_sheet
```

- When the upload can't keep up, `blocking_send` blocks the worker - **backpressure**.
- If the upload fails or the client disconnects, the receiver drops and the writer errors, aborting the conversion - **cancellation**.
- Conversion never runs on a runtime worker thread.

```rust
tokio::task::spawn_blocking(move || {
    let mut workbook = libxcsv::Workbook::open(reader)?;
    workbook.export_sheet(0, &mut ChannelWriter::new(tx))?;
    writer.finish()
});
```

## CLI

The `xcsv` binary is installed alongside the library (`cargo install libxcsv` installs a binary named `xcsv`).

```bash
# List sheet names
xcsv input.xlsx list

# Export all sheets to CSV files (one per sheet, lowercase_underscore names)
xcsv input.xlsx export -o out/

# Semicolon delimiter (European locales)
xcsv input.xlsx export -o out/ --delimiter ";"

# Low-memory mode: spill shared strings to a temp file instead of RAM
xcsv input.xlsx export -o out/ --low-memory
```

Behaviour notes:

- Sheet names that normalize to the same CSV filename receive numeric suffixes so each sheet is exported separately
- The output matches `qsv excel` byte for byte, apart from the two cases below. `tests/qsv_parity.rs` checks it, also against your own workbooks
- Dates are written as `2023-01-01`, with a time only when the cell has one (`2023-01-01 08:30:00`). Excel dates have no time zone, so none is written
- Elapsed time (`[h]:mm`) is written as an ISO 8601 duration (`PT129600S`)
- The first row is the header: dates in it are written as their serial number
- Numbers use the shortest text for the same value (`280.02999999999997` → `280.03`)
- Booleans are `true` and `false`, errors are written as Excel shows them (`#N/A`)
- Formula cells give their last calculated result, or an empty field if the file has none
- Blank rows and columns around the data are left out, those in between are kept, and all rows have the same number of fields. To find the columns, the start of each sheet is read twice, or all of it if its `<dimension>` is missing or larger than the data

Different from qsv on purpose:

- Whole numbers with more digits than an `f64` can hold keep every digit; qsv rounds them
- An unknown error value or shared-string index does not fail the sheet

## Limits and guarantees

- Only `.xlsx` (Office Open XML) is supported; legacy `.xls` is not
- Date detection is style-based (built-in and custom `numFmt` heuristics)
- Cells referencing an out-of-range shared-string index resolve to an empty string (lenient)
- All resource limits fail explicitly with a typed error - nothing is ever truncated silently
- Defaults are generous multiples of Excel's own maxima (1,048,576 rows × 16,384 columns, 32,767 chars/cell), so ordinary workbooks never hit them

## Roadmap

- More sheet-selection ergonomics on the `Workbook` API

Storage, async, and cloud integrations are intentionally **not** on this roadmap - they belong to consuming applications.

## License

MIT

[`SharedStringResolver`]: https://docs.rs/libxcsv/latest/libxcsv/trait.SharedStringResolver.html
