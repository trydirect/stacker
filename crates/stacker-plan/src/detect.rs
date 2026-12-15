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
    /// Names of the entries directly inside `dir` (`""` = project root), in
    /// any order. Used for the bounded marker scans (`FastAPI(`, `wsgi.py`);
    /// the default keeps custom sources source-compatible (added 0.2.0).
    fn list(&self, _dir: &str) -> Vec<String> {
        Vec::new()
    }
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
    fn list(&self, dir: &str) -> Vec<String> {
        std::fs::read_dir(self.root.join(dir))
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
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
    fn list(&self, dir: &str) -> Vec<String> {
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        let mut names: Vec<String> = self
            .files
            .keys()
            .filter_map(|path| path.strip_prefix(prefix.as_str()))
            .filter_map(|rest| rest.split('/').next())
            .map(|name| name.to_string())
            .collect();
        names.sort();
        names.dedup();
        names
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
    /// Vue CLI: `@vue/cli-service` in dependencies or `vue.config.js` - a
    /// webpack SPA (`vue-cli-service build` -> `dist/`).
    VueCli,
    /// Express server: `express` in dependencies.
    Express,
    /// Fastify server.
    Fastify,
    /// NestJS server.
    Nest,
    /// SvelteKit: `svelte.config.*` or `@sveltejs/kit` in dependencies. An
    /// SSR server by default (adapter-node emits `build/`); checked before
    /// Vite because a SvelteKit app also has `vite.config.*`.
    SvelteKit,
    /// Django: `manage.py` or `django` in the dependency manifests.
    Django,
    /// Flask: `Flask(` in the code or `flask` in the dependency manifests.
    Flask,
    /// Quart: `Quart(` in the code or `quart` in the dependency manifests.
    /// ASGI - served by uvicorn like FastAPI.
    Quart,
    /// FastAPI: `FastAPI(` in the code (the marker, not just the dependency).
    FastAPI,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageManager {
    Npm,
    Yarn,
    Pnpm,
    Bun,
    Pip,
    Poetry,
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
///
/// `#[non_exhaustive]` (0.3.0): build it with [`detect`], not a struct
/// literal, so a new fact is no longer a breaking change.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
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
    /// `requirements.txt` exists - pip installs from it; without it pip
    /// installs the project itself (pyproject.toml / setup.py).
    pub has_requirements: bool,
    /// A `requirements/` directory the dependency layer must carry: it exists
    /// with entries, or `requirements.txt` includes a file from it
    /// (`-r requirements/prod.txt`). Decided here, at generation time, so the
    /// Dockerfile never needs an optional-glob `COPY` - the classic builder
    /// (`DOCKER_BUILDKIT=0`) fails such a COPY when nothing matches ("COPY
    /// failed: no source files were specified"), BuildKit skips it (added
    /// 0.3.0).
    pub has_requirements_dir: bool,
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
    if fs.exists("requirements.txt")
        || fs.exists("pyproject.toml")
        || fs.exists("Pipfile")
        || fs.exists("setup.py")
    {
        return detect_python(fs, &mut evidence);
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
        has_requirements: false,
        has_requirements_dir: false,
        confidence: Confidence::Unknown,
        evidence,
    }
}

/// Python: package manager by lock file (uv.lock -> uv, poetry.lock -> poetry,
/// otherwise pip), framework by code markers first and dependency names after,
/// start command from the `Procfile` first and the framework default second.
///
/// The entry module for `gunicorn`/`uvicorn` is *searched* in the code
/// (`FastAPI(`, `Flask(`, `wsgi.py`, `DJANGO_SETTINGS_MODULE`) instead of
/// assumed - a wrong module name is a container that boots and dies, which the
/// caller sees as "not detected at all".
fn detect_python(fs: &dyn FileSource, evidence: &mut Vec<String>) -> Detection {
    for manifest in ["requirements.txt", "pyproject.toml", "Pipfile", "setup.py"] {
        if fs.exists(manifest) {
            evidence.push(format!("{manifest} present"));
        }
    }

    // Package manager: the lock file is the source of truth (spec 2026-12-10).
    let package_manager = if fs.exists("uv.lock") {
        evidence.push("uv (uv.lock)".into());
        Some(PackageManager::Uv)
    } else if fs.exists("poetry.lock") {
        evidence.push("poetry (poetry.lock)".into());
        Some(PackageManager::Poetry)
    } else if fs.exists("requirements.txt") || fs.exists("pyproject.toml") {
        evidence.push("pip (no lock file)".into());
        Some(PackageManager::Pip)
    } else {
        // Pipfile-only: no pipenv rule exists, so no plan can be honest here.
        evidence.push("Pipfile without a pip/poetry/uv lock - no install rule".into());
        return Detection {
            kind: Kind::Python,
            confidence: Confidence::Unknown,
            ..empty(evidence.clone())
        };
    };

    // Runtime version: .python-version -> runtime.txt ("python-3.11.9").
    let runtime_version = fs
        .read(".python-version")
        .map(|v| v.trim().to_string())
        .or_else(|| fs.read("runtime.txt").map(|v| python_pin_from(&v)));
    if runtime_version.is_some() {
        evidence.push("python version pinned by .python-version/runtime.txt".into());
    }

    let has_requirements = fs.exists("requirements.txt");
    let has_requirements_dir = has_requirements && requirements_dir(fs);
    if has_requirements_dir {
        evidence.push("requirements/ directory (present or included by requirements.txt)".into());
    }

    // Framework: explicit markers in code win, dependency names follow.
    let fastapi = find_py_marker(fs, "FastAPI(");
    let flask = find_py_marker(fs, "Flask(");
    let quart = find_py_marker(fs, "Quart(");
    let django_module = django_wsgi_module(fs);
    let framework = if django_module.is_some() || fs.exists("manage.py") {
        evidence.push("django (manage.py)".into());
        Some(Framework::Django)
    } else if let Some((module, _)) = &fastapi {
        evidence.push(format!("fastapi (FastAPI( in {module}.py)"));
        Some(Framework::FastAPI)
    } else if let Some((module, _)) = &flask {
        evidence.push(format!("flask (Flask( in {module}.py)"));
        Some(Framework::Flask)
    } else if let Some((module, _)) = &quart {
        evidence.push(format!("quart (Quart( in {module}.py)"));
        Some(Framework::Quart)
    } else if dep_in_manifests(fs, "django") {
        evidence.push("django (dependency)".into());
        Some(Framework::Django)
    } else if dep_in_manifests(fs, "flask") {
        evidence.push("flask (dependency)".into());
        Some(Framework::Flask)
    } else if dep_in_manifests(fs, "quart") {
        evidence.push("quart (dependency)".into());
        Some(Framework::Quart)
    } else if dep_in_manifests(fs, "fastapi") {
        evidence.push("fastapi (dependency, no FastAPI( marker)".into());
        Some(Framework::FastAPI)
    } else {
        None
    };

    // The app target for gunicorn/uvicorn - searched, not assumed (the
    // corpus taught the order, verified 2026-12-11): a module-level
    // `var = Marker(` assignment first, then the factory pattern
    // `var = create_app(...)`. mkb10 died as `module 'app.core' has no
    // attribute 'app'` when the scan followed an assignment inside
    // `create_app()`; its real app is `app/__init__.py`'s `app =
    // create_app(config)` -> `app:app`. sagetendo's is `run.py`'s
    // `app = create_app()` -> `run:app`.
    let marker = match framework {
        Some(Framework::FastAPI) => Some("FastAPI("),
        Some(Framework::Flask) => Some("Flask("),
        Some(Framework::Quart) => Some("Quart("),
        _ => None,
    };
    let target = marker
        .and_then(|marker| module_level_call(fs, marker))
        .or_else(|| module_level_call(fs, "create_app("));

    // Start command: Procfile wins (the user wrote it); then the framework
    // default. Generated commands bind 0.0.0.0 explicitly - a server listening
    // on 127.0.0.1 is unreachable from outside the container.
    let (start_command, confidence) = if let Some(cmd) = procfile_web(fs) {
        evidence.push(format!("Procfile `web:` wins: `{cmd}`"));
        (Some(cmd), Confidence::Confident)
    } else {
        match framework {
            Some(Framework::Django) => match django_module {
                Some(module) => {
                    let start = format!("gunicorn {module}.wsgi --bind 0.0.0.0:${{PORT}}");
                    evidence.push(format!("server: start command `{start}`"));
                    (Some(start), Confidence::Confident)
                }
                None => {
                    evidence.push("django without a resolvable wsgi module".into());
                    (None, Confidence::Unknown)
                }
            },
            Some(Framework::Flask) => {
                let (module, var) = target
                    .clone()
                    // Spec default: a Flask app in app.py exposing `app`.
                    .unwrap_or_else(|| ("app".to_string(), "app".to_string()));
                let start = format!("gunicorn {module}:{var} --bind 0.0.0.0:${{PORT}}");
                evidence.push(format!("server: start command `{start}`"));
                (Some(start), Confidence::Confident)
            }
            Some(Framework::FastAPI) | Some(Framework::Quart) => match &target {
                Some((module, var)) => {
                    let start = format!("uvicorn {module}:{var} --host 0.0.0.0 --port ${{PORT}}");
                    evidence.push(format!("server: start command `{start}`"));
                    (Some(start), Confidence::Confident)
                }
                None => {
                    evidence.push("asgi app without a resolvable module-level entry".into());
                    (None, Confidence::Unknown)
                }
            },
            _ => {
                if fs.exists("main.py") {
                    evidence.push("no framework marker: plain `python main.py`".into());
                    (Some("python main.py".into()), Confidence::Uncertain)
                } else {
                    evidence.push("no entry point found".into());
                    (None, Confidence::Unknown)
                }
            }
        }
    };

    Detection {
        kind: Kind::Python,
        framework,
        package_manager,
        runtime_version,
        // PORT goes into the image env; the generated commands bind ${PORT}.
        port: Some(8000),
        start_command,
        static_out: None,
        has_build_script: false,
        has_requirements,
        has_requirements_dir,
        confidence,
        evidence: evidence.clone(),
    }
}

/// Whether the dependency layer needs `requirements/`: the directory has
/// entries, or `requirements.txt` pulls a file from it through `-r`/`-c`
/// (`--requirement`/`--constraint`). The include check covers a
/// [`FileSource`] without `list()`. Only the root `requirements.txt` is read:
/// it is the only file the generated `pip install -r` starts from, and a
/// chain that leaves it for `requirements/` needs the directory either way.
fn requirements_dir(fs: &dyn FileSource) -> bool {
    if !fs.list("requirements").is_empty() {
        return true;
    }
    fs.read("requirements.txt").is_some_and(|content| {
        content.lines().any(|line| {
            let line = line.trim();
            ["-r", "--requirement", "-c", "--constraint"]
                .iter()
                .any(|flag| {
                    // `-r x`, `-rx` and `--requirement=x` are all pip syntax.
                    line.strip_prefix(flag).is_some_and(|rest| {
                        rest.trim_start_matches(|c: char| c == '=' || c.is_whitespace())
                            .trim_start_matches("./")
                            .starts_with("requirements/")
                    })
                })
        })
    })
}

/// `web: <command>` from the Procfile - the user's explicit start command.
fn procfile_web(fs: &dyn FileSource) -> Option<String> {
    let content = fs.read("Procfile")?;
    content
        .lines()
        .find_map(|line| line.trim().strip_prefix("web:"))
        .map(|cmd| cmd.trim().to_string())
        .filter(|cmd| !cmd.is_empty())
}

/// The Django project module from `manage.py`:
/// `os.environ.setdefault('DJANGO_SETTINGS_MODULE', 'mysite.settings')`
/// resolves to `mysite` (the `gunicorn mysite.wsgi` target).
fn django_wsgi_module(fs: &dyn FileSource) -> Option<String> {
    let manage = fs.read("manage.py").or_else(|| {
        walk_py(fs)
            .into_iter()
            .find(|path| path.ends_with("manage.py"))
            .and_then(|path| fs.read(&path))
    })?;
    if let Some(settings) = quoted_after(&manage, "DJANGO_SETTINGS_MODULE") {
        let module = settings.split('.').next().unwrap_or_default().to_string();
        let is_module = !module.is_empty()
            && module
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_');
        if is_module {
            return Some(module);
        }
    }
    // No settings module spelled out: fall back to the wsgi.py location.
    walk_py(fs)
        .into_iter()
        .find(|path| path.ends_with("wsgi.py"))
        .map(|path| py_module(&path))
}

/// The first quoted string after `marker` in `content`. When the marker is
/// itself quoted (`'DJANGO_SETTINGS_MODULE'`) its closing quote is skipped, so
/// the *next* string (the value) is what comes back.
fn quoted_after(content: &str, marker: &str) -> Option<String> {
    let at = content.find(marker)? + marker.len();
    let mut rest = &content[at..];
    if rest.starts_with('"') || rest.starts_with('\'') {
        rest = &rest[1..];
    }
    let quote = rest.find(['"', '\''])?;
    let quote_char = rest.as_bytes()[quote] as char;
    let body = &rest[quote + 1..];
    let end = body.find(quote_char)?;
    Some(body[..end].to_string())
}

/// Names a module-level app variable never has.
const NOT_A_VARIABLE: [&str; 7] = [
    "return", "class", "def", "import", "from", "yield", "assert",
];

/// The variable assigned right before a `Marker(` call: `app = FastAPI(` is
/// `app`; anything that is not an identifier (`return FastAPI(`) falls back to
/// `app`, the universal convention.
fn var_before_call(content: &str, marker: &str) -> String {
    let Some(at) = content.find(marker) else {
        return "app".to_string();
    };
    let before = content[..at].trim_end().trim_end_matches('=').trim_end();
    let ident: String = before
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    if ident.is_empty() || NOT_A_VARIABLE.contains(&ident.as_str()) {
        "app".to_string()
    } else {
        ident
    }
}

/// First `.py` file containing `marker`, as `(module, variable)`.
fn find_py_marker(fs: &dyn FileSource, marker: &str) -> Option<(String, String)> {
    walk_py(fs).into_iter().find_map(|path| {
        let content = fs.read(&path)?;
        content
            .contains(marker)
            .then(|| (py_module(&path), var_before_call(&content, marker)))
    })
}

/// A module-level `var = <marker>(...)` assignment, as `(module, var)`.
/// The assignment must start its line (column 0): an indented one is a
/// function-local, not a module attribute - following one produced
/// `module 'app.core' has no attribute 'app'` (corpus: mkb10). A `def`/`return`
/// before the call has no `=` and is rejected the same way.
fn module_level_call(fs: &dyn FileSource, marker: &str) -> Option<(String, String)> {
    for path in walk_py(fs) {
        let Some(content) = fs.read(&path) else {
            continue;
        };
        if let Some(var) = module_level_var(&content, marker) {
            return Some((py_module(&path), var));
        }
    }
    None
}

/// The variable of the first module-level `var = <marker>(` in `content`.
fn module_level_var(content: &str, marker: &str) -> Option<String> {
    for (index, _) in content.match_indices(marker) {
        let line_start = content[..index].rfind('\n').map(|at| at + 1).unwrap_or(0);
        let prefix = &content[line_start..index];
        if prefix.starts_with(char::is_whitespace) {
            continue;
        }
        let Some(before_eq) = prefix.trim_end().strip_suffix('=') else {
            continue;
        };
        let var = before_eq.trim_end();
        if var.is_empty()
            || !var.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            || NOT_A_VARIABLE.contains(&var)
        {
            continue;
        }
        return Some(var.to_string());
    }
    None
}

/// Dependency manifests mention `dep` (case-insensitive substring - the
/// manifests are small and the names are unique enough).
fn dep_in_manifests(fs: &dyn FileSource, dep: &str) -> bool {
    ["requirements.txt", "pyproject.toml", "Pipfile"]
        .iter()
        .any(|manifest| {
            fs.read(manifest)
                .map(|body| body.to_lowercase().contains(dep))
                .unwrap_or(false)
        })
}

/// `src/app.py` -> `src.app`; `app/__init__.py` -> `app`.
fn py_module(path: &str) -> String {
    let path = path.strip_prefix("./").unwrap_or(path);
    let path = path.strip_suffix(".py").unwrap_or(path);
    if let Some(dir) = path.strip_suffix("/__init__") {
        return dir.replace('/', ".");
    }
    path.replace('/', ".")
}

/// The python version pin of a `runtime.txt` ("python-3.11.9" -> "3.11.9").
fn python_pin_from(runtime_txt: &str) -> String {
    let line = runtime_txt.trim();
    let at = line
        .find(|c: char| c.is_ascii_digit())
        .unwrap_or(line.len());
    let pin = &line[at..];
    if pin.is_empty() {
        line.to_string()
    } else {
        pin.to_string()
    }
}

/// The `.py` files of the project, sorted for determinism. A bounded walk
/// (`FileSource::list`): skipped directories are build/venv noise, and the
/// caps keep a pathological tree from turning detection into a crawl.
fn walk_py(fs: &dyn FileSource) -> Vec<String> {
    const SKIP_DIRS: [&str; 13] = [
        ".git",
        ".stacker",
        "node_modules",
        ".venv",
        "venv",
        "__pycache__",
        "site-packages",
        "target",
        "dist",
        "build",
        ".tox",
        ".mypy_cache",
        ".pytest_cache",
    ];
    const MAX_DEPTH: usize = 8;
    const MAX_FILES: usize = 500;

    let mut files = Vec::new();
    let mut dirs = vec![(String::new(), 0usize)];
    while let Some((dir, depth)) = dirs.pop() {
        if depth >= MAX_DEPTH || files.len() >= MAX_FILES {
            continue;
        }
        let mut children = fs.list(&dir);
        children.sort();
        for name in children {
            if name.starts_with('.') || SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            let path = if dir.is_empty() {
                name.clone()
            } else {
                format!("{dir}/{name}")
            };
            if path.ends_with(".py") {
                files.push(path);
            } else {
                dirs.push((path, depth + 1));
            }
        }
    }
    files.sort();
    files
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
    let framework = if deps("@sveltejs/kit")
        || fs.exists("svelte.config.js")
        || fs.exists("svelte.config.ts")
    {
        // Before vite: SvelteKit apps ship a vite.config too, and SvelteKit
        // is an SSR server, not a Vite SPA (corpus: railway-svelte-kit - the
        // SPA plan then copied a /app/dist that adapter-node never emits).
        evidence.push("sveltekit (svelte.config.js / @sveltejs/kit dependency)".into());
        Some(Framework::SvelteKit)
    } else if fs.exists("vite.config.js")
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
    } else if deps("@vue/cli-service") || fs.exists("vue.config.js") {
        evidence.push("vue-cli (@vue/cli-service dependency / vue.config.js)".into());
        Some(Framework::VueCli)
    } else if fs.exists("angular.json") {
        evidence.push("angular.json present".into());
        Some(Framework::Angular)
    } else if fs.exists("astro.config.js")
        || fs.exists("astro.config.mjs")
        || fs.exists("astro.config.ts")
        || fs.exists("astro.config.mts")
    {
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
        Some(Framework::VueCli) => {
            evidence.push("SPA: build + static serve of dist/".into());
            (
                Some("dist".to_string()),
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
        Some(Framework::Express)
        | Some(Framework::Fastify)
        | Some(Framework::Nest)
        | Some(Framework::SvelteKit)
        | None => {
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
        // This function detects node projects only; the python frameworks are
        // produced by `detect_python` and never reach this match.
        Some(Framework::Django)
        | Some(Framework::Flask)
        | Some(Framework::FastAPI)
        | Some(Framework::Quart) => {
            unreachable!("python frameworks come from detect_python")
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
        has_requirements: false,
        has_requirements_dir: false,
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

    #[test]
    fn python_package_manager_follows_the_lock_files() {
        let uv = detect(&MemSource::new(&[
            ("pyproject.toml", "[project]\n"),
            ("uv.lock", ""),
        ]));
        assert_eq!(uv.package_manager, Some(PackageManager::Uv));
        let poetry = detect(&MemSource::new(&[
            ("pyproject.toml", "[tool.poetry]\n"),
            ("poetry.lock", ""),
        ]));
        assert_eq!(poetry.package_manager, Some(PackageManager::Poetry));
        let pip = detect(&MemSource::new(&[("requirements.txt", "flask\n")]));
        assert_eq!(pip.package_manager, Some(PackageManager::Pip));
        assert!(pip.has_requirements);
    }

    #[test]
    fn requirements_directory_is_seen_by_listing_or_include() {
        let flat = detect(&MemSource::new(&[("requirements.txt", "flask\n")]));
        assert!(flat.has_requirements && !flat.has_requirements_dir);
        // Listed: the directory has entries.
        let listed = detect(&MemSource::new(&[
            ("requirements.txt", "flask\n"),
            ("requirements/dev.txt", "pytest\n"),
        ]));
        assert!(listed.has_requirements_dir);
        // Included, every pip spelling - covers a source without `list()`.
        for include in [
            "-r requirements/prod.txt",
            "-rrequirements/prod.txt",
            "--requirement=requirements/prod.txt",
            "--requirement ./requirements/prod.txt",
            "-c requirements/constraints.txt",
        ] {
            let d = detect(&MemSource::new(&[(
                "requirements.txt",
                &format!("{include}\nflask\n"),
            )]));
            assert!(d.has_requirements_dir, "{include}");
        }
        // An include of a root-level file is not the directory.
        let root_include = detect(&MemSource::new(&[
            ("requirements.txt", "-r base.txt\n"),
            ("base.txt", "flask\n"),
        ]));
        assert!(!root_include.has_requirements_dir);
        // No requirements.txt: pip installs the project, no directory layer.
        let pyproject = detect(&MemSource::new(&[
            ("pyproject.toml", "[project]\n"),
            ("requirements/dev.txt", "pytest\n"),
        ]));
        assert!(!pyproject.has_requirements_dir);
    }

    #[test]
    fn flask_is_detected_by_code_marker_and_defaults_to_app_app() {
        let fs = MemSource::new(&[
            ("requirements.txt", "flask\n"),
            ("app.py", "from flask import Flask\napp = Flask(__name__)\n"),
        ]);
        let d = detect(&fs);
        assert_eq!(d.kind, Kind::Python);
        assert_eq!(d.framework, Some(Framework::Flask));
        assert_eq!(
            d.start_command.as_deref(),
            Some("gunicorn app:app --bind 0.0.0.0:${PORT}")
        );
        assert_eq!(d.port, Some(8000));
        assert_eq!(d.confidence, Confidence::Confident);
    }

    #[test]
    fn fastapi_module_is_searched_not_assumed() {
        let fs = MemSource::new(&[
            ("requirements.txt", "fastapi\n"),
            (
                "src/main.py",
                "from fastapi import FastAPI\napi = FastAPI()\n",
            ),
        ]);
        let d = detect(&fs);
        assert_eq!(d.framework, Some(Framework::FastAPI));
        assert_eq!(
            d.start_command.as_deref(),
            Some("uvicorn src.main:api --host 0.0.0.0 --port ${PORT}"),
            "the module and variable come from the code, not the convention"
        );
    }

    #[test]
    fn django_wsgi_module_comes_from_manage_py() {
        let fs = MemSource::new(&[
            ("requirements.txt", "django\n"),
            (
                "manage.py",
                "import os\nos.environ.setdefault('DJANGO_SETTINGS_MODULE', 'mysite.settings')\n",
            ),
            ("mysite/settings.py", ""),
            ("mysite/wsgi.py", ""),
        ]);
        let d = detect(&fs);
        assert_eq!(d.framework, Some(Framework::Django));
        assert_eq!(
            d.start_command.as_deref(),
            Some("gunicorn mysite.wsgi --bind 0.0.0.0:${PORT}")
        );
    }

    #[test]
    fn procfile_wins_over_the_framework_default() {
        let fs = MemSource::new(&[
            ("requirements.txt", "flask\n"),
            ("app.py", "from flask import Flask\napp = Flask(__name__)\n"),
            (
                "Procfile",
                "release: python manage.py migrate\nweb: gunicorn api.server:create --bind 0.0.0.0:$PORT\n",
            ),
        ]);
        let d = detect(&fs);
        assert_eq!(
            d.start_command.as_deref(),
            Some("gunicorn api.server:create --bind 0.0.0.0:$PORT")
        );
        assert!(d.evidence.iter().any(|e| e.contains("Procfile")));
    }

    #[test]
    fn python_plain_entry_is_uncertain_not_guessed() {
        let d = detect(&MemSource::new(&[
            ("requirements.txt", "rich\n"),
            ("main.py", "print('hi')\n"),
        ]));
        assert_eq!(d.start_command.as_deref(), Some("python main.py"));
        assert_eq!(d.framework, None);
        assert_eq!(d.confidence, Confidence::Uncertain);
    }

    #[test]
    fn pipfile_only_gets_no_install_rule() {
        let d = detect(&MemSource::new(&[(
            "Pipfile",
            "[packages]\nflask = \"*\"\n",
        )]));
        assert_eq!(d.kind, Kind::Python);
        assert_eq!(d.package_manager, None);
        assert_eq!(d.confidence, Confidence::Unknown);
    }

    #[test]
    fn sveltekit_is_an_ssr_server_not_a_vite_spa() {
        // A SvelteKit app ships vite.config too - it must not fall into the
        // Vite SPA arm (corpus: railway-svelte-kit planned as SPA, then
        // `"/app/dist": not found` because adapter-node never emits it).
        let fs = MemSource::new(&[
            (
                "package.json",
                r#"{"devDependencies":{"@sveltejs/kit":"^2.0.0","vite":"^5"},"scripts":{"build":"vite build","start":"node build/index.js"}}"#,
            ),
            ("vite.config.js", ""),
            ("svelte.config.js", "export default { kit: {} }"),
        ]);
        let d = detect(&fs);
        assert_eq!(d.framework, Some(Framework::SvelteKit));
        assert_eq!(d.static_out, None, "SSR - nothing to serve statically");
        assert_eq!(d.start_command.as_deref(), Some("node build/index.js"));
    }

    #[test]
    fn vue_cli_is_a_static_spa() {
        let fs = MemSource::new(&[
            (
                "package.json",
                r#"{"devDependencies":{"@vue/cli-service":"~5.0.8"},"scripts":{"serve":"vue-cli-service serve","build":"vue-cli-service build"}}"#,
            ),
            ("vue.config.js", "module.exports = {}"),
        ]);
        let d = detect(&fs);
        assert_eq!(d.framework, Some(Framework::VueCli));
        assert_eq!(d.static_out.as_deref(), Some("dist"));
        assert_eq!(d.port, Some(80));
    }

    #[test]
    fn astro_config_ts_is_matched() {
        // astro-paper (corpus) ships astro.config.ts - only .js/.mjs were
        // matched and the project got no plan at all.
        let fs = MemSource::new(&[
            (
                "package.json",
                r#"{"devDependencies":{"astro":"^4"},"scripts":{"build":"astro build"}}"#,
            ),
            ("astro.config.ts", "export default {}"),
            ("pnpm-lock.yaml", ""),
        ]);
        let d = detect(&fs);
        assert_eq!(d.framework, Some(Framework::Astro));
        assert_eq!(d.static_out.as_deref(), Some("dist"));
    }

    #[test]
    fn factory_apps_resolve_to_the_module_level_assignment() {
        // mkb10 shape: the `app = Flask(` assignment lives INSIDE create_app()
        // in app/core.py - a function-local is not a module attribute (the old
        // scan died as `module 'app.core' has no attribute 'app'`). The real
        // app is the package init's factory call: `app:app`.
        let fs = MemSource::new(&[
            ("requirements.txt", "flask\ngunicorn\n"),
            (
                "app/core.py",
                "from flask import Flask\n\ndef create_app(config):\n    app = Flask(\"app\")\n    return app\n",
            ),
            (
                "app/__init__.py",
                "from app.core import create_app\n\nconfig = \"app/config.py\"\napp = create_app(config)\n",
            ),
        ]);
        let d = detect(&fs);
        assert_eq!(d.framework, Some(Framework::Flask));
        assert_eq!(
            d.start_command.as_deref(),
            Some("gunicorn app:app --bind 0.0.0.0:${PORT}")
        );
    }

    #[test]
    fn quart_factory_app_is_served_by_uvicorn() {
        // sagetendo shape (corpus): Quart subclass + a module-level factory
        // call in run.py -> `uvicorn run:app`.
        let fs = MemSource::new(&[
            (
                "pyproject.toml",
                "[project]\ndependencies = [\"quart>=0.20.0\", \"uvicorn\"]\n",
            ),
            (
                "run.py",
                "from app.factory import create_app\napp = create_app()\n",
            ),
            (
                "app/factory.py",
                "from app.app import App\n\ndef create_app() -> App:\n    return App(__name__)\n",
            ),
        ]);
        let d = detect(&fs);
        assert_eq!(d.framework, Some(Framework::Quart));
        assert_eq!(
            d.start_command.as_deref(),
            Some("uvicorn run:app --host 0.0.0.0 --port ${PORT}")
        );
    }

    #[test]
    fn python_version_pin_sources() {
        let pinned = detect(&MemSource::new(&[
            ("requirements.txt", "flask\n"),
            (".python-version", "3.12.1\n"),
        ]));
        assert_eq!(pinned.runtime_version.as_deref(), Some("3.12.1"));
        let heroku = detect(&MemSource::new(&[
            ("requirements.txt", "flask\n"),
            ("runtime.txt", "python-3.11.9\n"),
        ]));
        assert_eq!(heroku.runtime_version.as_deref(), Some("3.11.9"));
    }
}
