# Finds, downloads and checks releases (docs/RELEASING.md). Source after env.sh,
# from the repo root. Everything that is used comes from the signed checksum
# list: the program files, and the image by its digest.
# shellcheck shell=bash

# Cosign, which checks the signatures (the version .github/workflows/release.yml
# signs with). It runs as a container, so nothing is installed.
COSIGN_IMAGE=ghcr.io/sigstore/cosign/cosign:v3.1.7@sha256:14c59b6bf8c81a92558aef3628978860e0ca4997797cff8d1bb363d61266134d

# UPDATE_REPO is for forks that publish their own releases.
release_repo() {
        local repo
        repo="$(env_get UPDATE_REPO)"
        repo="${repo:-AbyssalOath/abyssal-archives}"
        [[ "$repo" =~ ^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$ ]] || {
                echo "UPDATE_REPO in .env must look like owner/name." >&2
                return 1
        }
        printf '%s' "$repo"
}

version_valid() {
        [[ "$1" =~ ^[0-9]{1,6}\.[0-9]{1,6}\.[0-9]{1,6}(-[0-9A-Za-z.]{1,30})?$ ]]
}

# True if version $1 is newer than $2. 1.0.0-rc.1 comes before 1.0.0.
version_newer() {
        local a="${1/-/\~}" b="${2/-/\~}"
        [ "$a" != "$b" ] && [ "$(printf '%s\n' "$a" "$b" | sort -V | tail -n 1)" = "$a" ]
}

# The version of the program files in folder $1 (default: here).
files_version() {
        sed -nE 's/^version = "(.*)"/\1/p' "${1:-.}/Cargo.toml" | head -n 1
}

# download URL FILE
download() {
        if command -v curl > /dev/null; then
                curl -fsSL --retry 2 --connect-timeout 20 --max-time 900 --max-filesize 200000000 \
                        -A abyssal-archives -o "$2" "$1"
        elif command -v wget > /dev/null; then
                wget -q --timeout=60 --tries=3 -U abyssal-archives -O "$2" "$1"
        else
                echo "curl or wget is needed to download releases." >&2
                return 1
        fi
}

# Prints the newest release's version. Fails quietly if there is none.
latest_version() {
        local repo url tmp version
        repo="$(release_repo)" || return 1
        url="${FILEHOST_TEST_RELEASES:+${FILEHOST_TEST_RELEASES}/latest}"
        tmp="$(mktemp)"
        if ! download "${url:-https://api.github.com/repos/${repo}/releases/latest}" "$tmp" 2> /dev/null; then
                rm -f "$tmp"
                return 1
        fi
        version="$(grep -oE '"tag_name": *"v[^"]*"' "$tmp" | head -n 1 | sed -E 's/.*"v([^"]*)"/\1/')"
        rm -f "$tmp"
        version_valid "$version" && printf '%s' "$version"
}

# release_fetch VERSION DIR: downloads a release into DIR and checks it. Leaves
# DIR/tree (the program files) and prints the image as name@sha256:digest.
# Nothing downloaded is used before its signature has been checked.
release_fetch() {
        local version="$1" dir="$2" repo base name f image
        name="abyssal-archives-${version}"
        version_valid "$version" || {
                echo "'${version}' is not a version like 0.2.0." >&2
                return 1
        }
        repo="$(release_repo)" || return 1
        base="${FILEHOST_TEST_RELEASES:-https://github.com/${repo}/releases/download}/v${version}"
        for f in SHA256SUMS.txt SHA256SUMS.txt.sigstore.json "${name}-image.txt" "${name}-source.tar.gz"; do
                download "${base}/${f}" "${dir}/${f}" || {
                        echo "Could not download ${f} of version ${version}. Does that release exist?" >&2
                        return 1
                }
        done

        release_signed "$version" "$repo" "$dir" || {
                echo "THE SIGNATURE OF VERSION ${version} IS NOT VALID. It was not used." >&2
                return 1
        }
        # Exactly these two lines of the signed list.
        (
                cd "$dir" || exit 1
                awk -v a="${name}-image.txt" -v b="${name}-source.tar.gz" '$2 == a || $2 == b' SHA256SUMS.txt > wanted
                [ "$(wc -l < wanted)" = 2 ] && sha256sum --quiet --strict -c wanted >&2
        ) || {
                echo "The files of version ${version} do not match their signed checksums. They were not used." >&2
                return 1
        }

        image="$(head -c 500 "${dir}/${name}-image.txt" | tr -d '\r\n')"
        [[ "$image" =~ ^[a-z0-9][a-z0-9.:/_-]*@sha256:[0-9a-f]{64}$ ]] || {
                echo "Version ${version} does not name its image." >&2
                return 1
        }
        mkdir -p "${dir}/tree"
        tar -xzf "${dir}/${name}-source.tar.gz" -C "${dir}/tree" --strip-components=1 --no-same-owner || return 1
        [ "$(files_version "${dir}/tree")" = "$version" ] || {
                echo "The files of version ${version} are from another version." >&2
                return 1
        }
        printf '%s' "$image"
}

# Was DIR/SHA256SUMS.txt signed by this repository's release workflow, for the
# tag of exactly this version?
release_signed() {
        local version="$1" repo="$2" dir="$3" who
        who=(--certificate-identity "https://github.com/${repo}/.github/workflows/release.yml@refs/tags/v${version}"
                --certificate-oidc-issuer https://token.actions.githubusercontent.com)
        local mounts=(-v "${dir}:/release:ro")
        # Only the tests set this, in the environment; .env cannot.
        if [ -n "${FILEHOST_TEST_COSIGN_KEY:-}" ]; then
                who=(--key /key.pub --insecure-ignore-tlog)
                mounts+=(-v "${FILEHOST_TEST_COSIGN_KEY}:/key.pub:ro")
        fi
        docker run --rm --read-only --tmpfs /tmp:mode=1777 -e HOME=/tmp --user "$(id -u):$(id -g)" \
                --cap-drop ALL --security-opt no-new-privileges "${mounts[@]}" "$COSIGN_IMAGE" \
                verify-blob --bundle /release/SHA256SUMS.txt.sigstore.json "${who[@]}" /release/SHA256SUMS.txt \
                < /dev/null > "${dir}/cosign.log" 2>&1 && return
        tail -n 5 "${dir}/cosign.log" >&2
        return 1
}

app_image() {
        local project
        project="$(env_get COMPOSE_PROJECT_NAME)"
        printf '%s-app:latest' "${project:-filehost}"
}
