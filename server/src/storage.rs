//! Files live in one S3 bucket, under the configured key prefix.

use std::time::Duration;

use base64::Engine;
use rusty_s3::{
    actions::{
        AbortMultipartUpload, CreateMultipartUpload, DeleteObject, GetObject, HeadObject,
        ListObjectsV2, ListParts, PutObject, UploadPart,
    },
    Bucket, Credentials, S3Action, UrlStyle,
};
use serde::{Deserialize, Serialize};

use crate::error::{ApiError, ApiResult};

const MIB: i64 = 1024 * 1024;
pub const S3_MAX_OBJECT: i64 = 5 * 1024 * 1024 * MIB;
pub const DEFAULT_PART_SIZE_MIB: i64 = 64;
const MAX_PARTS: i64 = 10_000;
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

/// One object from a listing.
#[derive(Clone, Debug)]
pub struct Listed {
    /// Its path, without the configured prefix.
    pub path: String,
    pub modified: Option<String>,
    pub size: Option<u64>,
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
    /// `x-amz-checksum-sha256`: object hash, or `<part hashes>-<parts>` after multipart.
    pub checksum: Option<String>,
    /// `x-amz-meta-sha256`, set on assembled objects.
    pub meta_sha: Option<String>,
}

impl ObjectInfo {
    /// Whole-object SHA-256, if known; `meta_sha` wins.
    pub fn sha(&self) -> Option<String> {
        self.meta_sha.clone().or_else(|| {
            self.checksum
                .as_deref()
                .and_then(|c| base64::engine::general_purpose::STANDARD.decode(c).ok())
                .filter(|b| b.len() == 32)
                .map(hex::encode)
        })
    }

    /// Checks size + hashes for single-PUT object; `meta_sha` authoritative.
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

/// Returns the text of the first matching XML tag.
/// XML entities are decoded while parsing.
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
                out.push_str(&t.xml_content(quick_xml::XmlVersion::Implicit1_0));
            }
            Event::CData(t) if inside => {
                out.push_str(&t.xml_content(quick_xml::XmlVersion::Implicit1_0));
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

/// Returns true when the XML root element matches `name`.
/// S3-compatible stores may report an error inside a 200 response body.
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
fn complete_body(parts: &[(u16, String)]) -> ApiResult<String> {
    use quick_xml::{escape::partial_escape, events::BytesText, Writer};
    // Keep literal quotes in ETags; not every S3-compatible store decodes `&quot;`.
    let text = |t: &str| BytesText::from_escaped(partial_escape(t).into_owned());
    let mut w = Writer::new(Vec::new());
    w.create_element("CompleteMultipartUpload")
        .with_attribute(("xmlns", "http://s3.amazonaws.com/doc/2006-03-01/"))
        .write_inner_content(|w| {
            for (n, etag) in parts {
                w.create_element("Part").write_inner_content(|w| {
                    w.create_element("PartNumber")
                        .write_text_content(text(&n.to_string()))?;
                    w.create_element("ETag").write_text_content(text(etag))?;
                    Ok(())
                })?;
            }
            Ok(())
        })
        .map_err(ApiError::internal)?;
    String::from_utf8(w.into_inner()).map_err(ApiError::internal)
}

/// Removes URLs from error text.
/// Presigned URLs can contain access key ids and signatures.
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
    ApiError::unprocessable("storage_unreachable", format!("The server couldn't reach file storage. Try again, or ask your admin to check storage. ({text})"))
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
            ApiError::bad_request(format!(
                "The storage address isn't valid. Check the server configuration. ({e})"
            ))
            .because("s3_endpoint_invalid")
        })?;
        let style = if cfg.path_style {
            UrlStyle::Path
        } else {
            UrlStyle::VirtualHost
        };
        let bucket =
            Bucket::new(url, style, cfg.bucket.clone(), cfg.region.clone()).map_err(|e| {
                ApiError::bad_request(format!(
                    "The storage bucket name isn't valid. Check the server configuration. ({e})"
                ))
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
            // No redirects + bounded timeouts; slow/hostile bucket endpoint can't hang requests.
            http: reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(10))
                // Idle timeout, not total; large objects may take long but stalled peers may not.
                .read_timeout(std::time::Duration::from_secs(120))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(ApiError::internal)?,
        })
    }

    fn key(&self, path: &str) -> String {
        format!("{}{}", self.prefix, path)
    }

    /// Where a client downloads `path`. A CDN address is unsigned, so it keeps the stored type.
    pub fn get_url(&self, path: &str) -> String {
        match &self.cdn {
            Some(base) => format!(
                "{base}/{}",
                self.key(path)
                    .split('/')
                    .map(urlencode)
                    .collect::<Vec<_>>()
                    .join("/")
            ),
            None => self.signed_get(path, media_type(path)),
        }
    }

    /// A logo's download address. It is public, so it is always signed, never the CDN's.
    pub fn logo_url(&self, path: &str) -> String {
        self.signed_get(path, Some("image/png"))
    }

    /// The uploader chose the object's stored type, so the signature overrides it. Anything that
    /// isn't known media is only ever a download.
    fn signed_get(&self, path: &str, content_type: Option<&str>) -> String {
        let key = self.key(path);
        let mut action = GetObject::new(&self.bucket, Some(&self.creds), &key);
        let query = action.query_mut();
        query.insert(
            "response-content-type",
            content_type
                .unwrap_or("application/octet-stream")
                .to_string(),
        );
        if content_type.is_none() {
            query.insert("response-content-disposition", "attachment");
        }
        action.sign(PRESIGN_TTL).to_string()
    }

    /// Presigned PUT requiring exactly this size + SHA-256; client sends Content-Length.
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

    /// Writes a small object the way an app's upload would: the bucket checks its SHA-256.
    pub async fn put_checked(&self, path: &str, sha: &str, body: Vec<u8>) -> ApiResult<()> {
        let (url, headers) = self.put_url(path, sha, body.len() as i64)?;
        let mut request = self.http.put(url);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let resp = request.body(body).send().await.map_err(s3_err)?;
        if !resp.status().is_success() {
            return Err(s3_err(format!("PUT {path}: {}", resp.status())));
        }
        Ok(())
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

    /// Start multipart; `sha` in metadata; no part checksums (R2 rejects SHA-256).
    pub async fn create_multipart(&self, path: &str, sha: &str) -> ApiResult<String> {
        let key = self.key(path);
        let mut action = CreateMultipartUpload::new(&self.bucket, Some(&self.creds), &key);
        action
            .headers_mut()
            .insert("x-amz-meta-sha256", sha.to_string());
        let req = self
            .http
            .post(action.sign(PRESIGN_TTL))
            .header("x-amz-meta-sha256", sha)
            .header(reqwest::header::CONTENT_LENGTH, 0);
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

    /// Start multipart for an object with this `Content-Type`.
    pub async fn create_multipart_typed(
        &self,
        path: &str,
        content_type: &str,
    ) -> ApiResult<String> {
        let key = self.key(path);
        let mut action = CreateMultipartUpload::new(&self.bucket, Some(&self.creds), &key);
        action
            .headers_mut()
            .insert("content-type", content_type.to_string());
        let resp = self
            .http
            .post(action.sign(PRESIGN_TTL))
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .header(reqwest::header::CONTENT_LENGTH, 0)
            .send()
            .await
            .map_err(s3_err)?;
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

    /// Uploads one part from the server itself. Returns its ETag.
    pub async fn put_part(
        &self,
        path: &str,
        upload_id: &str,
        number: u16,
        body: bytes::Bytes,
    ) -> ApiResult<String> {
        let url = self.part_url(path, upload_id, number, body.len() as i64);
        let resp = self
            .http
            .put(url)
            .header(reqwest::header::CONTENT_LENGTH, body.len())
            .body(body)
            .send()
            .await
            .map_err(s3_err)?;
        let etag = resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        match etag {
            Some(etag) if resp.status().is_success() => Ok(etag),
            _ => Err(s3_err(format!("upload part {number}: {}", resp.status()))),
        }
    }

    /// An object's bytes from `from` on, as a stream; None when it doesn't exist.
    pub async fn open(&self, path: &str, from: u64) -> ApiResult<Option<reqwest::Response>> {
        let key = self.key(path);
        let url = GetObject::new(&self.bucket, Some(&self.creds), &key).sign(PRESIGN_TTL);
        let mut req = self.http.get(url);
        if from > 0 {
            req = req.header(reqwest::header::RANGE, format!("bytes={from}-"));
        }
        let resp = req.send().await.map_err(s3_err)?;
        match resp.status() {
            reqwest::StatusCode::NOT_FOUND => Ok(None),
            reqwest::StatusCode::PARTIAL_CONTENT if from > 0 => Ok(Some(resp)),
            reqwest::StatusCode::OK if from == 0 => Ok(Some(resp)),
            status => Err(s3_err(format!("GET {key}: {status}"))),
        }
    }

    /// Exactly `len` bytes from `from`, as a stream.
    pub async fn open_range(
        &self,
        path: &str,
        from: u64,
        len: u64,
    ) -> ApiResult<reqwest::Response> {
        let key = self.key(path);
        let url = GetObject::new(&self.bucket, Some(&self.creds), &key).sign(PRESIGN_TTL);
        let range = format!("bytes={from}-{}", from + len.max(1) - 1);
        let resp = self
            .http
            .get(url)
            .header(reqwest::header::RANGE, range)
            .send()
            .await
            .map_err(s3_err)?;
        if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            return Err(s3_err(format!("GET {key}: {}", resp.status())));
        }
        Ok(resp)
    }

    /// A signed link that saves the object as `filename`. Never the CDN, which signs nothing.
    pub fn download_url(&self, path: &str, filename: &str, ttl: Duration) -> String {
        let key = self.key(path);
        let mut action = GetObject::new(&self.bucket, Some(&self.creds), &key);
        let plain: String = filename
            .chars()
            .map(|c| match c {
                ' ' | '.' | '-' | '_' => c,
                c if c.is_ascii_alphanumeric() => c,
                _ => '_',
            })
            .collect();
        let query = action.query_mut();
        query.insert("response-content-type", "application/zip");
        query.insert(
            "response-content-disposition",
            format!(
                "attachment; filename=\"{plain}\"; filename*=UTF-8''{}",
                urlencode(filename)
            ),
        );
        action.sign(ttl).to_string()
    }

    /// Which bucket and prefix this is, to know whether something stored earlier is still here.
    pub fn location(&self) -> String {
        format!(
            "{}{}/{}",
            self.bucket.base_url(),
            self.bucket.name(),
            self.prefix
        )
    }

    /// A presigned PUT for one part, which S3 only accepts with this length.
    pub fn part_url(&self, path: &str, upload_id: &str, number: u16, size: i64) -> String {
        let key = self.key(path);
        let mut action = UploadPart::new(&self.bucket, Some(&self.creds), &key, number, upload_id);
        action
            .headers_mut()
            .insert("content-length", size.to_string());
        action.sign(PRESIGN_TTL).to_string()
    }

    /// Joins the parts, given as (number, ETag).
    pub async fn complete_multipart(
        &self,
        path: &str,
        upload_id: &str,
        parts: &[(u16, String)],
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
                format!("Storage couldn't finish the upload. Upload the file again. ({code})"),
            )
            .because("s3_refused")
            .with("detail", &code));
        }
        Ok(())
    }

    /// How many parts have actually arrived for this multipart upload.
    pub async fn list_parts_count(&self, path: &str, upload_id: &str) -> ApiResult<usize> {
        let key = self.key(path);
        let action = ListParts::new(&self.bucket, Some(&self.creds), &key, upload_id);
        let url = action.sign(PRESIGN_TTL);
        let resp = self.http.get(url).send().await.map_err(s3_err)?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(0);
        }
        if !resp.status().is_success() {
            return Err(s3_err(format!("list parts for {key}: {}", resp.status())));
        }
        let text = resp.text().await.map_err(s3_err)?;
        // Count <Part> entries; any arrived part means bytes were actually sent.
        Ok(text.matches("<Part>").count())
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

    /// One page of objects under `path_prefix`: each one's path (without the configured prefix),
    /// last-modified time as S3 gave it and size, and the token of the next page.
    pub async fn list_page(
        &self,
        path_prefix: &str,
        token: Option<&str>,
        max_keys: usize,
    ) -> ApiResult<(Vec<Listed>, Option<String>)> {
        let prefix = self.key(path_prefix);
        let mut action = ListObjectsV2::new(&self.bucket, Some(&self.creds));
        action.with_prefix(prefix.as_str());
        action.with_max_keys(max_keys);
        if let Some(t) = token {
            action.with_continuation_token(t);
        }
        let url = action.sign(PRESIGN_TTL);
        let resp = self.http.get(url).send().await.map_err(s3_err)?;
        if !resp.status().is_success() {
            return Err(s3_err(format!("list {prefix}: {}", resp.status())));
        }
        let text = resp.text().await.map_err(s3_err)?;
        let parsed = ListObjectsV2::parse_response(&text).map_err(s3_err)?;
        let objects = parsed
            .contents
            .into_iter()
            .filter_map(|o| {
                let path = o.key.strip_prefix(&self.prefix)?.to_string();
                Some(Listed {
                    path,
                    modified: o.last_modified,
                    size: o.size,
                })
            })
            .collect();
        Ok((objects, parsed.next_continuation_token))
    }

    /// A small object's bytes, or None when it doesn't exist. Refuses more than `max` bytes.
    pub async fn get_small(&self, path: &str, max: usize) -> ApiResult<Option<Vec<u8>>> {
        let key = self.key(path);
        let url = GetObject::new(&self.bucket, Some(&self.creds), &key).sign(PRESIGN_TTL);
        let resp = self.http.get(url).send().await.map_err(s3_err)?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(s3_err(format!("GET {key}: {}", resp.status())));
        }
        let bytes = resp.bytes().await.map_err(s3_err)?;
        if bytes.len() > max {
            return Err(s3_err(format!("GET {key}: larger than {max} bytes")));
        }
        Ok(Some(bytes.to_vec()))
    }

    /// Writes a small object.
    pub async fn put_small(&self, path: &str, body: Vec<u8>, content_type: &str) -> ApiResult<()> {
        let key = self.key(path);
        let mut action = PutObject::new(&self.bucket, Some(&self.creds), &key);
        action
            .headers_mut()
            .insert("content-type", content_type.to_string());
        let resp = self
            .http
            .put(action.sign(PRESIGN_TTL))
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(body)
            .send()
            .await
            .map_err(s3_err)?;
        if !resp.status().is_success() {
            return Err(s3_err(format!("PUT {key}: {}", resp.status())));
        }
        Ok(())
    }

    /// Copies an object inside the bucket (one CopyObject: at most 5 GiB).
    pub async fn copy(&self, from: &str, to: &str) -> ApiResult<()> {
        let source = format!(
            "/{}/{}",
            self.bucket.name(),
            self.key(from)
                .split('/')
                .map(urlencode)
                .collect::<Vec<_>>()
                .join("/")
        );
        let key = self.key(to);
        let mut action = PutObject::new(&self.bucket, Some(&self.creds), &key);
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
        let status = resp.status();
        let text = resp.text().await.map_err(s3_err)?;
        // S3 may answer 200 with an error body when a copy fails part-way.
        if !status.is_success() || xml_root_is(&text, "Error") {
            return Err(s3_err(format!("copy to {key}: {status}")));
        }
        Ok(())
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
}

/// The type of an image, video or audio file, by extension. SVG is left out: it can run script.
fn media_type(path: &str) -> Option<&'static str> {
    let name = path.rsplit('/').next()?;
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "mp4" => "video/mp4",
        "m4v" => "video/x-m4v",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "wav" => "audio/wav",
        "aif" | "aiff" => "audio/aiff",
        "flac" => "audio/flac",
        "ogg" => "audio/ogg",
        _ => return None,
    })
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub fn sha_b64(sha: &str) -> ApiResult<String> {
    let bytes = hex::decode(sha).map_err(|_| {
        ApiError::bad_request("The file checksum isn't valid. Update the app and try again.")
            .because("sha256_invalid")
    })?;
    Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The uploader chose the object's stored type, so every signed GET overrides it.
    #[test]
    fn get_urls_decide_the_content_type() {
        let cfg = S3Settings {
            region: "auto".into(),
            bucket: "media".into(),
            ..Default::default()
        };
        let s3 = S3::new(&cfg, "secret").unwrap();
        let signed = |url: String| {
            let url = url::Url::parse(&url).unwrap();
            let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
            (
                q.get("response-content-type").cloned(),
                q.get("response-content-disposition").cloned(),
            )
        };
        let inline = |t: &str| (Some(t.to_string()), None);
        let download = (
            Some("application/octet-stream".to_string()),
            Some("attachment".to_string()),
        );
        for (path, want) in [
            ("spaces/a/b/photo.PNG", inline("image/png")),
            ("spaces/a/b/clip.mp4", inline("video/mp4")),
            ("spaces/a/b/song.m4a", inline("audio/mp4")),
            ("spaces/a/b/page.html", download.clone()),
            ("spaces/a/b/drawing.svg", download.clone()),
            ("spaces/a/b/png", download.clone()),
            (".stillframe/blobs/0123", download.clone()),
        ] {
            assert_eq!(signed(s3.get_url(path)), want, "{path}");
        }
        assert_eq!(signed(s3.logo_url("x")), inline("image/png"));
    }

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
        // Entities, namespaces, attributes + CDATA as other stores send them.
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
        let out = complete_body(&[(1, "\"a<b>&c\"".into()), (2, "e2".into())]).unwrap();
        assert!(out.starts_with("<CompleteMultipartUpload xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Part><PartNumber>1</PartNumber>"), "{out}");
        assert!(
            out.contains("<ETag>\"a&lt;b&gt;&amp;c\"</ETag>"),
            "quotes stay literal, the rest is escaped: {out}"
        );
        assert!(
            out.contains("</ETag></Part><Part><PartNumber>2</PartNumber><ETag>e2</ETag></Part>"),
            "{out}"
        );
        assert_eq!(
            xml_field(&out, "ETag").as_deref(),
            Some("\"a<b>&c\""),
            "round trip"
        );
    }
}
