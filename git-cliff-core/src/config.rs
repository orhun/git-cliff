use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::LazyLock;
use std::time::Duration;
use std::{fmt, fs};

use etcetera::{BaseStrategy, choose_base_strategy};
use glob::Pattern;
use regex::{Regex, RegexBuilder};
use secrecy::SecretString;
use serde::{Deserialize, Serialize};

use crate::embed::EmbeddedConfig;
use crate::error::Result;
use crate::template::Template;
use crate::{CONFIG_FILES, DEFAULT_CONFIG, command, error, statistics};

/// Default initial tag.
const DEFAULT_INITIAL_TAG: &str = "0.1.0";

/// Manifest file information and regex for matching contents.
#[derive(Debug)]
struct ManifestInfo {
    /// Path of the manifest.
    path: PathBuf,
    /// Regular expression for matching metadata in the manifest.
    regex: Regex,
}

/// Array containing manifest information for Rust and Python projects.
static MANIFEST_INFO: LazyLock<Vec<ManifestInfo>> = LazyLock::new(|| {
    vec![
        ManifestInfo {
            path: PathBuf::from("Cargo.toml"),
            regex: RegexBuilder::new(r"^\[(?:workspace|package)\.metadata\.git\-cliff\.")
                .multi_line(true)
                .build()
                .expect("failed to build regex"),
        },
        ManifestInfo {
            path: PathBuf::from("pyproject.toml"),
            regex: RegexBuilder::new(r"^\[(?:tool)\.git\-cliff\.")
                .multi_line(true)
                .build()
                .expect("failed to build regex"),
        },
    ]
});

/// Configuration values.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Configuration values about changelog generation.
    #[serde(default)]
    pub changelog: ChangelogConfig,
    /// Configuration values about git.
    #[serde(default)]
    pub git: GitConfig,
    /// Configuration values about remote.
    #[serde(default)]
    pub remote: RemoteConfig,
    /// Configuration values about bump version.
    #[serde(default)]
    pub bump: Bump,
}

/// Changelog configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangelogConfig {
    /// Changelog header.
    pub header: Option<String>,
    /// Marker written after a dynamic changelog header.
    #[serde(default = "default_header_marker")]
    pub header_marker: String,
    /// Changelog body, template.
    pub body: String,
    /// Changelog footer.
    pub footer: Option<String>,
    /// Trim the template.
    pub trim: bool,
    /// Always render the body template.
    pub render_always: bool,
    /// Format the rendered changelog as Markdown.
    ///
    /// Only takes effect when the output is Markdown (stdout or a `.md`
    /// file). Defaults to `false`, in which case the output is left exactly
    /// as the templates rendered it.
    #[serde(default)]
    pub format: bool,
    /// Changelog postprocessors.
    pub postprocessors: Vec<TextProcessor>,
    /// Output file path.
    pub output: Option<PathBuf>,
}

fn default_header_marker() -> String {
    String::from("<!-- git-cliff: end of header -->")
}

impl Default for ChangelogConfig {
    fn default() -> Self {
        Self {
            header: None,
            header_marker: default_header_marker(),
            body: String::new(),
            footer: None,
            trim: false,
            render_always: false,
            format: false,
            postprocessors: Vec::new(),
            output: None,
        }
    }
}

/// Git configuration
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct GitConfig {
    /// Optional processing order for commit transformation steps.
    ///
    /// If unset, the legacy processing behavior is preserved for backwards
    /// compatibility.
    pub processing_order: Option<Vec<ProcessingStep>>,
    /// Parse commits according to the conventional commits specification.
    pub conventional_commits: bool,
    /// Require all commits to be conventional.
    /// Takes precedence over `filter_unconventional`.
    pub require_conventional: bool,
    /// Exclude commits that do not match the conventional commits specification
    /// from the changelog.
    pub filter_unconventional: bool,
    /// Split commits on newlines, treating each line as an individual commit.
    pub split_commits: bool,

    /// An array of regex based parsers to modify commit messages prior to
    /// further processing.
    pub commit_preprocessors: Vec<TextProcessor>,
    /// An array of regex based parsers for extracting data from the commit
    /// message.
    pub commit_parsers: Vec<CommitParser>,
    /// Prevent commits having the `BREAKING CHANGE:` footer from being excluded
    /// by commit parsers.
    pub protect_breaking_commits: bool,
    /// An array of regex based parsers to extract links from the commit message
    /// and add them to the commit's context.
    pub link_parsers: Vec<LinkParser>,
    /// Exclude commits that are not matched by any commit parser.
    pub filter_commits: bool,
    /// Fail on a commit that is not matched by any commit parser.
    pub fail_on_unmatched_commit: bool,
    /// Regex to select git tags that represent releases.
    #[serde(with = "serde_regex", default)]
    pub tag_pattern: Option<Regex>,
    /// Regex to select git tags that do not represent proper releases.
    #[serde(with = "serde_regex", default)]
    pub skip_tags: Option<Regex>,
    /// Regex to exclude git tags after applying the `tag_pattern`.
    #[serde(with = "serde_regex", default)]
    pub ignore_tags: Option<Regex>,
    /// Regex to count matched tags.
    #[serde(with = "serde_regex", default)]
    pub count_tags: Option<Regex>,
    /// Limit the number of tags to process.
    pub limit_tags: Option<usize>,
    /// Include only the tags that belong to the current branch.
    pub use_branch_tags: bool,
    /// Order releases topologically instead of chronologically.
    pub topo_order: bool,
    /// Order commits chronologically instead of topologically.
    pub topo_order_commits: bool,
    /// How to order commits in each group/release within the changelog.
    pub sort_commits: String,
    /// Limit the total number of commits included in the changelog.
    pub limit_commits: Option<usize>,
    /// Read submodule commits.
    pub recurse_submodules: Option<bool>,
    /// Include related commits with changes at the specified paths.
    #[serde(with = "serde_pattern", default)]
    pub include_paths: Vec<Pattern>,
    /// Exclude unrelated commits with changes at the specified paths.
    #[serde(with = "serde_pattern", default)]
    pub exclude_paths: Vec<Pattern>,
}

/// Processing steps for commits.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessingStep {
    /// An array of regex based parsers to modify commit messages prior to
    /// further processing.
    CommitPreprocessors,
    /// Split commits on newlines, treating each line as an individual commit.
    SplitCommits,
    /// Parse commits according to the conventional commits specification.
    ConventionalCommits,
    /// An array of regex based parsers for extracting data from the commit
    /// message.
    CommitParsers,
    /// An array of regex based parsers to extract links from the commit
    /// message and add them to the commit's context.
    LinkParsers,
}

/// Serialize and deserialize implementation for [`glob::Pattern`].
mod serde_pattern {
    use glob::Pattern;
    use serde::Deserialize;
    use serde::de::Error;
    use serde::ser::SerializeSeq;

    pub fn serialize<S>(patterns: &[Pattern], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut seq = serializer.serialize_seq(Some(patterns.len()))?;
        for pattern in patterns {
            seq.serialize_element(pattern.as_str())?;
        }
        seq.end()
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Vec<Pattern>, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let patterns = Vec::<String>::deserialize(deserializer)?;
        patterns
            .into_iter()
            .map(|pattern| pattern.parse().map_err(D::Error::custom))
            .collect()
    }
}

/// Remote configuration.
#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct RemoteConfig {
    /// Run in offline mode.
    #[serde(default)]
    pub offline: bool,
    /// GitHub remote.
    #[serde(default)]
    pub github: Remote,
    /// GitLab remote.
    #[serde(default)]
    pub gitlab: Remote,
    /// Gitea remote.
    #[serde(default)]
    pub gitea: Remote,
    /// Bitbucket remote.
    #[serde(default)]
    pub bitbucket: Remote,
    /// Azure DevOps remote.
    #[serde(default)]
    pub azure_devops: Remote,
}

impl RemoteConfig {
    /// Returns `true` if any remote is set.
    #[must_use]
    pub fn is_any_set(&self) -> bool {
        #[cfg(feature = "github")]
        if self.github.is_set() {
            return true;
        }
        #[cfg(feature = "gitlab")]
        if self.gitlab.is_set() {
            return true;
        }
        #[cfg(feature = "gitea")]
        if self.gitea.is_set() {
            return true;
        }
        #[cfg(feature = "bitbucket")]
        if self.bitbucket.is_set() {
            return true;
        }
        #[cfg(feature = "azure_devops")]
        if self.azure_devops.is_set() {
            return true;
        }
        false
    }

    /// Enables the native TLS for all remotes.
    pub fn enable_native_tls(&mut self) {
        #[cfg(feature = "github")]
        {
            self.github.native_tls = Some(true);
        }
        #[cfg(feature = "gitlab")]
        {
            self.gitlab.native_tls = Some(true);
        }
        #[cfg(feature = "gitea")]
        {
            self.gitea.native_tls = Some(true);
        }
        #[cfg(feature = "bitbucket")]
        {
            self.bitbucket.native_tls = Some(true);
        }
        #[cfg(feature = "azure_devops")]
        {
            self.azure_devops.native_tls = Some(true);
        }
    }
}

/// A single remote.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Remote {
    /// Owner of the remote.
    pub owner: String,
    /// Repository name.
    pub repo: String,
    /// Access token.
    #[serde(skip_serializing)]
    pub token: Option<SecretString>,
    /// Whether if the remote is set manually.
    #[serde(skip_deserializing, default = "default_true")]
    pub is_custom: bool,
    /// Remote API URL.
    pub api_url: Option<String>,
    /// HTTP request timeout.
    #[serde(default = "default_http_timeout", with = "humantime_serde")]
    pub http_timeout: Duration,
    /// Whether to use native TLS.
    pub native_tls: Option<bool>,
}

/// Returns `true` for serde's `default` attribute.
fn default_true() -> bool {
    true
}

fn default_http_timeout() -> Duration {
    Duration::from_secs(30)
}

/// This is implemented manually to avoid deriving a zero [`Remote::http_timeout`]
/// which would make every request time out immediately.
impl Default for Remote {
    fn default() -> Self {
        Self {
            owner: String::new(),
            repo: String::new(),
            token: None,
            is_custom: false,
            api_url: None,
            http_timeout: default_http_timeout(),
            native_tls: None,
        }
    }
}

impl fmt::Display for Remote {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.owner, self.repo)
    }
}

impl PartialEq for Remote {
    fn eq(&self, other: &Self) -> bool {
        self.to_string() == other.to_string()
    }
}

impl Remote {
    /// Constructs a new instance.
    pub fn new<S: Into<String>>(owner: S, repo: S) -> Self {
        Self {
            owner: owner.into(),
            repo: repo.into(),
            ..Default::default()
        }
    }

    /// Returns `true` if the remote has an owner and repo.
    #[must_use]
    pub fn is_set(&self) -> bool {
        !self.owner.is_empty() && !self.repo.is_empty()
    }
}

/// Version bump type.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum BumpType {
    /// Bump major version.
    Major,
    /// Bump minor version.
    Minor,
    /// Bump patch version.
    Patch,
}

/// Bump version configuration.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Bump {
    /// Configures automatic minor version increments for feature changes.
    ///
    /// When `true`, a feature will always trigger a minor version update.
    /// When `false`, a feature will trigger:
    ///
    /// - A patch version update if the major version is 0.
    /// - A minor version update otherwise.
    pub features_always_bump_minor: Option<bool>,

    /// Configures 0 -> 1 major version increments for breaking changes.
    ///
    /// When `true`, a breaking change commit will always trigger a major
    /// version update (including the transition from version 0 to 1)
    /// When `false`, a breaking change commit will trigger:
    ///
    /// - A minor version update if the major version is 0.
    /// - A major version update otherwise.
    pub breaking_always_bump_major: Option<bool>,

    /// Configures the initial version of the project.
    ///
    /// When set, the version will be set to this value if no tags are found.
    pub initial_tag: Option<String>,

    /// Configure a custom regex pattern for major version increments.
    ///
    /// This will check only the type of the commit against the given pattern.
    ///
    /// ### Note
    ///
    /// `commit type` according to the spec is only `[a-zA-Z]+`
    pub custom_major_increment_regex: Option<String>,

    /// Configure a custom regex pattern for minor version increments.
    ///
    /// This will check only the type of the commit against the given pattern.
    ///
    /// ### Note
    ///
    /// `commit type` according to the spec is only `[a-zA-Z]+`
    pub custom_minor_increment_regex: Option<String>,

    /// Configure a regex pattern for commit types that should not increment.
    ///
    /// This will check only the type of the commit against the given pattern.
    ///
    /// ### Note
    ///
    /// `commit type` according to the spec is only `[a-zA-Z]+`
    pub no_increment_regex: Option<String>,

    /// Force to always bump in major, minor or patch.
    pub bump_type: Option<BumpType>,
}

impl Bump {
    /// Returns the initial tag.
    ///
    /// This function also logs the returned value.
    #[must_use]
    pub fn get_initial_tag(&self) -> String {
        if let Some(tag) = self.initial_tag.clone() {
            tracing::warn!("No releases found, using initial tag '{tag}' as the next version");
            tag
        } else {
            tracing::warn!("No releases found, using {DEFAULT_INITIAL_TAG} as the next version");
            DEFAULT_INITIAL_TAG.into()
        }
    }
}

/// Serde helpers for commit parser regexes that may reference environment
/// variables as `${NAME}`.
mod env_regex {
    use std::env;
    use std::sync::LazyLock;

    use regex::Regex;
    use serde::de::Error;
    use serde::{Deserialize, Deserializer, Serializer};

    /// Matches `${NAME}` where `NAME` is a valid environment variable name.
    static ENV_VAR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").expect("valid env var regex")
    });

    /// Replaces each `${NAME}` in `value` with the environment variable `NAME`.
    fn expand(value: &str) -> Result<String, String> {
        let mut missing = None;
        let expanded = ENV_VAR.replace_all(value, |caps: &regex::Captures| {
            env::var(&caps[1]).unwrap_or_else(|_| {
                missing.get_or_insert_with(|| caps[1].to_string());
                String::new()
            })
        });
        match missing {
            Some(name) => Err(format!(
                "environment variable `{name}` used in commit parser is not set"
            )),
            None => Ok(expanded.into_owned()),
        }
    }

    pub fn serialize<S: Serializer>(
        value: &Option<Regex>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serde_regex::serialize(value, serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Regex>, D::Error> {
        let Some(pattern) = Option::<String>::deserialize(deserializer)? else {
            return Ok(None);
        };
        let pattern = expand(&pattern).map_err(D::Error::custom)?;
        Regex::new(&pattern).map(Some).map_err(D::Error::custom)
    }
}

/// Parser for grouping commits.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct CommitParser {
    /// SHA1 of the commit.
    pub sha: Option<String>,
    /// Regex for matching the commit message.
    #[serde(with = "env_regex", default)]
    pub message: Option<Regex>,
    /// Regex for matching the commit body.
    #[serde(with = "env_regex", default)]
    pub body: Option<Regex>,
    /// Regex for matching the commit footer.
    #[serde(with = "env_regex", default)]
    pub footer: Option<Regex>,
    /// Group of the commit.
    pub group: Option<String>,
    /// Default scope of the commit.
    pub default_scope: Option<String>,
    /// Commit scope for overriding the default scope.
    pub scope: Option<String>,
    /// Whether to skip this commit group.
    pub skip: Option<bool>,
    /// Whether to keep parsing with the following parsers after this one
    /// matches, letting a commit be processed by multiple parsers in order.
    pub r#continue: Option<bool>,
    /// Field name of the commit to match the regex against.
    pub field: Option<String>,
    /// Regex for matching the field value.
    #[serde(with = "env_regex", default)]
    pub pattern: Option<Regex>,
}

/// `TextProcessor`, e.g. for modifying commit messages.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TextProcessor {
    /// Regex for matching a text to replace.
    #[serde(with = "serde_regex")]
    pub pattern: Regex,
    /// Replacement text.
    pub replace: Option<String>,
    /// Command that will be run for replacing the commit message.
    pub replace_command: Option<String>,
}

impl TextProcessor {
    /// Replaces the text with using the given pattern or the command output.
    pub fn replace(&self, rendered: &mut String, command_envs: Vec<(&str, &str)>) -> Result<()> {
        if let Some(text) = &self.replace {
            *rendered = self.pattern.replace_all(rendered, text).to_string();
        } else if let Some(command) = &self.replace_command &&
            self.pattern.is_match(rendered)
        {
            *rendered = command::run(command, Some(rendered.clone()), command_envs)?;
        }
        Ok(())
    }
}

/// Parser for extracting links in commits.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinkParser {
    /// Regex for finding links in the commit message.
    #[serde(with = "serde_regex")]
    pub pattern: Regex,
    /// The string used to generate the link URL.
    pub href: String,
    /// The string used to generate the link text.
    pub text: Option<String>,
}

impl Config {
    /// Reads the config file contents from project manifest (e.g. Cargo.toml,
    /// pyproject.toml)
    pub fn read_from_manifest() -> Result<Option<String>> {
        for info in &(*MANIFEST_INFO) {
            if info.path.exists() {
                let contents = fs::read_to_string(&info.path)?;
                if info.regex.is_match(&contents) {
                    return Ok(Some(info.regex.replace_all(&contents, "[").to_string()));
                }
            }
        }
        Ok(None)
    }

    /// Parses the config file and returns the values.
    pub fn load(path: &Path) -> Result<Config> {
        Self::load_with_style(path, None)
    }

    /// Loads the config file and applies the chosen changelog style, if any.
    pub fn load_with_style(path: &Path, style: Option<&str>) -> Result<Config> {
        if MANIFEST_INFO
            .iter()
            .any(|v| path.file_name() == v.path.file_name()) &&
            let Some(contents) = Self::read_from_manifest()?
        {
            return Self::parse_with_style(&contents, style);
        }

        Self::from_source(config::File::from(path), style)
    }

    /// Parses TOML and applies the chosen changelog style, if any.
    pub fn parse_with_style(contents: &str, style: Option<&str>) -> Result<Config> {
        Self::from_source(
            config::File::from_str(contents, config::FileFormat::Toml),
            style,
        )
    }

    fn from_source(
        source: impl config::Source + Send + Sync + 'static,
        style: Option<&str>,
    ) -> Result<Config> {
        let defaults = EmbeddedConfig::get_config()?;
        let mut builder = config::Config::builder()
            .add_source(config::File::from_str(&defaults, config::FileFormat::Toml))
            .add_source(source);
        if let Some(name) = style {
            let base = builder.build()?;
            let fields = base
                .get_table("changelog")?
                .remove(name)
                .and_then(|value| value.into_table().ok())
                .ok_or_else(|| {
                    error::Error::ArgumentError(format!("unknown changelog style `{name}`"))
                })?;
            let selected = config::Config::builder()
                .set_override("changelog", fields)?
                .build()?;
            builder = config::Config::builder()
                .add_source(base)
                .add_source(selected);
        }

        // Environment overrides still take precedence over the selected style.
        Ok(builder
            .add_source(config::Environment::with_prefix("GIT_CLIFF").separator("__"))
            .build()?
            .try_deserialize()?)
    }

    /// Find the path of the config file.
    ///
    /// If the config file is not found in its standard locations, [`None`] is returned.
    #[must_use]
    pub fn retrieve_user_config_path() -> Option<PathBuf> {
        // cannot panic - see https://github.com/lunacookies/etcetera/issues/42
        let strategy = choose_base_strategy()
            .expect("cannot determine current OS's default strategy (layout)");
        let supported_path = [
            strategy.config_dir().join("git-cliff").join(DEFAULT_CONFIG),
            // paths for backwards compatibility
            #[cfg(target_os = "macos")]
            strategy
                .home_dir()
                .to_path_buf()
                .join("Library/Application Support/git-cliff")
                .join(DEFAULT_CONFIG),
        ]
        .into_iter()
        .find(|path| path.exists())?;
        #[allow(clippy::unnecessary_debug_formatting)]
        {
            tracing::debug!("Using configuration file from: {supported_path:?}");
        }
        Some(supported_path)
    }

    /// Returns the first valid configuration file found in `dir`.
    pub fn retrieve_project_config_path(dir: &Path) -> Option<PathBuf> {
        CONFIG_FILES.iter().find_map(|file| {
            let path = dir.join(file);
            if path.is_file() { Some(path) } else { None }
        })
    }

    /// Returns whether per-commit diff statistics are used by a changelog
    /// template or commit parser.
    pub fn uses_commit_statistics(&self) -> Result<bool> {
        if self
            .git
            .commit_parsers
            .iter()
            .filter_map(|parser| parser.field.as_deref())
            .any(|field| field.starts_with("statistics."))
        {
            return Ok(true);
        }

        self.templates_contain_variable(statistics::TEMPLATE_VARIABLES)
    }

    /// Returns whether the short commit ID is used by a changelog template or
    /// commit parser.
    ///
    /// # Errors
    ///
    /// Returns an error if a changelog template cannot be parsed.
    pub fn uses_commit_short_id(&self) -> Result<bool> {
        if self
            .git
            .commit_parsers
            .iter()
            .any(|parser| parser.field.as_deref() == Some("short_id"))
        {
            return Ok(true);
        }

        self.templates_contain_variable(&["commit.short_id"])
    }

    /// Returns whether the body, header or footer template contains one of
    /// the given variables.
    fn templates_contain_variable(&self, variables: &[&str]) -> Result<bool> {
        let trim = self.changelog.trim;
        let body_template = Template::new("body", self.changelog.body.clone(), trim)?;
        if body_template.contains_variable(variables) {
            return Ok(true);
        }
        if let Some(header) = &self.changelog.header {
            let header_template = Template::new("header", header.clone(), trim)?;
            if header_template.contains_variable(variables) {
                return Ok(true);
            }
        }
        if let Some(footer) = &self.changelog.footer {
            let footer_template = Template::new("footer", footer.clone(), trim)?;
            if footer_template.contains_variable(variables) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl FromStr for Config {
    type Err = error::Error;

    /// Parses the config file from string and returns the values.
    fn from_str(contents: &str) -> Result<Self> {
        Self::parse_with_style(contents, None)
    }
}

#[cfg(test)]
mod test {
    use std::{env, fs};

    use pretty_assertions::assert_eq;
    use temp_dir::TempDir;

    use super::*;

    #[test]
    fn load() -> Result<()> {
        const FOOTER_VALUE: &str = "test";
        const TAG_PATTERN_VALUE: &str = ".*[0-9].*";
        const IGNORE_TAGS_VALUE: &str = "v[0-9]+.[0-9]+.[0-9]+-rc[0-9]+";

        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("parent directory not found")
            .to_path_buf()
            .join("config")
            .join(crate::DEFAULT_CONFIG);

        unsafe {
            env::set_var("GIT_CLIFF__CHANGELOG__FOOTER", FOOTER_VALUE);
            env::set_var("GIT_CLIFF__GIT__TAG_PATTERN", TAG_PATTERN_VALUE);
            env::set_var("GIT_CLIFF__GIT__IGNORE_TAGS", IGNORE_TAGS_VALUE);
        };

        let config = Config::load(&path)?;

        assert_eq!(Some(String::from(FOOTER_VALUE)), config.changelog.footer);
        assert_eq!(
            Some(String::from(TAG_PATTERN_VALUE)),
            config
                .git
                .tag_pattern
                .map(|tag_pattern| tag_pattern.to_string())
        );
        assert_eq!(
            Some(String::from(IGNORE_TAGS_VALUE)),
            config
                .git
                .ignore_tags
                .map(|ignore_tags| ignore_tags.to_string())
        );
        Ok(())
    }

    #[test]
    fn remote_config() {
        let remote1 = Remote::new("abc", "xyz1");
        let remote2 = Remote::new("abc", "xyz2");
        assert!(!remote1.eq(&remote2));
        assert_eq!("abc/xyz1", remote1.to_string());
        assert!(remote1.is_set());
        assert!(!Remote::new("", "test").is_set());
        assert!(!Remote::new("test", "").is_set());
        assert!(!Remote::new("", "").is_set());
        assert_eq!(Duration::from_secs(30), remote1.http_timeout);
    }

    #[test]
    fn parse_changelog_header_marker() -> Result<()> {
        let config: Config = r#"
            [changelog]
            header_marker = "<!-- custom header boundary -->"
        "#
        .parse()?;

        assert_eq!(
            "<!-- custom header boundary -->",
            config.changelog.header_marker
        );
        Ok(())
    }

    #[test]
    fn default_remote_http_timeout() -> Result<()> {
        assert_eq!(default_http_timeout(), Remote::default().http_timeout);

        // remotes that are not present in the configuration file are still
        // expected to have a usable timeout.
        let config = Config::from_str(
            r#"
                [changelog]
                body = "test"
            "#,
        )?;
        assert_eq!(default_http_timeout(), config.remote.github.http_timeout);
        assert_eq!(default_http_timeout(), config.remote.gitlab.http_timeout);
        Ok(())
    }

    #[test]
    fn parse_remote_http_timeout() -> Result<()> {
        let config = Config::from_str(
            r#"
                [remote.github]
                owner = "orhun"
                repo = "git-cliff"
                http_timeout = "60s"
            "#,
        )?;

        assert_eq!(Duration::from_secs(60), config.remote.github.http_timeout);
        Ok(())
    }

    #[test]
    fn find_project_config_file() -> Result<()> {
        let dir = TempDir::with_prefix("git-cliff-").expect("failed to create temp dir");

        // Check config files in order of priority.
        // cliff.toml has the highest priority to preserve
        // Backward compatibility cliff.toml > .cliff.toml > ... > .config/cliff.toml
        assert_eq!(Config::retrieve_project_config_path(dir.path()), None);

        fs::create_dir(dir.path().join(".config"))?;
        fs::write(dir.path().join(".config/cliff.toml"), "")?;
        assert_eq!(
            Config::retrieve_project_config_path(dir.path()),
            Some(dir.path().join(".config/cliff.toml")),
        );

        fs::write(dir.path().join("cliff.toml"), "")?;
        assert_eq!(
            Config::retrieve_project_config_path(dir.path()),
            Some(dir.path().join("cliff.toml")),
        );

        Ok(())
    }

    #[test]
    fn detects_commit_statistics_usage_in_templates() -> Result<()> {
        let mut config = EmbeddedConfig::parse()?;
        assert!(!config.uses_commit_statistics()?);

        config.changelog.body = String::from(
            "{% for commit in commits %}{{ commit.statistics.files_changed }}{% endfor %}",
        );
        assert!(config.uses_commit_statistics()?);

        config.changelog.body = String::from("{{ version }}");
        config.changelog.footer = Some(String::from("{{ commit.statistics.additions }}"));
        assert!(config.uses_commit_statistics()?);

        Ok(())
    }

    #[test]
    fn detects_commit_short_id_usage() -> Result<()> {
        let mut config = EmbeddedConfig::parse()?;
        assert!(!config.uses_commit_short_id()?);

        config.changelog.body =
            String::from("{% for commit in commits %}{{ commit.short_id }}{% endfor %}");
        assert!(config.uses_commit_short_id()?);

        config.changelog.body = String::from("{{ version }}");
        config.git.commit_parsers = vec![CommitParser {
            field: Some(String::from("short_id")),
            ..Default::default()
        }];
        assert!(config.uses_commit_short_id()?);

        Ok(())
    }

    #[test]
    fn expand_env_vars_in_commit_parsers() -> Result<()> {
        unsafe {
            env::set_var("CLIFF_TEST_PARSER_SCOPE", "app1");
        }
        let config: Config = r#"
            [git]
            commit_parsers = [
              { message = '^feat\(${CLIFF_TEST_PARSER_SCOPE}\):', group = "Features" },
              { message = '^fix\((.*)\)', group = 'Fix (${1})' },
            ]
        "#
        .parse()?;

        let parsers = &config.git.commit_parsers;
        assert_eq!(
            Some(r"^feat\(app1\):"),
            parsers[0].message.as_ref().map(Regex::as_str)
        );
        assert_eq!(Some("Fix (${1})"), parsers[1].group.as_deref());

        let error = r#"
            [git]
            commit_parsers = [{ message = "^${CLIFF_TEST_PARSER_UNSET}", group = "Features" }]
        "#
        .parse::<Config>()
        .expect_err("unset environment variable should fail");
        assert!(error.to_string().contains("CLIFF_TEST_PARSER_UNSET"));

        Ok(())
    }
}
