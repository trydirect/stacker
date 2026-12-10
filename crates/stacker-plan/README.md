# stacker-plan

Detect → plan → render engine used by [Stacker](https://github.com/trydirect/stacker):
it looks at a project directory and produces a build plan — a `Dockerfile`,
the `.dockerignore` entries a generated build needs, and a minimal
`stacker.yml` — or no plan at all when it does not recognise the project.

- **No dependencies, no I/O of its own.** Detection reads files through the
  `FileSource` trait (`FsSource` for a directory, `MemSource` for tests).
- **Deterministic.** The same input always gives the same plan.
- **Explains itself.** Every `Detection` carries the evidence behind each
  decision and an explicit `Confidence`; unknown projects are left to the
  caller instead of being guessed at.

Providers today: **Node** (npm, yarn, pnpm, bun; Vite / CRA / Angular / Astro
built once and served by nginx; Next, Express, Fastify, Nest as servers),
**Python** (pip / poetry / uv by lock file; Django -> gunicorn, Flask ->
`module:app` by default, FastAPI -> uvicorn `module:app` with the module
*searched* in the code (`FastAPI(`); a `Procfile` `web:` command wins over the
framework default; `PORT` is in the image env) and **static** sites. Other
kinds return `None`.

```rust
use stacker_plan::{detect, plan, FsSource};

let detection = detect(&FsSource::new("path/to/project"));
if let Some(build) = plan("my-app", &detection) {
    std::fs::write("Dockerfile", &build.dockerfile)?;
    std::fs::write("stacker.yml", &build.stackeryml)?;
    // merge build.dockerignore into an existing .dockerignore
}
# Ok::<(), std::io::Error>(())
```

Generated Dockerfiles are checked by a real `docker build` test:
`cargo test -p stacker-plan -- --ignored` (needs Docker).

License: MIT.
