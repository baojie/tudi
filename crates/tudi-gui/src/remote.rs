//! Remote buckets: browse Alibaba Cloud OSS and AWS S3 a page at a time.
//!
//! A bucket can hold tens of millions of objects, so listing it whole
//! would freeze the UI and cost time. This view lists the
//! buckets one per row and asks for `PAGE` entries at a time; the
//! continuation token is followed only when the user presses “Load more”.
//!
//! Nothing is mounted. Credentials stay in the CLIs' own configuration:
//! Aliyun profiles from `~/.aliyun/config.json`, the AWS CLI's profile
//! chain. `ossutil` and `aws` must be installed; their subprocess calls run
//! on helper threads like every other I/O in tudi, and the main thread only
//! applies results.
//!
//! Accounts are read from `$XDG_CONFIG_HOME/tudi/remote.toml` when it
//! exists, and otherwise detected from the installed CLIs:
//!
//! ```toml
//! [[account]]
//! provider = "oss"
//! name = "Aliyun (work)"
//! profile = "work"
//!
//! [[account]]
//! provider = "aws"
//! name = "AWS"
//! profile = "default"
//! ```

use std::cell::RefCell;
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

/// Entries requested per ListObjectsV2 call. The first page is what the
/// view shows; “Load more” fetches the next one.
const PAGE: u32 = 200;
/// Ask before downloading a file larger than this (bytes): egress costs
/// money and the file may be huge.
const CONFIRM_BYTES: u64 = 100_000_000;
/// Subprocess timeout for listings; downloads get more.
const LIST_TIMEOUT: u64 = 60;
const COPY_TIMEOUT: u64 = 3600;

thread_local! {
    static OPEN: RefCell<Option<Rc<Remote>>> = const { RefCell::new(None) };
}

/// Open the remote-buckets window (or raise it), transient for `parent`.
pub fn open(parent: &impl IsA<gtk::Window>) {
    OPEN.with(|slot| {
        if let Some(r) = slot.borrow().as_ref() {
            r.window.present();
            return;
        }
        let r = Remote::new(parent);
        *slot.borrow_mut() = Some(r.clone());
        r.window.present();
    });
}

// ---------------------------------------------------------------- config

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct AccountCfg {
    /// `oss` (Alibaba Cloud OSS) or `aws` (AWS S3).
    provider: String,
    /// Shown next to each bucket; defaults to the provider and profile.
    #[serde(default)]
    name: Option<String>,
    /// Profile in the provider CLI's own configuration.
    #[serde(default)]
    profile: Option<String>,
}

#[derive(Default, Deserialize)]
struct RemoteCfg {
    #[serde(default, rename = "account")]
    accounts: Vec<AccountCfg>,
}

impl AccountCfg {
    fn provider(&self) -> &str {
        if self.provider.is_empty() {
            "oss"
        } else {
            &self.provider
        }
    }

    fn profile(&self) -> &str {
        self.profile.as_deref().unwrap_or("default")
    }

    fn label(&self) -> String {
        if let Some(name) = &self.name {
            return name.clone();
        }
        match self.provider() {
            "aws" => format!("AWS ({})", self.profile()),
            _ => format!("Aliyun ({})", self.profile()),
        }
    }
}

/// The configured accounts, plus a parse error to show if `remote.toml` is
/// malformed.
fn load_accounts() -> (Vec<AccountCfg>, Option<String>) {
    let path = tudi_core::config::config_dir().map(|d| d.join("remote.toml"));
    if let Some(p) = path
        && let Ok(text) = std::fs::read_to_string(&p)
    {
        return match toml::from_str::<RemoteCfg>(&text) {
            Ok(c) => (
                c.accounts
                    .into_iter()
                    .filter(|a| matches!(a.provider(), "oss" | "aws"))
                    .collect(),
                None,
            ),
            Err(e) => (
                Vec::new(),
                Some(fill(&tr("Could not read {}: {}"), &[&p.display(), &e])),
            ),
        };
    }
    (detect_accounts(), None)
}

/// Zero-config default: every Aliyun CLI profile with a static AccessKey,
/// plus the AWS CLI's default profile when it has credentials.
fn detect_accounts() -> Vec<AccountCfg> {
    let mut out = Vec::new();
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
            out.push(AccountCfg {
                provider: "oss".into(),
                name: Some(format!("Aliyun ({name})")),
                profile: Some(name.into()),
            });
        }
    }
    if glib::home_dir().join(".aws/credentials").exists() {
        out.push(AccountCfg {
            provider: "aws".into(),
            name: Some("AWS".into()),
            profile: Some("default".into()),
        });
    }
    out
}

// --------------------------------------------------------------- backend

#[derive(Clone, Debug, PartialEq, Eq)]
struct BucketRef {
    provider: String,
    account: String,
    profile: String,
    name: String,
    /// Empty for an AWS bucket until its location is looked up.
    region: String,
    /// Alibaba OSS only: the bucket's public endpoint.
    endpoint: String,
    storage: String,
}

#[derive(Clone, Debug, Default)]
struct ObjInfo {
    key: String,
    size: u64,
    /// ISO 8601, as the API returned it.
    modified: Option<String>,
    storage: String,
}

#[derive(Clone, Debug, Default)]
struct Page {
    prefixes: Vec<String>,
    objects: Vec<ObjInfo>,
    next: Option<String>,
    /// The bucket's region, when the worker had to look it up.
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

fn list_account(acct: &AccountCfg) -> Result<Vec<BucketRef>, String> {
    match acct.provider() {
        "aws" => list_aws_buckets(acct),
        _ => list_oss_buckets(acct),
    }
}

fn list_oss_buckets(acct: &AccountCfg) -> Result<Vec<BucketRef>, String> {
    let (ak, sk, region) = oss_credentials(acct.profile())?;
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
            provider: "oss".into(),
            account: acct.label(),
            profile: acct.profile().into(),
            name: name.into(),
            region,
            endpoint: b["ExtranetEndpoint"].as_str().unwrap_or("").into(),
            storage: b["StorageClass"].as_str().unwrap_or("").into(),
        });
    }
    Ok(buckets)
}

fn list_aws_buckets(acct: &AccountCfg) -> Result<Vec<BucketRef>, String> {
    let mut cmd = Command::new("aws");
    cmd.args([
        "s3api",
        "list-buckets",
        "--profile",
        acct.profile(),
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
            provider: "aws".into(),
            account: acct.label(),
            profile: acct.profile().into(),
            name: name.into(),
            region: b["BucketRegion"].as_str().unwrap_or("").into(),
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

fn list_page(
    bucket: &BucketRef,
    region_hint: Option<String>,
    prefix: &str,
    token: Option<String>,
) -> Result<Page, String> {
    let region = match region_hint {
        Some(r) if !r.is_empty() => r,
        _ => bucket.region.clone(),
    };
    let region = if region.is_empty() {
        if bucket.provider == "aws" {
            aws_region(bucket)?
        } else {
            String::new()
        }
    } else {
        region
    };
    if bucket.provider == "aws" {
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
    } else {
        let (ak, sk, _) = oss_credentials(&bucket.profile)?;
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
        // A "folder object" ("dir/") duplicates a common prefix.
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
    let region = if bucket.region.is_empty() && bucket.provider == "aws" {
        aws_region(bucket)?
    } else {
        bucket.region.clone()
    };
    if bucket.provider == "aws" {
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
    } else {
        let (ak, sk, _) = oss_credentials(&bucket.profile)?;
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
    Ok(())
}

/// Cache path for a downloaded object. Components are sanitized so a key
/// can never escape the cache directory.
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

// ------------------------------------------------------------------- ui

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowKind {
    Bucket,
    Folder,
    File,
    More,
}

/// A row is self-describing so the list factory never reaches back into
/// shared state while binding.
#[derive(Clone)]
struct Row {
    kind: RowKind,
    label: String,
    meta: String,
    bucket: Option<BucketRef>,
    prefix: Option<String>,
    key: Option<String>,
    size: u64,
}

#[derive(Clone, Debug, PartialEq)]
enum Level {
    Root,
    Bucket(BucketRef),
    Prefix(BucketRef, String),
}

enum Msg {
    Buckets {
        serial: u64,
        idx: usize,
        result: Result<Vec<BucketRef>, String>,
    },
    Page {
        serial: u64,
        append: bool,
        result: Result<Page, String>,
    },
    Downloaded {
        label: String,
        result: Result<PathBuf, String>,
    },
}

struct State {
    serial: u64,
    accounts: Vec<AccountCfg>,
    buckets: Vec<BucketRef>,
    results: Vec<Option<Result<Vec<BucketRef>, String>>>,
    level: Level,
    stack: Vec<Level>,
    token: Option<String>,
    /// `(provider, bucket)` → region, once a page or download resolved it
    /// (AWS only; OSS buckets know theirs from the bucket list).
    regions: HashMap<(String, String), String>,
    loading: bool,
}

struct Remote {
    window: adw::Window,
    list: gtk::ListView,
    store: gio::ListStore,
    back: gtk::Button,
    reload: gtk::Button,
    title: gtk::Label,
    status: gtk::Label,
    spinner: gtk::Spinner,
    more: gtk::Button,
    toasts: adw::ToastOverlay,
    tx: async_channel::Sender<Msg>,
    state: RefCell<State>,
}

impl Remote {
    fn new(parent: &impl IsA<gtk::Window>) -> Rc<Self> {
        let (accounts, config_error) = load_accounts();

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
            icon.set_visible(row.kind != RowKind::More);
            let kind = match row.kind {
                RowKind::File => {
                    crate::icons::Kind::File(crate::icons::category(row.label.as_bytes()))
                }
                _ => crate::icons::Kind::Folder,
            };
            icon.set(kind, false);
            name.set_text(&row.label);
            meta.set_text(&row.meta);
        });
        let list = gtk::ListView::new(Some(selection.clone()), Some(factory.clone()));
        list.add_css_class("tudi-remote-list");
        list.set_single_click_activate(false);

        let back = gtk::Button::from_icon_name("go-previous-symbolic");
        back.set_tooltip_text(Some(&tr("Back")));
        back.set_sensitive(false);
        let reload = gtk::Button::from_icon_name("view-refresh-symbolic");
        reload.set_tooltip_text(Some(&tr("Reload")));
        let title = gtk::Label::new(Some(&tr("Remote buckets")));
        title.set_ellipsize(pango::EllipsizeMode::Middle);

        let header = adw::HeaderBar::new();
        header.pack_start(&back);
        header.set_title_widget(Some(&title));
        header.pack_end(&reload);

        let spinner = gtk::Spinner::new();
        spinner.set_visible(false);
        let status = gtk::Label::new(None);
        status.set_xalign(0.0);
        status.set_hexpand(true);
        status.set_ellipsize(pango::EllipsizeMode::End);
        status.set_selectable(true);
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

        let scroller = gtk::ScrolledWindow::new();
        scroller.set_vexpand(true);
        scroller.set_child(Some(&list));
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&scroller);
        content.append(&bottom);

        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&content));
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&toolbar));

        let window = adw::Window::builder()
            .title(tr("Remote buckets"))
            .default_width(760)
            .default_height(620)
            .build();
        window.set_transient_for(Some(parent));
        window.set_destroy_with_parent(true);
        window.set_content(Some(&toasts));

        let (tx, rx) = async_channel::unbounded::<Msg>();
        let r = Rc::new(Remote {
            window,
            list,
            store,
            back,
            reload,
            title,
            status,
            spinner,
            more,
            toasts,
            tx,
            state: RefCell::new(State {
                serial: 1,
                accounts,
                buckets: Vec::new(),
                results: Vec::new(),
                level: Level::Root,
                stack: Vec::new(),
                token: None,
                regions: HashMap::new(),
                loading: false,
            }),
        });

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
        r.list.connect_activate(move |_, pos| {
            if let Some(r) = weak.upgrade() {
                r.activate(pos);
            }
        });
        let weak = Rc::downgrade(&r);
        r.back.connect_clicked(move |_| {
            if let Some(r) = weak.upgrade() {
                r.go_back();
            }
        });
        let weak = Rc::downgrade(&r);
        r.reload.connect_clicked(move |_| {
            if let Some(r) = weak.upgrade() {
                r.fetch(false);
            }
        });
        let weak = Rc::downgrade(&r);
        r.more.connect_clicked(move |_| {
            if let Some(r) = weak.upgrade() {
                r.load_more();
            }
        });
        // Closing the window (or its parent) destroys it; let the next open
        // create a fresh one.
        r.window.connect_destroy(|_| {
            glib::idle_add_local_once(|| OPEN.with(|slot| *slot.borrow_mut() = None));
        });

        r.fetch(false);
        if let Some(e) = config_error {
            r.set_status(&e);
        }
        r
    }

    // ------------------------------------------------------------ state

    fn handle(self: &Rc<Self>, msg: Msg) {
        match msg {
            Msg::Buckets {
                serial,
                idx,
                result,
            } => self.buckets_arrived(serial, idx, result),
            Msg::Page {
                serial,
                append,
                result,
            } => self.page_arrived(serial, append, result),
            Msg::Downloaded { label, result } => self.download_finished(&label, result),
        }
    }

    fn set_status(&self, text: &str) {
        self.status.set_text(text);
        self.status.set_tooltip_text(Some(text));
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
        let obj = self
            .store
            .item(pos)?
            .downcast::<glib::BoxedAnyObject>()
            .ok()?;
        Some(obj.borrow::<Row>().clone())
    }

    fn spinner(&self, on: bool) {
        self.spinner.set_visible(on);
        if on {
            self.spinner.start();
        } else {
            self.spinner.stop();
        }
    }

    fn level(&self) -> Level {
        self.state.borrow().level.clone()
    }

    /// Fetch the current level from its first page (or the bucket list at
    /// the root).
    fn fetch(self: &Rc<Self>, append: bool) {
        let level = self.level();
        let serial = {
            let mut st = self.state.borrow_mut();
            if !append {
                st.serial += 1;
                st.token = None;
            }
            st.serial
        };
        match level {
            Level::Root => self.load_root(serial),
            Level::Bucket(b) => self.load_page(serial, b, String::new(), append),
            Level::Prefix(b, prefix) => self.load_page(serial, b, prefix, append),
        }
    }

    fn load_root(self: &Rc<Self>, serial: u64) {
        let accounts = self.state.borrow().accounts.clone();
        self.set_rows(Vec::new());
        self.more.set_visible(false);
        self.set_nav();
        if accounts.is_empty() {
            self.spinner(false);
            self.set_status(&tr(
                "No remote accounts configured (see ~/.config/tudi/remote.toml)",
            ));
            return;
        }
        {
            let mut st = self.state.borrow_mut();
            st.results = vec![None; accounts.len()];
            st.loading = true;
        }
        self.spinner(true);
        self.set_status(&tr("Loading buckets…"));
        for (idx, acct) in accounts.into_iter().enumerate() {
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                let result = list_account(&acct);
                let _ = tx.send_blocking(Msg::Buckets {
                    serial,
                    idx,
                    result,
                });
            });
        }
    }

    fn buckets_arrived(
        self: &Rc<Self>,
        serial: u64,
        idx: usize,
        result: Result<Vec<BucketRef>, String>,
    ) {
        let done = {
            let mut st = self.state.borrow_mut();
            if st.serial != serial {
                return;
            }
            if idx >= st.results.len() || st.results[idx].is_some() {
                return;
            }
            st.results[idx] = Some(result);
            if !st.results.iter().all(Option::is_some) {
                return;
            }
            let mut buckets = Vec::new();
            let mut errors = Vec::new();
            for r in st.results.iter().flatten() {
                match r {
                    Ok(bs) => buckets.extend(bs.iter().cloned()),
                    Err(e) => errors.push(e.clone()),
                }
            }
            st.buckets = buckets.clone();
            st.loading = false;
            (buckets, errors)
        };
        let (buckets, errors) = done;
        self.spinner(false);
        let rows: Vec<Row> = buckets
            .iter()
            .map(|b| Row {
                kind: RowKind::Bucket,
                label: b.name.clone(),
                meta: [b.account.as_str(), b.region.as_str(), b.storage.as_str()]
                    .iter()
                    .filter(|s| !s.is_empty())
                    .copied()
                    .collect::<Vec<_>>()
                    .join(" · "),
                bucket: Some(b.clone()),
                prefix: None,
                key: None,
                size: 0,
            })
            .collect();
        if rows.is_empty() {
            self.set_status(&tr("No buckets found"));
        } else {
            self.set_status(&fill(&tr("{} buckets"), &[&rows.len()]));
        }
        self.append_rows(rows);
        if !errors.is_empty() {
            self.toast(&fill(
                &tr("{} account(s) could not be listed: {}"),
                &[&errors.len(), &errors.join(" | ")],
            ));
        }
    }

    fn load_page(self: &Rc<Self>, serial: u64, bucket: BucketRef, prefix: String, append: bool) {
        let token = if append {
            let st = self.state.borrow();
            if st.serial != serial {
                return;
            }
            st.token.clone()
        } else {
            None
        };
        if append {
            // Prevent a second click while the next page is in flight.
            self.more.set_visible(false);
        } else {
            self.set_rows(Vec::new());
            self.more.set_visible(false);
        }
        self.set_nav();
        self.spinner(true);
        self.set_status(&tr("Loading…"));
        {
            let mut st = self.state.borrow_mut();
            st.loading = true;
            if !append {
                st.token = None;
            }
            st.level = if prefix.is_empty() {
                Level::Bucket(bucket.clone())
            } else {
                Level::Prefix(bucket.clone(), prefix.clone())
            };
        }
        let hint = self
            .state
            .borrow()
            .regions
            .get(&(bucket.provider.clone(), bucket.name.clone()))
            .cloned();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = list_page(&bucket, hint, &prefix, token);
            let _ = tx.send_blocking(Msg::Page {
                serial,
                append,
                result,
            });
        });
    }

    fn page_arrived(self: &Rc<Self>, serial: u64, append: bool, result: Result<Page, String>) {
        let level = {
            let mut st = self.state.borrow_mut();
            if st.serial != serial {
                return;
            }
            st.loading = false;
            st.level.clone()
        };
        self.spinner(false);
        let page = match result {
            Ok(p) => p,
            Err(e) => {
                self.set_status(&e);
                self.toast(&fill(&tr("Could not list: {}"), &[&e]));
                return;
            }
        };
        let Some(bucket) = bucket_of(&level) else {
            return;
        };
        if let Some(region) = &page.region {
            self.state.borrow_mut().regions.insert(
                (bucket.provider.clone(), bucket.name.clone()),
                region.clone(),
            );
        }
        let prefix = match &level {
            Level::Prefix(_, p) => p.as_str(),
            _ => "",
        };
        let rows = page_rows(&page, bucket, prefix);
        if !append {
            self.set_rows(rows);
        } else {
            self.append_rows(rows);
        }
        let total = self.store.n_items() as usize;
        let next = page.next.is_some();
        {
            let mut st = self.state.borrow_mut();
            st.token = page.next;
        }
        self.more.set_visible(next);
        if total == 0 {
            self.set_status(&tr("This folder is empty."));
        } else if next {
            self.set_status(&fill(&tr("{} entries; more available"), &[&total]));
        } else {
            self.set_status(&fill(&tr("{} entries"), &[&total]));
        }
    }

    fn load_more(self: &Rc<Self>) {
        let level = self.level();
        let serial = self.state.borrow().serial;
        match level {
            Level::Root => {}
            Level::Bucket(b) => self.load_page(serial, b, String::new(), true),
            Level::Prefix(b, prefix) => self.load_page(serial, b, prefix, true),
        }
    }

    fn set_nav(&self) {
        let level = self.level();
        let stack_empty = self.state.borrow().stack.is_empty();
        self.back.set_sensitive(!stack_empty);
        let title = match level {
            Level::Root => tr("Remote buckets"),
            Level::Bucket(b) => format!("{} — {}", b.name, b.account),
            Level::Prefix(b, p) => {
                let p = p.trim_end_matches('/');
                format!("{} / {}", b.name, p)
            }
        };
        self.title.set_text(&title);
        self.title.set_tooltip_text(Some(&title));
    }

    fn navigate(self: &Rc<Self>, level: Level) {
        {
            let mut st = self.state.borrow_mut();
            let current = st.level.clone();
            st.stack.push(current);
            st.level = level;
            st.token = None;
        }
        self.fetch(false);
    }

    fn go_back(self: &Rc<Self>) {
        let Some(level) = self.state.borrow_mut().stack.pop() else {
            return;
        };
        self.state.borrow_mut().level = level;
        self.fetch(false);
    }

    fn activate(self: &Rc<Self>, pos: u32) {
        let Some(row) = self.row_at(pos) else {
            return;
        };
        match row.kind {
            RowKind::Bucket => {
                if let Some(b) = row.bucket {
                    self.navigate(Level::Bucket(b));
                }
            }
            RowKind::Folder => {
                if let (Some(b), Some(prefix)) = (row.bucket, row.prefix) {
                    self.navigate(Level::Prefix(b, prefix));
                }
            }
            RowKind::File => self.file_activated(row),
            RowKind::More => self.load_more(),
        }
    }

    fn file_activated(self: &Rc<Self>, row: Row) {
        let (Some(bucket), Some(key)) = (row.bucket, row.key) else {
            return;
        };
        let dest = cache_path(&bucket.name, &key);
        if dest.exists() {
            self.open_path(&dest);
            return;
        }
        let label = row.label.clone();
        let size = crate::format::size(row.size);
        if row.size > CONFIRM_BYTES {
            let dialog = adw::MessageDialog::new(
                Some(&self.window),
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
            self.start_download(bucket, key, label);
        }
    }

    fn start_download(self: &Rc<Self>, bucket: BucketRef, key: String, label: String) {
        let dest = cache_path(&bucket.name, &key);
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
            Err(e) => {
                self.set_status(&fill(&tr("Could not download {}: {}"), &[&label, &e]));
                self.toast(&fill(&tr("Could not download {}: {}"), &[&label, &e]));
            }
        }
    }

    fn open_path(&self, path: &Path) {
        let uri = gio::File::for_path(path).uri();
        if let Err(e) = gio::AppInfo::launch_default_for_uri(&uri, None::<&gio::AppLaunchContext>) {
            self.toast(&fill(&tr("Could not open {}: {}"), &[&path.display(), &e]));
        }
    }

    fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::new(text));
    }
}

fn bucket_of(level: &Level) -> Option<&BucketRef> {
    match level {
        Level::Bucket(b) | Level::Prefix(b, _) => Some(b),
        Level::Root => None,
    }
}

fn page_rows(page: &Page, bucket: &BucketRef, prefix: &str) -> Vec<Row> {
    let now = glib::DateTime::now_local().ok();
    let mut rows = Vec::with_capacity(page.prefixes.len() + page.objects.len());
    for p in &page.prefixes {
        let label = p
            .strip_prefix(prefix)
            .unwrap_or(p)
            .trim_end_matches('/')
            .to_string();
        rows.push(Row {
            kind: RowKind::Folder,
            label,
            meta: String::new(),
            bucket: Some(bucket.clone()),
            prefix: Some(p.clone()),
            key: None,
            size: 0,
        });
    }
    for o in &page.objects {
        let label = o.key.strip_prefix(prefix).unwrap_or(&o.key).to_string();
        let mut parts = vec![crate::format::size(o.size)];
        if let (Some(iso), Some(now)) = (&o.modified, now.as_ref())
            && let Ok(t) = glib::DateTime::from_iso8601(iso, None)
        {
            parts.push(crate::format::date(t.to_unix(), now));
        }
        // The storage class matters when it is not the default (IA, Archive…).
        if !o.storage.is_empty() && !matches!(o.storage.as_str(), "Standard" | "STANDARD") {
            parts.push(o.storage.clone());
        }
        let meta = parts.join(" · ");
        rows.push(Row {
            kind: RowKind::File,
            label,
            meta,
            bucket: Some(bucket.clone()),
            prefix: None,
            key: Some(o.key.clone()),
            size: o.size,
        });
    }
    rows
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
        assert!(p.ends_with("b/etc/passwd") || p.ends_with("b/etc/passwd"));
    }

    #[test]
    fn config_parses_accounts() {
        let text = r#"
            [[account]]
            provider = "oss"
            name = "Aliyun (work)"
            profile = "work"

            [[account]]
            provider = "aws"
            profile = "default"
        "#;
        let cfg: RemoteCfg = toml::from_str(text).unwrap();
        assert_eq!(cfg.accounts.len(), 2);
        assert_eq!(cfg.accounts[0].label(), "Aliyun (work)");
        assert_eq!(cfg.accounts[1].label(), "AWS (default)");
    }
}
