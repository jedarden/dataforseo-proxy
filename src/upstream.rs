//! The only module that holds the credential or calls DataForSEO (plan §6.1).
//!
//! The credential comes from the files named by `DFS_LOGIN_FILE` and
//! `DFS_PASSWORD_FILE` (plan §11), re-read while running so rotation needs no
//! restart (EC-09). It lives only here, in a redacted wrapper, and never reaches a log, an error body or an
//! argument list. Redirects are disabled and the upstream host is fixed, so
//! the proxy cannot be turned into a relay (plan §11).

use std::{
    fmt,
    path::Path,
    sync::{Arc, RwLock},
    time::Duration,
};

use bytes::Bytes;
use zeroize::Zeroize;

use crate::request::HostKind;

/// A credential value with a redacted `Debug` and a wiped buffer (plan §11).
pub struct Secret(String);

impl Secret {
    pub fn new(value: String) -> Self {
        Secret(value)
    }

    /// Only credential consumers call this — to build the Basic auth header
    /// (`upstream`) or an S3 request signature (`backup`).
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Secret(**)")
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

#[derive(Debug)]
pub struct Credential {
    login: Secret,
    password: Secret,
}

/// The credential's standing (plan §14.2 `/v1/status`, §13.3, EC-09).
/// `Rejected` is what DataForSEO's HTTP 401 recorded; `Missing` means the
/// files are absent or unreadable. `/ready` stays 200 in both — stored
/// answers keep working.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialState {
    Missing,
    Rejected,
    Ok,
}

impl CredentialState {
    pub fn as_str(self) -> &'static str {
        match self {
            CredentialState::Missing => "missing",
            CredentialState::Rejected => "rejected",
            CredentialState::Ok => "ok",
        }
    }
}

fn read_credential_file(path: &Path, what: &str) -> Result<String, UpstreamError> {
    let bytes = std::fs::read(path)
        .map_err(|e| UpstreamError::CredentialUnreadable(format!("{what}: {e}")))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| UpstreamError::CredentialUnreadable(format!("{what} is not UTF-8")))?
        .trim_end_matches(['\n', '\r'])
        .to_string();
    if text.is_empty() {
        return Err(UpstreamError::CredentialUnreadable(format!(
            "{what} is empty"
        )));
    }
    Ok(text)
}

impl Credential {
    /// Read the credential from its two files. Values are trimmed of one
    /// trailing newline; the contents are never logged.
    pub fn from_files(login_path: &Path, password_path: &Path) -> Result<Self, UpstreamError> {
        let login = read_credential_file(login_path, "DFS_LOGIN_FILE")?;
        let password = read_credential_file(password_path, "DFS_PASSWORD_FILE")?;
        Ok(Credential {
            login: Secret::new(login),
            password: Secret::new(password),
        })
    }
}

#[derive(Clone)]
pub struct Upstream {
    inner: Arc<Inner>,
}

struct Inner {
    sandbox_base: String,
    live_base: String,
    client: reqwest::Client,
    credential: RwLock<CredentialHolder>,
}

/// The credential in use and whether DataForSEO has rejected it (EC-09).
struct CredentialHolder {
    credential: Option<Arc<Credential>>,
    rejected: bool,
    /// Bumped on every change, so a late 401 for an old credential does not
    /// condemn its replacement.
    generation: u64,
}

/// The free history endpoints (plan §6.2), the only paths `call_history` takes.
pub const HISTORY_PATHS: [&str; 3] = [
    "/v3/serp/id_list",
    "/v3/keywords_data/id_list",
    "/v3/dataforseo_labs/id_list",
];

const USER_DATA_PATH: &str = "/v3/appendix/user_data";

#[derive(Debug)]
pub enum UpstreamError {
    /// Credential files are missing or unreadable; the service still starts
    /// and stored answers keep working (EC-09).
    CredentialMissing,
    CredentialUnreadable(String),
    /// The call did not reach a usable reply; Phase 0 maps these onto
    /// 502/504. Ledger effects (refund, `unknown`) belong to the ledger bead.
    Connect(reqwest::Error),
    Timeout(reqwest::Error),
    Other(reqwest::Error),
}

impl fmt::Display for UpstreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UpstreamError::CredentialMissing => write!(f, "credential is not available"),
            UpstreamError::CredentialUnreadable(msg) => write!(f, "credential unreadable: {msg}"),
            UpstreamError::Connect(e) => write!(f, "upstream connect failed: {e}"),
            UpstreamError::Timeout(e) => write!(f, "upstream timed out: {e}"),
            UpstreamError::Other(e) => write!(f, "upstream call failed: {e}"),
        }
    }
}

pub struct UpstreamReply {
    pub http_status: u16,
    pub body: Bytes,
}

impl Upstream {
    /// The two upstream bases are configuration so tests can point at local
    /// fakes; production keeps the fixed hosts (plan §11). The request
    /// timeout is the plan §8.2 budget of 120 s.
    pub fn new(
        sandbox_base: String,
        live_base: String,
        credential: Option<Credential>,
    ) -> reqwest::Result<Self> {
        Self::with_request_timeout(
            sandbox_base,
            live_base,
            credential,
            Duration::from_secs(120),
        )
    }

    /// The same client with an explicit request timeout. Production uses
    /// [`Upstream::new`]; Scenario 5's 504 test needs a short one so a
    /// fake upstream can outlast it.
    pub fn with_request_timeout(
        sandbox_base: String,
        live_base: String,
        credential: Option<Credential>,
        request_timeout: Duration,
    ) -> reqwest::Result<Self> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(request_timeout)
            .build()?;
        Ok(Upstream {
            inner: Arc::new(Inner {
                sandbox_base,
                live_base,
                client,
                credential: RwLock::new(CredentialHolder {
                    credential: credential.map(Arc::new),
                    rejected: false,
                    generation: 0,
                }),
            }),
        })
    }

    /// A credential is loaded and DataForSEO has not rejected it: the
    /// condition for sending a paid call (EC-09, `dfs_credential_ok`).
    pub fn credential_ok(&self) -> bool {
        self.credential_state() == CredentialState::Ok
    }

    /// The credential state for `/v1/status` and `/metrics` (plan §14.2,
    /// §13.3, EC-09). Names the state only, never any value.
    pub fn credential_state(&self) -> CredentialState {
        let state = self.state();
        match (&state.credential, state.rejected) {
            (None, _) => CredentialState::Missing,
            (Some(_), true) => CredentialState::Rejected,
            (Some(_), false) => CredentialState::Ok,
        }
    }

    fn state(&self) -> std::sync::RwLockReadGuard<'_, CredentialHolder> {
        self.inner
            .credential
            .read()
            .expect("credential lock is never poisoned")
    }

    fn current(&self) -> Result<(Arc<Credential>, u64), UpstreamError> {
        let state = self.state();
        match &state.credential {
            Some(c) => Ok((Arc::clone(c), state.generation)),
            None => Err(UpstreamError::CredentialMissing),
        }
    }

    /// Re-read the credential files. Returns whether the credential changed;
    /// a changed one starts out not rejected. Unreadable files leave the
    /// proxy without a credential, and the error says why.
    pub fn reload_credential(
        &self,
        login_path: &Path,
        password_path: &Path,
    ) -> Result<bool, UpstreamError> {
        let loaded = Credential::from_files(login_path, password_path);
        let mut state = self
            .inner
            .credential
            .write()
            .expect("credential lock is never poisoned");
        let unchanged = match (&state.credential, &loaded) {
            (Some(old), Ok(new)) => {
                old.login.expose() == new.login.expose()
                    && old.password.expose() == new.password.expose()
            }
            (None, Err(_)) => true,
            _ => false,
        };
        let (credential, result) = match loaded {
            Ok(c) => (Some(Arc::new(c)), Ok(!unchanged)),
            Err(e) => (None, Err(e)),
        };
        if !unchanged {
            state.generation += 1;
            state.rejected = false;
            state.credential = credential;
        }
        result
    }

    /// Record what an HTTP status says about the credential of `generation`.
    fn note_status(&self, generation: u64, status: u16) {
        let rejected = match status {
            401 => true,
            200..=299 => false,
            _ => return,
        };
        let mut state = self
            .inner
            .credential
            .write()
            .expect("credential lock is never poisoned");
        if state.generation == generation && state.rejected != rejected {
            state.rejected = rejected;
            if rejected {
                eprintln!("warning: DataForSEO rejected the credential (HTTP 401)");
            } else {
                eprintln!("DataForSEO accepts the credential again");
            }
        }
    }

    /// Test the credential with the free `user_data` call (EC-09). A network
    /// failure says nothing about the credential and leaves the state as is.
    pub async fn check_credential(&self) -> Result<(), UpstreamError> {
        self.call_free(HostKind::Live, USER_DATA_PATH)
            .await
            .map(|_| ())
    }

    /// POST one free `id_list` request to the live host (plan §6.2).
    pub async fn call_history(
        &self,
        path: &'static str,
        body: Bytes,
    ) -> Result<UpstreamReply, UpstreamError> {
        assert!(HISTORY_PATHS.contains(&path), "not a history path: {path}");
        self.call(HostKind::Live, path, body).await
    }

    /// POST one call to the sandbox. The Basic password sent upstream is the
    /// real API password, never the caller's; the caller's password field is
    /// ignored by design (plan §14.1).
    pub async fn call_sandbox(
        &self,
        path: &str,
        body: Bytes,
    ) -> Result<UpstreamReply, UpstreamError> {
        self.call(HostKind::Sandbox, path, body).await
    }

    /// POST one paid call to the live host. Only the ledger's paid path may
    /// reach this (plan §3: no paid request without a committed reservation).
    pub async fn call_live(&self, path: &str, body: Bytes) -> Result<UpstreamReply, UpstreamError> {
        self.call(HostKind::Live, path, body).await
    }

    async fn call(
        &self,
        kind: HostKind,
        path: &str,
        body: Bytes,
    ) -> Result<UpstreamReply, UpstreamError> {
        let (credential, generation) = self.current()?;
        let base = match kind {
            HostKind::Live => &self.inner.live_base,
            HostKind::Sandbox => &self.inner.sandbox_base,
        };
        let url = format!("{base}{path}");
        let response = self
            .inner
            .client
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(
                reqwest::header::AUTHORIZATION,
                basic_auth_header(&credential),
            )
            .body(body)
            .send()
            .await
            .map_err(classify)?;
        let status = response.status().as_u16();
        self.note_status(generation, status);
        let body = response.bytes().await.map_err(classify)?;
        Ok(UpstreamReply {
            http_status: status,
            body,
        })
    }

    /// GET one free endpoint (`appendix/user_data`) against the live or the
    /// sandbox host. Free calls cost nothing, so they need no reservation
    /// (plan §4: a paid request is one whose configured cost is above zero).
    pub async fn call_free(
        &self,
        kind: HostKind,
        path: &str,
    ) -> Result<UpstreamReply, UpstreamError> {
        let (credential, generation) = self.current()?;
        let base = match kind {
            HostKind::Live => &self.inner.live_base,
            HostKind::Sandbox => &self.inner.sandbox_base,
        };
        let url = format!("{base}{path}");
        let response = self
            .inner
            .client
            .get(&url)
            .header(
                reqwest::header::AUTHORIZATION,
                basic_auth_header(&credential),
            )
            .send()
            .await
            .map_err(classify)?;
        let status = response.status().as_u16();
        self.note_status(generation, status);
        let body = response.bytes().await.map_err(classify)?;
        Ok(UpstreamReply {
            http_status: status,
            body,
        })
    }
}

fn basic_auth_header(credential: &Credential) -> String {
    format!(
        "Basic {}",
        basic_auth_value(credential.login.expose(), credential.password.expose())
    )
}

fn classify(e: reqwest::Error) -> UpstreamError {
    if e.is_connect() {
        UpstreamError::Connect(e)
    } else if e.is_timeout() {
        UpstreamError::Timeout(e)
    } else {
        UpstreamError::Other(e)
    }
}

fn basic_auth_value(login: &str, password: &str) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(format!("{login}:{password}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_debug_is_redacted() {
        let secret = Secret::new("value-that-must-not-appear".to_string());
        let rendered = format!("{secret:?}");
        assert!(!rendered.contains("value"), "debug leaked: {rendered}");
    }

    #[test]
    fn credential_debug_is_redacted() {
        let credential = Credential {
            login: Secret::new("login-value".to_string()),
            password: Secret::new("password-value".to_string()),
        };
        let rendered = format!("{credential:?}");
        assert!(!rendered.contains("login-value"));
        assert!(!rendered.contains("password-value"));
    }

    #[test]
    fn missing_files_are_reported_without_values() {
        let err = Credential::from_files(
            Path::new("/nonexistent-login"),
            Path::new("/nonexistent-pass"),
        )
        .expect_err("missing files must fail");
        let text = format!("{err}");
        assert!(text.contains("DFS_LOGIN_FILE"));
        assert!(!text.contains(":\n"), "error must not embed file contents");
    }

    #[test]
    fn trailing_newline_is_trimmed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let login = dir.path().join("login");
        let password = dir.path().join("password");
        std::fs::write(&login, "user@example.invalid\n").expect("write login");
        std::fs::write(&password, "pw-value\n").expect("write password");
        let credential = Credential::from_files(&login, &password).expect("loads");
        let rendered = format!("{credential:?}");
        assert!(!rendered.contains("pw-value"));
    }
}
