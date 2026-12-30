-- Pairing follows a key's role, as it does a person's, so the separate flag is gone.
ALTER TABLE api_keys DROP COLUMN pairing;
