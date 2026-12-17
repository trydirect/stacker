DELETE FROM public.casbin_rule
WHERE v1 = '/api/v1/deploy/clone/:provider_server_id'
  AND v2 = 'DELETE';
