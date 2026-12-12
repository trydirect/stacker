-- `GET /api/v1/agent/panel-password/{deployment_hash}` discloses the status
-- panel password of a deployment to its owner (C5). Ownership is checked in
-- the handler by `authorize_deployment_access` (user branch only - an agent
-- must not read its panel's password through the API), so the policy admits
-- the human roles and deliberately NOT `agent`.
--
-- Deliberately not granted to `group_anonymous`: the caller always has a
-- credential, and this is a credential-disclosure endpoint.
INSERT INTO public.casbin_rule (ptype, v0, v1, v2, v3, v4, v5)
VALUES
    ('p', 'group_user', '/api/v1/agent/panel-password/*', 'GET', '', '', ''),
    ('p', 'group_admin', '/api/v1/agent/panel-password/*', 'GET', '', '', ''),
    ('p', 'root', '/api/v1/agent/panel-password/*', 'GET', '', '', '')
ON CONFLICT ON CONSTRAINT unique_key_sqlx_adapter DO NOTHING;
