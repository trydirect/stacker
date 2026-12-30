//! Expires release commands the agent never answered.
//!
//! `build_release` and `deploy_app` carry secrets in their stored parameters
//! (a repository token, the deployment's runtime env, a registry credential)
//! until they reach a final state. A command whose agent went away after it
//! was queued, or that the agent took and never reported, would otherwise keep
//! them forever. This sweeper fails such commands once they are older than
//! [`STALE_AFTER_MINUTES`] and scrubs their secrets
//! (`db::command::expire_stale_release_commands`).

use std::time::Duration;

use sqlx::PgPool;

use crate::db;

/// How often to look for stale commands.
const TICK: Duration = Duration::from_secs(300);

/// Age (since the last status change) after which a `queued` or `sent`
/// release command is failed. Well above the longest run an agent allows for
/// a `build_release` (about an hour, all steps and the rollback included), so
/// a build in progress is not failed under the agent.
pub const STALE_AFTER_MINUTES: i32 = 180;

pub fn spawn(pg_pool: PgPool) {
    tokio::spawn(async move {
        tracing::info!(
            "command_sweeper started (tick={:?}, stale_after={} min)",
            TICK,
            STALE_AFTER_MINUTES
        );
        loop {
            tokio::time::sleep(TICK).await;
            match db::command::expire_stale_release_commands(&pg_pool, STALE_AFTER_MINUTES).await {
                Ok(expired) if expired.is_empty() => {}
                Ok(expired) => tracing::info!(
                    count = expired.len(),
                    command_ids = ?expired,
                    "command_sweeper: failed stale release commands and scrubbed their secrets"
                ),
                Err(err) => tracing::warn!("command_sweeper: sweep error: {}", err),
            }
        }
    });
}
