//! The provider-side identity of a server created by `POST /api/v1/deploy/clone`
//! (L2). One row per clone VM: it maps the Hetzner server id the clone response
//! returned back to the platform `server` row, and its existence is what marks
//! a VM as clone-created — `DELETE /api/v1/deploy/clone/{provider_server_id}`
//! acts only on provider ids mapped here. A VM without a row predates the
//! delete route and is deleted by an operator, never by this API.

use sqlx::PgPool;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneServerMap {
    /// The provider (Hetzner) server id, as returned by the clone response.
    pub provider_server_id: i64,
    /// The platform `server` row of the clone.
    pub server_id: i32,
    /// The cloud firewall the clone created for the server, when it managed to.
    pub provider_firewall_id: Option<i64>,
}

/// Record the mapping right after the clone created its server row (and, when
/// present, its firewall). A failure here leaves the VM undeletable through the
/// API — callers must log it loudly, never fail the clone for it.
pub async fn insert(
    pool: &PgPool,
    provider_server_id: i64,
    server_id: i32,
    provider_firewall_id: Option<i64>,
) -> Result<CloneServerMap, String> {
    sqlx::query_as!(
        CloneServerMap,
        r#"INSERT INTO clone_server_map
               (provider_server_id, server_id, provider_firewall_id)
           VALUES ($1, $2, $3)
           RETURNING provider_server_id, server_id, provider_firewall_id"#,
        provider_server_id,
        server_id,
        provider_firewall_id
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
        r#"SELECT provider_server_id, server_id, provider_firewall_id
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mapping_carries_provider_and_platform_ids() {
        let mapping = CloneServerMap {
            provider_server_id: 4242,
            server_id: 970,
            provider_firewall_id: Some(9001),
        };
        assert_eq!(mapping.provider_server_id, 4242);
        assert_eq!(mapping.server_id, 970);
        assert_eq!(mapping.provider_firewall_id, Some(9001));
    }
}
