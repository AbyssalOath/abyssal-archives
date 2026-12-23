-- Releases start as drafts: only their owner and administrators see them.
ALTER TABLE releases DROP CONSTRAINT chk_releases_review;
ALTER TABLE releases ADD CONSTRAINT chk_releases_review
    CHECK (review_status IN ('approved', 'pending', 'rejected', 'draft'));

-- Old names of renamed projects and releases, for redirects. Only names that
-- were public are kept, so nobody can reserve names by renaming.
-- name_was_public: the current name has been public. Existing rows count as
-- public; whether they ever were is not recorded.
ALTER TABLE projects ADD COLUMN name_was_public TINYINT(1) NOT NULL DEFAULT 0;
UPDATE projects SET name_was_public = 1;
ALTER TABLE releases ADD COLUMN name_was_public TINYINT(1) NOT NULL DEFAULT 0;
UPDATE releases SET name_was_public = 1;

CREATE TABLE project_old_names (
    slug       VARCHAR(64) NOT NULL PRIMARY KEY,
    project_id BIGINT      NOT NULL,
    created_at DATETIME    NOT NULL DEFAULT CURRENT_TIMESTAMP,
    KEY idx_project_old_names_project (project_id),
    CONSTRAINT fk_project_old_names FOREIGN KEY (project_id) REFERENCES projects (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

CREATE TABLE release_old_names (
    project_id BIGINT      NOT NULL,
    version    VARCHAR(64) NOT NULL,
    release_id BIGINT      NOT NULL,
    created_at DATETIME    NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (project_id, version),
    KEY idx_release_old_names_release (release_id),
    CONSTRAINT fk_release_old_names_project FOREIGN KEY (project_id) REFERENCES projects (id) ON DELETE CASCADE,
    CONSTRAINT fk_release_old_names_release FOREIGN KEY (release_id) REFERENCES releases (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;
