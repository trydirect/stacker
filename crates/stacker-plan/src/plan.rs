//! The generation plan: turn a [`Detection`] into the artifacts that run the
//! app - a multi-stage Dockerfile and a minimal `stacker.yml`. Deterministic by
//! construction (Railpack's rule: the same input always produces the same
//! plan), so generated files diff cleanly and builds cache well.

use crate::detect::{Confidence, Detection, PackageManager};

/// Everything needed to build and run the project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildPlan {
    pub detection: Detection,
    /// Multi-stage Dockerfile.
    pub dockerfile: String,
    /// Minimal stacker.yml pointing at that Dockerfile.
    pub stackeryml: String,
}

/// Plan the project. `name` becomes the stack name in stacker.yml.
/// Returns `None` when detection is `Unknown` - that case belongs to the AI
/// fallback, not to guessing.
pub fn plan(name: &str, detection: &Detection) -> Option<BuildPlan> {
    if detection.confidence == Confidence::Unknown {
        return None;
    }
    let node_version = detection
        .runtime_version
        .clone()
        .unwrap_or_else(|| "lts".to_string());
    let pm = detection.package_manager.unwrap_or(PackageManager::Npm);

    let dockerfile = if let Some(static_out) = &detection.static_out {
        spa_dockerfile(&node_version, pm, static_out)
    } else {
        let start = detection
            .start_command
            .clone()
            .unwrap_or_else(|| "npm start".to_string());
        server_dockerfile(&node_version, pm, &start, detection.port.unwrap_or(3000))
    };

    let port = detection.port.unwrap_or(80);
    let stackeryml = format!(
        "name: {name}\n\
         app:\n\
         \x20 type: custom\n\
         \x20 dockerfile: Dockerfile\n\
         \x20 ports:\n\
         \x20   - \"{port}\"\n"
    );

    Some(BuildPlan {
        detection: detection.clone(),
        dockerfile,
        stackeryml,
    })
}

fn install_cmd(pm: PackageManager) -> &'static str {
    match pm {
        PackageManager::Npm => "npm install",
        PackageManager::Yarn => "yarn install",
        PackageManager::Pnpm => "pnpm install --frozen-lockfile",
        PackageManager::Bun => "bun install",
        PackageManager::Pip | PackageManager::Uv => "pip install -r requirements.txt",
    }
}

/// Server app: deps layer (cache-friendly) -> build -> run. The command binds
/// `0.0.0.0` implicitly: container networking cannot see `localhost` binds
/// (the vite@5173 incident).
fn server_dockerfile(node_version: &str, pm: PackageManager, start: &str, port: u16) -> String {
    format!(
        "FROM node:{node_version}-alpine\n\
         WORKDIR /app\n\
         COPY package*.json pnpm-lock.yaml yarn.lock bun.lockb* ./\n\
         RUN {install}\n\
         COPY . .\n\
         RUN npm run build 2>/dev/null || true\n\
         EXPOSE {port}\n\
         ENV HOST=0.0.0.0\n\
         CMD [\"sh\", \"-c\", \"{start}\"]\n",
        install = install_cmd(pm),
    )
}

/// SPA: build with node, serve the output with nginx - no node at runtime.
/// `try_files` gives SPA route fallback (deep links work).
fn spa_dockerfile(node_version: &str, pm: PackageManager, out: &str) -> String {
    format!(
        "FROM node:{node_version}-alpine AS build\n\
         WORKDIR /app\n\
         COPY package*.json pnpm-lock.yaml yarn.lock bun.lockb* ./\n\
         RUN {install}\n\
         COPY . .\n\
         RUN npm run build\n\
         \n\
         FROM nginx:alpine\n\
         COPY --from=build /app/{out} /usr/share/nginx/html\n\
         RUN printf 'server {{\\n\
         \x20 listen 80;\\n\
         \x20 root /usr/share/nginx/html;\\n\
         \x20 location / {{ try_files $uri $uri/ /index.html; }}\\n\
         }}\\n' > /etc/nginx/conf.d/default.conf\n\
         EXPOSE 80\n",
        install = install_cmd(pm),
    )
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

    #[test]
    fn vite_builds_static_and_serves_via_nginx() {
        let p = vite_plan();
        assert!(p.dockerfile.contains("npm run build"));
        assert!(p.dockerfile.contains("nginx:alpine"));
        assert!(p.dockerfile.contains("/app/dist"));
        assert!(p.dockerfile.contains("try_files"), "SPA fallback needed");
        assert!(!p.dockerfile.contains("CMD [\"sh\""), "no node at runtime");
    }

    #[test]
    fn server_dockerfile_pins_port_and_start_command() {
        let fs = MemSource::new(&[
            (
                "package.json",
                r#"{"dependencies":{"express":"^4"},"scripts":{"start":"node server.js"}}"#,
            ),
            ("server.js", "app.listen(8080)"),
        ]);
        let p = plan("shop", &detect(&fs)).expect("planned");
        assert!(p.dockerfile.contains("EXPOSE 8080"));
        assert!(p.dockerfile.contains("node server.js"));
        assert!(p.stackeryml.contains("\"8080\""));
    }

    #[test]
    fn plan_is_deterministic() {
        assert_eq!(vite_plan(), vite_plan());
    }

    #[test]
    fn unknown_projects_are_left_to_ai() {
        let fs = MemSource::new(&[("README.md", "x")]);
        assert_eq!(plan("x", &detect(&fs)), None);
    }

    #[test]
    fn stackeryml_points_at_the_generated_dockerfile() {
        let p = vite_plan();
        assert!(p.stackeryml.contains("dockerfile: Dockerfile"));
        assert!(p.stackeryml.contains("name: stacker-video-engine"));
    }
}
