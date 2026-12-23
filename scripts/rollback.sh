#!/bin/bash
set -euo pipefail

# Snapshots of the whole site, and undoing updates. Works without the website,
# the database and the internet. See docs/UPDATING.md.
#
#   scripts/rollback.sh list                # the snapshots
#   scripts/rollback.sh undo                # undo the last update (asks first)
#   scripts/rollback.sh undo SNAPSHOT       # return to this one
#   scripts/rollback.sh undo --yes          # do not ask
#   scripts/rollback.sh snapshot            # save one now (the site is away briefly)
#   scripts/rollback.sh resume              # after a crash: finish what was going on

[ -n "${FILEHOST_SCRIPTS:-}" ] || cd "$(dirname "$0")/.."
# shellcheck source=scripts/lib/updating.sh
source "${FILEHOST_SCRIPTS:-scripts}/lib/updating.sh"

usage() {
        die "Use: scripts/rollback.sh list | undo [snapshot] [--yes] | snapshot | resume"
}

what() {
        case "$(manifest_get "$1" KIND)" in
        update) echo "before an update" ;;
        undo) echo "before an undo" ;;
        *) echo "saved by hand" ;;
        esac
}

action="${1:-}" id="" yes=0
[ $# -eq 0 ] || shift
for arg in "$@"; do
        case "$arg" in
        --yes) yes=1 ;;
        -*) usage ;;
        *)
                [ -z "$id" ] || usage
                id="$arg"
                ;;
        esac
done

case "$action" in
list)
        echo "Snapshots in ${SNAPSHOTS}, newest first:"
        found=0
        while read -r id; do
                found=1
                echo "  ${id}  version $(manifest_get "$id" VERSION), $(what "$id"), $(date -d "@$(manifest_get "$id" CREATED)" '+%F %H:%M')"
        done < <(snapshot_ids)
        [ "$found" = 1 ] || echo "  none (scripts/update.sh saves one before each update)"
        [ ! -f "$JOURNAL" ] || echo "An $(journal_get OP) was cut short. Finish it with: scripts/rollback.sh resume"
        ;;
undo)
        take_lock
        guard
        resume_if_needed
        if [ -z "$id" ]; then
                while read -r s; do
                        if [ "$(manifest_get "$s" KIND)" = update ]; then
                                id="$s"
                                break
                        fi
                done < <(snapshot_ids)
                [ -n "$id" ] || die "There is no update to undo. See: scripts/rollback.sh list"
        fi
        snapshot_exists "$id" || die "There is no snapshot '${id}'. See: scripts/rollback.sh list"
        if [ "$yes" != 1 ]; then
                echo "This returns the site to exactly how it was on $(date -d "@$(manifest_get "$id" CREATED)" '+%F %H:%M')"
                echo "(version $(manifest_get "$id" VERSION)):"
                counts="$(manifest_get "$id" COUNTS)"
                echo "  then: ${counts:-unknown}"
                counts="$(site_counts)"
                echo "  now:  ${counts:-unknown (the database does not answer)}"
                echo "Everything done since is taken back: uploads, projects, accounts and settings."
                echo "Old passwords, disabled accounts and removed passkeys work again. Everyone is"
                echo "signed out. The present state is saved first, so you can take this back too."
                answer=""
                read -rp "Type 'undo' to go ahead: " answer || true
                [ "$answer" = undo ] || die "Nothing was changed."
        fi
        do_undo "$id"
        ;;
snapshot)
        take_lock
        guard
        resume_if_needed
        do_snapshot
        ;;
resume)
        take_lock
        [ -f "$JOURNAL" ] || {
                echo "Nothing to finish."
                exit 0
        }
        resume_if_needed
        ;;
*) usage ;;
esac
