-- Jobs of the new sources must be gone before the narrower check applies.
DELETE FROM backup_job WHERE source IN ('project_files', 'image');
ALTER TABLE backup_job DROP CONSTRAINT IF EXISTS backup_job_source_check;
ALTER TABLE backup_job ADD CONSTRAINT backup_job_source_check CHECK (
    source IN ('postgres', 'mysql', 'mongo', 'volume')
);
