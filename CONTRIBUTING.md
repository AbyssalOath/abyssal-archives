# Contributing

Thanks for your interest! This is a small project; keep changes small, readable
and focused.

## Before opening a pull request

```bash
cargo fmt --all
cargo clippy --all-targets --all-features -- -D warnings
cargo test
# with a throwaway MariaDB (the tests wipe it; without this they skip themselves):
TEST_DATABASE_URL=mysql://root:<pw>@127.0.0.1:<port>/filehost_test cargo test
```

More tests, for the parts they cover:

```bash
python3 tests/backup_restore.py    # backup.sh and restore.sh on a throwaway site (Docker)
python3 tests/update_undo.py       # updates, undone, and killed at every step (Docker)
python3 tests/browser/flow.py http://localhost:8080   # real browser (Playwright), FRESH site only
cargo test -- --ignored            # network: mirror Verify, and R2 against a local S3 server (src/r2.rs)
```

CI runs all of these except the last, plus shellcheck, actionlint, gitleaks and a Trivy
scan of the image. `cargo audit` and `cargo deny` run when dependencies change, and weekly.

## Running it without Docker

```bash
docker compose up -d mariadb       # with DB_PUBLISH=true: database on 127.0.0.1:$DB_PORT
STORAGE_PATH=./data/dev-storage INCOMING_PATH=./data/dev-incoming cargo run
# LISTEN_ADDR=127.0.0.1:8090 cargo run   # if 8080 is taken
```

Building never needs a database, and migrations run at startup. How the code is
organized: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Ground rules

- **No JavaScript**, with one exception: `static/passkeys.js`, because browsers
  offer passkeys only to scripts. It loads only on pages with a passkey prompt
  and makes no requests. Everything else is HTML forms, server rendering and
  CSS. CI rejects any other `<script>` tag or `.js` file.
- **No hardcoded site name or branding.** Everything visible comes from settings.
- **Runtime-checked SQL** (`sqlx::query`/`query_as`), never the `query!` macros.
- **Never buffer whole files in memory**; stream uploads, imports and downloads.
- Schema changes go in a new file in `migrations/` (never edit an applied one).
- Comment the *why*, keep modules small.
- Security-relevant changes: add a test, and a row in docs/SECURITY-REVIEW.md.

## License of contributions

This project is licensed under the GNU AGPL, version 3 or later
([LICENSE](LICENSE)). By submitting a contribution you agree that it is
licensed under the same terms.
