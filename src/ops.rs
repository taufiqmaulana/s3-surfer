//! Long-running S3 operations behind the UI's actions. Each takes the client, the
//! bucket and a `Transfer` for progress/cancel, and returns a status-line message.
//! UI-independent: any front end spawns these on the tokio runtime.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::Result;

use crate::s3::{Entry, S3, Transfer, human_size, safe_local_path};

pub fn file_name(p: &Path) -> String {
    p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

/// All regular files under `root`, recursively.
pub fn walk_dir(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let ft = entry.file_type()?;
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_file() {
                out.push(entry.path());
            }
        }
    }
    Ok(out)
}

async fn upload_jobs(s3: &Arc<S3>, bucket: &str, jobs: Vec<(PathBuf, String)>, t: &Arc<Transfer>) -> Result<String> {
    let mut total = 0;
    for (p, _) in &jobs {
        total += tokio::fs::metadata(p).await?.len();
    }
    t.total.store(total, Ordering::Relaxed);
    let n = jobs.len();
    for (i, (path, key)) in jobs.iter().enumerate() {
        t.check()?;
        t.set_label(format!("Uploading {}/{n}: {}", i + 1, file_name(path)));
        s3.upload(path, bucket, key, t).await?;
    }
    Ok(format!("Uploaded {n} file(s)"))
}

/// Upload local files into `prefix`, keeping their file names.
pub async fn upload_files(s3: Arc<S3>, bucket: String, prefix: String, files: Vec<PathBuf>, t: Arc<Transfer>) -> Result<String> {
    let jobs = files.into_iter().map(|p| { let k = format!("{prefix}{}", file_name(&p)); (p, k) }).collect();
    upload_jobs(&s3, &bucket, jobs, &t).await
}

/// Upload a local folder recursively as `prefix/<folder name>/...`.
pub async fn upload_folder(s3: Arc<S3>, bucket: String, prefix: String, root: PathBuf, t: Arc<Transfer>) -> Result<String> {
    t.set_label("Scanning folder...");
    let base = format!("{prefix}{}/", file_name(&root));
    let r = root.clone();
    let files = tokio::task::spawn_blocking(move || walk_dir(&r)).await??;
    if files.is_empty() {
        s3.mkdir(&bucket, &base).await?;
        return Ok(format!("Created empty folder {base}"));
    }
    let jobs = files
        .into_iter()
        .map(|p| {
            let rel = p.strip_prefix(&root).unwrap_or(&p).to_string_lossy().replace('\\', "/");
            (p, format!("{base}{rel}"))
        })
        .collect();
    upload_jobs(&s3, &bucket, jobs, &t).await
}

/// Rename an object (copy, then delete the source).
pub async fn rename(s3: Arc<S3>, bucket: String, src: String, dst: String, t: Arc<Transfer>) -> Result<String> {
    t.set_label(format!("Renaming to {dst} ..."));
    s3.copy(&bucket, &src, &dst).await?;
    s3.delete_keys(&bucket, &[src]).await?;
    Ok(format!("Renamed to {dst}"))
}

/// Create an empty folder marker `key` (ending in `/`).
pub async fn mkdir(s3: Arc<S3>, bucket: String, key: String, name: String) -> Result<String> {
    s3.mkdir(&bucket, &key).await?;
    Ok(format!("Created folder {name}"))
}

/// Where `open_file` puts its temporary copy.
pub fn temp_copy_path(name: &str) -> PathBuf {
    let base = std::env::temp_dir().join("s3browser");
    safe_local_path(&base, name).unwrap_or_else(|| base.join("download"))
}

/// Download a file to a temporary copy and open it with the default application.
pub async fn open_file(s3: Arc<S3>, bucket: String, e: Entry, t: Arc<Transfer>) -> Result<String> {
    let local = temp_copy_path(&e.name);
    t.total.store(e.size, Ordering::Relaxed);
    t.set_label(format!("Opening {}", e.name));
    s3.download(&bucket, &e.key, &local, &t).await?;
    open::that_detached(&local)?;
    Ok(format!("Opened {} (temporary copy)", e.name))
}

/// Download entries (folders recursively) into `dest`, keeping paths relative to `base`.
pub async fn download(s3: Arc<S3>, bucket: String, base: String, sel: Vec<Entry>, dest: PathBuf, t: Arc<Transfer>) -> Result<String> {
    t.set_label("Collecting files...");
    let mut jobs: Vec<(String, PathBuf, u64)> = Vec::new();
    for e in &sel {
        if !e.is_dir {
            if let Some(p) = safe_local_path(&dest, &e.name) {
                jobs.push((e.key.clone(), p, e.size));
            }
            continue;
        }
        for (key, size) in s3.walk(&bucket, &e.key, Some(&t)).await? {
            let Some(p) = safe_local_path(&dest, key.get(base.len()..).unwrap_or(&key)) else { continue };
            if key.ends_with('/') {
                tokio::fs::create_dir_all(&p).await?;
            } else {
                jobs.push((key, p, size));
            }
        }
    }
    t.total.store(jobs.iter().map(|j| j.2).sum(), Ordering::Relaxed);
    let n = jobs.len();
    for (i, (key, path, _)) in jobs.iter().enumerate() {
        t.check()?;
        t.set_label(format!("Downloading {}/{n}: {}", i + 1, file_name(path)));
        s3.download(&bucket, key, path, &t).await?;
    }
    Ok(format!("Downloaded {n} file(s) to {}", dest.display()))
}

/// Delete entries; folders are deleted with everything inside them.
pub async fn delete(s3: Arc<S3>, bucket: String, items: Vec<Entry>, t: Arc<Transfer>) -> Result<String> {
    let mut keys = Vec::new();
    for e in &items {
        if e.is_dir {
            t.set_label(format!("Collecting {} ...", e.name));
            keys.extend(s3.walk(&bucket, &e.key, Some(&t)).await?.into_iter().map(|(k, _)| k));
        } else {
            keys.push(e.key.clone());
        }
    }
    t.check()?;
    t.set_label(format!("Deleting {} object(s)...", keys.len()));
    s3.delete_keys(&bucket, &keys).await?;
    Ok(format!("Deleted {} object(s)", keys.len()))
}

/// Properties text for a file, or object count and total size for a folder.
pub async fn properties(s3: Arc<S3>, bucket: String, e: Entry) -> Result<String> {
    if e.is_dir {
        let objs = s3.walk(&bucket, &e.key, None).await?;
        let total: u64 = objs.iter().map(|o| o.1).sum();
        Ok(format!(
            "Folder: s3://{bucket}/{}\n\nObjects: {}\nTotal size: {} ({total} bytes)",
            e.key,
            objs.len(),
            human_size(total)
        ))
    } else {
        s3.properties(&bucket, &e.key).await
    }
}

/// Presigned GET URLs for `files`, one per line.
pub async fn presign(s3: Arc<S3>, bucket: String, files: Vec<Entry>, hours: f64) -> Result<Vec<String>> {
    let secs = (hours * 3600.0) as u64;
    let mut urls = Vec::new();
    for f in &files {
        urls.push(s3.presign(&bucket, &f.key, secs).await?);
    }
    Ok(urls)
}

/// Parse the presign dialog's hours field (0 < h <= 168).
pub fn parse_presign_hours(s: &str) -> Option<f64> {
    s.trim().parse::<f64>().ok().filter(|h| *h > 0.0 && *h <= 168.0)
}

/// Folder name typed in the New-folder dialog, without surrounding slashes. `None` if blank.
pub fn clean_folder_name(s: &str) -> Option<String> {
    let name = s.trim().trim_matches('/');
    (!name.is_empty()).then(|| name.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presign_hours() {
        assert_eq!(parse_presign_hours(" 24 "), Some(24.0));
        assert_eq!(parse_presign_hours("168"), Some(168.0));
        assert_eq!(parse_presign_hours("0.5"), Some(0.5));
        for bad in ["0", "-1", "169", "abc", "", "NaN"] {
            assert_eq!(parse_presign_hours(bad), None, "{bad}");
        }
    }

    #[test]
    fn folder_names() {
        assert_eq!(clean_folder_name(" /new/ "), Some("new".into()));
        assert_eq!(clean_folder_name("a/b"), Some("a/b".into()));
        assert_eq!(clean_folder_name(" // "), None);
    }

    #[test]
    fn walks_nested_folders() {
        let root = std::env::temp_dir().join(format!("s3browser-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::create_dir_all(root.join("empty")).unwrap();
        std::fs::write(root.join("top.txt"), "x").unwrap();
        std::fs::write(root.join("a/b/deep.txt"), "y").unwrap();
        let mut found: Vec<String> = walk_dir(&root)
            .unwrap()
            .iter()
            .map(|p| p.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/"))
            .collect();
        found.sort();
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(found, ["a/b/deep.txt", "top.txt"]);
    }
}
