DELETE FROM public.casbin_rule
WHERE v1 IN (
    '/api/v1/backups/projects',
    '/api/v1/backups/projects/:id',
    '/api/v1/backups/projects/:id/runs',
    '/api/v1/backups/projects/:id/run'
);
