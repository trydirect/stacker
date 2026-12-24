DELETE FROM public.casbin_rule
WHERE ptype = 'p'
  AND v1 = '/api/v1/registry-auth'
  AND v2 IN ('PUT', 'GET')
  AND v0 IN ('group_user', 'group_admin');
