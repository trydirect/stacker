-- A project that is the source of a marketplace template
-- (stack_template_version.source_project_id, any template status) is never
-- marked, deleted or swept by the project cleanup; a mark already set on one
-- is cleared. The other rules (protection, 90 days idle, no live deployment,
-- no server record, 30-day grace, cleanup-notify) are unchanged.

CREATE OR REPLACE FUNCTION stacker_mark_stale_projects(
    stale_threshold INTERVAL DEFAULT INTERVAL '90 days',
    grace_period INTERVAL DEFAULT INTERVAL '30 days',
    p_dry_run BOOLEAN DEFAULT true
)
RETURNS TABLE(project_id INT, project_name TEXT, project_user_id TEXT)
LANGUAGE plpgsql AS $$
DECLARE
    v_project RECORD;
    v_count BIGINT := 0;
BEGIN
    FOR v_project IN
        SELECT p.id, p.name, p.user_id
        FROM project p
        WHERE p.is_protected = false
          AND p.deletion_scheduled_at IS NULL
          AND p.updated_at < NOW() - stale_threshold
          AND NOT EXISTS (
              SELECT 1 FROM deployment d
              WHERE d.project_id = p.id AND (d.deleted = false OR d.deleted IS NULL)
          )
          AND NOT EXISTS (SELECT 1 FROM server s WHERE s.project_id = p.id)
          -- the source of a marketplace template (any status) is never removed
          AND NOT EXISTS (
              SELECT 1 FROM stack_template_version v WHERE v.source_project_id = p.id
          )
    LOOP
        IF p_dry_run THEN
            INSERT INTO cleanup_log (function_name, table_name, rows_deleted, retention, dry_run)
            VALUES ('stacker_mark_stale_projects', 'project', 1, stale_threshold, true);
        ELSE
            UPDATE project
            SET deletion_scheduled_at = NOW() + grace_period
            WHERE id = v_project.id;
        END IF;

        v_count := v_count + 1;
        project_id := v_project.id;
        project_name := v_project.name;
        project_user_id := v_project.user_id;
        RETURN NEXT;
    END LOOP;

    IF NOT p_dry_run THEN
        INSERT INTO cleanup_log (function_name, table_name, rows_deleted, retention, dry_run)
        VALUES ('stacker_mark_stale_projects', 'project', v_count, stale_threshold, false);
    END IF;
END;
$$;

CREATE OR REPLACE FUNCTION stacker_cleanup_expired_projects(
    p_dry_run BOOLEAN DEFAULT true
)
RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    v_count BIGINT;
BEGIN
    -- First, reset deletion_scheduled_at on projects that are no longer stale
    -- (gained active deployments or servers, or were updated recently)
    IF NOT p_dry_run THEN
        UPDATE project
        SET deletion_scheduled_at = NULL
        WHERE deletion_scheduled_at IS NOT NULL
          AND (
              updated_at > deletion_scheduled_at - INTERVAL '30 days'
              OR EXISTS (
                  SELECT 1 FROM deployment d
                  WHERE d.project_id = project.id AND (d.deleted = false OR d.deleted IS NULL)
              )
              OR EXISTS (
                  SELECT 1 FROM server s WHERE s.project_id = project.id
              )
              OR EXISTS (
                  SELECT 1 FROM stack_template_version v WHERE v.source_project_id = project.id
              )
              OR is_protected = true
          );
    END IF;

    -- Then delete projects that are past the grace period and still stale
    IF p_dry_run THEN
        SELECT count(*) INTO v_count
        FROM project p
        WHERE p.deletion_scheduled_at IS NOT NULL
          AND p.deletion_scheduled_at < NOW()
          AND p.is_protected = false
          AND NOT EXISTS (
              SELECT 1 FROM deployment d
              WHERE d.project_id = p.id AND (d.deleted = false OR d.deleted IS NULL)
          )
          AND NOT EXISTS (SELECT 1 FROM server s WHERE s.project_id = p.id)
          -- the source of a marketplace template (any status) is never removed
          AND NOT EXISTS (
              SELECT 1 FROM stack_template_version v WHERE v.source_project_id = p.id
          );
        INSERT INTO cleanup_log (function_name, table_name, rows_deleted, retention, dry_run)
        VALUES ('stacker_cleanup_expired_projects', 'project', v_count, NULL, true);
    ELSE
        DELETE FROM project p
        WHERE p.deletion_scheduled_at IS NOT NULL
          AND p.deletion_scheduled_at < NOW()
          AND p.is_protected = false
          AND NOT EXISTS (
              SELECT 1 FROM deployment d
              WHERE d.project_id = p.id AND (d.deleted = false OR d.deleted IS NULL)
          )
          AND NOT EXISTS (SELECT 1 FROM server s WHERE s.project_id = p.id)
          -- the source of a marketplace template (any status) is never removed
          AND NOT EXISTS (
              SELECT 1 FROM stack_template_version v WHERE v.source_project_id = p.id
          );
        GET DIAGNOSTICS v_count = ROW_COUNT;
        INSERT INTO cleanup_log (function_name, table_name, rows_deleted, retention, dry_run)
        VALUES ('stacker_cleanup_expired_projects', 'project', v_count, NULL, false);
    END IF;
END;
$$;

CREATE OR REPLACE FUNCTION stacker_cleanup_stale_projects(
    retention INTERVAL DEFAULT INTERVAL '90 days',
    p_dry_run BOOLEAN DEFAULT true
)
RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    v_count BIGINT;
BEGIN
    IF p_dry_run THEN
        SELECT count(*) INTO v_count FROM project p
        WHERE p.is_protected = false
          AND p.updated_at < NOW() - retention
          AND p.deletion_scheduled_at IS NULL
          AND NOT EXISTS (
              SELECT 1 FROM deployment d
              WHERE d.project_id = p.id AND (d.deleted = false OR d.deleted IS NULL)
          )
          AND NOT EXISTS (SELECT 1 FROM server s WHERE s.project_id = p.id)
          -- the source of a marketplace template (any status) is never removed
          AND NOT EXISTS (
              SELECT 1 FROM stack_template_version v WHERE v.source_project_id = p.id
          );
        INSERT INTO cleanup_log (function_name, table_name, rows_deleted, retention, dry_run)
        VALUES ('stacker_cleanup_stale_projects', 'project', v_count, retention, true);
    ELSE
        DELETE FROM project p
        WHERE p.is_protected = false
          AND p.updated_at < NOW() - retention
          AND p.deletion_scheduled_at IS NULL
          AND NOT EXISTS (
              SELECT 1 FROM deployment d
              WHERE d.project_id = p.id AND (d.deleted = false OR d.deleted IS NULL)
          )
          AND NOT EXISTS (SELECT 1 FROM server s WHERE s.project_id = p.id)
          -- the source of a marketplace template (any status) is never removed
          AND NOT EXISTS (
              SELECT 1 FROM stack_template_version v WHERE v.source_project_id = p.id
          );
        GET DIAGNOSTICS v_count = ROW_COUNT;
        INSERT INTO cleanup_log (function_name, table_name, rows_deleted, retention, dry_run)
        VALUES ('stacker_cleanup_stale_projects', 'project', v_count, retention, false);
    END IF;
END;
$$;
