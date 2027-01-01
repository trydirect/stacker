DELETE FROM public.casbin_rule
WHERE v1 IN (
    '/api/v1/backups/stacks',
    '/api/v1/backups/stacks/:id',
    '/api/v1/backups/stacks/:id/runs',
    '/api/v1/backups/stacks/:id/run'
);
