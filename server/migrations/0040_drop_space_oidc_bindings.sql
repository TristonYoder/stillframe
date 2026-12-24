-- Space roles come from members and invitations only.
ALTER TABLE spaces DROP COLUMN oidc_bindings;
