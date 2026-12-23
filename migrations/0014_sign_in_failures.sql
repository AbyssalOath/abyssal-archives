-- Failed sign-ins and account requests, so that a lockout survives a restart
-- (src/ratelimit.rs). The subject (an address or a typed name) is a keyed hash;
-- its key is not in the database. Rows are deleted after 24 hours.
CREATE TABLE sign_in_failures (
    subject      BINARY(32)   NOT NULL,
    failures     INT UNSIGNED NOT NULL,
    -- Unix seconds.
    last_at      BIGINT       NOT NULL,
    locked_until BIGINT       NOT NULL,
    PRIMARY KEY (subject),
    KEY idx_sign_in_failures_last (last_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;
