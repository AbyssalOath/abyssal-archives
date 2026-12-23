# Privacy

What this application collects, stores, logs, and sends elsewhere, in plain
language. "The operator" is whoever runs this site.

## Visitors (anyone downloading files)

- **No cookies.** Public pages and downloads never set a cookie.
- **No accounts, sessions, analytics, tracking pixels, fonts or CDNs.**
  Every page, stylesheet and image comes from this server; public
  pages have no JavaScript at all. (Signing in with a passkey uses one small
  script from this server, which sends nothing anywhere itself.)
- **Nothing per visitor is stored in the database.** The only thing a
  download changes is an aggregate counter (`download_count`) on the file.
  There is no table of who downloaded what.
- **Images in project descriptions** can only come from this site; links to
  images on other servers are removed, because loading them would tell those
  servers your IP address.
- **Links to other sites** (mirrors, links in descriptions, "Source code" in the footer) carry
  `rel="noopener noreferrer"` and public pages send
  `Referrer-Policy: no-referrer`, so the other site is not told which page you
  came from. (The admin and login pages use `same-origin`: the browser then
  tells only this site where a form was submitted from, which the CSRF
  protection needs, and still tells other sites nothing.) **Clicking a mirror or torrent link takes you to that host**, which
  then sees your IP address like any website you visit.

## Logs

- Each request is logged with method, path (never the query string), status
  and timing, plus the client's address according to `LOG_IP_MODE`:
  - `truncated` (default): IPv4 /24, IPv6 /48 (e.g. `203.0.113.0/24`), which is
    enough to spot abuse without identifying a person;
  - `none`: no address at all;
  - `full`: the complete address.
- Failed logins and rate-limit hits are logged with the same truncated
  address (the audit log below names the account). **Passwords, usernames typed at login, cookies, session tokens,
  CSRF tokens and query strings never appear in the server log.**
- Logs go to the container's standard output (`docker compose logs app`).
  **Retention is up to the operator**: Docker's default `json-file` driver
  keeps logs until the container is removed. Set rotation in
  `/etc/docker/daemon.json`, e.g.
  `{"log-driver":"json-file","log-opts":{"max-size":"10m","max-file":"5"}}`,
  and keep only what you need.
- Rate limiting keeps recent client addresses **in memory only**, forgotten on
  restart. The one exception is failed sign-ins and account requests: a lockout
  must survive a restart, so their counts are stored for at most 24 hours. The
  address and the name are stored as a hash made with a secret that is not in the
  database, never as themselves.

## Accounts (the administrator and members)

- Per account: username, Argon2id password hash, role and state (pending,
  active, disabled), and (if 2FA is used) the TOTP secret **encrypted** with
  a key kept outside the database (`TOTP_ENCRYPTION_KEY`) plus hashed
  recovery codes. For passkeys: the name you gave it, its public key and
  credential ID, and when it was added and last used. The private key never
  leaves the password manager or device.
- Account requests (/register, only when the admin allows them) store the
  username, password hash and the optional note the applicant writes for the
  admin. **No e-mail address is asked for and no e-mail is ever sent**: the
  applicant learns the outcome by signing in. A rejected request is deleted.
- Members' upload limit / quota overrides and their requests for more (the
  values asked for, the reason they give, the admin's decision and note).
- Deleting a member deletes their account, projects and files.
- The **audit log** (Admin, Log; administrators only) records sign-ins and
  failed attempts, account and 2FA changes, changes to projects, releases and
  files, settings, and downloads of files that are **not published**: when,
  which account, from where, what, and whether it worked. **Public downloads
  are never in it.**
  - The address follows `LOG_IP_MODE`, so it is truncated by default.
  - A username typed at sign-in is stored only if that account exists,
    otherwise as "(unknown account)", because people sometimes type their
    password there. Passwords and codes are never stored.
  - Entries are deleted after `AUDIT_RETENTION_DAYS` (default 365, `0` = never),
    also those of deleted accounts.
- Sessions: only a SHA-256 hash of the session token is stored, with
  creation/last-activity times and expiry. Expired sessions are deleted.
- The admin pages are never cached (`Cache-Control: no-store`).

## What leaves the server

**Nothing**, unless you use one of these opt-in features:

| Feature | What goes out | To whom |
|---|---|---|
| Mirror **Verify** (admin click) | one HTTP(S) download of the mirror URL; reveals this server's IP (or the `VERIFY_PROXY_URL` proxy's) | the mirror host |
| **Check for updates** (admin click, or every hour if you turn that on) | a request for this project's newest version number. Nothing about your site; GitHub sees this server's IP address (or the `VERIFY_PROXY_URL` proxy's) | GitHub |
| Installing a release (`install.sh`, `scripts/update.sh`, **Update now**) | downloads of the release, its image and the public keys that signatures are checked with; they see this server's IP address | GitHub, Sigstore, and the registries of the bundled images |
| **Seeder** profile (qBittorrent behind a VPN) | BitTorrent traffic for torrents you add | peers, via your VPN provider |
| Caddy with a domain | ACME certificate requests | Let's Encrypt |
| **Cloudflare R2** (Admin, Storage; experimental) | published files (uploads and deletions, signed with your R2 API key) | Cloudflare R2 |

With R2 serving downloads, visitors' browsers are redirected to your R2
custom domain, so Cloudflare (not this server) sees those requests. The
redirect itself carries no visitor data.

The app never phones home. On its own it contacts nobody, not even for updates, unless
you turn on the hourly check. Mirror discovery and federation are
off and not implemented.

## Backups

`scripts/backup.sh` writes the database and configuration (owner-only
files, optionally encrypted with `age` or `gpg`). The database contains no
visitor data beyond aggregate download counts; it does contain the account
data listed above.
