#!/bin/bash
set -e # exit immediately if any command fails

# Restores a backup made by scripts/backup.sh: the database, and on a machine
# without .env also the configuration. The backup is checked and loaded next to
# the live database first, so a bad one changes nothing. What it replaces is
# backed up before, and put back if anything goes wrong. See docs/BACKUP.md.
#
#   scripts/restore.sh                      # list the backups
#   scripts/restore.sh 20260102-030405      # restore that one (asks first)
#   scripts/restore.sh /mnt/usb/db-20260102-030405.sql.gpg
#   scripts/restore.sh TIME --storage DIR   # also copy missing files from DIR
#   scripts/restore.sh TIME --yes           # do not ask
#
# BACKUP_DIR as for backup.sh. Encrypted with age: BACKUP_AGE_IDENTITY=key.txt

cd "$(dirname "$0")/.."
# shellcheck source=scripts/lib/env.sh
source scripts/lib/env.sh
# shellcheck source=scripts/lib/db.sh
source scripts/lib/db.sh
umask 077

die() {
        echo "ERROR: $*" >&2
        exit 1
}

backup_dir="${BACKUP_DIR:-./backups}"
wanted="" storage_from="" yes=0
while [ $# -gt 0 ]; do
        case "$1" in
        --yes) yes=1 ;;
        --storage)
                [ -d "${2:-}" ] || die "--storage needs a folder."
                storage_from="$(realpath "$2")"
                shift
                ;;
        -*) die "Unknown option: $1 (see the top of scripts/restore.sh)" ;;
        *)
                [ -z "$wanted" ] || die "Restore one backup at a time."
                wanted="$1"
                ;;
        esac
        shift
done

if [ -z "$wanted" ]; then
        echo "Backups in ${backup_dir}, oldest first:"
        found=0
        for f in "$backup_dir"/db-*.sql*; do
                [ -f "$f" ] || continue
                found=1
                t="${f##*/db-}"
                echo "  ${t%%.sql*}  ($(du -h "$f" | cut -f1)$([[ "$f" == *.sql ]] || echo ", encrypted"))"
        done
        [ "$found" = 1 ] || echo "  none (make one with scripts/backup.sh, or set BACKUP_DIR)"
        echo "Restore one with: scripts/restore.sh <time>"
        exit 0
fi

# --- Find and check the backup ---
# Prints the file named $1, or its encrypted form; nothing if there is none.
find_part() {
        local f
        for f in "$1" "$1.age" "$1.gpg"; do
                if [ -f "$f" ]; then
                        printf '%s' "$f"
                        return
                fi
        done
}
if [ -f "$wanted" ]; then
        db_src="$(realpath "$wanted")"
else
        db_src="$(find_part "${backup_dir}/db-${wanted}.sql")"
        [ -n "$db_src" ] || die "No backup '${wanted}' in ${backup_dir}. Run scripts/restore.sh without arguments for a list."
        db_src="$(realpath "$db_src")"
fi
ts="$(basename "$db_src")"
[[ "$ts" =~ ^db-(.+)\.sql(\.age|\.gpg)?$ ]] || die "Expected a file named db-<time>.sql (or .age / .gpg)."
ts="${BASH_REMATCH[1]}"
src_dir="$(dirname "$db_src")"
cfg_src="$(find_part "${src_dir}/config-${ts}.tar.gz")"
sums="${src_dir}/backup-${ts}.sha256"

command -v docker > /dev/null || die "Docker is not installed."

echo "Checking the backup from ${ts}..."
if [ -f "$sums" ]; then
        # Only the parts that are here; the configuration may be kept elsewhere.
        (cd "$src_dir" && sha256sum --quiet --ignore-missing -c "$sums") \
                || die "This backup is damaged: its checksums do not match. Nothing was changed."
else
        echo "  (no backup-${ts}.sha256: made by an older version, checksums not checked)"
fi

tmp="$(mktemp -d)"
stage=checking
# shellcheck disable=SC2329 # called by the trap
finish() {
        local code=$?
        trap - EXIT
        trap '' INT TERM
        set +e
        # First: the site must start with the key its database belongs to.
        if [ -f "${tmp}/env.before" ] && [ "$stage" != "done" ]; then
                cp "${tmp}/env.before" .env
        fi
        case "$stage" in
        filling)
                echo ""
                echo "The restore did not work. The database is empty again."
                load_live /dev/null
                ;;
        stopped)
                echo ""
                echo "Not restored. Starting the site again as it was..."
                docker compose up -d app < /dev/null
                ;;
        replaced)
                echo ""
                echo "The restore did not work. Putting the previous database back..."
                docker compose stop app < /dev/null
                if load_live "${tmp}/before.sql" && docker compose up -d app < /dev/null; then
                        echo "The site is back as it was before."
                else
                        echo "THAT FAILED TOO. The site is down. Its database was saved before the restore:"
                        echo "  scripts/restore.sh ${saved_ts}"
                fi
                ;;
        esac
        if [ -n "${scratch:-}" ]; then
                db_query "DROP DATABASE IF EXISTS \`${scratch}\`" > /dev/null 2>&1
        fi
        rm -rf "$tmp"
        exit "$code"
}
trap finish EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

decrypt() {
        case "$1" in
        *.age)
                [ -n "${BACKUP_AGE_IDENTITY:-}" ] || die "Encrypted with age: set BACKUP_AGE_IDENTITY to your key file."
                age -d -i "$BACKUP_AGE_IDENTITY" -o "$2" "$1"
                ;;
        *.gpg) gpg --quiet --yes --output "$2" --decrypt "$1" ;;
        *) cp "$1" "$2" ;;
        esac || die "Could not read $1. Nothing was changed."
}
decrypt "$db_src" "${tmp}/db.sql"
db_dump_complete "${tmp}/db.sql" || die "This database dump is cut off. Nothing was changed."
if grep -qiE '^(USE|CREATE DATABASE|DROP DATABASE) ' "${tmp}/db.sql"; then
        die "This dump names its own database; only backups made by scripts/backup.sh can be restored."
fi
mkdir "${tmp}/cfg"
if [ -n "$cfg_src" ]; then
        decrypt "$cfg_src" "${tmp}/config.tar.gz"
        tar -xzf "${tmp}/config.tar.gz" -C "${tmp}/cfg" .env || die "The configuration archive has no .env. Nothing was changed."
fi
# A value from the backup's .env.
cfg_get() {
        (cd "${tmp}/cfg" && env_get "$1")
}

# --- Configuration ---
fresh=0
if [ ! -f .env ]; then
        fresh=1
        [ -n "$cfg_src" ] || die "No .env here and no config-${ts}.tar.gz next to the dump. Put it there, or run ./install.sh first."
        echo "No .env here: using the configuration from the backup."
        # Existing files stay. An absolute path cannot be restored from here.
        qbt="$(cfg_get QBT_CONFIG_HOST_PATH)"
        exclude=()
        if [[ "$qbt" == /* ]]; then
                exclude=(--exclude "${qbt#/}")
                echo "  (put qBittorrent's config back yourself: ${qbt})"
        fi
        tar -xzf "${tmp}/config.tar.gz" --skip-old-files "${exclude[@]}"
        chmod 600 .env
elif [ -n "$cfg_src" ]; then
        # This machine's configuration stays, except the key that the restored
        # 2FA and R2 secrets were encrypted with.
        key="$(cfg_get TOTP_ENCRYPTION_KEY)"
        if [ -n "$key" ] && [ "$key" != "$(env_get TOTP_ENCRYPTION_KEY)" ]; then
                new_key="$key"
        fi
else
        echo "  (no configuration in this backup: if TOTP_ENCRYPTION_KEY changed since, authenticator codes will not work)"
fi

# --- Load it next to the live database ---
db="$(env_get MARIADB_DATABASE)"
[[ "$db" =~ ^[A-Za-z0-9_-]+$ ]] || die "Unexpected MARIADB_DATABASE in .env: '${db}'"
echo "Starting the database..."
docker compose up -d --wait mariadb < /dev/null 2> "${tmp}/up.log" || {
        cat "${tmp}/up.log" >&2
        die "The database did not start. Nothing was changed."
}
db_query "SELECT 1" > /dev/null 2>&1 \
        || die "The database does not accept MARIADB_ROOT_PASSWORD from .env. If an old database volume from another install is in the way, look at: docker volume ls"

echo "Loading the backup next to the live database..."
scratch="${db}_restore_check"
db_query "DROP DATABASE IF EXISTS \`${scratch}\`; CREATE DATABASE \`${scratch}\` CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci"
db_client "$scratch" < "${tmp}/db.sql" || die "The database cannot read this backup. Nothing was changed."

newest_here="$(basename "$(printf '%s\n' migrations/*.sql | sort | tail -n 1)" | cut -d_ -f1)"
newest_backup="$(db_query "SELECT MAX(version) FROM _sqlx_migrations" "$scratch")" || die "This is not a backup of this site. Nothing was changed."
if [ "$newest_backup" -gt "$((10#$newest_here))" ]; then
        die "This backup is from a newer version of the site (database ${newest_backup}, this code knows ${newest_here}). Update the code first: git pull. Nothing was changed."
fi

counts="SELECT CONCAT((SELECT COUNT(*) FROM users), ' accounts, ', (SELECT COUNT(*) FROM projects), ' projects, ', (SELECT COUNT(*) FROM releases), ' releases, ', (SELECT COUNT(*) FROM files), ' files')"
in_backup="$(db_query "$counts" "$scratch")"
live_tables="$(db_query "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = '${db}'")"
if [ "$live_tables" -gt 0 ]; then
        in_live="$(db_query "$counts" "$db" 2> /dev/null || echo "cannot be read")"
else
        in_live="empty"
fi

# --- Stored files ---
# Only the container user may read them, so a one-off root container looks
# (the MariaDB image is here already and has a shell). It gets the files the
# backup knows, and leaves every other file alone.
storage_to="$(env_get STORAGE_HOST_PATH)"
storage_to="${storage_to:-./data/storage}"
mkdir -p "$storage_to"
storage_to="$(realpath "$storage_to")"
db_query "SELECT storage_key, size_bytes FROM files WHERE status = 'ready' AND storage_backend = 'local'" "$scratch" > "${tmp}/files.tsv"
db_image="$(docker inspect -f '{{.Image}}' "$(docker compose ps -q mariadb)")"
# stored_files check|copy -> "<here> <can be copied> <missing>"
stored_files() {
        local mounts=(-v "${storage_to}:/to$([ "$1" = check ] && echo :ro)")
        [ -z "$storage_from" ] || mounts+=(-v "${storage_from}:/from:ro")
        # shellcheck disable=SC2016 # expanded in the container
        docker run --rm -i --network none --user 0 --entrypoint sh "${mounts[@]}" "$db_image" -ec '
                here=0 copied=0 missing=0
                tab="$(printf "\t")"
                while IFS="$tab" read -r key size; do
                        case "$key" in *[!0-9a-f-]* | "") echo "bad name in the backup: $key" >&2; exit 1 ;; esac
                        dir="${key%"${key#??}"}"
                        if [ "$(stat -c %s "/to/$dir/$key" 2> /dev/null)" = "$size" ]; then
                                here=$((here + 1))
                        elif [ "$(stat -c %s "/from/$dir/$key" 2> /dev/null)" = "$size" ]; then
                                if [ "$1" = copy ]; then
                                        mkdir -p "/to/.tmp" "/to/$dir"
                                        cp "/from/$dir/$key" "/to/.tmp/$key.part"
                                        chmod 600 "/to/.tmp/$key.part"
                                        chown 10001:10001 "/to/.tmp/$key.part" "/to/.tmp" "/to/$dir"
                                        chmod 700 "/to/.tmp" "/to/$dir"
                                        mv "/to/.tmp/$key.part" "/to/$dir/$key"
                                fi
                                copied=$((copied + 1))
                        else
                                missing=$((missing + 1))
                        fi
                done
                [ "$1" = check ] || chown 10001:10001 /to
                echo "$here $copied $missing"
        ' sh "$1" < "${tmp}/files.tsv"
}
result="$(stored_files check)"
read -r here to_copy missing <<< "$result"

# --- Ask ---
echo ""
echo "This backup (${ts}): ${in_backup}"
echo "The site now:                    ${in_live}"
echo "Stored files: ${here} already here, ${to_copy} to copy, ${missing} missing"
if [ "$missing" -gt 0 ]; then
        echo "  WARNING: downloads of the missing files will fail. If you have a copy of the"
        echo "  storage folder, add: --storage DIR"
fi
if [ -n "${new_key:-}" ]; then
        echo "TOTP_ENCRYPTION_KEY in .env will be the one from the backup."
fi
if [ "$live_tables" -gt 0 ]; then
        echo ""
        echo "Everything that changed on the site since the backup will be undone, including"
        echo "passwords, disabled accounts and removed passkeys. The site is down for a"
        echo "moment. Its current state is saved first, so you can go back."
fi
if [ "$yes" != 1 ]; then
        echo ""
        answer=""
        read -rp "Type 'restore' to go ahead: " answer || true
        if [ "$answer" != "restore" ]; then
                echo "Nothing was changed."
                [ "$fresh" = 0 ] || echo "(.env from the backup is in place now.)"
                exit 1
        fi
fi

# --- Restore ---
if [ "$to_copy" -gt 0 ]; then
        echo "Copying stored files (the site keeps running)..."
        stored_files copy > /dev/null || die "Copying the stored files failed (disk full?). The site was not changed."
fi

# Empties the live database and loads a dump into it. Tables newer than the
# dump must not survive, or updating it later fails.
load_live() {
        db_query "DROP DATABASE IF EXISTS \`${db}\`; CREATE DATABASE \`${db}\` CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci" \
                && db_client "$db" < "$1"
}

: > "${tmp}/r2.tsv"
if [ "$live_tables" -gt 0 ]; then
        stage=stopped
        docker compose stop app < /dev/null
        echo "Saving the current state..."
        BACKUP_DIR="$backup_dir" scripts/backup.sh > "${tmp}/backup.log" || {
                cat "${tmp}/backup.log" >&2
                die "Could not save the current state."
        }
        saved_ts="$(sed -n 's|^Restore it with: scripts/restore.sh ||p' "${tmp}/backup.log")"
        db_dump "${tmp}/before.sql" || die "Could not save the current state."
        # What is in the R2 bucket now (src/restore.rs). Older databases do not
        # have these tables.
        {
                db_query "SELECT 'T', CONCAT(
                        COALESCE((SELECT s.value FROM site_settings s WHERE s.\`key\` = 'r2.account_id'), ''), '/',
                        COALESCE((SELECT NULLIF(s.value, '') FROM site_settings s WHERE s.\`key\` = 'r2.jurisdiction'), 'default'), '/',
                        COALESCE((SELECT s.value FROM site_settings s WHERE s.\`key\` = 'r2.bucket'), ''))" "$db"
                db_query "SELECT 'U', o.target, o.object_key, COALESCE(f.sha256, '') FROM r2_objects o LEFT JOIN files f ON f.id = o.file_id WHERE o.status = 'uploaded'" "$db"
                db_query "SELECT 'D', target, object_key FROM r2_deletions" "$db"
        } > "${tmp}/r2.tsv" 2> /dev/null || true
        stage=replaced
else
        stage=filling
fi
echo "Restoring the database..."
load_live "${tmp}/db.sql"
if [ -n "${new_key:-}" ]; then
        cp .env "${tmp}/env.before"
        env_set TOTP_ENCRYPTION_KEY "$new_key"
fi
# Builds the app image if there is none, and updates an older database.
docker compose run --rm --no-deps -T app admin after-restore "$ts" < "${tmp}/r2.tsv"

echo "Starting the site..."
if [ "$fresh" = 1 ]; then
        stage="done"
        ./install.sh
        docker compose up -d --wait app < /dev/null
else
        docker compose up -d --wait app < /dev/null
        stage="done"
        docker compose up -d < /dev/null || echo "WARNING: not every container started. See: docker compose ps"
fi

echo ""
echo "Restored the backup from ${ts}. Sign in, then run 'Verify storage integrity' on the dashboard."
if [ -n "${saved_ts:-}" ]; then
        echo "To go back to how it was before: scripts/restore.sh ${saved_ts}"
fi
