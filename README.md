<div align="center">
  <img src="assets/icons/abyssal-archives-small.png" width="260" alt="Abyssal Archives: a raven and a gothic cathedral under a red moon, above an open drawer of files">

# Abyssal Archives

[![CI](https://github.com/AbyssalOath/abyssal-archives/actions/workflows/ci.yml/badge.svg)](https://github.com/AbyssalOath/abyssal-archives/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/AbyssalOath/abyssal-archives)](https://github.com/AbyssalOath/abyssal-archives/releases)
![Status: pre-1.0](https://img.shields.io/badge/status-pre--1.0-orange)
![Rust: stable](https://img.shields.io/badge/rust-stable-blue)
[![License: AGPL-3.0-or-later](https://img.shields.io/badge/license-AGPL--3.0--or--later-red)](LICENSE)

</div>

**A small, self-hosted file hosting site in the style of SourceForge.**
Publish projects and releases with checksums, download counts and links that keep working.

One Rust binary and a MariaDB database, run with Docker Compose. You choose the site's name.

## Highlights

**For visitors**
- Stable download links that resume and work with `curl` and `wget`, including a "latest" link.
- SHA-256 and SHA-512 for every file, with `SHA256SUMS` and `files.json` for each release.
- No cookies, no trackers, and no JavaScript.

**For publishers**
- Releases start as drafts. Add files and Markdown notes, then publish.
- Large files are copied to the server with rsync, scp or SMB, then imported in the background.
- Old links redirect after a rename, and deleting anything published means typing its name.
- Optional member accounts with quotas, and a review before anything goes public.

**For administrators**
- One-click signed updates. A snapshot is saved first, and put back if the new version fails.
- Two-factor sign-in with authenticator apps or passkeys, which you can require.
- An audit log, sign-in lockouts, and backup and restore scripts.
- A read-only container without a shell, and no outbound requests unless you ask for them.
- Optional mirror links, plus experimental Cloudflare R2 downloads and torrent seeding through a VPN.

Not there yet: creating torrents, SMB storage and metadata stripping ([docs/FUTURE.md](docs/FUTURE.md)).

## Install

You need Docker with Compose, `openssl` and `bash`.

```bash
git clone https://github.com/AbyssalOath/abyssal-archives.git
cd abyssal-archives
./install.sh
```

The script generates the passwords, asks about the name, HTTPS and updates, then starts everything.

**Then, before you announce it:**
1. Open `/setup` at the address it prints, and create the administrator account.
2. Behind Cloudflare, [keep downloads from being challenged](docs/DOWNLOADS.md#cloudflare-keep-scripted-downloads-from-being-challenged).
3. [Schedule backups](docs/BACKUP.md), and keep a copy of `.env` with them.
4. Go through the [hardening guide](docs/HARDENING.md).

**To update,** click the version at the top left, or run `scripts/update.sh apply`.
[Updating](docs/UPDATING.md) also explains how to go back.

## Documentation

| Read this | For |
| --- | --- |
| [Installing](docs/INSTALL.md) | What `install.sh` does, reverse proxies, Caddy, a download hostname |
| [Configuration](docs/CONFIGURATION.md) | Every setting |
| [Importing](docs/IMPORT.md) | Large files and the incoming folder |
| [Downloads](docs/DOWNLOADS.md) | Stable links, Cloudflare and R2 |
| [Verifying](docs/VERIFYING.md) | Checking and signing files |
| [Members](docs/MEMBERS.md) | Accounts, quotas and review |
| [Mirrors](docs/MIRRORS.md), [torrents](docs/TORRENTS.md) | Sharing outside your server |
| [Updating](docs/UPDATING.md), [backups](docs/BACKUP.md) | Updates, undo, snapshots and restores |
| [Hardening](docs/HARDENING.md), [privacy](docs/PRIVACY.md) | Securing a site, and what is stored or sent |
| [Security review](docs/SECURITY-REVIEW.md) | Findings and fixes |
| [Architecture](docs/ARCHITECTURE.md), [releasing](docs/RELEASING.md) | How the code is organized, and how releases are made and signed |
| [Changelog](CHANGELOG.md) | What changed in each version |

[Contributions](CONTRIBUTING.md) are welcome. Please report vulnerabilities [privately](SECURITY.md).

## License

[AGPL-3.0-or-later](LICENSE). If you run a modified version for others over a network, you must
offer them its source: set `SOURCE_URL` in `.env`, and the footer links to it.
