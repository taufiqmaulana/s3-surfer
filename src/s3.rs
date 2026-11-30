//! Thin async wrapper around aws-sdk-s3 with progress + cancellation.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use aws_sdk_s3::Client;
use aws_sdk_s3::config::{
    BehaviorVersion, Credentials, Region, RequestChecksumCalculation, ResponseChecksumValidation,
};
use aws_sdk_s3::error::{DisplayErrorContext, ProvideErrorMetadata, SdkError};
use aws_sdk_s3::presigning::PresigningConfig;
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart, Delete, ObjectIdentifier};
use aws_smithy_types::retry::RetryConfig;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use crate::config::Config;
use crate::http::TlsHttpClient;

const MULTIPART_THRESHOLD: u64 = 64 * 1024 * 1024;
const PART_SIZE: u64 = 16 * 1024 * 1024;
const PART_CONCURRENCY: usize = 4;

/// Turn SDK errors into readable messages (the default Display is just "service error").
/// For S3 service errors show "Code: message"; otherwise the full error chain.
fn sdk<E, R>(e: SdkError<E, R>) -> anyhow::Error
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
    R: std::fmt::Debug + Send + Sync + 'static,
{
    if let SdkError::ServiceError(se) = &e {
        if let Some(code) = se.err().code() {
            return anyhow!("{code}: {}", se.err().message().unwrap_or("no message"));
        }
    }
    anyhow!("{}", DisplayErrorContext(e))
}

/// Non-SDK errors (e.g. body streaming) with their full cause chain.
fn other<E: std::error::Error>(e: E) -> anyhow::Error {
    anyhow!("{}", DisplayErrorContext(e))
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub is_dir: bool,
    pub key: String,
    pub name: String,
    pub size: u64,
    pub modified: Option<i64>,
    pub kind: String,
}

#[derive(Debug)]
pub struct Cancelled;
impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cancelled")
    }
}
impl std::error::Error for Cancelled {}

/// Shared progress/cancel state for one running operation.
#[derive(Default)]
pub struct Transfer {
    pub done: AtomicU64,
    pub total: AtomicU64,
    pub label: Mutex<String>,
    pub cancel: AtomicBool,
}

impl Transfer {
    pub fn add(&self, n: u64) {
        self.done.fetch_add(n, Ordering::Relaxed);
    }
    pub fn set_label(&self, s: impl Into<String>) {
        *self.label.lock().unwrap() = s.into();
    }
    pub fn check(&self) -> Result<()> {
        if self.cancel.load(Ordering::Relaxed) { Err(Cancelled.into()) } else { Ok(()) }
    }
}

pub struct S3 {
    client: Client,
}

impl S3 {
    pub fn new(cfg: &Config) -> Result<Self> {
        let conf = aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .endpoint_url(cfg.url.trim())
            .region(Region::new(cfg.region_or_default()))
            .credentials_provider(Credentials::new(
                cfg.access_key.trim(),
                cfg.secret_key.trim(),
                None,
                None,
                "dotenv",
            ))
            .force_path_style(true)
            .http_client(TlsHttpClient::new(cfg.verify())?)
            .sleep_impl(aws_smithy_async::rt::sleep::TokioSleep::new())
            .retry_config(RetryConfig::standard().with_max_attempts(5))
            // S3-compatible servers often reject the newer default CRC checksums
            .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
            .response_checksum_validation(ResponseChecksumValidation::WhenRequired)
            .build();
        Ok(Self { client: Client::from_conf(conf) })
    }

    pub async fn list_buckets(&self) -> Result<Vec<String>> {
        let out = self.client.list_buckets().send().await.map_err(sdk)?;
        Ok(out.buckets().iter().filter_map(|b| b.name().map(str::to_string)).collect())
    }

    /// List one "directory" page by page, calling `on_page` with each batch.
    pub async fn list_dir(&self, bucket: &str, prefix: &str, mut on_page: impl FnMut(Vec<Entry>) -> bool) -> Result<()> {
        let mut pages = self
            .client
            .list_objects_v2()
            .bucket(bucket)
            .prefix(prefix)
            .delimiter("/")
            .into_paginator()
            .send();
        while let Some(page) = pages.next().await {
            let page = page.map_err(sdk)?;
            let mut batch = Vec::new();
            for p in page.common_prefixes() {
                let Some(key) = p.prefix() else { continue };
                let rel = &key[prefix.len().min(key.len())..];
                let name = rel.strip_suffix('/').unwrap_or(rel);
                batch.push(Entry {
                    is_dir: true,
                    key: key.to_string(),
                    name: if name.is_empty() { "(empty name)".into() } else { name.to_string() },
                    size: 0,
                    modified: None,
                    kind: "Folder".into(),
                });
            }
            for o in page.contents() {
                let Some(key) = o.key() else { continue };
                if key == prefix {
                    continue; // folder marker of the current prefix
                }
                let name = key[prefix.len().min(key.len())..].to_string();
                let ext = Path::new(&name).extension().map(|e| e.to_string_lossy().to_uppercase());
                batch.push(Entry {
                    is_dir: false,
                    key: key.to_string(),
                    kind: ext.map(|e| format!("{e} file")).unwrap_or_else(|| "File".into()),
                    name,
                    size: o.size().unwrap_or(0).max(0) as u64,
                    modified: o.last_modified().map(|t| t.secs()),
                });
            }
            if !on_page(batch) {
                return Ok(()); // caller lost interest (navigated away)
            }
        }
        Ok(())
    }

    /// Every object under a prefix, recursively: (key, size).
    pub async fn walk(&self, bucket: &str, prefix: &str, t: Option<&Transfer>) -> Result<Vec<(String, u64)>> {
        let mut out = Vec::new();
        let mut pages = self.client.list_objects_v2().bucket(bucket).prefix(prefix).into_paginator().send();
        while let Some(page) = pages.next().await {
            if let Some(t) = t {
                t.check()?;
            }
            for o in page.map_err(sdk)?.contents() {
                if let Some(k) = o.key() {
                    out.push((k.to_string(), o.size().unwrap_or(0).max(0) as u64));
                }
            }
        }
        Ok(out)
    }

    pub async fn download(&self, bucket: &str, key: &str, dest: &Path, t: &Transfer) -> Result<()> {
        if let Some(dir) = dest.parent() {
            tokio::fs::create_dir_all(dir).await.with_context(|| format!("create {}", dir.display()))?;
        }
        let mut obj = self.client.get_object().bucket(bucket).key(key).send().await.map_err(sdk)?;
        let mut file = tokio::fs::File::create(dest).await.with_context(|| format!("create {}", dest.display()))?;
        let res: Result<()> = async {
            while let Some(chunk) = obj.body.try_next().await.map_err(other)? {
                t.check()?;
                file.write_all(&chunk).await?;
                t.add(chunk.len() as u64);
            }
            file.flush().await?;
            Ok(())
        }
        .await;
        if res.is_err() {
            drop(file);
            let _ = tokio::fs::remove_file(dest).await; // don't leave partial files behind
        }
        res
    }

    pub async fn upload(self: &Arc<Self>, src: &Path, bucket: &str, key: &str, t: &Arc<Transfer>) -> Result<()> {
        let size = tokio::fs::metadata(src).await?.len();
        let ctype = mime_guess::from_path(src).first_raw().unwrap_or("application/octet-stream");
        t.check()?;
        if size < MULTIPART_THRESHOLD {
            let data = tokio::fs::read(src).await.with_context(|| format!("read {}", src.display()))?;
            self.client
                .put_object()
                .bucket(bucket)
                .key(key)
                .content_type(ctype)
                .body(ByteStream::from(data))
                .send()
                .await
                .map_err(sdk)?;
            t.add(size);
            return Ok(());
        }

        let upload_id = self
            .client
            .create_multipart_upload()
            .bucket(bucket)
            .key(key)
            .content_type(ctype)
            .send()
            .await
            .map_err(sdk)?
            .upload_id()
            .ok_or_else(|| anyhow!("server returned no upload id"))?
            .to_string();

        let res = self.upload_parts(src, bucket, key, &upload_id, size, t).await;
        match res {
            Ok(parts) => {
                self.client
                    .complete_multipart_upload()
                    .bucket(bucket)
                    .key(key)
                    .upload_id(&upload_id)
                    .multipart_upload(CompletedMultipartUpload::builder().set_parts(Some(parts)).build())
                    .send()
                    .await
                    .map_err(sdk)?;
                Ok(())
            }
            Err(e) => {
                let _ = self.client.abort_multipart_upload().bucket(bucket).key(key).upload_id(&upload_id).send().await;
                Err(e)
            }
        }
    }

    async fn upload_parts(
        self: &Arc<Self>,
        src: &Path,
        bucket: &str,
        key: &str,
        upload_id: &str,
        size: u64,
        t: &Arc<Transfer>,
    ) -> Result<Vec<CompletedPart>> {
        let n_parts = size.div_ceil(PART_SIZE);
        let sem = Arc::new(tokio::sync::Semaphore::new(PART_CONCURRENCY));
        let mut set = tokio::task::JoinSet::new();
        let mut parts = Vec::with_capacity(n_parts as usize);
        for i in 0..n_parts {
            let permit = sem.clone().acquire_owned().await?;
            t.check()?;
            let (this, t, src) = (self.clone(), t.clone(), src.to_path_buf());
            let (bucket, key, upload_id) = (bucket.to_string(), key.to_string(), upload_id.to_string());
            set.spawn(async move {
                let _permit = permit;
                let offset = i * PART_SIZE;
                let len = PART_SIZE.min(size - offset) as usize;
                let mut f = tokio::fs::File::open(&src).await?;
                f.seek(std::io::SeekFrom::Start(offset)).await?;
                let mut buf = vec![0u8; len];
                f.read_exact(&mut buf).await?;
                t.check()?;
                let part_no = (i + 1) as i32;
                let out = this
                    .client
                    .upload_part()
                    .bucket(bucket)
                    .key(key)
                    .upload_id(upload_id)
                    .part_number(part_no)
                    .body(ByteStream::from(buf))
                    .send()
                    .await
                    .map_err(sdk)?;
                t.add(len as u64);
                Ok::<_, anyhow::Error>(CompletedPart::builder().part_number(part_no).set_e_tag(out.e_tag).build())
            });
            // surface failures early instead of uploading the whole file first
            while let Some(r) = set.try_join_next() {
                parts.push(r??);
            }
        }
        while let Some(r) = set.join_next().await {
            parts.push(r??);
        }
        parts.sort_by_key(|p| p.part_number());
        Ok(parts)
    }

    pub async fn delete_keys(&self, bucket: &str, keys: &[String]) -> Result<()> {
        let mut errors = Vec::new();
        for chunk in keys.chunks(1000) {
            let objects = chunk
                .iter()
                .map(|k| ObjectIdentifier::builder().key(k).build())
                .collect::<Result<Vec<_>, _>>()?;
            let out = self
                .client
                .delete_objects()
                .bucket(bucket)
                .delete(Delete::builder().set_objects(Some(objects)).quiet(true).build()?)
                .send()
                .await
                .map_err(sdk)?;
            for e in out.errors() {
                errors.push(format!("{}: {}", e.key().unwrap_or("?"), e.message().or(e.code()).unwrap_or("error")));
            }
        }
        if !errors.is_empty() {
            bail!("{} object(s) could not be deleted:\n{}", errors.len(), errors.iter().take(20).cloned().collect::<Vec<_>>().join("\n"));
        }
        Ok(())
    }

    pub async fn mkdir(&self, bucket: &str, key: &str) -> Result<()> {
        self.client.put_object().bucket(bucket).key(key).body(ByteStream::from_static(b"")).send().await.map_err(sdk)?;
        Ok(())
    }

    /// Server-side copy (single request; objects up to 5 GB).
    pub async fn copy(&self, bucket: &str, src: &str, dst: &str) -> Result<()> {
        const KEEP: &AsciiSet = &NON_ALPHANUMERIC.remove(b'/').remove(b'-').remove(b'_').remove(b'.').remove(b'~');
        let source = format!("{bucket}/{}", utf8_percent_encode(src, KEEP));
        self.client.copy_object().bucket(bucket).key(dst).copy_source(source).send().await.map_err(sdk)?;
        Ok(())
    }

    pub async fn presign(&self, bucket: &str, key: &str, secs: u64) -> Result<String> {
        let cfg = PresigningConfig::expires_in(Duration::from_secs(secs))?;
        let req = self.client.get_object().bucket(bucket).key(key).presigned(cfg).await.map_err(sdk)?;
        Ok(req.uri().to_string())
    }

    pub async fn properties(&self, bucket: &str, key: &str) -> Result<String> {
        let h = self.client.head_object().bucket(bucket).key(key).send().await.map_err(sdk)?;
        let size = h.content_length().unwrap_or(0).max(0) as u64;
        let mut meta: Vec<String> = h.metadata().map(|m| m.iter().map(|(k, v)| format!("  {k}: {v}")).collect()).unwrap_or_default();
        meta.sort();
        Ok(format!(
            "Key: s3://{bucket}/{key}\n\nSize: {} ({size} bytes)\nContent-Type: {}\nLast modified: {}\nETag: {}\nStorage class: {}\n\nMetadata:\n{}",
            human_size(size),
            h.content_type().unwrap_or(""),
            fmt_time(h.last_modified().map(|t| t.secs())),
            h.e_tag().unwrap_or(""),
            h.storage_class().map(|s| s.as_str()).unwrap_or("STANDARD"),
            if meta.is_empty() { "  (none)".into() } else { meta.join("\n") },
        ))
    }
}

// ----------------------------------------------------------------------------- helpers

pub fn human_size(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{n} B") } else { format!("{v:.1} {}", UNITS[i]) }
}

pub fn fmt_time(secs: Option<i64>) -> String {
    secs.and_then(|s| chrono::DateTime::from_timestamp(s, 0))
        .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

/// Turn an S3 key fragment into safe Windows path components.
pub fn safe_local_path(base: &Path, rel_key: &str) -> Option<PathBuf> {
    let parts: Vec<String> = rel_key
        .split('/')
        .map(|p| {
            p.chars()
                .map(|c| if "<>:\"\\|?*".contains(c) || c.is_control() { '_' } else { c })
                .collect::<String>()
                .trim_end_matches([' ', '.'])
                .to_string()
        })
        .filter(|p| !p.is_empty() && p != "." && p != "..")
        .collect();
    if parts.is_empty() { None } else { Some(parts.iter().fold(base.to_path_buf(), |acc, p| acc.join(p))) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Fake S3 server: captures one request's head and answers with `body`.
    async fn fake_server(body: &'static str) -> (String, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = sock.read(&mut chunk).await.unwrap();
                if n == 0 { break }
                buf.extend_from_slice(&chunk[..n]);
            }
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\r\n{body}", body.len());
            sock.write_all(resp.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&buf).to_lowercase()
        });
        (url, handle)
    }

    fn client(url: &str) -> S3 {
        S3::new(&Config { url: url.into(), access_key: "AK".into(), secret_key: "SK".into(), verify_ssl: "false".into(), ..Default::default() }).unwrap()
    }

    #[tokio::test]
    async fn copy_object_sends_content_length_zero() {
        let (url, server) = fake_server("<CopyObjectResult><ETag>\"x\"</ETag></CopyObjectResult>").await;
        client(&url).copy("bkt", "PTK test/a b.pdf", "PTK test/renamed.pdf").await.unwrap();
        let head = server.await.unwrap();
        assert!(head.starts_with("put /bkt/ptk%20test/renamed.pdf"), "{head}");
        assert!(head.contains("\r\ncontent-length: 0\r\n"), "missing content-length:\n{head}");
        assert!(head.contains("x-amz-copy-source: bkt/ptk%20test/a%20b.pdf"), "{head}");
    }

    #[tokio::test]
    async fn get_request_has_no_content_length() {
        let (url, server) = fake_server("<ListAllMyBucketsResult><Buckets></Buckets></ListAllMyBucketsResult>").await;
        client(&url).list_buckets().await.unwrap();
        let head = server.await.unwrap();
        assert!(head.starts_with("get /"), "{head}");
        assert!(!head.contains("content-length"), "GET should not carry content-length:\n{head}");
    }
}
