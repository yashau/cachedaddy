//! `scripts/patch-actions-runner.sh` on a made-up runner directory: the one string renamed in
//! `bin/Runner.Worker.dll`, the cache's URL in `.env`, and the job started hook that hands it to
//! container jobs and container actions (design.md, *Container jobs and container actions*).
//! Needs bash and perl, as the script does.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const URL: &str = "http://actions-cache.example.org/";

fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

/// A runner directory whose `Runner.Worker.dll` holds the string once, among other bytes.
fn runner() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("bin")).unwrap();
    let mut dll = b"MZ\x90\x00 before ".to_vec();
    dll.extend(utf16("ACTIONS_RESULTS_URL"));
    dll.extend(b" after");
    std::fs::write(dir.path().join("bin/Runner.Worker.dll"), dll).unwrap();
    dir
}

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/patch-actions-runner.sh")
}

fn patch(dir: &Path) -> Output {
    let output = Command::new("bash")
        .arg(script())
        .arg(dir)
        .arg(URL)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn lines(dir: &Path, prefix: &str) -> Vec<String> {
    std::fs::read_to_string(dir.join(".env"))
        .unwrap()
        .lines()
        .filter(|line| line.starts_with(prefix))
        .map(str::to_owned)
        .collect()
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

#[test]
fn the_runner_is_patched_and_its_jobs_containers_are_handed_the_cache() {
    let dir = runner();
    // Twice: the second run changes nothing.
    patch(dir.path());
    patch(dir.path());
    let dll = std::fs::read(dir.path().join("bin/Runner.Worker.dll")).unwrap();
    assert!(!contains(&dll, &utf16("ACTIONS_RESULTS_URL")));
    assert!(contains(&dll, &utf16("ACTIONS_RESULTS_ORL")));
    assert_eq!(
        lines(dir.path(), "ACTIONS_RESULTS_URL="),
        [format!("ACTIONS_RESULTS_URL={URL}")]
    );
    let hook = dir.path().join("cachedaddy-job-started.sh");
    assert_eq!(
        lines(dir.path(), "ACTIONS_RUNNER_HOOK_JOB_STARTED="),
        [format!(
            "ACTIONS_RUNNER_HOOK_JOB_STARTED={}",
            hook.display()
        )]
    );

    // The hook, run as the runner runs it (its own environment, the job's GITHUB_ENV), makes the
    // URL one of the job's variables.
    let job_env = dir.path().join("github_env");
    std::fs::write(&job_env, "EARLIER=1\n").unwrap();
    let ran = Command::new(&hook)
        .env_clear()
        .env("ACTIONS_RESULTS_URL", URL)
        .env("GITHUB_ENV", &job_env)
        .status()
        .unwrap();
    assert!(ran.success());
    assert_eq!(
        std::fs::read_to_string(&job_env).unwrap(),
        format!("EARLIER=1\nACTIONS_RESULTS_URL={URL}\n")
    );
    // Outside a job, or with no URL, it writes nothing and does not fail.
    let ran = Command::new(&hook).env_clear().status().unwrap();
    assert!(ran.success());
}

#[test]
fn a_job_started_hook_the_runner_already_has_is_kept() {
    let dir = runner();
    std::fs::write(
        dir.path().join(".env"),
        "LANG=C.UTF-8\nACTIONS_RUNNER_HOOK_JOB_STARTED=/opt/hooks/start.sh\n",
    )
    .unwrap();
    let output = patch(dir.path());
    assert_eq!(
        lines(dir.path(), "ACTIONS_RUNNER_HOOK_JOB_STARTED="),
        ["ACTIONS_RUNNER_HOOK_JOB_STARTED=/opt/hooks/start.sh"]
    );
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(
        said.contains("/opt/hooks/start.sh") && said.contains("cachedaddy-job-started.sh"),
        "{said}"
    );
    assert!(dir.path().join("cachedaddy-job-started.sh").exists());
    assert_eq!(lines(dir.path(), "LANG="), ["LANG=C.UTF-8"]);
}
