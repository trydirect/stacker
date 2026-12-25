DELETE FROM public.casbin_rule
WHERE ptype = 'p'
  AND v0 = 'group_anonymous'
  AND v1 = '/api/internal/deploy-app/:command_id'
  AND v2 = 'GET';
