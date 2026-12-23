#!/bin/bash
set -euo pipefail

# The steps of .github/workflows/release.yml, so they can also be run by hand.
# Making a release: docs/RELEASING.md.
#
#   scripts/release.sh check v0.1.0          # does this tag match the code?
#   scripts/release.sh notes 0.1.0           # its section of CHANGELOG.md
#   scripts/release.sh smoke IMAGE           # does the image start and answer?
#   scripts/release.sh files 0.1.0 DIR       # add the source archive and checksums
#   scripts/release.sh push 0.1.0 DIR REPO   # push the images in DIR, print REPO@digest
#   scripts/release.sh image 0.1.0 DIR REF   # add that name to the checksum lists

cd "$(dirname "$0")/.."
REPOSITORY=https://github.com/AbyssalOath/abyssal-archives

die() {
        echo "ERROR: $*" >&2
        exit 1
}

# The lines under "## [$1]" in CHANGELOG.md.
changelog() {
        awk -v v="$1" '
                index($0, "## [" v "]") == 1 { on = 1; next }
                on && /^## \[/ { exit }
                on { print }
        ' CHANGELOG.md
}

check() {
        local version="${1#v}" code
        [[ "$1" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$ ]] || die "'$1' is not a version tag like v0.1.0 or v0.1.0-rc.1."
        code="$(sed -nE 's/^version = "(.*)"/\1/p' Cargo.toml | head -n 1)"
        [ "$code" = "$version" ] || die "The tag says ${version}, but Cargo.toml says ${code}."
        changelog "$version" | grep -q '[^[:space:]]' || die "CHANGELOG.md has no section '## [${version}]'."
}

notes() {
        local version="$1" text
        text="$(changelog "$version")"
        # A rehearsal comes before the section has its final name.
        [ -n "$text" ] || text="$(changelog Unreleased)"
        # Links to files of the repository lead nowhere on a release page.
        sed -E "s#\]\(([A-Za-z_/-]+\.md)#](${REPOSITORY}/blob/v${version}/\1#g" <<< "$text"
        cat << END

---

To update a site, see [Updating](${REPOSITORY}/blob/v${version}/docs/UPDATING.md). To check what you downloaded, see
[Checking a release](${REPOSITORY}/blob/v${version}/docs/RELEASING.md#checking-a-release).

END
}

smoke() {
        local image="$1" name db
        name="filehost-smoke-$$"
        db="$(sed -nE 's/^ +image: (mariadb:.*)/\1/p' docker-compose.yml)"
        # shellcheck disable=SC2064 # expanded now, on purpose
        trap "docker rm -f ${name}-app ${name}-db > /dev/null 2>&1; docker network rm ${name} > /dev/null 2>&1" EXIT
        docker network create "$name" > /dev/null
        docker run -d --name "${name}-db" --network "$name" --tmpfs /var/lib/mysql \
                -e MARIADB_ROOT_PASSWORD=smoke -e MARIADB_DATABASE=filehost "$db" > /dev/null
        # As in docker-compose.yml: read-only and without privileges.
        docker run -d --name "${name}-app" --network "$name" --read-only --cap-drop ALL \
                --tmpfs /data/storage:uid=10001 --tmpfs /data/incoming:uid=10001 \
                -e SITE_NAME=Smoke -e "DATABASE_URL=mysql://root:smoke@${name}-db:3306/filehost" "$image" > /dev/null
        for _ in $(seq 60); do
                if docker exec "${name}-app" /app/filehost healthcheck > /dev/null 2>&1; then
                        echo "${image} starts and answers."
                        return
                fi
                sleep 1
        done
        docker logs --tail 40 "${name}-app" >&2
        die "${image} did not become healthy."
}

files() {
        local version="$1" dir="$2"
        # gzip -n: no time stamp, so the same commit gives the same file.
        git archive --format=tar --prefix="abyssal-archives-${version}/" HEAD \
                | gzip -9n > "${dir}/abyssal-archives-${version}-source.tar.gz"
        (
                cd "$dir"
                rm -f SHA256SUMS.txt SHA512SUMS.txt
                list=(*)
                sha256sum "${list[@]}" > SHA256SUMS.txt
                sha512sum "${list[@]}" > SHA512SUMS.txt
        )
}

push() {
        local version="$1" dir="$2" repo="$3" arch loaded refs=()
        for arch in amd64 arm64; do
                loaded="$(docker load -q -i "${dir}/abyssal-archives-${version}-image-linux-${arch}.tar" | sed -n 's/^Loaded image: //p')"
                [ -n "$loaded" ] || die "Could not load the ${arch} image."
                docker tag "$loaded" "${repo}:${version}-${arch}"
                docker push -q "${repo}:${version}-${arch}" >&2
                refs+=("${repo}:${version}-${arch}")
        done
        docker buildx imagetools create -t "${repo}:${version}" "${refs[@]}" >&2
        echo "${repo}@$(docker buildx imagetools inspect "${repo}:${version}" --format '{{.Manifest.Digest}}')"
}

# The image's digest is only known after the push. In the signed lists, it lets
# servers check one signature for everything (scripts/lib/release.sh).
image() {
        local name="abyssal-archives-$1-image.txt" n
        cd "$2"
        [[ "$3" =~ @sha256:[0-9a-f]{64}$ ]] || die "'$3' has no digest."
        echo "$3" > "$name"
        for n in 256 512; do
                sed -i "/ ${name}\$/d" "SHA${n}SUMS.txt"
                "sha${n}sum" "$name" >> "SHA${n}SUMS.txt"
        done
}

case "${1:-}" in
check | notes | smoke) [ $# = 2 ] ;;
files) [ $# = 3 ] ;;
push | image) [ $# = 4 ] ;;
*) false ;;
esac || die "Wrong arguments. See the top of scripts/release.sh."
"$@"
