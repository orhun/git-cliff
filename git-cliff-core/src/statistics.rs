use std::collections::HashMap;

use chrono::{TimeZone, Utc};
use serde::{Deserialize, Serialize};

use crate::release::Release;

/// Template variables related to statistics context.
pub(crate) const TEMPLATE_VARIABLES: &[&str] = &["commit.statistics"];

/// Aggregated information about how many times a specific link appeared in
/// commit messages.
#[derive(Debug, Clone, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkCount {
    /// Text of the link.
    pub text: String,
    /// URL of the link.
    pub href: String,
    /// The number of times this link was referenced.
    pub count: usize,
}

/// Aggregated statistics about commits in the release.
#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Statistics {
    /// The total number of commits included in the release.
    pub commit_count: usize,
    /// The time span, in days, from the first to the last commit in the
    /// release. Only present if there is more than one commit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commits_timespan: Option<i64>,
    /// The number of commits that follow the Conventional Commits
    /// specification.
    pub conventional_commit_count: usize,
    /// The number of times each link was referenced in commit messages.
    pub links: Vec<LinkCount>,
    /// The number of days since the previous release.
    /// Only present if this is not the first release.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub days_passed_since_last_release: Option<i64>,
}

impl From<&Release<'_>> for Statistics {
    /// Aggregates various statistics from the release data.
    ///
    /// This method computes several metrics based on the current release and
    /// its commits:
    ///
    /// - Counts the total number of commits.
    /// - Determines the number of days between the first and last commit.
    /// - Counts the number of commits that follow the Conventional Commits specification.
    /// - Tallies how many times each link appears across all commit messages.
    /// - Calculates the number of days since the previous release, if available.
    fn from(release: &Release) -> Self {
        let commit_count = release.commits.len();
        let commits_timespan = if release.commits.len() < 2 {
            tracing::trace!(
                "Insufficient commits to calculate duration (found {})",
                release.commits.len()
            );
            None
        } else {
            release
                .commits
                .iter()
                .min_by_key(|c| c.committer.timestamp)
                .zip(release.commits.iter().max_by_key(|c| c.committer.timestamp))
                .and_then(|(first, last)| {
                    Utc.timestamp_opt(first.committer.timestamp, 0)
                        .single()
                        .zip(Utc.timestamp_opt(last.committer.timestamp, 0).single())
                        .map(|(start, end)| (end.date_naive() - start.date_naive()).num_days())
                })
        };
        let conventional_commit_count = release.commits.iter().filter(|c| c.conv.is_some()).count();
        let mut links: Vec<LinkCount> = release
            .commits
            .iter()
            .fold(HashMap::new(), |mut acc, c| {
                for link in &c.links {
                    *acc.entry((link.text.clone(), link.href.clone()))
                        .or_insert(0) += 1;
                }
                acc
            })
            .into_iter()
            .map(|((text, href), count)| LinkCount { text, href, count })
            .collect();
        links.sort_by(|lhs, rhs| {
            rhs.count
                .cmp(&lhs.count)
                .then_with(|| lhs.text.cmp(&rhs.text))
                .then_with(|| lhs.href.cmp(&rhs.href))
        });
        let days_passed_since_last_release = if let Some(prev) = release.previous.as_ref() {
            release
                .timestamp
                .map_or_else(
                    || {
                        let now = Utc::now();
                        Utc.timestamp_opt(now.timestamp(), 0)
                    },
                    |ts| Utc.timestamp_opt(ts, 0),
                )
                .single()
                .zip(
                    prev.timestamp
                        .and_then(|ts| Utc.timestamp_opt(ts, 0).single()),
                )
                .map(|(curr, prev)| (curr.date_naive() - prev.date_naive()).num_days())
        } else {
            tracing::trace!("Previous release not found");
            None
        };
        Self {
            commit_count,
            commits_timespan,
            conventional_commit_count,
            links,
            days_passed_since_last_release,
        }
    }
}

#[cfg(test)]
mod test {
    use pretty_assertions::assert_eq;
    use regex::Regex;

    use super::*;
    use crate::commit::{Commit, Link, Signature};
    use crate::config::LinkParser;
    use crate::error::Result;
    use crate::release::Release;

    fn make_commit(message: &str, timestamp: i64, links: Vec<Link>) -> Commit<'static> {
        Commit {
            id: String::from("123123"),
            message: message.to_string(),
            committer: Signature {
                name: Some(String::from("John Doe")),
                email: Some(String::from("john@doe.com")),
                timestamp,
            },
            links,
            ..Default::default()
        }
    }

    #[test]
    fn from_release() -> Result<()> {
        fn find_count(v: &[LinkCount], text: &str, href: &str) -> Option<usize> {
            v.iter()
                .find(|l| l.text == text && l.href == href)
                .map(|l| l.count)
        }
        let link_parsers = vec![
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
        ];
        let unconventional_commits = vec![
            Commit {
                id: String::from("123123"),
                message: String::from("add feature"),
                committer: Signature {
                    name: Some(String::from("John Doe")),
                    email: Some(String::from("john@doe.com")),
                    timestamp: 1_649_201_111,
                },
                ..Default::default()
            },
            Commit {
                id: String::from("123123"),
                message: String::from("fix feature"),
                committer: Signature {
                    name: Some(String::from("John Doe")),
                    email: Some(String::from("john@doe.com")),
                    timestamp: 1_649_201_112,
                },
                ..Default::default()
            },
            Commit {
                id: String::from("123123"),
                message: String::from("refactor feature"),
                committer: Signature {
                    name: Some(String::from("John Doe")),
                    email: Some(String::from("john@doe.com")),
                    timestamp: 1_649_201_113,
                },
                ..Default::default()
            },
            Commit {
                id: String::from("123123"),
                message: String::from("add docs for RFC456-related feature"),
                committer: Signature {
                    name: Some(String::from("John Doe")),
                    email: Some(String::from("john@doe.com")),
                    timestamp: 1_649_201_114,
                },
                ..Default::default()
            },
        ];
        let conventional_commits = vec![
            Commit {
                id: String::from("123123"),
                message: String::from("perf: improve feature performance, fixes #455"),
                committer: Signature {
                    name: Some(String::from("John Doe")),
                    email: Some(String::from("john@doe.com")),
                    timestamp: 1_649_287_515,
                },
                ..Default::default()
            },
            Commit {
                id: String::from("123123"),
                message: String::from("style(schema): fix feature schema"),
                committer: Signature {
                    name: Some(String::from("John Doe")),
                    email: Some(String::from("john@doe.com")),
                    timestamp: 1_649_287_516,
                },
                ..Default::default()
            },
            Commit {
                id: String::from("123123"),
                message: String::from("test: add unit tests for RFC456-related feature"),
                committer: Signature {
                    name: Some(String::from("John Doe")),
                    email: Some(String::from("john@doe.com")),
                    timestamp: 1_649_287_517,
                },
                ..Default::default()
            },
        ];
        let commits: Vec<Commit> = [unconventional_commits.clone(), conventional_commits.clone()]
            .concat()
            .into_iter()
            .map(|c| c.parse_links(&link_parsers))
            .map(|c| c.clone().into_conventional().unwrap_or(c))
            .collect();
        let release = Release {
            commits,
            timestamp: Some(1_649_373_910),
            previous: Some(Box::new(Release {
                timestamp: Some(1_649_201_110),
                ..Default::default()
            })),
            repository: Some(String::from("/root/repo")),
            ..Default::default()
        };

        let statistics = Statistics::from(&release);
        assert_eq!(release.commits.len(), statistics.commit_count);
        assert_eq!(Some(1), statistics.commits_timespan);
        assert_eq!(
            conventional_commits.len(),
            statistics.conventional_commit_count
        );
        assert_eq!(
            Some(2),
            find_count(&statistics.links, "RFC456", "rfc://456")
        );
        assert_eq!(
            Some(1),
            find_count(&statistics.links, "#455", "https://github.com/455")
        );
        assert_eq!(Some(2), statistics.days_passed_since_last_release);

        let commits = vec![Commit {
            id: String::from("123123"),
            message: String::from("add feature"),
            committer: Signature {
                name: Some(String::from("John Doe")),
                email: Some(String::from("john@doe.com")),
                timestamp: 1_649_201_111,
            },
            ..Default::default()
        }];
        let release = Release {
            commits,
            timestamp: Some(1_649_373_910),
            previous: Some(Box::new(Release {
                timestamp: Some(1_649_201_110),
                ..Default::default()
            })),
            repository: Some(String::from("/root/repo")),
            ..Default::default()
        };

        let statistics = Statistics::from(&release);
        assert_eq!(None, statistics.commits_timespan);

        let commits = vec![];
        let release = Release {
            commits,
            timestamp: Some(1_649_373_910),
            previous: None,
            repository: Some(String::from("/root/repo")),
            ..Default::default()
        };

        let statistics = Statistics::from(&release);
        assert_eq!(None, statistics.days_passed_since_last_release);

        Ok(())
    }

    #[test]
    fn default_statistics() {
        let stats = Statistics::default();
        assert_eq!(0, stats.commit_count);
        assert_eq!(None, stats.commits_timespan);
        assert_eq!(0, stats.conventional_commit_count);
        assert_eq!(Vec::<LinkCount>::new(), stats.links);
        assert_eq!(None, stats.days_passed_since_last_release);
    }

    #[test]
    fn empty_release() {
        let release = Release::default();
        let stats = Statistics::from(&release);
        assert_eq!(Statistics::default(), stats);
    }

    #[test]
    fn single_conventional_commit_release() -> Result<()> {
        let link = Link {
            text: String::from("#42"),
            href: String::from("https://example.com/42"),
        };
        let commit =
            make_commit("feat: add stats", 1_700_000_000, vec![link]).into_conventional()?;
        let release = Release {
            commits: vec![commit],
            ..Default::default()
        };

        let stats = Statistics::from(&release);
        assert_eq!(1, stats.commit_count);
        assert_eq!(None, stats.commits_timespan);
        assert_eq!(1, stats.conventional_commit_count);
        assert_eq!(
            vec![LinkCount {
                text: String::from("#42"),
                href: String::from("https://example.com/42"),
                count: 1,
            }],
            stats.links
        );
        assert_eq!(None, stats.days_passed_since_last_release);
        Ok(())
    }

    #[test]
    fn commits_timespan_uses_min_and_max_timestamps() {
        let day = 86_400;
        let base = 1_700_000_000;
        let release = Release {
            commits: vec![
                make_commit("middle", base + 2 * day, vec![]),
                make_commit("latest", base + 5 * day, vec![]),
                make_commit("earliest", base, vec![]),
            ],
            ..Default::default()
        };

        let stats = Statistics::from(&release);
        assert_eq!(Some(5), stats.commits_timespan);
    }

    #[test]
    fn commits_timespan_same_day_and_midnight_boundary() {
        let same_day_start = Utc
            .with_ymd_and_hms(2025, 1, 10, 0, 0, 1)
            .single()
            .expect("valid timestamp")
            .timestamp();
        let same_day_end = Utc
            .with_ymd_and_hms(2025, 1, 10, 23, 59, 59)
            .single()
            .expect("valid timestamp")
            .timestamp();
        let same_day_release = Release {
            commits: vec![
                make_commit("morning", same_day_start, vec![]),
                make_commit("night", same_day_end, vec![]),
            ],
            ..Default::default()
        };
        assert_eq!(
            Some(0),
            Statistics::from(&same_day_release).commits_timespan
        );

        let next_day_start = same_day_end + 2;
        let midnight_release = Release {
            commits: vec![
                make_commit("before midnight", same_day_end, vec![]),
                make_commit("after midnight", next_day_start, vec![]),
            ],
            ..Default::default()
        };
        assert_eq!(
            Some(1),
            Statistics::from(&midnight_release).commits_timespan
        );
    }

    #[test]
    fn commits_timespan_with_out_of_range_timestamp() {
        let release = Release {
            commits: vec![
                make_commit("valid", 1_700_000_000, vec![]),
                make_commit("overflow", i64::MAX, vec![]),
            ],
            ..Default::default()
        };

        let stats = Statistics::from(&release);
        assert_eq!(2, stats.commit_count);
        assert_eq!(None, stats.commits_timespan);
    }

    #[test]
    fn links_are_sorted_by_count_desc_then_text_then_href() {
        let release = Release {
            commits: vec![
                make_commit("first", 1_700_000_000, vec![
                    Link {
                        text: String::from("#2"),
                        href: String::from("https://b.example/2"),
                    },
                    Link {
                        text: String::from("#2"),
                        href: String::from("https://a.example/2"),
                    },
                    Link {
                        text: String::from("#1"),
                        href: String::from("https://z.example/1"),
                    },
                    // Duplicate within the same commit should be counted twice.
                    Link {
                        text: String::from("#3"),
                        href: String::from("https://example/3"),
                    },
                    Link {
                        text: String::from("#3"),
                        href: String::from("https://example/3"),
                    },
                ]),
                make_commit("second", 1_700_000_001, vec![
                    Link {
                        text: String::from("#3"),
                        href: String::from("https://example/3"),
                    },
                    Link {
                        text: String::from("#2"),
                        href: String::from("https://a.example/2"),
                    },
                    Link {
                        text: String::from("#2"),
                        href: String::from("https://b.example/2"),
                    },
                ]),
            ],
            ..Default::default()
        };

        let stats = Statistics::from(&release);
        assert_eq!(
            vec![
                LinkCount {
                    text: String::from("#3"),
                    href: String::from("https://example/3"),
                    count: 3,
                },
                LinkCount {
                    text: String::from("#2"),
                    href: String::from("https://a.example/2"),
                    count: 2,
                },
                LinkCount {
                    text: String::from("#2"),
                    href: String::from("https://b.example/2"),
                    count: 2,
                },
                LinkCount {
                    text: String::from("#1"),
                    href: String::from("https://z.example/1"),
                    count: 1,
                },
            ],
            stats.links
        );
    }

    #[test]
    fn days_passed_since_last_release_edge_cases() {
        let day = 86_400;
        let base = 1_700_000_000;

        // Previous release without timestamp.
        let prev_none = Release {
            timestamp: Some(base),
            previous: Some(Box::new(Release {
                timestamp: None,
                ..Default::default()
            })),
            ..Default::default()
        };
        assert_eq!(
            None,
            Statistics::from(&prev_none).days_passed_since_last_release
        );

        // Out-of-range previous release timestamp.
        let prev_overflow = Release {
            timestamp: Some(base),
            previous: Some(Box::new(Release {
                timestamp: Some(i64::MAX),
                ..Default::default()
            })),
            ..Default::default()
        };
        assert_eq!(
            None,
            Statistics::from(&prev_overflow).days_passed_since_last_release
        );

        // Out-of-range current release timestamp.
        let curr_overflow = Release {
            timestamp: Some(i64::MAX),
            previous: Some(Box::new(Release {
                timestamp: Some(base),
                ..Default::default()
            })),
            ..Default::default()
        };
        assert_eq!(
            None,
            Statistics::from(&curr_overflow).days_passed_since_last_release
        );

        // Same UTC day yields zero days.
        let same_day = Release {
            timestamp: Some(base),
            previous: Some(Box::new(Release {
                timestamp: Some(base),
                ..Default::default()
            })),
            ..Default::default()
        };
        assert_eq!(
            Some(0),
            Statistics::from(&same_day).days_passed_since_last_release
        );

        // Current release earlier than previous yields negative days.
        let earlier = Release {
            timestamp: Some(base),
            previous: Some(Box::new(Release {
                timestamp: Some(base + 2 * day),
                ..Default::default()
            })),
            ..Default::default()
        };
        assert_eq!(
            Some(-2),
            Statistics::from(&earlier).days_passed_since_last_release
        );

        // Missing current release timestamp falls back to current UTC date.
        let prev_ts = base;
        let prev_date = Utc
            .timestamp_opt(prev_ts, 0)
            .single()
            .expect("valid timestamp")
            .date_naive();
        let before = Utc::now().date_naive();
        let unreleased = Release {
            timestamp: None,
            previous: Some(Box::new(Release {
                timestamp: Some(prev_ts),
                ..Default::default()
            })),
            ..Default::default()
        };
        let days = Statistics::from(&unreleased).days_passed_since_last_release;
        let after = Utc::now().date_naive();
        assert!(
            days == Some((before - prev_date).num_days()) ||
                days == Some((after - prev_date).num_days()),
            "unexpected days_passed_since_last_release: {days:?}"
        );
    }

    #[test]
    fn serde_omits_none_fields_and_round_trips() -> Result<()> {
        let minimal = Statistics {
            commit_count: 1,
            commits_timespan: None,
            conventional_commit_count: 0,
            links: vec![],
            days_passed_since_last_release: None,
        };
        let minimal_json = serde_json::to_value(&minimal)?;
        assert!(minimal_json.get("commits_timespan").is_none());
        assert!(minimal_json.get("days_passed_since_last_release").is_none());
        assert_eq!(minimal, serde_json::from_value(minimal_json)?);

        let full = Statistics {
            commit_count: 3,
            commits_timespan: Some(4),
            conventional_commit_count: 2,
            links: vec![LinkCount {
                text: String::from("#10"),
                href: String::from("https://example.com/10"),
                count: 2,
            }],
            days_passed_since_last_release: Some(7),
        };
        let full_json = serde_json::to_value(&full)?;
        assert_eq!(Some(4), full_json["commits_timespan"].as_i64());
        assert_eq!(
            Some(7),
            full_json["days_passed_since_last_release"].as_i64()
        );
        assert_eq!(full, serde_json::from_value(full_json)?);

        Ok(())
    }
}
