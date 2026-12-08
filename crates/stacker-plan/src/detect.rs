//! Project detection: what kind of app this is, how it runs, and why we think
//! so. Pure logic over a [`FileSource`] - no network, no DB - so it compiles
//! and tests standalone (the `stacker-plan` crate is a library by design).
//!
//! Priority chains follow Railpack's proven ordering (docs 2026-12-08):
//! explicit markers first, then idiomatic files, then defaults.

use std::collections::HashMap;

/// Files of a project. `MemSource` powers tests; `FsSource` reads a directory.
pub trait FileSource {
    fn exists(&self, path: &str) -> bool;
    /// File contents as a string (UTF-8 lossy is fine for detection).
    fn read(&self, path: &str) -> Option<String>;
}

/// A real project directory (paths relative to its root).
pub struct FsSource {
    root: std::path::PathBuf,
}

impl FsSource {
    pub fn new(root: impl Into<std::path::PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

impl FileSource for FsSource {
    fn exists(&self, path: &str) -> bool {
        self.root.join(path).exists()
    }
    fn read(&self, path: &str) -> Option<String> {
        std::fs::read(self.root.join(path))
            .ok()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    }
}

/// In-memory project, for tests.
#[derive(Default)]
pub struct MemSource {
    files: HashMap<String, String>,
}

impl MemSource {
    pub fn new(files: &[(&str, &str)]) -> Self {
        Self {
            files: files
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }
}

impl FileSource for MemSource {
    fn exists(&self, path: &str) -> bool {
        self.files.contains_key(path)
    }
    fn read(&self, path: &str) -> Option<String> {
        self.files.get(path).cloned()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Node,
    Python,
    Go,
    Rust,
    Php,
    Static,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Framework {
    /// Vite (SPA or dev server): `vite.config.*` or `vite build` in scripts.
    Vite,
    /// Next.js: `next` in dependencies.
    Next,
    /// Create React App: `react-scripts` in dependencies.
    ReactScripts,
    /// Angular: `angular.json`.
    Angular,
    /// Astro: `astro.config.*`.
    Astro,
    /// Express server: `express` in dependencies.
    Express,
    /// Fastify server.
    Fastify,
    /// NestJS server.
    Nest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageManager {
    Npm,
    Yarn,
    Pnpm,
    Bun,
    Pip,
    Uv,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confidence {
    /// Strong markers agree - generate without asking.
    Confident,
    /// Something was detected but key facts are missing - consider AI review.
    Uncertain,
    /// Nothing recognized - the AI fallback owns this case.
    Unknown,
}

/// The detection result: every fact carries the evidence that produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Detection {
    pub kind: Kind,
    pub framework: Option<Framework>,
    pub package_manager: Option<PackageManager>,
    /// Runtime version pin found for the language (e.g. node "20").
    pub runtime_version: Option<String>,
    /// Port the app listens on inside the container.
    pub port: Option<u16>,
    /// Start command for a server app (not used for SPA/static).
    pub start_command: Option<String>,
    /// Static output directory when this is an SPA build (vite: `dist`).
    pub static_out: Option<String>,
    /// `scripts.build` exists in package.json - the plan runs it, and a failing
    /// build fails the image (never `|| true`).
    pub has_build_script: bool,
    pub confidence: Confidence,
    /// Why each decision was made - goes into the PR comment and AI context.
    pub evidence: Vec<String>,
}

/// Detect what this project is. Pure over `fs`.
pub fn detect(fs: &dyn FileSource) -> Detection {
    let mut evidence = Vec::new();

    if fs.exists("package.json") {
        return detect_node(fs, &mut evidence);
    }
    if fs.exists("requirements.txt") || fs.exists("pyproject.toml") {
        evidence.push("requirements.txt/pyproject.toml present".into());
        return Detection {
            kind: Kind::Python,
            package_manager: if fs.exists("uv.lock") {
                Some(PackageManager::Uv)
            } else {
                Some(PackageManager::Pip)
            },
            runtime_version: fs.read(".python-version").map(|v| v.trim().to_string()),
            port: Some(8000),
            confidence: Confidence::Uncertain,
            ..empty(evidence)
        };
    }
    if fs.exists("go.mod") {
        evidence.push("go.mod present".into());
        return Detection {
            kind: Kind::Go,
            runtime_version: None,
            port: Some(8080),
            confidence: Confidence::Confident,
            ..empty(evidence)
        };
    }
    if fs.exists("Cargo.toml") {
        evidence.push("Cargo.toml present".into());
        return Detection {
            kind: Kind::Rust,
            port: Some(8080),
            confidence: Confidence::Confident,
            ..empty(evidence)
        };
    }
    if fs.exists("composer.json") {
        evidence.push("composer.json present".into());
        return Detection {
            kind: Kind::Php,
            port: Some(9000),
            confidence: Confidence::Confident,
            ..empty(evidence)
        };
    }
    if fs.exists("index.html") {
        evidence.push("index.html present".into());
        return Detection {
            kind: Kind::Static,
            port: Some(80),
            static_out: Some(".".into()),
            confidence: Confidence::Confident,
            ..empty(evidence)
        };
    }
    evidence.push("no known project markers".into());
    Detection {
        kind: Kind::Unknown,
        confidence: Confidence::Unknown,
        ..empty(evidence)
    }
}

fn empty(evidence: Vec<String>) -> Detection {
    Detection {
        kind: Kind::Unknown,
        framework: None,
        package_manager: None,
        runtime_version: None,
        port: None,
        start_command: None,
        static_out: None,
        has_build_script: false,
        confidence: Confidence::Unknown,
        evidence,
    }
}

fn detect_node(fs: &dyn FileSource, evidence: &mut Vec<String>) -> Detection {
    evidence.push("package.json present".into());
    let pkg = fs.read("package.json").unwrap_or_default();
    let deps = |name: &str| pkg.contains(&format!("\"{name}\""));

    // Package manager: packageManager field -> lock files -> npm.
    // (Railpack's chain; lock files cover the field-less repos.)
    let package_manager = if pkg.contains("\"packageManager\":\"pnpm")
        || pkg.contains("\"packageManager\": \"pnpm")
        || fs.exists("pnpm-lock.yaml")
    {
        evidence.push("pnpm (lock file/packageManager field)".into());
        Some(PackageManager::Pnpm)
    } else if pkg.contains("\"packageManager\":\"bun")
        || pkg.contains("\"packageManager\": \"bun")
        || fs.exists("bun.lockb")
        || fs.exists("bun.lock")
    {
        evidence.push("bun (lock file/packageManager field)".into());
        Some(PackageManager::Bun)
    } else if pkg.contains("\"packageManager\":\"yarn")
        || pkg.contains("\"packageManager\": \"yarn")
        || fs.exists("yarn.lock")
        || fs.exists(".yarnrc.yml")
    {
        evidence.push("yarn (lock file/packageManager field)".into());
        Some(PackageManager::Yarn)
    } else {
        evidence.push("npm (default)".into());
        Some(PackageManager::Npm)
    };

    // Runtime version: engines.node -> .nvmrc -> .node-version -> lts.
    let runtime_version = extract_json_string(&pkg, "node")
        .or_else(|| fs.read(".nvmrc").map(|v| v.trim().to_string()))
        .or_else(|| fs.read(".node-version").map(|v| v.trim().to_string()));
    if runtime_version.is_some() {
        evidence.push("node version pinned by engines/.nvmrc/.node-version".into());
    }

    // Framework: explicit config files win, then dependency names.
    let framework = if fs.exists("vite.config.js")
        || fs.exists("vite.config.ts")
        || fs.exists("vite.config.mjs")
        || pkg.contains("vite build")
    {
        evidence.push("vite (config file or 'vite build' script)".into());
        Some(Framework::Vite)
    } else if fs.exists("next.config.js")
        || fs.exists("next.config.mjs")
        || fs.exists("next.config.ts")
        || deps("next")
    {
        evidence.push("next (config file or dependency)".into());
        Some(Framework::Next)
    } else if deps("react-scripts") {
        evidence.push("react-scripts dependency".into());
        Some(Framework::ReactScripts)
    } else if fs.exists("angular.json") {
        evidence.push("angular.json present".into());
        Some(Framework::Angular)
    } else if fs.exists("astro.config.js") || fs.exists("astro.config.mjs") {
        evidence.push("astro config present".into());
        Some(Framework::Astro)
    } else if deps("@nestjs/core") {
        evidence.push("@nestjs/core dependency".into());
        Some(Framework::Nest)
    } else if deps("fastify") {
        evidence.push("fastify dependency".into());
        Some(Framework::Fastify)
    } else if deps("express") {
        evidence.push("express dependency".into());
        Some(Framework::Express)
    } else {
        None
    };

    // SPA/static builds: build once, serve the output - no node at runtime
    // (Railpack's SPA-first lesson: faster, smaller, fewer moving parts).
    let (static_out, port, start_command, confidence) = match framework {
        Some(Framework::Vite) => {
            evidence.push("SPA: build + static serve of dist".into());
            (
                Some("dist".to_string()),
                Some(80),
                None,
                Confidence::Confident,
            )
        }
        Some(Framework::ReactScripts) => {
            evidence.push("SPA: build + static serve of build/".into());
            (
                Some("build".to_string()),
                Some(80),
                None,
                Confidence::Confident,
            )
        }
        Some(Framework::Angular) | Some(Framework::Astro) => {
            evidence.push("SPA: build + static serve of dist/".into());
            (
                Some("dist".to_string()),
                Some(80),
                None,
                Confidence::Uncertain,
            )
        }
        Some(Framework::Next) => {
            // Export-mode Next is static too, but that needs config parsing;
            // stay a server unless proven otherwise.
            let start = script(&pkg, "start").unwrap_or_else(|| "npm start".into());
            evidence.push(format!("server: start command `{start}`"));
            (None, Some(3000), Some(start), Confidence::Confident)
        }
        Some(Framework::Express) | Some(Framework::Fastify) | Some(Framework::Nest) | None => {
            // Start chain: scripts.start -> main -> index.js (Railpack's order).
            let start = script(&pkg, "start")
                .or_else(|| extract_json_string(&pkg, "main").map(|m| format!("node {m}")))
                .or(if fs.exists("index.js") || fs.exists("index.ts") {
                    Some("node index.js".into())
                } else {
                    None
                });
            // Port: explicit .listen(<port>) scan beats the framework default.
            let port = scan_listen_port(fs).or(Some(3000));
            match start {
                Some(start) => {
                    evidence.push(format!("server: start command `{start}`"));
                    (None, port, Some(start), Confidence::Confident)
                }
                None => {
                    evidence.push("no start script, main or index.js".into());
                    (None, port, None, Confidence::Unknown)
                }
            }
        }
    };

    Detection {
        kind: Kind::Node,
        framework,
        package_manager,
        runtime_version,
        port,
        start_command,
        static_out,
        has_build_script: script(&pkg, "build").is_some(),
        confidence,
        evidence: evidence.clone(),
    }
}

/// `"start": "..."` from the scripts block of package.json (string search -
/// deliberately dependency-free; the file is small and markers are unique).
fn script(pkg: &str, name: &str) -> Option<String> {
    let key = format!("\"{name}\":");
    let at = pkg.find(&key)?;
    let rest = &pkg[at + key.len()..];
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    let value = rest[..end].trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// A string field of package.json (top level or in engines): `"key": "value"`.
fn extract_json_string(pkg: &str, key: &str) -> Option<String> {
    script(pkg, key)
}

/// Grep-level port discovery: the first `.listen(1234)` in common entry files.
/// A hint, not a proof - `evidence` says so.
fn scan_listen_port(fs: &dyn FileSource) -> Option<u16> {
    for candidate in [
        "index.js",
        "server.js",
        "app.js",
        "src/index.js",
        "src/server.js",
    ] {
        let Some(content) = fs.read(candidate) else {
            continue;
        };
        if let Some(at) = content.find(".listen(") {
            let rest = &content[at + ".listen(".len()..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(port) = digits.parse::<u16>() {
                return Some(port);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vite_spa_is_detected_as_static_build() {
        let fs = MemSource::new(&[
            (
                "package.json",
                r#"{"scripts":{"build":"vite build","dev":"vite"},"devDependencies":{"vite":"^5.0.0"}}"#,
            ),
            ("vite.config.ts", "export default {}"),
        ]);
        let d = detect(&fs);
        assert_eq!(d.kind, Kind::Node);
        assert_eq!(d.framework, Some(Framework::Vite));
        assert_eq!(d.static_out.as_deref(), Some("dist"));
        assert_eq!(
            d.port,
            Some(80),
            "SPA serves statically, no node at runtime"
        );
        assert_eq!(d.confidence, Confidence::Confident);
    }

    #[test]
    fn express_server_gets_port_from_listen() {
        let fs = MemSource::new(&[
            (
                "package.json",
                r#"{"dependencies":{"express":"^4"},"scripts":{"start":"node server.js"}}"#,
            ),
            (
                "server.js",
                "const app = require('express')();\napp.listen(8080);",
            ),
        ]);
        let d = detect(&fs);
        assert_eq!(d.framework, Some(Framework::Express));
        assert_eq!(d.port, Some(8080), ".listen(8080) beats the default");
        assert_eq!(d.start_command.as_deref(), Some("node server.js"));
        assert_eq!(d.confidence, Confidence::Confident);
    }

    #[test]
    fn start_script_chain_falls_back_to_main_then_index() {
        let main_only = MemSource::new(&[("package.json", r#"{"main":"dist/cli.js"}"#)]);
        let d = detect(&main_only);
        assert_eq!(d.start_command.as_deref(), Some("node dist/cli.js"));

        let index_only = MemSource::new(&[("package.json", "{}"), ("index.js", "")]);
        let d = detect(&index_only);
        assert_eq!(d.start_command.as_deref(), Some("node index.js"));
    }

    #[test]
    fn package_manager_and_version_follow_the_priority_chains() {
        let fs = MemSource::new(&[
            (
                "package.json",
                r#"{"engines":{"node":"20.x"},"packageManager":"pnpm@9.0.0"}"#,
            ),
            ("pnpm-lock.yaml", ""),
            (".nvmrc", "18\n"),
        ]);
        let d = detect(&fs);
        assert_eq!(d.package_manager, Some(PackageManager::Pnpm));
        assert_eq!(
            d.runtime_version.as_deref(),
            Some("20.x"),
            "engines.node outranks .nvmrc"
        );
    }

    #[test]
    fn unknown_projects_are_unknown_not_guessed() {
        let d = detect(&MemSource::new(&[("README.md", "hello")]));
        assert_eq!(d.kind, Kind::Unknown);
        assert_eq!(d.confidence, Confidence::Unknown);
        assert!(d.evidence.iter().any(|e| e.contains("no known")));
    }

    #[test]
    fn every_fact_carries_evidence() {
        let fs = MemSource::new(&[("package.json", r#"{"dependencies":{"next":"15"}}"#)]);
        let d = detect(&fs);
        assert!(
            d.evidence.iter().any(|e| e.contains("next")),
            "evidence: {:?}",
            d.evidence
        );
    }
}
