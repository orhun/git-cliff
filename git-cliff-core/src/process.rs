use crate::commit::Commit;
use crate::config::{GitConfig, ProcessingStep};
use crate::error::{Error as AppError, Result};
use crate::summary::Summary;

/// Stateful commit-processing pipeline.
pub struct CommitProcessor<'cfg, 'sum> {
    config: &'cfg GitConfig,
    summary: &'sum mut Summary,
}

impl<'cfg, 'sum> CommitProcessor<'cfg, 'sum> {
    /// Creates a processor bound to config and summary output.
    #[must_use]
    pub fn new(config: &'cfg GitConfig, summary: &'sum mut Summary) -> Self {
        Self { config, summary }
    }

    /// Runs commit processing and final validation checks.
    pub fn run<'a>(&mut self, commits: &mut Vec<Commit<'a>>) -> Result<()> {
        if let Some(order) = &self.config.processing_order {
            self.run_with_order(commits, order);
        } else {
            self.run_legacy(commits);
        }

        if self.config.require_conventional {
            self.check_conventional_commits(commits)?;
        }
        if self.config.fail_on_unmatched_commit {
            self.check_unmatched_commits(commits)?;
        }

        Ok(())
    }

    /// Applies commit processing steps in the configured linear order.
    fn run_with_order<'a>(&mut self, commits: &mut Vec<Commit<'a>>, order: &[ProcessingStep]) {
        for step in order {
            match step {
                ProcessingStep::CommitPreprocessors => self.apply_commit_preprocessors(commits),
                ProcessingStep::SplitCommits => self.apply_split_commits(commits),
                ProcessingStep::ConventionalCommits => self.apply_conventional_commits(commits),
                ProcessingStep::CommitParsers => self.apply_commit_parsers(commits),
                ProcessingStep::LinkParsers => self.apply_link_parsers(commits),
            }
        }
    }

    /// Preserves the historical non-linear processing flow for compatibility.
    fn run_legacy<'a>(&mut self, commits: &mut Vec<Commit<'a>>) {
        let mut processed = Vec::new();
        for commit in commits.iter() {
            if let Some(commit) = self.process_single_commit(commit) {
                if self.config.split_commits {
                    for line in commit.message.lines() {
                        let mut split_commit = commit.clone();
                        split_commit.message = line.to_string();
                        split_commit.links.clear();
                        if split_commit.message.is_empty() {
                            continue;
                        }
                        if let Some(split_commit) = self.process_single_commit(&split_commit) {
                            processed.push(split_commit);
                        }
                    }
                } else {
                    processed.push(commit);
                }
            }
        }
        *commits = processed;
    }

    /// Applies commit preprocessors to all commits.
    fn apply_commit_preprocessors<'a>(&mut self, commits: &mut Vec<Commit<'a>>) {
        let mut processed = Vec::new();
        for commit in commits.iter() {
            match commit.clone().preprocess(&self.config.commit_preprocessors) {
                Ok(commit) => {
                    self.summary.record_ok();
                    processed.push(commit);
                }
                Err(error) => {
                    self.summary.record_err(&error);
                    self.on_processing_error(commit, &error);
                }
            }
        }
        *commits = processed;
    }

    /// Splits commit messages by line when `split_commits` is enabled.
    fn apply_split_commits<'a>(&mut self, commits: &mut Vec<Commit<'a>>) {
        if !self.config.split_commits {
            return;
        }
        let mut split_commits = Vec::new();
        for commit in commits.iter() {
            for line in commit.message.lines() {
                if line.is_empty() {
                    continue;
                }
                let mut split_commit = commit.clone();
                split_commit.message = line.to_string();
                split_commit.links.clear();
                split_commits.push(split_commit);
            }
        }
        *commits = split_commits;
    }

    /// Parses commits as conventional according to current config rules.
    fn apply_conventional_commits<'a>(&mut self, commits: &mut Vec<Commit<'a>>) {
        let mut processed = Vec::new();
        for commit in commits.iter() {
            if !self.config.conventional_commits {
                self.summary.record_ok();
                processed.push(commit.clone());
                continue;
            }

            if !self.config.require_conventional &&
                self.config.filter_unconventional &&
                !self.config.split_commits
            {
                match commit.clone().into_conventional() {
                    Ok(commit) => {
                        self.summary.record_ok();
                        processed.push(commit);
                    }
                    Err(error) => {
                        self.summary.record_err(&error);
                        self.on_processing_error(commit, &error);
                    }
                }
            } else {
                match commit.clone().into_conventional() {
                    Ok(commit) => {
                        self.summary.record_ok();
                        processed.push(commit);
                    }
                    Err(_) => {
                        self.summary.record_ok();
                        processed.push(commit.clone());
                    }
                }
            }
        }
        *commits = processed;
    }

    /// Applies commit parsers for grouping/filtering.
    fn apply_commit_parsers<'a>(&mut self, commits: &mut Vec<Commit<'a>>) {
        let mut processed = Vec::new();
        for commit in commits.iter() {
            match commit.clone().parse(
                &self.config.commit_parsers,
                self.config.protect_breaking_commits,
                self.config.filter_commits,
            ) {
                Ok(commit) => {
                    self.summary.record_ok();
                    processed.push(commit);
                }
                Err(error) => {
                    self.summary.record_err(&error);
                    self.on_processing_error(commit, &error);
                }
            }
        }
        *commits = processed;
    }

    /// Applies link parsers without filtering commits.
    fn apply_link_parsers<'a>(&mut self, commits: &mut Vec<Commit<'a>>) {
        let mut processed = Vec::new();
        for commit in commits.iter() {
            processed.push(commit.clone().parse_links(&self.config.link_parsers));
        }
        *commits = processed;
    }

    /// Processes one commit with the legacy single-pass pipeline.
    fn process_single_commit<'a>(&mut self, commit: &Commit<'a>) -> Option<Commit<'a>> {
        match commit.process(self.config) {
            Ok(commit) => {
                self.summary.record_ok();
                Some(commit)
            }
            Err(error) => {
                self.summary.record_err(&error);
                self.on_processing_error(commit, &error);
                None
            }
        }
    }

    /// Validates that all processed commits are conventional.
    fn check_conventional_commits(&self, commits: &[Commit<'_>]) -> Result<()> {
        tracing::debug!("Verifying that all commits are conventional");
        let mut unconventional_count = 0;
        commits.iter().for_each(|commit| {
            if commit.conv.is_none() {
                tracing::error!(
                    "Commit {id} is not conventional:\n{message}",
                    id = &commit.id[..7],
                    message = commit
                        .message
                        .lines()
                        .map(|line| { format!("    | {}", line.trim()) })
                        .collect::<Vec<String>>()
                        .join("\n")
                );
                unconventional_count += 1;
            }
        });

        if unconventional_count > 0 {
            return Err(AppError::UnconventionalCommitsError(unconventional_count));
        }
        Ok(())
    }

    /// Validates that all processed commits matched at least one parser.
    fn check_unmatched_commits(&self, commits: &[Commit<'_>]) -> Result<()> {
        tracing::debug!("Verifying that no commits are unmatched by commit parsers");
        let mut unmatched_count = 0;
        commits.iter().for_each(|commit| {
            let is_unmatched = commit.group.is_none();
            if is_unmatched {
                tracing::error!(
                    "Commit {id} was not matched by any commit parser:\n{message}",
                    id = &commit.id[..7],
                    message = commit
                        .message
                        .lines()
                        .map(|line| { format!("    | {}", line.trim()) })
                        .collect::<Vec<String>>()
                        .join("\n")
                );
                unmatched_count += 1;
            }
        });

        if unmatched_count > 0 {
            return Err(AppError::UnmatchedCommitsError(unmatched_count));
        }
        Ok(())
    }

    /// Emits a trace log entry for a commit-processing failure.
    fn on_processing_error(&self, commit: &Commit<'_>, error: &AppError) {
        let short_id = commit.id.chars().take(7).collect::<String>();
        let summary = commit.message.lines().next().unwrap_or_default().trim();
        tracing::trace!("{short_id} - {error} ({summary})");
    }
}

#[cfg(test)]
mod test {
    use std::str::FromStr;

    use regex::Regex;

    use super::*;
    use crate::config::{CommitParser, LinkParser, ProcessingStep, TextProcessor};

    #[test]
    fn list_keeps_legacy_behavior_when_order_is_unset() -> Result<()> {
        let mut commits = vec![Commit::new(
            String::from("123123"),
            String::from("chore(ci): update runner\nfix(ci): restore build"),
        )];
        let cfg = crate::config::GitConfig {
            processing_order: None,
            conventional_commits: true,
            split_commits: true,
            filter_commits: true,
            commit_parsers: vec![
                CommitParser {
                    sha: None,
                    message: Regex::new("^chore").ok(),
                    body: None,
                    footer: None,
                    group: None,
                    default_scope: None,
                    scope: None,
                    skip: Some(true),
                    r#continue: None,
                    field: None,
                    pattern: None,
                },
                CommitParser {
                    sha: None,
                    message: Regex::new("^fix").ok(),
                    body: None,
                    footer: None,
                    group: Some(String::from("fix")),
                    default_scope: None,
                    scope: None,
                    skip: None,
                    r#continue: None,
                    field: None,
                    pattern: None,
                },
            ],
            ..Default::default()
        };

        CommitProcessor::new(&cfg, &mut Summary::default()).run(&mut commits)?;
        assert!(commits.is_empty());

        Ok(())
    }

    #[test]
    fn list_supports_ordered_split_before_parsing() -> Result<()> {
        let mut commits = vec![Commit::new(
            String::from("123123"),
            String::from("chore(ci): update runner\nfix(ci): restore build"),
        )];
        let cfg = crate::config::GitConfig {
            processing_order: Some(vec![
                ProcessingStep::CommitPreprocessors,
                ProcessingStep::SplitCommits,
                ProcessingStep::ConventionalCommits,
                ProcessingStep::CommitParsers,
                ProcessingStep::LinkParsers,
            ]),
            conventional_commits: true,
            split_commits: true,
            filter_commits: true,
            commit_parsers: vec![
                CommitParser {
                    sha: None,
                    message: Regex::new("^chore").ok(),
                    body: None,
                    footer: None,
                    group: None,
                    default_scope: None,
                    scope: None,
                    skip: Some(true),
                    r#continue: None,
                    field: None,
                    pattern: None,
                },
                CommitParser {
                    sha: None,
                    message: Regex::new("^fix").ok(),
                    body: None,
                    footer: None,
                    group: Some(String::from("fix")),
                    default_scope: None,
                    scope: None,
                    skip: None,
                    r#continue: None,
                    field: None,
                    pattern: None,
                },
            ],
            ..Default::default()
        };

        CommitProcessor::new(&cfg, &mut Summary::default()).run(&mut commits)?;
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].group.as_deref(), Some("fix"));
        assert_eq!(commits[0].message, "fix(ci): restore build");

        Ok(())
    }

    #[test]
    fn list_matches_anchored_parsers_on_unconventional_body_lines() -> Result<()> {
        let config = crate::config::Config::from_str(
            r#"
            [git]
            conventional_commits = false
            filter_unconventional = false
            split_commits = true
            filter_commits = true
            commit_parsers = [{ message = "^fix:", group = "Fixed" }]
            processing_order = [
                "commit_preprocessors",
                "split_commits",
                "conventional_commits",
                "commit_parsers",
                "link_parsers",
            ]
            "#,
        )?;
        let commit = Commit::new(
            String::from("123123"),
            String::from(
                "Unconventional commit\n\nfix: first line of the commit body\nbugfix: not a \
                 matching line\nfix: second line of the commit body",
            ),
        );

        let mut commits = vec![commit.clone()];
        CommitProcessor::new(&config.git, &mut Summary::default()).run(&mut commits)?;
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].message, "fix: first line of the commit body");
        assert_eq!(commits[1].message, "fix: second line of the commit body");
        for commit in commits {
            assert_eq!(commit.group.as_deref(), Some("Fixed"));
            assert_eq!(commit.id, "123123");
        }

        for order in [
            None,
            Some(vec![
                ProcessingStep::CommitParsers,
                ProcessingStep::SplitCommits,
            ]),
        ] {
            let mut cfg = config.git.clone();
            cfg.processing_order = order;
            let mut commits = vec![commit.clone()];
            CommitProcessor::new(&cfg, &mut Summary::default()).run(&mut commits)?;
            assert!(commits.is_empty());
        }

        Ok(())
    }

    fn ordered_config(order: Vec<ProcessingStep>) -> GitConfig {
        GitConfig {
            processing_order: Some(order),
            ..Default::default()
        }
    }

    #[test]
    fn require_conventional_reports_unconventional_commits() {
        let mut commits = vec![
            Commit::new(String::from("1111111"), String::from("feat: add a thing")),
            Commit::new(String::from("2222222"), String::from("not conventional")),
            Commit::new(
                String::from("3333333"),
                String::from("also not conventional"),
            ),
        ];
        let cfg = GitConfig {
            conventional_commits: true,
            require_conventional: true,
            ..Default::default()
        };

        let result = CommitProcessor::new(&cfg, &mut Summary::default()).run(&mut commits);
        assert!(matches!(
            result,
            Err(AppError::UnconventionalCommitsError(2))
        ));
    }

    #[test]
    fn require_conventional_passes_when_all_commits_are_conventional() -> Result<()> {
        let mut commits = vec![
            Commit::new(String::from("1111111"), String::from("feat: add a thing")),
            Commit::new(
                String::from("2222222"),
                String::from("fix(core): fix a thing"),
            ),
        ];
        let cfg = GitConfig {
            conventional_commits: true,
            require_conventional: true,
            ..Default::default()
        };

        CommitProcessor::new(&cfg, &mut Summary::default()).run(&mut commits)?;
        assert_eq!(commits.len(), 2);

        Ok(())
    }

    #[test]
    fn fail_on_unmatched_commit_reports_commits_without_group() {
        let mut commits = vec![
            Commit::new(String::from("1111111"), String::from("feat: add a thing")),
            Commit::new(String::from("2222222"), String::from("docs: write a thing")),
        ];
        let cfg = GitConfig {
            conventional_commits: true,
            fail_on_unmatched_commit: true,
            commit_parsers: vec![CommitParser {
                message: Regex::new("^feat").ok(),
                group: Some(String::from("Features")),
                ..Default::default()
            }],
            ..Default::default()
        };

        let result = CommitProcessor::new(&cfg, &mut Summary::default()).run(&mut commits);
        assert!(matches!(result, Err(AppError::UnmatchedCommitsError(1))));
    }

    #[test]
    fn ordered_conventional_step_drops_unconventional_when_filtered() -> Result<()> {
        let mut commits = vec![
            Commit::new(String::from("1111111"), String::from("feat: add a thing")),
            Commit::new(String::from("2222222"), String::from("not conventional")),
        ];
        let cfg = GitConfig {
            conventional_commits: true,
            filter_unconventional: true,
            ..ordered_config(vec![ProcessingStep::ConventionalCommits])
        };
        let mut summary = Summary::default();

        CommitProcessor::new(&cfg, &mut summary).run(&mut commits)?;
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].id, "1111111");
        assert!(commits[0].conv.is_some());
        assert_eq!(summary.processed, 2);
        assert_eq!(
            summary
                .by_kind
                .get(&crate::summary::CommitProcessingErrorKind::Parse),
            Some(&1)
        );

        Ok(())
    }

    #[test]
    fn ordered_conventional_step_keeps_unconventional_when_not_filtered() -> Result<()> {
        let mut commits = vec![
            Commit::new(String::from("1111111"), String::from("feat: add a thing")),
            Commit::new(String::from("2222222"), String::from("not conventional")),
        ];
        let cfg = GitConfig {
            conventional_commits: true,
            filter_unconventional: false,
            ..ordered_config(vec![ProcessingStep::ConventionalCommits])
        };

        CommitProcessor::new(&cfg, &mut Summary::default()).run(&mut commits)?;
        assert_eq!(commits.len(), 2);
        assert!(commits[0].conv.is_some());
        assert!(commits[1].conv.is_none());

        Ok(())
    }

    #[test]
    fn ordered_conventional_step_is_noop_when_disabled() -> Result<()> {
        let mut commits = vec![Commit::new(
            String::from("1111111"),
            String::from("feat: add a thing"),
        )];
        let cfg = GitConfig {
            conventional_commits: false,
            ..ordered_config(vec![ProcessingStep::ConventionalCommits])
        };

        CommitProcessor::new(&cfg, &mut Summary::default()).run(&mut commits)?;
        assert_eq!(commits.len(), 1);
        assert!(commits[0].conv.is_none());

        Ok(())
    }

    #[test]
    fn ordered_preprocessors_rewrite_commit_messages() -> Result<()> {
        let mut commits = vec![Commit::new(
            String::from("1111111"),
            String::from("fix: handle issue #42"),
        )];
        let cfg = GitConfig {
            commit_preprocessors: vec![TextProcessor {
                pattern: Regex::new(r"#(\d+)").expect("valid regex"),
                replace: Some(String::from("GH-${1}")),
                replace_command: None,
            }],
            ..ordered_config(vec![ProcessingStep::CommitPreprocessors])
        };

        CommitProcessor::new(&cfg, &mut Summary::default()).run(&mut commits)?;
        assert_eq!(commits[0].message, "fix: handle issue GH-42");

        Ok(())
    }

    #[test]
    fn ordered_split_ignores_empty_lines_and_clears_links() -> Result<()> {
        let mut commit = Commit::new(
            String::from("1111111"),
            String::from("feat: first\n\nfix: second\n"),
        );
        commit.links.push(crate::commit::Link {
            text: String::from("#1"),
            href: String::from("https://example.com/1"),
        });
        let mut commits = vec![commit];
        let cfg = GitConfig {
            split_commits: true,
            ..ordered_config(vec![ProcessingStep::SplitCommits])
        };

        CommitProcessor::new(&cfg, &mut Summary::default()).run(&mut commits)?;
        let messages: Vec<&str> = commits.iter().map(|c| c.message.as_str()).collect();
        assert_eq!(messages, vec!["feat: first", "fix: second"]);
        assert!(commits.iter().all(|c| c.links.is_empty()));
        assert!(commits.iter().all(|c| c.id == "1111111"));

        Ok(())
    }

    #[test]
    fn ordered_split_is_noop_when_disabled() -> Result<()> {
        let mut commits = vec![Commit::new(
            String::from("1111111"),
            String::from("feat: first\nfix: second"),
        )];
        let cfg = GitConfig {
            split_commits: false,
            ..ordered_config(vec![ProcessingStep::SplitCommits])
        };

        CommitProcessor::new(&cfg, &mut Summary::default()).run(&mut commits)?;
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].message, "feat: first\nfix: second");

        Ok(())
    }

    #[test]
    fn ordered_link_parsers_collect_links_without_filtering() -> Result<()> {
        let mut commits = vec![
            Commit::new(
                String::from("1111111"),
                String::from("fix: closes #12 and #34"),
            ),
            Commit::new(
                String::from("2222222"),
                String::from("chore: no links here"),
            ),
        ];
        let cfg = GitConfig {
            link_parsers: vec![LinkParser {
                pattern: Regex::new(r"#(\d+)").expect("valid regex"),
                href: String::from("https://example.com/issues/$1"),
                text: Some(String::from("issue $1")),
            }],
            ..ordered_config(vec![ProcessingStep::LinkParsers])
        };

        CommitProcessor::new(&cfg, &mut Summary::default()).run(&mut commits)?;
        assert_eq!(commits.len(), 2);
        let links: Vec<(&str, &str)> = commits[0]
            .links
            .iter()
            .map(|l| (l.text.as_str(), l.href.as_str()))
            .collect();
        assert_eq!(links, vec![
            ("issue 12", "https://example.com/issues/12"),
            ("issue 34", "https://example.com/issues/34"),
        ]);
        assert!(commits[1].links.is_empty());

        Ok(())
    }

    #[test]
    fn ordered_commit_parsers_record_skipped_commits() -> Result<()> {
        let mut commits = vec![
            Commit::new(String::from("1111111"), String::from("chore: bump deps")),
            Commit::new(String::from("2222222"), String::from("feat: add a thing")),
        ];
        let cfg = GitConfig {
            commit_parsers: vec![
                CommitParser {
                    message: Regex::new("^chore").ok(),
                    skip: Some(true),
                    ..Default::default()
                },
                CommitParser {
                    message: Regex::new("^feat").ok(),
                    group: Some(String::from("Features")),
                    ..Default::default()
                },
            ],
            ..ordered_config(vec![ProcessingStep::CommitParsers])
        };
        let mut summary = Summary::default();

        CommitProcessor::new(&cfg, &mut summary).run(&mut commits)?;
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].group.as_deref(), Some("Features"));
        assert_eq!(
            summary
                .by_kind
                .get(&crate::summary::CommitProcessingErrorKind::Skipped),
            Some(&1)
        );

        Ok(())
    }
}
