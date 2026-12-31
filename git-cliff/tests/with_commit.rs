use std::path::Path;
use std::process::{Command, Output};

use git2::{Repository, Signature};
use temp_dir::TempDir;

const CONFIG: &str = r#"
[changelog]
header = ""
body = """\
## [{{ version | default(value="unreleased") }}]
{% for commit in commits %}
- {{ commit.message }}
{% endfor %}
"""
footer = ""
trim = false

[git]
conventional_commits = false
filter_unconventional = false
"#;

fn repository() -> Result<TempDir, Box<dyn std::error::Error>> {
    let dir = TempDir::with_prefix("git-cliff-with-commit-")?;
    let repo = Repository::init(dir.path())?;
    let mut index = repo.index()?;
    let tree = repo.find_tree(index.write_tree()?)?;
    let author = Signature::now("Test Author", "test@example.com")?;
    repo.commit(Some("HEAD"), &author, &author, "feat: add wheel", &tree, &[])?;
    std::fs::write(dir.path().join("cliff.toml"), CONFIG)?;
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

fn stdout(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("changelog must be UTF-8")
}

/// `--with-commit` messages must land in the release named by `--tag`,
/// not in the trailing empty `unreleased` release (issue #1426).
#[test]
fn with_commit_lands_in_tag_release() -> Result<(), Box<dyn std::error::Error>> {
    let dir = repository()?;
    let out = stdout(
        git_cliff(dir.path())
            .args([
                "--tag",
                "v1.0.0",
                "--with-commit",
                "chore(release): Release v1.0.0",
            ])
            .output()?,
    );
    let tagged = out
        .split("## [v1.0.0]")
        .nth(1)
        .expect("changelog must contain a v1.0.0 release");
    let unreleased = out
        .split("## [unreleased]")
        .nth(1)
        .unwrap_or_default();
    assert!(
        tagged.contains("chore(release): Release v1.0.0"),
        "--with-commit message must be part of the --tag release\n\
         changelog:\n{out}"
    );
    assert!(
        !unreleased.contains("chore(release): Release v1.0.0"),
        "--with-commit message must not leak into unreleased\n\
         changelog:\n{out}"
    );
    Ok(())
}

/// Without `--tag`, `--with-commit` messages stay in the unreleased
/// section (existing behavior must be preserved).
#[test]
fn with_commit_stays_unreleased_without_tag() -> Result<(), Box<dyn std::error::Error>> {
    let dir = repository()?;
    let out = stdout(
        git_cliff(dir.path())
            .args(["--with-commit", "feat: unreleased work"])
            .output()?,
    );
    assert!(
        out.contains("## [unreleased]"),
        "expected an unreleased section\nchangelog:\n{out}"
    );
    let unreleased = out.split("## [unreleased]").nth(1).unwrap_or_default();
    assert!(
        unreleased.contains("feat: unreleased work"),
        "--with-commit message must be part of unreleased when no --tag is given\n\
         changelog:\n{out}"
    );
    Ok(())
}
