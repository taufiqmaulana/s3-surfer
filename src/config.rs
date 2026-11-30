//! Connection profiles. Stored in `connections.ini` next to `.env`, which is
//! searched next to the executable (and its parents, so `cargo run` finds the
//! project's `.env`), then the current directory. On first run an existing
//! `.env` is imported as a profile named "default".

use std::path::{Path, PathBuf};

const STORE_FILE: &str = "connections.ini";

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Config {
    pub name: String,
    pub url: String,
    pub access_key: String,
    pub secret_key: String,
    pub bucket: String,
    pub region: String,
    pub verify_ssl: String,
    /// Buckets always shown in the sidebar, even when listing buckets is not permitted.
    pub buckets: Vec<BucketDef>,
}

/// A predefined bucket with an optional display alias and description.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BucketDef {
    pub name: String,
    pub alias: String,
    pub description: String,
}

impl BucketDef {
    pub fn named(name: impl Into<String>) -> Self {
        BucketDef { name: name.into(), ..Default::default() }
    }

    /// The alias if set, else the bucket name.
    pub fn label(&self) -> &str {
        if self.alias.trim().is_empty() { &self.name } else { self.alias.trim() }
    }

    /// Stored as `name|alias|description`; the description may itself contain `|`.
    fn encode(&self) -> String {
        let flat = |s: &str| s.trim().lines().map(str::trim).collect::<Vec<_>>().join(" ");
        let alias = flat(&self.alias).replace('|', "/");
        let desc = flat(&self.description);
        match (alias.is_empty(), desc.is_empty()) {
            (true, true) => self.name.trim().to_string(),
            (_, true) => format!("{}|{alias}", self.name.trim()),
            _ => format!("{}|{alias}|{desc}", self.name.trim()),
        }
    }

    fn decode(v: &str) -> Option<Self> {
        let mut it = v.splitn(3, '|').map(|s| s.trim().to_string());
        let name = it.next().filter(|n| !n.is_empty())?;
        Some(BucketDef { name, alias: it.next().unwrap_or_default(), description: it.next().unwrap_or_default() })
    }
}

pub enum Verify {
    Off,
    System,
    CaFile(PathBuf),
}

impl Config {
    pub fn new_named(name: impl Into<String>) -> Self {
        Config { name: name.into(), verify_ssl: "false".into(), ..Default::default() }
    }

    pub fn is_complete(&self) -> bool {
        !self.url.is_empty() && !self.access_key.is_empty() && !self.secret_key.is_empty()
    }

    pub fn region_or_default(&self) -> String {
        if self.region.trim().is_empty() { "us-east-1".into() } else { self.region.trim().into() }
    }

    pub fn verify(&self) -> Verify {
        match self.verify_ssl.trim().to_ascii_lowercase().as_str() {
            "false" | "0" | "no" | "off" => Verify::Off,
            "true" | "1" | "yes" | "on" | "" => Verify::System,
            _ => Verify::CaFile(PathBuf::from(self.verify_ssl.trim())),
        }
    }

    fn pairs(&self) -> [(&'static str, &String); 6] {
        [
            ("S3_URL", &self.url),
            ("S3_ACCESS_KEY", &self.access_key),
            ("S3_SECRET_KEY", &self.secret_key),
            ("S3_BUCKET", &self.bucket),
            ("S3_REGION", &self.region),
            ("S3_VERIFY_SSL", &self.verify_ssl),
        ]
    }

    fn set(&mut self, key: &str, v: String) {
        match key {
            "S3_URL" => self.url = v,
            "S3_ACCESS_KEY" => self.access_key = v,
            "S3_SECRET_KEY" => self.secret_key = v,
            "S3_BUCKET" => self.bucket = v,
            "S3_REGION" => self.region = v,
            "S3_VERIFY_SSL" => self.verify_ssl = v,
            "S3_PREDEFINED_BUCKET" => self.buckets.extend(BucketDef::decode(&v)),
            _ => {}
        }
    }
}

/// All saved connection profiles plus the one used last.
#[derive(Clone, Debug, Default)]
pub struct Store {
    pub path: PathBuf,
    pub connections: Vec<Config>,
    pub last: String,
    /// UI theme: "system", "light" or "dark" (empty means system)
    pub theme: String,
    /// unix time of the last automatic update check (0 = never)
    pub update_checked: u64,
    /// a release version the user chose to skip
    pub skip_version: String,
}

impl Store {
    pub fn get(&self, name: &str) -> Option<&Config> {
        self.connections.iter().find(|c| c.name == name)
    }

    /// The profile to open at startup: the last used one, else the first.
    pub fn initial(&self) -> Option<&Config> {
        self.get(&self.last).or_else(|| self.connections.first())
    }

    pub fn save(&self) -> std::io::Result<()> {
        let mut out = String::from("# S3 Surfer connection profiles\n");
        if !self.last.is_empty() {
            out += &format!("last={}\n", self.last);
        }
        if !self.theme.is_empty() {
            out += &format!("theme={}\n", self.theme);
        }
        if self.update_checked != 0 {
            out += &format!("update_checked={}\n", self.update_checked);
        }
        if !self.skip_version.is_empty() {
            out += &format!("skip_version={}\n", self.skip_version);
        }
        for c in &self.connections {
            out += &format!("\n[{}]\n", c.name);
            for (k, v) in c.pairs() {
                out += &format!("{k}={v}\n");
            }
            for b in c.buckets.iter().filter(|b| !b.name.trim().is_empty()) {
                out += &format!("S3_PREDEFINED_BUCKET={}\n", b.encode());
            }
        }
        std::fs::write(&self.path, out)
    }
}

/// Checks a profile name; returns a message describing the problem, if any.
pub fn validate_names(list: &[Config]) -> Result<(), String> {
    for (i, c) in list.iter().enumerate() {
        let n = c.name.trim();
        if n.is_empty() {
            return Err("Every connection needs a name.".into());
        }
        if n.contains(['[', ']']) || n.contains('\n') {
            return Err(format!("Connection name \"{n}\" must not contain '[' or ']'."));
        }
        if list[..i].iter().any(|o| o.name.trim().eq_ignore_ascii_case(n)) {
            return Err(format!("There is more than one connection named \"{n}\"."));
        }
        for (j, b) in c.buckets.iter().enumerate() {
            let bn = b.name.trim();
            if bn.contains(['|', '/', ' ']) {
                return Err(format!("\"{n}\": bucket name \"{bn}\" must not contain '|', '/' or spaces."));
            }
            if c.buckets[..j].iter().any(|o| o.name.trim() == bn) {
                return Err(format!("\"{n}\": bucket \"{bn}\" is listed more than once."));
            }
        }
    }
    Ok(())
}

pub fn find_env() -> PathBuf {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        candidates.extend(exe.ancestors().skip(1).take(4).map(|d| d.join(".env")));
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join(".env"));
    }
    candidates
        .iter()
        .find(|p| p.is_file())
        .cloned()
        .or_else(|| candidates.first().cloned())
        .unwrap_or_else(|| PathBuf::from(".env"))
}

fn unquote(v: &str) -> String {
    v.trim().trim_matches('"').trim_matches('\'').to_string()
}

/// Loads a single connection from a legacy `.env` file.
pub fn load_env(path: &Path) -> Config {
    let mut c = Config::new_named("default");
    let Ok(text) = std::fs::read_to_string(path) else { return c };
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            c.set(k.trim(), unquote(v));
        }
    }
    c
}

fn parse_store(text: &str, path: PathBuf) -> Store {
    let mut store = Store { path, ..Default::default() };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            store.connections.push(Config::new_named(name.trim()));
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        match store.connections.last_mut() {
            Some(c) => c.set(k.trim(), unquote(v)),
            None if k.trim() == "last" => store.last = unquote(v),
            None if k.trim() == "theme" => store.theme = unquote(v),
            None if k.trim() == "update_checked" => store.update_checked = unquote(v).parse().unwrap_or(0),
            None if k.trim() == "skip_version" => store.skip_version = unquote(v),
            None => {}
        }
    }
    store
}

/// Loads `connections.ini` from the directory holding `.env`. If it does not
/// exist yet, a complete `.env` is imported (and the store written out).
pub fn load_store() -> Store {
    let env = find_env();
    let path = env.with_file_name(STORE_FILE);
    if let Ok(text) = std::fs::read_to_string(&path) {
        return parse_store(&text, path);
    }
    let mut store = Store { path, ..Default::default() };
    let legacy = load_env(&env);
    if legacy.is_complete() {
        store.last = legacy.name.clone();
        store.connections.push(legacy);
        let _ = store.save();
    }
    store
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let mut a = Config::new_named("prod");
        a.url = "https://s3.example.com".into();
        a.access_key = "AK".into();
        a.secret_key = "S/K+=x=".into();
        a.bucket = "data".into();
        a.buckets = vec![
            BucketDef::named("logs"),
            BucketDef { name: "raw-2024".into(), alias: "Raw data".into(), description: String::new() },
            BucketDef { name: "arch".into(), alias: String::new(), description: "cold | archive".into() },
        ];
        let mut b = Config::new_named("local minio");
        b.url = "http://localhost:9000".into();
        let dir = std::env::temp_dir().join(format!("s3surfer-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(STORE_FILE);
        let store = Store {
            path: path.clone(),
            connections: vec![a.clone(), b.clone()],
            last: "prod".into(),
            theme: "dark".into(),
            update_checked: 1_700_000_000,
            skip_version: "0.3.0".into(),
        };
        store.save().unwrap();
        let back = parse_store(&std::fs::read_to_string(&path).unwrap(), path);
        assert_eq!(back.connections, vec![a, b]);
        assert_eq!(back.last, "prod");
        assert_eq!(back.theme, "dark");
        assert_eq!(back.update_checked, 1_700_000_000);
        assert_eq!(back.skip_version, "0.3.0");
        assert_eq!(back.initial().unwrap().name, "prod");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn names_are_validated() {
        let ok = vec![Config::new_named("a"), Config::new_named("b")];
        assert!(validate_names(&ok).is_ok());
        assert!(validate_names(&[Config::new_named(" ")]).is_err());
        assert!(validate_names(&[Config::new_named("A"), Config::new_named("a")]).is_err());
        assert!(validate_names(&[Config::new_named("x]")]).is_err());
        let dup = Config { buckets: vec![BucketDef::named("b"), BucketDef::named("b")], ..Config::new_named("a") };
        assert!(validate_names(&[dup]).is_err());
        let bad = Config { buckets: vec![BucketDef::named("a|b")], ..Config::new_named("a") };
        assert!(validate_names(&[bad]).is_err());
    }
}
