-- The sign-in groups of a person's latest request (JSON list). Keys, invitations and approved
-- device codes are held to what their maker holds now. NULL: not seen since this column was added.
ALTER TABLE users ADD COLUMN idp_groups TEXT;

-- Written by an org admin (or the system). Over the row cap, other rows go first, so a space
-- admin's busy work can't push out the org's history.
ALTER TABLE audit_log ADD COLUMN org_level INTEGER NOT NULL DEFAULT 0;

-- 0036 marked every existing row verified, multipart uploads included, though S3 never checked
-- their hash. Which rows were multipart isn't recorded, but a part is at least 5 MiB, so a file of
-- 5 MiB or less was a single checked PUT. Larger ones are marked unverified: that only lowers
-- their rank when a blob is looked up by hash.
UPDATE media SET sha_verified = 0 WHERE size > 5242880;
UPDATE media_upload_targets SET sha_verified = 0 WHERE size > 5242880;
