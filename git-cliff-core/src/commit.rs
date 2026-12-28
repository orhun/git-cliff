use std::sync::LazyLock;

use git_conventional::{Commit as ConventionalCommit, Footer as ConventionalFooter};
#[cfg(feature = "repo")]
use git2::{Commit as GitCommit, Signature as CommitSignature};
use regex::Regex;
use serde::ser::{SerializeStruct, Serializer};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::Value;

use crate::config::{CommitParser, CommitSkip, GitConfig, LinkParser, TextProcessor};
use crate::error::{Error as AppError, Result};

/// Regular expression for matching SHA1 and a following commit message
/// separated by a whitespace.
//static SHA1_REGEX: Lazy<Regex> = lazy_regex!(r#"^\b([a-f0-9]{40})\b (.*)$"#);
static SHA1_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\b([a-f0-9]{40})\b (.*)$").expect("valid SHA1 regex"));

/// Object representing a link
#[derive(Debug, Clone, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase"))]
pub struct Link {
    /// Text of the link.
    pub text: String,
    /// URL of the link
    pub href: String,
}

/// A conventional commit footer.
#[derive(Debug, Clone, Eq, PartialEq, Deserialize, Serialize)]
struct Footer<'a> {
    /// Token of the footer.
    ///
    /// This is the part of the footer preceding the separator. For example, for
    /// the `Signed-off-by: <user.name>` footer, this would be `Signed-off-by`.
    token: &'a str,
    /// The separator between the footer token and its value.
    ///
    /// This is typically either `:` or `#`.
    separator: &'a str,
    /// The value of the footer.
    value: &'a str,
    /// A flag to signal that the footer describes a breaking change.
    breaking: bool,
}

impl<'a> From<&'a ConventionalFooter<'a>> for Footer<'a> {
    fn from(footer: &'a ConventionalFooter<'a>) -> Self {
        Self {
            token: footer.token().as_str(),
            separator: footer.separator().as_str(),
            value: footer.value(),
            breaking: footer.breaking(),
        }
    }
}

/// Commit signature that indicates authorship.
#[derive(Debug, Default, Clone, Eq, PartialEq, Deserialize, Serialize)]
pub struct Signature {
    /// Name on the signature.
    pub name: Option<String>,
    /// Email on the signature.
    pub email: Option<String>,
    /// Time of the signature.
    pub timestamp: i64,
}

#[cfg(feature = "repo")]
impl<'a> From<CommitSignature<'a>> for Signature {
    fn from(signature: CommitSignature<'a>) -> Self {
        Self {
            name: signature.name().ok().map(String::from),
            email: signature.email().ok().map(String::from),
            timestamp: signature.when().seconds(),
        }
    }
}

/// Statistics about the changes in a single commit.
#[derive(Debug, Default, Clone, Eq, PartialEq, Deserialize, Serialize)]
pub struct CommitStatistics {
    /// Total number of files changed in the commit.
    pub files_changed: usize,
    /// Total number of inserted lines in the commit.
    pub additions: usize,
    /// Total number of deleted lines in the commit.
    pub deletions: usize,
}

/// Commit range (from..to)
#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Range {
    /// Full commit SHA the range starts at
    from: String,
    /// Full commit SHA the range ends at
    to: String,
}

impl Range {
    /// Creates a new [`Range`] from [`crate::commit::Commit`].
    #[must_use]
    pub fn new(from: &Commit, to: &Commit) -> Self {
        Self {
            from: from.id.clone(),
            to: to.id.clone(),
        }
    }
}

/// Common commit object that is parsed from a repository.
#[derive(Debug, Default, Clone, PartialEq, Deserialize)]
#[serde(rename_all(serialize = "camelCase"))]
pub struct Commit<'a> {
    /// Commit ID.
    pub id: String,
    /// Shortest unique abbreviation of the commit ID, as `git log
    /// --abbrev-commit` shows it.
    ///
    /// Only set when a template uses it, since finding a unique length needs
    /// object database lookups.
    #[serde(default)]
    pub short_id: String,
    /// Commit message including title, description and summary.
    pub message: String,
    /// Conventional commit.
    #[serde(skip_deserializing)]
    pub conv: Option<ConventionalCommit<'a>>,
    /// Commit group based on a commit parser or its conventional type.
    pub group: Option<String>,
    /// Default commit scope based on (inherited from) conventional type or a
    /// commit parser.
    pub default_scope: Option<String>,
    /// Commit scope for overriding the default one.
    pub scope: Option<String>,
    /// A list of links found in the commit
    pub links: Vec<Link>,
    /// Commit author.
    pub author: Signature,
    /// Committer.
    pub committer: Signature,
    /// Whether if the commit has two or more parents.
    pub merge_commit: bool,
    /// Per-commit diff statistics exposed to the template context.
    #[serde(default)]
    pub statistics: CommitStatistics,
    /// Arbitrary data to be used with the `--from-context` CLI option.
    pub extra: Option<Value>,
    /// Remote metadata of the commit.
    pub remote: Option<crate::contributor::RemoteContributor>,
    /// GitHub metadata of the commit.
    #[cfg(feature = "github")]
    #[deprecated(note = "Use `remote` field instead")]
    pub github: crate::contributor::RemoteContributor,
    /// GitLab metadata of the commit.
    #[cfg(feature = "gitlab")]
    #[deprecated(note = "Use `remote` field instead")]
    pub gitlab: crate::contributor::RemoteContributor,
    /// Gitea metadata of the commit.
    #[cfg(feature = "gitea")]
    #[deprecated(note = "Use `remote` field instead")]
    pub gitea: crate::contributor::RemoteContributor,
    /// Bitbucket metadata of the commit.
    #[cfg(feature = "bitbucket")]
    #[deprecated(note = "Use `remote` field instead")]
    pub bitbucket: crate::contributor::RemoteContributor,
    /// Azure DevOps metadata of the commit.
    #[cfg(feature = "azure_devops")]
    #[deprecated(note = "Use `remote` field instead")]
    pub azure_devops: crate::contributor::RemoteContributor,

    /// Raw message of the normal commit, works as a placeholder for converting
    /// normal commit into conventional commit.
    ///
    /// Despite the name, it is not actually a raw message.
    /// In fact, it is pre-processed by [`Commit::preprocess`], and only be
    /// generated when serializing into `context` the first time.
    pub raw_message: Option<String>,
    /// Include in version calculations unless a parser sets `skip = "bump"`.
    pub include_in_bump: Option<bool>,
    /// Include in rendered commit lists unless a parser sets `skip = "changelog"`.
    pub include_in_changelog: Option<bool>,
}

impl From<String> for Commit<'_> {
    fn from(message: String) -> Self {
        if let Some(captures) = SHA1_REGEX.captures(&message) &&
            let (Some(id), Some(message)) = (
                captures.get(1).map(|v| v.as_str()),
                captures.get(2).map(|v| v.as_str()),
            )
        {
            return Commit {
                id: id.to_string(),
                message: message.to_string(),
                ..Default::default()
            };
        }
        Commit {
            id: String::new(),
            message,
            ..Default::default()
        }
    }
}

#[cfg(feature = "repo")]
impl From<&GitCommit<'_>> for Commit<'_> {
    fn from(commit: &GitCommit<'_>) -> Self {
        Commit {
            id: commit.id().to_string(),
            message: commit.message().unwrap_or_default().trim_end().to_string(),
            author: commit.author().into(),
            committer: commit.committer().into(),
            merge_commit: commit.parent_count() > 1,
            ..Default::default()
        }
    }
}

impl Commit<'_> {
    /// Constructs a new instance.
    #[must_use]
    pub fn new(id: String, message: String) -> Self {
        Self {
            id,
            message,
            ..Default::default()
        }
    }

    /// Sets [`Commit::short_id`] to the shortest unique abbreviation of the
    /// given commit's ID.
    ///
    /// # Errors
    ///
    /// Returns an error if the object database cannot be searched for the
    /// abbreviation.
    #[cfg(feature = "repo")]
    pub fn set_short_id(&mut self, commit: &GitCommit<'_>) -> Result<()> {
        self.short_id = commit
            .as_object()
            .short_id()?
            .as_str()
            .unwrap_or_default()
            .to_string();
        Ok(())
    }

    /// Get raw message for converting into conventional commit.
    #[must_use]
    pub fn raw_message(&self) -> &str {
        self.raw_message.as_deref().unwrap_or(&self.message)
    }

    /// Processes the commit.
    ///
    /// * converts commit to a conventional commit
    /// * sets the group for the commit
    /// * extracts links and generates URLs
    #[cfg_attr(
        feature = "tracing",
        tracing::instrument(
            skip_all,
            fields(id = self.id)
        )
    )]
    pub fn process(&self, config: &GitConfig) -> Result<Self> {
        crate::set_progress_message!(
            "Converting the commit to conventional format, setting its group, and extracting links"
        );
        let mut commit = self.clone();
        commit = commit.preprocess(&config.commit_preprocessors)?;
        if config.conventional_commits {
            if !config.require_conventional && config.filter_unconventional && !config.split_commits
            {
                commit = commit.into_conventional()?;
            } else if let Ok(conv_commit) = commit.clone().into_conventional() {
                commit = conv_commit;
            }
        }

        commit = commit.parse(
            &config.commit_parsers,
            config.protect_breaking_commits,
            config.filter_commits,
        )?;

        commit = commit.parse_links(&config.link_parsers);

        Ok(commit)
    }

    /// Returns the commit with its conventional type set.
    pub fn into_conventional(mut self) -> Result<Self> {
        match ConventionalCommit::parse(Box::leak(self.raw_message().to_string().into_boxed_str()))
        {
            Ok(conv) => {
                self.conv = Some(conv);
                Ok(self)
            }
            Err(e) => Err(AppError::ParseError(e)),
        }
    }

    /// Preprocesses the commit using [`TextProcessor`]s.
    ///
    /// Modifies the commit [`message`] using regex or custom OS command.
    ///
    /// [`message`]: Commit::message
    #[cfg_attr(
        feature = "tracing",
        tracing::instrument(
            skip_all,
            fields(id = self.id)
        )
    )]
    pub fn preprocess(mut self, preprocessors: &[TextProcessor]) -> Result<Self> {
        crate::set_progress_message!("Preprocessing the commit message using text processors");
        preprocessors.iter().try_for_each(|preprocessor| {
            preprocessor.replace(&mut self.message, vec![("COMMIT_SHA", &self.id)])?;
            Ok::<(), AppError>(())
        })?;
        Ok(self)
    }

    /// Apply the skip rule only after all of this parser's conditions matched.
    fn apply_parser_skip(&mut self, parser: &CommitParser, protect_breaking: bool) -> Result<()> {
        let protected =
            protect_breaking && self.conv.as_ref().is_some_and(ConventionalCommit::breaking);
        match parser.skip {
            Some(CommitSkip::Flag(true)) if !protected => {
                return Err(AppError::GroupError(String::from("Skipping commit")));
            }
            Some(CommitSkip::Changelog) => {
                self.include_in_changelog = Some(protected);
            }
            Some(CommitSkip::Bump) => {
                self.include_in_bump = Some(protected);
            }
            Some(CommitSkip::Flag(_)) | None => {}
        }
        Ok(())
    }

    /// Parses the commit using [`CommitParser`]s.
    ///
    /// Sets the [`group`] and [`scope`] of the commit.
    ///
    /// [`group`]: Commit::group
    /// [`scope`]: Commit::scope
    #[cfg_attr(
        feature = "tracing",
        tracing::instrument(
            skip_all,
            fields(id = self.id)
        )
    )]
    pub fn parse(
        mut self,
        parsers: &[CommitParser],
        protect_breaking: bool,
        filter: bool,
    ) -> Result<Self> {
        crate::set_progress_message!("Parsing the commit and setting its group and scope");
        let lookup_context = serde_json::to_value(&self).map_err(|e| {
            AppError::FieldError(format!("failed to convert context into value: {e}",))
        })?;
        // Set when a `continue` parser matches, so the commit isn't filtered out
        // at the end even though no parser returned early.
        let mut matched = false;
        'parsers: for parser in parsers {
            if let Some(sha) = parser.sha.as_ref() &&
                sha.to_lowercase() != self.id
            {
                continue 'parsers;
            }
            let mut regex_checks = Vec::new();
            if let Some(message_regex) = parser.message.as_ref() {
                if !message_regex.is_match(self.message.trim()) {
                    continue 'parsers;
                }
                regex_checks.push((message_regex, self.message.clone()));
            }
            let body = self
                .conv
                .as_ref()
                .and_then(ConventionalCommit::body)
                .map(ToString::to_string);
            if let Some(body_regex) = parser.body.as_ref() {
                let body_text = body.clone().unwrap_or_default();
                if !body_regex.is_match(body_text.trim()) {
                    continue 'parsers;
                }
                regex_checks.push((body_regex, body_text));
            }
            if let Some(footer_regex) = parser.footer.as_ref() {
                let Some(footers) = self.conv.as_ref().map(ConventionalCommit::footers) else {
                    continue 'parsers;
                };
                let Some(matched_footer) = footers
                    .iter()
                    .map(ToString::to_string)
                    .find(|f| footer_regex.is_match(f.trim()))
                else {
                    continue 'parsers;
                };
                regex_checks.push((footer_regex, matched_footer));
            }
            if let (Some(field_name), Some(pattern_regex)) =
                (parser.field.as_ref(), parser.pattern.as_ref())
            {
                let values = if field_name == "body" {
                    vec![body.clone()].into_iter().collect()
                } else {
                    let Some(field_value) = tera::dotted_pointer(&lookup_context, field_name)
                    else {
                        tracing::trace!("Field '{field_name}' is absent; trying the next parser");
                        continue 'parsers;
                    };
                    match field_value {
                        Value::String(s) => Some(vec![s.clone()]),
                        Value::Number(_) | Value::Bool(_) | Value::Null => {
                            Some(vec![field_value.to_string()])
                        }
                        Value::Array(arr) => {
                            let mut values = Vec::new();
                            for item in arr {
                                match item {
                                    Value::String(s) => values.push(s.clone()),
                                    Value::Number(_) | Value::Bool(_) | Value::Null => {
                                        values.push(item.to_string());
                                    }
                                    _ => {}
                                }
                            }
                            Some(values)
                        }
                        Value::Object(_) => None,
                    }
                };
                match values {
                    Some(values) => {
                        if values.is_empty() {
                            tracing::trace!("Field '{field_name}' is present but empty");
                        }
                        let Some(matched_value) = values
                            .into_iter()
                            .find(|v| pattern_regex.is_match(v.trim()))
                        else {
                            continue 'parsers;
                        };
                        regex_checks.push((pattern_regex, matched_value));
                    }
                    None => {
                        return Err(AppError::FieldError(format!(
                            "field '{field_name}' is missing or has unsupported type (expected a \
                             String, Number, Bool, or Null — or an Array of these scalar values)",
                        )));
                    }
                }
            }
            if regex_checks.is_empty() && parser.sha.is_none() {
                continue 'parsers;
            }
            self.apply_parser_skip(parser, protect_breaking)?;
            if regex_checks.is_empty() {
                self.group = parser.group.clone().or(self.group);
                self.scope = parser.scope.clone().or(self.scope);
                self.default_scope = parser.default_scope.clone().or(self.default_scope);
                if parser.r#continue.unwrap_or(false) {
                    matched = true;
                    continue;
                }
                return Ok(self);
            } else {
                let regex_replace = |mut value: String| {
                    for (regex, text) in &regex_checks {
                        for mat in regex.find_iter(text) {
                            value = regex.replace(mat.as_str(), value).to_string();
                        }
                    }
                    value
                };
                if parser.r#continue.unwrap_or(false) {
                    // Only override the fields this parser sets, so later
                    // parsers can fill in the rest.
                    if let Some(group) = parser.group.clone() {
                        self.group = Some(regex_replace(group));
                    }
                    if let Some(scope) = parser.scope.clone() {
                        self.scope = Some(regex_replace(scope));
                    }
                    if parser.default_scope.is_some() {
                        self.default_scope.clone_from(&parser.default_scope);
                    }
                    matched = true;
                    continue 'parsers;
                }
                if matched {
                    // Preserve fields contributed by preceding parsers.
                    self.group = parser.group.clone().map(regex_replace).or(self.group);
                    self.scope = parser.scope.clone().map(regex_replace).or(self.scope);
                    if parser.default_scope.is_some() {
                        self.default_scope.clone_from(&parser.default_scope);
                    }
                } else {
                    // Keep the original first-match-wins behavior when
                    // no preceding parser continued.
                    self.group = parser.group.clone().map(regex_replace);
                    self.scope = parser.scope.clone().map(regex_replace);
                    self.default_scope.clone_from(&parser.default_scope);
                }
                return Ok(self);
            }
        }
        if filter && !matched {
            Err(AppError::GroupError(String::from(
                "Commit does not belong to any group",
            )))
        } else {
            Ok(self)
        }
    }

    /// Parses the commit using [`LinkParser`]s.
    ///
    /// Sets the [`links`] of the commit.
    ///
    /// [`links`]: Commit::links
    #[must_use]
    #[cfg_attr(
        feature = "tracing",
        tracing::instrument(
            skip_all,
            fields(id = self.id)
        )
    )]
    pub fn parse_links(mut self, parsers: &[LinkParser]) -> Self {
        crate::set_progress_message!("Parsing links for the commit using link parsers");
        for parser in parsers {
            let regex = &parser.pattern;
            let replace = &parser.href;
            for mat in regex.find_iter(&self.message) {
                let m = mat.as_str();
                let text = if let Some(text_replace) = &parser.text {
                    regex.replace(m, text_replace).to_string()
                } else {
                    m.to_string()
                };
                let href = regex.replace(m, replace);
                self.links.push(Link {
                    text,
                    href: href.to_string(),
                });
            }
        }
        self
    }

    /// Returns an iterator over this commit's [`Footer`]s, if this is a
    /// conventional commit.
    ///
    /// If this commit is not conventional, the returned iterator will be empty.
    fn footers(&self) -> impl Iterator<Item = Footer<'_>> {
        self.conv
            .iter()
            .flat_map(|conv| conv.footers().iter().map(Footer::from))
    }
}

impl Serialize for Commit<'_> {
    #[allow(deprecated)]
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        /// A wrapper to serialize commit footers from an iterator using
        /// `Serializer::collect_seq` without having to allocate in order to
        /// `collect` the footers  into a new to `Vec`.
        struct SerializeFooters<'a>(&'a Commit<'a>);
        impl Serialize for SerializeFooters<'_> {
            fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
            where
                S: Serializer,
            {
                serializer.collect_seq(self.0.footers())
            }
        }

        let mut commit = serializer.serialize_struct("Commit", 24)?;
        commit.serialize_field("id", &self.id)?;
        commit.serialize_field("short_id", &self.short_id)?;
        if let Some(conv) = &self.conv {
            commit.serialize_field("message", conv.description())?;
            commit.serialize_field("body", &conv.body())?;
            commit.serialize_field("footers", &SerializeFooters(self))?;
            commit.serialize_field(
                "group",
                self.group.as_ref().unwrap_or(&conv.type_().to_string()),
            )?;
            commit.serialize_field("breaking_description", &conv.breaking_description())?;
            commit.serialize_field("breaking", &conv.breaking())?;
            commit.serialize_field(
                "scope",
                &self
                    .scope
                    .as_deref()
                    .or_else(|| conv.scope().map(|v| v.as_str()))
                    .or(self.default_scope.as_deref()),
            )?;
        } else {
            commit.serialize_field("message", &self.message)?;
            commit.serialize_field("group", &self.group)?;
            commit.serialize_field(
                "scope",
                &self.scope.as_deref().or(self.default_scope.as_deref()),
            )?;
        }

        commit.serialize_field("links", &self.links)?;
        commit.serialize_field("author", &self.author)?;
        commit.serialize_field("committer", &self.committer)?;
        commit.serialize_field("conventional", &self.conv.is_some())?;
        commit.serialize_field("merge_commit", &self.merge_commit)?;
        commit.serialize_field("statistics", &self.statistics)?;
        commit.serialize_field("extra", &self.extra)?;
        #[cfg(feature = "github")]
        commit.serialize_field("github", &self.github)?;
        #[cfg(feature = "gitlab")]
        commit.serialize_field("gitlab", &self.gitlab)?;
        #[cfg(feature = "gitea")]
        commit.serialize_field("gitea", &self.gitea)?;
        #[cfg(feature = "bitbucket")]
        commit.serialize_field("bitbucket", &self.bitbucket)?;
        #[cfg(feature = "azure_devops")]
        commit.serialize_field("azure_devops", &self.azure_devops)?;
        if let Some(remote) = &self.remote {
            commit.serialize_field("remote", remote)?;
        }
        if self.include_in_bump.is_some() {
            commit.serialize_field("include_in_bump", &self.include_in_bump)?;
        }
        if self.include_in_changelog.is_some() {
            commit.serialize_field("include_in_changelog", &self.include_in_changelog)?;
        }
        commit.serialize_field("raw_message", &self.raw_message())?;
        commit.end()
    }
}

/// Deserialize commits into conventional commits if they are convertible.
///
/// Serialized commits cannot be deserialized into commits that have
/// [`Commit::conv`]. Thus, we need to manually convert them using
/// [`Commit::into_conventional`].
///
/// This function is to be used only in [`crate::release::Release::commits`].
#[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
pub(crate) fn commits_to_conventional_commits<'de, 'a, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<Commit<'a>>, D::Error> {
    crate::set_progress_message!("Converting commits to conventional commits");
    let commits = Vec::<Commit<'a>>::deserialize(deserializer)?;
    let commits = commits
        .into_iter()
        .map(|commit| commit.clone().into_conventional().unwrap_or(commit))
        .collect();
    Ok(commits)
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn conventional_commit() -> Result<()> {
        let test_cases = vec![
            (
                Commit::new(
                    String::from("123123"),
                    String::from("test(commit): add test"),
                ),
                true,
            ),
            (
                Commit::new(String::from("124124"), String::from("xyz")),
                false,
            ),
        ];

        for (commit, is_conventional) in &test_cases {
            assert_eq!(is_conventional, &commit.clone().into_conventional().is_ok());
        }

        let commit = test_cases[0].0.clone().parse(
            &[CommitParser {
                sha: None,
                message: Regex::new("test*").ok(),
                body: None,
                footer: None,
                group: Some(String::from("test_group")),
                default_scope: Some(String::from("test_scope")),
                scope: None,
                skip: None,
                r#continue: None,
                field: None,
                pattern: None,
            }],
            false,
            false,
        )?;
        assert_eq!(Some(String::from("test_group")), commit.group);
        assert_eq!(Some(String::from("test_scope")), commit.default_scope);

        Ok(())
    }

    #[test]
    fn conventional_footers() {
        let cfg = crate::config::GitConfig {
            conventional_commits: true,
            ..Default::default()
        };
        let test_cases = vec![
            (
                Commit::new(
                    String::from("123123"),
                    String::from(
                        "test(commit): add test\n\nSigned-off-by: Test User <test@example.com>",
                    ),
                ),
                vec![Footer {
                    token: "Signed-off-by",
                    separator: ":",
                    value: "Test User <test@example.com>",
                    breaking: false,
                }],
            ),
            (
                Commit::new(
                    String::from("123124"),
                    String::from(
                        "fix(commit): break stuff\n\nBREAKING CHANGE: This commit breaks \
                         stuff\nSigned-off-by: Test User <test@example.com>",
                    ),
                ),
                vec![
                    Footer {
                        token: "BREAKING CHANGE",
                        separator: ":",
                        value: "This commit breaks stuff",
                        breaking: true,
                    },
                    Footer {
                        token: "Signed-off-by",
                        separator: ":",
                        value: "Test User <test@example.com>",
                        breaking: false,
                    },
                ],
            ),
        ];

        for (commit, footers) in &test_cases {
            let commit = commit.process(&cfg).expect("commit should process");
            assert_eq!(&commit.footers().collect::<Vec<_>>(), footers);
        }
    }

    #[test]
    fn parse_link() -> Result<()> {
        let test_cases = vec![
            (
                Commit::new(
                    String::from("123123"),
                    String::from("test(commit): add test\n\nBody with issue #123"),
                ),
                true,
            ),
            (
                Commit::new(
                    String::from("123123"),
                    String::from("test(commit): add test\n\nImlement RFC456\n\nFixes: #456"),
                ),
                true,
            ),
        ];

        for (commit, is_conventional) in &test_cases {
            assert_eq!(is_conventional, &commit.clone().into_conventional().is_ok());
        }

        let commit = Commit::new(
            String::from("123123"),
            String::from("test(commit): add test\n\nImlement RFC456\n\nFixes: #455"),
        );

        let commit = commit.parse_links(&[
            LinkParser {
                pattern: Regex::new("RFC(\\d+)")?,
                href: String::from("rfc://$1"),
                text: None,
            },
            LinkParser {
                pattern: Regex::new("#(\\d+)")?,
                href: String::from("https://github.com/$1"),
                text: None,
            },
        ]);
        assert_eq!(
            vec![
                Link {
                    text: String::from("RFC456"),
                    href: String::from("rfc://456"),
                },
                Link {
                    text: String::from("#455"),
                    href: String::from("https://github.com/455"),
                }
            ],
            commit.links
        );

        Ok(())
    }

    #[test]
    fn parse_commit() {
        assert_eq!(
            Commit::new(String::new(), String::from("test: no sha1 given")),
            Commit::from(String::from("test: no sha1 given"))
        );

        assert_eq!(
            Commit::new(
                String::from("8f55e69eba6e6ce811ace32bd84cc82215673cb6"),
                String::from("feat: do something")
            ),
            Commit::from(String::from(
                "8f55e69eba6e6ce811ace32bd84cc82215673cb6 feat: do something"
            ))
        );

        assert_eq!(
            Commit::new(
                String::from("3bdd0e690c4cd5bd00e5201cc8ef3ce3fb235853"),
                String::from("chore: do something")
            ),
            Commit::from(String::from(
                "3bdd0e690c4cd5bd00e5201cc8ef3ce3fb235853 chore: do something"
            ))
        );

        assert_eq!(
            Commit::new(
                String::new(),
                String::from("thisisinvalidsha1 style: add formatting")
            ),
            Commit::from(String::from("thisisinvalidsha1 style: add formatting"))
        );
    }

    #[test]
    fn parse_body() -> Result<()> {
        let mut commit = Commit::new(
            String::from("8f55e69eba6e6ce811ace32bd84cc82215673cb6"),
            String::from(
                "fix: do something

Introduce something great

BREAKING CHANGE: drop support for something else
Refs: #123
",
            ),
        );
        commit.author = Signature {
            name: Some("John Doe".to_string()),
            email: None,
            timestamp: 0x0,
        };
        commit.remote = Some(crate::contributor::RemoteContributor {
            username: None,
            pr_author: None,
            pr_title: Some("feat: do something".to_string()),
            pr_number: None,
            pr_numbers: vec![],
            pr_labels: vec![String::from("feature"), String::from("deprecation")],
            is_first_time: true,
        });
        let commit = commit.into_conventional()?;
        let commit = commit.parse_links(&[
            LinkParser {
                pattern: Regex::new("RFC(\\d+)")?,
                href: String::from("rfc://$1"),
                text: None,
            },
            LinkParser {
                pattern: Regex::new("#(\\d+)")?,
                href: String::from("https://github.com/$1"),
                text: None,
            },
        ]);

        let parsed_commit = commit.clone().parse(
            &[CommitParser {
                sha: None,
                message: None,
                body: Regex::new("something great").ok(),
                footer: None,
                group: Some(String::from("Test group")),
                default_scope: None,
                scope: None,
                skip: None,
                r#continue: None,
                field: None,
                pattern: None,
            }],
            false,
            false,
        )?;
        assert_eq!(Some(String::from("Test group")), parsed_commit.group);

        Ok(())
    }

    #[test]
    fn parse_commit_field() -> Result<()> {
        let mut commit = Commit::new(
            String::from("8f55e69eba6e6ce811ace32bd84cc82215673cb6"),
            String::from(
                "fix: do something

Introduce something great

BREAKING CHANGE: drop support for something else
Refs: #123
",
            ),
        );
        commit.author = Signature {
            name: Some("John Doe".to_string()),
            email: None,
            timestamp: 0x0,
        };
        commit.remote = Some(crate::contributor::RemoteContributor {
            username: None,
            pr_author: None,
            pr_title: Some("feat: do something".to_string()),
            pr_number: None,
            pr_numbers: vec![],
            pr_labels: vec![String::from("feature"), String::from("deprecation")],
            is_first_time: true,
        });
        let commit = commit.into_conventional()?;
        let commit = commit.parse_links(&[
            LinkParser {
                pattern: Regex::new("RFC(\\d+)")?,
                href: String::from("rfc://$1"),
                text: None,
            },
            LinkParser {
                pattern: Regex::new("#(\\d+)")?,
                href: String::from("https://github.com/$1"),
                text: None,
            },
        ]);

        let parsed_commit = commit.clone().parse(
            &[CommitParser {
                sha: None,
                message: None,
                body: None,
                footer: None,
                group: Some(String::from("Test group")),
                default_scope: None,
                scope: None,
                skip: None,
                r#continue: None,
                field: Some(String::from("author.name")),
                pattern: Regex::new("John Doe").ok(),
            }],
            false,
            false,
        )?;
        assert_eq!(Some(String::from("Test group")), parsed_commit.group);

        let parsed_commit = commit.clone().parse(
            &[CommitParser {
                sha: None,
                message: None,
                body: None,
                footer: None,
                group: Some(String::from("Test group")),
                default_scope: None,
                scope: None,
                skip: None,
                r#continue: None,
                field: Some(String::from("remote.pr_title")),
                pattern: Regex::new("feat: do something").ok(),
            }],
            false,
            false,
        )?;
        assert_eq!(Some(String::from("Test group")), parsed_commit.group);

        let parsed_commit = commit.clone().parse(
            &[CommitParser {
                sha: None,
                message: None,
                body: None,
                footer: None,
                group: Some(String::from("Test group")),
                default_scope: None,
                scope: None,
                skip: None,
                r#continue: None,
                field: Some(String::from("body")),
                pattern: Regex::new("something great").ok(),
            }],
            false,
            false,
        )?;
        assert_eq!(Some(String::from("Test group")), parsed_commit.group);

        let parsed_commit = commit.clone().parse(
            &[CommitParser {
                sha: None,
                message: None,
                body: None,
                footer: None,
                group: Some(String::from("Test group")),
                default_scope: None,
                scope: None,
                skip: None,
                r#continue: None,
                field: Some(String::from("remote.pr_labels")),
                pattern: Regex::new("feature|deprecation").ok(),
            }],
            false,
            false,
        )?;
        assert_eq!(Some(String::from("Test group")), parsed_commit.group);

        let parsed_commit = commit.clone().parse(
            &[CommitParser {
                sha: None,
                message: None,
                body: None,
                footer: None,
                group: Some(String::from("Test group")),
                default_scope: None,
                scope: None,
                skip: None,
                r#continue: None,
                field: Some(String::from("links")),
                pattern: Regex::new(".*").ok(),
            }],
            false,
            false,
        )?;
        assert_eq!(None, parsed_commit.group);

        let parse_result = commit.clone().parse(
            &[CommitParser {
                sha: None,
                message: None,
                body: None,
                footer: None,
                group: Some(String::from("Test group")),
                default_scope: None,
                scope: None,
                skip: None,
                r#continue: None,
                field: Some(String::from("remote")),
                pattern: Regex::new(".*").ok(),
            }],
            false,
            false,
        );
        assert!(
            parse_result.is_err(),
            "Expected error when using unsupported field `remote`, but got Ok"
        );

        Ok(())
    }

    #[test]
    fn parse_commit_multiple_parsers() -> Result<()> {
        let commit = Commit::new(
            String::from("8f55e69eba6e6ce811ace32bd84cc82215673cb6"),
            String::from("feat(deep): support multiple parsers"),
        );
        let commit = commit.into_conventional()?;

        // Without `continue`, the first matching parser wins and short-circuits:
        // the scope-only parser matches, so the group from the later parser is
        // never applied.
        let parsers = vec![
            CommitParser {
                sha: None,
                message: Regex::new("\\(deep\\)").ok(),
                body: None,
                footer: None,
                group: None,
                default_scope: None,
                scope: Some(String::from("Deep Scope")),
                skip: None,
                r#continue: None,
                field: None,
                pattern: None,
            },
            CommitParser {
                sha: None,
                message: Regex::new("^feat").ok(),
                body: None,
                footer: None,
                group: Some(String::from("Features")),
                default_scope: None,
                scope: None,
                skip: None,
                r#continue: None,
                field: None,
                pattern: None,
            },
        ];
        let parsed = commit.clone().parse(&parsers, false, false)?;
        assert_eq!(Some(String::from("Deep Scope")), parsed.scope);
        assert_eq!(None, parsed.group);

        // With `continue = true` on the composing parsers, the commit picks up
        // the scope from the first and the group from the second.
        let parsers = vec![
            CommitParser {
                sha: None,
                message: Regex::new("\\(deep\\)").ok(),
                body: None,
                footer: None,
                group: None,
                default_scope: None,
                scope: Some(String::from("Deep Scope")),
                skip: None,
                r#continue: Some(true),
                field: None,
                pattern: None,
            },
            CommitParser {
                sha: None,
                message: Regex::new("^feat").ok(),
                body: None,
                footer: None,
                group: Some(String::from("Features")),
                default_scope: None,
                scope: None,
                skip: None,
                r#continue: Some(true),
                field: None,
                pattern: None,
            },
        ];
        let parsed = commit.clone().parse(&parsers, false, true)?;
        assert_eq!(Some(String::from("Deep Scope")), parsed.scope);
        assert_eq!(Some(String::from("Features")), parsed.group);

        // A `continue` parser that matches keeps the commit even when filtering
        // is on and it only set a scope (no group).
        let scope_only = vec![CommitParser {
            sha: None,
            message: Regex::new("^feat").ok(),
            body: None,
            footer: None,
            group: None,
            default_scope: None,
            scope: Some(String::from("Deep Scope")),
            skip: None,
            r#continue: Some(true),
            field: None,
            pattern: None,
        }];
        let parsed = commit.clone().parse(&scope_only, false, true)?;
        assert_eq!(Some(String::from("Deep Scope")), parsed.scope);
        assert_eq!(None, parsed.group);

        // A `continue` parser can set the scope and a following terminal parser
        // (no `continue`) can set the group without wiping the scope. The
        // terminal parser only overwrites the fields it actually sets, so the
        // scope from the first parser is kept instead of being reset to None.
        let parsers = vec![
            CommitParser {
                sha: None,
                message: Regex::new("\\(deep\\)").ok(),
                body: None,
                footer: None,
                group: None,
                default_scope: None,
                scope: Some(String::from("Deep Scope")),
                skip: None,
                r#continue: Some(true),
                field: None,
                pattern: None,
            },
            CommitParser {
                sha: None,
                message: Regex::new("^feat").ok(),
                body: None,
                footer: None,
                group: Some(String::from("Features")),
                default_scope: None,
                scope: None,
                skip: None,
                r#continue: None,
                field: None,
                pattern: None,
            },
        ];
        let parsed = commit.clone().parse(&parsers, false, false)?;
        assert_eq!(Some(String::from("Deep Scope")), parsed.scope);
        assert_eq!(Some(String::from("Features")), parsed.group);

        // Without a preceding `continue` match, terminal parsers retain the
        // original behavior of clearing fields they do not set.
        let mut populated_commit = commit;
        populated_commit.group = Some(String::from("Old Group"));
        populated_commit.scope = Some(String::from("Old Scope"));
        populated_commit.default_scope = Some(String::from("Old Default Scope"));
        let terminal = vec![CommitParser {
            message: Regex::new("^feat").ok(),
            group: Some(String::from("Features")),
            ..Default::default()
        }];
        let parsed = populated_commit.parse(&terminal, false, false)?;
        assert_eq!(Some(String::from("Features")), parsed.group);
        assert_eq!(None, parsed.scope);
        assert_eq!(None, parsed.default_scope);

        Ok(())
    }

    #[test]
    fn parse_commit_missing_field_falls_through_to_next_parser() -> Result<()> {
        let commit = Commit::new(
            String::from("8f55e69eba6e6ce811ace32bd84cc82215673cb6"),
            String::from("feat: first feature"),
        );
        // `commit.remote` is `None` by default (this is a LOCAL / non-PR commit),
        // so `remote.pr_labels` cannot be resolved.
        // The first parser must be skipped (not abort the chain) so the
        // catch-all parser below can still match and group the commit.
        let parsers = [
            CommitParser {
                sha: None,
                message: Some(Regex::new("^feat")?),
                body: None,
                footer: None,
                group: Some(String::from("Bug fixes")),
                default_scope: None,
                scope: None,
                skip: None,
                r#continue: None,
                field: Some(String::from("remote.pr_labels")),
                pattern: Regex::new("bug").ok(),
            },
            CommitParser {
                sha: None,
                message: Some(Regex::new(".*")?),
                body: None,
                footer: None,
                group: Some(String::from("Miscellaneous")),
                default_scope: None,
                scope: None,
                skip: None,
                r#continue: None,
                field: None,
                pattern: None,
            },
        ];
        let parsed = commit.parse(&parsers, false, false)?;
        assert_eq!(
            Some(String::from("Miscellaneous")),
            parsed.group,
            "a missing field on parser #1 must fall through to the catch-all parser #2"
        );
        Ok(())
    }

    #[test]
    fn parse_commit_footer_requires_conventional_data() -> Result<()> {
        let parsers = [
            CommitParser {
                sha: None,
                message: Regex::new("^feat:.*?remove").ok(),
                body: None,
                footer: Regex::new("^BREAKING CHANGE:").ok(),
                group: Some(String::from("Removed")),
                default_scope: None,
                scope: None,
                skip: None,
                r#continue: None,
                field: None,
                pattern: None,
            },
            CommitParser {
                sha: None,
                message: Some(Regex::new(".*")?),
                body: None,
                footer: None,
                group: Some(String::from("Miscellaneous")),
                default_scope: None,
                scope: None,
                skip: None,
                r#continue: None,
                field: None,
                pattern: None,
            },
        ];

        let commit = Commit::new(
            String::new(),
            String::from("feat: remove old api\n\nBREAKING CHANGE: drop legacy support"),
        )
        .parse(&parsers, false, false)?;
        assert_eq!(
            Some(String::from("Miscellaneous")),
            commit.group,
            "footer requires conventional data; must not match the combined parser"
        );

        Ok(())
    }

    #[test]
    fn parse_commit_and_semantics_message_footer() -> Result<()> {
        let parsers = [
            CommitParser {
                sha: None,
                message: Regex::new("^feat:.*?remove").ok(),
                body: None,
                footer: Regex::new("^BREAKING CHANGE:").ok(),
                group: Some(String::from("Removed")),
                default_scope: None,
                scope: None,
                skip: None,
                r#continue: None,
                field: None,
                pattern: None,
            },
            CommitParser {
                sha: None,
                message: Some(Regex::new(".*")?),
                body: None,
                footer: None,
                group: Some(String::from("Miscellaneous")),
                default_scope: None,
                scope: None,
                skip: None,
                r#continue: None,
                field: None,
                pattern: None,
            },
        ];

        let commit = Commit::new(String::new(), String::from("feat: remove old api"))
            .into_conventional()?
            .parse(&parsers, false, false)?;
        assert_eq!(
            Some(String::from("Miscellaneous")),
            commit.group,
            "message matches but footer doesn't; must not match the combined parser"
        );

        let commit = Commit::new(
            String::new(),
            String::from("feat: remove old api\n\nBREAKING CHANGE: drop legacy support"),
        )
        .into_conventional()?
        .parse(&parsers, false, false)?;
        assert_eq!(Some(String::from("Removed")), commit.group);

        Ok(())
    }

    #[test]
    fn parse_commit_and_semantics_message_body() -> Result<()> {
        let parsers = [
            CommitParser {
                sha: None,
                message: Regex::new("^fix:").ok(),
                body: Regex::new("security").ok(),
                footer: None,
                group: Some(String::from("Security")),
                default_scope: None,
                scope: None,
                skip: None,
                r#continue: None,
                field: None,
                pattern: None,
            },
            CommitParser {
                sha: None,
                message: Some(Regex::new(".*")?),
                body: None,
                footer: None,
                group: Some(String::from("Miscellaneous")),
                default_scope: None,
                scope: None,
                skip: None,
                r#continue: None,
                field: None,
                pattern: None,
            },
        ];

        let commit = Commit::new(
            String::new(),
            String::from("fix: patch bug\n\nregular body"),
        )
        .into_conventional()?
        .parse(&parsers, false, false)?;
        assert_eq!(
            Some(String::from("Miscellaneous")),
            commit.group,
            "message matches but body doesn't; must not match the combined parser"
        );

        let commit = Commit::new(
            String::new(),
            String::from("fix: patch bug\n\nfix a security bug"),
        )
        .into_conventional()?
        .parse(&parsers, false, false)?;
        assert_eq!(Some(String::from("Security")), commit.group);

        Ok(())
    }

    #[test]
    fn parse_commit_and_semantics_footer_field() -> Result<()> {
        let parsers = [
            CommitParser {
                sha: None,
                message: None,
                body: None,
                footer: Regex::new("^BREAKING CHANGE:").ok(),
                group: Some(String::from("Removed")),
                default_scope: None,
                scope: None,
                skip: None,
                r#continue: None,
                field: Some(String::from("message")),
                pattern: Regex::new("remove").ok(),
            },
            CommitParser {
                sha: None,
                message: Some(Regex::new(".*")?),
                body: None,
                footer: None,
                group: Some(String::from("Miscellaneous")),
                default_scope: None,
                scope: None,
                skip: None,
                r#continue: None,
                field: None,
                pattern: None,
            },
        ];

        let commit = Commit::new(String::new(), String::from("feat: remove old api"))
            .into_conventional()?
            .parse(&parsers, false, false)?;
        assert_eq!(
            Some(String::from("Miscellaneous")),
            commit.group,
            "field pattern matches but footer doesn't; must not match the combined parser"
        );

        let commit = Commit::new(
            String::new(),
            String::from("feat: remove old api\n\nBREAKING CHANGE: drop legacy support"),
        )
        .into_conventional()?
        .parse(&parsers, false, false)?;
        assert_eq!(Some(String::from("Removed")), commit.group);

        Ok(())
    }

    #[test]
    fn parse_commit_and_semantics_sha_message() -> Result<()> {
        let sha = String::from("8f55e69eba6e6ce811ace32bd84cc82215673cb6");
        let parsers = [
            CommitParser {
                sha: Some(sha.clone()),
                message: Regex::new("^feat:").ok(),
                body: None,
                footer: None,
                group: Some(String::from("Added")),
                default_scope: None,
                scope: None,
                skip: None,
                r#continue: None,
                field: None,
                pattern: None,
            },
            CommitParser {
                sha: None,
                message: Some(Regex::new(".*")?),
                body: None,
                footer: None,
                group: Some(String::from("Miscellaneous")),
                default_scope: None,
                scope: None,
                skip: None,
                r#continue: None,
                field: None,
                pattern: None,
            },
        ];

        let commit = Commit::new(sha.clone(), String::from("fix: patch bug"))
            .parse(&parsers, false, false)?;
        assert_eq!(
            Some(String::from("Miscellaneous")),
            commit.group,
            "sha matches but message doesn't; must not match the combined parser"
        );

        let commit = Commit::new(
            String::from("0000000000000000000000000000000000000000"),
            String::from("feat: add feature"),
        )
        .parse(&parsers, false, false)?;
        assert_eq!(
            Some(String::from("Miscellaneous")),
            commit.group,
            "message matches but sha doesn't; must not match the combined parser"
        );

        let commit =
            Commit::new(sha, String::from("feat: add feature")).parse(&parsers, false, false)?;
        assert_eq!(Some(String::from("Added")), commit.group);

        Ok(())
    }

    #[test]
    fn commit_sha() {
        let commit = Commit::new(
            String::from("8f55e69eba6e6ce811ace32bd84cc82215673cb6"),
            String::from("feat: do something"),
        );

        let parsed_commit = commit.clone().parse(
            &[CommitParser {
                sha: Some(String::from("8f55e69eba6e6ce811ace32bd84cc82215673cb6")),
                message: None,
                body: None,
                footer: None,
                group: None,
                default_scope: None,
                scope: None,
                skip: Some(CommitSkip::Flag(true)),
                r#continue: None,
                field: None,
                pattern: None,
            }],
            false,
            false,
        );
        assert!(
            parsed_commit.is_err(),
            "Expected error when parsing with `skip = true`, but got Ok"
        );
    }

    #[test]
    fn parse_commit_skip_targets_with_continue() -> Result<()> {
        let parsers = [
            CommitParser {
                sha: Some(String::from("abc1234")),
                skip: Some(CommitSkip::Changelog),
                r#continue: Some(true),
                ..Default::default()
            },
            CommitParser {
                message: Regex::new("^feat").ok(),
                skip: Some(CommitSkip::Bump),
                r#continue: Some(true),
                ..Default::default()
            },
            CommitParser {
                message: Regex::new(".*").ok(),
                group: Some(String::from("Other")),
                ..Default::default()
            },
        ];
        let commit = Commit::new(String::from("abc1234"), String::from("feat: hidden"))
            .parse(&parsers, false, true)?;
        assert_eq!(commit.group.as_deref(), Some("Other"));
        assert_eq!(commit.include_in_changelog, Some(false));
        assert_eq!(commit.include_in_bump, Some(false));

        let breaking = Commit::new(String::from("abc1234"), String::from("feat!: breaking"))
            .into_conventional()?
            .parse(&parsers, true, true)?;
        assert!(breaking.include_in_bump.unwrap_or(true));
        assert!(breaking.include_in_changelog.unwrap_or(true));
        Ok(())
    }

    #[test]
    fn field_name_regex() -> Result<()> {
        let mut commit = Commit::new(
            String::from("8f55e69eba6e6ce811ace32bd84cc82215673cb6"),
            String::from("feat: do something"),
        );
        commit.author = Signature {
            name: Some("John Doe".to_string()),
            email: None,
            timestamp: 0x0,
        };
        commit.remote = Some(crate::contributor::RemoteContributor {
            username: None,
            pr_author: None,
            pr_title: Some("feat: do something".to_string()),
            pr_number: None,
            pr_numbers: vec![],
            pr_labels: Vec::new(),
            is_first_time: true,
        });

        let parsed_commit = commit.clone().parse(
            &[CommitParser {
                sha: None,
                message: None,
                body: None,
                footer: None,
                group: Some(String::from("Test group")),
                default_scope: None,
                scope: None,
                skip: None,
                r#continue: None,
                field: Some(String::from("author.name")),
                pattern: Regex::new("^John Doe$").ok(),
            }],
            false,
            false,
        )?;
        assert_eq!(Some(String::from("Test group")), parsed_commit.group);

        let parsed_commit = commit.clone().parse(
            &[CommitParser {
                sha: None,
                message: None,
                body: None,
                footer: None,
                group: Some(String::from("Test group")),
                default_scope: None,
                scope: None,
                skip: None,
                r#continue: None,
                field: Some(String::from("remote.pr_title")),
                pattern: Regex::new("^feat(\\([^)]+\\))?").ok(),
            }],
            false,
            false,
        )?;
        assert_eq!(Some(String::from("Test group")), parsed_commit.group);

        let parse_result = commit.parse(
            &[CommitParser {
                sha: None,
                message: None,
                body: None,
                footer: None,
                group: Some(String::from("Test group")),
                default_scope: None,
                scope: None,
                skip: None,
                r#continue: None,
                field: Some(String::from("author.name")),
                pattern: Regex::new("Something else").ok(),
            }],
            false,
            true,
        );
        assert!(
            parse_result.is_err(),
            "Expected error because `author.name` did not match the given pattern, but got Ok"
        );

        Ok(())
    }
}
