use std::collections::{HashMap, HashSet};

use async_stream::stream as async_stream;
use futures::{Stream, StreamExt, stream};
use reqwest_middleware::ClientWithMiddleware;
use serde::{Deserialize, Serialize};

use super::{
    Debug, MAX_PAGE_SIZE, RemoteClient, RemoteCommit, RemoteMetadata, RemotePullRequest,
    eq_ignore_case,
};
use crate::config::Remote;
use crate::error::{Error, Result};

/// Maximum number of `/projects/:id/users` pages to fetch when resolving commit
/// authors to GitLab usernames.
const MAX_PROJECT_USER_PAGES: i32 = 5;

/// Maximum concurrent `/users?search=<email>` lookups.
const MAX_CONCURRENT_USER_LOOKUPS: usize = 5;

/// Template variables related to this remote.
pub(crate) const TEMPLATE_VARIABLES: &[&str] = &["gitlab", "commit.gitlab", "commit.remote"];

/// Representation of a single GitLab Project.
///
/// <https://docs.gitlab.com/ee/api/projects.html#get-single-project>
/// <https://gitlab.com/gitlab-org/gitlab/-/blob/master/doc/api/openapi/openapi.yaml>
#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitLabProject {
    /// GitLab id for project
    pub id: Option<i64>,
    /// Optional Description of project
    pub description: Option<String>,
    /// Name of project
    pub name: Option<String>,
    /// Name of project with namespace owner / repo
    pub name_with_namespace: Option<String>,
    /// Name of project with namespace owner/repo
    pub path_with_namespace: Option<String>,
    /// Project created at
    pub created_at: Option<String>,
    /// Default branch eg (main/master)
    pub default_branch: Option<String>,
}

/// Representation of a single commit.
///
/// <https://docs.gitlab.com/ee/api/commits.html>
/// <https://gitlab.com/gitlab-org/gitlab/-/blob/master/doc/api/openapi/openapi.yaml>
#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitLabCommit {
    /// Sha
    pub id: Option<String>,
    /// Short Sha
    pub short_id: Option<String>,
    /// Git message
    pub title: Option<String>,
    /// Author
    pub author_name: Option<String>,
    /// Author Email
    pub author_email: Option<String>,
    /// Authored Date
    pub authored_date: Option<String>,
    /// Committer Name
    pub committer_name: Option<String>,
    /// Committer Email
    pub committer_email: Option<String>,
    /// Committed Date
    pub committed_date: Option<String>,
    /// Created At
    pub created_at: Option<String>,
    /// Git Message
    pub message: Option<String>,
    /// Parent Ids
    pub parent_ids: Vec<String>,
    /// Web Url
    pub web_url: Option<String>,
}

impl RemoteCommit for GitLabCommit {
    fn id(&self) -> String {
        self.id
            .clone()
            .expect("Commit id is required for git-cliff semantics")
    }

    fn username(&self) -> Option<String> {
        self.author_name.clone()
    }

    fn timestamp(&self) -> Option<i64> {
        self.committed_date
            .as_deref()
            .map(|d| self.convert_to_unix_timestamp(d))
    }
}

/// Representation of a single pull request.
///
/// <https://docs.gitlab.com/ee/api/merge_requests.html>
/// <https://gitlab.com/gitlab-org/gitlab/-/blob/master/doc/api/openapi/openapi.yaml>
#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitLabMergeRequest {
    /// Id
    pub id: Option<i64>,
    /// Iid
    pub iid: Option<i64>,
    /// Project Id
    pub project_id: Option<i64>,
    /// Title
    pub title: Option<String>,
    /// Description
    pub description: Option<String>,
    /// State
    pub state: Option<String>,
    /// Created At
    pub created_at: Option<String>,
    /// Author
    pub author: Option<GitLabUser>,
    /// Commit Sha
    pub sha: Option<String>,
    /// Merge Commit Sha
    pub merge_commit_sha: Option<String>,
    /// Squash Commit Sha
    pub squash_commit_sha: Option<String>,
    /// Web Url
    pub web_url: Option<String>,
    /// Labels
    pub labels: Vec<String>,
}

impl RemotePullRequest for GitLabMergeRequest {
    fn number(&self) -> i64 {
        self.iid
            .expect("Merge request id is required for git-cliff semantics")
    }

    fn title(&self) -> Option<String> {
        self.title.clone()
    }

    fn author(&self) -> Option<String> {
        self.author.clone().and_then(|v| v.username)
    }

    fn labels(&self) -> Vec<String> {
        self.labels.clone()
    }

    fn merge_commit(&self) -> Option<String> {
        self.merge_commit_sha
            .clone()
            .or_else(|| self.squash_commit_sha.clone().or_else(|| self.sha.clone()))
    }
}

/// Representation of a GitLab User.
///
/// <https://gitlab.com/gitlab-org/gitlab/-/blob/master/doc/api/openapi/openapi.yaml>
#[derive(Debug, Default, Clone, Hash, Eq, PartialEq, Deserialize, Serialize)]
pub struct GitLabUser {
    /// Id
    pub id: Option<i64>,
    /// Name
    pub name: Option<String>,
    /// Username
    pub username: Option<String>,
    /// State of the User
    pub state: Option<String>,
    /// Url for avatar
    pub avatar_url: Option<String>,
    /// Web Url
    pub web_url: Option<String>,
}

/// Internal wrapper pairing a [`GitLabCommit`] with its resolved GitLab
/// username so [`GitLabCommit`] keeps its existing public fields unchanged.
#[derive(Debug, Clone)]
struct ResolvedGitLabCommit {
    commit: GitLabCommit,
    author_username: Option<String>,
}

impl From<GitLabCommit> for ResolvedGitLabCommit {
    fn from(commit: GitLabCommit) -> Self {
        Self {
            commit,
            author_username: None,
        }
    }
}

impl RemoteCommit for ResolvedGitLabCommit {
    fn id(&self) -> String {
        self.commit.id()
    }

    fn username(&self) -> Option<String> {
        self.author_username
            .clone()
            .or_else(|| self.commit.username())
    }

    fn fallback_username(&self) -> Option<String> {
        self.author_username.as_ref().map(|resolved| {
            non_empty_trimmed(self.commit.author_name.as_deref())
                .unwrap_or(resolved)
                .to_string()
        })
    }

    fn timestamp(&self) -> Option<i64> {
        self.commit.timestamp()
    }
}

/// Subset of user fields returned by GitLab's `/users` and `/projects/:id/users`
/// endpoints for resolving commit authors to GitLab usernames.
#[derive(Debug, Default, Clone, Deserialize)]
struct GitLabUserLookup {
    username: Option<String>,
    public_email: Option<String>,
    email: Option<String>,
}

impl GitLabUserLookup {
    fn emails(&self) -> impl Iterator<Item = &str> {
        [self.email.as_deref(), self.public_email.as_deref()]
            .into_iter()
            .filter_map(non_empty_trimmed)
    }
}

fn non_empty_trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

fn insert_unique(map: &mut HashMap<String, Option<String>>, key: String, value: String) {
    match map.get(&key) {
        None => {
            map.insert(key, Some(value));
        }
        Some(Some(existing)) if existing == &value => {}
        Some(_) => {
            map.insert(key, None);
        }
    }
}

fn unique_str<'a>(mut iter: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let first = iter.next()?;
    iter.all(|item| item == first).then_some(first)
}

fn apply_email_map<'a>(
    commits: &mut [ResolvedGitLabCommit],
    lookup: impl Fn(&str) -> Option<&'a str>,
) {
    for resolved in commits.iter_mut() {
        if resolved.author_username.is_none() &&
            let Some(email) = non_empty_trimmed(resolved.commit.author_email.as_deref()) &&
            let Some(username) = lookup(&email.to_lowercase())
        {
            resolved.author_username = Some(username.to_string());
        }
    }
}

fn is_endpoint_unavailable(err: &Error) -> bool {
    matches!(
        err,
        Error::HttpClientError(e)
            if matches!(
                e.status(),
                Some(
                    reqwest::StatusCode::UNAUTHORIZED |
                        reqwest::StatusCode::FORBIDDEN |
                        reqwest::StatusCode::NOT_FOUND |
                        reqwest::StatusCode::TOO_MANY_REQUESTS
                )
            )
    )
}

/// Matches a commit `author_email` against users returned by
/// `GET /users?search=<email>`, requiring an exact case-insensitive match on
/// `email` or `public_email` resolving to a single unique username.
fn match_user_by_email(email: &str, users: &[GitLabUserLookup]) -> Option<String> {
    unique_str(
        users
            .iter()
            .filter(|u| u.emails().any(|e| e.eq_ignore_ascii_case(email)))
            .filter_map(|u| non_empty_trimmed(u.username.as_deref())),
    )
    .map(ToString::to_string)
}

/// Resolves commit usernames from already-fetched merge requests without extra
/// API calls while preserving `username` vs `pr_author` separation.
///
/// Only attributes an MR author's username to a matched commit when the commit
/// author matches that MR author's display name or username, then propagates
/// unambiguously learned `author_email -> username` mappings across commits.
fn resolve_from_merge_requests(
    commits: &mut [ResolvedGitLabCommit],
    merge_requests: &[GitLabMergeRequest],
) {
    let mut mr_authors_by_sha: HashMap<&str, Vec<&GitLabUser>> = HashMap::new();
    for mr in merge_requests {
        let Some(author) = mr.author.as_ref() else {
            continue;
        };
        for sha in [
            mr.merge_commit_sha.as_deref(),
            mr.squash_commit_sha.as_deref(),
            mr.sha.as_deref(),
        ]
        .into_iter()
        .filter_map(non_empty_trimmed)
        {
            mr_authors_by_sha.entry(sha).or_default().push(author);
        }
    }

    let mut email_to_username: HashMap<String, Option<String>> = HashMap::new();
    for resolved in commits.iter_mut() {
        if resolved.author_username.is_some() {
            continue;
        }
        let Some(commit_id) = non_empty_trimmed(resolved.commit.id.as_deref()) else {
            continue;
        };
        let Some(author_name) = non_empty_trimmed(resolved.commit.author_name.as_deref()) else {
            continue;
        };
        let shas = [
            Some(commit_id),
            commit_id.get(..12).filter(|&s| s != commit_id),
        ];
        let matched = unique_str(
            shas.into_iter()
                .flatten()
                .filter_map(|sha| mr_authors_by_sha.get(sha))
                .flatten()
                .filter_map(|mr_author| {
                    let username = non_empty_trimmed(mr_author.username.as_deref())?;
                    let is_match = eq_ignore_case(username, author_name) ||
                        non_empty_trimmed(mr_author.name.as_deref())
                            .is_some_and(|n| eq_ignore_case(n, author_name));
                    is_match.then_some(username)
                }),
        );
        if let Some(mr_username) = matched {
            resolved.author_username = Some(mr_username.to_string());
            if let Some(email) = non_empty_trimmed(resolved.commit.author_email.as_deref()) {
                insert_unique(
                    &mut email_to_username,
                    email.to_lowercase(),
                    mr_username.to_string(),
                );
            }
        }
    }

    if !email_to_username.is_empty() {
        apply_email_map(commits, |email| {
            email_to_username.get(email).and_then(Option::as_deref)
        });
    }
}

/// Applies unambiguous exact email matches (`email` or `public_email`) from
/// project users across all unresolved commits.
///
/// Display names are intentionally not matched because `/projects/:id/users`
/// lists only current project members (and may be truncated), so display-name
/// uniqueness cannot identify historical or external commit authors.
fn resolve_from_project_users(commits: &mut [ResolvedGitLabCommit], users: &[GitLabUserLookup]) {
    let mut by_email: HashMap<String, Option<String>> = HashMap::new();
    for user in users {
        let Some(username) = non_empty_trimmed(user.username.as_deref()) else {
            continue;
        };
        for email in user.emails() {
            insert_unique(&mut by_email, email.to_lowercase(), username.to_string());
        }
    }
    if !by_email.is_empty() {
        apply_email_map(commits, |email| {
            by_email.get(email).and_then(Option::as_deref)
        });
    }
}

/// HTTP client for handling GitLab REST API requests.
#[derive(Debug, Clone)]
pub struct GitLabClient {
    /// Remote.
    remote: Remote,
    /// HTTP client.
    client: ClientWithMiddleware,
}

/// Constructs a GitLab client from the remote configuration.
impl TryFrom<Remote> for GitLabClient {
    type Error = Error;
    fn try_from(remote: Remote) -> Result<Self> {
        Ok(Self {
            client: remote.create_client("application/json")?,
            remote,
        })
    }
}

impl RemoteClient for GitLabClient {
    const API_URL: &'static str = "https://gitlab.com/api/v4";
    const API_URL_ENV: &'static str = "GITLAB_API_URL";

    fn remote(&self) -> Remote {
        self.remote.clone()
    }

    fn client(&self) -> ClientWithMiddleware {
        self.client.clone()
    }
}

impl GitLabClient {
    /// Constructs the URL for GitLab project API.
    fn project_url(api_url: &str, remote: &Remote) -> String {
        format!(
            "{}/projects/{}%2F{}",
            api_url,
            urlencoding::encode(remote.owner.as_str()),
            remote.repo
        )
    }

    /// Constructs the URL for GitLab commits API.
    fn commits_url(project_id: i64, api_url: &str, ref_name: Option<&str>, page: i32) -> String {
        let mut url = format!(
            "{api_url}/projects/{project_id}/repository/commits?per_page={MAX_PAGE_SIZE}&\
             page={page}"
        );

        if let Some(ref_name) = ref_name {
            url.push_str(&format!("&ref_name={ref_name}"));
        }

        url
    }
    /// Constructs the URL for GitLab merge requests API.
    fn pull_requests_url(project_id: i64, api_url: &str, page: i32) -> String {
        format!(
            "{api_url}/projects/{project_id}/merge_requests?per_page={MAX_PAGE_SIZE}&page={page}&\
             state=merged"
        )
    }

    /// Constructs the URL for searching GitLab users by email.
    fn users_search_url(api_url: &str, query: &str) -> String {
        format!(
            "{api_url}/users?search={}&per_page={MAX_PAGE_SIZE}",
            urlencoding::encode(query)
        )
    }

    /// Constructs the URL for listing users of a GitLab project.
    fn project_users_url(project_id: i64, api_url: &str, page: i32) -> String {
        format!("{api_url}/projects/{project_id}/users?per_page={MAX_PAGE_SIZE}&page={page}")
    }

    /// Looks up the project details.
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    pub async fn get_project(&self) -> Result<GitLabProject> {
        crate::set_progress_message!("Fetching the project details from GitLab");
        let url = Self::project_url(&self.api_url(), &self.remote());
        self.get_json::<GitLabProject>(&url).await
    }

    /// Fetches commits and merge requests in parallel and resolves GitLab
    /// usernames for the fetched commits.
    ///
    /// When `relevant_commit_ids` is `Some`, `/users?search=<email>` lookups
    /// and `/projects/:id/users` fetching are scoped to unresolved commits in
    /// that set (plus historical commits sharing an author name with them),
    /// while all learned mappings are applied across the full commit list so
    /// `is_first_time` checks remain consistent.
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    pub(crate) async fn get_metadata(
        &self,
        project_id: i64,
        ref_name: Option<&str>,
        relevant_commit_ids: Option<&HashSet<&str>>,
    ) -> Result<RemoteMetadata> {
        let (commits, merge_requests) = tokio::try_join!(
            self.get_gitlab_commits(project_id, ref_name),
            self.get_gitlab_merge_requests(project_id),
        )?;
        let commits = self
            .resolve_commits(project_id, commits, &merge_requests, relevant_commit_ids)
            .await;
        let merge_requests = merge_requests
            .into_iter()
            .map(|mr| Box::new(mr) as Box<dyn RemotePullRequest>)
            .collect();
        Ok((commits, merge_requests))
    }

    /// Fetches the complete list of commits.
    /// This is inefficient for large repositories; consider using
    /// `get_commit_stream` instead.
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    pub async fn get_commits(
        &self,
        project_id: i64,
        ref_name: Option<&str>,
    ) -> Result<Vec<Box<dyn RemoteCommit>>> {
        let commits = self.get_gitlab_commits(project_id, ref_name).await?;
        Ok(self.resolve_commits(project_id, commits, &[], None).await)
    }

    /// Fetches the complete list of pull requests.
    /// This is inefficient for large repositories; consider using
    /// `get_pull_request_stream` instead.
    #[cfg_attr(feature = "tracing", tracing::instrument(skip_all))]
    pub async fn get_pull_requests(
        &self,
        project_id: i64,
    ) -> Result<Vec<Box<dyn RemotePullRequest>>> {
        let merge_requests = self.get_gitlab_merge_requests(project_id).await?;
        Ok(merge_requests
            .into_iter()
            .map(|mr| Box::new(mr) as Box<dyn RemotePullRequest>)
            .collect())
    }

    async fn get_gitlab_commits(
        &self,
        project_id: i64,
        ref_name: Option<&str>,
    ) -> Result<Vec<GitLabCommit>> {
        use futures::TryStreamExt;
        crate::set_progress_message!("Fetching all commits from GitLab");
        self.get_commit_stream(project_id, ref_name)
            .try_collect()
            .await
    }

    async fn get_gitlab_merge_requests(&self, project_id: i64) -> Result<Vec<GitLabMergeRequest>> {
        use futures::TryStreamExt;
        crate::set_progress_message!("Fetching all pull requests from GitLab");
        self.get_pull_request_stream(project_id).try_collect().await
    }

    async fn resolve_commits(
        &self,
        project_id: i64,
        commits: Vec<GitLabCommit>,
        merge_requests: &[GitLabMergeRequest],
        relevant_commit_ids: Option<&HashSet<&str>>,
    ) -> Vec<Box<dyn RemoteCommit>> {
        let mut resolved: Vec<ResolvedGitLabCommit> = commits
            .into_iter()
            .map(ResolvedGitLabCommit::from)
            .collect();
        self.resolve_commit_usernames(
            project_id,
            &mut resolved,
            merge_requests,
            relevant_commit_ids,
        )
        .await;
        resolved
            .into_iter()
            .map(|commit| Box::new(commit) as Box<dyn RemoteCommit>)
            .collect()
    }

    async fn resolve_commit_usernames(
        &self,
        project_id: i64,
        commits: &mut [ResolvedGitLabCommit],
        merge_requests: &[GitLabMergeRequest],
        relevant_commit_ids: Option<&HashSet<&str>>,
    ) {
        if commits.is_empty() {
            return;
        }

        let is_relevant = |commit: &ResolvedGitLabCommit| {
            relevant_commit_ids.is_none_or(|ids| {
                commit
                    .commit
                    .id
                    .as_deref()
                    .is_some_and(|id| ids.contains(id))
            })
        };

        resolve_from_merge_requests(commits, merge_requests);

        let relevant_author_names: HashSet<String> = if relevant_commit_ids.is_some() {
            commits
                .iter()
                .filter(|c| is_relevant(c))
                .filter_map(|c| non_empty_trimmed(c.commit.author_name.as_deref()))
                .map(str::to_lowercase)
                .collect()
        } else {
            HashSet::new()
        };
        let needs_lookup = |commit: &ResolvedGitLabCommit| {
            commit.author_username.is_none() &&
                (is_relevant(commit) ||
                    non_empty_trimmed(commit.commit.author_name.as_deref()).is_some_and(
                        |name| relevant_author_names.contains(&name.to_lowercase()),
                    ))
        };

        let mut seen_emails = HashSet::new();
        let unresolved_emails: Vec<String> = commits
            .iter()
            .filter(|c| needs_lookup(c))
            .filter_map(|c| non_empty_trimmed(c.commit.author_email.as_deref()))
            .filter(|email| seen_emails.insert(email.to_lowercase()))
            .map(ToString::to_string)
            .collect();

        if !unresolved_emails.is_empty() {
            let email_map = self.lookup_usernames_by_email(unresolved_emails).await;
            if !email_map.is_empty() {
                apply_email_map(commits, |email| email_map.get(email).map(String::as_str));
            }
        }

        let remaining_emails: HashSet<String> = commits
            .iter()
            .filter(|c| needs_lookup(c))
            .filter_map(|c| non_empty_trimmed(c.commit.author_email.as_deref()))
            .map(str::to_lowercase)
            .collect();
        if !remaining_emails.is_empty() {
            let project_users = self.get_project_users(project_id, &remaining_emails).await;
            if !project_users.is_empty() {
                resolve_from_project_users(commits, &project_users);
            }
        }
    }

    async fn lookup_user_by_email(&self, email: &str) -> Result<Option<String>> {
        let url = Self::users_search_url(&self.api_url(), email);
        let users = self.get_json::<Vec<GitLabUserLookup>>(&url).await?;
        Ok(match_user_by_email(email, &users))
    }

    async fn lookup_usernames_by_email(&self, emails: Vec<String>) -> HashMap<String, String> {
        let mut iter = emails.into_iter();
        let Some(first) = iter.next() else {
            return HashMap::new();
        };

        let mut results = HashMap::new();
        match self.lookup_user_by_email(&first).await {
            Ok(Some(username)) => {
                results.insert(first.to_lowercase(), username);
            }
            Ok(None) => {}
            Err(err) if is_endpoint_unavailable(&err) => {
                tracing::debug!("GitLab users API unavailable ({err}); skipping email lookups");
                return results;
            }
            Err(err) => {
                tracing::debug!("Failed to look up GitLab user for email `{first}`: {err}");
            }
        }

        let remaining: Vec<String> = iter.collect();
        if !remaining.is_empty() {
            let mut lookups = stream::iter(remaining)
                .map(|email| async move {
                    let res = self.lookup_user_by_email(&email).await;
                    (email, res)
                })
                .buffer_unordered(MAX_CONCURRENT_USER_LOOKUPS);

            while let Some((email, res)) = lookups.next().await {
                match res {
                    Ok(Some(username)) => {
                        results.insert(email.to_lowercase(), username);
                    }
                    Ok(None) => {}
                    Err(err) if is_endpoint_unavailable(&err) => {
                        tracing::debug!(
                            "GitLab users API became unavailable ({err}); stopping remaining \
                             email lookups"
                        );
                        break;
                    }
                    Err(err) => {
                        tracing::debug!("Failed to look up GitLab user for email `{email}`: {err}");
                    }
                }
            }
        }

        results
    }

    /// Fetches project users via `GET /projects/:id/users`, stopping as soon as
    /// all `needed_emails` are observed, a page returns fewer than
    /// [`MAX_PAGE_SIZE`] entries, or [`MAX_PROJECT_USER_PAGES`] is reached.
    async fn get_project_users(
        &self,
        project_id: i64,
        needed_emails: &HashSet<String>,
    ) -> Vec<GitLabUserLookup> {
        let mut all_users = Vec::new();
        let mut found_emails = HashSet::new();
        for page in 1..=MAX_PROJECT_USER_PAGES {
            let url = Self::project_users_url(project_id, &self.api_url(), page);
            match self.get_json::<Vec<GitLabUserLookup>>(&url).await {
                Ok(page_users) => {
                    let count = page_users.len();
                    for user in &page_users {
                        for email in user.emails() {
                            let lower = email.to_lowercase();
                            if needed_emails.contains(&lower) {
                                found_emails.insert(lower);
                            }
                        }
                    }
                    all_users.extend(page_users);
                    if count < MAX_PAGE_SIZE as usize || found_emails.len() == needed_emails.len() {
                        break;
                    }
                }
                Err(err) => {
                    tracing::debug!("Failed to fetch GitLab project users page {page}: {err}");
                    break;
                }
            }
        }
        all_users
    }

    fn get_commit_stream(
        &self,
        project_id: i64,
        ref_name: Option<&str>,
    ) -> impl Stream<Item = Result<GitLabCommit>> + '_ {
        let ref_name = ref_name.map(ToString::to_string);
        async_stream! {
                // GitLab pages are 1-indexed
                let page_stream = stream::iter(1..)
                    .map(move |page| {
                        let ref_name = ref_name.clone();
                        async move {
                            let url = Self::commits_url(project_id, &self.api_url(), ref_name.as_deref(), page);
                            self.get_json::<Vec<GitLabCommit>>(&url).await
                        }
                    })
                    .buffered(10);

                let mut page_stream = Box::pin(page_stream);

                while let Some(page_result) = page_stream.next().await {
                    match page_result {
                        Ok(commits) => {
                            if commits.is_empty() {
                                break;
                            }

                            for commit in commits {
                                yield Ok(commit);
                            }
                        }
                        Err(e) => {
                            yield Err(e);
                            break;
                        }
                    }
                }
        }
    }

    fn get_pull_request_stream(
        &self,
        project_id: i64,
    ) -> impl Stream<Item = Result<GitLabMergeRequest>> + '_ {
        async_stream! {
            // GitLab pages are 1-indexed
            let page_stream = stream::iter(1..)
                .map(move |page| async move {
                    let url = Self::pull_requests_url(project_id, &self.api_url(), page);
                    self.get_json::<Vec<GitLabMergeRequest>>(&url).await
                })
                .buffered(5);

            let mut page_stream = Box::pin(page_stream);

            while let Some(page_result) = page_stream.next().await {
                match page_result {
                    Ok(mrs) => {
                        if mrs.is_empty() {
                            break;
                        }

                        for mr in mrs {
                            yield Ok(mr);
                        }
                    }
                    Err(e) => {
                        yield Err(e);
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod test {
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::remote::RemotePullRequest;

    #[test]
    fn gitlab_project_url_encodes_owner() {
        let remote = Remote {
            owner: "abc/def".to_string(),
            repo: "xyz1".to_string(),
            ..Default::default()
        };
        let url = GitLabClient::project_url("https://gitlab.test.com/api/v4", &remote);
        assert_eq!(
            "https://gitlab.test.com/api/v4/projects/abc%2Fdef%2Fxyz1",
            url
        );
    }

    #[test]
    fn timestamp() {
        let remote_commit = GitLabCommit {
            id: Some(String::from("1d244937ee6ceb8e0314a4a201ba93a7a61f2071")),
            author_name: Some(String::from("orhun")),
            committed_date: Some(String::from("2021-07-18T15:14:39+03:00")),
            ..Default::default()
        };

        assert_eq!(Some(1_626_610_479), remote_commit.timestamp());
    }

    #[test]
    fn pull_request_no_merge_commit() {
        let mr = GitLabMergeRequest {
            sha: Some(String::from("1d244937ee6ceb8e0314a4a201ba93a7a61f2071")),
            ..Default::default()
        };
        assert!(mr.merge_commit().is_some());
    }

    #[test]
    fn pull_request_squash_commit() {
        let mr = GitLabMergeRequest {
            squash_commit_sha: Some(String::from("1d244937ee6ceb8e0314a4a201ba93a7a61f2071")),
            ..Default::default()
        };
        assert!(mr.merge_commit().is_some());
    }

    #[test]
    fn pull_request_author() {
        let merge_request: GitLabMergeRequest = serde_json::from_str(
            r#"{
                "iid": 42,
                "title": "feat: add pr_author",
                "merge_commit_sha": "1d244937ee6ceb8e0314a4a201ba93a7a61f2071",
                "labels": [],
                "author": { "username": "contributor" }
            }"#,
        )
        .expect("failed to deserialize merge request");

        assert_eq!(Some(String::from("contributor")), merge_request.author());
    }

    #[test]
    fn merge_request_author_missing() {
        let merge_request: GitLabMergeRequest = serde_json::from_str(
            r#"{
                "iid": 42,
                "title": "feat: add pr_author",
                "merge_commit_sha": "1d244937ee6ceb8e0314a4a201ba93a7a61f2071",
                "labels": []
            }"#,
        )
        .expect("failed to deserialize merge request");

        assert_eq!(None, merge_request.author());
    }

    fn sha(ch: char) -> String {
        ch.to_string().repeat(40)
    }

    fn test_commit(id: &str, name: &str, email: &str, date: Option<&str>) -> ResolvedGitLabCommit {
        ResolvedGitLabCommit::from(GitLabCommit {
            id: Some(id.to_string()),
            author_name: Some(name.to_string()),
            author_email: Some(email.to_string()),
            committed_date: date.map(ToString::to_string),
            ..Default::default()
        })
    }

    fn test_mr(
        iid: i64,
        merge_sha: Option<&str>,
        squash_sha: Option<&str>,
        author_name: &str,
        author_username: &str,
    ) -> GitLabMergeRequest {
        GitLabMergeRequest {
            iid: Some(iid),
            merge_commit_sha: merge_sha.map(ToString::to_string),
            squash_commit_sha: squash_sha.map(ToString::to_string),
            author: Some(GitLabUser {
                name: Some(author_name.to_string()),
                username: Some(author_username.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    struct MockGitLabServer {
        api_url: String,
        requests: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl MockGitLabServer {
        fn for_project<F>(
            project_id: i64,
            commits: &[GitLabCommit],
            mrs: &[GitLabMergeRequest],
            project_users_json: &'static str,
            users_search: F,
        ) -> Self
        where
            F: Fn(&str) -> (u16, String) + Send + Sync + 'static,
        {
            let commits_json = serde_json::to_string(commits).expect("serialize commits");
            let mrs_json = serde_json::to_string(mrs).expect("serialize mrs");
            let commits_prefix = format!("/api/v4/projects/{project_id}/repository/commits");
            let mrs_prefix = format!("/api/v4/projects/{project_id}/merge_requests");
            let project_users_p1 =
                format!("/api/v4/projects/{project_id}/users?per_page=100&page=1");

            Self::start(move |path| {
                let p1 = path.ends_with("page=1") || path.contains("page=1&");
                if path.starts_with(&commits_prefix) {
                    (
                        200,
                        if p1 {
                            commits_json.clone()
                        } else {
                            "[]".to_string()
                        },
                    )
                } else if path.starts_with(&mrs_prefix) {
                    (
                        200,
                        if p1 {
                            mrs_json.clone()
                        } else {
                            "[]".to_string()
                        },
                    )
                } else if path == project_users_p1 {
                    (200, project_users_json.to_string())
                } else if path.starts_with("/api/v4/users?") {
                    users_search(path)
                } else {
                    (404, "[]".to_string())
                }
            })
        }

        fn start<F>(handler: F) -> Self
        where
            F: Fn(&str) -> (u16, String) + Send + Sync + 'static,
        {
            use std::io::{BufRead, BufReader, Write};
            use std::net::TcpListener;
            use std::sync::atomic::{AtomicBool, Ordering};
            use std::sync::{Arc, Mutex};

            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
            let addr = listener.local_addr().expect("local addr");
            listener.set_nonblocking(true).expect("set nonblocking");

            let requests = Arc::new(Mutex::new(Vec::new()));
            let shutdown = Arc::new(AtomicBool::new(false));
            let (reqs_bg, stop_bg, handler) = (
                Arc::clone(&requests),
                Arc::clone(&shutdown),
                Arc::new(handler),
            );

            std::thread::spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let (handler, reqs) = (Arc::clone(&handler), Arc::clone(&reqs_bg));
                            std::thread::spawn(move || {
                                let _ = stream.set_nonblocking(false);
                                let _ = stream
                                    .set_read_timeout(Some(std::time::Duration::from_secs(5)));
                                let mut req_line = String::new();
                                {
                                    let mut reader = BufReader::new(&stream);
                                    if reader.read_line(&mut req_line).is_err() ||
                                        req_line.is_empty()
                                    {
                                        return;
                                    }
                                    let mut hdr = String::new();
                                    while reader.read_line(&mut hdr).is_ok_and(|n| n > 0) {
                                        if hdr == "\r\n" || hdr == "\n" {
                                            break;
                                        }
                                        hdr.clear();
                                    }
                                }
                                let path = req_line
                                    .split_whitespace()
                                    .nth(1)
                                    .unwrap_or("/")
                                    .to_string();
                                reqs.lock().expect("lock").push(path.clone());
                                let (status, body) = handler(&path);
                                let resp = format!(
                                    "HTTP/1.1 {status} OK\r\nContent-Type: \
                                     application/json\r\nCache-Control: \
                                     no-store\r\nContent-Length: {}\r\nConnection: \
                                     close\r\n\r\n{body}",
                                    body.len()
                                );
                                let _ = stream.write_all(resp.as_bytes());
                            });
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                api_url: format!("http://{addr}/api/v4"),
                requests,
                shutdown,
            }
        }

        fn client(&self) -> GitLabClient {
            let remote = Remote {
                owner: String::from("group"),
                repo: String::from("proj"),
                api_url: Some(self.api_url.clone()),
                http_timeout: std::time::Duration::from_secs(10),
                ..Default::default()
            };
            GitLabClient::try_from(remote).expect("build client")
        }

        fn count_requests(&self, needle: &str) -> usize {
            self.requests
                .lock()
                .expect("lock")
                .iter()
                .filter(|p| p.contains(needle))
                .count()
        }
    }

    impl Drop for MockGitLabServer {
        fn drop(&mut self) {
            self.shutdown
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    #[test]
    fn resolved_commit_prefers_author_username_with_author_name_fallback() {
        let base = GitLabCommit {
            id: Some(String::from("1d244937ee6ceb8e0314a4a201ba93a7a61f2071")),
            author_name: Some(String::from("Nathan Belsterling")),
            ..Default::default()
        };
        let resolved = ResolvedGitLabCommit {
            commit: base.clone(),
            author_username: Some(String::from("nbelste1")),
        };
        assert_eq!(Some(String::from("nbelste1")), resolved.username());
        assert_eq!(
            Some(String::from("Nathan Belsterling")),
            ResolvedGitLabCommit::from(base).username()
        );
    }

    #[test]
    fn resolve_from_merge_requests_preserves_pr_author_and_indexes_all_shas() {
        let sha_a = sha('a');
        let sha_c = sha('c');
        let sha_d = sha('d');
        let mut commits = vec![
            test_commit(
                &sha_a,
                "Flapjack McButterpants",
                "flapjack@example.com",
                None,
            ),
            test_commit(&sha('b'), "Flapjack", "FLAPJACK@example.com", None),
            test_commit(&sha_c, "Maintainer Name", "maintainer@example.com", None),
            test_commit(&sha_d, "Contributor Name", "contrib@example.com", None),
            test_commit(&sha('e'), "Contributor Alias", "contrib@example.com", None),
        ];
        let mrs = vec![
            test_mr(
                15,
                Some(&sha_a),
                None,
                "Flapjack McButterpants",
                "flapjack_42",
            ),
            test_mr(
                198,
                Some(&sha_c),
                Some(&sha_d),
                "Contributor Name",
                "contrib_gl",
            ),
        ];

        resolve_from_merge_requests(&mut commits, &mrs);

        let actual: Vec<Option<&str>> = commits
            .iter()
            .map(|c| c.author_username.as_deref())
            .collect();
        assert_eq!(
            vec![
                Some("flapjack_42"),
                Some("flapjack_42"),
                None,
                Some("contrib_gl"),
                Some("contrib_gl"),
            ],
            actual
        );
    }

    #[test]
    fn match_user_by_email_requires_exact_email_match() {
        for (json, expected) in [
            (
                r#"[{"username":"spoofed","public_email":null,"email":null}]"#,
                None,
            ),
            (
                r#"[{"username":"jdoe","public_email":"jane@example.com.au"}]"#,
                None,
            ),
            (
                r#"[{"username":"j1","public_email":"jane@example.com"},{"username":"j2","email":"jane@example.com"}]"#,
                None,
            ),
            (
                r#"[{"username":"jdoe","public_email":"Jane@Example.com"}]"#,
                Some("jdoe"),
            ),
        ] {
            let users: Vec<GitLabUserLookup> = serde_json::from_str(json).expect("deserialize");
            assert_eq!(
                expected.map(ToString::to_string),
                match_user_by_email("jane@example.com", &users)
            );
        }
    }

    #[test]
    fn resolve_from_project_users_requires_email_and_skips_display_name() {
        let mut commits = vec![
            test_commit("1111", "External Author", "external@other.org", None),
            test_commit("2222", "current_member", "other@other.org", None),
            test_commit("3333", "Member Display", "member@example.com", None),
            test_commit("4444", "Private Member", "private@example.com", None),
            test_commit("5555", "Shared Email", "dup@example.com", None),
        ];
        let users: Vec<GitLabUserLookup> = serde_json::from_str(concat!(
            r#"[{"username":"current_member","public_email":null,"email":null},"#,
            r#"{"username":"member_handle","public_email":"Member@Example.com"},"#,
            r#"{"username":"private_handle","email":"PRIVATE@example.com"},"#,
            r#"{"username":"dup1","public_email":"dup@example.com"},"#,
            r#"{"username":"dup2","email":"dup@example.com"}]"#,
        ))
        .expect("deserialize project users");

        resolve_from_project_users(&mut commits, &users);

        let actual: Vec<Option<&str>> = commits
            .iter()
            .map(|c| c.author_username.as_deref())
            .collect();
        assert_eq!(
            vec![
                None,
                None,
                Some("member_handle"),
                Some("private_handle"),
                None
            ],
            actual
        );
    }

    #[test]
    fn first_time_contributor_handles_mixed_resolved_and_display_name_history() {
        use crate::commit::Commit;
        use crate::release::Release;

        let t1 = "2025-01-01T00:00:00+00:00";
        let t2 = "2026-01-01T00:00:00+00:00";
        let remote_commits: Vec<Box<dyn RemoteCommit>> = [
            ('1', "Alice Smith", t1, None),
            ('2', "Bob Jones", t1, Some("bob_gl")),
            ('3', "Alex", t1, Some("alex_old")),
            ('4', "Alice Smith", t2, Some("alice_gl")),
            ('5', "Bob Jones", t2, None),
            ('6', "Alex", t2, Some("alex_new")),
            ('7', "Carol New", t2, Some("carol_gl")),
        ]
        .into_iter()
        .map(|(ch, name, date, resolved)| {
            let mut c = test_commit(&sha(ch), name, "", Some(date));
            c.author_username = resolved.map(ToString::to_string);
            Box::new(c) as Box<dyn RemoteCommit>
        })
        .collect();

        let mut release = Release {
            commit_id: Some(sha('7')),
            timestamp: Some(1_767_484_800),
            commits: [
                ('4', "feat: a"),
                ('5', "feat: b"),
                ('6', "feat: x"),
                ('7', "feat: c"),
            ]
            .into_iter()
            .map(|(ch, msg)| Commit::from(format!("{} {msg}", sha(ch))))
            .collect(),
            ..Default::default()
        };
        release
            .update_gitlab_metadata(remote_commits, vec![])
            .expect("update_gitlab_metadata");

        let by_user: HashMap<String, bool> = release
            .gitlab
            .contributors
            .iter()
            .filter_map(|c| c.username.clone().map(|u| (u, c.is_first_time)))
            .collect();
        assert_eq!(Some(&false), by_user.get("alice_gl"));
        assert_eq!(Some(&false), by_user.get("Bob Jones"));
        assert_eq!(Some(&true), by_user.get("alex_new"));
        assert_eq!(Some(&true), by_user.get("carol_gl"));
    }

    #[tokio::test]
    async fn get_metadata_resolves_commits_with_release_scoping_and_api_hygiene() {
        use crate::commit::Commit;
        use crate::release::Release;

        let ts = Some("2026-04-25T19:41:39+00:00");
        let shas: Vec<String> = ['1', '2', '3', '4', '5', '6', '7']
            .into_iter()
            .map(sha)
            .collect();
        let fixture_commits: Vec<GitLabCommit> = [
            (0, "Flapjack McButterpants", "flapjack@example.com"),
            (1, "Flapjack", "flapjack@example.com"),
            (2, "Maintainer Name", "maintainer@example.com"),
            (3, "Maintainer Name", "maintainer@example.com"),
            (4, "Nathan Belsterling", "nbelste1@jhu.edu"),
            (5, "Historical Author", "historical@example.com"),
            (6, "Unknown Author", "unknown@example.com"),
        ]
        .into_iter()
        .map(|(i, name, email)| test_commit(&shas[i], name, email, ts).commit)
        .collect();
        let server = MockGitLabServer::for_project(
            42,
            &fixture_commits,
            &[
                test_mr(
                    15,
                    Some(&shas[0]),
                    None,
                    "Flapjack McButterpants",
                    "flapjack_42",
                ),
                test_mr(
                    16,
                    None,
                    Some(&shas[2]),
                    "External Contributor",
                    "ext_contributor",
                ),
            ],
            r#"[{"username":"nbelste1","public_email":"nbelste1@jhu.edu"},{"username":"collision","public_email":null}]"#,
            |path| {
                if path.contains("maintainer%40example.com") {
                    (200, r#"[{"username":"repo_maintainer","public_email":"maintainer@example.com"}]"#.to_string())
                } else {
                    (200, "[]".to_string())
                }
            },
        );

        let relevant_ids: HashSet<&str> = [0, 1, 2, 3, 4, 6]
            .into_iter()
            .map(|i| shas[i].as_str())
            .collect();
        let (commits, merge_requests) = server
            .client()
            .get_metadata(42, None, Some(&relevant_ids))
            .await
            .expect("get_metadata failed");

        let usernames: HashMap<String, Option<String>> =
            commits.iter().map(|c| (c.id(), c.username())).collect();
        for (idx, expected) in [
            (0, "flapjack_42"),
            (1, "flapjack_42"),
            (2, "repo_maintainer"),
            (3, "repo_maintainer"),
            (4, "nbelste1"),
            (6, "Unknown Author"),
        ] {
            assert_eq!(Some(&Some(expected.to_string())), usernames.get(&shas[idx]));
        }

        let mut release = Release {
            commits: vec![
                Commit::from(format!("{} feat: squash", shas[2])),
                Commit::from(format!("{} docs: direct", shas[4])),
            ],
            ..Default::default()
        };
        release
            .update_gitlab_metadata(commits, merge_requests)
            .expect("update_gitlab_metadata");
        let r0 = release.commits[0].remote.as_ref().expect("remote metadata");
        assert_eq!(Some("repo_maintainer"), r0.username.as_deref());
        assert_eq!(Some("ext_contributor"), r0.pr_author.as_deref());
        let contrib_names: Vec<Option<&str>> = release
            .gitlab
            .contributors
            .iter()
            .map(|c| c.username.as_deref())
            .collect();
        assert_eq!(
            vec![Some("repo_maintainer"), Some("nbelste1")],
            contrib_names
        );

        assert_eq!(0, server.count_requests("flapjack%40example.com"));
        assert_eq!(0, server.count_requests("historical%40example.com"));
        assert_eq!(1, server.count_requests("maintainer%40example.com"));
        assert_eq!(1, server.count_requests("/api/v4/projects/42/users"));
    }

    #[tokio::test]
    async fn get_metadata_short_circuits_unavailable_users_api_and_resolves_project_users() {
        let ts = Some("2026-04-25T19:41:39+00:00");
        let (sha_a, sha_b) = (sha('a'), sha('b'));
        let server = MockGitLabServer::for_project(
            99,
            &[
                test_commit(&sha_a, "Nathan Belsterling", "nbelste1@jhu.edu", ts).commit,
                test_commit(&sha_b, "Second Author", "second@example.com", ts).commit,
            ],
            &[],
            r#"[{"username":"nbelste1","public_email":"nbelste1@jhu.edu"},{"username":"second_member","public_email":null}]"#,
            |_| (403, r#"{"message":"403 Forbidden"}"#.to_string()),
        );

        let (commits, _) = server
            .client()
            .get_metadata(99, None, None)
            .await
            .expect("get_metadata should degrade gracefully on 403 /users");

        let usernames: HashMap<String, Option<String>> =
            commits.iter().map(|c| (c.id(), c.username())).collect();
        assert_eq!(Some(&Some(String::from("nbelste1"))), usernames.get(&sha_a));
        assert_eq!(
            Some(&Some(String::from("Second Author"))),
            usernames.get(&sha_b)
        );
        assert_eq!(1, server.count_requests("/api/v4/users?"));
        assert_eq!(1, server.count_requests("/api/v4/projects/99/users"));
    }

    #[tokio::test]
    async fn get_metadata_stops_email_lookups_on_midstream_rate_limit() {
        let ts = Some("2026-04-25T19:41:39+00:00");
        let commits_in: Vec<GitLabCommit> = (0u8..16)
            .map(|i| {
                test_commit(
                    &format!("{i:040x}"),
                    &format!("User {i}"),
                    &format!("u{i}@example.com"),
                    ts,
                )
                .commit
            })
            .collect();
        let server = MockGitLabServer::for_project(
            88,
            &commits_in,
            &[],
            r#"[{"username":"user1_gl","public_email":"u1@example.com"}]"#,
            |path| {
                if path.contains("u0%40example.com") {
                    (
                        200,
                        r#"[{"username":"user0_gl","public_email":"u0@example.com"}]"#.to_string(),
                    )
                } else {
                    (429, r#"{"message":"Too Many Requests"}"#.to_string())
                }
            },
        );

        let (commits, _) = server
            .client()
            .get_metadata(88, None, None)
            .await
            .expect("get_metadata should stop cleanly on 429");

        let usernames: HashMap<String, Option<String>> =
            commits.iter().map(|c| (c.id(), c.username())).collect();
        assert_eq!(
            Some(&Some(String::from("user0_gl"))),
            usernames.get(&format!("{:040x}", 0))
        );
        assert_eq!(
            Some(&Some(String::from("user1_gl"))),
            usernames.get(&format!("{:040x}", 1))
        );
        let user_reqs = server.count_requests("/api/v4/users?");
        assert!(
            user_reqs < 16,
            "expected mid-stream 429 stop, got {user_reqs} /users requests"
        );
    }

    #[tokio::test]
    async fn get_metadata_resolves_historical_email_for_same_author_name() {
        use crate::commit::Commit;
        use crate::release::Release;

        let t1 = Some("2025-01-01T00:00:00+00:00");
        let t2 = Some("2026-01-01T00:00:00+00:00");
        let (sha1, sha2, sha3) = (sha('1'), sha('2'), sha('3'));
        let server = MockGitLabServer::for_project(
            77,
            &[
                test_commit(&sha1, "Alex Doe", "alex-old@example.com", t1).commit,
                test_commit(&sha2, "Unrelated Historical", "unrelated@example.com", t1).commit,
                test_commit(&sha3, "Alex Doe", "alex-new@example.com", t2).commit,
            ],
            &[test_mr(10, Some(&sha3), None, "Alex Doe", "alex_new")],
            "[]",
            |path| {
                if path.contains("alex-old%40example.com") {
                    (
                        200,
                        r#"[{"username":"alex_old","public_email":"alex-old@example.com"}]"#
                            .to_string(),
                    )
                } else {
                    (404, "[]".to_string())
                }
            },
        );

        let relevant_ids = HashSet::from([sha3.as_str()]);
        let (commits, merge_requests) = server
            .client()
            .get_metadata(77, None, Some(&relevant_ids))
            .await
            .expect("get_metadata failed");

        let mut release = Release {
            commit_id: Some(sha3.clone()),
            timestamp: Some(1_767_225_600),
            commits: vec![Commit::from(format!("{sha3} feat: new"))],
            ..Default::default()
        };
        release
            .update_gitlab_metadata(commits, merge_requests)
            .expect("update_gitlab_metadata");
        assert_eq!(1, release.gitlab.contributors.len());
        assert_eq!(
            Some("alex_new"),
            release.gitlab.contributors[0].username.as_deref()
        );
        assert!(release.gitlab.contributors[0].is_first_time);
        assert_eq!(1, server.count_requests("alex-old%40example.com"));
        assert_eq!(0, server.count_requests("unrelated%40example.com"));
    }
}
