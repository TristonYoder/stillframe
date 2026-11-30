//! A library's bytes live in an S3 bucket, under the library's key prefix.

use std::{path::Path, time::Duration};

use base64::Engine;
use futures_util::StreamExt;
use rusty_s3::{
    actions::{
        AbortMultipartUpload, CreateMultipartUpload, DeleteObject, GetObject, HeadObject,
        ListObjectsV2, PutObject, UploadPart,
    },
    Bucket, Credentials, S3Action, UrlStyle,
};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use crate::{
    error::{ApiError, ApiResult},
    util::new_id,
};

const MIB: i64 = 1024 * 1024;
pub const S3_MAX_OBJECT: i64 = 5 * 1024 * 1024 * MIB;
pub const DEFAULT_PART_SIZE_MIB: i64 = 64;
const MAX_PARTS: i64 = 10_000;
const COPY_CONCURRENCY: usize = 8;
pub const PRESIGN_TTL: Duration = Duration::from_secs(3600);

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct S3Settings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    pub region: String,
    pub bucket: String,
    #[serde(default)]
    pub prefix: String,
    #[serde(default)]
    pub path_style: bool,
    pub access_key_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdn_base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_size_mib: Option<i64>,
}

pub struct S3 {
    bucket: Bucket,
    creds: Credentials,
    prefix: String,
    cdn: Option<String>,
    part_size: i64,
    http: reqwest::Client,
}

pub struct ObjectInfo {
    pub size: i64,
    /// `x-amz-checksum-sha256`: the object's hash, or `<hash of part hashes>-<parts>` after a multipart upload.
    pub checksum: Option<String>,
    /// `x-amz-meta-sha256`, set on objects assembled from parts.
    pub meta_sha: Option<String>,
}

impl ObjectInfo {
    /// SHA-256 (hex) of the whole object, if known. The metadata wins: some stores report a
    /// joined object's composite checksum without the `-<parts>` suffix.
    pub fn sha(&self) -> Option<String> {
        self.meta_sha.clone().or_else(|| {
            self.checksum
                .as_deref()
                .and_then(|c| base64::engine::general_purpose::STANDARD.decode(c).ok())
                .filter(|b| b.len() == 32)
                .map(hex::encode)
        })
    }

    /// Whether the reported checksum (if any) is this composite, with or without its `-<parts>` suffix.
    pub fn matches_composite(&self, composite: &str) -> bool {
        match self.checksum.as_deref() {
            None => true,
            Some(c) => {
                c == composite || composite.split_once('-').is_some_and(|(hash, _)| hash == c)
            }
        }
    }

    /// Whether this is the whole object a single PUT was signed for: the size must match when known,
    /// the metadata hash is authoritative, and a different whole-object checksum means a mismatch.
    pub fn matches_single(&self, sha: &str, size: Option<i64>) -> bool {
        if size.is_some_and(|s| s != self.size) {
            return false;
        }
        let whole = self
            .checksum
            .as_deref()
            .filter(|c| !c.contains('-'))
            .and_then(|c| base64::engine::general_purpose::STANDARD.decode(c).ok())
            .filter(|b| b.len() == 32)
            .map(hex::encode);
        if whole.is_some_and(|h| h != sha) {
            return false;
        }
        self.sha().as_deref() == Some(sha)
    }
}

/// The checksum S3 reports for an object joined from parts with these SHA-256s (hex).
pub fn composite_checksum(part_shas: &[String]) -> ApiResult<String> {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    for sha in part_shas {
        h.update(hex::decode(sha).map_err(|_| ApiError::internal("bad part hash"))?);
    }
    Ok(format!(
        "{}-{}",
        base64::engine::general_purpose::STANDARD.encode(h.finalize()),
        part_shas.len()
    ))
}

/// Text of the first `<tag>` element in an S3 XML response (entities decoded), or None. Parsed, not searched, so
/// attributes, namespaces, CDATA and escaped text in other S3-compatible stores' responses all work.
fn xml_field(body: &str, tag: &str) -> Option<String> {
    use quick_xml::{events::Event, Reader};
    let mut reader = Reader::from_str(body);
    let mut inside = false;
    let mut out = String::new();
    loop {
        match reader.read_event().ok()? {
            Event::Start(e) if e.local_name().as_ref() == tag => {
                inside = true;
                out.clear();
            }
            Event::Text(t) if inside => {
                out.push_str(&t.xml_content(quick_xml::XmlVersion::Implicit1_0))
            }
            Event::CData(t) if inside => {
                out.push_str(&t.xml_content(quick_xml::XmlVersion::Implicit1_0))
            }
            Event::GeneralRef(r) if inside => {
                if let Some(c) = r.resolve_char_ref().ok().flatten() {
                    out.push(c);
                } else {
                    out.push_str(match r.as_ref() {
                        "amp" => "&",
                        "lt" => "<",
                        "gt" => ">",
                        "quot" => "\"",
                        "apos" => "'",
                        _ => return None,
                    });
                }
            }
            Event::End(e) if inside && e.local_name().as_ref() == tag => return Some(out),
            Event::Eof => return None,
            _ => {}
        }
    }
}

/// True when the response's root element is `<name>` (S3 reports some failures as an `<Error>` body with a 200).
fn xml_root_is(body: &str, name: &str) -> bool {
    use quick_xml::{events::Event, Reader};
    let mut reader = Reader::from_str(body);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => return e.local_name().as_ref() == name,
            Ok(Event::Eof) | Err(_) => return false,
            _ => {}
        }
    }
}

/// The `CompleteMultipartUpload` request body.
fn complete_body(parts: &[(u16, String, Option<String>)]) -> ApiResult<String> {
    use quick_xml::{escape::partial_escape, events::BytesText, Writer};
    // ETags keep their literal double quotes (only `&`, `<` and `>` are escaped): that is what S3 itself and the
    // AWS SDKs send, and not every S3-compatible store decodes `&quot;`.
    let text = |t: &str| BytesText::from_escaped(partial_escape(t).into_owned());
    let mut w = Writer::new(Vec::new());
    w.create_element("CompleteMultipartUpload")
        .with_attribute(("xmlns", "http://s3.amazonaws.com/doc/2006-03-01/"))
        .write_inner_content(|w| {
            for (n, etag, checksum) in parts {
                w.create_element("Part").write_inner_content(|w| {
                    w.create_element("PartNumber")
                        .write_text_content(text(&n.to_string()))?;
                    w.create_element("ETag").write_text_content(text(etag))?;
                    if let Some(c) = checksum {
                        w.create_element("ChecksumSHA256")
                            .write_text_content(text(c))?;
                    }
                    Ok(())
                })?;
            }
            Ok(())
        })
        .map_err(|e| ApiError::internal(e))?;
    String::from_utf8(w.into_inner()).map_err(|e| ApiError::internal(e))
}

/// Removes `http(s)://...` from error text. A failed request's error names its URL, and a presigned URL carries the
/// access key id and a signature, which must not reach whoever triggered the call.
fn scrub_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = [rest.find("http://"), rest.find("https://")]
        .into_iter()
        .flatten()
        .min()
    {
        out.push_str(&rest[..i]);
        out.push_str("<url>");
        let tail = &rest[i..];
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | '"' | '\'' | '>'))
            .unwrap_or(tail.len());
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

fn s3_err(e: impl std::fmt::Display) -> ApiError {
    let text = scrub_urls(&e.to_string());
    ApiError::unprocessable("storage_unreachable", format!("S3: {text}"))
        .because("s3")
        .with("detail", text)
}

impl S3 {
    pub fn new(cfg: &S3Settings, secret: &str) -> ApiResult<S3> {
        let endpoint = match &cfg.endpoint {
            Some(e) => e.clone(),
            None => format!("https://s3.{}.amazonaws.com", cfg.region),
        };
        let url = url::Url::parse(&endpoint).map_err(|e| {
            ApiError::bad_request(format!("invalid S3 endpoint: {e}"))
                .because("s3_endpoint_invalid")
        })?;
        let style = if cfg.path_style {
            UrlStyle::Path
        } else {
            UrlStyle::VirtualHost
        };
        let bucket =
            Bucket::new(url, style, cfg.bucket.clone(), cfg.region.clone()).map_err(|e| {
                ApiError::bad_request(format!("invalid S3 bucket: {e}"))
                    .because("s3_bucket_invalid")
            })?;
        let prefix = cfg.prefix.trim_matches('/');
        Ok(S3 {
            bucket,
            creds: Credentials::new(cfg.access_key_id.clone(), secret.to_string()),
            prefix: if prefix.is_empty() {
                String::new()
            } else {
                format!("{prefix}/")
            },
            cdn: cfg
                .cdn_base_url
                .as_ref()
                .map(|c| c.trim_end_matches('/').to_string()),
            part_size: cfg.part_size_mib.unwrap_or(DEFAULT_PART_SIZE_MIB) * MIB,
            // Bounded and without redirects: a bucket endpoint is configuration, and a slow or hostile one must not hold
            // requests forever or bounce them elsewhere.
            http: reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(10))
                // Idle time, not total time: a large object may legitimately take long, a stalled peer may not.
                .read_timeout(std::time::Duration::from_secs(120))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(ApiError::internal)?,
        })
    }

    fn key(&self, path: &str) -> String {
        format!("{}{}", self.prefix, path)
    }

    pub fn get_url(&self, path: &str) -> String {
        let key = self.key(path);
        match &self.cdn {
            Some(base) => format!(
                "{base}/{}",
                key.split('/')
                    .map(|c| urlencode(c))
                    .collect::<Vec<_>>()
                    .join("/")
            ),
            None => GetObject::new(&self.bucket, Some(&self.creds), &key)
                .sign(PRESIGN_TTL)
                .to_string(),
        }
    }

    /// A presigned PUT that S3 only accepts with exactly this size and SHA-256. The signed length is not
    /// returned: the client's HTTP stack sends `Content-Length` itself.
    pub fn put_url(
        &self,
        path: &str,
        sha: &str,
        size: i64,
    ) -> ApiResult<(String, Vec<(String, String)>)> {
        let key = self.key(path);
        let checksum = sha_b64(sha)?;
        let mut action = PutObject::new(&self.bucket, Some(&self.creds), &key);
        action
            .headers_mut()
            .insert("x-amz-checksum-sha256", checksum.clone());
        action
            .headers_mut()
            .insert("x-amz-meta-sha256", sha.to_string());
        action
            .headers_mut()
            .insert("content-length", size.to_string());
        Ok((
            action.sign(PRESIGN_TTL).to_string(),
            vec![
                ("x-amz-checksum-sha256".into(), checksum),
                ("x-amz-meta-sha256".into(), sha.to_string()),
            ],
        ))
    }

    /// Part size and count for a file of `size` bytes, or None when it goes up in one PUT.
    pub fn plan(&self, size: i64) -> Option<(i64, i64)> {
        if size <= self.part_size {
            return None;
        }
        let min = (size + MAX_PARTS - 1) / MAX_PARTS;
        let part = self.part_size.max((min + MIB - 1) / MIB * MIB);
        Some((part, (size + part - 1) / part))
    }

    /// Starts a multipart upload of an object whose SHA-256 is `sha`. With `checksums`, every
    /// part must carry its own SHA-256.
    pub async fn create_multipart(
        &self,
        path: &str,
        sha: &str,
        checksums: bool,
    ) -> ApiResult<String> {
        let key = self.key(path);
        let mut action = CreateMultipartUpload::new(&self.bucket, Some(&self.creds), &key);
        action
            .headers_mut()
            .insert("x-amz-meta-sha256", sha.to_string());
        if checksums {
            action
                .headers_mut()
                .insert("x-amz-checksum-algorithm", "SHA256");
        }
        let mut req = self
            .http
            .post(action.sign(PRESIGN_TTL))
            .header("x-amz-meta-sha256", sha)
            .header(reqwest::header::CONTENT_LENGTH, 0);
        if checksums {
            req = req.header("x-amz-checksum-algorithm", "SHA256");
        }
        let resp = req.send().await.map_err(s3_err)?;
        if !resp.status().is_success() {
            return Err(s3_err(format!(
                "start multipart upload of {key}: {}",
                resp.status()
            )));
        }
        let text = resp.text().await.map_err(s3_err)?;
        let parsed = CreateMultipartUpload::parse_response(&text).map_err(s3_err)?;
        Ok(parsed.upload_id().to_string())
    }

    /// A presigned PUT for one part, which S3 only accepts with these bytes and this length.
    pub fn part_url(
        &self,
        path: &str,
        upload_id: &str,
        number: u16,
        sha: &str,
        size: i64,
    ) -> ApiResult<(String, Vec<(String, String)>)> {
        let key = self.key(path);
        let checksum = sha_b64(sha)?;
        let mut action = UploadPart::new(&self.bucket, Some(&self.creds), &key, number, upload_id);
        action
            .headers_mut()
            .insert("x-amz-checksum-sha256", checksum.clone());
        action
            .headers_mut()
            .insert("content-length", size.to_string());
        Ok((
            action.sign(PRESIGN_TTL).to_string(),
            vec![("x-amz-checksum-sha256".into(), checksum)],
        ))
    }

    /// Joins the parts, given as (number, ETag, base64 SHA-256 if the upload has checksums).
    pub async fn complete_multipart(
        &self,
        path: &str,
        upload_id: &str,
        parts: &[(u16, String, Option<String>)],
    ) -> ApiResult<()> {
        let key = self.key(path);
        let action = rusty_s3::actions::CompleteMultipartUpload::new(
            &self.bucket,
            Some(&self.creds),
            &key,
            upload_id,
            std::iter::empty(),
        );
        let body = complete_body(parts)?;
        let resp = self
            .http
            .post(action.sign(PRESIGN_TTL))
            .body(body)
            .send()
            .await
            .map_err(s3_err)?;
        let status = resp.status();
        let text = resp.text().await.map_err(s3_err)?;
        if !status.is_success() || xml_root_is(&text, "Error") {
            let code = xml_field(&text, "Code").unwrap_or_else(|| status.to_string());
            return Err(ApiError::unprocessable(
                "upload_incomplete",
                format!("S3 refused to join the parts: {code}"),
            )
            .because("s3_refused")
            .with("detail", &code));
        }
        Ok(())
    }

    pub async fn abort_multipart(&self, path: &str, upload_id: &str) -> ApiResult<()> {
        let key = self.key(path);
        let url = AbortMultipartUpload::new(&self.bucket, Some(&self.creds), &key, upload_id)
            .sign(PRESIGN_TTL);
        let resp = self.http.delete(url).send().await.map_err(s3_err)?;
        if !resp.status().is_success() && resp.status() != reqwest::StatusCode::NOT_FOUND {
            return Err(s3_err(format!("abort upload of {key}: {}", resp.status())));
        }
        Ok(())
    }

    /// Size and SHA-256 (hex) of an object, if it exists and its hash is known.
    pub async fn head(&self, path: &str) -> ApiResult<Option<(i64, Option<String>)>> {
        Ok(self.head_info(path).await?.map(|i| (i.size, i.sha())))
    }

    pub async fn head_info(&self, path: &str) -> ApiResult<Option<ObjectInfo>> {
        let key = self.key(path);
        let mut action = HeadObject::new(&self.bucket, Some(&self.creds), &key);
        action
            .headers_mut()
            .insert("x-amz-checksum-mode", "ENABLED");
        let url = action.sign(PRESIGN_TTL);
        let resp = self
            .http
            .head(url)
            .header("x-amz-checksum-mode", "ENABLED")
            .send()
            .await
            .map_err(s3_err)?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(s3_err(format!("HEAD {key}: {}", resp.status())));
        }
        let size = resp
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let header = |name: &str| {
            resp.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(String::from)
        };
        Ok(Some(ObjectInfo {
            size,
            checksum: header("x-amz-checksum-sha256"),
            meta_sha: header("x-amz-meta-sha256").filter(|s| crate::util::is_sha256(s)),
        }))
    }

    pub async fn put_file(&self, path: &str, file: &Path, sha: &str) -> ApiResult<()> {
        let f = tokio::fs::File::open(file).await?;
        let len = f.metadata().await?.len();
        if let Some((part, count)) = self.plan(len as i64) {
            return self.put_file_multipart(path, file, sha, part, count).await;
        }
        let (url, headers) = self.put_url(path, sha, len as i64)?;
        let mut req = self
            .http
            .put(url)
            .header(reqwest::header::CONTENT_LENGTH, len);
        for (k, v) in headers {
            req = req.header(k, v);
        }
        let body = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(f));
        let resp = req.body(body).send().await.map_err(s3_err)?;
        if !resp.status().is_success() {
            return Err(s3_err(format!("PUT {path}: {}", resp.status())));
        }
        Ok(())
    }

    async fn put_file_multipart(
        &self,
        path: &str,
        file: &Path,
        sha: &str,
        part: i64,
        count: i64,
    ) -> ApiResult<()> {
        use sha2::Digest;
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        let upload_id = self.create_multipart(path, sha, true).await?;
        let put_part = |n: i64| {
            let upload_id = &upload_id;
            async move {
                let mut f = tokio::fs::File::open(file).await?;
                f.seek(std::io::SeekFrom::Start(((n - 1) * part) as u64))
                    .await?;
                let mut buf = Vec::with_capacity(part as usize);
                f.take(part as u64).read_to_end(&mut buf).await?;
                let part_sha = hex::encode(sha2::Sha256::digest(&buf));
                let (url, headers) =
                    self.part_url(path, upload_id, n as u16, &part_sha, buf.len() as i64)?;
                let mut req = self.http.put(url);
                for (k, v) in &headers {
                    req = req.header(k, v);
                }
                let resp = req.body(buf).send().await.map_err(s3_err)?;
                let etag = resp
                    .headers()
                    .get(reqwest::header::ETAG)
                    .and_then(|v| v.to_str().ok())
                    .map(String::from);
                match etag {
                    Some(etag) if resp.status().is_success() => {
                        Ok((n as u16, etag, Some(headers[0].1.clone())))
                    }
                    _ => Err(s3_err(format!("PUT part {n} of {path}: {}", resp.status()))),
                }
            }
        };
        let parts: ApiResult<Vec<_>> = futures_util::stream::iter(1..=count)
            .map(put_part)
            .buffered(2)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect();
        let result = match parts {
            Ok(parts) => self.complete_multipart(path, &upload_id, &parts).await,
            Err(e) => Err(e),
        };
        if result.is_err() {
            let _ = self.abort_multipart(path, &upload_id).await;
        }
        result
    }

    pub async fn download(&self, path: &str, to: &Path) -> ApiResult<()> {
        let key = self.key(path);
        let url = GetObject::new(&self.bucket, Some(&self.creds), &key).sign(PRESIGN_TTL);
        let resp = self.http.get(url).send().await.map_err(s3_err)?;
        if !resp.status().is_success() {
            return Err(s3_err(format!("GET {key}: {}", resp.status())));
        }
        let mut out = tokio::fs::File::create(to).await?;
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            out.write_all(&chunk.map_err(s3_err)?).await?;
        }
        out.flush().await?;
        Ok(())
    }

    fn copy_source(&self, key: &str) -> String {
        format!(
            "/{}/{}",
            self.bucket.name(),
            key.split('/')
                .map(|c| urlencode(c))
                .collect::<Vec<_>>()
                .join("/")
        )
    }

    pub async fn copy(&self, from: &str, to: &str) -> ApiResult<()> {
        self.copy_from(self, from, to).await
    }

    /// Whether `other` is the same bucket at the same endpoint with the same credentials, so this one can copy
    /// its objects inside the store.
    pub fn same_bucket(&self, other: &S3) -> bool {
        self.bucket.base_url() == other.bucket.base_url()
            && self.creds.key() == other.creds.key()
            && self.creds.secret() == other.creds.secret()
    }

    /// Moves `from` in `src` to `to` here. Within one bucket the store copies the object; otherwise it comes
    /// through a temp file in `tmp_dir`.
    pub async fn move_from(
        &self,
        src: &S3,
        from: &str,
        to: &str,
        sha: &str,
        tmp_dir: &Path,
    ) -> ApiResult<()> {
        if self.same_bucket(src) {
            // Two libraries may share a prefix: then it is one object, and there is nothing to move.
            if self.key(to) == src.key(from) {
                return Ok(());
            }
            self.copy_from(src, from, to).await?;
        } else {
            let tmp = tmp_dir.join(new_id());
            let result = match src.download(from, &tmp).await {
                Ok(()) => self.put_file(to, &tmp, sha).await,
                Err(e) => Err(e),
            };
            let _ = tokio::fs::remove_file(&tmp).await;
            result?;
        }
        src.delete(from).await
    }

    /// Server-side copy of `from` in `src`, which must be the same bucket and credentials.
    async fn copy_from(&self, src: &S3, from: &str, to: &str) -> ApiResult<()> {
        let info = src
            .head_info(from)
            .await?
            .ok_or_else(|| s3_err(format!("copy {from}: not found")))?;
        let (from_key, dst) = (src.key(from), self.key(to));
        if let Some((part, count)) = self.plan(info.size) {
            let sha = info
                .sha()
                .ok_or_else(|| s3_err(format!("copy {from}: its SHA-256 is unknown")))?;
            return self
                .copy_multipart(&from_key, to, &sha, info.size, part, count)
                .await;
        }
        let source = self.copy_source(&from_key);
        let mut action = PutObject::new(&self.bucket, Some(&self.creds), &dst);
        action
            .headers_mut()
            .insert("x-amz-copy-source", source.clone());
        let resp = self
            .http
            .put(action.sign(PRESIGN_TTL))
            .header("x-amz-copy-source", source)
            .header(reqwest::header::CONTENT_LENGTH, 0)
            .send()
            .await
            .map_err(s3_err)?;
        if !resp.status().is_success() {
            return Err(s3_err(format!(
                "copy {from_key} to {dst}: {}",
                resp.status()
            )));
        }
        Ok(())
    }

    async fn copy_multipart(
        &self,
        from_key: &str,
        to: &str,
        sha: &str,
        size: i64,
        part: i64,
        count: i64,
    ) -> ApiResult<()> {
        let upload_id = self.create_multipart(to, sha, false).await?;
        let (dst, source) = (self.key(to), self.copy_source(from_key));
        let copy_part = |n: i64| {
            let (dst, source, upload_id) = (&dst, &source, &upload_id);
            async move {
                let range = format!("bytes={}-{}", (n - 1) * part, (n * part).min(size) - 1);
                let mut action =
                    UploadPart::new(&self.bucket, Some(&self.creds), dst, n as u16, upload_id);
                action
                    .headers_mut()
                    .insert("x-amz-copy-source", source.clone());
                action
                    .headers_mut()
                    .insert("x-amz-copy-source-range", range.clone());
                let resp = self
                    .http
                    .put(action.sign(PRESIGN_TTL))
                    .header("x-amz-copy-source", source.as_str())
                    .header("x-amz-copy-source-range", range)
                    .header(reqwest::header::CONTENT_LENGTH, 0)
                    .send()
                    .await
                    .map_err(s3_err)?;
                let status = resp.status();
                let text = resp.text().await.map_err(s3_err)?;
                match xml_field(&text, "ETag") {
                    Some(etag) if status.is_success() => Ok((n as u16, etag, None)),
                    _ => Err(s3_err(format!("copy part {n} of {from_key}: {status}"))),
                }
            }
        };
        let parts: ApiResult<Vec<_>> = futures_util::stream::iter(1..=count)
            .map(copy_part)
            .buffered(COPY_CONCURRENCY)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect();
        let result = match parts {
            Ok(parts) => self.complete_multipart(to, &upload_id, &parts).await,
            Err(e) => Err(e),
        };
        if result.is_err() {
            let _ = self.abort_multipart(to, &upload_id).await;
        }
        result
    }

    pub async fn delete(&self, path: &str) -> ApiResult<()> {
        let key = self.key(path);
        let url = DeleteObject::new(&self.bucket, Some(&self.creds), &key).sign(PRESIGN_TTL);
        let resp = self.http.delete(url).send().await.map_err(s3_err)?;
        if !resp.status().is_success() && resp.status() != reqwest::StatusCode::NOT_FOUND {
            return Err(s3_err(format!("DELETE {key}: {}", resp.status())));
        }
        Ok(())
    }

    /// Paths (relative to the library) of every object under `dir/`.
    pub async fn list(&self, dir: &str) -> ApiResult<Vec<String>> {
        let prefix = self.key(&format!("{dir}/"));
        let mut out = vec![];
        let mut token: Option<String> = None;
        loop {
            let mut action = ListObjectsV2::new(&self.bucket, Some(&self.creds));
            action.with_prefix(prefix.clone());
            if let Some(t) = &token {
                action.with_continuation_token(t.clone());
            }
            let resp = self
                .http
                .get(action.sign(PRESIGN_TTL))
                .send()
                .await
                .map_err(s3_err)?;
            if !resp.status().is_success() {
                return Err(s3_err(format!("list {prefix}: {}", resp.status())));
            }
            let text = resp.text().await.map_err(s3_err)?;
            let parsed = ListObjectsV2::parse_response(&text).map_err(s3_err)?;
            out.extend(
                parsed
                    .contents
                    .into_iter()
                    .filter_map(|c| c.key.strip_prefix(&self.prefix).map(String::from)),
            );
            match parsed.next_continuation_token {
                Some(t) => token = Some(t),
                None => break,
            }
        }
        Ok(out)
    }

    pub async fn rename(&self, from: &str, to: &str) -> ApiResult<()> {
        self.copy(from, to).await?;
        self.delete(from).await
    }

    pub async fn rename_dir(&self, from: &str, to: &str) -> ApiResult<()> {
        for key in self.list(from).await? {
            let rest = &key[from.len()..];
            self.rename(&key, &format!("{to}{rest}")).await?;
        }
        Ok(())
    }

    pub async fn remove_dir(&self, dir: &str) -> ApiResult<()> {
        for key in self.list(dir).await? {
            self.delete(&key).await?;
        }
        Ok(())
    }

    /// Writes, reads back and deletes a small probe object.
    pub async fn probe(&self, tmp_dir: &Path) -> Result<(), String> {
        let name = format!(".probe-{}", new_id());
        let body = b"probe";
        let sha = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(body));
        let tmp = tmp_dir.join(new_id());
        tokio::fs::write(&tmp, body)
            .await
            .map_err(|e| e.to_string())?;
        let result = async {
            self.put_file(&name, &tmp, &sha)
                .await
                .map_err(|e| e.message)?;
            let head = self.head(&name).await.map_err(|e| e.message)?;
            self.delete(&name).await.map_err(|e| e.message)?;
            match head {
                Some(_) => Ok(()),
                None => Err("the probe file was not found after writing it".into()),
            }
        }
        .await;
        let _ = tokio::fs::remove_file(&tmp).await;
        result
    }
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub fn sha_b64(sha: &str) -> ApiResult<String> {
    let bytes = hex::decode(sha).map_err(|_| {
        ApiError::bad_request("sha256 must be 64 lowercase hex characters")
            .because("sha256_invalid")
    })?;
    Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composite_checksums_with_or_without_part_count() {
        let parts = vec!["ab".repeat(32), "cd".repeat(32)];
        let composite = composite_checksum(&parts).unwrap();
        let (hash, count) = composite.split_once('-').unwrap();
        assert_eq!(count, "2");
        let info = |checksum: Option<&str>| ObjectInfo {
            size: 1,
            checksum: checksum.map(String::from),
            meta_sha: Some("ef".repeat(32)),
        };
        assert!(info(Some(&composite)).matches_composite(&composite));
        assert!(info(Some(hash)).matches_composite(&composite));
        assert!(info(None).matches_composite(&composite));
        assert!(!info(Some("AAAA")).matches_composite(&composite));
        assert_eq!(
            info(Some(hash)).sha(),
            Some("ef".repeat(32)),
            "metadata wins over a bare composite"
        );
    }

    use super::{complete_body, scrub_urls, xml_field, xml_root_is};

    #[test]
    fn urls_are_removed_from_s3_errors() {
        let e = "error sending request for url (https://b.s3.example/key?X-Amz-Credential=AKIAXXX%2F20261126&X-Amz-Signature=abc): connection refused";
        let t = scrub_urls(e);
        assert_eq!(
            t,
            "error sending request for url (<url>): connection refused"
        );
        assert!(!t.contains("AKIA") && !t.contains("Signature"));
        assert_eq!(scrub_urls("no url here"), "no url here");
        assert_eq!(
            scrub_urls("a http://x/y b https://z c"),
            "a <url> b <url> c"
        );
    }

    #[test]
    fn s3_xml_is_parsed_and_written_properly() {
        // Entities, namespaces, attributes and CDATA, as other S3-compatible stores send them.
        let body = r#"<?xml version="1.0"?><CopyPartResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><ETag>&quot;ab&amp;cd&#34;</ETag><Other a="1"><ETag>second</ETag></Other></CopyPartResult>"#;
        assert_eq!(xml_field(body, "ETag").as_deref(), Some("\"ab&cd\""));
        assert_eq!(
            xml_field("<A><Code><![CDATA[NoSuch<Key>]]></Code></A>", "Code").as_deref(),
            Some("NoSuch<Key>")
        );
        assert_eq!(xml_field("<A></A>", "Code"), None);
        assert_eq!(xml_field("<A><Code>x", "Code"), None, "unterminated");
        assert!(xml_root_is(
            "<?xml version=\"1.0\"?><Error><Code>X</Code></Error>",
            "Error"
        ));
        assert!(
            !xml_root_is(
                "<CompleteMultipartUploadResult><Error>no</Error></CompleteMultipartUploadResult>",
                "Error"
            ),
            "only the root counts"
        );
        // Text is escaped on the way out, so an ETag can never break the document.
        let out = complete_body(&[
            (1, "\"a<b>&c\"".into(), Some("sum".into())),
            (2, "e2".into(), None),
        ])
        .unwrap();
        assert!(out.starts_with("<CompleteMultipartUpload xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Part><PartNumber>1</PartNumber>"), "{out}");
        assert!(
            out.contains("<ETag>\"a&lt;b&gt;&amp;c\"</ETag>"),
            "quotes stay literal, the rest is escaped: {out}"
        );
        assert!(out.contains("<ChecksumSHA256>sum</ChecksumSHA256></Part><Part><PartNumber>2</PartNumber><ETag>e2</ETag></Part>"), "{out}");
        assert_eq!(
            xml_field(&out, "ETag").as_deref(),
            Some("\"a<b>&c\""),
            "round trip"
        );
    }
}
