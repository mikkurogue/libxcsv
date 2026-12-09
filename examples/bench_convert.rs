//! Converts one worksheet and reports elapsed time, bytes produced, and peak
//! RSS - a lightweight, self-contained benchmark runner.
//!
//! Usage:
//!
//! ```text
//! cargo run --release --example bench_convert -- <file.xlsx> [--write out.csv] [--stream]
//! ```
//!
//! `--stream` uses `SharedStringsMode::Streaming` (strings spilled to a
//! temporary file) instead of the default in-memory table.
//!
//! Peak RSS is read from `/proc/self/status` (`VmHWM`), so it reflects the
//! whole process high-water mark, including ZIP decompression and the
//! shared-string table.

use std::io::Write;
use std::time::Instant;

/// A writer that counts bytes and discards them.
struct CountingSink(usize);

impl Write for CountingSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Peak resident set size in KiB (Linux `/proc/self/status`).
fn peak_rss_kib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find_map(|l| l.strip_prefix("VmHWM:"))
        .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
}

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .ok_or_else(|| anyhow::anyhow!("usage: bench_convert <file.xlsx> [--write out.csv] [--stream]"))?;
    let mut out_path = None;
    let mut mode = libxcsv::SharedStringsMode::InMemory;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--write" => out_path = Some(args.next().expect("--write requires a path")),
            "--stream" => mode = libxcsv::SharedStringsMode::Streaming,
            other => anyhow::bail!("unknown argument: {other}"),
        }
    }

    let rss_before = peak_rss_kib().unwrap_or(0);
    let start = Instant::now();

    let file = std::fs::File::open(&path)?;
    let options = libxcsv::Options {
        shared_strings: mode,
        ..libxcsv::Options::default()
    };
    let mut workbook = libxcsv::Workbook::open_with(std::io::BufReader::new(file), options)?;

    let (bytes, rows_written_to) = match out_path {
        Some(out) => {
            let file = std::fs::File::create(&out)?;
            let writer = std::io::BufWriter::new(file);
            workbook.export_sheet(0, writer)?;
            (0, out)
        }
        None => {
            let mut sink = CountingSink(0);
            workbook.export_sheet(0, &mut sink)?;
            (sink.0, String::from("<counting sink>"))
        }
    };

    let elapsed = start.elapsed();
    println!(
        "file={} mode={:?} elapsed_ms={} bytes={} rows_written_to={} peak_rss_kib={} (delta_kib={})",
        path,
        mode,
        elapsed.as_millis(),
        bytes,
        rows_written_to,
        peak_rss_kib().unwrap_or(0),
        peak_rss_kib().unwrap_or(0).saturating_sub(rss_before),
    );
    Ok(())
}
