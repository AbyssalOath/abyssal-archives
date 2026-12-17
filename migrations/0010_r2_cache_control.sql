-- The Cache-Control header each copy was stored with. Copies from before
-- this column have '' here: they let Cloudflare keep them for a day after
-- they were deleted. The sync job (src/r2.rs) updates them in place.
ALTER TABLE r2_objects
    ADD COLUMN cache_control VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin NOT NULL DEFAULT '' AFTER size_bytes;
