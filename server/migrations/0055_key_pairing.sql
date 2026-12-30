-- A key may be given the right to pair screens into its spaces, and to unpair those it paired.
ALTER TABLE api_keys ADD COLUMN pairing BOOLEAN NOT NULL DEFAULT FALSE;
