# corpus — the "came up without edits" e2e (F2)

Real repositories, pinned to a commit, run through the whole engine every
night: **clone → plan → build → up → HTTP probe**. The metric is *what share
of the corpus comes up without a single edit to the generated plan*. The
number matters less than its movement: regressions show here first.

- `repos.tsv` — the corpus: one tab-separated row per repository
  (`name`, `url`, `ref` (a commit SHA, never a moving branch), `expect`
  (what the detector should see), `probe` (the HTTP path to request),
  `notes`). 33 repos today: node (vite/CRA/Next/Angular/Astro/SvelteKit/
  Express/Fastify/NestJS; npm/yarn/pnpm/bun; with and without lockfiles),
  python (Flask/FastAPI/Django; pip/poetry/uv; Procfile; `.python-version`
  and `runtime.txt` pins), static sites.
- `../tests/corpus.rs` — the runner (ignored test; std-only like the crate).

## Run it

```bash
cargo test -p stacker-plan --test corpus -- --ignored --nocapture   # whole corpus, ~1-2 h
CORPUS_FILTER=railway-fastapi cargo test -p stacker-plan --test corpus -- --ignored --nocapture
```

Needs Docker, network and git. Env knobs:

| Env | Meaning |
|---|---|
| `CORPUS_FILTER` | only rows whose name contains the substring |
| `CORPUS_SHARD=k/n` | run every n-th remaining row starting at k (the nightly shards) |
| `CORPUS_FLOOR_PCT` | assert the metric is ≥ this percent; **unset = report only** |
| `CORPUS_RESULTS` | TSV report path (default `corpus-results.tsv`) |
| `CORPUS_REPO_TIMEOUT_SECS` | per-command deadline (default 600) |

The runner writes the engine's `Dockerfile` and `.dockerignore` **over** the
checkout even when the repo ships its own — the corpus measures *this
engine's* plan, the daemon's "user Dockerfile wins" path is a different
feature. The generated `stacker.yml` is not needed for the run.

Cleanup is automatic (clone dir, container, image are removed per row) — a
full run must not fill the disk.

## The nightly

`.github/workflows/corpus-nightly.yml`: 4 shards on `ubuntu-latest` every
night at 03:00 UTC (`workflow_dispatch` for on-demand runs with a filter and
an adjustable floor). The `report` job merges shard reports, writes the
metric + the failure list into the job summary, uploads
`corpus-report-*.tsv`, and fails the run when the metric is below the floor.

The floor is a **regression guard, not the target**: default **45** — just
below the first measured 51.5% (2026-12-10, 33 repos). A nightly that is red
every night signals nothing; the default is raised as the engine gaps close
and the reliability plan's target stays 80%.

Shards never assert the floor themselves: one shard holds a share of the
corpus, only the aggregate is the metric.

## Maintenance

- Rows are pinned to SHAs: a corpus only moves when someone moves it
  (a botched upstream rewrite must not silently change the metric).
- When adding a row: verify the app is at the repo root, boots without
  mandatory external services (no required postgres/redis), and builds from
  a plain dependency install. `expect` is a hint for the report, the
  detector is never forced to match it.
- **Fixture ideas** follow Nixpacks' `examples/` and Railpack's test cases
  (both MIT; Nixpacks' LICENSE was fetched and read 2026-12-10). Only the
  ideas are reused — **no files are copied**. If anyone copies a fixture or
  a rule from there into this repo, the MIT notice must travel with it.
