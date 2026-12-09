//! A custom, fully disk-backed `SharedStringResolver`.
//!
//! Unlike the built-in `StreamingSharedStrings` (strings on disk, offset index
//! in memory), this resolver keeps *both* on disk: a data file with the
//! strings back-to-back and an index file of fixed-width `u64` end offsets.
//! Memory use is constant regardless of string count, at the cost of an extra
//! read per lookup.
//!
//! Usage:
//!
//! ```text
//! cargo run --release --example disk_resolver -- <file.xlsx> <work-dir>
//! ```

use std::borrow::Cow;
use std::cell::RefCell;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use libxcsv::{SharedStringResolver, Workbook};

/// Strings on disk, index on disk. `resolve` takes `&self`, so the file
/// handles live in `RefCell`s.
struct DiskSharedStrings {
    data: RefCell<File>,
    index: RefCell<File>,
    count: u32,
}

/// Writes strings to `<dir>/strings.bin` and their end offsets to
/// `<dir>/strings.idx`.
struct DiskSharedStringsWriter {
    data: BufWriter<File>,
    index: BufWriter<File>,
    end: u64,
    count: u32,
}

impl DiskSharedStringsWriter {
    fn create(dir: &Path) -> std::io::Result<Self> {
        let open = |name| {
            File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(dir.join(name))
        };
        Ok(Self {
            data: BufWriter::new(open("strings.bin")?),
            index: BufWriter::new(open("strings.idx")?),
            end: 0,
            count: 0,
        })
    }

    fn push(&mut self, s: &str) -> libxcsv::Result<()> {
        self.data.write_all(s.as_bytes())?;
        self.end += s.len() as u64;
        self.index.write_all(&self.end.to_le_bytes())?;
        self.count += 1;
        Ok(())
    }

    fn finish(self) -> libxcsv::Result<DiskSharedStrings> {
        let data = self.data.into_inner().map_err(|e| e.into_error())?;
        let index = self.index.into_inner().map_err(|e| e.into_error())?;
        Ok(DiskSharedStrings {
            data: RefCell::new(data),
            index: RefCell::new(index),
            count: self.count,
        })
    }
}

impl SharedStringResolver for DiskSharedStrings {
    fn resolve(&self, index: u32) -> libxcsv::Result<Cow<'_, str>> {
        if index >= self.count {
            return Ok(Cow::Borrowed("")); // lenient, like the built-ins
        }
        // Entry i holds the end offset; the start is entry i-1 (or 0).
        let mut offsets = [0u8; 16];
        let mut idx = self.index.borrow_mut();
        let (start, end) = if index == 0 {
            idx.seek(SeekFrom::Start(0))?;
            idx.read_exact(&mut offsets[8..])?;
            (0, u64::from_le_bytes(offsets[8..].try_into().unwrap()))
        } else {
            idx.seek(SeekFrom::Start((index as u64 - 1) * 8))?;
            idx.read_exact(&mut offsets)?;
            (
                u64::from_le_bytes(offsets[..8].try_into().unwrap()),
                u64::from_le_bytes(offsets[8..].try_into().unwrap()),
            )
        };

        let mut bytes = vec![0u8; (end - start) as usize];
        let mut data = self.data.borrow_mut();
        data.seek(SeekFrom::Start(start))?;
        data.read_exact(&mut bytes)?;
        String::from_utf8(bytes)
            .map(Cow::Owned)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e).into())
    }
}

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let usage = "usage: disk_resolver <file.xlsx> <work-dir>";
    let input = args.next().ok_or_else(|| anyhow::anyhow!(usage))?;
    let work_dir = args.next().ok_or_else(|| anyhow::anyhow!(usage))?;
    std::fs::create_dir_all(&work_dir)?;

    let mut workbook = Workbook::open(std::io::BufReader::new(File::open(&input)?))?;

    // Feed every shared string into the disk store, then install it.
    let mut writer = DiskSharedStringsWriter::create(Path::new(&work_dir))?;
    workbook.for_each_shared_string(|s| writer.push(s))?;
    workbook.with_shared_strings(Box::new(writer.finish()?));

    workbook.export_sheet(0, std::io::stdout().lock())?;
    Ok(())
}
