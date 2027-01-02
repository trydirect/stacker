-- Whole-stack backup (S2b): a stack is a set of ordinary backup jobs, one per
-- item of the stack's layout, run and pruned together. Item jobs are created
-- disabled, so the scheduler never runs them on their own.

CREATE TABLE IF NOT EXISTS project_backup (
    id SERIAL PRIMARY KEY,
    user_id VARCHAR(255) NOT NULL,
    project_id INTEGER NOT NULL REFERENCES project(id) ON DELETE CASCADE,
    destination_id INTEGER NOT NULL REFERENCES backup_destination(id),
    name VARCHAR(255) NOT NULL,
    schedule VARCHAR(100) NOT NULL DEFAULT '0 3 * * *',
    retention_daily INTEGER NOT NULL DEFAULT 7,
    retention_weekly INTEGER NOT NULL DEFAULT 4,
    enabled BOOLEAN NOT NULL DEFAULT TRUE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    CONSTRAINT project_backup_retention_check CHECK (
        retention_daily >= 0 AND retention_weekly >= 0
    )
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_project_backup_user_project_name
    ON project_backup (user_id, project_id, name);

ALTER TABLE backup_job
    ADD COLUMN IF NOT EXISTS project_backup_id INTEGER REFERENCES project_backup(id) ON DELETE CASCADE,
    ADD COLUMN IF NOT EXISTS item VARCHAR(255);

CREATE INDEX IF NOT EXISTS idx_backup_job_project_backup ON backup_job (project_backup_id);

CREATE TABLE IF NOT EXISTS project_backup_run (
    id SERIAL PRIMARY KEY,
    project_backup_id INTEGER NOT NULL REFERENCES project_backup(id) ON DELETE CASCADE,
    project_id INTEGER NOT NULL,
    status VARCHAR(20) NOT NULL DEFAULT 'running',
    manifest JSONB NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    finished_at TIMESTAMPTZ,
    CONSTRAINT project_backup_run_status_check CHECK (
        status IN ('running', 'completed', 'partial', 'failed', 'pruned')
    )
);

CREATE INDEX IF NOT EXISTS idx_project_backup_run_backup
    ON project_backup_run (project_backup_id, created_at);

ALTER TABLE backup_run
    ADD COLUMN IF NOT EXISTS project_backup_run_id INTEGER REFERENCES project_backup_run(id) ON DELETE CASCADE;

CREATE INDEX IF NOT EXISTS idx_backup_run_project_backup_run ON backup_run (project_backup_run_id);

-- An empty volume is a warning, not a failure (decision 2027-01-01).
ALTER TABLE backup_run DROP CONSTRAINT IF EXISTS backup_run_status_check;
ALTER TABLE backup_run ADD CONSTRAINT backup_run_status_check CHECK (
    status IN ('pending', 'running', 'uploaded', 'failed', 'pruned', 'restored', 'empty')
);
