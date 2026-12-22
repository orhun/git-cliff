use std::fs;
use std::path::Path;
use std::process::Command;

use git2::{Repository, Signature};
use temp_dir::TempDir;

const MANIFEST: &str = r#"
[package]
name = "manifest-test"
version = "0.1.0"

[package.metadata.git-cliff.changelog]
body = "Manifest style: {% for commit in commits %}{{ commit.message }}{% endfor %}"
"#;

fn repository(with_subdir_file: bool) -> Result<TempDir, Box<dyn std::error::Error>> {
    let dir = TempDir::with_prefix("git-cliff-manifest-")?;
    let repo = Repository::init(dir.path())?;
    let mut index = repo.index()?;
    if with_subdir_file {
        fs::create_dir_all(dir.path().join("sub"))?;
        fs::write(dir.path().join("sub/file.txt"), "hello\n")?;
        index.add_path(Path::new("sub/file.txt"))?;
    }
    let tree = repo.find_tree(index.write_tree()?)?;
    let signature = Signature::now("Test Author", "test@example.com")?;
    repo.commit(
        Some("HEAD"),
        &signature,
        &signature,
        "feat: initial",
        &tree,
        &[],
    )?;
    fs::create_dir_all(dir.path().join("sub"))?;
    fs::write(dir.path().join("sub/Cargo.toml"), MANIFEST)?;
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
fn explicit_manifest_config_path_is_used() -> Result<(), Box<dyn std::error::Error>> {
    let repo = repository(false)?;
    let output = stdout(
        git_cliff(repo.path())
            .args(["--config", "sub/Cargo.toml"])
            .output()?,
    );
    assert!(
        output.contains("Manifest style:"),
        "expected configuration from sub/Cargo.toml, got: {output}"
    );
    Ok(())
}

#[test]
fn workdir_manifest_config_is_discovered() -> Result<(), Box<dyn std::error::Error>> {
    let repo = repository(true)?;
    let output = stdout(git_cliff(repo.path()).args(["--workdir", "sub"]).output()?);
    assert!(
        output.contains("Manifest style:"),
        "expected configuration from workdir sub/Cargo.toml, got: {output}"
    );
    Ok(())
}
