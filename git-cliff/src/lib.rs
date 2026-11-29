//! A highly customizable changelog generator ⛰️
#![doc(
    html_logo_url = "https://raw.githubusercontent.com/orhun/git-cliff/main/website/static/img/git-cliff.png",
    html_favicon_url = "https://raw.githubusercontent.com/orhun/git-cliff/main/website/static/favicon/favicon.ico"
)]

/// Command-line argument parser.
pub mod args;
mod config_path;
mod file;

/// Custom logger implementation.
pub mod logger;

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use args::{BumpOption, Opt, Sort, Strip};
use clap::ValueEnum;
use git_cliff_core::changelog::Changelog;
use git_cliff_core::commit::{Commit, CommitStatistics, Range};
use git_cliff_core::config::{CommitParser, Config};
use git_cliff_core::embed::{BuiltinConfig, EmbeddedConfig};
use git_cliff_core::error::{Error, Result};
use git_cliff_core::release::Release;
use git_cliff_core::repo::{CommitTags, Repository, SubmoduleRange};
use git_cliff_core::{DEFAULT_CONFIG, IGNORE_FILE};
use glob::Pattern;

/// Checks for a new version on crates.io
#[cfg(feature = "update-informer")]
pub fn check_new_version() {
    use update_informer::Check;
    let pkg_name = env!("CARGO_PKG_NAME");
    let pkg_version = env!("CARGO_PKG_VERSION");
    let informer = update_informer::new(update_informer::registry::Crates, pkg_name, pkg_version);
    if let Some(new_version) = informer.check_version().ok().flatten() &&
        new_version.semver().pre.is_empty()
    {
        tracing::info!("A new version of {pkg_name} is available: v{pkg_version} -> {new_version}",);
    }
}

/// Filters tags according to `skip_tags`, `count_tags`, and `ignore_tags`.
///
/// Tags on the same commit are filtered individually so ignoring or excluding
/// one tag does not drop other tags pointing at that commit.
fn filter_tags(tags: &mut CommitTags, config: &Config) {
    let skip_regex = config.git.skip_tags.as_ref();
    let ignore_regex = config.git.ignore_tags.as_ref();
    let count_tags = config.git.count_tags.as_ref();
    tags.retain(|_, commit_tags| {
        commit_tags.retain(|tag| {
            let name = &tag.name;

            // Keep skip tags to drop commits in the later stage.
            let skip = skip_regex.is_some_and(|r| r.is_match(name));
            if skip {
                return true;
            }

            let count = count_tags.is_none_or(|r| {
                let count_tag = r.is_match(name);
                if count_tag {
                    tracing::debug!("Counting release: {name}");
                }
                count_tag
            });

            let ignore = ignore_regex.is_some_and(|r| {
                if r.as_str().trim().is_empty() {
                    return false;
                }

                let ignore_tag = r.is_match(name);
                if ignore_tag {
                    tracing::debug!("Ignoring release: {name}");
                }
                ignore_tag
            });

            count && !ignore
        });
        !commit_tags.is_empty()
    });
}

/// Produces a commit range on the format `BASE..HEAD`, derived from the
/// command line arguments and repository tags.
///
/// If no commit range could be determined, `None` is returned.
fn determine_commit_range(
    args: &Opt,
    config: &Config,
    repository: &Repository,
) -> Result<Option<String>> {
    let mut tags = repository.tags_by_commit(
        &config.git.tag_pattern,
        args.topo_order,
        args.use_branch_tags,
    )?;
    filter_tags(&mut tags, config);
    determine_commit_range_from_tags(args, config, repository, &tags)
}

/// Produces a commit range from already-fetched and filtered repository tags.
fn determine_commit_range_from_tags(
    args: &Opt,
    config: &Config,
    repository: &Repository,
    tags: &CommitTags,
) -> Result<Option<String>> {
    let mut commit_range = args.range.clone();
    if args.unreleased {
        if let Some(last_tag) = tags.last().map(|(k, _)| k) {
            commit_range = Some(format!("{last_tag}..HEAD"));
        }
    } else if args.latest || args.current {
        if tags.len() < 2 {
            let commits = repository.commits(None, None, None, config.git.topo_order_commits)?;
            if let (Some(tag1), Some(tag2)) = (
                commits.last().map(|c| c.id().to_string()),
                tags.get_index(0).map(|(k, _)| k),
            ) {
                if tags.len() == 1 {
                    commit_range = Some(tag2.to_owned());
                } else {
                    commit_range = Some(format!("{tag1}..{tag2}"));
                }
            }
        } else {
            let mut tag_index = tags.len() - 2;
            if args.current {
                let current_tag_index = repository
                    .current_tag()
                    .as_ref()
                    .and_then(|tag| {
                        tags.iter().position(|(_, commit_tags)| {
                            commit_tags.iter().any(|t| t.name == tag.name)
                        })
                    })
                    .or_else(|| {
                        repository
                            .head_commit_id()
                            .ok()
                            .and_then(|head_id| tags.get_index_of(&head_id))
                    });
                if let Some(current_tag_index) = current_tag_index {
                    match current_tag_index.checked_sub(1) {
                        Some(i) => tag_index = i,
                        None => {
                            return Err(Error::ChangelogError(String::from(
                                "No suitable tags found. Maybe run with '--topo-order'?",
                            )));
                        }
                    }
                } else {
                    return Err(Error::ChangelogError(String::from(
                        "No tag exists for the current commit",
                    )));
                }
            }
            if let (Some(tag1), Some(tag2)) = (
                tags.get_index(tag_index).map(|(k, _)| k),
                tags.get_index(tag_index + 1).map(|(k, _)| k),
            ) {
                commit_range = Some(format!("{tag1}..{tag2}"));
            }
        }
    } else if commit_range.is_none() &&
        let Some(tag_limit) = config.git.limit_tags.filter(|limit| *limit > 0)
    {
        let tag_index = tags.len().saturating_sub(tag_limit);
        if let (Some((tag1, _)), Some((tag2, _))) = (tags.get_index(tag_index), tags.last()) {
            if tag1 == tag2 {
                commit_range = Some(tag2.to_owned());
            } else {
                commit_range = Some(format!("{tag1}..{tag2}"));
            }
        }
    }

    Ok(commit_range)
}

/// Process submodules and add commits to release.
fn process_submodules(
    repository: &'static Repository,
    release: &mut Release,
    topo_order_commits: bool,
) -> Result<()> {
    // Retrieve first and last commit of a release to create a commit range.
    let first_commit = release
        .previous
        .as_ref()
        .and_then(|previous_release| previous_release.commit_id.clone())
        .and_then(|commit_id| repository.find_commit(&commit_id));
    let last_commit = release
        .commit_id
        .clone()
        .and_then(|commit_id| repository.find_commit(&commit_id));

    tracing::debug!("Processing submodule commits in {first_commit:?}..{last_commit:?}");

    // Query repository for submodule changes. For each submodule a
    // SubmoduleRange is created, describing the range of commits in the context
    // of that submodule.
    if let Some(last_commit) = last_commit {
        let submodule_ranges = repository.submodules_range(first_commit.as_ref(), &last_commit)?;
        let submodule_commits = submodule_ranges.iter().filter_map(|submodule_range| {
            // For each submodule, the commit range is exploded into a list of
            // commits.
            let SubmoduleRange {
                repository: sub_repo,
                range: range_str,
            } = submodule_range;
            let commits = sub_repo
                .commits(Some(range_str), None, None, topo_order_commits)
                .ok()
                .map(|commits| commits.iter().map(Commit::from).collect());

            let submodule_path = sub_repo.path().to_string_lossy().into_owned();
            Some(submodule_path).zip(commits)
        });
        // Insert submodule commits into map.
        for (submodule_path, commits) in submodule_commits {
            release.submodule_commits.insert(submodule_path, commits);
        }
    }
    Ok(())
}

/// Initializes the configuration file.
pub fn init_config(name: Option<&str>, config_path: &Path) -> Result<()> {
    init_config_from(name, None, config_path)
}

/// Initializes the configuration file using templates from the given directory.
pub fn init_config_from(
    name: Option<&str>,
    templates_dir: Option<&Path>,
    config_path: &Path,
) -> Result<()> {
    let contents = match name {
        Some(name) => BuiltinConfig::get_config_from(name.to_string(), templates_dir)?,
        None => {
            if let Some(dir) = templates_dir {
                BuiltinConfig::validate_templates_dir(dir)?;
            }
            EmbeddedConfig::get_config()?
        }
    };

    tracing::info!(
        "Saving the configuration file{} to {}",
        name.map(|v| format!(" ({v})")).unwrap_or_default(),
        config_path.display(),
    );

    fs::write(config_path, contents)?;

    Ok(())
}

/// Returns the include pattern that scopes the changelog to `workdir`.
///
/// Diff paths are relative to the repository root and always use `/`, so the
/// pattern is built the same way, with a trailing `/` so that it expands to a
/// `**` glob. Returns `None` if `workdir` is the repository root itself or is
/// outside of it.
fn workdir_include_pattern(root: &Path, workdir: &Path) -> Result<Option<Pattern>> {
    // Both sides are canonicalized: on Windows, `fs::canonicalize` returns a
    // `\\?\` verbatim path, which never starts with the root reported by git.
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let workdir = fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
    let Ok(rel) = workdir.strip_prefix(&root) else {
        return Ok(None);
    };
    if rel.as_os_str().is_empty() {
        return Ok(None);
    }
    // Git diff paths always use `/`, even on Windows; keep the glob separator
    // platform-independent instead of using the native path separator.
    let pattern = rel
        .components()
        .map(|c| format!("{}/", c.as_os_str().to_string_lossy()))
        .collect::<String>();
    Ok(Some(Pattern::new(&pattern)?))
}

/// Processes the tags and commits for creating release entries for the
/// changelog.
///
/// This function uses the configuration and arguments to process the given
/// repository individually.
fn process_repository<'a>(
    repository: &'static Repository,
    config: &mut Config,
    args: &Opt,
) -> Result<Vec<Release<'a>>> {
    let mut tags = repository.tags_by_commit(
        &config.git.tag_pattern,
        args.topo_order,
        args.use_branch_tags,
    )?;
    let recurse_submodules = config.git.recurse_submodules.unwrap_or(false);
    let compute_commit_statistics = args.context || config.uses_commit_statistics()?;
    let compute_commit_short_id = args.context || config.uses_commit_short_id()?;
    filter_tags(&mut tags, config);

    if !config.remote.is_any_set() {
        match repository.upstream_remote() {
            Ok(remote) => {
                if !config.remote.github.is_set() {
                    tracing::debug!("No GitHub remote is set, using remote: {remote}");
                    config.remote.github.owner = remote.owner;
                    config.remote.github.repo = remote.repo;
                    config.remote.github.is_custom = remote.is_custom;
                } else if !config.remote.gitlab.is_set() {
                    tracing::debug!("No GitLab remote is set, using remote: {remote}");
                    config.remote.gitlab.owner = remote.owner;
                    config.remote.gitlab.repo = remote.repo;
                    config.remote.gitlab.is_custom = remote.is_custom;
                } else if !config.remote.gitea.is_set() {
                    tracing::debug!("No Gitea remote is set, using remote: {remote}");
                    config.remote.gitea.owner = remote.owner;
                    config.remote.gitea.repo = remote.repo;
                    config.remote.gitea.is_custom = remote.is_custom;
                } else if !config.remote.bitbucket.is_set() {
                    tracing::debug!("No Bitbucket remote is set, using remote: {remote}");
                    config.remote.bitbucket.owner = remote.owner;
                    config.remote.bitbucket.repo = remote.repo;
                    config.remote.bitbucket.is_custom = remote.is_custom;
                }
            }
            Err(e) => {
                tracing::debug!("Failed to get remote from repository: {e:?}");
            }
        }
    }
    if args.use_native_tls {
        config.remote.enable_native_tls();
    }

    // Print debug information about configuration and arguments.
    tracing::trace!("Arguments: {args:#?}");
    tracing::trace!("Config: {config:#?}");

    // Parse commits.
    let commit_range = determine_commit_range_from_tags(args, config, repository, &tags)?;

    // Include only the current directory if not running from the root repository.
    //
    // NOTE:
    // The conditions for including the current directory when not running from the root repository
    // have grown quite complex. This may warrant additional documentation to explain the behavior.
    //
    // Current logic triggers when all of the following are true:
    // - `cwd` is a child of the repository root but not the root itself
    // - `args.repository` is either None or empty
    // - `args.workdir` is None
    // - `include_path` is currently empty
    //
    // Additionally, if `include_path` is already explicitly set, it might be preferable to append.
    let cwd = env::current_dir()?;
    let mut include_path = config.git.include_paths.clone();
    // When `--workdir` is set, scope the changelog to that directory by turning it
    // into a repo-relative include pattern. Diff paths are relative to the repo
    // root, so the pattern must be too; an absolute or cwd-relative pattern would
    // match nothing and produce an empty changelog (see #1369). If `workdir`
    // resolves to the repo root itself, no filter is added so everything is kept.
    if let Some(workdir) = &args.workdir &&
        let Ok(root) = repository.root_path() &&
        let Some(pattern) = workdir_include_pattern(&root, &cwd.join(workdir))? &&
        !include_path.iter().any(|p| p.as_str() == pattern.as_str())
    {
        include_path.push(pattern);
    }
    if let Ok(root) = repository.root_path() &&
        cwd.starts_with(&root) &&
        cwd != root &&
        args.repository.as_ref().is_none_or(Vec::is_empty) &&
        args.workdir.is_none() &&
        include_path.is_empty()
    {
        let path = cwd.join("**").join("*");
        if let Ok(stripped) = path.strip_prefix(root) {
            tracing::info!(
                "Including changes from the current directory: {}",
                cwd.display()
            );
            include_path = vec![Pattern::new(stripped.to_string_lossy().as_ref())?];
        }
    }

    let include_path = (!include_path.is_empty()).then_some(include_path);
    let exclude_path =
        (!config.git.exclude_paths.is_empty()).then_some(config.git.exclude_paths.clone());
    let mut commits = repository.commits(
        commit_range.as_deref(),
        include_path,
        exclude_path,
        config.git.topo_order_commits,
    )?;
    repository.filter_git_blame_ignore_revs(&mut commits);
    if let Some(commit_limit_value) = config.git.limit_commits {
        commits.truncate(commit_limit_value);
    }

    // Update tags.
    let mut releases = vec![Release::default()];
    let mut tag_timestamp = None;
    if let Some(ref tag) = args.tag {
        if let Some(commit_id) = commits.first().map(|c| c.id().to_string()) {
            let entry = tags.entry(commit_id.clone()).or_default();
            if let Some(existing_tag) = entry.iter().find(|t| t.name == *tag) {
                tracing::warn!(
                    "There is already a tag ({}) for {}",
                    existing_tag.name,
                    commit_id
                );
                tag_timestamp = Some(commits[0].time().seconds());
            } else {
                entry.push(repository.resolve_tag(tag));
            }
        } else {
            releases[0].version = Some(tag.clone());
            releases[0].timestamp = Some(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)?
                    .as_secs()
                    .try_into()?,
            );
        }
    }

    // Assign commits to releases by graph reachability instead of their
    // position in the linearized log.
    // Only tags present in the walk can be release boundaries.
    let commit_ids: HashSet<_> = commits.iter().map(|commit| commit.id()).collect();
    let ownership = repository
        .commit_tag_ownership_for_commits(tags.keys().map(String::as_str), &commit_ids)?;

    // Group commits by owning tag in a single pass, keeping each group
    // oldest-first. Unowned commits remain unreleased.
    let mut groups: HashMap<&str, Vec<_>> = HashMap::new();
    let mut unreleased = Vec::new();
    for commit in commits.iter().rev() {
        match ownership.get(&commit.id()) {
            Some(tag_id) => groups.entry(tag_id).or_default().push(commit),
            None => unreleased.push(commit),
        }
    }

    // Emit tagged groups oldest to newest so the loop below closes releases in
    // order, followed by the unreleased commits.
    let mut ordered_commits = Vec::with_capacity(commits.len());
    for tag_id in tags.keys() {
        let Some(mut group) = groups.remove(tag_id.as_str()) else {
            continue;
        };
        // The tagged commit is the release tip, so close the group with it.
        if let Some(pos) = group
            .iter()
            .position(|commit| commit.id().to_string() == *tag_id)
        {
            let tag_commit = group.remove(pos);
            group.push(tag_commit);
        }
        ordered_commits.extend(group);
    }
    ordered_commits.extend(unreleased);

    // Process releases.
    let mut previous_release = Release::default();
    let mut first_processed_tag = None;
    let repository_path = repository.root_path()?.to_string_lossy().into_owned();
    for git_commit in ordered_commits {
        let release = releases.last_mut().unwrap();
        let mut commit = Commit::from(git_commit);
        if compute_commit_short_id {
            commit.set_short_id(git_commit)?;
        }
        if compute_commit_statistics {
            commit.statistics = match repository.commit_statistics(git_commit) {
                Ok(statistics) => statistics,
                Err(err)
                    if matches!(
                        &err,
                        Error::GitError(git_err) if git_err.message().contains("object not found")
                    ) =>
                {
                    tracing::warn!(
                        "Skipping diff statistics for commit {} because a Git object is missing: \
                         {err}",
                        commit.id,
                    );
                    CommitStatistics::default()
                }
                Err(err) => return Err(err),
            }
        }
        let commit_id = commit.id.clone();
        release.commits.push(commit);
        release.repository = Some(repository_path.clone());
        release.commit_id = Some(commit_id.clone());
        if let Some(commit_tags) = tags.get(&commit_id) {
            let base_commits = (commit_tags.len() > 1).then(|| release.commits.clone());
            for (idx, tag) in commit_tags.iter().enumerate() {
                let current_release = if idx == 0 {
                    releases.last_mut().unwrap()
                } else {
                    releases.push(Release {
                        commits: base_commits.clone().unwrap_or_default(),
                        repository: Some(repository_path.clone()),
                        commit_id: Some(commit_id.clone()),
                        ..Default::default()
                    });
                    releases.last_mut().unwrap()
                };
                current_release.version = Some(tag.name.clone());
                current_release.message.clone_from(&tag.message);
                current_release.timestamp = if args.tag.as_deref() == Some(tag.name.as_str()) {
                    match tag_timestamp {
                        Some(timestamp) => Some(timestamp),
                        None => Some(
                            SystemTime::now()
                                .duration_since(UNIX_EPOCH)?
                                .as_secs()
                                .try_into()?,
                        ),
                    }
                } else {
                    Some(git_commit.time().seconds())
                };
                if first_processed_tag.is_none() {
                    first_processed_tag = Some(tag);
                }
                previous_release.previous = None;
                current_release.previous = Some(Box::new(previous_release));
                previous_release = current_release.clone();
            }
            releases.push(Release::default());
        }
    }

    debug_assert!(!releases.is_empty());

    if releases.len() > 1 {
        previous_release.previous = None;
        releases.last_mut().unwrap().previous = Some(Box::new(previous_release));
    }

    if args.sort == Sort::Newest {
        for release in &mut releases {
            release.commits.reverse();
        }
    }

    // Add custom commit messages to the latest release.
    if let Some(custom_commits) = &args.with_commit {
        releases
            .last_mut()
            .unwrap()
            .commits
            .extend(custom_commits.iter().cloned().map(Commit::from));
    }

    // Set the previous release if the first release does not have one set.
    if releases[0]
        .previous
        .as_ref()
        .and_then(|p| p.version.as_ref())
        .is_none()
    {
        // Get the previous tag of the first processed tag in the release loop.
        let first_tag = first_processed_tag
            .map(|tag| {
                tags.iter()
                    .position(|(_, commit_tags)| commit_tags.iter().any(|t| t.name == tag.name))
                    .and_then(|i| i.checked_sub(1))
                    .and_then(|i| tags.get_index(i))
            })
            .or_else(|| Some(tags.last()))
            .flatten()
            .and_then(|(commit_id, commit_tags)| commit_tags.last().map(|tag| (commit_id, tag)));

        // Set the previous release if the first tag is found.
        if let Some((commit_id, tag)) = first_tag {
            let previous_release = Release {
                commit_id: Some(commit_id.clone()),
                version: Some(tag.name.clone()),
                timestamp: Some(
                    repository
                        .find_commit(commit_id)
                        .map(|v| v.time().seconds())
                        .unwrap_or_default(),
                ),
                ..Default::default()
            };
            releases[0].previous = Some(Box::new(previous_release));
        }
    }

    for release in &mut releases {
        // Set the commit ranges for all releases
        if !release.commits.is_empty() {
            release.commit_range = Some(match args.sort {
                Sort::Oldest => Range::new(
                    release.commits.first().unwrap(),
                    release.commits.last().unwrap(),
                ),
                Sort::Newest => Range::new(
                    release.commits.last().unwrap(),
                    release.commits.first().unwrap(),
                ),
            });
        }
        if recurse_submodules {
            process_submodules(repository, release, config.git.topo_order_commits)?;
        }
    }

    // Set custom message for the latest release.
    if let Some(message) = &args.with_tag_message &&
        let Some(latest_release) = releases
            .iter_mut()
            .rfind(|release| !release.commits.is_empty())
    {
        latest_release.message = Some(message.to_owned());
    }

    Ok(releases)
}

/// Runs `git-cliff`.
///
/// # Example
///
/// ```no_run
/// use clap::Parser;
/// use git_cliff::args::Opt;
/// use git_cliff_core::error::Result;
///
/// fn main() -> Result<()> {
///     let args = Opt::parse();
///     git_cliff::run(args)?;
///     Ok(())
/// }
/// ```
pub fn run<'a>(args: Opt) -> Result<Changelog<'a>> {
    run_with_changelog_modifier(args, |_| Ok(()))
}

/// Runs `git-cliff` with a changelog modifier.
///
/// This is useful if you want to modify the [`Changelog`] before
/// it's written or the context is printed (depending how git-cliff is started).
///
/// # Example
///
/// ```no_run
/// use clap::Parser;
/// use git_cliff::args::Opt;
/// use git_cliff_core::error::Result;
///
/// fn main() -> Result<()> {
///     let args = Opt::parse();
///
///     git_cliff::run_with_changelog_modifier(args, |changelog| {
///         println!("Releases: {:?}", changelog.releases);
///         Ok(())
///     })?;
///
///     Ok(())
/// }
/// ```
pub fn run_with_changelog_modifier<'a>(
    mut args: Opt,
    changelog_modifier: impl FnOnce(&mut Changelog) -> Result<()>,
) -> Result<Changelog<'a>> {
    // Retrieve the built-in configuration.
    let builtin_config = args
        .config
        .as_ref()
        .map(|config| BuiltinConfig::parse(config.to_string_lossy().to_string()));

    // Set the working directory.
    if let Some(ref workdir) = args.workdir {
        if let Some(config) = &args.config {
            args.config = Some(workdir.join(config));
        }
        match args.repository.as_mut() {
            Some(repository) => {
                repository
                    .iter_mut()
                    .for_each(|r| *r = workdir.join(r.clone()));
            }
            None => args.repository = Some(vec![workdir.clone()]),
        }
        if let Some(changelog) = args.prepend {
            args.prepend = Some(workdir.join(changelog));
        }
        if let Some(body_file) = args.body_file {
            args.body_file = Some(workdir.join(body_file));
        }
    }

    // Parse the configuration file, loading the default configuration if none
    // is found. The filesystem is only consulted once `--config-url` and the
    // built-in configurations have been ruled out, so that naming a built-in
    // configuration does not report a missing file.
    let style = args.style.as_deref();
    let mut config = if let Some(url) = &args.config_url {
        tracing::debug!("Using configuration file from: {url}");
        #[cfg(feature = "remote")]
        {
            let contents = reqwest::blocking::get(url.clone())?
                .error_for_status()?
                .text()?;
            Config::parse_with_style(&contents, style)?
        }
        #[cfg(not(feature = "remote"))]
        unreachable!("This option is not available without the 'remote' build-time feature");
    } else if let Some(Ok((config, name))) = builtin_config {
        tracing::info!("Using built-in configuration file: {name}");
        if style.is_some() {
            Config::parse_with_style(&BuiltinConfig::get_config(name)?, style)?
        } else {
            config
        }
    } else if let Some(config_path) = config_path::resolve_config_path(
        args.config.as_deref(),
        args.workdir.as_deref(),
        &env::current_dir()?,
        Config::retrieve_user_config_path,
    ) {
        #[allow(clippy::unnecessary_debug_formatting)]
        {
            tracing::info!("Using configuration from: {}", config_path.display());
        }
        Config::load_with_style(&config_path, style)?
    } else if let Some(contents) = Config::read_from_manifest()? {
        Config::parse_with_style(&contents, style)?
    } else {
        #[allow(clippy::unnecessary_debug_formatting)]
        if !args.context {
            tracing::warn!(
                "{:?} is not found, using the default configuration",
                args.config.as_deref().unwrap_or(Path::new(DEFAULT_CONFIG))
            );
        }
        Config::parse_with_style(&EmbeddedConfig::get_config()?, style)?
    };

    // Update the configuration based on command line arguments and vice versa.
    let output = args.output.clone().or(config.changelog.output.clone());
    match args.strip {
        Some(Strip::Header) => {
            config.changelog.header = None;
        }
        Some(Strip::Footer) => {
            config.changelog.footer = None;
        }
        Some(Strip::All) => {
            config.changelog.header = None;
            config.changelog.footer = None;
        }
        None => {}
    }
    if args.prepend.is_some() {
        config.changelog.footer = None;
        if !(args.unreleased || args.latest || args.range.is_some()) {
            return Err(Error::ArgumentError(String::from(
                "'-u' or '-l' is not specified",
            )));
        }
    }
    if output.is_some() && args.prepend.is_some() && output.as_ref() == args.prepend.as_ref() {
        return Err(Error::ArgumentError(String::from(
            "'-o' and '-p' can only be used together if they point to different files",
        )));
    }
    if let Some(body) = if let Some(body_file) = &args.body_file {
        Some(fs::read_to_string(body_file)?)
    } else {
        args.body.clone()
    } {
        config.changelog.body = body;
    }
    if args.sort == Sort::Oldest {
        args.sort = Sort::from_str(&config.git.sort_commits, true)
            .expect("Incorrect config value for 'sort_commits'");
    }
    if !args.topo_order {
        args.topo_order = config.git.topo_order;
    }

    if !args.use_branch_tags {
        args.use_branch_tags = config.git.use_branch_tags;
    }

    if args.github_token.is_some() {
        config.remote.github.token.clone_from(&args.github_token);
    }
    if args.gitlab_token.is_some() {
        config.remote.gitlab.token.clone_from(&args.gitlab_token);
    }
    if args.gitea_token.is_some() {
        config.remote.gitea.token.clone_from(&args.gitea_token);
    }
    if args.bitbucket_token.is_some() {
        config
            .remote
            .bitbucket
            .token
            .clone_from(&args.bitbucket_token);
    }
    if args.azure_devops_token.is_some() {
        config
            .remote
            .azure_devops
            .token
            .clone_from(&args.azure_devops_token);
    }
    if let Some(http_timeout) = args.http_timeout {
        let timeout = std::time::Duration::from_secs(http_timeout);
        config.remote.github.http_timeout = timeout;
        config.remote.gitlab.http_timeout = timeout;
        config.remote.gitea.http_timeout = timeout;
        config.remote.bitbucket.http_timeout = timeout;
        config.remote.azure_devops.http_timeout = timeout;
    }
    if args.offline {
        config.remote.offline = args.offline;
    }
    if let Some(ref remote) = args.github_repo {
        config.remote.github.owner.clone_from(&remote.0.owner);
        config.remote.github.repo.clone_from(&remote.0.repo);
        config.remote.github.is_custom = true;
    }
    if let Some(ref remote) = args.gitlab_repo {
        config.remote.gitlab.owner.clone_from(&remote.0.owner);
        config.remote.gitlab.repo.clone_from(&remote.0.repo);
        config.remote.gitlab.is_custom = true;
    }
    if let Some(ref remote) = args.bitbucket_repo {
        config.remote.bitbucket.owner.clone_from(&remote.0.owner);
        config.remote.bitbucket.repo.clone_from(&remote.0.repo);
        config.remote.bitbucket.is_custom = true;
    }
    if let Some(ref remote) = args.gitea_repo {
        config.remote.gitea.owner.clone_from(&remote.0.owner);
        config.remote.gitea.repo.clone_from(&remote.0.repo);
        config.remote.gitea.is_custom = true;
    }
    if let Some(ref remote) = args.azure_devops_repo {
        config.remote.azure_devops.owner.clone_from(&remote.0.owner);
        config.remote.azure_devops.repo.clone_from(&remote.0.repo);
        config.remote.azure_devops.is_custom = true;
    }
    if args.no_exec {
        config
            .git
            .commit_preprocessors
            .iter_mut()
            .for_each(|v| v.replace_command = None);
        config
            .changelog
            .postprocessors
            .iter_mut()
            .for_each(|v| v.replace_command = None);
    }
    if args.skip_tags.is_some() {
        config.git.skip_tags.clone_from(&args.skip_tags);
    }
    config.git.skip_tags = config.git.skip_tags.filter(|r| !r.as_str().is_empty());
    if args.tag_pattern.is_some() {
        config.git.tag_pattern.clone_from(&args.tag_pattern);
    }
    if args.tag.is_some() {
        config.bump.initial_tag.clone_from(&args.tag);
    }
    if args.ignore_tags.is_some() {
        config.git.ignore_tags.clone_from(&args.ignore_tags);
    }
    if args.count_tags.is_some() {
        config.git.count_tags.clone_from(&args.count_tags);
    }
    if args.limit_tags.is_some() {
        config.git.limit_tags = args.limit_tags;
    }
    if let Some(include_path) = &args.include_path {
        config
            .git
            .include_paths
            .extend(include_path.iter().cloned());
    }
    if let Some(exclude_path) = &args.exclude_path {
        config
            .git
            .exclude_paths
            .extend(exclude_path.iter().cloned());
    }

    // Process commits and releases for the changelog.
    if let Some(BumpOption::Specific(bump_type)) = args.bump {
        config.bump.bump_type = Some(bump_type);
    }

    // Generate changelog from context.
    let mut changelog: Changelog = if let Some(context_path) = args.from_context {
        let mut input: Box<dyn io::Read> = if context_path == Path::new("-") {
            Box::new(io::stdin())
        } else {
            Box::new(File::open(context_path)?)
        };
        let mut changelog = Changelog::from_context(&mut input, config)?;
        changelog.add_remote_context()?;
        changelog
    } else {
        // Process the repositories.
        let repositories: Vec<Repository> = if let Some(paths) = &args.repository {
            paths
                .iter()
                .map(|p| {
                    let abs_path = fs::canonicalize(p)?;
                    Repository::discover(abs_path)
                })
                .collect::<Result<Vec<_>>>()?
        } else {
            let cwd = env::current_dir()?;
            vec![Repository::discover(cwd)?]
        };
        let mut releases = Vec::<Release>::new();
        let mut commit_range = None;
        for repository in repositories {
            // Skip commits
            let mut skip_list = Vec::new();
            let ignore_file = repository.root_path()?.join(IGNORE_FILE);
            if ignore_file.exists() {
                let contents = fs::read_to_string(ignore_file)?;
                let commits = contents
                    .lines()
                    .filter(|v| !(v.starts_with('#') || v.trim().is_empty()))
                    .map(|v| String::from(v.trim()))
                    .collect::<Vec<String>>();
                skip_list.extend(commits);
            }
            if let Some(ref skip_commit) = args.skip_commit {
                skip_list.extend(skip_commit.clone());
            }
            for sha1 in skip_list {
                config.git.commit_parsers.insert(0, CommitParser {
                    sha: Some(sha1.clone()),
                    skip: Some(true),
                    ..Default::default()
                });
            }

            // The commit range, used for determining the remote commits to include
            // in the changelog, doesn't make sense if multiple repositories are
            // specified. As such, pick the commit range from the last given
            // repository.
            commit_range = determine_commit_range(&args, &config, &repository)?;

            releases.extend(process_repository(
                Box::leak(Box::new(repository)),
                &mut config,
                &args,
            )?);
        }
        Changelog::new(releases, config, commit_range.as_deref())?
    };
    changelog_modifier(&mut changelog)?;

    Ok(changelog)
}

/// Writes the changelog to a file.
pub fn write_changelog<W: io::Write>(
    args: &Opt,
    mut changelog: Changelog<'_>,
    mut out: W,
) -> Result<()> {
    let output = args
        .output
        .clone()
        .or(changelog.config.changelog.output.clone());
    // Markdown formatting only makes sense for Markdown output. Detect it from
    // the file extension (stdout and extension-less paths are treated as
    // Markdown, matching git-cliff's default output). The prepend target is a
    // destination too, so its extension is checked as well.
    if changelog.config.changelog.format {
        let is_markdown_path = |path: &PathBuf| {
            path.extension()
                .is_none_or(|ext| ext.eq_ignore_ascii_case("md"))
        };
        let is_markdown = output.as_ref().is_none_or(is_markdown_path) &&
            args.prepend.as_ref().is_none_or(is_markdown_path);
        if !is_markdown {
            tracing::warn!(
                "`changelog.format` is enabled but the output is not Markdown; skipping formatting"
            );
            changelog.config.changelog.format = false;
        }
    }
    if args.bump.is_some() || args.bumped_version {
        let current_version = changelog.releases.first().and_then(|release| {
            release.version.clone().or_else(|| {
                release
                    .previous
                    .as_ref()
                    .and_then(|previous| previous.version.clone())
            })
        });
        let next_version = if let Some(next_version) = changelog.bump_version()? {
            if current_version.as_ref() == Some(&next_version) {
                tracing::warn!(
                    "The next version is the same as the current version, there is nothing to bump"
                );
            }
            next_version
        } else if let Some(last_version) =
            changelog.releases.first().cloned().and_then(|v| v.version)
        {
            tracing::warn!("There is nothing to bump");
            last_version
        } else if changelog.releases.is_empty() {
            changelog.config.bump.get_initial_tag()
        } else {
            return Ok(());
        };
        if let Some(tag_pattern) = &changelog.config.git.tag_pattern &&
            !tag_pattern.is_match(&next_version)
        {
            return Err(Error::ChangelogError(format!(
                "Next version ({next_version}) does not match the tag pattern: {tag_pattern}",
            )));
        }
        if args.bumped_version {
            if changelog.config.changelog.output.is_none() {
                writeln!(out, "{next_version}")?;
            } else {
                writeln!(io::stdout(), "{next_version}")?;
            }
            return Ok(());
        }
    }
    if args.context {
        changelog.write_context(&mut out)?;
        return Ok(());
    }
    if let Some(path) = &args.prepend {
        let changelog_before = fs::read_to_string(path)?;
        file::write(path, |out| {
            changelog.prepend(changelog_before, out)?;
            Ok(())
        })?;
    }
    if output.is_some() || args.prepend.is_none() {
        changelog.generate(&mut out)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use temp_dir::TempDir;

    use super::*;

    #[test]
    fn workdir_include_pattern_is_repo_relative_with_forward_slashes() -> Result<()> {
        let root = TempDir::with_prefix("git-cliff-")?;
        let workdir = root.path().join("sub").join("dir");
        fs::create_dir_all(&workdir)?;
        assert_eq!(
            Some("sub/dir/"),
            workdir_include_pattern(root.path(), &workdir)?
                .as_ref()
                .map(Pattern::as_str)
        );
        Ok(())
    }

    #[test]
    fn workdir_include_pattern_is_none_for_repo_root() -> Result<()> {
        let root = TempDir::with_prefix("git-cliff-")?;
        assert_eq!(None, workdir_include_pattern(root.path(), root.path())?);
        Ok(())
    }

    fn run_git(dir: &Path, args: &[&str], env_vars: &[(&str, &str)]) {
        let mut cmd = std::process::Command::new("git");
        cmd.args(args).current_dir(dir);
        for (k, v) in env_vars {
            cmd.env(k, v);
        }
        let output = cmd.output().expect("failed to execute git");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_test_repo() -> TempDir {
        let dir = TempDir::with_prefix("git-cliff-multi-tag-").expect("failed to create temp dir");
        run_git(dir.path(), &["init"], &[]);
        run_git(dir.path(), &["config", "user.name", "test"], &[]);
        run_git(
            dir.path(),
            &["config", "user.email", "test@example.com"],
            &[],
        );
        run_git(dir.path(), &["config", "tag.gpgsign", "false"], &[]);
        fs::write(
            dir.path().join("cliff.toml"),
            r#"
[changelog]
body = """
{% if version %}## {{ version }}{% else %}## unreleased{% endif %}
{% for commit in commits %}- {{ commit.message }}
{% endfor %}
"""

[git]
conventional_commits = true
filter_unconventional = false
commit_parsers = [
    { message = "^feat", group = "Features" },
    { message = "^fix", group = "Bug Fixes" },
    { message = ".*", group = "Other" },
]
"#,
        )
        .expect("failed to write cliff.toml");
        dir
    }

    fn run_cliff_in_repo(dir: &Path, extra_args: &[&str]) -> Result<Changelog<'static>> {
        use clap::Parser;
        let repo_str = dir.to_string_lossy().into_owned();
        let config_str = dir.join("cliff.toml").to_string_lossy().into_owned();
        let mut argv = vec![
            "git-cliff".to_string(),
            "--repository".to_string(),
            repo_str,
            "--config".to_string(),
            config_str,
            "--offline".to_string(),
        ];
        argv.extend(extra_args.iter().map(|s| (*s).to_string()));
        let args = Opt::try_parse_from(argv).expect("failed to parse test args");
        run(args)
    }

    #[test]
    fn multiple_tags_on_single_commit_generate_separate_releases() -> Result<()> {
        let dir = init_test_repo();
        let path = dir.path();

        run_git(
            path,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "feat: dual release",
            ],
            &[
                ("GIT_AUTHOR_DATE", "2024-01-01T00:00:00Z"),
                ("GIT_COMMITTER_DATE", "2024-01-01T00:00:00Z"),
            ],
        );
        run_git(path, &["tag", "pkg-a/v1.0.0"], &[]);
        run_git(path, &["tag", "pkg-b/v1.0.0"], &[]);

        let changelog = run_cliff_in_repo(path, &[])?;
        let versions: Vec<_> = changelog
            .releases
            .iter()
            .map(|r| r.version.as_deref())
            .collect();
        assert_eq!(versions, vec![Some("pkg-b/v1.0.0"), Some("pkg-a/v1.0.0")]);
        assert_eq!(changelog.releases[0].commits.len(), 1);
        assert_eq!(changelog.releases[1].commits.len(), 1);
        Ok(())
    }

    #[test]
    fn multiple_tags_on_single_commit_with_ignore_tags() -> Result<()> {
        let dir = init_test_repo();
        let path = dir.path();

        run_git(
            path,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "feat: beta 1",
            ],
            &[
                ("GIT_AUTHOR_DATE", "2024-01-01T00:00:00Z"),
                ("GIT_COMMITTER_DATE", "2024-01-01T00:00:00Z"),
            ],
        );
        run_git(path, &["tag", "v1.0.0-rc.1"], &[]);

        run_git(
            path,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "feat: final",
            ],
            &[
                ("GIT_AUTHOR_DATE", "2024-01-02T00:00:00Z"),
                ("GIT_COMMITTER_DATE", "2024-01-02T00:00:00Z"),
            ],
        );
        run_git(path, &["tag", "v1.0.0-rc.2"], &[]);
        run_git(path, &["tag", "v1.0.0"], &[]);

        let changelog = run_cliff_in_repo(path, &["--ignore-tags", ".*-rc.*"])?;
        let versions: Vec<_> = changelog
            .releases
            .iter()
            .map(|r| r.version.as_deref())
            .collect();
        assert_eq!(versions, vec![Some("v1.0.0")]);
        assert_eq!(changelog.releases[0].commits.len(), 2);
        Ok(())
    }

    #[test]
    fn tag_flag_on_commit_that_already_has_different_tag() -> Result<()> {
        let dir = init_test_repo();
        let path = dir.path();

        run_git(
            path,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "feat: shared change",
            ],
            &[
                ("GIT_AUTHOR_DATE", "2024-01-01T00:00:00Z"),
                ("GIT_COMMITTER_DATE", "2024-01-01T00:00:00Z"),
            ],
        );
        run_git(path, &["tag", "math/v1.0.0-rc.0"], &[]);

        let changelog = run_cliff_in_repo(path, &["--tag", "log/v0.1.0"])?;
        let versions: Vec<_> = changelog
            .releases
            .iter()
            .map(|r| r.version.as_deref())
            .collect();
        assert_eq!(versions, vec![Some("log/v0.1.0"), Some("math/v1.0.0-rc.0")]);
        Ok(())
    }

    #[test]
    fn current_flag_with_multiple_tags_and_tag_pattern() -> Result<()> {
        let dir = init_test_repo();
        let path = dir.path();

        run_git(
            path,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "feat: baseline",
            ],
            &[
                ("GIT_AUTHOR_DATE", "2024-01-01T00:00:00Z"),
                ("GIT_COMMITTER_DATE", "2024-01-01T00:00:00Z"),
            ],
        );
        run_git(path, &["tag", "Proj1-1.0.0"], &[]);
        run_git(path, &["tag", "Proj2-1.0.0"], &[]);

        run_git(
            path,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "fix: second",
            ],
            &[
                ("GIT_AUTHOR_DATE", "2024-01-02T00:00:00Z"),
                ("GIT_COMMITTER_DATE", "2024-01-02T00:00:00Z"),
            ],
        );
        run_git(path, &["tag", "Proj1-2.0.0"], &[]);
        run_git(path, &["tag", "Proj2-2.0.0"], &[]);

        let changelog = run_cliff_in_repo(path, &["--current", "--tag-pattern", "^Proj2-"])?;
        let versions: Vec<_> = changelog
            .releases
            .iter()
            .map(|r| r.version.as_deref())
            .collect();
        assert_eq!(versions, vec![Some("Proj2-2.0.0")]);
        assert_eq!(
            changelog.releases[0]
                .previous
                .as_ref()
                .and_then(|p| p.version.as_deref()),
            Some("Proj2-1.0.0")
        );

        // An untagged commit on top of tagged commits still fails `--current`.
        run_git(
            path,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "feat: untagged",
            ],
            &[
                ("GIT_AUTHOR_DATE", "2024-01-03T00:00:00Z"),
                ("GIT_COMMITTER_DATE", "2024-01-03T00:00:00Z"),
            ],
        );
        let err = run_cliff_in_repo(path, &["--current", "--tag-pattern", "^Proj2-"]);
        assert!(err.is_err());
        Ok(())
    }

    #[test]
    fn multiple_tags_on_single_commit_with_skip_and_count_tags() -> Result<()> {
        let dir = init_test_repo();
        let path = dir.path();

        run_git(
            path,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "feat: initial",
            ],
            &[
                ("GIT_AUTHOR_DATE", "2024-01-01T00:00:00Z"),
                ("GIT_COMMITTER_DATE", "2024-01-01T00:00:00Z"),
            ],
        );
        run_git(path, &["tag", "v0.1.0"], &[]);

        run_git(
            path,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "feat: release",
            ],
            &[
                ("GIT_AUTHOR_DATE", "2024-01-02T00:00:00Z"),
                ("GIT_COMMITTER_DATE", "2024-01-02T00:00:00Z"),
            ],
        );
        run_git(path, &["tag", "v1.0.0-beta.1"], &[]);
        run_git(path, &["tag", "v1.0.0"], &[]);

        // Skipping beta tag keeps the co-located stable release and re-links its previous.
        let skipped = run_cliff_in_repo(path, &["--skip-tags", ".*-beta.*"])?;
        let versions: Vec<_> = skipped
            .releases
            .iter()
            .map(|r| r.version.as_deref())
            .collect();
        assert_eq!(versions, vec![Some("v1.0.0"), Some("v0.1.0")]);
        assert_eq!(
            skipped.releases[0]
                .previous
                .as_ref()
                .and_then(|p| p.version.as_deref()),
            Some("v0.1.0")
        );

        // Counting only stable tags drops the co-located beta tag without dropping v1.0.0.
        let counted = run_cliff_in_repo(path, &["--count-tags", r"^v\d+\.\d+\.\d+$"])?;
        let counted_versions: Vec<_> = counted
            .releases
            .iter()
            .map(|r| r.version.as_deref())
            .collect();
        assert_eq!(counted_versions, vec![Some("v1.0.0"), Some("v0.1.0")]);
        Ok(())
    }

    #[test]
    fn multiple_tags_mixed_annotated_lightweight_across_commits() -> Result<()> {
        let dir = init_test_repo();
        let path = dir.path();

        run_git(
            path,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "feat: first",
            ],
            &[
                ("GIT_AUTHOR_DATE", "2024-01-01T00:00:00Z"),
                ("GIT_COMMITTER_DATE", "2024-01-01T00:00:00Z"),
            ],
        );
        run_git(path, &["tag", "v0.1.0"], &[]);

        run_git(
            path,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "feat: shared",
            ],
            &[
                ("GIT_AUTHOR_DATE", "2024-01-02T00:00:00Z"),
                ("GIT_COMMITTER_DATE", "2024-01-02T00:00:00Z"),
            ],
        );
        run_git(path, &["tag", "pkg-a/v1.0.0"], &[]);
        run_git(
            path,
            &[
                "tag",
                "-a",
                "pkg-b/v1.0.0",
                "--no-sign",
                "-m",
                "pkg-b notes",
            ],
            &[("GIT_COMMITTER_DATE", "2024-01-02T01:00:00Z")],
        );

        run_git(
            path,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "fix: followup",
            ],
            &[
                ("GIT_AUTHOR_DATE", "2024-01-03T00:00:00Z"),
                ("GIT_COMMITTER_DATE", "2024-01-03T00:00:00Z"),
            ],
        );
        run_git(path, &["tag", "v0.2.0"], &[]);

        run_git(
            path,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "feat: wip",
            ],
            &[
                ("GIT_AUTHOR_DATE", "2024-01-04T00:00:00Z"),
                ("GIT_COMMITTER_DATE", "2024-01-04T00:00:00Z"),
            ],
        );

        let changelog = run_cliff_in_repo(path, &[])?;
        let versions: Vec<_> = changelog
            .releases
            .iter()
            .map(|r| r.version.as_deref())
            .collect();
        assert_eq!(versions, vec![
            None,
            Some("v0.2.0"),
            Some("pkg-b/v1.0.0"),
            Some("pkg-a/v1.0.0"),
            Some("v0.1.0"),
        ]);
        // Annotated and lightweight tag messages remain distinct.
        assert_eq!(
            changelog.releases[2].message.as_deref(),
            Some("pkg-b notes")
        );
        assert_eq!(changelog.releases[3].message.as_deref(), None);
        // Each release has its expected previous version.
        assert_eq!(
            changelog.releases[1]
                .previous
                .as_ref()
                .and_then(|p| p.version.as_deref()),
            Some("pkg-b/v1.0.0")
        );
        assert_eq!(
            changelog.releases[2]
                .previous
                .as_ref()
                .and_then(|p| p.version.as_deref()),
            Some("pkg-a/v1.0.0")
        );
        assert_eq!(
            changelog.releases[3]
                .previous
                .as_ref()
                .and_then(|p| p.version.as_deref()),
            Some("v0.1.0")
        );

        // Passing `--tag` with an already-existing tag name on HEAD does not duplicate it.
        run_git(path, &["tag", "v0.3.0"], &[]);
        let same_tag = run_cliff_in_repo(path, &["--tag", "v0.3.0"])?;
        let count_v030 = same_tag
            .releases
            .iter()
            .filter(|r| r.version.as_deref() == Some("v0.3.0"))
            .count();
        assert_eq!(count_v030, 1);

        // `--latest` when the latest commit has multiple tags still includes that commit's
        // releases.
        run_git(path, &["tag", "pkg-a/v1.1.0"], &[]);
        let latest = run_cliff_in_repo(path, &["--latest"])?;
        let latest_versions: Vec<_> = latest
            .releases
            .iter()
            .map(|r| r.version.as_deref())
            .collect();
        assert_eq!(latest_versions, vec![Some("v0.3.0"), Some("pkg-a/v1.1.0")]);
        assert_eq!(
            latest.releases[1]
                .previous
                .as_ref()
                .and_then(|p| p.version.as_deref()),
            Some("v0.2.0")
        );
        Ok(())
    }
}
