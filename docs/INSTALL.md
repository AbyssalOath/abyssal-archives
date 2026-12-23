# Installing

You need Docker Engine with the Compose plugin, `openssl` and `bash`.

```bash
git clone https://github.com/AbyssalOath/abyssal-archives.git
cd abyssal-archives
./install.sh
```

Then open the URL it prints, go to **`/setup`** and create the administrator account.
There is no default password. `/setup` works only once; after that it points visitors
at `/register` ([MEMBERS.md](MEMBERS.md)). All settings: [CONFIGURATION.md](CONFIGURATION.md).

## What install.sh does

`install.sh` is idempotent: every question is skipped when its answer is
already in `.env`, secrets are never regenerated, and existing values are
never changed. Settings added by newer versions are appended with their
defaults, so re-running it is also how you upgrade (see [Updating](UPDATING.md#with-git)).

1. Checks for `docker`, `docker compose` and `openssl`.
2. Creates `.env` (mode 600) with random database passwords
   (`openssl rand -hex 24`). MariaDB gets no host port unless you set
   `DB_PUBLISH=true` (then only on `127.0.0.1:DB_PORT`).
3. Asks for the **site name** (required, no default), an optional **tagline**,
   and the **Docker project name** (default: the slugified site name), which
   prefixes all container, image and volume names. Values are quoted so spaces,
   `$`, `#` and quotes survive Docker Compose's `.env` parsing.
4. Creates the host folders for **storage** and **incoming** (`./data/storage`,
   `./data/incoming` by default) and gives the container user (UID/GID 10001)
   access: directly, with passwordless sudo, or through a one-off root
   container. If all of those fail it prints the exact `chown` command to run.
5. Asks for the host **HTTP port** (suggests the next free one if 8080 is taken).
6. Asks how HTTPS is handled:
   1. **Your own reverse proxy** (NGINX Proxy Manager, Cloudflare Tunnel,
      Traefik...): asks for the public HTTPS URL, sets `COOKIE_SECURE=true` and
      prints the upstream `http://<host-ip>:<port>` to point the proxy at.
   2. **Caddy** (bundled, `caddy` Compose profile): with a domain, writes a
      Caddyfile that gets a Let's Encrypt certificate automatically and binds
      the app port to `127.0.0.1`. Without a domain, uses Caddy's internal CA
      (`tls internal`) for a hostname or IP. Browsers will warn until Caddy's
      root CA is trusted (see [Caddy](#caddy)).
   3. **Local testing**: plain HTTP on `http://localhost:<port>`, `COOKIE_SECURE=false`.
7. Asks for an optional separate **download base URL** (e.g. `https://dl.example.com`).
8. Asks about **external sharing**:
   1. **None** (default).
   2. **Admin-curated mirrors/torrent links**: sets `EXTERNAL_MIRRORS_ENABLED=true`,
      no extra containers ([docs/MIRRORS.md](MIRRORS.md)).
   3. **Self-seeding through a VPN container** (advanced, experimental; includes 2):
      prints the risks, requires typing `yes`, asks for the VPN provider and
      credentials (secrets typed hidden), generates `QBT_PASSWORD`, pre-seeds
      qBittorrent's config and enables the `seeder` profile
      ([docs/TORRENTS.md](TORRENTS.md)).
9. Writes `COMPOSE_PROFILES` once, from all choices (e.g. `caddy,seeder`).
10. Asks whether to look for updates every hour, and, on a new install, whether to
   download the signed prebuilt image or build the program here.
11. Gets the image, runs `docker compose up -d`, offers the service for one-click
   updates ([docs/UPDATING.md](UPDATING.md)), then prints the URL,
   the enabled options, the `/setup` reminder, the incoming folder path with a
   ready-to-copy `rsync` command, and for option 3 the qBittorrent Web UI
   location (127.0.0.1 only, via SSH tunnel) and the result of
   `scripts/check-seeder-ip.sh`.

An existing `Caddyfile` is backed up (`Caddyfile.bak.<time>`) before
install.sh writes a new one, and an existing qBittorrent config is never
overwritten.

## Changing the site name or download URL later

- In the browser: **/admin/settings** (takes effect immediately).
- From the shell: `scripts/set-site-name.sh "New Name"` or
  `scripts/set-download-url.sh https://dl.example.com`, then
  `docker compose up -d app` (recreates the container with the new environment).

`SITE_NAME`, `SITE_TAGLINE` and `DOWNLOAD_BASE_URL` are copied from `.env`
into the database at every start **until** a different value is saved in
/admin/settings. From then on the admin page wins. To hand control back to
`.env`, save the same value as `.env` on the settings page, or run either script
with `--reset-override` (needs the stack running).

## Reverse proxies

The app honors `X-Forwarded-For` and `X-Forwarded-Proto` only from peers in
`TRUSTED_PROXIES` (default: loopback and Docker's bridge range), for logging,
rate limiting and HTTPS detection. Proxies on other machines must be added;
see [docs/HARDENING.md](HARDENING.md#client-ips-and-trusted-proxies).

### NGINX Proxy Manager / Cloudflare Tunnel

Point the proxy host (or tunnel ingress) at `http://<host-ip>:<HTTP_PORT>` and
terminate HTTPS there. **Uploads through the proxy are only for small files**
(`MAX_UPLOAD_BYTES`, default 90 MB). Large files go through the
[incoming folder](IMPORT.md), so no `client_max_body_size` changes are needed.

For long downloads, this optional NGINX Proxy Manager **Advanced** snippet
streams files instead of spooling them to the proxy's disk:

```nginx
proxy_buffering off;
proxy_read_timeout 3600s;
proxy_send_timeout 3600s;
```

### Caddy

With `COMPOSE_PROFILES=caddy`, Caddy publishes ports 80/443 and proxies to the
app. With a public domain it uses Let's Encrypt automatically (ports 80 and 443
must be reachable from the internet). Without one, it uses its internal CA, and
browsers warn until you trust Caddy's root certificate:

```bash
docker compose exec caddy cat /data/caddy/pki/authorities/local/root.crt > caddy-root.crt
```

Import `caddy-root.crt` as a trusted root CA on each client (Windows:
`certlm.msc` → Trusted Root Certification Authorities; Linux:
`/usr/local/share/ca-certificates/` + `update-ca-certificates`; Firefox has
its own certificate store). Caddy's certificate data lives in the `caddy_data`
volume, so the root stays the same across restarts. See `Caddyfile.example`.

## A separate download hostname

Downloads can be served from a different hostname (say `dl.example.com`) than
the site, e.g. to route big transfers differently from the HTML pages. The
same app serves both: `/download/{id}` needs no cookies or session and works
under any `Host` header.

1. Point the second hostname at the same app: a DNS-only (unproxied) record to
   your server plus a proxy host in NPM or Caddy for `dl.example.com` →
   `http://<host-ip>:<HTTP_PORT>`, or a second hostname/ingress rule in your
   tunnel config pointing at the same service.
2. Set **Download base URL** in /admin/settings (or `DOWNLOAD_BASE_URL` in
   `.env`) to `https://dl.example.com`. Every download link on the site now
   points there; no template changes are involved.

> **Cloudflare:** Cloudflare's terms have historically restricted serving
> large amounts of non-HTML content (such as big binary downloads) through its
> proxy and CDN on standard plans. Check the current terms before routing
> large downloads through Cloudflare; a DNS-only download hostname avoids the
> question.

## Passwords and 2FA

The admin password can be changed at /admin/password; optional 2FA
(authenticator app, passkeys) is at /admin/2fa (with `TOTP_ENABLED=true`), and
/admin/settings can require it. Locked out of 2FA:
`docker compose exec app /app/filehost admin reset-2fa`. Members use
/my/password and /my/2fa; the admin can reset either for them under Users.

## Using the database from the host

MariaDB has no host port by default. If a host tool needs it, set `DB_PUBLISH=true`
and re-run `./install.sh`.
