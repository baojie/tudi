# Remote buckets (OSS / S3)

Design of the remote-buckets view; the decision and its consequences are
[ADR-034](../decisions.md), the code is `crates/tudi-gui/src/remote.rs`.

## What it is

A window, opened from the folder-remote button or `tudi --remote`, that
lists the buckets of the configured accounts and browses one bucket one
page at a time. It is **not** a mount: no FUSE, no gvfs, no index, no
watcher. A stalled network can slow this window down; it cannot block the
local file browser, because every subprocess call runs on a helper thread.

## Why paging

A production bucket can hold tens of millions of objects. `ListObjectsV2` with
`delimiter=/` returns the entries of a single “directory” (common
prefixes and objects); the view asks for `PAGE` = 200 of them and shows
the continuation token as a **Load more** button. Nothing is fetched
until the user asks, and no page is ever listed recursively.

## Data flow

```
 GTK main thread                 helper thread                CLI
 ───────────────                 ─────────────                ───
 open window ──► load_root ──►  list_account(acct)  ──►  ossutil api list-buckets
      ▲                                                        aws s3api list-buckets
      │ Msg::Buckets {serial,…}
      └──────────────────────────────┐
 activate bucket ──► load_page ──►  list_page(bucket,prefix,token)
      ▲                                    │
      │ Msg::Page {serial,append,…}        └──►  ossutil api list-objects-v2
      └────────────────────────────────────       aws s3api list-objects-v2
```

`serial` is bumped on every navigation and non-append reload; a reply
whose serial no longer matches is dropped. Appending a page keeps the
serial, so its rows land under the ones already shown.

## Credentials and configuration

Nothing secret is stored by tudi:

- **OSS**: the profile named in `remote.toml` is read from
  `~/.aliyun/config.json` (AccessKey + region); `ossutil` gets the key
  through `OSS_ACCESS_KEY_ID` / `OSS_ACCESS_KEY_SECRET`, not argv.
- **AWS**: `aws` uses its own profile chain (`~/.aws`), selected with
  `--profile`.

`$XDG_CONFIG_HOME/tudi/remote.toml`, when present, replaces detection:

```toml
[[account]]
provider = "oss"          # or "aws"
name = "Aliyun (work)"    # shown in the bucket rows
profile = "work"          # profile in the CLI's configuration
```

Without the file, every Aliyun profile with a static AccessKey is used,
plus the AWS `default` profile when `~/.aws/credentials` exists.

## Rows and navigation

- Root: one row per bucket. The detail column shows account, region and
  storage class, so identical bucket names in two accounts stay apart.
- Bucket/prefix: common prefixes (“folders”, with a trailing `/`) then
  objects. Activating a folder drills in; the header shows
  `bucket / prefix` and Back returns.
- Activating a file downloads it to
  `~/.cache/tudi/remote/<bucket>/<key>` (components sanitized; a key can
  never escape the cache) and opens it with the default application.
  Files over 100 MB ask first.
- AWS keys are URL-encoded in ListObjectsV2 replies (`EncodingType:
  url`) and are decoded for display; OSS replies are plain.

## Limits

- One `max-keys=200` page per request; no recursive or full listing.
- No upload, delete, rename, preview or thumbnail.
- A bucket's region is taken from the bucket list (OSS) or looked up with
  `get-bucket-location` once (AWS) and cached for the window's lifetime.
- A missing `ossutil`/`aws` binary or an expired credential is reported
  in the status line; other accounts keep working.
