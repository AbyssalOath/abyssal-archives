# Snapshots, updates and undo: the shared code of scripts/update.sh, rollback.sh
# and updater.sh. Source after env.sh, db.sh and release.sh, from the repo root.
# How it works, for administrators: docs/UPDATING.md. These functions report
# errors with die, and on_exit then takes a half-done change back.
#
# A snapshot is the whole site while it is stopped: program files, .env, the
# app's image, every volume (so also the database), the stored files and the
# incoming folder. Stored files are never changed after they were written, so
# hard links are enough for them and take no space.
#
# Every step of an update or undo is written to a journal first. If the server
# stops in between, `recover` finishes the job: before the switch the site just
# starts again; after it, the snapshot is put back.
# shellcheck shell=bash

die() {
        echo "ERROR: $*" >&2
        FAILURE="$*"
        exit 1
}

say() {
        echo "$*"
}

# Absolute path of a folder from .env (it must exist).
host_dir() {
        local v
        v="$(env_get "$1")"
        realpath -e "${v:-$2}" 2> /dev/null || die "The folder ${v:-$2} ($1 in .env) does not exist. Run ./install.sh."
}

# Sets the paths. They come from .env, so call it again after .env changed.
snapshot_paths() {
        local p
        SITE="$(pwd -P)"
        PROJECT="$(env_get COMPOSE_PROJECT_NAME)"
        PROJECT="${PROJECT:-filehost}"
        [[ "$PROJECT" =~ ^[a-z0-9][a-z0-9_-]*$ ]] || die "Unexpected COMPOSE_PROJECT_NAME in .env."
        SNAPSHOTS="$(env_get SNAPSHOT_HOST_PATH)"
        SNAPSHOTS="${SNAPSHOTS:-./data/snapshots}"
        mkdir -p "$SNAPSHOTS" || die "Cannot create ${SNAPSHOTS}."
        SNAPSHOTS="$(realpath -e "$SNAPSHOTS")"
        STORAGE="$(host_dir STORAGE_HOST_PATH ./data/storage)" || exit 1
        INCOMING="$(host_dir INCOMING_HOST_PATH ./data/incoming)" || exit 1
        QBT="$(env_get QBT_CONFIG_HOST_PATH)"
        QBT="$(realpath -e "${QBT:-./data/qbittorrent}" 2> /dev/null || true)"
        UPDATES="$(env_get UPDATES_HOST_PATH)"
        UPDATES="$(realpath -m "${UPDATES:-./data/updates}")"
        # A served or shared folder is no place for a copy of every secret.
        for p in "$STORAGE" "$INCOMING"; do
                case "$SNAPSHOTS/" in "$p"/*) die "SNAPSHOT_HOST_PATH must not be inside ${p}." ;; esac
        done
        chmod 700 "$SNAPSHOTS" || die "${SNAPSHOTS} belongs to another user."
        STATE="${SNAPSHOTS}/.state"
        JOURNAL="${STATE}/journal"
        mkdir -p "$STATE"
}

# One update, undo or snapshot at a time.
take_lock() {
        exec 9> "${STATE}/lock"
        flock -n 9 || die "Another update, undo or snapshot is running."
}

# --- Journal and status ----------------------------------------------------

journal_get() {
        sed -n "s/^$1=//p" "$JOURNAL" 2> /dev/null | head -n 1
}

# journal KEY=VALUE...: replaces the journal, safely on disk before returning.
journal() {
        printf '%s\n' "$@" > "${JOURNAL}.new"
        sync "${JOURNAL}.new"
        mv "${JOURNAL}.new" "$JOURNAL"
        sync "$STATE"
}

# step NAME: records what is about to happen.
step() {
        STEP="$1"
        journal "OP=${OP}" "STEP=${STEP}" "FROM=${FROM:-}" "TO=${TO:-}" "SNAPSHOT=${SNAPSHOT:-}" "ASIDE=${ASIDE:-}" "STARTED=${STARTED}"
        write_status
        reached "$1"
}

# tests/update_undo.py kills the updater at each of these points.
reached() {
        [ "${FILEHOST_TEST_KILL_AT:-}" != "$1" ] || kill -9 $$
}

json_text() {
        printf '%s' "$1" | tr '\n\t' '  ' | tr -cd '[:print:]' | tr -d "\"\\\\" | cut -c1-600
}

# Tells the site's /admin/update page how things are. The app reads this file
# and cannot change it.
write_status() {
        local file="${UPDATES}/status/status.json" running=null last=null list="" id sep="" service=false
        [ -d "${UPDATES}/status" ] || return 0
        [ ! -f "${STATE}/service" ] || service=true
        if [ -f "$JOURNAL" ]; then
                running="{\"op\":\"$(journal_get OP)\",\"step\":\"$(journal_get STEP)\",\"from\":\"$(journal_get FROM)\",\"to\":\"$(journal_get TO)\",\"started\":$(journal_get STARTED)}"
        fi
        [ ! -f "${STATE}/last.json" ] || last="$(cat "${STATE}/last.json")"
        while read -r id; do
                list+="${sep}{\"id\":\"${id}\",\"version\":\"$(manifest_get "$id" VERSION)\",\"kind\":\"$(manifest_get "$id" KIND)\",\"created\":$(manifest_get "$id" CREATED),\"bytes\":$(manifest_get "$id" BYTES)}"
                sep=,
        done < <(snapshot_ids)
        printf '{"service":%s,"running":%s,"last":%s,"snapshots":[%s],"free":%s,"needed":%s,"keep":%s}\n' \
                "$service" "$running" "$last" "$list" "$(free_bytes)" "$(cat "${STATE}/needed" 2> /dev/null || echo 0)" "$(snapshot_keep)" > "${file}.new" \
                && chmod 644 "${file}.new" && mv "${file}.new" "$file"
}

# finished ok|failed MESSAGE: the operation is over; nothing is left to resume.
finished() {
        local ok=false
        [ "$1" != ok ] || ok=true
        printf '{"op":"%s","from":"%s","to":"%s","ok":%s,"message":"%s","finished":%s}' \
                "$OP" "${FROM:-}" "${TO:-}" "$ok" "$(json_text "$2")" "$(date +%s)" > "${STATE}/last.json"
        rm -f "$JOURNAL"
        sync "$STATE"
        write_status || true
}

# --- Root helper -----------------------------------------------------------
# The database and the stored files belong to the containers' users, so a
# one-off root container without network copies them. It uses the MariaDB image,
# which is here already and has a shell.

helper_image() {
        local i
        for i in "$(sed -nE 's/^ +image: (mariadb:.*)/\1/p' docker-compose.yml | head -n 1)" \
                $(docker image ls --filter "reference=${PROJECT}-snapshot-db" --format '{{.ID}}'); do
                if [ -n "$i" ] && docker image inspect "$i" > /dev/null 2>&1; then
                        printf '%s' "$i"
                        return
                fi
        done
        # First start, or pruned: this one is pinned by digest.
        sed -nE 's/^ +image: (mariadb:.*)/\1/p' docker-compose.yml | head -n 1
}

# The deepest folder that holds all the given ones. Hard links only work inside
# one mount, so the helper gets one mount for everything.
common_dir() {
        local dir="$1" p
        shift
        for p in "$@"; do
                while [ "$dir" != / ]; do
                        case "$p/" in "$dir"/*) break ;; esac
                        dir="$(dirname "$dir")"
                done
        done
        printf '%s' "$dir"
}

helper_top() {
        common_dir "$SNAPSHOTS" "$STORAGE" "$INCOMING" ${QBT:+"$QBT"}
}

# A host path as the helper sees it.
in_helper() {
        local top
        top="$(helper_top)"
        printf '/host%s' "${1#"${top%/}"}"
}

# helper SCRIPT [ARGS...]: runs bash as root, with the site's folders under
# /host and the volumes under /volumes. HELPER_LIB is available to it.
helper() {
        local script="$1" mounts=() v name
        shift
        mounts=(-v "$(helper_top):/host")
        while read -r v; do
                [ -n "$v" ] || continue
                name="$(volume_name "$v")"
                [ -z "$name" ] || mounts+=(-v "${name}:/volumes/${v}")
        done < <(volume_keys)
        docker run --rm --network none --user 0 --security-opt no-new-privileges --entrypoint bash "${mounts[@]}" \
                "$(helper_image)" -euo pipefail -c "${HELPER_LIB}"$'\n'"${script}" helper "$@" < /dev/null
}

# The compose file's volume keys, and the Docker volume behind one (empty if it
# was never created).
volume_keys() {
        docker compose config --volumes 2> /dev/null | sort
}
volume_name() {
        docker volume ls -q --filter "label=com.docker.compose.project=${PROJECT}" \
                --filter "label=com.docker.compose.volume=$1" | head -n 1
}

# shellcheck disable=SC2016 # expanded in the container
HELPER_LIB='
# Every entry of a folder: type, owner, mode; size and time (files); target
# (links); path. Two folders with the same list hold the same.
entries() {
        (cd "$1" && find . -mindepth 1 \( -type d -printf "d %U:%G %m - - -\t%p\0" \) -o -printf "%y %U:%G %m %s %Ts %l\t%p\0") | LC_ALL=C sort -z
}
# mirror FROM TO link|copy: makes TO the same as FROM.
mirror() {
        local from="$1" to="$2" how="$3" flags=(-a --no-dereference --parents)
        mkdir -p "$to"
        chown --reference="$from" "$to"
        chmod --reference="$from" "$to"
        if [ "$how" = link ]; then flags+=(--link); else flags+=(--reflink=auto); fi
        entries "$from" > /tmp/from
        entries "$to" > /tmp/to
        # Gone or different: remove. A folder only if FROM has none there.
        LC_ALL=C comm -z -13 /tmp/from /tmp/to | cut -z -f2- | LC_ALL=C sort -zr | while IFS= read -r -d "" f; do
                if [ -d "$to/$f" ] && [ ! -L "$to/$f" ]; then
                        if [ ! -d "$from/$f" ] || [ -L "$from/$f" ]; then rmdir "$to/$f"; fi
                else
                        rm -f "$to/$f"
                fi
        done
        entries "$to" > /tmp/to
        LC_ALL=C comm -z -23 /tmp/from /tmp/to > /tmp/new
        { grep -z "^d" /tmp/new || true; } | cut -z -f2- | (cd "$from" && while IFS= read -r -d "" f; do
                mkdir -p "$to/$f"
                chown --reference="$f" "$to/$f"
                chmod --reference="$f" "$to/$f"
        done)
        { grep -zv "^d" /tmp/new || true; } | cut -z -f2- | (cd "$from" && xargs -0 -r cp "${flags[@]}" -t "$to" --)
        entries "$to" > /tmp/to
        cmp -s /tmp/from /tmp/to || { echo "The copy of $from is not complete." >&2; exit 1; }
}
sums() {
        (cd "$1" && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 -r sha256sum -b)
}
'

# --- Snapshots ---------------------------------------------------------------

snapshot_id_valid() {
        [[ "$1" =~ ^[0-9]{8}-[0-9]{6}-v[0-9][0-9A-Za-z.-]*$ ]]
}

# Complete snapshots, newest first.
snapshot_ids() {
        local d
        for d in "$SNAPSHOTS"/*/; do
                d="$(basename "$d")"
                if snapshot_id_valid "$d" && [ -f "${SNAPSHOTS}/${d}/manifest" ]; then echo "$d"; fi
        done | LC_ALL=C sort -r
}

manifest_get() {
        sed -n "s/^$2=//p" "${SNAPSHOTS}/$1/manifest" | head -n 1
}

snapshot_keep() {
        local n
        n="$(env_get SNAPSHOT_KEEP)"
        [[ "$n" =~ ^[1-9][0-9]{0,2}$ ]] || n=3
        printf '%s' "$n"
}

free_bytes() {
        df -B1 --output=avail "$SNAPSHOTS" | tail -n 1 | tr -d ' '
}

# Space that must stay free (STORAGE_MIN_FREE_BYTES, as for imports).
reserve_bytes() {
        local v
        v="$(env_get STORAGE_MIN_FREE_BYTES)"
        numfmt --from=iec "$(printf '%s' "${v:-1G}" | tr -d ' Bb' | tr '[:lower:]' '[:upper:]')" 2> /dev/null || echo 1073741824
}

human() {
        numfmt --to=iec --suffix=B "$1"
}

# Where a snapshot's stored files go, as "link PATH" or "copy PATH". Links need
# the same file system as the storage folder; if the snapshots are elsewhere,
# they go into a hidden folder next to the storage folder.
storage_place() {
        # shellcheck disable=SC2016 # expanded in the container
        helper '
                can_link() {
                        mkdir -p "$2"
                        t="$1/.link-test"
                        rm -f "$t" "$2/.link-test"
                        : > "$t"
                        if ln "$t" "$2/.link-test" 2> /dev/null; then ok=0; else ok=1; fi
                        rm -f "$t" "$2/.link-test"
                        return $ok
                }
                if can_link "$1" "$2"; then echo here
                elif can_link "$1" "$3"; then chmod 700 "$3"; echo near
                else rmdir "$3" 2> /dev/null || true; echo copy; fi
        ' "$(in_helper "$STORAGE")" "$(in_helper "$SNAPSHOTS")" "$(in_helper "$(near_dir)")"
}

near_dir() {
        printf '%s/.%s-snapshots' "$(dirname "$STORAGE")" "$PROJECT"
}

# Bytes a new snapshot takes: PLACE as printed by storage_place.
snapshot_size() {
        # shellcheck disable=SC2016 # expanded in the container
        helper '
                n=0
                add() { [ ! -d "$1" ] || n=$((n + $(du -sB1 "$1" | cut -f1))); }
                for v in /volumes/*; do add "$v"; done
                [ -z "$4" ] || add "$4"
                [ "$1" != copy ] || add "$2"
                # Can the incoming folder be cloned without taking space?
                t="$5/.clone-test"
                f="$(find "$3" -type f -size +0 -print -quit)"
                if [ -n "$f" ] && ! cp --reflink=always "$f" "$t" 2> /dev/null; then add "$3"; fi
                rm -f "$t"
                echo "$n"
        ' "$1" "$(in_helper "$STORAGE")" "$(in_helper "$INCOMING")" "${QBT:+$(in_helper "$QBT")}" "$(in_helper "$SNAPSHOTS")"
}

# Refuses early if a snapshot does not fit. Sets PLACE.
check_space() {
        local size image free reserve
        PLACE="$(storage_place)" || die "Could not look at the site's folders through Docker."
        size="$(snapshot_size "$PLACE")" || die "Could not measure the site's folders."
        image="$(docker image inspect -f '{{.Size}}' "$(app_image)" 2> /dev/null || echo 0)"
        size=$((size + image + 20000000))
        echo "$size" > "${STATE}/needed"
        free="$(free_bytes)"
        reserve="$(reserve_bytes)"
        if [ "$((size + reserve))" -gt "$free" ]; then
                die "Not enough free space for a snapshot: it needs $(human "$size") and $(human "$reserve") must stay free, but only $(human "$free") is free in ${SNAPSHOTS}. Nothing was changed."
        fi
}

# A git checkout without changes describes itself, also after an update from here
# was replaced by a later `git checkout`.
git_changes() {
        git -c safe.directory="$SITE" -c core.quotePath=false status --porcelain --untracked-files=no
}
is_git() {
        [ -e .git ] && command -v git > /dev/null
}
installed_by_update() {
        [ -f "${STATE}/program-files.sha256" ] || return 1
        ! is_git || [ -n "$(git_changes)" ]
}

# The program files: what the last update installed, or git, or everything that
# is not known to be local. One path per line.
program_files() {
        local p skip=(-path ./data -o -path ./backups -o -path ./target -o -path ./.git)
        for p in "$STORAGE" "$INCOMING" "$SNAPSHOTS" "$UPDATES" "$QBT"; do
                case "$p" in "$SITE"/*) skip+=(-o -path "./${p#"$SITE"/}") ;; esac
        done
        if installed_by_update; then
                sed 's/^[0-9a-f]* [ *]//' "${STATE}/program-files.sha256"
        elif is_git; then
                git -c safe.directory="$SITE" -c core.quotePath=false ls-files
        else
                find . \( "${skip[@]}" \) -prune -o -type f ! -name '.env' ! -name '.env.?*' ! -path './Caddyfile' ! -name 'Caddyfile.bak*' \
                        ! -name 'docker-compose.override.yml' ! -name '*.log' ! -name 'cloudflared.env' -printf '%P\n'
                [ ! -f .env.example ] || echo .env.example
        fi | LC_ALL=C sort -u | while IFS= read -r f; do
                case "/$f/" in */../* | //*) continue ;; esac
                [ ! -f "$f" ] || printf '%s\n' "$f"
        done
}

# Program files that someone changed here, so an update would lose the change.
changed_files() {
        if installed_by_update; then
                sha256sum -c --quiet "${STATE}/program-files.sha256" 2> /dev/null | sed 's/: FAILED.*//' || true
        elif is_git; then
                git_changes | cut -c4-
        fi
}

LOCAL_FILES=(.env Caddyfile docker-compose.override.yml)

# take_snapshot KIND: copies the stopped site. Sets SNAPSHOT.
take_snapshot() {
        local kind="$1" id dir version image db_image volumes=() v storage_dir where how=link f
        version="$(files_version)"
        version="${version:-0.0.0}"
        id="$(date -u +%Y%m%d-%H%M%S)-v${version}"
        while [ -e "${SNAPSHOTS}/${id}" ]; do
                sleep 1
                id="$(date -u +%Y%m%d-%H%M%S)-v${version}"
        done
        dir="${SNAPSHOTS}/${id}.partial"
        mkdir -p "${dir}/files/program" "${dir}/files/local" "${dir}/data" "${dir}/sums"

        say "Saving a snapshot (${id})..."
        while read -r v; do
                if [ -n "$v" ] && [ -n "$(volume_name "$v")" ]; then volumes+=("$v"); fi
        done < <(volume_keys)
        case "$PLACE" in
        near) storage_dir="$(near_dir)/${id}" ;;
        here) storage_dir="${SNAPSHOTS}/${id}/data/storage" ;;
        *) storage_dir="${SNAPSHOTS}/${id}/data/storage" how=copy ;;
        esac
        where="$storage_dir"
        [ "$PLACE" = near ] || where="${dir}/data/storage"
        # Sums first and last: the copy must match, and the original must not
        # have moved meanwhile.
        # shellcheck disable=SC2016 # expanded in the container
        helper '
                dir="$1" storage="$2" where="$3" how="$4" incoming="$5" qbt="$6"
                shift 6
                for v in "$@"; do
                        sums "/volumes/$v" > "/tmp/$v.sums"
                        mirror "/volumes/$v" "$dir/data/volumes/$v" copy
                        sums "$dir/data/volumes/$v" | cmp - "/tmp/$v.sums"
                        cat "/tmp/$v.sums" > "$dir/sums/$v"
                done
                mirror "$storage" "$where" "$how"
                mirror "$incoming" "$dir/data/incoming" copy
                if [ -n "$qbt" ]; then mirror "$qbt" "$dir/data/qbittorrent" copy; fi
                chmod 644 "$dir"/sums/* 2> /dev/null || true
                sync
        ' "$(in_helper "$dir")" "$(in_helper "$STORAGE")" "$(in_helper "$where")" "$how" \
                "$(in_helper "$INCOMING")" "${QBT:+$(in_helper "$QBT")}" "${volumes[@]}" \
                || die "Copying the site's data failed."

        program_files > "${dir}/files/list"
        while IFS= read -r f; do
                mkdir -p "${dir}/files/program/$(dirname "$f")"
                cp -p "$f" "${dir}/files/program/${f}" || die "Could not copy ${f}."
        done < "${dir}/files/list"
        for f in "${LOCAL_FILES[@]}"; do
                [ ! -f "$f" ] || cp -p "$f" "${dir}/files/local/${f}" || die "Could not copy ${f}."
        done
        [ ! -f "${STATE}/program-files.sha256" ] || cp -p "${STATE}/program-files.sha256" "${dir}/files/"

        # The images: tagged, so that `docker image prune` leaves them alone,
        # and the app's also as a file.
        image="$(docker image inspect -f '{{.Id}}' "$(app_image)")" || die "The app's image is missing."
        db_image="$(docker image inspect -f '{{.Id}}' "$(helper_image)")" || die "The database's image is missing."
        docker tag "$image" "${PROJECT}-snapshot:${id}" || die "Could not keep the app's image."
        docker tag "$db_image" "${PROJECT}-snapshot-db:${id}" || die "Could not keep the database's image."
        docker save -o "${dir}/image.tar" "${PROJECT}-snapshot:${id}" || die "Could not save the app's image."

        {
                echo "ID=${id}"
                echo "VERSION=${version}"
                echo "KIND=${kind}"
                echo "CREATED=$(date +%s)"
                echo "IMAGE=${image}"
                echo "STORAGE=${storage_dir}"
                echo "HOW=${how}"
                echo "VOLUMES=${volumes[*]}"
                echo "QBT=${QBT:+yes}"
                echo "COUNTS=${COUNTS:-}"
                echo "BYTES=$(cat "${STATE}/needed" 2> /dev/null || echo 0)"
        } > "${dir}/manifest"
        (cd "$dir" && find files sums image.tar manifest -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum > checksums)
        sync -f "$dir"
        reached copied
        mv "$dir" "${SNAPSHOTS}/${id}" || die "Could not finish the snapshot."
        SNAPSHOT="$id"
}

snapshot_exists() {
        snapshot_id_valid "$1" && [ -f "${SNAPSHOTS}/$1/manifest" ]
}

# Is everything in the snapshot still as it was saved?
snapshot_check() {
        local dir="${SNAPSHOTS}/$1" volumes
        snapshot_exists "$1" || die "There is no snapshot '$1'. See: scripts/rollback.sh list"
        read -ra volumes <<< "$(manifest_get "$1" VOLUMES)"
        (cd "$dir" && sha256sum --quiet --strict -c checksums) || die "Snapshot $1 is damaged. Nothing was changed."
        # shellcheck disable=SC2016 # expanded in the container
        helper '
                dir="$1" storage="$2"
                shift 2
                [ -d "$storage" ]
                for v in "$@"; do (cd "$dir/data/volumes/$v" && [ ! -s "$dir/sums/$v" ] || sha256sum --quiet --strict -c "$dir/sums/$v"); done
        ' "$(in_helper "$dir")" "$(in_helper "$(manifest_get "$1" STORAGE)")" "${volumes[@]}" \
                || die "Snapshot $1 is damaged. Nothing was changed."
}

# install_files TREE LIST: puts the program files of TREE in place and removes
# the ones only the present version has. LIST names the files of TREE.
install_files() {
        local tree="$1" list="$2" f
        while IFS= read -r f; do
                rm -f -- "$f"
                rmdir -p --ignore-fail-on-non-empty -- "$(dirname "$f")" 2> /dev/null || true
        done < <(LC_ALL=C comm -13 "$list" <(program_files))
        # Each file is replaced in one step, so that a script is never half new.
        while IFS= read -r f; do
                mkdir -p "$(dirname "$f")" && cp -p "${tree}/${f}" "${f}.new~" && mv -f "${f}.new~" "$f" || return 1
        done < "$list"
}

# Puts a snapshot back. The site must be stopped. Safe to repeat.
restore_snapshot() {
        local id="$1" dir="${SNAPSHOTS}/$1" f v volumes
        snapshot_exists "$id" || die "Snapshot ${id} is gone."
        read -ra volumes <<< "$(manifest_get "$id" VOLUMES)"
        say "Putting back the snapshot ${id}..."
        # The snapshot's compose file decides which volumes there are.
        install_files "${dir}/files/program" "${dir}/files/list" || die "Could not put the program files back."
        for f in "${LOCAL_FILES[@]}"; do
                if [ -f "${dir}/files/local/${f}" ]; then
                        { cp -p "${dir}/files/local/${f}" "${f}.new~" && mv -f "${f}.new~" "$f"; } || die "Could not put ${f} back."
                else
                        rm -f "$f"
                fi
        done
        rm -f "${STATE}/program-files.sha256"
        [ ! -f "${dir}/files/program-files.sha256" ] || cp -p "${dir}/files/program-files.sha256" "${STATE}/"
        snapshot_paths
        reached files

        if ! docker image inspect "$(manifest_get "$id" IMAGE)" > /dev/null 2>&1; then
                docker load -q -i "${dir}/image.tar" > /dev/null || die "Could not load the saved image."
                docker tag "${PROJECT}-snapshot:${id}" "$(app_image)" || die "Could not use the saved image."
        else
                docker tag "$(manifest_get "$id" IMAGE)" "$(app_image)" || die "Could not use the saved image."
        fi

        for v in "${volumes[@]}"; do
                [ -n "$(volume_name "$v")" ] || docker volume create --label "com.docker.compose.project=${PROJECT}" \
                        --label "com.docker.compose.volume=${v}" "${PROJECT}_${v}" > /dev/null || die "Could not create the volume ${v}."
        done
        # shellcheck disable=SC2016 # expanded in the container
        helper '
                dir="$1" storage="$2" from="$3" how="$4" incoming="$5" qbt="$6"
                shift 6
                for v in "$@"; do
                        # From scratch: sizes and times are not proof enough for a database.
                        find "/volumes/$v" -mindepth 1 -delete
                        mirror "$dir/data/volumes/$v" "/volumes/$v" copy
                        sums "/volumes/$v" | cmp - "$dir/sums/$v"
                done
                mirror "$from" "$storage" "$how"
                mirror "$dir/data/incoming" "$incoming" copy
                if [ -n "$qbt" ] && [ -d "$dir/data/qbittorrent" ]; then mirror "$dir/data/qbittorrent" "$qbt" copy; fi
                sync
        ' "$(in_helper "$dir")" "$(in_helper "$STORAGE")" "$(in_helper "$(manifest_get "$id" STORAGE)")" \
                "$(manifest_get "$id" HOW)" "$(in_helper "$INCOMING")" "${QBT:+$(in_helper "$QBT")}" \
                "${volumes[@]}" || die "Could not put the site's data back."
}

delete_snapshot() {
        local id="$1" near=""
        snapshot_id_valid "${id%.partial}" || return 1
        near="$(near_dir)/${id%.partial}"
        # The manifest goes first: without it, a snapshot does not count.
        rm -f "${SNAPSHOTS}/${id}/manifest"
        # shellcheck disable=SC2016 # expanded in the container
        helper 'rm -rf -- "$1"; [ ! -d "$2" ] || rm -rf -- "$2"; rmdir "$(dirname "$2")" 2> /dev/null || true' \
                "$(in_helper "${SNAPSHOTS}/${id}")" "$(in_helper "$near")" || return 1
        docker image rm "${PROJECT}-snapshot:${id%.partial}" "${PROJECT}-snapshot-db:${id%.partial}" > /dev/null 2>&1 || true
}

# Keeps the newest SNAPSHOT_KEEP, and always the last one made for an update:
# it is known to have worked. Also clears what a killed run left behind.
prune_snapshots() {
        local id n=0 update_kept=0 keep d
        keep="$(snapshot_keep)"
        for d in "$SNAPSHOTS"/*.partial; do
                [ -d "$d" ] && delete_snapshot "$(basename "$d")"
        done
        while read -r id; do
                n=$((n + 1))
                if [ "$(manifest_get "$id" KIND)" = update ] && [ "$update_kept" = 0 ]; then
                        update_kept=1
                        continue
                fi
                [ "$n" -le "$keep" ] || { say "Deleting the old snapshot ${id}."; delete_snapshot "$id"; }
        done < <(snapshot_ids)
}

# --- The site ----------------------------------------------------------------

# MariaDB gets long enough to write everything out; an app that hangs must not
# keep the site away for that long.
stop_containers() {
        docker compose stop -t 30 app < /dev/null && docker compose stop -t 300 < /dev/null
}

stop_site() {
        say "Stopping the site..."
        stop_containers > "${STATE}/compose.log" 2>&1 || {
                tail -n 5 "${STATE}/compose.log" >&2
                die "Could not stop the site."
        }
}

# Starts the database and the app and waits until the app answers. Visitors
# behind Caddy only reach it after that (start_rest).
start_site() {
        local limit waited=0 id restarts state
        limit="$(env_get UPDATE_START_TIMEOUT_SECS)"
        [[ "$limit" =~ ^[1-9][0-9]{0,4}$ ]] || limit=900
        docker compose up -d --no-build app < /dev/null > "${STATE}/compose.log" 2>&1 || {
                tail -n 5 "${STATE}/compose.log" >&2
                return 1
        }
        while [ "$waited" -lt "$limit" ]; do
                if docker compose exec -T app /app/filehost healthcheck < /dev/null > /dev/null 2>&1; then
                        return 0
                fi
                id="$(docker compose ps -aq app)"
                restarts="$(docker inspect -f '{{.RestartCount}}' "$id" 2> /dev/null || echo 99)"
                state="$(docker inspect -f '{{.State.Status}}' "$id" 2> /dev/null || echo gone)"
                if [ "$restarts" -ge 3 ] || [ "$state" = exited ] || [ "$state" = dead ] || [ "$state" = gone ]; then
                        break
                fi
                sleep 1
                waited=$((waited + 1))
        done
        docker compose logs --no-color --tail 40 app < /dev/null > "${STATE}/failed-start.log" 2>&1 || true
        echo "The app did not start. Its last lines (${STATE}/failed-start.log):" >&2
        tail -n 6 "${STATE}/failed-start.log" >&2
        return 1
}

start_rest() {
        docker compose up -d --no-build < /dev/null > "${STATE}/compose.log" 2>&1 \
                || echo "WARNING: not every container started. See: docker compose ps"
}

# What the site holds, for people. Empty if the database does not answer.
site_counts() {
        db_query "SELECT CONCAT((SELECT COUNT(*) FROM users), ' accounts, ', (SELECT COUNT(*) FROM projects), ' projects, ', (SELECT COUNT(*) FROM releases), ' releases, ', (SELECT COUNT(*) FROM files), ' files')" \
                "$(env_get MARIADB_DATABASE)" 2> /dev/null || true
}

no_running_imports() {
        local n
        n="$(db_query "SELECT COUNT(*) FROM import_items WHERE status IN ('queued', 'importing')" "$(env_get MARIADB_DATABASE)" 2> /dev/null || echo 0)"
        [ "$n" = 0 ] || die "An import is running (${n} files to go). Try again when it is done. Nothing was changed."
}

# --- Update, undo, recover -----------------------------------------------------

# Runs when anything stops the script early: takes the change back.
on_exit() {
        local code=$?
        trap - EXIT
        trap '' INT TERM HUP
        set +e
        exec 1>&3 2>&4 # the step that failed may have been writing to a file
        if [ -f "$JOURNAL" ] && [ -n "${OP:-}" ]; then
                [ "$code" != 0 ] || code=1
                (recover "${FAILURE:-It was interrupted.}")
        elif [ "$code" != 0 ] && [ -n "${OP:-}" ]; then
                finished failed "${FAILURE:-It was interrupted.}"
        fi
        [ -z "${WORK:-}" ] || rm -rf "$WORK"
        exit "$code"
}

guard() {
        exec 3>&1 4>&2
        trap on_exit EXIT
        trap 'exit 130' INT
        trap 'exit 143' TERM HUP
}

# recover REASON: finishes what the journal says was going on.
recover() {
        local why="$1" at
        OP="$(journal_get OP)" FROM="$(journal_get FROM)" TO="$(journal_get TO)" STARTED="$(journal_get STARTED)"
        SNAPSHOT="$(journal_get SNAPSHOT)" ASIDE="$(journal_get ASIDE)"
        at="$(journal_get STEP)"
        echo ""
        case "$OP:$at" in
        *:snapshot)
                echo "Not finished: ${why} Starting the site again as it was..."
                stop_containers > /dev/null 2>&1
                start_site || die "The site does not start. Try: scripts/rollback.sh resume"
                start_rest
                prune_snapshots
                finished failed "${why} The site was not changed."
                ;;
        update:start)
                # Everything is in place, so give the new version its chance.
                if [ "$why" = "$RESUMED" ] && start_site; then
                        update_done
                        return
                fi
                recover_update "$why"
                ;;
        update:*) recover_update "$why" ;;
        undo:*)
                if [ "$why" = "$RESUMED" ]; then
                        echo "Continuing the undo..."
                        stop_containers > /dev/null 2>&1
                        undo_apply
                else
                        echo "The undo did not work: ${why} Putting the site back as it was before it..."
                        stop_containers > /dev/null 2>&1
                        restore_snapshot "$ASIDE"
                        start_site || die "The site does not start. It was saved as ${ASIDE}. Try: scripts/rollback.sh resume"
                        start_rest
                        finished failed "The undo did not work, so the site is as it was before. ${why}"
                fi
                ;;
        *)
                rm -f "$JOURNAL"
                echo "Nothing to finish."
                ;;
        esac
}

recover_update() {
        echo "The update did not work: $1 Undoing it..."
        stop_containers > /dev/null 2>&1
        restore_snapshot "$SNAPSHOT"
        start_site || die "The site does not start. It was saved as ${SNAPSHOT}. Try: scripts/rollback.sh resume"
        start_rest
        finished failed "The update to ${TO} did not work and was undone. $1"
        echo "The site runs version ${FROM} again, as before."
}

update_done() {
        finished ok "Updated from ${FROM} to ${TO}."
        start_rest
        prune_snapshots
        write_status
        echo "Updated to ${TO}. To take it back: scripts/rollback.sh undo ${SNAPSHOT}"
}

# do_update VERSION: the whole update. Everything up to "snapshot" happens while
# the site is running and changes nothing.
do_update() {
        local version="$1" image changed platform
        OP=update TO="$version" FROM="$(files_version)" STARTED="$(date +%s)" SNAPSHOT="" ASIDE=""
        version_valid "$TO" || die "'${TO}' is not a version like 0.2.0."
        version_newer "$TO" "$FROM" || die "This site runs ${FROM}, and ${TO} is not newer. To go back, use scripts/rollback.sh."
        docker compose ps -q app 2> /dev/null | grep -q . || die "The site is not running. Start it first: docker compose up -d"
        changed="$(changed_files | head -n 5)"
        if [ -n "$changed" ]; then
                die "These program files were changed here and an update would replace them: $(tr '\n' ' ' <<< "$changed"). Undo the changes, or move them into docker-compose.override.yml."
        fi
        no_running_imports
        check_space
        rm -rf "${STATE}"/download.*
        WORK="$(mktemp -d "${STATE}/download.XXXXXX")"
        say "Downloading version ${TO} and checking its signature..."
        image="$(release_fetch "$TO" "$WORK")" || die "Version ${TO} was not installed."
        say "Downloading the image..."
        docker pull -q "$image" > /dev/null || die "Could not download the image. Nothing was changed."
        platform="$(docker image inspect -f '{{.Id}}' "$image")" || die "Could not read the image."
        # Now, so that a wrong service or image fails while the site still runs.
        for changed in "${LOCAL_FILES[@]}"; do
                [ ! -f "$changed" ] || cp "$changed" "$WORK/tree/"
        done
        (cd "$WORK/tree" && docker compose config -q && docker compose pull -q --policy missing --ignore-buildable) \
                < /dev/null > "${STATE}/compose.log" 2>&1 || {
                tail -n 5 "${STATE}/compose.log" >&2
                die "Could not download the other images of version ${TO}. Nothing was changed."
        }
        for changed in "${LOCAL_FILES[@]}"; do rm -f "${WORK}/tree/${changed}"; done
        (cd "$WORK/tree" && find . -type f -printf '%P\n' | LC_ALL=C sort) > "${WORK}/list"
        COUNTS="$(site_counts)"

        step snapshot
        stop_site
        take_snapshot update
        step switch
        say "Installing version ${TO}..."
        install_files "$WORK/tree" "${WORK}/list" || die "Could not replace the program files."
        (cd "$WORK/tree" && xargs -d '\n' sha256sum < "${WORK}/list") > "${STATE}/program-files.sha256"
        docker tag "$platform" "$(app_image)" || die "Could not use the new image."
        env_set APP_IMAGE_SOURCE release
        # New settings get their defaults; new folders are made.
        bash ./install.sh --settings-only < /dev/null > "${STATE}/install.log" 2>&1 || {
                tail -n 5 "${STATE}/install.log" >&2
                die "The new version could not prepare its settings."
        }
        step start
        say "Starting version ${TO}..."
        start_site || die "The new version did not start."
        update_done
}

# do_undo ID: puts a snapshot back, after saving the present state.
do_undo() {
        OP=undo SNAPSHOT="$1" FROM="$(files_version)" TO="$(manifest_get "$1" VERSION)" STARTED="$(date +%s)" ASIDE=""
        say "Checking the snapshot..."
        snapshot_check "$1"
        check_space
        COUNTS="$(site_counts)"
        # What is in the R2 bucket now (src/restore.rs).
        r2_lines "$(env_get MARIADB_DATABASE)" > "${STATE}/r2.tsv"
        step snapshot
        stop_site
        take_snapshot undo
        ASIDE="$SNAPSHOT" SNAPSHOT="$1"
        step switch
        undo_apply
}

undo_apply() {
        restore_snapshot "$SNAPSHOT"
        step start
        say "Starting version ${TO}..."
        docker compose up -d --wait --no-build mariadb < /dev/null > "${STATE}/compose.log" 2>&1 || die "The database did not start."
        # Ends all sessions and corrects what the database knows about R2.
        docker compose run --rm --no-deps -T app admin after-restore "$SNAPSHOT" < "${STATE}/r2.tsv" || die "The database could not be prepared."
        start_site || die "The old version did not start."
        finished ok "Back to version ${TO} as saved in ${SNAPSHOT}."
        start_rest
        prune_snapshots
        write_status
        echo "The site is back at version ${TO}, as it was in ${SNAPSHOT}."
        echo "To take this undo back: scripts/rollback.sh undo ${ASIDE}"
}

# Only a snapshot: the site is away for a moment.
do_snapshot() {
        OP=snapshot FROM="$(files_version)" TO="" STARTED="$(date +%s)" SNAPSHOT="" ASIDE=""
        no_running_imports
        check_space
        COUNTS="$(site_counts)"
        step snapshot
        stop_site
        take_snapshot manual
        start_site || die "The site did not start again."
        finished ok "Saved ${SNAPSHOT}."
        start_rest
        prune_snapshots
        write_status
        echo "Saved. To return to this point: scripts/rollback.sh undo ${SNAPSHOT}"
}

# Used as a reason and to tell a resumed run from one that failed.
RESUMED="The updater was stopped."

resume_if_needed() {
        [ -f "$JOURNAL" ] || return 0
        OP="$(journal_get OP)"
        echo "An earlier ${OP} was cut short (step: $(journal_get STEP))."
        recover "$RESUMED"
}

# begin [ARGS...]: common start of the three scripts. They run from a copy, since
# an update replaces the scripts themselves; ARGS is how to start the copy.
begin() {
        umask 077
        [ -f .env ] || die "No .env here. Run ./install.sh first."
        command -v docker > /dev/null || die "Docker is not installed."
        snapshot_paths
}
