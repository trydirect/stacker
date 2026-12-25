-- Internal production deploy (`POST /api/internal/deploy-app`): called by
-- another service with no user token. Casbin only makes it reachable; the
-- handler authorises with require_internal_key (x-internal-key) and checks
-- deployment ownership.
INSERT INTO public.casbin_rule (ptype, v0, v1, v2, v3, v4, v5) VALUES ('p', 'group_anonymous', '/api/internal/deploy-app', 'POST', '', '', '') ON CONFLICT ON CONSTRAINT unique_key_sqlx_adapter DO NOTHING;
