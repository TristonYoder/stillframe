-- A device reports which jobs it can perform. NULL means unknown: the server keeps allowing every job.
ALTER TABLE nodes ADD COLUMN capabilities TEXT;
