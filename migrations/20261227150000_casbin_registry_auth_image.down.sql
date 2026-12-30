DELETE FROM public.casbin_rule
WHERE ptype = 'p'
  AND v1 = '/api/v1/registry-auth/image'
  AND v2 = 'GET';
