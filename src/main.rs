//! dataforseo-proxy — a self-hosted DataForSEO gateway (plan §1, §9 Phase 0).
//!
//! Phase 0 walking skeleton: one sandbox endpoint, credential injection,
//! stored responses, replay on a repeated request. Budgets, ledger,
//! reconciliation, backup and deployment are later phases.

use dataforseo_proxy::{config, http, ledger, reconcile, store, upstream};

use std::{path::Path, path::PathBuf, process::ExitCode, sync::Arc};

use config::{ConfigError, Settings};

const USAGE: &str = "\
dataforseo-proxy

USAGE:
    dataforseo-proxy serve [--config FILE] [--db FILE] [--bind ADDR]
    dataforseo-proxy check-config [--config FILE]

Credential files are named by DFS_LOGIN_FILE and DFS_PASSWORD_FILE (plan §11).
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
    let (subcommand, rest): (&str, &[String]) = match args.split_first() {
        Some((first, rest)) if first == "serve" || first == "check-config" => {
            (first.as_str(), rest)
        }
        Some((other, _)) if other.starts_with('-') => ("serve", args), // flags imply serve
        Some((other, _)) => {
            return Err(RunError::Usage(format!(
                "unknown command {other}; expected serve or check-config"
            )));
        }
        None => ("serve", &[]),
    };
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

        // Reconciliation at startup and every 6 hours, and the credential
        // watch (plan §6.2, EC-09). It runs beside the server.
        tokio::spawn(reconcile::maintain(
            reconcile::Reconciler::new(upstream.clone(), ledger.clone()),
            credential_files,
            reconcile::Schedule::default(),
        ));

        let state = http::AppState {
            store,
            ledger,
            upstream,
            endpoints: Arc::new(endpoint_routes),
            inflight: Arc::new(http::KeyLocks::default()),
            upstream_gate: http::UpstreamGate::default(),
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
