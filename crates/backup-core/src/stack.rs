//! Whole-stack backup layout: which single-source backups make up a backup
//! of one stack, and which parts are left out and why.
//!
//! Pure data in, pure data out: the caller reads the stack (the agent's apps
//! and containers) and passes it in; every item is an ordinary
//! [`crate::BackupSpec`] source, so it is dumped and restored by the existing
//! plans.
//!
//! Rules (PLAN-backups, decisions of 2027-01-01):
//! - a database service is backed up by a logical dump; its volumes are left
//!   out (a copy of a live database's files is not consistent);
//! - every other named volume is a `volume` item;
//! - the project directory is one `project_files` item (no `.env` files);
//! - an image is an item only when asked for: images from a registry are
//!   pulled again on deploy;
//! - a bind mount inside the project directory is covered by the project
//!   files; one outside it is left out;
//! - any item can be excluded by its id.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::{validate_target, DumpSource};

/// One service of the stack, as the agent reports it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackService {
    /// Compose service name.
    pub name: String,
    /// Running container name, when there is one.
    pub container: Option<String>,
    /// Image reference.
    pub image: String,
    /// Volume sources as compose writes them: a named volume key
    /// (`pgdata`), or a bind-mount host path (`./data`, `/srv/x`).
    pub volumes: Vec<String>,
}

/// The stack to lay out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackInput {
    /// Compose project name: docker names a named volume
    /// `<project>_<key>` unless compose pins `name:`.
    pub compose_project: Option<String>,
    /// Absolute project directory on the server.
    pub project_dir: Option<String>,
    pub services: Vec<StackService>,
    /// Images to save (only on the server, not in a registry).
    pub images: Vec<String>,
    /// Item ids to leave out.
    pub exclude: Vec<String>,
}

/// One single-source backup of the stack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackItem {
    /// Stable id: `db:<service>`, `volume:<name>`, `files`, `image:<ref>`.
    pub id: String,
    pub source: DumpSource,
    pub target: String,
    /// The service the item belongs to, when it belongs to one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
}

/// A part of the stack that is not backed up, with the reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedItem {
    pub id: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackLayout {
    pub items: Vec<StackItem>,
    pub skipped: Vec<SkippedItem>,
}

/// The database engine an image runs, by the last path component of its
/// repository (`library/postgres:16`, `pgvector/pgvector:0.8.0-pg16`).
pub fn database_engine(image: &str) -> Option<DumpSource> {
    let without_digest = image.split('@').next().unwrap_or(image);
    let repository = match without_digest.rsplit_once(':') {
        // A `:` after the last `/` is a tag; one before it is a registry port.
        Some((repo, tag)) if !tag.contains('/') => repo,
        _ => without_digest,
    };
    let name = repository.rsplit('/').next().unwrap_or(repository);
    // Exact names only: a prefix match would take `postgres-exporter` or
    // `mysqld-exporter` for a database.
    match name.to_ascii_lowercase().as_str() {
        "postgres" | "pgvector" | "postgis" | "timescaledb" | "timescaledb-ha" => {
            Some(DumpSource::Postgres)
        }
        "mysql" | "mysql-server" | "mariadb" | "percona" | "percona-server" => {
            Some(DumpSource::Mysql)
        }
        "mongo" | "mongodb" | "mongodb-community-server" => Some(DumpSource::Mongo),
        _ => None,
    }
}

fn is_bind_mount(source: &str) -> bool {
    source.starts_with('/') || source.starts_with('.') || source.starts_with('~')
}

/// Docker's name for a compose named volume.
fn volume_name(compose_project: Option<&str>, key: &str) -> String {
    match compose_project {
        Some(project) if !project.is_empty() && !key.starts_with(&format!("{project}_")) => {
            format!("{project}_{key}")
        }
        _ => key.to_string(),
    }
}

fn is_under(dir: &str, path: &str) -> bool {
    let dir = dir.trim_end_matches('/');
    path == dir || path.starts_with(&format!("{dir}/"))
}

/// Lay a stack out into single-source backups.
pub fn plan_stack(input: &StackInput) -> StackLayout {
    let exclude: BTreeSet<&str> = input.exclude.iter().map(String::as_str).collect();
    let mut layout = StackLayout::default();
    let mut seen: BTreeSet<String> = BTreeSet::new();

    let mut push = |layout: &mut StackLayout, item: StackItem| {
        if !seen.insert(item.id.clone()) {
            return;
        }
        if exclude.contains(item.id.as_str()) {
            layout.skipped.push(SkippedItem {
                id: item.id,
                reason: "excluded".to_string(),
            });
        } else if let Err(reason) = validate_target(item.source, &item.target) {
            layout.skipped.push(SkippedItem {
                id: item.id,
                reason: format!("invalid target: {reason}"),
            });
        } else {
            layout.items.push(item);
        }
    };

    for service in &input.services {
        let engine = database_engine(&service.image);
        if let Some(source) = engine {
            let id = format!("db:{}", service.name);
            match &service.container {
                Some(container) => push(
                    &mut layout,
                    StackItem {
                        id,
                        source,
                        target: container.clone(),
                        service: Some(service.name.clone()),
                    },
                ),
                None => layout.skipped.push(SkippedItem {
                    id,
                    reason: "database container is not running".to_string(),
                }),
            }
        }

        for volume in &service.volumes {
            if is_bind_mount(volume) {
                let covered = volume.starts_with('.')
                    || input
                        .project_dir
                        .as_deref()
                        .is_some_and(|dir| is_under(dir, volume));
                if !covered {
                    layout.skipped.push(SkippedItem {
                        id: format!("bind:{volume}"),
                        reason: "bind mount outside the project directory".to_string(),
                    });
                }
                continue;
            }
            let name = volume_name(input.compose_project.as_deref(), volume);
            let id = format!("volume:{name}");
            if engine.is_some() {
                layout.skipped.push(SkippedItem {
                    id,
                    reason: format!("database files: covered by the db:{} dump", service.name),
                });
                continue;
            }
            push(
                &mut layout,
                StackItem {
                    id,
                    source: DumpSource::Volume,
                    target: name,
                    service: Some(service.name.clone()),
                },
            );
        }
    }

    match &input.project_dir {
        Some(dir) => push(
            &mut layout,
            StackItem {
                id: "files".to_string(),
                source: DumpSource::ProjectFiles,
                target: dir.clone(),
                service: None,
            },
        ),
        None => layout.skipped.push(SkippedItem {
            id: "files".to_string(),
            reason: "project directory unknown".to_string(),
        }),
    }

    for image in &input.images {
        push(
            &mut layout,
            StackItem {
                id: format!("image:{image}"),
                source: DumpSource::Image,
                target: image.clone(),
                service: None,
            },
        );
    }

    layout
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service(name: &str, image: &str, volumes: &[&str]) -> StackService {
        StackService {
            name: name.to_string(),
            container: Some(format!("project-{name}-1")),
            image: image.to_string(),
            volumes: volumes.iter().map(|v| v.to_string()).collect(),
        }
    }

    /// The stackpilot stack as the agent reported it on 2027-01-01.
    fn stackpilot() -> StackInput {
        StackInput {
            compose_project: Some("project".to_string()),
            project_dir: Some("/home/trydirect/project".to_string()),
            services: vec![
                service("app", "trydirect/stackpilot:latest", &["stackpilot_data"]),
                service(
                    "stackpilot-db",
                    "pgvector/pgvector:0.8.0-pg16",
                    &["stackpilot_pgdata"],
                ),
                service("stackpilot-redis", "redis:7-alpine", &[]),
                service(
                    "stackpilot-ollama",
                    "ollama/ollama:latest",
                    &["stackpilot_ollama"],
                ),
                service(
                    "stackpilot-n8n",
                    "n8nio/n8n:latest",
                    &["stackpilot_n8n_data"],
                ),
            ],
            images: Vec::new(),
            exclude: Vec::new(),
        }
    }

    fn ids(items: &[StackItem]) -> Vec<&str> {
        items.iter().map(|i| i.id.as_str()).collect()
    }

    #[test]
    fn test_database_engine_by_image() {
        assert_eq!(
            database_engine("postgres:16-alpine"),
            Some(DumpSource::Postgres)
        );
        assert_eq!(
            database_engine("pgvector/pgvector:0.8.0-pg16"),
            Some(DumpSource::Postgres)
        );
        assert_eq!(
            database_engine("postgis/postgis:16-3.4"),
            Some(DumpSource::Postgres)
        );
        assert_eq!(database_engine("mysql:8.4"), Some(DumpSource::Mysql));
        assert_eq!(database_engine("mariadb:11"), Some(DumpSource::Mysql));
        assert_eq!(database_engine("mongo:7"), Some(DumpSource::Mongo));
        assert_eq!(
            database_engine("registry.example:5000/ops/postgres@sha256:ab"),
            Some(DumpSource::Postgres)
        );
        assert_eq!(database_engine("redis:7-alpine"), None);
        assert_eq!(database_engine("trydirect/stackpilot:latest"), None);
        assert_eq!(database_engine("postgres-exporter:1"), None);
        assert_eq!(database_engine("prom/mysqld-exporter"), None);
        assert_eq!(
            database_engine("mysql/mysql-server:8.0"),
            Some(DumpSource::Mysql)
        );
        assert_eq!(database_engine("prom/postgres_exporter"), None);
    }

    #[test]
    fn test_stackpilot_layout() {
        let layout = plan_stack(&stackpilot());
        assert_eq!(
            ids(&layout.items),
            vec![
                "volume:project_stackpilot_data",
                "db:stackpilot-db",
                "volume:project_stackpilot_ollama",
                "volume:project_stackpilot_n8n_data",
                "files",
            ]
        );
        let db = &layout.items[1];
        assert_eq!(db.source, DumpSource::Postgres);
        assert_eq!(db.target, "project-stackpilot-db-1");
        assert_eq!(
            layout.skipped,
            vec![SkippedItem {
                id: "volume:project_stackpilot_pgdata".to_string(),
                reason: "database files: covered by the db:stackpilot-db dump".to_string(),
            }]
        );
        assert_eq!(layout.items[4].source, DumpSource::ProjectFiles);
        assert_eq!(layout.items[4].target, "/home/trydirect/project");
    }

    #[test]
    fn test_excluded_items_and_explicit_images() {
        let mut input = stackpilot();
        input.exclude = vec!["volume:project_stackpilot_ollama".to_string()];
        input.images = vec!["shop/api:local".to_string()];
        let layout = plan_stack(&input);
        assert!(!ids(&layout.items).contains(&"volume:project_stackpilot_ollama"));
        assert!(layout.skipped.contains(&SkippedItem {
            id: "volume:project_stackpilot_ollama".to_string(),
            reason: "excluded".to_string(),
        }));
        let image = layout.items.last().unwrap();
        assert_eq!(image.id, "image:shop/api:local");
        assert_eq!(image.source, DumpSource::Image);
    }

    #[test]
    fn test_bind_mounts_and_a_stopped_database() {
        let input = StackInput {
            compose_project: Some("shop".to_string()),
            project_dir: Some("/home/trydirect/project".to_string()),
            services: vec![
                service(
                    "web",
                    "nginx:alpine",
                    &[
                        "./nginx",
                        "/home/trydirect/project/static",
                        "/srv/media",
                        "shop_cache",
                    ],
                ),
                StackService {
                    name: "db".to_string(),
                    container: None,
                    image: "mysql:8.4".to_string(),
                    volumes: vec!["dbdata".to_string()],
                },
            ],
            images: Vec::new(),
            exclude: Vec::new(),
        };
        let layout = plan_stack(&input);
        // `shop_cache` already carries the project prefix.
        assert_eq!(ids(&layout.items), vec!["volume:shop_cache", "files"]);
        let skipped: Vec<(&str, &str)> = layout
            .skipped
            .iter()
            .map(|s| (s.id.as_str(), s.reason.as_str()))
            .collect();
        assert_eq!(
            skipped,
            vec![
                (
                    "bind:/srv/media",
                    "bind mount outside the project directory"
                ),
                ("db:db", "database container is not running"),
                (
                    "volume:shop_dbdata",
                    "database files: covered by the db:db dump"
                ),
            ]
        );
    }

    #[test]
    fn test_unknown_project_dir_and_invalid_targets_are_reported() {
        let input = StackInput {
            compose_project: None,
            project_dir: None,
            services: vec![service("app", "shop/api:1", &["data"])],
            images: vec!["bad image".to_string()],
            exclude: Vec::new(),
        };
        let layout = plan_stack(&input);
        assert_eq!(ids(&layout.items), vec!["volume:data"]);
        assert!(layout.skipped.iter().any(|s| s.id == "files"));
        assert!(layout
            .skipped
            .iter()
            .any(|s| s.id == "image:bad image" && s.reason.starts_with("invalid target")));
    }

    #[test]
    fn test_the_same_volume_of_two_services_is_one_item() {
        let input = StackInput {
            compose_project: Some("p".to_string()),
            project_dir: None,
            services: vec![
                service("a", "shop/a:1", &["shared"]),
                service("b", "shop/b:1", &["shared"]),
            ],
            images: Vec::new(),
            exclude: Vec::new(),
        };
        let layout = plan_stack(&input);
        assert_eq!(ids(&layout.items), vec!["volume:p_shared"]);
    }
}
