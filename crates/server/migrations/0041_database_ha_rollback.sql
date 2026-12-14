-- Automatic zero-downtime rollback tracking for parallel database HA transitions.
-- Records conversion progress, failure reasons, and automatic rollback timestamps
-- so a failed HA conversion always reverts safely to single-database standalone mode.

ALTER TABLE services
    ADD COLUMN IF NOT EXISTS ha_transition_state TEXT NOT NULL DEFAULT 'idle'
        CHECK (ha_transition_state IN ('idle', 'converting', 'active', 'rolled_back')),
    ADD COLUMN IF NOT EXISTS ha_transition_started_at TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS ha_last_error TEXT,
    ADD COLUMN IF NOT EXISTS ha_rolled_back_at TIMESTAMPTZ;

UPDATE services
SET ha_transition_state = 'active'
WHERE ha_enabled = TRUE AND ha_transition_state = 'idle';
