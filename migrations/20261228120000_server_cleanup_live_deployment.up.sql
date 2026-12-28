-- Stale server records were never marked: any non-deleted deployment in the
-- project blocked them, and deployments (failed, paused, long finished) are
-- almost never marked deleted. Only a LIVE deployment - not deleted and
-- updated within the stale threshold (90 days) - now keeps a server record.
-- The 30-day grace, the reset on activity and cleanup-notify are unchanged;
-- only database records are deleted, never servers at the provider.

CREATE OR REPLACE FUNCTION stacker_mark_stale_servers(
    stale_threshold INTERVAL DEFAULT INTERVAL '90 days',
    grace_period INTERVAL DEFAULT INTERVAL '30 days',
    p_dry_run BOOLEAN DEFAULT true
)
RETURNS TABLE(server_id INT, server_name TEXT, server_user_id TEXT, server_ip TEXT)
LANGUAGE plpgsql AS $$
DECLARE
    v_server RECORD;
    v_count BIGINT := 0;
BEGIN
    FOR v_server IN
        SELECT s.id, s.name, s.user_id, s.srv_ip
        FROM server s
        WHERE s.deletion_scheduled_at IS NULL
          AND s.updated_at < NOW() - stale_threshold
          AND NOT EXISTS (
              SELECT 1 FROM deployment d
              WHERE d.project_id = s.project_id
                AND (d.deleted = false OR d.deleted IS NULL)
                AND d.updated_at > NOW() - stale_threshold
          )
    LOOP
        IF p_dry_run THEN
            INSERT INTO cleanup_log (function_name, table_name, rows_deleted, retention, dry_run)
            VALUES ('stacker_mark_stale_servers', 'server', 1, stale_threshold, true);
        ELSE
            UPDATE server
            SET deletion_scheduled_at = NOW() + grace_period
            WHERE id = v_server.id;
        END IF;

        v_count := v_count + 1;
        server_id := v_server.id;
        server_name := COALESCE(v_server.name, 'unnamed');
        server_user_id := v_server.user_id;
        server_ip := v_server.srv_ip;
        RETURN NEXT;
    END LOOP;

    IF NOT p_dry_run THEN
        INSERT INTO cleanup_log (function_name, table_name, rows_deleted, retention, dry_run)
        VALUES ('stacker_mark_stale_servers', 'server', v_count, stale_threshold, false);
    END IF;
END;
$$;

CREATE OR REPLACE FUNCTION stacker_cleanup_expired_servers(
    p_dry_run BOOLEAN DEFAULT true
)
RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    v_count BIGINT;
BEGIN
    -- Reset deletion_scheduled_at on servers that became active again
    IF NOT p_dry_run THEN
        UPDATE server
        SET deletion_scheduled_at = NULL,
            deletion_warning_sent_at = NULL
        WHERE deletion_scheduled_at IS NOT NULL
          AND (
              updated_at > deletion_scheduled_at - INTERVAL '30 days'
              OR EXISTS (
                  SELECT 1 FROM deployment d
                  WHERE d.project_id = server.project_id
                    AND (d.deleted = false OR d.deleted IS NULL)
                    AND d.updated_at > NOW() - INTERVAL '90 days'
              )
          );
    END IF;

    -- Delete expired servers past grace period
    IF p_dry_run THEN
        SELECT count(*) INTO v_count FROM server s
        WHERE s.deletion_scheduled_at IS NOT NULL
          AND s.deletion_scheduled_at < NOW()
          AND NOT EXISTS (
              SELECT 1 FROM deployment d
              WHERE d.project_id = s.project_id
                AND (d.deleted = false OR d.deleted IS NULL)
                AND d.updated_at > NOW() - INTERVAL '90 days'
          );
        INSERT INTO cleanup_log (function_name, table_name, rows_deleted, retention, dry_run)
        VALUES ('stacker_cleanup_expired_servers', 'server', v_count, INTERVAL '0', true);
    ELSE
        DELETE FROM server s
        WHERE s.deletion_scheduled_at IS NOT NULL
          AND s.deletion_scheduled_at < NOW()
          AND NOT EXISTS (
              SELECT 1 FROM deployment d
              WHERE d.project_id = s.project_id
                AND (d.deleted = false OR d.deleted IS NULL)
                AND d.updated_at > NOW() - INTERVAL '90 days'
          );
        GET DIAGNOSTICS v_count = ROW_COUNT;
        INSERT INTO cleanup_log (function_name, table_name, rows_deleted, retention, dry_run)
        VALUES ('stacker_cleanup_expired_servers', 'server', v_count, INTERVAL '0', false);
    END IF;
END;
$$;
