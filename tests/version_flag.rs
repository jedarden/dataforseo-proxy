//! `--version` (plan §13.1): the built binary reports the crate version —
//! the same value the image tag carries (the Dockerfile compares them at
//! build time) and the same value `GET /v1/status` reports. The flag is a
//! pure print: no server starts, no database is opened, no credential is
//! read, so it is safe to run with no configuration at all.

use std::process::Command;

fn version_output(args: &[&str]) -> (Option<i32>, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_dataforseo-proxy"))
        .args(args)
        .env_remove("DFS_LOGIN_FILE")
        .env_remove("DFS_PASSWORD_FILE")
        .output()
        .expect("the dataforseo-proxy binary is built by cargo test");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    (out.status.code(), text)
}

#[test]
fn version_flag_prints_the_crate_version() {
    let (code, stdout) = version_output(&["--version"]);
    assert_eq!(code, Some(0), "--version exits 0");
    assert_eq!(
        stdout,
        format!("dataforseo-proxy {}\n", env!("CARGO_PKG_VERSION")),
        "--version prints the crate version"
    );
    assert_eq!(stdout.trim_end(), "dataforseo-proxy 0.1.0");
}

#[test]
fn version_flag_wins_over_a_subcommand() {
    // No credential files are configured and no database exists in the
    // test's cwd; a serve attempt would try to start one — proving the flag
    // short-circuits before any subcommand runs.
    let (code, stdout) = version_output(&["serve", "--version"]);
    assert_eq!(code, Some(0));
    assert!(stdout.starts_with("dataforseo-proxy "), "got: {stdout:?}");
}
