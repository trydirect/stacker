-- Internal project lookup endpoint (creates an empty project on request),
-- called by other services with no user token. Casbin only makes it
-- reachable; the handler authorises with require_internal_key
-- (x-internal-key).
INSERT INTO public.casbin_rule (ptype, v0, v1, v2, v3, v4, v5) VALUES ('p', 'group_anonymous', '/api/internal/projects/by-git-repo', 'POST', '', '', '') ON CONFLICT ON CONSTRAINT unique_key_sqlx_adapter DO NOTHING;
