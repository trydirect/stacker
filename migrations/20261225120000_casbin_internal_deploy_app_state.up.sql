-- Internal production deploy state (`GET /api/internal/deploy-app/{command_id}`):
-- called by another service with no user token. Casbin only makes it
-- reachable; the handler authorises with require_internal_key
-- (x-internal-key) and checks the command owner and type.
INSERT INTO public.casbin_rule (ptype, v0, v1, v2, v3, v4, v5) VALUES ('p', 'group_anonymous', '/api/internal/deploy-app/:command_id', 'GET', '', '', '') ON CONFLICT ON CONSTRAINT unique_key_sqlx_adapter DO NOTHING;
