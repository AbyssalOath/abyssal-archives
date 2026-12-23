# Loads what update.sh, rollback.sh and updater.sh share. An update replaces the
# scripts themselves, so they run from a copy next to the snapshots. Source from
# the repo root; "$0" and "$@" are used to start the copy.
# shellcheck shell=bash

if [ -z "${FILEHOST_SCRIPTS:-}" ]; then
        # shellcheck source=scripts/lib/env.sh
        source scripts/lib/env.sh
        [ -f .env ] || {
                echo "No .env here. Run ./install.sh first." >&2
                exit 1
        }
        copies="$(env_get SNAPSHOT_HOST_PATH)"
        copies="${copies:-./data/snapshots}/.state"
        (umask 077 && mkdir -p "$copies")
        # Copies of finished runs; one that is in use is never this old.
        find "$copies" -maxdepth 1 -name 'run.*' -mtime +2 -exec rm -r {} + 2> /dev/null || true
        FILEHOST_SCRIPTS="$(realpath "$(mktemp -d "${copies}/run.XXXXXX")")"
        cp -r scripts/. "$FILEHOST_SCRIPTS/"
        export FILEHOST_SCRIPTS
        exec bash "${FILEHOST_SCRIPTS}/$(basename "$0")" "$@"
fi
SCRIPTS="$FILEHOST_SCRIPTS"
unset FILEHOST_SCRIPTS # install.sh and others start normally
for lib in env db release snapshot; do
        # shellcheck source=/dev/null
        source "${SCRIPTS}/lib/${lib}.sh"
done
begin
