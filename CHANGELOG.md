# Changelog

Notable changes to this project, newest first.

## [Unreleased]

### Added

- New releases start as drafts that only their owner and administrators see. Add
  the files and notes, then press Publish. Members submit a draft for review, so
  unfinished releases no longer fill the review list. Published releases do not
  change. This adds a database migration.
- Links with the old name of a renamed project or version now redirect to the new
  one. This works for renames made from now on.
- Updates with one click, or with `scripts/update.sh`. An exact snapshot of the whole
  site is saved first, and put back by itself if the new version does not start.
  **Undo this update** or `scripts/rollback.sh undo` returns to it later, and works
  without the website, the database or the internet
  ([docs/UPDATING.md](docs/UPDATING.md)).
- The version is at the top left for administrators, with a "Check for updates" button
  and an optional hourly check. `install.sh` asks about it; it is off unless you say yes.
- `install.sh` can use the signed prebuilt image instead of building the program.
- Releases come with prebuilt images for amd64 and arm64, SHA-256 and SHA-512
  checksums, and Cosign signatures ([docs/RELEASING.md](docs/RELEASING.md)).
- `scripts/restore.sh` restores a backup, in place or on a new machine. It checks
  the backup before changing anything, saves the current state first, and puts it
  back if a step fails. CI tests it on a real site.
- Passkeys as a second factor (Bitwarden, Zoho Vault, phones, security keys and
  others), next to authenticator apps. You can use both, and they share the
  recovery codes. Needs `TOTP_ENABLED=true` and an https `PUBLIC_URL`. This adds
  a database migration, and the site's first script, used on passkey prompts
  only.
- "Require two-factor authentication" in the settings, for administrators or
  everyone. Accounts without it can only set it up. Users shows who has it.
- The log (Admin, Log) now covers sign-ins and failed attempts, account and 2FA
  changes, uploads, edits, imports, mirrors, settings, and downloads of
  unpublished files, with the address (per `LOG_IP_MODE`) and the result. It can
  be filtered. This adds a database migration.
- `AUDIT_RETENTION_DAYS`: log entries are now deleted after 365 days. Before,
  they were kept forever; set `0` to keep that.

### Security

- Sign-in lockouts now survive a restart. The counts are stored for at most 24 hours,
  without addresses or names. This adds a database migration.
- `scripts/backup.sh` no longer writes an unencrypted backup when encryption is set
  up but `age` or `gpg` is missing. It stops and says so. It also no longer leaves
  a cut-off dump behind when the dump fails, and adds checksums.
- Password guesses sent at the same moment no longer get past the lockout: each
  one is counted before it is checked.
- The sign-in lockout counts failures per account, however the name is spelled.
  Before, `álice` reached the account `alice` with a count of its own.
- Wrong second-factor codes now lead to a lockout even if the password is entered
  again in between. Before, a right password cleared the count, so someone who
  knew it could keep guessing authenticator codes. The same applies to removing
  the authenticator app.
- Updated `ammonia` (HTML sanitizer) for RUSTSEC-2026-0716. This site was not
  affected: it does not allow the tags involved.
- Files a member uploads into a published release can no longer become public
  without review. Before, when one file of a multi-file upload was refused, the
  files stored before it went public at once. Even a successful upload was
  public for a moment.
- Updated the dependencies and the base of the app image, which clears all
  known vulnerabilities reported by `cargo audit` and the fixable high-severity
  findings in the image.

### Changed

- Cloudflare R2 is labeled experimental.
- Updated the bundled MariaDB (11.8.9 to 11.8.10, with crash recovery fixes)
  and Caddy (2.11.7 to 2.11.9, with security fixes).
- Replaced the unmaintained `chrono` library with `time`. Dates look and are
  entered the same. A file in the incoming folder with an impossible
  modification date shows "unknown".
- Dependencies and the image are also checked every Monday, so new security
  advisories are noticed without a push.
- A shorter README. Its details are now in `docs/INSTALL.md`, `docs/CONFIGURATION.md`
  and `docs/ARCHITECTURE.md`.
- `/p/<project>/latest/download` serves the newest recommended file, even if a
  newer release has none yet. Before, it answered 404 in that case. The
  release's Files page says when this applies.

### Fixed

- `scripts/backup.sh` works again when run as a normal user. It stopped with
  "Permission denied" before saving anything, because only the app may enter
  the storage folder.
- Creating a new release no longer breaks the "latest" links. `/latest`, the
  "Latest" badge and the home page skip a release until it has files.
- Changing the R2 bucket no longer breaks downloads. Before, they were
  redirected to the new bucket although the files had never been copied there.
  Now each file is served from this server until its copy is in the new
  bucket. This adds a database migration.
- "Recompute hashes" no longer deletes a file's copy on R2 to upload it again.
  If the server's own file turns out to be damaged, the copy is kept and the
  error message says where it is. Before, that good copy was deleted too.
- Renaming a project or version no longer leaves old copies public on R2 when
  an upload or deletion fails. Deletions are now retried until they work, and
  the Storage page lists those still waiting. This adds a database migration.
- Unpublished or deleted files no longer stay available from Cloudflare's
  cache for up to a day when downloads come from R2: copies are now stored
  with `Cache-Control: no-store`, and existing ones are changed in place. This
  adds a database migration, and every download counts as an R2 request.
- Two releases that trade names no longer lose an R2 copy, which broke the
  download link.
