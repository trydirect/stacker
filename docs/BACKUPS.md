# Backups — dumps in Stacker, storage in a pluggable backend (WS-1)

Status: in progress. 1.1 ✅ (2026-11-24): migration
`20261124142356_create_backup_tables` (`backup_destination`, `backup_job`,
`backup_run`). Crate `crates/backup-core` ✅: typed `DumpPlan`/`RestorePlan`
(universal upload protocol — `UploadBody` raw|multipart, `Auth`
bearer|client_credentials|basic), retention policy B2 (7 daily + 4 weekly).
1.2 ✅: models + db layer (`src/models/backup.rs`, `src/db/backup.rs`) +
enqueue service (`src/services/backup.rs`) — builds the plan and queues a
`backup` agent command; runtime-tested (`tests/backup_db.rs`). The agent-side
native `backup` command (Status Panel, `status/` repo) is specified in its
`FEATURES.md` (status#144).
1.5 ✅ (2026-11-26): REST `/api/v1/backups/*` (destinations, jobs, runs, trigger)
+ casbin + CLI `stacker backup {list,run,destinations,runs}`. Owner-gated,
vault_path never leaked (masked endpoint only). Run lifecycle: when the agent
reports a `backup` command, the run is marked uploaded/failed and
`backup.succeeded`/`backup.failed` is emitted on the WS-N bus (report handler
→ `notify_backup_result`). Tests: `tests/backup_rest.rs`, security matrix
(route classification + live IDOR).
1.4 ✅ (2026-11-26): background scheduler (`src/services/backup_scheduler.rs`)
— every minute it finds due jobs (next cron time after the last run has
arrived; standard 5-field schedules supported), enqueues a `backup` command
via the project's deployment, and applies retention (B2: 7 daily + 4 weekly →
mark pruned). Cron matching via the `cron` crate.
1.3 ✅ (2026-11-26): storage connector (`src/services/storage.rs`) —
`StorageClient` with OAuth2 `client_credentials` auth (token cached, refreshed
on 401), retry on 5xx/timeout, and the control-plane ops Stacker needs:
`register_device` (`POST /connect`), `delete_file` (retention cleanup),
`list_files`. Wired into scheduler retention (pruned archives are deleted from
storage). The heavy data path (upload/download) stays agent-side. Tests:
wiremock (4). 1.6 ahead (restore e2e).
BDD ✅: `tests/features/backups.feature` (6 acceptance scenarios — create
destination/job, list, vault_path never leaked, invalid source rejected,
cross-user read/delete refused) + `tests/steps/backup.rs`, wired into the
cucumber harness (`cargo test --test bdd`, 340 scenarios / 1847 steps green).

A `backup` agent command carries `{action, run_id, plan}` where `plan` is a
`DumpPlan`/`RestorePlan`. The command queue stores only the token env var
*name* (`BACKUP_TOKEN`), never a secret value.

The storage backend is pluggable: today a REST backup-storage service, tomorrow
anything with a compatible API (e.g. a restic-based client). Nothing
vendor-specific is hardcoded — upload header names and endpoints come from
`backup_destination` configuration.

Plan: `config/PLAN-backups.md`.
Contract: `config/shared-fixtures/api-contracts/backups-storage.json`.
BDD scenarios: `config/shared-fixtures/features/backups.feature`.

## Decisions (2026-11-24)

- **B1:** the dump runs on the target server through the existing agent
  command queue (a native agent `backup` command is the target end state;
  the command-queue path needs no agent changes).
- **B2:** retention — 7 daily + 4 weekly copies.
- **B3:** storage-side hardening is an external task owned by the storage
  project; until it is closed, the integration is not enabled in production.
- **B4 (2026-12-29): a short-lived token per run, in the command.** The
  long-lived storage credentials (ZITADEL machine user client id/secret) stay
  in Stacker (env now, Vault per user later). For every dump/restore Stacker
  mints an access token (`client_credentials`, scope `BACKUP_TOKEN_SCOPE` =
  the upload audience), sends it as `backup_token` in the command parameters,
  and the plan's auth is `Bearer { token_env: "BACKUP_TOKEN" }`. The agent sets
  `BACKUP_TOKEN` for that run only and never persists it. `backup_token` is in
  `db::command::SECRET_PARAMETER_KEYS` (scrubbed in every final state) and is
  masked in command views (`_token` suffix).
  **Why:** the customer's server is the least trusted place - a leak there
  costs a token that expires in hours for one account, not standing access to
  the backups; rotation/revocation happens in one place (Vault + ZITADEL)
  without touching servers; no separate channel to write agent env is needed
  (server access only through Stacker); it is what the contract always said
  (`backups-storage.json`: "the per-run bearer token arrives via the
  environment"). Rejected: credentials in the agent env
  (the storage project's original integration plan), a secret in the command (long-lived secret
  in the queue and on the server).
  **Transitional:** until per-user storage accounts exist the token is minted
  with Stacker's `BACKUP_CLIENT_ID`/`BACKUP_CLIENT_SECRET` (one service
  account, no isolation between users) - do not enable for customer stacks.
  Full decision record: `config/PLAN-backups.md` ("Go-live", B4).

## Architecture

Pure logic lives in the leaf crate `crates/backup-core` (commands + retention).
The glue (Vault, db, scheduler, REST) lives in the monolith.

A dump/restore plan is a process `argv` plus an `UploadTarget`/`DownloadTarget`
that **describes the storage protocol** (body encoding + auth + headers) — so
the backend is pluggable (a REST backup-storage service today, a restic/S3
target tomorrow):

- `UploadBody`: `raw` (stream is the body) or `multipart` (archive in a named
  field + literal fields, e.g. `device_id=$AGENT_ID`).
- `Auth`: `none`, `bearer`, `client_credentials` (OAuth2 service account), or
  `basic`. Credentials are referenced by env-var *name*, never carried as
  values in the plan. Production plans use `bearer` with the per-run token
  (B4); `client_credentials` remains for the bare-URL call form.
- The agent interprets the plan generically (runs the process, streams the
  archive to the backend with its native HTTP client).

Dump: `pg_dump -Fc` / `mysqldump` / `mongodump --archive` / `tar` (volume).
Postgres runs inside the container as `sh -c 'pg_dump -U "${POSTGRES_USER:-postgres}" …'`
(restore: `pg_restore -U …`): `docker exec` runs as OS user `root`, and the
official image has no `root` role. The job's database goes in as the exec's
`BACKUP_DB` env var, never into the script; empty = `$POSTGRES_DB`.
MySQL runs `mysqldump -uroot -p"$MYSQL_ROOT_PASSWORD"` with
`--databases "$BACKUP_DB"`, or `--all-databases` without one. MongoDB
authenticates as the image's root user (`$MONGO_INITDB_ROOT_USERNAME`,
`--authenticationDatabase admin`) when it is set - a bare `mongodump` on such
an image fails with `listDatabases requires authentication` - and dumps
`--db "$BACKUP_DB"` or every database.
`project_files` tars an absolute host directory (the stack's project
directory) through a helper container, mounted read-only, **without** `.env`
and `.env.*` files at any depth: runtime env is rendered from Vault on
deploy, and a backup must not copy secrets off the server. The target must be
a plain absolute directory (no `..`, `.`, `:`, `,`, not `/`). `image` runs
`docker save <image>` - meant for images that exist only on the server;
images in a registry are pulled again on deploy.
Restore: stream the stored archive into `pg_restore` / `mysql` /
`mongorestore` / volume or directory unpack / `docker load`. A directory
restore writes the archived files over the directory and removes nothing.

A volume dump fails (`exit 3`, "the volume is empty or does not exist")
on an empty volume: `docker run -v <name>:/data` creates a volume that does
not exist, so a wrong name would otherwise store an empty archive. A
`project_files` dump and restore bind the directory with `--mount
type=bind`, which fails on a directory that does not exist instead of
creating it. Volume targets are docker volume names
(`[A-Za-z0-9][A-Za-z0-9_.-]*`).

## Whole-stack backup (plan)

`stacker backup stack plan [--deployment <hash>] [--image <ref>]... [--exclude <id>]... [--json]`
shows what a backup of the whole deployed stack contains, from what the
agent reports (apps: image, volumes; containers: `app_code`, compose
labels). It reads only. Rules (`backup_core::stack::plan_stack`):

- a database service (image `postgres`, `pgvector`, `postgis`,
  `timescaledb`, `mysql`, `mariadb`, `percona`, `mongo`, exact names) is a
  `db:<service>` dump; its volumes are left out - a copy of a live
  database's files is not consistent;
- every other named volume is `volume:<name>`, named the way docker names it
  (`<compose project>_<key>`);
- the project directory (compose `working_dir` label) is `files`
  (`project_files`, no `.env` files); bind mounts inside it are covered by
  it, those outside it are left out;
- images are items only with `--image`: images from a registry are pulled
  again on deploy;
- `--exclude <id>` leaves an item out.

### Project backup: running the whole stack

```bash
# Create it from the plan above (same --image / --exclude); the layout is
# fixed at this point, one item job per item.
stacker backup project add --destination storage [--name nightly] [--image shop/api:local] \
  [--exclude volume:shop_cache] [--schedule "0 3 * * *"] [--retention-daily 7] [--retention-weekly 4]
stacker backup project list
stacker backup project run --id <project backup id>      # now; the schedule runs it too
stacker backup project runs --id <project backup id>     # status, manifest, item runs
stacker backup project delete --id <project backup id>   # archives stay in storage
```

- A project backup is a set of ordinary backup jobs (`backup_job.project_backup_id`), one per
  item. Item jobs are disabled: only the project backup schedules them, and `job
  update` / `job delete` on one is refused (change or delete the project backup).
- A project backup run queues one backup run per item, each with its own short-lived
  storage token, and records a manifest: `{format, projectBackup, projectId,
  deploymentHash, items: [{id, source, target, database, jobId, runId}]}`.
  Archive ids, sizes and checksums are on the item runs.
- Status of a project backup run, from its item runs: `running` while any is pending
  or running; `completed` when none failed; `partial` when some failed and
  some were stored; `failed` when none was stored.
- An empty or missing volume is `empty`, a warning and not a failure (the
  dump's message "the volume is empty or does not exist"); it does not make a
  project backup run partial. The same holds for a single volume job.
- Retention (`--retention-daily/--retention-weekly`) counts whole project backup runs
  that are `completed` or `partial`; a pruned project backup run takes all its item
  archives with it.

### What the storage keeps

So that a restore can work from the storage alone (not only from
Stacker's database):

- Every archive is uploaded with the storage's metadata header
  (`X-Syncopia-Metadata`): base64 of
  `{"schema":"stacker.backup/v1", runId, jobId, projectId,
  projectBackupRunId, item, source, target, database}`. The storage keeps it
  verbatim next to the file and returns it with the file's info; it never
  parses it. Identifiers only: the storage keeps metadata unencrypted, so
  never a secret, an env value or file contents.
- When a project backup run is `completed` or `partial`, the scheduler
  uploads its manifest as `project-backup-manifest-<run id>.json` next to
  the archives. It uses the same storage account and the same `device_id`
  (the stack's agent). Each item of the manifest carries its status, archive
  id, checksum and size. The file id is `manifestFileId` on the run. An
  upload that fails is retried on the next tick (runs of the last 7 days).
  Retention deletes the manifest with the run's archives.

Restoring a project backup run (stop, restore by manifest, start) is the next step.

## Project rules

- New migrations only; run `cargo sqlx prepare` after changing sqlx queries.
- REST `/api/v1/backups*` needs a casbin migration + `api-reviewer` review.
- `backup.succeeded`/`backup.failed` events go to the WS-N event bus.

## Set up a backup from the CLI

Run these in the project directory (where `stacker deploy` wrote
`.stacker/deployment-*.lock`): the project id comes from the lock, and
`--service` asks the agent which container runs that compose service, the
same matching `stacker agent status` uses.

```
# 1. Where archives go (once per account). --vault-path defaults to backup/<name>.
stacker backup destination add --name storage --endpoint https://storage.example.com
stacker backup destinations

# 2. What to back up and when. --destination takes the id or the name.
stacker backup job add --destination storage --source postgres \
  --service db --database app --schedule "0 3 * * *"

# 3. Run it now and check.
stacker backup run --id <job_id>
stacker backup runs --job <job_id>
```

The endpoint must be a storage service that speaks the upload protocol above,
and the Stacker server must have `BACKUP_TOKEN_URL` / `BACKUP_TOKEN_SCOPE` and
the client credentials for it (see the notes under the restore runbook):
the server has one token configuration and mints every run's token from it,
whatever the destination, so a storage service that does not accept those
tokens rejects the upload and the run ends `failed`.

`job add` flags: `--source` is `postgres`, `mysql`, `mongo`, `volume`,
`project_files` or `image`.
`--service <compose service>` resolves the container through the agent;
`--target <name>` takes a container name (for `volume` the volume name, for
`project_files` the absolute directory, for `image` the image reference) as
is and needs no agent; `volume`, `project_files` and `image` need `--target`. `--database` names the one database to dump
(postgres default `$POSTGRES_DB`; mysql and mongo default: every database). Unset `--schedule`,
`--retention-daily`, `--retention-weekly` take the server defaults
(`0 3 * * *`, 7, 4). `--project <id>` and `--deployment <hash>` override the
lock. `--name` defaults to the service or target.

Manage jobs:

```
stacker backup list [--project <id>]          # without --project: all your jobs, disabled too
stacker backup job show --id <job_id>
stacker backup job update --id <job_id> --schedule "30 2 * * *" --retention-daily 14
stacker backup job disable --id <job_id>      # stops the schedule; `backup run` still works
stacker backup job enable --id <job_id>
stacker backup job delete --id <job_id>
stacker backup destination delete --id <destination_id>
```

`job update` sends only the flags given (`--name`, `--target`, `--database`,
`--schedule`, `--retention-daily`, `--retention-weekly`); the source cannot
change - add a new job instead.

Retention (B2) keeps the newest run of each of the last `retentionDaily` days
plus weekly runs; a manual `backup run` counts too, so a second run on the same
day prunes the first one's archive.

REST behind each command (`/api/v1/backups`, owner-gated):

| CLI | REST |
|---|---|
| `destination add` | `POST /destinations` |
| `destinations` | `GET /destinations` |
| `destination delete --id` | `DELETE /destinations/{id}` |
| `job add` | `POST /jobs` |
| `list [--project]` | `GET /jobs[?projectId=]` |
| `job show --id` | `GET /jobs/{id}` |
| `job update` / `enable` / `disable` | `PATCH /jobs/{id}` |
| `job delete --id` | `DELETE /jobs/{id}` |
| `run --id` | `POST /jobs/{id}/run` |
| `runs --job` | `GET /jobs/{id}/runs` |
| `restore --run` | `POST /runs/{id}/restore` |

## Restore runbook (WS-1 1.6)

Restore is "the chosen backup run" (latest by default). It re-streams a stored
archive into the target via the agent. Point-in-time restore does not exist on
the storage side (current state only).

**1. Find the run to restore.** List a job's runs and pick one (the `remoteFileId`
is the archive in storage):

```
stacker backup runs --job <job_id>
# or: GET /api/v1/backups/jobs/<job_id>/runs
```

**2. Trigger the restore.** Stacker queues a `backup` restore command for the
project's agent:

```
stacker backup restore --run <run_id>
# or: POST /api/v1/backups/runs/<run_id>/restore
```

**3. The agent executes it** (the native `backup` command, `status#144`): it
streams `GET {endpoint}/upload/files/{remoteFileId}` into the restore process
(`pg_restore` / `mysql` / `mongorestore` / volume unpack). It reports the
result back keyed by `run_id`.

**4. Verify.** Check the run's status (`stacker backup runs --job <job_id>`)
and the application data. A `backup.succeeded`/`backup.failed` event is
emitted on completion and delivered to the project's notification channels.

**Notes**
- Restore targets the project's current deployment (its container/volume).
  Restoring into a different server is out of scope.
- If `BACKUP_TOKEN_URL`, `BACKUP_TOKEN_SCOPE` or the destination credentials
  are not configured, the trigger answers an error instead of queuing (the
  scheduler skips the due job with a warning).
- `BACKUP_TOKEN_SCOPE` selects the token's audience; the storage service
  rejects any other. For ZITADEL:
  `openid urn:zitadel:iam:org:project:id:<project id>:aud`.
- For a full-DB restore, put the app in maintenance / stop writers first to
  avoid a torn state.
