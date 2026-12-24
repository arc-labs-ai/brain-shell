//! The `profile add` CLI surface, driven as a real process.
//!
//! `src/cli/args.rs` carries no unit tests: its handlers return `ExitCode` and
//! write the on-disk config, so the honest seam is the binary itself. Each
//! test points `HOME` at a temporary directory, so the developer's own
//! credential store is never read or written.
//!
//! None of these tests need a server: `profile add` only writes config.

use std::process::Command;

/// A credential long enough to clear the URL parser's secret-length floor.
const URL: &str = "brain://brain_AAAABBBBCCCCDDDDEEEEFFFF@127.0.0.1:18080/acme";

fn brain(home: &std::path::Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_brain"));
    cmd.env("HOME", home);
    // The resolver reads these; a developer's exported values must not leak in.
    cmd.env_remove("BRAIN_URL");
    cmd.env_remove("BRAIN_TOKEN");
    cmd.env_remove("BRAIN_PROFILE");
    cmd
}

#[test]
fn profile_add_url_stores_it_without_echoing_the_credential() {
    let home = tempfile::tempdir().unwrap();
    let out = brain(home.path())
        .args(["profile", "add", "cloud", "--url", URL])
        .output()
        .expect("run brain");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("added profile 'cloud'"), "stdout: {stdout}");
    // A connection URL carries the credential, so echoing it back would put a
    // live key in a terminal scrollback and in CI logs.
    assert!(
        !stdout.contains("brain_AAAABBBB") && !stderr.contains("brain_AAAABBBB"),
        "the URL must not be echoed: stdout={stdout} stderr={stderr}"
    );
}

#[test]
fn a_url_profile_round_trips_to_disk() {
    let home = tempfile::tempdir().unwrap();
    assert!(brain(home.path())
        .args(["profile", "add", "cloud", "--url", URL])
        .status()
        .expect("run brain")
        .success());

    let out = brain(home.path())
        .args(["profile", "list"])
        .output()
        .expect("run brain");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "stdout: {stdout}");
    assert!(
        stdout.contains("cloud"),
        "the stored profile must list: {stdout}"
    );
}

#[test]
fn profile_add_refuses_a_url_together_with_a_token() {
    let home = tempfile::tempdir().unwrap();
    let out = brain(home.path())
        .args([
            "profile",
            "add",
            "both",
            "--url",
            URL,
            "--token",
            "sometoken",
        ])
        .output()
        .expect("run brain");
    assert!(
        !out.status.success(),
        "a conflicting pair must not be stored"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--url") && stderr.contains("--token"),
        "the refusal must name both flags: {stderr}"
    );
}

#[test]
fn profile_add_with_neither_form_is_refused_and_says_what_is_missing() {
    let home = tempfile::tempdir().unwrap();
    let out = brain(home.path())
        .args(["profile", "add", "bare"])
        .output()
        .expect("run brain");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--url") && stderr.contains("--token"),
        "the refusal must name both accepted forms: {stderr}"
    );
}
