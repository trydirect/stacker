//! Standalone `stacker` CLI binary.
//!
//! Exposes the Stacker CLI commands directly at the top level:
//!
//! ```text
//! stacker init
//! stacker deploy --target local
//! stacker status
//! stacker logs --follow
//! stacker destroy --confirm
//! ```
//!
//! Unlike the `console` binary (which nests these under `stacker` subcommand
//! alongside other admin tools), this binary is a lightweight entry point
//! designed for end-user distribution.

use clap::{Args, CommandFactory, Parser, Subcommand};
use stacker::console::commands::cli::secrets::RemoteSecretScope;
use std::path::PathBuf;

fn print_banner() {
    let version = env!("CARGO_PKG_VERSION");
    println!("============================================================");
    println!("stacker-cli v{}", version);
    println!("Stacker CLI - build, deploy, and manage application stacks");
    println!("============================================================");
    println!();
    println!("Getting started:");
    println!("  1) stacker-cli stacker login");
    println!("  2) stacker-cli stacker init --with-cloud");
    println!("  3) stacker-cli stacker deploy --target cloud");
    println!("  4) stacker-cli stacker status --watch");
    println!();
    println!("Run `stacker-cli --help` to see all commands and options.");
    println!();
}

#[derive(Parser, Debug)]
#[command(
    name = "stacker",
    version,
    about = "Deploy apps from a stacker.yml config",
    long_about = "Stacker CLI — build, deploy, and manage containerised applications\n\n\
        Create a stacker.yml configuration file, and Stacker will generate\n\
        Dockerfiles, docker-compose definitions, and deploy your stack locally\n\
        or to cloud providers with a single command.",
    subcommand_required = false,
    arg_required_else_help = false
)]
struct Cli {
    #[command(subcommand)]
    command: Option<StackerCommands>,
}

#[derive(Debug, Subcommand)]
enum StackerCommands {
    /// Authenticate with the TryDirect platform
    Login {
        /// Organisation slug (for multi-org accounts)
        #[arg(long)]
        org: Option<String>,
        /// Custom platform domain
        #[arg(long)]
        domain: Option<String>,
        /// User Service auth URL (or set STACKER_AUTH_URL)
        #[arg(long = "auth-url")]
        auth_url: Option<String>,
        /// Stacker API base URL (or set STACKER_URL)
        #[arg(long = "server-url", visible_alias = "api-url")]
        server_url: Option<String>,
        /// Authenticate via browser OAuth2 flow (opens a sign-in URL)
        #[arg(long)]
        browser: bool,
        /// OAuth provider code for browser login: gc (Google), gh (GitHub), … (default: gc)
        #[arg(long, value_name = "PROVIDER")]
        provider: Option<String>,
        /// Log in with username/password instead of browser OAuth (skips browser flow)
        #[arg(short = 'u', long, value_name = "EMAIL")]
        user: Option<String>,
    },
    /// Show the saved login and current project's recorded deploy identity
    Whoami {},
    /// Initialize a new stacker project (generates stacker.yml + Dockerfile)
    Init {
        /// Application type: static, node, python, rust, go, php
        #[arg(long, value_name = "TYPE")]
        app_type: Option<String>,
        /// Include reverse-proxy configuration
        #[arg(long)]
        with_proxy: bool,
        /// Use AI to scan the project and generate a tailored stacker.yml
        #[arg(long)]
        with_ai: bool,
        /// Immediately run cloud setup wizard after init
        #[arg(long)]
        with_cloud: bool,
        /// Set the active deployment target: local, cloud, server
        #[arg(long, value_name = "TARGET")]
        target: Option<String>,
        /// Generate stacker.yml from a GitHub repository (owner/repo or full URL)
        #[arg(short = 'g', long, value_name = "URL")]
        from_github: Option<String>,
        /// Overwrite existing stacker.yml if present
        #[arg(short = 'f', long)]
        force: bool,
        /// AI provider: openai, anthropic, ollama, custom (default: ollama)
        #[arg(long, value_name = "PROVIDER")]
        ai_provider: Option<String>,
        /// AI model name (e.g. gpt-4o, claude-sonnet-4-20250514, llama3)
        #[arg(long, value_name = "MODEL")]
        ai_model: Option<String>,
        /// AI API key (or set OPENAI_API_KEY / ANTHROPIC_API_KEY env var)
        #[arg(long, value_name = "KEY")]
        ai_api_key: Option<String>,
        /// AI endpoint URL (e.g. http://localhost:11434 for Ollama)
        #[arg(long, value_name = "URL")]
        ai_endpoint: Option<String>,
    },
    /// Build & deploy the stack
    Deploy {
        /// Service name for surgical single-service deploy (e.g. `stacker deploy stacker-website`).
        /// Reads local docker-compose.yml, injects the service into the remote compose, and
        /// starts only that container — other running services are not touched.
        #[arg(value_name = "SERVICE")]
        service: Option<String>,
        /// Deployment target: local, cloud, server
        #[arg(long, value_name = "TARGET")]
        target: Option<String>,
        /// Deploy environment/profile, e.g. development, staging, production
        #[arg(
            long = "env",
            visible_alias = "environment",
            value_name = "ENVIRONMENT"
        )]
        environment: Option<String>,
        /// Path to stacker.yml (default: ./stacker.yml)
        #[arg(long, value_name = "FILE")]
        file: Option<String>,
        /// Show what would be deployed without executing
        #[arg(long)]
        dry_run: bool,
        /// Force rebuild of all containers
        #[arg(long)]
        force_rebuild: bool,
        /// Project name on the Stacker server (overrides project.identity in stacker.yml)
        #[arg(long, value_name = "NAME")]
        project: Option<String>,
        /// Name of saved cloud credential to reuse (overrides deploy.cloud.key in stacker.yml)
        #[arg(long, value_name = "KEY_NAME")]
        key: Option<String>,
        /// ID of saved cloud credential to reuse (from `stacker list clouds`)
        #[arg(long, value_name = "CLOUD_ID")]
        key_id: Option<i32>,
        /// Name of saved server to reuse (overrides deploy.cloud.server in stacker.yml)
        #[arg(long, value_name = "SERVER_NAME")]
        server: Option<String>,
        /// Existing server host/IP to deploy to (sets deploy.server.host without
        /// editing stacker.yml). Use with --target server.
        #[arg(long = "server-host", value_name = "HOST")]
        server_host: Option<String>,
        /// SSH user for --server-host (default: root)
        #[arg(long = "server-user", value_name = "USER")]
        server_user: Option<String>,
        /// SSH private key path for --server-host (default: deploy.server.ssh_key)
        #[arg(long = "server-ssh-key", value_name = "PATH")]
        server_ssh_key: Option<String>,
        /// Watch deployment progress until complete (default for cloud deploys)
        #[arg(long)]
        watch: bool,
        /// Disable automatic progress watching after deploy
        #[arg(long)]
        no_watch: bool,
        /// Persist server details into stacker.yml after deploy (for redeploy)
        #[arg(long)]
        lock: bool,
        /// Skip server pre-check; force fresh cloud provision even if deploy.server exists
        #[arg(long, conflicts_with = "force_rebuild")]
        force_new: bool,
        /// Container runtime: "runc" (default) or "kata" for hardware-isolated containers
        #[arg(long, value_name = "RUNTIME", default_value = "runc")]
        runtime: String,
        /// Print a read-only deployment plan instead of applying changes
        #[arg(long)]
        plan: bool,
        /// Revalidate and apply a previously generated deployment plan fingerprint
        #[arg(long, value_name = "FINGERPRINT", conflicts_with = "plan")]
        apply_plan: Option<String>,
        /// Skip every shell hook (`pre_build`, `post_deploy`, `on_failure`)
        /// regardless of whether stacker.yml is user-authored or generated.
        /// CI-safe default for automated deploys.
        #[arg(long)]
        no_hooks: bool,
        /// Run hook scripts even when stacker.yml was generated by the
        /// marketplace. Only pass this after reviewing the hook scripts.
        #[arg(long)]
        allow_untrusted_hooks: bool,
        /// Send a terminal/desktop notification when deploy finishes.
        #[arg(long)]
        notify: bool,
        /// Run only one pipeline step instead of the full deploy:
        /// validate|generate|pre-build|deploy|post-deploy
        #[arg(long = "only", visible_alias = "only-step", value_name = "STEP", conflicts_with_all = ["from_step", "service", "plan", "apply_plan"])]
        only_step: Option<String>,
        /// Run from one pipeline step through the end of the pipeline:
        /// validate|generate|pre-build|deploy|post-deploy
        #[arg(long = "from", value_name = "STEP", conflicts_with_all = ["only_step", "service", "plan", "apply_plan"])]
        from_step: Option<String>,
    },
    /// Synchronize project configuration without deploying it
    Sync {
        /// Path to stacker.yml (default: ./stacker.yml)
        #[arg(long, value_name = "FILE")]
        file: Option<std::path::PathBuf>,
        /// Explicit deployment hash to associate with this synchronization
        #[arg(long, value_name = "HASH")]
        deployment: Option<String>,
        /// Environment/profile to synchronize
        #[arg(
            long = "env",
            visible_alias = "environment",
            value_name = "ENVIRONMENT"
        )]
        environment: Option<String>,
        /// Verify that Stacker acknowledged the synchronized configuration
        #[arg(long)]
        verify: bool,
        /// Print the synchronization result as JSON
        #[arg(long)]
        json: bool,
    },
    /// Attach this directory to an existing deployment from the dashboard
    Connect {
        /// Handoff token or full handoff URL copied from the dashboard
        #[arg(long, value_name = "TOKEN_OR_URL")]
        handoff: String,
    },
    /// Submit current stack to the marketplace for review
    #[command(visible_alias = "publish")]
    Submit {
        /// Path to stacker.yml (default: ./stacker.yml)
        #[arg(long, value_name = "FILE")]
        file: Option<String>,
        /// Stack version (default: from stacker.yml or "1.0.0")
        #[arg(long)]
        version: Option<String>,
        /// Unique marketplace slug (defaults to a slug derived from the stack name)
        #[arg(long)]
        slug: Option<String>,
        /// Short description for marketplace listing (20-200 chars; or set
        /// marketplace.short_description in stacker.yml)
        #[arg(long)]
        description: Option<String>,
        /// Long description for marketplace listing (markdown, 100-5000 chars;
        /// or set marketplace.long_description in stacker.yml)
        #[arg(long)]
        long_description: Option<String>,
        /// Read the long description from a file (markdown)
        #[arg(long, value_name = "FILE")]
        long_description_file: Option<String>,
        /// Category code (e.g. ai-agents, data-pipelines, saas-starter)
        #[arg(long)]
        category: Option<String>,
        /// Pricing: free, one_time, subscription (default: free)
        #[arg(long, value_name = "TYPE")]
        plan_type: Option<String>,
        /// Price amount (required if plan_type is not free)
        #[arg(long)]
        price: Option<f64>,
    },
    /// Search marketplace application templates
    Find {
        /// Search query, e.g. "dify"
        query: String,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Maximum number of results to return
        #[arg(long)]
        limit: Option<u32>,
    },
    /// List the apps of the deployment (what is in my stack)
    #[command(visible_alias = "list-apps")]
    Apps {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash (auto-resolved when omitted)
        #[arg(long)]
        deployment: Option<String>,
    },
    /// List the docker services of the deployment with container state (incl. stopped)
    #[command(visible_alias = "list-services")]
    Services {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash (auto-resolved when omitted)
        #[arg(long)]
        deployment: Option<String>,
    },
    /// List all available marketplace application templates
    #[command(visible_alias = "catalog")]
    Templates {
        /// Filter by category code
        #[arg(long)]
        category: Option<String>,
        /// Filter by tag
        #[arg(long)]
        tag: Option<String>,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },
    /// Build and run the stack locally, then probe the app like a hosted preview
    Preview {
        #[command(subcommand)]
        command: PreviewCommands,
    },
    /// Create a project from a marketplace application template
    Install {
        /// Template slug from `stacker find`
        template: String,
        /// Project name override
        #[arg(long)]
        name: Option<String>,
        /// Base domain for Install Service commonDomain, e.g. dify.com
        #[arg(long, value_name = "DOMAIN")]
        domain: Option<String>,
        /// Install input override. Repeat as needed, e.g. --set admin_email=owner@example.com
        #[arg(long = "set", value_name = "KEY=VALUE")]
        set_values: Vec<String>,
        /// Path to write stacker.yml (default: ./stacker.yml)
        #[arg(long, value_name = "FILE")]
        file: Option<std::path::PathBuf>,
        /// Overwrite an existing stacker.yml
        #[arg(long)]
        force: bool,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Name of saved cloud credential to reuse (overrides auto-detected default)
        #[arg(long, value_name = "KEY_NAME")]
        key: Option<String>,
        /// ID of saved cloud credential to reuse (from `stacker list clouds`)
        #[arg(long, value_name = "CLOUD_ID")]
        key_id: Option<i32>,
        /// Cloud region for the new server (e.g. nbg1, fsn1)
        #[arg(long, value_name = "REGION")]
        region: Option<String>,
        /// Cloud server size/type (e.g. cx23, cpx21)
        #[arg(long, value_name = "SIZE")]
        size: Option<String>,
        /// Cloud provider (hetzner|digitalocean|aws|linode|vultr). Overrides provider from saved credential.
        #[arg(long, value_name = "PROVIDER")]
        provider: Option<String>,
    },
    /// Show container logs
    Logs {
        /// App/service to show logs for (same as --service)
        #[arg(value_name = "APP", conflicts_with = "service")]
        app: Option<String>,
        /// Show logs for a specific service only
        #[arg(long)]
        service: Option<String>,
        /// Follow log output (stream)
        #[arg(long, short)]
        follow: bool,
        /// Number of lines to show from the end
        #[arg(long, visible_alias = "lines")]
        tail: Option<u32>,
        /// Show logs since timestamp (e.g. "2h", "2024-01-01")
        #[arg(long)]
        since: Option<String>,
    },
    /// Show deployment status
    Status {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Watch for changes (refresh periodically); notifies on completion by default
        #[arg(long)]
        watch: bool,
        /// Send a terminal/desktop notification when deployment reaches a terminal state (on by default in --watch mode)
        #[arg(long)]
        notify: bool,
    },
    /// Deployment inspection commands
    Deployment {
        #[command(subcommand)]
        command: DeploymentCommands,
    },
    /// Watch container health and alert on problems (config: monitoring.alerts)
    Monitor {
        /// Run a single check and exit (cron-friendly); otherwise loops
        #[arg(long)]
        once: bool,
        /// Override the poll interval in seconds (default from monitoring.alerts)
        #[arg(long)]
        interval: Option<u64>,
        /// Deployment hash
        #[arg(long)]
        deployment: Option<String>,
    },
    /// Manage notification channels (slack/discord/telegram/email/webhook)
    Notify {
        #[command(subcommand)]
        command: NotifyCommands,
    },
    /// Manage backups (destinations, jobs, runs)
    Backup {
        #[command(subcommand)]
        command: BackupCommands,
    },
    /// Explain path and topology decisions
    Explain {
        #[command(subcommand)]
        command: ExplainCommands,
    },
    /// Tear down the deployed stack
    Destroy {
        /// Also remove named volumes
        #[arg(long)]
        volumes: bool,
        /// Skip confirmation prompt (required)
        #[arg(long, short = 'y')]
        confirm: bool,
    },
    /// Roll back a marketplace deployment to a prior template version
    Rollback {
        /// Marketplace template version to redeploy
        #[arg(long, value_name = "VERSION")]
        version: String,
        /// Skip confirmation prompt (required)
        #[arg(long, short = 'y')]
        confirm: bool,
    },
    /// Configuration management
    Config {
        #[command(subcommand)]
        command: ConfigCommands,
    },
    /// AI-assisted operations — run `stacker ai` for interactive chat
    Ai(AiArgs),
    /// Reverse-proxy management
    Proxy {
        #[command(subcommand)]
        command: ProxyCommands,
    },
    /// List resources (projects, servers, ssh-keys)
    List {
        #[command(subcommand)]
        command: ListCommands,
    },
    /// List all projects (alias for `stacker list projects`)
    Projects {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },
    /// List deployments (alias for `stacker list deployments`)
    #[command(visible_alias = "ps")]
    Deployments {
        /// Filter by project ID
        #[arg(long)]
        project: Option<i32>,
        /// Limit number of results
        #[arg(long)]
        limit: Option<i64>,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },
    /// Pull project configuration to local directory
    Pull {
        /// Project ID or name
        #[arg(value_name = "PROJECT_REF")]
        project_ref: String,
        /// Overwrite existing files without asking
        #[arg(long)]
        force: bool,
        /// Target directory (default: current)
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },
    /// List all servers (alias for `stacker list servers`)
    Servers {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },
    /// List SSH keys (alias for `stacker list ssh-keys`)
    #[command(name = "ssh-keys")]
    SshKeys {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },
    /// List saved cloud credentials (alias for `stacker list clouds`)
    Clouds {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },
    /// List saved cloud credentials (alias for `stacker list clouds`)
    Keys {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },
    /// SSH key management (generate, show, upload, repair)
    #[command(long_about = "Manage Stacker server SSH keys.\n\n\
Cloud deploys automatically create a local backup SSH key under the Stacker config directory and authorize it on the deployed server when possible. The `generate` command manages the server-side Vault key; `inject` repairs a server by using an already-working local private key to add the Vault public key.")]
    #[command(name = "ssh-key")]
    SshKey {
        #[command(subcommand)]
        command: SshKeyCommands,
    },
    /// Service template management (add services to stacker.yml)
    Service {
        #[command(subcommand)]
        command: ServiceCommands,
    },
    /// Force-complete a stuck (paused/error) deployment
    Resolve {
        /// Skip confirmation prompt (required)
        #[arg(long, short = 'y')]
        confirm: bool,
        /// Force-complete even if the deployment is in_progress
        #[arg(long)]
        force: bool,
        /// Target a specific deployment by hash (e.g. deployment_ad479fdb-…); defaults to latest
        #[arg(long)]
        deployment: Option<String>,
    },
    /// Check for updates and self-update
    Update {
        /// Release channel: stable, beta
        #[arg(long)]
        channel: Option<String>,
    },
    /// Generate shell completion scripts
    Completion {
        /// Shell: bash, zsh, fish, elvish, powershell
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    /// Manage local .env secrets and remote Vault-backed secrets
    #[command(
        long_about = "Manage secrets in two modes:\n\
\n\
  Local mode (default)\n\
    Reads and writes a project .env file.\n\
\n\
  Remote mode\n\
    Uses the authenticated Stacker API to manage Vault-backed secrets for a\n\
    service or a server. Remote reads are metadata-only in v1 and never return\n\
    plaintext secret values.\n\
\n\
Use explicit --scope service or --scope server to activate remote mode.",
        after_help = "Examples:\n\
  Local .env secret:\n\
    stacker secrets set DB_PASSWORD=supersecret\n\
\n\
  Service secret for one app:\n\
    stacker secrets set S3_SECRET_KEY --scope service --project blog --service uploader --body supersecret\n\
\n\
  Server secret from a file:\n\
    stacker secrets set NPM_TOKEN --scope server --server-id 42 --body-file .npm-token\n\
\n\
  List remote metadata as JSON:\n\
    stacker secrets list --scope service --project blog --service uploader --json"
    )]
    Secrets {
        #[command(subcommand)]
        command: SecretsCommands,
    },
    /// CI/CD pipeline export and validation
    Ci {
        #[command(subcommand)]
        command: CiCommands,
    },
    /// Connect containerized apps with data pipes
    Pipe {
        #[command(subcommand)]
        command: PipeCommands,
    },
    /// Cloud provider operations
    Cloud {
        #[command(subcommand)]
        command: CloudCommands,
    },
    /// Status Panel agent control (health, logs, restart, deploy)
    Agent {
        #[command(subcommand)]
        command: AgentCommands,
    },
    /// Marketplace operations (submit, check status)
    Marketplace {
        #[command(subcommand)]
        command: MarketplaceCommands,
    },
    /// Switch or show the active deployment target (local, cloud, server)
    Target {
        /// Target to switch to: local, cloud, or server. Omit to show current.
        target: Option<String>,
    },
    /// Switch or show the active deploy environment/profile
    Env {
        /// Environment to switch to. Omit to show current.
        environment: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum NotifyCommands {
    /// Create a notification channel (secret is write-only, stored in Vault)
    Add {
        /// Channel name (unique per scope)
        #[arg(long)]
        name: String,
        /// Channel type: slack | discord | telegram | email | webhook
        #[arg(long = "type")]
        channel_type: String,
        /// Project id; omit for a global admin channel (root/group_admin only)
        #[arg(long)]
        project: Option<i32>,
        /// Channel secret as JSON, e.g. '{"url":"https://hooks.example/..."}'
        #[arg(long)]
        secret: String,
        /// Comma-separated event filter, e.g. deploy.failed,backup.failed
        #[arg(long)]
        events: Option<String>,
    },
    /// Send a test message through the channel
    Test {
        /// Channel id
        #[arg(long)]
        id: i32,
    },
    /// List your notification channels
    List {
        /// Filter by project id
        #[arg(long)]
        project: Option<i32>,
    },
}

#[derive(Debug, Subcommand)]
enum BackupCommands {
    /// List backup jobs
    List {
        /// Filter by project id
        #[arg(long)]
        project: Option<i32>,
    },
    /// Trigger a backup run for a job
    Run {
        /// Job id
        #[arg(long)]
        id: i32,
    },
    /// List backup destinations
    Destinations,
    /// List runs for a job
    Runs {
        /// Job id
        #[arg(long)]
        job: i32,
    },
    /// Restore a specific run's archive
    Restore {
        /// Run id
        #[arg(long)]
        run: i32,
    },
    /// Create or delete backup destinations
    Destination {
        #[command(subcommand)]
        command: BackupDestinationCommands,
    },
    /// Create, show, change, enable, disable or delete backup jobs
    Job {
        #[command(subcommand)]
        command: BackupJobCommands,
    },
    /// Whole-stack backup: databases, volumes, project files, local images
    Stack {
        #[command(subcommand)]
        command: BackupStackCommands,
    },
    /// Project backup: every database, volume, the project files and chosen images, together
    Project {
        #[command(subcommand)]
        command: BackupProjectCommands,
    },
}

#[derive(Debug, Subcommand)]
enum BackupStackCommands {
    /// Show what a stack backup would contain and what it leaves out (reads only)
    Plan {
        /// Deployment hash [default: the current deployment lock]
        #[arg(long)]
        deployment: Option<String>,
        /// An image to save, one that exists only on the server (repeatable)
        #[arg(long = "image")]
        images: Vec<String>,
        /// An item id to leave out, e.g. volume:project_cache (repeatable)
        #[arg(long)]
        exclude: Vec<String>,
        /// Print the plan as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum BackupProjectCommands {
    /// Create a project backup from `backup stack plan`: one item per database, volume, the project files and --image
    Add {
        /// Destination id or name (see `stacker backup destinations`)
        #[arg(long)]
        destination: String,
        /// Project backup name [default: stack]
        #[arg(long)]
        name: Option<String>,
        /// Deployment hash [default: the current deployment lock]
        #[arg(long)]
        deployment: Option<String>,
        /// An image to save, one that exists only on the server (repeatable)
        #[arg(long = "image")]
        images: Vec<String>,
        /// An item id to leave out, e.g. volume:project_cache (repeatable)
        #[arg(long)]
        exclude: Vec<String>,
        /// Cron schedule [server default: "0 3 * * *"]
        #[arg(long)]
        schedule: Option<String>,
        /// Daily project backup runs to keep [server default: 7]
        #[arg(long = "retention-daily")]
        retention_daily: Option<i32>,
        /// Weekly project backup runs to keep [server default: 4]
        #[arg(long = "retention-weekly")]
        retention_weekly: Option<i32>,
        /// Project id [default: the current deployment's project]
        #[arg(long)]
        project: Option<i32>,
    },
    /// List project backups with their items
    List,
    /// Run a project backup now (one backup per item)
    Run {
        /// Project backup id
        #[arg(long)]
        id: i32,
    },
    /// List a project backup's runs: status (completed, partial, failed), manifest, item runs
    Runs {
        /// Project backup id
        #[arg(long)]
        id: i32,
    },
    /// Delete a project backup with its item jobs and run history (archives stay in storage)
    Delete {
        /// Project backup id
        #[arg(long)]
        id: i32,
    },
}

#[derive(Debug, Subcommand)]
enum BackupDestinationCommands {
    /// Create a destination (where archives are uploaded)
    Add {
        /// Destination name, e.g. storage
        #[arg(long)]
        name: String,
        /// Storage API endpoint, e.g. https://storage.example.com
        #[arg(long)]
        endpoint: String,
        /// Vault path of the destination credentials [default: backup/<name>]
        #[arg(long = "vault-path")]
        vault_path: Option<String>,
    },
    /// Delete a destination
    Delete {
        /// Destination id
        #[arg(long)]
        id: i32,
    },
}

#[derive(Debug, Subcommand)]
enum BackupJobCommands {
    /// Create a job: what to back up, where to, and when
    Add {
        /// Destination id or name (see `stacker backup destinations`)
        #[arg(long)]
        destination: String,
        /// What to dump: postgres, mysql, mongo, volume, project_files or image
        #[arg(long)]
        source: String,
        /// Compose service to back up; its container is resolved via the agent
        #[arg(long, conflicts_with = "target")]
        service: Option<String>,
        /// Container name (databases), volume name (volume), absolute host directory
        /// (project_files, .env files left out) or image reference (image), as is
        #[arg(long)]
        target: Option<String>,
        /// The one database to dump [default: postgres $POSTGRES_DB; mysql and mongo all databases]
        #[arg(long)]
        database: Option<String>,
        /// Job name [default: the service or target]
        #[arg(long)]
        name: Option<String>,
        /// Cron schedule [server default: "0 3 * * *"]
        #[arg(long)]
        schedule: Option<String>,
        /// Daily runs to keep [server default: 7]
        #[arg(long = "retention-daily")]
        retention_daily: Option<i32>,
        /// Weekly runs to keep [server default: 4]
        #[arg(long = "retention-weekly")]
        retention_weekly: Option<i32>,
        /// Project id [default: the current deployment's project]
        #[arg(long)]
        project: Option<i32>,
        /// Deployment hash for --service [default: the current deployment]
        #[arg(long)]
        deployment: Option<String>,
    },
    /// Show a job
    Show {
        /// Job id
        #[arg(long)]
        id: i32,
    },
    /// Change a job (only the fields given)
    Update {
        /// Job id
        #[arg(long)]
        id: i32,
        #[arg(long)]
        name: Option<String>,
        /// Container or volume name
        #[arg(long)]
        target: Option<String>,
        #[arg(long)]
        database: Option<String>,
        /// Cron schedule
        #[arg(long)]
        schedule: Option<String>,
        #[arg(long = "retention-daily")]
        retention_daily: Option<i32>,
        #[arg(long = "retention-weekly")]
        retention_weekly: Option<i32>,
    },
    /// Turn a job's schedule on
    Enable {
        /// Job id
        #[arg(long)]
        id: i32,
    },
    /// Turn a job's schedule off (manual `backup run` still works)
    Disable {
        /// Job id
        #[arg(long)]
        id: i32,
    },
    /// Delete a job
    Delete {
        /// Job id
        #[arg(long)]
        id: i32,
    },
}

#[derive(Debug, Subcommand)]
enum CloudCommands {
    /// Configure cloud provider firewall rules without SSH
    Firewall {
        #[command(subcommand)]
        command: CloudFirewallCommands,
    },
    /// List saved cloud credentials
    Keys {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum CloudFirewallCommands {
    /// Add cloud firewall rules
    Add {
        /// Server ID to configure
        #[arg(long)]
        server_id: Option<i32>,
        /// Public ports (open to all), comma-separated: "80/tcp,443/tcp,53/udp"
        #[arg(long, value_delimiter = ',')]
        public_ports: Vec<String>,
        /// Private ports, comma-separated: "5432/tcp:10.0.0.0/8"
        #[arg(long, value_delimiter = ',')]
        private_ports: Vec<String>,
        /// Validate and enqueue without applying provider changes
        #[arg(long)]
        dry_run: bool,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },
    /// Remove cloud firewall rules
    Remove {
        /// Server ID to configure
        #[arg(long)]
        server_id: Option<i32>,
        /// Public ports (open to all), comma-separated: "80/tcp,443/tcp,53/udp"
        #[arg(long, value_delimiter = ',')]
        public_ports: Vec<String>,
        /// Private ports, comma-separated: "5432/tcp:10.0.0.0/8"
        #[arg(long, value_delimiter = ',')]
        private_ports: Vec<String>,
        /// Validate and enqueue without applying provider changes
        #[arg(long)]
        dry_run: bool,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },
    /// List cloud firewall rules
    List {
        /// Server ID to inspect
        #[arg(long)]
        server_id: Option<i32>,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum MarketplaceCommands {
    /// Check submission status for your marketplace templates
    Status {
        /// Stack name to check (omit for all)
        name: Option<String>,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },
    /// Show review comments and history for a submission
    Logs {
        /// Stack name
        name: String,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },
    /// Submit current stack to the marketplace for review
    Submit {
        /// Path to stacker.yml (default: ./stacker.yml)
        #[arg(long, value_name = "FILE")]
        file: Option<String>,
        /// Stack version (default: from stacker.yml or "1.0.0")
        #[arg(long)]
        version: Option<String>,
        /// Unique marketplace slug (defaults to a slug derived from the stack name)
        #[arg(long)]
        slug: Option<String>,
        /// Short description for marketplace listing (20-200 chars; or set
        /// marketplace.short_description in stacker.yml)
        #[arg(long)]
        description: Option<String>,
        /// Long description for marketplace listing (markdown, 100-5000 chars;
        /// or set marketplace.long_description in stacker.yml)
        #[arg(long)]
        long_description: Option<String>,
        /// Read the long description from a file (markdown)
        #[arg(long, value_name = "FILE")]
        long_description_file: Option<String>,
        /// Category code (e.g. ai-agents, data-pipelines, saas-starter)
        #[arg(long)]
        category: Option<String>,
        /// Pricing: free, one_time, subscription (default: free)
        #[arg(long, value_name = "TYPE")]
        plan_type: Option<String>,
        /// Price amount (required if plan_type is not free)
        #[arg(long)]
        price: Option<f64>,
    },
}

#[derive(Debug, Subcommand)]
enum ListCommands {
    /// List all projects
    Projects {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },
    /// List deployments
    Deployments {
        /// Filter by project ID
        #[arg(long)]
        project: Option<i32>,
        /// Limit number of results
        #[arg(long)]
        limit: Option<i64>,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },
    /// List all servers
    Servers {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },
    /// List SSH keys (per-server key status)
    #[command(name = "ssh-keys")]
    SshKeys {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },
    /// List saved cloud credentials
    Clouds {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum SshKeyCommands {
    /// Generate a new SSH key pair for a server (stored in Vault)
    Generate {
        /// Server ID to generate the key for
        #[arg(long)]
        server_id: i32,
        /// Save private key to this file (if Vault storage fails)
        #[arg(long, value_name = "PATH")]
        save_to: Option<std::path::PathBuf>,
    },
    /// Show the public SSH key for a server
    Show {
        /// Server ID to show the key for
        #[arg(long)]
        server_id: i32,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },
    /// Upload an existing SSH key pair for a server
    Upload {
        /// Server ID to upload the key for
        #[arg(long)]
        server_id: i32,
        /// Path to public key file
        #[arg(long, value_name = "FILE")]
        public_key: std::path::PathBuf,
        /// Path to private key file
        #[arg(long, value_name = "FILE")]
        private_key: std::path::PathBuf,
    },
    /// Bootstrap the Vault-managed public key onto a server via an already-working SSH private key
    #[command(
        long_about = "Bootstrap the Vault-managed public key onto a server by logging in with an already-working SSH private key.\n\n\
This command does not install your local key onto the server. Instead, it uses --with-key as a bootstrap credential, connects to the server, and appends the Vault-stored public key to ~/.ssh/authorized_keys.\n\n\
Use this when Stacker already has a key for the server in Vault, but the server no longer trusts that key. If you want Stacker to use your local key pair, use `stacker ssh-key upload` instead."
    )]
    Inject {
        /// Server ID whose Vault public key should be injected
        #[arg(long)]
        server_id: i32,
        /// Path to a bootstrap private key that already grants SSH access to the server
        #[arg(long, value_name = "FILE")]
        with_key: std::path::PathBuf,
        /// SSH user on the remote server (default: root)
        #[arg(long)]
        user: Option<String>,
        /// SSH port override (default: server's stored port or 22)
        #[arg(long)]
        port: Option<u16>,
    },
}

#[derive(Debug, Subcommand)]
enum PreviewCommands {
    /// Generate, build, run and probe the app locally; tear down afterwards
    ///
    /// Generates the same artifacts as `stacker deploy --target local
    /// --dry-run`, builds and starts the stack with docker compose, waits for
    /// the app's published port and GETs `/`. Exit code 0 when the app answers
    /// HTTP (any status code counts, like a hosted preview's check), non-zero
    /// otherwise. On failure the last 30 log lines of the `app` service are
    /// printed. The stack is torn down afterwards unless `--keep`.
    Check {
        /// Keep the stack running after the check
        #[arg(long)]
        keep: bool,
    },
}

#[derive(Debug, Subcommand)]
enum ServiceCommands {
    /// Add a service from the template catalog to stacker.yml (interactive picker when no name given)
    Add {
        /// Service name (e.g. postgres, redis, wordpress, mysql) — omit for interactive picker
        name: Option<String>,
        /// Path to stacker.yml (default: ./stacker.yml)
        #[arg(long, value_name = "FILE")]
        file: Option<String>,
    },
    /// Import custom services from a local Docker Compose file after a safety review
    Import {
        /// Target custom service name for a single selected service
        name: String,
        /// Local Docker Compose file to review and import
        #[arg(long, value_name = "PATH")]
        from_compose: Option<std::path::PathBuf>,
        /// Planned future source; currently returns a safe not-yet-implemented error
        #[arg(long, value_name = "OWNER/REPO")]
        from_github: Option<String>,
        /// Planned future source; currently returns a safe not-yet-implemented error
        #[arg(long, value_name = "URL")]
        from_url: Option<String>,
        /// Compose service name to import. Omit to import all image-backed services.
        #[arg(long, value_name = "COMPOSE_SERVICE")]
        service: Option<String>,
        /// Rename imported services as old=new. Repeat for multiple services.
        #[arg(long, value_name = "OLD=NEW")]
        rename: Vec<String>,
        /// Path to stacker.yml (default: ./stacker.yml)
        #[arg(long, value_name = "FILE")]
        file: Option<String>,
        /// Review only; do not write stacker.yml
        #[arg(long)]
        review: bool,
        /// Skip confirmation prompt and write after review
        #[arg(long, short = 'y')]
        yes: bool,
        /// Output structured JSON with secret-like environment values redacted
        #[arg(long)]
        json: bool,
    },
    /// Deploy/update a configured service through the remote app deploy path
    Deploy {
        /// Service name from stacker.yml to deploy
        name: String,
        /// Force recreate the remote container
        #[arg(long)]
        force: bool,
        /// Container runtime: "runc" (default) or "kata"
        #[arg(long, default_value = "runc")]
        runtime: String,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash
        #[arg(long)]
        deployment: Option<String>,
        /// Deploy environment/profile, e.g. local, dev, prod
        #[arg(
            long = "env",
            visible_alias = "environment",
            value_name = "ENVIRONMENT"
        )]
        environment: Option<String>,
        /// Print a read-only app deploy plan instead of applying changes
        #[arg(long)]
        plan: bool,
        /// Revalidate and apply a previously generated app deploy plan fingerprint
        #[arg(long, value_name = "FINGERPRINT", conflicts_with = "plan")]
        apply_plan: Option<String>,
    },
    /// Remove a service from stacker.yml
    Remove {
        /// Service name to remove
        name: String,
        /// Path to stacker.yml (default: ./stacker.yml)
        #[arg(long, value_name = "FILE")]
        file: Option<String>,
    },
    /// List available service templates
    List {
        /// Also query the marketplace API for online templates
        #[arg(long)]
        online: bool,
    },
}

#[derive(Debug, Subcommand)]
enum DeploymentCommands {
    /// Show canonical deployment state
    #[command(visible_alias = "status")]
    State {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Override deployment hash instead of using stacker.yml
        #[arg(long)]
        deployment: Option<String>,
        /// Use the deployment hash from stacker.yml instead of the latest
        #[arg(long)]
        pinned: bool,
    },
    /// Show structured deployment events
    Events {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Override deployment hash instead of using stacker.yml
        #[arg(long)]
        deployment: Option<String>,
        /// Use the deployment hash from stacker.yml instead of the latest
        #[arg(long)]
        pinned: bool,
    },
    /// Preview or apply a deployment rollback
    Rollback {
        /// Roll back to `previous` or a specific marketplace template version
        #[arg(long, value_name = "TARGET")]
        to: String,
        /// Print a read-only rollback plan instead of applying it
        #[arg(long, conflicts_with = "apply_plan")]
        plan: bool,
        /// Revalidate and apply a previously generated rollback plan fingerprint
        #[arg(long, value_name = "FINGERPRINT", conflicts_with = "plan")]
        apply_plan: Option<String>,
        /// Override deployment hash instead of using stacker.yml
        #[arg(long)]
        deployment: Option<String>,
        /// Confirm rollback apply
        #[arg(long, short = 'y')]
        confirm: bool,
    },
    /// Pin the deployment this directory works with (writes deploy.deployment_hash)
    Use {
        /// Deployment hash to pin (e.g. deployment_1545)
        #[arg(required_unless_present = "clear", conflicts_with = "clear")]
        hash: Option<String>,
        /// Remove the pin instead
        #[arg(long)]
        clear: bool,
        /// Path to stacker.yml (default: ./stacker.yml)
        #[arg(long, value_name = "FILE")]
        file: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum ExplainCommands {
    /// Explain env provenance for an app or service
    Env {
        /// App code or service name
        app: String,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },
    /// Explain compose/env topology for the current target
    Topology {
        /// Deployment hash to explain instead of the resolved one
        #[arg(long)]
        deployment: Option<String>,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigCommands {
    /// Validate stacker.yml syntax and semantics
    Validate {
        #[arg(long, value_name = "FILE")]
        file: Option<String>,
        /// Deploy target to validate against (local, cloud, server). Skips
        /// env-var resolution for the inactive deploy.server/deploy.cloud
        /// section in dual-target configs. Defaults to deploy.target in
        /// the file when omitted.
        #[arg(long)]
        target: Option<String>,
        /// Also run the preview-only checks (W005–W009): things that work on
        /// this machine but fail when a preview builds and runs the config on
        /// a clean one — unfilled ${VAR} references, external networks, host
        /// paths and host ports, a fixed app.image tag, an app that serves no
        /// HTTP. Without this flag none of those checks run.
        #[arg(long)]
        preview: bool,
    },
    /// Show resolved configuration
    Show {
        #[arg(long, value_name = "FILE")]
        file: Option<String>,
        /// Show paths, hash/version metadata, and contributing layers without values
        #[arg(long)]
        resolved: bool,
    },
    /// Print a full commented `stacker.yml` reference example
    Example,
    /// Print the JSON Schema for stacker.yml (editor validation / SchemaStore)
    Schema,
    /// Interactively fix missing required config fields
    Fix {
        #[arg(long, value_name = "FILE")]
        file: Option<String>,
        /// Enable interactive prompts (default: true)
        #[arg(long, default_value_t = true)]
        interactive: bool,
    },
    /// Persist deployment lock into stacker.yml (writes deploy.server from last deploy)
    Lock {
        #[arg(long, value_name = "FILE")]
        file: Option<String>,
    },
    /// Remove deploy.server section from stacker.yml (allows fresh cloud provision)
    Unlock {
        #[arg(long, value_name = "FILE")]
        file: Option<String>,
    },
    /// Guided setup helpers
    Setup {
        #[command(subcommand)]
        command: ConfigSetupCommands,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigSetupCommands {
    /// Register a server (intranet or remote) as the deploy target
    Server {
        #[arg(long, value_name = "FILE")]
        file: Option<String>,
        /// Server IP address or hostname (e.g. 192.168.100.245)
        #[arg(long, value_name = "IP")]
        ip: Option<String>,
        /// SSH user (default: root)
        #[arg(long, value_name = "USER")]
        user: Option<String>,
        /// SSH port (default: 22)
        #[arg(long, value_name = "PORT")]
        port: Option<u16>,
        /// Path to SSH private key
        #[arg(long, value_name = "PATH")]
        key: Option<String>,
    },
    /// Configure cloud deployment defaults in stacker.yml
    Cloud {
        #[arg(long, value_name = "FILE")]
        file: Option<String>,
    },
    /// Configure AI defaults in stacker.yml
    Ai {
        #[arg(long, value_name = "FILE")]
        file: Option<String>,
        /// AI provider: openai, anthropic, ollama, custom
        #[arg(long, value_name = "PROVIDER")]
        provider: Option<String>,
        /// AI endpoint, e.g. http://localhost:11434 for Ollama
        #[arg(long, value_name = "URL")]
        endpoint: Option<String>,
        /// AI model name, e.g. llama3.1
        #[arg(long, value_name = "MODEL")]
        model: Option<String>,
        /// AI request timeout in seconds
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<u64>,
        /// AI task name. Repeat or use comma-separated values.
        #[arg(long = "task", value_name = "TASK")]
        tasks: Vec<String>,
    },
    /// Advanced/debug: generate remote orchestrator payload and wire stacker.yml
    RemotePayload {
        #[arg(long, value_name = "FILE")]
        file: Option<String>,
        #[arg(long, value_name = "OUT")]
        out: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum SecretsCommands {
    /// Set or update a local .env secret or remote Vault-backed secret
    #[command(after_help = "Examples:\n\
  Local .env secret:\n\
    stacker secrets set DB_PASSWORD=supersecret\n\
\n\
  Remote deployable service/app target secret (project.identity from stacker.yml):\n\
    stacker secrets set S3_SECRET_KEY --service uploader --body supersecret\n\
\n\
  Use the target code listed by `stacker secrets apps` for --service.\n\
\n\
  Remote server secret from stdin:\n\
    cat token.txt | stacker secrets set NPM_TOKEN --scope server --server-id 42\n\
\n\
  Status Panel Nginx Proxy Manager credentials from a JSON file:\n\
    stacker secrets set npm_credentials --scope server --server-id 42 --body-file ./npm_credentials.json")]
    Set {
        /// Local mode: KEY=VALUE. Remote mode: secret name.
        input: String,
        /// Path to .env file (default: from stacker.yml env_file, or .env)
        #[arg(
            long,
            value_name = "FILE",
            conflicts_with_all = ["scope", "project", "service", "server_id", "body", "body_file"]
        )]
        file: Option<String>,
        /// Remote secret scope
        #[arg(long, value_enum)]
        scope: Option<RemoteSecretScope>,
        /// Project name or ID for service-scoped secrets (defaults to project.identity in stacker.yml)
        #[arg(long, value_name = "PROJECT")]
        project: Option<String>,
        /// Deployable service/app target code listed by `stacker secrets apps`
        #[arg(long, value_name = "TARGET_CODE")]
        service: Option<String>,
        /// Server ID for server-scoped secrets
        #[arg(long, value_name = "SERVER_ID")]
        server_id: Option<i32>,
        /// Inline secret value for remote mode
        #[arg(long, value_name = "VALUE", conflicts_with = "body_file")]
        body: Option<String>,
        /// Read the secret value from a file in remote mode
        #[arg(long = "body-file", value_name = "FILE", conflicts_with = "body")]
        body_file: Option<String>,
    },
    /// Get a local .env secret or remote secret metadata
    #[command(after_help = "Examples:\n\
  Local value (masked by default):\n\
    stacker secrets get DB_PASSWORD\n\
\n\
  Local plaintext value:\n\
    stacker secrets get DB_PASSWORD --show\n\
\n\
   Remote metadata only:\n\
    stacker secrets get S3_SECRET_KEY --service uploader --json\n\
\n\
Remote get is metadata-only in v1 and does not reveal plaintext values.")]
    Get {
        /// Key name to retrieve
        key: String,
        /// Path to .env file
        #[arg(
            long,
            value_name = "FILE",
            conflicts_with_all = ["scope", "project", "service", "server_id", "json"]
        )]
        file: Option<String>,
        /// Show the actual value instead of masking it
        #[arg(long, conflicts_with_all = ["scope", "project", "service", "server_id", "json"])]
        show: bool,
        /// Remote secret scope
        #[arg(long, value_enum)]
        scope: Option<RemoteSecretScope>,
        /// Project name or ID for service-scoped secrets (defaults to project.identity in stacker.yml)
        #[arg(long, value_name = "PROJECT")]
        project: Option<String>,
        /// Deployable service/app target code listed by `stacker secrets apps`
        #[arg(long, value_name = "TARGET_CODE")]
        service: Option<String>,
        /// Server ID for server-scoped secrets
        #[arg(long, value_name = "SERVER_ID")]
        server_id: Option<i32>,
        /// Output metadata as JSON in remote mode
        #[arg(long)]
        json: bool,
    },
    /// List local .env secrets or remote secret metadata
    #[command(after_help = "Examples:\n\
  Local list:\n\
    stacker secrets list\n\
\n\
  Remote service secrets:\n\
    stacker secrets list --service uploader\n\
\n\
  Remote server secrets as JSON:\n\
    stacker secrets list --scope server --server-id 42 --json\n\
\n\
 Remote list returns metadata only in v1.")]
    List {
        /// Path to .env file
        #[arg(
            long,
            value_name = "FILE",
            conflicts_with_all = ["scope", "project", "service", "server_id", "json"]
        )]
        file: Option<String>,
        /// Show actual values (default: mask with ***)
        #[arg(long, conflicts_with_all = ["scope", "project", "service", "server_id", "json"])]
        show: bool,
        /// Remote secret scope
        #[arg(long, value_enum)]
        scope: Option<RemoteSecretScope>,
        /// Project name or ID for service-scoped secrets (defaults to project.identity in stacker.yml)
        #[arg(long, value_name = "PROJECT")]
        project: Option<String>,
        /// Deployable service/app target code listed by `stacker secrets apps`
        #[arg(long, value_name = "TARGET_CODE")]
        service: Option<String>,
        /// Server ID for server-scoped secrets
        #[arg(long, value_name = "SERVER_ID")]
        server_id: Option<i32>,
        /// Output metadata as JSON in remote mode
        #[arg(long)]
        json: bool,
    },
    /// List valid remote deployable service/app target codes (`stacker secrets apps`)
    #[command(
        visible_alias = "services",
        after_help = "Examples:\n\
     List remote target codes using project.identity from stacker.yml:\n\
     stacker secrets apps\n\
   \n\
   Register one local stacker.yml service as a remote target:\n\
     stacker secrets apps register upload\n\
   \n\
   Sync all local stacker.yml services as remote targets:\n\
     stacker secrets apps sync\n\
   \n\
   List remote target codes for a project:\n\
     stacker secrets apps --project blog\n\
  \n\
  Output app metadata as JSON:\n\
    stacker secrets apps --json"
    )]
    Apps {
        #[command(subcommand)]
        command: Option<SecretsAppsCommands>,
        /// Project name or ID (defaults to project.identity in stacker.yml)
        #[arg(long, value_name = "PROJECT")]
        project: Option<String>,
        /// Output app metadata as JSON
        #[arg(long)]
        json: bool,
    },
    /// Push stored remote secrets for a service/app target into runtime env
    #[command(
        visible_aliases = ["deploy", "apply"],
        after_help = "Examples:\n\
  Push stored remote secrets into the runtime env for a target:\n\
    stacker secrets push --service device-api\n\
\n\
  Overwrite a drifted remote runtime .env if needed:\n\
    stacker secrets push --service device-api --force\n\
\n\
Aliases:\n\
  stacker secrets deploy --service device-api\n\
  stacker secrets apply --service device-api\n\
\n\
This does not create or change secret values. Use `stacker secrets set` first."
    )]
    Push {
        /// Deployable service/app target code listed by `stacker secrets apps`
        #[arg(long, value_name = "TARGET_CODE")]
        service: String,
        /// Project name or ID (defaults to project.identity in stacker.yml)
        #[arg(long, value_name = "PROJECT")]
        project: Option<String>,
        /// Overwrite a drifted remote runtime .env and recreate the container
        #[arg(long)]
        force: bool,
        /// Output command result as JSON
        #[arg(long)]
        json: bool,
        /// Deployment hash
        #[arg(long)]
        deployment: Option<String>,
        /// Deploy environment/profile, e.g. local, dev, prod
        #[arg(
            long = "env",
            visible_alias = "environment",
            value_name = "ENVIRONMENT"
        )]
        environment: Option<String>,
    },
    /// Delete a local .env secret or a remote Vault-backed secret
    #[command(after_help = "Examples:\n\
  Local delete:\n\
    stacker secrets delete DB_PASSWORD\n\
\n\
   Remote service secret delete:\n\
    stacker secrets delete S3_SECRET_KEY --service uploader\n\
\n\
  Remote server secret delete:\n\
    stacker secrets delete NPM_TOKEN --scope server --server-id 42")]
    Delete {
        /// Key name to delete
        key: String,
        /// Path to .env file
        #[arg(
            long,
            value_name = "FILE",
            conflicts_with_all = ["scope", "project", "service", "server_id"]
        )]
        file: Option<String>,
        /// Remote secret scope
        #[arg(long, value_enum)]
        scope: Option<RemoteSecretScope>,
        /// Project name or ID for service-scoped secrets (defaults to project.identity in stacker.yml)
        #[arg(long, value_name = "PROJECT")]
        project: Option<String>,
        /// Deployable service/app target code listed by `stacker secrets apps`
        #[arg(long, value_name = "TARGET_CODE")]
        service: Option<String>,
        /// Server ID for server-scoped secrets
        #[arg(long, value_name = "SERVER_ID")]
        server_id: Option<i32>,
    },
    /// Validate all ${VAR} references in stacker.yml are set in .env or environment
    Validate {
        /// Path to stacker.yml (default: ./stacker.yml)
        #[arg(long, value_name = "FILE")]
        file: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum SecretsAppsCommands {
    /// Register one local stacker.yml service as a remote secret target
    Register {
        /// Local service name from stacker.yml
        service: String,
        /// Project name or ID (defaults to project.identity in stacker.yml)
        #[arg(long, value_name = "PROJECT")]
        project: Option<String>,
        /// Output registered app metadata as JSON
        #[arg(long)]
        json: bool,
    },
    /// Register/update all local stacker.yml services as remote secret targets
    Sync {
        /// Project name or ID (defaults to project.identity in stacker.yml)
        #[arg(long, value_name = "PROJECT")]
        project: Option<String>,
        /// Output registered app metadata as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum CiCommands {
    /// Export a CI/CD pipeline configuration file
    Export {
        /// Platform: github, gitlab, bitbucket, jenkins
        #[arg(long)]
        platform: String,
        /// Path to stacker.yml (default: ./stacker.yml)
        #[arg(long, value_name = "FILE")]
        file: Option<String>,
    },
    /// Validate that the CI/CD pipeline is in sync with stacker.yml
    Validate {
        /// Platform: github, gitlab, bitbucket, jenkins
        #[arg(long)]
        platform: String,
    },
}

#[derive(Debug, Subcommand)]
enum PipeCommands {
    /// Discover local containers or probe a remote app
    Scan {
        /// Legacy selector: container filter in local mode, app code in remote mode
        #[arg(value_name = "APP_OR_FILTER", hide = true)]
        legacy_selector: Option<String>,
        /// Explicit remote app selector
        #[arg(long, conflicts_with = "containers")]
        app: Option<String>,
        /// Explicit local container discovery; optional filter when provided
        #[arg(long, value_name = "FILTER", num_args = 0..=1, default_missing_value = "*", conflicts_with = "app")]
        containers: Option<String>,
        /// Narrow the remote app scan to a specific container
        #[arg(long, requires = "app")]
        container: Option<String>,
        /// Protocols to probe (default: openapi,html_forms,rest)
        #[arg(long, value_delimiter = ',')]
        protocols: Vec<String>,
        /// Capture sample responses from discovered endpoints
        #[arg(long)]
        capture_samples: bool,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash (auto-detected from lock/config)
        #[arg(long)]
        deployment: Option<String>,
    },
    /// Create a pipe between two apps (interactive)
    Create {
        /// Source app code
        source: String,
        /// Target app code
        target: String,
        /// Skip all auto-matching, manual selection only
        #[arg(long)]
        manual: bool,
        /// Force AI-powered field matching (requires ai: config in stacker.yml)
        #[arg(long, conflicts_with = "no_ai")]
        ai: bool,
        /// Force deterministic field matching (disable AI even if configured)
        #[arg(long, conflicts_with = "ai")]
        no_ai: bool,
        /// Use ML-based field matching (n-gram cosine similarity)
        #[arg(long, conflicts_with_all = ["ai", "no_ai"])]
        ml: bool,
        /// Manual source endpoint "METHOD /path" (e.g. "GET /items"); bypasses
        /// endpoint discovery. Requires --target-endpoint.
        #[arg(long, requires = "target_endpoint")]
        source_endpoint: Option<String>,
        /// Manual target endpoint "METHOD /path" (e.g. "POST /pipetest");
        /// bypasses endpoint discovery. Requires --source-endpoint.
        #[arg(long, requires = "source_endpoint")]
        target_endpoint: Option<String>,
        /// Comma-separated source field names (manual mode)
        #[arg(long, value_delimiter = ',')]
        source_fields: Vec<String>,
        /// Comma-separated target field names (manual mode)
        #[arg(long, value_delimiter = ',')]
        target_fields: Vec<String>,
        /// Pipe name (skips the interactive name prompt)
        #[arg(long)]
        name: Option<String>,
        /// Max delivery retries before the pipe is marked failed (default 3)
        #[arg(long)]
        retry: Option<u32>,
        /// Base backoff between retries, milliseconds (default 1000)
        #[arg(long)]
        retry_backoff_ms: Option<u64>,
        /// Max backoff cap between retries, milliseconds (default 30000)
        #[arg(long)]
        retry_backoff_max_ms: Option<u64>,
        /// Run another pipe (by name) when delivery fails after retries
        #[arg(long)]
        on_failure: Option<String>,
        /// Run another pipe (by name) after a successful delivery
        #[arg(long)]
        on_success: Option<String>,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash
        #[arg(long)]
        deployment: Option<String>,
    },
    /// Compare declaratively-defined pipes (`pipes:` in stacker.yml) against
    /// what's deployed. Read-only; run `pipe apply` to reconcile.
    Diff {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash
        #[arg(long)]
        deployment: Option<String>,
    },
    /// Reconcile the declared `pipes:` into the deployment (creates missing pipes).
    Apply {
        /// Signal intent to remove deployed pipes not in stacker.yml
        #[arg(long)]
        prune: bool,
        /// Show what would change without creating anything
        #[arg(long)]
        dry_run: bool,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash
        #[arg(long)]
        deployment: Option<String>,
    },
    /// List active pipes for a deployment
    List {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash
        #[arg(long)]
        deployment: Option<String>,
    },
    /// Activate a pipe instance (start listening for triggers)
    Activate {
        /// Pipe instance ID (UUID)
        pipe_id: String,
        /// Trigger type: webhook, poll, or manual
        #[arg(long, default_value = "webhook")]
        trigger: String,
        /// Poll interval in seconds (only for --trigger=poll)
        #[arg(long, default_value = "300")]
        poll_interval: u32,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash
        #[arg(long)]
        deployment: Option<String>,
    },
    /// Deactivate a pipe instance (stop listening)
    Deactivate {
        /// Pipe instance ID (UUID)
        pipe_id: String,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash
        #[arg(long)]
        deployment: Option<String>,
    },
    /// Trigger a pipe instance manually (one-shot execution)
    Trigger {
        /// Pipe instance ID (UUID)
        pipe_id: String,
        /// Optional JSON input data to feed into the pipe
        #[arg(long)]
        data: Option<String>,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash
        #[arg(long)]
        deployment: Option<String>,
    },
    /// Show execution history for a pipe instance
    History {
        /// Pipe instance ID (UUID)
        instance_id: String,
        /// Maximum number of executions to show
        #[arg(long, default_value = "20")]
        limit: i64,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash
        #[arg(long)]
        deployment: Option<String>,
    },
    /// Replay a previous pipe execution using its original input data
    Replay {
        /// Execution ID (UUID) to replay
        execution_id: String,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash
        #[arg(long)]
        deployment: Option<String>,
    },
    /// Deploy (promote) a local pipe instance to a remote deployment
    Deploy {
        /// Local pipe instance ID (UUID) to promote
        instance_id: String,
        /// Target deployment hash to deploy into
        #[arg(long)]
        deployment: String,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },
}

/// Arguments shared by `agent deploy`, `agent add` and `agent update`
/// (BUGS.md #58: the three verbs take the same knobs).
#[derive(Debug, clap::Args)]
pub struct DeployAppArgs {
    /// App code to deploy
    pub app: String,
    /// Docker image to use (overrides compose config)
    #[arg(long)]
    pub image: Option<String>,
    /// Force recreate the container
    #[arg(long)]
    pub force: bool,
    /// Container runtime: "runc" (default) or "kata"
    #[arg(long, default_value = "runc")]
    pub runtime: String,
    /// Output in JSON format
    #[arg(long)]
    pub json: bool,
    /// Deployment hash
    #[arg(long)]
    pub deployment: Option<String>,
    /// Deploy environment/profile, e.g. local, dev, prod
    #[arg(
        long = "env",
        visible_alias = "environment",
        value_name = "ENVIRONMENT"
    )]
    pub environment: Option<String>,
    /// Print a read-only app deploy plan instead of applying changes
    #[arg(long)]
    pub plan: bool,
    /// Revalidate and apply a previously generated app deploy plan fingerprint
    #[arg(long, value_name = "FINGERPRINT", conflicts_with = "plan")]
    pub apply_plan: Option<String>,
}

fn build_deploy_app_command(
    args: DeployAppArgs,
) -> stacker::console::commands::cli::agent::AgentDeployAppCommand {
    let DeployAppArgs {
        app,
        image,
        force,
        runtime,
        json,
        deployment,
        environment,
        plan,
        apply_plan,
    } = args;
    stacker::console::commands::cli::agent::AgentDeployAppCommand::new(
        app,
        image,
        force,
        runtime,
        json,
        deployment,
        environment,
    )
    .with_plan(plan)
    .with_apply_plan(apply_plan)
}

#[derive(Debug, Subcommand)]
enum AgentCommands {
    /// Check container health on the remote deployment
    Health {
        /// App code to check (default: all containers)
        #[arg(long)]
        app: Option<String>,
        /// Include system containers (status_panel, compose-agent)
        #[arg(long)]
        system: bool,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash (auto-detected from lock/config)
        #[arg(long)]
        deployment: Option<String>,
    },
    /// Fetch container logs from the remote deployment
    Logs {
        /// App code to fetch logs for (default: statuspanel + statuspanel_agent)
        app: Option<String>,
        /// Maximum number of log lines
        #[arg(
            long,
            visible_alias = "lines",
            visible_alias = "tail",
            default_value_t = 400
        )]
        limit: i32,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash
        #[arg(long)]
        deployment: Option<String>,
    },
    /// Reissue the agent's bearer token (recovery for an agent that cannot authenticate)
    #[command(name = "rotate-token")]
    RotateToken {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash (auto-detected from lock/config)
        #[arg(long)]
        deployment: Option<String>,
    },
    /// Restart a container on the remote deployment
    Restart {
        /// App code to restart
        app: String,
        /// Force restart (stop + start instead of graceful restart)
        #[arg(long)]
        force: bool,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash
        #[arg(long)]
        deployment: Option<String>,
    },
    /// Deploy/update an app container on the remote deployment
    #[command(name = "deploy", alias = "deploy-app")]
    DeployApp {
        #[command(flatten)]
        args: DeployAppArgs,
        /// Add an app this deployment does not have yet, instead of updating one
        #[arg(long = "new-app")]
        new_app: bool,
    },
    /// Add an app this deployment does not have yet (fails if it exists)
    #[command(name = "add")]
    Add {
        #[command(flatten)]
        args: DeployAppArgs,
    },
    /// Update an app of this deployment (fails if it does not exist)
    #[command(name = "update")]
    Update {
        #[command(flatten)]
        args: DeployAppArgs,
    },
    /// Remove an app container from the remote deployment
    #[command(name = "remove-app")]
    RemoveApp {
        /// App code to remove
        app: String,
        /// Also remove volumes
        #[arg(long)]
        volumes: bool,
        /// Also remove the image
        #[arg(long)]
        remove_image: bool,
        /// Skip the active-connections pre-flight check
        #[arg(long)]
        force: bool,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash
        #[arg(long)]
        deployment: Option<String>,
    },
    /// Configure iptables firewall rules on the remote deployment
    #[command(name = "configure-firewall")]
    ConfigureFirewall {
        /// Action: add, remove, list, flush
        #[arg(long, default_value = "add")]
        action: String,
        /// List current firewall rules (shortcut for --action list)
        #[arg(long)]
        list: bool,
        /// App code for context/logging
        #[arg(long)]
        app: Option<String>,
        /// Public ports (open to all), comma-separated: "80/tcp,443/tcp,53/udp"
        #[arg(long, value_delimiter = ',')]
        public_ports: Vec<String>,
        /// Private ports (restricted), format: "port/proto:source", comma-separated: "5432/tcp:10.0.0.0/8"
        #[arg(long, value_delimiter = ',')]
        private_ports: Vec<String>,
        /// Persist rules across reboots
        #[arg(long, default_value_t = true)]
        persist: bool,
        /// Skip the active-connections pre-flight check
        #[arg(long)]
        force: bool,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash
        #[arg(long)]
        deployment: Option<String>,
    },
    /// Configure reverse proxy for an app
    #[command(name = "configure-proxy")]
    ConfigureProxy {
        /// App code
        app: String,
        /// Domain name
        #[arg(long)]
        domain: String,
        /// Port to forward to
        #[arg(long)]
        port: u16,
        /// Enable SSL/Let's Encrypt certificate issuance (default: off; use --ssl to enable)
        #[arg(long, default_value_t = false)]
        ssl: bool,
        /// Disable SSL/Let's Encrypt (no-op; SSL is off by default)
        #[arg(long = "no-ssl")]
        no_ssl: bool,
        /// Action: create, update, delete
        #[arg(long, default_value = "create")]
        action: String,
        /// Skip the active-connections pre-flight check
        #[arg(long)]
        force: bool,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash
        #[arg(long)]
        deployment: Option<String>,
    },
    /// List deployment resources from the agent
    #[command(name = "list")]
    List {
        #[command(subcommand)]
        command: AgentListCommands,
    },
    /// List apps deployed for the target deployment (alias for `stacker agent list apps`)
    Apps {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash
        #[arg(long)]
        deployment: Option<String>,
    },
    /// List containers running on the target server (alias for `stacker agent list containers`)
    Containers {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash
        #[arg(long)]
        deployment: Option<String>,
    },
    /// Show agent and container status for the deployment
    Status {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash
        #[arg(long)]
        deployment: Option<String>,
    },
    /// Show command history for the deployment
    History {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash
        #[arg(long)]
        deployment: Option<String>,
    },
    /// Send a raw command to the agent (advanced)
    Exec {
        /// Command type (e.g. health, logs, restart, deploy_app, etc.)
        command_type: String,
        /// JSON parameters
        #[arg(long)]
        params: Option<String>,
        /// Timeout in seconds
        #[arg(long)]
        timeout: Option<u64>,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash
        #[arg(long)]
        deployment: Option<String>,
    },
    /// Install the Status Panel agent on an existing deployed server
    Install {
        /// Path to stacker.yml (default: ./stacker.yml)
        #[arg(long, value_name = "FILE")]
        file: Option<String>,
        /// Persist monitoring.status_panel=true back to the local stacker.yml
        #[arg(long)]
        persist_config: bool,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Install via local SSH instead of the Stacker cloud install service.
        /// Detected automatically when deploy.server.host is a private/intranet IP.
        #[arg(long)]
        local: bool,
        /// Install through a deploy, creating a new deployment. By default an
        /// install re-registers the agent on the project's existing deployment
        /// (the hash does not change); this forces the deploy path anyway.
        #[arg(long)]
        new_deployment: bool,
    },
}

#[derive(Debug, Subcommand)]
enum AgentListCommands {
    /// List apps deployed for the target deployment
    Apps {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash
        #[arg(long)]
        deployment: Option<String>,
    },
    /// List containers running on the target server
    Containers {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Deployment hash
        #[arg(long)]
        deployment: Option<String>,
    },
}

/// Arguments for `stacker ai`.
/// Using a separate struct lets `subcommand_required = false` work so
/// bare `stacker ai` launches the interactive chat mode.
#[derive(Debug, Args)]
#[command(subcommand_required = false, arg_required_else_help = false)]
struct AiArgs {
    #[command(subcommand)]
    command: Option<AiCommands>,
    /// Write mode: AI may create/edit `stacker.yml` and files under `.stacker/`.
    /// Requires a tool-capable model (Ollama: llama3.1/qwen2.5-coder, OpenAI: any).
    #[arg(long)]
    write: bool,
    /// Activate a built-in AI scenario such as `website-deploy`.
    #[arg(long, global = true)]
    scenario: Option<String>,
    /// Select the active scenario step such as `init-validate` or `cloud-deploy`.
    #[arg(long, global = true)]
    step: Option<String>,
}

#[derive(Debug, Subcommand)]
enum AiCommands {
    /// Ask the AI a question about your stack
    Ask {
        /// The question to ask
        question: String,
        /// Path to a file to include as context
        #[arg(long)]
        context: Option<String>,
        /// Interactively configure AI in stacker.yml before asking
        #[arg(long)]
        configure: bool,
        /// Write mode: AI may create/edit `stacker.yml` and files under `.stacker/`
        #[arg(long)]
        write: bool,
    },
}

#[derive(Debug, Subcommand)]
enum ProxyCommands {
    /// Add a reverse-proxy entry for a domain
    Add {
        /// Domain name (e.g. example.com)
        domain: String,
        /// Upstream service address (e.g. http://app:8080)
        #[arg(long)]
        upstream: Option<String>,
        /// SSL mode: auto, manual, off
        #[arg(long)]
        ssl: Option<String>,
        /// Proxy type to record in stacker.yml (default: nginx-proxy-manager
        /// on remote deployments, the configured type or nginx locally)
        #[arg(
            long = "type",
            value_name = "TYPE",
            value_parser = ["nginx-proxy-manager", "npm", "caddy", "traefik"]
        )]
        proxy_type: Option<String>,
    },
    /// Detect existing reverse-proxy containers
    Detect {
        /// Output as JSON
        #[arg(long)]
        json: bool,
        /// Target a specific deployment by hash
        #[arg(long)]
        deployment: Option<String>,
    },
}

fn inferred_remote_secret_scope(
    scope: Option<RemoteSecretScope>,
    service: &Option<String>,
    server_id: Option<i32>,
) -> Option<RemoteSecretScope> {
    scope.or_else(|| {
        if service.is_some() {
            Some(RemoteSecretScope::Service)
        } else if server_id.is_some() {
            Some(RemoteSecretScope::Server)
        } else {
            None
        }
    })
}

fn should_use_remote_secret_set(
    scope: Option<RemoteSecretScope>,
    project: &Option<String>,
    service: &Option<String>,
    server_id: Option<i32>,
    body: &Option<String>,
    body_file: &Option<String>,
) -> bool {
    scope.is_some()
        || project.is_some()
        || service.is_some()
        || server_id.is_some()
        || body.is_some()
        || body_file.is_some()
}

fn should_use_remote_secret_metadata(
    scope: Option<RemoteSecretScope>,
    project: &Option<String>,
    service: &Option<String>,
    server_id: Option<i32>,
    json: bool,
) -> bool {
    scope.is_some() || project.is_some() || service.is_some() || server_id.is_some() || json
}

fn active_environment_path(project_dir: &std::path::Path) -> std::path::PathBuf {
    project_dir.join(".stacker").join("active-env")
}

fn read_active_environment(
    project_dir: &std::path::Path,
) -> Result<Option<String>, Box<dyn std::error::Error>> {
    let path = active_environment_path(project_dir);
    if !path.exists() {
        return Ok(None);
    }

    let value = std::fs::read_to_string(path)?;
    let value = value.trim().to_string();
    if value.is_empty() {
        Ok(None)
    } else {
        Ok(Some(value))
    }
}

fn write_active_environment(
    project_dir: &std::path::Path,
    environment: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let stacker_dir = project_dir.join(".stacker");
    std::fs::create_dir_all(&stacker_dir)?;
    std::fs::write(
        active_environment_path(project_dir),
        format!("{environment}\n"),
    )?;
    Ok(())
}

fn validate_environment_name(
    project_dir: &std::path::Path,
    environment: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    if environment.trim().is_empty() {
        return Err("Environment name cannot be empty".into());
    }

    let config_path = project_dir.join("stacker.yml");
    if !config_path.exists() {
        return Ok(());
    }

    let config = stacker::cli::config_parser::StackerConfig::from_file(&config_path)?;
    if !config.environments.is_empty() && !config.environments.contains_key(environment) {
        let available = config
            .environments
            .keys()
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "Unknown environment '{environment}'. Available environments: {available}"
        )
        .into());
    }

    Ok(())
}

fn resolved_config_environment(
    project_dir: &std::path::Path,
) -> Result<Option<String>, Box<dyn std::error::Error>> {
    let config_path = project_dir.join("stacker.yml");
    if !config_path.exists() {
        return Ok(None);
    }

    let active_target =
        stacker::cli::deployment_lock::DeploymentLock::read_active_target(project_dir)?;
    let config = stacker::cli::config_parser::StackerConfig::from_file(&config_path)?
        .with_resolved_deploy_target(active_target.as_deref())?;

    Ok(config.selected_environment(None))
}

/// `println!`/`print!` panic on write failure, including EPIPE when a
/// downstream reader (e.g. `stacker agent logs | head`, or a command that
/// errors out early like `stacker ai ask`) closes stdout before we're done
/// writing. Unix tools conventionally exit quietly when that happens rather
/// than dumping a panic backtrace, so swallow just that failure mode here.
fn install_broken_pipe_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let is_broken_pipe = info
            .payload()
            .downcast_ref::<String>()
            .map(|s| s.contains("Broken pipe"))
            .or_else(|| {
                info.payload()
                    .downcast_ref::<&str>()
                    .map(|s| s.contains("Broken pipe"))
            })
            .unwrap_or(false);
        if is_broken_pipe {
            std::process::exit(0);
        }
        default_hook(info);
    }));
}

/// Thin wrapper around `run()` so a closed downstream pipe (e.g.
/// `stacker <cmd> | head`, or a piped command that exits early) is treated
/// as a normal, quiet exit rather than an error — matching how `?`-propagated
/// `io::Error`s would otherwise surface as a raw `Error: Os { code: 32, .. }`
/// Debug dump from the default `Result`-returning `main` termination path.
fn main() -> std::process::ExitCode {
    install_broken_pipe_panic_hook();
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            let is_broken_pipe = err
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::BrokenPipe);
            if is_broken_pipe {
                return std::process::ExitCode::SUCCESS;
            }
            eprintln!("Error: {:?}", err);
            std::process::ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            use clap::error::ErrorKind;
            match err.kind() {
                ErrorKind::DisplayHelp => {
                    print_banner();
                    err.print()?;
                    return Ok(());
                }
                ErrorKind::DisplayVersion => {
                    println!("{}", stacker::version::display_version());
                    return Ok(());
                }
                _ => {
                    err.print()?;
                    std::process::exit(2);
                }
            }
        }
    };

    let Some(subcommand) = cli.command else {
        print_banner();
        let mut cmd = Cli::command();
        cmd.print_long_help()?;
        println!();
        return Ok(());
    };

    // Shell completions need access to the CLI Command object directly.
    if let StackerCommands::Completion { shell } = subcommand {
        let mut cmd = Cli::command();
        clap_complete::generate(shell, &mut cmd, "stacker", &mut std::io::stdout());
        eprintln!();
        eprintln!("# Reload your shell or run:  source ~/.zshrc  (for zsh)");
        return Ok(());
    }

    // Target switching is filesystem-only, no API needed.
    if let StackerCommands::Target { target } = subcommand {
        use stacker::cli::deployment_lock::DeploymentLock;
        let project_dir = std::env::current_dir()?;

        match target {
            Some(t) => {
                DeploymentLock::switch_target(&project_dir, &t)?;
                eprintln!("✓ Active target switched to: {}", t);
            }
            None => match DeploymentLock::read_active_target(&project_dir)? {
                Some(t) => println!("{}", t),
                None => {
                    eprintln!("No active target set. Use: stacker target <local|cloud|server>");
                }
            },
        }
        return Ok(());
    }

    if let StackerCommands::Env { environment } = subcommand {
        let project_dir = std::env::current_dir()?;
        match environment {
            Some(environment) => {
                validate_environment_name(&project_dir, &environment)?;
                write_active_environment(&project_dir, &environment)?;
                eprintln!("✓ Active environment switched to: {}", environment);
            }
            None => {
                let active = read_active_environment(&project_dir)?;
                let configured = resolved_config_environment(&project_dir)?;
                match (active, configured) {
                    (Some(active), Some(configured)) => {
                        println!("{}", active);
                        if active != configured {
                            eprintln!("Configured default environment: {}", configured);
                        }
                    }
                    (Some(active), None) => println!("{}", active),
                    (None, Some(configured)) => println!("{}", configured),
                    (None, None) => {
                        eprintln!("No active environment set. Use: stacker env <environment>");
                    }
                }
            }
        }
        return Ok(());
    }

    let command = get_command(subcommand)?;
    if let Err(err) = command.call() {
        eprintln!("Error: {}", err);
        std::process::exit(1);
    }
    Ok(())
}

fn get_command(
    subcommand: StackerCommands,
) -> Result<Box<dyn stacker::console::commands::CallableTrait>, Box<dyn std::error::Error>> {
    let cmd: Box<dyn stacker::console::commands::CallableTrait> = match subcommand {
        StackerCommands::Login {
            org,
            domain,
            auth_url,
            server_url,
            browser,
            provider,
            user,
        } => Box::new(stacker::console::commands::cli::login::LoginCommand::new(
            org, domain, auth_url, server_url, browser, provider, user,
        )),
        StackerCommands::Whoami {} => {
            Box::new(stacker::console::commands::cli::whoami::WhoamiCommand::new())
        }
        StackerCommands::Init {
            app_type,
            with_proxy,
            with_ai,
            with_cloud,
            target,
            from_github,
            force,
            ai_provider,
            ai_model,
            ai_api_key,
            ai_endpoint,
        } => {
            // If --target is specified, set the active target after init
            if let Some(ref t) = target {
                use stacker::cli::deployment_lock::DeploymentLock;
                let project_dir = std::env::current_dir()?;
                DeploymentLock::switch_target(&project_dir, t)?;
                eprintln!("✓ Active target set to: {}", t);
            }
            Box::new(
                stacker::console::commands::cli::init::InitCommand::new(
                    app_type, with_proxy, with_ai, with_cloud,
                )
                .with_from_github(from_github)
                .with_force(force)
                .with_ai_options(ai_provider, ai_model, ai_api_key, ai_endpoint),
            )
        }
        StackerCommands::Deploy {
            service,
            target,
            environment,
            file,
            dry_run,
            force_rebuild,
            project,
            key,
            key_id,
            server,
            server_host,
            server_user,
            server_ssh_key,
            watch,
            no_watch,
            lock,
            force_new,
            runtime,
            plan,
            apply_plan,
            no_hooks,
            allow_untrusted_hooks,
            notify,
            only_step,
            from_step,
        } => Box::new(
            stacker::console::commands::cli::deploy::DeployCommand::new(
                target,
                file,
                dry_run,
                force_rebuild,
            )
            .with_service(service)
            .with_environment(environment)
            .with_remote_overrides(project, key, server)
            .with_server_overrides(server_host, server_user, server_ssh_key)
            .with_key_id(key_id)
            .with_watch(watch, no_watch)
            .with_lock(lock)
            .with_force_new(force_new)
            .with_runtime(runtime)
            .with_plan(plan)
            .with_apply_plan(apply_plan)
            .with_hook_flags(no_hooks, allow_untrusted_hooks)
            .with_step_selection(only_step, from_step)
            .with_notify(notify),
        ),
        StackerCommands::Sync {
            file,
            deployment,
            environment,
            verify,
            json,
        } => Box::new(stacker::console::commands::cli::sync::SyncCommand::new(
            file,
            deployment,
            environment,
            verify,
            json,
        )),
        StackerCommands::Connect { handoff } => {
            Box::new(stacker::console::commands::cli::connect::ConnectCommand::new(handoff))
        }
        StackerCommands::Logs {
            app,
            service,
            follow,
            tail,
            since,
        } => Box::new(stacker::console::commands::cli::logs::LogsCommand::new(
            service.or(app),
            follow,
            tail,
            since,
        )),
        StackerCommands::Status {
            json,
            watch,
            notify,
        } => Box::new(stacker::console::commands::cli::status::StatusCommand::new(
            json, watch, notify,
        )),
        StackerCommands::Monitor {
            once,
            interval,
            deployment,
        } => Box::new(
            stacker::console::commands::cli::monitor::MonitorCommand::new(
                once, interval, deployment,
            ),
        ),
        StackerCommands::Notify { command } => match command {
            NotifyCommands::Add {
                name,
                channel_type,
                project,
                secret,
                events,
            } => Box::new(stacker::console::commands::cli::notify::NotifyCommand::add(
                name,
                channel_type,
                project,
                secret,
                events,
            )),
            NotifyCommands::Test { id } => {
                Box::new(stacker::console::commands::cli::notify::NotifyCommand::test(id))
            }
            NotifyCommands::List { project } => {
                Box::new(stacker::console::commands::cli::notify::NotifyCommand::list(project))
            }
        },
        StackerCommands::Backup { command } => match command {
            BackupCommands::List { project } => {
                Box::new(stacker::console::commands::cli::backup::BackupCommand::list(project))
            }
            BackupCommands::Run { id } => {
                Box::new(stacker::console::commands::cli::backup::BackupCommand::trigger(id))
            }
            BackupCommands::Destinations => {
                Box::new(stacker::console::commands::cli::backup::BackupCommand::destinations())
            }
            BackupCommands::Runs { job } => {
                Box::new(stacker::console::commands::cli::backup::BackupCommand::runs(job))
            }
            BackupCommands::Restore { run } => {
                Box::new(stacker::console::commands::cli::backup::BackupCommand::restore(run))
            }
            BackupCommands::Destination { command } => {
                use stacker::console::commands::cli::backup::BackupCommand;
                match command {
                    BackupDestinationCommands::Add {
                        name,
                        endpoint,
                        vault_path,
                    } => Box::new(BackupCommand::destination_add(name, endpoint, vault_path)),
                    BackupDestinationCommands::Delete { id } => {
                        Box::new(BackupCommand::destination_delete(id))
                    }
                }
            }
            BackupCommands::Job { command } => {
                use stacker::console::commands::cli::backup::{
                    BackupCommand, JobAddArgs, JobUpdateArgs,
                };
                match command {
                    BackupJobCommands::Add {
                        destination,
                        source,
                        service,
                        target,
                        database,
                        name,
                        schedule,
                        retention_daily,
                        retention_weekly,
                        project,
                        deployment,
                    } => Box::new(BackupCommand::job_add(JobAddArgs {
                        destination,
                        source,
                        service,
                        target,
                        database,
                        name,
                        schedule,
                        retention_daily,
                        retention_weekly,
                        project,
                        deployment,
                    })),
                    BackupJobCommands::Show { id } => Box::new(BackupCommand::job_show(id)),
                    BackupJobCommands::Update {
                        id,
                        name,
                        target,
                        database,
                        schedule,
                        retention_daily,
                        retention_weekly,
                    } => Box::new(BackupCommand::job_update(JobUpdateArgs {
                        id,
                        name,
                        target,
                        database,
                        schedule,
                        retention_daily,
                        retention_weekly,
                    })),
                    BackupJobCommands::Enable { id } => {
                        Box::new(BackupCommand::job_enabled(id, true))
                    }
                    BackupJobCommands::Disable { id } => {
                        Box::new(BackupCommand::job_enabled(id, false))
                    }
                    BackupJobCommands::Delete { id } => Box::new(BackupCommand::job_delete(id)),
                }
            }
            BackupCommands::Stack { command } => match command {
                BackupStackCommands::Plan {
                    deployment,
                    images,
                    exclude,
                    json,
                } => Box::new(
                    stacker::console::commands::cli::backup::BackupCommand::stack_plan(
                        stacker::console::commands::cli::backup::StackPlanArgs {
                            deployment,
                            images,
                            exclude,
                            json,
                        },
                    ),
                ),
            },
            BackupCommands::Project { command } => match command {
                BackupProjectCommands::Add {
                    destination,
                    name,
                    deployment,
                    images,
                    exclude,
                    schedule,
                    retention_daily,
                    retention_weekly,
                    project,
                } => Box::new(
                    stacker::console::commands::cli::backup::BackupCommand::project_backup_add(
                        stacker::console::commands::cli::backup::ProjectBackupAddArgs {
                            plan: stacker::console::commands::cli::backup::StackPlanArgs {
                                deployment,
                                images,
                                exclude,
                                json: false,
                            },
                            destination,
                            name,
                            schedule,
                            retention_daily,
                            retention_weekly,
                            project,
                        },
                    ),
                ),
                BackupProjectCommands::List => Box::new(
                    stacker::console::commands::cli::backup::BackupCommand::project_backup_list(),
                ),
                BackupProjectCommands::Run { id } => Box::new(
                    stacker::console::commands::cli::backup::BackupCommand::project_backup_run(id),
                ),
                BackupProjectCommands::Runs { id } => Box::new(
                    stacker::console::commands::cli::backup::BackupCommand::project_backup_runs(id),
                ),
                BackupProjectCommands::Delete { id } => Box::new(
                    stacker::console::commands::cli::backup::BackupCommand::project_backup_delete(
                        id,
                    ),
                ),
            },
        },
        StackerCommands::Deployment { command } => match command {
            DeploymentCommands::State {
                json,
                deployment,
                pinned,
            } => Box::new(
                stacker::console::commands::cli::deployment::DeploymentStateCommand::new(
                    json, deployment, pinned,
                ),
            ),
            DeploymentCommands::Events {
                json,
                deployment,
                pinned,
            } => Box::new(
                stacker::console::commands::cli::deployment::DeploymentEventsCommand::new(
                    json, deployment, pinned,
                ),
            ),
            DeploymentCommands::Rollback {
                to,
                plan,
                apply_plan,
                deployment,
                confirm,
            } => Box::new(
                stacker::console::commands::cli::deployment::DeploymentRollbackCommand::new(
                    to, plan, apply_plan, confirm, deployment,
                ),
            ),
            DeploymentCommands::Use { hash, clear, file } => Box::new(
                stacker::console::commands::cli::deployment::DeploymentUseCommand::new(
                    hash, clear, file,
                ),
            ),
        },
        StackerCommands::Explain { command } => match command {
            ExplainCommands::Env { app, json } => Box::new(
                stacker::console::commands::cli::explain::ExplainEnvCommand::new(app, json),
            ),
            ExplainCommands::Topology { deployment, json } => Box::new(
                stacker::console::commands::cli::explain::ExplainTopologyCommand::new(
                    json, deployment,
                ),
            ),
        },
        StackerCommands::Destroy { volumes, confirm } => Box::new(
            stacker::console::commands::cli::destroy::DestroyCommand::new(volumes, confirm),
        ),
        StackerCommands::Rollback { version, confirm } => Box::new(
            stacker::console::commands::cli::rollback::RollbackCommand::new(version, confirm),
        ),
        StackerCommands::Config { command: cfg_cmd } => match cfg_cmd {
            ConfigCommands::Validate {
                file,
                target,
                preview,
            } => Box::new(
                stacker::console::commands::cli::config::ConfigValidateCommand::new(
                    file, target, preview,
                ),
            ),
            ConfigCommands::Show { file, resolved } => Box::new(
                stacker::console::commands::cli::config::ConfigShowCommand::new(file, resolved),
            ),
            ConfigCommands::Example => {
                Box::new(stacker::console::commands::cli::config::ConfigExampleCommand::new())
            }
            ConfigCommands::Schema => {
                Box::new(stacker::console::commands::cli::config::ConfigSchemaCommand::new())
            }
            ConfigCommands::Fix { file, interactive } => Box::new(
                stacker::console::commands::cli::config::ConfigFixCommand::new(file, interactive),
            ),
            ConfigCommands::Lock { file } => {
                Box::new(stacker::console::commands::cli::config::ConfigLockCommand::new(file))
            }
            ConfigCommands::Unlock { file } => {
                Box::new(stacker::console::commands::cli::config::ConfigUnlockCommand::new(file))
            }
            ConfigCommands::Setup { command } => match command {
                ConfigSetupCommands::Server {
                    file,
                    ip,
                    user,
                    port,
                    key,
                } => Box::new(
                    stacker::console::commands::cli::config::ConfigSetupServerCommand::new(
                        file, ip, user, port, key,
                    ),
                ),
                ConfigSetupCommands::Cloud { file } => Box::new(
                    stacker::console::commands::cli::config::ConfigSetupCloudCommand::new(file),
                ),
                ConfigSetupCommands::Ai {
                    file,
                    provider,
                    endpoint,
                    model,
                    timeout,
                    tasks,
                } => Box::new(
                    stacker::console::commands::cli::config::ConfigSetupAiCommand::new(
                        file, provider, endpoint, model, timeout, tasks,
                    ),
                ),
                ConfigSetupCommands::RemotePayload { file, out } => Box::new(
                    stacker::console::commands::cli::config::ConfigSetupRemotePayloadCommand::new(
                        file, out,
                    ),
                ),
            },
        },
        StackerCommands::Ai(ai_args) => match ai_args.command {
            None => Box::new(stacker::console::commands::cli::ai::AiChatCommand::new(
                ai_args.write,
                ai_args.scenario,
                ai_args.step,
            )),
            Some(AiCommands::Ask {
                question,
                context,
                configure,
                write,
            }) => Box::new(
                stacker::console::commands::cli::ai::AiAskCommand::new(question, context)
                    .with_configure(configure)
                    .with_scenario(ai_args.scenario, ai_args.step)
                    .with_write(ai_args.write || write),
            ),
        },
        StackerCommands::Proxy { command: proxy_cmd } => match proxy_cmd {
            ProxyCommands::Add {
                domain,
                upstream,
                ssl,
                proxy_type,
            } => Box::new(
                stacker::console::commands::cli::proxy::ProxyAddCommand::new(
                    domain, upstream, ssl, false, false, None,
                )
                .with_proxy_type(proxy_type),
            ),
            ProxyCommands::Detect { json, deployment } => Box::new(
                stacker::console::commands::cli::proxy::ProxyDetectCommand::new(json, deployment),
            ),
        },
        StackerCommands::List { command: list_cmd } => match list_cmd {
            ListCommands::Projects { json } => {
                Box::new(stacker::console::commands::cli::list::ListProjectsCommand::new(json))
            }
            ListCommands::Deployments {
                json,
                project,
                limit,
            } => Box::new(
                stacker::console::commands::cli::list::ListDeploymentsCommand::new(
                    json, project, limit,
                ),
            ),
            ListCommands::Servers { json } => {
                Box::new(stacker::console::commands::cli::list::ListServersCommand::new(json))
            }
            ListCommands::SshKeys { json } => {
                Box::new(stacker::console::commands::cli::list::ListSshKeysCommand::new(json))
            }
            ListCommands::Clouds { json } => {
                Box::new(stacker::console::commands::cli::list::ListCloudsCommand::new(json))
            }
        },
        StackerCommands::Projects { json } => {
            Box::new(stacker::console::commands::cli::list::ListProjectsCommand::new(json))
        }
        StackerCommands::Deployments {
            json,
            project,
            limit,
        } => Box::new(
            stacker::console::commands::cli::list::ListDeploymentsCommand::new(
                json, project, limit,
            ),
        ),
        StackerCommands::Pull {
            project_ref,
            force,
            dir,
            json,
        } => Box::new(stacker::console::commands::cli::pull::PullCommand::new(
            project_ref,
            force,
            dir,
            json,
        )),
        StackerCommands::Servers { json } => {
            Box::new(stacker::console::commands::cli::list::ListServersCommand::new(json))
        }
        StackerCommands::SshKeys { json } => {
            Box::new(stacker::console::commands::cli::list::ListSshKeysCommand::new(json))
        }
        StackerCommands::Clouds { json } => {
            Box::new(stacker::console::commands::cli::list::ListCloudsCommand::new(json))
        }
        StackerCommands::Keys { json } => {
            Box::new(stacker::console::commands::cli::list::ListCloudsCommand::new(json))
        }
        StackerCommands::SshKey { command: ssh_cmd } => match ssh_cmd {
            SshKeyCommands::Generate { server_id, save_to } => Box::new(
                stacker::console::commands::cli::ssh_key::SshKeyGenerateCommand::new(
                    server_id, save_to,
                ),
            ),
            SshKeyCommands::Show { server_id, json } => Box::new(
                stacker::console::commands::cli::ssh_key::SshKeyShowCommand::new(server_id, json),
            ),
            SshKeyCommands::Upload {
                server_id,
                public_key,
                private_key,
            } => Box::new(
                stacker::console::commands::cli::ssh_key::SshKeyUploadCommand::new(
                    server_id,
                    public_key,
                    private_key,
                ),
            ),
            SshKeyCommands::Inject {
                server_id,
                with_key,
                user,
                port,
            } => Box::new(
                stacker::console::commands::cli::ssh_key::SshKeyInjectCommand::new(
                    server_id, with_key, user, port,
                ),
            ),
        },
        StackerCommands::Service { command: svc_cmd } => match svc_cmd {
            ServiceCommands::Add { name, file } => Box::new(
                stacker::console::commands::cli::service::ServiceAddCommand::new(name, file),
            ),
            ServiceCommands::Import {
                name,
                from_compose,
                from_github,
                from_url,
                service,
                rename,
                file,
                review,
                yes,
                json,
            } => Box::new(
                stacker::console::commands::cli::service::ServiceImportCommand::new(
                    name,
                    from_compose,
                    from_github,
                    from_url,
                    service,
                    rename,
                    file,
                    review,
                    yes,
                    json,
                ),
            ),
            ServiceCommands::Deploy {
                name,
                force,
                runtime,
                json,
                deployment,
                environment,
                plan,
                apply_plan,
            } => Box::new(
                stacker::console::commands::cli::service::ServiceDeployCommand::new(
                    name,
                    force,
                    runtime,
                    json,
                    deployment,
                    environment,
                    plan,
                    apply_plan,
                ),
            ),
            ServiceCommands::Remove { name, file } => Box::new(
                stacker::console::commands::cli::service::ServiceRemoveCommand::new(name, file),
            ),
            ServiceCommands::List { online } => {
                Box::new(stacker::console::commands::cli::service::ServiceListCommand::new(online))
            }
        },
        StackerCommands::Resolve {
            confirm,
            force,
            deployment,
        } => Box::new(
            stacker::console::commands::cli::resolve::ResolveCommand::new(
                confirm, force, deployment,
            ),
        ),
        StackerCommands::Update { channel } => Box::new(
            stacker::console::commands::cli::update::UpdateCommand::new(channel),
        ),
        StackerCommands::Secrets { command: sec_cmd } => match sec_cmd {
            SecretsCommands::Set {
                input,
                file,
                scope,
                project,
                service,
                server_id,
                body,
                body_file,
            } => {
                if should_use_remote_secret_set(
                    scope, &project, &service, server_id, &body, &body_file,
                ) {
                    let scope = inferred_remote_secret_scope(scope, &service, server_id)
                        .unwrap_or(RemoteSecretScope::Service);
                    Box::new(
                        stacker::console::commands::cli::secrets::SecretsSetCommand::new_remote(
                            input, scope, project, service, server_id, body, body_file,
                        ),
                    )
                } else {
                    Box::new(
                        stacker::console::commands::cli::secrets::SecretsSetCommand::new(
                            input, file,
                        ),
                    )
                }
            }
            SecretsCommands::Get {
                key,
                file,
                show,
                scope,
                project,
                service,
                server_id,
                json,
            } => {
                if should_use_remote_secret_metadata(scope, &project, &service, server_id, json) {
                    let scope = inferred_remote_secret_scope(scope, &service, server_id)
                        .unwrap_or(RemoteSecretScope::Service);
                    Box::new(
                        stacker::console::commands::cli::secrets::SecretsGetCommand::new_remote(
                            key, scope, project, service, server_id, json,
                        ),
                    )
                } else {
                    Box::new(
                        stacker::console::commands::cli::secrets::SecretsGetCommand::new(
                            key, file, show,
                        ),
                    )
                }
            }
            SecretsCommands::List {
                file,
                show,
                scope,
                project,
                service,
                server_id,
                json,
            } => {
                if should_use_remote_secret_metadata(scope, &project, &service, server_id, json) {
                    let scope = inferred_remote_secret_scope(scope, &service, server_id)
                        .unwrap_or(RemoteSecretScope::Service);
                    Box::new(
                        stacker::console::commands::cli::secrets::SecretsListCommand::new_remote(
                            scope, project, service, server_id, json,
                        ),
                    )
                } else {
                    Box::new(
                        stacker::console::commands::cli::secrets::SecretsListCommand::new(
                            file, show,
                        ),
                    )
                }
            }
            SecretsCommands::Apps {
                command,
                project,
                json,
            } => match command {
                Some(SecretsAppsCommands::Register {
                    service,
                    project: command_project,
                    json: command_json,
                }) => Box::new(
                    stacker::console::commands::cli::secrets::SecretsAppsCommand::register(
                        service,
                        command_project.or(project),
                        json || command_json,
                    ),
                ),
                Some(SecretsAppsCommands::Sync {
                    project: command_project,
                    json: command_json,
                }) => Box::new(
                    stacker::console::commands::cli::secrets::SecretsAppsCommand::sync(
                        command_project.or(project),
                        json || command_json,
                    ),
                ),
                None => Box::new(
                    stacker::console::commands::cli::secrets::SecretsAppsCommand::new(
                        project, json,
                    ),
                ),
            },
            SecretsCommands::Push {
                service,
                project,
                force,
                json,
                deployment,
                environment,
            } => Box::new(
                stacker::console::commands::cli::secrets::SecretsPushCommand::new(
                    project,
                    service,
                    force,
                    json,
                    deployment,
                    environment,
                ),
            ),
            SecretsCommands::Delete {
                key,
                file,
                scope,
                project,
                service,
                server_id,
            } => {
                if scope.is_some() || project.is_some() || service.is_some() || server_id.is_some()
                {
                    let scope = inferred_remote_secret_scope(scope, &service, server_id)
                        .unwrap_or(RemoteSecretScope::Service);
                    Box::new(
                        stacker::console::commands::cli::secrets::SecretsDeleteCommand::new_remote(
                            key, scope, project, service, server_id,
                        ),
                    )
                } else {
                    Box::new(
                        stacker::console::commands::cli::secrets::SecretsDeleteCommand::new(
                            key, file,
                        ),
                    )
                }
            }
            SecretsCommands::Validate { file } => Box::new(
                stacker::console::commands::cli::secrets::SecretsValidateCommand::new(file),
            ),
        },
        StackerCommands::Ci { command: ci_cmd } => match ci_cmd {
            CiCommands::Export { platform, file } => Box::new(
                stacker::console::commands::cli::ci::CiExportCommand::new(platform, file),
            ),
            CiCommands::Validate { platform } => Box::new(
                stacker::console::commands::cli::ci::CiValidateCommand::new(platform),
            ),
        },
        StackerCommands::Pipe { command: pipe_cmd } => {
            use stacker::console::commands::cli::pipe;
            match pipe_cmd {
                PipeCommands::Scan {
                    legacy_selector,
                    app,
                    containers,
                    container,
                    protocols,
                    capture_samples,
                    json,
                    deployment,
                } => {
                    let request = if let Some(app) = app {
                        pipe::PipeScanRequest::App { app, container }
                    } else if let Some(filter) = containers {
                        let filter = if filter == "*" { None } else { Some(filter) };
                        pipe::PipeScanRequest::Containers { filter }
                    } else {
                        pipe::PipeScanRequest::Legacy {
                            selector: legacy_selector,
                        }
                    };
                    Box::new(pipe::PipeScanCommand::new(
                        request,
                        protocols,
                        capture_samples,
                        json,
                        deployment,
                    ))
                }
                PipeCommands::Create {
                    source,
                    target,
                    manual,
                    ai,
                    no_ai,
                    ml,
                    source_endpoint,
                    target_endpoint,
                    source_fields,
                    target_fields,
                    name,
                    retry,
                    retry_backoff_ms,
                    retry_backoff_max_ms,
                    on_failure,
                    on_success,
                    json,
                    deployment,
                } => Box::new(pipe::PipeCreateCommand::new(
                    source,
                    target,
                    manual,
                    ai,
                    no_ai,
                    ml,
                    source_endpoint,
                    target_endpoint,
                    source_fields,
                    target_fields,
                    name,
                    retry,
                    retry_backoff_ms,
                    retry_backoff_max_ms,
                    on_failure,
                    on_success,
                    json,
                    deployment,
                )),
                PipeCommands::Diff { json, deployment } => {
                    Box::new(pipe::PipeDiffCommand::new(json, deployment))
                }
                PipeCommands::Apply {
                    prune,
                    dry_run,
                    json,
                    deployment,
                } => Box::new(pipe::PipeApplyCommand::new(
                    prune, dry_run, json, deployment,
                )),
                PipeCommands::List { json, deployment } => {
                    Box::new(pipe::PipeListCommand::new(json, deployment))
                }
                PipeCommands::Activate {
                    pipe_id,
                    trigger,
                    poll_interval,
                    json,
                    deployment,
                } => Box::new(pipe::PipeActivateCommand::new(
                    pipe_id,
                    trigger,
                    poll_interval,
                    json,
                    deployment,
                )),
                PipeCommands::Deactivate {
                    pipe_id,
                    json,
                    deployment,
                } => Box::new(pipe::PipeDeactivateCommand::new(pipe_id, json, deployment)),
                PipeCommands::Trigger {
                    pipe_id,
                    data,
                    json,
                    deployment,
                } => Box::new(pipe::PipeTriggerCommand::new(
                    pipe_id, data, json, deployment,
                )),
                PipeCommands::History {
                    instance_id,
                    limit,
                    json,
                    deployment,
                } => Box::new(pipe::PipeHistoryCommand::new(
                    instance_id,
                    limit,
                    json,
                    deployment,
                )),
                PipeCommands::Replay {
                    execution_id,
                    json,
                    deployment,
                } => Box::new(pipe::PipeReplayCommand::new(execution_id, json, deployment)),
                PipeCommands::Deploy {
                    instance_id,
                    deployment,
                    json,
                } => Box::new(pipe::PipeDeployCommand::new(instance_id, deployment, json)),
            }
        }
        StackerCommands::Agent { command: agent_cmd } => {
            use stacker::console::commands::cli::agent;
            match agent_cmd {
                AgentCommands::Health {
                    app,
                    system,
                    json,
                    deployment,
                } => Box::new(agent::AgentHealthCommand::new(
                    app, json, deployment, system,
                )),
                AgentCommands::Logs {
                    app,
                    limit,
                    json,
                    deployment,
                } => Box::new(agent::AgentLogsCommand::new(
                    app,
                    Some(limit),
                    json,
                    deployment,
                )),
                AgentCommands::RotateToken { json, deployment } => {
                    Box::new(agent::AgentRotateTokenCommand::new(json, deployment))
                }
                AgentCommands::Restart {
                    app,
                    force,
                    json,
                    deployment,
                } => Box::new(agent::AgentRestartCommand::new(
                    app, force, json, deployment,
                )),
                AgentCommands::DeployApp { args, new_app } => Box::new(
                    build_deploy_app_command(args)
                        .with_intent(agent::AppIntent::Deploy { new_app }),
                ),
                AgentCommands::Add { args } => {
                    Box::new(build_deploy_app_command(args).with_intent(agent::AppIntent::Add))
                }
                AgentCommands::Update { args } => {
                    Box::new(build_deploy_app_command(args).with_intent(agent::AppIntent::Update))
                }
                AgentCommands::RemoveApp {
                    app,
                    volumes,
                    remove_image,
                    force,
                    json,
                    deployment,
                } => Box::new(agent::AgentRemoveAppCommand::new(
                    app,
                    volumes,
                    remove_image,
                    force,
                    json,
                    deployment,
                )),
                AgentCommands::ConfigureFirewall {
                    action,
                    list,
                    app,
                    public_ports,
                    private_ports,
                    persist,
                    force,
                    json,
                    deployment,
                } => {
                    let effective_action = if list { "list".to_string() } else { action };
                    Box::new(agent::AgentConfigureFirewallCommand::new(
                        effective_action,
                        app,
                        public_ports,
                        private_ports,
                        persist,
                        force,
                        json,
                        deployment,
                    ))
                }
                AgentCommands::ConfigureProxy {
                    app,
                    domain,
                    port,
                    ssl,
                    no_ssl,
                    action,
                    force,
                    json,
                    deployment,
                } => Box::new(agent::AgentConfigureProxyCommand::new(
                    app, domain, port, ssl, no_ssl, action, force, json, deployment,
                )),
                AgentCommands::List { command: list_cmd } => match list_cmd {
                    AgentListCommands::Apps { json, deployment } => {
                        Box::new(agent::AgentListAppsCommand::new(json, deployment))
                    }
                    AgentListCommands::Containers { json, deployment } => {
                        Box::new(agent::AgentListContainersCommand::new(json, deployment))
                    }
                },
                AgentCommands::Apps { json, deployment } => {
                    Box::new(agent::AgentListAppsCommand::new(json, deployment))
                }
                AgentCommands::Containers { json, deployment } => {
                    Box::new(agent::AgentListContainersCommand::new(json, deployment))
                }
                AgentCommands::Status { json, deployment } => {
                    Box::new(agent::AgentStatusCommand::new(json, deployment))
                }
                AgentCommands::History { json, deployment } => {
                    Box::new(agent::AgentHistoryCommand::new(json, deployment))
                }
                AgentCommands::Exec {
                    command_type,
                    params,
                    timeout,
                    json,
                    deployment,
                } => Box::new(agent::AgentExecCommand::new(
                    command_type,
                    params,
                    timeout,
                    json,
                    deployment,
                )),
                AgentCommands::Install {
                    file,
                    persist_config,
                    json,
                    local,
                    new_deployment,
                } => Box::new(
                    agent::AgentInstallCommand::new(file, persist_config, json)
                        .with_local(local)
                        .with_new_deployment(new_deployment),
                ),
            }
        }
        StackerCommands::Cloud { command } => match command {
            CloudCommands::Firewall { command } => match command {
                CloudFirewallCommands::Add {
                    server_id,
                    public_ports,
                    private_ports,
                    dry_run,
                    json,
                } => Box::new(
                    stacker::console::commands::cli::cloud_firewall::CloudFirewallCommand::new(
                        stacker::forms::CloudFirewallAction::Add,
                        server_id,
                        public_ports,
                        private_ports,
                        dry_run,
                        json,
                    ),
                ),
                CloudFirewallCommands::Remove {
                    server_id,
                    public_ports,
                    private_ports,
                    dry_run,
                    json,
                } => Box::new(
                    stacker::console::commands::cli::cloud_firewall::CloudFirewallCommand::new(
                        stacker::forms::CloudFirewallAction::Remove,
                        server_id,
                        public_ports,
                        private_ports,
                        dry_run,
                        json,
                    ),
                ),
                CloudFirewallCommands::List { server_id, json } => Box::new(
                    stacker::console::commands::cli::cloud_firewall::CloudFirewallCommand::new(
                        stacker::forms::CloudFirewallAction::List,
                        server_id,
                        vec![],
                        vec![],
                        false,
                        json,
                    ),
                ),
            },
            CloudCommands::Keys { json } => {
                Box::new(stacker::console::commands::cli::list::ListCloudsCommand::new(json))
            }
        },
        StackerCommands::Submit {
            file,
            version,
            slug,
            description,
            long_description,
            long_description_file,
            category,
            plan_type,
            price,
        } => Box::new(stacker::console::commands::cli::submit::SubmitCommand::new(
            file,
            version,
            slug,
            description,
            long_description,
            long_description_file,
            category,
            plan_type,
            price,
        )),
        StackerCommands::Find { query, json, limit } => Box::new(
            stacker::console::commands::cli::marketplace::MarketplaceFindCommand::new(
                query, json, limit,
            ),
        ),
        StackerCommands::Apps { json, deployment } => Box::new(
            stacker::console::commands::cli::agent::AppsCommand::new(json, deployment),
        ),
        StackerCommands::Services { json, deployment } => {
            Box::new(stacker::console::commands::cli::agent::ServicesCommand::new(json, deployment))
        }
        StackerCommands::Preview { command } => match command {
            PreviewCommands::Check { keep } => {
                Box::new(stacker::console::commands::cli::preview::PreviewCheckCommand::new(keep))
            }
        },
        StackerCommands::Templates {
            category,
            tag,
            json,
        } => Box::new(
            stacker::console::commands::cli::marketplace::MarketplaceTemplatesCommand::new(
                category, tag, json,
            ),
        ),
        StackerCommands::Install {
            template,
            name,
            file,
            force,
            json,
            domain,
            set_values,
            key,
            key_id,
            region,
            size,
            provider,
        } => Box::new(
            stacker::console::commands::cli::marketplace::MarketplaceInstallCommand::new(
                template, name, file, force, json, domain, set_values, key, key_id, region, size,
                provider,
            ),
        ),
        StackerCommands::Marketplace { command: mkt_cmd } => match mkt_cmd {
            MarketplaceCommands::Status { name, json } => Box::new(
                stacker::console::commands::cli::marketplace::MarketplaceStatusCommand::new(
                    name, json,
                ),
            ),
            MarketplaceCommands::Logs { name, json } => Box::new(
                stacker::console::commands::cli::marketplace::MarketplaceLogsCommand::new(
                    name, json,
                ),
            ),
            MarketplaceCommands::Submit {
                file,
                version,
                slug,
                description,
                long_description,
                long_description_file,
                category,
                plan_type,
                price,
            } => Box::new(stacker::console::commands::cli::submit::SubmitCommand::new(
                file,
                version,
                slug,
                description,
                long_description,
                long_description_file,
                category,
                plan_type,
                price,
            )),
        },
        // Completion is handled in main() before this function is called.
        StackerCommands::Completion { .. } => unreachable!(),
        // Target is handled in main() before this function is called.
        StackerCommands::Target { .. } => unreachable!(),
        // Env is handled in main() before this function is called.
        StackerCommands::Env { .. } => unreachable!(),
    };

    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render_command_help(command: &mut clap::Command) -> String {
        let mut buffer = Vec::new();
        command
            .write_long_help(&mut buffer)
            .expect("help rendering should succeed");
        String::from_utf8(buffer).expect("help output should be valid UTF-8")
    }

    #[test]
    fn test_deploy_parses_environment_alias() {
        let cli = Cli::try_parse_from([
            "stacker",
            "deploy",
            "--target",
            "cloud",
            "--env",
            "production",
        ])
        .unwrap();

        match cli.command.unwrap() {
            StackerCommands::Deploy {
                target,
                environment,
                ..
            } => {
                assert_eq!(target.as_deref(), Some("cloud"));
                assert_eq!(environment.as_deref(), Some("production"));
            }
            _ => panic!("expected deploy command"),
        }
    }

    #[test]
    fn test_only_flag_and_only_step_alias_parse_identically() {
        for flag in ["--only", "--only-step"] {
            let cli = Cli::try_parse_from(["stacker", "deploy", flag, "generate"]).unwrap();
            match cli.command.unwrap() {
                StackerCommands::Deploy { only_step, .. } => {
                    assert_eq!(only_step.as_deref(), Some("generate"), "flag {flag}");
                }
                _ => panic!("expected deploy command"),
            }
        }
    }

    fn agent_verb(name: &str) -> &'static str {
        let cli = Cli::try_parse_from(["stacker", "agent", name, "hello", "--image", "x:1"])
            .unwrap_or_else(|e| panic!("agent {name} must parse: {e}"));
        match cli.command.unwrap() {
            StackerCommands::Agent { command } => match command {
                AgentCommands::DeployApp { .. } => "deploy",
                AgentCommands::Add { .. } => "add",
                AgentCommands::Update { .. } => "update",
                other => panic!("agent {name} resolved to unexpected command: {other:?}"),
            },
            _ => panic!("expected agent command"),
        }
    }

    #[test]
    fn test_agent_app_verbs_resolve_to_their_own_commands() {
        // `deploy` = create-or-update (hidden compat alias `deploy-app`),
        // `add` = must not exist yet, `update` = must already exist (BUGS.md #58).
        assert_eq!(agent_verb("deploy"), "deploy");
        assert_eq!(
            agent_verb("deploy-app"),
            "deploy",
            "deploy-app is the hidden compatibility alias"
        );
        assert_eq!(agent_verb("add"), "add");
        assert_eq!(agent_verb("update"), "update");
    }

    #[test]
    fn test_new_and_renamed_aliases_are_visible_in_help() {
        // Aliases that work but never appear in --help are undiscoverable;
        // every alias must show up in the rendered help.
        let mut root = Cli::command();
        let deploy_help = render_command_help(
            root.find_subcommand_mut("deploy")
                .expect("deploy subcommand"),
        );
        assert!(deploy_help.contains("--only"), "canonical flag missing");
        assert!(
            deploy_help.contains("only-step"),
            "--only-step alias must be documented in help"
        );
        assert!(
            deploy_help.contains("--environment"),
            "--environment alias must be documented in help"
        );

        let mut root = Cli::command();
        let agent_help =
            render_command_help(root.find_subcommand_mut("agent").expect("agent subcommand"));
        assert!(
            agent_help.contains("deploy"),
            "agent deploy must be listed in help"
        );
        assert!(
            agent_help.contains("add"),
            "agent add must be listed in help"
        );
        assert!(
            agent_help.contains("update"),
            "agent update must be documented in help"
        );
        assert!(
            !agent_help.contains("deploy-app"),
            "deploy-app is a hidden compatibility alias (BUGS.md #58): new readers see one way"
        );
    }

    #[test]
    fn test_deploy_parses_existing_server_flags() {
        let cli = Cli::try_parse_from([
            "stacker",
            "deploy",
            "--target",
            "server",
            "--server-host",
            "1.2.3.4",
            "--server-user",
            "root",
            "--server-ssh-key",
            "~/.ssh/id_ed25519",
        ])
        .unwrap();

        match cli.command.unwrap() {
            StackerCommands::Deploy {
                target,
                server_host,
                server_user,
                server_ssh_key,
                ..
            } => {
                assert_eq!(target.as_deref(), Some("server"));
                assert_eq!(server_host.as_deref(), Some("1.2.3.4"));
                assert_eq!(server_user.as_deref(), Some("root"));
                assert_eq!(server_ssh_key.as_deref(), Some("~/.ssh/id_ed25519"));
            }
            _ => panic!("expected deploy command"),
        }
    }

    #[test]
    fn test_deploy_parses_environment_long_alias() {
        let cli = Cli::try_parse_from([
            "stacker",
            "deploy",
            "--target",
            "cloud",
            "--environment",
            "staging",
        ])
        .unwrap();

        match cli.command.unwrap() {
            StackerCommands::Deploy { environment, .. } => {
                assert_eq!(environment.as_deref(), Some("staging"));
            }
            _ => panic!("expected deploy command"),
        }
    }

    #[test]
    fn test_sync_parses_verification_and_deployment() {
        let cli = Cli::try_parse_from([
            "stacker",
            "sync",
            "--deployment",
            "deployment_abc",
            "--env",
            "production",
            "--verify",
            "--json",
        ])
        .unwrap();

        match cli.command.unwrap() {
            StackerCommands::Sync {
                deployment,
                environment,
                verify,
                json,
                ..
            } => {
                assert_eq!(deployment.as_deref(), Some("deployment_abc"));
                assert_eq!(environment.as_deref(), Some("production"));
                assert!(verify);
                assert!(json);
            }
            _ => panic!("expected sync command"),
        }
    }

    #[test]
    fn test_whoami_parses() {
        let cli = Cli::try_parse_from(["stacker", "whoami"]).unwrap();

        match cli.command.unwrap() {
            StackerCommands::Whoami {} => {}
            _ => panic!("expected whoami command"),
        }
    }

    #[test]
    fn test_ai_ask_parses_scenario_flags() {
        let cli = Cli::try_parse_from([
            "stacker",
            "ai",
            "ask",
            "continue",
            "--scenario",
            "website-deploy",
            "--step",
            "cloud-deploy",
        ])
        .unwrap();

        match cli.command.unwrap() {
            StackerCommands::Ai(ai_args) => {
                assert_eq!(ai_args.scenario.as_deref(), Some("website-deploy"));
                assert_eq!(ai_args.step.as_deref(), Some("cloud-deploy"));
            }
            _ => panic!("expected ai command"),
        }
    }

    #[test]
    fn test_ai_chat_parses_scenario_flags() {
        let cli = Cli::try_parse_from([
            "stacker",
            "ai",
            "--scenario",
            "website-deploy",
            "--step",
            "init-validate",
        ])
        .unwrap();

        match cli.command.unwrap() {
            StackerCommands::Ai(ai_args) => {
                assert_eq!(ai_args.scenario.as_deref(), Some("website-deploy"));
                assert_eq!(ai_args.step.as_deref(), Some("init-validate"));
            }
            _ => panic!("expected ai command"),
        }
    }

    #[test]
    fn test_pipe_scan_parses_without_selector() {
        let cli = Cli::try_parse_from(["stacker", "pipe", "scan"]).unwrap();
        match cli.command.unwrap() {
            StackerCommands::Pipe {
                command:
                    PipeCommands::Scan {
                        legacy_selector,
                        app,
                        containers,
                        container,
                        ..
                    },
            } => {
                assert!(legacy_selector.is_none());
                assert!(app.is_none());
                assert!(containers.is_none());
                assert!(container.is_none());
            }
            _ => panic!("expected pipe scan command"),
        }
    }

    #[test]
    fn test_pipe_scan_parses_containers_flag() {
        let cli =
            Cli::try_parse_from(["stacker", "pipe", "scan", "--containers", "upload"]).unwrap();
        match cli.command.unwrap() {
            StackerCommands::Pipe {
                command:
                    PipeCommands::Scan {
                        containers,
                        legacy_selector,
                        ..
                    },
            } => {
                assert_eq!(containers.as_deref(), Some("upload"));
                assert!(legacy_selector.is_none());
            }
            _ => panic!("expected pipe scan command"),
        }
    }

    #[test]
    fn test_pipe_scan_parses_app_flag() {
        let cli = Cli::try_parse_from([
            "stacker",
            "pipe",
            "scan",
            "--app",
            "website",
            "--container",
            "website-web-1",
        ])
        .unwrap();
        match cli.command.unwrap() {
            StackerCommands::Pipe {
                command: PipeCommands::Scan { app, container, .. },
            } => {
                assert_eq!(app.as_deref(), Some("website"));
                assert_eq!(container.as_deref(), Some("website-web-1"));
            }
            _ => panic!("expected pipe scan command"),
        }
    }

    #[test]
    fn test_pipe_scan_parses_legacy_selector() {
        let cli = Cli::try_parse_from(["stacker", "pipe", "scan", "website"]).unwrap();
        match cli.command.unwrap() {
            StackerCommands::Pipe {
                command:
                    PipeCommands::Scan {
                        legacy_selector,
                        app,
                        containers,
                        ..
                    },
            } => {
                assert_eq!(legacy_selector.as_deref(), Some("website"));
                assert!(app.is_none());
                assert!(containers.is_none());
            }
            _ => panic!("expected pipe scan command"),
        }
    }

    #[test]
    fn test_pipe_scan_parses_legacy_keyword_app() {
        let cli = Cli::try_parse_from(["stacker", "pipe", "scan", "app"]).unwrap();
        match cli.command.unwrap() {
            StackerCommands::Pipe {
                command:
                    PipeCommands::Scan {
                        legacy_selector,
                        app,
                        containers,
                        ..
                    },
            } => {
                assert_eq!(legacy_selector.as_deref(), Some("app"));
                assert!(app.is_none());
                assert!(containers.is_none());
            }
            _ => panic!("expected pipe scan command"),
        }
    }

    #[test]
    fn test_pipe_scan_parses_legacy_keyword_containers() {
        let cli = Cli::try_parse_from(["stacker", "pipe", "scan", "containers"]).unwrap();
        match cli.command.unwrap() {
            StackerCommands::Pipe {
                command:
                    PipeCommands::Scan {
                        legacy_selector,
                        app,
                        containers,
                        ..
                    },
            } => {
                assert_eq!(legacy_selector.as_deref(), Some("containers"));
                assert!(app.is_none());
                assert!(containers.is_none());
            }
            _ => panic!("expected pipe scan command"),
        }
    }

    #[test]
    fn test_secrets_set_still_parses_local_key_value() {
        let parsed = Cli::try_parse_from(["stacker", "secrets", "set", "DB_PASSWORD=supersecret"]);
        assert!(
            parsed.is_ok(),
            "local secrets set syntax must remain supported"
        );
    }

    #[test]
    fn test_secrets_set_parses_remote_service_flags() {
        let parsed = Cli::try_parse_from([
            "stacker",
            "secrets",
            "set",
            "S3_SECRET_KEY",
            "--project",
            "blog",
            "--service",
            "uploader",
            "--body",
            "supersecret",
        ]);

        assert!(
            parsed.is_ok(),
            "remote service secret syntax should parse successfully"
        );
    }

    #[test]
    fn test_secrets_set_still_parses_explicit_remote_service_scope() {
        let parsed = Cli::try_parse_from([
            "stacker",
            "secrets",
            "set",
            "S3_SECRET_KEY",
            "--scope",
            "service",
            "--service",
            "uploader",
            "--body",
            "supersecret",
        ]);

        assert!(
            parsed.is_ok(),
            "explicit remote service scope should remain supported"
        );
    }

    #[test]
    fn test_secrets_set_parses_remote_server_flags() {
        let parsed = Cli::try_parse_from([
            "stacker",
            "secrets",
            "set",
            "NPM_TOKEN",
            "--scope",
            "server",
            "--server-id",
            "42",
            "--body-file",
            "/tmp/npm-token.txt",
        ]);

        assert!(
            parsed.is_ok(),
            "remote server secret syntax should parse successfully"
        );
    }

    #[test]
    fn test_secrets_list_parses_remote_scope_and_json() {
        let parsed = Cli::try_parse_from([
            "stacker",
            "secrets",
            "list",
            "--project",
            "blog",
            "--service",
            "uploader",
            "--json",
        ]);

        assert!(
            parsed.is_ok(),
            "remote secrets list syntax should parse successfully"
        );
    }

    #[test]
    fn test_secrets_get_parses_service_without_scope() {
        let parsed = Cli::try_parse_from([
            "stacker",
            "secrets",
            "get",
            "S3_BUCKET",
            "--service",
            "upload",
            "--json",
        ]);

        assert!(
            parsed.is_ok(),
            "remote service get should infer service scope from --service"
        );
    }

    #[test]
    fn test_secrets_delete_parses_service_without_scope() {
        let parsed = Cli::try_parse_from([
            "stacker",
            "secrets",
            "delete",
            "S3_BUCKET",
            "--service",
            "upload",
        ]);

        assert!(
            parsed.is_ok(),
            "remote service delete should infer service scope from --service"
        );
    }

    #[test]
    fn test_secrets_apps_parses_project_lookup_flags() {
        let parsed = Cli::try_parse_from(["stacker", "secrets", "apps", "--json"]);

        assert!(
            parsed.is_ok(),
            "remote secrets apps syntax should parse successfully"
        );
    }

    #[test]
    fn test_secrets_apps_parses_register_and_sync() {
        let register = Cli::try_parse_from([
            "stacker",
            "secrets",
            "apps",
            "register",
            "upload",
            "--project",
            "blog",
            "--json",
        ]);
        let sync = Cli::try_parse_from(["stacker", "secrets", "apps", "sync", "--json"]);

        assert!(
            register.is_ok(),
            "secrets apps register should parse successfully"
        );
        assert!(sync.is_ok(), "secrets apps sync should parse successfully");
    }

    #[test]
    fn test_top_level_servers_alias_parses() {
        let parsed = Cli::try_parse_from(["stacker", "servers", "--json"]);

        assert!(
            parsed.is_ok(),
            "top-level servers alias should parse successfully"
        );
    }

    #[test]
    fn test_top_level_deployments_alias_parses() {
        let parsed = Cli::try_parse_from([
            "stacker",
            "deployments",
            "--project",
            "42",
            "--limit",
            "10",
            "--json",
        ]);

        assert!(
            parsed.is_ok(),
            "top-level deployments alias should parse successfully"
        );
    }

    #[test]
    fn test_top_level_ssh_keys_alias_parses() {
        let parsed = Cli::try_parse_from(["stacker", "ssh-keys", "--json"]);

        assert!(
            parsed.is_ok(),
            "top-level ssh-keys alias should parse successfully"
        );
    }

    #[test]
    fn test_agent_apps_alias_parses() {
        let parsed = Cli::try_parse_from([
            "stacker",
            "agent",
            "apps",
            "--deployment",
            "deployment_demo",
            "--json",
        ]);

        assert!(parsed.is_ok(), "agent apps alias should parse successfully");
    }

    #[test]
    fn test_agent_containers_alias_parses() {
        let parsed = Cli::try_parse_from([
            "stacker",
            "agent",
            "containers",
            "--deployment",
            "deployment_demo",
            "--json",
        ]);

        assert!(
            parsed.is_ok(),
            "agent containers alias should parse successfully"
        );
    }

    #[test]
    fn test_secrets_help_mentions_remote_modes() {
        let mut command = Cli::command();
        let secrets = command
            .find_subcommand_mut("secrets")
            .expect("secrets subcommand should exist");
        let help = render_command_help(secrets);

        assert!(help.contains("Vault-backed secrets"));
        assert!(help.contains("--scope service"));
        assert!(help.contains("--scope server"));
        assert!(help.contains("metadata-only"));
        assert!(help.contains("List valid remote deployable service/app target codes"));
    }

    #[test]
    fn test_secrets_help_describes_service_scope_as_deployable_target() {
        let mut command = Cli::command();
        let secrets = command
            .find_subcommand_mut("secrets")
            .expect("secrets subcommand should exist");
        let help = render_command_help(secrets);

        assert!(help.contains("deployable service/app target"));
        assert!(help.contains("stacker secrets apps"));
    }

    #[test]
    fn test_secrets_get_help_mentions_metadata_only_remote_reads() {
        let mut command = Cli::command();
        let secrets = command
            .find_subcommand_mut("secrets")
            .expect("secrets subcommand should exist");
        let get = secrets
            .find_subcommand_mut("get")
            .expect("get subcommand should exist");
        let help = render_command_help(get);

        assert!(help.contains("metadata-only"));
        assert!(help.contains("--scope <SCOPE>"));
        assert!(help.contains("--json"));
    }
}
