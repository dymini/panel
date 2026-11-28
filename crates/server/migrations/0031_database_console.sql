-- Database console: what AI agents (and apps signed in with an agent grant)
-- may do with each managed database, plus per-database query limits.
-- A missing row means the defaults: agents may read, 500 rows, 30 seconds.
CREATE TABLE database_console_settings (
    service_id UUID PRIMARY KEY REFERENCES services(id) ON DELETE CASCADE,
    agent_access TEXT NOT NULL DEFAULT 'read'
        CHECK (agent_access IN ('off', 'read', 'read_write')),
    max_rows INTEGER NOT NULL DEFAULT 500 CHECK (max_rows BETWEEN 1 AND 5000),
    timeout_secs INTEGER NOT NULL DEFAULT 30 CHECK (timeout_secs BETWEEN 1 AND 300),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_by UUID REFERENCES users(id) ON DELETE SET NULL
);
