# Changelog

## [Unreleased]

### Added

- `StreamingSharedStrings` - a `Read + Seek` shared-string resolver. Strings
  are decoded once and spilled to a store (a temporary `SpillFile` by
  default, or any `Read + Write + Seek`); only a 4-byte offset per string
  stays in memory, and lookups seek + read on demand with an adaptive
  read-ahead window. On a 200 MB string table, peak RSS drops from ~219 MB to
  ~8 MB (see [BENCHMARKS.md](BENCHMARKS.md)).
- `SharedStringsMode` and `Options::shared_strings` - choose `InMemory`
  (default, unchanged behaviour) or `Streaming`.
- `Workbook::for_each_shared_string` - streams every shared string in index
  order, with limits applied; the building block for custom resolvers.
- `SpillFile` - self-deleting temporary file used as the default store.
- `xcsv export --low-memory` - CLI switch for streaming mode.
- `examples/disk_resolver.rs` - a fully disk-backed custom resolver.
- `gen_xlsx --random-refs` and `bench_convert --stream` for benchmarking.

### Changed

- `Options` has a new public field (`shared_strings`). Code that builds
  `Options` with `..Options::default()` is unaffected; exhaustive struct
  literals must add the field.

### Fixed

- `xcsv export --delimiter` was parsed but ignored; it is now applied.
- Self-closing `<si/>` shared-string entries are now counted, so they no
  longer shift the indexes of every following string.
- The shared-string size limit is now enforced while an entry is being
  accumulated, not only once it is complete.

## [0.2.1] — 2026-12-03

Docs-only refresh: neutralized README (removed the calamine comparison),
replaced em-dashes with regular dashes across the README, CHANGELOG,
BENCHMARKS, crate docs, and examples. No code changes.

[0.2.1]: https://github.com/mikkurogue/libxcsv/releases/tag/v0.2.1

## [0.2.0] — 2026-12-03

**Storage-agnostic streaming engine.** libxcsv now accepts any `Read + Seek`
input and writes to any `Write` output - no filesystem assumption, no async
runtime, no cloud SDKs. The crate is renamed to `libxcsv` on crates.io; the
installed binary is still `xcsv`.

### Breaking changes

The free-function API is replaced by a `Workbook`-centric API. `parse_styles`,
`parse_workbook`, `parse_workbook_rels`, `read_shared_strings`, and
`export_sheet_xml_to_csv` are gone.

| libxcsv 0.1.x | libxcsv 0.2.0 |
|---|---|
| `parse_workbook_rels(reader)` + `parse_workbook(reader, &rels)` + manual ZIP plumbing | `Workbook::open(reader)?` |
| `read_shared_strings(reader)` + `parse_styles(reader)` (loaded up front) | Loaded lazily inside `Workbook` on first export |
| `export_sheet_xml_to_csv(reader, &strings, &styles, is_1904, path, b',')` | `workbook.export_sheet_to_path(index, path)?` |
| Manual per-sheet loop over `SheetInfo` | `export_xlsx_to_path(input, out_dir, delimiter)?` |
| `anyhow::Result` everywhere | `libxcsv::Result` with typed `Error` (matchable variants) |
| `Vec<String>` shared strings, always materialized | `SharedStringResolver` trait; `InMemorySharedStrings` by default, custom resolvers via `Workbook::with_shared_strings` |

### Added

- `Workbook::open(reader)` / `open_with(reader, options)` - open from any
  `R: Read + Seek` (file, `Cursor<Vec<u8>>`, custom seekable reader over
  remote storage).
- `Workbook::export_sheet(index, writer)` - incremental CSV serialization to
  any `W: Write`; the CSV output is never materialized in memory, and a
  blocking writer provides natural backpressure.
- `SharedStringResolver` trait + `InMemorySharedStrings` default
  implementation. Out-of-range string indexes resolve to an empty string
  (lenient, matching 0.1.x output).
- `Options` - delimiter, per-stage buffer sizes (256 KiB default), and
  `Limits`: decompressed part size, cell size, shared-string size, row/column
  bounds, XML nesting depth, and sheet count. Every limit fails explicitly
  with `Error::LimitExceeded`; data is never silently truncated.
- Typed `Error` enum (`Xml`, `Zip`, `Io`, `Csv`, `MissingPart`,
  `UnknownSheet`, `LimitExceeded`).
- `examples/channel_writer.rs` - runnable sync→async bridge: bounded
  `tokio::sync::mpsc` channel, backpressure, cancellation, and failure
  propagation in both directions. `tokio` is a dev-dependency only; the
  library itself has no runtime dependency.
- `examples/gen_xlsx.rs` + `examples/bench_convert.rs` and
  [BENCHMARKS.md](BENCHMARKS.md): converting a 200,000-row worksheet into a
  30 MB CSV peaks at ~1.2 MB RSS; the shared-string table is the dominant
  memory cost and is now swappable.

### Changed

- `sharedStrings.xml` and `styles.xml` load lazily on first export and are
  cached - listing sheets never pays for them.
- ZIP entry reads, XML parsing, and CSV writing each use a configurable
  256 KiB buffer (previously 8 KiB defaults).
- README rewritten library-first; CLI documentation demoted to a section.

### CLI (unchanged surface)

`xcsv list` and `xcsv export -o DIR [--delimiter "," | ";"]` behave exactly as
in 0.1.x, now powered by the same `Workbook` API the library exposes.

[0.2.0]: https://github.com/mikkurogue/libxcsv/releases/tag/v0.2.0
