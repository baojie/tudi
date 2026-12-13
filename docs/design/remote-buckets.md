# Remote buckets (OSS / S3 / B2 / Drive / FTP)

Design of the remote view; the decision and its consequences are
[ADR-034](../decisions.md) and [ADR-035](../decisions.md), the code is
`crates/tudi-gui/src/remote.rs`.

## What it is

A section of the main window, not a mount and not a second window:

- the sidebar is a vertical split: the **local folder tree** above, the
  **remote tree** below. The remote section is folded to its heading
  (“› Remote buckets”) by default; click the heading, or drag the divider
  up, to unfold it, and drag the divider to set its height. Dragging it
  down to the heading folds it again. The height and the folded state are
  remembered in `state.toml` ([ADR-040](../decisions.md));
- the right side is a stack of the **local tabs** and the **remote pane**;
  selecting a bucket or prefix in the tree shows the pane.

The tree is grouped **provider → account → bucket → common prefix**. A
provider with no configured accounts is not shown.

## Lazy loading

Nothing is listed until the user acts:

| Action | I/O |
|---|---|
| expand a provider | none: its accounts come from configuration |
| expand an account | one bucket list (`ListBuckets` / `rclone lsd`) |
| expand a bucket or prefix | one page of that level's prefixes |
| select a bucket or prefix | one page for the pane |
| “Load more” | the next page |

A failed request marks only the node (warning icon and tooltip) or the
pane's status; the local tree, tabs and search never wait for it. Every
reply carries the node id, the expansion's request number and the pane's
serial; stale replies are dropped.

## Backends

| Provider | Buckets | One level | Credentials |
|---|---|---|---|
| Alibaba Cloud OSS | `ossutil api list-buckets` | `api list-objects-v2 --delimiter / --max-keys 200` | `~/.aliyun/config.json` profile; key passed in the child's environment |
| AWS S3 | `aws s3api list-buckets` | `s3api list-objects-v2 --max-keys 200` | AWS CLI profile chain |
| B2 / Dropbox / Google Drive / WebDAV / FTP | `rclone lsjson remote: --max-depth 1` | `rclone lsjson remote:path --max-depth 1` | rclone's own remote configuration |

OSS/S3 page on the server. rclone has no paged listing, so its folder is
fetched once and paged in memory (token = offset); personal folders are
small, and the work stays on a helper thread. AWS bucket regions are
looked up with `get-bucket-location` when the bucket list does not say.

## Configuration

`$XDG_CONFIG_HOME/tudi/remote.toml`, when present, replaces detection:

```toml
[[account]]
kind = "oss"              # oss | aws | b2 | dropbox | drive | webdav | ftp
name = "Aliyun (work)"    # shown in the tree
profile = "work"          # oss/aws: profile in the CLI's configuration

[[account]]
kind = "b2"
name = "Backblaze B2"
remote = "b2"             # rclone remote
```

Without the file: every Aliyun profile with a static AccessKey, the AWS
`default` profile when `~/.aws/credentials` exists, and every rclone
remote whose type is `b2`, `dropbox`, `drive`, `webdav` or `ftp`.

## Caching and refresh

Bucket lists and listing pages (including continuation tokens) are kept in
memory for five minutes; revisiting a bucket or prefix in that window makes
no request. Failures are not cached. **F5** while the remote pane is shown,
or the pane's Reload button, clears every cached listing, re-lists the
selected expanded tree node and reloads the pane. Remote folders use the
local folder icon in purple instead of blue; files keep the file icon.

## Rows and actions

- Tree rows show a chevron (click to expand/collapse), an icon, the name
  and a dim detail column (account profile, region/storage, …). Double
  click or Enter toggles too.
- The pane lists common prefixes first, then objects, with size, date and
  non-standard storage class. Double-click a folder to drill in (Back
  returns); the pane keeps its own level stack.
- Double-click an object downloads it to
  `~/.cache/tudi/remote/<provider>-<account>-<bucket>/<key>` (components
  sanitized; a key can never escape the cache) and opens it with the
  default application. Files over 100 MB ask first.
- AWS keys are URL-encoded in ListObjectsV2 replies (`EncodingType: url`)
  and are decoded; OSS and rclone replies are plain.

## Limits

- One `max-keys=200` page per request; no recursive listing.
- rclone providers fetch a whole folder per page (see above).
- No upload, delete, rename, preview or thumbnail.
- The remote pane has no search index; memory search covers local files.
