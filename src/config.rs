//! Load and validate TOML configuration; reject unknown keys (plan §6.1, §13.1).
//!
//! Precedence: built-in defaults, then the TOML file given with `--config`,
//! then `DFS_*` environment variables, then explicit command-line flags.
//! Invalid configuration stops startup with the key name.
//!
//! The first endpoint list is §13.1's: eight paid endpoints ($0.15 unless
//! noted) and the free `appendix/user_data`, which is never stored. Paid
//! endpoints have a maximum cost; the proxy refuses to spend more than it
//! on one call. Money parsing lives in [`crate::money`].

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::money::MicroUsd;

pub const DEFAULT_BIND: &str = "0.0.0.0:8080";
pub const DEFAULT_REUSE_DAYS: u64 = 30;
pub const DEFAULT_SANDBOX_BASE: &str = "https://sandbox.dataforseo.com";
/// The live API host. Fixed in production (plan §11); overridable so tests
/// can point both upstream hosts at a local fake.
pub const DEFAULT_LIVE_BASE: &str = "https://api.dataforseo.com";
pub const DEFAULT_ACCOUNT_MONTHLY_USD: &str = "50";
pub const DEFAULT_PROJECT_MONTHLY_USD: &str = "10";

/// Plan §13.1: the first endpoint list, all with a 30-day reuse window.
/// Paid, $0.15 unless noted; `appendix/user_data` is free and never stored.
fn default_endpoints() -> Vec<EndpointSettings> {
    let paid: &[(&str, &str)] = &[
        ("/v3/serp/google/organic/live/advanced", "0.05"),
        ("/v3/keywords_data/google_ads/search_volume/live", "0.15"),
        ("/v3/dataforseo_labs/google/keyword_ideas/live", "0.15"),
        (
            "/v3/dataforseo_labs/google/keyword_suggestions/live",
            "0.15",
        ),
        ("/v3/dataforseo_labs/google/keyword_overview/live", "0.15"),
        ("/v3/dataforseo_labs/google/ranked_keywords/live", "0.15"),
        (
            "/v3/dataforseo_labs/google/bulk_traffic_estimation/live",
            "0.15",
        ),
        (
            "/v3/dataforseo_labs/google/domain_rank_overview/live",
            "0.15",
        ),
    ];
    let mut list: Vec<EndpointSettings> = paid
        .iter()
        .map(|(path, max_cost)| EndpointSettings {
            path: (*path).to_string(),
            max_cost_usd: (*max_cost).to_string(),
        })
        .collect();
    list.push(EndpointSettings {
        path: "/v3/appendix/user_data".to_string(),
        max_cost_usd: "0".to_string(),
    });
    list
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    #[serde(default = "default_server")]
    pub server: ServerSettings,
    #[serde(default = "default_budget")]
    pub budget: BudgetSettings,
    #[serde(default = "default_reuse")]
    pub reuse: ReuseSettings,
    #[serde(default = "default_upstream")]
    pub upstream: UpstreamSettings,
    #[serde(default)]
    pub backup: BackupSettings,
    #[serde(default = "default_import")]
    pub import: ImportSettings,
    #[serde(default = "default_endpoints")]
    pub endpoint: Vec<EndpointSettings>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerSettings {
    #[serde(default = "default_bind")]
    pub bind: String,
}

fn default_bind() -> String {
    DEFAULT_BIND.to_string()
}

fn default_server() -> ServerSettings {
    ServerSettings {
        bind: default_bind(),
    }
}

/// Monthly budgets (plan §13.1). Amounts are decimal strings so no editor
/// or parser can turn them into floats; they are parsed into integer
/// micro-dollars by [`crate::money`]. `projects` holds overrides per
/// caller-declared project name; every other name uses the default.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetSettings {
    #[serde(default = "default_account_monthly")]
    pub account_monthly_usd: String,
    #[serde(default = "default_project_monthly")]
    pub project_monthly_usd: String,
    #[serde(default)]
    pub projects: BTreeMap<String, String>,
}

fn default_account_monthly() -> String {
    DEFAULT_ACCOUNT_MONTHLY_USD.to_string()
}

fn default_project_monthly() -> String {
    DEFAULT_PROJECT_MONTHLY_USD.to_string()
}

fn default_budget() -> BudgetSettings {
    BudgetSettings {
        account_monthly_usd: default_account_monthly(),
        project_monthly_usd: default_project_monthly(),
        projects: BTreeMap::new(),
    }
}

impl BudgetSettings {
    /// The account-wide monthly budget.
    pub fn account(&self) -> Result<MicroUsd, crate::money::MoneyError> {
        MicroUsd::from_config_decimal(&self.account_monthly_usd)
    }

    /// The monthly budget for a project: its override, or the default.
    /// `external` has no budget entry; spend under that name belongs to the
    /// account budget only (plan §6.2).
    pub fn for_project(&self, name: &str) -> Result<MicroUsd, crate::money::MoneyError> {
        match self.projects.get(name) {
            Some(text) => MicroUsd::from_config_decimal(text),
            None => self.default_project(),
        }
    }

    /// The default project budget.
    pub fn default_project(&self) -> Result<MicroUsd, crate::money::MoneyError> {
        MicroUsd::from_config_decimal(&self.project_monthly_usd)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReuseSettings {
    #[serde(default = "default_reuse_days")]
    pub default_days: u64,
}

fn default_reuse_days() -> u64 {
    DEFAULT_REUSE_DAYS
}

fn default_reuse() -> ReuseSettings {
    ReuseSettings {
        default_days: default_reuse_days(),
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpstreamSettings {
    #[serde(default = "default_sandbox_base")]
    pub sandbox_base: String,
    #[serde(default = "default_live_base")]
    pub live_base: String,
}

fn default_sandbox_base() -> String {
    DEFAULT_SANDBOX_BASE.to_string()
}

fn default_live_base() -> String {
    DEFAULT_LIVE_BASE.to_string()
}

fn default_upstream() -> UpstreamSettings {
    UpstreamSettings {
        sandbox_base: default_sandbox_base(),
        live_base: default_live_base(),
    }
}

/// Snapshot storage (plan §13.3). Backup is **configured** when
/// `endpoint_url` and `bucket` are both set; otherwise the service runs
/// without backup (no startup restore, no upload cycle). The bucket signing
/// values are never configuration values — they come from the files named by
/// `DFS_S3_ACCESS_KEY_FILE` and `DFS_S3_SECRET_KEY_FILE`.
///
/// The plan names no configuration keys for the bucket, so these are the
/// minimal set the S3 client needs; they are recorded as an open question in
/// plan §16 (owner: operator, resolve by: first deployment).
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct BackupSettings {
    /// S3-compatible endpoint, `scheme://host[:port]`, path-style addressing.
    #[serde(default)]
    pub endpoint_url: Option<String>,
    /// The bucket the snapshots are written to.
    #[serde(default)]
    pub bucket: Option<String>,
    /// Signature region (default `us-east-1`, what most S3-compatible
    /// stores accept).
    #[serde(default)]
    pub region: Option<String>,
    /// Key prefix in front of every snapshot key (default
    /// `dataforseo-proxy/`).
    #[serde(default)]
    pub prefix: Option<String>,
}

pub const DEFAULT_BACKUP_REGION: &str = "us-east-1";
pub const DEFAULT_BACKUP_PREFIX: &str = "dataforseo-proxy/";

/// `POST /v1/import` (plan §13.2, §14.2). The route exists only while
/// `import.enabled` is true — the §11 mitigation against poisoned stored
/// answers — and is off by default, so the default configuration has no
/// import route at all. Operators turn it on for the Phase 2 migration and
/// off afterwards.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ImportSettings {
    /// Register `POST /v1/import`. Default false.
    #[serde(default)]
    pub enabled: bool,
}

fn default_import() -> ImportSettings {
    ImportSettings::default()
}

/// A validated backup target: what [`crate::backup::S3ObjectStore`] needs.
#[derive(Debug, Clone)]
pub struct BackupTarget {
    pub endpoint_url: String,
    pub bucket: String,
    pub region: String,
    pub prefix: String,
}

impl BackupSettings {
    /// Whether backup is configured (endpoint and bucket set together).
    pub fn is_configured(&self) -> bool {
        self.endpoint_url.is_some() && self.bucket.is_some()
    }

    /// The resolved target, with region and prefix defaults applied. Call
    /// after [`Settings::validate`].
    pub fn target(&self) -> Option<BackupTarget> {
        if !self.is_configured() {
            return None;
        }
        Some(BackupTarget {
            endpoint_url: self.endpoint_url.clone().expect("checked above"),
            bucket: self.bucket.clone().expect("checked above"),
            region: self
                .region
                .clone()
                .unwrap_or_else(|| DEFAULT_BACKUP_REGION.to_string()),
            prefix: self
                .prefix
                .clone()
                .unwrap_or_else(|| DEFAULT_BACKUP_PREFIX.to_string()),
        })
    }
}

/// One `[[endpoint]]` entry. `max_cost_usd` is a decimal string, validated
/// into integer micro-dollars by [`EndpointSettings::max_cost`]; `"0"` marks
/// a free endpoint, which is never a paid request (plan §4).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointSettings {
    pub path: String,
    /// A decimal string like `"0.05"`. `"0"` marks the endpoint free.
    pub max_cost_usd: String,
}

impl EndpointSettings {
    /// The maximum cost of one call to this endpoint, in micro-dollars.
    pub fn max_cost(&self) -> Result<MicroUsd, crate::money::MoneyError> {
        MicroUsd::from_config_decimal(&self.max_cost_usd)
    }
}

/// One endpoint as the HTTP layer consumes it: exact path plus the parsed
/// maximum cost.
#[derive(Debug, Clone)]
pub struct EndpointRoute {
    pub path: String,
    pub max_cost: MicroUsd,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            server: default_server(),
            budget: default_budget(),
            reuse: default_reuse(),
            upstream: default_upstream(),
            backup: BackupSettings::default(),
            import: default_import(),
            endpoint: default_endpoints(),
        }
    }
}

impl Settings {
    /// Parse the `--config` TOML file. Unknown keys are rejected (§13.1).
    pub fn from_toml(text: &str) -> Result<Self, ConfigError> {
        let parsed: Settings = toml::from_str(text)
            .map_err(|e| ConfigError(format!("configuration is invalid: {e}")))?;
        Ok(parsed)
    }

    /// `DFS_*` environment overrides (plan §13.1: defaults < TOML < env).
    /// An invalid value is a configuration error naming the key, because
    /// invalid configuration must stop startup (§13.1).
    pub fn apply_env_overrides(&mut self, env: &impl EnvSource) -> Result<(), ConfigError> {
        let set = |key: &str, target: &mut String| -> Result<(), ConfigError> {
            if let Some(value) = env.get(key) {
                *target = value;
            }
            Ok(())
        };
        set("DFS_BIND", &mut self.server.bind)?;
        set("DFS_SANDBOX_BASE", &mut self.upstream.sandbox_base)?;
        set("DFS_LIVE_BASE", &mut self.upstream.live_base)?;
        set(
            "DFS_ACCOUNT_MONTHLY_USD",
            &mut self.budget.account_monthly_usd,
        )?;
        set(
            "DFS_PROJECT_MONTHLY_USD",
            &mut self.budget.project_monthly_usd,
        )?;
        if let Some(days) = env.get("DFS_REUSE_DAYS") {
            self.reuse.default_days = days.parse::<u64>().map_err(|_| {
                ConfigError(format!("DFS_REUSE_DAYS={days:?} is not a whole number"))
            })?;
        }
        let backup_key = |key: &str, target: &mut Option<String>| -> Result<(), ConfigError> {
            if let Some(value) = env.get(key) {
                *target = Some(value);
            }
            Ok(())
        };
        backup_key("DFS_BACKUP_ENDPOINT_URL", &mut self.backup.endpoint_url)?;
        backup_key("DFS_BACKUP_BUCKET", &mut self.backup.bucket)?;
        backup_key("DFS_BACKUP_REGION", &mut self.backup.region)?;
        backup_key("DFS_BACKUP_PREFIX", &mut self.backup.prefix)?;
        if let Some(value) = env.get("DFS_IMPORT_ENABLED") {
            self.import.enabled = match value.as_str() {
                "true" | "1" => true,
                "false" | "0" | "" => false,
                other => {
                    return Err(ConfigError(format!(
                        "DFS_IMPORT_ENABLED={other:?} must be true or false"
                    )));
                }
            };
        }
        Ok(())
    }

    /// Structural validation; the message names the offending key (§13.1).
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.server.bind.is_empty() {
            return Err(ConfigError("server.bind must not be empty".to_string()));
        }
        for (key, base) in [
            ("upstream.sandbox_base", &self.upstream.sandbox_base),
            ("upstream.live_base", &self.upstream.live_base),
        ] {
            if !base.starts_with("https://") && !base.starts_with("http://") {
                return Err(ConfigError(format!("{key} must be an http(s) URL")));
            }
        }
        // Backup: endpoint and bucket are configured together; the rest has
        // defaults. The signing files are named by DFS_S3_ACCESS_KEY_FILE and
        // DFS_S3_SECRET_KEY_FILE (checked when the store is built).
        match (&self.backup.endpoint_url, &self.backup.bucket) {
            (Some(_), Some(_)) | (None, None) => {}
            (Some(_), None) | (None, Some(_)) => {
                return Err(ConfigError(
                    "backup.endpoint_url and backup.bucket must be set together \
                     (or neither, to run without backup)"
                        .to_string(),
                ));
            }
        }
        if let Some(url) = &self.backup.endpoint_url
            && !url.starts_with("https://")
            && !url.starts_with("http://")
        {
            return Err(ConfigError(
                "backup.endpoint_url must be an http(s) URL".to_string(),
            ));
        }
        if let Some(bucket) = &self.backup.bucket {
            let well_formed = (3..=63).contains(&bucket.len())
                && bucket.bytes().all(|c| {
                    c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'.'
                });
            if !well_formed {
                return Err(ConfigError(
                    "backup.bucket must be 3-63 lowercase letters, digits, dots or dashes"
                        .to_string(),
                ));
            }
        }
        if let Some(prefix) = &self.backup.prefix {
            if prefix.starts_with('/') || prefix.contains("..") || prefix.contains("//") {
                return Err(ConfigError(
                    "backup.prefix must be a relative path without '..' or '//'".to_string(),
                ));
            }
            if !prefix
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'/' | b'_' | b'.' | b'-'))
            {
                return Err(ConfigError(
                    "backup.prefix allows lowercase letters, digits and / _ . -".to_string(),
                ));
            }
        }
        self.budget
            .account()
            .map_err(|e| ConfigError(format!("budget.account_monthly_usd {e}")))?;
        self.budget
            .default_project()
            .map_err(|e| ConfigError(format!("budget.project_monthly_usd {e}")))?;
        for (name, amount) in &self.budget.projects {
            crate::request::validate_project(name).map_err(|e| {
                ConfigError(format!(
                    "budget.projects.{name:?} is not a valid project name: {e}"
                ))
            })?;
            MicroUsd::from_config_decimal(amount)
                .map_err(|e| ConfigError(format!("budget.projects.{name:?} amount {e}")))?;
        }
        if self.endpoint.is_empty() {
            return Err(ConfigError(
                "at least one [[endpoint]] entry is required".to_string(),
            ));
        }
        let mut seen = std::collections::HashSet::new();
        for ep in &self.endpoint {
            if !is_plain_v3_path(&ep.path) {
                return Err(ConfigError(format!(
                    "endpoint.path {:?} is not a plain /v3/ path of lowercase \
                     letters, digits and / _ . -",
                    ep.path
                )));
            }
            ep.max_cost()
                .map_err(|e| ConfigError(format!("endpoint {} max_cost_usd {e}", ep.path)))?;
            if !seen.insert(ep.path.clone()) {
                return Err(ConfigError(format!(
                    "endpoint.path {:?} is listed twice",
                    ep.path
                )));
            }
        }
        Ok(())
    }

    /// The configured upstream paths (without the /sandbox prefix).
    pub fn endpoint_paths(&self) -> Vec<String> {
        self.endpoint.iter().map(|e| e.path.clone()).collect()
    }

    /// Every endpoint as an exact-match route with its parsed maximum cost.
    /// Call this only after [`Settings::validate`]; it re-parses and reports
    /// the key name on failure.
    pub fn endpoint_routes(&self) -> Result<Vec<EndpointRoute>, ConfigError> {
        self.endpoint
            .iter()
            .map(|ep| {
                let max_cost = ep
                    .max_cost()
                    .map_err(|e| ConfigError(format!("endpoint {} max_cost_usd {e}", ep.path)))?;
                Ok(EndpointRoute {
                    path: ep.path.clone(),
                    max_cost,
                })
            })
            .collect()
    }
}

/// A path that can only ever be matched exactly: lowercase letters, digits
/// and the separators DataForSEO uses, with no dot segments, doubled
/// slashes, query or fragment. This keeps a misconfigured route from
/// weakening the exact-match guarantee (plan §3, §11).
fn is_plain_v3_path(path: &str) -> bool {
    if !path.starts_with("/v3/") || path.ends_with('/') {
        return false;
    }
    if path.contains("..") || path.contains("//") {
        return false;
    }
    path.bytes()
        .skip(1)
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'/' | b'_' | b'.' | b'-'))
}

/// Anything that reads environment variables, so tests can inject a map.
pub trait EnvSource {
    fn get(&self, key: &str) -> Option<String>;
}

pub struct RealEnv;

impl EnvSource for RealEnv {
    fn get(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }
}

#[derive(Debug)]
pub struct ConfigError(pub String);

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ConfigError {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[derive(Default)]
    struct FakeEnv(HashMap<String, String>);

    impl EnvSource for FakeEnv {
        fn get(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }
    }

    #[test]
    fn defaults_carry_the_first_endpoint_list() {
        let s = Settings::default();
        s.validate().expect("defaults are valid");
        let paths = s.endpoint_paths();
        assert_eq!(
            paths.len(),
            9,
            "plan §13.1: eight paid endpoints plus user_data"
        );
        assert_eq!(
            paths[0], "/v3/serp/google/organic/live/advanced",
            "the SERP endpoint is first, at $0.05"
        );
        assert!(paths.contains(&"/v3/keywords_data/google_ads/search_volume/live".to_string()));
        for lab in [
            "/v3/dataforseo_labs/google/keyword_ideas/live",
            "/v3/dataforseo_labs/google/keyword_suggestions/live",
            "/v3/dataforseo_labs/google/keyword_overview/live",
            "/v3/dataforseo_labs/google/ranked_keywords/live",
            "/v3/dataforseo_labs/google/bulk_traffic_estimation/live",
            "/v3/dataforseo_labs/google/domain_rank_overview/live",
        ] {
            assert!(paths.contains(&lab.to_string()), "{lab} is in the list");
        }
        assert!(paths.contains(&"/v3/appendix/user_data".to_string()));
        assert_eq!(s.reuse.default_days, 30);
        assert_eq!(s.server.bind, DEFAULT_BIND);
        assert_eq!(
            s.budget.account().expect("account budget").as_micro(),
            50_000_000
        );
        assert_eq!(
            s.budget
                .default_project()
                .expect("project budget")
                .as_micro(),
            10_000_000
        );
    }

    #[test]
    fn paid_endpoints_cost_more_than_free_ones() {
        let routes = Settings::default()
            .endpoint_routes()
            .expect("defaults parse");
        let serp = routes
            .iter()
            .find(|r| r.path == "/v3/serp/google/organic/live/advanced")
            .expect("serp endpoint");
        assert_eq!(serp.max_cost.as_micro(), 50_000);
        assert!(serp.max_cost.is_paid());
        let free = routes
            .iter()
            .find(|r| r.path == "/v3/appendix/user_data")
            .expect("user_data endpoint");
        assert!(!free.max_cost.is_paid(), "user_data is free");
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let err = Settings::from_toml("[server]\nbind = \"1.2.3.4:1\"\nbogus = 1\n")
            .expect_err("unknown key must fail");
        assert!(format!("{err}").contains("bogus"), "message: {err}");
    }

    #[test]
    fn import_is_off_by_default_and_can_be_turned_on() {
        let s = Settings::default();
        assert!(!s.import.enabled, "plan §11: import is off by default");
        let s = Settings::from_toml("[import]\nenabled = true\n").expect("parses");
        assert!(s.import.enabled);
        let err = Settings::from_toml("[import]\nenabled = true\nwhoops = 1\n")
            .expect_err("unknown key must fail");
        assert!(format!("{err}").contains("whoops"), "message: {err}");
    }

    #[test]
    fn import_env_override_is_a_boolean() {
        let mut s = Settings::default();
        let mut env = FakeEnv::default();
        env.0
            .insert("DFS_IMPORT_ENABLED".to_string(), "true".to_string());
        s.apply_env_overrides(&env).expect("env is valid");
        assert!(s.import.enabled);

        let mut s = Settings::default();
        let mut env = FakeEnv::default();
        env.0
            .insert("DFS_IMPORT_ENABLED".to_string(), "sometimes".to_string());
        let err = s
            .apply_env_overrides(&env)
            .expect_err("non-boolean must fail");
        assert!(
            format!("{err}").contains("DFS_IMPORT_ENABLED"),
            "message: {err}"
        );
    }

    #[test]
    fn unknown_nested_keys_are_rejected_with_the_key_name() {
        let err = Settings::from_toml("[budget]\naccount_monthly_usd = \"5\"\nwhoops = 1\n")
            .expect_err("nested unknown key must fail");
        assert!(format!("{err}").contains("whoops"), "message: {err}");
        let err = Settings::from_toml("[reuse]\ndefault_days = 7\nwindays = 3\n")
            .expect_err("nested unknown key must fail");
        assert!(format!("{err}").contains("windays"), "message: {err}");
    }

    #[test]
    fn file_overrides_defaults() {
        let s = Settings::from_toml("[reuse]\ndefault_days = 7\n").expect("parses");
        assert_eq!(s.reuse.default_days, 7);
        assert_eq!(
            s.endpoint_paths().len(),
            9,
            "endpoint defaults survive a partial file"
        );
    }

    #[test]
    fn a_toml_endpoint_list_replaces_the_defaults() {
        let s = Settings::from_toml(
            "[[endpoint]]\npath = \"/v3/serp/google/organic/live/advanced\"\nmax_cost_usd = \"0.05\"\n",
        )
        .expect("parses");
        assert_eq!(
            s.endpoint_paths(),
            vec!["/v3/serp/google/organic/live/advanced"]
        );
    }

    #[test]
    fn env_overrides_file() {
        let mut s = Settings::from_toml("[server]\nbind = \"1.2.3.4:1\"\n").expect("parses");
        let mut env = FakeEnv::default();
        env.0
            .insert("DFS_BIND".to_string(), "127.0.0.1:9999".to_string());
        s.apply_env_overrides(&env).expect("env is valid");
        assert_eq!(s.server.bind, "127.0.0.1:9999");
    }

    #[test]
    fn env_overrides_reach_every_section() {
        let mut s = Settings::default();
        let mut env = FakeEnv::default();
        for (key, value) in [
            ("DFS_BIND", "127.0.0.1:7000"),
            ("DFS_SANDBOX_BASE", "http://127.0.0.1:9001"),
            ("DFS_LIVE_BASE", "http://127.0.0.1:9002"),
            ("DFS_ACCOUNT_MONTHLY_USD", "25"),
            ("DFS_PROJECT_MONTHLY_USD", "5"),
            ("DFS_REUSE_DAYS", "3"),
        ] {
            env.0.insert(key.to_string(), value.to_string());
        }
        s.apply_env_overrides(&env).expect("env is valid");
        assert_eq!(s.server.bind, "127.0.0.1:7000");
        assert_eq!(s.upstream.sandbox_base, "http://127.0.0.1:9001");
        assert_eq!(s.upstream.live_base, "http://127.0.0.1:9002");
        assert_eq!(s.budget.account_monthly_usd, "25");
        assert_eq!(s.budget.project_monthly_usd, "5");
        assert_eq!(s.reuse.default_days, 3);
        s.validate().expect("overrides are valid");
        assert_eq!(s.budget.account().expect("parses").as_micro(), 25_000_000);
    }

    #[test]
    fn invalid_env_overrides_stop_startup_with_the_key_name() {
        let mut s = Settings::default();
        let mut env = FakeEnv::default();
        env.0
            .insert("DFS_REUSE_DAYS".to_string(), "soon".to_string());
        let err = s
            .apply_env_overrides(&env)
            .expect_err("invalid env value must fail");
        assert!(
            format!("{err}").contains("DFS_REUSE_DAYS"),
            "message: {err}"
        );
    }

    #[test]
    fn validation_names_the_bad_key() {
        let mut s = Settings::default();
        s.endpoint[0].path = "v3/no-slash".to_string();
        let err = s.validate().expect_err("bad path must fail");
        assert!(format!("{err}").contains("endpoint.path"), "message: {err}");
    }

    #[test]
    fn validation_rejects_paths_that_weaken_exact_matching() {
        for path in [
            "/v3/../etc/passwd",
            "/v3/serp//google/organic/live/advanced",
            "/v3/serp/google/organic/live/advanced/",
            "/v3/serp/google/organic/live/advanced?x=1",
            "/v3/serp/google/organic/live/advanced#frag",
            "/v3/serp/google/organic/live/advanced%00",
            "/v3/serp/google/organic/LIVE/advanced",
            "/v3/serp/google/organic/live/advanced ",
        ] {
            let mut s = Settings::default();
            s.endpoint[0].path = path.to_string();
            let err = s.validate().expect_err("unsafe path must fail");
            assert!(
                format!("{err}").contains("endpoint.path"),
                "path {path:?}: {err}"
            );
        }
    }

    #[test]
    fn duplicate_endpoints_are_rejected() {
        let mut s = Settings::default();
        s.endpoint.push(s.endpoint[0].clone());
        assert!(s.validate().is_err());
    }

    #[test]
    fn an_empty_endpoint_list_is_rejected() {
        let mut s = Settings::default();
        s.endpoint.clear();
        let err = s.validate().expect_err("empty list must fail");
        assert!(format!("{err}").contains("[[endpoint]]"), "message: {err}");
    }

    #[test]
    fn budget_amounts_are_validated_with_the_key_name() {
        let s = Settings::from_toml(
            "[budget]\naccount_monthly_usd = \"fifty\"\nproject_monthly_usd = \"10\"\n",
        )
        .expect("parses");
        let err = s.validate().expect_err("bad account budget must fail");
        assert!(
            format!("{err}").contains("budget.account_monthly_usd"),
            "message: {err}"
        );

        let s = Settings::from_toml("[budget.projects]\n\"Example Project\" = \"25\"\n")
            .expect("parses");
        let err = s.validate().expect_err("bad project name must fail");
        assert!(
            format!("{err}").contains("budget.projects"),
            "message: {err}"
        );

        let s = Settings::from_toml("[budget.projects]\n\"external\" = \"25\"\n").expect("parses");
        let err = s.validate().expect_err("reserved name must fail");
        assert!(
            format!("{err}").contains("budget.projects"),
            "message: {err}"
        );

        let s = Settings::from_toml("[budget.projects]\nexample-project = \"0.0000001\"\n")
            .expect("parses");
        let err = s.validate().expect_err("finer-than-micro budget must fail");
        assert!(
            format!("{err}").contains("example-project"),
            "message: {err}"
        );
    }

    #[test]
    fn project_budget_overrides_are_used_and_defaults_kept() {
        let s = Settings::from_toml(
            "[budget]\nproject_monthly_usd = \"10\"\n[budget.projects]\nexample-project = \"25\"\n",
        )
        .expect("parses");
        s.validate().expect("valid");
        assert_eq!(
            s.budget
                .for_project("example-project")
                .expect("parses")
                .as_micro(),
            25_000_000
        );
        assert_eq!(
            s.budget
                .for_project("other-project")
                .expect("parses")
                .as_micro(),
            10_000_000
        );
    }

    #[test]
    fn endpoint_max_cost_is_a_plain_decimal() {
        let mut s = Settings::default();
        s.endpoint[0].max_cost_usd = "1e-2".to_string();
        let err = s.validate().expect_err("exponent must fail");
        assert!(format!("{err}").contains("max_cost_usd"), "message: {err}");

        let mut s = Settings::default();
        s.endpoint[0].max_cost_usd = "0.0000001".to_string();
        let err = s.validate().expect_err("sub-micro cost must fail");
        assert!(format!("{err}").contains("max_cost_usd"), "message: {err}");

        let mut s = Settings::default();
        s.endpoint[0].max_cost_usd = "0".to_string();
        s.validate().expect("free endpoints are valid");
        assert!(!s.endpoint_routes().expect("routes")[0].max_cost.is_paid());
    }

    #[test]
    fn endpoint_routes_parse_after_validation() {
        let s = Settings::default();
        s.validate().expect("valid");
        let routes = s.endpoint_routes().expect("routes");
        assert_eq!(routes.len(), s.endpoint.len());
        for route in &routes {
            assert!(route.path.starts_with("/v3/"));
        }
    }
}
