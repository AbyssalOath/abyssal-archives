# Releases

`.github/workflows/release.yml` builds a release from a version tag:

- a container image for `linux/amd64` and `linux/arm64`:
  `ghcr.io/abyssaloath/abyssal-archives:<version>`, and `:latest`;
- a GitHub release with this version's part of `CHANGELOG.md`, the same images as
  files (for servers without internet access), the source, a list of all
  dependencies (SBOM), the image's digest, `SHA256SUMS.txt` and `SHA512SUMS.txt`;
- free [Cosign](https://github.com/sigstore/cosign) signatures for the image and
  both checksum files. There is no signing key to keep: GitHub confirms that this
  workflow made them.

Before anything is published, all of CI and the dependency audit run, and each image is started and
scanned for known vulnerabilities. The tested files are the ones published.

Between releases, `docker-publish.yml` puts the newest code on `main` at
`ghcr.io/abyssaloath/abyssal-archives:main` (amd64 only), for testing. It is signed too,
but not as a release, so no site ever updates to it.

## Rehearsal

On GitHub: **Actions, Release, Run workflow**. This builds and tests everything and
keeps the files for three days under `release-files`. Nothing is published or
signed, so it also works while the repository is private.

## Making a release

1. Set `version` in `Cargo.toml` and run `cargo build`, which updates `Cargo.lock`.
2. In `CHANGELOG.md`, rename `## [Unreleased]` to `## [0.1.0] - <date>` and add a new
   empty `## [Unreleased]` above it.
3. Commit, push, and wait until CI is green.
4. `scripts/release.sh check v0.1.0` says whether tag, code and changelog agree.
5. `git tag v0.1.0 && git push origin v0.1.0`

Good to know:

- **The repository must be public.** Each signature puts the repository and workflow
  name in a public log, permanently, so the workflow refuses while it is private.
- **The first time only:** GitHub creates new images as private. After the first push to
  `main` has published one, make it public under **Packages, abyssal-archives, Package
  settings, Change visibility**. Otherwise the release stops at "Can everyone download
  it?"; change it then, and re-run the job.
- Sites update to it from then on ([UPDATING.md](UPDATING.md)). An update has nobody to
  ask, so a new setting needs a default: `ensure_default` in `install.sh`, and in
  `docker-compose.yml` `${NAME:-default}`, not `${NAME:?}`.
- A published version never changes. Fix mistakes in a new version.
- A version with a suffix, such as `v0.2.0-rc.1`, becomes a pre-release and does not
  move `:latest`.

## Checking a release

Checksums show that a download is complete and unchanged. The signature shows that
it was built by this repository's release workflow. Checking it needs
[`cosign`](https://docs.sigstore.dev/cosign/system_config/installation/) version 3.

```bash
v=0.1.0
id="https://github.com/AbyssalOath/abyssal-archives/.github/workflows/release.yml@refs/tags/v$v"
issuer=https://token.actions.githubusercontent.com

# the image
cosign verify --certificate-identity "$id" --certificate-oidc-issuer "$issuer" \
  ghcr.io/abyssaloath/abyssal-archives:$v

# downloaded files: first the signature, then the checksums
cosign verify-blob --bundle SHA256SUMS.txt.sigstore.json \
  --certificate-identity "$id" --certificate-oidc-issuer "$issuer" SHA256SUMS.txt
sha256sum -c SHA256SUMS.txt --ignore-missing
```
