CREATE TABLE storage_backup_verifications (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    destination_id UUID NOT NULL REFERENCES s3_destinations(id) ON DELETE CASCADE,
    object_key TEXT NOT NULL,
    run_id UUID REFERENCES backup_runs(id) ON DELETE SET NULL,
    status TEXT NOT NULL CHECK (status IN ('running', 'succeeded', 'failed')),
    started_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    finished_at TIMESTAMPTZ,
    size_bytes BIGINT,
    sha256 TEXT,
    encrypted BOOLEAN,
    compression TEXT,
    detected_format TEXT,
    details JSONB,
    error TEXT
);

CREATE INDEX storage_backup_verifications_dest_idx
    ON storage_backup_verifications (destination_id, started_at DESC);

CREATE INDEX storage_backup_verifications_run_idx
    ON storage_backup_verifications (run_id, started_at DESC)
    WHERE run_id IS NOT NULL;
