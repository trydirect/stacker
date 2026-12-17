//! The provider-side identity of a server created by `POST /api/v1/deploy/clone`
//! (L2). One row per clone VM: it maps the Hetzner server id the clone response
//! returned back to the platform `server` row and the deployment hash the clone
//! ran as, and its existence is what marks a VM as clone-created — `DELETE
//! /api/v1/deploy/clone/{provider_server_id}` acts only on provider ids mapped
//! here. A VM without a row predates the delete route and is deleted by an
//! operator, never by this API.
//!
//! The row is also the delete route's concurrency guard: [`claim_for_delete`]
//! takes a lease (`deleting_at`) so two concurrent deletes cannot both reach
//! the provider. The lease is released on every failure so a retry can finish,
//! and expires after [`DELETE_CLAIM_LEASE_MINUTES`] so a crashed call cannot
//! block a VM forever. The row itself is removed only when the whole delete
//! succeeded (FK cascade with the server row deletion).

use chrono::{DateTime, Utc};
use sqlx::PgPool;

/// How long a delete claim blocks concurrent calls before it can be stolen
/// from a crashed one (matched by the claim query below).
pub const DELETE_CLAIM_LEASE_MINUTES: i64 = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneServerMap {
    /// The provider (Hetzner) server id, as returned by the clone response.
    pub provider_server_id: i64,
    /// The platform `server` row of the clone.
    pub server_id: i32,
    /// The cloud firewall the clone created for the server, when it managed to.
    pub provider_firewall_id: Option<i64>,
    /// The deployment hash the clone ran as.
    pub deployment_hash: String,
    /// When a delete is in flight (`None` = no delete running).
    pub deleting_at: Option<DateTime<Utc>>,
}

/// Record the mapping right after the clone created its server row (and, when
/// present, its firewall). A failure here leaves the VM undeletable through the
/// API — callers must log it loudly, never fail the clone for it.
#[allow(clippy::too_many_arguments)]
pub async fn insert(
    pool: &PgPool,
    provider_server_id: i64,
    server_id: i32,
    provider_firewall_id: Option<i64>,
    deployment_hash: &str,
) -> Result<CloneServerMap, String> {
    sqlx::query_as!(
        CloneServerMap,
        r#"INSERT INTO clone_server_map
               (provider_server_id, server_id, provider_firewall_id, deployment_hash)
           VALUES ($1, $2, $3, $4)
           RETURNING provider_server_id, server_id, provider_firewall_id,
                     deployment_hash, deleting_at"#,
        provider_server_id,
        server_id,
        provider_firewall_id,
        deployment_hash
    )
    .fetch_one(pool)
    .await
    .map_err(|err| {
        tracing::error!("Failed to record a clone server map: {err}");
        "Failed to record a clone server map".to_string()
    })
}

/// The mapping for a provider server id, or `None` when the id belongs to
/// nothing this API may touch (an older clone, a foreign server, a typo).
pub async fn fetch_by_provider_server_id(
    pool: &PgPool,
    provider_server_id: i64,
) -> Result<Option<CloneServerMap>, String> {
    sqlx::query_as!(
        CloneServerMap,
        r#"SELECT provider_server_id, server_id, provider_firewall_id,
                  deployment_hash, deleting_at
           FROM clone_server_map
           WHERE provider_server_id = $1
           LIMIT 1"#,
        provider_server_id
    )
    .fetch_optional(pool)
    .await
    .map_err(|err| {
        tracing::error!("Failed to fetch a clone server map: {err}");
        "Failed to fetch a clone server map".to_string()
    })
}

/// The mapping behind a platform `server` row — used by `DELETE /server/{id}`
/// to refuse (409) a row the clone delete route owns.
pub async fn fetch_by_server_id(
    pool: &PgPool,
    server_id: i32,
) -> Result<Option<CloneServerMap>, String> {
    sqlx::query_as!(
        CloneServerMap,
        r#"SELECT provider_server_id, server_id, provider_firewall_id,
                  deployment_hash, deleting_at
           FROM clone_server_map
           WHERE server_id = $1
           LIMIT 1"#,
        server_id
    )
    .fetch_optional(pool)
    .await
    .map_err(|err| {
        tracing::error!("Failed to fetch a clone server map by server id: {err}");
        "Failed to fetch a clone server map".to_string()
    })
}

/// Atomically claim the mapping for a delete. `Ok(None)` means the claim is
/// held by another call (or by a crashed one whose lease has not expired) —
/// the caller answers 409 and touches nothing.
pub async fn claim_for_delete(
    pool: &PgPool,
    provider_server_id: i64,
) -> Result<Option<CloneServerMap>, String> {
    sqlx::query_as!(
        CloneServerMap,
        r#"UPDATE clone_server_map
           SET deleting_at = now()
           WHERE provider_server_id = $1
             AND (deleting_at IS NULL
                  OR deleting_at < now() - interval '10 minutes')
           RETURNING provider_server_id, server_id, provider_firewall_id,
                     deployment_hash, deleting_at"#,
        provider_server_id
    )
    .fetch_optional(pool)
    .await
    .map_err(|err| {
        tracing::error!("Failed to claim a clone server map for delete: {err}");
        "Failed to claim a clone server map for delete".to_string()
    })
}

/// Release a claim after a failed attempt so the next call can retry at once.
/// Best-effort: a crash before this is covered by the lease expiry.
pub async fn release_claim(pool: &PgPool, provider_server_id: i64) -> Result<(), String> {
    sqlx::query!(
        r#"UPDATE clone_server_map
           SET deleting_at = NULL
           WHERE provider_server_id = $1"#,
        provider_server_id
    )
    .execute(pool)
    .await
    .map(|_| ())
    .map_err(|err| {
        tracing::error!("Failed to release a clone server map claim: {err}");
        "Failed to release a clone server map claim".to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mapping_carries_provider_and_platform_ids() {
        let mapping = CloneServerMap {
            provider_server_id: 4242,
            server_id: 970,
            provider_firewall_id: Some(9001),
            deployment_hash: "deployment_test".to_string(),
            deleting_at: None,
        };
        assert_eq!(mapping.provider_server_id, 4242);
        assert_eq!(mapping.server_id, 970);
        assert_eq!(mapping.provider_firewall_id, Some(9001));
        assert_eq!(mapping.deployment_hash, "deployment_test");
        assert!(mapping.deleting_at.is_none());
    }
}
