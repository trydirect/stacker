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

/// Whether an image tag is in the registry, as the credential sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageTag {
    /// The manifest of the tag is there.
    Present,
    /// The registry answered that this credential cannot pull the tag: no
    /// such tag or repository, or no pull access to it. A pull with the
    /// same credential would fail the same way.
    Missing,
    /// Nothing proven either way: the registry could not be reached, its
    /// answer was unclassified, or it rejected the credential itself (that
    /// is the credential check's verdict, not the image's).
    Unknown,
}

impl ImageTag {
    pub fn as_str(&self) -> &'static str {
        match self {
            ImageTag::Present => "present",
            ImageTag::Missing => "missing",
            ImageTag::Unknown => "unknown",
        }
    }
}

/// The manifest types a pull accepts: a multi-platform index or list, or a
/// single-platform manifest.
const MANIFEST_ACCEPT: &str = "application/vnd.oci.image.index.v1+json, \
application/vnd.docker.distribution.manifest.list.v2+json, \
application/vnd.oci.image.manifest.v1+json, \
application/vnd.docker.distribution.manifest.v2+json";

/// Check that `repository:tag` (e.g. `acme/shop`, a 40-character SHA) is in
/// the registry, authenticating the way a pull does: `GET /v2/`, its
/// challenge (a Bearer realm asked for `repository:<repository>:pull`, or
/// Basic), then `HEAD /v2/<repository>/manifests/<tag>`. Only an answer
/// about the manifest is [`ImageTag::Present`] / [`ImageTag::Missing`];
/// anything else is [`ImageTag::Unknown`], so a registry the platform cannot
/// see never blocks a deploy.
pub async fn check_image_tag(
    registry: &str,
    username: &str,
    password: &str,
    repository: &str,
    tag: &str,
) -> ImageTag {
    let Ok(base) = registry_api_base(registry) else {
        return ImageTag::Unknown;
    };
    match probe_tag(&base, username, password, repository, tag).await {
        Ok(found) => found,
        Err(_) => ImageTag::Unknown,
    }
}

async fn probe_tag(
    base: &str,
    username: &str,
    password: &str,
    repository: &str,
    tag: &str,
) -> Result<ImageTag, reqwest::Error> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()?;
    let manifest = format!("{base}/v2/{repository}/manifests/{tag}");

    let response = client.get(format!("{base}/v2/")).send().await?;
    let challenge = if response.status().is_success() {
        None
    } else if response.status() == reqwest::StatusCode::UNAUTHORIZED {
        match response
            .headers()
            .get(WWW_AUTHENTICATE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
        {
            Some(challenge) => Some(challenge),
            None => return Ok(ImageTag::Unknown),
        }
    } else {
        return Ok(ImageTag::Unknown);
    };

    let request = match challenge {
        // An open registry: no credential needed.
        None => client.head(&manifest),
        Some(challenge) if challenge.to_ascii_lowercase().starts_with("bearer") => {
            let Some(realm) = challenge_param(&challenge, "realm") else {
                return Ok(ImageTag::Unknown);
            };
            let Ok(mut token_url) = reqwest::Url::parse(&realm) else {
                return Ok(ImageTag::Unknown);
            };
            {
                let mut query = token_url.query_pairs_mut();
                if let Some(service) = challenge_param(&challenge, "service") {
                    query.append_pair("service", &service);
                }
                query.append_pair("scope", &format!("repository:{repository}:pull"));
            }
            let response = client
                .get(token_url)
                .basic_auth(username, Some(password))
                .send()
                .await?;
            if !response.status().is_success() {
                return Ok(ImageTag::Unknown);
            }
            let body: serde_json::Value = match response.json().await {
                Ok(body) => body,
                Err(_) => return Ok(ImageTag::Unknown),
            };
            let Some(token) = body
                .get("token")
                .or_else(|| body.get("access_token"))
                .and_then(|token| token.as_str())
            else {
                return Ok(ImageTag::Unknown);
            };
            client.head(&manifest).bearer_auth(token)
        }
        Some(challenge) if challenge.to_ascii_lowercase().starts_with("basic") => {
            client.head(&manifest).basic_auth(username, Some(password))
        }
        Some(_) => return Ok(ImageTag::Unknown),
    };

    let response = request
        .header(reqwest::header::ACCEPT, MANIFEST_ACCEPT)
        .send()
        .await?;
    Ok(match response.status() {
        status if status.is_success() => ImageTag::Present,
        // Docker Hub answers 401 for a repository the credential cannot
        // see, including one never pushed: the pull would fail the same way.
        reqwest::StatusCode::NOT_FOUND
        | reqwest::StatusCode::UNAUTHORIZED
        | reqwest::StatusCode::FORBIDDEN => ImageTag::Missing,
        _ => ImageTag::Unknown,
    })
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
