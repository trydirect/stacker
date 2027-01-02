-- Casbin rules for the whole-stack backup API (S2b).
INSERT INTO public.casbin_rule (ptype, v0, v1, v2, v3, v4, v5)
VALUES
    ('p', 'group_user', '/api/v1/backups/projects', 'GET', '', '', ''),
    ('p', 'group_user', '/api/v1/backups/projects', 'POST', '', '', ''),
    ('p', 'group_user', '/api/v1/backups/projects/:id', 'GET', '', '', ''),
    ('p', 'group_user', '/api/v1/backups/projects/:id', 'DELETE', '', '', ''),
    ('p', 'group_user', '/api/v1/backups/projects/:id/runs', 'GET', '', '', ''),
    ('p', 'group_user', '/api/v1/backups/projects/:id/run', 'POST', '', '', ''),
    ('p', 'root', '/api/v1/backups/projects', 'GET', '', '', ''),
    ('p', 'root', '/api/v1/backups/projects', 'POST', '', '', ''),
    ('p', 'root', '/api/v1/backups/projects/:id', 'GET', '', '', ''),
    ('p', 'root', '/api/v1/backups/projects/:id', 'DELETE', '', '', ''),
    ('p', 'root', '/api/v1/backups/projects/:id/runs', 'GET', '', '', ''),
    ('p', 'root', '/api/v1/backups/projects/:id/run', 'POST', '', '', '')
ON CONFLICT ON CONSTRAINT unique_key_sqlx_adapter DO NOTHING;
