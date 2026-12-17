# Changelog

Notable changes to this project, newest first.

## [Unreleased]

### Security

- Files a member uploads into a published release can no longer become public
  without review. Before, when one file of a multi-file upload was refused, the
  files stored before it went public at once. Even a successful upload was
  public for a moment.
- Updated the dependencies and the base of the app image, which clears all
  known vulnerabilities reported by `cargo audit` and the fixable high-severity
  findings in the image.

### Changed

- CI also runs every Monday, so new security advisories are noticed without a
  push.
