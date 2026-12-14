//! dataforseo-proxy — a self-hosted DataForSEO gateway (plan §1, §9 Phase 0).
//!
//! Phase 0 walking skeleton: one sandbox endpoint, credential injection,
//! stored responses, replay on a repeated request. Budgets, ledger,
//! reconciliation, backup and deployment are later phases.

use dataforseo_proxy::{backup, config, http, ledger, reconcile, store, upstream};

use std::{path::Path, path::PathBuf, process::ExitCode, sync::Arc};

use config::{ConfigError, Settings};

const USAGE: &str = "\
dataforseo-proxy

USAGE:
    dataforseo-proxy serve [--config FILE] [--db FILE] [--bind ADDR]
    dataforseo-proxy check-config [--config FILE]
    dataforseo-proxy restore --to PATH [--config FILE]
    dataforseo-proxy --version

Credential files are named by DFS_LOGIN_FILE and DFS_PASSWORD_FILE (plan §11);
bucket signing files by DFS_S3_ACCESS_KEY_FILE and DFS_S3_SECRET_KEY_FILE
(plan §13.3). Secrets travel by reference: file names, never values.
";

/// Exit codes (plan §14.3): 0 success, 1 failure, 2 usage or configuration.
#[derive(Debug)]
enum RunError {
    Usage(String),
    Config(ConfigError),
    Failed(String),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::Usage(msg) => write!(f, "usage error: {msg}"),
            RunError::Config(e) => write!(f, "configuration error: {e}"),
            RunError::Failed(msg) => write!(f, "{msg}"),
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            if let RunError::Usage(_) = e {
                eprint!("{USAGE}");
            }
            eprintln!("error: {e}");
            e.exit_code()
        }
    }
}

impl RunError {
    fn exit_code(&self) -> ExitCode {
        match self {
            RunError::Usage(_) | RunError::Config(_) => ExitCode::from(2),
            RunError::Failed(_) => ExitCode::from(1),
        }
    }
}

struct Flags {
    config: Option<PathBuf>,
    db: PathBuf,
    bind: Option<String>,
}

fn parse_flags(args: &[String], subcommand: &str) -> Result<Flags, RunError> {
    let default_db = std::env::var("DFS_DB_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("dataforseo-proxy.db"));
    let mut flags = Flags {
        config: None,
        db: default_db,
        bind: None,
    };
    let mut i = 0;
    while i < args.len() {
        let value = |i: &mut usize, name: &str| -> Result<String, RunError> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| RunError::Usage(format!("{subcommand}: {name} needs a value")))
        };
        match args[i].as_str() {
            "--config" => flags.config = Some(PathBuf::from(value(&mut i, "--config")?)),
            "--db" => flags.db = PathBuf::from(value(&mut i, "--db")?),
            "--bind" => flags.bind = Some(value(&mut i, "--bind")?),
            other => {
                return Err(RunError::Usage(format!(
                    "{subcommand}: unknown flag {other}"
                )));
            }
        }
        i += 1;
    }
    Ok(flags)
}

fn load_settings(flags: &Flags) -> Result<Settings, RunError> {
    let mut settings = match &flags.config {
        Some(path) => {
            let text = std::fs::read_to_string(path).map_err(|e| {
                RunError::Config(ConfigError(format!("cannot read {}: {e}", path.display())))
            })?;
            Settings::from_toml(&text).map_err(RunError::Config)?
        }
        None => Settings::default(),
    };
    settings
        .apply_env_overrides(&config::RealEnv)
        .map_err(RunError::Config)?;
    if let Some(bind) = &flags.bind {
        settings.server.bind = bind.clone();
    }
    settings.validate().map_err(RunError::Config)?;
    Ok(settings)
}

fn run(args: &[String]) -> Result<(), RunError> {
    // `--version` (plan §13.1): the version the image reports must be the
    // VERSION the image was tagged with, so the Dockerfile compares the two
    // at build time and the running service reports the same value from
    // /v1/status.
    if args.iter().any(|arg| arg == "--version") {
        println!("dataforseo-proxy {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let (subcommand, rest): (&str, &[String]) = match args.split_first() {
        Some((first, rest))
            if first == "serve" || first == "check-config" || first == "restore" =>
        {
            (first.as_str(), rest)
        }
        Some((other, _)) if other.starts_with('-') => ("serve", args), // flags imply serve
        Some((other, _)) => {
            return Err(RunError::Usage(format!(
                "unknown command {other}; expected serve, check-config or restore"
            )));
        }
        None => ("serve", &[]),
    };

    if subcommand == "restore" {
        return restore_command(rest);
    }

    let flags = parse_flags(rest, subcommand)?;
    let settings = load_settings(&flags)?;

    match subcommand {
        "check-config" => {
            println!("configuration is valid");
            println!("server.bind = {}", settings.server.bind);
            println!("reuse.default_days = {}", settings.reuse.default_days);
            println!("upstream.sandbox_base = {}", settings.upstream.sandbox_base);
            println!("upstream.live_base = {}", settings.upstream.live_base);
            println!(
                "budget.account_monthly_usd = {}",
                usd_or_question(&settings.budget.account_monthly_usd)
            );
            println!(
                "budget.project_monthly_usd = {}",
                usd_or_question(&settings.budget.project_monthly_usd)
            );
            if settings.budget.projects.is_empty() {
                println!("budget.projects: (none)");
            } else {
                println!("budget.projects:");
                for (name, amount) in &settings.budget.projects {
                    println!("  {name} = {}", usd_or_question(amount));
                }
            }
            println!("endpoints ({}):", settings.endpoint.len());
            for ep in &settings.endpoint {
                let kind = match ep.max_cost() {
                    Ok(cost) if cost.is_paid() => "paid",
                    Ok(_) => "free",
                    Err(_) => "invalid",
                };
                println!(
                    "  {} max_cost_usd={} ({kind})",
                    ep.path,
                    usd_or_question(&ep.max_cost_usd)
                );
            }
            // The credential is only checked for readability, never printed.
            println!("DFS_LOGIN_FILE {}", env_file_state("DFS_LOGIN_FILE"));
            println!("DFS_PASSWORD_FILE {}", env_file_state("DFS_PASSWORD_FILE"));
            match settings.backup.target() {
                Some(target) => println!(
                    "backup: configured (bucket {}, region {}, prefix {})",
                    target.bucket, target.region, target.prefix
                ),
                None => println!("backup: not configured"),
            }
            println!("import.enabled = {}", settings.import.enabled);
            Ok(())
        }
        _ => serve(&flags, settings),
    }
}

/// A configured dollar amount rendered as `0.050000`; `?` when it does not
/// parse (check-config still reports the value, validation names the key).
fn usd_or_question(text: &str) -> String {
    text.parse::<dataforseo_proxy::money::MicroUsd>()
        .map(|m| m.to_usd_string())
        .unwrap_or_else(|_| "?".to_string())
}

/// Readability of a credential file path from the environment, for
/// `check-config`. Names only the state, never the path's contents.
fn env_file_state(key: &str) -> &'static str {
    match std::env::var(key) {
        Err(_) => "is not set",
        Ok(path) => {
            if std::fs::metadata(path).is_ok() {
                "is set"
            } else {
                "is set but unreadable"
            }
        }
    }
}

fn serve(flags: &Flags, settings: Settings) -> Result<(), RunError> {
    // The snapshot store is built before anything opens the database: the
    // startup restore (EC-13) may need it. Signing values come only from the
    // env-named files; an unreadable file is invalid configuration (§13.1).
    let backup_store = build_backup_store(&settings)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| RunError::Failed(format!("cannot start tokio runtime: {e}")))?;

    runtime.block_on(async move {
        // The credential lives only in `upstream` memory (§8.3 invariant 4).
        // The service starts without it and stored answers keep working
        // (EC-09); paid calls then return 503 credential_invalid.
        let upstream = upstream::Upstream::new(
            settings.upstream.sandbox_base.clone(),
            settings.upstream.live_base.clone(),
            None,
        )
        .map_err(|e| RunError::Failed(format!("cannot build upstream client: {e}")))?;
        let credential_files = std::env::var_os("DFS_LOGIN_FILE")
            .zip(std::env::var_os("DFS_PASSWORD_FILE"))
            .map(|(login, password)| (PathBuf::from(login), PathBuf::from(password)));
        match &credential_files {
            Some((login, password)) => {
                if let Err(e) = upstream.reload_credential(login, password) {
                    eprintln!("warning: {e}; upstream calls will return 503 credential_invalid");
                }
            }
            None => eprintln!(
                "warning: DFS_LOGIN_FILE and DFS_PASSWORD_FILE are not set; \
                 upstream calls will return 503 credential_invalid"
            ),
        }
        // One process is the only writer (plan §6.3): a second instance on
        // the same database refuses to start.
        let exclusive_lock = ledger::ExclusiveLock::acquire(&flags.db).map_err(RunError::Failed)?;
        // EC-13 (plan §8.1, §8.2): with a missing or corrupt database,
        // restore the newest snapshot before anything opens it. An empty
        // bucket starts empty; an unreachable bucket is fatal (exit 1), the
        // supervisor retries — starting empty would forget this month's
        // spend. Without backup configured this only quick-checks the file.
        match backup::ensure_database(&flags.db, backup_store.as_ref()).await {
            Ok(backup::StartupOutcome::Restored(key)) => {
                eprintln!("startup: database was missing; restored snapshot {key}");
            }
            Ok(backup::StartupOutcome::StartedEmpty) => {
                eprintln!("startup: no database and no snapshot to restore; starting empty");
            }
            Ok(backup::StartupOutcome::Present) => {}
            Err(e) => return Err(RunError::Failed(format!("startup: {e}"))),
        }
        let store = store::Store::open(&flags.db, settings.reuse.default_days).map_err(|e| {
            RunError::Failed(format!("cannot open database {}: {e}", flags.db.display()))
        })?;
        let budgets = ledger::Budgets::from_settings(&settings.budget)
            .map_err(|e| RunError::Config(config::ConfigError(format!("budget: {e}"))))?;
        let ledger = ledger::Ledger::new(store.db(), budgets);
        // Crash recovery (plan §8.2): reservations left by a killed process
        // become `unknown` and still count in full until reconciliation.
        match ledger.convert_leftover_reservations() {
            Ok(0) => {}
            Ok(n) => eprintln!(
                "startup: converted {n} leftover reservation(s) to unknown; \
                 reconciliation will correct them"
            ),
            Err(e) => {
                return Err(RunError::Failed(format!(
                    "cannot convert leftover reservations: {e}"
                )));
            }
        }
        let endpoint_routes = settings.endpoint_routes().map_err(RunError::Config)?;

        // EC-12: on a nearly full disk the 16 MiB probe write fails and the
        // service starts in stored-answers-only mode — stored answers keep
        // working, and paid calls are refused until a write succeeds.
        let db_dir = flags
            .db
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        if let Err(e) = store::storage_writable(&db_dir, store::STORAGE_PROBE_BYTES) {
            eprintln!(
                "warning: storage probe write of {} bytes failed ({e}); \
                 starting in stored-answers-only mode",
                store::STORAGE_PROBE_BYTES
            );
            store.mark_storage_failed();
        }

        // `/v1/status` and `/metrics` read the reconciliation stamp and the
        // EC-03 counter from here (plan §13.3, §8.1).
        let reconcile_metrics = Arc::new(reconcile::ReconcileMetrics::default());
        let proxy_metrics = Arc::new(http::ProxyMetrics::default());

        // Reconciliation at startup and every 6 hours, and the credential
        // watch (plan §6.2, EC-09). It runs beside the server.
        tokio::spawn(reconcile::maintain(
            reconcile::Reconciler::new(upstream.clone(), ledger.clone()),
            credential_files,
            reconcile::Schedule::default(),
            Arc::clone(&reconcile_metrics),
        ));

        // The backup cycle: 5 minutes after start, then every 6 hours
        // (plan §13.3). Failures are logged and retried at the next slot.
        let backup_metrics = Arc::new(backup::BackupMetrics::default());
        if let Some(object_store) = backup_store {
            let service = backup::BackupService::new(
                store.db(),
                object_store,
                db_dir.clone(),
                Arc::clone(&backup_metrics),
            );
            tokio::spawn(backup::run_forever(service));
        }

        let state = http::AppState {
            store,
            ledger,
            upstream,
            endpoints: Arc::new(endpoint_routes),
            inflight: Arc::new(http::KeyLocks::default()),
            upstream_gate: http::UpstreamGate::default(),
            backup_metrics,
            reconcile_metrics: Arc::clone(&reconcile_metrics),
            metrics: proxy_metrics,
            import_enabled: settings.import.enabled,
        };
        let listener = tokio::net::TcpListener::bind(&settings.server.bind)
            .await
            .map_err(|e| RunError::Failed(format!("cannot bind {}: {e}", settings.server.bind)))?;
        eprintln!(
            "listening on {}",
            listener
                .local_addr()
                .map_err(|e| RunError::Failed(format!("cannot read bound address: {e}")))?
        );
        // The exclusive lock is held for the process lifetime.
        let _hold_lock = exclusive_lock;
        axum::serve(listener, http::router(state))
            .await
            .map_err(|e| RunError::Failed(format!("server stopped: {e}")))
    })
}

/// The snapshot store when `[backup]` is configured, `None` otherwise
/// (plan §13.3). The signing files are read here, once; their values stay in
/// wiped memory inside [`backup::S3Credentials`].
fn build_backup_store(
    settings: &Settings,
) -> Result<Option<Arc<dyn backup::ObjectStore>>, RunError> {
    let Some(target) = settings.backup.target() else {
        return Ok(None);
    };
    let signing = backup::S3Credentials::from_env_files().map_err(|e| {
        RunError::Config(config::ConfigError(format!(
            "backup: {e}; name the signing files with DFS_S3_ACCESS_KEY_FILE \
             and DFS_S3_SECRET_KEY_FILE"
        )))
    })?;
    let store = backup::S3ObjectStore::new(
        &target.endpoint_url,
        &target.bucket,
        &target.region,
        &target.prefix,
        signing,
    )
    .map_err(|e| RunError::Config(config::ConfigError(format!("backup: {e}"))))?;
    Ok(Some(Arc::new(store)))
}

/// `dataforseo-proxy restore --to PATH` (plan §13.3, §14.3): download the
/// newest snapshot, verify it, and write it to PATH. Refuses to overwrite an
/// existing file. Exit 0 restored; 1 failed; 2 usage or configuration.
fn restore_command(args: &[String]) -> Result<(), RunError> {
    let mut config: Option<PathBuf> = None;
    let mut to: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => {
                i += 1;
                config = Some(PathBuf::from(args.get(i).ok_or_else(|| {
                    RunError::Usage("restore: --config needs a value".to_string())
                })?));
            }
            "--to" => {
                i += 1;
                to = Some(PathBuf::from(args.get(i).ok_or_else(|| {
                    RunError::Usage("restore: --to needs a value".to_string())
                })?));
            }
            other => {
                return Err(RunError::Usage(format!("restore: unknown flag {other}")));
            }
        }
        i += 1;
    }
    let Some(to) = to else {
        return Err(RunError::Usage(
            "restore: --to PATH is required".to_string(),
        ));
    };

    let settings = match &config {
        Some(path) => {
            let text = std::fs::read_to_string(path).map_err(|e| {
                RunError::Config(ConfigError(format!("cannot read {}: {e}", path.display())))
            })?;
            Settings::from_toml(&text).map_err(RunError::Config)?
        }
        None => Settings::default(),
    };
    let mut settings = settings;
    settings
        .apply_env_overrides(&config::RealEnv)
        .map_err(RunError::Config)?;
    settings.validate().map_err(RunError::Config)?;
    let Some(target) = settings.backup.target() else {
        return Err(RunError::Config(ConfigError(
            "restore: no [backup] is configured; set backup.endpoint_url and \
             backup.bucket"
                .to_string(),
        )));
    };
    let signing = backup::S3Credentials::from_env_files().map_err(|e| {
        RunError::Config(config::ConfigError(format!(
            "backup: {e}; name the signing files with DFS_S3_ACCESS_KEY_FILE \
             and DFS_S3_SECRET_KEY_FILE"
        )))
    })?;
    let store = backup::S3ObjectStore::new(
        &target.endpoint_url,
        &target.bucket,
        &target.region,
        &target.prefix,
        signing,
    )
    .map_err(|e| RunError::Config(config::ConfigError(format!("backup: {e}"))))?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| RunError::Failed(format!("cannot start tokio runtime: {e}")))?;
    runtime.block_on(async move {
        let object_store: std::sync::Arc<dyn backup::ObjectStore> = std::sync::Arc::new(store);
        let key = backup::restore_newest(&object_store, &to)
            .await
            .map_err(|e| RunError::Failed(format!("restore failed: {e}")))?;
        println!("restored snapshot {key} to {}", to.display());
        Ok(())
    })
}
