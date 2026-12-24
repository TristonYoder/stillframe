-- When `idp_groups` was last written, in unix seconds: the `iat` of the token it came from, or
-- the time the hosting gateway pushed it. A token issued before this can't overwrite it.
ALTER TABLE users ADD COLUMN idp_groups_at INTEGER;

-- Who asked to send a bucket blob, so it counts in their open reservations, and whether its
-- object hasn't been seen yet. One that never arrives stops holding room after two hours.
ALTER TABLE bucket_blobs ADD COLUMN created_by TEXT;
ALTER TABLE bucket_blobs ADD COLUMN pending INTEGER NOT NULL DEFAULT 0;
CREATE INDEX bucket_blobs_pending ON bucket_blobs(pending) WHERE pending = 1;

CREATE INDEX api_keys_created_by ON api_keys(created_by);

-- Rows written before 0037 all say `org_level = 0`. Mark those that only an org admin (or the
-- system) could have written, so the org's oldest history isn't pruned first: the system and the
-- bootstrap token, deleting a space, and monitor or every-space admin keys (only an org admin can
-- make either; an admin key a space admin makes always lists its spaces).
UPDATE audit_log SET org_level = 1
 WHERE org_level = 0
   AND (actor IS NULL
        OR actor = 'bootstrap'
        OR action = 'space.deleted'
        OR (action = 'api_key.created'
            AND CASE WHEN json_valid(detail) THEN
                  json_extract(detail, '$.role') = 'monitor'
                  OR (json_extract(detail, '$.role') = 'admin' AND json_type(detail, '$.space_ids') IS NOT 'array')
                END));
