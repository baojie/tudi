//! Remote buckets in the sidebar tree and the details list.
//!
//! The tree groups sources by cloud provider, then account, bucket and
//! common prefix. Nothing is fetched until the user expands a node or
//! selects a bucket; a network failure marks that node (or the list's
//! status line) and never touches local browsing, because every request
//! runs on a helper thread and its result is applied only if the node is
//! still the one that asked.
//!
//! No mount, no index: a bucket or prefix shows the first `PAGE` entries of
//! one level (`ListObjectsV2` with `delimiter=/` for OSS/S3; `rclone
//! lsjson --max-depth 1` for B2/Drive/FTP) and “Load more” fetches the next
//! page. Credentials stay in the CLIs' own configuration: Aliyun profiles
//! (`~/.aliyun/config.json`), AWS (`~/.aws`), rclone (`~/.config/rclone`).
//!
//! Accounts are configured in `$XDG_CONFIG_HOME/tudi/remote.toml` when it
//! exists, and otherwise detected from those CLIs:
//!
//! ```toml
//! [[account]]
//! kind = "oss"          # oss | aws | b2 | drive | ftp
//! name = "Aliyun (work)"
//! profile = "work"      # oss/aws: CLI profile
//!
//! [[account]]
//! kind = "b2"
//! name = "Backblaze B2"
//! remote = "b2"         # rclone remote
//! ```

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gio, glib, pango};
use serde::Deserialize;

use crate::i18n::{fill, tr};

/// Entries requested per page.
const PAGE: usize = 200;
/// Ask before downloading a file larger than this (bytes).
const CONFIRM_BYTES: u64 = 100_000_000;
const LIST_TIMEOUT: u64 = 60;
const COPY_TIMEOUT: u64 = 3600;
/// How long a listing stays usable without asking the provider again.
const CACHE_TTL: Duration = Duration::from_secs(300);
/// Upper bound on cached pages (each holds up to `PAGE` entries).
const PAGE_CACHE_MAX: usize = 128;

// ------------------------------------------------------------- providers

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Oss,
    Aws,
    B2,
    Dropbox,
    Drive,
    Webdav,
    Ftp,
}

impl Kind {
    fn id(self) -> &'static str {
        match self {
            Kind::Oss => "oss",
            Kind::Aws => "aws",
            Kind::B2 => "b2",
            Kind::Dropbox => "dropbox",
            Kind::Drive => "drive",
            Kind::Webdav => "webdav",
            Kind::Ftp => "ftp",
        }
    }

    fn from_id(id: &str) -> Option<Self> {
        Some(match id {
            "oss" => Kind::Oss,
            "aws" => Kind::Aws,
            "b2" => Kind::B2,
            "dropbox" => Kind::Dropbox,
            "drive" => Kind::Drive,
            "webdav" => Kind::Webdav,
            "ftp" => Kind::Ftp,
            _ => return None,
        })
    }

    fn label(self) -> String {
        match self {
            Kind::Oss => tr("Alibaba Cloud OSS"),
            Kind::Aws => tr("AWS S3"),
            Kind::B2 => tr("Backblaze B2"),
            Kind::Dropbox => tr("Dropbox"),
            Kind::Drive => tr("Google Drive"),
            Kind::Webdav => tr("WebDAV"),
            Kind::Ftp => tr("FTP"),
        }
    }
}

const KIND_ORDER: [Kind; 7] = [
    Kind::Oss,
    Kind::Aws,
    Kind::B2,
    Kind::Dropbox,
    Kind::Drive,
    Kind::Webdav,
    Kind::Ftp,
];

#[derive(Clone, Debug)]
struct Account {
    kind: Kind,
    name: String,
    /// OSS/AWS profile.
    profile: String,
    /// rclone remote.
    remote: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct AccountCfg {
    kind: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    profile: Option<String>,
    #[serde(default)]
    remote: Option<String>,
}

#[derive(Default, Deserialize)]
struct RemoteCfg {
    #[serde(default, rename = "account")]
    accounts: Vec<AccountCfg>,
}

/// Accounts from `remote.toml`, or detected from the CLIs; plus an error to
/// show when the file is malformed.
fn load_accounts() -> (Vec<Account>, Option<String>) {
    let path = tudi_core::config::config_dir().map(|d| d.join("remote.toml"));
    if let Some(p) = path
        && let Ok(text) = std::fs::read_to_string(&p)
    {
        return match toml::from_str::<RemoteCfg>(&text) {
            Ok(c) => {
                let mut accounts = Vec::new();
                for a in c.accounts {
                    let Some(kind) = Kind::from_id(&a.kind) else {
                        continue;
                    };
                    let profile = a.profile.clone().unwrap_or_else(|| "default".into());
                    let remote = a.remote.clone().unwrap_or_else(|| match kind {
                        Kind::B2 => "b2".into(),
                        Kind::Dropbox => "dropbox".into(),
                        Kind::Drive => "drive".into(),
                        Kind::Webdav => "webdav".into(),
                        Kind::Ftp => "my-ftp".into(),
                        _ => String::new(),
                    });
                    let name = a.name.clone().unwrap_or_else(|| match kind {
                        Kind::Oss => format!("Aliyun ({profile})"),
                        Kind::Aws => format!("AWS ({profile})"),
                        _ => format!("{} ({remote})", kind.label()),
                    });
                    accounts.push(Account {
                        kind,
                        name,
                        profile,
                        remote,
                    });
                }
                (accounts, None)
            }
            Err(e) => (
                Vec::new(),
                Some(fill(&tr("Could not read {}: {}"), &[&p.display(), &e])),
            ),
        };
    }
    (detect_accounts(), None)
}

fn detect_accounts() -> Vec<Account> {
    let mut out = Vec::new();
    // Aliyun CLI profiles with a static AccessKey.
    let cfg = glib::home_dir().join(".aliyun/config.json");
    if let Ok(text) = std::fs::read_to_string(cfg)
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
    {
        for p in v["profiles"].as_array().into_iter().flatten() {
            let name = p["name"].as_str().unwrap_or("");
            let ak = p["access_key_id"].as_str().unwrap_or("");
            if name.is_empty() || ak.is_empty() {
                continue;
            }
            out.push(Account {
                kind: Kind::Oss,
                name: format!("Aliyun ({name})"),
                profile: name.into(),
                remote: String::new(),
            });
        }
    }
    if glib::home_dir().join(".aws/credentials").exists() {
        out.push(Account {
            kind: Kind::Aws,
            name: "AWS".into(),
            profile: "default".into(),
            remote: String::new(),
        });
    }
    out.extend(rclone_accounts());
    out
}

/// rclone remotes of the types this view understands.
fn rclone_accounts() -> Vec<Account> {
    let path = glib::home_dir().join(".config/rclone/rclone.conf");
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut section = String::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = name.trim().to_string();
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "type" || section.is_empty() {
            continue;
        }
        let kind = match value.trim() {
            "b2" => Kind::B2,
            "dropbox" => Kind::Dropbox,
            "drive" => Kind::Drive,
            "webdav" => Kind::Webdav,
            "ftp" => Kind::Ftp,
            _ => continue,
        };
        out.push(Account {
            kind,
            name: format!("{} ({section})", kind.label()),
            profile: String::new(),
            remote: section.clone(),
        });
    }
    out
}

// --------------------------------------------------------------- backend

#[derive(Clone, Debug, PartialEq, Eq)]
struct BucketRef {
    kind: Kind,
    account: String,
    profile: String,
    remote: String,
    name: String,
    region: String,
    endpoint: String,
    storage: String,
}

#[derive(Clone, Debug, Default)]
struct ObjInfo {
    key: String,
    size: u64,
    modified: Option<String>,
    storage: String,
}

#[derive(Clone, Debug, Default)]
struct Page {
    prefixes: Vec<String>,
    objects: Vec<ObjInfo>,
    next: Option<String>,
    region: Option<String>,
}

struct CmdOutput {
    ok: bool,
    stdout: String,
    stderr: String,
}

fn run(cmd: &mut Command, timeout: u64) -> Result<CmdOutput, String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let program = cmd.get_program().to_string_lossy().into_owned();
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let out = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = stdout.read_to_end(&mut s);
        s
    });
    let err = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = stderr.read_to_end(&mut s);
        s
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if start.elapsed() > Duration::from_secs(timeout) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("{program} timed out after {timeout} s"));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(format!("{program}: {e}")),
        }
    };
    Ok(CmdOutput {
        ok: status.success(),
        stdout: String::from_utf8_lossy(&out.join().unwrap_or_default()).into_owned(),
        stderr: String::from_utf8_lossy(&err.join().unwrap_or_default()).into_owned(),
    })
}

fn failure(program: &str, out: &CmdOutput) -> String {
    let text = if out.stderr.trim().is_empty() {
        out.stdout.trim()
    } else {
        out.stderr.trim()
    };
    let text: String = text.chars().take(500).collect();
    if text.is_empty() {
        format!("{program} failed")
    } else {
        format!("{program}: {text}")
    }
}

fn parse_json(program: &str, text: &str) -> Result<serde_json::Value, String> {
    serde_json::from_str(text.trim())
        .map_err(|e| format!("unexpected {program} output ({e}): {}", text.trim()))
}

fn find_program(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

fn ossutil() -> PathBuf {
    find_program("ossutil").unwrap_or_else(|| glib::home_dir().join(".aliyun/ossutil"))
}

fn oss_credentials(profile: &str) -> Result<(String, String, String), String> {
    let path = glib::home_dir().join(".aliyun/config.json");
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let v: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("cannot parse {}: {e}", path.display()))?;
    let p = v["profiles"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| p["name"].as_str() == Some(profile))
        .ok_or_else(|| format!("no Aliyun profile “{profile}” in {}", path.display()))?;
    let ak = p["access_key_id"].as_str().unwrap_or("");
    let sk = p["access_key_secret"].as_str().unwrap_or("");
    let region = p["region_id"].as_str().unwrap_or("");
    if ak.is_empty() || sk.is_empty() || region.is_empty() {
        return Err(format!(
            "Aliyun profile “{profile}” needs an AccessKey and a region"
        ));
    }
    Ok((ak.to_string(), sk.to_string(), region.to_string()))
}

fn list_account(acct: &Account) -> Result<Vec<BucketRef>, String> {
    match acct.kind {
        Kind::Oss => list_oss_buckets(acct),
        Kind::Aws => list_aws_buckets(acct),
        _ => list_rclone_buckets(acct),
    }
}

fn list_oss_buckets(acct: &Account) -> Result<Vec<BucketRef>, String> {
    let (ak, sk, region) = oss_credentials(&acct.profile)?;
    let endpoint = format!("oss-{region}.aliyuncs.com");
    let mut cmd = Command::new(ossutil());
    cmd.args([
        "api",
        "list-buckets",
        "--endpoint",
        &endpoint,
        "--region",
        &region,
        "--output-format",
        "json",
        "-q",
    ]);
    cmd.env("OSS_ACCESS_KEY_ID", &ak)
        .env("OSS_ACCESS_KEY_SECRET", &sk);
    let out = run(&mut cmd, LIST_TIMEOUT)?;
    if !out.ok {
        return Err(failure("ossutil list-buckets", &out));
    }
    let v = parse_json("ossutil", &out.stdout)?;
    let mut buckets = Vec::new();
    for b in v
        .pointer("/Buckets/Bucket")
        .and_then(|x| x.as_array())
        .into_iter()
        .flatten()
    {
        let Some(name) = b["Name"].as_str() else {
            continue;
        };
        let region = b["Region"]
            .as_str()
            .map(str::to_string)
            .or_else(|| {
                b["Location"]
                    .as_str()
                    .map(|l| l.trim_start_matches("oss-").to_string())
            })
            .unwrap_or_default();
        buckets.push(BucketRef {
            kind: Kind::Oss,
            account: acct.name.clone(),
            profile: acct.profile.clone(),
            remote: String::new(),
            name: name.into(),
            region,
            endpoint: b["ExtranetEndpoint"].as_str().unwrap_or("").into(),
            storage: b["StorageClass"].as_str().unwrap_or("").into(),
        });
    }
    Ok(buckets)
}

fn list_aws_buckets(acct: &Account) -> Result<Vec<BucketRef>, String> {
    let mut cmd = Command::new("aws");
    cmd.args([
        "s3api",
        "list-buckets",
        "--profile",
        &acct.profile,
        "--output",
        "json",
    ]);
    let out = run(&mut cmd, LIST_TIMEOUT)?;
    if !out.ok {
        return Err(failure("aws list-buckets", &out));
    }
    let v = parse_json("aws", &out.stdout)?;
    let mut buckets = Vec::new();
    for b in v["Buckets"].as_array().into_iter().flatten() {
        let Some(name) = b["Name"].as_str() else {
            continue;
        };
        buckets.push(BucketRef {
            kind: Kind::Aws,
            account: acct.name.clone(),
            profile: acct.profile.clone(),
            remote: String::new(),
            name: name.into(),
            region: b["BucketRegion"].as_str().unwrap_or("").into(),
            endpoint: String::new(),
            storage: String::new(),
        });
    }
    Ok(buckets)
}

#[derive(Deserialize)]
struct RcloneEntry {
    #[serde(rename = "Path")]
    path: String,
    #[serde(rename = "Size", default)]
    size: i64,
    #[serde(rename = "ModTime", default)]
    mod_time: Option<String>,
    #[serde(rename = "IsDir", default)]
    is_dir: bool,
}

fn rclone_lsjson(spec: &str, dirs_only: bool) -> Result<Vec<RcloneEntry>, String> {
    let mut cmd = Command::new("rclone");
    cmd.args(["lsjson", spec, "--max-depth", "1"]);
    if dirs_only {
        cmd.arg("--dirs-only");
    }
    let out = run(&mut cmd, LIST_TIMEOUT)?;
    if !out.ok {
        return Err(failure("rclone lsjson", &out));
    }
    serde_json::from_str(&out.stdout)
        .map_err(|e| format!("unexpected rclone output ({e}): {}", out.stdout.trim()))
}

fn list_rclone_buckets(acct: &Account) -> Result<Vec<BucketRef>, String> {
    let spec = format!("{}:", acct.remote);
    let entries = rclone_lsjson(&spec, true)?;
    let mut buckets = Vec::new();
    for e in entries.into_iter().filter(|e| e.is_dir) {
        buckets.push(BucketRef {
            kind: acct.kind,
            account: acct.name.clone(),
            profile: String::new(),
            remote: acct.remote.clone(),
            name: e.path,
            region: String::new(),
            endpoint: String::new(),
            storage: String::new(),
        });
    }
    Ok(buckets)
}

fn aws_region(bucket: &BucketRef) -> Result<String, String> {
    let mut cmd = Command::new("aws");
    cmd.args([
        "s3api",
        "get-bucket-location",
        "--bucket",
        &bucket.name,
        "--profile",
        &bucket.profile,
        "--output",
        "json",
    ]);
    let out = run(&mut cmd, LIST_TIMEOUT)?;
    if !out.ok {
        return Err(failure("aws get-bucket-location", &out));
    }
    let v = parse_json("aws", &out.stdout)?;
    let region = match v["LocationConstraint"].as_str() {
        None | Some("") => "us-east-1".to_string(),
        Some("EU") => "eu-west-1".to_string(),
        Some(s) => s.to_string(),
    };
    Ok(region)
}

/// Whole-bucket totals from OSS's server-side statistics; one cheap call.
/// Other providers have no equivalent that does not scan the bucket.
fn bucket_stat(bucket: &BucketRef) -> Result<(u64, u64), String> {
    if bucket.kind != Kind::Oss {
        return Err("bucket statistics are only available for Alibaba OSS".into());
    }
    let (ak, sk, _) = oss_credentials(&bucket.profile)?;
    if bucket.region.is_empty() {
        return Err("the bucket has no region".into());
    }
    let endpoint = if bucket.endpoint.is_empty() {
        format!("oss-{}.aliyuncs.com", bucket.region)
    } else {
        bucket.endpoint.clone()
    };
    let mut cmd = Command::new(ossutil());
    cmd.args([
        "api",
        "get-bucket-stat",
        "--bucket",
        &bucket.name,
        "--endpoint",
        &endpoint,
        "--region",
        &bucket.region,
        "--output-format",
        "json",
        "-q",
    ]);
    cmd.env("OSS_ACCESS_KEY_ID", &ak)
        .env("OSS_ACCESS_KEY_SECRET", &sk);
    let out = run(&mut cmd, LIST_TIMEOUT)?;
    if !out.ok {
        return Err(failure("ossutil get-bucket-stat", &out));
    }
    let v = parse_json("ossutil", &out.stdout)?;
    Ok(parse_bucket_stat(&v))
}

fn parse_bucket_stat(v: &serde_json::Value) -> (u64, u64) {
    let num = |key: &str| -> u64 {
        v[key]
            .as_u64()
            .or_else(|| v[key].as_str().and_then(|s| s.parse().ok()))
            .unwrap_or(0)
    };
    (num("Storage"), num("ObjectCount"))
}

fn list_page(
    bucket: &BucketRef,
    region_hint: Option<String>,
    prefix: &str,
    token: Option<String>,
) -> Result<Page, String> {
    match bucket.kind {
        Kind::Oss => oss_list_page(bucket, region_hint, prefix, token),
        Kind::Aws => aws_list_page(bucket, region_hint, prefix, token),
        _ => rclone_page(bucket, prefix, token),
    }
}

fn oss_list_page(
    bucket: &BucketRef,
    region_hint: Option<String>,
    prefix: &str,
    token: Option<String>,
) -> Result<Page, String> {
    let (ak, sk, _) = oss_credentials(&bucket.profile)?;
    let region = region_hint
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| bucket.region.clone());
    if region.is_empty() {
        return Err("the bucket has no region".into());
    }
    let endpoint = if bucket.endpoint.is_empty() {
        format!("oss-{region}.aliyuncs.com")
    } else {
        bucket.endpoint.clone()
    };
    let mut cmd = Command::new(ossutil());
    let mut args = vec![
        "api".to_string(),
        "list-objects-v2".to_string(),
        "--bucket".to_string(),
        bucket.name.clone(),
        "--endpoint".to_string(),
        endpoint,
        "--region".to_string(),
        region.clone(),
        "--max-keys".to_string(),
        PAGE.to_string(),
        "--delimiter".to_string(),
        "/".to_string(),
        "--output-format".to_string(),
        "json".to_string(),
        "-q".to_string(),
    ];
    if !prefix.is_empty() {
        args.push("--prefix".into());
        args.push(prefix.into());
    }
    if let Some(t) = &token {
        args.push("--continuation-token".into());
        args.push(t.clone());
    }
    cmd.args(&args);
    cmd.env("OSS_ACCESS_KEY_ID", &ak)
        .env("OSS_ACCESS_KEY_SECRET", &sk);
    let out = run(&mut cmd, LIST_TIMEOUT)?;
    if !out.ok {
        return Err(failure("ossutil list-objects-v2", &out));
    }
    let v = parse_json("ossutil", &out.stdout)?;
    let mut page = parse_page(&v, false, prefix);
    page.region = Some(region);
    Ok(page)
}

fn aws_list_page(
    bucket: &BucketRef,
    region_hint: Option<String>,
    prefix: &str,
    token: Option<String>,
) -> Result<Page, String> {
    let region = match region_hint.filter(|r| !r.is_empty()) {
        Some(r) => r,
        None if !bucket.region.is_empty() => bucket.region.clone(),
        None => aws_region(bucket)?,
    };
    let mut cmd = Command::new("aws");
    let mut args = vec![
        "s3api".to_string(),
        "list-objects-v2".to_string(),
        "--bucket".to_string(),
        bucket.name.clone(),
        "--region".to_string(),
        region.clone(),
        "--profile".to_string(),
        bucket.profile.clone(),
        "--max-keys".to_string(),
        PAGE.to_string(),
        "--delimiter".to_string(),
        "/".to_string(),
        "--output".to_string(),
        "json".to_string(),
    ];
    if !prefix.is_empty() {
        args.push("--prefix".into());
        args.push(prefix.into());
    }
    if let Some(t) = &token {
        args.push("--continuation-token".into());
        args.push(t.clone());
    }
    cmd.args(&args);
    let out = run(&mut cmd, LIST_TIMEOUT)?;
    if !out.ok {
        return Err(failure("aws list-objects-v2", &out));
    }
    let v = parse_json("aws", &out.stdout)?;
    let mut page = parse_page(&v, true, prefix);
    page.region = Some(region);
    Ok(page)
}

/// rclone has no paged listing, so fetch the folder once and page the result
/// in memory; personal folders are small, and the call still happens on a
/// worker thread.
fn rclone_page(bucket: &BucketRef, prefix: &str, token: Option<String>) -> Result<Page, String> {
    let mut path = bucket.name.clone();
    let prefix = prefix.trim_end_matches('/');
    if !prefix.is_empty() {
        path.push('/');
        path.push_str(prefix);
    }
    let spec = format!("{}:{}", bucket.remote, path);
    let entries = rclone_lsjson(&spec, false)?;
    let base = if prefix.is_empty() {
        String::new()
    } else {
        format!("{prefix}/")
    };
    let mut prefixes = Vec::new();
    let mut objects = Vec::new();
    for e in entries {
        if e.is_dir {
            prefixes.push(format!("{base}{}/", e.path.trim_end_matches('/')));
        } else {
            objects.push(ObjInfo {
                key: format!("{base}{}", e.path),
                size: e.size.max(0) as u64,
                modified: e.mod_time.clone(),
                storage: String::new(),
            });
        }
    }
    let start: usize = token.as_deref().and_then(|t| t.parse().ok()).unwrap_or(0);
    let total = prefixes.len() + objects.len();
    let end = (start + PAGE).min(total);
    let mut page = Page::default();
    for i in start..end {
        if i < prefixes.len() {
            page.prefixes.push(prefixes[i].clone());
        } else {
            page.objects.push(objects[i - prefixes.len()].clone());
        }
    }
    if end < total {
        page.next = Some(end.to_string());
    }
    Ok(page)
}

/// One page of a ListObjectsV2 reply, in both providers' JSON dialect.
/// OSS writes numbers and booleans as strings; AWS URL-encodes keys
/// (`EncodingType: url`).
fn parse_page(v: &serde_json::Value, url_encoded: bool, prefix: &str) -> Page {
    let mut page = Page::default();
    for p in v["CommonPrefixes"].as_array().into_iter().flatten() {
        let Some(p) = p["Prefix"].as_str() else {
            continue;
        };
        let p = if url_encoded {
            percent_decode(p)
        } else {
            p.to_string()
        };
        page.prefixes.push(p);
    }
    for o in v["Contents"].as_array().into_iter().flatten() {
        let Some(key) = o["Key"].as_str() else {
            continue;
        };
        let key = if url_encoded {
            percent_decode(key)
        } else {
            key.to_string()
        };
        if key.ends_with('/') || key == prefix {
            continue;
        }
        page.objects.push(ObjInfo {
            key: key.clone(),
            size: o["Size"]
                .as_u64()
                .or_else(|| o["Size"].as_str().and_then(|s| s.parse().ok()))
                .unwrap_or(0),
            modified: o["LastModified"].as_str().map(str::to_string),
            storage: o["StorageClass"].as_str().unwrap_or("").into(),
        });
    }
    let truncated = match v["IsTruncated"].as_bool() {
        Some(b) => b,
        None => v["IsTruncated"].as_str() == Some("true"),
    };
    if truncated {
        page.next = v["NextContinuationToken"].as_str().map(str::to_string);
    }
    page
}

fn percent_decode(s: &str) -> String {
    fn hex(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(h), Some(l)) = (
                bytes.get(i + 1).copied().and_then(hex),
                bytes.get(i + 2).copied().and_then(hex),
            )
        {
            out.push(h * 16 + l);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn download_object(bucket: &BucketRef, key: &str, dest: &Path) -> Result<(), String> {
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    let dest = dest
        .to_str()
        .ok_or_else(|| "cache path is not UTF-8".to_string())?;
    match bucket.kind {
        Kind::Oss => {
            let (ak, sk, _) = oss_credentials(&bucket.profile)?;
            let region = bucket.region.clone();
            if region.is_empty() {
                return Err("the bucket has no region".into());
            }
            let endpoint = if bucket.endpoint.is_empty() {
                format!("oss-{region}.aliyuncs.com")
            } else {
                bucket.endpoint.clone()
            };
            let mut cmd = Command::new(ossutil());
            cmd.args([
                "cp",
                &format!("oss://{}/{}", bucket.name, key),
                dest,
                "-e",
                &endpoint,
                "--region",
                &region,
                "-q",
            ]);
            cmd.env("OSS_ACCESS_KEY_ID", &ak)
                .env("OSS_ACCESS_KEY_SECRET", &sk);
            let out = run(&mut cmd, COPY_TIMEOUT)?;
            if !out.ok {
                return Err(failure("ossutil cp", &out));
            }
        }
        Kind::Aws => {
            let region = if bucket.region.is_empty() {
                aws_region(bucket)?
            } else {
                bucket.region.clone()
            };
            let mut cmd = Command::new("aws");
            cmd.args([
                "s3",
                "cp",
                &format!("s3://{}/{}", bucket.name, key),
                dest,
                "--region",
                &region,
                "--profile",
                &bucket.profile,
                "--only-show-errors",
            ]);
            let out = run(&mut cmd, COPY_TIMEOUT)?;
            if !out.ok {
                return Err(failure("aws s3 cp", &out));
            }
        }
        _ => {
            let mut cmd = Command::new("rclone");
            cmd.args([
                "copyto",
                &format!("{}:{}/{}", bucket.remote, bucket.name, key),
                dest,
            ]);
            let out = run(&mut cmd, COPY_TIMEOUT)?;
            if !out.ok {
                return Err(failure("rclone copyto", &out));
            }
        }
    }
    Ok(())
}

/// Cache path for a downloaded object. Components are sanitized so a key
/// can never escape the cache directory.
fn cache_bucket(bucket: &BucketRef) -> String {
    format!("{}-{}-{}", bucket.kind.id(), bucket.account, bucket.name)
}

fn account_key(acct: &Account) -> String {
    format!("{}|{}|{}", acct.kind.id(), acct.profile, acct.remote)
}

fn page_key(bucket: &BucketRef, prefix: &str, token: Option<&str>) -> String {
    format!(
        "{}|{}|{}|{}|{}",
        bucket.kind.id(),
        bucket.account,
        bucket.name,
        prefix.trim_end_matches('/'),
        token.unwrap_or("")
    )
}

fn cache_path(bucket: &str, key: &str) -> PathBuf {
    let mut path = glib::user_cache_dir().join("tudi").join("remote");
    for part in [bucket].into_iter().chain(key.split('/')) {
        let part: String = part
            .chars()
            .map(|c| if c == '/' || c == '\\' { '_' } else { c })
            .collect();
        if part.is_empty() || part == "." || part == ".." {
            continue;
        }
        path.push(part);
    }
    path
}

// ------------------------------------------------------------------ tree

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ItemKind {
    Group(Kind),
    Account,
    Bucket,
    Prefix,
}

#[derive(Clone)]
struct Item {
    id: u64,
    depth: u16,
    kind: ItemKind,
    label: String,
    meta: String,
    expanded: bool,
    loading: bool,
    loaded: bool,
    error: Option<String>,
    /// Bumped on every expansion; a reply from an older one is dropped.
    req: u64,
    account: usize,
    bucket: Option<BucketRef>,
    prefix: String,
}

#[derive(Clone)]
struct Row {
    folder: bool,
    label: String,
    meta: String,
    bucket: BucketRef,
    prefix: String,
    key: String,
    size: u64,
}

enum Msg {
    TreeBuckets {
        id: u64,
        req: u64,
        key: String,
        result: Result<Vec<BucketRef>, String>,
    },
    TreePrefixes {
        id: u64,
        req: u64,
        key: String,
        result: Result<Page, String>,
    },
    PanePage {
        serial: u64,
        append: bool,
        key: String,
        result: Result<Page, String>,
    },
    Stat {
        key: String,
        result: Result<(u64, u64), String>,
    },
    Downloaded {
        label: String,
        result: Result<PathBuf, String>,
    },
}

impl State {
    fn cached_buckets(&self, key: &str) -> Option<Vec<BucketRef>> {
        self.cache_buckets
            .get(key)
            .filter(|(_, at)| at.elapsed() < CACHE_TTL)
            .map(|(v, _)| v.clone())
    }

    fn cached_page(&self, key: &str) -> Option<Page> {
        self.cache_pages
            .get(key)
            .filter(|(_, at)| at.elapsed() < CACHE_TTL)
            .map(|(p, _)| p.clone())
    }

    fn put_buckets(&mut self, key: String, buckets: Vec<BucketRef>) {
        self.cache_buckets.insert(key, (buckets, Instant::now()));
    }

    fn put_page(&mut self, key: String, page: Page) {
        if self.cache_pages.len() >= PAGE_CACHE_MAX
            && !self.cache_pages.contains_key(&key)
            && let Some(old) = self
                .cache_pages
                .iter()
                .min_by_key(|(_, (_, at))| *at)
                .map(|(k, _)| k.clone())
        {
            self.cache_pages.remove(&old);
        }
        self.cache_pages.insert(key, (page, Instant::now()));
    }
}

struct PaneState {
    bucket: BucketRef,
    prefix: String,
    stack: Vec<(BucketRef, String)>,
    serial: u64,
    token: Option<String>,
    loading: bool,
}

struct State {
    accounts: Vec<Account>,
    items: Vec<Item>,
    next_id: u64,
    selected: Option<u64>,
    /// `(kind, bucket)` → region, for AWS.
    regions: HashMap<(String, String), String>,
    /// Whole-bucket totals, once fetched: bucket key → (bytes, objects).
    stats: HashMap<String, (u64, u64)>,
    /// Account key → its bucket list and when it was fetched.
    cache_buckets: HashMap<String, (Vec<BucketRef>, Instant)>,
    /// Page key → its listing and when it was fetched.
    cache_pages: HashMap<String, (Page, Instant)>,
    pane: Option<PaneState>,
}

// --------------------------------------------------------------- section

/// The sidebar body's minimum height before it was ever shown (measured:
/// 59 px at 100% zoom).
const BODY_MIN_GUESS: i32 = 60;

pub struct RemoteSection {
    sidebar: gtk::Box,
    /// The "Remote buckets" heading: a button that folds the section.
    heading: gtk::Button,
    chevron: gtk::Image,
    /// Everything below the heading (hidden while folded).
    body: gtk::Box,
    collapsed: Cell<bool>,
    /// The body's minimum height when last shown (0: not shown yet).
    body_min: Cell<i32>,
    on_collapse: RefCell<Option<Box<dyn Fn()>>>,
    pane: gtk::Box,
    tree_list: gtk::ListView,
    tree_store: gio::ListStore,
    tree_sel: gtk::SingleSelection,
    list: gtk::ListView,
    store: gio::ListStore,
    back: gtk::Button,
    reload: gtk::Button,
    title: gtk::Label,
    status: gtk::Label,
    spinner: gtk::Spinner,
    more: gtk::Button,
    tx: async_channel::Sender<Msg>,
    state: RefCell<State>,
    on_show: RefCell<Option<Box<dyn Fn()>>>,
    suppress: Cell<bool>,
}

fn bucket_children(
    buckets: &[BucketRef],
) -> Vec<(ItemKind, String, String, Option<BucketRef>, String)> {
    buckets
        .iter()
        .map(|b| {
            (
                ItemKind::Bucket,
                b.name.clone(),
                [b.region.as_str(), b.storage.as_str()]
                    .iter()
                    .filter(|s| !s.is_empty())
                    .copied()
                    .collect::<Vec<_>>()
                    .join(" · "),
                Some(b.clone()),
                String::new(),
            )
        })
        .collect()
}

fn prefix_children(
    page: &Page,
    bucket: &BucketRef,
    prefix: &str,
) -> Vec<(ItemKind, String, String, Option<BucketRef>, String)> {
    page.prefixes
        .iter()
        .map(|p| {
            (
                ItemKind::Prefix,
                p.strip_prefix(prefix)
                    .unwrap_or(p)
                    .trim_end_matches('/')
                    .to_string(),
                String::new(),
                Some(bucket.clone()),
                p.clone(),
            )
        })
        .collect()
}

impl RemoteSection {
    pub fn new() -> Rc<Self> {
        let (accounts, config_error) = load_accounts();

        // ---- tree
        let tree_store = gio::ListStore::new::<glib::BoxedAnyObject>();
        let tree_sel = gtk::SingleSelection::new(Some(tree_store.clone()));
        tree_sel.set_autoselect(false);
        tree_sel.set_can_unselect(true);
        let section_cell: Rc<RefCell<Option<std::rc::Weak<RemoteSection>>>> =
            Rc::new(RefCell::new(None));
        let tree_factory = gtk::SignalListItemFactory::new();
        let cell = section_cell.clone();
        tree_factory.connect_setup(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            row.add_css_class("tudi-remote-row");
            let arrow = gtk::Button::new();
            arrow.set_has_frame(false);
            arrow.add_css_class("tudi-expander");
            arrow.set_size_request(16, -1);
            let chevron = gtk::Image::from_icon_name("pan-end-symbolic");
            arrow.set_child(Some(&chevron));
            let cell = cell.clone();
            let btn = arrow.clone();
            arrow.connect_clicked(move |_| {
                let Some(r) = cell.borrow().as_ref().and_then(|w| w.upgrade()) else {
                    return;
                };
                if let Some(id) = btn
                    .widget_name()
                    .strip_prefix("remote-")
                    .and_then(|s| s.parse::<u64>().ok())
                {
                    r.toggle_item(id);
                }
            });
            let icon = crate::icons::FileIcon::default();
            icon.set_remote(true);
            icon.set_size_request(16, -1);
            let label = gtk::Label::new(None);
            label.set_xalign(0.0);
            label.set_hexpand(true);
            label.set_ellipsize(pango::EllipsizeMode::Middle);
            let meta = gtk::Label::new(None);
            meta.add_css_class("dim-label");
            meta.add_css_class("caption");
            let spinner = gtk::Spinner::new();
            spinner.set_size_request(12, 12);
            spinner.set_visible(false);
            let error = gtk::Image::from_icon_name("dialog-warning-symbolic");
            error.add_css_class("warning");
            error.set_visible(false);
            row.append(&arrow);
            row.append(&icon);
            row.append(&label);
            row.append(&meta);
            row.append(&spinner);
            row.append(&error);
            item.set_child(Some(&row));
        });
        tree_factory.connect_bind(|_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            let Some(obj) = item.item().and_downcast::<glib::BoxedAnyObject>() else {
                return;
            };
            let it = obj.borrow::<Item>();
            let Some(widget) = item.child().and_downcast::<gtk::Box>() else {
                return;
            };
            let arrow = widget.first_child().and_downcast::<gtk::Button>().unwrap();
            arrow.set_widget_name(&format!("remote-{}", it.id));
            let chevron = arrow.child().and_downcast::<gtk::Image>().unwrap();
            let icon = arrow
                .next_sibling()
                .and_downcast::<crate::icons::FileIcon>()
                .unwrap();
            let label = icon.next_sibling().and_downcast::<gtk::Label>().unwrap();
            let meta = label.next_sibling().and_downcast::<gtk::Label>().unwrap();
            let spinner = meta.next_sibling().and_downcast::<gtk::Spinner>().unwrap();
            let error = spinner.next_sibling().and_downcast::<gtk::Image>().unwrap();
            widget.set_margin_start(i32::from(it.depth) * 14 + 4);
            chevron.set_icon_name(Some(if it.expanded {
                "pan-down-symbolic"
            } else {
                "pan-end-symbolic"
            }));
            icon.set(crate::icons::Kind::Folder, false);
            icon.set_remote(true);
            label.set_text(&it.label);
            meta.set_text(&it.meta);
            spinner.set_visible(it.loading);
            if it.loading {
                spinner.start();
            } else {
                spinner.stop();
            }
            error.set_visible(it.error.is_some());
            widget.set_tooltip_text(it.error.as_deref());
        });
        let tree_list = gtk::ListView::new(Some(tree_sel.clone()), Some(tree_factory.clone()));
        tree_list.add_css_class("tudi-remote-tree");
        let tree_scroll = gtk::ScrolledWindow::builder()
            .overlay_scrolling(false)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&tree_list)
            .build();

        // The heading folds the section; it starts folded.
        let label = gtk::Label::new(Some(&tr("Remote buckets")));
        label.set_xalign(0.0);
        label.add_css_class("dim-label");
        label.add_css_class("caption");
        let chevron = gtk::Image::from_icon_name("pan-end-symbolic");
        chevron.add_css_class("dim-label");
        let heading_box = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        heading_box.append(&chevron);
        heading_box.append(&label);
        let heading = gtk::Button::builder()
            .child(&heading_box)
            .has_frame(false)
            .tooltip_text(tr("Show or hide the remote buckets"))
            .build();
        heading.add_css_class("tudi-remote-heading");
        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        body.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        body.append(&tree_scroll);
        body.set_vexpand(true);
        body.set_visible(false);
        tree_list.set_tooltip_text(Some(&tr("Double-click a row to expand or collapse")));
        let sidebar = gtk::Box::new(gtk::Orientation::Vertical, 0);
        sidebar.add_css_class("tudi-remote-sidebar");
        sidebar.append(&heading);
        sidebar.append(&body);

        // ---- pane
        let back = gtk::Button::from_icon_name("go-previous-symbolic");
        back.set_tooltip_text(Some(&tr("Back")));
        back.set_sensitive(false);
        let reload = gtk::Button::from_icon_name("view-refresh-symbolic");
        reload.set_tooltip_text(Some(&tr("Reload")));
        let title = gtk::Label::new(None);
        title.set_xalign(0.0);
        title.set_hexpand(true);
        title.set_ellipsize(pango::EllipsizeMode::Middle);
        let pane_header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        pane_header.set_margin_start(6);
        pane_header.set_margin_end(6);
        pane_header.set_margin_top(4);
        pane_header.set_margin_bottom(4);
        pane_header.append(&back);
        pane_header.append(&title);
        pane_header.append(&reload);

        let store = gio::ListStore::new::<glib::BoxedAnyObject>();
        let selection = gtk::SingleSelection::new(Some(store.clone()));
        selection.set_autoselect(false);
        selection.set_can_unselect(true);
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(|_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.add_css_class("tudi-remote-row");
            let icon = crate::icons::FileIcon::default();
            let name = gtk::Label::new(None);
            name.set_xalign(0.0);
            name.set_hexpand(true);
            name.set_ellipsize(pango::EllipsizeMode::Middle);
            let meta = gtk::Label::new(None);
            meta.set_xalign(1.0);
            meta.add_css_class("dim-label");
            meta.add_css_class("numeric");
            row.append(&icon);
            row.append(&name);
            row.append(&meta);
            item.set_child(Some(&row));
        });
        factory.connect_bind(|_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            let Some(obj) = item.item().and_downcast::<glib::BoxedAnyObject>() else {
                return;
            };
            let row = obj.borrow::<Row>();
            let Some(widget) = item.child().and_downcast::<gtk::Box>() else {
                return;
            };
            let icon = widget
                .first_child()
                .and_downcast::<crate::icons::FileIcon>()
                .unwrap();
            let name = icon.next_sibling().and_downcast::<gtk::Label>().unwrap();
            let meta = name.next_sibling().and_downcast::<gtk::Label>().unwrap();
            let kind = if row.folder {
                crate::icons::Kind::Folder
            } else {
                crate::icons::Kind::File(crate::icons::category(row.label.as_bytes()))
            };
            icon.set(kind, false);
            icon.set_remote(true);
            name.set_text(&row.label);
            meta.set_text(&row.meta);
        });
        let list = gtk::ListView::new(Some(selection.clone()), Some(factory.clone()));
        list.add_css_class("tudi-remote-list");
        list.set_single_click_activate(false);
        let list_scroll = gtk::ScrolledWindow::new();
        list_scroll.set_vexpand(true);
        list_scroll.set_child(Some(&list));

        let spinner = gtk::Spinner::new();
        spinner.set_visible(false);
        let status = gtk::Label::new(Some(&tr("Select a bucket in the sidebar.")));
        status.set_xalign(0.0);
        status.set_hexpand(true);
        status.set_ellipsize(pango::EllipsizeMode::End);
        status.add_css_class("dim-label");
        status.add_css_class("caption");
        let more = gtk::Button::with_label(&tr("Load more"));
        more.set_visible(false);
        more.add_css_class("tudi-bar-button");
        let bottom = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        bottom.set_margin_top(4);
        bottom.set_margin_bottom(4);
        bottom.set_margin_start(12);
        bottom.set_margin_end(12);
        bottom.append(&spinner);
        bottom.append(&status);
        bottom.append(&more);

        let pane = gtk::Box::new(gtk::Orientation::Vertical, 0);
        pane.append(&pane_header);
        pane.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        pane.append(&list_scroll);
        pane.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        pane.append(&bottom);

        let (tx, rx) = async_channel::unbounded::<Msg>();
        let r = Rc::new(RemoteSection {
            sidebar,
            heading,
            chevron,
            body,
            collapsed: Cell::new(true),
            body_min: Cell::new(0),
            on_collapse: RefCell::default(),
            pane,
            tree_list,
            tree_store,
            tree_sel,
            list,
            store,
            back,
            reload,
            title,
            status,
            spinner,
            more,
            tx,
            state: RefCell::new(State {
                accounts,
                items: Vec::new(),
                next_id: 1,
                selected: None,
                regions: HashMap::new(),
                stats: HashMap::new(),
                cache_buckets: HashMap::new(),
                cache_pages: HashMap::new(),
                pane: None,
            }),
            on_show: RefCell::new(None),
            suppress: Cell::new(false),
        });
        *section_cell.borrow_mut() = Some(Rc::downgrade(&r));
        r.build_initial_tree();
        if let Some(e) = config_error {
            r.set_status(&e);
        }

        // Messages from helper threads.
        let weak = Rc::downgrade(&r);
        glib::MainContext::default().spawn_local(async move {
            while let Ok(msg) = rx.recv().await {
                match weak.upgrade() {
                    Some(r) => r.handle(msg),
                    None => break,
                }
            }
        });
        let weak = Rc::downgrade(&r);
        r.tree_sel.connect_selection_changed(move |_, _, _| {
            if let Some(r) = weak.upgrade() {
                r.tree_selected();
            }
        });
        let weak = Rc::downgrade(&r);
        r.tree_list.connect_activate(move |_, pos| {
            if let Some(r) = weak.upgrade() {
                r.tree_activated(pos);
            }
        });
        let weak = Rc::downgrade(&r);
        r.list.connect_activate(move |_, pos| {
            if let Some(r) = weak.upgrade() {
                r.pane_activated(pos);
            }
        });
        let weak = Rc::downgrade(&r);
        r.back.connect_clicked(move |_| {
            if let Some(r) = weak.upgrade() {
                r.pane_back();
            }
        });
        let weak = Rc::downgrade(&r);
        r.reload.connect_clicked(move |_| {
            if let Some(r) = weak.upgrade() {
                r.force_refresh();
            }
        });
        let weak = Rc::downgrade(&r);
        r.heading.connect_clicked(move |_| {
            if let Some(r) = weak.upgrade() {
                r.set_collapsed(!r.collapsed.get());
            }
        });
        let weak = Rc::downgrade(&r);
        r.more.connect_clicked(move |_| {
            if let Some(r) = weak.upgrade() {
                r.pane_more();
            }
        });
        r
    }

    /// Whether the section shows only its heading.
    pub fn is_collapsed(&self) -> bool {
        self.collapsed.get()
    }

    /// Fold or unfold the section; tells the window (to move the divider).
    pub fn set_collapsed(&self, collapsed: bool) {
        if self.collapsed.replace(collapsed) == collapsed {
            return;
        }
        self.body.set_visible(!collapsed);
        self.chevron.set_icon_name(Some(if collapsed {
            "pan-end-symbolic"
        } else {
            "pan-down-symbolic"
        }));
        if let Some(f) = &*self.on_collapse.borrow() {
            f();
        }
    }

    pub fn set_on_collapse(&self, f: impl Fn() + 'static) {
        self.on_collapse.replace(Some(Box::new(f)));
    }

    /// Minimum heights of the sidebar part: folded (the heading alone)
    /// and unfolded (with the bucket tree).
    pub fn min_heights(&self) -> (i32, i32) {
        let min = |w: &gtk::Widget| w.measure(gtk::Orientation::Vertical, -1).0;
        let folded = min(self.heading.upcast_ref());
        // A hidden body measures 0 until it has been shown once: use the
        // last measurement while it was shown.
        if self.body.is_visible() {
            self.body_min.set(min(self.body.upcast_ref()));
        }
        let body = match self.body_min.get() {
            0 => BODY_MIN_GUESS,
            m => m,
        };
        (folded, folded + body)
    }

    pub fn sidebar_widget(&self) -> &gtk::Widget {
        self.sidebar.upcast_ref()
    }

    pub fn pane_widget(&self) -> &gtk::Widget {
        self.pane.upcast_ref()
    }

    /// Called when the tree selects a bucket or prefix, so the window can
    /// show this pane.
    pub fn set_on_select(&self, f: impl Fn() + 'static) {
        *self.on_show.borrow_mut() = Some(Box::new(f));
    }

    pub fn show_hint(&self) {
        self.set_status(&tr("Select a bucket in the sidebar."));
    }

    /// F5: drop every cached listing and fetch the current view again.
    pub fn force_refresh(&self) {
        {
            let mut st = self.state.borrow_mut();
            st.cache_buckets.clear();
            st.cache_pages.clear();
        }
        if let Some(id) = self.state.borrow().selected {
            self.refresh_node(id);
        }
        if self.state.borrow().pane.is_some() {
            self.pane_load(false);
        }
    }

    /// Re-list one expanded tree node, bypassing the cache.
    fn refresh_node(&self, id: u64) {
        let Some(idx) = self.item_index(id) else {
            return;
        };
        let (expanded, kind, account, bucket, prefix) = {
            let st = self.state.borrow();
            let it = &st.items[idx];
            (
                it.expanded,
                it.kind,
                it.account,
                it.bucket.clone(),
                it.prefix.clone(),
            )
        };
        if !expanded {
            return;
        }
        match kind {
            ItemKind::Group(_) => {}
            ItemKind::Account => {
                let acct = self.state.borrow().accounts[account].clone();
                let key = account_key(&acct);
                let (id, _depth, req, parent) = self.mark_expanding(idx);
                self.splice_items(idx, 1, &[parent]);
                let tx = self.tx.clone();
                std::thread::spawn(move || {
                    let result = list_account(&acct);
                    let _ = tx.send_blocking(Msg::TreeBuckets {
                        id,
                        req,
                        key,
                        result,
                    });
                });
            }
            ItemKind::Bucket | ItemKind::Prefix => {
                let Some(bucket) = bucket else { return };
                let key = page_key(&bucket, &prefix, None);
                let (id, _depth, req, parent) = self.mark_expanding(idx);
                self.splice_items(idx, 1, &[parent]);
                let hint = self.region_hint(&bucket);
                let tx = self.tx.clone();
                std::thread::spawn(move || {
                    let result = list_page(&bucket, hint, &prefix, None);
                    let _ = tx.send_blocking(Msg::TreePrefixes {
                        id,
                        req,
                        key,
                        result,
                    });
                });
            }
        }
    }

    // ------------------------------------------------------------- tree

    fn build_initial_tree(&self) {
        let mut st = self.state.borrow_mut();
        let accounts = st.accounts.clone();
        for kind in KIND_ORDER {
            let n = accounts.iter().filter(|a| a.kind == kind).count();
            if n == 0 {
                continue;
            }
            let id = st.next_id;
            st.next_id += 1;
            st.items.push(Item {
                id,
                depth: 0,
                kind: ItemKind::Group(kind),
                label: kind.label(),
                meta: fill(&tr("{} accounts"), &[&n]),
                expanded: false,
                loading: false,
                loaded: false,
                error: None,
                req: 0,
                account: 0,
                bucket: None,
                prefix: String::new(),
            });
        }
        drop(st);
        let items = self.state.borrow().items.clone();
        for it in &items {
            self.tree_store
                .append(&glib::BoxedAnyObject::new(it.clone()));
        }
    }

    /// Replace `removed` rows at `pos` with `items`, keeping the scroll
    /// position and the selection.
    fn splice_items(&self, pos: usize, removed: usize, items: &[Item]) {
        let objs: Vec<glib::BoxedAnyObject> = items
            .iter()
            .map(|i| glib::BoxedAnyObject::new(i.clone()))
            .collect();
        self.tree_store.splice(pos as u32, removed as u32, &objs);
        self.restore_selection();
    }

    fn restore_selection(&self) {
        let pos = {
            let st = self.state.borrow();
            st.selected
                .and_then(|id| st.items.iter().position(|i| i.id == id))
        };
        self.suppress.set(true);
        let want = pos.map_or(u32::MAX, |p| p as u32);
        if self.tree_sel.selected() != want {
            self.tree_sel.set_selected(want);
        }
        self.suppress.set(false);
    }

    /// Flag a row as expanding (and bump its request number), returning the
    /// id, depth, number and the row to splice back.
    fn mark_expanding(&self, idx: usize) -> (u64, u16, u64, Item) {
        let mut st = self.state.borrow_mut();
        let it = &mut st.items[idx];
        it.expanded = true;
        it.error = None;
        it.loading = true;
        it.req += 1;
        (it.id, it.depth, it.req, it.clone())
    }

    fn tree_selected(&self) {
        if self.suppress.get() {
            return;
        }
        let pos = self.tree_sel.selected();
        if pos == u32::MAX {
            return;
        }
        let Some(obj) = self.tree_store.item(pos) else {
            return;
        };
        let Some(obj) = obj.downcast::<glib::BoxedAnyObject>().ok() else {
            return;
        };
        let it = obj.borrow::<Item>().clone();
        self.state.borrow_mut().selected = Some(it.id);
        if let Some(f) = self.on_show.borrow().as_ref() {
            f();
        }
        match it.kind {
            ItemKind::Bucket | ItemKind::Prefix => {
                if let Some(bucket) = it.bucket {
                    self.pane_select(bucket, it.prefix);
                }
            }
            _ => self.show_hint(),
        }
    }

    fn tree_activated(&self, pos: u32) {
        let Some(obj) = self.tree_store.item(pos) else {
            return;
        };
        let Some(obj) = obj.downcast::<glib::BoxedAnyObject>().ok() else {
            return;
        };
        let id = obj.borrow::<Item>().id;
        self.toggle_item(id);
    }

    fn item_index(&self, id: u64) -> Option<usize> {
        self.state.borrow().items.iter().position(|i| i.id == id)
    }

    fn toggle_item(&self, id: u64) {
        let Some(idx) = self.item_index(id) else {
            return;
        };
        let (expanded, depth, loaded, kind, account, bucket, prefix) = {
            let st = self.state.borrow();
            let it = &st.items[idx];
            (
                it.expanded,
                it.depth,
                it.loaded,
                it.kind,
                it.account,
                it.bucket.clone(),
                it.prefix.clone(),
            )
        };
        if expanded {
            let (removed, parent) = {
                let mut st = self.state.borrow_mut();
                let end = descendant_end(&st.items, idx, depth);
                let removed = end - idx;
                st.items.drain(idx + 1..end);
                let it = &mut st.items[idx];
                it.expanded = false;
                it.loaded = false;
                it.loading = false;
                it.error = None;
                (removed, it.clone())
            };
            self.splice_items(idx, removed, &[parent]);
            return;
        }

        if loaded {
            let parent = {
                let mut st = self.state.borrow_mut();
                let it = &mut st.items[idx];
                it.expanded = true;
                it.error = None;
                it.clone()
            };
            self.splice_items(idx, 1, &[parent]);
            return;
        }

        match kind {
            ItemKind::Group(kind) => {
                let accounts = self.state.borrow().accounts.clone();
                let (_, _, _, _) = self.mark_expanding(idx);
                let new_items = {
                    let mut st = self.state.borrow_mut();
                    let mut insert = idx + 1;
                    for (i, a) in accounts.iter().enumerate() {
                        if a.kind != kind {
                            continue;
                        }
                        let cid = st.next_id;
                        st.next_id += 1;
                        st.items.insert(
                            insert,
                            Item {
                                id: cid,
                                depth: depth + 1,
                                kind: ItemKind::Account,
                                label: a.name.clone(),
                                meta: if a.profile.is_empty() {
                                    a.remote.clone()
                                } else {
                                    a.profile.clone()
                                },
                                expanded: false,
                                loading: false,
                                loaded: false,
                                error: None,
                                req: 0,
                                account: i,
                                bucket: None,
                                prefix: String::new(),
                            },
                        );
                        insert += 1;
                    }
                    if let Some(it) = st.items.get_mut(idx) {
                        it.loading = false;
                        it.loaded = true;
                    }
                    st.items[idx..insert].to_vec()
                };
                self.splice_items(idx, 1, &new_items);
            }
            ItemKind::Account => {
                let acct = self.state.borrow().accounts[account].clone();
                let key = account_key(&acct);
                if let Some(buckets) = self.state.borrow().cached_buckets(&key) {
                    let (id, depth, req, parent) = self.mark_expanding(idx);
                    self.splice_items(idx, 1, &[parent]);
                    self.insert_children(id, depth, bucket_children(&buckets), req);
                    return;
                }
                let (id, _depth, req, parent) = self.mark_expanding(idx);
                self.splice_items(idx, 1, &[parent]);
                let tx = self.tx.clone();
                std::thread::spawn(move || {
                    let result = list_account(&acct);
                    let _ = tx.send_blocking(Msg::TreeBuckets {
                        id,
                        req,
                        key,
                        result,
                    });
                });
            }
            ItemKind::Bucket | ItemKind::Prefix => {
                let Some(bucket) = bucket else { return };
                let key = page_key(&bucket, &prefix, None);
                if let Some(page) = self.state.borrow().cached_page(&key) {
                    let (id, depth, req, parent) = self.mark_expanding(idx);
                    self.splice_items(idx, 1, &[parent]);
                    self.insert_children(id, depth, prefix_children(&page, &bucket, &prefix), req);
                    return;
                }
                let (id, _depth, req, parent) = self.mark_expanding(idx);
                self.splice_items(idx, 1, &[parent]);
                let hint = self.region_hint(&bucket);
                let tx = self.tx.clone();
                std::thread::spawn(move || {
                    let result = list_page(&bucket, hint, &prefix, None);
                    let _ = tx.send_blocking(Msg::TreePrefixes {
                        id,
                        req,
                        key,
                        result,
                    });
                });
            }
        }
    }

    fn insert_children(
        &self,
        parent: u64,
        depth: u16,
        children: Vec<(ItemKind, String, String, Option<BucketRef>, String)>,
        req: u64,
    ) {
        let Some(parent_idx) = self.item_index(parent) else {
            return;
        };
        let (removed, new_items) = {
            let mut st = self.state.borrow_mut();
            if st.items[parent_idx].req != req || !st.items[parent_idx].expanded {
                return;
            }
            let end = descendant_end(&st.items, parent_idx, depth);
            let removed = end - parent_idx;
            st.items.drain(parent_idx + 1..end);
            let mut at = parent_idx + 1;
            for (kind, label, meta, bucket, prefix) in children {
                let id = st.next_id;
                st.next_id += 1;
                st.items.insert(
                    at,
                    Item {
                        id,
                        depth: depth + 1,
                        kind,
                        label,
                        meta,
                        expanded: false,
                        loading: false,
                        loaded: false,
                        error: None,
                        req: 0,
                        account: 0,
                        bucket,
                        prefix,
                    },
                );
                at += 1;
            }
            if let Some(it) = st.items.get_mut(parent_idx) {
                it.loading = false;
                it.loaded = true;
            }
            (removed, st.items[parent_idx..at].to_vec())
        };
        self.splice_items(parent_idx, removed, &new_items);
    }

    fn region_hint(&self, bucket: &BucketRef) -> Option<String> {
        self.state
            .borrow()
            .regions
            .get(&(bucket.kind.id().to_string(), bucket.name.clone()))
            .cloned()
    }

    fn handle(self: &Rc<Self>, msg: Msg) {
        match msg {
            Msg::TreeBuckets {
                id,
                req,
                key,
                result,
            } => match result {
                Ok(buckets) => {
                    self.state.borrow_mut().put_buckets(key, buckets.clone());
                    let children = bucket_children(&buckets);
                    let depth = self.item_depth(id).unwrap_or(0);
                    self.insert_children(id, depth, children, req);
                }
                Err(e) => self.item_failed(id, req, e),
            },
            Msg::TreePrefixes {
                id,
                req,
                key,
                result,
            } => match result {
                Ok(page) => {
                    self.state.borrow_mut().put_page(key, page.clone());
                    self.note_region(id, &page);
                    let prefix = self.item_prefix(id).unwrap_or_default();
                    let children = match self.item_bucket(id) {
                        Some(bucket) => prefix_children(&page, &bucket, &prefix),
                        None => Vec::new(),
                    };
                    let depth = self.item_depth(id).unwrap_or(0);
                    self.insert_children(id, depth, children, req);
                }
                Err(e) => self.item_failed(id, req, e),
            },
            Msg::PanePage {
                serial,
                append,
                key,
                result,
            } => self.pane_page(serial, append, key, result),
            Msg::Stat { key, result } => {
                if let Ok(v) = result {
                    self.state.borrow_mut().stats.insert(key.clone(), v);
                }
                let current = {
                    let st = self.state.borrow();
                    st.pane.as_ref().map(|p| cache_bucket(&p.bucket))
                };
                if current.as_deref() == Some(key.as_str()) {
                    self.refresh_status();
                }
            }
            Msg::Downloaded { label, result } => self.download_finished(&label, result),
        }
    }

    fn item_failed(&self, id: u64, req: u64, error: String) {
        let Some(idx) = self.item_index(id) else {
            return;
        };
        let item = {
            let mut st = self.state.borrow_mut();
            if st.items[idx].req != req {
                return;
            }
            let it = &mut st.items[idx];
            it.loading = false;
            it.loaded = false;
            it.error = Some(error);
            it.clone()
        };
        self.splice_items(idx, 1, &[item]);
    }

    fn item_bucket(&self, id: u64) -> Option<BucketRef> {
        let st = self.state.borrow();
        st.items
            .iter()
            .find(|i| i.id == id)
            .and_then(|i| i.bucket.clone())
    }

    fn item_prefix(&self, id: u64) -> Option<String> {
        let st = self.state.borrow();
        st.items
            .iter()
            .find(|i| i.id == id)
            .map(|i| i.prefix.clone())
    }

    fn item_depth(&self, id: u64) -> Option<u16> {
        let st = self.state.borrow();
        st.items.iter().find(|i| i.id == id).map(|i| i.depth)
    }

    fn note_region(&self, id: u64, page: &Page) {
        let Some(bucket) = self.item_bucket(id) else {
            return;
        };
        if let Some(r) = &page.region {
            self.state.borrow_mut().regions.insert(
                (bucket.kind.id().to_string(), bucket.name.clone()),
                r.clone(),
            );
        }
    }

    // ------------------------------------------------------------- pane

    fn pane_select(&self, bucket: BucketRef, prefix: String) {
        if bucket.kind == Kind::Oss {
            let key = cache_bucket(&bucket);
            let known = self.state.borrow().stats.contains_key(&key);
            if !known {
                let b = bucket.clone();
                let tx = self.tx.clone();
                std::thread::spawn(move || {
                    let result = bucket_stat(&b);
                    let _ = tx.send_blocking(Msg::Stat { key, result });
                });
            }
        }
        let mut st = self.state.borrow_mut();
        st.pane = Some(PaneState {
            bucket,
            prefix,
            stack: Vec::new(),
            serial: 0,
            token: None,
            loading: false,
        });
        drop(st);
        self.pane_load(false);
    }

    fn pane_load(&self, append: bool) {
        let (bucket, prefix, serial, token) = {
            let mut st = self.state.borrow_mut();
            let Some(p) = st.pane.as_mut() else { return };
            if !append {
                p.serial += 1;
                p.token = None;
            }
            p.loading = true;
            (
                p.bucket.clone(),
                p.prefix.clone(),
                p.serial,
                p.token.clone(),
            )
        };
        let key = page_key(&bucket, &prefix, token.as_deref());
        if !append {
            self.store.remove_all();
        }
        self.more.set_visible(false);
        self.set_title(&bucket, &prefix);
        self.back.set_sensitive(
            self.state
                .borrow()
                .pane
                .as_ref()
                .is_some_and(|p| !p.stack.is_empty()),
        );

        if let Some(page) = self.state.borrow().cached_page(&key) {
            if let Some(p) = self.state.borrow_mut().pane.as_mut() {
                p.loading = false;
            }
            self.spinner(false);
            self.apply_page(&bucket, &prefix, page, append);
            return;
        }

        self.spinner(true);
        self.set_status(&tr("Loading…"));
        let hint = self.region_hint(&bucket);
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = list_page(&bucket, hint, &prefix, token);
            let _ = tx.send_blocking(Msg::PanePage {
                serial,
                append,
                key,
                result,
            });
        });
    }

    fn pane_page(&self, serial: u64, append: bool, key: String, result: Result<Page, String>) {
        let level = {
            let mut st = self.state.borrow_mut();
            let Some(p) = st.pane.as_mut() else { return };
            if p.serial != serial {
                return;
            }
            p.loading = false;
            (p.bucket.clone(), p.prefix.clone())
        };
        self.spinner(false);
        let page = match result {
            Ok(p) => {
                self.state.borrow_mut().put_page(key, p.clone());
                p
            }
            Err(e) => {
                self.set_status(&e);
                return;
            }
        };
        self.apply_page(&level.0, &level.1, page, append);
    }

    fn apply_page(&self, bucket: &BucketRef, prefix: &str, page: Page, append: bool) {
        if let Some(r) = &page.region {
            self.state.borrow_mut().regions.insert(
                (bucket.kind.id().to_string(), bucket.name.clone()),
                r.clone(),
            );
        }
        let rows = self.page_rows(&page, bucket, prefix);
        if append {
            self.append_rows(rows);
        } else {
            self.set_rows(rows);
        }
        let next = page.next.is_some();
        if let Some(p) = self.state.borrow_mut().pane.as_mut() {
            p.token = page.next;
        }
        self.more.set_visible(next);
        self.refresh_status();
    }

    /// Status line: entries in the list, plus the bucket's whole totals when
    /// the provider gives them for free (Alibaba OSS GetBucketStat).
    fn refresh_status(&self) {
        let (key, token, loading, has_pane) = {
            let st = self.state.borrow();
            match &st.pane {
                Some(p) => (
                    Some(cache_bucket(&p.bucket)),
                    p.token.clone(),
                    p.loading,
                    true,
                ),
                None => (None, None, false, false),
            }
        };
        if !has_pane {
            self.set_status(&tr("Select a bucket in the sidebar."));
            return;
        }
        if loading {
            return;
        }
        let n = self.store.n_items();
        let mut text = if n == 0 {
            tr("This folder is empty.")
        } else if token.is_some() {
            fill(&tr("{} entries; more available"), &[&n])
        } else {
            fill(&tr("{} entries"), &[&n])
        };
        if let Some(key) = key
            && let Some((size, count)) = self.state.borrow().stats.get(&key).cloned()
        {
            text = format!(
                "{text} · {}",
                fill(
                    &tr("bucket: {} · {} objects"),
                    &[&crate::format::size(size), &count]
                )
            );
        }
        self.set_status(&text);
    }

    fn page_rows(&self, page: &Page, bucket: &BucketRef, prefix: &str) -> Vec<Row> {
        let now = glib::DateTime::now_local().ok();
        let mut rows = Vec::with_capacity(page.prefixes.len() + page.objects.len());
        for p in &page.prefixes {
            rows.push(Row {
                folder: true,
                label: p
                    .strip_prefix(prefix)
                    .unwrap_or(p)
                    .trim_end_matches('/')
                    .to_string(),
                meta: String::new(),
                bucket: bucket.clone(),
                prefix: p.clone(),
                key: String::new(),
                size: 0,
            });
        }
        for o in &page.objects {
            let mut parts = vec![crate::format::size(o.size)];
            if let (Some(iso), Some(now)) = (&o.modified, now.as_ref())
                && let Ok(t) = glib::DateTime::from_iso8601(iso, None)
            {
                parts.push(crate::format::date(t.to_unix(), now));
            }
            if !o.storage.is_empty() && !matches!(o.storage.as_str(), "Standard" | "STANDARD") {
                parts.push(o.storage.clone());
            }
            rows.push(Row {
                folder: false,
                label: o.key.strip_prefix(prefix).unwrap_or(&o.key).to_string(),
                meta: parts.join(" · "),
                bucket: bucket.clone(),
                prefix: String::new(),
                key: o.key.clone(),
                size: o.size,
            });
        }
        rows
    }

    fn pane_activated(self: &Rc<Self>, pos: u32) {
        let Some(row) = self.row_at(pos) else { return };
        if row.folder {
            let current = {
                let st = self.state.borrow();
                st.pane
                    .as_ref()
                    .map(|p| (p.bucket.clone(), p.prefix.clone()))
            };
            if let Some((bucket, prefix)) = current {
                if let Some(p) = self.state.borrow_mut().pane.as_mut() {
                    p.stack.push((bucket, prefix));
                }
                if let Some(p) = self.state.borrow_mut().pane.as_mut() {
                    p.prefix = row.prefix;
                    p.token = None;
                }
                self.pane_load(false);
            }
        } else {
            self.file_activated(row);
        }
    }

    fn pane_back(self: &Rc<Self>) {
        let Some(prev) = self
            .state
            .borrow_mut()
            .pane
            .as_mut()
            .and_then(|p| p.stack.pop())
        else {
            return;
        };
        if let Some(p) = self.state.borrow_mut().pane.as_mut() {
            p.bucket = prev.0;
            p.prefix = prev.1;
            p.token = None;
        }
        self.pane_load(false);
    }

    fn pane_more(self: &Rc<Self>) {
        self.pane_load(true);
    }

    fn file_activated(self: &Rc<Self>, row: Row) {
        let dest = cache_path(&cache_bucket(&row.bucket), &row.key);
        if dest.exists() {
            self.open_path(&dest);
            return;
        }
        let label = row.label.clone();
        let size = crate::format::size(row.size);
        if row.size > CONFIRM_BYTES {
            let parent = self.pane.root().and_downcast::<gtk::Window>();
            let dialog = adw::MessageDialog::new(
                parent.as_ref(),
                Some(&tr("Download this file?")),
                Some(&fill(
                    &tr("{} is {}. Download it to the cache?"),
                    &[&label, &size],
                )),
            );
            dialog.add_response("cancel", &tr("Cancel"));
            dialog.add_response("download", &tr("Download"));
            dialog.set_response_appearance("download", adw::ResponseAppearance::Suggested);
            dialog.set_default_response(Some("cancel"));
            let weak = Rc::downgrade(self);
            let bucket = row.bucket.clone();
            let key = row.key.clone();
            dialog.connect_response(None, move |dialog, response| {
                dialog.close();
                if response == "download"
                    && let Some(r) = weak.upgrade()
                {
                    r.start_download(bucket.clone(), key.clone(), label.clone());
                }
            });
            dialog.present();
        } else {
            self.start_download(row.bucket, row.key, label);
        }
    }

    fn start_download(self: &Rc<Self>, bucket: BucketRef, key: String, label: String) {
        let dest = cache_path(&cache_bucket(&bucket), &key);
        self.spinner(true);
        self.set_status(&fill(&tr("Downloading {}…"), &[&label]));
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = download_object(&bucket, &key, &dest).map(|()| dest);
            let _ = tx.send_blocking(Msg::Downloaded { label, result });
        });
    }

    fn download_finished(&self, label: &str, result: Result<PathBuf, String>) {
        self.spinner(false);
        match result {
            Ok(path) => {
                self.set_status(&fill(&tr("Downloaded {}"), &[&label]));
                self.open_path(&path);
            }
            Err(e) => self.set_status(&fill(&tr("Could not download {}: {}"), &[&label, &e])),
        }
    }

    fn open_path(&self, path: &Path) {
        let uri = gio::File::for_path(path).uri();
        let ctx = gio::AppLaunchContext::new();
        crate::renderer::clean_context(&ctx);
        if let Err(e) = gio::AppInfo::launch_default_for_uri(&uri, Some(&ctx)) {
            self.set_status(&fill(&tr("Could not open {}: {}"), &[&path.display(), &e]));
        }
    }

    // ------------------------------------------------------------ widgets

    fn set_title(&self, bucket: &BucketRef, prefix: &str) {
        let title = if prefix.is_empty() {
            format!("{} — {}", bucket.name, bucket.account)
        } else {
            format!(
                "{} / {} — {}",
                bucket.name,
                prefix.trim_end_matches('/'),
                bucket.account
            )
        };
        self.title.set_text(&title);
        self.title.set_tooltip_text(Some(&title));
    }

    fn set_status(&self, text: &str) {
        self.status.set_text(text);
        self.status.set_tooltip_text(Some(text));
    }

    fn spinner(&self, on: bool) {
        self.spinner.set_visible(on);
        if on {
            self.spinner.start();
        } else {
            self.spinner.stop();
        }
    }

    fn set_rows(&self, rows: Vec<Row>) {
        self.store.remove_all();
        self.append_rows(rows);
    }

    fn append_rows(&self, rows: Vec<Row>) {
        for row in rows {
            self.store.append(&glib::BoxedAnyObject::new(row));
        }
    }

    fn row_at(&self, pos: u32) -> Option<Row> {
        let obj = self.store.item(pos)?;
        let obj = obj.downcast::<glib::BoxedAnyObject>().ok()?;
        Some(obj.borrow::<Row>().clone())
    }
}

/// First index after `idx` whose depth is `<= depth` (the node's
/// descendants are the rows in between).
fn descendant_end(items: &[Item], idx: usize, depth: u16) -> usize {
    items
        .iter()
        .enumerate()
        .skip(idx + 1)
        .find(|(_, i)| i.depth <= depth)
        .map(|(i, _)| i)
        .unwrap_or(items.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oss_page_parses_string_numbers() {
        let json = r#"{
            "CommonPrefixes": [{"Prefix": "doc/"}],
            "Contents": [
                {"Key": "doc/a.pdf", "Size": "1234",
                 "LastModified": "2026-01-02T03:04:05.000Z", "StorageClass": "Standard"}
            ],
            "IsTruncated": "true",
            "NextContinuationToken": "abc"
        }"#;
        let v: serde_json::Value = serde_json::from_str(json).unwrap();
        let page = parse_page(&v, false, "doc/");
        assert_eq!(page.prefixes, vec!["doc/"]);
        assert_eq!(page.objects.len(), 1);
        assert_eq!(page.objects[0].size, 1234);
        assert_eq!(page.next.as_deref(), Some("abc"));
    }

    #[test]
    fn aws_page_decodes_url_encoded_keys() {
        let json = r#"{
            "CommonPrefixes": [{"Prefix": "%E5%90%88%E5%90%8C/"}],
            "Contents": [
                {"Key": "%E5%90%88%E5%90%8C/a%20b.pdf", "Size": 7,
                 "LastModified": "2026-01-02T03:04:05+00:00", "StorageClass": "STANDARD"}
            ],
            "IsTruncated": false
        }"#;
        let v: serde_json::Value = serde_json::from_str(json).unwrap();
        let page = parse_page(&v, true, "合同/");
        assert_eq!(page.prefixes, vec!["合同/"]);
        assert_eq!(page.objects[0].key, "合同/a b.pdf");
        assert!(page.next.is_none());
    }

    #[test]
    fn folder_objects_are_skipped() {
        let json = r#"{"Contents": [{"Key": "docs/", "Size": 0}], "IsTruncated": false}"#;
        let v: serde_json::Value = serde_json::from_str(json).unwrap();
        let page = parse_page(&v, false, "");
        assert!(page.objects.is_empty());
    }

    #[test]
    fn oss_bucket_stat_parses_strings() {
        let v: serde_json::Value =
            serde_json::from_str(r#"{"ObjectCount": "104", "Storage": "4368920790"}"#).unwrap();
        assert_eq!(parse_bucket_stat(&v), (4_368_920_790, 104));
    }

    #[test]
    fn rclone_entries_parse() {
        let json = r#"[
            {"Path": "wiki1", "Size": -1, "ModTime": "2026-12-03T18:48:32.058+09:00", "IsDir": true},
            {"Path": "a.pdf", "Size": 1424854, "ModTime": "2026-03-06T13:05:01+00:00", "IsDir": false}
        ]"#;
        let entries: Vec<RcloneEntry> = serde_json::from_str(json).unwrap();
        assert!(entries[0].is_dir);
        assert_eq!(entries[1].size, 1424854);
        assert_eq!(entries[1].path, "a.pdf");
    }

    #[test]
    fn percent_decoding_keeps_invalid_escapes() {
        assert_eq!(percent_decode("a%20b"), "a b");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%ZZ"), "%ZZ");
        assert_eq!(percent_decode("%E5%90%88"), "合");
    }

    #[test]
    fn cache_path_never_escapes_the_cache_directory() {
        let p = cache_path("b", "../../etc/passwd");
        assert!(!p.to_string_lossy().contains(".."));
        assert!(p.ends_with("b/etc/passwd"));
    }

    #[test]
    fn config_parses_accounts() {
        let text = r#"
            [[account]]
            kind = "oss"
            name = "Aliyun (work)"
            profile = "work"

            [[account]]
            kind = "b2"
            remote = "b2"
        "#;
        let cfg: RemoteCfg = toml::from_str(text).unwrap();
        assert_eq!(cfg.accounts.len(), 2);
        assert_eq!(Kind::from_id(&cfg.accounts[0].kind), Some(Kind::Oss));
        assert_eq!(Kind::from_id(&cfg.accounts[1].kind), Some(Kind::B2));
    }
}
