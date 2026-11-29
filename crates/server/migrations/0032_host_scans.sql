-- Latest host health scan per server: operating system, pending updates, disks.
CREATE TABLE host_scans (
    server_id UUID PRIMARY KEY REFERENCES servers(id) ON DELETE CASCADE,
    scanned_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    duration_ms BIGINT NOT NULL DEFAULT 0,
    error TEXT,
    report JSONB
);
