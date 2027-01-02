-- The manifest of a project backup run is also stored next to its archives
-- in the backup storage, so a restore can work from the storage alone.
ALTER TABLE project_backup_run
    ADD COLUMN IF NOT EXISTS manifest_file_id VARCHAR(255);
