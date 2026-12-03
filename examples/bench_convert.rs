//! Converts one worksheet and reports elapsed time, bytes produced, and peak
//! RSS - a lightweight, self-contained benchmark runner.
//!
//! Usage:
//!
//! ```text
//! cargo run --release --example bench_convert -- <file.xlsx> [--write out.csv]
//! ```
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
        .ok_or_else(|| anyhow::anyhow!("usage: bench_convert <file.xlsx> [--write out.csv]"))?;
    let out_path = args.next().is_some_and(|a| a == "--write").then(|| args.next().expect("--write requires a path"));

    let rss_before = peak_rss_kib().unwrap_or(0);
    let start = Instant::now();

    let file = std::fs::File::open(&path)?;
    let mut workbook =
        libxcsv::Workbook::open(std::io::BufReader::new(file))?;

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
        "file={} elapsed_ms={} bytes={} rows_written_to={} peak_rss_kib={} (delta_kib={})",
        path,
        elapsed.as_millis(),
        bytes,
        rows_written_to,
        peak_rss_kib().unwrap_or(0),
        peak_rss_kib().unwrap_or(0).saturating_sub(rss_before),
    );
    Ok(())
}
