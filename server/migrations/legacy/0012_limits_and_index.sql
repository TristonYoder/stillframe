-- Screens a device made (POST /v1/device/screens), counted for life so deleting can't reset the cap.
ALTER TABLE screens ADD COLUMN created_by_node TEXT;

-- The once-per-code audit check and filtered reads by action.
CREATE INDEX audit_log_action_target ON audit_log(action, target);
