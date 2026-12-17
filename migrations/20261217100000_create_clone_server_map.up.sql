-- The provider-side identity of a server created by `POST /api/v1/deploy/clone`.
--
-- Maps the Hetzner server id (the `server_id` the clone response returns) back
-- to the platform `server` row. The row's existence is what marks a VM as
-- clone-created: `DELETE /api/v1/deploy/clone/{provider_server_id}` acts only
-- on provider ids mapped here, so it can never touch a server the platform did
-- not create, nor one identified by IP or name.
--
-- Written by the clone route at creation time and deliberately NOT backfilled:
-- servers created before this migration have no row and stay manual (deleted
-- by an operator, not by the API).
CREATE TABLE clone_server_map (
    provider_server_id BIGINT PRIMARY KEY,
    server_id INTEGER NOT NULL REFERENCES server (id) ON DELETE CASCADE,
    -- The cloud firewall the clone created and attached to the server;
    -- NULL when firewall creation failed (it is non-fatal for the clone).
    provider_firewall_id BIGINT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- One provider id maps to at most one platform row, and vice versa.
CREATE UNIQUE INDEX clone_server_map_server_id_key ON clone_server_map (server_id);
