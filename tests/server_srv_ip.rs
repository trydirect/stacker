//! G12: `srv_ip` updates are keyed by the server row, never by the project.
//!
//! Regression: one cloud deploy used to rewrite `srv_ip` of every `server`
//! row of the project in a single statement (all rows sharing one
//! `updated_at`), which left stale rows showing another machine's IP.

mod common;

use stacker::db;

/// A project with three server rows; one deploy reports an IP for its own
/// row. Only that row may change.
#[tokio::test]
async fn srv_ip_update_touches_only_its_own_server_row() {
    let app = common::spawn_app().await.expect("failed to start test app");
    let pool = &app.db_pool;

    let project_id = common::create_test_project(pool, common::USER_A_ID).await;
    let row_a = common::create_test_server(pool, common::USER_A_ID, project_id, "none", None).await;
    let row_b = common::create_test_server(pool, common::USER_A_ID, project_id, "none", None).await;
    let row_c = common::create_test_server(pool, common::USER_A_ID, project_id, "none", None).await;

    let fetch = |id| {
        let pool = pool.clone();
        async move {
            db::server::fetch(&pool, id)
                .await
                .expect("fetch server")
                .expect("server row exists")
        }
    };

    let before_a = fetch(row_a).await;
    let before_c = fetch(row_c).await;

    // The deploy for row B reports the provisioned IP.
    db::server::update_srv_ip(pool, row_b, "203.0.113.20", Some(2222))
        .await
        .expect("update_srv_ip for row B");

    let after_a = fetch(row_a).await;
    let after_b = fetch(row_b).await;
    let after_c = fetch(row_c).await;

    // Row B is updated.
    assert_eq!(after_b.srv_ip.as_deref(), Some("203.0.113.20"));
    assert_eq!(after_b.ssh_port, Some(2222));

    // Rows A and C are untouched: no foreign IP, no timestamp change.
    assert!(
        after_a.srv_ip.is_none(),
        "row A must not receive another row's IP"
    );
    assert!(
        after_c.srv_ip.is_none(),
        "row C must not receive another row's IP"
    );
    assert_eq!(
        after_a.updated_at, before_a.updated_at,
        "row A must not be written at all"
    );
    assert_eq!(
        after_c.updated_at, before_c.updated_at,
        "row C must not be written at all"
    );
}
