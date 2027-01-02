# Changelog

All notable changes to this project will be documented in this file.

## [Unreleased]

### Added
- Backups: two more sources. `project_files` archives a host directory (the
  stack's project directory) without `.env` / `.env.*` files; `image` saves a
  local docker image (`docker save` / `docker load`). First step of the
  whole-stack backup.
- `stacker backup stack plan`: the whole-stack backup layout of a deployed
  stack (database dumps, volumes, project files, chosen images) and what it
  leaves out, from the agent's report. Reads only.
- Project backup (whole-stack backup runs): `stacker backup project add|list|run|runs|delete`
  and `/api/v1/backups/projects`. A project backup run backs up every item of the
  layout, records a manifest and is `completed`, `partial` or `failed`;
  retention keeps or prunes whole project backup runs on the project backup's schedule.
- Backups: a dump of an empty volume ends as `empty` (a warning), not
  `failed`.
- Backups: every archive is uploaded with metadata the storage keeps next
  to it (what it is: run, item, source, target; no secrets), and a finished
  project backup run's manifest is stored next to its archives
  (`manifestFileId`), so a restore can work from the storage alone.

### Fixed
- Backups, volume: a dump of an empty or missing volume fails instead of
  storing an empty archive (docker creates a missing volume on `-v`); volume
  targets must be docker volume names. `project_files` uses `--mount
  type=bind`, so a missing directory fails instead of being created.
- Cloud firewall: `deploy.cloud.public_ports` is now the complete list of
  ports opened at the provider edge. Host-published service ports (an
  ollama `11434:11434`, an n8n `5678:5678`) were opened on top of it.
  Stacks without `public_ports` (web UI) still open their app ports.
- Backups, mongo: dump and restore authenticate as the image's root user;
  on an official `mongo` image with `MONGO_INITDB_ROOT_USERNAME` every dump
  failed with `listDatabases requires authentication`.
- Backups, mysql and mongo: `--database` dumps only that database (it was
  ignored; every database was dumped).
- Backups: a run's `startedAt` is set when the agent takes the dump.
- `GET /api/v1/backups/jobs` (`stacker backup list`) without a project lists
  all the user's jobs, disabled ones too.

## [0.3.14] — 2026-12-30

Upgrade notes:
- Backups need `BACKUP_TOKEN_URL`, `BACKUP_TOKEN_SCOPE`, `BACKUP_CLIENT_ID` and
  `BACKUP_CLIENT_SECRET` in the server environment (and in `stackermq`);
  without them a backup trigger answers an error instead of queuing.
- Four migrations: two Casbin-only (`casbin_internal_deploy_app_state`,
  `casbin_registry_auth_image`) and two that replace the nightly cleanup
  functions (`server_cleanup_live_deployment`,
  `project_cleanup_keeps_marketplace_sources`).
- Backups end to end need a status agent with the per-run token
  (`trydirect/status#173`).

### Added - backups: per-run storage token (#514, #515, #516)

- Stacker mints a short-lived storage token per backup or restore run and
  sends it in the command (`backup_token`); the agent no longer needs
  long-lived storage credentials. The token is removed from the stored
  command in every final state.
- `BACKUP_TOKEN_SCOPE` selects the token's audience.

### Added - set up backups from the CLI (#519)

- `stacker backup destination add|delete` and
  `stacker backup job add|show|update|enable|disable|delete`. Before, a
  destination and a job could only be created with a raw REST call.
- `job add` takes the project from the deployment lock and, with
  `--service <compose service>`, resolves the container name through the agent
  (the matching `stacker agent status` uses); `--target` takes a name as is.
  `--destination` accepts an id or a name.

### Fixed - postgres backups authenticate as `$POSTGRES_USER` (#518)

- `pg_dump` / `pg_restore` ran without `-U`, as the OS user `root`, and failed
  with `role "root" does not exist` on the official postgres image.

### Fixed - backup restore and retention

- A restore carries its `run_id` and marks the run `restored` (#513).
- The storage file id (`<account>/<device>/archives/<name>`) is
  percent-encoded in restore and retention-delete URLs; a raw `/` split it
  across path segments and missed the route (#517).

### Added - production deploys from previews

- `GET /api/internal/deploy-app/{command_id}`: the state of an internal
  `deploy_app` command (#506).
- `deploy-app` checks with the user's registry credential that the image tag
  was pushed, and fails with the image name before anything is provisioned
  (#508).

### Fixed

- The internal deploy-app lowercases the image namespace and repository;
  Docker rejects upper-case path components (#507).
- `POST /server/ssh-key/validate-all` runs its SSH checks with bounded
  concurrency; unbounded, a user with many server records exhausted the open
  file limit and other routes failed. Records that share an IP are marked
  (#509).
- Nightly cleanup: only a live deployment keeps a stale server record (before,
  any old deployment kept it forever) (#510), and the source project of a
  marketplace template is never removed (#511).

### Security

- A suspended account (pending deletion) is read-only: writes are refused
  server-side, not only by a client redirect (#512).

### Security - command secrets are removed in every final state (#505)

- `git_token`, `env_vars` and `registry_auth` are removed from the stored
  command parameters on every transition to a final state: the agent's report
  (accepted, or refused as invalid), a cancel, and a new stale-command sweep.
  Before, only `git_token` of a `build_release` was removed, and only after an
  accepted report; the runtime env and the registry credential stayed forever.
- New background sweep (every 5 minutes): `build_release` and `deploy_app`
  commands still `queued` or `sent` 180 minutes after their last status change
  are marked `failed` (`error.message` = `expired: no result from the agent in
  time`), leave the queue and lose their secrets.

## [0.3.13] — 2026-12-24

### Security - secret values no longer leave through read surfaces (#473, #475)

- The agent snapshot, the server logs, MCP `list_project_apps` and
  `GET .../apps` returned stored app env secrets in clear while the endpoints
  next to them redacted. All four now mask them.
- Masking by value shape, on top of masking by key name: a secret inside the
  value of a key no name heuristic recognises is masked too. This covers URL
  userinfo passwords (`DATABASE_URL=postgresql://user:password@host/db` and
  any other scheme; scheme, user, host and path stay readable), `password=` /
  `token=` / `sig=` pairs in DSNs and query strings, PEM private key blocks and
  well-known token shapes (GitHub, Stripe, Slack, AWS, Vault, JWT). It applies
  to the env and config reads, the command read APIs, the agent snapshot and
  MCP.
- Saving masked material back is safe. `POST .../apps` (`config_files`,
  `environment`) and `PUT .../apps/{code}/env` put the stored value back
  behind a `[REDACTED]` marker. A URL keeps its stored password only when
  scheme, user and host are unchanged; otherwise the save is refused with
  `422 re-enter the password for: ...` and nothing is written.
- Known limit: a password that contains an unencoded `@` followed by `/` is
  indistinguishable from a URL path and may be masked only in part. Encode
  such passwords (`%40`, `%2F`).

### Fixed - one deploy no longer rewrites the IP of every server in the project (#477)

- The deploy progress listener updated `srv_ip` of every server row of the
  project, so other rows showed the IP of the machine just deployed. It now
  updates one row: the one that the cloud provider confirms has the reported
  IP. When no row or more than one row matches, nothing is written.
- New column `server.provider_server_id`: the cloud provider's id for the
  server. It is stored at creation (clone and API deploy) and learned once
  for older rows when name and IP both match. Matching a server to the
  provider uses this id first, and the name only for older rows.
  `PUT /server/{id}` does not change it.
- A deploy that fails validation right after creating its server row
  removes that row again. A row that existed before the deploy is never
  removed.

### Added - delete a cloned VM: `DELETE /api/v1/deploy/clone/{provider_server_id}` (#469)

- Deletes, in one call, a server created by `POST /api/v1/deploy/clone`:
  the cloud server, the firewall the clone created and the platform records.
  `?dry_run=true` shows what would be deleted.
- Only the owner can delete, and only a server the clone route created:
  every other case gets the same `404`. Servers cloned before this release
  are not covered and stay manual.
- Before deleting, the cloud server's labels are checked against the platform
  records. Billing is settled before the records are removed, and a repeated
  call finishes an interrupted delete.
- `DELETE /server/{id}` refuses such a server with `409` and points to the
  new route.

### Added - internal endpoint: the project for a git repository (#472)

- `POST /api/internal/projects/by-git-repo` (service-to-service,
  `x-internal-key`) returns the user's project that tracks a GitHub
  repository. With `create_if_missing` it creates an empty project when none
  exists. Several matches return the candidates and never create one.
- Only projects the user owns are considered. The route fails closed when
  the internal key is not configured.

### Upgrade notes - new environment variables and migrations

- All new variables are optional; unset keeps the previous behaviour.
  - `METRICS_TOKEN` (#478): when set, `/metrics` and `/health_check/metrics`
    require `Authorization: Bearer <token>`. Give the scraper the token
    first, then set the variable.
  - `CORS_ALLOWED_ORIGINS` (#481): comma-separated `scheme://host[:port]`.
    When set, only the listed origins get CORS headers.
  - `PLAN_LIMITS_ENFORCE` (#490, #495): default `false` (log-only).
- Migrations (Casbin rules only): `20261222140000_casbin_internal_build_release`,
  `20261223093658_casbin_user_registry_auth`,
  `20261223121919_casbin_internal_deploy_app`.

### Security - pentest follow-ups (#478, #479, #480, #481, #486, #488, #497)

- `/metrics` and `/health_check/metrics` can require a bearer token
  (`METRICS_TOKEN`, constant-time compare) (#478).
- Template authors can no longer set `required_plan_name` on create, update
  or resubmit; the field is ignored there and only admins set it (#479).
- Template `short_description` must be plain text: a value with HTML tag
  syntax is refused with `400`, never rewritten. Stored rows are not
  changed (#480).
- Optional CORS origin allowlist (`CORS_ALLOWED_ORIGINS`) (#481).
- MCP `get_vault_config` and `get_docker_compose_yaml` refuse service keys
  (`_registry_auth`, `*_env`, `*_configs`, any `_`-prefixed key) before any
  lookup, so registry passwords and rendered env bodies no longer reach the
  tool output (#486).
- The MCP WebSocket handshake refuses a foreign `Origin` with `403` before
  the upgrade (cross-site WebSocket hijacking) (#488).
- MCP `tools/list` shows only the tools the caller's role may call (#497).

### Added - plan limits at deploy, log-only by default (#490, #495, #496)

- Deploy paths evaluate the user's plan limits: project deploy, saved
  deploy, command auto-create, clone, marketplace install and MCP
  `start_deployment`. These customer paths now require a user token.
- `PLAN_LIMITS_ENFORCE=false` (default): an exceeded limit or an unavailable
  user service is logged and the deploy continues. `true`: an exceeded limit
  returns `403`, an unavailable user service `503`.
- Verified GitHub webhook redeploys have their own entry point: allowed and
  logged in log-only mode, refused when enforcement is on (#495).
- Known limit: the limit check and the deployment insert are not atomic; two
  concurrent deploys at the last free slot can both pass.

### Added - user registry credentials (#487, #491, #499, #500)

- `PUT/GET /api/v1/registry-auth`: one registry credential per user, stored
  in Vault only. Both answer metadata (`registry`, `username`), never the
  password (#487).
- `deploy_app` uses it as a fallback: the command's own `registry_auth`,
  then the deployment's stored credential, then the user's (#487).
- Saving probes the registry the way a pull authenticates: a credential the
  registry rejects is refused and stored nowhere, an unreachable registry is
  stored and marked `access: unreachable` (#491).
- The Stack Builder Docker Hub fields of an image feed the same credential;
  the registry is derived from the image reference (`docker.io`, `ghcr.io`,
  ...). `dockerhub_password` is no longer stored in project metadata, and
  the project read API masks it, also in rows written earlier (#499).
- Internal errors on these paths answer a generic `500`; the detail goes to
  the server log only (#500).

### Added - internal endpoints for production releases (#483, #484, #485, #498)

- `POST /api/internal/build-release` and
  `GET /api/internal/build-release/{command_id}?user_id=` (service key):
  queue the agent's `build_release` command on a user's deployment and read
  its state. The request is validated before anything is stored; users
  cannot queue `build_release` through the public enqueue route; the
  repository token is removed from the stored command once the agent
  reports (#483).
- The build env carries the service secrets of every enabled app of the
  project; server-scoped secrets are never used (#484, #485).
- `POST /api/internal/deploy-app` (service key): queues `deploy_app` on the
  owner's production deployment with the image named by the user's registry
  credential and the release SHA (#498).

### Tests

- Every test spawn path honours the `PG*` database environment, so the
  integration tests reach the CI database. The CLI test job timeout is now
  35 minutes (#474).

### Added - `stacker preview check`: run and probe the stack locally (#462)

- Generates `.stacker/`, builds, starts the stack, finds the app's host port
  from Docker and sends `GET /`; any HTTP answer within 90 seconds passes,
  as a hosted preview does. On failure it prints the last 30 lines of the
  app's log. Tears the stack down unless `--keep`. Exit code 0 on success.
- Works with a pinned host port (`"3000:8000"`) and with a container-only
  port (`"8000"`, the host port chosen by Docker).

### Added - `stacker config validate --preview` (#467)

- Warnings for configs that build on a developer machine but fail on a clean
  one that has only the project's files and env files:
  - `W005` an `external` network in the compose file of `deploy.compose_file`;
  - `W006` a `${VAR}` / `${VAR:?}` with no value in the env files;
  - `W007` a php-fpm app with nothing serving HTTP;
  - `W008` a bind mount from outside the project or an absolute path;
  - `W009` `app.image` with a fixed tag and no build: the code under review
    would not be built.
- Warnings only: validation does not fail on them.

### Added - JSON Schema for `stacker.yml`: `stacker config schema` (#463)

- Generated from the parser's own structs and committed as
  `schemas/stacker.schema.json`; a test fails when the two disagree.
  Unknown keys are rejected, so a misspelled field shows up in the editor.
- Files written by `stacker init` start with a `yaml-language-server`
  `$schema` line.
- A root `volumes:` key is accepted but marked deprecated: it was documented
  and never read; named volumes are declared from service mounts.

### Fixed - the agent bundle keeps server-side `${VAR}` references (BUGS #73, #460)

- `${VAR}` values in `app.environment`, `services[].environment` and the
  top-level `env:` are left for the server to resolve (Vault secrets) instead
  of failing locally with `Environment variable not found`. A kept reference
  with no local value prints one line naming where to set it on the server.
- The `Environment variable not found` error now names the YAML path of the
  reference and the files that were consulted.

### Changed - `/health_check` returns only the overall status (#464)

- The body is `{"status": "healthy|degraded|unhealthy"}`; `version`,
  `uptime_seconds` and `components` are gone, component failures go to the
  server log. HTTP codes unchanged (200 healthy/degraded, 503 unhealthy).
  Anything that read `components` or `version` must use `status` or the code.

### Added - dependency table in the server log and `console debug health`

- At startup the server checks every dependency (database, Redis, RabbitMQ,
  Vault, User Service, Install Service, Docker Hub) and prints one table to
  the log: status, response time, reason and address, credentials stripped.
  The public `/health_check` shows only the overall status, so this is where
  to look when it says `degraded`.
- `console debug health` prints the same table on demand, from inside the
  container: `docker exec <container> ./console debug health`.

### Fixed - `install.sh` verifies the binary it installed

- The "Verification" line ran the first `stacker` on `PATH`, so an older
  copy (Homebrew, cargo) reported its own version after a successful install.
  It now runs `${INSTALL_DIR}/stacker --version` and warns when another
  `stacker` comes first on `PATH`.

### Docs

- `SKILL.md`: a Previews chapter - what a preview runs and a checklist (#468).
- `BUGS.md` #74: the health check's Docker Hub probe answers 404 (#465).

## [0.3.12] — 2026-12-15

### Fixed — an unreachable Stacker API no longer reports a failed deployment (BUGS #71, #459)

- Every command that talks to the Stacker API reported a transport error as
  `Deployment to <target> failed: Stacker server unreachable: …`, even
  `agent status`, which deploys nothing. It now reads
  `Stacker server unreachable (<base url>): <cause>. Check your network, or the
  Stacker API URL …`. Exit code unchanged (1).

### Fixed — `deploy --dry-run` to a server target works without a login (BUGS #72, #459)

- A server dry run never calls the Stacker API, yet it demanded
  `Login required for server deploy`. It now runs without a login and still
  uses a valid token when there is one. A cloud dry run still requires a
  login: it selects cloud credentials from the API.

### Fixed — the pinned `deploy.deployment_hash` wins regardless of the shell environment (BUGS #70, #455)

- The pin is read from the raw `stacker.yml`, without `${VAR}` substitution.
  Before, a shell missing any `${VAR}` the file references made the full
  parse fail silently, the pin became invisible, and a stale
  `.stacker/deployment-<target>.lock` decided which deployment a command
  used. A pin that itself contains a `${...}` placeholder is rejected with a
  clear message.
- A `stacker.yml` that cannot be parsed is an error naming the file and the
  cause, never a silent fallthrough to the lock files.
- When the pin overrides a lock that points elsewhere, one warning names
  both: `warning: stacker.yml pins <pin>, but .stacker/deployment-<target>.lock
  points to <hash> - using the pin`.
- Every implicit choice prints `resolved deployment <hash> (from ...)` on
  stderr (agent commands, `status`, `deployment state|events`,
  `secrets push`/`resolve`).
- `deployment state|events|plan|rollback --pinned` without a pin keeps its
  newest-deployment fallback, now with a warning.

### Fixed — config edits keep the comments in `stacker.yml` (BUGS #69, #453)

- `deployment use` / `deployment use --clear`, `config setup server`,
  `config unlock` and `--lock` / `config apply-lock` no longer rewrite the
  whole file through a YAML round-trip that dropped every comment. A scalar
  under a top-level section (such as `deploy.deployment_hash`) is one added,
  replaced or removed line; other changes re-render only their own top-level
  section. The result is parsed back and compared with the intended
  document, and on any mismatch the previous full rewrite is used, so the
  written value is never wrong.

### Added — opt-in Status Panel agent bootstrap for clones (#441)

- `POST /api/v1/deploy/clone` accepts `agent_bootstrap: bool` (default
  `false`; without it nothing changes). With it, a background task gives the
  clone its own Status Panel agent identity, so `stacker agent status
  --deployment <hash>` shows a heartbeat without manual SSH.
- The host key is pinned on first use and verified on every later
  connection; the panel's `.env` is written by the contract its image
  publishes (`my.stacker.config_contract`); generated fields such as the
  panel password are minted on the box and never pass through Stacker;
  `VAULT_TOKEN` is never written. The box is inspected before an agent
  identity is issued.
- Progress is visible in the deployment status:
  `metadata.agent_bootstrap.state` and the status message ("agent
  connecting" → "agent connected" / "agent bootstrap failed: <reason>").
- Agent registration is a service callable without HTTP; the
  `POST /api/v1/agent/register` handler is a thin wrapper over it.

### Added — clones report `stacker_server_id` and get the default Status Panel NPM credentials (#445)

- The clone response carries `stacker_server_id`, the id of the clone's
  server in Stacker's inventory (the id the Status Panel resolves its NPM
  credentials by). `server_id` keeps the cloud provider's id. The key is
  omitted when the inventory insert failed.
- A clone with managed Nginx Proxy Manager and a Status Panel seeds the
  default panel NPM credentials exactly as a regular deploy does (shared
  code and condition).

### Added — `GET /api/v1/agent/panel-password/{deployment_hash}` (#449, #451)

- The owner of a deployment can read its Status Panel password. User roles
  only (no agent, no anonymous access); a foreign or unknown hash answers
  `404`. The value is read from Vault on every request, sent with
  `Cache-Control: no-store`, and never logged or audited.
- Every outcome is audited (`panel_password_disclosed`, `_denied`,
  `_unavailable`) with the client's real IP.
- The route is classified in the security route matrix and covered by the
  IDOR sweep.

### Added — stacker-plan: Python provider and wider detection (#431, #436, #438–#440, #442, #448)

- Python plans: pip / poetry / uv by lock file, Flask / FastAPI / Django /
  plain entry points (searched in the code, `Procfile` first),
  gunicorn / uvicorn. Multi-stage images: the compiler, headers and git stay
  in the builder stage; the default Python is 3.12.
- Detection: SvelteKit is planned as an SSR server (not a Vite SPA), Vue CLI
  and `astro.config.ts` are recognised.
- Node: `node_modules/.bin` is on the `PATH` of the server command (fixes
  `next start: not found`); the default image is the pinned Node 22 LTS
  instead of the floating `lts` tag.
- A nightly corpus job builds and runs 33 pinned open-source repositories
  through detect → plan → `docker build` → `docker run`, with a regression
  floor of 75% (#432, #434, #437, #447).
- stacker-plan is a separate workspace crate; the `stacker-cli` binary does
  not depend on it yet.

### Changed — stacker-plan 0.3.0 (breaking): `Detection` is `#[non_exhaustive]`

- `Detection` gains a public field (`has_requirements_dir`) and is now
  `#[non_exhaustive]`: build it with `detect()`, not a struct literal. Reading
  its fields is unchanged. Future facts are no longer breaking changes.

### Fixed — stacker-plan 0.3.0: generated Dockerfiles build with the classic builder

- A Python plan with a `requirements.txt` no longer emits
  `COPY requirement[s] requirements/`. When the repository had no
  `requirements/` directory, BuildKit skipped the empty glob, but the classic
  builder (`DOCKER_BUILDKIT=0`, the fallback of some compose setups) failed
  with `COPY failed: no source files were specified`. The plan now emits
  `COPY requirements/ requirements/` only when detection sees the directory
  (it has entries, or `requirements.txt` includes a file from it with
  `-r`/`-c`), via the new `Detection::has_requirements_dir`.
- The remaining optional-glob `COPY` lines are kept: each names a file
  detection guarantees (`package.json` for node, `uv.lock`/`poetry.lock`
  for uv/poetry, `requirements.txt` for pip), and the classic builder
  accepts a multi-source `COPY` when one source matches.
- New ignored test `generated_dockerfiles_build_with_the_classic_builder`
  builds every generated plan with `DOCKER_BUILDKIT=0`.

### Fixed — the status panel's .env no longer ships the build box's identity

- The bake cleans the status panel (a platform service in its own Compose
  project) by the `config_contract` its image publishes in the
  `my.stacker.config_contract` label: `provided` and `generated` fields are
  blanked in its `.env`, the same rule the stack's own `.env` follows, and
  its containers are recreated so the values also leave the container
  config the snapshot carries. The containers are then read back, and a
  protected value still set stops the bake (named, never printed).
- The bake stops, before changing anything on the box, when the status
  panel's image has no contract label, the contract does not parse or
  protects nothing, or its compose sets a protected key in `environment:`.
  Deploy a fresh build box with a current status panel image and bake that.
- Before, the panel's `.env` reached every clone unchanged: the build box's
  agent id and token, deployment hash, Vault token and panel password.

### Fixed — a baked snapshot starts its stack on a clone's first boot

- The bake now installs and enables `stacker-compose.service` on the build
  box before the snapshot (finalize step "boot unit"), with its working
  directory set to where the deploy put the stack. A clone's cloud-init
  restarts that unit to copy `/etc/stacker/env` into the compose's `.env` and
  run `docker compose up -d`. Before, the unit came only from an Ansible role
  the install flow did not run, so a clone booted with the stack stopped
  (the bake tears it down) while the bake reported success.
- The bake fails before the snapshot when the unit cannot be enabled or the
  box has no `/usr/bin/docker` with the compose plugin.
- Finalize ends with `sync`. The snapshot images the running disk seconds
  later, and without a flush the freshly written unit reached the image as an
  empty file, which systemd treats as masked.

### Improved — CI: the Rustfmt and Clippy gates actually run (#456)

- The Rustfmt and Clippy steps used `actions-rs/toolchain` with `command:` /
  `args:`, inputs that action ignores, so both were always green without
  checking anything. They now call `cargo fmt --all -- --check` and
  `cargo clippy --all-targets -- -D warnings` directly; Rustfmt runs before
  the build. The BDD suite no longer runs after an earlier gate failed.
- The existing formatting and Clippy findings (rustc 1.100) are fixed.

## [0.3.11] — 2026-12-09

Only the entries written before this release are listed; the section is
incomplete. 0.3.10 has no entries.

### Added — Deploy pipeline step selection: `--only` / `--from`

- `stacker deploy --only <step>` runs a single pipeline step — `validate`,
  `generate`, `pre-build`, `deploy` or `post-deploy` — instead of the full
  deploy; `stacker deploy --from <step>` runs from that step through the end
  of the pipeline (`prebuild`/`postdeploy` spellings are accepted).
  `--only-step` is a visible alias of `--only`.
- A failed deploy prints its own resume command —
  `deploy failed at step 'X' — continue with: stacker deploy --from X` —
  and `stacker status` shows the same line while a step is pending. Step
  progress is keyed on the deploy's input fingerprint (stacker.yml, env
  file, compose file and hooks), not on the per-run deployment hash, so
  re-running unchanged inputs resumes instead of starting over.

### Added — `stacker apps` and `stacker services`: the deployment's own inventory

- `stacker apps` (alias `list-apps`) lists the apps of the deployment — the
  same list the `stacker agent add`/`update` guards check. Remote stacks
  read the agent snapshot; a local stack falls back to its compose
  services.
- `stacker services` (alias `list-services`) lists the docker services of
  the deployment with container state — including stopped and
  not-created ones.
- Inventory ("what is in my stack") is now distinct from the catalogs of
  what can be added: `stacker templates` (alias `catalog`) lists
  marketplace application templates, `stacker service list` lists service
  templates.

### Added — `stacker agent add`, `update`, `deploy`: verb triad for apps

- `stacker agent add <app>` adds an app this deployment does not have yet
  and refuses an existing name (listing the apps it knows).
- `stacker agent update <app>` updates an app this deployment already has
  and refuses an unknown name (listing the apps it knows).
- `stacker agent deploy <app>` is the create-or-update default and the
  canonical command; `--new-app` keeps its explicit add opt-in.

### Improved — Aliases and naming

- `stacker agent deploy-app` is now a hidden compatibility alias of
  `stacker agent deploy`.
- `--env` accepts the visible alias `--environment` everywhere it selects
  an environment/profile: `deploy`, `sync`, `service deploy`,
  `secrets push`, `agent deploy|add|update`.
- `stacker templates` no longer answers to the `apps` alias — that name is
  the deployment's inventory now (`catalog` remains).
- Hints that pointed at `stacker agent deploy-app`, or at a
  `stacker agent apps` command that never existed, now say
  `stacker agent deploy` and `stacker apps`.

## [0.3.9] — 2026-11-16

### Fixed — `stacker init --with-proxy` no longer generates the retired `nginx` type

- `stacker init --with-proxy` writes `proxy.type: nginx-proxy-manager`
  (the supported set is `nginx-proxy-manager`, `caddy`, `traefik`), and the
  generated config template documents that set.

## [0.3.8] — 2026-11-16

### Fixed — `stacker find` price column and proxy service dependency

- `stacker find` separates the price from the billing cycle again: the plan
  cell no longer glues `$7.00` to `deployment_daily`.
- A `proxy:` block's synthesized service now depends on a service that
  exists instead of the hardcoded `app`, so proxies work with any app
  service name.

### Fixed — Docs: `proxy.type` documents the supported set

- `STACKER_YML_REFERENCE.md`, `README.md` and `SKILL.md` no longer present the
  retired `nginx` proxy type: examples use `nginx-proxy-manager`, `caddy` is
  documented in the `proxy.type` table, and the auto-detection list matches
  the code (NPM, traefik, caddy, then plain nginx only as an existing proxy
  to connect to). The AI config prompt lists the supported set as well. The
  `nginx` value still parses for existing config files.

### Fixed — Marketplace vendor profile safety

- The public vendor profile derives `avatar_url` from the account email via Gravatar (identicon) and ignores the client-supplied value; a migration clears stored non-Gravatar URLs.
- `website_url` on a vendor profile now rejects non-http(s) schemes before it is rendered into a link.

### Fixed — Fail-closed configuration and OAuth

- A configuration file that does not parse stops the service instead of silently starting on defaults; with no configuration file at all, defaults still apply.
- OAuth refuses the token when the auth server is unreachable, at any address — the loopback/localhost test-user fallback is gone.

### Fixed — Quick Deploy clone

- A root admin may smoke-clone an unpromoted bake (`channel: "unstable"`), matching the access that already allowed `POST /api/admin/bake`.

### Fixed — Website blog serving

- `stacker.my/blog` and its article URLs serve the blog pages again: the website image no longer runs `serve` in SPA mode, which rewrote every blog path to the landing page.

### Fixed — Website blog links and asset caching

- The blog index's article and Blog links work from `stacker.my/blog`: they are root-absolute, so they no longer resolve against `/` when the page is served without a trailing slash.
- Built HTML references `styles.css` and `main.js` with a content-hashed `?v=`; CDN and browser caches can no longer keep serving the previous stylesheet across deploys.

## [0.3.5] — 2026-10-19

### Added — Managed server billing

- Quick Deploy Managed servers record usage per server with daily rates, day-by-day reports, a meter sweeper, and suspension of unpaid VMs; clone bills the Managed server before it runs.
- The User Service connector reports Managed server usage and billing events; internal endpoints expose the usage data.

### Added — Teams and roles

- Share projects with members and invite them by email; the owner decides whether members get server access.
- Members can list the project's servers and see their own deployments; the User Service learns which role a user holds on a deployment; a root-role user is treated as admin regardless of `/me` order.

### Added — Configuration and services

- `config_contract` fields accept `pattern` and `max_length`; `length` now means exactly that length.
- `stacker.yml` services support `restart`, `entrypoint`, `profiles`, `aliases`, `deploy`, `cap_add`, `cap_drop`, and `devices`; `deploy.replicas` accepts a `${VAR}` reference or a device count.

### Added — Marketplace and bake

- Start a bake from the API (`POST /api/admin/bake`); the bake is built in CI and shipped in the Docker image, picks its build box by Hetzner `server_id`, and records the server type that `validate` returns with the rates.
- Quick Deploy is plan-independent: no Pro check on the one-click path.

### Fixed — Security and authorization

- Admin service JWT signatures are verified; agent routes respond 401 instead of 500; deployment, project, cloud, and command ownership is checked across the API and marketplace purchase tokens must be plain.
- A marketplace resubmit no longer silently makes a stack free, and the free-deploy access gate is closed.

### Fixed — Deploy correctness

- Failed deploys exit 1 and print the failure verdict once; `config validate` fails on error-severity issues; unknown fields in `app:` are denied.
- Generated compose bind mounts resolve against the project root; host IPs of loopback port mappings stay in the deploy payload and off the internet; Hetzner availability reads from `server_types.locations`; preflight expands port ranges and resolves `${VAR:-default}` before probing.
- Destroy reports a remote stack instead of "absent" and never tears down under a guessed project name; a fresh box does not boot without its schema.

### Improved — Operations and CI

- Vault health checks use the same TLS settings as the Vault client; admin notifications cover verification-status changes and unapprove reasons; CI frees `target/debug` before the release build; `casbin_admin_template_update` has its own migration version.

## [0.3.4] — 2026-09-24

### Added — Marketplace config contracts

- Added volume policy declarations to `config_contract` and preserved them through serialization and baking.
- Kept config contracts intact during project synchronization and marketplace template updates.

### Fixed — Build and configuration safety

- Prevented secrets from being embedded in baked snapshots by parameterizing protected environment values.
- Hardened build-box sanitization and rejected empty service and proxy routing declarations.
- Corrected healthcheck command serialization and preserved configuration structure during updates.

### Improved — Release builds

- Reused CI-built binaries for release images to avoid redundant builds.

## [0.3.3] — 2026-09-18

### Added — Chat session management

- Added chat session endpoints with archive and per-message encryption.
- Added Casbin RBAC rules for `/api/chat` routes.

### Added — Agent hardening & ownership

- Enforced per-tenant ownership on `/v1/agent` routes.
- Agent tokens now verified against a stored digest instead of round-tripping Vault.
- Agent authentication fails closed on Vault errors.
- Agent registration requires the service key; marketplace registration returns 501.
- Accept aggregate `all_health` report from agents for container status.
- Return `project_id` in agent snapshots and one-click clone endpoint.
- Container scope classified from Docker label, not container name.
- Moved `rotate-token` from the console binary to the CLI (`stacker agent rotate-token`).

### Added — Marketplace field policy & secret federation

- Added `config_contract` field-policy support (`fixed`/`editable`/`generated` + types: `hex`, `alphanumeric`, `uuid`, `derived_jwt`).
- At publish, `generated`-field values are stripped from the stored `stack_definition` (fail-closed).
- `derived_jwt` fields signed on cloned boxes via HMAC.
- Config contract federated to the User Service.
- Added `backfill_field_policy` one-shot tool to re-gate the existing catalog.
- Policy-driven `generate-secrets.sh` reads `mutability:generated` field policy instead of hardcoding `openssl rand`.
- Added `DisplayType` enum and `display` field to `FieldPolicy`.

### Added — Project synchronization & one-click deploy

- Added `stacker sync` to synchronize declarative project and app configuration
  with Stacker without creating a deployment, contacting a target server, or
  starting containers.
- Added `stacker sync --verify`, `--json`, `--env`, and `--deployment` options.
- Added `PUT /api/v1/project/{id}/sync` for authenticated project configuration
  synchronization.
- Added centralized sensitive environment-name redaction and validation for
  marketplace asset and seed-job metadata.
- One-click clone now registers the server in inventory and creates a cloud firewall.
- One-click clone seeds `project_app` records for the Applications panel.

### Added — Deployment lifecycle & cleanup

- Added `deployment_container` table to track containers per deployment (replaces name inference).
- Added deployment container sweeper for stale containers.
- Added stale project and server cleanup with notification (`cleanup-notify` binary).
- Added scheduled audit-log cleanup cron job.
- Added env size validator.

### Added — Security & infrastructure

- mTLS for Vault access; Vault client reports missing CA.
- `yaml_quote` now escapes control characters (`\n`, `\r`, `\t`).
- Docker preflight check (`docker info`) before deploy.
- New `W003` warning: `deploy.server.ssh_key` silently ignored on cloud deploys.

### Fixed — SSH key authorization

- Cloud deploy now fails when SSH key cannot be stored (was a silent warning).
- Cloud deploy fails when no SSH access is verified after provisioning.
- SSH key authorization retried while the VM boots; both Vault-managed and user keys authorized independently.
- User's configured SSH key from `deploy.cloud.ssh_key` authorized through the correct endpoint.

### Fixed — CLI & config

- Fixed `server --dry-run` no longer runs a real Docker deploy (#238).
- Fixed 500 on `PUT /cloud/{id}`: owner set before conversion.
- Fixed #251: escape env/label values so multiline config survives YAML.
- Ports validated by range, not by digit count.
- Port values in `stacker.yml` handled correctly when unquoted.
- Healthcheck `test` field emitted in the form docker compose expects (CMD list vs CMD-SHELL).

### Fixed — Database & migrations

- Fixed migration version collisions breaking CI.
- Guard optional cron job lookup to prevent panics.
- Reconcile audit-log cleanup cron after extension install.
- Restored `sqlx prepare` with missing `config_contract` field.

### Fixed — Auth & Casbin

- Added missing Casbin rules for admin `detect-secrets` endpoint.
- Agent auth accepts both Vault response shapes for the token.
- Credentials tests no longer read the developer's own config.

### Fixed — Marketplace BDD

- BDD marketplace analytics fixtures: cast `template_id` to UUID.
- BDD marketplace scenarios: seed `source_project_id` + deployment.

## [0.3.2] — 2026-08-26

### Added — Container-health monitoring & alerts (`stacker monitor`)

- New `stacker monitor` command: watches the deployment's live container health
  (via the Status Panel agent) and raises an alert when a container is not
  running, then again when everything recovers. Edge-triggered — it notifies
  once per transition, not on every poll.
- `stacker monitor --once` runs a single check and exits (cron-friendly);
  without it, the command loops on an interval. `--interval <seconds>` overrides
  the configured poll interval.
- New `monitoring.alerts` block in `stacker.yml` configures the alarm:

  ```yaml
  monitoring:
    alerts:
      interval: 60          # poll interval, seconds (default 60)
      on_recovery: true     # also notify when containers recover (default true)
      target:
        terminal: true                                   # terminal + desktop notification
        # url: "https://ntfy.example.com/alerts"         # or: HTTP webhook
        # method: POST
        # pipe: oncall-notify                            # or: run a declared pipe (deferred)
  ```

- Alert state is persisted to `.stacker/monitor.state`, so `--once` invocations
  stay edge-triggered across cron runs.
- The alarm logic lives in a new, dependency-free `health-monitor` crate (pure
  health evaluation + transition detection), reusable by the CLI and, later, the
  agent.

### Added — Declarative pipes (Infrastructure-as-Code)

- New `pipes:` block in `stacker.yml` declares pipes as committable config
  (name, source/target, endpoints, fields, trigger, retry, handlers) — the
  same surface as the `pipe create` flags, now version-controllable.
- `stacker pipe diff` compares the declared `pipes:` against what is deployed
  and prints a plan: `create` (declared, not deployed), `update` (differs, with
  the exact field changes), `unchanged`, and `orphan` (deployed, not declared).
  `--json` for scripting; a clean tree reports "In sync".
- `stacker pipe apply` reconciles the declaration into the deployment: creates
  declared-but-missing pipes (template + instance) and, with `--prune`, deletes
  deployed pipes not in `stacker.yml`. `--dry-run` shows the plan without acting;
  re-running is idempotent.

### Added — Manual pipe endpoints & non-interactive `pipe create`

- `stacker pipe create` now accepts explicit endpoints, bypassing endpoint
  discovery entirely: `--source-endpoint "METHOD /path"`,
  `--target-endpoint "METHOD /path"`, `--source-fields`, `--target-fields`, and
  `--name`. This lets any app (or arbitrary HTTP endpoint) be piped — including
  apps whose APIs aren't at auto-discoverable paths — and makes pipe creation
  fully scriptable.

### Added — Pipe resilience: retry policy & lifecycle handlers

- `stacker pipe create` gained `--retry <n>`, `--retry-backoff-ms <base>`,
  `--retry-backoff-max-ms <max>`, `--on-failure <pipe>`, and
  `--on-success <pipe>`. These are persisted in the pipe's typed config
  (retry policy + handler references) so the runtime can honor them.

### Added — Reverse-proxy routing (traefik, caddy, nginx-proxy-manager)

- `proxy.type` now produces working routing for all supported proxies:
  Traefik via container labels, Caddy via a generated `Caddyfile`, and
  Nginx Proxy Manager via auto-created proxy hosts — all driven by
  `proxy.domains` (`{domain, upstream, ssl}`), which is now forwarded end-to-end
  to the Install Service.
- Proxies are **platform-managed**: the synthesized proxy service is stripped
  from the compose shipped to the server (deployed by its own role instead), so
  a `proxy:` block no longer double-deploys the proxy or collides on ports
  80/443/81.
- For `--target local`, the CLI now renders the proxy config file itself
  (`.stacker/Caddyfile`) so the bind mount is a real file locally.

### Fixed — Proxy config validation & port-conflict detection

- New `W003` warning: a `proxy:` block plus a service publishing the same
  ingress host port (80/443/81) is flagged as a likely conflict.
- Fixed `W001` host-port comparison to correctly handle the
  `ip:host:container` binding form (previously produced false positives and
  false negatives on loopback bindings).

### Fixed — SSH backup key saved during provisioning

- The local emergency SSH backup keypair is now saved the moment the server
  first appears during a cloud deploy's watch loop, instead of only after the
  watch completes. Interrupting the watch (timeout / Ctrl-C / network) no longer
  loses SSH access to a successfully-deployed server.

### Fixed — Remote compose cleanup

- Stripping a platform-managed proxy from the remote compose now also prunes the
  named volumes only that proxy used (e.g. `caddy_data`/`caddy_config`), instead
  of leaving orphaned top-level volume declarations.

### Added — Deployment command aliases and `--pinned` flag

- Added `stacker deployment status` as a visible alias for `stacker deployment state`.
- Added `stacker ps` as a visible alias for `stacker deployments`.
- `stacker deployment state` and `stacker deployment events` now default to the
  latest deployment from the server instead of the `deployment_hash` stored in
  the local `stacker.yml`. Use `--pinned` to read the hash from `stacker.yml`
  instead (the previous default behavior). The `--deployment <hash>` flag
  continues to take highest priority.

### Added — `stacker keys` and `stacker cloud keys` aliases

- Added `stacker keys` as a top-level shortcut for `stacker list clouds`.
- Added `stacker cloud keys` as a nested alias under the `cloud` command group.
- Both aliases dispatch to the same `ListCloudsCommand` and accept `--json`.

### Added — Remote project initialization via `--from-github`

- Added `stacker init --from-github <url>` (short flag: `-g`) to automatically
  generate a `stacker.yml` by cloning a GitHub repository into a temp directory,
  detecting the project type and compose-defined services, inferring healthchecks
  for infrastructure images (postgres, redis, mysql, mongo, rabbitmq,
  elasticsearch), and writing the config to the current directory.
  Accepts `owner/repo` shorthand and full `https://github.com/owner/repo` URLs,
  with optional `.git` suffix.
- `stacker init --from-github` also generates `.env.example` from detected
  environment variables, marking secret-looking keys (password, secret, key,
  token) as empty, and creates `scripts/generate-secrets.sh` for one-command
  local secret generation via `openssl rand -hex`.
- The remote init path reuses the existing local detection and config generation
  pipeline (`detect_workspace`, `ConfigBuilder`, `DockerfileBuilder`) unchanged —
  the GitHub clone is the only net-new I/O step.
- `.stacker/` artifact generation and cloud setup wizard are skipped for
  `--from-github` to avoid stale temporary-paths in generated artifacts.

### Added — Onboarding setup helpers

- Added `stacker config setup ai` to enable and update `ai.*` settings from the
  CLI, including Ollama-friendly `--provider`, `--endpoint`, `--model`,
  `--timeout`, and repeatable `--task` options.
- Cloud/server deploys now bootstrap missing `.env` files from adjacent
  `.env.example` files when compose or `stacker.yml` references them, using
  restrictive local permissions where supported.
- Cloud deploy `--key` and `--key-id` overrides are resolved through the active
  logged-in Stacker API before prompt selection, and non-interactive shells now
  receive actionable cloud credential guidance instead of hanging.
- Deploy validation now prints concise private registry credential guidance when
  images may require authentication and no registry auth is resolved.
- `stacker config validate` now points users to `stacker config fix` when it
  finds empty structural path fields.
- Cloud/server deploys now skip post-deploy server IP polling and local backup
  key installation after terminal paused/error statuses, avoiding repeated
  "server IP not yet assigned" retries after a failed installer run.
- Hetzner cloud deploys now normalize user-facing location aliases such as
  `nbg1` to installer-compatible datacenter values such as `nbg1-dc3` before
  publishing install-service payloads.
- `stacker config setup cloud` now suggests Hetzner `cx23` by default instead
  of older `cpx*` examples.
- Remote config bundles now keep compose `env_file` and bind-mount references
  project-relative so Docker Compose sees copied files under
  `/home/trydirect/project`.
- Cloud/server deploy output now lists config-bundle file mappings and rejects
  absolute config-bundle destinations before sending a deploy request.
- Deploy-time config files are now mirrored into the installer runtime-file
  contract so non-compose files such as `.env` are materialized before Docker
  Compose starts.

## [0.3.1] — 2026-07-15

### Fixed — CLI deploy & config bundling

- Deploy-time config files (bind-mount files and the env file) are now bundled
  on every cloud/server deploy, not only when a `deploy.environment` profile is
  selected. Previously, deploys without an environment silently shipped no
  config files.
- A synthetic fallback environment used when no profile is selected is no longer
  leaked into the deploy-time `environment` field sent to the server/installer.
- Bind-mount and `env_file` references in a generated `.stacker/` compose now
  resolve against the project root instead of the `.stacker/` output directory,
  fixing `config bundle referenced file does not exist: .../.stacker/./<file>`.
- Directory bind mounts (e.g. `./library`, `./assets`, `./config`) and sources
  that don't exist locally no longer block the deploy — they pass through and
  are created on the target host. `env_file:` entries remain strictly required.
- `config setup server`, `config unlock`, and `config apply-lock` now perform
  targeted, formatting-preserving edits of `stacker.yml`: they no longer reorder
  sections, drop keys not modeled by the CLI (such as `config_contract`), or add
  `null`/empty-collection noise. The `# @stacker-origin: marketplace` trust
  marker is preserved across edits.
- The `--lock` writeback and `config apply-lock` read `stacker.yml` raw, so
  `${VAR}` placeholders in unrelated fields are no longer resolved and baked into
  the written file.

### Changed

- `config setup server`, `config unlock`, and `config apply-lock` now ask for
  confirmation before rewriting `stacker.yml` and refuse to modify it in a
  non-interactive session rather than editing it silently.

## [0.2.8] — 2026-05-15
### Added — Configuration inventory, diff, check, and promotion planning

- Added `stacker config inventory --env <name>` to list effective configuration
  keys by app/service target and source without printing secret values.
- Added `stacker config diff --from <env> --to <env>` to compare local
  environment/profile inventories and report missing, target-only, and changed
  keys.
- Added optional `config_contract` support in `stacker.yml` and
  `stacker config check --env <name> --strict` to fail when required keys are
  missing from an environment.
- Added `stacker config contract suggest --env <name>` to generate a
  reviewable `config_contract` snippet from the current inventory.
- Added `--remote` support for `config inventory`, `config diff`, and
  `config check`, enriching target inventories with remote service secret
  metadata without fetching plaintext Vault values.
- Added `stacker config promote --from <env> --to <env>` to generate safe
  target placeholders for missing keys; secret values are not copied.

### Added — App-only deploy environment selection

- Added `stacker env [environment]` to show or persist the active deploy
  environment/profile in `.stacker/active-env`.
- `stacker agent deploy-app` and `stacker secrets push` now accept
  `--env <environment>` / `--environment <environment>` for one-off environment
  selection during app-only updates.

### Fixed — App-local compose env files for deploy-app

- `stacker agent deploy-app <app>` now reads
  `<app>/docker/<env>/compose.yml` when that app-local compose file exists and
  merges that app's service definition into the full project-level compose,
  instead of replacing the remote stack compose with a single-service file.
- App-local deploys now bundle only the target app-local config files while
  using the project-level compose as topology, so missing env/config files for
  unrelated services no longer block `deploy-app <app>`.
- App-local `env_file` references are uploaded in the deploy-app config bundle,
  and Vault-rendered service secrets for the same target are merged into the
  matching remote `.env` file before the Status agent writes it.
- Deploy-app command creation now fails if Stacker cannot render the target's
  runtime env, instead of silently falling back to a stale/raw `.env` that may
  omit Vault-backed service secrets.
- `stacker agent deploy-app` and `stacker secrets push` now use the same
  server-side deploy-app enrichment path when enqueueing agent commands, so
  app-local `.env` files receive Vault-rendered service secrets during direct
  agent pushes as well as command-create flows.
- Missing config-bundle file errors now include the resolved path instead of a
  bare `No such file or directory` message.
- If an app-local `.env` exists but the selected compose service has no
  `env_file` entry, the CLI prints a warning explaining that Docker Compose will
  not inject local or remote-rendered env values into that container.

### Added — Canonical runtime environment rendering

- Remote runtime environment files now use the canonical host path
  `/home/trydirect/project/.env`; generated compose files reference it as
  `env_file: .env`.
- `stacker config show --resolved` prints the local env source path, canonical
  remote env path, compose env reference, config hash/version metadata, and
  contributing layers without printing secret values.
- Runtime env rendering now has deterministic precedence and hashing, rejects
  reserved `STACKER_*`, `DOCKER_*`, `VAULT_*`, and `AGENT_*` keys, and provides
  drift checks that require `--force` before overwriting changed remote env
  content.

### Fixed — Reuse private registry auth for agent-managed pulls

- Deploy-time `deploy.registry` credentials are now stored in trusted Stacker
  secret storage and reused for later Status-managed pulls such as
  `stacker agent deploy-app`.
- The Status agent now performs private-image pulls with a temporary
  `DOCKER_CONFIG` auth context and cleans it up immediately after the pull,
  instead of relying on host Docker login state.
- When no stored registry auth exists, pull behavior remains backward
  compatible: anonymous pull is attempted first and cached local images can
  still allow the redeploy to complete with warnings.

## [0.2.8] — 2026-05-12

### Added — Remote service/app target secrets

- `stacker secrets set --scope service --service <target>` now supports real
  deployable service/app targets, not only the main app code. Valid targets are
  discovered with `stacker secrets apps`.
- Stacker.yml `services:` entries are synced as service targets while the main
  `app:` remains the web target, so remote secrets can be scoped to support
  services such as `upload`, `worker`, or `postgres`.
- Image-backed services from `deploy.compose_file` are registered as service
  targets during cloud/server deploy preparation when they can be represented
  safely; build-only and platform-managed services are skipped with warnings.
- Service-scoped remote secrets remain isolated per target and are rendered only
  into the matching service; metadata APIs and CLI output still never return
  plaintext Vault values.
- CLI help and errors now use "deployable service/app target" wording and list
  available targets when an unknown service code is requested.

### Added — MCP remote service secret tools

- Added MCP tools for the remote service secret lifecycle:
  `list_remote_secret_targets`, `list_remote_service_secrets`,
  `get_remote_service_secret`, `set_remote_service_secret`, and
  `delete_remote_service_secret`.
- MCP remote secret reads are metadata-only, match the CLI/API target model, and
  write secret values directly to Vault without returning plaintext values.
- All MCP tool calls now require explicit per-tool Casbin `CALL` permission under
  `/mcp/tools/<tool_name>` before the handler executes; marketplace admin tools
  are granted only to `group_admin`.
- Sensitive MCP write/destructive operations, including remote secret writes and
  deletes, additionally require a token or auth profile with verified 2FA/MFA
  before Vault or deployment state is touched.

### Added — Cloud provider firewall operations

- Added `stacker cloud firewall add|remove|list` for cloud-provider firewall
  changes that do not require SSH access to the server.
- Added universal Stacker-to-Install-Service protocol
  `stacker.cloud_firewall.v1` with shared firewall rule parsing reused from the
  existing agent firewall flow.
- Added `POST /server/{id}/cloud-firewall` and Install Service MQ routing
  `install.firewall.{provider}.v1`; Hetzner (`htz`) is the first supported
  provider.
- Casbin/sqlx migration `20260717120016_casbin_cloud_firewall` grants
  `root`, `group_admin`, and `group_user` access to modify cloud firewalls.

### Added — Cloud deploy local SSH backup access

- `stacker deploy --target cloud` now creates or reuses a local Ed25519 backup
  key under the Stacker config directory and authorizes it on the deployed
  server when possible.
- New server API endpoint `POST /server/{id}/ssh-key/authorize-public-key`
  accepts caller-provided public key material, validates ownership and key
  format, then uses the server-side Vault key to append it to
  `authorized_keys` idempotently.
- The Vault private key is never returned to the CLI or written to local files;
  the CLI sends only the local public key and prints a copy-paste-ready `ssh`
  command after successful authorization.
- `stacker ssh-key inject` remains the repair path for using an
  already-working private key to re-add the Vault public key to a server.
- Casbin/sqlx migration `20260717120014_casbin_server_ssh_authorize_public_key`
  grants `group_user` and `root` access to the new authorization endpoint.

### Fixed — Managed Nginx Proxy Manager duplication

- Cloud/server project bodies no longer add `nginx_proxy_manager` as a project
  app when proxy support is already managed through `extended_features`.
- User-declared `nginx_proxy_manager` / NPM services are skipped from project app
  sync when `proxy.type` is `nginx` or `nginx-proxy-manager`, preventing the
  duplicate `project-nginx_proxy_manager-*` container alongside the managed NPM
  container.
- Server-side project app sync, compose child-service discovery, agent snapshots,
  and deploy-app upserts now treat NPM as platform-managed so older clients or
  stale records cannot keep re-registering it as a user app.
- Data migration `20260717120015_cleanup_nginx_proxy_manager_project_apps`
  removes existing stale `nginx_proxy_manager` project app rows that caused NPM
  to remain visible after upgrading.
- `stacker agent status` hides stale project-scoped platform containers such as
  `project-nginx_proxy_manager-*` while still showing the managed
  `nginx-proxy-manager` container.

### Fixed — Compose public ports in cloud firewall

- Cloud/server deploy now reads published ports from the resolved Compose file
  and passes them into project metadata before invoking the installer, so
  provider firewalls receive app ports such as Coolify's `8000:8080` instead of
  the generic custom-app fallback `8080`.

### Fixed — Deployment IP persistence on paused/failed installs

- Cloud/server deploy status handling now extracts a server IP from installer
  progress messages such as `178.104.222.170: Copy files is done` when the
  structured server record has not populated `srv_ip` yet.
- The CLI saves that fallback IP into the local deployment context, and the MQ
  listener persists the IP server-side so paused or failed deployments still
  retain a usable host address for SSH repair and retry workflows.

### Changed — Agent proxy SSL control

- `stacker agent configure-proxy` now supports `--no-ssl` to create or update a
  plain HTTP Nginx Proxy Manager host without requesting a Let's Encrypt
  certificate.

### Changed — Server bootstrap SSH key handling

- `stacker deploy --target server` now treats a user-provided `deploy.server.ssh_key` as a
  **transient bootstrap credential** for first SSH contact only.
- Stacker now persists only a **Stacker-managed generated deploy key** in Vault for ongoing
  server-side automation and later redeploys.
- The user-provided bootstrap key is still sent for the live bootstrap run, but it is no longer
  stored as the server's long-term key material on the Stacker side.

### Added — Local Pipe Mode

- **`stacker target [local|cloud|server]`** — switch deployment target mode; persists in `.stacker/active-target`
- **Local pipe creation** — `stacker pipe create` works without a cloud deployment (`deployment_hash` is now optional, `is_local` flag on PipeInstance/PipeExecution)
- **Local scanning** — `stacker pipe scan` now performs local endpoint/resource discovery on matched containers instead of only listing Docker inventory
- **Explicit scan modes** — `stacker pipe scan --containers [FILTER]` for local container discovery + probing and `stacker pipe scan --app <APP> [--container <NAME>]` for remote endpoint probing
- **Local triggering** — `stacker pipe trigger` executes via `docker exec` / HTTP against local containers
- **`stacker pipe deploy <id> --deployment <hash>`** — promote a local pipe to a remote deployment (clones config to new remote instance)
- **`GET /api/v1/pipes/instances/local`** — list local pipe instances for the authenticated user
- **`POST /api/v1/pipes/instances/{id}/deploy`** — deploy (promote) local pipe to remote
- **`stacker init --target local`** — initialize project in local mode directly
- Database migration: `deployment_hash` nullable, `is_local BOOLEAN DEFAULT FALSE`, partial index on local instances

### Added — Canonical runtime environment rendering

- Remote runtime environment files now use the canonical host path
  `/home/trydirect/project/.env`; generated compose files reference it as
  `env_file: .env`.
- `stacker config show --resolved` prints the local env source path, canonical
  remote env path, compose env reference, config hash/version metadata, and
  contributing layers without printing secret values.
- Runtime env rendering now has deterministic precedence and hashing, rejects
  reserved `STACKER_*`, `DOCKER_*`, `VAULT_*`, and `AGENT_*` keys, and provides
  drift checks that require `--force` before overwriting changed remote env
  content.

### Fixed — App-local compose env files for deploy-app

- `stacker agent deploy-app <app>` now reads
  `<app>/docker/<env>/compose.yml` when that app-local compose file exists and
  merges that app's service definition into the full project-level compose,
  instead of replacing the remote stack compose with a single-service file.
- App-local deploys now bundle only the target app-local config files while
  using the project-level compose as topology, so missing env/config files for
  unrelated services no longer block `deploy-app <app>`.
- Deploy-app now preserves the shared project `.env` in the config bundle when
  the selected runtime topology uses root `env_file: .env`.
- App-local `env_file` references are uploaded in the deploy-app config bundle,
  and Vault-rendered service secrets for the same target are merged into the
  matching remote `.env` file before the Status agent writes it.
- Deploy-app command creation now fails if Stacker cannot render the target's
  runtime env, instead of silently falling back to a stale/raw `.env` that may
  omit Vault-backed service secrets.
- Missing config-bundle file errors now include the resolved path instead of a
  bare `No such file or directory` message.
- If an app-local `.env` exists but the selected compose service has no
  `env_file` entry, the CLI prints a warning explaining that Docker Compose will
  not inject local or remote-rendered env values into that container.

### Fixed — Reuse private registry auth for agent-managed pulls

- Deploy-time `deploy.registry` credentials are now stored in trusted Stacker
  secret storage and reused for later Status-managed pulls such as
  `stacker agent deploy-app`.
- The Status agent now performs private-image pulls with a temporary
  `DOCKER_CONFIG` auth context and cleans it up immediately after the pull,
  instead of relying on host Docker login state.
- When no stored registry auth exists, pull behavior remains backward
  compatible: anonymous pull is attempted first and cached local images can
  still allow the redeploy to complete with warnings.

## [0.2.7] — 2026-04-10

### Security — IDOR Hardening & Test Coverage

- **69 IDOR security integration tests** across 12 test files (`tests/security_*.rs`) covering every API endpoint
- **18 CLI endpoint security tests** (`tests/security_cli.rs`) — verify `stacker list`, `deploy`, `destroy` honor user boundaries
- **Defense-in-depth**: `user_id` parameter added to `project::delete`, `project::fetch_one_by_name`, `cloud::delete`, `server::delete` DB functions
- **Cross-user isolation**: all list endpoints (projects, clouds, servers, deployments, commands, pipes, clients, chats, ratings) return only the authenticated user's resources
- **Credential logging hardened**: sensitive cloud tokens and secrets no longer printed to server logs

### Added — Pipe Feature Phase 1 (Container Linking)

- `stacker pipe list` — query and display pipe instances for a deployment (status, triggers, errors, last triggered)
- `stacker pipe create <source> <target>` — interactive flow: scan both apps via agent, pick endpoints, auto-match fields by name, create template + instance via API
- `stacker pipe activate <id>` — set pipe to active, send `activate_pipe` agent command with full config (endpoints, field mapping, trigger type, poll interval)
- `stacker pipe deactivate <id>` — pause pipe, send `deactivate_pipe` agent command
- `stacker pipe trigger <id>` — one-shot pipe execution with optional `--data` JSON input
- `PUT /api/v1/pipes/instances/{id}/status` — new REST endpoint for pipe status updates
- Agent command types: `activate_pipe`, `deactivate_pipe`, `trigger_pipe` with full parameter/result validation (9 unit tests)
- 6 new client methods + 4 API request/response structs in `stacker_client.rs`

### Fixed — Per-Target Deployment Lock Files

- Deployment lock files are now namespaced by target: `.stacker/deployment-<target>.lock` (e.g. `deployment-local.lock`, `deployment-cloud.lock`, `deployment-server.lock`)
- Local deploys no longer overwrite cloud/server connection details
- Existing `deployment.lock` files automatically migrated on read

## [0.2.6] — 2026-04-08

### Added — Kata Containers Runtime Support

- `runtime` field on `deploy_app` and `deploy_with_configs` agent commands — values: `runc` (default), `kata`
- Server-side validation rejects unknown runtime values with HTTP 422
- Kata capability gating: agent `/capabilities` response checked before scheduling Kata deployments; agents without `kata` feature receive 422 rejection
- `--runtime kata|runc` flag on `stacker deploy` and `stacker agent deploy-app` CLI commands
- Database migration `20260406170000`: `runtime` column added to `deployment` table, persisted across redeploys
- Vault integration: per-deployment runtime preference (`store_runtime_preference` / `fetch_runtime_preference`) and org-level runtime policy (`fetch_org_runtime_policy`)
- Compose template support: `runtime:` field conditionally emitted in generated `docker-compose.yml` when runtime is not `runc` (both Tera and CLI generators)
- Enhanced tracing: `runtime` field added to `Agent enqueue command` span for structured log filtering
- Documentation: `docs/kata/` — setup guide, network constraints, monitoring/observability reference
- Provisioning: Ansible role and Terraform module for Hetzner dedicated-CPU (CCX) servers with KVM/Kata pre-configured (integrated into TFA)

### Fixed — Casbin ACL for marketplace compose access
- Added Casbin policy granting `group_admin` role GET access to `/admin/project/:id/compose`.
- This allows the User Service OAuth client (which authenticates as `root` → `group_admin`) to fetch compose definitions for marketplace templates.
- Migration: `20260325140000_casbin_admin_compose_group_admin.up.sql`

### Added — Agent Audit Ingest Endpoint and Query API

- New database migration `20260321000000_agent_audit_log` creating the `agent_audit_log` table
- `POST /api/v1/agent/audit` — receives audit event batches from the Status Panel
- `GET /api/v1/agent/audit` — queries the audit log with optional filters

### Added — Pipe (Container Linking) Foundation

- New `stacker pipe scan|create|list` CLI subcommands for connecting containerized apps
- `ProbeEndpoints` agent command: auto-discovers OpenAPI, HTML forms, REST endpoints on containers
- Two-level storage: `pipe_templates` (reusable) + `pipe_instances` (per-deployment)
- REST API: `POST/GET/DELETE /api/v1/pipes/templates` and `/instances`
- Data contracts with validation for probe_endpoints command parameters and results

### Added — Marketplace Developer & Buyer Flows

- New `stacker submit` command — packages the current stack and submits to marketplace for review
- New `stacker marketplace status [name]` — shows developer submissions with status badges
- New `stacker marketplace logs <name>` — shows review history
- Auto-publish on approval

### Added — Buyer Install Endpoints (Server)

- `GET /api/v1/marketplace/install/{purchase_token}` — generates install script
- `GET /api/v1/marketplace/download/{purchase_token}` — serves stack archive
- `POST /api/v1/marketplace/agents/register` — agent self-registration endpoint

## [0.2.6] — 2026-03-11

### Added — Firewall (iptables) Management

- New MCP tools for configuring iptables firewall rules on remote servers:
  - `configure_firewall` — Add, remove, list, or flush iptables rules with public/private port definitions
  - `list_firewall_rules` — List current iptables rules on a deployment target server
  - `configure_firewall_from_role` — Auto-configure firewall rules from Ansible role port definitions
- Two execution methods:
  - **Status Panel** (preferred): Commands executed via the Status Panel agent directly on the target server
  - **SSH**: Fallback for servers without Status Panel agent (uses Ansible-based execution)
- Port rule types:
  - **Public ports**: Opened to all IPs (0.0.0.0/0) — use for HTTP, HTTPS, public APIs
  - **Private ports**: Restricted to specific IPs/CIDRs — use for databases, internal services
- Integration with Ansible roles: Automatically extracts `public_ports` and `private_ports` from role configuration
- Rules can be persisted across reboots via the `persist` parameter

### Added — Status Panel `configure_firewall` command type

- New `configure_firewall` command type for Status Panel agents
- Validates action (add, remove, list, flush), port numbers, and protocols (tcp/udp)
- Supports optional comments for rule documentation

## [0.2.5] — 2026-03-07

### Added — Agent control from the CLI (`stacker agent`)

- New `stacker agent` subcommand with 9 commands for remote Status Panel agent management:
  - `stacker agent health [--app NAME]` — check agent connectivity / container health
  - `stacker agent logs <app> [--lines N]` — retrieve container logs from the target server
  - `stacker agent restart <app>` — restart a container via the agent
  - `stacker agent deploy-app --app NAME --image IMAGE [--tag TAG]` — deploy or update an app container
  - `stacker agent remove-app --app NAME [--remove-volumes] [--remove-images]` — remove an app container with optional cleanup
  - `stacker agent configure-proxy --app NAME --domain DOMAIN [--ssl]` — configure Nginx Proxy Manager
  - `stacker agent status` — display agent snapshot (containers, versions, uptime)
  - `stacker agent history` — show recent command execution history
  - `stacker agent exec --command-type TYPE [--params JSON]` — execute a raw agent command
- All commands support `--json` for machine-readable output and `--deployment <hash>` to target a specific deployment
- Smart deployment hash resolution: explicit flag → DeploymentLock → stacker.yml project identity → API lookup
- Spinner-based UX with configurable timeout while waiting for agent results

### Added — Infrastructure helpers

- `CliRuntime` (`src/cli/runtime.rs`) — eliminates ~15 lines of credentials + tokio runtime + client boilerplate per CLI command
- `fmt` module (`src/cli/fmt.rs`) — shared terminal formatting helpers: `truncate()`, `separator()`, `pretty_json()`, `display_opt()`
- `AgentEnqueueRequest` — builder pattern with `with_parameters()`, `with_priority()`, `with_timeout()`
- `AgentCommandInfo` — response type for agent command status and results
- StackerClient: added `agent_enqueue()`, `agent_command_status()`, `agent_poll_result()`, `agent_snapshot()` API methods
- 4 new agent error variants: `AgentNotFound`, `AgentOffline`, `AgentCommandTimeout`, `AgentCommandFailed`

### Added — MCP agent control tools

- `deploy_app` — deploy or update an app container via the Status Panel agent
- `remove_app` — remove an app container with optional volume/image cleanup
- `configure_proxy_agent` — configure Nginx Proxy Manager reverse-proxy entries
- `get_agent_status` — check agent registration, version, and last heartbeat

### Added — AI agent tools

- 3 new AI tool definitions: `agent_health`, `agent_status`, `agent_logs`
- Wired into `execute_tool()` via subprocess dispatch (`stacker agent ... --json`)
- Available in `stacker ai ask --write` and interactive chat modes
## [Unreleased] — 2026-03-04

### Fixed
- **Agent registration 403**: added Casbin migration `20260304220000_fix_casbin_agent_register_anon` that idempotently grants `group_anonymous` the right to `POST /api/v1/agent/register`. Ansible-driven deployments (statuspanel, etc.) call this endpoint without an Authorization header; without this policy the Casbin middleware returns 403.

## [0.2.4] — 2026-02-27

### Added — SSH key management (`stacker ssh-key`)

- New `stacker ssh-key generate --server-id N` command — generates a Vault-backed SSH key pair for a server; optional `--save-to PATH` to save the private key locally
- New `stacker ssh-key show --server-id N` command — displays the public SSH key (`--json` for machine-readable output)
- New `stacker ssh-key upload --server-id N --public-key FILE --private-key FILE` — uploads an existing SSH key pair to the server
- StackerClient: added `generate_ssh_key()`, `get_ssh_public_key()`, `upload_ssh_key()` API methods

### Added — Service template catalog (`stacker service`)

- New `stacker service add <name>` command — resolves a service template and appends it to `stacker.yml`
  - 20+ built-in templates: postgres, mysql, mongodb, redis, memcached, rabbitmq, traefik, nginx, nginx_proxy_manager, wordpress, elasticsearch, kibana, qdrant, telegraf, phpmyadmin, mailhog, minio, portainer
  - Alias support: `wp`→wordpress, `pg`→postgres, `my`→mysql, `mongo`→mongodb, `es`→elasticsearch, `mq`→rabbitmq, `pma`→phpmyadmin, `mh`→mailhog
  - Auto-adds dependencies (e.g. `wordpress` pulls in `mysql` if missing)
  - Creates `.yml.bak` backup before modifying, checks for duplicate services
  - Falls back to offline catalog if marketplace API is unreachable
- New `stacker service list [--online]` — shows available service templates grouped by category

### Added — AI `add_service` tool (write mode)

- In `stacker ai ask --write` and `stacker ai` (chat), the AI can now call `add_service` to add services from the built-in catalog to `stacker.yml`
- The AI system prompt is enriched with the full service catalog so it knows what templates are available
- Supports custom overrides: `custom_ports` and `custom_env` parameters on the tool call
- Example: `stacker ai ask --write "add postgres and redis to my stack"`

### Added — Marketplace template API methods

- StackerClient: added `list_marketplace_templates()` and `get_marketplace_template(slug)` for fetching templates from the Stacker server marketplace

## [0.2.3] — 2026-02-23

### Changed — `stacker init` now generates `.stacker/` directory

- `stacker init` now creates `.stacker/Dockerfile` and `.stacker/docker-compose.yml` alongside `stacker.yml`, so the project is ready to deploy immediately without running `deploy --dry-run` first
- Dockerfile generation is skipped when `app.image` or `app.dockerfile` is set in the config
- Compose generation is skipped when `deploy.compose_file` is set

### Changed — `stacker deploy` reuses existing `.stacker/` artifacts

- `deploy` no longer errors when `.stacker/Dockerfile` or `.stacker/docker-compose.yml` already exist (e.g. from `stacker init`)
- Existing artifacts are reused; pass `--force-rebuild` to regenerate them

### Added — `--ai-provider`, `--ai-model`, `--ai-api-key` flags on `stacker-cli init`

- The `stacker-cli` binary (`console/main.rs`) now supports all AI-related flags that the standalone `stacker` binary already had:
  - `--ai-provider <PROVIDER>` — openai, anthropic, ollama, custom
  - `--ai-model <MODEL>` — e.g. `qwen2.5-coder`, `deepseek-r1`, `gpt-4o`
  - `--ai-api-key <KEY>` — API key for cloud AI providers

### Added — AI troubleshooting suggestions on deploy failures

- On `stacker deploy` failures (`DeployFailed`), CLI now attempts AI-assisted troubleshooting automatically
- It sends the deploy error plus generated `.stacker/Dockerfile` and `.stacker/docker-compose.yml` snippets to the configured AI provider
- If AI is unavailable or not configured, CLI prints deterministic fallback hints for common issues (for example `npm ci` failures, obsolete compose `version`, missing files, permissions, and network timeouts)

### Fixed

- `stacker-cli init --with-ai --ai-model qwen2.5-coder` no longer fails with an unrecognised flag error
- `stacker deploy` after `stacker init` no longer fails with `DockerfileExists` error

## 2026-02-23

### Added - Configurable AI Request Timeout

- New `timeout` field in `ai` config section of `stacker.yml` (default: 300 seconds)
- `STACKER_AI_TIMEOUT` environment variable overrides the config value
- Timeout applies to all AI providers (OpenAI, Anthropic, Ollama, Custom)
- Useful for large models on slower hardware: `STACKER_AI_TIMEOUT=900 stacker init --with-ai`
- Example stacker.yml:
  ```yaml
  ai:
    enabled: true
    provider: ollama
    model: deepseek-r1
    timeout: 600  # 10 minutes
  ```
- 9 new tests for timeout resolution

### Added - Stacker CLI: AI-Powered Project Initialization

#### AI Scanner Module (`src/cli/ai_scanner.rs`)
- New `scan_project()` function performs deep project scanning, reading key config files (`package.json`, `requirements.txt`, `Cargo.toml`, `Dockerfile`, `docker-compose.yml`, `.env`, etc.) to build rich context for AI generation
- `build_generation_prompt()` constructs detailed prompts including detected app type, file contents, existing infrastructure, and env var keys (values redacted for security)
- `generate_config_with_ai()` sends project context to the configured AI provider and returns a tailored `stacker.yml`
- `strip_code_fences()` strips markdown code fences from AI responses
- System prompt encodes the full `stacker.yml` schema so the AI generates valid, deployable configs
- 16 unit tests

#### AI-Powered `stacker init --with-ai` (`src/console/commands/cli/init.rs`)
- `stacker init --with-ai` now scans the project and calls the AI to generate a tailored `stacker.yml` with appropriate services, proxy, monitoring, and hooks
- New CLI flags on `stacker init`:
  - `--ai-provider <PROVIDER>` — AI provider: `openai`, `anthropic`, `ollama`, `custom` (default: `ollama`)
  - `--ai-model <MODEL>` — Model name (e.g. `gpt-4o`, `claude-sonnet-4-20250514`, `llama3`)
  - `--ai-api-key <KEY>` — API key (or use environment variables)
- `resolve_ai_config()` resolves AI configuration with priority: CLI flag → environment variable → defaults
- Environment variable support: `STACKER_AI_PROVIDER`, `STACKER_AI_MODEL`, `STACKER_AI_API_KEY`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`
- Graceful fallback: if AI generation fails (provider unreachable, invalid YAML), automatically falls back to template-based generation
- AI-generated configs include a review header noting the provider and model used
- If AI output fails validation, raw draft is saved to `stacker.yml.ai-draft` for manual review
- 8 new unit tests (18 total in init.rs), 3 new integration tests (11 total in cli_init.rs)

#### Usage Examples
```bash
# AI-powered init with local Ollama
stacker init --with-ai

# AI-powered init with OpenAI
stacker init --with-ai --ai-provider openai --ai-api-key sk-...

# AI-powered init with Anthropic (key from env)
export ANTHROPIC_API_KEY=sk-ant-...
stacker init --with-ai --ai-provider anthropic

# Falls back to template if AI fails
stacker init --with-ai  # no Ollama running → template fallback
```

### Test Results
- **467 tests** (426 unit + 41 integration), 0 failures

## 2026-02-18

### Fixed
- **Container Discovery 403**: Fixed Casbin authorization rules for `/project/:id/containers/discover` (GET) and `/project/:id/containers/import` (POST)
  - Migration `20260204120000_casbin_container_discovery_rules` had wrong path prefix `/api/v1/project/...` instead of `/project/...`
  - The middleware was rejecting the request with a 403 before CORS headers could be attached, causing the browser to report a misleading "CORS header missing" error
  - New migration `20260218100000_fix_casbin_container_discovery_paths` removes the wrong rules and inserts the correct paths

## 2026-02-03

### Fixed
- **API Performance**: Fixed 1MB+ response size issue in deployment endpoints
  - **Snapshot endpoint** `/api/v1/agent/deployments/{deployment_hash}`:
    - Added `command_limit` query parameter (default: 50) to limit number of commands returned
    - Added `include_command_results` query parameter (default: false) to exclude large log results
    - Example: `GET /api/v1/agent/deployments/{id}?command_limit=20&include_command_results=true`
  - **Commands list endpoint** `/api/v1/commands/{deployment_hash}`:
    - Added `include_results` query parameter (default: false) to exclude large result/error fields
    - Added `limit` parameter enforcement (default: 50, max: 500)
    - Example: `GET /api/v1/commands/{id}?limit=50&include_results=true`
  - Created `fetch_recent_by_deployment()` in `db::command` for efficient queries
  - Browser truncation issue resolved when viewing status_panel container logs
  
### Changed
- **Frontend**: Updated `fetchStatusPanelCommandsFeed` to explicitly request `include_results=true` (blog/src/helpers/status/statusPanel.js)

## 2026-02-02

### Added - Advanced Monitoring & Troubleshooting MCP Tools (Phase 7)

#### New MCP Tools (`src/mcp/tools/monitoring.rs`)
- `GetDockerComposeYamlTool`: Fetch docker-compose.yml from Vault for a deployment
  - Parameters: deployment_hash
  - Retrieves `_compose` key from Vault KV path
  - Returns compose content or meaningful error if not found

- `GetServerResourcesTool`: Collect server resource metrics from agent
  - Parameters: deployment_hash, include_disk, include_network, include_processes
  - Queues `stacker.server_resources` command to Status Panel agent
  - Returns command_id for async result polling
  - Uses existing command queue infrastructure

- `GetContainerExecTool`: Execute commands inside running containers
  - Parameters: deployment_hash, app_code, command, timeout (1-120s)
  - **Security**: Blocks dangerous commands at MCP level before agent dispatch
  - Blocked patterns: `rm -rf /`, `mkfs`, `dd if`, `shutdown`, `reboot`, `poweroff`, `halt`, `init 0`, `init 6`, fork bombs, `:()`
  - Case-insensitive pattern matching
  - Queues `stacker.exec` command to agent with security-approved commands only
  - Returns command_id for async result polling

#### Registry Updates (`src/mcp/registry.rs`)
- Added Phase 7 imports and registration for all 3 new monitoring tools
- Total MCP tools now: 48+

### Fixed - CRITICAL: .env config file content not saved to project_app.environment

#### Bug Fix: User-edited .env files were not parsed into project_app.environment
- **Issue**: When users edited the `.env` file in the Config Files tab (instead of using the Environment form fields), the `params.env` was empty `{}`. The `.env` file content was stored in `config_files` but never parsed into `project_app.environment`, causing deployed apps to not receive user-configured environment variables.
- **Root Cause**: `ProjectAppPostArgs::from()` in `mapping.rs` only looked at `params.env`, not at `.env` file content in `config_files`.
- **Fix**:
  1. Added `parse_env_file_content()` function to parse `.env` file content
  2. Supports both `KEY=value` (standard) and `KEY: value` (YAML-like) formats
  3. Modified `ProjectAppPostArgs::from()` to extract and parse `.env` file from `config_files`
  4. If `params.env` is empty, use parsed `.env` values for `project_app.environment`
  5. `params.env` (form fields) takes precedence if non-empty
- **Files Changed**: `src/project_app/mapping.rs`
- **Tests Added**: 
  - `test_env_config_file_parsed_into_environment`
  - `test_env_config_file_standard_format`
  - `test_params_env_takes_precedence`
  - `test_empty_env_file_ignored`

## 2026-01-29

### Added - Unified Configuration Management System

#### ConfigRenderer Service (`src/services/config_renderer.rs`)
- New `ConfigRenderer` service that converts `ProjectApp` records to deployable configuration files
- Tera template engine integration for rendering docker-compose.yml and .env files
- Embedded templates: `docker-compose.yml.tera`, `env.tera`, `service.tera`
- Support for multiple input formats: JSON object, JSON array, string (docker-compose style)
- Automatic Vault sync via `sync_to_vault()` and `sync_app_to_vault()` methods

#### ProjectAppService (`src/services/project_app_service.rs`)
- High-level service wrapping database operations with automatic Vault sync
- Create/Update/Delete operations trigger config rendering and Vault storage
- `sync_all_to_vault()` for bulk deployment sync
- `preview_bundle()` for config preview without syncing
- Validation for app code format, required fields

#### Config Versioning (`project_app` table)
- New columns: `config_version`, `vault_synced_at`, `vault_sync_version`, `config_hash`
- `needs_vault_sync()` method to detect out-of-sync configs
- `increment_version()` and `mark_synced()` helper methods
- Migration: `20260129120000_add_config_versioning`

#### Dependencies
- Added `tera = "1.19.1"` for template rendering

## 2026-01-26

### Fixed - Deployment Hash Not Sent to Install Service

#### Bug Fix: `saved_item()` endpoint missing `deployment_hash` in RabbitMQ payload
- **Issue**: The `POST /{id}/deploy/{cloud_id}` endpoint (for deployments with saved cloud credentials) was generating a `deployment_hash` and saving it to the database, but NOT including it in the RabbitMQ message payload sent to the install service.
- **Root Cause**: In `src/routes/project/deploy.rs`, the `saved_item()` function published the payload without setting `payload.deployment_hash`, unlike the `item()` function which correctly delegates to `InstallServiceClient.deploy()`.
- **Fix**: Added `payload.deployment_hash = Some(deployment_hash.clone())` before publishing to RabbitMQ.
- **Files Changed**: `src/routes/project/deploy.rs`

## 2026-01-24

### Added - App Configuration Editor (Backend)

#### Project App Model & Database (`project_app`)
- New `ProjectApp` model with fields: environment (JSONB), ports (JSONB), volumes, domain, ssl_enabled, resources, restart_policy, command, entrypoint, networks, depends_on, healthcheck, labels, enabled, deploy_order
- Database CRUD operations in `src/db/project_app.rs`: fetch, insert, update, delete, fetch_by_project_and_code
- Migration `20260122120000_create_project_app_table` with indexes and triggers

#### REST API Routes (`/project/{id}/apps/*`)
- `GET /project/{id}/apps` - List all apps for a project
- `GET /project/{id}/apps/{code}` - Get single app details
- `DELETE /project/{id}/apps/{code}` - Delete a saved app from a project
- `GET /project/{id}/apps/{code}/config` - Get full app configuration
- `GET /project/{id}/apps/{code}/env` - Get environment variables (sensitive values redacted)
- `PUT /project/{id}/apps/{code}/env` - Update environment variables
- `PUT /project/{id}/apps/{code}/ports` - Update port mappings
- `PUT /project/{id}/apps/{code}/domain` - Update domain/SSL settings

#### Support Documentation
- Added `docs/SUPPORT_ESCALATION_GUIDE.md` - AI support escalation handling for support team

### Fixed - MCP Tools Type Errors
- Fixed type comparison errors in `compose.rs` and `config.rs`:
  - `project.user_id` is `String` (not `Option<String>`) - use direct comparison
  - `deployment.user_id` is `Option<String>` - use `as_deref()` for comparison
  - `app.code` and `app.image` are `String` (not `Option<String>`)
  - Replaced non-existent `cpu_limit`/`memory_limit` fields with `resources` JSONB

## 2026-01-23

### Added - Vault Configuration Management

#### Vault Configuration Tools (Phase 5 continuation)
- `get_vault_config`: Fetch app configuration from HashiCorp Vault by deployment hash and app code
- `set_vault_config`: Store app configuration in Vault (content, content_type, destination_path, file_mode)
- `list_vault_configs`: List all app configurations stored in Vault for a deployment
- `apply_vault_config`: Queue apply_config command to Status Panel agent for config deployment

#### VaultService (`src/services/vault_service.rs`)
- New service for Vault KV v2 API integration
- Path template: `{prefix}/{deployment_hash}/apps/{app_name}/config`
- Methods: `fetch_app_config()`, `store_app_config()`, `list_app_configs()`, `delete_app_config()`
- Environment config: `VAULT_ADDRESS`, `VAULT_TOKEN`, `VAULT_AGENT_PATH_PREFIX`

### Changed
- Updated `src/services/mod.rs` to export `VaultService`, `AppConfig`, `VaultError`
- Updated `src/mcp/registry.rs` to register 4 new Vault config tools (total: 41 tools)

## 2026-01-22

### Added - Phase 5: Agent-Based App Deployment & Configuration Management

#### Container Operations Tools
- `stop_container`: Gracefully stop a specific container in a deployment with configurable timeout
- `start_container`: Start a previously stopped container
- `get_error_summary`: Analyze container logs and return categorized error counts, patterns, and suggestions

#### App Configuration Management Tools (new `config.rs` module)
- `get_app_env_vars`: View environment variables for an app (with automatic redaction of sensitive values)
- `set_app_env_var`: Create or update an environment variable
- `delete_app_env_var`: Remove an environment variable
- `get_app_config`: Get full app configuration including ports, volumes, domain, SSL, and resource limits
- `update_app_ports`: Configure port mappings for an app
- `update_app_domain`: Set domain and SSL configuration for web apps

#### Stack Validation Tool
- `validate_stack_config`: Pre-deployment validation checking for missing images, port conflicts, database passwords, and common misconfigurations

#### Integration Testing & Documentation
- Added `stacker/tests/mcp_integration.rs`: Comprehensive User Service integration tests
- Added `stacker/docs/SLACK_WEBHOOK_SETUP.md`: Production Slack webhook configuration guide
- Added new environment variables to `env.dist`: `SLACK_SUPPORT_WEBHOOK_URL`, `TAWK_TO_*`, `USER_SERVICE_URL`

### Changed
- Updated `stacker/src/mcp/tools/mod.rs` to export new `config` module
- Updated `stacker/src/mcp/registry.rs` to register 10 new MCP tools (total: 37 tools)
- Updated AI-INTEGRATION-PLAN.md with Phase 5 implementation status and test documentation

## 2026-01-06

### Added
- Real HTTP-mocked tests for `UserServiceClient` covering user profile retrieval, product lookups, and template ownership checks.
- Integration-style webhook tests that verify the payloads emitted by `MarketplaceWebhookSender` for approved, updated, and rejected templates.
- Deployment validation tests ensuring plan gating and marketplace ownership logic behave correctly for free, paid, and plan-restricted templates.

## 2026-01-16

### Added
- Configurable agent command polling defaults via config and environment variables.
- Configurable Casbin reload enablement and interval.

### Changed
- OAuth token validation uses a shared HTTP client and short-lived cache for reduced latency.
- Agent command polling endpoint accepts optional `timeout` and `interval` parameters.
- Casbin reload is guarded to avoid blocking request handling and re-applies route matching after reload.

### Fixed
- Status panel command updates query uses explicit bindings to avoid SQLx type inference errors.
