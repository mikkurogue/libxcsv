//! Demonstrates connecting libxcsv conversion output to an asynchronous
//! consumer (an "upload") through a bounded channel - the sync→async bridge.
//!
//! Architecture:
//!
//! ```text
//!   tokio runtime ── upload task ── mpsc receiver (bounded)
//!                                        │
//!                        spawn_blocking worker
//!                                        │
//!                                 ChannelWriter
//!                                        │
//!                            Workbook::export_sheet
//! ```
//!
//! Properties demonstrated:
//!
//! - **Backpressure**: the channel has capacity 2. When the (deliberately
//!   slow) upload can't keep up, `blocking_send` blocks the conversion worker
//!   - CSV chunks never accumulate without bound.
//! - **Error propagation, consumer → producer**: with `--fail-upload`, the
//!   upload task drops its receiver on the first chunk; the writer observes
//!   the closed channel and aborts the conversion with an I/O error.
//! - **Runtime hygiene**: conversion runs in `spawn_blocking`, never on a
//!   runtime worker thread.
//!
//! Usage:
//!
//! ```text
//! cargo run --example channel_writer
//! cargo run --example channel_writer -- --fail-upload
//! ```

use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use tokio::sync::mpsc;

/// Fixed chunk size sent through the channel (256 KiB target per stage).
const CHUNK_SIZE: usize = 256 * 1024;

/// A `std::io::Write` adapter that fills fixed-size chunks and pushes them
/// through a bounded `tokio::sync::mpsc` channel.
struct ChannelWriter {
    tx: mpsc::Sender<Vec<u8>>,
    chunk: Vec<u8>,
    sent_bytes: usize,
}

impl ChannelWriter {
    fn new(tx: mpsc::Sender<Vec<u8>>) -> Self {
        Self {
            tx,
            chunk: Vec::with_capacity(CHUNK_SIZE),
            sent_bytes: 0,
        }
    }

    /// Sends a completed chunk, blocking while the channel is full
    /// (backpressure), and erroring if the consumer is gone.
    fn send_chunk(&mut self) -> std::io::Result<()> {
        let chunk = std::mem::take(&mut self.chunk);
        self.tx
            .blocking_send(chunk)
            .map_err(|_| std::io::Error::other("upload consumer dropped (failed or cancelled)"))?;
        self.sent_bytes += CHUNK_SIZE;
        Ok(())
    }

    /// Flushes the final partial chunk. Call after the conversion completes.
    fn finish(mut self) -> std::io::Result<usize> {
        if !self.chunk.is_empty() {
            let chunk = std::mem::take(&mut self.chunk);
            let len = chunk.len();
            self.tx
                .blocking_send(chunk)
                .map_err(|_| std::io::Error::other("upload consumer dropped (failed or cancelled)"))?;
            self.sent_bytes += len;
        }
        Ok(self.sent_bytes)
    }
}

impl Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut consumed = 0;
        while consumed < buf.len() {
            let take = (CHUNK_SIZE - self.chunk.len()).min(buf.len() - consumed);
            self.chunk.extend_from_slice(&buf[consumed..consumed + take]);
            consumed += take;
            if self.chunk.len() == CHUNK_SIZE {
                self.send_chunk()?;
            }
        }
        Ok(consumed)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(()) // chunks are complete; nothing to flush mid-stream
    }
}

/// The async consumer: receives chunks and "uploads" them. Fails fast when
/// `fail` is set, dropping the channel to cancel the conversion.
async fn upload(mut rx: mpsc::Receiver<Vec<u8>>, fail: bool) -> std::io::Result<usize> {
    let mut total = 0usize;
    while let Some(chunk) = rx.recv().await {
        // Simulated network latency: the converter must block on this.
        tokio::time::sleep(Duration::from_millis(25)).await;
        if fail {
            return Err(std::io::Error::other("simulated upload failure"));
        }
        total += chunk.len();
    }
    Ok(total)
}

fn convert_to_uploader(fixture: PathBuf, tx: mpsc::Sender<Vec<u8>>) -> std::io::Result<usize> {
    // This closure runs in spawn_blocking, so blocking_send is legal here.
    let file = std::fs::File::open(fixture)?;
    let mut workbook = libxcsv::Workbook::open(std::io::BufReader::new(file))
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let mut writer = ChannelWriter::new(tx);
    workbook
        .export_sheet(0, &mut writer)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    writer.finish()
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let fail_upload = std::env::args().any(|arg| arg == "--fail-upload");
    let fixture =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/simple.xlsx");

    // Capacity 2: tiny on purpose, so backpressure is observable.
    let (tx, rx) = mpsc::channel(2);
    let uploader = tokio::spawn(upload(rx, fail_upload));

    // Conversion must never run on a runtime worker thread.
    let convert = tokio::task::spawn_blocking(move || convert_to_uploader(fixture, tx));

    match (uploader.await, convert.await) {
        (Ok(Ok(uploaded)), Ok(Ok(converted))) if uploaded == converted => {
            println!("OK: {uploaded} bytes converted and uploaded in bounded chunks");
            Ok(())
        }
        (upload, convert) => {
            eprintln!("pipeline aborted (as intended with --fail-upload):");
            match upload {
                Ok(Err(e)) => eprintln!("  upload error:   {e}"),
                Ok(Ok(n)) => eprintln!("  upload side received {n} bytes before abort"),
                Err(e) => eprintln!("  upload task panicked: {e}"),
            }
            match convert {
                Ok(Err(e)) => eprintln!("  convert error:  {e}"),
                Ok(Ok(n)) => eprintln!("  conversion produced {n} bytes before abort"),
                Err(e) => eprintln!("  convert task panicked: {e}"),
            }
            std::process::exit(if fail_upload { 0 } else { 1 });
        }
    }
}
