DELETE FROM public.casbin_rule WHERE ptype = 'p' AND v0 = 'group_anonymous' AND v1 IN ('/api/internal/build-release', '/api/internal/build-release/:command_id');
