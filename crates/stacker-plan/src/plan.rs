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

/// `.dockerignore` entries every generated build needs. `.venv`/`venv` matter
/// for python: a local virtualenv copied over the image's own would silently
/// replace the installed dependencies.
pub const DOCKERIGNORE: &str = ".git\n.stacker\nnode_modules\n.venv\nvenv\n__pycache__\n";

/// Plan the project. `name` becomes the stack name in stacker.yml.
/// Returns `None` when detection is `Unknown` or the kind has no provider yet.
pub fn plan(name: &str, detection: &Detection) -> Option<BuildPlan> {
    if detection.confidence == Confidence::Unknown {
        return None;
    }
    let (dockerfile, port) = match detection.kind {
        Kind::Node => node_dockerfile(detection),
        Kind::Python => python_dockerfile(detection),
        Kind::Static => (static_dockerfile(), 80),
        // No provider yet - do not emit a wrong-language Dockerfile.
        Kind::Go | Kind::Rust | Kind::Php | Kind::Unknown => return None,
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
    // node_modules/.bin on the PATH: `scripts.start` is executed verbatim in a
    // plain `sh`, where npm's implicit PATH does not exist - `next start` and
    // friends died with "next: not found" in the corpus (railway-nextjs-basic,
    // ixartz-next-js-blog-boilerplate). npm scripts resolve bare binaries
    // exactly through this directory.
    let dockerfile = format!(
        "{deps}\
         ENV HOST=0.0.0.0\n\
         ENV PORT={port}\n\
         ENV PATH=/app/node_modules/.bin:$PATH\n\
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

/// Python: a slim image, dependencies installed by the detected package
/// manager, and a server bound to `0.0.0.0:$PORT` explicitly. The explicit
/// bind is required for uvicorn (verified 2026-12-10 in a container of the
/// generated plan: `uvicorn main:app` without `--host` listens on 127.0.0.1
/// and the published port cannot reach it, curl exit 56) and belt-and-braces
/// for gunicorn (gunicorn 27 binds `0.0.0.0:$PORT` when the image's `PORT`
/// is set - `gunicorn --print-config`, `env -u PORT` flips it to 127.0.0.1 -
/// but the plan must not rely on one version's env behavior).
/// `PORT` lives in the image env, so a `Procfile` command referencing `$PORT`
/// works unchanged. Returns the Dockerfile and the port to publish.
fn python_dockerfile(d: &Detection) -> (String, u16) {
    let tag = python_image_tag(d.runtime_version.as_deref());
    let pm = d.package_manager.unwrap_or(PackageManager::Pip);
    let port = d.port.unwrap_or(8000);
    let start = d
        .start_command
        .clone()
        .unwrap_or_else(|| "python main.py".to_string());

    // Dependencies install into /opt/venv in the builder stage; the runtime
    // stage copies just the venv. The compiler, the libpq headers and git are
    // build-time-only (F4 follow-up to the #438 review: they must not stay in
    // the image the app runs from). `--no-root`/`--no-install-project` keep
    // the install to dependencies - the app code is COPY-ed, not packaged.
    //
    // No optional-glob `COPY` may match nothing: BuildKit skips an empty
    // match, the classic builder (`DOCKER_BUILDKIT=0`, still the fallback of
    // some compose setups) fails the build with "COPY failed: no source files
    // were specified" (verified 2026-12-14, docker 29.9.3). A multi-source
    // `COPY` is fine there as long as one source matches (verified the same
    // day), so each line below carries the file detection guarantees -
    // `uv.lock`/`poetry.lock` pick the manager, `has_requirements` is
    // `requirements.txt` - and anything optional is decided here.
    let (dep_layers, install) = match pm {
        PackageManager::Poetry => (
            "COPY poetry.loc[k] pyproject.tom[l] ./\n".to_string(),
            "pip install --no-cache-dir poetry && poetry install --no-root --no-interaction",
        ),
        PackageManager::Uv => (
            "COPY uv.loc[k] pyproject.tom[l] ./\n".to_string(),
            "pip install --no-cache-dir uv && uv sync --no-dev --no-install-project",
        ),
        _ if d.has_requirements => {
            // The `requirements/` directory a chained `requirements.txt`
            // includes (`-r requirements/heroku.txt` - flasky, `-r
            // requirements/prod.txt` - datadog) lands as ./requirements/
            // (Docker copies a directory's *contents*, so the target is
            // named). Only when detection saw it - see
            // `Detection::has_requirements_dir`.
            let mut layers = "COPY requirements.tx[t] pyproject.tom[l] setup.p[y] ./\n".to_string();
            if d.has_requirements_dir {
                layers.push_str("COPY requirements/ requirements/\n");
            }
            (layers, "pip install --no-cache-dir -r requirements.txt")
        }
        // `pip install .` builds the project - the source must precede it.
        _ => ("COPY . .\n".to_string(), "pip install --no-cache-dir ."),
    };

    // The slim image ships no compiler, no libc headers and no git, and some
    // pins only exist as sdists or git dependencies: `psycopg2` never ships
    // wheels at all (corpus: railway-django, psycopg2==2.9.9),
    // `psycopg2-binary`/`multidict` fall back to their sdist where no wheel
    // matches, and sagetendo-mal-stremio-addon pins `mal-py @ git+https://…`
    // (verified: `Git executable not found`). Bare `gcc` is not enough -
    // `Python.h` then dies on `stdlib.h: No such file or directory` (verified:
    // libc6-dev is what slim lacks). The CFLAGS downgrade the warnings GCC 14
    // turned into errors: old pinned C sources (microblog's multidict 6.0.x)
    // do not compile under `-Werror=incompatible-pointer-types` otherwise. The
    // cost is a bigger preview image, which the corpus says is the right
    // trade (verified 2026-12-11).
    let toolchain = "RUN apt-get update && apt-get install -y --no-install-recommends build-essential libpq-dev git && rm -rf /var/lib/apt/lists/*\n\
                     ENV CFLAGS=\"-Wno-error=incompatible-pointer-types -Wno-error=int-conversion -Wno-error=implicit-function-declaration\"\n";

    // The server our start command names is installed unconditionally: user
    // manifests list the framework (flask), rarely the server (gunicorn).
    // gunicorn <21 imports `pkg_resources` and cannot start without it
    // (corpus: railway-flask, gunicorn==20.0.4), but setuptools 81+ dropped
    // pkg_resources (verified: setuptools 84 has none, 80.10.2 does). The pin
    // is a last resort, not a global constraint: it enters the image only
    // when the freshly installed gunicorn actually imports pkg_resources (F4
    // follow-up to the #438 review) - a project needing modern setuptools is
    // left alone.
    let server_install = if start.contains("gunicorn") {
        "RUN pip install --no-cache-dir gunicorn && { python -c \"import gunicorn.util\" 2>/dev/null || pip install --no-cache-dir \"setuptools<81\"; }\n"
    } else if start.contains("uvicorn") {
        "RUN pip install --no-cache-dir uvicorn\n"
    } else {
        ""
    };

    let dockerfile = format!(
        "FROM python:{tag}-slim AS build\n\
         WORKDIR /app\n\
         ENV VIRTUAL_ENV=/opt/venv\n\
         ENV UV_PROJECT_ENVIRONMENT=/opt/venv\n\
         ENV POETRY_VIRTUALENVS_CREATE=false\n\
         ENV PATH=/opt/venv/bin:$PATH\n\
         {toolchain}\
         RUN python -m venv /opt/venv\n\
         {dep_layers}\
         RUN {install}\n\
         {server_install}\
         \n\
         FROM python:{tag}-slim\n\
         WORKDIR /app\n\
         {runtime_libs}\
         COPY --from=build /opt/venv /opt/venv\n\
         ENV VIRTUAL_ENV=/opt/venv\n\
         ENV PATH=/opt/venv/bin:$PATH\n\
         COPY . .\n\
         ENV PYTHONUNBUFFERED=1\n\
         ENV PORT={port}\n\
         EXPOSE {port}\n\
         CMD [\"sh\", \"-c\", \"{start}\"]\n",
        // A module built in the builder may link a shared library the slim
        // runtime lacks - psycopg2 links libpq.so.5 (microblog builds
        // psycopg2-binary from its sdist). The -dev headers stay behind.
        runtime_libs = "RUN apt-get update && apt-get install -y --no-install-recommends libpq5 && rm -rf /var/lib/apt/lists/*\n",
        start = json_escape(&start),
    );
    (dockerfile, port)
}

/// The `python:<tag>-slim` tag for a pin from .python-version/runtime.txt.
/// Patch pins collapse to the minor (`3.12.1` -> `3.12`), so the image picks
/// up patch releases of the same minor. The default is a *pinned* mature
/// minor, not the floating `3` (which floats to 3.15 today): common pins lose
/// their wheels on a newest python and fall back to sdists (verified on the
/// corpus: `psycopg2-binary 2.9.9` downloads its sdist there). Raise the
/// default deliberately.
pub fn python_image_tag(pin: Option<&str>) -> String {
    const DEFAULT: &str = "3.12";
    let Some(pin) = pin.map(str::trim).filter(|pin| !pin.is_empty()) else {
        return DEFAULT.to_string();
    };
    let Some(at) = pin.find(|c: char| c.is_ascii_digit()) else {
        return DEFAULT.to_string();
    };
    let mut groups = pin[at..]
        .split('.')
        .map(|part| {
            part.chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
        })
        .filter(|part| !part.is_empty());
    let Some(major) = groups.next() else {
        return DEFAULT.to_string();
    };
    match groups.next() {
        Some(minor) => format!("{major}.{minor}"),
        None => major,
    }
}

/// The `node:<tag>-alpine` tag for a version pin from engines/.nvmrc.
/// Pins like `20.x`, `^20.1`, `~20`, `v20.11.0` and `20 || 22` resolve to the
/// major (`20`) - there is no `node:20.x-alpine` image. Open ranges (`>=18`),
/// `lts/*`, `node`, and anything without a number fall back to the *pinned*
/// default below, not to the floating `lts` (verified 2026-12-11 on the
/// corpus): `node:lts-alpine` is the newest LTS (26 today) and engine-pinned
/// projects then refuse to install - render-vue-hello-world died at
/// `yarn install` with `The engine "node" is incompatible ... Expected
/// "8 || ... || 25". Got "26.14.0"`. Raise the default deliberately, the way
/// the python default is raised.
pub fn node_image_tag(pin: Option<&str>) -> String {
    const DEFAULT: &str = "22";
    let Some(pin) = pin.map(str::trim).filter(|pin| !pin.is_empty()) else {
        return DEFAULT.to_string();
    };
    if pin.starts_with('>') || pin.starts_with("lts") || pin == "node" || pin == "*" {
        return DEFAULT.to_string();
    }
    let major: String = pin
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if major.is_empty() {
        DEFAULT.to_string()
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
        PackageManager::Pip | PackageManager::Poetry | PackageManager::Uv => "",
    }
}

/// `COPY` sources for the dependency layer. Lock files are globbed so a repo
/// without one still builds (a literal missing source fails the build). Every
/// line also names `package.json`, which node detection requires (`detect`
/// enters `detect_node` only when it exists), so the `COPY` always has a
/// match - the classic builder (`DOCKER_BUILDKIT=0`) fails one that matches
/// nothing, BuildKit does not.
fn manifest_sources(pm: PackageManager) -> &'static str {
    match pm {
        PackageManager::Npm => "package*.json",
        PackageManager::Yarn => "package.json yarn.loc[k] .yarnrc.ym[l]",
        PackageManager::Pnpm => "package.json pnpm-lock.yam[l]",
        PackageManager::Bun => "package.json bun.lock*",
        // Unreachable: node detection yields only npm/yarn/pnpm/bun. Kept
        // literal, not an optional glob.
        PackageManager::Pip | PackageManager::Poetry | PackageManager::Uv => "package.json",
    }
}

fn install_cmd(pm: PackageManager) -> &'static str {
    match pm {
        // `npm ci` needs a lock file; `install` works with and without one.
        PackageManager::Npm => "npm install",
        PackageManager::Yarn => "yarn install",
        PackageManager::Pnpm => "pnpm install",
        PackageManager::Bun => "bun install",
        PackageManager::Pip | PackageManager::Poetry | PackageManager::Uv => {
            "pip install -r requirements.txt"
        }
    }
}

fn run_script(pm: PackageManager, script: &str) -> String {
    match pm {
        PackageManager::Npm | PackageManager::Pip | PackageManager::Poetry | PackageManager::Uv => {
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
            (">=18", "22"),
            ("lts/*", "22"),
            ("lts/iron", "22"),
            ("node", "22"),
            ("", "22"),
        ] {
            assert_eq!(node_image_tag(Some(pin)), tag, "pin {pin:?}");
        }
        assert_eq!(
            node_image_tag(None),
            "22",
            "the default is a pinned mature LTS"
        );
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
        // Pipfile-only has no install rule (no pipenv support) - no plan.
        assert_eq!(plan_of(&[("Pipfile", "[packages]\nflask = \"*\"\n")]), None);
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
        let flask = || {
            plan_of(&[
                ("requirements.txt", "flask\n"),
                ("app.py", "from flask import Flask\napp = Flask(__name__)\n"),
            ])
            .unwrap()
        };
        assert_eq!(flask(), flask());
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

    #[test]
    fn python_dockerfile_installs_and_binds_the_server() {
        let p = plan_of(&[
            ("requirements.txt", "flask\n"),
            ("app.py", "from flask import Flask\napp = Flask(__name__)\n"),
        ])
        .expect("planned");
        assert!(
            p.dockerfile.starts_with("FROM python:3.12-slim AS build\n"),
            "{}",
            p.dockerfile
        );
        assert!(p
            .dockerfile
            .contains("RUN pip install --no-cache-dir -r requirements.txt"));
        // The slim image has no compiler/libc headers - sdists must still
        // build (corpus: psycopg2 2.9.9 is source-only; bare gcc died on
        // `stdlib.h: No such file`) - and no git for git+ dependencies
        // (sagetendo: `Git executable not found`) - in the builder only.
        assert!(
            p.dockerfile.contains("build-essential libpq-dev git"),
            "{}",
            p.dockerfile
        );
        assert!(
            p.dockerfile
                .contains("COPY --from=build /opt/venv /opt/venv"),
            "{}",
            p.dockerfile
        );
        // gunicorn is not in the fixture's requirements on purpose: the plan
        // must make its own start command work. `setuptools<81` is a last
        // resort - it enters the image only when the installed gunicorn
        // actually imports `pkg_resources` (removed in setuptools 81).
        assert!(
            p.dockerfile.contains(
                "RUN pip install --no-cache-dir gunicorn && { python -c \"import gunicorn.util\" 2>/dev/null || pip install --no-cache-dir \"setuptools<81\"; }"
            ),
            "{}",
            p.dockerfile
        );
        assert!(p
            .dockerfile
            .contains("gunicorn app:app --bind 0.0.0.0:${PORT}"));
        assert!(p.dockerfile.contains("ENV PORT=8000"));
        assert!(p.dockerfile.contains("EXPOSE 8000"));
        assert!(p.dockerfile.contains("ENV PYTHONUNBUFFERED=1"));
        assert!(p.stackeryml.contains("\"8000\""));
    }

    #[test]
    fn the_toolchain_stays_in_the_builder() {
        // The compiler/headers/git are build-time-only (F4 follow-up to the
        // #438 review): the runtime stage carries the venv, libpq5 (a module
        // built against libpq links it) and the code - nothing else.
        let p = plan_of(&[
            ("requirements.txt", "flask\n"),
            ("app.py", "from flask import Flask\napp = Flask(__name__)\n"),
        ])
        .expect("planned");
        let runtime = p
            .dockerfile
            .split("FROM python:")
            .nth(2)
            .expect("two stages");
        assert!(!runtime.contains("build-essential"), "{}", runtime);
        assert!(!runtime.contains("libpq-dev"), "{}", runtime);
        assert!(!runtime.contains("gcc"), "{}", runtime);
        assert!(runtime.contains("libpq5"), "{}", runtime);
        assert!(runtime.contains("COPY --from=build /opt/venv /opt/venv"));
    }

    #[test]
    fn fastapi_gets_uvicorn_with_the_module_found_in_code() {
        let p = plan_of(&[
            ("requirements.txt", "fastapi\n"),
            (
                "src/main.py",
                "from fastapi import FastAPI\napi = FastAPI()\n",
            ),
        ])
        .expect("planned");
        assert!(
            p.dockerfile
                .contains("uvicorn src.main:api --host 0.0.0.0 --port ${PORT}"),
            "{}",
            p.dockerfile
        );
        assert!(p
            .dockerfile
            .contains("RUN pip install --no-cache-dir uvicorn"));
        assert!(!p.dockerfile.contains("gunicorn"));
        // The setuptools pin is gunicorn's last resort only - a uvicorn
        // image must carry no setuptools constraint at all (F4 follow-up).
        assert!(!p.dockerfile.contains("setuptools"), "{}", p.dockerfile);
    }

    #[test]
    fn django_gets_gunicorn_with_the_wsgi_module() {
        let p = plan_of(&[
            ("requirements.txt", "django\n"),
            (
                "manage.py",
                "import os\nos.environ.setdefault('DJANGO_SETTINGS_MODULE', 'mysite.settings')\n",
            ),
            ("mysite/wsgi.py", "import os\n"),
        ])
        .expect("planned");
        assert!(
            p.dockerfile
                .contains("gunicorn mysite.wsgi --bind 0.0.0.0:${PORT}"),
            "{}",
            p.dockerfile
        );
    }

    #[test]
    fn poetry_and_uv_get_their_tools_and_the_venv_on_path() {
        let poetry = plan_of(&[
            ("pyproject.toml", "[tool.poetry]\nname = \"app\"\n"),
            ("poetry.lock", ""),
            ("app.py", "from flask import Flask\napp = Flask(__name__)\n"),
        ])
        .expect("planned");
        // Both managers install into the builder's /opt/venv - poetry with
        // virtualenvs.create off (the active venv), uv via the project
        // environment - and the runtime stage copies just that venv.
        assert!(poetry
            .dockerfile
            .contains("ENV POETRY_VIRTUALENVS_CREATE=false"));
        assert!(poetry
            .dockerfile
            .contains("poetry install --no-root --no-interaction"));
        assert!(poetry.dockerfile.contains("ENV PATH=/opt/venv/bin:$PATH"));
        assert!(poetry
            .dockerfile
            .contains("COPY poetry.loc[k] pyproject.tom[l] ./"));
        assert!(poetry
            .dockerfile
            .contains("COPY --from=build /opt/venv /opt/venv"));

        let uv = plan_of(&[
            ("pyproject.toml", "[project]\nname = \"app\"\n"),
            ("uv.lock", ""),
            ("app.py", "from flask import Flask\napp = Flask(__name__)\n"),
        ])
        .expect("planned");
        assert!(uv.dockerfile.contains(
            "RUN pip install --no-cache-dir uv && uv sync --no-dev --no-install-project"
        ));
        assert!(uv
            .dockerfile
            .contains("ENV UV_PROJECT_ENVIRONMENT=/opt/venv"));
        assert!(uv.dockerfile.contains("ENV PATH=/opt/venv/bin:$PATH"));
    }

    #[test]
    fn pyproject_only_installs_the_project() {
        let p = plan_of(&[
            ("pyproject.toml", "[project]\nname = \"app\"\n"),
            ("app.py", "from flask import Flask\napp = Flask(__name__)\n"),
        ])
        .expect("planned");
        // `pip install .` builds the project - the source must be copied
        // before it (there is no dependency layer to split out).
        assert!(
            p.dockerfile
                .contains("COPY . .\nRUN pip install --no-cache-dir ."),
            "{}",
            p.dockerfile
        );
    }

    #[test]
    fn requirements_include_chains_need_the_requirements_directory() {
        // flasky: requirements.txt is `-r requirements/heroku.txt`; without
        // the directory in the dependency layer pip dies with
        // "Could not open requirements file" (corpus, verified 2026-12-11).
        // The directory must land as ./requirements/, not as its contents in
        // the root (Docker copies a directory's *contents*).
        let p = plan_of(&[
            ("requirements.txt", "-r requirements/heroku.txt\n"),
            ("requirements/heroku.txt", "flask\n"),
            ("app.py", "from flask import Flask\napp = Flask(__name__)\n"),
        ])
        .expect("planned");
        assert!(
            p.dockerfile.contains("COPY requirements/ requirements/\n"),
            "{}",
            p.dockerfile
        );
    }

    #[test]
    fn no_requirements_directory_means_no_requirements_copy() {
        // The classic builder (`DOCKER_BUILDKIT=0`) fails `COPY requirement[s]
        // requirements/` when nothing matches ("COPY failed: no source files
        // were specified", reproduced 2026-12-14); BuildKit skipped it. The
        // decision is made at generation time instead.
        let p = plan_of(&[
            ("requirements.txt", "fastapi\n"),
            (
                "app/main.py",
                "from fastapi import FastAPI\napp = FastAPI()\n",
            ),
        ])
        .expect("planned");
        assert!(!p.dockerfile.contains("requirements/"), "{}", p.dockerfile);
        assert!(!p.dockerfile.contains("requirement[s]"), "{}", p.dockerfile);
        assert!(
            p.dockerfile.contains(
                "COPY requirements.tx[t] pyproject.tom[l] setup.p[y] ./\nRUN pip install"
            ),
            "{}",
            p.dockerfile
        );
    }

    #[test]
    fn a_requirements_directory_is_copied_even_without_an_include() {
        // `requirements/` next to a flat requirements.txt (a `-c` file, a
        // dev split): carried as before 0.2.1, now by a literal source.
        let p = plan_of(&[
            ("requirements.txt", "flask\n"),
            ("requirements/dev.txt", "pytest\n"),
            ("app.py", "from flask import Flask\napp = Flask(__name__)\n"),
        ])
        .expect("planned");
        assert!(
            p.dockerfile.contains("COPY requirements/ requirements/\n"),
            "{}",
            p.dockerfile
        );
    }

    #[test]
    fn procfile_start_is_used_verbatim_and_its_server_is_installed() {
        let p = plan_of(&[
            ("requirements.txt", "flask\n"),
            ("app.py", "from flask import Flask\napp = Flask(__name__)\n"),
            ("Procfile", "web: gunicorn app:app --bind 0.0.0.0:$PORT\n"),
        ])
        .expect("planned");
        assert!(
            p.dockerfile
                .contains(r#"CMD ["sh", "-c", "gunicorn app:app --bind 0.0.0.0:$PORT"]"#),
            "{}",
            p.dockerfile
        );
        // The Procfile names gunicorn - the plan still provides it (with the
        // pkg_resources last resort, same as the generated command).
        assert!(p.dockerfile.contains("python -c \"import gunicorn.util\""));
    }

    #[test]
    fn the_server_image_puts_node_modules_bin_on_the_path() {
        // `scripts.start` runs verbatim in `sh -c`: without this PATH a
        // "next start" cannot find `next` (corpus rows, verified 2026-12-11).
        let p = plan_of(&[
            (
                "package.json",
                r#"{"dependencies":{"next":"14"},"scripts":{"start":"next start","build":"next build"}}"#,
            ),
        ])
        .unwrap();
        assert!(
            p.dockerfile
                .contains("ENV PATH=/app/node_modules/.bin:$PATH"),
            "{}",
            p.dockerfile
        );
        // The SPA runtime is nginx - nothing to execute there.
        let spa = vite_plan();
        assert!(
            !spa.dockerfile.contains("node_modules/.bin"),
            "{}",
            spa.dockerfile
        );
    }

    #[test]
    fn sveltekit_builds_a_server_not_a_static_site() {
        let p = plan_of(&[
            (
                "package.json",
                r#"{"devDependencies":{"@sveltejs/kit":"^2"},"scripts":{"build":"vite build","start":"node build/index.js"}}"#,
            ),
            ("vite.config.js", ""),
            ("svelte.config.js", "export default {}"),
        ])
        .expect("planned");
        assert!(!p.dockerfile.contains("nginx"), "{}", p.dockerfile);
        assert!(!p.dockerfile.contains("/app/dist"), "{}", p.dockerfile);
        assert!(
            p.dockerfile
                .contains(r#"CMD ["sh", "-c", "node build/index.js"]"#),
            "{}",
            p.dockerfile
        );
    }

    #[test]
    fn python_version_pins_map_to_real_image_tags() {
        for (pin, tag) in [
            ("3.12.1", "3.12"),
            ("3.12", "3.12"),
            ("3", "3"),
            (">=3.8", "3.8"),
            ("python-3.11.9", "3.11"),
            ("3.12.x", "3.12"),
            ("abc", "3.12"),
            ("", "3.12"),
        ] {
            assert_eq!(python_image_tag(Some(pin)), tag, "pin {pin:?}");
        }
        assert_eq!(
            python_image_tag(None),
            "3.12",
            "the default is a pinned minor"
        );
    }

    /// Projects the `docker build` tests below plan and build: every
    /// package-manager branch, including the optional-glob `COPY` lines
    /// (lock-less node repos, python with and without `requirements/`).
    fn build_cases() -> Vec<(&'static str, Vec<(&'static str, String)>)> {
        let server = r#"require("http").createServer((q,s)=>s.end("ok")).listen(3000)"#;
        let start = r#""scripts":{"start":"node index.js"}"#;
        vec![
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
            (
                "flask",
                vec![
                    // gunicorn is absent on purpose - the plan must install
                    // the server its start command names.
                    ("requirements.txt", "flask\n".into()),
                    (
                        "app.py",
                        "from flask import Flask\napp = Flask(__name__)\n\n@app.get(\"/\")\ndef index():\n    return \"ok\"\n".into(),
                    ),
                ],
            ),
            (
                "fastapi",
                vec![
                    ("requirements.txt", "fastapi\n".into()),
                    (
                        "main.py",
                        "from fastapi import FastAPI\napp = FastAPI()\n\n@app.get(\"/\")\ndef index():\n    return {\"ok\": True}\n".into(),
                    ),
                ],
            ),
            (
                "django",
                vec![
                    ("requirements.txt", "django\n".into()),
                    (
                        "manage.py",
                        "#!/usr/bin/env python\nimport os\nimport sys\n\ndef main():\n    os.environ.setdefault('DJANGO_SETTINGS_MODULE', 'mysite.settings')\n    from django.core.management import execute_from_command_line\n    execute_from_command_line(sys.argv)\n\nif __name__ == '__main__':\n    main()\n".into(),
                    ),
                    (
                        "mysite/settings.py",
                        "SECRET_KEY = 'test'\nDEBUG = True\nALLOWED_HOSTS = ['*']\nINSTALLED_APPS = []\nROOT_URLCONF = 'mysite.urls'\nWSGI_APPLICATION = 'mysite.wsgi.application'\nDATABASES = {}\nUSE_TZ = True\n".into(),
                    ),
                    (
                        "mysite/wsgi.py",
                        "import os\nfrom django.core.wsgi import get_wsgi_application\nos.environ.setdefault('DJANGO_SETTINGS_MODULE', 'mysite.settings')\napplication = get_wsgi_application()\n".into(),
                    ),
                ],
            ),
            (
                "pyproject-pip",
                vec![
                    // No requirements.txt: the plan installs the project
                    // (`pip install .`) - which needs the source copied
                    // before the install layer.
                    (
                        "pyproject.toml",
                        "[build-system]\nrequires = [\"setuptools>=61\"]\nbuild-backend = \"setuptools.build_meta\"\n\n[project]\nname = \"app\"\nversion = \"0.1.0\"\n\n[tool.setuptools]\npy-modules = [\"app\"]\n".into(),
                    ),
                    (
                        "app.py",
                        "from flask import Flask\napp = Flask(__name__)\n\n@app.get(\"/\")\ndef index():\n    return \"ok\"\n".into(),
                    ),
                ],
            ),
            ("static", vec![("index.html", "<h1>hi</h1>".into())]),
            (
                "fastapi-app-package",
                vec![
                    // The reported shape: app/main.py + requirements.txt and
                    // no requirements/ directory.
                    ("requirements.txt", "fastapi\n".into()),
                    (
                        "app/main.py",
                        "from fastapi import FastAPI\napp = FastAPI()\n\n@app.get(\"/\")\ndef index():\n    return {\"ok\": True}\n".into(),
                    ),
                    ("app/__init__.py", String::new()),
                ],
            ),
            (
                "requirements-chain",
                vec![
                    ("requirements.txt", "-r requirements/prod.txt\n".into()),
                    ("requirements/prod.txt", "flask\n".into()),
                    (
                        "app.py",
                        "from flask import Flask\napp = Flask(__name__)\n".into(),
                    ),
                ],
            ),
            (
                "uv",
                vec![
                    (
                        "pyproject.toml",
                        "[project]\nname = \"app\"\nversion = \"0.1.0\"\nrequires-python = \">=3.12\"\ndependencies = []\n".into(),
                    ),
                    // `uv lock` 0.13 output for the pyproject above.
                    (
                        "uv.lock",
                        "version = 1\nrevision = 5\nrequires-python = \">=3.12\"\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\nsource = { virtual = \".\" }\n".into(),
                    ),
                    ("main.py", "print('ok')\n".into()),
                ],
            ),
            (
                "poetry",
                vec![
                    (
                        "pyproject.toml",
                        "[tool.poetry]\nname = \"app\"\nversion = \"0.1.0\"\ndescription = \"\"\nauthors = []\npackage-mode = false\n\n[tool.poetry.dependencies]\npython = \"^3.12\"\n".into(),
                    ),
                    // `poetry lock` 2.5 output for the pyproject above (the
                    // content hash must match it, or poetry refuses).
                    (
                        "poetry.lock",
                        "package = []\n\n[metadata]\nlock-version = \"2.1\"\npython-versions = \"^3.12\"\ncontent-hash = \"34e39677d8527182346093002688d17a5d2fc204b9eb3e094b2e6ac519028228\"\n".into(),
                    ),
                    ("main.py", "print('ok')\n".into()),
                ],
            ),
        ]
    }

    /// Plan every case into a temp dir and `docker build` it; `classic` sets
    /// `DOCKER_BUILDKIT=0`. Returns the combined build output of each case.
    fn build_all(classic: bool) -> Vec<(&'static str, String)> {
        let mut outputs = Vec::new();
        for (name, files) in build_cases() {
            let dir = std::env::temp_dir().join(format!(
                "stacker-plan-build-{name}-{}-{}",
                if classic { "classic" } else { "buildkit" },
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            for (path, body) in &files {
                if let Some(parent) = dir.join(path).parent() {
                    std::fs::create_dir_all(parent).unwrap();
                }
                std::fs::write(dir.join(path), body).unwrap();
            }
            let p = plan(name, &detect(&crate::detect::FsSource::new(&dir)))
                .unwrap_or_else(|| panic!("{name}: no plan"));
            std::fs::write(dir.join("Dockerfile"), &p.dockerfile).unwrap();
            std::fs::write(dir.join(".dockerignore"), &p.dockerignore).unwrap();
            let mut cmd = std::process::Command::new("docker");
            cmd.args(["build", "."]).current_dir(&dir);
            if classic {
                cmd.env("DOCKER_BUILDKIT", "0");
            }
            let out = cmd.output().expect("docker is installed");
            let _ = std::fs::remove_dir_all(&dir);
            let log = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                out.status.success(),
                "{name}: docker build failed\n{log}\n--- Dockerfile\n{}",
                p.dockerfile
            );
            outputs.push((name, log));
        }
        outputs
    }

    /// Real `docker build` of generated plans (needs Docker + network):
    /// `cargo test -p stacker-plan -- --ignored`. Text assertions above cannot
    /// catch a Dockerfile that does not build - this does.
    #[test]
    #[ignore]
    fn generated_dockerfiles_build_with_docker() {
        build_all(false);
    }

    /// The same plans through the classic builder (`DOCKER_BUILDKIT=0`): it
    /// fails a `COPY` whose sources match nothing, where BuildKit skips the
    /// empty glob - generated Dockerfiles must not rely on that. Needs Docker
    /// + network: `cargo test -p stacker-plan -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn generated_dockerfiles_build_with_the_classic_builder() {
        for (name, log) in build_all(true) {
            // `Step N/M :` is the classic builder's output format - proof
            // that DOCKER_BUILDKIT=0 was honoured, not silently ignored.
            assert!(
                log.contains("Step 1/"),
                "{name}: not the classic builder\n{log}"
            );
            let copies: Vec<&str> = log
                .lines()
                .filter(|line| line.starts_with("Step ") && line.contains(" : COPY "))
                .collect();
            println!("{name}: classic builder OK; {}", copies.join(" | "));
        }
    }
}
