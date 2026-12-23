//! Registry access probe: check a registry credential the way a pull would
//! authenticate, so a wrong credential is refused at save time instead of
//! surfacing at deploy time.

use reqwest::header::WWW_AUTHENTICATE;

/// The outcome of probing a registry with a credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistryAccess {
    /// The registry accepted the credential (or needs none).
    Ok,
    /// The registry answered and rejected the credential.
    Failed,
    /// The registry could not be reached from here; nothing proven either
    /// way (a client's private registry may not be visible to the platform).
    Unreachable,
}

impl RegistryAccess {
    pub fn as_str(&self) -> &'static str {
        match self {
            RegistryAccess::Ok => "ok",
            RegistryAccess::Failed => "failed",
            RegistryAccess::Unreachable => "unreachable",
        }
    }
}

/// The registry value the API accepts: a `host[:port]` (https), or a
/// `http://127.0.0.1:port` / `http://localhost:port` endpoint for loopback
/// mirrors and tests. `docker.io` maps to its registry endpoint.
pub fn registry_api_base(registry: &str) -> Result<String, String> {
    let registry = registry.trim().trim_end_matches('/');
    if let Some(rest) = registry.strip_prefix("http://") {
        let loopback = rest.starts_with("127.0.0.1:")
            || rest.starts_with("localhost:")
            || rest == "127.0.0.1"
            || rest == "localhost";
        return if loopback && valid_host_port(rest) {
            Ok(format!("http://{rest}"))
        } else {
            Err("plain http is only allowed for loopback mirrors".to_string())
        };
    }
    if registry.contains("://") || registry.contains('/') || registry.contains('@') {
        return Err("registry must be a host[:port]".to_string());
    }
    if !valid_host_port(registry) {
        return Err("registry must be a host[:port]".to_string());
    }
    if registry == "docker.io" {
        return Ok("https://registry-1.docker.io".to_string());
    }
    Ok(format!("https://{registry}"))
}

fn valid_host_port(value: &str) -> bool {
    let (host, port) = match value.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (value, None),
    };
    if host.is_empty()
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    {
        return false;
    }
    match port {
        Some(port) => !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()),
        None => true,
    }
}

/// Probe the registry: `GET /v2/`, then follow its challenge - a Bearer
/// realm that receives the credential as Basic auth (the standard token
/// flow), or a Basic challenge answered directly. Only an explicit
/// rejection is [`RegistryAccess::Failed`]; anything unproven is
/// [`RegistryAccess::Unreachable`].
pub async fn check_registry_access(
    registry: &str,
    username: &str,
    password: &str,
) -> RegistryAccess {
    let Ok(base) = registry_api_base(registry) else {
        // An unusable registry value is refused by the caller before this.
        return RegistryAccess::Unreachable;
    };
    match probe(&base, username, password).await {
        Ok(access) => access,
        Err(_) => RegistryAccess::Unreachable,
    }
}

async fn probe(
    base: &str,
    username: &str,
    password: &str,
) -> Result<RegistryAccess, reqwest::Error> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()?;

    let response = client.get(format!("{base}/v2/")).send().await?;
    if response.status().is_success() {
        return Ok(RegistryAccess::Ok);
    }
    if response.status() != reqwest::StatusCode::UNAUTHORIZED {
        return Ok(RegistryAccess::Unreachable);
    }
    let challenge = match response
        .headers()
        .get(WWW_AUTHENTICATE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
    {
        Some(challenge) => challenge,
        None => return Ok(RegistryAccess::Unreachable),
    };

    if challenge.to_ascii_lowercase().starts_with("bearer") {
        let (Some(realm), service) = (
            challenge_param(&challenge, "realm"),
            challenge_param(&challenge, "service"),
        ) else {
            return Ok(RegistryAccess::Unreachable);
        };
        let Ok(mut token_url) = reqwest::Url::parse(&realm) else {
            return Ok(RegistryAccess::Unreachable);
        };
        if let Some(service) = service {
            token_url.query_pairs_mut().append_pair("service", &service);
        }
        let response = client
            .get(token_url)
            .basic_auth(username, Some(password))
            .send()
            .await?;
        return Ok(match response.status() {
            status if status.is_success() => RegistryAccess::Ok,
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
                RegistryAccess::Failed
            }
            _ => RegistryAccess::Unreachable,
        });
    }

    if challenge.to_ascii_lowercase().starts_with("basic") {
        let response = client
            .get(format!("{base}/v2/"))
            .basic_auth(username, Some(password))
            .send()
            .await?;
        return Ok(match response.status() {
            status if status.is_success() => RegistryAccess::Ok,
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
                RegistryAccess::Failed
            }
            _ => RegistryAccess::Unreachable,
        });
    }

    Ok(RegistryAccess::Unreachable)
}

/// One `key="value"` parameter of a `WWW-Authenticate` challenge.
fn challenge_param(challenge: &str, key: &str) -> Option<String> {
    let start = challenge.find(&format!("{key}="))? + key.len() + 1;
    let rest = &challenge[start..];
    let end = if rest.starts_with('"') {
        rest[1..].find('"').map(|index| index + 1)?
    } else {
        rest.find(',').unwrap_or(rest.len())
    };
    Some(rest[..end].trim_matches('"').to_string())
}
