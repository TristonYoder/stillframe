//! Reads an uploaded zip out of storage by ranges, trusting nothing it says about itself.

use std::collections::HashMap;

use flate2::{Decompress, FlushDecompress, Status};

use crate::{error::ApiError, storage::S3};

/// Files an export can list, with room to spare.
const MAX_ENTRIES: u64 = 250_000;
const MAX_DIRECTORY: u64 = 32 * 1024 * 1024;
const MAX_NAME: usize = 4096;
const CHUNK: usize = 64 * 1024;

pub const NOT_ZIP: &str = "That file isn't a readable zip. Choose the file from Download a Copy.";
pub const UNSAFE: &str =
    "That zip holds something a downloaded copy never does, so none of it was loaded.";

#[derive(Debug)]
pub enum ZipError {
    /// The archive is wrong; the message says how.
    Bad(&'static str),
    Storage(ApiError),
}

impl From<ApiError> for ZipError {
    fn from(e: ApiError) -> Self {
        ZipError::Storage(e)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Entry {
    deflated: bool,
    offset: u64,
    packed: u64,
    pub size: u64,
    crc: u32,
}

pub struct Archive<'a> {
    s3: &'a S3,
    key: String,
    /// Where the central directory starts: no file's data may reach past it.
    end_of_files: u64,
    entries: HashMap<String, Entry>,
}

fn u16at(b: &[u8], at: usize) -> u64 {
    b.get(at..at + 2)
        .map_or(0, |v| u64::from(u16::from_le_bytes([v[0], v[1]])))
}

fn u32at(b: &[u8], at: usize) -> u64 {
    b.get(at..at + 4).map_or(0, |v| {
        u64::from(u32::from_le_bytes([v[0], v[1], v[2], v[3]]))
    })
}

fn u64at(b: &[u8], at: usize) -> u64 {
    b.get(at..at + 8)
        .map_or(0, |v| u64::from_le_bytes(v.try_into().unwrap_or_default()))
}

async fn read(s3: &S3, key: &str, from: u64, len: u64) -> Result<Vec<u8>, ZipError> {
    if len == 0 {
        return Ok(vec![]);
    }
    let mut resp = s3.open_range(key, from, len).await?;
    let mut out = Vec::with_capacity(len as usize);
    while let Some(chunk) = resp.chunk().await.map_err(ApiError::internal)? {
        out.extend_from_slice(&chunk);
        if out.len() as u64 > len {
            return Err(ZipError::Storage(ApiError::internal("range ignored")));
        }
    }
    if out.len() as u64 != len {
        return Err(ZipError::Bad(NOT_ZIP));
    }
    Ok(out)
}

/// A name that stays where it is: relative, forward slashes, no dot segments.
fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && !name.starts_with('/')
        && !name.contains(['\\', '\0'])
        && !name.split('/').any(|p| p == "." || p == "..")
        && !(name.len() > 1 && name.as_bytes()[1] == b':')
}

/// Where the central directory is: (entries, size, offset).
async fn directory(s3: &S3, key: &str, size: u64) -> Result<(u64, u64, u64), ZipError> {
    let tail_len = size.min(65_535 + 22 + 20);
    let tail = read(s3, key, size - tail_len, tail_len).await?;
    let at = (0..=tail.len().saturating_sub(22))
        .rev()
        .find(|&i| {
            u32at(&tail, i) == 0x0605_4b50 && i + 22 + u16at(&tail, i + 20) as usize == tail.len()
        })
        .ok_or(ZipError::Bad(NOT_ZIP))?;
    if u16at(&tail, at + 4) != 0 || u16at(&tail, at + 6) != 0 {
        return Err(ZipError::Bad(NOT_ZIP));
    }
    let (mut count, mut len, mut offset) = (
        u16at(&tail, at + 10),
        u32at(&tail, at + 12),
        u32at(&tail, at + 16),
    );
    let end_at = size - tail_len + at as u64;
    if at >= 20 && u32at(&tail, at - 20) == 0x0706_4b50 {
        let z64 = u64at(&tail, at - 20 + 8);
        if z64.checked_add(56).is_none_or(|e| e > end_at) {
            return Err(ZipError::Bad(NOT_ZIP));
        }
        let record = read(s3, key, z64, 56).await?;
        if u32at(&record, 0) != 0x0606_4b50 {
            return Err(ZipError::Bad(NOT_ZIP));
        }
        count = u64at(&record, 32);
        len = u64at(&record, 40);
        offset = u64at(&record, 48);
    }
    if count > MAX_ENTRIES || len > MAX_DIRECTORY {
        return Err(ZipError::Bad(
            "That zip lists more files than a copy can hold.",
        ));
    }
    if offset.checked_add(len).is_none_or(|e| e > end_at) {
        return Err(ZipError::Bad(NOT_ZIP));
    }
    Ok((count, len, offset))
}

impl<'a> Archive<'a> {
    pub async fn open(s3: &'a S3, key: &str, size: u64) -> Result<Self, ZipError> {
        if size < 22 {
            return Err(ZipError::Bad(NOT_ZIP));
        }
        let (count, len, offset) = directory(s3, key, size).await?;
        let dir = read(s3, key, offset, len).await?;
        let mut entries = HashMap::new();
        let mut at = 0usize;
        for _ in 0..count {
            if u32at(&dir, at) != 0x0201_4b50 || at + 46 > dir.len() {
                return Err(ZipError::Bad(NOT_ZIP));
            }
            let made_by = u16at(&dir, at + 4) >> 8;
            let flags = u16at(&dir, at + 8);
            let method = u16at(&dir, at + 10);
            let crc = u32at(&dir, at + 16) as u32;
            let mut packed = u32at(&dir, at + 20);
            let mut size = u32at(&dir, at + 24);
            let name_len = u16at(&dir, at + 28) as usize;
            let extra_len = u16at(&dir, at + 30) as usize;
            let comment_len = u16at(&dir, at + 32) as usize;
            let mode = u32at(&dir, at + 38) >> 16;
            let mut header = u32at(&dir, at + 42);
            let next = at + 46 + name_len + extra_len + comment_len;
            if next > dir.len() {
                return Err(ZipError::Bad(NOT_ZIP));
            }
            let name = std::str::from_utf8(&dir[at + 46..at + 46 + name_len])
                .map_err(|_| ZipError::Bad(UNSAFE))?;
            let mut extra = &dir[at + 46 + name_len..at + 46 + name_len + extra_len];
            while extra.len() >= 4 {
                let (id, n) = (u16at(extra, 0), u16at(extra, 2) as usize);
                let body = extra.get(4..4 + n).ok_or(ZipError::Bad(NOT_ZIP))?;
                if id == 1 {
                    let mut pos = 0;
                    for v in [&mut size, &mut packed, &mut header] {
                        if *v == 0xFFFF_FFFF {
                            if pos + 8 > body.len() {
                                return Err(ZipError::Bad(NOT_ZIP));
                            }
                            *v = u64at(body, pos);
                            pos += 8;
                        }
                    }
                }
                extra = &extra[4 + n..];
            }
            at = next;
            // Encrypted, a link or a device, or a name that leads elsewhere.
            let kind = mode & 0o170_000;
            if flags & 1 != 0 || (made_by == 3 && !matches!(kind, 0 | 0o100_000 | 0o040_000)) {
                return Err(ZipError::Bad(UNSAFE));
            }
            if !safe_name(name) {
                return Err(ZipError::Bad(UNSAFE));
            }
            if name.ends_with('/') {
                continue;
            }
            if method != 0 && method != 8 {
                return Err(ZipError::Bad(NOT_ZIP));
            }
            if (method == 0 && packed != size)
                || header
                    .checked_add(30)
                    .and_then(|v| v.checked_add(packed))
                    .is_none_or(|end| end > offset)
            {
                return Err(ZipError::Bad(NOT_ZIP));
            }
            let entry = Entry {
                deflated: method == 8,
                offset: header,
                packed,
                size,
                crc,
            };
            if entries.insert(name.to_string(), entry).is_some() {
                return Err(ZipError::Bad(UNSAFE));
            }
        }
        Ok(Archive {
            s3,
            key: key.to_string(),
            end_of_files: offset,
            entries,
        })
    }

    pub fn get(&self, name: &str) -> Option<Entry> {
        self.entries.get(name).copied()
    }

    /// The folder `export.json` sits in: none, or the one a re-zipped folder adds.
    pub fn root(&self) -> Option<String> {
        if self.entries.contains_key("export.json") {
            return Some(String::new());
        }
        let mut found = self.entries.keys().filter_map(|k| {
            let (dir, file) = k.split_once('/')?;
            (file == "export.json" && dir != "__MACOSX").then(|| format!("{dir}/"))
        });
        let first = found.next()?;
        found.next().is_none().then_some(first)
    }

    pub async fn file(&self, entry: Entry) -> Result<FileReader, ZipError> {
        let local = read(self.s3, &self.key, entry.offset, 30).await?;
        if u32at(&local, 0) != 0x0403_4b50 {
            return Err(ZipError::Bad(NOT_ZIP));
        }
        let from = entry.offset + 30 + u16at(&local, 26) + u16at(&local, 28);
        if from + entry.packed > self.end_of_files {
            return Err(ZipError::Bad(NOT_ZIP));
        }
        let resp = if entry.packed == 0 {
            None
        } else {
            Some(self.s3.open_range(&self.key, from, entry.packed).await?)
        };
        Ok(FileReader {
            resp,
            packed_left: entry.packed,
            left: entry.size,
            want_crc: entry.crc,
            crc: crc32fast::Hasher::new(),
            inflate: entry.deflated.then(|| Decompress::new(false)),
            input: bytes::Bytes::new(),
            done: false,
        })
    }

    /// A small file whole.
    pub async fn whole(&self, entry: Entry, max: u64) -> Result<Vec<u8>, ZipError> {
        if entry.size > max {
            return Err(ZipError::Bad("Part of that copy is too large to load."));
        }
        let mut reader = self.file(entry).await?;
        let mut out = Vec::with_capacity(entry.size as usize);
        while let Some(chunk) = reader.next().await? {
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }
}

/// One file's bytes, unpacked as they arrive; never more than the directory promised.
pub struct FileReader {
    resp: Option<reqwest::Response>,
    packed_left: u64,
    left: u64,
    want_crc: u32,
    crc: crc32fast::Hasher,
    inflate: Option<Decompress>,
    input: bytes::Bytes,
    done: bool,
}

impl FileReader {
    async fn fill(&mut self) -> Result<bool, ZipError> {
        while self.input.is_empty() && self.packed_left > 0 {
            let Some(resp) = self.resp.as_mut() else {
                break;
            };
            let Some(chunk) = resp.chunk().await.map_err(ApiError::internal)? else {
                return Err(ZipError::Storage(ApiError::internal("short read")));
            };
            let take = (chunk.len() as u64).min(self.packed_left);
            self.packed_left -= take;
            self.input = chunk.slice(..take as usize);
        }
        Ok(!self.input.is_empty())
    }

    fn take(&mut self, out: &[u8]) -> Result<(), ZipError> {
        self.left = self
            .left
            .checked_sub(out.len() as u64)
            .ok_or(ZipError::Bad(UNSAFE))?;
        self.crc.update(out);
        Ok(())
    }

    fn finished(&mut self) -> Result<(), ZipError> {
        self.done = true;
        if self.left != 0 || self.crc.clone().finalize() != self.want_crc {
            return Err(ZipError::Bad(NOT_ZIP));
        }
        Ok(())
    }

    pub async fn next(&mut self) -> Result<Option<bytes::Bytes>, ZipError> {
        while !self.done {
            let more = self.fill().await?;
            let Some(inflate) = self.inflate.as_mut() else {
                if !more {
                    self.finished()?;
                    return Ok(None);
                }
                let chunk = std::mem::take(&mut self.input);
                self.take(&chunk)?;
                return Ok(Some(chunk));
            };
            let mut out = vec![0; CHUNK];
            let (before_in, before_out) = (inflate.total_in(), inflate.total_out());
            let status = inflate
                .decompress(&self.input, &mut out, FlushDecompress::None)
                .map_err(|_| ZipError::Bad(NOT_ZIP))?;
            let used = (inflate.total_in() - before_in) as usize;
            out.truncate((inflate.total_out() - before_out) as usize);
            let _ = self.input.split_to(used);
            self.take(&out)?;
            if status == Status::StreamEnd {
                self.finished()?;
            } else if used == 0 && out.is_empty() && !more {
                return Err(ZipError::Bad(NOT_ZIP));
            }
            if !out.is_empty() {
                return Ok(Some(out.into()));
            }
        }
        Ok(None)
    }
}
