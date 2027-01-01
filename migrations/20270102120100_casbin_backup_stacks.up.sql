-- Casbin rules for the whole-stack backup API (S2b).
INSERT INTO public.casbin_rule (ptype, v0, v1, v2, v3, v4, v5)
VALUES
    ('p', 'group_user', '/api/v1/backups/stacks', 'GET', '', '', ''),
    ('p', 'group_user', '/api/v1/backups/stacks', 'POST', '', '', ''),
    ('p', 'group_user', '/api/v1/backups/stacks/:id', 'GET', '', '', ''),
    ('p', 'group_user', '/api/v1/backups/stacks/:id', 'DELETE', '', '', ''),
    ('p', 'group_user', '/api/v1/backups/stacks/:id/runs', 'GET', '', '', ''),
    ('p', 'group_user', '/api/v1/backups/stacks/:id/run', 'POST', '', '', ''),
    ('p', 'root', '/api/v1/backups/stacks', 'GET', '', '', ''),
    ('p', 'root', '/api/v1/backups/stacks', 'POST', '', '', ''),
    ('p', 'root', '/api/v1/backups/stacks/:id', 'GET', '', '', ''),
    ('p', 'root', '/api/v1/backups/stacks/:id', 'DELETE', '', '', ''),
    ('p', 'root', '/api/v1/backups/stacks/:id/runs', 'GET', '', '', ''),
    ('p', 'root', '/api/v1/backups/stacks/:id/run', 'POST', '', '', '')
ON CONFLICT ON CONSTRAINT unique_key_sqlx_adapter DO NOTHING;
