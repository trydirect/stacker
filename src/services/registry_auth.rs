//! User-level registry credentials: one store+probe path shared by R2's
//! `PUT /api/v1/registry-auth` and the Stack Builder's `dockerhub_*` fields
//! (R6 of `previews/docs/PLAN-registry-credentials.md`).
//!
//! Semantics (identical in both callers): an unusable credential is refused,
//! a credential the registry explicitly rejects is refused and nothing is
//! stored, and an unreachable registry keeps the credential (a client's own
//! registry may not be visible from the platform). Values live only in Vault
//! (`VaultService::user_registry_auth_path`); passwords never reach a
//! response, an error string or a log line.

use actix_web::Error as ActixError;

use crate::configuration::Settings;
use crate::forms::project::{DockerImage, ProjectForm};
use crate::forms::status_panel::RegistryAuthCommandRequest;
use crate::helpers::registry_access::{check_registry_access, RegistryAccess};
use crate::helpers::JsonResponse;
use crate::services::vault_service::{VaultError, VaultService};

/// The 500 message for a credential that could not be stored. Generic on
/// purpose: Vault error text can carry Vault paths, addresses and upstream
/// response bodies, so the detail is logged at the failure site (never the
/// credential) and only this text reaches the client.
pub const SAVE_FAILED: &str = "registry credentials could not be saved";

/// Where a credential write failed. Carries no secret material.
#[derive(Debug)]
pub enum StoreCredentialError {
    /// The input is not a usable credential (empty username/password, or a
    /// password without a username).
    Invalid(String),
    /// The registry answered and rejected the credential.
    Rejected,
    /// Vault could not hold the credential. The detail is for the server
    /// log only (logged where the error arises); the client gets
    /// [`SAVE_FAILED`].
    Vault(String),
}

impl From<StoreCredentialError> for ActixError {
    fn from(error: StoreCredentialError) -> Self {
        match error {
            StoreCredentialError::Invalid(message) => {
                JsonResponse::<()>::build().bad_request(message)
            }
            StoreCredentialError::Rejected => JsonResponse::<()>::build().bad_request(
                "registry access check failed: the registry rejected these credentials",
            ),
            StoreCredentialError::Vault(_) => JsonResponse::internal_server_error(SAVE_FAILED),
        }
    }
}

pub struct StoredCredential {
    pub auth: RegistryAuthCommandRequest,
    pub access: RegistryAccess,
}

/// Probe the credential the way a pull would authenticate, then store it in
/// Vault. The single write path for user-level registry credentials.
pub async fn store_user_credential(
    vault: &VaultService,
    user_id: &str,
    registry: &str,
    username: &str,
    password: &str,
) -> Result<StoredCredential, StoreCredentialError> {
    let username = username.trim().to_string();
    let password = password.trim().to_string();
    if username.is_empty() || password.is_empty() {
        return Err(StoreCredentialError::Invalid(
            "username and password are required".to_string(),
        ));
    }
    let registry = registry.trim();
    let auth = RegistryAuthCommandRequest {
        registry: if registry.is_empty() {
            "docker.io".to_string()
        } else {
            registry.to_string()
        },
        username,
        password,
    };

    // Refuse a credential the registry explicitly rejects - the error must
    // not wait for a deploy. An unreachable registry is kept and marked:
    // a client's own registry may not be visible from the platform.
    let access = check_registry_access(&auth.registry, &auth.username, &auth.password).await;
    if access == RegistryAccess::Failed {
        return Err(StoreCredentialError::Rejected);
    }

    let stored = serde_json::to_string(&auth).map_err(|error| {
        tracing::error!(
            category = ?error.classify(),
            "registry-auth: credential serialization failed"
        );
        StoreCredentialError::Vault("credential serialization failed".to_string())
    })?;
    vault
        .store_secret_value(&vault.user_registry_auth_path(user_id), &stored)
        .await
        .map_err(|error| {
            tracing::error!(error = %error, "registry-auth: vault store failed");
            StoreCredentialError::Vault(error.to_string())
        })?;

    Ok(StoredCredential { auth, access })
}

/// A registry credential read out of the Stack Builder's `dockerhub_*` fields.
struct FormCredential {
    registry: String,
    username: String,
    password: String,
}

fn docker_images(form: &ProjectForm) -> Vec<&DockerImage> {
    let mut images = Vec::new();
    for app in &form.custom.web {
        images.push(&app.app.docker_image);
    }
    if let Some(service) = &form.custom.service {
        for app in service {
            images.push(&app.app.docker_image);
        }
    }
    if let Some(features) = &form.custom.feature {
        for app in features {
            images.push(&app.app.docker_image);
        }
    }
    images
}

fn docker_images_mut(form: &mut ProjectForm) -> Vec<&mut DockerImage> {
    let mut images = Vec::new();
    for app in &mut form.custom.web {
        images.push(&mut app.app.docker_image);
    }
    if let Some(service) = &mut form.custom.service {
        for app in service {
            images.push(&mut app.app.docker_image);
        }
    }
    if let Some(features) = &mut form.custom.feature {
        for app in features {
            images.push(&mut app.app.docker_image);
        }
    }
    images
}

/// The credentials the form offers as the user-level registry credential, in
/// form order (web, service, feature). A `[REDACTED]`-style placeholder is
/// not a credential (it round-trips an already stored secret) and an empty
/// password is not one either. A password without a username cannot be stored
/// and must not be persisted - the save is refused exactly like
/// `store_user_credential` refuses an incomplete credential.
fn form_credentials(form: &ProjectForm) -> Result<Vec<FormCredential>, StoreCredentialError> {
    let mut credentials = Vec::new();
    for image in docker_images(form) {
        let password = image.dockerhub_password.as_deref().unwrap_or("").trim();
        if password.is_empty() || crate::helpers::redact::is_redaction_marker(password) {
            continue;
        }
        let username = image.dockerhub_user.as_deref().unwrap_or("").trim();
        if username.is_empty() {
            return Err(StoreCredentialError::Invalid(
                "dockerhub_password requires a dockerhub_user".to_string(),
            ));
        }
        credentials.push(FormCredential {
            registry: image.registry(),
            username: username.to_string(),
            password: password.to_string(),
        });
    }
    Ok(credentials)
}

/// The Stack Builder's `dockerhub_*` fields feed the user-level registry
/// credential (R6): one input feeds both the Docker Hub image check and the
/// multi-provider registry-auth. A rejected credential refuses the save.
///
/// The user-level store holds one credential per user, so when a form carries
/// several, the last one in form order wins (each is probed and stored in
/// sequence). A form without credential input never touches Vault and cannot
/// clobber a stored credential.
pub async fn feed_dockerhub_credentials(
    settings: &Settings,
    user_id: &str,
    form: &ProjectForm,
) -> Result<(), StoreCredentialError> {
    let credentials = form_credentials(form)?;
    if credentials.is_empty() {
        return Ok(());
    }
    let vault = VaultService::from_settings(&settings.vault).map_err(|error| {
        tracing::error!(error = %error, "registry-auth: vault init failed");
        StoreCredentialError::Vault(error.to_string())
    })?;
    for credential in credentials {
        let stored = store_user_credential(
            &vault,
            user_id,
            &credential.registry,
            &credential.username,
            &credential.password,
        )
        .await?;
        tracing::info!(
            registry = %stored.auth.registry,
            access = stored.access.as_str(),
            "Fed the Stack Builder dockerhub fields into the user-level registry credential"
        );
    }
    Ok(())
}

/// Put the stored user credential back behind a `[REDACTED]`-style placeholder
/// so the image check sees the real password on a save that round-trips a
/// masked form. The placeholder must match the credential's registry and
/// username (a changed identity keeps the placeholder — the value store does
/// not follow a rename). Best effort: a Vault read failure leaves the form as
/// it arrived and the check runs on that.
pub async fn restore_marker_credentials(
    settings: &Settings,
    user_id: &str,
    form: &mut ProjectForm,
) {
    let has_markers = docker_images(form).into_iter().any(|image| {
        image
            .dockerhub_password
            .as_deref()
            .map(|password| crate::helpers::redact::is_redaction_marker(password.trim()))
            .unwrap_or(false)
    });
    if !has_markers {
        return;
    }
    let vault = match VaultService::from_settings(&settings.vault) {
        Ok(vault) => vault,
        Err(error) => {
            tracing::warn!("Cannot restore marked registry credentials: {}", error);
            return;
        }
    };
    let stored = match vault
        .fetch_secret_value(&vault.user_registry_auth_path(user_id))
        .await
    {
        Ok(stored) => stored,
        Err(VaultError::NotFound(_)) => return,
        Err(error) => {
            tracing::warn!("Cannot restore marked registry credentials: {}", error);
            return;
        }
    };
    let Ok(credential) = serde_json::from_str::<RegistryAuthCommandRequest>(&stored) else {
        return;
    };
    for image in docker_images_mut(form) {
        restore_marker_credential(&credential, image);
    }
}

/// Restore one image's password behind its placeholder; returns whether the
/// stored credential matched the image's registry and username.
fn restore_marker_credential(stored: &RegistryAuthCommandRequest, image: &mut DockerImage) -> bool {
    let is_marker = image
        .dockerhub_password
        .as_deref()
        .map(|password| crate::helpers::redact::is_redaction_marker(password.trim()))
        .unwrap_or(false);
    if !is_marker {
        return false;
    }
    let username_matches = image
        .dockerhub_user
        .as_deref()
        .map(|username| username.trim() == stored.username)
        .unwrap_or(false);
    if !username_matches || image.registry() != stored.registry {
        return false;
    }
    image.dockerhub_password = Some(stored.password.clone());
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form_with_password(password: serde_json::Value) -> ProjectForm {
        serde_json::from_value(serde_json::json!({
            "custom": {
                "custom_stack_code": "r6-form",
                "web": [{
                    "_id": "web-1",
                    "name": "Website",
                    "code": "website",
                    "type": "web",
                    "custom": true,
                    "dockerhub_user": "builder-user",
                    "dockerhub_name": "myapp",
                    "dockerhub_password": password,
                    "domain": "example.com",
                    "restart": "always",
                    "network": ["default-network"],
                    "environment": [],
                    "shared_ports": [{"host_port": "80", "container_port": "8080"}],
                    "volumes": []
                }],
                "service": [],
                "feature": []
            }
        }))
        .expect("form parses")
    }

    #[test]
    fn form_credentials_collect_the_dockerhub_fields_as_a_docker_io_credential() {
        let form = form_with_password(serde_json::json!("hunter2"));
        let credentials = form_credentials(&form).expect("credential input");
        assert_eq!(credentials.len(), 1);
        assert_eq!(credentials[0].registry, "docker.io");
        assert_eq!(credentials[0].username, "builder-user");
        assert_eq!(credentials[0].password, "hunter2");
    }

    #[test]
    fn form_credentials_skip_markers_empties_and_absent_passwords() {
        for password in [
            serde_json::json!("[REDACTED]"),
            serde_json::json!("***REDACTED***"),
            serde_json::json!(""),
            serde_json::json!(null),
        ] {
            let form = form_with_password(password.clone());
            let credentials = form_credentials(&form).expect("no error");
            assert!(
                credentials.is_empty(),
                "password {password} must not be a credential input"
            );
        }
    }

    #[test]
    fn form_credentials_refuse_a_password_without_a_username() {
        let mut form = form_with_password(serde_json::json!("hunter2"));
        form.custom.web[0].app.docker_image.dockerhub_user = Some("".to_string());
        assert!(matches!(
            form_credentials(&form),
            Err(StoreCredentialError::Invalid(_))
        ));
    }

    #[test]
    fn restore_marker_credential_needs_matching_registry_and_username() {
        let credential = RegistryAuthCommandRequest {
            registry: "docker.io".to_string(),
            username: "builder-user".to_string(),
            password: "stored-secret".to_string(),
        };
        let mut image = DockerImage {
            dockerhub_user: Some("builder-user".to_string()),
            dockerhub_name: Some("myapp".to_string()),
            dockerhub_image: None,
            dockerhub_password: Some("[REDACTED]".to_string()),
            dockerhub_tag: None,
        };
        assert!(restore_marker_credential(&credential, &mut image));
        assert_eq!(image.dockerhub_password.as_deref(), Some("stored-secret"));

        // A renamed user keeps the placeholder: the value store does not
        // follow a rename.
        let mut image = DockerImage {
            dockerhub_user: Some("other-user".to_string()),
            dockerhub_name: Some("myapp".to_string()),
            dockerhub_image: None,
            dockerhub_password: Some("[REDACTED]".to_string()),
            dockerhub_tag: None,
        };
        assert!(!restore_marker_credential(&credential, &mut image));
        assert_eq!(image.dockerhub_password.as_deref(), Some("[REDACTED]"));

        // A real password is never replaced by the stored one.
        let mut image = DockerImage {
            dockerhub_user: Some("builder-user".to_string()),
            dockerhub_name: Some("myapp".to_string()),
            dockerhub_image: None,
            dockerhub_password: Some("fresh-secret".to_string()),
            dockerhub_tag: None,
        };
        assert!(!restore_marker_credential(&credential, &mut image));
        assert_eq!(image.dockerhub_password.as_deref(), Some("fresh-secret"));
    }
}
