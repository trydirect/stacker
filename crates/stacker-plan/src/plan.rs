//! The generation plan: turn a [`Detection`] into the artifacts that run the
//! app - a Dockerfile, a `.dockerignore` and a minimal `stacker.yml`.
//! Deterministic by construction (the same input always produces the same
//! plan), so generated files diff cleanly and builds cache well.
//!
//! Only providers that are implemented produce a plan. Every other kind
//! returns `None` and is left to the caller's fallback (`stacker init`
//! templates or the AI repair loop) - a node Dockerfile for a Python repo is
//! worse than no plan at all.

use crate::detect::{Confidence, Detection, Kind, PackageManager};

/// Everything needed to build and run the project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildPlan {
    pub detection: Detection,
    /// Dockerfile (multi-stage for SPA builds).
    pub dockerfile: String,
    /// Entries the build context must not carry (`.git` above all: a static
    /// image would otherwise serve the repository history). Callers merge it
    /// into an existing `.dockerignore`, never overwrite one.
    pub dockerignore: String,
    /// Minimal stacker.yml pointing at that Dockerfile.
    pub stackeryml: String,
}

/// `.dockerignore` entries every generated build needs.
pub const DOCKERIGNORE: &str = ".git\n.stacker\nnode_modules\n";

/// Plan the project. `name` becomes the stack name in stacker.yml.
/// Returns `None` when detection is `Unknown` or the kind has no provider yet.
pub fn plan(name: &str, detection: &Detection) -> Option<BuildPlan> {
    if detection.confidence == Confidence::Unknown {
        return None;
    }
    let (dockerfile, port) = match detection.kind {
        Kind::Node => node_dockerfile(detection),
        Kind::Static => (static_dockerfile(), 80),
        // No provider yet - do not emit a wrong-language Dockerfile.
        Kind::Python | Kind::Go | Kind::Rust | Kind::Php | Kind::Unknown => return None,
    };

    Some(BuildPlan {
        detection: detection.clone(),
        dockerfile,
        dockerignore: DOCKERIGNORE.to_string(),
        stackeryml: stackeryml(name, port),
    })
}

/// Node: SPA output served by nginx, or a server app. Returns the Dockerfile
/// and the port the container listens on (the same number goes into
/// `EXPOSE` and `stacker.yml`).
fn node_dockerfile(d: &Detection) -> (String, u16) {
    let tag = node_image_tag(d.runtime_version.as_deref());
    let pm = d.package_manager.unwrap_or(PackageManager::Npm);
    let build = if d.has_build_script {
        format!("RUN {}\n", run_script(pm, "build"))
    } else {
        String::new()
    };
    let deps = format!(
        "FROM node:{tag}-alpine{stage}\n\
         WORKDIR /app\n\
         {setup}\
         COPY {manifests} ./\n\
         RUN {install}\n\
         COPY . .\n\
         {build}",
        stage = if d.static_out.is_some() {
            " AS build"
        } else {
            ""
        },
        setup = pm_setup(pm),
        manifests = manifest_sources(pm),
        install = install_cmd(pm),
    );

    if let Some(out) = &d.static_out {
        let dockerfile = format!(
            "{deps}\n\
             FROM nginx:alpine\n\
             COPY --from=build /app/{out} /usr/share/nginx/html\n\
             RUN printf 'server {{\\n\
             \x20 listen 80;\\n\
             \x20 root /usr/share/nginx/html;\\n\
             \x20 location / {{ try_files $uri $uri/ /index.html; }}\\n\
             }}\\n' > /etc/nginx/conf.d/default.conf\n\
             EXPOSE 80\n"
        );
        return (dockerfile, 80);
    }

    let port = d.port.unwrap_or(3000);
    let start = d
        .start_command
        .clone()
        .unwrap_or_else(|| run_script(pm, "start"));
    let dockerfile = format!(
        "{deps}\
         ENV HOST=0.0.0.0\n\
         ENV PORT={port}\n\
         EXPOSE {port}\n\
         CMD [\"sh\", \"-c\", \"{start}\"]\n",
        start = json_escape(&start),
    );
    (dockerfile, port)
}

/// A plain static site: the repository root served by nginx. `.git` stays out
/// through [`DOCKERIGNORE`].
fn static_dockerfile() -> String {
    "FROM nginx:alpine\n\
     COPY . /usr/share/nginx/html\n\
     EXPOSE 80\n"
        .to_string()
}

/// The `node:<tag>-alpine` tag for a version pin from engines/.nvmrc.
/// Pins like `20.x`, `^20.1`, `~20`, `v20.11.0` and `20 || 22` resolve to the
/// major (`20`); open ranges (`>=18`), `lts/*`, `node`, and anything without a
/// number fall back to `lts` - there is no `node:20.x-alpine` image.
pub fn node_image_tag(pin: Option<&str>) -> String {
    let Some(pin) = pin.map(str::trim) else {
        return "lts".to_string();
    };
    if pin.starts_with('>') || pin.starts_with("lts") || pin == "node" || pin == "*" {
        return "lts".to_string();
    }
    let major: String = pin
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if major.is_empty() {
        "lts".to_string()
    } else {
        major
    }
}

/// Install the package manager itself. `node:*-alpine` ships only npm (no
/// yarn, pnpm, bun or corepack in current LTS images), so anything else is
/// installed explicitly.
fn pm_setup(pm: PackageManager) -> &'static str {
    match pm {
        PackageManager::Npm => "",
        // corepack honours the `packageManager` field (yarn berry, pinned pnpm).
        PackageManager::Yarn | PackageManager::Pnpm => {
            "RUN npm install -g corepack@latest && corepack enable\n"
        }
        PackageManager::Bun => "RUN npm install -g bun\n",
        PackageManager::Pip | PackageManager::Uv => "",
    }
}

/// `COPY` sources for the dependency layer. Lock files are globbed so a repo
/// without one still builds (a literal missing source fails the build).
fn manifest_sources(pm: PackageManager) -> &'static str {
    match pm {
        PackageManager::Npm => "package*.json",
        PackageManager::Yarn => "package.json yarn.loc[k] .yarnrc.ym[l]",
        PackageManager::Pnpm => "package.json pnpm-lock.yam[l]",
        PackageManager::Bun => "package.json bun.lock*",
        PackageManager::Pip | PackageManager::Uv => "requirements.tx[t]",
    }
}

fn install_cmd(pm: PackageManager) -> &'static str {
    match pm {
        // `npm ci` needs a lock file; `install` works with and without one.
        PackageManager::Npm => "npm install",
        PackageManager::Yarn => "yarn install",
        PackageManager::Pnpm => "pnpm install",
        PackageManager::Bun => "bun install",
        PackageManager::Pip | PackageManager::Uv => "pip install -r requirements.txt",
    }
}

fn run_script(pm: PackageManager, script: &str) -> String {
    match pm {
        PackageManager::Npm | PackageManager::Pip | PackageManager::Uv => {
            format!("npm run {script}")
        }
        PackageManager::Yarn => format!("yarn run {script}"),
        PackageManager::Pnpm => format!("pnpm run {script}"),
        PackageManager::Bun => format!("bun run {script}"),
    }
}

fn stackeryml(name: &str, port: u16) -> String {
    format!(
        "name: \"{name}\"\n\
         app:\n\
         \x20 type: custom\n\
         \x20 dockerfile: Dockerfile\n\
         \x20 ports:\n\
         \x20   - \"{port}\"\n",
        name = json_escape(name),
    )
}

/// Escape for a double-quoted JSON / YAML string.
fn json_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detect::{detect, MemSource};

    fn vite_plan() -> BuildPlan {
        let fs = MemSource::new(&[
            (
                "package.json",
                r#"{"scripts":{"build":"vite build"},"devDependencies":{"vite":"^5"}}"#,
            ),
            ("vite.config.ts", ""),
        ]);
        plan("stacker-video-engine", &detect(&fs)).expect("planned")
    }

    fn plan_of(files: &[(&str, &str)]) -> Option<BuildPlan> {
        plan("app", &detect(&MemSource::new(files)))
    }

    #[test]
    fn vite_builds_static_and_serves_via_nginx() {
        let p = vite_plan();
        assert!(p.dockerfile.contains("RUN npm run build"));
        assert!(p.dockerfile.contains("nginx:alpine"));
        assert!(p.dockerfile.contains("/app/dist"));
        assert!(p.dockerfile.contains("try_files"), "SPA fallback needed");
        assert!(!p.dockerfile.contains("CMD [\"sh\""), "no node at runtime");
    }

    #[test]
    fn server_dockerfile_pins_port_and_start_command() {
        let p = plan_of(&[
            (
                "package.json",
                r#"{"dependencies":{"express":"^4"},"scripts":{"start":"node server.js"}}"#,
            ),
            ("server.js", "app.listen(8080)"),
        ])
        .expect("planned");
        assert!(p.dockerfile.contains("EXPOSE 8080"));
        assert!(p.dockerfile.contains("ENV PORT=8080"));
        assert!(p.dockerfile.contains("node server.js"));
        assert!(p.stackeryml.contains("\"8080\""));
    }

    #[test]
    fn lock_files_are_globbed_so_a_lockless_repo_builds() {
        // A literal `yarn.lock` / `pnpm-lock.yaml` source fails `docker build`
        // when the file is absent (verified: `"/yarn.lock": not found`).
        for (pm_marker, needle) in [
            (r#""packageManager":"pnpm@9.0.0""#, "pnpm-lock.yam[l]"),
            (r#""packageManager":"yarn@4.1.0""#, "yarn.loc[k]"),
        ] {
            let pkg = format!(r#"{{{pm_marker},"scripts":{{"start":"node index.js"}}}}"#);
            let p = plan_of(&[("package.json", &pkg), ("index.js", "")]).expect("planned");
            assert!(p.dockerfile.contains(needle), "{}", p.dockerfile);
            assert!(!p.dockerfile.contains("yarn.lock "), "{}", p.dockerfile);
            assert!(
                !p.dockerfile.contains("pnpm-lock.yaml "),
                "{}",
                p.dockerfile
            );
        }
        let npm = plan_of(&[
            ("package.json", r#"{"scripts":{"start":"node index.js"}}"#),
            ("index.js", ""),
        ])
        .unwrap();
        assert!(npm.dockerfile.contains("COPY package*.json ./"));
        assert!(npm.dockerfile.contains("RUN npm install\n"));
    }

    #[test]
    fn non_npm_managers_are_installed_first() {
        let pnpm = plan_of(&[
            ("package.json", r#"{"scripts":{"start":"node index.js"}}"#),
            ("pnpm-lock.yaml", ""),
            ("index.js", ""),
        ])
        .unwrap();
        assert!(pnpm.dockerfile.contains("corepack enable"));
        let bun = plan_of(&[
            ("package.json", r#"{"scripts":{"start":"node index.js"}}"#),
            ("bun.lock", ""),
            ("index.js", ""),
        ])
        .unwrap();
        assert!(bun.dockerfile.contains("npm install -g bun"));
        assert!(bun.dockerfile.contains("RUN bun install"));
    }

    #[test]
    fn build_runs_only_when_scripted_and_never_swallows_errors() {
        let with = vite_plan();
        assert!(!with.dockerfile.contains("|| true"));
        let without = plan_of(&[
            ("package.json", r#"{"scripts":{"start":"node index.js"}}"#),
            ("index.js", ""),
        ])
        .unwrap();
        assert!(!without.dockerfile.contains("run build"));
    }

    #[test]
    fn node_version_pins_map_to_real_image_tags() {
        for (pin, tag) in [
            ("20.x", "20"),
            ("^20.1.0", "20"),
            ("~18", "18"),
            ("v22.11.0", "22"),
            ("20 || 22", "20"),
            (">=18", "lts"),
            ("lts/*", "lts"),
            ("lts/iron", "lts"),
            ("node", "lts"),
            ("", "lts"),
        ] {
            assert_eq!(node_image_tag(Some(pin)), tag, "pin {pin:?}");
        }
        assert_eq!(node_image_tag(None), "lts");
    }

    #[test]
    fn engines_pin_becomes_the_base_image() {
        let p = plan_of(&[
            (
                "package.json",
                r#"{"engines":{"node":"20.x"},"scripts":{"start":"node index.js"}}"#,
            ),
            ("index.js", ""),
        ])
        .unwrap();
        assert!(
            p.dockerfile.starts_with("FROM node:20-alpine\n"),
            "{}",
            p.dockerfile
        );
    }

    #[test]
    fn start_command_is_json_escaped() {
        let p = plan_of(&[(
            "package.json",
            r#"{"main":"src/a b.js","dependencies":{"express":"^4"}}"#,
        )])
        .unwrap();
        assert!(p
            .dockerfile
            .contains(r#"CMD ["sh", "-c", "node src/a b.js"]"#));
        assert_eq!(json_escape(r#"say "hi" \ bye"#), r#"say \"hi\" \\ bye"#);
    }

    #[test]
    fn other_languages_get_no_node_dockerfile() {
        assert_eq!(plan_of(&[("requirements.txt", "flask")]), None);
        assert_eq!(plan_of(&[("go.mod", "module x")]), None);
        assert_eq!(plan_of(&[("Cargo.toml", "")]), None);
        assert_eq!(plan_of(&[("composer.json", "{}")]), None);
    }

    #[test]
    fn static_site_is_served_by_nginx_without_git() {
        let p = plan_of(&[("index.html", "<h1>hi</h1>")]).unwrap();
        assert!(p.dockerfile.starts_with("FROM nginx:alpine\n"));
        assert!(!p.dockerfile.contains("npm"));
        assert!(p.dockerignore.lines().any(|l| l == ".git"));
        assert!(p.stackeryml.contains("\"80\""));
    }

    #[test]
    fn plan_is_deterministic() {
        assert_eq!(vite_plan(), vite_plan());
    }

    #[test]
    fn unknown_projects_are_left_to_ai() {
        assert_eq!(plan_of(&[("README.md", "x")]), None);
    }

    #[test]
    fn stackeryml_quotes_the_name_and_points_at_the_dockerfile() {
        let p = vite_plan();
        assert!(p.stackeryml.contains("dockerfile: Dockerfile"));
        assert!(p.stackeryml.contains("name: \"stacker-video-engine\""));
        let numeric = plan("1234", &detect(&MemSource::new(&[("index.html", "")]))).unwrap();
        assert!(numeric.stackeryml.starts_with("name: \"1234\"\n"));
    }

    /// Real `docker build` of generated plans (needs Docker + network):
    /// `cargo test -p stacker-plan -- --ignored`. Text assertions above cannot
    /// catch a Dockerfile that does not build - this does.
    #[test]
    #[ignore]
    fn generated_dockerfiles_build_with_docker() {
        let server = r#"require("http").createServer((q,s)=>s.end("ok")).listen(3000)"#;
        let start = r#""scripts":{"start":"node index.js"}"#;
        let cases: Vec<(&str, Vec<(&str, String)>)> = vec![
            (
                "npm-no-lock",
                vec![
                    ("package.json", format!(r#"{{"name":"t",{start}}}"#)),
                    ("index.js", server.into()),
                ],
            ),
            (
                "pnpm-field-no-lock",
                vec![
                    (
                        "package.json",
                        format!(r#"{{"name":"t","packageManager":"pnpm@9.15.0",{start}}}"#),
                    ),
                    ("index.js", server.into()),
                ],
            ),
            (
                "yarn-empty-lock",
                vec![
                    ("package.json", format!(r#"{{"name":"t",{start}}}"#)),
                    ("yarn.lock", String::new()),
                    ("index.js", server.into()),
                ],
            ),
            (
                "bun-no-lock",
                vec![
                    (
                        "package.json",
                        format!(r#"{{"name":"t","packageManager":"bun@1.1.0",{start}}}"#),
                    ),
                    ("index.js", server.into()),
                ],
            ),
            (
                "engines-20x",
                vec![
                    (
                        "package.json",
                        format!(r#"{{"name":"t","engines":{{"node":"20.x"}},{start}}}"#),
                    ),
                    ("index.js", server.into()),
                ],
            ),
            ("static", vec![("index.html", "<h1>hi</h1>".into())]),
        ];
        for (name, files) in &cases {
            let dir = std::env::temp_dir()
                .join(format!("stacker-plan-build-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            for (path, body) in files {
                std::fs::write(dir.join(path), body).unwrap();
            }
            let p = plan(name, &detect(&crate::detect::FsSource::new(&dir)))
                .unwrap_or_else(|| panic!("{name}: no plan"));
            std::fs::write(dir.join("Dockerfile"), &p.dockerfile).unwrap();
            std::fs::write(dir.join(".dockerignore"), &p.dockerignore).unwrap();
            let out = std::process::Command::new("docker")
                .args(["build", "-q", "."])
                .current_dir(&dir)
                .output()
                .expect("docker is installed");
            let _ = std::fs::remove_dir_all(&dir);
            assert!(
                out.status.success(),
                "{name}: docker build failed\n{}\n--- Dockerfile\n{}",
                String::from_utf8_lossy(&out.stderr),
                p.dockerfile
            );
        }
    }
}
