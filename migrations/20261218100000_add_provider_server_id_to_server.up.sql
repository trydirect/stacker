-- The provider-side identity of a server (e.g. the Hetzner server id).
--
-- Written where the provider id is known: the clone route at creation, the
-- API deploy when it resolves the connected provider server, and the deploy
-- progress listener when it identifies a row. Consumed by
-- find_matching_hetzner_server, which prefers the stored id and falls back to
-- name/IP only for rows created before this column (logged).
--
-- Deliberately NOT unique and NOT backfilled here: stale duplicate rows from
-- the srv_ip bug may already exist; reconciliation (a later change) marks
-- them.
ALTER TABLE server ADD COLUMN IF NOT EXISTS provider_server_id BIGINT;

CREATE INDEX IF NOT EXISTS idx_server_provider_server_id
    ON server (provider_server_id);
