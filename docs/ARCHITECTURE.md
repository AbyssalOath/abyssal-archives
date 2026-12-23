# Architecture

One Rust binary (axum, Askama templates, MariaDB through sqlx) that renders every page
on the server.

## Project layout

```
src/
  main.rs            CLI entry (serve, `import`, `admin reset-2fa`, `healthcheck`)
  lib.rs             module list, server startup
  config.rs          env parsing and validation
  dates.rs           UTC date formats for pages, files.json and R2 signing
  state.rs           AppState, download URL helpers
  settings.rs        site settings (env seeding, admin overrides)
  routes/            public.rs (pages, stable URLs, latest, files.json),
                     auth.rs (setup, register, login, roles),
                     admin.rs (admin + member workspace), members.rs (users,
                     review, limits), account.rs, mod.rs (router, middleware)
  importer.rs        bulk imports: batches, duplicates, skips, free space
  r2.rs              optional Cloudflare R2 copy: S3 SigV4 client, sync job
  update.rs          update check, and requests to scripts/updater.sh on the host
  tree.rs            release files as a folder tree for the templates
  db/                models.rs, queries.rs, mod.rs (pool + migrations)
  storage/           mod.rs (StorageBackend trait), local.rs, smb.rs (stub)
  incoming.rs        incoming-folder scan and path validation
  hashing.rs         SHA-256 + SHA-512 in one streaming pass
  checksums.rs       SHA256SUMS / SHA512SUMS format
  sanitize.rs        metadata-stripper trait and registry (stub, empty)
  mirrors.rs         mirror URL validation, quick-add builders, SSRF-safe Verify
  guard.rs           rate limit, admin gate, Origin check, timeouts, HSTS
  limits.rs          connection/download caps, free-space check
  fsid.rs            file identity pinning for imports (TOCTOU)
  passkeys.rs        Passkeys (WebAuthn): host binding, open challenges
  totp.rs            TOTP, recovery codes, secret encryption, QR SVG
  restore.rs         cleans up a restored database (for scripts/restore.sh)
  integrity.rs       background storage integrity check
  net.rs             trusted proxies, client IP, IP truncation for logs
  seeder.rs          Seeder trait (stub) and qBittorrent client skeleton
  torrent.rs         .torrent generation stub
  ratelimit.rs       sign-in lockouts
  range.rs markdown.rs util.rs views.rs error.rs
templates/           Askama templates (base.html layout, admin/, my/)
static/              the theme and tab icon, embedded in the binary
migrations/          SQL migrations
scripts/             backup.sh, restore.sh, update.sh, rollback.sh, updater.sh (service for
                     one-click updates), release.sh, set-site-name.sh, set-download-url.sh,
                     the seeder scripts, and lib/ (shared code)
tests/               database, browser and Docker tests (see CONTRIBUTING.md)
```

## Design notes and simplifications

Where the requirements left room, the simplest option was chosen:

- Crate and binary are called `filehost`; nothing carries a site or brand name.
- **Env vs. admin settings:** `.env` values apply until overridden in
  /admin/settings (per setting); see [INSTALL.md](INSTALL.md#changing-the-site-name-or-download-url-later).
- **Download counting:** a download is counted for GET requests starting at
  byte 0 (full downloads and first segments), so resumes and segmented
  downloaders don't inflate counts. HEAD requests are not counted.
- **Filenames** are sanitized to a conservative ASCII set (other characters
  become `_`); files are stored under random UUID keys, never their names.
- **Imports copy between the two bind mounts:** `rename()` cannot cross mount
  points, even on one disk, so with separate `storage` and `incoming` mounts an
  import copies and then deletes the original. [docs/IMPORT.md](IMPORT.md)
  shows a single-mount override that makes imports an instant rename.
- **Login rate limit:** per client IP and per username; after 5 failures each
  further one doubles a lockout (30 s up to 15 min), also across restarts. Sessions
  end after 30 minutes idle or 12 hours, whichever comes first.
- **`MAX_UPLOAD_BYTES`** applies to a whole upload request (all files in it).
- **Recompute hashes** marks a file failed when its SHA-256 changed, not
  just when its size did: silently publishing a new checksum would hide
  corruption.
- During a recompute the file is briefly not downloadable (status `hashing`);
  a recompute interrupted by a restart simply returns the file to `ready`.
- **`files.status` also has `hashing`** (beyond importing/ready/failed): it
  marks a file whose hashes are being recomputed, so it is briefly hidden like
  any non-ready file. It was added by an earlier migration and is kept rather
  than removed by a destructive one.
- **Mirror Verify** treats a successful check of a previously failed mirror
  as `pending`, not `approved`: the admin re-approves deliberately.
- **Migrated mirrors:** the old single `mirror_url` per file became an
  approved admin mirror in `file_mirrors` (label = host name). They are only
  shown publicly while `EXTERNAL_MIRRORS_ENABLED` is on.
- **`STORAGE_BACKEND=smb`** starts but logs a warning; every file operation
  fails with "not implemented".
- Forwarded headers are trusted only from `TRUSTED_PROXIES`; from any other
  peer they are ignored.
