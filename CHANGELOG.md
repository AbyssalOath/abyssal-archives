# Changelog

Notable changes to this project, newest first.

## [Unreleased]

## [0.1.0] - 2026-12-23

The first release: a small, self-hosted file hosting site in the style of SourceForge.

- **Downloads:** projects and releases with stable links that resume and work with `curl`
  and `wget`, SHA-256 and SHA-512 checksums, and download counts. Visitors get no cookies,
  trackers or JavaScript.
- **Publishing:** releases start as drafts. Large files are copied to the server and
  imported in the background. Old links redirect after a rename.
- **Members (optional):** accounts with quotas, and a review before anything goes public.
- **Security:** two-factor sign-in with authenticator apps or passkeys, which you can
  require, lockouts after failed sign-ins, and an audit log.
- **Updates:** with one click or `scripts/update.sh`. A snapshot is saved first and put back
  if the new version does not start. `scripts/rollback.sh undo` goes back later
  ([Updating](docs/UPDATING.md)).
- **Backups:** scripts to back up and restore a site ([Backups](docs/BACKUP.md)).
- **Signed images** for amd64 and arm64, or build it yourself with `install.sh`.

Experimental: downloads from Cloudflare R2, and torrent seeding through a VPN.

Not there yet: creating torrents, SMB storage and metadata stripping
([Future direction](docs/FUTURE.md)).

To install it, see [Installing](docs/INSTALL.md).
