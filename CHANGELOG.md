# Changelog

Notable changes to this project, newest first.

## [Unreleased]

### Security

- Files a member uploads into a published release can no longer become public
  without review. Before, when one file of a multi-file upload was refused, the
  files stored before it went public at once. Even a successful upload was
  public for a moment.
