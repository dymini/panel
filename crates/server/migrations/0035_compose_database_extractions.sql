CREATE TABLE compose_database_extractions (
    stack_id UUID NOT NULL REFERENCES services(id) ON DELETE CASCADE,
    component TEXT NOT NULL,
    -- Keep the extraction record if the standalone database is later deleted.
    -- A subsequent source deploy must never recreate it on the original storage.
    database_id UUID NOT NULL UNIQUE,
    resources JSONB NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (stack_id, component)
);
