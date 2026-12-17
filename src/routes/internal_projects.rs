//! Internal project endpoints other services call to link a repository to a
//! project: look the project up by `project_git_url`, creating an empty one
//! when the caller asks for it.
//!
//! Casbin admits the endpoint for `group_anonymous` (the caller carries no
//! user token); `require_internal_key` is the authorisation.
//!
//! Ownership contract: only projects the caller's `user_id` OWNS
//! (`project.user_id = $1`) are matched or created; `project_member` rows
//! are never considered.

use actix_web::{post, web, HttpRequest, HttpResponse, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;

use crate::db;
use crate::forms::project::{Custom, ProjectForm};
use crate::helpers::internal_key::require_internal_key;
use crate::models;

#[derive(Debug, Deserialize)]
pub struct ByGitRepoBody {
    pub user_id: Option<String>,
    pub repo: Option<String>,
    #[serde(default)]
    pub create_if_missing: bool,
    pub check_project_id: Option<i32>,
}

/// The 200 body. `checked_exists` is serialised only when the caller sent
/// `check_project_id`: absent means "nothing was checked" and must not look
/// like "checked and missing".
#[derive(Debug, Serialize)]
struct EnsureResponse {
    project_id: Option<i32>,
    created: bool,
    candidates: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    checked_exists: Option<bool>,
}

/// `POST /api/internal/projects/by-git-repo`: the project of the user that
/// tracks the repository, created empty on request so a repo connection
/// always has a link target.
///
/// Response (200):
/// - `project_id`: the single matching project (or the new empty one);
///   `null` when nothing matched or the match is ambiguous.
/// - `created`: `true` only when this call created the project.
/// - `candidates`: the user-owned matched projects as `{"id", "name"}` -
///   0, 1 or several; never anything else from the row.
/// - `checked_exists`: only when `check_project_id` was sent: `true` only
///   when that project exists and belongs to `user_id`; a foreign or
///   missing id answers `false`, leaking nothing. Absent otherwise
///   ("nothing was checked"), so `false` always means "checked and
///   missing".
///
/// Several matches are ambiguous: `project_id` stays `null`, `created`
/// stays `false`, and no project is ever created in that case. 400 with
/// `{"error": ...}` when `user_id` is missing or `repo` does not parse as a
/// GitHub `owner/repo`.
#[post("/by-git-repo")]
pub async fn by_git_repo(
    req: HttpRequest,
    body: web::Json<ByGitRepoBody>,
    pool: web::Data<PgPool>,
) -> Result<HttpResponse> {
    // Authorisation first: this must stay the FIRST statement, before any
    // validation, database read, advisory lock or transaction. Nothing but
    // the JSON body extraction happens before it.
    require_internal_key(&req)?;
    let Some(user_id) = body
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    else {
        return Ok(HttpResponse::BadRequest().json(json!({ "error": "user_id is required" })));
    };
    let Some(repo_raw) = body
        .repo
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    else {
        return Ok(HttpResponse::BadRequest().json(json!({ "error": "repo is required" })));
    };
    let Some(repo) = parse_repo_query(repo_raw) else {
        return Ok(HttpResponse::BadRequest().json(json!({
            "error": "repo must be a GitHub owner/repo",
        })));
    };

    // Match and create run in ONE transaction under an advisory lock keyed
    // by user_id + repository: a duplicate project would never be ambiguous
    // again and would break auto-linking for that user and repository for
    // good, so a create/create race must be impossible. The lock is taken
    // first and released when the transaction ends.
    let mut tx = match pool.begin().await {
        Ok(tx) => tx,
        Err(err) => return Ok(db_error(&err.to_string())),
    };
    if let Err(err) = db::project::lock_project_ensure(&mut *tx, user_id, &repo).await {
        return Ok(db_error(&err));
    }
    // Owned projects only: project_member rows are not link targets.
    let rows = match db::project::fetch_git_urls_by_user(&mut *tx, user_id).await {
        Ok(rows) => rows,
        Err(err) => return Ok(db_error(&err)),
    };
    let mut matched: Vec<db::project::ProjectGitRow> = rows
        .into_iter()
        .filter(|row| parse_github_repo(row.git_url.as_deref()).as_deref() == Some(repo.as_str()))
        .collect();
    matched.sort_unstable_by_key(|row| row.id);
    let candidates: Vec<Value> = matched
        .iter()
        .map(|row| json!({ "id": row.id, "name": row.name }))
        .collect();

    let (project_id, created) = match matched.len() {
        1 => (Some(matched[0].id), false),
        0 if body.create_if_missing => {
            let project = empty_project(user_id, repo_raw, &repo);
            match db::project::insert_on(&mut *tx, project).await {
                Ok(project) => (Some(project.id), true),
                Err(err) => return Ok(db_error(&err)),
            }
        }
        // Nothing matched and nothing to create, or several matches:
        // ambiguous, and the ambiguity never creates.
        _ => (None, false),
    };
    let checked_exists = match body.check_project_id {
        Some(id) => Some(
            match db::project::exists_for_user(&mut *tx, id, user_id).await {
                Ok(exists) => exists,
                Err(err) => return Ok(db_error(&err)),
            },
        ),
        None => None,
    };
    if let Err(err) = tx.commit().await {
        return Ok(db_error(&err.to_string()));
    }
    Ok(HttpResponse::Ok().json(EnsureResponse {
        project_id,
        created,
        candidates,
        checked_exists,
    }))
}

fn db_error(err: &str) -> HttpResponse {
    HttpResponse::InternalServerError().json(json!({ "error": err }))
}

/// An empty project for the repository: just enough form metadata for the
/// builder to hydrate from, no apps.
fn empty_project(user_id: &str, repo_raw: &str, repo_slug: &str) -> models::Project {
    let display = repo_display(repo_raw, repo_slug);
    let git_url = format!("https://github.com/{display}");
    let name: String = display
        .rsplit('/')
        .next()
        .unwrap_or(display.as_str())
        .chars()
        .take(50)
        .collect();
    let code = stack_code_slug(&name);

    // The same re-serialised form the project creation route stores.
    let form = ProjectForm {
        custom: Custom {
            web: Vec::new(),
            custom_stack_code: code.clone(),
            project_git_url: Some(git_url.clone()),
            project_name: Some(name.clone()),
            ..Custom::default()
        },
    };
    let metadata = serde_json::to_value(&form).unwrap_or_else(|_| json!({}));
    // The minimal payload the builder hydrates from (it reads
    // request_json.custom).
    let request_json = json!({
        "custom": {
            "project_name": name.clone(),
            "custom_stack_code": code,
            "project_git_url": git_url,
            "web": [],
            "service": [],
            "feature": [],
            "servers_count": 1,
        }
    });
    models::Project::new(user_id.to_string(), name, metadata, request_json)
}

/// The repository as it is stored on a created project: the caller's
/// `owner/repo` as given; a URL-shaped value falls back to its normalised
/// slug.
fn repo_display(repo_raw: &str, repo_slug: &str) -> String {
    if parse_github_repo(Some(repo_raw)).is_some() {
        repo_slug.to_string()
    } else {
        repo_raw.trim().trim_end_matches('/').to_string()
    }
}

/// The project code for a repository name: a lowercase `[a-z0-9-]` slug. The
/// form requires at least 3 characters, so a shorter slug is prefixed.
fn stack_code_slug(name: &str) -> String {
    let mut slug = String::with_capacity(name.len());
    for c in name.to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' {
            slug.push(c);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    if slug.len() < 3 {
        format!("prj-{slug}")
    } else {
        slug.to_string()
    }
}

/// Parse a project's stored "Git repository" value into a normalised
/// `owner/repo` slug, lowercased. Mirrors the front-end parser for the same
/// field; keep both sides in sync.
///
/// Accepted shapes (the host is case-insensitive; an optional `www.` prefix,
/// an optional `.git` suffix and a trailing slash are tolerated):
///   `https://github.com/<owner>/<repo>[.git][/]`, `http://...`
///   `git@github.com:<owner>/<repo>[.git][/]`
///
/// Anything else - other hosts, a URL without a repository, extra path
/// segments after the repo, a query string or fragment, a bare `owner/repo`
/// with no scheme, an email address, an empty or missing value - parses to
/// `None`.
fn parse_github_repo(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }

    let (owner, repo) = if let Some(rest) = strip_prefix_ascii_ci(trimmed, "git@github.com:") {
        // scp-like syntax: owner and repo, one optional trailing slash.
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        let (owner, repo) = rest.split_once('/')?;
        if owner.is_empty()
            || repo.is_empty()
            || owner.contains(':')
            || owner.chars().any(char::is_whitespace)
            || repo.contains('/')
            || repo.chars().any(char::is_whitespace)
        {
            return None;
        }
        (owner, repo)
    } else {
        let rest = strip_prefix_ascii_ci(trimmed, "https://")
            .or_else(|| strip_prefix_ascii_ci(trimmed, "http://"))?;
        // A query string or fragment never matches.
        if rest.contains('?') || rest.contains('#') {
            return None;
        }
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i + 1..]),
            None => (rest, ""),
        };
        // As in URL parsing, the host excludes userinfo and port.
        let host = authority.rsplit('@').next().unwrap_or(authority);
        let host = host.split(':').next().unwrap_or(host);
        if !host.eq_ignore_ascii_case("github.com") && !host.eq_ignore_ascii_case("www.github.com")
        {
            return None;
        }
        // Trailing slashes are stripped and empty segments dropped, so the
        // path must be exactly owner/repo.
        let mut segments = path.split('/').filter(|s| !s.is_empty());
        match (segments.next(), segments.next(), segments.next()) {
            (Some(owner), Some(repo), None) => (owner, repo),
            _ => return None,
        }
    };

    let repo = match strip_suffix_ascii_ci(repo, ".git") {
        Some(stripped) if stripped.is_empty() => return None,
        Some(stripped) => stripped,
        None => repo,
    };
    if owner.is_empty() {
        return None;
    }
    Some(format!("{owner}/{repo}").to_lowercase())
}

/// Normalise the `repo` body parameter. The caller sends `owner/repo`; any
/// accepted URL shape is tolerated too. Anything else is rejected.
fn parse_repo_query(value: &str) -> Option<String> {
    parse_github_repo(Some(value)).or_else(|| {
        let trimmed = value.trim();
        let trimmed = trimmed.strip_suffix('/').unwrap_or(trimmed);
        if trimmed.is_empty()
            || trimmed
                .chars()
                .any(|c| c.is_whitespace() || matches!(c, '?' | '#' | '@' | ':'))
        {
            return None;
        }
        let (owner, repo) = trimmed.split_once('/')?;
        if owner.is_empty() || repo.is_empty() || repo.contains('/') {
            return None;
        }
        let repo = match strip_suffix_ascii_ci(repo, ".git") {
            Some(stripped) if stripped.is_empty() => return None,
            Some(stripped) => stripped,
            None => repo,
        };
        Some(format!("{owner}/{repo}").to_lowercase())
    })
}

/// `s` without `prefix`, compared ASCII case-insensitively.
fn strip_prefix_ascii_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

/// `s` without `suffix`, compared ASCII case-insensitively. `None` when the
/// suffix is not there.
fn strip_suffix_ascii_ci<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let start = s.len().checked_sub(suffix.len())?;
    let tail = s.get(start..)?;
    if tail.eq_ignore_ascii_case(suffix) {
        Some(&s[..start])
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLUG: &str = "acme/example-co";

    #[test]
    fn parses_every_accepted_git_form_to_the_same_slug() {
        for value in [
            "https://github.com/acme/example-co",
            "https://github.com/acme/example-co.git",
            "https://github.com/acme/example-co/",
            "https://github.com/acme/example-co.git/",
            "http://www.github.com/acme/example-co",
            "https://www.github.com/acme/example-co",
            "https://WWW.GitHub.COM/acme/example-co",
            "  https://github.com/acme/example-co  ",
            "git@github.com:acme/example-co.git",
            "git@github.com:acme/example-co",
            "git@github.com:acme/example-co.git/",
            "GIT@GITHUB.COM:acme/example-co",
            // comparison is case-insensitive: the slug is lowercased
            "https://github.com/Acme/Example-Co",
        ] {
            assert_eq!(
                parse_github_repo(Some(value)),
                Some(SLUG.to_string()),
                "{value}"
            );
        }
    }

    #[test]
    fn rejects_everything_that_is_not_a_github_repository_url() {
        for (value, why) in [
            ("https://gitlab.com/acme/example-co", "gitlab"),
            ("https://bitbucket.org/acme/example-co", "another host"),
            ("https://github.com/acme", "a URL without a repository"),
            ("https://github.com/", "a URL without a repository"),
            (
                "https://github.com/acme/example-co/tree/main",
                "extra path segments",
            ),
            (
                "https://github.com/acme/example-co?tab=readme",
                "a query string",
            ),
            ("https://github.com/acme/example-co#readme", "a fragment"),
            ("github.com/acme/example-co", "no scheme"),
            ("acme/example-co", "a bare owner/repo"),
            ("info@example.com", "an email address"),
            ("", "an empty value"),
            ("   ", "blank"),
        ] {
            assert_eq!(parse_github_repo(Some(value)), None, "{why}: {value}");
        }
        assert_eq!(parse_github_repo(None), None, "NULL");
    }

    #[test]
    fn normalises_the_repo_body_parameter() {
        assert_eq!(parse_repo_query("Acme/example-co"), Some(SLUG.to_string()));
        assert_eq!(
            parse_repo_query("acme/example-co.git"),
            Some(SLUG.to_string())
        );
        assert_eq!(
            parse_repo_query("https://github.com/Acme/Example-Co.git/"),
            Some(SLUG.to_string())
        );
        for (value, why) in [
            ("https://gitlab.com/acme/example-co", "gitlab"),
            ("github.com/acme/example-co", "no scheme"),
            ("info@example.com", "an email address"),
            ("", "an empty value"),
            ("example-co", "no owner"),
            ("a/b/c", "extra segments"),
        ] {
            assert_eq!(parse_repo_query(value), None, "{why}: {value}");
        }
    }

    #[test]
    fn stack_codes_are_short_slugs_of_the_repository_name() {
        assert_eq!(stack_code_slug("example-co"), "example-co");
        assert_eq!(stack_code_slug("Widgets.Pro"), "widgets-pro");
        assert_eq!(stack_code_slug("my_repo"), "my-repo");
        assert_eq!(stack_code_slug("ab"), "prj-ab");
        assert_eq!(stack_code_slug("x"), "prj-x");
        assert_eq!(stack_code_slug("___"), "prj-");
    }

    #[test]
    fn an_empty_project_carries_the_repository_and_the_builder_payload() {
        let project = empty_project("alice", "Acme/example-co", SLUG);
        assert_eq!(project.user_id, "alice");
        assert_eq!(project.name, "example-co");
        assert_eq!(
            project.metadata["custom"]["project_git_url"],
            "https://github.com/Acme/example-co"
        );
        assert_eq!(
            project.metadata["custom"]["custom_stack_code"],
            "example-co"
        );
        assert_eq!(project.metadata["custom"]["project_name"], "example-co");
        assert_eq!(project.request_json["custom"]["project_name"], "example-co");
        assert_eq!(
            project.request_json["custom"]["project_git_url"],
            "https://github.com/Acme/example-co"
        );
        assert_eq!(project.request_json["custom"]["web"], json!([]));
        assert_eq!(project.request_json["custom"]["service"], json!([]));
        assert_eq!(project.request_json["custom"]["feature"], json!([]));
        assert_eq!(project.request_json["custom"]["servers_count"], 1);
    }

    #[test]
    fn an_empty_project_name_is_truncated_to_fifty_characters() {
        let long = "r".repeat(60);
        let project = empty_project("alice", &format!("acme/{long}"), &format!("acme/{long}"));
        assert_eq!(project.name.len(), 50);
    }
}
