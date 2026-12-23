# Database helpers for backup.sh, restore.sh and lib/snapshot.sh. Source after env.sh, from the
# repo root. The password stays inside the container.
# shellcheck shell=bash

# mariadb client as root, SQL or a dump on stdin: db_client [args...]
db_client() {
        docker compose exec -T mariadb sh -c \
                'MYSQL_PWD="$MARIADB_ROOT_PASSWORD" exec mariadb -uroot --default-character-set=utf8mb4 "$@"' sh "$@"
}

# Runs one statement and prints the rows, tab-separated: db_query SQL [database]
db_query() {
        db_client -N -r -e "$1" ${2:+"$2"} < /dev/null
}

# Writes a complete dump of the site's database to FILE, or nothing at all.
db_dump() {
        local out="$1"
        if docker compose exec -T mariadb sh -c \
                'MYSQL_PWD="$MARIADB_ROOT_PASSWORD" exec mariadb-dump -uroot --single-transaction --routines --triggers "$MARIADB_DATABASE"' \
                < /dev/null > "${out}.partial" && db_dump_complete "${out}.partial"; then
                mv "${out}.partial" "$out"
        else
                rm -f "${out}.partial"
                return 1
        fi
}

# mariadb-dump writes this line last, so a cut-off dump does not have it.
db_dump_complete() {
        tail -n 3 "$1" 2> /dev/null | grep -q '^-- Dump completed'
}

# r2_lines DATABASE: what it knows about the R2 bucket, for `filehost admin
# after-restore` (src/restore.rs). Older databases do not have these tables.
r2_lines() {
        {
                db_query "SELECT 'T', CONCAT(
                        COALESCE((SELECT s.value FROM site_settings s WHERE s.\`key\` = 'r2.account_id'), ''), '/',
                        COALESCE((SELECT NULLIF(s.value, '') FROM site_settings s WHERE s.\`key\` = 'r2.jurisdiction'), 'default'), '/',
                        COALESCE((SELECT s.value FROM site_settings s WHERE s.\`key\` = 'r2.bucket'), ''))" "$1"
                db_query "SELECT 'U', o.target, o.object_key, COALESCE(f.sha256, '') FROM r2_objects o LEFT JOIN files f ON f.id = o.file_id WHERE o.status = 'uploaded'" "$1"
                db_query "SELECT 'D', target, object_key FROM r2_deletions" "$1"
        } 2> /dev/null || true
}
