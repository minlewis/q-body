use std::path::PathBuf;
use std::process::{Command, Output};

/// Contract: the two reproduce-FIRST oracles under `tests/repro/` must run as part of
/// `cargo test`, not only by hand before a Sunday batch merge (yoyo Day 295: move the
/// marker scan into the unit test, because a silently skipped gate fakes a green).
///
/// Phase-1 positives are pinned on purpose: `probe_fired=True` and `value='injected'`
/// are the only proof the threat was actually reproduced. If a positive control ever
/// disappears, "phase-2 clean" would be a false negative (SOUL 15).
///
/// No skip path: a missing python3 makes `Command::output()` an Err and the test fails.
/// `missing_interpreter_fails_loudly` is the negative control for that property.

fn script(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("repro")
        .join(name)
}

fn run(python: &str, name: &str) -> std::io::Result<Output> {
    Command::new(python).arg(script(name)).output()
}

fn stdout_of(python: &str, name: &str) -> String {
    let out = run(python, name)
        .expect("python3 must spawn (a missing interpreter is a failure, not a skip)");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        out.status.success(),
        "{} must exit 0; stdout={} stderr={}",
        name,
        stdout,
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("PASS"),
        "{} must print PASS; stdout={}",
        name,
        stdout
    );
    stdout
}

#[test]
fn git_config_oracle_passes_and_reproduced_the_threat() {
    let stdout = stdout_of("python3", "threat-repro-git-config.py");
    assert!(
        stdout.contains("probe_fired=True"),
        "phase-1 positive control gone; stdout={}",
        stdout
    );
    assert!(
        stdout.contains("probe_fired=False"),
        "phase-2 negative control gone; stdout={}",
        stdout
    );
}

#[test]
fn git_env_oracle_passes_and_injection_was_visible_bare() {
    let stdout = stdout_of("python3", "threat-repro-git-env.py");
    assert!(
        stdout.contains("value='injected'"),
        "phase-1 positive control gone; stdout={}",
        stdout
    );
    assert!(
        stdout.contains("value=''"),
        "phase-2 negative control gone; stdout={}",
        stdout
    );
}

#[test]
fn missing_interpreter_fails_loudly() {
    // negative control: no exists()/skip shortcut may turn a missing python3 into green
    let out = run(
        "python3-absent-qbody-contract",
        "threat-repro-git-config.py",
    );
    assert!(
        out.is_err(),
        "spawning a nonexistent interpreter must be an error, not a silent pass"
    );
}
