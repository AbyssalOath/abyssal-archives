# Backups and recovery

A complete backup has three parts:

1. **Database** (projects, releases, file records, settings, the admin
   account): `scripts/backup.sh`.
2. **Configuration** (`.env` with all secrets incl. `TOTP_ENCRYPTION_KEY`,
   which also unlocks the R2 secret stored in the database,
   `Caddyfile`, compose override files): also `scripts/backup.sh`.
3. **File storage** (`STORAGE_HOST_PATH`, the actual ISOs): large, so backed
   up separately with your usual tools.

## scripts/backup.sh

```bash
scripts/backup.sh                                   # -> ./backups/
BACKUP_DIR=/srv/backups/site scripts/backup.sh      # elsewhere
BACKUP_AGE_RECIPIENT=age1... scripts/backup.sh      # encrypt with age
BACKUP_GPG_RECIPIENT=ops@example.org scripts/backup.sh  # or with gpg
```

- `db-<time>.sql`: `mariadb-dump --single-transaction` through the compose
  service (needs the stack running).
- `config-<time>.tar.gz`: `.env`, `Caddyfile`, compose overrides (and
  qBittorrent's config if readable).
- `backup-<time>.sha256`: checksums of both, checked before a restore.
- Files are created owner-only (umask 077, mode 600). The script refuses to
  write into the storage or incoming folders or `./data`, so backups are
  never downloadable through the site. `./backups/` is git-ignored.
- **Encrypt** whenever the backup leaves this machine: the config archive
  holds every secret. With neither recipient set, the script says so loudly. If
  the encryption tool is missing, it stops instead of writing a readable backup.

Copy backups off the server (another machine, object storage). A backup on
the same disk does not survive a disk failure.

## File storage

```bash
# example: incremental copy to another machine
sudo rsync -a --delete ./data/storage/ backup-host:/backups/<site>/storage/
```

Files keep their UUID names; the database maps them to releases, so restore
storage and database from about the same point in time. After a restore,
**Verify storage integrity** on the admin dashboard re-hashes everything.

## Restore

```bash
scripts/restore.sh                       # list the backups in BACKUP_DIR
scripts/restore.sh 20260102-030405       # restore that one
```

It checks the backup, loads it next to the live database, shows what is in both,
and asks you to type `restore`. Until then nothing has changed. After that:

- the current state is saved as a normal backup first, and the script prints the
  command to go back to it;
- if a step fails, the previous database is put back and the site starts again;
- an older backup is updated to the installed version. A backup from a newer
  version is refused: update the code first;
- everyone is signed out. Passwords, disabled accounts and passkeys are as they
  were in the backup, so check **Users** if you changed something because of an
  incident;
- `.env` stays, except `TOTP_ENCRYPTION_KEY`, which has to match the database.

Afterwards run **Verify storage integrity** on the dashboard.

Encrypted backups: gpg asks for your key as usual. For age, set
`BACKUP_AGE_IDENTITY=/path/to/key.txt`.

### Stored files

The script counts the stored files that are missing. To bring them back, point it
at your copy of the storage folder:

```bash
scripts/restore.sh 20260102-030405 --storage /mnt/backup/storage
```

No `sudo` needed: Docker does the copying. It copies only files that are missing or have the wrong size, and deletes
nothing. Files added after the backup stay on the disk, unused, so that going back
works.

### On a new machine

```bash
git clone <repo-url> <repo-name> && cd <repo-name>
scripts/restore.sh /mnt/backup/db-20260102-030405.sql --storage /mnt/backup/storage
```

Keep `config-<time>.tar.gz` and `backup-<time>.sha256` next to the dump. Without
an `.env` here, the script takes the configuration from the backup, then runs
`install.sh`.

### Cloudflare R2

The bucket is not part of a backup.

- **Restoring the site in place:** files published after the backup are removed from
  the bucket. Copies that may no longer match are uploaded again; until then this
  server serves those files.
- **On another machine:** R2 is disconnected, so trying out a restore cannot change
  the real site's bucket. If the new machine takes over, enter the secret access key
  again at `/admin/storage` and turn uploads and serving back on.

To undo an update, use a snapshot instead: [UPDATING.md](UPDATING.md). It also brings
back the stored files, the settings and the old version.

Lost `TOTP_ENCRYPTION_KEY` (or 2FA device and recovery codes)? On the server:
`docker compose exec app /app/filehost admin reset-2fa`, then sign in with
the password and set up 2FA again.
