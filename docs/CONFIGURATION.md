# Configuration

Everything is configured in `.env` (see [`.env.example`](../.env.example), which
documents every variable). The app validates its settings at startup and
lists every problem at once.

| Variable | Default | Purpose |
|---|---|---|
| `COMPOSE_PROJECT_NAME` | `filehost` | Prefix for container, image and volume names |
| `COMPOSE_PROFILES` | *(empty)* | `caddy` for the bundled Caddy, `seeder` for the VPN seeder |
| `HTTP_PORT` | `8080` | Host port for the app (container always listens on 8080) |
| `APP_HTTP_BIND` | `0.0.0.0` | Host address the app port binds to (`127.0.0.1` behind Caddy) |
| `MARIADB_ROOT_PASSWORD`, `MARIADB_PASSWORD` | generated | Database passwords |
| `MARIADB_DATABASE`, `MARIADB_USER` | `filehost` | Database name and user |
| `DB_PORT` | `3306` | Host port for MariaDB (127.0.0.1, only with `DB_PUBLISH=true`) |
| `DATABASE_URL` | generated | For running the binary on the host; inside Docker the app uses `mariadb:3306` |
| `SITE_NAME` | **required** | Site name (header, titles, footer) |
| `SITE_TAGLINE` | *(empty)* | Line under the site name |
| `PUBLIC_URL` | *(empty)* | Public address of the site, e.g. `https://files.example.com` |
| `DOWNLOAD_BASE_URL` | *(empty)* | Separate host for downloads; blank = relative links |
| `COOKIE_SECURE` | `true` if `PUBLIC_URL` is https | Secure flag on the session cookie |
| `STORAGE_BACKEND` | `local` | `local`, or `smb` (stub, see [docs/STORAGE.md](STORAGE.md)) |
| `STORAGE_PATH` | `/data/storage` | Storage directory (container path) |
| `INCOMING_PATH` | `/data/incoming` | Incoming folder (container path) |
| `STORAGE_HOST_PATH` | `./data/storage` | Host directory mounted at `STORAGE_PATH` |
| `INCOMING_HOST_PATH` | `./data/incoming` | Host directory mounted at `INCOMING_PATH` |
| `IMPORT_MIN_AGE_SECS` | `30` | Files changed more recently are "still being copied" |
| `ALLOW_WEB_UPLOAD` | `true` | Enable browser uploads (small files) |
| `MAX_UPLOAD_BYTES` | `90000000` | Max browser upload request size (under Cloudflare's ~100 MB cap) |
| `ALLOW_REGISTRATION` | `false` | Initial value of "Allow account requests" (then set in /admin/settings; see [docs/MEMBERS.md](MEMBERS.md)) |
| `TORRENT_ENABLED` | `false` | `.torrent` route: 404 when false, 501 (stub) when true |
| `TORRENT_TRACKERS` | *(empty)* | Comma-separated announce URLs (future) |
| `TORRENT_PIECE_LENGTH` | `4194304` | Torrent piece size, power of two (future) |
| `SIGN_CHECKSUMS` | `false` | Serve the admin-made `SHA256SUMS.asc` ([docs/VERIFYING.md](VERIFYING.md)); 404 when false |
| `STRIP_METADATA` | `false` | Metadata stripping for images/PDFs (stub, see [docs/SANITIZE.md](SANITIZE.md)) |
| `EXTERNAL_MIRRORS_ENABLED` | `false` | Show approved mirror/torrent links publicly (admin toggle wins once saved) |
| `TORRENT_DHT_ENABLED` | `false` | Future generated torrents public (DHT/PEX) instead of private |
| `MIRROR_DISCOVERY_ENABLED`, `FEDERATION_ENABLED` | `false` | Stubs: no routes, no network calls |
| `VPN_SERVICE_PROVIDER`, `VPN_TYPE`, `OPENVPN_USER`, `OPENVPN_PASSWORD`, `WIREGUARD_PRIVATE_KEY`, `WIREGUARD_ADDRESSES`, `SERVER_COUNTRIES`, `VPN_PORT_FORWARDING` | *(empty)*, `openvpn`, ..., `on` | gluetun settings for the `seeder` profile |
| `QBT_WEBUI_PORT` | `8081` | Host loopback port of the qBittorrent Web UI (`seeder`) |
| `QBT_USERNAME`, `QBT_PASSWORD` | `admin`, generated | qBittorrent Web UI login (`seeder`) |
| `QBT_CONFIG_HOST_PATH` | `./data/qbittorrent` | qBittorrent config directory (`seeder`) |
| `QBT_URL` | *(empty)* | For the future in-app seeder integration; unused |
| `SESSION_IDLE_TIMEOUT_MINS`, `SESSION_ABSOLUTE_TIMEOUT_HOURS` | `30`, `12` | Session lifetime |
| `ARGON2_MEMORY_KIB`, `ARGON2_ITERATIONS`, `ARGON2_PARALLELISM` | `19456`, `2`, `1` | Password hashing (OWASP) |
| `TOTP_ENABLED`, `TOTP_ENCRYPTION_KEY` | `false`, generated | Makes 2FA available (authenticator apps and passkeys); key encrypts TOTP secrets |
| `TRUSTED_PROXIES`, `CLIENT_IP_HEADER` | loopback + `172.16.0.0/12`, `x-forwarded-for` | Who may set forwarded headers ([HARDENING](HARDENING.md)) |
| `ADMIN_ALLOWED_CIDRS`, `ADMIN_HOST` | *(empty)* | Opt-in: admin only from these IPs / on this host |
| `SETUP_ENABLED` | `true` (install.sh sets `false` once an admin exists) | `/setup` availability |
| `HSTS_ENABLED`, `HSTS_INCLUDE_SUBDOMAINS` | `false` | Opt-in HSTS |
| `LOG_IP_MODE` | `truncated` | `none` / `truncated` (/24, /48) / `full` |
| `AUDIT_RETENTION_DAYS` | `365` | Days to keep audit log entries (`0` = forever) |
| `REQUEST_TIMEOUT_SECS`, `RATE_LIMIT_PER_MINUTE` | `30`, `600` | Request time and per-IP request budget |
| `MAX_CONNECTIONS`, `MAX_CONNECTIONS_PER_IP` | `1024`, `64` | Connection caps |
| `DOWNLOAD_MAX_CONCURRENT`, `DOWNLOAD_MAX_PER_IP` | `64`, `4` | Concurrent downloads |
| `IMPORT_CONCURRENCY`, `STORAGE_MIN_FREE_BYTES` | `1`, `1G` | Hashing jobs at once; free-space reserve |
| `VERIFY_PROXY_URL` | *(empty)* | Proxy for mirror Verify and update checks |
| `UPDATE_CHECK_HOURLY` | `false` | Ask GitHub for a new version every hour (install.sh asks) |
| `APP_IMAGE_SOURCE` | `build` | `release` = signed prebuilt image, `build` = built here |
| `SNAPSHOT_HOST_PATH`, `SNAPSHOT_KEEP` | `./data/snapshots`, `3` | Snapshots for undoing updates |
| `UPDATES_HOST_PATH` | `./data/updates` | Where the website leaves update requests for the host |
| `UPDATE_START_TIMEOUT_SECS` | `900` | How long a new version may take to start before it is undone |
| `UPDATE_REPO` | `AbyssalOath/abyssal-archives` | For forks that publish their own releases |
| `SOURCE_URL` | the `UPDATE_REPO` page on GitHub | "Source code" link in the footer. **Set it if you changed the code:** the AGPL requires offering your version's source to the site's users |
| `BACKUP_DIR`, `BACKUP_AGE_RECIPIENT`, `BACKUP_GPG_RECIPIENT` | see [docs/BACKUP.md](BACKUP.md) | Where backups go, and who can decrypt them |
| `APP_MEMORY_LIMIT`, `APP_CPUS`, `APP_PIDS_LIMIT` | `1g`, `2`, `256` | App container limits |
| `DB_PUBLISH` | `false` | Publish MariaDB on 127.0.0.1:`DB_PORT` |
| `RUST_LOG` | `info,sqlx=warn` | Log filter |

`SMB_HOST`, `SMB_SHARE`, `SMB_USERNAME`, `SMB_PASSWORD`, `SMB_DOMAIN` are
documented for the future SMB backend and not read today.
