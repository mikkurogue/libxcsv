//! Generates synthetic XLSX files for benchmarks and fixtures.
//!
//! Usage:
//!
//! ```text
//! cargo run --release --example gen_xlsx -- --rows 100000 --cols 8 --strings 5000 --out big.xlsx
//! cargo run --example gen_xlsx -- --rows 10 --cols 3 --strings 3 --out tests/fixtures/simple.xlsx
//! ```

use std::fmt::Write as _;
use std::io::Write;

use clap::Parser;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

#[derive(Parser, Debug)]
#[command(about = "Generate a synthetic XLSX file")]
struct Args {
    /// Data rows (plus one header row)
    #[arg(long, default_value_t = 1_000)]
    rows: u32,
    /// Columns per row
    #[arg(long, default_value_t = 8)]
    cols: u32,
    /// Number of unique shared strings
    #[arg(long, default_value_t = 1_000)]
    strings: u32,
    /// Approximate size of each shared string, in bytes
    #[arg(long, default_value_t = 32)]
    cell_bytes: usize,
    /// Every Nth cell becomes a string cell (1 = all strings, 2 = half, ...)
    #[arg(long, default_value_t = 2)]
    string_every: u32,
    /// Reference shared strings in pseudo-random order (worst case for
    /// on-demand resolvers) instead of a fixed stride
    #[arg(long)]
    random_refs: bool,
    /// Output path
    #[arg(short, long, default_value = "gen.xlsx")]
    out: String,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let file = std::fs::File::create(&args.out)?;
    let mut zip = ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    // Shared strings: unique, deterministic, padded to ~cell_bytes.
    let pad = args.cell_bytes.saturating_sub(16).max(1);
    zip.start_file("xl/sharedStrings.xml", options)?;
    zip.write_all(br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#)?;
    write!(
        zip,
        r#"<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="{}" uniqueCount="{}">"#,
        args.strings, args.strings
    )?;
    let chunk = [b'a'; 4096];
    for i in 0..args.strings {
        write!(zip, "<si><t>str_{:08}_", i)?;
        let mut written = 0usize;
        while written < pad {
            let n = (pad - written).min(chunk.len());
            zip.write_all(&chunk[..n])?;
            written += n;
        }
        write!(zip, "</t></si>")?;
    }
    zip.write_all(b"</sst>")?;

    zip.start_file("xl/_rels/workbook.xml.rels", options)?;
    zip.write_all(br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#)?;

    zip.start_file("xl/workbook.xml", options)?;
    zip.write_all(br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
<sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#)?;

    // Worksheet XML: header row of shared-string refs, then alternating
    // string/numeric cells. Written incrementally so huge row counts do not
    // require materializing the whole part.
    zip.start_file("xl/worksheets/sheet1.xml", options)?;
    zip.write_all(br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#)?;
    write!(
        zip,
        r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>"#
    )?;

    let mut row_xml = String::with_capacity(64 * 1024);
    for row in 0..=args.rows {
        row_xml.clear();
        let _ = write!(row_xml, r#"<row r="{}">"#, row + 1);
        for col in 0..args.cols {
            let cell_ref = cell_ref(row + 1, col + 1);
            if row == 0 || (col % args.string_every.max(1)) == 0 {
                // Shared-string cell
                let idx = if row == 0 {
                    col
                } else if args.random_refs {
                    // splitmix-style hash: deterministic, well spread.
                    let mut z = ((row as u64) << 32 | col as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                    ((z ^ (z >> 31)) % args.strings as u64) as u32
                } else {
                    (row * 31 + col) % args.strings
                };
                let _ = write!(row_xml, r#"<c r="{}" t="s"><v>{}</v></c>"#, cell_ref, idx);
            } else {
                let value = row as f64 * 1.5 + col as f64;
                let _ = write!(row_xml, r#"<c r="{}"><v>{}</v></c>"#, cell_ref, value);
            }
        }
        row_xml.push_str("</row>");
        zip.write_all(row_xml.as_bytes())?;
    }
    zip.write_all(b"</sheetData></worksheet>")?;

    zip.finish()?;
    eprintln!("wrote {}", args.out);
    Ok(())
}

/// 1-based (row, col) → A1-style reference.
fn cell_ref(row: u32, col: u32) -> String {
    let mut col = col;
    let mut letters = Vec::new();
    while col > 0 {
        letters.push(b'A' + ((col - 1) % 26) as u8);
        col = (col - 1) / 26;
    }
    letters.reverse();
    format!("{}{}", String::from_utf8(letters).unwrap(), row)
}
