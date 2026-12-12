DELETE FROM public.casbin_rule
WHERE ptype = 'p'
  AND v1 = '/api/v1/agent/panel-password/*'
  AND v2 = 'GET';
