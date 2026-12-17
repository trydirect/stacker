-- Casbin ACL for `DELETE /api/v1/deploy/clone/{provider_server_id}`: a user
-- deletes the Hetzner VM of one of their own clones (records cleanup included).
-- Same subjects as the clone route it undoes (casbin_deploy_rules); ownership
-- is enforced in the handler (a foreign or non-clone server answers 404).
-- `root` inherits `group_admin` in Casbin, as for the clone route itself.
INSERT INTO public.casbin_rule (ptype, v0, v1, v2, v3, v4, v5) VALUES
  ('p', 'group_user', '/api/v1/deploy/clone/:provider_server_id', 'DELETE', '', '', ''),
  ('p', 'group_admin', '/api/v1/deploy/clone/:provider_server_id', 'DELETE', '', '', '')
ON CONFLICT ON CONSTRAINT unique_key_sqlx_adapter DO NOTHING;
