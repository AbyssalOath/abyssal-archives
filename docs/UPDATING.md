# Updating, and undoing an update

An update installs a signed release. Before it changes anything, it saves a
snapshot of the whole site. If the new version does not start, the snapshot is put
back by itself. You can also go back later.

## From the website

**Admin, click the version next to the site's name** (`/admin/update`):

- **Check for updates** asks GitHub for the newest version, once per click.
- **Check every hour** does that by itself. A newer version then shows as a pulsing
  red notice at the top left, for administrators only. `install.sh` asks about this.
- **Update now**, **Undo this update** and **Back up now** ask for your password
  again, and for your second factor if you have one. All of it is in the log.

The website cannot touch Docker. It leaves one line in a folder, and a small service
on the server does the work. `install.sh` offers to set it up; later:

```bash
scripts/updater.sh install    # needs sudo and systemd
scripts/updater.sh remove
```

## From the command line

This always works, also when the website, the database or the internet is down (going
back needs none of them):

```bash
scripts/update.sh check          # is there a newer version?
scripts/update.sh apply          # update to it (asks first)

scripts/rollback.sh list         # the snapshots
scripts/rollback.sh undo         # undo the last update (asks first)
scripts/rollback.sh undo <id>    # return to another snapshot
scripts/rollback.sh snapshot     # save one now
scripts/rollback.sh resume       # after a crash or power cut
```

After a crash in the middle, `resume` finishes the job; the service does that by
itself when the server starts. Before the switch to the new version, the site simply
starts again. After it, the snapshot is put back.

## What an update does

While the site is running:

1. Checks that the version is newer, that no import is running, and that there is
   enough free space (`STORAGE_MIN_FREE_BYTES` stays free).
2. Downloads the release and checks its signature: it must have been made by this
   repository's release workflow for exactly this version. The signed list names the
   image by its digest.

Then the site is away, usually for about a minute, longer with a large database:

3. Stops everything and saves the snapshot.
4. Replaces the program files and the image, and adds new settings to `.env`.
5. Starts the new version. If it does not answer within `UPDATE_START_TIMEOUT_SECS`
   (15 minutes, for long database changes) or keeps crashing, the snapshot is put
   back.

If you changed program files, such as `docker-compose.yml`, the update stops and names
them. Put your changes into `docker-compose.override.yml`, which updates leave alone.

After an update, a git checkout shows the new files as changes, because the update
does not touch git. To go back to updating with git: `git fetch --tags`, then
`git checkout -f v<version>` with the version you run.

## What undo does

It returns the site to exactly how it was when the snapshot was saved: database,
stored files, incoming folder, `.env`, Caddyfile, certificates and program.
**Everything done since is taken back**, including passwords changed, accounts
disabled and passkeys removed since. Everyone is signed out. If you disabled an
account because of an incident, do it again.

The present state is saved first, so an undo can be undone. Files that were copied to
Cloudflare R2 since are deleted there. If the database could not be read at that
moment, check the bucket yourself.

## Snapshots

In `SNAPSHOT_HOST_PATH` (`./data/snapshots`), readable only by you. They hold every
secret of the site.

- Stored files take no extra space, because they never change once written: the
  snapshot uses hard links. If the folder is on another disk, the links go into a
  hidden folder next to the storage folder. On file systems without hard links the
  files are copied, or the update stops if there is no room.
- Everything else is copied, about 200 MB for a small site. The incoming folder is
  copied too, for free on XFS and Btrfs; on ext4 it needs its full size.
- The newest three are kept (`SNAPSHOT_KEEP`), and always the last one from an update.

**A snapshot is not a backup.** It is on the same disk as the site. Keep backups
elsewhere too: [BACKUP.md](BACKUP.md).

## With git

For example to run unreleased code: make a backup (`scripts/backup.sh`) and a snapshot
(`scripts/rollback.sh snapshot`), then `git pull` and `./install.sh`. It asks only about
settings that are new. Database changes run at startup; only the snapshot can take them
back.

## Prebuilt image or your own build

`install.sh` asks a new install how to get the program: the signed prebuilt image, or
building it here. The answer is `APP_IMAGE_SOURCE` in `.env` (`release` or `build`).
With `release`, files that are not exactly a released version are built anyway, and a
wrong signature stops the install. An update always uses the prebuilt image.

A fork that publishes its own releases sets `UPDATE_REPO=owner/name`.
