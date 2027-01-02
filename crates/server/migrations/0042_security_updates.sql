-- Security updates (patch releases of the installed version) can install on
-- their own while feature updates wait for a person.
ALTER TABLE panel_settings ADD COLUMN auto_security_update BOOLEAN NOT NULL DEFAULT FALSE;
UPDATE panel_settings SET auto_security_update = TRUE WHERE auto_update;
