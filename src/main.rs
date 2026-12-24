use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tracing::{debug, info, instrument};
use tracing_subscriber::{EnvFilter, fmt, prelude::*};

// Import from the library
use libxcsv::{Options, SharedStringsMode, Workbook};

#[derive(Parser, Debug)]
#[command(name = "xcsv", author, version, about = "Convert XLSX sheets to CSV", long_about = None)]
struct Cli {
    /// Path to the .xlsx file
    #[arg(value_name = "XLSX_PATH")]
    xlsx_path: PathBuf,

    /// Enable debug tracing output
    #[arg(long, global = true)]
    trace: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug, Clone)]
enum Command {
    /// List sheet names in the workbook
    List,
    /// Export all sheets to CSV files in output directory
    Export {
        /// Output directory (created if missing)
        #[arg(short, long, value_name = "DIR", default_value = ".")]
        out_dir: PathBuf,
        /// CSV delimiter character
        #[arg(short, long, value_name = "DELIMITER", default_value = ",", value_parser = parse_delimiter)]
        delimiter: u8,
        /// Spill shared strings to a temporary file instead of holding them in
        /// memory (lower peak memory for workbooks with large string tables)
        #[arg(long)]
        low_memory: bool,
    },
}

#[instrument(level = "debug", skip_all)]
fn parse_args() -> Cli {
    Cli::parse()
}

fn parse_delimiter(s: &str) -> Result<u8, String> {
    match s {
        "," => Ok(b','),
        ";" => Ok(b';'),
        _ => Err(format!(
            "Invalid delimiter '{}'. Supported delimiters: ',' (comma) or ';' (semicolon)",
            s
        )),
    }
}

#[instrument(level = "debug", skip(path), fields(path = %path.display()))]
fn open_workbook(path: &Path, options: Options) -> Result<Workbook<BufReader<File>>> {
    debug!("Opening XLSX file");
    let file = File::open(path).with_context(|| format!("Failed to open {:?}", path))?;
    let workbook = Workbook::open_with(BufReader::new(file), options)
        .context("Failed to read XLSX archive")?;
    debug!(sheet_count = workbook.sheets().len(), "Opened XLSX archive");
    Ok(workbook)
}

fn main() -> Result<()> {
    let cli = parse_args();

    // Initialize tracing based on --trace flag
    // Logs go to stderr to not interfere with stdout output
    let filter = if cli.trace {
        EnvFilter::new("libxcsv=debug")
    } else {
        EnvFilter::new("libxcsv=warn")
    };

    tracing_subscriber::registry()
        .with(fmt::layer().with_writer(std::io::stderr))
        .with(filter)
        .init();

    info!(xlsx_path = %cli.xlsx_path.display(), "Starting xcsv");
    let options = match cli.command {
        Command::List => Options::default(),
        Command::Export {
            delimiter,
            low_memory,
            ..
        } => Options {
            delimiter,
            shared_strings: if low_memory {
                SharedStringsMode::Streaming
            } else {
                SharedStringsMode::InMemory
            },
            ..Options::default()
        },
    };
    let mut workbook = open_workbook(&cli.xlsx_path, options)?;

    let sheet_names: Vec<String> = workbook.sheets().iter().map(|s| s.name.clone()).collect();

    match cli.command {
        Command::List => {
            info!(sheet_count = sheet_names.len(), "Found sheets");
            for name in &sheet_names {
                println!("{}", name);
            }
        }
        Command::Export {
            out_dir, delimiter, ..
        } => {
            info!(out_dir = %out_dir.display(), delimiter = ?char::from(delimiter), sheet_count = sheet_names.len(), "Exporting sheets");
            std::fs::create_dir_all(&out_dir).context("create output directory")?;

            for (index, (name, filename)) in
                sheet_names.iter().zip(workbook.csv_filenames()).enumerate()
            {
                debug!(sheet_name = %name, "Exporting sheet");
                let out_path = out_dir.join(filename);
                workbook
                    .export_sheet_to_path(index, &out_path)
                    .with_context(|| format!("exporting sheet {}", name))?;
                info!(output = %out_path.display(), "Wrote CSV");
            }
        }
    }
    Ok(())
}
