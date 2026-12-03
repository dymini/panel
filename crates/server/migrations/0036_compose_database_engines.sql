ALTER TABLE compose_databases
    DROP CONSTRAINT compose_databases_engine_check,
    ADD CONSTRAINT compose_databases_engine_check
        CHECK (engine IN ('postgres', 'mysql', 'mariadb', 'mongo', 'redis'));
