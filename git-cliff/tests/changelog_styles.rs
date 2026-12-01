use std::path::Path;
use std::process::{Command, Output};
use std::{env, fs};

use git2::{Repository, Signature};
use temp_dir::TempDir;

const CONFIG: &str = r#"
[changelog]
header = "Base header\n"
body = "Base: {% for commit in commits %}{{ commit.message }}{% endfor %}\n"
footer = "Shared footer\n"
trim = false

[changelog.debian]
header = "Debian header\n"
body = "Debian: {% for commit in commits %}{{ commit.message }}{% endfor %}\n"
output = "debian.changes"

[changelog.compact]
body = "Compact\n"
"#;

fn repository() -> Result<TempDir, Box<dyn std::error::Error>> {
    let dir = TempDir::with_prefix("git-cliff-style-")?;
    let repo = Repository::init(dir.path())?;
    let mut index = repo.index()?;
    let tree = repo.find_tree(index.write_tree()?)?;
    let author = Signature::now("Test Author", "test@example.com")?;
    repo.commit(Some("HEAD"), &author, &author, "feat: add wheel", &tree, &[
    ])?;
    fs::write(dir.path().join("cliff.toml"), CONFIG)?;
    Ok(dir)
}

fn git_cliff(path: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_git-cliff"));
    command.current_dir(path).arg("--offline");
    for (key, _) in env::vars_os() {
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

#[test]
fn renders_default_and_named_styles_from_one_config() -> Result<(), Box<dyn std::error::Error>> {
    let repo = repository()?;
    let default = stdout(git_cliff(repo.path()).output()?);
    assert!(default.contains("Base header\n"));
    assert!(default.contains("Base: add wheel\n"));
    assert!(default.contains("Shared footer\n"));

    let printed = stdout(
        git_cliff(repo.path())
            .args(["--style", "debian"])
            .output()?,
    );
    assert!(printed.is_empty());
    let debian = fs::read_to_string(repo.path().join("debian.changes"))?;
    assert!(debian.contains("Debian header\n"));
    assert!(debian.contains("Debian: add wheel\n"));
    assert!(debian.contains("Shared footer\n"));
    assert!(!debian.contains("Base header"));

    let compact = stdout(
        git_cliff(repo.path())
            .args(["--style", "compact"])
            .output()?,
    );
    assert!(compact.contains("Base header\n"));
    assert!(compact.contains("Compact\n"));
    assert!(compact.contains("Shared footer\n"));
    Ok(())
}

#[test]
fn environment_and_cli_overrides_take_precedence() -> Result<(), Box<dyn std::error::Error>> {
    let repo = repository()?;
    let mut command = git_cliff(repo.path());
    command
        .args(["--style", "debian", "--output", "-"])
        .env("GIT_CLIFF__CHANGELOG__BODY", "environment body\n");
    let actual = stdout(command.output()?);
    assert!(actual.contains("environment body\n"));
    assert!(actual.contains("Debian header\n"));

    let actual = stdout(command.args(["--body", "argument body\n"]).output()?);
    assert!(actual.contains("argument body\n"));
    assert!(!actual.contains("environment body"));
    assert!(!repo.path().join("debian.changes").exists());
    Ok(())
}

#[test]
fn rejects_unknown_style() -> Result<(), Box<dyn std::error::Error>> {
    let repo = repository()?;
    let output = git_cliff(repo.path())
        .args(["--style", "missing"])
        .output()?;
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        stderr.contains("unknown changelog style `missing`"),
        "{stderr}"
    );
    assert!(!repo.path().join("debian.changes").exists());
    Ok(())
}

#[test]
fn selects_a_style_from_cargo_metadata() -> Result<(), Box<dyn std::error::Error>> {
    let repo = repository()?;
    fs::write(
        repo.path().join("Cargo.toml"),
        "[workspace.metadata.git-cliff.changelog]\nfooter = 'Manifest \
         footer'\n[workspace.metadata.git-cliff.changelog.release]\nbody = 'Manifest style'\n",
    )?;
    fs::remove_file(repo.path().join("cliff.toml"))?;
    let actual = stdout(
        git_cliff(repo.path())
            .args(["--config", "Cargo.toml", "--style", "release"])
            .output()?,
    );
    assert!(actual.contains("Manifest style"));
    assert!(actual.contains("Manifest footer"));
    Ok(())
}
