use std::fs;
use std::path::Path;
use std::process::Command;

use git2::{Repository, Signature, Time};
use temp_dir::TempDir;

const CONFIG: &str = r#"
[changelog]
body = "{% for commit in commits %}{{ commit.message }};{% endfor %}"

[git]
sort_commits = "newest"
"#;

fn repository() -> Result<TempDir, Box<dyn std::error::Error>> {
    let dir = TempDir::with_prefix("git-cliff-sort-")?;
    let repo = Repository::init(dir.path())?;
    let mut index = repo.index()?;
    let tree = repo.find_tree(index.write_tree()?)?;
    let first_sig = Signature::new(
        "Test Author",
        "test@example.com",
        &Time::new(1_700_000_001, 0),
    )?;
    let second_sig = Signature::new(
        "Test Author",
        "test@example.com",
        &Time::new(1_700_000_002, 0),
    )?;
    let first = repo.commit(
        Some("HEAD"),
        &first_sig,
        &first_sig,
        "feat: first",
        &tree,
        &[],
    )?;
    let first_commit = repo.find_commit(first)?;
    repo.commit(
        Some("HEAD"),
        &second_sig,
        &second_sig,
        "feat: second",
        &tree,
        &[&first_commit],
    )?;
    fs::write(dir.path().join("cliff.toml"), CONFIG)?;
    Ok(dir)
}

fn git_cliff(path: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_git-cliff"));
    command.current_dir(path).arg("--offline");
    for (key, _) in std::env::vars_os() {
        if key
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("GIT_CLIFF_")
        {
            command.env_remove(key);
        }
    }
    command
}

fn stdout(output: std::process::Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("output must be UTF-8")
}

#[test]
fn cli_sort_flag_overrides_config() -> Result<(), Box<dyn std::error::Error>> {
    let repo = repository()?;

    // Without `--sort`, the configured order is used.
    let configured = stdout(git_cliff(repo.path()).output()?);
    assert!(
        configured.contains("second;first;"),
        "expected configured newest order, got: {configured}"
    );

    // An explicit `--sort oldest` must win over `sort_commits = "newest"`.
    let oldest = stdout(git_cliff(repo.path()).args(["--sort", "oldest"]).output()?);
    assert!(
        oldest.contains("first;second;"),
        "expected CLI --sort oldest to override config, got: {oldest}"
    );
    assert!(
        !oldest.contains("second;first;"),
        "CLI --sort oldest was ignored in favor of config: {oldest}"
    );

    // An explicit `--sort newest` still preserves the configured order.
    let newest = stdout(git_cliff(repo.path()).args(["--sort", "newest"]).output()?);
    assert!(
        newest.contains("second;first;"),
        "expected CLI --sort newest order, got: {newest}"
    );

    Ok(())
}
