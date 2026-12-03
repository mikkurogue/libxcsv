# libxcsv

[![build](https://github.com/mikkurogue/libxcsv/actions/workflows/rust.yml/badge.svg)](https://github.com/mikkurogue/libxcsv/actions/workflows/rust.yml)

**A streaming XLSX→CSV conversion engine.** `Read + Seek` in, `Write` out, bounded memory, synchronous — no async runtime, no cloud SDKs.

libxcsv does one job and does it at scale: convert Excel `.xlsx` worksheets to CSV without ever materializing a worksheet or a CSV file in memory. The [`xcsv` CLI](#cli) is a thin consumer of the same library — it exists to prove the API is pleasant.

## Why libxcsv

- **Streaming end to end.** Worksheet XML is parsed event-by-event and CSV records are written incrementally. Neither the worksheet nor the CSV output is ever built in memory: converting a 30 MB CSV costs about a megabyte of RAM ([benchmarks](BENCHMARKS.md)).
- **Storage-agnostic.** Open a workbook from any `Read + Seek` — a file, an in-memory `Cursor`, or your own seekable reader over S3, Azure Blob, or HTTP. Export to any `Write` — files, buffers, sockets, bounded-channel upload streams. Storage adapters live in *your* application, not in this crate.
- **Synchronous and runtime-free.** No Tokio, no async traits, no executor. Drop it into `spawn_blocking`, a thread pool, or plain `main()`.
- **Backpressure is native.** Conversion writes through your `Write` implementation. When your writer blocks — a full channel, a slow socket — conversion stops. A slow consumer can never grow an unbounded queue.
- **Configurable resource limits.** Decompressed part size, cell size, shared-string size, XML nesting depth, worksheet dimensions, and sheet count are all bounded. Limits fail explicitly; data is never silently truncated.
- **Small dependency tree.** `zip`, `quick-xml`, `csv`, `chrono`, `thiserror`. Nothing else.

## Why not calamine?

[calamine](https://crates.io/crates/calamine) is an excellent spreadsheet *reader* — a typed workbook model with cell values, date types, formula access, and ODS support. If you need programmatic access to spreadsheet data, use it.

But that model is exactly the wrong shape for bulk conversion. To turn a sheet into CSV with calamine, you call `worksheet_range()`, which materializes the sheet's entire used range into memory, build a data model — and then throw it away while you serialize it to CSV yourself. libxcsv skips the model entirely and streams XML events straight to the CSV writer, so memory tracks your configured buffers and the current row, not the size of the sheet.

| | calamine | libxcsv |
|---|---|---|
| Scope | General spreadsheet reader (xlsx, xls, ods; typed cells) | One job: streaming XLSX→CSV |
| Memory model | Materializes each sheet's used range | Streaming; bounded by configuration, not sheet size |
| Output | You serialize the model yourself | CSV serialization built in (quoting, delimiters, date conversion) |
| Backpressure | Not applicable — you already hold the whole range | Native — your `Write` impl blocks, conversion stops |

## Quick start

```toml
[dependencies]
libxcsv = "0.2"
```

Convert an entire workbook, one CSV per sheet:

```rust
use libxcsv::export_xlsx_to_path;

let written = export_xlsx_to_path("input.xlsx", "out/", b',')?;
```

Or drive it yourself — from any seekable reader, to any writer:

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

libxcsv does not claim constant memory for arbitrary XLSX files — that would be dishonest. Here is what actually scales with what:

| Component | Scales with |
|---|---|
| ZIP central directory | Number of archive entries |
| Worksheet conversion | Configured buffers (256 KiB/stage by default) + the current row and cell — **not** sheet or CSV size |
| Shared strings (default) | **Total size of all unique strings in the workbook** |
| CSV output | Never materialized — written incrementally |

The default shared-string strategy (`InMemorySharedStrings`) holds the whole table in RAM, matching 0.1.x behaviour. That is the one dominant cost, and it is why the [`SharedStringResolver`] trait exists: applications with very large string tables can supply a disk-backed or otherwise bounded resolver via `Workbook::with_shared_strings`. See [BENCHMARKS.md](BENCHMARKS.md) for measured numbers.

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

- When the upload can't keep up, `blocking_send` blocks the worker — **backpressure**.
- If the upload fails or the client disconnects, the receiver drops and the writer errors, aborting the conversion — **cancellation**.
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
```

Behaviour notes:

- Empty cells are preserved as empty fields based on cell coordinates
- Excel serial dates are converted to ISO 8601 (`44927.0` → `2023-01-01T00:00:00.000Z`)
- Supported cell types: shared strings, inline strings, booleans, formula results (`str`), error values (`#ERROR:...`), and numbers with date-style detection
- Row lengths may vary across the file when trailing empty cells are omitted by Excel

## Limits and guarantees

- Only `.xlsx` (Office Open XML) is supported; legacy `.xls` is not
- Date detection is style-based (built-in and custom `numFmt` heuristics)
- Cells referencing an out-of-range shared-string index resolve to an empty string (lenient, matching 0.1.x output)
- All resource limits fail explicitly with a typed error — nothing is ever truncated silently
- Defaults are generous multiples of Excel's own maxima (1,048,576 rows × 16,384 columns, 32,767 chars/cell), so ordinary workbooks never hit them

## Roadmap

- Disk-backed `SharedStringResolver` for very large string tables
- More sheet-selection ergonomics on the `Workbook` API

Storage, async, and cloud integrations are intentionally **not** on this roadmap — they belong to consuming applications.

## License

MIT

[`SharedStringResolver`]: https://docs.rs/libxcsv/latest/libxcsv/trait.SharedStringResolver.html
