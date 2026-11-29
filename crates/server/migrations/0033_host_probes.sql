-- Probe containers started for host scans and disk analysis. A row lives while
-- its container may exist, so containers left behind when the panel stops in the
-- middle of a probe are removed on the next start.
CREATE TABLE host_probes (
    name TEXT PRIMARY KEY,
    server_id UUID NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
