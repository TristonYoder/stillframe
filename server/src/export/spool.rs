//! Rows parked in a temporary file, one to a line, so a large table is never held in memory.
//! The file is already the JSON array that goes into the zip.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter, Lines};

pub struct Spool {
    path: PathBuf,
    out: BufWriter<tokio::fs::File>,
    rows: usize,
    pub bytes: u64,
}

impl Spool {
    pub async fn create(dir: &Path, name: &str) -> std::io::Result<Spool> {
        let path = dir.join(format!("export-{name}.json"));
        let out = BufWriter::new(tokio::fs::File::create(&path).await?);
        Ok(Spool {
            path,
            out,
            rows: 0,
            bytes: 0,
        })
    }

    async fn write(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.bytes += data.len() as u64;
        self.out.write_all(data).await
    }

    pub async fn push(&mut self, row: Map<String, Value>) -> std::io::Result<()> {
        let open: &[u8] = if self.rows == 0 { b"[\n" } else { b",\n" };
        self.write(open).await?;
        self.rows += 1;
        self.write(Value::Object(row).to_string().as_bytes()).await
    }

    /// Closes the array. Call once, after the last row.
    pub async fn close(&mut self) -> std::io::Result<()> {
        let end: &[u8] = if self.rows == 0 { b"[]\n" } else { b"\n]\n" };
        self.write(end).await?;
        self.out.flush().await
    }

    pub async fn open(&self) -> std::io::Result<tokio::fs::File> {
        tokio::fs::File::open(&self.path).await
    }

    pub async fn read(&self) -> std::io::Result<Reader> {
        Ok(Reader(BufReader::new(self.open().await?).lines()))
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The rows of a closed spool, one at a time.
pub struct Reader(Lines<BufReader<tokio::fs::File>>);

impl Reader {
    pub async fn next(&mut self) -> std::io::Result<Option<Map<String, Value>>> {
        while let Some(line) = self.0.next_line().await? {
            // Text in JSON has no raw line breaks, so a line holds one whole row.
            let row = line.strip_suffix(',').unwrap_or(&line);
            if row.starts_with('{') {
                return Ok(Some(serde_json::from_str(row)?));
            }
        }
        Ok(None)
    }
}
