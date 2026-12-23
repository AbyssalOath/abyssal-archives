#!/bin/bash
set -euo pipefail

# Updates the site to a signed release. It saves an exact snapshot first and
# undoes the update by itself if the new version does not start. See
# docs/UPDATING.md. To go back later: scripts/rollback.sh
#
#   scripts/update.sh check            # is there a newer version?
#   scripts/update.sh apply            # update to the newest one (asks first)
#   scripts/update.sh apply 0.2.0      # to this one
#   scripts/update.sh apply --yes      # do not ask

[ -n "${FILEHOST_SCRIPTS:-}" ] || cd "$(dirname "$0")/.."
# shellcheck source=scripts/lib/updating.sh
source "${FILEHOST_SCRIPTS:-scripts}/lib/updating.sh"

usage() {
        die "Use: scripts/update.sh check | apply [version] [--yes]"
}

action="${1:-}" version="" yes=0
[ $# -eq 0 ] || shift
for arg in "$@"; do
        case "$arg" in
        --yes) yes=1 ;;
        -*) usage ;;
        *)
                [ -z "$version" ] || usage
                version="${arg#v}"
                ;;
        esac
done
here="$(files_version)"

case "$action" in
check)
        newest="$(latest_version)" || die "Could not ask for the newest version. Is this server online, and is there a release?"
        if version_newer "$newest" "$here"; then
                echo "Version ${newest} is available; this site runs ${here}."
                echo "What is new: https://github.com/$(release_repo)/releases/tag/v${newest}"
                echo "Update with: scripts/update.sh apply"
        else
                echo "This site runs ${here}, the newest version."
        fi
        ;;
apply)
        take_lock
        guard
        resume_if_needed
        if [ -z "$version" ]; then
                version="$(latest_version)" || die "Could not ask for the newest version. Is this server online, and is there a release?"
        fi
        version_valid "$version" || usage
        if [ "$yes" != 1 ] && version_newer "$version" "$here"; then
                echo "This updates the site from ${here} to ${version}. The site is away for a minute or"
                echo "so, longer with a large database. A snapshot is saved first, and put back if"
                echo "the new version does not start."
                answer=""
                read -rp "Type 'update' to go ahead: " answer || true
                [ "$answer" = update ] || die "Nothing was changed."
        fi
        do_update "$version"
        ;;
*) usage ;;
esac
