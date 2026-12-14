//! Load and validate TOML configuration; reject unknown keys (plan §6.1, §13.1).
//!
//! Precedence: built-in defaults, then the TOML file given with `--config`,
//! then `DFS_*` environment variables. Explicit command-line flags override
//! everything. Invalid configuration stops startup with the key name.

use serde::Deserialize;

pub const DEFAULT_BIND: &str = "0.0.0.0:8080";
pub const DEFAULT_REUSE_DAYS: u64 = 30;
pub const DEFAULT_SANDBOX_BASE: &str = "https://sandbox.dataforseo.com";

/// Plan §13.1: the first endpoint list. Phase 0 carries the SERP organic
/// live advanced endpoint only; later beads add the remaining endpoints
/// from the plan together with their own behavior.
fn default_endpoints() -> Vec<EndpointSettings> {
    vec![EndpointSettings {
        path: "/v3/serp/google/organic/live/advanced".to_string(),
        max_cost_usd: "0.05".to_string(),
    }]
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    #[serde(default = "default_server")]
    pub server: ServerSettings,
    #[serde(default = "default_reuse")]
    pub reuse: ReuseSettings,
    #[serde(default = "default_upstream")]
    pub upstream: UpstreamSettings,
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
}

fn default_sandbox_base() -> String {
    DEFAULT_SANDBOX_BASE.to_string()
}

fn default_upstream() -> UpstreamSettings {
    UpstreamSettings {
        sandbox_base: default_sandbox_base(),
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointSettings {
    pub path: String,
    /// A decimal string, validated here; converted to integer micro-dollars
    /// by the budget work (plan §6.4). Not read by Phase 0.
    pub max_cost_usd: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            server: ServerSettings {
                bind: default_bind(),
            },
            reuse: ReuseSettings {
                default_days: default_reuse_days(),
            },
            upstream: UpstreamSettings {
                sandbox_base: default_sandbox_base(),
            },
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
    pub fn apply_env_overrides(&mut self, env: &impl EnvSource) {
        if let Some(bind) = env.get("DFS_BIND") {
            self.server.bind = bind;
        }
        if let Some(days) = env.get("DFS_REUSE_DAYS") {
            match days.parse::<u64>() {
                Ok(d) => self.reuse.default_days = d,
                Err(_) => eprintln!("warning: DFS_REUSE_DAYS={days:?} is not a number; ignored"),
            }
        }
    }

    /// Structural validation; the message names the offending key (§13.1).
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.server.bind.is_empty() {
            return Err(ConfigError("server.bind must not be empty".to_string()));
        }
        if self.upstream.sandbox_base != DEFAULT_SANDBOX_BASE
            && !self.upstream.sandbox_base.starts_with("https://")
            && !self.upstream.sandbox_base.starts_with("http://")
        {
            return Err(ConfigError(
                "upstream.sandbox_base must be an http(s) URL".to_string(),
            ));
        }
        let mut seen = std::collections::HashSet::new();
        for ep in &self.endpoint {
            if !ep.path.starts_with("/v3/") {
                return Err(ConfigError(format!(
                    "endpoint.path must start with /v3/, got {:?}",
                    ep.path
                )));
            }
            if let Err(msg) = validate_max_cost(&ep.max_cost_usd) {
                return Err(ConfigError(format!(
                    "endpoint {} max_cost_usd is invalid: {msg}",
                    ep.path
                )));
            }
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
}

/// Decimal dollar amounts in configuration: `0.05`, `1`, `12.25`. Money
/// math stays integer micro-dollars elsewhere (plan §6.4, AGENTS.md rule 5).
pub fn validate_max_cost(text: &str) -> Result<(), String> {
    let ok = !text.is_empty()
        && text
            .split_once('.')
            .map(|(int, frac)| {
                !int.is_empty()
                    && int.bytes().all(|b| b.is_ascii_digit())
                    && !frac.is_empty()
                    && frac.bytes().all(|b| b.is_ascii_digit())
                    && frac.len() <= 6
            })
            .unwrap_or_else(|| text.bytes().all(|b| b.is_ascii_digit()));
    if ok {
        Ok(())
    } else {
        Err("expected a decimal like 0.05".to_string())
    }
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
    fn defaults_carry_the_phase0_endpoint() {
        let s = Settings::default();
        s.validate().expect("defaults are valid");
        assert_eq!(
            s.endpoint_paths(),
            vec!["/v3/serp/google/organic/live/advanced"]
        );
        assert_eq!(s.reuse.default_days, 30);
        assert_eq!(s.server.bind, DEFAULT_BIND);
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let err = Settings::from_toml("[server]\nbind = \"1.2.3.4:1\"\nbogus = 1\n")
            .expect_err("unknown key must fail");
        assert!(format!("{err}").contains("bogus"), "message: {err}");
    }

    #[test]
    fn file_overrides_defaults() {
        let s = Settings::from_toml("[reuse]\ndefault_days = 7\n").expect("parses");
        assert_eq!(s.reuse.default_days, 7);
        assert_eq!(
            s.endpoint_paths().len(),
            1,
            "endpoint defaults survive a partial file"
        );
    }

    #[test]
    fn env_overrides_file() {
        let mut s = Settings::from_toml("[server]\nbind = \"1.2.3.4:1\"\n").expect("parses");
        let mut env = FakeEnv::default();
        env.0
            .insert("DFS_BIND".to_string(), "127.0.0.1:9999".to_string());
        s.apply_env_overrides(&env);
        assert_eq!(s.server.bind, "127.0.0.1:9999");
    }

    #[test]
    fn validation_names_the_bad_key() {
        let mut s = Settings::default();
        s.endpoint[0].path = "v3/no-slash".to_string();
        let err = s.validate().expect_err("bad path must fail");
        assert!(format!("{err}").contains("endpoint.path"), "message: {err}");
    }

    #[test]
    fn duplicate_endpoints_are_rejected() {
        let mut s = Settings::default();
        s.endpoint.push(s.endpoint[0].clone());
        assert!(s.validate().is_err());
    }

    #[test]
    fn max_cost_is_a_plain_decimal() {
        assert!(validate_max_cost("0.05").is_ok());
        assert!(validate_max_cost("50").is_ok());
        assert!(validate_max_cost("0.000001").is_ok());
        assert!(validate_max_cost("").is_err());
        assert!(validate_max_cost(".5").is_err());
        assert!(validate_max_cost("0.0000001").is_err()); // finer than micro-dollars
        assert!(validate_max_cost("-1").is_err());
        assert!(validate_max_cost("1e-2").is_err());
    }
}
