//! A zip written front to back, with nothing seeked and nothing compressed: entries are deflate
//! "stored" blocks, so every reader can stream them. Zip64 where sizes or counts need it.

use chrono::{Datelike, Timelike};

/// Entries expected to be at least this large get 64-bit sizes; the margin covers block headers.
const ZIP64_FROM: u64 = 0xFFF0_0000;
const BLOCK: usize = 0xFFFF;
const MAX32: u64 = 0xFFFF_FFFF;
/// Data descriptor follows, and the name is UTF-8.
const FLAGS: u16 = 0x0808;
const DEFLATE: u16 = 8;

struct Entry {
    name: String,
    offset: u64,
    crc: u32,
    size: u64,
    stored: u64,
    zip64: bool,
}

struct Open {
    entry: Entry,
    crc: crc32fast::Hasher,
}

/// Every method appends the next bytes of the archive to `out`.
pub struct Zip {
    offset: u64,
    time: u16,
    date: u16,
    entries: Vec<Entry>,
    open: Option<Open>,
}

fn u16le(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn u32le(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn u64le(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn capped(v: u64) -> u32 {
    u32::try_from(v).unwrap_or(u32::MAX)
}

impl Zip {
    /// `at` is wall time, which is what a zip records.
    pub fn new(at: chrono::NaiveDateTime) -> Self {
        let year = u16::try_from(at.year().clamp(1980, 2107) - 1980).unwrap_or(0);
        Zip {
            offset: 0,
            time: ((at.hour() << 11) | (at.minute() << 5) | (at.second() / 2)) as u16,
            date: (year << 9) | ((at.month() << 5) | at.day()) as u16,
            entries: vec![],
            open: None,
        }
    }

    /// Starts a file. `size_hint` is its expected length.
    pub fn start(&mut self, name: &str, size_hint: u64, out: &mut Vec<u8>) {
        debug_assert!(self.open.is_none());
        let zip64 = size_hint >= ZIP64_FROM;
        let before = out.len();
        u32le(out, 0x0403_4b50);
        u16le(out, if zip64 { 45 } else { 20 });
        u16le(out, FLAGS);
        u16le(out, DEFLATE);
        u16le(out, self.time);
        u16le(out, self.date);
        u32le(out, 0);
        let sizes = if zip64 { u32::MAX } else { 0 };
        u32le(out, sizes);
        u32le(out, sizes);
        u16le(out, name.len() as u16);
        u16le(out, if zip64 { 20 } else { 0 });
        out.extend_from_slice(name.as_bytes());
        if zip64 {
            u16le(out, 1);
            u16le(out, 16);
            u64le(out, 0);
            u64le(out, 0);
        }
        self.open = Some(Open {
            entry: Entry {
                name: name.to_string(),
                offset: self.offset,
                crc: 0,
                size: 0,
                stored: 0,
                zip64,
            },
            crc: crc32fast::Hasher::new(),
        });
        self.offset += (out.len() - before) as u64;
    }

    pub fn data(&mut self, data: &[u8], out: &mut Vec<u8>) {
        let Some(open) = self.open.as_mut() else {
            return;
        };
        open.crc.update(data);
        let before = out.len();
        for block in data.chunks(BLOCK) {
            let len = block.len() as u16;
            out.push(0);
            u16le(out, len);
            u16le(out, !len);
            out.extend_from_slice(block);
        }
        let wrote = (out.len() - before) as u64;
        open.entry.size += data.len() as u64;
        open.entry.stored += wrote;
        self.offset += wrote;
    }

    /// Ends the file. Fails if it outgrew 32-bit sizes without having asked for 64-bit ones.
    pub fn end(&mut self, out: &mut Vec<u8>) -> Result<(), &'static str> {
        let Some(Open { mut entry, crc }) = self.open.take() else {
            return Ok(());
        };
        entry.crc = crc.finalize();
        let before = out.len();
        // The empty final block.
        out.extend_from_slice(&[1, 0, 0, 0xFF, 0xFF]);
        entry.stored += 5;
        if !entry.zip64 && (entry.size >= MAX32 || entry.stored >= MAX32) {
            return Err("a file grew past the size it was listed with");
        }
        u32le(out, 0x0807_4b50);
        u32le(out, entry.crc);
        if entry.zip64 {
            u64le(out, entry.stored);
            u64le(out, entry.size);
        } else {
            u32le(out, entry.stored as u32);
            u32le(out, entry.size as u32);
        }
        self.offset += (out.len() - before) as u64;
        self.entries.push(entry);
        Ok(())
    }

    /// A whole small file at once.
    pub fn file(&mut self, name: &str, data: &[u8], out: &mut Vec<u8>) -> Result<(), &'static str> {
        self.start(name, data.len() as u64, out);
        self.data(data, out);
        self.end(out)
    }

    /// The central directory.
    pub fn finish(self, out: &mut Vec<u8>) {
        let directory = self.offset;
        let before = out.len();
        for e in &self.entries {
            let mut extra = vec![];
            for v in [e.size, e.stored, e.offset] {
                if v >= MAX32 {
                    u64le(&mut extra, v);
                }
            }
            u32le(out, 0x0201_4b50);
            // Made by: Unix, 4.5.
            u16le(out, (3 << 8) | 45);
            u16le(out, if e.zip64 || !extra.is_empty() { 45 } else { 20 });
            u16le(out, FLAGS);
            u16le(out, DEFLATE);
            u16le(out, self.time);
            u16le(out, self.date);
            u32le(out, e.crc);
            u32le(out, capped(e.stored));
            u32le(out, capped(e.size));
            u16le(out, e.name.len() as u16);
            u16le(
                out,
                if extra.is_empty() {
                    0
                } else {
                    extra.len() as u16 + 4
                },
            );
            u16le(out, 0);
            u16le(out, 0);
            u16le(out, 0);
            u32le(out, 0o100_644 << 16);
            u32le(out, capped(e.offset));
            out.extend_from_slice(e.name.as_bytes());
            if !extra.is_empty() {
                u16le(out, 1);
                u16le(out, extra.len() as u16);
                out.extend_from_slice(&extra);
            }
        }
        let size = (out.len() - before) as u64;
        let count = self.entries.len() as u64;
        if count >= 0xFFFF || size >= MAX32 || directory >= MAX32 {
            u32le(out, 0x0606_4b50);
            u64le(out, 44);
            u16le(out, (3 << 8) | 45);
            u16le(out, 45);
            u32le(out, 0);
            u32le(out, 0);
            u64le(out, count);
            u64le(out, count);
            u64le(out, size);
            u64le(out, directory);
            // Where that record is.
            u32le(out, 0x0706_4b50);
            u32le(out, 0);
            u64le(out, directory + size);
            u32le(out, 1);
        }
        u32le(out, 0x0605_4b50);
        u16le(out, 0);
        u16le(out, 0);
        let count = u16::try_from(count).unwrap_or(u16::MAX);
        u16le(out, count);
        u16le(out, count);
        u32le(out, capped(size));
        u32le(out, capped(directory));
        u16le(out, 0);
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read};

    use super::*;

    /// Read back by another implementation: 64-bit sizes and more entries than 16 bits count.
    #[test]
    fn zip64_records_read_back() {
        let mut out = vec![];
        let mut zip = Zip::new(chrono::Utc::now().naive_utc());
        zip.start("big.bin", u64::from(u32::MAX) + 1, &mut out);
        zip.data(&[7; 200_000], &mut out);
        zip.end(&mut out).unwrap();
        for i in 0..70_000 {
            zip.file(&format!("é/{i}.txt"), i.to_string().as_bytes(), &mut out)
                .unwrap();
        }
        zip.finish(&mut out);
        let mut read = ::zip::ZipArchive::new(Cursor::new(out)).unwrap();
        assert_eq!(read.len(), 70_001);
        for (name, want) in [
            ("big.bin", vec![7; 200_000]),
            ("é/69999.txt", b"69999".to_vec()),
        ] {
            let mut got = vec![];
            read.by_name(name).unwrap().read_to_end(&mut got).unwrap();
            assert_eq!(got, want);
        }
    }
}
