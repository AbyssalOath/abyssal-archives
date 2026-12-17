-- Which bucket a copy is in (account/jurisdiction/bucket, as written by
-- R2Settings::target in src/r2.rs). Only copies in the bucket configured now
-- count: after a change of bucket, files must be copied again before
-- downloads are redirected to them.
ALTER TABLE r2_objects
    ADD COLUMN target VARCHAR(128) CHARACTER SET ascii COLLATE ascii_bin NOT NULL DEFAULT '' AFTER file_id;

-- Copies made so far are in the bucket configured now.
UPDATE r2_objects SET target = CONCAT(
    COALESCE((SELECT s.`value` FROM site_settings s WHERE s.`key` = 'r2.account_id'), ''), '/',
    COALESCE((SELECT NULLIF(s.`value`, '') FROM site_settings s WHERE s.`key` = 'r2.jurisdiction'), 'default'), '/',
    COALESCE((SELECT s.`value` FROM site_settings s WHERE s.`key` = 'r2.bucket'), ''));
