-- Full audit log: where an action came from (per LOG_IP_MODE; NULL for the
-- command line, or when addresses are off) and whether it failed.
ALTER TABLE audit_log
    ADD COLUMN source VARCHAR(50) NULL,
    ADD COLUMN failed TINYINT(1)  NOT NULL DEFAULT 0;
