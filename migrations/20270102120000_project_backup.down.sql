UPDATE backup_run SET status = 'failed' WHERE status = 'empty';
ALTER TABLE backup_run DROP CONSTRAINT IF EXISTS backup_run_status_check;
ALTER TABLE backup_run ADD CONSTRAINT backup_run_status_check CHECK (
    status IN ('pending', 'running', 'uploaded', 'failed', 'pruned', 'restored')
);
DROP INDEX IF EXISTS idx_backup_run_project_backup_run;
ALTER TABLE backup_run DROP COLUMN IF EXISTS project_backup_run_id;
DROP TABLE IF EXISTS project_backup_run;
DROP INDEX IF EXISTS idx_backup_job_project_backup;
-- Item jobs go with their stack.
DELETE FROM backup_job WHERE project_backup_id IS NOT NULL;
ALTER TABLE backup_job DROP COLUMN IF EXISTS item;
ALTER TABLE backup_job DROP COLUMN IF EXISTS project_backup_id;
DROP TABLE IF EXISTS project_backup;
