//! A multipart upload fed a little at a time, holding one part in memory.

use std::time::Duration;

use bytes::{Bytes, BytesMut};

use crate::{
    error::{ApiError, ApiResult},
    storage::S3,
};

const MIB: u64 = 1024 * 1024;
/// S3 allows 10,000 parts; this leaves room for the archive being larger than estimated.
const PARTS_PLANNED: u64 = 9_000;
pub const MIN_PART: u64 = 16 * MIB;
/// The most memory one upload may hold: it bounds the largest export to about 900 GB.
pub const MAX_PART: u64 = 96 * MIB;
const ATTEMPTS: u32 = 4;

/// The part size for an upload of about `total` bytes, or None when it is too large.
pub fn part_size(total: u64, min: u64) -> Option<u64> {
    let need = total.div_ceil(PARTS_PLANNED);
    (need <= MAX_PART).then(|| need.max(min).div_ceil(MIB.min(min)) * MIB.min(min))
}

pub struct Upload<'a> {
    s3: &'a S3,
    key: String,
    pub id: String,
    part: usize,
    buf: BytesMut,
    parts: Vec<(u16, String)>,
    pub sent: u64,
}

impl<'a> Upload<'a> {
    pub fn new(s3: &'a S3, key: &str, id: String, part: u64) -> Self {
        let part = part as usize;
        Upload {
            s3,
            key: key.to_string(),
            id,
            part,
            buf: BytesMut::with_capacity(part),
            parts: vec![],
            sent: 0,
        }
    }

    pub async fn push(&mut self, mut data: &[u8]) -> ApiResult<()> {
        while !data.is_empty() {
            let take = data.len().min(self.part - self.buf.len());
            self.buf.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.buf.len() == self.part {
                self.flush().await?;
            }
        }
        Ok(())
    }

    async fn flush(&mut self) -> ApiResult<()> {
        let number = u16::try_from(self.parts.len() + 1)
            .ok()
            .filter(|n| *n <= 10_000)
            .ok_or_else(|| ApiError::internal("too many upload parts"))?;
        let body: Bytes = std::mem::take(&mut self.buf).freeze();
        let mut wait = Duration::from_millis(500);
        for attempt in 1.. {
            let sent = self
                .s3
                .put_part(&self.key, &self.id, number, body.clone())
                .await;
            match sent {
                Ok(etag) => {
                    self.parts.push((number, etag));
                    break;
                }
                Err(e) if attempt >= ATTEMPTS => return Err(e),
                Err(e) => {
                    tracing::warn!("upload part {number}, trying again: {}", e.message);
                    tokio::time::sleep(wait).await;
                    wait *= 4;
                }
            }
        }
        self.sent += body.len() as u64;
        // The same memory holds the next part, unless the request still has hold of it.
        self.buf = match body.try_into_mut() {
            Ok(mut free) => {
                free.clear();
                free
            }
            Err(_) => BytesMut::with_capacity(self.part),
        };
        Ok(())
    }

    /// Sends what is left and joins the parts. Returns the object's size.
    pub async fn finish(mut self) -> ApiResult<u64> {
        // An empty file still needs one part.
        if !self.buf.is_empty() || self.parts.is_empty() {
            self.flush().await?;
        }
        self.s3
            .complete_multipart(&self.key, &self.id, &self.parts)
            .await?;
        Ok(self.sent)
    }
}
