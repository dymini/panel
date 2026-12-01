CREATE TABLE compose_databases (
    id UUID PRIMARY KEY,
    stack_id UUID NOT NULL REFERENCES services(id) ON DELETE CASCADE,
    service_name TEXT NOT NULL,
    engine TEXT NOT NULL CHECK (engine IN ('postgres', 'redis')),
    database_name TEXT NOT NULL,
    username TEXT NOT NULL,
    port INTEGER NOT NULL CHECK (port BETWEEN 1 AND 65535),
    password_enc BYTEA NOT NULL,
    agent_access TEXT NOT NULL DEFAULT 'off' CHECK (agent_access IN ('off', 'read')),
    max_rows INTEGER NOT NULL DEFAULT 500 CHECK (max_rows BETWEEN 1 AND 5000),
    timeout_secs INTEGER NOT NULL DEFAULT 30 CHECK (timeout_secs BETWEEN 1 AND 300),
    settings_updated_at TIMESTAMPTZ,
    UNIQUE (stack_id, service_name)
);
