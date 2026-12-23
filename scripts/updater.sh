#!/bin/bash
set -euo pipefail

# The host side of "Update now" on the site's /admin/update page. The app has no
# access to Docker: it can only leave one line in a folder, and systemd then runs
# this script, which accepts nothing but the three requests below, checks
# everything itself and never installs an older or unsigned version.
#
#   scripts/updater.sh install     # set up the systemd units (needs sudo)
#   scripts/updater.sh remove      # take them away again
#   scripts/updater.sh status      # refresh what the page shows
#   scripts/updater.sh run         # what systemd runs

[ -n "${FILEHOST_SCRIPTS:-}" ] || cd "$(dirname "$0")/.."
# shellcheck source=scripts/lib/updating.sh
source "${FILEHOST_SCRIPTS:-scripts}/lib/updating.sh"

request="${UPDATES}/request/request"
unit="filehost-updater-${PROJECT}"
as_admin=()
[ "$(id -u)" = 0 ] || as_admin=(sudo)

# Reads the request and removes it. The app writes it, so nothing about it is
# trusted: not that it is a file, nor its size, nor its text.
take_request() {
        local line=""
        if [ -f "$request" ] && [ ! -L "$request" ]; then
                line="$(timeout 5 head -c 200 -- "$request" 2> /dev/null | head -n 1 | tr -cd '[:alnum:] .-' || true)"
        fi
        # Inside a folder left there, only the app or root may delete.
        rm -rf -- "$request" 2> /dev/null || docker run --rm --network none --user 0 --entrypoint rm \
                -v "${UPDATES}/request:/r" "$(helper_image)" -rf /r/request < /dev/null
        printf '%s' "$line"
}

case "${1:-}" in
install)
        for path in "$SITE" "$request"; do
                [[ "$path" =~ ^/[A-Za-z0-9/._-]+$ ]] || die "systemd units cannot name this folder safely: ${path}"
        done
        command -v systemctl > /dev/null || die "This needs systemd. Without it, use scripts/update.sh."
        [ -d "${UPDATES}/request" ] || die "Run ./install.sh first."
        tmp="$(mktemp -d)"
        cat > "${tmp}/${unit}.service" << END
# Written by scripts/updater.sh install.
[Unit]
Description=Updates requested on the website (${PROJECT})
After=docker.service network-online.target
Wants=network-online.target

[Service]
Type=oneshot
User=$(id -un)
WorkingDirectory=${SITE}
ExecStart=/bin/bash ${SITE}/scripts/updater.sh run
# An update must not be cut off; an interrupted one is finished at the next start.
TimeoutStartSec=infinity
TimeoutStopSec=600
NoNewPrivileges=yes

[Install]
WantedBy=multi-user.target
END
        cat > "${tmp}/${unit}.path" << END
# Written by scripts/updater.sh install.
[Unit]
Description=Waits for update requests from the website (${PROJECT})

[Path]
PathExists=${request}

[Install]
WantedBy=multi-user.target
END
        ok=0
        "${as_admin[@]}" install -m 644 "${tmp}/${unit}.service" "${tmp}/${unit}.path" /etc/systemd/system/ \
                && "${as_admin[@]}" systemctl daemon-reload \
                && "${as_admin[@]}" systemctl enable "${unit}.service" \
                && "${as_admin[@]}" systemctl enable --now "${unit}.path" && ok=1
        rm -rf "$tmp"
        [ "$ok" = 1 ] || die "The units were not installed. Run this from an account that may use sudo: scripts/updater.sh install"
        touch "${STATE}/service"
        write_status
        echo "Updates can now be started at /admin/update."
        ;;
remove)
        "${as_admin[@]}" systemctl disable --now "${unit}.path" || true
        "${as_admin[@]}" systemctl disable "${unit}.service" || true
        "${as_admin[@]}" rm -f "/etc/systemd/system/${unit}.service" "/etc/systemd/system/${unit}.path"
        "${as_admin[@]}" systemctl daemon-reload
        rm -f "${STATE}/service"
        write_status
        echo "Removed. scripts/update.sh still works."
        ;;
status)
        take_lock
        # Refreshes the space figures; not enough space is no error here.
        (check_space) 2> /dev/null || true
        write_status
        ;;
run)
        take_lock
        if [ -f "$JOURNAL" ]; then
                resume_if_needed
        fi
        line="$(take_request)"
        [ -n "$line" ] || exit 0
        echo "Request from the website: ${line}"
        read -r action target rest <<< "$line"
        # shellcheck disable=SC2034 # used by on_exit
        OP="${action:-unknown}" FROM="$(files_version)" TO="" # for the page, if it fails early
        guard
        [ -z "${rest:-}" ] || die "Not a valid request."
        case "$action" in
        update)
                do_update "$target"
                ;;
        undo)
                snapshot_exists "$target" || die "There is no such snapshot."
                do_undo "$target"
                ;;
        snapshot) do_snapshot ;;
        *) die "Not a valid request." ;;
        esac
        ;;
*) die "Use: scripts/updater.sh install | remove | status | run" ;;
esac
