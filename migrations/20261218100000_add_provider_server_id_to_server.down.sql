DROP INDEX IF EXISTS idx_server_provider_server_id;
ALTER TABLE server DROP COLUMN IF EXISTS provider_server_id;
