-- Test versions (beta, release candidate): published, but skipped by "latest"
-- while the project has a normal release.
ALTER TABLE releases ADD COLUMN prerelease TINYINT(1) NOT NULL DEFAULT 0;
