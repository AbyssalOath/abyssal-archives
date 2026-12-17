-- Objects to delete from R2 (src/r2.rs). R2 objects are public, so a name
-- stays listed here until its deletion worked: the old name after a rename,
-- copies of unpublished files, and every name an upload was started under
-- until that upload is recorded in r2_objects (it may have arrived even when
-- it was reported as failed or the server stopped).
CREATE TABLE r2_deletions (
    target     VARCHAR(128) CHARACTER SET ascii COLLATE ascii_bin NOT NULL,
    object_key VARCHAR(700) CHARACTER SET ascii COLLATE ascii_bin NOT NULL,
    -- Why the last try failed; NULL = not tried yet.
    error      VARCHAR(512) NULL,
    PRIMARY KEY (target, object_key)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;
