UPDATE backup_run SET status = 'failed' WHERE status = 'empty';
ALTER TABLE backup_run DROP CONSTRAINT IF EXISTS backup_run_status_check;
ALTER TABLE backup_run ADD CONSTRAINT backup_run_status_check CHECK (
    status IN ('pending', 'running', 'uploaded', 'failed', 'pruned', 'restored')
);
DROP INDEX IF EXISTS idx_backup_run_stack_run;
ALTER TABLE backup_run DROP COLUMN IF EXISTS stack_run_id;
DROP TABLE IF EXISTS backup_stack_run;
DROP INDEX IF EXISTS idx_backup_job_stack;
-- Item jobs go with their stack.
DELETE FROM backup_job WHERE stack_id IS NOT NULL;
ALTER TABLE backup_job DROP COLUMN IF EXISTS stack_item;
ALTER TABLE backup_job DROP COLUMN IF EXISTS stack_id;
DROP TABLE IF EXISTS backup_stack;
