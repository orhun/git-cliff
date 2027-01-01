use std::path::Path;
use std::process::{Command, Output};
use std::{env, fs};

use git2::{Repository, Signature};
use temp_dir::TempDir;

const EXISTING: &str = "# Existing changelog\n";

fn repository(config: &str) -> Result<TempDir, Box<dyn std::error::Error>> {
    let dir = TempDir::with_prefix("git-cliff-output-")?;
    let repo = Repository::init(dir.path())?;
    let mut index = repo.index()?;
    let tree = repo.find_tree(index.write_tree()?)?;
    let author = Signature::now("Test Author", "test@example.com")?;
    repo.commit(Some("HEAD"), &author, &author, "feat: add wheel", &tree, &[
    ])?;
    fs::write(dir.path().join("cliff.toml"), config)?;
    fs::write(dir.path().join("CHANGELOG.md"), EXISTING)?;
    Ok(dir)
}

fn git_cliff(path: &Path, args: &[&str]) -> Result<Output, Box<dyn std::error::Error>> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_git-cliff"));
    command.current_dir(path).arg("--offline").args(args);
    for (key, _) in env::vars_os() {
        if key
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("GIT_CLIFF_")
        {
            command.env_remove(key);
        }
    }
    Ok(command.output()?)
}

#[test]
fn bumped_version_keeps_configured_output() -> Result<(), Box<dyn std::error::Error>> {
    let repo = repository("[changelog]\noutput = \"CHANGELOG.md\"\n")?;
    let changelog = repo.path().join("CHANGELOG.md");

    let output = git_cliff(repo.path(), &["--bumped-version"])?;
    assert!(output.status.success());
    assert_eq!("0.1.0\n", String::from_utf8(output.stdout)?);
    assert_eq!(EXISTING, fs::read_to_string(&changelog)?);

    // A missing file must not be created either.
    fs::remove_file(&changelog)?;
    let output = git_cliff(repo.path(), &["--bumped-version"])?;
    assert!(output.status.success());
    assert!(!changelog.exists());
    Ok(())
}

#[test]
fn bumped_version_is_written_to_output_argument() -> Result<(), Box<dyn std::error::Error>> {
    let repo = repository("")?;
    let output = git_cliff(repo.path(), &["--bumped-version", "-o", "CHANGELOG.md"])?;
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
    assert_eq!(
        "0.1.0\n",
        fs::read_to_string(repo.path().join("CHANGELOG.md"))?
    );
    Ok(())
}

#[test]
fn template_error_keeps_existing_output() -> Result<(), Box<dyn std::error::Error>> {
    let repo = repository("")?;
    let args = ["--body", "{{ missing }}", "-o", "CHANGELOG.md"];
    let output = git_cliff(repo.path(), &args)?;
    assert_eq!(Some(1), output.status.code());
    assert_eq!(
        EXISTING,
        fs::read_to_string(repo.path().join("CHANGELOG.md"))?
    );
    Ok(())
}

#[test]
fn bump_error_keeps_existing_output() -> Result<(), Box<dyn std::error::Error>> {
    let repo = repository("")?;
    let args = ["--bump", "--tag-pattern", "x.*", "-o", "CHANGELOG.md"];
    let output = git_cliff(repo.path(), &args)?;
    assert_eq!(Some(1), output.status.code());
    assert_eq!(
        EXISTING,
        fs::read_to_string(repo.path().join("CHANGELOG.md"))?
    );
    Ok(())
}

#[test]
fn successful_run_replaces_existing_output() -> Result<(), Box<dyn std::error::Error>> {
    let repo = repository("")?;
    let changelog = repo.path().join("CHANGELOG.md");
    for body in ["new", ""] {
        let args = ["--strip", "all", "--body", body, "-o", "CHANGELOG.md"];
        let output = git_cliff(repo.path(), &args)?;
        assert!(output.status.success());
        assert_eq!(body, fs::read_to_string(&changelog)?);
    }
    Ok(())
}
