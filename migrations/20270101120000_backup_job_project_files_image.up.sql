-- Two more backup sources (whole-stack backup S1): the project directory's
-- files (`project_files`, without .env files) and a local docker image
-- (`image`, `docker save`).
ALTER TABLE backup_job DROP CONSTRAINT IF EXISTS backup_job_source_check;
ALTER TABLE backup_job ADD CONSTRAINT backup_job_source_check CHECK (
    source IN ('postgres', 'mysql', 'mongo', 'volume', 'project_files', 'image')
);
