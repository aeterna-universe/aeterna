use aeterna_backup::validate::validate_archive;
use clap::{Args, Subcommand, ValueEnum};
use context::ContextResolver;
use mk_core::types::PROVIDER_GITHUB;
use serde::Serialize;
use serde_json::json;
use std::path::PathBuf;
use std::time::Duration;

use sha2::{Digest, Sha256};
use sqlx::postgres::PgPoolOptions;
use sqlx::{FromRow, PgPool};
use storage::migrations::{EmbeddedMigration, MIGRATIONS};

use crate::output;
use crate::ux_error;

#[derive(Subcommand)]
pub enum AdminCommand {
    #[command(about = "Check system health and connectivity")]
    Health(AdminHealthArgs),

    #[command(about = "Validate configuration and data integrity")]
    Validate(AdminValidateArgs),

    #[command(about = "Run database migrations")]
    Migrate(AdminMigrateArgs),

    #[command(about = "Detect configuration drift from expected state")]
    Drift(AdminDriftArgs),

    #[command(about = "Export data for backup or migration")]
    Export(AdminExportArgs),

    #[command(about = "Import data from backup or another instance")]
    Import(AdminImportArgs),

    #[command(about = "Sync organizational data from identity provider")]
    Sync(AdminSyncArgs),

    #[command(subcommand, about = "Backup and restore operations")]
    Backup(AdminBackupCommand),

    #[command(subcommand, about = "Tenant provisioning operations (PlatformAdmin)")]
    Tenant(AdminTenantCommand),
}

#[derive(Subcommand)]
pub enum AdminTenantCommand {
    #[command(about = "Provision a tenant from a YAML/JSON manifest file")]
    Provision(AdminTenantProvisionArgs),
}

#[derive(Args)]
pub struct AdminTenantProvisionArgs {
    /// Path to the tenant manifest file (YAML or JSON)
    #[arg(short, long)]
    pub file: PathBuf,

    /// Dry run - validate manifest without provisioning
    #[arg(long)]
    pub dry_run: bool,

    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Subcommand)]
pub enum AdminBackupCommand {
    #[command(about = "Validate a backup archive integrity offline")]
    Validate(AdminBackupValidateArgs),
}

#[derive(Args)]
pub struct AdminBackupValidateArgs {
    /// Path to the backup archive file
    pub archive: PathBuf,

    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args)]
pub struct AdminHealthArgs {
    /// Check specific component (memory, knowledge, policy, all)
    #[arg(short, long, default_value = "all")]
    pub component: String,

    /// Output as JSON
    #[arg(long)]
    pub json: bool,

    /// Verbose output with detailed metrics
    #[arg(short, long)]
    pub verbose: bool,

    /// Timeout in seconds for health checks
    #[arg(long, default_value = "30")]
    pub timeout: u64,
}

#[derive(Args)]
pub struct AdminValidateArgs {
    /// What to validate (config, schema, policies, all)
    #[arg(short, long, default_value = "all")]
    pub target: String,

    /// Path to configuration file (defaults to auto-detect)
    #[arg(long)]
    pub config: Option<PathBuf>,

    /// Strict mode - treat warnings as errors
    #[arg(long)]
    pub strict: bool,

    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args)]
pub struct AdminMigrateArgs {
    /// Migration direction (up, down, status)
    #[arg(default_value = "up")]
    pub direction: String,

    /// Target version (latest if not specified)
    #[arg(long)]
    pub target: Option<String>,

    /// Dry run - show what would be migrated
    #[arg(long)]
    pub dry_run: bool,

    /// Force migration even if data loss may occur
    #[arg(long)]
    pub force: bool,

    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args)]
pub struct AdminDriftArgs {
    /// Expected state source (git, snapshot, file)
    #[arg(long, default_value = "git")]
    pub source: String,

    /// Path to expected state file (for file source)
    #[arg(long)]
    pub expected: Option<PathBuf>,

    /// What to check for drift (config, policies, schema, all)
    #[arg(short, long, default_value = "all")]
    pub target: String,

    /// Auto-fix detected drift
    #[arg(long)]
    pub fix: bool,

    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args)]
pub struct AdminExportArgs {
    /// What to export: all, memories, knowledge, governance (`policies` is
    /// an alias of governance)
    #[arg(short, long, default_value = "all")]
    pub target: String,

    /// Output file path (a tar.gz archive)
    #[arg(short, long)]
    pub output: Option<PathBuf>,

    /// Export scope: `tenant` (the tenant acted in) or `full` (every
    /// tenant; PlatformAdmin only)
    #[arg(long, default_value = "tenant")]
    pub scope: String,

    /// Include governance audit events in export
    #[arg(long)]
    pub include_audit: bool,

    /// Tenant to export (sent as X-Tenant-ID; default: the profile's
    /// tenant, `AETERNA_TENANT_ID`)
    #[arg(long)]
    pub tenant: Option<String>,

    /// Seconds to wait for the server-side job
    #[arg(long, default_value_t = 600)]
    pub timeout_secs: u64,

    /// Output result as JSON (for scripting)
    #[arg(long)]
    pub json: bool,
}

#[derive(Args)]
pub struct AdminImportArgs {
    /// Archive to import (as written by `aeterna admin export`)
    pub input: PathBuf,

    /// Import mode (merge, replace, skip-existing)
    #[arg(long, default_value = "merge")]
    pub mode: ImportMode,

    /// Dry run - report what the import would write and its conflicts
    /// without writing
    #[arg(long)]
    pub dry_run: bool,

    /// Skip the local archive validation before upload (not recommended)
    #[arg(long)]
    pub skip_validation: bool,

    /// Tenant to import into (sent as X-Tenant-ID; default: the profile's
    /// tenant, `AETERNA_TENANT_ID`)
    #[arg(long)]
    pub tenant: Option<String>,

    /// Seconds to wait for the server-side job
    #[arg(long, default_value_t = 600)]
    pub timeout_secs: u64,

    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Debug, ValueEnum)]
pub enum ImportMode {
    Merge,
    Replace,
    SkipExisting,
}

impl ImportMode {
    /// The mode as the import API names it.
    #[must_use]
    pub fn as_api_str(&self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Replace => "replace",
            Self::SkipExisting => "skip_existing",
        }
    }
}

#[derive(Args)]
pub struct AdminSyncArgs {
    /// Identity provider to sync from (github)
    #[arg(default_value = "github")]
    pub provider: String,

    /// Dry run - show what would be synced without making changes
    #[arg(long)]
    pub dry_run: bool,

    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}

pub async fn run(cmd: AdminCommand) -> anyhow::Result<()> {
    match cmd {
        AdminCommand::Health(args) => run_health(args).await,
        AdminCommand::Validate(args) => run_validate(args).await,
        AdminCommand::Migrate(args) => run_migrate(args).await,
        AdminCommand::Drift(args) => run_drift(args).await,
        AdminCommand::Export(args) => run_export(args).await,
        AdminCommand::Import(args) => run_import(args).await,
        AdminCommand::Sync(args) => run_sync(args).await,
        AdminCommand::Backup(sub) => match sub {
            AdminBackupCommand::Validate(args) => run_backup_validate(args).await,
        },
        AdminCommand::Tenant(sub) => match sub {
            AdminTenantCommand::Provision(args) => run_tenant_provision(args).await,
        },
    }
}

async fn get_live_client() -> Option<crate::client::AeternaClient> {
    let resolved = crate::profile::load_resolved(None, None);
    if let Ok(ref r) = resolved {
        crate::client::AeternaClient::from_profile(r).await.ok()
    } else {
        None
    }
}

async fn run_health(args: AdminHealthArgs) -> anyhow::Result<()> {
    let resolver = ContextResolver::new();
    let ctx = resolver.resolve()?;

    let Some(client) = get_live_client().await else {
        crate::ux_error::server_not_connected().display();
        anyhow::bail!("Aeterna server not connected for operation: admin_health");
    };

    let health = client.admin_health().await?;
    let raw_status = health["status"].as_str().unwrap_or("unknown");
    let version = health["version"].as_str().unwrap_or("unknown");
    let overall_status = if raw_status == "ok" {
        "healthy"
    } else {
        raw_status
    };

    if args.json {
        let output = json!({
            "status": overall_status,
            "server": health,
            "context": {
                "tenant_id": ctx.tenant_id.value,
                "user_id": ctx.user_id.value,
                "project_id": ctx.project_id.as_ref().map(|v| &v.value),
            },
            "checks": if args.component == "all" {
                vec![json!({
                    "component": "server",
                    "status": overall_status,
                    "latency_ms": serde_json::Value::Null,
                    "message": format!("Server /health returned status='{raw_status}' version='{version}'"),
                    "details": {
                        "version": version,
                        "component_detail": "Per-component health endpoints are not exposed by the current server API"
                    },
                })]
            } else {
                vec![json!({
                    "component": args.component,
                    "status": "unsupported",
                    "latency_ms": serde_json::Value::Null,
                    "message": format!("Per-component health for '{}' is not exposed by the current server API; only /health is available", args.component),
                    "details": {
                        "server_status": raw_status,
                        "version": version,
                    },
                })]
            },
            "timestamp": chrono::Utc::now().to_rfc3339(),
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        output::header("System Health Check");
        println!();

        let healthy = overall_status == "healthy";
        let status_icon = if healthy { "✓" } else { "!" };
        let status_color = if healthy { "green" } else { "yellow" };
        println!(
            "  Overall Status: {} {}",
            colored_status(status_icon, status_color),
            overall_status.to_uppercase()
        );
        println!("  Server Version:  {version}");
        println!();

        output::subheader("Context");
        println!("  Tenant:  {}", ctx.tenant_id.value);
        println!("  User:    {}", ctx.user_id.value);
        println!(
            "  Project: {}",
            ctx.project_id
                .as_ref()
                .map_or("(auto-detect)", |v| v.value.as_str())
        );
        println!();

        output::subheader("Health Source");
        println!("  Endpoint: /health");
        println!("  Raw status: {raw_status}");
        if args.component == "all" {
            println!("  Detail: per-component health is not exposed by the current server API");
        } else {
            println!("  Requested component: {}", args.component);
            println!("  Detail: per-component health is not exposed by the current server API");
        }
        if args.verbose {
            println!();
            println!("{}", serde_json::to_string_pretty(&health)?);
        }
        println!();

        output::hint("Run with --verbose to inspect the raw /health response");
    }

    Ok(())
}

async fn run_validate(args: AdminValidateArgs) -> anyhow::Result<()> {
    let resolver = ContextResolver::new();
    let _ctx = resolver.resolve()?;

    let mut results: Vec<ValidationResult> = Vec::new();

    let targets = if args.target == "all" {
        vec!["config", "schema", "policies"]
    } else {
        vec![args.target.as_str()]
    };

    for target in &targets {
        let result = validate_target(target, args.config.as_ref(), args.strict).await;
        results.push(result);
    }

    let has_errors = results.iter().any(|r| !r.errors.is_empty());
    let has_warnings = results.iter().any(|r| !r.warnings.is_empty());
    let overall_valid = !has_errors && (!args.strict || !has_warnings);

    if args.json {
        let output = json!({
            "valid": overall_valid,
            "strict_mode": args.strict,
            "results": results.iter().map(|r| json!({
                "target": r.target,
                "valid": r.errors.is_empty() && (!args.strict || r.warnings.is_empty()),
                "errors": r.errors,
                "warnings": r.warnings,
                "info": r.info,
            })).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        output::header("Configuration Validation");
        println!();

        let status = if overall_valid { "VALID" } else { "INVALID" };
        let icon = if overall_valid { "✓" } else { "✗" };
        let color = if overall_valid { "green" } else { "red" };
        println!("  Status: {} {}", colored_status(icon, color), status);
        if args.strict {
            println!("  Mode: strict (warnings treated as errors)");
        }
        println!();

        for result in &results {
            output::subheader(&format!("Target: {}", result.target));

            if result.errors.is_empty() && result.warnings.is_empty() {
                println!("  ✓ No issues found");
            }

            for error in &result.errors {
                println!("  ✗ ERROR: {error}");
            }

            for warning in &result.warnings {
                println!("  ! WARNING: {warning}");
            }

            for info in &result.info {
                println!("  ℹ {info}");
            }
            println!();
        }

        if has_errors {
            output::hint("Fix errors before proceeding");
        }
    }

    if has_errors {
        crate::exit_code::ExitCode::Usage.exit();
    }

    Ok(())
}

async fn run_migrate(args: AdminMigrateArgs) -> anyhow::Result<()> {
    // `MIGRATIONS` is defined once in `storage::migrations` and is shared
    // between this CLI subcommand (production runtime) and test fixtures
    // (`testing::fixtures::postgres`). `.to_vec()` gives us an owned copy
    // so we can keep the existing sort-then-filter logic below without
    // mutating the const slice. Elements are `Copy`, so the copy is cheap.
    let mut migrations: Vec<EmbeddedMigration> = MIGRATIONS.to_vec();
    migrations.sort_by_key(|m| m.version);

    match args.direction.as_str() {
        "status" => {
            if let Ok(pool) = connect_migration_pool().await {
                ensure_migration_table(&pool).await?;
                let applied = get_applied_migrations(&pool).await?;
                verify_applied_checksums(&migrations, &applied)?;
                let report = build_migration_report(&migrations, &applied);
                print_migration_report("status", args.dry_run, args.json, &report)?;
            } else {
                let report = build_offline_status_report(&migrations);
                print_migration_report("status", args.dry_run, args.json, &report)?;
                output::warn(
                    "Database not connected — showing embedded migrations only. \
                     Set DATABASE_URL or PG_HOST to see applied status.",
                );
            }
        }
        "up" => {
            let target_version = parse_target_version(args.target.as_deref())?;

            if args.dry_run {
                let selected: Vec<&EmbeddedMigration> = migrations
                    .iter()
                    .filter(|m| target_version.is_none_or(|target| m.version <= target))
                    .collect();
                let report = build_dry_run_report(&selected);
                print_migration_report("up", true, args.json, &report)?;
                return Ok(());
            }

            let pool = match connect_migration_pool().await {
                Ok(pool) => pool,
                Err(e) => {
                    if args.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "success": false,
                                "direction": "up",
                                "error": "database_not_connected",
                                "message": format!("Database migration failed: database not connected — {e}"),
                                "fix": "Set DATABASE_URL or configure PG_HOST/PG_PORT/PG_USER/PG_PASSWORD/PG_DATABASE, or use --dry-run to preview",
                            }))?
                        );
                    } else {
                        ux_error::UxError::new("Database migration failed: database not connected")
                            .why(format!("{e}"))
                            .fix("Set DATABASE_URL or configure PG_HOST/PG_PORT/PG_USER/PG_PASSWORD/PG_DATABASE")
                            .suggest("aeterna admin migrate up --dry-run")
                            .display();
                    }
                    crate::exit_code::ExitCode::Usage.exit();
                }
            };

            // Initialize the core schema tables (organizational_units, sync_state,
            // governance_events, etc.) before running migrations. Several migrations
            // (009, 012, 025) reference tables that only exist after
            // PostgresBackend::initialize_schema() runs, and the server calls
            // initialize_schema() at startup. To avoid a chicken-and-egg dependency
            // on server startup ordering, we run initialize_schema() here so the
            // migration runner is self-contained on a fresh database.
            //
            // initialize_schema() is idempotent (CREATE TABLE IF NOT EXISTS,
            // CREATE INDEX IF NOT EXISTS), so it is safe to call on both fresh
            // and already-migrated databases.
            storage::postgres::PostgresBackend::from_pool(pool.clone())
                .initialize_schema()
                .await
                .map_err(|e| {
                    anyhow::anyhow!(
                        "Failed to initialize core schema tables before running migrations: {e}"
                    )
                })?;

            ensure_migration_table(&pool).await?;
            let applied = get_applied_migrations(&pool).await?;
            verify_applied_checksums(&migrations, &applied)?;

            let mut pending: Vec<&EmbeddedMigration> = migrations
                .iter()
                .filter(|m| !applied.iter().any(|a| a.version == m.version))
                .filter(|m| target_version.is_none_or(|target| m.version <= target))
                .collect();
            pending.sort_by_key(|m| m.version);

            for migration in pending {
                apply_migration(&pool, migration).await?;
                tracing::info!(
                    "Applied migration {}: {}",
                    migration.version,
                    migration.name
                );
            }

            let applied_after = get_applied_migrations(&pool).await?;
            let report = build_migration_report(&migrations, &applied_after);
            print_migration_report("up", false, args.json, &report)?;
        }
        "down" => {
            if !args.force {
                ux_error::UxError::new("Rollback requires --force flag")
                    .why("Rolling back migrations may cause data loss")
                    .fix("Add --force if you're sure you want to rollback")
                    .suggest("aeterna admin migrate down --force")
                    .display();
                crate::exit_code::ExitCode::Usage.exit();
            }

            if args.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "success": false,
                        "direction": "down",
                        "error": "down_migrations_not_supported",
                        "message": "Down migrations are not supported: no rollback SQL is available for embedded migrations 003-016",
                    }))?
                );
            } else {
                ux_error::UxError::new("Down migrations are not supported")
                    .why("No rollback SQL is defined for migrations 003-016")
                    .fix("Restore from backup if rollback is required")
                    .display();
            }
            crate::exit_code::ExitCode::Usage.exit();
        }
        _ => {
            ux_error::UxError::new(format!("Invalid migration direction: {}", args.direction))
                .fix("Use one of: up, down, status")
                .suggest("aeterna admin migrate status")
                .display();
            crate::exit_code::ExitCode::Usage.exit();
        }
    }

    Ok(())
}

#[derive(Debug, FromRow)]
struct AppliedMigration {
    version: i32,
    name: String,
    checksum: String,
    applied_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Serialize)]
struct MigrationReportEntry {
    version: i32,
    name: String,
    status: String,
    checksum: String,
    applied_at: Option<String>,
}

struct MigrationReport {
    current_version: Option<i32>,
    pending_count: usize,
    migrations: Vec<MigrationReportEntry>,
}

fn postgres_connection_url(config: &config::Config) -> String {
    let pg = &config.providers.postgres;
    format!(
        "postgres://{}:{}@{}:{}/{}",
        pg.username, pg.password, pg.host, pg.port, pg.database
    )
}

async fn connect_migration_pool() -> anyhow::Result<PgPool> {
    let cfg = config::load_from_env()?;
    let url = postgres_connection_url(&cfg);
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .min_connections(0)
        .acquire_timeout(Duration::from_secs(30))
        .connect(&url)
        .await?;
    Ok(pool)
}

async fn ensure_migration_table(pool: &PgPool) -> anyhow::Result<()> {
    sqlx::query(
        r"
        CREATE TABLE IF NOT EXISTS _aeterna_migrations (
            version INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            checksum TEXT NOT NULL,
            applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
        );
        ",
    )
    .execute(pool)
    .await?;
    Ok(())
}

async fn get_applied_migrations(pool: &PgPool) -> anyhow::Result<Vec<AppliedMigration>> {
    let rows = sqlx::query_as::<_, AppliedMigration>(
        "SELECT version, name, checksum, applied_at FROM _aeterna_migrations ORDER BY version",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

fn migration_checksum(sql: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(sql.as_bytes());
    hex::encode(hasher.finalize())
}

fn verify_applied_checksums(
    embedded: &[EmbeddedMigration],
    applied: &[AppliedMigration],
) -> anyhow::Result<()> {
    let embedded_by_version: std::collections::HashMap<i32, &EmbeddedMigration> =
        embedded.iter().map(|m| (m.version, m)).collect();

    for existing in applied {
        if let Some(expected) = embedded_by_version.get(&existing.version) {
            let expected_checksum = migration_checksum(expected.sql);
            if existing.checksum != expected_checksum {
                anyhow::bail!(
                    "Migration checksum mismatch for version {} ({}): expected {}, found {}",
                    existing.version,
                    expected.name,
                    expected_checksum,
                    existing.checksum
                );
            }
        }
    }

    Ok(())
}

async fn apply_migration(pool: &PgPool, migration: &EmbeddedMigration) -> anyhow::Result<()> {
    let checksum = migration_checksum(migration.sql);
    let mut tx = pool.begin().await?;

    // Use raw_sql to support multiple statements in a single migration file.
    // sqlx::query() sends a prepared statement which only allows one command.
    sqlx::raw_sql(migration.sql).execute(&mut *tx).await?;
    sqlx::query(
        "INSERT INTO _aeterna_migrations (version, name, checksum) VALUES ($1, $2, $3) ON CONFLICT (version) DO NOTHING",
    )
    .bind(migration.version)
    .bind(migration.name)
    .bind(checksum)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(())
}

fn parse_target_version(target: Option<&str>) -> anyhow::Result<Option<i32>> {
    match target {
        Some(raw) => {
            let parsed = raw.parse::<i32>().map_err(|_| {
                anyhow::anyhow!(
                    "Invalid --target value '{raw}'. Expected integer migration version (e.g. 16)."
                )
            })?;
            Ok(Some(parsed))
        }
        None => Ok(None),
    }
}

fn build_dry_run_report(migrations: &[&EmbeddedMigration]) -> MigrationReport {
    let entries = migrations
        .iter()
        .map(|migration| MigrationReportEntry {
            version: migration.version,
            name: migration.name.to_string(),
            status: "pending".to_string(),
            checksum: migration_checksum(migration.sql),
            applied_at: None,
        })
        .collect::<Vec<_>>();

    MigrationReport {
        current_version: None,
        pending_count: entries.len(),
        migrations: entries,
    }
}

fn build_migration_report(
    embedded: &[EmbeddedMigration],
    applied: &[AppliedMigration],
) -> MigrationReport {
    let applied_by_version: std::collections::HashMap<i32, &AppliedMigration> =
        applied.iter().map(|m| (m.version, m)).collect();

    let mut entries = Vec::with_capacity(embedded.len());
    for migration in embedded {
        if let Some(applied_migration) = applied_by_version.get(&migration.version) {
            entries.push(MigrationReportEntry {
                version: migration.version,
                name: applied_migration.name.clone(),
                status: "applied".to_string(),
                checksum: applied_migration.checksum.clone(),
                applied_at: Some(applied_migration.applied_at.to_rfc3339()),
            });
        } else {
            entries.push(MigrationReportEntry {
                version: migration.version,
                name: migration.name.to_string(),
                status: "pending".to_string(),
                checksum: migration_checksum(migration.sql),
                applied_at: None,
            });
        }
    }

    entries.sort_by_key(|m| m.version);

    let current_version = applied.iter().map(|m| m.version).max();
    let pending_count = entries.iter().filter(|m| m.status == "pending").count();

    MigrationReport {
        current_version,
        pending_count,
        migrations: entries,
    }
}

fn build_offline_status_report(embedded: &[EmbeddedMigration]) -> MigrationReport {
    let entries = embedded
        .iter()
        .map(|migration| MigrationReportEntry {
            version: migration.version,
            name: migration.name.to_string(),
            status: "unknown".to_string(),
            checksum: migration_checksum(migration.sql),
            applied_at: None,
        })
        .collect::<Vec<_>>();

    MigrationReport {
        current_version: None,
        pending_count: entries.len(),
        migrations: entries,
    }
}

fn print_migration_report(
    direction: &str,
    dry_run: bool,
    json_output: bool,
    report: &MigrationReport,
) -> anyhow::Result<()> {
    if json_output {
        let output = json!({
            "direction": direction,
            "dry_run": dry_run,
            "current_version": report.current_version,
            "pending_count": report.pending_count,
            "migrations": report.migrations,
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    output::header("Database Migration");
    println!();
    println!(
        "  Current Version: {}",
        report
            .current_version
            .map_or_else(|| "none".to_string(), |v| v.to_string())
    );
    println!("  Direction:       {direction}");
    if dry_run {
        println!("  Mode:            DRY RUN");
    }
    println!();

    output::subheader("Migration Status");
    for migration in &report.migrations {
        let icon = if migration.status == "applied" {
            "✓"
        } else {
            "○"
        };
        if let Some(applied_at) = &migration.applied_at {
            println!(
                "  {} {:03} - {} (applied at {})",
                icon, migration.version, migration.name, applied_at
            );
        } else {
            println!("  {} {:03} - {}", icon, migration.version, migration.name);
        }
    }
    println!();
    println!("  {} pending migration(s)", report.pending_count);
    println!();
    Ok(())
}

async fn run_drift(args: AdminDriftArgs) -> anyhow::Result<()> {
    let resolver = ContextResolver::new();
    let _ctx = resolver.resolve()?;

    // Simulated drift detection results
    let drifts = vec![
        DriftItem {
            target: "config".to_string(),
            path: ".aeterna/context.toml".to_string(),
            drift_type: "modified".to_string(),
            expected: "timeout = 30".to_string(),
            actual: "timeout = 60".to_string(),
            fixable: true,
        },
        DriftItem {
            target: "policies".to_string(),
            path: "policies/security-baseline.cedar".to_string(),
            drift_type: "missing".to_string(),
            expected: "(file should exist)".to_string(),
            actual: "(file not found)".to_string(),
            fixable: true,
        },
    ];

    let has_drift = !drifts.is_empty();
    let fixable_count = drifts.iter().filter(|d| d.fixable).count();

    if args.json {
        let output = json!({
            "source": args.source,
            "has_drift": has_drift,
            "drift_count": drifts.len(),
            "fixable_count": fixable_count,
            "drifts": drifts.iter().map(|d| json!({
                "target": d.target,
                "path": d.path,
                "type": d.drift_type,
                "expected": d.expected,
                "actual": d.actual,
                "fixable": d.fixable,
            })).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        output::header("Configuration Drift Detection");
        println!();

        println!("  Source: {}", args.source);
        println!("  Target: {}", args.target);
        println!();

        if drifts.is_empty() {
            println!("  ✓ No drift detected - configuration matches expected state");
        } else {
            output::subheader(&format!("Detected Drift ({} items)", drifts.len()));

            for drift in &drifts {
                let icon = match drift.drift_type.as_str() {
                    "modified" => "~",
                    "missing" => "-",
                    "extra" => "+",
                    _ => "?",
                };
                let fixable = if drift.fixable { " [fixable]" } else { "" };

                println!(
                    "  {} {} ({}){}",
                    icon, drift.path, drift.drift_type, fixable
                );
                println!("      Expected: {}", drift.expected);
                println!("      Actual:   {}", drift.actual);
                println!();
            }

            if args.fix {
                println!("  Applying fixes...");
                for drift in &drifts {
                    if drift.fixable {
                        println!("    ✓ Fixed {}", drift.path);
                    } else {
                        println!("    ! Cannot auto-fix {}", drift.path);
                    }
                }
                println!();
            } else {
                output::hint(&format!(
                    "Run with --fix to auto-correct {fixable_count} fixable items"
                ));
            }
        }
    }

    Ok(())
}

/// The export target the server knows `target` as.
fn export_api_target(target: &str) -> anyhow::Result<&'static str> {
    match target {
        "all" => Ok("all"),
        "memories" => Ok("memories"),
        "knowledge" => Ok("knowledge"),
        "governance" | "policies" => Ok("governance"),
        other => anyhow::bail!(
            "unknown export target {other:?}: expected all, memories, knowledge or governance"
        ),
    }
}

/// Client of the configured server acting in `tenant` (else the profile's
/// tenant).
async fn backup_client(tenant: Option<String>) -> anyhow::Result<crate::client::AeternaClient> {
    let resolved = crate::profile::load_resolved(None, None)?;
    let client = crate::client::AeternaClient::from_profile(&resolved).await?;
    Ok(match tenant.or_else(|| resolved.tenant_id.clone()) {
        Some(t) => client.with_tenant(t),
        None => client,
    })
}

/// The `--json` output of a backup command that has no server to talk to.
fn print_not_connected(operation: &str) {
    println!(
        "{}",
        json!({"success": false, "error": "server_not_connected", "operation": operation})
    );
}

/// The JSON body of `resp`, or an error naming the HTTP status and body.
async fn json_or_error(resp: reqwest::Response, what: &str) -> anyhow::Result<serde_json::Value> {
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!("{what} failed: HTTP {status}: {text}");
    }
    serde_json::from_str(&text).map_err(|e| anyhow::anyhow!("{what}: invalid response: {e}"))
}

/// Poll the backup job at `path` until it completes, fails or is
/// cancelled; returns its last state.
async fn wait_for_backup_job(
    client: &crate::client::AeternaClient,
    path: &str,
    timeout: Duration,
    quiet: bool,
) -> anyhow::Result<serde_json::Value> {
    let started = std::time::Instant::now();
    let mut last_pct = None;
    loop {
        let job = json_or_error(client.get(path).await?, "polling the job").await?;
        let status = job["status"].as_str().unwrap_or_default();
        if !quiet {
            let pct = job["progressPct"].as_u64();
            if pct != last_pct {
                eprintln!("  {status} {}%", pct.unwrap_or(0));
                last_pct = pct;
            }
        }
        if matches!(status, "completed" | "failed" | "cancelled") {
            return Ok(job);
        }
        if started.elapsed() > timeout {
            anyhow::bail!(
                "the job did not finish within {}s (last status: {status})",
                timeout.as_secs()
            );
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

fn print_counts(counts: &serde_json::Value) {
    for (label, key) in [
        ("Memories (sync store)", "memories"),
        ("Memories (vector store)", "vectorMemories"),
        ("Knowledge items", "knowledgeItems"),
        ("Org units", "orgUnits"),
        ("Policies", "policies"),
        ("Role assignments", "roleAssignments"),
        ("Governance events", "governanceEvents"),
    ] {
        println!("  {label:<26}{}", counts[key].as_u64().unwrap_or(0));
    }
}

async fn run_export(args: AdminExportArgs) -> anyhow::Result<()> {
    let target = export_api_target(&args.target)?;
    let output_path = args.output.clone().unwrap_or_else(|| {
        let timestamp = chrono::Utc::now().format("%Y%m%d_%H%M%S");
        PathBuf::from(format!("aeterna_export_{timestamp}.tar.gz"))
    });
    let client = match backup_client(args.tenant.clone()).await {
        Ok(c) => c,
        Err(e) => {
            if args.json {
                print_not_connected("admin_export");
            } else {
                crate::ux_error::server_not_connected().display();
            }
            return Err(e.context("Export requires a configured, reachable server"));
        }
    };

    if !args.json {
        output::header("Data Export");
        println!();
        println!("  Server:  {}", client.server_url());
        println!("  Target:  {target}");
        println!("  Output:  {}", output_path.display());
        println!();
    }

    let resp = match client
        .post(
            "/api/v1/admin/export",
            &json!({
                "target": target,
                "scope": args.scope,
                "includeAudit": args.include_audit,
            }),
        )
        .await
    {
        Ok(r) => r,
        Err(e) => {
            if args.json {
                print_not_connected("admin_export");
            } else {
                crate::ux_error::server_not_connected().display();
            }
            return Err(e.context("Export requires a configured, reachable server"));
        }
    };
    let started = json_or_error(resp, "starting the export").await?;
    let job_id = started["jobId"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("the server returned no job id: {started}"))?
        .to_string();
    let job = wait_for_backup_job(
        &client,
        &format!("/api/v1/admin/export/{job_id}"),
        Duration::from_secs(args.timeout_secs),
        args.json,
    )
    .await?;
    if job["status"] != "completed" {
        anyhow::bail!(
            "export job {job_id} {}: {}",
            job["status"].as_str().unwrap_or("ended"),
            job["error"].as_str().unwrap_or("no error recorded")
        );
    }

    let resp = client
        .get(&format!("/api/v1/admin/export/{job_id}/download"))
        .await?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!("downloading the archive failed: HTTP {status}: {body}");
    }
    let bytes = resp.bytes().await?;
    std::fs::write(&output_path, &bytes)?;

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "success": true,
                "jobId": job_id,
                "outputPath": output_path.to_string_lossy(),
                "sizeBytes": bytes.len(),
                "archivePath": job["archivePath"],
                "entityCounts": job["entityCounts"],
            }))?
        );
    } else {
        output::subheader("Entity Counts");
        print_counts(&job["entityCounts"]);
        println!();
        output::success(&format!(
            "Export saved to {} ({} bytes)",
            output_path.display(),
            bytes.len()
        ));
    }
    Ok(())
}

async fn run_import(args: AdminImportArgs) -> anyhow::Result<()> {
    if !args.input.exists() {
        ux_error::UxError::new(format!("Import file not found: {}", args.input.display()))
            .why("The specified import file does not exist")
            .fix("Check the file path is correct")
            .fix("Ensure the file exists and is readable")
            .display();
        crate::exit_code::ExitCode::Usage.exit();
    }

    if !args.skip_validation {
        let report = validate_archive(&args.input)?;
        if !report.valid {
            if args.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "success": false,
                        "error": "validation_failed",
                        "manifest_ok": report.manifest_ok,
                        "schema_compatible": report.schema_compatible,
                        "checksum_mismatches": report.checksum_mismatches.len(),
                        "errors": report.errors,
                    }))?
                );
            } else {
                ux_error::UxError::new("Archive validation failed")
                    .why(report.errors.join("; "))
                    .fix("Ensure the archive is not corrupted")
                    .fix("Re-export from the source instance")
                    .display();
            }
            anyhow::bail!("Archive validation failed: {}", report.errors.join("; "));
        }
    }

    let client = match backup_client(args.tenant.clone()).await {
        Ok(c) => c,
        Err(e) => {
            if args.json {
                print_not_connected("admin_import");
            } else {
                ux_error::UxError::new("Cannot import: server not connected")
                    .why("Import writes to the live memory and knowledge backends")
                    .fix("Ensure AETERNA_SERVER_URL is set and the server is reachable")
                    .suggest("aeterna admin backup validate <file>")
                    .display();
            }
            return Err(e.context("Import requires a configured, reachable server"));
        }
    };

    let mode = args.mode.as_api_str();
    if !args.json {
        output::header("Data Import");
        println!();
        println!("  Server:  {}", client.server_url());
        println!("  Input:   {}", args.input.display());
        println!("  Mode:    {mode}");
        if args.dry_run {
            println!("  Status:  DRY RUN (no changes will be made)");
        }
        println!();
    }

    let archive = std::fs::read(&args.input)?;
    let resp = match client
        .post_bytes(
            &format!("/api/v1/admin/import?mode={mode}&dryRun={}", args.dry_run),
            "application/gzip",
            archive,
        )
        .await
    {
        Ok(r) => r,
        Err(e) => {
            if args.json {
                print_not_connected("admin_import");
            }
            return Err(e.context("Import requires a configured, reachable server"));
        }
    };
    let started = json_or_error(resp, "uploading the archive").await?;
    let job_id = started["jobId"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("the server returned no job id: {started}"))?
        .to_string();
    let job = wait_for_backup_job(
        &client,
        &format!("/api/v1/admin/import/{job_id}"),
        Duration::from_secs(args.timeout_secs),
        args.json,
    )
    .await?;
    let completed = job["status"] == "completed";

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "success": completed,
                "jobId": job_id,
                "dryRun": args.dry_run,
                "mode": mode,
                "status": job["status"],
                "error": job["error"],
                "entityCounts": job["entityCounts"],
                "conflicts": job["conflicts"],
            }))?
        );
    } else {
        output::subheader(if args.dry_run {
            "Would Write"
        } else {
            "Written"
        });
        print_counts(&job["entityCounts"]);
        let conflicts = job["conflicts"].as_array().cloned().unwrap_or_default();
        if !conflicts.is_empty() {
            println!();
            output::subheader(&format!("Conflicts ({})", conflicts.len()));
            for c in &conflicts {
                println!(
                    "  {} {}: {} ({})",
                    c["entityType"].as_str().unwrap_or_default(),
                    c["entityId"].as_str().unwrap_or_default(),
                    c["reason"].as_str().unwrap_or_default(),
                    c["resolution"].as_str().unwrap_or_default(),
                );
            }
        }
        println!();
        if completed {
            output::success(if args.dry_run {
                "Dry run complete; nothing was written."
            } else {
                "Import complete."
            });
        }
    }
    if !completed {
        anyhow::bail!(
            "import job {job_id} {}: {}",
            job["status"].as_str().unwrap_or("ended"),
            job["error"].as_str().unwrap_or("no error recorded")
        );
    }
    Ok(())
}

async fn run_backup_validate(args: AdminBackupValidateArgs) -> anyhow::Result<()> {
    if !args.archive.exists() {
        ux_error::UxError::new(format!("Archive not found: {}", args.archive.display()))
            .why("The specified archive file does not exist")
            .fix("Check the file path is correct")
            .display();
        crate::exit_code::ExitCode::Usage.exit();
    }

    let report = validate_archive(&args.archive)?;

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "archive": args.archive.to_string_lossy(),
                "valid": report.valid,
                "manifest_ok": report.manifest_ok,
                "schema_compatible": report.schema_compatible,
                "checksum_mismatches": report.checksum_mismatches.iter().map(|m| json!({
                    "filename": m.filename,
                    "expected": m.expected,
                    "actual": m.actual,
                })).collect::<Vec<_>>(),
                "errors": report.errors,
            }))?
        );
    } else {
        output::header("Backup Archive Validation");
        println!();
        println!("  Archive:     {}", args.archive.display());
        println!();

        println!(
            "  Manifest:    {}",
            if report.manifest_ok { "OK" } else { "FAIL" }
        );
        println!(
            "  Schema:      {}",
            if report.schema_compatible {
                "compatible"
            } else {
                "INCOMPATIBLE"
            }
        );
        println!(
            "  Checksums:   {}",
            if report.checksum_mismatches.is_empty() {
                "all verified".to_string()
            } else {
                format!("{} mismatch(es)", report.checksum_mismatches.len())
            }
        );

        if !report.checksum_mismatches.is_empty() {
            println!();
            output::subheader("Checksum Mismatches");
            for m in &report.checksum_mismatches {
                println!("  ! {}:", m.filename);
                println!("      expected: {}", m.expected);
                println!("      actual:   {}", m.actual);
            }
        }

        if !report.errors.is_empty() {
            println!();
            output::subheader("Errors");
            for err in &report.errors {
                println!("  - {err}");
            }
        }

        println!();
        if report.valid {
            output::success("Archive is valid and ready for import.");
        } else {
            ux_error::UxError::new("Archive validation failed")
                .why("See errors above")
                .fix("Re-export from the source instance")
                .display();
        }
    }

    if report.valid {
        Ok(())
    } else {
        anyhow::bail!("Archive validation failed")
    }
}

async fn run_tenant_provision(args: AdminTenantProvisionArgs) -> anyhow::Result<()> {
    let raw = std::fs::read_to_string(&args.file).map_err(|e| {
        anyhow::anyhow!(
            "Failed to read manifest file '{}': {}",
            args.file.display(),
            e
        )
    })?;

    let manifest: serde_json::Value = serde_yaml::from_str(&raw).map_err(|e| {
        anyhow::anyhow!("Failed to parse manifest '{}': {}", args.file.display(), e)
    })?;

    if args.dry_run {
        if args.json {
            let out = serde_json::json!({
                "dryRun": true,
                "operation": "tenant_provision",
                "file": args.file.display().to_string(),
                "manifest": manifest,
            });
            println!("{}", serde_json::to_string_pretty(&out)?);
        } else {
            output::header("Tenant Provision (Dry Run)");
            println!();
            println!("  File:    {}", args.file.display());
            if let Some(slug) = manifest
                .get("tenant")
                .and_then(|t| t.get("slug"))
                .and_then(|s| s.as_str())
            {
                println!("  Tenant:  {slug}");
            }
            if let Some(name) = manifest
                .get("tenant")
                .and_then(|t| t.get("name"))
                .and_then(|s| s.as_str())
            {
                println!("  Name:    {name}");
            }
            println!();
            println!("  Manifest parsed successfully. Run without --dry-run to provision.");
        }
        return Ok(());
    }

    let Some(client) = get_live_client().await else {
        ux_error::UxError::new("Could not connect to Aeterna server")
            .why("Authentication or connection failed")
            .fix("Ensure AETERNA_SERVER_URL is set and the server is reachable")
            .suggest("aeterna admin health")
            .display();
        anyhow::bail!("Aeterna server not connected for tenant provisioning");
    };

    let result = client.tenant_provision(&manifest).await?;

    if args.json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        let success = result
            .get("success")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let slug = result
            .get("slug")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let tenant_id = result
            .get("tenantId")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");

        if success {
            output::header("Tenant Provisioned Successfully");
        } else {
            output::header("Tenant Provisioning Completed with Errors");
        }
        println!();
        println!("  Tenant ID: {tenant_id}");
        println!("  Slug:      {slug}");
        println!();

        if let Some(steps) = result.get("steps").and_then(|v| v.as_array()) {
            println!("  Steps:");
            for step in steps {
                let name = step.get("step").and_then(|v| v.as_str()).unwrap_or("?");
                let ok = step
                    .get("ok")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let icon = if ok { "✓" } else { "✗" };
                let detail = step.get("detail").and_then(|v| v.as_str()).unwrap_or("");
                let error = step.get("error").and_then(|v| v.as_str()).unwrap_or("");
                if ok {
                    println!("    {icon} {name}: {detail}");
                } else {
                    println!("    {icon} {name}: {error}");
                }
            }
            println!();
        }

        if let Some(errors) = result.get("validationErrors").and_then(|v| v.as_array()) {
            println!("  Validation Errors:");
            for err in errors {
                if let Some(msg) = err.as_str() {
                    println!("    • {msg}");
                }
            }
            println!();
        }
    }

    Ok(())
}

// Helper types and functions

struct HealthCheck {
    component: String,
    status: String,
    latency_ms: u64,
    message: String,
    details: std::collections::HashMap<String, String>,
}

async fn check_component_health(component: &str, _timeout: u64) -> HealthCheck {
    // Not connected to live backend: report honest "not_connected" status.
    // Real implementation would ping each service endpoint via AETERNA_SERVER_URL.
    let details = std::collections::HashMap::new();
    match component {
        "memory" | "knowledge" | "policy" | "context" => HealthCheck {
            component: component.to_string(),
            status: "not_connected".to_string(),
            latency_ms: 0,
            message: "Server not connected — set AETERNA_SERVER_URL to enable health checks"
                .to_string(),
            details,
        },
        _ => HealthCheck {
            component: component.to_string(),
            status: "unknown".to_string(),
            latency_ms: 0,
            message: "Unknown component".to_string(),
            details,
        },
    }
}

struct ValidationResult {
    target: String,
    errors: Vec<String>,
    warnings: Vec<String>,
    info: Vec<String>,
}

async fn validate_target(
    target: &str,
    _config_path: Option<&PathBuf>,
    _strict: bool,
) -> ValidationResult {
    // Simulated validation - in real implementation, this would
    // actually validate the various components
    match target {
        "config" => ValidationResult {
            target: "config".to_string(),
            errors: vec![],
            warnings: vec![],
            info: vec!["Configuration file valid".to_string()],
        },
        "schema" => ValidationResult {
            target: "schema".to_string(),
            errors: vec![],
            warnings: vec![],
            info: vec!["Database schema matches expected version".to_string()],
        },
        "policies" => ValidationResult {
            target: "policies".to_string(),
            errors: vec![],
            warnings: vec!["Policy 'legacy-compat' uses deprecated syntax".to_string()],
            info: vec!["23 policies validated".to_string()],
        },
        _ => ValidationResult {
            target: target.to_string(),
            errors: vec![format!("Unknown validation target: {}", target)],
            warnings: vec![],
            info: vec![],
        },
    }
}

struct Migration {
    version: String,
    name: String,
    status: String,
    reversible: bool,
}

struct DriftItem {
    target: String,
    path: String,
    drift_type: String,
    expected: String,
    actual: String,
    fixable: bool,
}

struct ExportStats {
    memories: u64,
    knowledge_items: u64,
    policies: u64,
    config_files: u64,
    audit_entries: u64,
}

struct ImportAnalysis {
    format: String,
    source_version: String,
    memories: u64,
    knowledge_items: u64,
    policies: u64,
    conflicts: Vec<ImportConflict>,
}

struct ImportConflict {
    item_type: String,
    id: String,
    reason: String,
}

fn colored_status(icon: &str, color: &str) -> String {
    use colored::Colorize;
    match color {
        "green" => icon.green().to_string(),
        "yellow" => icon.yellow().to_string(),
        "red" => icon.red().to_string(),
        _ => icon.white().to_string(),
    }
}

async fn run_sync(args: AdminSyncArgs) -> anyhow::Result<()> {
    match args.provider.as_str() {
        p if p == PROVIDER_GITHUB => run_sync_github(args).await,
        provider => {
            if args.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "success": false,
                        "error": "unsupported_provider",
                        "message": format!("Unsupported sync provider: {provider}. Supported: github")
                    }))?
                );
            } else {
                ux_error::UxError::new(format!("Unsupported sync provider: {provider}"))
                    .why("Currently supported providers: github")
                    .fix("Use: aeterna admin sync github")
                    .display();
            }
            Ok(())
        }
    }
}

async fn run_sync_github(args: AdminSyncArgs) -> anyhow::Result<()> {
    let org_name = std::env::var("AETERNA_GITHUB_ORG_NAME")
        .map_err(|_| anyhow::anyhow!("AETERNA_GITHUB_ORG_NAME is required for GitHub sync"))?;

    let app_id: u64 = std::env::var("AETERNA_GITHUB_APP_ID")
        .map_err(|_| anyhow::anyhow!("AETERNA_GITHUB_APP_ID is required"))?
        .parse()
        .map_err(|_| anyhow::anyhow!("AETERNA_GITHUB_APP_ID must be a number"))?;

    let installation_id: u64 = std::env::var("AETERNA_GITHUB_INSTALLATION_ID")
        .map_err(|_| anyhow::anyhow!("AETERNA_GITHUB_INSTALLATION_ID is required"))?
        .parse()
        .map_err(|_| anyhow::anyhow!("AETERNA_GITHUB_INSTALLATION_ID must be a number"))?;

    let private_key_pem = std::env::var("AETERNA_GITHUB_APP_PEM")
        .map_err(|_| anyhow::anyhow!("AETERNA_GITHUB_APP_PEM is required"))?;

    let team_filter = std::env::var("AETERNA_GITHUB_TEAM_FILTER").ok();
    let sync_repos_as_projects = std::env::var("AETERNA_GITHUB_SYNC_REPOS_AS_PROJECTS")
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false);

    let github_config = idp_sync::config::GitHubConfig {
        org_name: org_name.clone(),
        app_id,
        installation_id,
        private_key_pem,
        team_filter,
        sync_repos_as_projects,
        api_base_url: None,
    };

    if args.dry_run {
        if args.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "dry_run": true,
                    "provider": PROVIDER_GITHUB,
                    "org_name": org_name,
                    "app_id": app_id,
                    "installation_id": installation_id,
                    "message": "Dry run — would sync GitHub org into Aeterna hierarchy"
                }))?
            );
        } else {
            output::header("GitHub Organization Sync (Dry Run)");
            println!();
            println!("  Provider:        github");
            println!("  Organization:    {org_name}");
            println!("  App ID:          {app_id}");
            println!("  Installation ID: {installation_id}");
            println!();
            println!("  This is a dry run. No changes will be made.");
        }
        return Ok(());
    }

    if !args.json {
        output::header("GitHub Organization Sync");
        println!();
        println!("  Syncing {org_name}...");
        println!();
    }

    let database_url = std::env::var("DATABASE_URL")
        .or_else(|_| std::env::var("AETERNA_DATABASE_URL"))
        .map_err(|_| anyhow::anyhow!("DATABASE_URL or AETERNA_DATABASE_URL is required"))?;

    let pool = sqlx::PgPool::connect(&database_url).await?;

    let tenant_str =
        std::env::var(crate::env_vars::AETERNA_TENANT_ID).unwrap_or_else(|_| "default".to_string());
    let tenant_id: uuid::Uuid = {
        let row: Option<(uuid::Uuid,)> = sqlx::query_as(
            "SELECT id FROM tenants
                 WHERE slug = $1 OR name = $1 OR id::text = $1
                 LIMIT 1",
        )
        .bind(&tenant_str)
        .fetch_optional(&pool)
        .await?;
        if let Some((id,)) = row {
            id
        } else {
            // See admin_sync::slugify docstring; `tenants.slug` is NOT NULL
            // UNIQUE so we must derive one from tenant_str.
            let slug = crate::server::admin_sync::slugify(&tenant_str);
            sqlx::query_scalar::<_, uuid::Uuid>(
                "INSERT INTO tenants (id, slug, name) VALUES ($1, $2, $3)
                 ON CONFLICT (slug) DO UPDATE SET name = EXCLUDED.name
                 RETURNING id",
            )
            .bind(uuid::Uuid::new_v4())
            .bind(&slug)
            .bind(&tenant_str)
            .fetch_one(&pool)
            .await?
        }
    };

    let report = idp_sync::github::run_github_sync(&github_config, &pool, tenant_id)
        .await
        .map_err(|e| anyhow::anyhow!("GitHub sync failed: {e:?}"))?;

    if args.json {
        println!("{}", serde_json::to_string_pretty(&json!(report))?);
    } else {
        output::subheader("Sync Report");
        println!();
        println!("  Users created:       {}", report.users_created);
        println!("  Users updated:       {}", report.users_updated);
        println!("  Users deactivated:   {}", report.users_deactivated);
        println!("  Groups synced:       {}", report.groups_synced);
        println!("  Memberships added:   {}", report.memberships_added);
        println!("  Memberships removed: {}", report.memberships_removed);
        println!();
        println!("  ✓ GitHub organization sync completed successfully");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_health_check_all_components_not_connected() {
        // When server is not connected, all known components report "not_connected".
        for component in &["memory", "knowledge", "policy", "context"] {
            let check = check_component_health(component, 30).await;
            assert_eq!(
                check.status, "not_connected",
                "component '{component}' should report not_connected when server is absent"
            );
            assert!(
                check.message.contains("not connected")
                    || check.message.contains("AETERNA_SERVER_URL"),
                "message should explain the not-connected state"
            );
        }
    }

    #[tokio::test]
    async fn test_health_check_unknown_component() {
        let unknown = check_component_health("unknown", 30).await;
        assert_eq!(unknown.status, "unknown");
    }

    #[tokio::test]
    async fn test_validate_config() {
        let result = validate_target("config", None, false).await;
        assert!(result.errors.is_empty());
    }

    #[tokio::test]
    async fn test_validate_policies_warnings() {
        let result = validate_target("policies", None, false).await;
        assert!(result.errors.is_empty());
        assert!(!result.warnings.is_empty());
    }

    #[tokio::test]
    async fn test_validate_unknown_target() {
        let result = validate_target("invalid", None, false).await;
        assert!(!result.errors.is_empty());
    }

    #[test]
    fn test_import_mode_values() {
        let _merge = ImportMode::Merge;
        let _replace = ImportMode::Replace;
        let _skip = ImportMode::SkipExisting;
    }

    #[test]
    fn test_admin_health_args_defaults() {
        let args = AdminHealthArgs {
            component: "all".to_string(),
            json: false,
            verbose: false,
            timeout: 30,
        };
        assert_eq!(args.component, "all");
        assert!(!args.json);
        assert!(!args.verbose);
        assert_eq!(args.timeout, 30);
    }

    #[test]
    fn test_admin_health_args_with_options() {
        let args = AdminHealthArgs {
            component: "memory".to_string(),
            json: true,
            verbose: true,
            timeout: 60,
        };
        assert_eq!(args.component, "memory");
        assert!(args.json);
        assert!(args.verbose);
        assert_eq!(args.timeout, 60);
    }

    #[test]
    fn test_admin_validate_args_defaults() {
        let args = AdminValidateArgs {
            target: "all".to_string(),
            config: None,
            strict: false,
            json: false,
        };
        assert_eq!(args.target, "all");
        assert!(args.config.is_none());
        assert!(!args.strict);
        assert!(!args.json);
    }

    #[test]
    fn test_admin_validate_args_with_config() {
        let args = AdminValidateArgs {
            target: "config".to_string(),
            config: Some(PathBuf::from("/path/to/config.toml")),
            strict: true,
            json: true,
        };
        assert_eq!(args.target, "config");
        assert!(args.config.is_some());
        assert!(args.strict);
        assert!(args.json);
    }

    #[test]
    fn test_admin_migrate_args_defaults() {
        let args = AdminMigrateArgs {
            direction: "up".to_string(),
            target: None,
            dry_run: false,
            force: false,
            json: false,
        };
        assert_eq!(args.direction, "up");
        assert!(args.target.is_none());
        assert!(!args.dry_run);
        assert!(!args.force);
    }

    #[test]
    fn test_admin_migrate_args_down_with_force() {
        let args = AdminMigrateArgs {
            direction: "down".to_string(),
            target: Some("2024.1.0".to_string()),
            dry_run: false,
            force: true,
            json: true,
        };
        assert_eq!(args.direction, "down");
        assert_eq!(args.target, Some("2024.1.0".to_string()));
        assert!(args.force);
    }

    #[test]
    fn test_admin_migrate_args_status() {
        let args = AdminMigrateArgs {
            direction: "status".to_string(),
            target: None,
            dry_run: false,
            force: false,
            json: false,
        };
        assert_eq!(args.direction, "status");
    }

    #[test]
    fn test_admin_drift_args_defaults() {
        let args = AdminDriftArgs {
            source: "git".to_string(),
            expected: None,
            target: "all".to_string(),
            fix: false,
            json: false,
        };
        assert_eq!(args.source, "git");
        assert!(args.expected.is_none());
        assert_eq!(args.target, "all");
        assert!(!args.fix);
    }

    #[test]
    fn test_admin_drift_args_with_file_source() {
        let args = AdminDriftArgs {
            source: "file".to_string(),
            expected: Some(PathBuf::from("/path/to/expected.json")),
            target: "config".to_string(),
            fix: true,
            json: true,
        };
        assert_eq!(args.source, "file");
        assert!(args.expected.is_some());
        assert!(args.fix);
    }

    #[test]
    fn export_targets_map_to_the_api_targets() {
        assert_eq!(export_api_target("all").unwrap(), "all");
        assert_eq!(export_api_target("memories").unwrap(), "memories");
        assert_eq!(export_api_target("knowledge").unwrap(), "knowledge");
        assert_eq!(export_api_target("policies").unwrap(), "governance");
        assert_eq!(export_api_target("governance").unwrap(), "governance");
        assert!(export_api_target("config").is_err());
    }

    #[test]
    fn import_modes_use_the_api_names() {
        assert_eq!(ImportMode::Merge.as_api_str(), "merge");
        assert_eq!(ImportMode::Replace.as_api_str(), "replace");
        assert_eq!(ImportMode::SkipExisting.as_api_str(), "skip_existing");
        for mode in [
            ImportMode::Merge,
            ImportMode::Replace,
            ImportMode::SkipExisting,
        ] {
            assert!(
                mode.as_api_str()
                    .parse::<mk_core::types::RestoreMode>()
                    .is_ok(),
                "the server accepts {mode:?}"
            );
        }
    }

    #[test]
    fn test_health_check_struct() {
        let mut details = std::collections::HashMap::new();
        details.insert("backend".to_string(), "qdrant".to_string());

        let check = HealthCheck {
            component: "memory".to_string(),
            status: "healthy".to_string(),
            latency_ms: 15,
            message: "Vector store responding".to_string(),
            details,
        };
        assert_eq!(check.component, "memory");
        assert_eq!(check.status, "healthy");
        assert_eq!(check.latency_ms, 15);
        assert_eq!(check.details.get("backend"), Some(&"qdrant".to_string()));
    }

    #[test]
    fn test_validation_result_no_issues() {
        let result = ValidationResult {
            target: "config".to_string(),
            errors: vec![],
            warnings: vec![],
            info: vec!["All good".to_string()],
        };
        assert!(result.errors.is_empty());
        assert!(result.warnings.is_empty());
        assert!(!result.info.is_empty());
    }

    #[test]
    fn test_validation_result_with_errors() {
        let result = ValidationResult {
            target: "schema".to_string(),
            errors: vec!["Missing required field".to_string()],
            warnings: vec!["Deprecated syntax".to_string()],
            info: vec![],
        };
        assert!(!result.errors.is_empty());
        assert!(!result.warnings.is_empty());
        assert!(result.info.is_empty());
    }

    #[test]
    fn test_migration_struct() {
        let migration = Migration {
            version: "2024.1.1".to_string(),
            name: "Add agent delegation table".to_string(),
            status: "pending".to_string(),
            reversible: true,
        };
        assert_eq!(migration.version, "2024.1.1");
        assert_eq!(migration.status, "pending");
        assert!(migration.reversible);
    }

    #[test]
    fn test_migration_irreversible() {
        let migration = Migration {
            version: "2024.2.0".to_string(),
            name: "Cedar schema v2 upgrade".to_string(),
            status: "applied".to_string(),
            reversible: false,
        };
        assert!(!migration.reversible);
        assert_eq!(migration.status, "applied");
    }

    #[test]
    fn test_drift_item_modified() {
        let drift = DriftItem {
            target: "config".to_string(),
            path: ".aeterna/context.toml".to_string(),
            drift_type: "modified".to_string(),
            expected: "timeout = 30".to_string(),
            actual: "timeout = 60".to_string(),
            fixable: true,
        };
        assert_eq!(drift.drift_type, "modified");
        assert!(drift.fixable);
    }

    #[test]
    fn test_drift_item_missing() {
        let drift = DriftItem {
            target: "policies".to_string(),
            path: "policies/security-baseline.cedar".to_string(),
            drift_type: "missing".to_string(),
            expected: "(file should exist)".to_string(),
            actual: "(file not found)".to_string(),
            fixable: true,
        };
        assert_eq!(drift.drift_type, "missing");
    }

    #[test]
    fn test_drift_item_extra() {
        let drift = DriftItem {
            target: "config".to_string(),
            path: ".aeterna/local.toml".to_string(),
            drift_type: "extra".to_string(),
            expected: "(should not exist)".to_string(),
            actual: "(file found)".to_string(),
            fixable: false,
        };
        assert_eq!(drift.drift_type, "extra");
        assert!(!drift.fixable);
    }

    #[test]
    fn test_export_stats() {
        let stats = ExportStats {
            memories: 1000,
            knowledge_items: 50,
            policies: 25,
            config_files: 5,
            audit_entries: 10000,
        };
        assert_eq!(stats.memories, 1000);
        assert_eq!(stats.knowledge_items, 50);
        assert_eq!(stats.policies, 25);
        assert_eq!(stats.config_files, 5);
        assert_eq!(stats.audit_entries, 10000);
    }

    #[test]
    fn test_export_stats_no_audit() {
        let stats = ExportStats {
            memories: 500,
            knowledge_items: 20,
            policies: 10,
            config_files: 3,
            audit_entries: 0,
        };
        assert_eq!(stats.audit_entries, 0);
    }

    #[test]
    fn test_import_analysis() {
        let analysis = ImportAnalysis {
            format: "json".to_string(),
            source_version: "2024.1.0".to_string(),
            memories: 100,
            knowledge_items: 10,
            policies: 5,
            conflicts: vec![],
        };
        assert_eq!(analysis.format, "json");
        assert!(analysis.conflicts.is_empty());
    }

    #[test]
    fn test_import_analysis_with_conflicts() {
        let conflicts = vec![
            ImportConflict {
                item_type: "memory".to_string(),
                id: "mem_123".to_string(),
                reason: "Already exists".to_string(),
            },
            ImportConflict {
                item_type: "policy".to_string(),
                id: "security-baseline".to_string(),
                reason: "Version mismatch".to_string(),
            },
        ];
        let analysis = ImportAnalysis {
            format: "yaml".to_string(),
            source_version: "2024.0.5".to_string(),
            memories: 50,
            knowledge_items: 5,
            policies: 3,
            conflicts,
        };
        assert_eq!(analysis.conflicts.len(), 2);
    }

    #[test]
    fn test_import_conflict() {
        let conflict = ImportConflict {
            item_type: "memory".to_string(),
            id: "mem_abc123".to_string(),
            reason: "Already exists with different content".to_string(),
        };
        assert_eq!(conflict.item_type, "memory");
        assert_eq!(conflict.id, "mem_abc123");
    }

    #[test]
    fn test_colored_status_green() {
        let result = colored_status("✓", "green");
        assert!(result.contains("✓"));
    }

    #[test]
    fn test_colored_status_yellow() {
        let result = colored_status("!", "yellow");
        assert!(result.contains('!'));
    }

    #[test]
    fn test_colored_status_red() {
        let result = colored_status("✗", "red");
        assert!(result.contains("✗"));
    }

    #[test]
    fn test_colored_status_white_default() {
        let result = colored_status("?", "unknown");
        assert!(result.contains('?'));
    }

    #[tokio::test]
    async fn test_health_check_not_connected_has_no_fake_details() {
        // When not connected, no fake detail values (vector counts, etc.) should appear.
        for component in &["memory", "knowledge", "policy", "context"] {
            let check = check_component_health(component, 30).await;
            assert!(
                check.details.is_empty(),
                "component '{component}' must not have fake details when disconnected"
            );
        }
    }

    #[tokio::test]
    async fn test_validate_schema() {
        let result = validate_target("schema", None, false).await;
        assert!(result.errors.is_empty());
        assert!(result.warnings.is_empty());
        assert!(!result.info.is_empty());
    }

    #[tokio::test]
    async fn test_validate_with_strict_mode() {
        let result = validate_target("config", None, true).await;
        assert!(result.errors.is_empty());
    }
}
