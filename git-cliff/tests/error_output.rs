use std::fs;
use std::process::Command;

use git2::{Repository, Signature};
use temp_dir::TempDir;

fn repository() -> Result<TempDir, Box<dyn std::error::Error>> {
    let dir = TempDir::with_prefix("git-cliff-error-")?;
    let repo = Repository::init(dir.path())?;
    let tree = repo.find_tree(repo.index()?.write_tree()?)?;
    let author = Signature::now("Test Author", "test@example.com")?;
    repo.commit(Some("HEAD"), &author, &author, "feat: add wheel", &tree, &[
    ])?;
    Ok(dir)
}

fn failing_stderr(dir: &TempDir, args: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_git-cliff"))
        .current_dir(dir.path())
        .arg("--offline")
        .args(args)
        .output()?;
    assert!(!output.status.success());
    Ok(String::from_utf8(output.stderr)?)
}

#[test]
fn prints_error_message() -> Result<(), Box<dyn std::error::Error>> {
    let dir = repository()?;
    let stderr = failing_stderr(&dir, &["missing..HEAD"])?;
    assert!(
        stderr.contains("\"missing..HEAD\" is not a valid commit range"),
        "{stderr}"
    );
    assert!(!stderr.contains("SetCommitRangeError("), "{stderr}");

    fs::write(dir.path().join("broken.toml"), "[changelog\n")?;
    let stderr = failing_stderr(&dir, &["--config", "broken.toml"])?;
    assert!(stderr.contains("Cannot parse config"), "{stderr}");
    assert!(!stderr.contains("ConfigError("), "{stderr}");
    Ok(())
}
