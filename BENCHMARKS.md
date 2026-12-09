# Benchmarks

Measurements for the streaming conversion engine, taken with the tools in
`examples/`: `gen_xlsx` builds synthetic workbooks and `bench_convert` converts
one worksheet while recording elapsed time and peak RSS (Linux `VmHWM`, i.e.
the process-wide high-water mark - it includes ZIP decompression and the
shared-string table).

## Methodology

```bash
cargo build --release --example gen_xlsx --example bench_convert --bin xcsv

# Generate profiles
target/release/examples/gen_xlsx --rows 1000   --cols 8 --strings 1000   --cell-bytes 32   --out bench/small.xlsx
target/release/examples/gen_xlsx --rows 200000 --cols 8 --strings 5000   --cell-bytes 32   --out bench/rows-heavy.xlsx
target/release/examples/gen_xlsx --rows 50000  --cols 4 --strings 200000 --cell-bytes 1024 --string-every 1 --out bench/strings-heavy.xlsx

# Convert and measure
target/release/examples/bench_convert bench/rows-heavy.xlsx
target/release/examples/bench_convert bench/strings-heavy.xlsx --stream   # SharedStringsMode::Streaming
```

Defaults apply unless noted: 256 KiB read buffer, 256 KiB XML scratch buffer,
256 KiB CSV writer buffer, default resource limits. Numbers below were taken on
Linux x86_64; absolute times vary by machine - the *ratios* are the point.

## Results

| Profile | Input | CSV output | Elapsed | Peak RSS delta |
|---|---|---|---|---|
| small (1k rows × 8 cols) | 40 KB | 138 KB | 5 ms | ~0.6 MB |
| rows-heavy (200k rows × 8 cols) | 7.6 MB | 30 MB | 0.93 s | **1.2 MB** |
| strings-heavy (50k rows, 200k × 1 KB strings) | 2.1 MB | 204 MB | 0.35 s | **208 MB** |

### Shared-string strategies

`InMemory` (default) vs `Streaming` (strings spilled to a temp file, 4-byte
offset per string in memory). Measured on macOS arm64 with
`/usr/bin/time -l` (maximum resident set size, whole process). Each profile
comes in two variants: the generator's default strided references, and
`--random-refs`, which references strings in pseudo-random order (the worst
case for on-demand lookups).

```bash
target/release/examples/gen_xlsx --rows 50000  --cols 4 --strings 200000  --cell-bytes 1024 --string-every 1 [--random-refs] --out bench/strings-heavy.xlsx
target/release/examples/gen_xlsx --rows 200000 --cols 8 --strings 1000000 --cell-bytes 24   --string-every 1 [--random-refs] --out bench/many-small.xlsx
```

| Profile | Mode | Elapsed | Peak RSS |
|---|---|---|---|
| strings-heavy (200k × 1 KB strings) | InMemory | 0.32 s | 219 MB |
| | Streaming | 0.41 s | **8.2 MB** |
| strings-heavy, random refs | InMemory | 0.30 s | 219 MB |
| | Streaming | 0.46 s | **8.2 MB** |
| many-small (1M × 24 B strings, 1.6M lookups) | InMemory | 1.04 s | 65 MB |
| | Streaming | 1.06 s | **13 MB** |
| many-small, random refs | InMemory | 1.35 s | 65 MB |
| | Streaming | 2.25 s | **13 MB** |

Streaming memory tracks the string *count* (the 1M-string profile carries a
4 MB index), never their size. Throughput cost ranges from none (sequential
or local access, served from a 16 KiB read-ahead window) to ~1.7x (random
access to tiny strings, where every lookup is a seek + read). The spill
file's pages live in the OS page cache, not in process memory, and are
reclaimable under pressure - unless the temp directory is RAM-backed
(`tmpfs`), in which case point the spill at a disk with `SpillFile::new_in`.

## What this demonstrates

1. **Output-bounded memory.** Converting a 30 MB CSV from a 200,000-row
   worksheet costs ~1.2 MB of peak memory: memory does **not** grow with
   worksheet or CSV size. It is bounded by the configured buffers (256 KiB per
   stage), the current row, and metadata tables.

2. **The shared-string table is the dominant memory cost.** The strings-heavy
   profile uses the default `InMemorySharedStrings`, which holds the whole
   table in RAM: 204 MB of unique strings → ~208 MB peak. This is the expected
   behaviour of the in-memory strategy and is why [`SharedStringResolver`]
   exists as an abstraction - `SharedStringsMode::Streaming` trades that
   memory for resolution latency (208 MB → 8 MB, see above).

3. **Slow writers do not cause unbounded buffering.** The CSV writer flushes
   its fixed buffer into the supplied `Write`; a slow consumer blocks the
   converter instead of growing a queue. This is asserted by the
   `slow_writers_receive_only_buffered_chunks` unit test and demonstrated
   end-to-end by `examples/channel_writer.rs`.

## Reproducing

Benchmarks regenerate their inputs, so nothing large needs to be committed.
Delete `bench/` afterwards; it is git-ignored.

[`SharedStringResolver`]: https://docs.rs/libxcsv
