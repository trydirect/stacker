# Known Bugs — deploy testing

## 1. Cloud deploy fails at compose: `lstat /home/trydirect/.stacker: no such file or directory`

**Status: fix in the working tree (uncommitted).** `reject_build_sections_for_cloud`
(`src/console/commands/cli/deploy.rs`) now stops a cloud deploy that would ship a
`build:` section, before a server is provisioned, and prints the `image:` snippet to
apply. `generated_compose_is_stale` regenerates `.stacker/docker-compose.yml` when
`stacker.yml` is newer, so an artifact predating an added `app.image` is no longer
shipped. `local` and `server` are unchanged.

**This is the real failure.** The cloud-init `rc=2` is a red herring — see §2.

```
TASK [custom : Deployment of Docker services]
fatal: [159.69.114.230]: FAILED! => {
  "cmd": "docker compose -f /home/trydirect/project/docker-compose.yml up -d --remove-orphans",
  "rc": 17,
  "stderr": "resolve : lstat /home/trydirect/.stacker: no such file or directory"
}
PLAY RECAP: ok=151 changed=100 unreachable=0 failed=1 skipped=34 rescued=0 ignored=1
```

### Root cause: the generated compose carries a build context that only resolves locally

`normalize_generated_compose_paths` (`src/console/commands/cli/deploy.rs:583`)
rewrites every generated compose to:

```yaml
build:
  context: ..                        # deploy.rs:649, deploy.rs:657
  dockerfile: .stacker/Dockerfile    # deploy.rs:668
```

That pair is correct **only** when the compose file sits inside
`<project>/.stacker/` — then `..` is the project root and `.stacker/Dockerfile`
resolves under it. The function even guards on that, bailing out unless the path
contains `.stacker` (`deploy.rs:584-590`).

On the server the compose is copied to `/home/trydirect/project/docker-compose.yml`
— the project **root**, not a `.stacker/` subdirectory. So docker compose resolves:

- `context: ..` → `/home/trydirect`
- `dockerfile: .stacker/Dockerfile` → `/home/trydirect/.stacker/Dockerfile`

→ `lstat /home/trydirect/.stacker`, exactly the observed error. One directory
level too high, and `.stacker/` is never uploaded in the first place: the Ansible
log shows only `docker-compose.yml` and `.env` staged
("Staged 2 deploy-time config file(s) before Docker Compose").

The cloud/server bundle (`deploy.rs:3453-3470`) rebases **bind-mount** config
paths for remote layout but leaves `build.context` / `build.dockerfile` untouched.

### Fix direction (stacker-side, this repo)

For `DeployTarget::Cloud | Server`, either:
- rewrite `build.context` → `.` and `dockerfile` → `Dockerfile` for the remote
  layout, and include `.stacker/Dockerfile` in the uploaded bundle; or
- drop `build:` entirely when the service has an `image:` (nothing to build
  remotely — hermes-agent uses `image: nousresearch/hermes-agent:latest`).

## 2. NOT the cause: cloud-init `rc=2`

Ansible's `ignore_errors: yes` handles it — `PLAY RECAP` shows `ignored=1`, and
the play continued through all 151 tasks. `rc=2` is cloud-init's "done,
degraded" from Hetzner's metadata endpoint (`169.254.169.254`) timing out;
stdout is `status: done`.

The deployment pauses because of the `failed=1` in §1, not this.

Also verified: stacker does not parse Ansible output at all. The RabbitMQ
listener (`src/console/commands/mq/listener.rs:459`) reads `msg.status` off the
`ProgressMessage` envelope and writes it to the deployment row
(`listener.rs:505`) — no `FAILED!` matching anywhere. The status write is
unguarded, so a later `completed` would be recorded if one were sent.

## 3. `stacker resolve -y` cannot recover these

`force_complete_deployment` (`src/console/commands/cli/resolve.rs`,
`src/routes/deployment/force_complete.rs`) is a status flip only, by design —
it never re-runs deploy steps, so containers stay down. No partial resume
exists: `InstallServiceConnector` (`src/connectors/install_service/mod.rs:37`)
exposes only `deploy`, `configure_cloud_firewall`, `post_deploy_clone`.

**Affected deployments:** #272–#275, #279–#294.
**Stacker CLI:** v0.3.2 · **Backend:** dev.try.direct

---

# Known Bugs — marketplace

## 4. Deleting a template leaves an orphaned catalog row in User Service (found 2026-09-22)

**Status:** 🔴 OPEN — data is inconsistent in production right now.

Five marketplace entries are reachable in the storefront but 404 on their own
detail data. `GET /api/templates/<slug>` answers `Template '<slug>' not found`
for all of them, filling the blog container log:

```
ghost, vaultwarden, supabase, ai-knowledge-base, ai-workflows-v2
```

The templates table currently holds twelve slugs, and none of these is among
them:

```
n8n-official-release, stackpilot, private-sovereign-ai, localai, komga,
filebrowser, floci, astrbot, uptime-kuma-in-one-click, archivebox,
stackdog, openclaw-preconfigured
```

### The rows still exist on the User Service side

`GET /server/user/catalog/<slug>` returns each of the five with
`kind: "template"`, `source: "marketplace"` and an `extra_data.stack_template_id`
UUID pointing at a template that no longer exists:

| catalog slug | `stack_template_id` | in templates table |
|---|---|---|
| `ghost` | `1f7aea86-eb08-4cf8-a78c-ce21970d39d7` | no |
| `vaultwarden` | `69ab3006-4883-42cf-9240-2ac2093b1780` | no |
| `supabase` | `5fba20e5-a73b-4a63-9ec1-1b52fae01f30` | no |
| `ai-knowledge-base` | `0c30e322-5040-4326-a050-6756ff664209` | no |
| `ai-workflows-v2` | `243e6e9f-b089-44e5-a70d-b79390829f28` | no |
| `n8n-official-release` | `952f196e-36b7-4f01-9f17-46694cd84d89` | **yes** — control case |

So the template was removed (or never finished publishing) on this side while
the product/catalog row it created in User Service (`app/marketplace/views.py`)
survived. Nothing cascades.

### Effect

`/applications/marketplace/<slug>` still renders — blog wraps the enrichment
call in a try/catch — but silently without `stack_definition`, so the page
shows no apps, no version and no vendor. To a buyer it looks like a broken
listing rather than a delisted one.

### Notes for whoever picks this up

- The detail endpoint is **slug-only**. `GET /api/templates/<uuid>` 404s even
  for `n8n-official-release`, whose UUID is valid — so a UUID-based fallback in
  the caller is not an option; the fix has to be in the data.
- Two things are needed: a one-off cleanup of the five stale catalog rows, and
  a cascade (or a periodic reconciliation) so template deletion removes the
  product row it created.

---

# Known Bugs — CLI preflight & deploy (found 2026-10-02, build `ea01dbb`)

Re-verification sweep from the template QA campaign. Full log in
`stacker-project-examples/BUGS.md`. Builds before `ea01dbb6` also had the
`cap_add`/`logs`/`destroy`/stale-lock bugs — those four are fixed and are NOT
repeated here. Each entry below carries its own status; fixed entries keep
their root cause and repro for history.

## 5. ✅ FIXED — Port preflight false-positives on EVERY range mapping

**Severity:** High — blocks `stacker deploy --target local` for any template
using a port range. **File:** `src/cli/install_runner.rs:642-682`
(`check_local_host_port_conflicts`), probe at `:655-660`.
**Status:** fixed in `0083b56e` (10 unit tests) and verified end-to-end
2026-10-03 — see e2e note below.

### Repro (minimal, verified on `ea01dbb`)

```yaml
# stacker.yml
name: t2
app:
  type: custom
  image: nginx:alpine
  ports: ["8100-8105:8100-8105"]
```

```console
$ stacker deploy --target local
Error: Deployment to local failed: Host port conflict detected before deploy:
  • port 8100-8105 (service 'app') is already allocated on this host —
    find the owner with: lsof -nP -iTCP:8100-8105 -sTCP:LISTEN
```

Every port in the range is free (`lsof` empty); the deploy is impossible.

### Root cause

`parse_compose_host_port` (`install_runner.rs:377`) returns the raw host-side
substring — the literal string `8100-8105`. The conflict probe then does:

```rust
// install_runner.rs:655-660
.filter(|(port, _)| {
    let addr = format!("0.0.0.0:{}", port);   // "0.0.0.0:8100-8105" — invalid
    TcpListener::bind(&addr).is_err()          // always Err ⇒ "occupied"
})
```

An unparseable address is indistinguishable from an occupied port: `is_err()`
is treated as "someone holds this port", so **every** range reports a conflict.

### Fix (`0083b56e`)

Expand `start-end` host specs into individual ports before probing (both the
`8100-8105` and mixed `8100-8105:8100-8105` forms), or skip the TCP probe for
specs the parser does not understand and let Docker's own bind error surface
(prefer expansion — the preflight exists to beat Docker's opaque error).
Unit-test territory: `install_runner.rs:4051` already covered a range string
for `parse_compose_host_port` itself — the probe itself now has coverage too
(range expansion, variable resolution, and false-positive regressions for
both repros here, plus a real occupant inside a range still being reported
by name).

## 6. ✅ FIXED — Port preflight cannot parse `${VAR:-default}` — same false conflict

**Severity:** High — blocks every `deploy.compose_file:` stack whose third-party
compose uses default-expansion ports. **File:** same probe as §5.
**Status:** fixed in `0083b56e` (same normalization as §5) and verified
end-to-end 2026-10-03 — see e2e note below.

### Repro (minimal, verified on `ea01dbb`)

```yaml
# stacker.yml
name: t5
app:
  type: custom
  image: nginx:alpine
deploy:
  target: local
  compose_file: ./compose.yml
```

```yaml
# compose.yml
services:
  app:
    image: nginx:alpine
    ports:
      - "${APP_PORT:-7130}:7130"
```

```console
$ stacker deploy --target local
Error: Deployment to local failed: Host port conflict detected before deploy:
  • port -7130} (service 'app') is already allocated on this host
```

### Root cause

Identical mechanism to §5: `parse_compose_host_port` splits `"${APP_PORT:-7130}:7130"`
on `:` and takes the second-to-last segment → `-7130}`. The probe binds
`0.0.0.0:-7130}` → always errors → reported occupied. The port is free; the
string was never a port.

### Fix (`0083b56e`)

Resolve `${VAR}` / `${VAR:-default}` / `${VAR-default}` in the host-port string
before probing — mirror compose's own substitution (env file + process env).
Compose already treats these forms as valid (`generator/compose.rs:1116`
explicitly preserves them in `environment:`), so preflight must too. Shared
helper with §5: `normalize_host_port_spec(raw, env) -> Vec<u16>` used by both
`check_local_host_port_conflicts` and `check_remote_host_port_conflicts`
(`install_runner.rs:516` — the remote probe has the same parser, so the same
false positives fire there: a `${...}` port simply never matches the remote
`occupied` set and silently disables the check).

### e2e verification (2026-10-03, `23735658`)

Both repros re-run as throwaway local projects (not in `stacker-projects/`),
ports free beforehand (`lsof` empty):

```console
$ stacker-cli deploy --target local          # t2: ports ["8100-8105:8100-8105"]
EXIT=0   # no "Host port conflict detected"; t2-app-1 Up, range published

$ stacker-cli deploy --target local          # t5: "${APP_PORT:-7130}:7130"
EXIT=0   # no conflict; t5-app-1 Up, 0.0.0.0:7130->7130/tcp
```

Both stacks were destroyed afterwards (`stacker destroy --confirm --volumes`),
no containers left behind.

## 7. ✅ FIXED — `--target server` reports success while the remote container never starts

**Severity:** High — silent deploy failure, poisons QA records
(`*_DEPLOY_SUCCESS.md` written for dead stacks).
**Status:** fixed in code (stacker `23735658` + install `de2e64b` + contract
`b0ea15e`) and verified end-to-end on 2026-10-03.

### Repro (verified on `ea01dbb`, 2026-10-02)

Shared test box has `gitlab-app-1` on `0.0.0.0:8082`. Deploy `dashy`
(`ports: ["8082:8080"]`):

```console
$ stacker deploy --target server
  Deploying project 'dashy' to <other-server-ip> via Stacker server...
  Deployment context saved to .stacker/deployment-server.lock
$ echo $?
0
$ ssh root@<other-server-ip> 'docker inspect project-app-1 --format "{{.State.Status}} {{.State.Error}}"'
created failed to set up container networking: ... Bind for :::8082 failed: port is already allocated
```

### e2e verification (2026-10-03, `23735658`, backend dev.try.direct)

Same box, same conflict (`gitlab-app-1` still holds 8082), non-TTY stderr
(piped to a file — the exact case that used to print nothing):

```console
$ stacker-cli deploy --target server --server-host <other-server-ip> \
    --server-user root --server-ssh-key .../stacker-project-test
  ✓ Server deployment requested via Stacker server (project='dashy', project_id=305, deployment_id=416); server='dashy-server'
  Deployment context saved to .stacker/deployment-server.lock

  ✗ Deployment #416 ended as 'paused' [port_conflict]
    A port this stack needs is already in use on the target host (often by another already-deployed stack, e.g. statuspanel). Free the port or change it in stacker.yml, then redeploy.
Error: Deployment to server failed: Deployment #416 ended as 'paused' [port_conflict] ...
$ echo $?
1
$ ssh root@<other-server-ip> 'docker inspect project-app-1 --format "{{.State.Status}}|{{.State.Error}}"'
created|failed to set up container networking: ... Bind for 0.0.0.0:8082 failed: port is already allocated
```

All four behaviours are observable: **exit 1**, one verdict line (not two),
the typed `error_kind` surfaced with its remediation text, and the container
state matching the verdict. The platform path is the one taken
(`project_id=305`), so this is the code path the bug lived in.

### Root cause (corrected 2026-10-03)

The original analysis below this heading said the platform path "never waits
for the install job". That was wrong — it **does** wait. Three separate
defects, not one:

1. **The watch verdict was computed and then thrown away.**
   `watch_cloud_deployment` (`deploy.rs`) polls deployment status to a
   terminal state and *correctly* returned `DeploymentWatchOutcome::Failed`.
   The consumer read that value only to decide whether to skip lock claiming
   (`matches!(watch_outcome, DeploymentWatchOutcome::Failed(_))` at
   `:4040` / `:4046`) and then fell through to an unconditional
   `deploy_notify(true)` + `Ok(())` at `:4069-4074`. Exit code 0.
2. **Non-TTY runs had no verdict at all.** The spinner is hidden when stderr
   is a pipe (the QA harness), so even a correct failure message would have
   been invisible.
3. **The Install Service classified already-truncated text.** The producer
   ran `classify_error` on the *first* 1500 bytes of the Ansible/docker
   report. The docker bind signature (`Bind for ... failed: port is already
   allocated`) sits at the *tail* of the report, so dashy was classified as a
   generic `internal_error` before the CLI ever saw it — and the typed
   `available_options` record the API already carried was dropped by serde
   because `ProgressMessage` never declared the field.

### Fix

**stacker** (this commit):

- `DeploymentWatchOutcome` is now `Completed | Failed(Box<DeploymentFailure>) | TimedOut | Unknown`
  (non-`Copy`, so a `Failed` verdict cannot be silently matched-and-dropped).
  `DeploymentFailure` carries `deployment_id`, `status`, `status_message`,
  `error_kind`, `err_description` and renders `summary()` / `reason()`.
- The consumer returns `Err(CliError::DeployFailed { target, reason })` →
  **exit 1** for `Failed` *and* `TimedOut`, and calls `deploy_notify(false)`.
  `Completed` and `Unknown` keep the old success behaviour (an unobservable
  deploy must not be failed).
- `progress::finish_*` echo through `echo_fallback()` when the spinner is
  hidden and stderr is not a TTY, so CI/QA sees the `✗` verdict.
- `ProgressMessage.available_options` (`#[serde(default)]`) plus
  `DeploymentStatusResponse` / `DeploymentStatusInfo` `error_kind` and
  `err_description`, extracted from deployment metadata.
- `DeploymentFailure::from_status_info` prefers `error_kind` and falls back to
  `detect_port_conflicts_in_output` over the status message, so pre-contract
  payloads still classify `port_conflict`.

**install** (commit `de2e64b`): `classify_report` reads `raw_error` (the
untouched report) instead of the head-truncated `out`, and the failure payload
is truncated with `truncate_keeping_ends` so the tail survives.
8 `error_kind` values, `report_on_fail` / `report_on_fail_nostd` both publish
`available_options`.

**config** (commit `b0ea15e`, branch `feature/deploy-failure-contract`):
`shared-fixtures/deploy-failure-payload.json` is the canonical contract;
mirrored to `tests/contracts/deploy-failure-payload.contract.json` here and
enforced by `tests/deploy_failure_payload_contract.rs` (6 tests).

### Remaining soft-spot

The remote preflight returns `vec![]` on any SSH failure
(`install_runner.rs`) — best-effort only. The watch verdict is now the hard
safety net.

## 8. ✅ FIXED — `./file` bind mounts resolve against `.stacker/`, silently becoming directories (found 2026-10-02, fixed by `809ea905`, verified live 2026-11-20)

**Severity:** High — every local deploy of a template with a file bind breaks
in a way that looks like an app bug. **File:** generated compose lives in
`.stacker/`, no staging step exists.

### Repro (verified on `ea01dbb`)

```yaml
# project root contains config.yml
app:
  type: custom
  image: nginx:alpine
  ports: ["8896:80"]
  volumes:
    - ./config.yml:/etc/nginx/conf.d/conf.yml:ro
```

```console
$ stacker deploy --target local     # exit 0
$ docker inspect t6-app-1 --format '{{range .Mounts}}{{.Source}}{{"\n"}}{{end}}'
/private/tmp/buginz/t6/.stacker/config.yml      # ← project root never consulted
$ docker exec t6-app-1 cat /etc/nginx/conf.d/conf.yml
cat: read error: Is a directory                 # docker auto-created a dir
```

### Root cause

Docker resolves relative bind sources against the **compose file's directory**
(`.stacker/`), not the project root. The config-bundle pipeline stages files
for remote deploys (`Config file: config.yml -> config.yml` appears in deploy
output) but nothing stages them for local runs; `.stacker/config.yml` doesn't
exist, so docker creates an empty directory in its place — no error anywhere.

### Fix direction

One behavior for local and remote, pick one:
- run local compose with `--project-directory <project root>` (compose flag,
  no file churn), or
- rewrite `./x` → `../x` in `normalize_generated_compose_paths` (it already
  rewrites `build.context` the same way — see §deploy-1 at top of this file),
  or
- stage bind sources into `.stacker/` during render (mirrors the remote bundle).


### ✅ Fixed — dev `809ea905`, verified live 2026-11-20

`normalize_generated_compose_paths`/`restage_relative_path` rewrite relative
bind-mount sources against the project root: for a local deploy
`./config.yml` becomes `../config.yml` (the generated compose lives in
`.stacker/`), while sources that already live in `.stacker/` stay put and
remote deploys keep `./` (the config bundle stages files next to the
compose). The same pass handles `env_file` entries.

Verified with the entry's exact repro (`app.volumes: ["./config.yml:..."]`,
`stacker deploy --target local`): `docker inspect` reports the mount source
as `<project root>/config.yml` (was `<root>/.stacker/config.yml`), and
`cat` inside the container returns the file contents (was `Is a directory`).

**How to verify:** the entry's repro — deploy locally with
`./config.yml:/etc/nginx/conf.d/conf.yml:ro` and inspect the mount: it must
point at the project root, and the file must be a file in the container.

## 9. ✅ FIXED — `app.dockerfile: Dockerfile` is rewritten to a file that is never generated (found 2026-10-02, fixed by `cfa9d69f`, verified live 2026-11-20)

**Severity:** High — `stacker deploy` fails at build for the most natural
spelling of "my Dockerfile is in the project root". **File:**
`src/console/commands/cli/deploy.rs` (`normalize_generated_compose_paths`,
~`:661-670`).

### Repro (verified on `ea01dbb`)

```yaml
# Dockerfile exists in project root
app:
  type: custom
  dockerfile: Dockerfile
```

```console
$ stacker deploy --target local --dry-run --force-rebuild
  App build source: context=..., dockerfile=.../.stacker/../.stacker/Dockerfile
$ grep -A2 build .stacker/docker-compose.yml
    context: ..
    dockerfile: .stacker/Dockerfile        # ← does not exist
$ ls .stacker/
docker-compose.yml                          # ← no Dockerfile, by design
```

### Root cause

The normalizer unconditionally rewrites `dockerfile: Dockerfile` (and
`./Dockerfile`, and `None`) → `.stacker/Dockerfile`. But when
`app.dockerfile` is set explicitly, the generator deliberately does NOT
create `.stacker/Dockerfile` — asserted by the test at `deploy.rs:5591`
("Custom Dockerfile should not be overwritten / .stacker/Dockerfile should NOT
be generated"). The rewrite contradicts the generator's own invariant.

### Fix direction

Skip the `dockerfile:` rewrite when `config.app.dockerfile` is set (rewrite to
the configured path relative to the compose location instead), or drop the
rewrite entirely when the target path doesn't exist on disk. Workaround in
use: rename to `Dockerfile.custom` (rewrite only matches
`None | "Dockerfile" | "./Dockerfile"`).


### ✅ Fixed — dev `cfa9d69f`, verified live 2026-11-20

With `app.dockerfile` set, the generator never writes `.stacker/Dockerfile`
(the user's own file is the build input), and the compose rewrite now knows
it: an explicit `app.dockerfile` keeps — or restores — its configured path,
so the build can never point at the file that is never generated.

Verified live: a project with `app.dockerfile: Dockerfile` deploys locally
with exit 0 and the generated compose carries `dockerfile: Dockerfile`
(was `.stacker/Dockerfile`).

**How to verify:** the entry's repro — `app.dockerfile: Dockerfile` plus a
real `Dockerfile` at the project root, `stacker deploy --target local` must
succeed and `.stacker/docker-compose.yml` must reference `Dockerfile`, not
`.stacker/Dockerfile`.

## 10. 🟡 OPEN — `AppSource` accepts unknown fields silently

**Severity:** Medium — the whole `cap_add`/`privileged`/`platform` class of bug
keeps recurring; each new unknown key is silent config loss. **File:**
`src/cli/config_parser.rs:196` (`AppSource`), service struct at `:313`.

### Repro (verified on `ea01dbb`)

```yaml
app:
  type: custom
  image: nginx:alpine
  totally_unknown_key: true
```

```console
$ stacker config validate
✓ Configuration is valid        # key is dropped without a word
```

### Root cause

`AppSource` (and `ServiceDefinition`'s source struct) derive plain
`Deserialize` with no `deny_unknown_fields`. The contract structs DO deny
(`ConfigContract` at `:919`, `RawFieldPolicy` at `:1000`,
`RawTargetConfigContract` at `:1295`) — so strictness exists in the codebase,
it just never reached `app:`/`services[]`. Known instances of the resulting
loss: `app.platform`, `app.privileged` (fixed `ea01dbb6` alongside `cap_add`),
and anything the generator forgets tomorrow.

### Fix direction

Add `#[serde(deny_unknown_fields)]` to `AppSource` and the service source
struct. Expected fallout: templates in
`stacker-project-examples/stacker-projects/` carrying junk keys will start
failing validation — that is the point (loud now, broken later otherwise).
If a softer landing is wanted, emit a `W00x: unknown key 'x' ignored` warning
from a pre-pass over the raw YAML first, then turn on the hard error after the
catalog is clean.

## 11. 🟡 NOT CONFIRMED — Quick Deploy 404s when `stacker.yml` `version` differs from the baked snapshot's (found 2026-10-17)

**Severity:** Medium - the stack cannot be deployed through its Quick Deploy
link at all. **Files:** `src/routes/oneclick_deploy/clone.rs:122-145`,
`src/db/baked_snapshot.rs` (`resolve`, `resolve_latest`).

### Observed (dev, 2026-10-17)

`stacker-projects/linkding/stacker.yml` declares `version: "1.27.0"` (the
application's version). The only healthy baked snapshot for `linkding` /
`hetzner` is recorded as version `1.0.0`. The clone request carries the
`stacker.yml` version, so the clone answers:

```
404 {"error":"No baked snapshot found",
     "details":"no healthy baked snapshot for stack 'linkding' (provider: hetzner) in the registry"}
```

Stacks whose `stacker.yml` has no `version` (`freshrss`, `mealie`,
`stirling-pdf`, `floci`) take the `resolve_latest` path and are not affected.

### Root cause (by reading, not yet confirmed by a test)

When the request has a `version`, `clone.rs:124` calls
`baked_snapshot::resolve(stack, version, provider)`, an exact match on
`baked_snapshots.version`. The `stacker.yml` `version` and the bake's version
are two different numbers with nothing keeping them in step, so any stack
whose declared version differs from the recorded bake version 404s. The
message also hides the cause: it does not say which version was asked for.

### Open questions before a fix

- Which number is the contract: the app version in `stacker.yml`, or a
  separate bake/template version? Decide, then record bakes under it.
- Should a missing exact version fall back to the latest healthy snapshot
  (with a warning), or stay a hard error with the requested version in the
  message?

## 12. ✅ FIXED — `stacker install <template>` writes no `.env`, so `${VAR}` defaults from `.env.example` are missing (found 2026-10-19, fixed 2026-11-20)

**Severity:** Medium - a marketplace template whose `stacker.yml` reads a
plain (non-secret) value through `${VAR}` cannot be deployed after
`stacker install`.

### Reproduced (2026-10-19, CLI `1cd524e`)

```console
$ stacker install local-ai-packaged --domain local-ai-packaged.try.direct --key <key> --region fsn1 --file ./stacker.yml --force
OK: stacker.yml written
$ stacker deploy --target cloud --key <key> --force-new --no-hooks
✗ Environment variable not found: $FLOWISE_USERNAME
```

`FLOWISE_USERNAME=admin` lives only in the template's `.env.example`; the
install writes `stacker.yml` and nothing else, so every `${VAR}` whose value
is a default in `.env.example` (not a contract-generated secret) is unset.
Deploying from the template's own directory (with `.env` created from
`.env.example`) works.

### Expected

`stacker install` materializes the template's `.env.example` defaults (and
the contract's generated values) into `.env`, or the deploy treats a
`.env.example` default as the value.

### ✅ Fixed (2026-11-20) — stacker `fix/install-file-set-12-33` (with #33)

Both options from the expected are in: `stacker install` materializes the
template's file set and seeds `.env` from the `.env.example` defaults (never
overwriting what is already there), and the `${VAR}` resolver treats
`.env.example` as defaults under the env file — so a template default is
honoured even when `.env` was never written. The env file overrides the
example.

**How to verify:** `stacker install <template> --file ./stacker.yml --force`
into an empty directory must write `.env` (from the template's
`.env.example`), and `stacker deploy` must not fail on a `${VAR}` whose
value is an `.env.example` default (the entry's `FLOWISE_USERNAME` case).

## 13. 🟠 NOT CONFIRMED — bake finalize drops the build box's volumes before it checks for secret conflicts (found 2026-10-26)

### Observed (2026-10-26)

`POST /api/admin/bake` on a healthy build box failed with "the same secret value
is declared under 2 protected fields (EMBEDDING_BINDING_API_KEY,
LLM_BINDING_API_KEY)". The report said the stack was already stopped and its data
volumes dropped, so the box could not be baked again and a new one had to be
deployed.

### Root cause (by reading `src/helpers/bake_finalize.rs`, not yet confirmed by a test)

`finalize_build_box` runs the volume reset (stage 2, around line 484) before
`parameterize_embedded_secret_values` (stage 3), which is where the conflict is
detected. The conflict depends only on the compose and `.env` already read in
stage 1, so it could be checked before anything destructive runs.

### Fix direction

Run the conflict check (and the other checks that need only the files read in
stage 1) before the teardown, and keep the stage 3 rewrite where it is. Test:
a build box whose `.env` has two protected keys with one value fails without
running any volume reset command.

## 14. 🟡 NOT CONFIRMED — the secret-conflict check also rejects `provided` keys that share a value (found 2026-10-26)

### Observed (2026-10-26)

Same bake as #13. Both keys are `mutability: provided`: the buyer enters them on
Quick Deploy, and nothing regenerates them. A buyer can reasonably use one OpenAI
key for both the LLM and the embedding endpoint. The message says "each is
regenerated independently per buyer", which holds for `generated` keys only.

### Open questions before a fix

- For `provided` keys, the bake parameterizes embedded copies by value. When two
  `provided` keys share a value, should the embedded copy go to either key, or
  should bake still refuse but say why (the template author used one value for
  two buyer inputs)?
- At minimum the message should not claim regeneration for `provided` keys.

## 15. 🟠 NOT CONFIRMED — clone defaults to `cpx11`, which Hetzner no longer offers in fsn1/nbg1/hel1 (found 2026-10-26)

### Observed (2026-10-26)

`POST /api/v1/deploy/clone` without `server_type` failed with Hetzner 422
"unsupported location for server type". The Hetzner API lists `cpx11` as
deprecated and unavailable in fsn1, nbg1, hel1 and sin (available only in ash and
hil). The same request with `server_type: cpx22` succeeded.

### Root cause (by reading)

`default_server_type()` in `src/routes/oneclick_deploy/clone.rs` returns
`"cpx11"`, and `default_region()` returns `"fsn1"`, so the two defaults together
can no longer create a server.

### Fix direction

Default to the server type the snapshot was baked on (or the stack's
`deploy.cloud.size`), not a fixed name. Test: a clone request without
`server_type` uses the snapshot's type.

## 16. 🟡 NOT CONFIRMED — the cloud deployment lock records `ssh_key: null` (found 2026-10-26)

### Observed (2026-10-26)

After `stacker deploy --target cloud --key <saved cloud>`, the
`.stacker/deployment-cloud.lock` had `ssh_key: null`, although the CLI had just
saved the server's key to `~/.config/stacker/ssh/server-<id>_ed25519` and that
key logs in. Tools that read the lock to reach the server (for example a bake
script) cannot connect.

### Fix direction

Write the saved key path into the lock. Test: after a cloud deploy, the lock's
`ssh_key` points to an existing key file.

## 17. 🟠 NOT CONFIRMED — a bake reports `done` and offers the snapshot while the Hetzner image is still `creating` (found 2026-10-26)

### Observed (2026-10-26)

`GET /api/admin/bake/{id}` returned `done` with an `image_id`. A Quick Deploy started
right after failed; the clone call answered 502 "Hetzner clone failed" with Hetzner
422 `image not yet available`, and the Hetzner API showed the image in status
`creating`. The buyer-facing message was only "Deploy failed: 400: Bad Request".

### Fix direction

Mark the bake `done` (and the snapshot resolvable for clone) only after the image is
`available`, or have clone answer a clear "snapshot still being prepared, retry in a
few minutes" instead of a generic failure. Test: a snapshot whose image is
`creating` is not offered to clone.

## 18. 🟡 NOT CONFIRMED — no generated secret type can satisfy a "must contain a symbol" password rule (found 2026-10-27)

### Observed (2026-10-27)

PipesHub refuses an admin password without an uppercase letter, a lowercase letter,
a digit and one of `#?!@$%^&*-`. `generator_shell_expression`
(`src/console/commands/cli/init.rs`) offers `hex`, `base64` (`+/=` only) and
`alphanumeric`, none of which guarantees those classes, so the password has to be
`provided` by the buyer instead of generated. A field `pattern` cannot express the
rule either: patterns compile with the `regex` crate, which has no look-ahead
("look-around ... is not supported").

### Fix direction

A `password` generated type that guarantees one character of each class (with a
configurable symbol set), so stacks with complexity rules can generate the admin
password per clone. Test: 1000 generated values all match the four classes.

## 19. 🟡 NOT CONFIRMED — a cloud deploy uploads project files without their executable bit (found 2026-10-27)

### Observed (2026-10-27)

`scripts/n8n-entrypoint.sh` is `-rwxr-xr-x` in git and locally. After
`stacker deploy --target cloud` it was `-rw-r--r--` in
`/home/trydirect/project/scripts/` on the server, so a container that bind-mounts
it and execs it directly crash-looped with
`exec /docker-entrypoint.sh failed: Permission denied`.

### Fix direction

Keep the source file mode when uploading project files (at least the owner
execute bit). Test: an executable file in the project arrives executable on the
server.

## 20. 🟠 FIXED IN CODE — a deploy ends `paused [port_conflict]` while the stack is up and healthy on that port (found 2026-10-27, confirmed 2026-11-12, fixes shipped 2026-11-16/19, live re-test pending)

### Observed (2026-10-27)

`stacker deploy --target server` of a changed stack onto the server it already
ran on: deployments #1513 and #1514 both ended `paused [port_conflict]`. Right
after #1514 the stack's own new container held the port (`Up 36 seconds
(healthy)`, `0.0.0.0:5678->5678`), no other container used it, and the app
answered normally. The redeploy itself worked; only its status says it did not.

2026-10-28: the same on a fresh cloud deploy (#1517, new Hetzner server, no
earlier stack on it): `paused [port_conflict]`, while the stack was up and
healthy on its port and nothing else held it. The lock also recorded
`server_ip: null` although the CLI printed the IP.

### Confirmed (2026-11-12, stacker-cli v0.3.6)

Third occurrence, second one on a server this same deploy had just created, so
nothing could have held the port before it.

```
stacker deploy --target cloud --key=htz-0 --force-new
```

on `awesome-selfhosted-stacker/stacker-projects/n8n` (version 2.0.0), from a
clean `git clone`. The run reported:

```
✓ Your SSH key authorized (~/.ssh/id_ed25519.pub)
✗ Deployment #1527 ended as 'paused' [port_conflict]
  A port this stack needs is already in use on the target host (often by
  another already-deployed stack, e.g. statuspanel). Free the port or change
  it in stacker.yml, then redeploy.
```

The stack was in fact running. Server 948, <server-ip>, checked from outside
right after the failure:

```
$ curl -sS -D - -o /dev/null http://<server-ip>:5678/
HTTP/1.1 200 OK
Content-Type: text/html; charset=utf-8

$ curl -s http://<server-ip>:5678/ | head -c 300
... <meta name="n8n:config:rest-endpoint" content="cmVzdA==" ...

$ curl -s -o /dev/null -w "%{http_code}" http://<server-ip>:5678/healthz/readiness
200
```

n8n's own readiness endpoint answers 200 and the HTML carries n8n's config
marker, so the container that holds 5678 is the one this deploy started.

This removes the remaining innocent explanation. #1513 and #1514 were
redeploys onto an occupied host and #1517 was a fresh server; #1527 is a fresh
server **and** the port is demonstrably held by this stack's own healthy
container. The check is reporting the deployed stack as its own conflict.

2026-11-13: fourth occurrence, again on a server this same deploy had just
created (deployment #1533, `stacker deploy --target cloud --key htz-10`,
fresh Hetzner cpx22, stacker-cli `b3243031`). This time the precheck fired
mid-run, after the stack was already up: the pause reason is
`PRECHECK_PORT_CONFLICT\nRequired ports 5678 are already occupied`, and the
listeners it lists are `docker-proxy` holding `5678` for `project-n8n-1` -
this deploy's own container (`stacker deployment events --json`). n8n
answered 200 on `/` and `/healthz/readiness` minutes later.

**Impact beyond a wrong status line.** A deployment left in `paused` is not
just cosmetic: it needs `stacker resolve` to clear, it misreports in any
automation that reads deployment state, and it teaches a first-time user that
the deploy failed when their app is already serving. For a quickstart meant to
end in "open this URL", that is the whole first impression.

### Fix direction

Exclude the containers of the stack being deployed (same compose project) when
checking whether its ports are taken. Test: redeploying a running stack with
unchanged ports does not report a port conflict.

### Fixes shipped (tfa 2026-11-16, stacker 2026-11-19) — live re-test pending

Three checks reported the stack's own containers as port conflicts:

1. The tfa role pre-flights — fixed by PR #149 (a port held by the stack's own
   container is replaceable) and PR #150 (recognise the shipped stack by its
   `my.stacker.service` label, and stop the n8n role's legacy `docker compose
   up` from starting a second copy of the app).
2. The CLI's remote pre-flight (`check_remote_host_port_conflicts`) — it SSHed
   `ss`+`docker ps` and flagged the stack's own published ports as occupied
   before `docker compose up` would have replaced those very containers. It
   now matches tfa's identification: containers labelled with this compose
   file's own service names are skipped, and `docker-proxy` listeners defer to
   the container section, which can tell who published them (stacker
   `fix/own-stack-port-conflict-20`).
3. The local pre-flight already excluded own containers.

Not closed yet: per tfa #150 the close-out is a live
`stacker deploy --target cloud --server <saved>` of a running stack ending
`completed`.

**How to verify (live, on a test server):** redeploy a running stack with
unchanged ports — `stacker deploy --target server ...` twice in a row on the
same host must end `completed`, not `paused [port_conflict]`. The 2026-11-13
shape is the one to reproduce: the stack already up (`project-<app>-1`
holding the app port, answering HTTP 200), same ports, second deploy. The
CLI pre-flight half is visible without the pipeline: no "Host port conflict
detected before deploy" may appear on the second run.

## 21. 🟠 NOT CONFIRMED — a bake of a `--target server` deployment records no server type, so Quick Deploy offers the default size (found 2026-10-27)

### Observed (2026-10-27)

n8n 2.0.0 was baked from a build box created as a Hetzner `cpx22`, but redeployed
with `stacker deploy --target server` before the bake. Quick Deploy prepare then
offered `cpx32` ($26/mo) instead of `cpx22`. `admin_bake.rs` records the snapshot's
`server_type` from the deployment's server row (`p.server.server`); the consumer
falls back to its default (`cpx32`) when it is empty. Guess, not checked in the
DB: the server row of a server-target deployment has no type.

### Fix direction

Take the snapshot's server type from the provider (the Hetzner server the image was
made from), not from the deployment's server row, or refuse a bake whose server
type is unknown. Test: a bake of a box with no recorded type stores the provider's
type.

## 22. 🟡 NOT CONFIRMED — the CLI finds a project by downloading every project of the account under a 30 s timeout (found 2026-10-27)

### Observed (2026-10-27)

`stacker deploy --target cloud` failed twice at "Resolving project" with
"request or response body error: operation timed out". `find_project_by_name`
(`src/cli/stacker_client.rs`) calls `list_projects()` and filters locally. For an
account with 367 projects the response is 4.9 MB (single projects up to 0.7 MB);
it took 3 s once and was still streaming after 120 s another time, against the
client's 30 s timeout. No server was created by the failed runs.

### Fix direction

Look the project up by name on the server (a filtered endpoint, or the lock's
`project_id` when present) instead of listing the whole account, and keep list
responses free of full project bodies. Test: resolving a project does not fetch
other projects.

## 23. ❌ WITHDRAWN - "resubmit keeps the old version's contract"

Not a bug. The resubmit was refused (400, `MARKETPLACE_CONFIG_CONTRACT_SECRET_POLICY_REQUIRED`), so no new version was created and the bake used the only stored one. The refusal was hidden by an output filter on the reporter's side.

## 24. ✅ FIXED — the secret redactor masks any key whose name contains "secret", including a boolean flag (found 2026-11-12, fixed 2026-11-12)

### Observed (2026-11-12)

The template the marketplace serves for `n8n`, read straight from the public
API:

```
$ curl -s https://try.direct/stacker/api/templates/n8n
...
no_secrets_confirmation  ->  ***REDACTED***
POSTGRES_PASSWORD        ->  ***REDACTED***
N8N_ENCRYPTION_KEY       ->  ***REDACTED***
ADMIN_PASSWORD           ->  ***REDACTED***
```

`marketplace.no_secrets_confirmation` is a boolean flag, not a secret. It is
masked because its name contains the substring "secret", and the replacement
is a string, so the served `stacker.yml` no longer parses as the schema
expects.

The passwords above are generated per deployment and have no business being
in the served template either, but masking them at least fails safe. Masking
the flag fails loud.

### Why it matters

This is what `stacker install <slug>` writes to disk. A first-time user runs
install, gets a `stacker.yml`, runs the deploy command the CLI itself
printed, and it refuses to parse. It is the root cause behind gate 2 of the
CLI-16 video script, which is why that video cannot be filmed as a real run.

Same request, same response: the served template still carries
`${BASE_PATH}/stacker-project-test` and no `SSH_KEY_PATH`, i.e. the fix
merged in awesome-selfhosted-stacker (#68) has not reached what the API
serves. Separate problem, same blast radius for a first run.

### Fixed (2026-11-12)

`src/helpers/redact.rs`: a boolean is never redacted, in all three paths that
could mask one - the JSON key/value entry form, the JSON direct-key form and
the YAML mapping. Masking a boolean cannot protect anything and does change
the value's type, which is the damage here. Numbers are still redacted on
purpose: a numeric token is conceivable, a boolean secret is not.

Substring matching itself was left alone. Narrowing it is a larger change
than this bug needs, and the provenance-based approach below is still the
right direction for a separate pass.

Two regression tests, one per format, written first and confirmed failing
against the previous code.

**Not verified yet:** that the deployed API stops returning `***REDACTED***`
for that flag. The fix is on `dev`; re-run
`curl -s https://try.direct/stacker/api/templates/n8n` after it ships.

### Fix direction (for the wider pass)

Redact by value provenance and an explicit key list, not by substring match
on the name. Test: a key named `no_secrets_confirmation` with a boolean value
survives serialization unchanged.

Full install-to-deploy captures from the run that found this live in
`blog/docs/tiktok-scripts/stacker-cli/captures/CLI-16/findings-real-run.md`.

## 25. ✅ FIXED — `stacker status` in a project directory reports a different, months-old deployment (found 2026-11-12, fixed 2026-11-19)

### Observed (2026-11-12, stacker-cli v0.3.6)

Immediately after `stacker deploy --target cloud --key=htz-0 --force-new`
created deployment **#1527** on server **948** (`<server-ip>`), running
`stacker status` in that same project directory printed:

```
✓ Deployment #503 — status: completed
  Project ID:      84
  Created:         2026-07-30T08:17:50.085304Z

── Server ─────────────────────────────────
  Name:            n8n-server (id=290)
  IP:              <other-server-ip>
```

A deployment from 30 July, on a different server, for a different project id.
Nothing on screen says the reported deployment is not the one just run.

Mechanism, observed in the same run rather than guessed: the deploy renames
the project to the `name` in `stacker.yml` (`n8n`), which collides with an
older project of that name on the account. `stacker status` then resolves to
the older one and reports its newest completed deployment, on a server that
has since been decommissioned. `stacker agent status` and `stacker agent
health` resolve through the lock and showed the truth throughout.

### Why it matters

This is the command `SKILL.md` section 11 puts first in the post-deploy
verification checklist, and the command the deploy itself suggests under
"Next Steps". Following that advice after a failed deploy returns a green
`completed` from July. Anyone trusting it concludes the deploy worked.

Combined with #20, the two failure modes point opposite ways: the deployment
that worked is reported `paused`, and the status command reports `completed`
for a deployment that is not the one in question.

### Fix direction

Resolve status from the local deployment lock first, fall back to identity
only when there is no lock, and name the deployment id and server being
reported so a mismatch is visible. Test: `stacker status` right after a deploy
reports that deploy's id.

### ✅ Fixed (2026-11-19) — stacker `fix/status-lock-resolution-25`

Per the entry's fix direction: `stacker status` resolves from local evidence
first — the pinned `deploy.deployment_hash`, then this directory's
deployment lock (recorded hash, or the deployment id for locks older than
#55) — and only then falls back to the project-name lookup. The resolution
says what it resolved (`resolved deployment <hash> (from
.stacker/deployment-server.lock, target: server)`), and when the name lookup
still reports a different deployment than the lock points at, a warning
names both ids and the pinning commands — the mismatch is visible instead of
silently wrong.

Test: `status_deployment_ref` (pin wins, then lock hash, then lock id, name
lookup only with no local evidence) and `lock_mismatch_warning`.

## 26. 🔴 CONFIRMED — a cloud deploy says the SSH key is authorized, and neither that key nor the saved backup key can log in (found 2026-11-12)

### Observed (2026-11-12, stacker-cli v0.3.6)

Deployment #1527, server 948, `<server-ip>`. The run printed both of these:

```
✓ Local SSH backup key saved: ~/.config/stacker/ssh/server-<id>_ed25519
✓ Your SSH key authorized (~/.ssh/id_ed25519.pub)
```

Both are refused:

```
$ ssh -i ~/.config/stacker/ssh/server-<id>_ed25519 root@<server-ip>
root@<server-ip>: Permission denied (publickey,password).

$ ssh -i ~/.ssh/id_ed25519 root@<server-ip>
root@<server-ip>: Permission denied (publickey,password).
```

The server is alive and serving the stack on 5678 (see #20), so this is not an
unreachable host - it is a host nobody holds a key to.

### Why it matters

`AGENTS.md` in awesome-selfhosted-stacker treats the `✓ Your SSH key
authorized` line as the gate for testing SSH, and states that a server you
cannot SSH into is broken infrastructure rather than something to work around.
Here the line is printed and the access does not exist, which makes the gate
useless. It also leaves the operator unable to investigate the very failure
the deploy reported, and unable to clean up the machine by hand.

This may share a root with #16 (`the cloud deployment lock records
ssh_key: null`) - both are about key material the deploy believes it placed.

### Fix direction

Verify the key after installing it, with one real connection, before printing
the authorized line; fail the deploy if it does not open. Test: the line is
printed only after a successful authentication.

## 27. ✅ FIXED — `stacker install --domain` is accepted and silently ignored (found 2026-11-12, fixed by PR 336 on 2026-11-13, verified 2026-11-20)

### Observed (2026-11-12, stacker-cli v0.3.4)

`stacker install n8n --name n8n-demo --domain <a-domain> --region fsn1 --size cpx22`.

`--domain` does not reach the written file: `install.inputs.commonDomain`
stayed at the template default `n8n.example.com`. No warning, exit 0.

**Correction (2026-11-12).** This entry first said `--region` and `--size`
*did* land in the file. They did not. `fsn1` and `cpx22` appeared there
because they are the n8n template's own defaults, so the flags looked
honoured while being dropped like the rest. Found by the author of PR 336,
who traced it: for a template the server holds and no local `stacker.yml`,
install builds no deploy form, and cloud overrides are only ever applied to a
deploy form - so `--key`, `--key-id`, `--region`, `--size` and `--provider`
are all dropped. `--domain` and `--set` do reach the server and are stored on
the project, but never the file, so a later `stacker deploy` cannot see them.

`--key` is honoured at deploy time as a credential override, which is what
made it look like it worked somewhere.

### Why it matters

A flag the CLI accepts and discards is worse than one it rejects: the
operator believes the domain is set, and finds out when TLS or the webhook
URL is wrong. It also forced the CLI-16 video script to film a shorter
command than the one that reads best, because a typed flag the machine
ignores cannot go on screen.

### Fix direction

Either write the flags into the file install writes, or refuse the ones that
have no effect there. Test: a value passed to `--domain` appears in the
generated file.

PR 336 takes the first route for the no-deploy-form path: `--domain` and
`--set` into `install.inputs`, the cloud flags into `deploy.cloud`, and a
message on stderr naming any flag it could not write.


### ✅ Fixed — PR 336 (merged 2026-11-13), verified 2026-11-20

The entry's fix direction already named the winning route: PR 336 wrote the
flags into the file install generates for server-held templates —
`--domain`/`--set` into `install.inputs`, `--key`/`--key-id`/`--provider`/
`--region`/`--size` into `deploy.cloud` (creating the block when a provider
is given, since one without a provider does not parse), and a stderr note
naming any flag it could not write. Confirmed in `dev`:
`write_install_flags`/`install_file_flags` in
`src/console/commands/cli/marketplace.rs`.

The acceptance line ("a value passed to `--domain` appears in the generated
file") now has a direct file-level regression test
(`install_domain_appears_in_the_generated_file`).

**How to verify:** `stacker install <template> --name x --domain a.example.com
--region fsn1 --size cpx22` — the generated `stacker.yml` must contain
`install.inputs.commonDomain: a.example.com` and a `deploy.cloud` block with
the region/size (before PR 336 the file kept the template defaults and the
flags were dropped silently). Unwritable flags print a `Not written to ...`
note on stderr.

## 28. ✅ FIXED — install and deploy report different project ids for the same project (found 2026-11-12, fixed 2026-11-21)

### Observed (2026-11-12, stacker-cli v0.3.4)

In one unbroken run, `stacker install` printed `Installed 'n8n' as project
#818` and the deploy that followed resolved `n8n-video-demo (id=817)`.

Unexplained. Related to 25, where the deploy renames the project to the
`stacker.yml` `name` and collides with an older project of that name - but
that mechanism explains a *stale* resolution, not two different ids inside
one run.

### Why it matters

Any instruction that says "note your project id" is unreliable, and so is
any support conversation that asks for it. The video scripts mask both ids
rather than show either.

### Fix direction

Find which of the two is authoritative and make both commands print it.
Test: install and the deploy that follows report the same id.

### ✅ Fixed (2026-11-21) — stacker `fix/install-deploy-one-project-id-28`

### The chain, established first

A project's identity is `(user, name)` — the deploy chain's
"resolve-or-auto-create" already assumes it: it looks the name up, syncs the
`stacker.yml` metadata into the row it found (`Found project ... syncing
metadata`), or creates one row. Install did not participate in that identity
at all:

1. **Install always inserted.** `insert_project_from_form` created a new
   project row on every install, never consulting names — a repeat install
   under a name that already existed made a *second* row. Reproduced in a
   test before the fix: install as `My N8n`, then `my n8n` → projects #1 and
   #2.
2. **Name lookups resolved arbitrarily.** The CLI's `find_project_by_name`
   took the *first* name match out of the unsorted `/project` list, so with
   two rows of one name the older won. That is the observed pair: install
   printed the row it had just made (#818), the deploy that followed
   resolved the older #817.
3. **Spelling made a third class of miss.** Install stores
   `sanitize_project_name(name)` while the deploy chain looked up — and
   created — the raw `stacker.yml` name (`My N8n` vs `my_n8n`), so a lookup
   could miss the installed project entirely and create yet another row.

### What the fix does

- **Install resolves-or-creates like the deploy chain.** A project of that
  (user, normalized) name is reused and synced — metadata and request_json
  updated, the same words the deploy chain prints — instead of duplicated.
  Both install paths (stack template and catalog application) go through it.
- **Name resolution is normalized and deterministic.** Both the CLI
  (`find_project_by_name`, `find_project`) and the install-side lookup
  compare names after `sanitize_project_name`, and among legacy duplicates
  (nothing enforced uniqueness before) pick the newest row — the id most
  recently printed is the one every later lookup resolves.

So install prints the row the deploy will resolve: one name, one project,
one id.

### Tests

Red first (`tests/marketplace_install_identity.rs`): installing twice under
one name reported `#1` and `#2` — the bug in one line. Now it reports one id
and one row, and a different name stays a separate project. Unit tests pin
the sanitized matching and the duplicate pick.

The fix also carries two test-infrastructure repairs the honest full run
surfaced (see below): marketplace fixture seeding is serialized (parallel
upserts of a row with two unique keys raced on the non-arbiter index and
failed with `duplicate key` at random), and the rating suite resets the
shared template's ratings/product link per test (assertions observed each
other's writes).

**How to verify:**

```bash
stacker install <template> --name my-n8n     # Installed '<slug>' as project #N
stacker deploy                               # must resolve project #N too
```

Both must print the same id. Repeat the install with the same name (or the
same name spelled `My N8n`): still #N, and one project row in
`stacker deployment state` / `stacker projects`.

Test status: `cargo test --no-fail-fast` — 3053 passed / 5 failed / 44
ignored across 133 suites. All five failures are pre-existing test flakes,
not this change: 4× the known `tests/agent_sweep.rs` family and one
`project_team_seats` `PoolTimedOut` under full-suite load (30/30 in
isolation). Note for anyone reading older entries: plain `cargo test` stops
at the first failing target, so earlier "full suite" runs only ever covered
the ~15 targets up to `agent_sweep`; this entry was verified with
`--no-fail-fast`.

## 29. ✅ FIXED — `stacker agent install` refuses when `deploy.server.host` is empty, right after a cloud deploy created the server (found 2026-11-12, fixed 2026-11-19)

### Observed (2026-11-12, stacker-cli v0.3.4)

`stacker deploy --target cloud` created the server and reported its address.
`stacker agent install`, run next in the same directory, failed because
`deploy.server.host` in `stacker.yml` is empty - which it is by design for a
cloud deploy, where the host does not exist until the deploy makes it.

### Why it matters

It is the next step the cloud deploy itself suggests, and the agent is how
every later operation is meant to run. The operator has to copy the address
out of the deploy output and edit `stacker.yml` by hand to continue, which is
exactly the file the tool generates.

### Fix direction

Resolve the host from the deployment lock when `deploy.server.host` is empty,
the way `agent status` already does. Test: agent install succeeds
immediately after a cloud deploy with no manual edit.

### ✅ Fixed (2026-11-19) — stacker `fix/agent-install-blank-host-29`

Per the entry's fix direction: the host is resolved from the deployment
lock, the way `agent status` resolves the deployment itself. A blank
`deploy.server.host` now behaves like "not configured" everywhere in the
install flow — the server selector falls back to the project's server
instead of strict-matching an empty string, the deploy form falls back to
the platform's server record, and the local-SSH path fills host/user/port/
key from the lock (ignoring the loopback a local deploy leaves behind).

Tests: the selector accepts a blank configured host (it refused before),
and `effective_server_config` prefers the configured host, then the lock,
then nothing.

**How to verify (live, on a test server):** `stacker deploy --target cloud
...` into a fresh project, then `stacker agent install` in the same
directory **without editing stacker.yml** — it must install using the host
from `.stacker/deployment-*.lock` instead of refusing on the empty
`deploy.server.host`.

## 30. ✅ FIXED — the marketplace serves a template version older than the source repository (found 2026-11-12, fixed 2026-11-19)

### Observed (2026-11-12)

`curl -s https://try.direct/stacker/api/templates/n8n` returns a template
carrying `${BASE_PATH}/stacker-project-test` and no `SSH_KEY_PATH`. That is
the pre-fix shape: the replacement landed on `awesome-selfhosted-stacker`
`main` earlier the same day (PR 68) and the API still serves the old one.

### Why it matters

`stacker install` writes what the API serves, so a fix merged in the template
repository does not reach anyone until whatever syncs them runs. In this case
the stale template points the first deploy at an SSH key that exists only in
that repository's test fixtures, which is the failure PR 68 was written to
remove.

### Fix direction

Establish when and by what the catalogue is refreshed from the repository,
and surface the template's source commit in the API response so a stale copy
is visible rather than inferred. Test: a template change merged to `main`
appears in the API within the documented interval.

### ✅ Fixed (2026-11-19) — stacker `fix/marketplace-source-commit-30`

Established first, as the direction asks: **nothing refreshes the catalogue
from the source repository** — no sync job, cron, DAG, CI step or webhook
exists. The catalogue is a snapshot of the last manual `stacker publish`
(and its review), so PR 68 could not arrive until someone re-published. The
contract is now documented in `docs/MARKETPLACE_PUBLISH.md` ("Where catalogue
content comes from"): the publish *is* the refresh, and it is manual.

And staleness is now visible rather than inferred: every publish records the
git commit of the checkout it was made from (`source_commit`, best-effort
`git rev-parse HEAD`; absent for non-git checkouts and pre-existing versions),
stored on `stack_template_version` and returned in the public detail API —
`GET /api/templates/<slug>` → `item.latest_version.source_commit`. Set on
create, update and resubmit, the three places a version is written.

Tests: the publish body carries the commit (and omits it when unknown), the
git output parser accepts only an object id, and a full round-trip
(create → approve → public detail) asserts the API surfaces the commit.

**How to verify:** `stacker publish` from a git checkout of the template
repository, then
`curl -s https://<host>/stacker/api/templates/<slug> | jq '.item.latest_version.source_commit'`
— must print the checkout's HEAD sha (absent only for non-git checkouts and
pre-existing versions). The staleness half is inherent and now documented:
a merge to the source repo appears in the API only after the next publish
(`docs/MARKETPLACE_PUBLISH.md`, "Where catalogue content comes from").

## 31. ✅ FIXED — `agent deploy-app --image` recreated the container without its published ports (found 2026-11-12, fixed 2026-11-12)

### Observed (2026-11-12, stacker-cli v0.3.4)

`stacker agent deploy-app <app> --image <ref> --force` on a running n8n
stack: the container came back with `PORTS: -` where it had been
`5678:5678`, and the port refused connections afterwards. The container also
drifted out of compose naming. The documented recovery was to call
`deploy_app` through `agent exec` with `compose_content` and
`force_config_overwrite`, which is not the command the CLI offers.

### Cause

The request carried no compose. `local_config_files_for_agent_deploy`
(`src/console/commands/cli/agent.rs`) returns early when no environment
resolves, and a template-based project resolves none - it declares neither
`deploy.environment` nor an `environments:` block. With no
`compose_content`, `--image` is all the agent has, so it recreates the
container from the image alone and every port, volume and network declared
in the compose is gone.

Two plausible-looking causes were wrong and worth recording, because both
read as correct from the source: the missing `deploy.compose_file` branch and
the missing-compose-file branch are unreachable here.
`resolve_environment_config` always supplies a conventional
`docker/<env>/compose.yml` (`src/cli/config_parser.rs`), so the function
never reaches either - it bails on the environment first. Instrumenting the
early returns settled it in one run.

### Fixed (2026-11-12)

When no environment resolves, send the compose the deploy generated into
`.stacker/`. One branch. Projects that do resolve an environment are
untouched, as are the other early returns. Regression test with the n8n
template's exact shape, written first and confirmed failing against the
previous code.

**Verified live (2026-11-13).** `stacker agent deploy-app n8n --image
n8nio/n8n:2.47.7 --force` against the running stack on the fresh VPS of §20's
fourth occurrence (deployment #1533). The request carried the full generated
compose (`compose_content` with `ports: ["5678:5678"]`), the container was
recreated (n8n log "Initializing n8n process" at 12:44:11), and the port
survived: `/` and `/healthz/readiness` answered 200 both before and after,
and `agent containers --json` still shows `5678:5678/tcp`. The port loss does
not reproduce.

The same run exposed a follow-up: the recreate did **not** roll the image.
See §35.

## 32. ✅ FIXED — the workflow from `stacker ci export` installed the CLI from a host that does not resolve (found 2026-11-08, confirmed and fixed 2026-11-13)

### Observed (2026-11-08)

The GitHub Actions template in `src/cli/ci_export.rs:35` installs the CLI with
`curl -fsSL https://get.try.direct/stacker | sh`. `get.try.direct` does not
resolve: `dig +short get.try.direct` returns nothing and `curl` fails with
"Could not resolve host: get.try.direct". The README installs from
`raw.githubusercontent.com`.

The template also runs `stacker deploy --target ...` without building or
pushing an image, while cloud and server deploys require a pre-built
`app.image` (`require_app_image_for_remote_deploy`,
`src/cli/stacker_client.rs:3968-3978`). A project relying on a generated
Dockerfile cannot deploy from this workflow.

Not confirmed: no generated workflow was actually run on GitHub.

### Confirmed and fixed (2026-11-13)

`curl -s -o /dev/null -w "%{http_code}" https://get.try.direct/stacker` returns
`000` - the host does not resolve at all, so this was never a 404 anyone would
notice in a log. It appeared in all four exported pipelines, not only GitHub
Actions: GitLab, Bitbucket and the Jenkinsfile carried the same line.

The URL moves to a single `INSTALLER_URL` constant rendered into every
template, so the four copies cannot drift again, and the command is `| bash`
rather than `| sh` to match the installer's own shebang.

Regression test asserts, for all four platforms, that the generated pipeline
does not mention the dead host and does use the constant.

**Where it is meant to end up:** `get.stacker.my` - stacker.my is the
official site. It is not used yet because `get.stacker.my/install.sh`
currently 301s to the marketing homepage rather than mirroring the file;
until it mirrors, pointing exported pipelines at it would reintroduce exactly
this bug.

**Found while fixing this:** the site itself published `curl -fsSL
https://get.stacker.my | sh` in a blog post, and that URL returns 52 KB of
`text/html`. Anyone following the official instruction piped the marketing
homepage into a shell. Corrected in the same change.

### Fix direction

Point the template at the documented installer URL (or make `get.try.direct`
resolve), and add a build-and-push step when the config has no `app.image`.
Test: render the template and assert the installer URL is the documented one.

## 33. ✅ FIXED — `stacker install` writes only `stacker.yml`, not the template's `scripts/` (found 2026-11-12, fixed 2026-11-20)

### Observed (2026-11-12)

Installing the n8n template into an empty directory wrote only `stacker.yml`,
which references `./scripts/n8n-entrypoint.sh` and
`./scripts/generate-secrets.sh`. The missing bind-mount source can become an
empty directory, and the pre-build hook either is refused while the marketplace
marker is present or fails with "script not found" after the marker is removed.
The same hook failure was reproduced with umami.

### Fix direction

Have `stacker install` materialize the template's full file set, including
scripts (and `.env.example` as `.env`, as noted in §12). Test: a fresh install
contains the referenced files and can proceed to deploy without cloning the
template repository.


### ✅ Fixed (2026-11-20) — stacker `fix/install-file-set-12-33` (with #12)

Per the fix direction: `stacker install` materializes the template's full
file set from `latest_version.config_files` — `scripts/` and the rest —
next to the stacker.yml it writes, and never overwrites a file that already
exists. A fresh install can proceed to deploy without cloning the template
repository.

**How to verify:** install the n8n template into an empty directory — the
files `stacker.yml` references (e.g. `scripts/n8n-entrypoint.sh`,
`scripts/generate-secrets.sh`) must exist afterwards, and the referenced
bind-mount source must be a file, not an empty directory.

## 34. 🟢 OPEN — the hook scanner false-positives on the marketplace template's own `generate-secrets.sh` (found 2026-11-12)

**Still happening 2026-11-15.** Every deploy of the n8n template prints
`[WARN] Hook 'pre_build': [WARNING] Obfuscated eval/execution in 'pre_build'
line 6 — review for hidden commands`. Line 6 is the portability guard that
decides between GNU and BSD `sed`. So the warning fires on our own published
template, on every run.

### Observed (2026-11-12)

After removing the `# @stacker-origin: marketplace` marker as the install
output instructs, deploying an installed template warns:

```
[WARN] Hook 'pre_build': [WARNING] Obfuscated eval/execution in 'pre_build'
line 6 — review for hidden commands
```

Line 6 of the n8n template's `scripts/generate-secrets.sh` is a portable-sed
version probe and wrapper. The template's reviewed hook triggers the warning
in the exact flow that asks users to review hooks.

### Fix direction

Teach the scanner the portable-sed idiom or cite the matched lines. Test:
deploying the n8n template's hook produces no warning.

## 35. ✅ FIXED — `agent deploy-app --image` is ignored once the request carries `compose_content` (found and fixed 2026-11-13)

### Observed (2026-11-13, stacker-cli `b3243031`, agent `1.0.0`)

The live verification of §31, one step further: on the running n8n stack
(deployment #1533),

```
stacker agent deploy-app n8n --image n8nio/n8n:2.47.7 --force --json
```

reported `parameters.image: n8nio/n8n:2.47.7`, `pull: true`,
`force_recreate: true`, and `result.status: "deployed"` with
`container_state: "running"`. The container was recreated (the n8n log
restarts at 12:44:11) but kept the compose's image:

```
$ stacker agent containers --json        # app_code=n8n
image  = n8nio/n8n:2.45.4
ports  = ['5678:5678/tcp', '5678:5678/tcp']
labels = { "org.opencontainers.image.version": "2.45.4",
           "com.docker.compose.image": "sha256:70b8b5d6..." }
```

Nothing pulled 2.47.7. The `docker compose pull` the command does run pulled
the compose's own image.

### Cause

`DeployAppCommand.image` is documented "Optional: specific image to use
(overrides compose file)" (`status/src/commands/stacker.rs:1643-1645`), but
`handle_deploy_app` (`stacker.rs:6616`) never reads `data.image`. The only
mention in the whole flow is `normalize()` trimming it (`stacker.rs:2663`).
The handler writes `compose_content` to disk and runs `docker compose up -d
<service>` (`stacker.rs:7086-7093`), so the compose's own `image:` is
authoritative and the override - image and its pull - apply to nothing.

Before §31's fix this was invisible: template-based projects sent no compose
at all, the container was recreated from the image alone, and `--image` worked
by accident, losing the ports. Now that the CLI sends the generated compose
for exactly those projects, the override silently no-ops for every one of
them.

### Why it matters

This is the "one command to roll out a new image" story (CLI-17). A user
updating n8n gets `status: deployed` and stays on the old version, and the
command record echoes `parameters.image` next to `status: deployed`, which
reads as success. The CLI-17 UPDATE scenes must not be shot until this is
fixed - the command they show does not update.

### Fix direction

Rewrite the target service's `image:` inside `compose_content` when the
override is set - agent-side in `handle_deploy_app` (honours the documented
contract for every client) or CLI-side in
`local_config_files_for_agent_deploy`
(`stacker/src/console/commands/cli/agent.rs:891`, which works against agents
already in the field). Test: `deploy-app <app> --image <ref> --force` on a
running stack leaves the container's `org.opencontainers.image.version` at
`<ref>` and its published ports intact.

### Fixed and verified (2026-11-13)

Landed CLI-side: `local_config_files_for_agent_deploy` now takes the
`--image` override and rewrites the target service's `image:` inside the
compose the request carries (only that service; the rest of the compose is
untouched). Regression test with the n8n template's exact shape, written
first and confirmed failing against the previous behaviour.

Verified live on the running stack of §31's verification (deployment #1533):
`agent deploy-app n8n --image n8nio/n8n:2.47.7 --force` rolled the container
from `2.45.4` to `2.47.7` - `agent containers --json` shows
`image = n8nio/n8n:2.47.7` and `org.opencontainers.image.version: 2.47.7` -
with `5678:5678` still published and `/`, `/healthz`, `/healthz/readiness`
all answering 200 once n8n finished its migrations.

**Agent-side follow-up implemented (2026-11-13, status repo `dev` commit
`c1e67e5`).** `handle_deploy_app` now applies `DeployAppCommand.image`
itself: the override lands in the target service's `image:` inside
`compose_content`, or in the on-disk compose when the payload carries none,
before anything is pulled or deployed, and an unappliable override fails the
deploy with `image_override_failed` instead of silently running the
compose's image. Regression tests in `deploy_image_override_tests`. The
CLI-side rewrite above stays harmless - the agent's rewrite is idempotent
with an already-rewritten compose.

## 36. ✅ FIXED — the clippy and fmt gates fail on pre-existing code (found 2026-11-13, fixed 2026-11-20)

**Measured again 2026-11-15:** `cargo clippy --lib` reports 111 warnings on
`dev`, none of them in the file that was being changed. So the gate still
cannot be used to judge a new change - which is the actual cost here.

### Observed (2026-11-13, rustc/clippy 1.94.1)

CLAUDE.md's own gate `cargo clippy -- -D warnings` cannot pass on a clean
tree. It fails first in the build script:

```
error: useless conversion
  --> build.rs:37:28
   |
37 |     let vendored_include = PathBuf::from(protoc_bin_vendored::include_path()?);
```

and the library carries 24 more clippy warnings in 8 files
(`src/cli/install_runner.rs` x10, `src/cli/deployment_lock.rs` x4,
`src/console/commands/cli/config.rs` x3, `src/routes/agent/link.rs` x2,
`src/cli/config_bundle.rs` x2, then `routes/server/ssh_key.rs`,
`console/commands/cli/proxy.rs`, `console/commands/cli/agent.rs`).

`cargo fmt -- --check` reports 49 diff hunks across 19 files - worst:
`src/bin/cleanup_notify.rs` (7), `tests/project_team_seats.rs` (7),
`src/console/commands/debug/recategorize.rs` (5),
`tests/marketplace_event_wiring.rs` (5),
`src/services/marketplace_access.rs` (4).

### Why it matters

Every agent that follows CLAUDE.md runs these gates and hits unrelated
failure noise: it either churns files outside its fix (violating the
surgical-fix rule) or skips the gates (losing their value). This is
toolchain drift - the code predates clippy 1.94's lints - not any one
change's fault.

### Fix direction

One dedicated cleanup commit (or PR) that runs `cargo fmt`, fixes the
clippy warnings and `build.rs:37`, with no behaviour change. Test:
`cargo clippy -- -D warnings` and `cargo fmt -- --check` pass on a clean
tree. Alternatively pin the toolchain in `rust-toolchain.toml`, but the
lints are real, so the cleanup is the honest fix.

### ✅ Fixed (2026-11-20) — stacker `chore/fmt-clippy-gates-36`

One cleanup change with no behaviour change, as the fix direction asked:
both gates now pass on a clean tree.

- `cargo clippy --fix` absorbed the mechanical majority — redundant
  references in `format!`/`println!` arguments and immediately-dereferenced
  borrows (45 files), plus the `build.rs:37` useless conversion the entry
  named.
- The rest was settled by hand: detached `///` blocks that documented
  nothing became plain comments; the copied `static APP` / `async fn app`
  test scaffolding carries `#[allow(dead_code)]` (it is a shared template,
  some files use only one half); the identical `else if` branches in the
  audit validator's severity collapsed; its two script-body regexes moved
  out of the per-file loop into `LazyLock` statics; `Settings::default()`
  plus field assignment became a struct literal; the unused
  `derive_builder` dependency left `Cargo.toml`.
- Three spans genuinely hold a `std::sync::Mutex` across `.await`
  (`marketplace_mine.rs`) — that is the point there: the tests share one
  test user and must not interleave, each on its own single-threaded
  runtime. They carry `#[allow(clippy::await_holding_lock)]` with the
  reason. The large `Err` variants are prost/tonic-generated
  (`pipe_proto`) and `tungstenite::Error` in a test helper — allowed
  module- and fn-locally, not reshaped.
- `cargo fmt --all` cleared the remaining 49 hunks (3 files at fix time).

**How to verify:** on a clean tree of this branch, both gate commands exit 0:

```bash
cargo clean
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
```

Full suite: 2416 passed / 7 failed / 7 ignored — every failure is the
pre-existing `tests/agent_sweep.rs` family (test-DB state pollution: a
leftover agent row makes `sweep_dead_returns_zero_when_nothing_to_remove`
see 1 instead of 0). It fails the same way on the unfixed base; nothing in
this change touches behaviour.

## 37. ✅ FIXED — `stacker proxy add` rewrites the whole `stacker.yml` and drops every comment (found 2026-11-14, fixed 2026-11-20)

**Severity:** high for anyone whose `stacker.yml` is hand-authored, which is
every template in the catalogue.

**What happens.** One `proxy add` call round-trips the entire file through a
YAML serializer. The proxy entry it adds is correct, but everything else in
the file is rewritten: **every YAML comment is gone** - re-checked twice by
counting before and after, 20 `#` lines down to 6, and all six survivors are
`#` characters inside the `marketplace.long_description` block scalar
(markdown headings and a shell comment), i.e. text content rather than
comments. Quoting is normalised
(`"5678:5678"` becomes `5678:5678`, `version: "2.0.0"` becomes
`version: 2.0.0`), inline lists are expanded one item per line, blank lines
between sections are removed, and escaped regexes lose their quotes
(`pattern: "^[^@\\s\"]+@..."` becomes `pattern: ^[^@\s"]+@...`).

**Reproduce** (against the n8n template from `awesome-selfhosted-stacker`):

```
stacker proxy add n8n.example.com --upstream http://n8n:5678 --ssl off
```

```
✓ Updated proxy config in .../stacker.yml
  Backup written to .../stacker.yml.bak
```

The backup is real and complete, so nothing is lost permanently, but the
working file no longer explains itself. For a published template whose
comments are its documentation, the command is destructive in practice.

**Expected.** Insert or update the `proxy:` block in place and leave the rest
of the file byte-identical, the way a config edit should behave.

**Also in the same output:** the command chose
`proxy.type: nginx-proxy-manager` on a stack that had `type: none`, and
there is no flag to ask for plain `nginx` instead. `stacker proxy add --help`
offers only `--upstream` and `--ssl`.

**Where to start:** `src/console/commands/cli/proxy.rs:264` prints the
"Updated proxy config in" line, so the write happens just above it. The fix
is an in-place edit of the `proxy:` block instead of serialising the parsed
document back out.


### ✅ Fixed (2026-11-20) — stacker `fix/proxy-add-preserves-comments-37`

Per the expected outcome: the edit now splices only the top-level `proxy:`
block into the file — a text edit, not a YAML round-trip — and every other
byte stays identical: comments (including ones inside the old block's span
are rewritten with it), quoting, inline lists, blank lines. A missing block
is appended; the `.bak` backup is unchanged. Regression tests assert
byte-identical surroundings and the append path (the red run failed them on
the old serializer exactly as the entry describes).

The "also in the same output" half: `--type
nginx-proxy-manager|npm|caddy|traefik` records the flavour instead of
silently flipping the config to NPM — caddy and traefik take their own
flows, NPM is configured on deploy. The entry's "ask for plain `nginx`" is
answered by the value's retirement (PRs #345/#347): the flag refuses `nginx`
and the help names the supported set.

**How to verify:** on a commented template (e.g. the n8n one from
`awesome-selfhosted-stacker`) run
`stacker proxy add n8n.example.com --upstream http://n8n:5678 --ssl off`
then `git diff stacker.yml` — only the `proxy:` block may differ (before:
every comment gone, quoting normalised, lists expanded). And
`stacker proxy add x.example.com --type caddy` must record `type: caddy`,
while `--type nginx` is refused.

Note: the earlier branch `fix/bugs-37-41` is superseded by this one (its
42/43 parts were replaced by the nginx retirement and the tfa normaliser).

## 38. ✅ FIXED — the agent could not resolve NPM credentials, so every remote proxy command failed: `vault_unavailable` (found 2026-11-14, fixed and verified live 2026-11-15)

**Severity:** blocks the "configure a reverse proxy on your own server from
your laptop" flow end to end, for **both** commands that offer it.

**Re-checked against `docs/STACKER_YML_REFERENCE.md:1650`**, which documents
`stacker agent configure-proxy` as the way to configure NPM through the
agent. That command has everything the config file lacks - a separate
`--port` (so an upstream scheme is impossible), `--action create|update|delete`
and `--deployment <hash>` - and it fails identically:

```
$ stacker agent configure-proxy n8n --domain <domain> --port 5678 --no-ssl \
    --action update --deployment deployment_<hash>
  ⚠ Checking active connections — skipped
  ✗ Configuring proxy for n8n — Vault is unavailable while resolving NPM credentials (vault_unavailable)
```

So this is not a `proxy add` defect: it is the one credential read both
commands depend on. Fixing it unblocks `proxy add`, `agent configure-proxy`,
and the update/delete actions that bug 44 needs.

**What happens.** After writing the local config, the command asks the agent
to configure the proxy on the server and the agent refuses:

```
  ⚠ Checking active connections — skipped
  ⚠ Connection check skipped (agent could not verify active connections)
  ✗ Configuring proxy for n8n — Vault is unavailable while resolving NPM credentials (vault_unavailable)
  ⚠ Proxy config saved locally, but remote NPM configuration failed: Agent command '...' failed: Vault is unavailable while resolving NPM credentials (vault_unavailable)
    The proxy will be configured on the remote server on the next deploy.
```

Seen on a server provisioned the same day by `stacker deploy --target cloud`,
with the agent online (`stacker deployment state` reports
`agent.status: online`, capabilities include `npm_credential_source=vault`),
so this is not a stale agent.

**Expected.** Either the agent resolves the credentials it advertises, or the
command says up front that proxy configuration needs something the agent does
not have, instead of half-applying and deferring to a later deploy.

**The deploy path does work.** Declaring the same domain in
`proxy.domains` and running `stacker deploy` configured NPM on the server:
the host file was generated and the hostname served the app. So the proxy
feature is not dead - only the `proxy add` command's remote half is.

**Re-tested with NPM already running (2026-11-14).** The first run happened
on a server with no proxy at all (`proxy detect` said `None`), so the obvious
theory was that `proxy add` needs an existing NPM. It does not help: with
`nginx-proxy-manager` up and `proxy detect` reporting it, a third domain
produced exactly the same failure, verbatim `Vault is unavailable while
resolving NPM credentials (vault_unavailable)`.

**RESOLVED 2026-11-15. Two independent links, both now fixed.** It was never
a regression: mTLS to the secret store was introduced at the end of June
2026, and the credential read has failed on every server provisioned since.
Servers created before that date keep working, which is why the command
always passed when tested by hand.

1. *The agent was never given a client certificate.* The provisioning service
   reads the signing material from the secret store under one field name
   while the setup script writes it under another, so signing returned
   nothing - and the caller passed the CA to the playbook unconditionally
   while passing the client certificate and key only when signing had
   succeeded. The result was half an mTLS setup with a deploy that reported
   success. Fixed in the provisioning service: the reader now accepts both
   field names, raw PEM or base64, and both KV layouts, and says which fields
   it looked for when it finds none.
2. *The agent did not trust the certificate authority that signs the secret
   store.* With the client identity loaded and no root added, the handshake
   itself failed, which is why the message was a transport error rather than a
   permission error. Fixed in the agent (`trydirect/status`, `f05dcbe`): the
   CA comes from `VAULT_CACERT` / `VAULT_CACERT_PATH`, or from the path the
   provisioning role already writes next to the client pair, so a server
   deployed earlier is fixed without touching its environment. Both client
   construction sites share one TLS setup now.

**Verified end to end on a live server**, not only by tests: after the newer
agent image and an agent install, `stacker agent configure-proxy` created,
deleted and re-created host entries, the proxy served the real application on
two hostnames, and `vault_unavailable` has not appeared since.

**Existing servers do not heal themselves.** Each one needs the newer agent
image plus an agent install, which is what signs and delivers its client
certificate.

**What the first version of this entry got wrong:** it guessed an expired
service token. The failure text (`error=sending Vault GET request`) was a
transport failure all along, and reading the agent's own log instead of
theorising is what found it. The hint that the command had worked by hand
before was real, but it pointed at the wrong explanation: those servers
predate mTLS rather than holding a fresher token.

## 39. ✅ FIXED — `secrets validate` reads `${VAR}` references out of comments (found 2026-11-14, fixed 2026-11-20)

The validator fails the whole stack because of a variable that appears only
inside a YAML comment:

```
$ stacker secrets validate
  ✓ ADMIN_EMAIL
  ...
  ✗ BASE_PATH  (not set)
Error: Configuration validation error: 1 variable(s) referenced in stacker.yml are not set: BASE_PATH
```

`BASE_PATH` occurs exactly once in the file, on a comment line:

```yaml
    # ${BASE_PATH}/stacker-project-test, a key from this repository's test
```

Exit code is 1, so this also fails any pipeline that gates on
`secrets validate`. Strip comments before scanning for `${VAR}`.

**Where to start:** the message comes from
`src/console/commands/cli/secrets.rs:1445`. Strip comment lines (or reuse
`mask_variable_references`, `src/cli/config_parser.rs:2731`) before
collecting `${VAR}` names.

**Expected:** a variable that appears only inside a `#` comment is not a
reference and must not fail validation.

## 40. ✅ FIXED — `agent logs` and `logs` disagree on their own interface (found 2026-11-14, corrected the same day, fixed 2026-11-20)

### ✅ Fixed (2026-11-20) — stacker `fix/secrets-validate-comments-39`

References are collected from parsed YAML scalars (keys and values), so
comments drop out naturally while block-scalar content — where `#` is literal
text — still counts. Unparseable YAML falls back to the old raw scan.
Regression tests cover the comment case (the entry's exact repro), the
block-scalar case and the fallback.

**How to verify:** put `# ${BASE_PATH}/some/note` as the only occurrence of
`BASE_PATH` in stacker.yml — `stacker secrets validate` must not list
`BASE_PATH` and must exit 0 (before: `Error: ... 1 variable(s) referenced in
stacker.yml are not set: BASE_PATH`, exit 1). A variable in a real value must
still be checked.

`stacker logs` takes no positional app and uses `--service` plus `--tail`;
`stacker agent logs` takes a positional `<APP>` and accepts neither `--lines`
nor `--tail`:

```
$ stacker logs n8n --lines 25
error: unexpected argument 'n8n' found
$ stacker agent logs n8n --lines 25
error: unexpected argument '--lines' found
```

Both work in their own form (`stacker logs --service n8n --tail 20`,
`stacker agent logs n8n`), so this is interface drift rather than a defect.

**Correction.** The first version of this entry said the documented form
`stacker agent logs my-app --lines 200` does not exist. That form is not in
this repository's documentation at all -
`docs/STACKER_YML_REFERENCE.md:1646` says `stacker agent logs <app>` and
`:1797-1801` shows `stacker logs --tail 100`, both exactly as the binary
behaves. The `--lines` spelling came from notes outside this repo. The
reference is right; only the asymmetry between the two commands is real, and
it still makes them impossible to teach in one breath.

**Where to start:** `src/console/commands/cli/logs.rs:16` defines
`LogsCommand` with `--service`/`--tail`; the agent variant is in
`src/console/commands/cli/agent.rs`.

**Expected:** one spelling for both. Whichever wins, `--tail` and `--lines`
should not be a coin flip, and the form in the docs must exist.


### ✅ Fixed (2026-11-20) — stacker `fix/logs-interface-40`

The asymmetry is gone: both commands accept both spellings. `stacker logs`
takes a positional app (sugar for `--service`, conflicting with it) and
`--lines` as an alias of `--tail`; `stacker agent logs` accepts `--lines`
and `--tail` as aliases of `--limit`. CLI regression tests cover every
accepted form and the positional/`--service` conflict.

**How to verify:** `stacker logs n8n --lines 25` and
`stacker agent logs n8n --lines 25` must both parse (before: `error:
unexpected argument`), and `stacker logs n8n --service other` must be
rejected as a conflict.

## 41. ✅ FIXED — `stacker find` glues the price to the raw billing enum (found 2026-11-14, fixed 2026-11-16)


```
ITEM                     NAME                         VENDOR               PLAN           DESCRIPTION
n8n                      n8n                          Optimum              free           The Open-Source, Low-Code…
n8n-official-release     N8n official release         <vendor>             $7.00deployment_daily This is a clean n8n insta…
```

The paid row prints `$7.00deployment_daily`: no separator between amount and
period, and the period is the internal enum rather than a word. It also
overflows the PLAN column and pushes DESCRIPTION out of alignment. This is
the first thing a new user sees when they search the catalogue.

**Where to start:** the table is printed in
`src/console/commands/cli/marketplace.rs:64` (and again at `:142` for
`templates`).

**Expected:** `$7.00 / day` or `$7.00 daily`, a separator between amount and
period, the enum translated to a word, and the column width respected so
DESCRIPTION stays aligned.


### ✅ Fixed — dev `9d9bb69d`, verified 2026-11-20

The plan cell separates the amount from the billing period (`$7.00/day` for
`deployment_daily`, `/mo`, `/yr`, `/install`, and the separator for unknown
periods too) and is clamped to the column width, so DESCRIPTION stays
aligned. The entry was written after the fix landed and never flipped.

**How to verify:** `stacker find n8n` — the paid row must read `$7.00/day`
(no glued enum), and the DESCRIPTION column must stay aligned.

## 42. ❎ NOT A BUG — `proxy.type: nginx` silently deploys nginx-proxy-manager (found 2026-11-14, corrected 2026-11-24)

`stacker.yml` declared

```yaml
proxy:
  type: nginx
  auto_detect: false
```

and the deploy brought up `nginx-proxy-manager` (image
`trydirect/nginx-proxy-manager`), which `stacker proxy detect` then reports as
`Detected proxy: NginxProxyManager`. Nothing in the deploy output says the
requested type was substituted. `stacker proxy add` makes the same choice
from the other direction (bug 37): it writes `type: nginx-proxy-manager` over
a `type: none`, with no flag to ask for plain nginx.

**Narrowed 2026-11-15.** The CLI's own generator does honour the declared
type: with `proxy.type: nginx` the locally generated
`.stacker/docker-compose.yml` carries a plain `nginx:alpine` service
(`src/cli/generator/compose.rs`, the `ProxyType::Nginx` branch). The container
that actually came up on the server was `nginx-proxy-manager`. So the
substitution happens on the deploy path, not in the generator - look there,
not in the CLI.

`docs/STACKER_YML_REFERENCE.md:558-566` lists the two as separate values -
`nginx` is "Standard Nginx reverse proxy" and `nginx-proxy-manager` is
"Nginx Proxy Manager (NPM) with web UI" - so the substitution contradicts the
reference, not just expectations. `auto_detect: false` was set, so this is
not the documented detection path (`:578`) either; that path only applies
when a proxy is already running, and `proxy detect` reported `None` before
the deploy.

Either `nginx` should deploy nginx, or the reference and the deploy output
have to say that `nginx` means NPM here. Right now `config validate` accepts
a value the deploy does not honour.

**Where to start:** `src/cli/proxy_manager.rs:154` maps the string `nginx` to
`ProxyType::Nginx`, and `src/cli/compose_service_sync.rs:36` then branches on
`proxy.proxy_type != ProxyType::NginxProxyManager`. Find where a stack whose
type is `Nginx` still ends up on the NPM path and either honour the declared
type or reject it with a message.

**Expected:** `type: nginx` deploys nginx, or `config validate` refuses the
value and names what is supported.

### ❎ Not a bug (2026-11-24, Vasili) — the substitution is by design

`type: nginx` and `type: nginx-proxy-manager` deliberately share the one
managed-proxy role (`nginx_proxy_manager` in
`src/cli/stacker_client.rs:4398-4410` and `4626-4640` push the same
`nginx_proxy_manager` feature into `extended_features`). The managed proxy
vocabulary is `nginx_proxy_manager`, `traefik`, `caddy` — there is no plain
nginx role in the pipeline, and the local generator's `ProxyType::Nginx`
branch (the `nginx:alpine` service) is the local-deploy path only.

What remains of the entry is documentation: `docs/STACKER_YML_REFERENCE.md`
lists `nginx` and `nginx-proxy-manager` as two values without saying one is
an alias of the other on managed deploys. Worth a sentence there — tracked
as housekeeping, not a defect.

## 43. ✅ FIXED — an `upstream` with a scheme produces a broken proxy config and HTTP 500 (found 2026-11-14, fixed 2026-11-24)

**Severity:** high - the broken form is the one the CLI's own help suggests.

`stacker proxy add --help` documents the upstream as
`--upstream <UPSTREAM>  Upstream service address (e.g. http://app:8080)`,
so `http://n8n:5678` looks correct. With that value the deploy writes

```
# /data/nginx/proxy_host/1.conf
  set $forward_scheme http;
  set $server         "http://n8n";
  set $port           5678;
```

while the proxy include composes the target itself:

```
# /etc/nginx/conf.d/include/proxy.conf:7
proxy_pass       $forward_scheme://$server:$port$request_uri;
```

The result is `http://http://n8n:5678`, and every request to that host
returns `500 Internal Server Error` from openresty while the app itself is
healthy on its own port. Both containers were on the same docker network, so
this is purely the generated config.

**The scheme form is documented, not a user mistake.**
`docs/STACKER_YML_REFERENCE.md:598` defines the field as

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `upstream` | `string` | **yes** | - | Backend address (e.g. `app:3000`, `http://web:8080`) |

so both forms are blessed by the reference, and `stacker proxy add --help`
suggests the scheme form as its example. Only one of the two works. Strip the
scheme when filling `$server` / `forward_host`, and keep both documented
forms working - do not "fix" this by narrowing the docs to the bare form,
since the help and the reference have been promising `http://web:8080`.

**Confirmed by a second entry on the same server.** `proxy.domains` was given
a second domain with the bare form, and the two generated files sit side by
side:

```
# 1.conf  (upstream: http://n8n:5678)
  set $server         "http://n8n";   -> proxy_pass http://http://n8n:5678  -> 500
# 2.conf  (upstream: n8n:5678)
  set $server         "n8n";          -> proxy_pass http://n8n:5678         -> 200
```

The bare form serves the real application: the response carries n8n's own
`<meta name="n8n:config:rest-endpoint">` and `/rest/settings` returns n8n
JSON, while the bare IP still shows the proxy's "Default Site" page. So the
only thing wrong is the scheme the help tells you to pass.

**Still open 2026-11-15, but no longer a dead end.** Once bug 38 was fixed,
the broken entry could be repaired from the laptop:
`stacker agent configure-proxy <app> --domain <host> --port <port> --no-ssl
--action delete` then the same line with `--action create`. The host that had
answered 500 for five hours answered 200 immediately afterwards, and both
generated files now set the bare host. So the defect is narrower than it
looked - it costs one delete and one create - but it is still worth fixing,
because `--help` goes on suggesting the form that breaks.

**Root cause: the correct code exists, is tested, and is not the code that
runs.** `src/cli/proxy_manager.rs:353` normalises exactly this:

```rust
fn proxy_pass_target(upstream: &str) -> String {
    if upstream.starts_with("http://") || upstream.starts_with("https://") {
        upstream.to_string()
    } else {
        format!("http://{}", upstream)
    }
}
```

and `src/cli/proxy_manager.rs:606` is a test named
`test_generate_nginx_server_block_keeps_upstream_scheme` whose second
assertion is literally

```rust
assert!(!block.contains("proxy_pass http://http://app:8080;"));
```

That function is only reached from `generate_nginx_configs`
(`proxy_manager.rs:370`), the writer for **plain nginx files** - the path a
stack gets when `proxy.type` is honoured. The deploy
takes the nginx-proxy-manager branch instead (bug 42), which ships
`forward_host` and `forward_port` to the agent
(`src/forms/status_panel.rs:180-182`) - two fields where the host must be
bare and the port is separate. Nothing normalises the upstream on that path,
so the scheme lands inside `forward_host`.

So 30 passing tests in `proxy_manager.rs` say nothing about the path users
actually hit, and the fix is to normalise in the NPM payload the way
`proxy_pass_target` already does - or to stop routing `type: nginx` to NPM,
which removes this bug and bug 42 together.

### ✅ Fixed (2026-11-24) — stacker `fix/proxy-upstream-scheme-43` + tfa PR #153

Two layers, both keeping the two documented forms working (`app:3000` and
`http://web:8080`) — the docs were never narrowed:

* **stacker (this repo):** the `proxy_domains` payload now carries a bare
  `host[:port]` — `bare_upstream` strips the scheme before the value leaves
  the CLI. Red→green: the payload test asserts `http://n8n:5678` →
  `n8n:5678` (it was `"http://n8n:5678"` verbatim before).
* **tfa (PR #153):** the role's plan strips schemes too, so any older CLI
  still sends what the role needs — `forward_host` is bare and the port is
  separate. Before, `rsplit(':', 1)` left the scheme inside the hostname and
  NPM proxied to `http://http://n8n:5678` — the HTTP 500 of this entry.

**How to verify:** declare `upstream: http://n8n:5678` and `upstream:
n8n:5678` in one `proxy.domains` and deploy; both hosts must answer, and the
NPM proxy host's Forward Hostname must be `n8n` (no scheme) with Forward
Port `5678`. Locally: `uvx --from ansible-core ansible-playbook -i
localhost, -c local roles/nginx_proxy_manager/tests/test_reconcile_plan.yml`
in the tfa repo (asserts the normalization).

## 44. ✅ FIXED — the declared `proxy.domains` are not reconciled, and `--action update` refuses a differing entry (found 2026-11-14, narrowed 2026-11-15, fixed 2026-11-24)

The proxy entry is created on the first deploy and then left alone. Changing
`upstream` in `stacker.yml` from `http://n8n:5678` to `n8n:5678` and running
`stacker deploy` again (deployment #1535, `✓ Copy files is done`, agent
online) left the generated file untouched:

```
# /data/nginx/proxy_host/1.conf after the redeploy
  set $forward_scheme http;
  set $server         "http://n8n";
  set $port           5678;
```

**Narrowed 2026-11-15, with bug 38 out of the way.** What actually happens
splits in two:

* The *declarative* path still ignores changes. Editing `upstream` in
  `stacker.yml` and redeploying leaves the existing entry exactly as it was,
  which is the half of this bug that remains open. For a template author the
  config file is the only place to express intent, so this is the half that
  matters.
* The *imperative* path works, with one catch. `--action update` against an
  entry whose configuration differs is refused outright:

  ```
  ✗ Configuring proxy for n8n — Existing proxy host for <host> does not match
    the requested configuration (npm_existing_conflict)
  ```

  Against a matching entry it succeeds and reports `"unchanged": true`, which
  is the right answer. And `--action delete` followed by `--action create`
  replaces a wrong entry in seconds - verified on a live server, the host went
  from 500 to 200. So an operator is not stuck; they just cannot say "make it
  look like this" in one command, which is what `update` reads as.

**Correction (2026-11-14).** The first version of this entry said there is no
`proxy update` or `proxy remove`. There is:
`stacker agent configure-proxy --action create|update|delete`, documented at
`docs/STACKER_YML_REFERENCE.md:1650`. So the gap is narrower than recorded -
the declarative path ignores changes, but an imperative fix exists.

It just cannot run: `--action update` against the broken entry fails with
`vault_unavailable` (bug 38), the same read that stops `proxy add`. With 38
fixed, a wrong entry is repairable from the laptop, and this bug drops to
"the declared `proxy.domains` are not reconciled on deploy" - still worth
fixing, because the config file is the only place a template author can
express intent.

Adding a *new* domain does work: the new entry is created on the next deploy.
Only updates to an existing one are ignored.

**Where to start:** the agent command is `configure_proxy`
(`src/forms/status_panel.rs:540`). It creates an entry; nothing compares an
existing entry against the declared `proxy.domains`.

**Expected:** a deploy reconciles the declared domains - create what is
missing, update what differs, and say which it did. Failing that, ship
`stacker proxy update` and `stacker proxy remove` so a wrong entry can be
repaired without the NPM UI.

### ✅ Fixed (2026-11-24) — tfa PR #153 (the deploy path)

The declarative path now reconciles, as the expected outcome asked. The
NPM role (`roles/nginx_proxy_manager/tasks/plan_proxy_hosts.yml` +
`configure_proxy_hosts.yml`) plans each declared domain against what NPM
has and then acts: **create** what is missing, **update** what differs
(PUT with the declared forward target), leave what matches — and says which
it did per domain (`NPM proxy host app.example.com: updated ->
n8n:5678`). Before, only "new" domains were created and a changed upstream
was silently ignored while the deploy reported success.

Regression test (tfa, local and infra-free):
`roles/nginx_proxy_manager/tests/test_reconcile_plan.yml` — drifted →
`update` naming the right host id, matching → `unchanged`, missing →
`create`, aliases resolve to their host, blank domains are skipped.

**Still true, by design:** the imperative `agent configure-proxy --action
update` refuses a differing entry on the agent side (`npm_existing_conflict`)
— delete then create remains the manual repair there. This entry's expected
outcome was the deploy reconciling, which it now does.

**How to verify:** deploy with two `proxy.domains`, change one `upstream` in
`stacker.yml`, deploy again — the run must report `updated -> host:port` for
the changed one and `unchanged` for the other, and the changed domain must
serve the new target.

## 45. ✅ FIXED — a `proxy:` block makes the whole compose project invalid unless the app service is literally named `app` (found 2026-11-15, fixed by PR #342 on 2026-11-15, verified 2026-11-20)

**Severity:** high. Every deploy and every agent install on the stack fails
from then on, and the failure is in `docker compose up`, i.e. after the files
are already on the server.

`src/cli/generator/compose.rs:424` hardcodes the proxy's dependency:

```rust
depends_on: vec!["app".to_string()],
```

A stack whose services are named anything else - `n8n` and `postgres` in the
case at hand - therefore gets an `nginx` service that depends on a service
that does not exist, and docker refuses the **entire** project rather than
just that one service:

```
docker compose -f /home/trydirect/project/docker-compose.yml up -d --remove-orphans
rc=15
service "nginx" depends on undefined service "app": invalid compose project
```

Deployment #1539 ended `paused` on exactly this, and so would every
subsequent run against that host. The stack itself keeps serving, because the
containers already running are untouched - which is what makes this easy to
miss: the app answers 200 while every deploy fails.

**Reproduce:** take any template whose app service is not called `app` (291 of
296 in the catalogue qualify), add

```yaml
proxy:
  type: nginx
  domains:
    - domain: example.com
      ssl: "off"
      upstream: n8n:5678
```

and deploy.

**Expected:** depend on the service the proxy actually fronts - the host part
of `proxy.domains[].upstream` names it - or emit no `depends_on` at all.
nginx does not need the dependency to start, and an invalid reference costs
the whole project.

**Fixed on branch `fix/proxy-depends-on-existing-service` (`42fa4d97`),
awaiting merge.** `proxy_dependencies` now returns the `app` service when it
exists and otherwise the services named by `proxy.domains[].upstream`, keeping
only those actually declared. Four tests; three fail against `origin/dev`,
verified in a throwaway worktree.


### ✅ Fixed — PR #342 (`fix/proxy-depends-on-existing-service`), verified 2026-11-20

`proxy_dependencies` (src/cli/generator/compose.rs) replaces the hardcoded
`depends_on: ["app"]`: with a buildable `app` it stays `app`; without one it
depends on the services the proxy actually fronts — the host part of each
`proxy.domains[].upstream`, kept only when a service by that name is
declared. A dangling dependency can no longer invalidate the whole compose
project.

**How to verify:** take a template whose app service is not called `app`
(e.g. `n8n` + `postgres`), add a `proxy:` block, deploy — `docker compose up`
must not fail with `service "nginx" depends on undefined service "app"`
(the generated compose's `nginx` service must `depends_on` the real service
names).

## 46. 🟢 OPEN — every agent command logs a failed `check_connections` the agent does not allow (found 2026-11-15)

Each `stacker agent ...` invocation prints

```
  ⚠ Checking active connections — skipped
  ⚠ Connection check skipped (agent could not verify active connections)
```

and the deployment event log records a failure for it:

```
[command_failed / failed] Command validation failed: program 'check_connections' is not allowed
```

So the CLI asks the agent to run a pre-flight the agent's allowlist rejects,
on every single command. The commands themselves succeed, so this is noise -
but it is noise that puts a red `failed` event into the deployment history
before every successful operation, which makes the history unreadable when
something does go wrong.

**Expected:** either allow `check_connections` on the agent side, or stop
sending it and drop the warning. A pre-flight that cannot ever run should not
be attempted once per command.

## 47. ✅ FIXED — `service add` writes a config that `config validate` then rejects (found 2026-11-17, fixed 2026-11-19)

**Severity:** high for a first-time user. It is the second command someone
runs after `stacker init`, and it leaves the project in a state the next
command calls invalid.

Reproduce on an empty project, no server involved:

```
stacker init --app-type node
stacker config validate          # ✓ Configuration is valid
stacker service add postgres     # adds the service, "Backup saved to stacker.yml.bak"
stacker config validate
Error: Environment variable not found: $POSTGRES_PASSWORD
```

`service add` inserts a service whose environment references
`${POSTGRES_PASSWORD}`, `${POSTGRES_USER}` and `${POSTGRES_DB}`, but it does
not add an `env_file:` entry, and `stacker init` does not write one either.
The validator therefore has nowhere to resolve those names from.

Setting the secrets does not help, which is the part that makes this a dead
end rather than a hint:

```
stacker secrets set POSTGRES_PASSWORD=...   # ✓ Set POSTGRES_PASSWORD in .env
stacker secrets list                        # POSTGRES_PASSWORD=***
stacker config validate
Error: Environment variable not found: $POSTGRES_PASSWORD
```

`secrets set` defaults to `.env` ("from stacker.yml env_file, or .env") while
the validator only reads what the config points at - so the two commands
disagree about where secrets live.

**Workaround:** one line, which nothing tells the user about.

```
echo 'env_file: .env' >> stacker.yml
stacker config validate    # ✓ Configuration is valid
stacker secrets validate   # ✓ All 1 variable(s) are set
```

**Expected:** `service add` adds `env_file: .env` when it introduces a
`${VAR}` reference and the config has no `env_file` yet - or the validator
falls back to `.env`, the same default `secrets set` already uses. Either
fixes it; doing neither is what makes the two commands contradict each other.

Found while rehearsing a full walkthrough, at the second command.


### ✅ Fixed (2026-11-19) — stacker `fix/service-add-env-source-47`

Per the entry's expected outcome (the second of the two options): with no
`env_file` named, the `${VAR}` resolver falls back to `.env` — the same
default `stacker secrets set` writes to. The two commands no longer disagree
about where secrets live: `service add` → `secrets set` → `config validate`
passes (it kept failing before, which was the dead end). A placeholder with
no source anywhere still fails, unchanged.

**How to verify (local):** in a fresh `stacker init --app-type node` project —
`stacker service add postgres`, then `stacker secrets set
POSTGRES_PASSWORD=...`, then `stacker config validate` must print
`✓ Configuration is valid` (before this fix it failed with
`Environment variable not found: $POSTGRES_PASSWORD` no matter what was
set). With no secret set at all the failure is correct and unchanged.

## 48. ✅ FIXED — a project generated by `init` cannot be deployed to any server, and `--dry-run` says it can (found 2026-11-17, fixed 2026-11-19)

**Severity:** blocks the whole first-run story. `stacker init` generates a
compose that builds the app; every remote target then refuses it, including
the one the error message recommends.

```
stacker init --app-type node
stacker deploy --target cloud --server <saved> --key <cred> --dry-run
  ✗ Configuration validation error: cloud deploy cannot build images
    ... Or keep building from source and deploy to your own server instead:
           stacker deploy --target server
```

So take that advice:

```
stacker deploy --target server --server-host <ip> --server-ssh-key <key> --dry-run
  ✓ Server deployment previewed successfully (dry-run)

stacker deploy --target server --server-host <ip> --server-ssh-key <key>
  ✗ Configuration validation error: app.image is required for cloud/server
    deploys: the Stacker server pulls a pre-built image on the remote host and
    cannot build from app.dockerfile/app.build locally.
```

Two separate defects, and the second is the worse one:

1. **The suggested fallback does not exist.** The cloud error names
   `--target server` as the way to keep building from source; `--target
   server` refuses for exactly the same reason. There is no target that
   builds from source anywhere but `local`.
2. **`--dry-run` passed the config the real run rejects.** The preview printed
   the server's OS, disk and Docker version, listed the compose and the config
   bundle, and ended `✓ previewed successfully`. The validation that kills the
   deploy never ran. A dry-run that does not share the deploy's validation is
   worse than none: it certifies a config as deployable.

**Expected:** `--dry-run` runs every check the deploy runs, before anything
else - a config that cannot deploy must fail its preview. And the cloud
error should name a path that works (publish an image, or `--target local`),
not one that fails identically.

Found while rehearsing a full walkthrough, at the first remote deploy.

### ✅ Fixed (2026-11-19) — stacker `fix/dry-run-validation-48`

Both defects from the entry:

1. **`--dry-run` now runs the deploy's checks.** The `app.image` requirement
   moved into `CloudDeploy`/`ServerDeploy::validate`, which the preview runs
   before anything else — a config that cannot deploy fails its preview with
   the same message the real run gives.
2. **The cloud error names a path that works.** The closing advice is now
   `stacker deploy --target local`, with a plain statement that remote
   targets (cloud and server alike) pull a pre-built image and never build
   from source. The old text recommended `--target server`, which fails
   identically.

Note the underlying gap remains as designed: no remote target builds from
source. A generated project deploys remotely once it publishes an image
(`app.image`) — `stacker init` + `--target local` is the build-from-source
path.

Tests: strategy validation rejects a build-only app for both remote targets
(the red run passed them) and accepts an image app; the message test expects
the working advice.

**How to verify (local):** in a `stacker init --app-type node` project —
`stacker deploy --target server --server-host <ip> --server-ssh-key <key>
--dry-run` must FAIL with `app.image is required for cloud/server deploys`
(where it printed `✓ previewed successfully` before), and the cloud
`--dry-run` error must end with `stacker deploy --target local`, not the
identically failing `--target server`.

## 49. ✅ FIXED — the generated node Dockerfile hardcodes `server.js`, so most node projects crash-loop (found 2026-11-17, fixed 2026-11-19)

`stacker init --app-type node` writes:

```
CMD ["node", "server.js"]
```

regardless of what the project's own `package.json` says. For a project whose
entry point is `index.js` - the npm default, and what `npm init` produces -
the container starts, exits and restarts forever:

```
Error: Cannot find module '/app/server.js'
    code: 'MODULE_NOT_FOUND'

docker ps:  hello-app-1   Restarting (1) 23 seconds ago
```

`package.json` carried both `"main": "index.js"` and
`"scripts": {"start": "node index.js"}`. Neither was read.

**Workaround:** rename the entry file to `server.js`.

**Expected:** `CMD ["npm", "start"]` when `scripts.start` exists, else
`node <package.json main>`, else `server.js` as the last resort. The
information is in the file the generator already reads to detect that this is
a node project.

### ✅ Fixed (2026-11-19) — stacker `fix/node-entry-cmd-49`

Per the expected outcome: the generated CMD now comes from the project's own
`package.json` — `["npm", "start"]` when `scripts.start` exists, else
`node <package.json main>`, else `server.js` as the last resort (and only
when the manifest is unreadable at all). Next.js keeps its
build-then-`npm run start` flow. Both writers go through the same generator
(`stacker init` and the deploy-time generation), so the fix covers the
crash-looping quickstart path.

Tests: `scripts.start` → `npm start`; `main` alone → `node index.js`; no
clues → `node server.js`; the old test that pinned the bug is rewritten.
The `node` example in `docs/STACKER_YML_REFERENCE.md` and the CHEATSHEET
"Trap (#49)" note now describe the rule instead of the workaround.

**How to verify (local):** in a project whose `package.json` has
`scripts.start` — `stacker init --app-type node` must generate
`CMD ["npm", "start"]` in `.stacker/Dockerfile`; with only `main: index.js`
→ `CMD ["node", "index.js"]`; with neither → `CMD ["node", "server.js"]`.
The same generator runs at deploy time, so a later `stacker deploy` does not
overwrite the CMD with the old hardcoded form.

## 50. ✅ FIXED — a local deploy reports success and a timeout in the same breath (found 2026-11-17, fixed 2026-11-21)

With the crash loop of #49 in progress:

```
  ✓ Local deployment started successfully
  ✗ Timeout waiting for containers — check `stacker status`

  Deploy to production:
stacker config setup cloud    (Hetzner $4/mo, 5 min setup)
```

Nothing was deployed successfully - the app container never ran for more than
a few seconds. The success line is printed for "compose accepted the files",
then the readiness check fails, and the next thing on screen is an invitation
to deploy this to production.

Two smaller things in the same output: the advice points at `stacker status`,
which resolves the wrong project (#20, #25), and the "Deploy to production"
block is unindented while everything around it is indented, so it reads as
program output rather than a suggestion.

**Expected:** the readiness result decides the headline. A deploy whose
containers never became ready is a failed deploy, and the next line should be
how to see why - `stacker logs`, not an upsell.

### ✅ Fixed (2026-11-21) — stacker `fix/local-deploy-readiness-verdict-50`

The readiness result decides the headline, as the expected outcome asked.
The deploy spinner now reports the mechanical step only — "docker compose
accepted the files" — and the verdict comes from the health check:

```
  ✓ docker compose accepted the files
  ✗ Local deployment failed — containers never became ready
  See why with: stacker logs
```

A deploy whose containers never became ready is a **failed deploy**: the
command exits non-zero and a `hooks.notify` deploy reports failure — the
same verdict machinery a watched remote deploy gets. It still claims the
active deployment target on purpose: the broken stack on this machine *is*
the current state, and `stacker logs` must resolve it to show why. When the
containers do come up, the headline is the readiness result too:

```
  ✓ docker compose accepted the files
  ✓ All 2/2 containers running
  ✓ Local deployment started successfully
```

Both smaller things are in: the advice after a timeout is `stacker logs`
(not `stacker status`), and the suggestion block is indented like everything
around it, so it reads as a suggestion rather than program output. `--no-watch`
keeps the old single-line behaviour — the caller opted out of verification.

**How to verify:** point `docker` at a stub whose `compose ps` reports
non-running containers and run `stacker deploy --target local` (the test
does exactly this — `tests/cli_deploy_local_readiness.rs` — and pins the
whole expected outcome: failure exit, `stacker logs` advice, no upsell).
With real docker: deploy a stack whose app container crash-loops; the
run must end `✗ Local deployment failed`, exit non-zero, and next line must
be `stacker logs`.

`STACKER_LOCAL_WATCH_TIMEOUT_SECS` overrides the 120s readiness wait (the
tests use it to stay fast).

Test status on this branch: `cargo test --no-fail-fast` — 3045 passed / 10
failed / 44 ignored across 133 suites. The five `tests/agent_sweep.rs`
failures are the known family; the five marketplace failures are the fixture
race and rating-suite flakes fixed in PR #370, which this branch is based
behind — they pass once #370 is merged.

## 51. ❎ NOT A BUG — a redeploy creates a new deployment, and the agent commands need its hash (corrected 2026-11-17)

Recorded here as a correction, because the first version of this entry called
it the most serious bug of the session. It is not a bug; it is how the
product works, and the mistake was mine.

After `stacker deploy --target server` against a server that already had a
stack, this looked like a dead agent:

```
stacker agent status
  ○ offline   Heartbeat: 13:39:26        # the second the deploy ran
stacker agent deploy-app <app> --image <image> --force
  ✗ timed out (last status: queued)      # after 317 s
```

The deploy had created a **new** deployment with its own agent registration.
Without `--deployment`, the CLI resolved the previous deployment and
truthfully reported that its agent - the one that no longer runs - stopped
reporting. The same commands against the new hash are immediate and healthy:

```
stacker agent status --deployment=<new hash>
  ● online · 2 app(s)                    Heartbeat: 13:50:37
stacker agent deploy-app <app> --image <image> --force --deployment=<new hash>
  ✓ Deploying <app>  →  completed in 13 s, container running
  the app answered again 6 s later
```

**The rule, for anyone reading this file:** after a deploy, pass
`--deployment <hash>` to the agent commands. The hash comes from
`stacker deployments` (newest first).

What remains worth improving, as UX rather than a defect: with several
deployments for one project, `agent status` picks one silently and names an
"offline" agent without saying that a newer deployment exists. A line like
"resolved deployment <hash> (2 newer exist)" would have saved this detour.

## 52. ⚪ UNCONFIRMED — `compose_agent_enabled: false` after a redeploy (observed 2026-11-17)

Kept as an observation, not a claim. While tracing #51, the agent's
`config.json` on the server carried `compose_agent_enabled = false` and the
agent logged:

```
WARN compose_agent=false - running in legacy mode (Status Panel handles all operations)
```

I flipped the flag to `true` and restarted the container, which switched it to
`compose-agent sidecar handling Docker operations`. Then #51 turned out to be
my own resolution mistake, so I cannot say whether the flag mattered at all,
nor whether `false` was the intended value for a fresh registration.

What is left to check, by whoever owns the agent: whether a new registration
is meant to start in legacy mode, and if not, which side writes the `false`.
The test stand currently runs with the flag flipped to `true`, with the
original saved next to it as `config.json.bak-<epoch>`.

## 53. ✅ FIXED — the reported remote compose path is not the one docker uses (found 2026-11-17, fixed 2026-11-20)

Verified against the correct deployment hash, so this one is not #51 in
disguise:

```
stacker deployment state --deployment=<hash>
  Project:  <name>        Agent: online
  Compose:  /home/trydirect/<project>-<id>/docker-compose.yml   # no such file
  Env:      /home/trydirect/<project>-<id>/.env                 # correct

docker inspect <container> --format '{{index .Config.Labels "com.docker.compose.project.config_files"}}'
  /home/trydirect/project/docker-compose.yml                    # the real one
```

The directory in the reported path exists and holds the `.env` and its
backups, but no compose file - the compose lives in a different directory, and
nothing in the output says the two are apart. The agent's own log agrees with
docker: `compose_dir=/home/trydirect/project`.

`stacker explain topology` prints a third path, `/home/trydirect/<project>/`,
which exists nowhere, and heads its output `Explain topology for unbound`.
It accepts no `--deployment` flag at all, so it cannot be pointed at the
deployment whose topology you want explained.

**Expected:** report the path docker reports, and show the env and compose
directories separately when they differ. `explain topology` should take
`--deployment` like its neighbours.


### ✅ Fixed (2026-11-20) — stacker `fix/deployment-state-real-paths-53`

Per the expected outcome: the report now gives the path docker reports. The
agent already forwards every container's labels in its snapshot, and docker
labels each container with the files it actually read —
`com.docker.compose.project.config_files` / `...environment_files`. The
state prefers those over the `<project>-<id>` synthesis (which matched
nothing for the compose) and falls back to it when the snapshot carries no
labelled container. When the compose and env directories differ — the
marketplace-deploy case — the report says so instead of letting one path
imply the other.

The topology half of the entry is fixed too: `explain topology` takes
`--deployment` and resolves through the shared chain (landed with #55).

**How to verify:** `stacker deployment state --deployment <hash>` on the
entry's project — `Compose:` must print the file docker reports (check with
`docker inspect <container> --format '{{index .Config.Labels
"com.docker.compose.project.config_files"}}'`), and when compose and env
live in different directories the output notes the split.

## 54. ✅ FIXED — `sync` reports success when there is nothing to sync (found 2026-11-17, fixed 2026-11-20)

`stacker sync` is described as "Synchronize project configuration without
deploying it", which reads like the way to push a corrected compose to the
platform. With the generated compose deleted outright:

```
rm .stacker/docker-compose.yml
stacker sync --verify
  ✓ Project '<name>' synchronized (id=<n>)
  ✓ Stacker database acknowledged the synchronized configuration
```

No compose file existed at all. The stored compose - the one the agent writes
onto the server before every app deploy - was left untouched, so a compose
that is wrong platform-side stays wrong until a full deploy replaces it. That
full deploy is the only repair path, and nothing points at it.

Related, same session: `stacker monitor --once` with no alerts configured says
`Add an alerts: block with a notify: target`, but the key the code and the
reference both use is `target:`. With `target: {terminal: true}` the command
works and prints `· 5 container(s), all healthy`.

**Expected:** `sync` either includes the compose in what it synchronizes or
states what it covers; a sync with no compose present is a warning, not a
success. The monitor error should name the key it actually wants.


### ✅ Fixed (2026-11-20) — stacker `fix/sync-honest-coverage-54`

Per the expected outcome: `sync` now states what it covers — the project
configuration from `stacker.yml` — and what it does not: the server-side
compose (the one the agent writes before every app deploy), which only
`stacker deploy` regenerates and pushes. With no compose on disk the run is
a **warning** (`⚠ ... no compose was present to sync`), not a plain
success; JSON output carries `compose_present` and the coverage lines.

And the `stacker monitor` no-alerts error names the key it actually wants
(`target:`, not the nonexistent `notify: target`).

**How to verify:** in a project, `rm .stacker/docker-compose.yml` then
`stacker sync --verify` — the output must warn that the server-side compose
was not updated and point at `stacker deploy` (before: two green ticks and
no hint). With the compose present, `sync` must state the coverage split.
And `stacker monitor --once` with no alerts must name `target:`.

## 55. ✅ FIXED — the agent commands read the lock of the inactive target (found 2026-11-17, fixed 2026-11-17)

This is the real defect behind the detour recorded in #51, and it is worth
fixing because the mechanism that should prevent it already exists.

A deploy saves its context: `Deployment context saved to
.stacker/deployment-server.lock`. One project can therefore hold several
locks, one per target:

```
.stacker/deployment-cloud.lock    deployment_id: 1544   deployed_at 2026-11-16T13:43
.stacker/deployment-server.lock   deployment_id: 1545   deployed_at 2026-11-17T13:41
stacker target                    server
```

The active target is `server`, whose lock names the live deployment 1545.
`stacker agent status` resolved **1544** - the other target's, a day older -
and reported its agent as offline, which was true of that dead registration
and useless to the person asking. `agent deploy-app` then queued a command
against the same stale deployment and timed out after 317 seconds.

Passing `--deployment <hash>` fixes every one of those commands, and
`deployment state` resolves correctly on its own, so the resolution rule
differs between commands in the same CLI.

**Setting the target does not help, and that was checked.** `stacker target`
already answered `server` throughout - before the deploy, during the detour
and after it - while `agent status` kept resolving the cloud lock:

```
stacker target                                  server
.stacker/deployment-server.lock                 deployment_id: 1545
stacker agent status --json          → agent.id 9bd8947e-…  heartbeat 13:39:26
stacker agent status --deployment=<1545's hash>
                                     → agent.id b9aad37a-…  heartbeat 13:57:09
```

So the active target is not part of the resolution at all, and there is no
command that pins "the deployment this directory is working with" - the locks
are written as a side effect of deploying, and nothing reads them back out
loud. A user cannot discover any of this from the CLI; the only visible
symptom is an agent reported offline while the server is fine.

**Expected, in the order that would have saved the detour:**

1. **Say what was resolved.** One line on every agent command -
   `resolved deployment <hash> (from .stacker/deployment-server.lock, target:
   server)` - turns a silent wrong guess into something the user can see.
2. **Resolve in a defensible order:** explicit `--deployment`, then the active
   target's lock, then the newest deployment - and warn when a newer lock
   exists than the one chosen.
3. **Let it be pinned deliberately.** `stacker deployment use <hash>` (or
   `stacker target server --deployment <hash>`) makes "what we are holding"
   an act rather than a side effect, and gives documentation something to
   point at.
4. **Record the hash in the lock.** The locks carry `deployment_id: 1545` but
   not the hash the commands want, so even a user who opens the file cannot
   use it without a lookup in `stacker deployments`.

Two smaller things seen at the same time: the locks record `deployment_id`
but not the hash, so a human reading the file cannot pass it to
`--deployment` without a lookup in `stacker deployments`; and
`stacker explain topology`, whose whole job is explaining which files are in
play, takes no `--deployment` and printed `for unbound` for this project.

### ✅ Fixed (2026-11-17) — stacker `fix/lock-resolution-55`

In the order the entry asks for:

1. **Say what was resolved.** Every implicit resolution now prints one line —
   `resolved deployment <hash> (from .stacker/deployment-server.lock, target:
   server)` — for locks, the `stacker.yml` pin, the active agent and the
   newest deployment alike. An explicit `--deployment` stays silent (the user
   just typed it).
2. **Resolve in a defensible order.** Explicit `--deployment`, then the pinned
   `deploy.deployment_hash`, then the preferred/active target's lock, then the
   newest — `DeploymentLock::rank_locks` replaces the fixed
   cloud→server→local order (local locks can no longer shadow a remote one),
   and a warning names any lock newer than the one chosen.
3. **Pin it deliberately.** `stacker deployment use <hash>` /
   `--clear` writes (or removes) `deploy.deployment_hash` with the
   formatting-preserving editor; commands prefer the pin.
4. **Record the hash in the lock.** `DeploymentLock` now carries
   `deployment_hash`, filled at deploy time (best-effort API lookup) and in
   the handoff payload, so the file answers `--deployment` without a lookup.

Plus the smaller item: `stacker explain topology` takes `--deployment` and
falls back to the shared resolution instead of printing `for unbound`.

Note: `stacker explain env` reads only the pinned hash and still prints
`for unbound` — same shape as topology had; left alone to keep this diff
focused. Already-saved locks from before this fix carry no hash until the
next deploy; resolution keeps falling back to the id→API lookup for them.

## 56. 🟢 OPEN — two commands that know the answer and do not say it (found 2026-11-19)

Small, cheap, and both cost a real person a detour today. 0.3.10 taught the
agent commands to print `ℹ resolved deployment <hash> (from …, target: …)`;
these two never got the same treatment.

### `status` does not say whose status it is

In a project deployed locally, after a cloud **dry-run**:

```
$ stacker deploy --target cloud --key <cred> --dry-run --force-new
  ✓ Remote cloud deploy dry-run validated payload and credentials
$ stacker status
NAME               IMAGE                ...  PORTS
hello-app-1        hello-app            ...  0.0.0.0:3100->3000/tcp
hello-postgres-1   postgres:16-alpine   ...  127.0.0.1:5432->5432/tcp
```

That output is correct - a dry run deploys nothing, the only lock in
`.stacker/` is `deployment-local.lock`, and `dispatch_status`
(`src/console/commands/cli/status.rs:751`) routes by
`resolve_deploy_placement`, so the local branch runs `docker compose ps`. It
still reads as "it showed me the wrong thing", because the output is raw
`docker compose ps` with nothing above it: no placement, no project, no
mention that there is no remote deployment to show.

**Expected:** one line before the table, in the style the agent commands now
use -

```
ℹ local deployment 'hello' (no remote deployment for this project)
```

and for the remote branch the same line naming the deployment it queried.

### `target cloud` refuses without saying what to do

```
$ stacker target cloud
Error: ConfigValidation("No cloud deployment lock found. Deploy to cloud first before switching.")
```

The rule is reasonable - `target` switches between targets this directory has
actually deployed to, and registered cloud credentials are not a deployment -
but `stacker target cloud` is the first thing a person tries when they want to
go to the cloud, and the message stops at the diagnosis.

**Expected:** name the next command, the way the deploy errors already do:

```
No cloud deployment lock found for this project.
Deploy to cloud once, and the target follows:
    stacker deploy --target cloud --key <saved-credential>
    stacker config setup cloud     # to write deploy.cloud into stacker.yml first
```

Both are one message each, in code that already has the information. Same
area as #55, so whoever fixed that has the context.

## 57. ✅ FIXED — the agent belongs to a deployment, not to a server, and a live stream walked into every consequence (found 2026-11-19, fixed 2026-11-23)

**Severity: highest open entry.** This broke the product's main promise -
"ship a new version with one command" - during a recorded walkthrough, four
times in a row, with nothing wrong on the server.

One project, one server, four deployments. The agent registers per
deployment, so the registrations look like this:

```
1547  deployment_737cae1e…  agent 3c58dd4b…  heartbeat 2026-11-19T19:04  (dead)
1548  deployment_e131d43e…  no agent at all                              ← the lock pointed here
1549  deployment_8c2143da…  agent f5bf799c…  heartbeat now               (live)
```

### 1. A deployment with no agent swallows commands for five minutes

```
$ stacker agent deploy-app hello --image <ns>/hello:1.0.1 --force
  ℹ resolved deployment deployment_e131d43e… (from .stacker/deployment-cloud.lock, target: cloud)
  ⚠ Connection check skipped (agent did not respond in time)
  ✗ Deploying hello — timed out
  Error: … timed out (last status: queued, id: cmd_d910885f…)
                                                      … took 5m17s
```

Nothing was wrong with the server: its live agent was on 1549, heart-beating
every few seconds. 1548 has no registration at all, so the command sat in a
queue nobody reads. "The agent started the command but did not finish in
time - it may be busy or slow" is wrong on both counts; the agent never saw
it.

### 2. The timeout hint points back at the same dead deployment

```
  Retry the command (it may succeed now):
    stacker agent status --deployment=deployment_e131d43e…
  Or wait and check the result:
    stacker agent history --deployment=deployment_e131d43e…

$ stacker agent history --deployment=deployment_e131d43e…
No commands found.
```

Both suggestions address the deployment that just failed to execute anything.
`history` is empty because there is no agent to have a history. On camera this
reads as "the tool suggests a command that does not work".

### 3. `deployment use` is a workaround, not a fix

Pinning the live deployment gets the command through:

```
$ stacker deployment use deployment_8c2143da…
✓ Pinned deployment … (deploy.deployment_hash)
```

but the user had to learn, mid-stream, that deployments have agents, that one
of theirs had none, and which one did. #55 made the resolution visible; it
cannot make a dead registration alive.

### 4. The app code and the compose service name disagree

```
$ stacker agent deploy-app hello --image <ns>/hello:1.0.1 --force
  ✗ Deploying hello — Image pull had issues (continuing): no such service: hello (pull_warning)
```

`stacker agent apps` lists the app as `hello`; the compose the agent wrote to
the server calls the same thing `app`. **Deploying by the name the product
itself prints fails**, and the error does not say which names would work - so
the only move left is to guess, which is exactly what happened next and what
caused everything after it.

### 5. The guess the error invited creates a second stack on the same machine

The user had just been told `no such service: hello` by a command that had
printed `hello` as the app name a minute earlier, so they tried the other name
they could see. That is the reasonable next step, not a misuse - and the
product let it through:

```
$ stacker agent deploy-app app --image <ns>/hello:1.0.1 --force
  ✗ Docker compose up failed:
    warning msg="Found orphan containers ([project-hello-1]) for this project.
     If you removed or renamed this service in your compose file, you can run
     this command with the --remove-orphans flag to clean it up."
     Container app-app-1  Creating … Starting
    Error response from daemon: driver failed programming external connectivity
     on endpoint app-app-1: Bind for 0.0.0.0:3000 failed: port is already allocated
```

Three times in a row, identically. On the server:

```
$ docker ps
project-hello-1     0.0.0.0:3000->3000/tcp      ← previous deployment, compose project "project"
statuspanel         0.0.0.0:5000->5000/tcp
statuspanel_agent   5000/tcp
```

The compose **project name changed between deployments** (`project` →
`app`), so the new stack cannot see, stop or replace the old container - it is
a different docker project - and `--force` cannot help. The agent's own output
names the orphan and even names the flag that would clear it, then fails on
the port instead. There is no in-product way out, and that is verified rather than assumed:
every container operation the platform has is addressed by `app_code`, not by
container name - `StopContainerTool` rejects a call without one
(`src/mcp/tools/monitoring.rs:721`, "app_code is required to stop a specific
container"), and `start_container`, `restart_container` and `remove_app` are
built the same way. A container left over from a previous compose project is
not an app of the current deployment, so no CLI command and no assistant tool
can reach it. The user had to `docker rm -f project-hello-1` over SSH, on
camera, during a recording whose whole premise is not needing SSH.

### The single cause, and what fixing it looks like

A server is a thing; a deployment is an event. The agent - the only component
that can act on the server - is bound to the event. One machine therefore
accumulates one registration per deploy, of which exactly one is alive, and
every command must guess which.

In order of how properly each fixes it:

1. **Register the agent against the server.** Commands address server + app;
   deployments become history. Then `deployment use`, `--deployment` and this
   entire class of failure disappear.
2. **If the binding must stay:** when a deployment is created for a server
   that already has a registered agent, rebind that registration to the new
   deployment. Never create a deployment with no agent while its server has
   one - #1548 should not have been possible.
3. **Accept the name the product prints.** `deploy-app <app>` must take the
   app code from `agent apps` and resolve it to the compose service itself.
   Until it does, the "no such service" error must list the names that exist
   in this deployment - `no such service: hello; services here: app` - so
   nobody has to guess.
4. **Refuse to create a second compose project on a machine that already runs
   one for this deployment.** The guess above should have stopped with "that
   name belongs to compose project 'app', this deployment is 'project'",
   not produced a parallel stack and a port collision.
5. **Keep the compose project name stable** for the life of a server, or make
   a deploy that changes it remove the previous project's containers first.
   Failing on `port is already allocated` while printing the name of the
   orphan is the worst of both.
6. **Resolve by heartbeat, not only by lock.** The platform knows which
   registration is alive; a command addressed to a dead one should say
   "this deployment's agent last reported 2026-11-19; the live agent is on
   deployment <hash>" instead of queueing for five minutes.
7. **Make the timeout hint name a deployment that can answer.**

Found live, on 2026-11-20, during a recorded end-to-end walkthrough. Logs
above are verbatim; server address, agent ids and image namespace trimmed.

### ✅ Fixed (2026-11-23) — PRs #368, #375, #376 (with #55's resolution)

The model stayed — an agent belongs to a deployment — and it is now written
down as the design (`docs/DEPLOYMENT_LIFECYCLE.md`: the Vault scope, the
agent token and the terraform workspace are all keyed by the deployment
hash). What was fixed is the walk into the consequences:

* **#368** — `deploy-app` no longer acts on a guessed app name: an unknown
  name stops and lists the deployment's apps, with both ways out
  (`--new-app` adds one on purpose).
* **#376** — `agent install` re-registers the agent on the existing
  deployment instead of cutting a new one, so the hash underfoot does not
  change.
* **#375** — a command whose agent provably cannot pick it up is refused
  immediately with the fix, instead of queueing into a multi-minute timeout.
* **#55** — every implicit resolution says which deployment it picked.

**How to verify:** `stacker agent deploy-app <name-not-in-the-deployment>`
refuses and lists the apps; `stacker agent install` twice shows one
deployment in `stacker deployments`; `stacker agent status` right after an
install resolves the deployment the install used.

## 58. 💡 PROPOSAL — `agent add` / `agent update` / `agent remove`, with the old names kept as aliases (raised 2026-11-20)

Not a defect: a naming decision that #57 argued for better than any review
could have. `deploy-app` does two different things - it adds an app the
deployment does not have, and it updates one it does - and the user cannot
tell which one they are about to get. That ambiguity is what turned a wrong
app name into a second stack on a live server.

### The surface

```
stacker agent add <app> --image <image>        # must NOT exist yet
stacker agent update <app> --image <image>     # must already exist
stacker agent remove <app>                     # unchanged behaviour
```

Each verb can then be strict about the thing the other verb owns, and the
error writes itself:

- `add hello` when `hello` is already an app → "hello is already an app of
  this deployment; use `stacker agent update hello`".
- `update app` when `app` is not one → "app is not an app of this deployment.
  Apps here: hello. To add it, `stacker agent add app`".

That is the whole of #57's entry point, closed by the command names instead of
by a flag. The `--new-app` flag added in PR #368 becomes unnecessary the day
this lands: `add` says it by being called.

### Compatibility

`deploy-app` and `remove-app` stay as aliases, so every script, pipeline and
recorded video keeps working:

- `deploy-app` behaves as it does today (add or update, whichever applies)
  and prints a one-line note naming the verb it resolved to - "updating an
  existing app; `stacker agent update hello` says this directly".
- `remove-app` is a plain alias of `remove`.
- Both stay out of `--help`'s main listing (clap's `hide = true` keeps an
  alias working while new readers see one way to do it).
- No removal date. These are aliases, they cost two lines each, and breaking
  someone's CI to tidy a help page is not a trade worth making.

### Also worth aligning

The server already uses this vocabulary - the MCP tool is
`add_app_to_deployment` (`src/mcp/registry.rs:285`), not `deploy_app_to…`. The
agent command type stays `deploy_app` on the wire regardless; this proposal is
about the human surface, not the protocol.

Docs to update when it lands: `docs/CHEATSHEET.md`, the README quick start,
and the stream scripts that show the rollout.

## 59. ✅ FIXED — `agent install` creates a deployment and leaves the lock on the previous one (found 2026-11-19, recorded 2026-11-21, fixed 2026-11-23)

Should have been written down on the 19th, when it cost twenty minutes on a
recorded walkthrough; it was described in chat and never filed. #55 says only
that locks are "written as a side effect of deploying" - this is the case
where the side effect does not happen at all.

```
$ stacker agent install --persist-config
  ✓ Status Panel agent installation triggered
    Deployment ID: 1547
✓ Updated monitoring.status_panel=true in stacker.yml

$ stacker agent status
  ℹ resolved deployment deployment_c73cb51a… (from .stacker/deployment-cloud.lock, target: cloud)
  ✓ Agent status fetched — ? unknown · 2 app(s)
  ✗ Fetching containers — timed out
```

The install created deployment **1547** with its own agent registration; the
lock still named **1546**, the deployment from before the install. So the
command that just installed an agent is followed by commands that cannot see
it: `? unknown`, containers queued, and a wait until the timeout. Pinning the
new hash by hand fixes it, which is how the user found out that the install
had made a deployment at all.

The same command happily writes `monitoring.status_panel=true` into
`stacker.yml` with `--persist-config`, so it is not shy about persisting
things - it just does not record the deployment it created.

**Expected:** an install that creates a deployment writes the lock for it, the
way a deploy does. Failing that, it should print the hash it created and the
one line that makes it current - `stacker deployment use <hash>` - instead of
leaving the user to discover the gap through a timeout.

### ✅ Fixed (2026-11-23) — PRs #375 (recording) and #376 (the root)

Two halves, in this order:

1. **The install records what it creates** (#375): the deployment it just
   created goes into `.stacker/deployment-*.lock` — the existing lock is
   updated, keeping its server/ssh fields — and when the pin in `stacker.yml`
   points at the previous deployment, that is said out loud with the
   copyable `stacker deployment use <hash>`.
2. **The root** (#376): when the project already has a deployment and this
   machine can reach the server, `agent install` re-registers the agent on
   it (`POST /api/v1/agent/link` creates or returns the registration,
   `src/routes/agent/link.rs:89-127`) — no new deployment at all.
   `--new-deployment` forces the deploy path (first installs and unreachable
   servers take it anyway).

**How to verify:** `stacker agent install` in a project with a deployment
prints `Agent is registered on deployment <hash> — the deployment is
unchanged` and `stacker deployments` grows no new row. Without a deployment
(or with `--new-deployment`) it deploys, and the lock it writes names the
created hash; the next `stacker agent status` resolves it with no flags.

## 60. ✅ FIXED (CLI half) — the pre-flight connection check never runs, and the CLI blamed a timeout (found 2026-11-21, fixed 2026-11-23)

Every single `deploy-app` in two days of use printed one of these:

```
⚠ Checking active connections — skipped
⚠ Connection check skipped (agent did not respond in time)
⚠ Connection check skipped (agent could not verify active connections)
```

It is not a timeout and not a slow agent. From the deployment's own event
log:

```
4. 17:42:57 [command_queued / queued]  check_connections queued
5. 17:42:59 [command_failed / failed]  Command validation failed:
                                       program 'check_connections' is not allowed
```

Two seconds, a flat refusal. The platform accepts `check_connections` at
enqueue - it is in the validated command list in
`src/forms/status_panel.rs` - and the agent then rejects it as a program it
is not allowed to run. So the check has never worked on this agent build, and
the warning text sends whoever reads it to look at the network, the agent's
load or its heartbeat, none of which are involved.

**Expected:** the two sides agree on the command list, so the check either
runs or is not offered; and when a command comes back `failed`, the CLI says
what the failure was - "the agent refused the command: program
'check_connections' is not allowed" - rather than describing it as silence.
A wrong cause in a warning costs more than a missing feature.

### ✅ Fixed (2026-11-23) — the CLI half, PR #375

The warning now names the failure the agent reported:

    ⚠ Connection check skipped (the agent refused the command: Command
      validation failed: program 'check_connections' is not allowed)

instead of "agent did not respond in time" / "agent could not verify active
connections", which sent the reader to look at the network.

**Still open, and it belongs to the status panel agent, not this repo:** the
two sides still disagree on the command list — the platform accepts
`check_connections` at enqueue (`src/forms/status_panel.rs`) and the agent
refuses it as a program it may not run. Until that is settled the check
either goes from the CLI's pre-flight or is allowed by the agent.

**How to verify (CLI half):** run `agent deploy-app` against an agent build
that refuses `check_connections` — the warning must carry the agent's own
words (`program 'check_connections' is not allowed`), not a timeout story.

## 61. ✅ FIXED — agent commands sit out their whole timeout when no agent will ever pick them up (reported 2026-11-22, fixed 2026-11-23)

### Observed (2026-11-22, this machine)

Reported by Vasili: after the deployment of 2026-11-21, `stacker deploy
--target local`, `stacker agent …` and operations around `stacker deployment
use <hash>` "take a lot of time for some reason". The pattern was first seen
on 2026-11-19/20 while deploying `hello` (session "Greedy squishing Karp")
and is still there today.

Measured here, same day:

```
$ cd /Users/vasilipascal/work/stream-project && time stacker agent status
COMMAND                  TYPE            STATUS     CREATED
cmd_843d5e73-e8cd-421…   list_containers ? queued   2026-11-19T18:32:4…
cmd_11f19e24-a50a-411…   list_containers ? queued   2026-11-19T18:28:5…
cmd_04f80564-cd0b-403…   list_containers ? queued   2026-11-19T18:27:4…
…
stacker agent status  0.04s user 0.04s system 0% cpu 1:04.68 total
```

One `agent status` costs **65 seconds**, and the commands it lists have been
`queued` since 2026-11-19 — nobody ever ran them. That project's lock
(`stream-project/.stacker/deployment-cloud.lock`) names deployment 1546 /
`deployment_c73cb51a…` — the deployment `agent install` left behind, the
same hash as in entry 59's transcript.

Controls, same machine, same API:

```
$ time stacker deployments        → 2.12s   (the API is fine)
$ time stacker deployment use …   → 0.019s  (it only edits stacker.yml:
    src/console/commands/cli/deployment.rs:111
    DeploymentLock::set_deploy_deployment_hash)
$ time docker ps                  → 0.05s   (docker is fine)
```

From the `hello` stream (session "Greedy squishing Karp", 2026-11-20):

```
❯ stacker agent deploy-app app --image trydirect/hello:0.1.1 --force
  ℹ resolved deployment deployment_291b78b5-… (from stacker.yml deploy.deployment_hash)
  ⚠ Checking active connections — skipped
  ⚠ Connection check skipped (agent did not respond in time)
⠼ Deploying app [queued]            ← stayed like this 15+ minutes
```

("она уже минут 15 работает !!!! Почему так долго ??" — Vasili, same
session), and one command in the same flow printed `took 5m10s` in the shell
prompt. The session's own diagnosis: the command was bound to deployment
`291b78b5` (1552) whose agent is **offline**; the live agent belongs to
`fe496276` (1553), created by the later `stacker deploy`.

### Why the minutes (code)

Agent commands are enqueued and then polled every 2 s until they finish,
against a hard deadline with **no early exit** (`run_agent_command`,
`src/console/commands/cli/agent.rs:233-245`):

* default deadline 60 s — `DEFAULT_TIMEOUT_SECS`, `agent.rs:31`;
* `deploy-app` passes 300 s — `agent.rs:877-879` (`.with_timeout(300)` +
  `run_agent_command(…, 300)`).

When the resolved deployment's agent is offline — the stale pin/lock of
entries 55/57/59 sends commands to a deployment nobody serves — no agent
ever picks the command up, and the CLI waits out the full deadline. The 65 s
measurement is the 60 s default plus overhead; the `took 5m10s` is the 300 s
`deploy-app` deadline plus overhead. The loop already holds the answer while
it waits — `last_status` is still `queued` in the timeout error it finally
prints — but "queued" together with "the agent is offline" never becomes an
early answer.

### Expected

Fail fast, and say the true cause:

1. Before enqueueing, resolve the deployment's agent. Offline or no
   heartbeat → refuse: "deployment X's agent is offline (last seen …); this
   command would only wait out its timeout. Pin the deployment that owns the
   live agent: `stacker deployments` → `stacker deployment use <hash>`" —
   and do not enqueue at all.
2. While waiting, if a command stays `queued` past a short window and the
   agent is offline, stop and say "no agent will pick this up" instead of
   spinning to the deadline.

### Open halves of the report

* `stacker deployment use <hash>` measured 0.019 s here and cannot be slow
  by itself (it is a local file edit). Guess: the slow part was the agent
  operations around the pinning. A `time stacker deployment use …` sample
  from a slow case is what would chase this further.
* `stacker deploy --target local` was not reproduced in this pass. Facts
  found: the local readiness check waits up to 120 s when containers never
  report ready (`watch_local_containers`,
  `src/console/commands/cli/deploy.rs`), and docker on this machine measured
  fast. Guess: a stack that never shows "running" costs those two minutes on
  every local deploy. A timed sample of one slow local deploy would confirm
  or kill it.

### ✅ Fixed (2026-11-23) — PRs #373 (the local-deploy half) and #375 (the agent half)

* **Local deploy** (#373): the readiness check ran `docker compose ps`
  without `-p` and saw nothing — every deploy waited out 120 s on a healthy
  stack. Measured before/after in `~/work/stream-rehearsal/hello`:
  2:06.44 → 2.4 s. The wait now shows what every container is doing
  (`app: starting · postgres: running (healthy)`), with `last seen: …` on
  the timeout line.
* **Agent commands** (#375): refused before enqueueing when nothing can
  pick them up — evidence-based, as discussed: a slow but alive agent keeps
  its full window, a fresh registration waits like any other, a started
  command is never cut off. The refusal names the newest deployment with a
  copyable `stacker deployment use <hash>`.

**How to verify:** `stacker deploy --target local` in a project with a
running stack finishes in seconds with `All N/N containers running`;
`stacker agent exec health --deployment <hash-of-a-dead-deployment>` returns
immediately with `No agent is picking up commands …` and the fix line —
while the same command against a busy-but-alive agent still waits its
window and succeeds.

## 62. 🟡 NOT CONFIRMED - `deploy-app` 500 hides which env key was rejected (found 2026-12-03)

`stacker agent deploy-app` failed with:

```
POST /api/v1/agent/commands/enqueue failed (500):
{"message":"failed to render deploy_app runtime env for target 'previews': Failed to render env file"}
```

The env had two problems: a multiline `GITHUB_PRIVATE_KEY` service secret
and six reserved-prefix keys from the env_file (`VAULT_*`, `STACKER_DOCKER_*`).
`validate_env` walks a `BTreeMap` and returns the first error with the key
name (`src/services/config_renderer.rs:330-345`); the multiline key sorts
first. `stacker secrets push --service database` (project render path) did
print "Invalid env value for 'GITHUB_PRIVATE_KEY': multiline values are not
supported", but on the deploy-app path `render_env_file` wraps it in
`.context("Failed to render env file")` (`config_renderer.rs:1072`) and
`deploy_app_env_render_error` formats it with `{error}`
(`src/routes/command/create.rs:939`), which prints only the outer context.
The user gets no key name and a 500 for what is a 4xx input error.

Fix direction: format the chain (`{error:#}`) or skip the context so the
`ReservedKey` text reaches the client, and map `EnvRenderError` to 400/422.
Not fixed here, per the "log, don't fix" rule.

## 63. 🟡 NOT CONFIRMED - a multiline secret is accepted at `secrets set` and refused at render (found 2026-12-03)

`stacker secrets set GITHUB_PRIVATE_KEY --service previews --body-file key.pem`
stores the PEM as-is (`src/console/commands/cli/secrets.rs:312`); only the
name is validated (`validate_secret_name`, `secrets.rs:169-179`). Every later
render then fails: `validate_env` rejects any value with `\n`/`\r`
(`src/services/config_renderer.rs:341`) because `format_env_body` writes raw
`KEY=value` lines (`config_renderer.rs:359-367`) and a newline would break the
file. On the deploy-app path the reason is also hidden (see #62).

The compose generator already handles multiline values (GH #251, block
scalars, `src/cli/generator/compose.rs:655-696`); the runtime `.env` writer
does not.

Fix direction: either write multiline values quoted/escaped in
`format_env_body` (guess: compose's dotenv expands `\n` inside double quotes -
verify) and drop the `MultilineValue` reject, or at least refuse a multiline
value at `secrets set` time with the one-line recipe. Workaround used: store
the PEM with literal `\n` and unescape in the app.

## 64. 🟠 OPEN - `secrets push`/`deploy-app` recreates the container off the stack network (found 2026-12-04)

After `stacker secrets push --service previews` the recreated container lands
on the compose default network (`project_default`) while the rest of the stack
runs on the shared `default_network` - the split from the agent-network note,
now seen on a CLI-deployed stack. Every push cuts the app off from its
siblings: Traefik's `<service>:<port>` upstream returns `Bad Gateway`, GitHub
webhook deliveries die until someone runs
`docker network connect --alias <service> default_network <container>`.
Observed three times in one day on one project; the full `stacker deploy` path
does not show this - its generated compose attaches the external
`default_network`.

Fix direction: the deploy-app composition should carry the networks the
previous container had (the `inject_external_network` behavior the full deploy
has), or the agent should re-attach the new container to the old one's
networks before `up`. Until then every `secrets push` needs the manual
connect.

Confirmed again 2026-12-08 on the same project: `agent deploy-app` recreated
`<container>` onto a fresh `project_default` network while the stack's
proxy (traefik) lives on `default_network` - the proxy answered 502 for the
service until `docker network connect --alias <service> default_network
<container>` restored it (the webhook endpoint was unreachable from
GitHub for two dispatches because of this). The workaround is needed after
every `deploy-app`/`secrets push` on that stack.

## 65. 🟠 OPEN - a stored platform access token goes stale: the CLI rotates tokens (found 2026-12-04)

A machine caller that stores a platform user access token (the previews control
plane keeps one as `VM_STACKER_TOKEN` for `POST /api/v1/deploy/clone`) breaks
within the token's TTL: the CLI refreshes and rotates the access token, and the
stored copy then fails with `400 {"message":"401 Unauthorized"}` while the same
value freshly read from `~/.config/stacker/credentials.json` works. Confirmed by
comparing the copies (different md5 after a few CLI calls); re-setting the
secret restores service until the next rotation.

Fix direction: a long-lived credential for machine callers - note the clone
route also requires `user.access_token` for billing and callbacks, so an
agent/hmac credential alone does not pass; or the caller stores the refresh
token and rotates itself. The M2.1 plan says "previews -> Stacker -> Hetzner"
without deciding whose token rides along (per-user vs a service account) -
worth deciding together with where the preview UI asks the buyer for a card.

## 66. 🟠 OPEN - a server deploy reuses the server's stale local image tag (found 2026-12-08)

`stacker deploy` of an `app.image` project (no build) starts the container from
whatever the server's docker has under that tag and never pulls. Observed on
one project (`app.image` pointing at a private registry tag):
one deployment recreated the container from a local image built 2026-12-07
15:32 while the registry's `:latest` (pushed 21:08 the same day) was never
fetched - the new code only landed after a manual `docker pull` + `compose up`.
The same gap bites `docker compose up` semantics generally: an existing local
tag satisfies compose without a pull.

Impact: "deploy succeeded" silently runs yesterday's code; the operator sees
old behaviour and blames the change. Fix direction: the deploy path should
pull `app.image` before `up` (or compare the local image ID against the
registry digest and pull on mismatch). Workaround meanwhile:
`stacker agent deploy-app --app <name> --image <repo> --tag <version>` pulls
explicitly and is the safer update route for image-only projects.

## 67. 🟠 OPEN - the 128 KB config_files guard rejects a single legit bind-mount (found 2026-12-08)

`POST /project/{id}/deploy` rejects payloads over `MAX_CONFIG_FILES_BYTES`
(128 KB, `install_service/client.rs`) because the Install Service inlines
config_files into Ansible `--extra-vars` (ARG_MAX). A project with one
designed static asset at 140.7 KB (two embedded woff2
fonts) - can therefore not deploy at all: "Config files payload too large
(147.5 KB). Simplify environment variables or reduce bind-mount file count."
The hint misleads: the payload is one bind-mounted HTML file, not env vars.

Worked around by subsetting the fonts (80.5 KB -> 38.6 KB of font data).
Fix direction: deliver config files as a streamed artifact (the CLI already
builds `config-bundle.tar.zst` locally) instead of inline extra-vars, or
chunk base64 across extra-vars; failing that, size-check early in the CLI
with a message naming the offending file and its bytes.

## 68. 🟠 OPEN - agent_sweep races itself: green serial, red parallel (found 2026-12-08)

`tests/agent_sweep.rs` fails nondeterministically under the default parallel
test runner (3/9, then 2/9 on reruns) with count mismatches (`left: 0
right: 1`, `left: 2 right: 1`) - the tests share agent rows without
isolation. On a fresh `stacker-test-pg` and on clean `origin/main` too, so
it is pre-existing. `cargo test --test agent_sweep -- --test-threads=1`
passes 9/9. Fix direction: per-test database (the harness already creates
uuid databases for app tests) or `#[serial]`; until then run this binary
with `--test-threads=1`.

Second signature (2026-12-11, CI): `stacker
console::commands::cli::deploy::tests::test_from_deploy_skips_pre_build_but_runs_deploy_and_post_deploy`
failed in the `Cargo and npm build` job with `Host port conflict detected
before deploy: • port 47632 (service 'app') is already allocated on this
host` - two parallel tests drew the same random host port. Nondeterministic:
the same job passed on the neighbouring PR #436 the same day, and the rerun
was cancelled when the PR merged. Failed run:
https://github.com/trydirect/stacker/actions/runs/48748823654/job/149859151867
(PR #438). Same class as above - parallel tests sharing a host resource - fix
direction is the same: serialise the port-drawing deploy tests or give each
its own port allocation.

## 69. ✅ FIXED - `deployment use` and other config edits strip every comment from stacker.yml (found 2026-12-14)

`stacker deployment use <hash>` set `deploy.deployment_hash` and rewrote the
whole file through a serde_yaml round-trip: every comment in `app:` and
`services:` was gone, leaving a `stacker.yml.bak`. BUGS #37 fixed this for
`proxy add` only. The shared path, `DeploymentLock::edit_config_value`, said
so itself ("serde_yaml drops comments on round-trip") and served
`deployment use` / `--clear`, `config setup server` (whose doc comment
claimed "byte-for-byte intact"), `config unlock` and `--lock` /
`config apply-lock`.

### ✅ Fixed (2026-12-14) - stacker `fix/config-edits-keep-comments`
`src/cli/yaml_edit.rs::splice` rewrites only the text the change touches: a
scalar child of a top-level section (`deploy.deployment_hash`) is one
replaced, added or removed line; any other change re-renders only its
top-level section, like #37. The result is parsed back and compared with the
intended document; on any mismatch (flow style, quoted keys, multi-line
values) `edit_config_value` falls back to the old full rewrite, so the value
written is never wrong. Comments inside a re-rendered section are still
lost - a `deploy.server` change rewrites `deploy:`.

Verify: put comments in `app:` of a stacker.yml, run `stacker deployment use
<hash>` and `--clear`; `git diff` shows one line each time.

## 70. ✅ FIXED - a missing `${VAR}` hides `deploy.deployment_hash`, and a stale deployment lock silently wins (found 2026-12-14)

With `deploy.deployment_hash` pinned in `stacker.yml`, some commands resolved
the pinned deployment while others resolved a days-older deployment from
`.stacker/deployment-*.lock` and then failed on its dead agent.
`--deployment <hash>` always worked.

### Root cause: deployment choice silently swallowed the config parse

`resolve_remote_hash_inner` (`src/cli/deployment_context.rs`) loaded
`stacker.yml` through the full `${VAR}`-substituting parse
(`StackerConfig::from_file`) and discarded every failure with `.ok()`. A
shell missing any one of the env vars the config references makes that parse
fail with `EnvVarNotFound`; the pin became invisible and the resolution fell
through to the deployment locks — no error, no warning. Which deployment a
command used therefore depended on the shell environment, not on the project
state. The same `${VAR}`-first read fed `deployment state|events` and
`status` (there it failed loudly instead, so the same project answered
differently per command).

### ✅ Fixed (2026-12-14) - PR #455 (`fix/deployment-resolution-pin-lock`)

- The pin is read from the raw YAML with no `${VAR}` substitution
  (`DeploymentLock::read_pinned_hash`), by `resolve_remote_hash_inner`,
  `status`, `deployment state|events|plan|rollback --pinned` and `explain`;
  a pin value containing `${…}` is rejected with a clear message.
- A `stacker.yml` that cannot be parsed is an error naming the file and the
  cause — never a silent fallthrough to the locks.
- When the pin wins over the lock the command would otherwise have used, one
  line names both: `warning: stacker.yml pins <pin>, but
  .stacker/deployment-<target>.lock points to <hash> — using the pin`.
- Every implicit choice prints `resolved deployment <hash> (from …)` on
  stderr — `deployment state/events`, `secrets push` and `resolve` included.
- `deployment state|events|plan|rollback --pinned` without a pin keeps its
  documented newest-deployment fallback, now with a warning
  (`warning: --pinned given but stacker.yml has no deploy.deployment_hash —
  using the newest deployment of the project`). Locks join that chain in a
  later, separate change.

Wording fix while here: PR #375 said "the pin in `stacker.yml` is never
rewritten — pinning is the user's act". Not true of the re-register flow of
`stacker agent install`, which persists the hash
(`src/console/commands/cli/agent.rs:3751`). Behavior unchanged; the docs now
say so (`docs/DEPLOYMENT_LIFECYCLE.md`, `docs/STACKER_YML_REFERENCE.md`).

Tests: `tests/cli_deployment_resolution.rs` — matrix (a)-(e) for
`agent logs`, `agent restart`, `deployment state --pinned` and `status`;
(c) is the lock for `agent logs`, `agent restart` and `status`, and for
`deployment state` it asserts the newest-deployment fallback plus its
warning. Plus unit tests on `read_pinned_hash` and the pin-vs-lock warning.

## 71. ✅ FIXED - an unreachable Stacker API is reported as "Deployment to cloud failed" (found 2026-12-15)

With the Stacker API unreachable, `stacker agent status --deployment <hash>`
printed `Error: Deployment to cloud failed: Stacker server unreachable: error
sending request for url (...)`. Nothing was being deployed.

### Root cause: every transport error was a `DeployFailed`

`StackerClient` (`src/cli/stacker_client.rs`) mapped every `send()` failure to
`CliError::DeployFailed { target, reason: "Stacker server unreachable: ..." }`,
and `DeployFailed` renders as `Deployment to {target} failed: {reason}`
(`src/cli/error.rs`). The same client serves `agent`, `secrets`,
`marketplace`, `status` and other commands that deploy nothing.

### ✅ Fixed (2026-12-15) - PR #459 (`fix/cli-unreachable-error-and-server-dry-run`)

- New `CliError::StackerUnreachable { target, base_url, reason }`:
  `Stacker server unreachable (<base url>): <cause>. Check your network, or
  the Stacker API URL set by stacker login --server-url / STACKER_URL.`
- All 36 transport-error sites in `stacker_client.rs` use it (they were
  `DeployFailed`, `MarketplaceFailed` and `ConfigValidation`).
- Behaviour kept for the code that matched `DeployFailed`: AI troubleshooting
  help after a failed deploy, `on_failure` hook-rejection chaining, and the
  remote-secrets error remap. Exit code unchanged (1).

Tests: `tests/cli_stacker_unreachable.rs` (real binary against a closed
port), unit tests in `src/cli/error.rs` and `secrets.rs`.

## 72. ✅ FIXED - `stacker deploy --dry-run` demands a login for a server target (found 2026-12-15)

`stacker deploy --dry-run` with `deploy.target: server` and no login failed
with `Login required for server deploy. Run: stacker login`.

### Root cause: the login gate ignored `--dry-run`

`run_deploy` (`src/console/commands/cli/deploy.rs`, step 3) required a valid
token for any cloud/server run that included `validate` or `deploy`. The
server dry run never calls the Stacker API: the SSH pre-check is local, and
`ServerDeploy::deploy` (`src/cli/install_runner.rs`) returns the preview
before it loads credentials.

### ✅ Fixed (2026-12-15) - PR #459 (`fix/cli-unreachable-error-and-server-dry-run`)

On `--dry-run` with a server target, login is optional: a valid token is still
loaded when present, a missing or expired one is skipped, and any other
credential error still fails. Cloud dry runs still require login (they select
remote cloud credentials and plan through the API).

Tests: `tests/cli_deploy.rs` - server dry run without login succeeds; cloud
dry run without login still asks for it.

## 73. ✅ FIXED - `agent deploy-app`/`update` and `secrets push` fail on a `${VAR}` that exists only on the server (found 2026-12-14)


The CLI interpolates the whole `stacker.yml` locally before building the
config bundle (`StackerConfig::from_file`, `src/cli/config_parser.rs`). A
service value like `services[].environment.DB_PASSWORD: ${X}` whose `X` lives
only on the server (Vault service secret, server-side env file) made the local
command die with a bare `Environment variable not found: $X` — even though
that value is never used locally: the bundle ships the compose and env files
as written and the server resolves container values at deploy time.

Two more sharp edges of the same loader, recorded in the same research (G10):

- the fallback for `${VAR}` is `.env.example` + the **top-level** `env_file:`
  (default `.env`) — `environments.<env>.env_file`, the very file shipped to
  the server, is not consulted, so a variable could live in that file and
  still fail locally;
- the error named neither the reference's place in the YAML nor the files
  consulted.

### ✅ Fixed (2026-12-15) - stacker `fix/agent-bundle-keeps-env-placeholders`

- `StackerConfig::from_file_for_remote` resolves everything the CLI consumes
  but keeps `${VAR}` references in the container-bound env maps —
  `app.environment`, `services[].environment`, top-level `env:`. The agent
  bundle path (`collect_local_config_files_for_agent_deploy`, i.e.
  `agent deploy-app`/`add`/`update` and `secrets push`) now uses it; the
  references travel to the server as written and are resolved there. Values
  are never read from the local machine for those fields — nothing to leak
  into the registration payload either.
- `EnvVarNotFound` now carries the reference's YAML path and the files
  consulted, and the message says so
  (`referenced at stacker.yml: services[0].environment.DB_PASSWORD`,
  `Consulted: process environment, .env.example, .env`).

Still full-document resolution elsewhere (`stacker deploy`, `status`,
`config validate`, …): per-field scoping for those, the coverage preflight
against `list_service_secrets`, and treating `${VAR:-default}` syntax are the
next stage (planned as variant C of the G10 research).

Tests: `tests/cli_agent_bundle_env_placeholders.rs` (the G10 regression: a
server-side secret reference ships as a reference instead of failing locally;
a missing var in a CLI-consumed field still fails, naming its YAML path),
plus unit tests on `from_file_for_remote` and the enriched error
(`src/cli/config_parser.rs`, `src/cli/error.rs`).

## 74. Health check reports `degraded` permanently: the Docker Hub probe calls a URL that answers 404 (found 2026-12-17)

**Status: not confirmed in the code path, not fixed.**

`check_dockerhub` (`src/health/checks.rs`) probes `https://hub.docker.com/v2/`.
That URL answers `404 Not Found` (checked with `curl` on 2026-12-17), so the
component is always `degraded` and so is the overall status. On 2026-12-16 the
production response showed `dockerhub: degraded, "Docker Hub returned status:
404 Not Found (optional service)"`, and every other component was `healthy`.

Effect: `{"status":"degraded"}` carries no signal; a real outage of an optional
service looks the same as a normal day.

Fix direction: probe an endpoint that exists, for example
`https://hub.docker.com/v2/repositories/library/nginx/` (answered `200` on
2026-12-17), or the endpoint the Docker Hub connector itself calls.
