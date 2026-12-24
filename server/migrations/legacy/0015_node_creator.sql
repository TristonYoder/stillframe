-- Pairing claims need to know who claimed a device, so one person cannot claim every node on the server.
ALTER TABLE nodes ADD COLUMN created_by TEXT;
