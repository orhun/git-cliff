use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::result::Result as StdResult;
use std::sync::LazyLock;

use git2::{
    BranchType, Commit, DescribeOptions, Oid, Repository as GitRepository, Sort, TreeWalkMode,
    Worktree,
};
use glob::Pattern;
use indexmap::IndexMap;
use regex::Regex;
use url::Url;

use crate::commit::CommitStatistics;
use crate::config::Remote;
use crate::error::{Error, Result};
use crate::tag::Tag;

/// Regex for replacing the signature part of a tag message.
static TAG_SIGNATURE_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        // https://git-scm.com/docs/gitformat-signature#_description
        r"(?s)-----BEGIN (PGP|SSH|SIGNED) (SIGNATURE|MESSAGE)-----(.*?)-----END (PGP|SSH|SIGNED) (SIGNATURE|MESSAGE)-----"
    )
    .expect("valid git tag signature regex")
});

/// Name of the cache file for changed files.
const CHANGED_FILES_CACHE: &str = "changed_files_cache";

/// Name of the file listing commit hashes for `git blame` to ignore.
///
/// <https://git-scm.com/docs/git-blame#Documentation/git-blame.txt---ignore-revs-fileltfilegt>
const GIT_BLAME_IGNORE_REVS_FILE: &str = ".git-blame-ignore-revs";

/// Wrapper for [`Repository`] type from git2.
///
/// [`Repository`]: GitRepository
pub struct Repository {
    inner: GitRepository,
    /// Repository path.
    path: PathBuf,
    /// Cache path for the changed files of the commits.
    changed_files_cache_path: PathBuf,
}

/// Range of commits in a submodule.
pub struct SubmoduleRange {
    /// Repository object to which this range belongs.
    pub repository: Repository,
    /// Commit range in "FIRST..LAST" or "LAST" format, where FIRST is
    /// the first submodule commit and LAST is the last submodule commit.
    pub range: String,
}

impl Repository {
    /// Opens a repository from the given path.
    ///
    /// If `search_parents` is true, it will traverse up through parent
    /// directories to find a repository.
    fn open(path: PathBuf, search_parents: bool) -> Result<Self> {
        if !path.exists() {
            return Err(Error::IoError(io::Error::new(
                io::ErrorKind::NotFound,
                format!("repository path not found: {}", path.display()),
            )));
        }

        let inner = GitRepository::open(&path)
            .or_else(|err| {
                // Optionally search for a Jujutsu repository layout
                let mut current = Some(path.as_path());
                while let Some(dir) = current {
                    let jujutsu_path = dir.join(".jj/repo/store/git");
                    if jujutsu_path.exists() {
                        return GitRepository::open_bare(&jujutsu_path);
                    }
                    // Only continue searching if enabled
                    if !search_parents {
                        break;
                    }
                    current = dir.parent();
                }
                Err(err)
            })
            // If still not found, try discover if traversal is enabled
            .or_else(|err| {
                if search_parents {
                    GitRepository::discover(&path)
                } else {
                    Err(err)
                }
            })?;

        let changed_files_cache_path = inner
            .path()
            .join(env!("CARGO_PKG_NAME"))
            .join(CHANGED_FILES_CACHE);

        Ok(Self {
            inner,
            path,
            changed_files_cache_path,
        })
    }

    /// Discover a repository from the given path by traversing up through
    /// parent directories.
    ///
    /// It first looks for a Git repository using [`GitRepository::discover`].
    /// If no Git repository is found, it checks for a Jujutsu repository layout
    /// (`.jj/repo/store/git`) in this directory and its parents.
    pub fn discover(path: PathBuf) -> Result<Self> {
        Self::open(path, true)
    }

    /// Attempts to open an already-existing repository at the given path.
    ///
    /// It tries to open the repository as a normal or bare Git repository located
    /// exactly at `path`. If that fails, it falls back to checking for a Jujutsu
    /// repository layout (`.jj/repo/store/git`) **only in the specified directory**.
    pub fn init(path: PathBuf) -> Result<Self> {
        Self::open(path, false)
    }

    /// Returns the path of the repository.
    pub fn root_path(&self) -> Result<PathBuf> {
        let mut path = if self.inner.is_worktree() {
            let worktree = Worktree::open_from_repository(&self.inner)?;
            worktree.path().to_path_buf()
        } else {
            self.inner.path().to_path_buf()
        };
        if path.ends_with(".git") {
            path.pop();
        }
        Ok(path)
    }

    /// Returns the initial path of the repository.
    ///
    /// In case of a submodule this is the relative path to the toplevel
    /// repository.
    #[must_use]
    pub fn path(&self) -> &PathBuf {
        &self.path
    }

    /// Sets the range for the commit search.
    ///
    /// When a single SHA is provided as the range, start from the
    /// root.
    fn set_commit_range(
        revwalk: &mut git2::Revwalk<'_>,
        range: Option<&str>,
    ) -> StdResult<(), git2::Error> {
        if let Some(range) = range {
            if range.contains("..") {
                revwalk.push_range(range)?;
            } else {
                revwalk.push(Oid::from_str(range)?)?;
            }
        } else {
            revwalk.push_head()?;
        }
        Ok(())
    }

    /// Parses and returns the commits.
    ///
    /// Sorts the commits by their time.
    pub fn commits(
        &self,
        range: Option<&str>,
        include_path: Option<Vec<Pattern>>,
        exclude_path: Option<Vec<Pattern>>,
        topo_order_commits: bool,
    ) -> Result<Vec<Commit<'_>>> {
        let mut revwalk = self.inner.revwalk()?;
        if topo_order_commits {
            revwalk.set_sorting(Sort::TOPOLOGICAL)?;
        } else {
            revwalk.set_sorting(Sort::TIME)?;
        }

        Self::set_commit_range(&mut revwalk, range).map_err(|e| {
            Error::SetCommitRangeError(range.map_or_else(|| "?".to_string(), String::from), e)
        })?;
        let mut commits: Vec<Commit> = revwalk
            .filter_map(StdResult::ok)
            .filter_map(|id| self.inner.find_commit(id).ok())
            .collect();
        if include_path.is_some() || exclude_path.is_some() {
            let include_patterns = include_path.map(|patterns| {
                patterns
                    .into_iter()
                    .map(Self::normalize_pattern)
                    .collect::<Vec<_>>()
            });
            let exclude_patterns = exclude_path.map(|patterns| {
                patterns
                    .into_iter()
                    .map(Self::normalize_pattern)
                    .collect::<Vec<_>>()
            });
            commits.retain(|commit| {
                self.should_retain_commit(
                    commit,
                    include_patterns.as_ref(),
                    exclude_patterns.as_ref(),
                )
            });
        }
        Ok(commits)
    }

    /// Filters out commits listed in the repository's `.git-blame-ignore-revs`
    /// file.
    ///
    /// Mirrors the file `git blame --ignore-revs-file` reads: one commit
    /// hash per line, blank lines and `#`-comments ignored. Hashes may be
    /// abbreviated. Does nothing if the file does not exist. Commits that
    /// merely modify the file are kept unless their own hash is listed.
    pub fn filter_git_blame_ignore_revs(&self, commits: &mut Vec<Commit<'_>>) {
        let Ok(root) = self.root_path() else {
            return;
        };
        let Ok(contents) = std::fs::read_to_string(root.join(GIT_BLAME_IGNORE_REVS_FILE)) else {
            return;
        };
        let ignored_ids: Vec<&str> = contents
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect();
        if ignored_ids.is_empty() {
            return;
        }
        commits.retain(|commit| {
            let id = commit.id().to_string();
            !ignored_ids.iter().any(|ignored| id.starts_with(ignored))
        });
    }

    /// Returns diff statistics for a single commit.
    ///
    /// # Errors
    ///
    /// Returns an error if the commit tree, parent tree, diff, or diff
    /// statistics cannot be read.
    pub fn commit_statistics(&self, commit: &Commit<'_>) -> Result<CommitStatistics> {
        let current_tree = commit.tree()?;
        let previous_tree = commit
            .parent(0)
            .ok()
            .map(|parent| parent.tree())
            .transpose()?;
        let diff =
            self.inner
                .diff_tree_to_tree(previous_tree.as_ref(), Some(&current_tree), None)?;
        let stats = diff.stats()?;
        Ok(CommitStatistics {
            files_changed: stats.files_changed(),
            additions: stats.insertions(),
            deletions: stats.deletions(),
        })
    }

    /// Returns submodule repositories for a given commit range.
    ///
    /// For one or two given commits in this repository, a list of changed
    /// submodules is calculated. If only one commit is given, then all
    /// submodule commits up to the referenced commit will be included. This is
    /// usually the case if a submodule is added to the repository.
    ///
    ///  For each submodule a [`SubmoduleRange`] object is created
    ///
    /// This can then be used to query the submodule's commits by using
    /// [`Repository::commits`].
    pub fn submodules_range(
        &self,
        old_commit: Option<&Commit<'_>>,
        new_commit: &Commit<'_>,
    ) -> Result<Vec<SubmoduleRange>> {
        let old_tree = old_commit.and_then(|commit| commit.tree().ok());
        let new_tree = new_commit.tree().ok();
        let diff = self
            .inner
            .diff_tree_to_tree(old_tree.as_ref(), new_tree.as_ref(), None)?;
        // iterate through all diffs and accumulate old/new commit ids
        let before_and_after_deltas = diff.deltas().filter_map(|delta| {
            let old_file_id = delta.old_file().id();
            let new_file_id = delta.new_file().id();
            let range = if old_file_id == new_file_id || new_file_id.is_zero() {
                // no changes or submodule removed
                None
            } else if old_file_id.is_zero() {
                // submodule added
                Some(new_file_id.to_string())
            } else {
                // submodule updated
                Some(format!("{old_file_id}..{new_file_id}"))
            };
            tracing::trace!("Release commit range for submodules: {range:?}");
            delta.new_file().path().and_then(Path::to_str).zip(range)
        });
        // iterate through all path diffs and find corresponding submodule if
        // possible
        let submodule_range = before_and_after_deltas.filter_map(|(path, range)| {
            // NOTE:
            // libgit2 recommends using `git_submodule_open`, whereas `git_repository_discover` is
            // used here. Since it seems to be working fine for now, we don't think we
            // should change this. Just leaving this message as a reminder.
            let repository = self
                .inner
                .find_submodule(path)
                .ok()
                .and_then(|submodule| Self::discover(submodule.path().into()).ok());
            repository.map(|repository| SubmoduleRange { repository, range })
        });
        Ok(submodule_range.collect())
    }

    /// Normalizes the glob pattern to match the git diff paths.
    ///
    /// It removes the leading `./` and adds `**` to the end if the pattern is a
    /// directory.
    fn normalize_pattern(pattern: Pattern) -> Pattern {
        // glob patterns and git's diff paths always use '/', whatever the host
        // OS, so this must not be `path::MAIN_SEPARATOR`
        let star_added = if pattern.as_str().ends_with('/') {
            Pattern::new(&format!("{pattern}**")).expect("failed to add '**' to the end of glob")
        } else {
            pattern
        };
        match star_added.as_str().strip_prefix("./") {
            Some(stripped) => {
                Pattern::new(stripped).expect("failed to remove leading ./ from glob")
            }
            None => star_added,
        }
    }

    /// Calculates whether the commit should be retained or not.
    ///
    /// This function is used to filter the commits based on the changed files,
    /// and include/exclude patterns.
    fn should_retain_commit(
        &self,
        commit: &Commit,
        include_patterns: Option<&Vec<Pattern>>,
        exclude_patterns: Option<&Vec<Pattern>>,
    ) -> bool {
        let changed_files = self.commit_changed_files(commit);
        match (include_patterns, exclude_patterns) {
            (Some(include_pattern), Some(exclude_pattern)) => {
                // check if the commit has any changed files that match any of the
                // include patterns and none of the exclude patterns.
                changed_files.iter().any(|path| {
                    include_pattern
                        .iter()
                        .any(|pattern| pattern.matches_path(path)) &&
                        !exclude_pattern
                            .iter()
                            .any(|pattern| pattern.matches_path(path))
                })
            }
            (Some(include_pattern), None) => {
                // check if the commit has any changed files that match the include
                // patterns.
                changed_files.iter().any(|path| {
                    include_pattern
                        .iter()
                        .any(|pattern| pattern.matches_path(path))
                })
            }
            (None, Some(exclude_pattern)) => {
                // don't exclude empty commits
                if changed_files.is_empty() {
                    return true;
                }
                // check if the commit has at least one changed file that does not
                // match all exclude patterns.
                changed_files.iter().any(|path| {
                    !exclude_pattern
                        .iter()
                        .any(|pattern| pattern.matches_path(path))
                })
            }
            (None, None) => true,
        }
    }

    /// Returns the changed files of the commit.
    ///
    /// It uses a cache to speed up checks to store the changed files of the
    /// commits under `./.git/git-cliff-core/changed_files_cache`. The speed-up
    /// was measured to be around 260x for large repositories.
    ///
    /// If the cache is not found, it calculates the changed files and adds them
    /// to the cache via [`Self::commit_changed_files_no_cache`].
    fn commit_changed_files(&self, commit: &Commit) -> Vec<PathBuf> {
        // Cache key is generated from the repository path and commit id
        let cache_key = format!("commit_id:{}", commit.id());

        // Check the cache first.
        {
            if let Ok(result) = cacache::read_sync(&self.changed_files_cache_path, &cache_key) &&
                let Ok((files, _)) =
                    bincode::decode_from_slice(&result, bincode::config::standard())
            {
                return files;
            }
        }

        // If the cache is not found, calculate the result and set it to the cache.
        let result = self.commit_changed_files_no_cache(commit);
        match bincode::encode_to_vec(
            self.commit_changed_files_no_cache(commit),
            bincode::config::standard(),
        ) {
            Ok(v) => {
                if let Err(e) = cacache::write_sync_with_algo(
                    cacache::Algorithm::Xxh3,
                    &self.changed_files_cache_path,
                    cache_key,
                    v,
                ) {
                    #[allow(clippy::unnecessary_debug_formatting)]
                    {
                        tracing::error!("Failed to set cache for repo {:?}: {e}", self.path);
                    }
                }
            }
            Err(e) => {
                #[allow(clippy::unnecessary_debug_formatting)]
                {
                    tracing::error!("Failed to serialize cache for repo {:?}: {e}", self.path);
                }
            }
        }

        result
    }

    /// Calculate the changed files of the commit.
    ///
    /// This function does not use the cache (directly calls git2).
    fn commit_changed_files_no_cache(&self, commit: &Commit) -> Vec<PathBuf> {
        let mut changed_files = Vec::new();
        if let Ok(prev_commit) = commit.parent(0) {
            // Compare the current commit with the previous commit to get the
            // changed files.
            // libgit2 does not provide a way to get the changed files directly, so
            // the full diff is calculated here.
            if let Ok(diff) = self.inner.diff_tree_to_tree(
                commit.tree().ok().as_ref(),
                prev_commit.tree().ok().as_ref(),
                None,
            ) {
                changed_files.extend(
                    diff.deltas()
                        .filter_map(|delta| delta.new_file().path().map(PathBuf::from)),
                );
            }
        } else {
            // If there is no parent, it is the first commit.
            // So get all the files in the tree.
            if let Ok(tree) = commit.tree() {
                tree.walk(TreeWalkMode::PreOrder, |dir, entry| {
                    if entry.kind().expect("failed to get entry kind") != git2::ObjectType::Blob {
                        return 0;
                    }
                    let name = entry.name().expect("failed to get entry name");
                    let entry_path = if dir == "," {
                        name.to_string()
                    } else {
                        format!("{dir}/{name}")
                    };
                    changed_files.push(entry_path.into());
                    0
                })
                .expect("failed to get the changed files of the first commit");
            }
        }
        changed_files
    }

    /// Returns the current tag.
    ///
    /// It is the same as running `git describe --tags`
    #[must_use]
    pub fn current_tag(&self) -> Option<Tag> {
        self.inner
            .describe(DescribeOptions::new().describe_tags())
            .ok()
            .and_then(|describe| {
                describe
                    .format(None)
                    .ok()
                    .map(|name| self.resolve_tag(&name))
            })
    }

    /// Returns the tag object of the given name.
    ///
    /// If given name doesn't exist, it still returns `Tag` with the given name.
    #[must_use]
    pub fn resolve_tag(&self, name: &str) -> Tag {
        match self
            .inner
            .resolve_reference_from_short_name(name)
            .and_then(|r| r.peel_to_tag())
        {
            Ok(tag) => Tag {
                name: tag.name().unwrap_or_default().to_owned(),
                message: tag
                    .message()
                    .unwrap_or_default()
                    .map(|msg| TAG_SIGNATURE_REGEX.replace(msg, "").trim().to_owned()),
            },
            _ => Tag {
                name: name.to_owned(),
                message: None,
            },
        }
    }

    /// Returns the commit object of the given ID.
    #[must_use]
    pub fn find_commit(&self, id: &str) -> Option<Commit<'_>> {
        if let Ok(oid) = Oid::from_str(id) &&
            let Ok(commit) = self.inner.find_commit(oid)
        {
            return Some(commit);
        }
        None
    }

    /// Decide whether to include tag.
    ///
    /// `head_commit` is the `latest` commit to generate changelog. It can be a
    /// branch head or a detached head. `tag_commit` is a tagged commit. If the
    /// commit is in the descendant graph of the `head_commit` or is the
    /// `head_commit` itself, Changelog should include the tag.
    fn should_include_tag(&self, head_commit: &Commit, tag_commit: &Commit) -> Result<bool> {
        Ok(self
            .inner
            .graph_descendant_of(head_commit.id(), tag_commit.id())? ||
            head_commit.id() == tag_commit.id())
    }

    /// Parses and returns a commit-tag map.
    ///
    /// It collects lightweight and annotated tags.
    pub fn tags(
        &self,
        pattern: &Option<Regex>,
        topo_order: bool,
        use_branch_tags: bool,
    ) -> Result<IndexMap<String, Tag>> {
        let mut tags: Vec<(Commit, Tag)> = Vec::new();
        let tag_names = self.inner.tag_names(None)?;
        let head_commit = self.inner.head()?.peel_to_commit()?;
        for name in tag_names
            .iter()
            .flatten()
            .flatten()
            .filter(|tag_name| pattern.as_ref().is_none_or(|pat| pat.is_match(tag_name)))
            .map(String::from)
        {
            let obj = self.inner.revparse_single(&name)?;
            if let Ok(commit) = obj.clone().into_commit() {
                if use_branch_tags && !self.should_include_tag(&head_commit, &commit)? {
                    continue;
                }

                tags.push((commit, Tag {
                    name,
                    message: None,
                }));
            } else if let Some(tag) = obj.as_tag() {
                // Use peel to resolve nested tags to the final commit
                if let Some(commit) = obj
                    .peel(git2::ObjectType::Commit)
                    .ok()
                    .and_then(|o| o.into_commit().ok())
                {
                    if use_branch_tags && !self.should_include_tag(&head_commit, &commit)? {
                        continue;
                    }
                    tags.push((commit, Tag {
                        name: tag.name().map(String::from).unwrap_or(name),
                        message: tag
                            .message()
                            .ok()
                            .flatten()
                            .map(|msg| TAG_SIGNATURE_REGEX.replace(msg, "").trim().to_owned()),
                    }));
                }
            }
        }
        if topo_order {
            self.sort_tags_topologically(&mut tags)?;
        } else {
            tags.sort_by_key(|a| a.0.time().seconds());
        }
        Ok(tags
            .into_iter()
            .map(|(a, b)| (a.id().to_string(), b))
            .collect())
    }

    /// Sorts tagged commits in topological order (ancestors before
    /// descendants), preserving the original `tags` order among topologically
    /// incomparable commits.
    fn sort_tags_topologically(&self, tags: &mut [(Commit<'_>, Tag)]) -> Result<()> {
        if tags.len() <= 1 {
            return Ok(());
        }

        // Assign each unique tagged commit a node index based on its first
        // appearance in `tags` (from `tag_names`), which serves as a
        // deterministic tie-breaker for topologically incomparable branches.
        let mut oid_to_node: HashMap<Oid, usize> = HashMap::new();
        let mut node_oids: Vec<Oid> = Vec::new();
        for (commit, _) in tags.iter() {
            let oid = commit.id();
            oid_to_node.entry(oid).or_insert_with(|| {
                let id = node_oids.len();
                node_oids.push(oid);
                id
            });
        }
        if node_oids.len() <= 1 {
            return Ok(());
        }

        // Walk all ancestors of every tagged commit with parents before
        // children so we can build the direct-ancestor DAG among tagged commits
        // in a single pass.
        let mut revwalk = self.inner.revwalk()?;
        revwalk.set_sorting(Sort::TOPOLOGICAL | Sort::REVERSE)?;
        for &oid in &node_oids {
            revwalk.push(oid)?;
        }

        let node_count = node_oids.len();
        let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); node_count];
        let mut in_degree: Vec<usize> = vec![0; node_count];
        let mut nearest_tagged: HashMap<Oid, Rc<[usize]>> = HashMap::new();
        let empty: Rc<[usize]> = Rc::from([]);

        for oid in revwalk.filter_map(StdResult::ok) {
            let Ok(commit) = self.inner.find_commit(oid) else {
                continue;
            };
            let parent_count = commit.parent_count();

            if let Some(&node) = oid_to_node.get(&oid) {
                let mut ancestors: Vec<usize> = Vec::new();
                for parent_id in commit.parent_ids() {
                    if let Some(parent_tags) = nearest_tagged.get(&parent_id) {
                        ancestors.extend_from_slice(parent_tags);
                    }
                }
                ancestors.sort_unstable();
                ancestors.dedup();
                for ancestor in ancestors {
                    dependents[ancestor].push(node);
                    in_degree[node] += 1;
                }
                nearest_tagged.insert(oid, Rc::from([node]));
            } else if parent_count == 0 {
                nearest_tagged.insert(oid, Rc::clone(&empty));
            } else if parent_count == 1 {
                let inherited = commit
                    .parent_ids()
                    .next()
                    .and_then(|parent_id| nearest_tagged.get(&parent_id))
                    .map_or_else(|| Rc::clone(&empty), Rc::clone);
                nearest_tagged.insert(oid, inherited);
            } else {
                let mut merged: Vec<usize> = Vec::new();
                for parent_id in commit.parent_ids() {
                    if let Some(parent_tags) = nearest_tagged.get(&parent_id) {
                        merged.extend_from_slice(parent_tags);
                    }
                }
                merged.sort_unstable();
                merged.dedup();
                let inherited = if merged.is_empty() {
                    Rc::clone(&empty)
                } else {
                    Rc::from(merged)
                };
                nearest_tagged.insert(oid, inherited);
            }
        }

        // Kahn's algorithm with a min-heap on original node index guarantees
        // every ancestor precedes all descendants while keeping incomparable
        // tags in their original `tag_names` order.
        let mut ready: BinaryHeap<Reverse<usize>> = in_degree
            .iter()
            .enumerate()
            .filter_map(|(node, &deg)| (deg == 0).then_some(Reverse(node)))
            .collect();
        let mut topo_rank: HashMap<Oid, usize> = HashMap::with_capacity(node_count);
        let mut next_rank = 0;
        while let Some(Reverse(node)) = ready.pop() {
            topo_rank.insert(node_oids[node], next_rank);
            next_rank += 1;
            for &dep in &dependents[node] {
                in_degree[dep] -= 1;
                if in_degree[dep] == 0 {
                    ready.push(Reverse(dep));
                }
            }
        }

        tags.sort_by_key(|(commit, _)| topo_rank.get(&commit.id()).copied().unwrap_or(usize::MAX));
        Ok(())
    }

    /// Maps each commit id to the id of the tag that "owns" it.
    ///
    /// A commit is owned by the earliest tag (in `tags` order, which must be
    /// oldest to newest) whose commit can reach it, i.e. the tag whose
    /// `previous_tag..tag` range contains it. This assigns commits to releases
    /// by graph reachability rather than by their position in the linearized
    /// log, which can interleave diverged-then-merged branches
    ///
    /// Only tags whose commit id is in `boundary_ids` (the commits actually in
    /// the walk) are considered. Commits not reachable from any such tag are
    /// absent from the map and should be treated as unreleased.
    ///
    /// # Returns
    ///
    /// A map from each owned commit id to the commit id of its owning tag.
    /// Commits that are not reachable from a considered tag are omitted.
    pub fn commit_tag_ownership(
        &self,
        tags: &IndexMap<String, Tag>,
        boundary_ids: &HashSet<Oid>,
    ) -> Result<HashMap<Oid, String>> {
        let mut ownership = HashMap::new();
        // Only tags that are part of the walked history can act as boundaries.
        let tag_ids: Vec<(Oid, &String)> = tags
            .keys()
            .filter_map(|id| Oid::from_str(id).ok().map(|oid| (oid, id)))
            .filter(|(oid, _)| boundary_ids.contains(oid))
            .collect();
        for (index, (tag_oid, tag_id)) in tag_ids.iter().enumerate() {
            let mut revwalk = self.inner.revwalk()?;
            revwalk.push(*tag_oid)?;
            // Hide all previous (older) tags so that this walk only yields the
            // commits belonging to this tag's release range.
            for (prev_oid, _) in &tag_ids[..index] {
                // Ignore errors from hiding unrelated histories.
                let _ = revwalk.hide(*prev_oid);
            }
            for oid in revwalk.filter_map(StdResult::ok) {
                if boundary_ids.contains(&oid) {
                    ownership.entry(oid).or_insert_with(|| (*tag_id).clone());
                    if ownership.len() == boundary_ids.len() {
                        return Ok(ownership);
                    }
                }
            }
        }
        Ok(ownership)
    }

    /// Returns the remote of the upstream repository.
    ///
    /// The strategy used here is the following:
    ///
    /// Find the branch that HEAD points to, and read the remote configured for
    /// that branch returns the remote and the name of the local branch.
    ///
    /// Note: HEAD must not be detached.
    pub fn upstream_remote(&self) -> Result<Remote> {
        for branch in self.inner.branches(Some(BranchType::Local))? {
            let branch = branch?.0;
            if branch.is_head() {
                let upstream = &self.inner.branch_upstream_remote(&format!(
                    "refs/heads/{}",
                    branch.name()?.ok_or_else(|| Error::RepoError(String::from(
                        "branch name is not valid"
                    )))?
                ))?;
                let upstream_name = upstream.as_str().map_err(|err| {
                    Error::RepoError(format!("name of the upstream remote is not valid: {err}"))
                })?;
                let origin = &self.inner.find_remote(upstream_name)?;
                let url = origin
                    .url()
                    .map_err(|err| {
                        Error::RepoError(format!("failed to get the remote URL: {err}"))
                    })?
                    .to_string();
                tracing::trace!("Upstream URL: {url}");
                return find_remote(&url);
            }
        }
        Err(Error::RepoError(String::from(
            "no remotes configured or HEAD is detached",
        )))
    }
}

fn find_remote(url: &str) -> Result<Remote> {
    url_path_segments(url).or_else(|err| {
        if url.contains('@') && url.contains(':') && url.contains('/') {
            ssh_path_segments(url)
        } else {
            Err(err)
        }
    })
}

/// Returns the Remote from parsing the HTTPS format URL.
///
/// This function expects the URL to be in the following format:
///
/// ```text
/// https://hostname/query/path.git
/// ```
fn url_path_segments(url: &str) -> Result<Remote> {
    let parsed_url = Url::parse(url.strip_suffix(".git").unwrap_or(url))?;
    let segments: Vec<&str> = parsed_url
        .path_segments()
        .ok_or_else(|| Error::RepoError(String::from("failed to get URL segments")))?
        .rev()
        .collect();
    let [repo, owner, ..] = &segments[..] else {
        return Err(Error::RepoError(String::from(
            "failed to get the owner and repo",
        )));
    };
    Ok(Remote {
        owner: (*owner).to_string(),
        repo: (*repo).to_string(),
        token: None,
        is_custom: false,
        api_url: None,
        http_timeout: std::time::Duration::from_secs(30),
        native_tls: None,
    })
}

/// Returns the Remote from parsing the SSH format URL.
///
/// This function expects the URL to be in the following format:
///
/// > git@hostname:owner/repo.git
fn ssh_path_segments(url: &str) -> Result<Remote> {
    let [_, owner_repo, ..] = url
        .strip_suffix(".git")
        .unwrap_or(url)
        .split(':')
        .collect::<Vec<_>>()[..]
    else {
        return Err(Error::RepoError(String::from(
            "failed to get the owner and repo from ssh remote (:)",
        )));
    };
    let [owner, repo] = owner_repo.split('/').collect::<Vec<_>>()[..] else {
        return Err(Error::RepoError(String::from(
            "failed to get the owner and repo from ssh remote (/)",
        )));
    };
    Ok(Remote {
        owner: owner.to_string(),
        repo: repo.to_string(),
        token: None,
        is_custom: false,
        api_url: None,
        http_timeout: std::time::Duration::from_secs(30),
        native_tls: None,
    })
}

#[cfg(test)]
mod test {
    use std::process::Command;
    use std::{env, fs, io, str};

    use temp_dir::TempDir;

    use super::*;
    use crate::commit::Commit as AppCommit;

    fn get_last_commit_hash() -> Result<String> {
        Ok(str::from_utf8(
            Command::new("git")
                .args(["log", "--pretty=format:'%H'", "-n", "1"])
                .output()?
                .stdout
                .as_ref(),
        )?
        .trim_matches('\'')
        .to_string())
    }

    fn get_root_commit_hash() -> Result<String> {
        Ok(str::from_utf8(
            Command::new("git")
                .args(["rev-list", "--max-parents=0", "HEAD"])
                .output()?
                .stdout
                .as_ref(),
        )?
        .trim_ascii_end()
        .to_string())
    }

    fn get_last_tag() -> Result<String> {
        Ok(str::from_utf8(
            Command::new("git")
                .args(["describe", "--abbrev=0"])
                .output()?
                .stdout
                .as_ref(),
        )?
        .trim()
        .to_string())
    }

    fn get_repository() -> Result<Repository> {
        Repository::discover(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .expect("parent directory not found")
                .to_path_buf(),
        )
    }

    #[test]
    fn http_url_repo_owner() -> Result<()> {
        let url = "https://hostname.com/bob/magic.git";
        let remote = find_remote(url)?;
        assert_eq!(remote.owner, "bob", "match owner");
        assert_eq!(remote.repo, "magic", "match repo");
        Ok(())
    }

    #[test]
    fn ssh_url_repo_owner() -> Result<()> {
        let url = "git@hostname.com:bob/magic.git";
        let remote = find_remote(url)?;
        assert_eq!(remote.owner, "bob", "match owner");
        assert_eq!(remote.repo, "magic", "match repo");
        Ok(())
    }

    #[test]
    fn get_latest_commit() -> Result<()> {
        let repository = get_repository()?;
        let commits = repository.commits(None, None, None, false)?;
        let last_commit = AppCommit::from(&commits.first().expect("no commits found").clone());
        assert_eq!(get_last_commit_hash()?, last_commit.id);
        Ok(())
    }

    #[test]
    fn short_id_matches_git_rev_parse_short() -> Result<()> {
        let repository = get_repository()?;
        let commits = repository.commits(None, None, None, false)?;
        let git_commit = commits.first().expect("no commits found");
        let mut commit = AppCommit::from(git_commit);
        commit.set_short_id(git_commit)?;
        let expected = Command::new("git")
            .args(["rev-parse", "--short", &commit.id])
            .output()?
            .stdout;
        assert_eq!(str::from_utf8(&expected)?.trim_ascii_end(), commit.short_id);
        Ok(())
    }

    #[test]
    fn commit_search() -> Result<()> {
        let repository = get_repository()?;
        assert!(
            repository
                .find_commit("e936ed571533ea6c41a1dd2b1a29d085c8dbada5")
                .is_some()
        );
        Ok(())
    }

    #[test]
    fn get_latest_tag() -> Result<()> {
        let repository = get_repository()?;
        let tags = repository.tags(&None, false, false)?;
        let latest = tags.last().expect("no tags found").1.name.clone();
        assert_eq!(get_last_tag()?, latest);

        let current = repository.current_tag().expect("a current tag").name;
        assert!(current.contains(&latest));
        Ok(())
    }

    #[test]
    fn git_tags() -> Result<()> {
        let repository = get_repository()?;
        let tags = repository.tags(&None, true, false)?;
        assert_eq!(
            tags.get("2b8b4d3535f29231e05c3572e919634b9af907b6")
                .expect("the commit hash does not exist in the repository (tag v0.1.0)")
                .name,
            "v0.1.0"
        );
        assert_eq!(
            tags.get("4ddef08debfff48117586296e49d5caa0800d1b5")
                .expect("the commit hash does not exist in the repository (tag v0.1.0-beta.4)")
                .name,
            "v0.1.0-beta.4"
        );
        let tags = repository.tags(
            &Some(Regex::new("^v[0-9]+\\.[0-9]+\\.[0-9]$").expect("the regex is not valid")),
            true,
            false,
        )?;
        assert_eq!(
            tags.get("2b8b4d3535f29231e05c3572e919634b9af907b6")
                .expect("the commit hash does not exist in the repository (tag v0.1.0)")
                .name,
            "v0.1.0"
        );
        assert!(!tags.contains_key("4ddef08debfff48117586296e49d5caa0800d1b5"));
        Ok(())
    }

    #[test]
    fn git_nested_tags() -> Result<()> {
        let (repo, temp_dir) = create_temp_repo();
        let path = temp_dir.path();

        let commit = create_commit_with_files(&repo, vec![("initial.txt", "initial content")]);

        Command::new("git")
            .args(["tag", "-a", "v1.0.0-staging", "--no-sign", "-m", "s"])
            .current_dir(path)
            .output()?;

        // nested tag: v1.0.0-stable -> v1.0.0-staging -> commit
        Command::new("git")
            .args([
                "tag",
                "-a",
                "v1.0.0-stable",
                "--no-sign",
                "-m",
                "s",
                "v1.0.0-staging",
            ])
            .current_dir(path)
            .output()?;

        let tags = repo.tags(&Some(Regex::new("v1.0.0-stable")?), false, false)?;
        assert_eq!(
            tags.get(&commit.id().to_string())
                .expect("nested tag should resolve to commit")
                .name,
            "v1.0.0-stable"
        );
        Ok(())
    }

    #[test]
    fn git_upstream_remote() -> Result<()> {
        let repository = get_repository()?;
        let remote = repository.upstream_remote()?;
        assert_eq!(
            Remote {
                owner: remote.owner.clone(),
                repo: String::from("git-cliff"),
                token: None,
                is_custom: false,
                api_url: remote.api_url.clone(),
                http_timeout: std::time::Duration::from_secs(30),
                native_tls: None,
            },
            remote
        );
        Ok(())
    }

    #[test]
    fn resolves_existing_tag_with_name_and_message() -> Result<()> {
        let repository = get_repository()?;
        let tag = repository.resolve_tag("v0.2.3");
        assert_eq!(tag.name, "v0.2.3");
        assert_eq!(
            tag.message,
            Some(
                "Release v0.2.3\n\nBug Fixes\n- Fetch the dependencies before copying the file to \
                 embed (9e29c95)"
                    .to_string()
            )
        );

        Ok(())
    }

    #[test]
    fn resolves_tag_when_no_tags_exist() -> Result<()> {
        let repository = get_repository()?;
        let tag = repository.resolve_tag("nonexistent-tag");
        assert_eq!(tag.name, "nonexistent-tag");
        assert_eq!(tag.message, None);
        Ok(())
    }

    #[test]
    fn includes_root_commit() -> Result<()> {
        let repository = get_repository()?;
        // a close descendant of the root commit
        let range = Some("eea3914c7ab07472841aa85c36d11bdb2589a234");
        let commits = repository.commits(range, None, None, false)?;
        let root_commit = AppCommit::from(&commits.last().expect("no commits found").clone());
        assert_eq!(get_root_commit_hash()?, root_commit.id);
        Ok(())
    }

    fn create_temp_repo() -> (Repository, TempDir) {
        let temp_dir = TempDir::with_prefix("git-cliff-").expect("failed to create temp dir");

        let output = Command::new("git")
            .args(["init"])
            .current_dir(temp_dir.path())
            .output()
            .expect("failed to execute git init");
        assert!(output.status.success(), "git init failed {output:?}");

        let repo =
            Repository::discover(temp_dir.path().to_path_buf()).expect("failed to init repo");
        let output = Command::new("git")
            .args(["config", "user.email", "test@gmail.com"])
            .current_dir(temp_dir.path())
            .output()
            .expect("failed to execute git config user.email");
        assert!(
            output.status.success(),
            "git config user.email failed {output:?}",
        );

        let output = Command::new("git")
            .args(["config", "user.name", "test"])
            .current_dir(temp_dir.path())
            .output()
            .expect("failed to execute git config user.name");
        assert!(
            output.status.success(),
            "git config user.name failed {output:?}",
        );

        (repo, temp_dir)
    }

    #[test]
    fn repository_path_not_found() {
        let path = PathBuf::from("/this/path/should/not/exist/123456789");
        let result = Repository::discover(path.clone());
        assert!(result.is_err());
        match result {
            Err(Error::IoError(err)) => {
                assert_eq!(err.kind(), io::ErrorKind::NotFound);
                assert!(err.to_string().contains("repository path not found"));
            }
            _ => panic!("expected IoError(NotFound)"),
        }
    }

    #[test]
    fn discover_jujutsu_repo() {
        let (repo, _temp_dir) = create_temp_repo();
        // working copy is the directory that contains the .git directory:
        let working_copy = repo.path;

        // Make the Git repository bare and set HEAD
        std::process::Command::new("git")
            .args(["config", "core.bare", "true"])
            .current_dir(&working_copy)
            .status()
            .expect("failed to make git repo non-bare");
        // Move the Git repo into jj
        let store = working_copy.join(".jj").join("repo").join("store");
        fs::create_dir_all(&store).expect("failed to create dir");
        fs::rename(working_copy.join(".git"), store.join("git")).expect("failed to move git repo");

        // Open repo from working copy, that contains the .jj directory
        let repo = Repository::discover(working_copy).expect("failed to init repo");

        // macOS canonical path for temp directories is in /private
        // libgit2 forces the path to be canonical regardless of what we pass in
        if repo.inner.path().starts_with("/private") {
            assert_eq!(
                repo.inner.path().strip_prefix("/private"),
                store.join("git").strip_prefix("/"),
                "open git repo in .jj/repo/store/"
            );
        } else {
            assert_eq!(
                repo.inner.path(),
                store.join("git"),
                "open git repo in .jj/repo/store/"
            );
        }
    }

    #[test]
    fn propagate_error_if_no_repo_found() {
        let temp_dir = TempDir::with_prefix("git-cliff-").expect("failed to create temp dir");

        let path = temp_dir.path().to_path_buf();

        let result = Repository::discover(path.clone());

        assert!(result.is_err());
        if let Err(error) = result {
            assert!(
                error.to_string().contains(
                    format!("could not find repository at '{}'", path.display()).as_str()
                )
            );
        }
    }

    #[test]
    fn repository_path_does_not_exist() {
        let path = PathBuf::from("/this/path/should/not/exist/123456789");
        let result = Repository::init(path.clone());
        assert!(result.is_err());
        match result {
            Err(Error::IoError(err)) => {
                assert_eq!(err.kind(), io::ErrorKind::NotFound);
                assert!(err.to_string().contains("repository path not found"));
            }
            _ => panic!("expected IoError(NotFound)"),
        }
    }

    #[test]
    fn open_jujutsu_repo() {
        let (repo, _temp_dir) = create_temp_repo();
        // working copy is the directory that contains the .git directory:
        let working_copy = repo.path;

        // Make the Git repository bare and set HEAD
        Command::new("git")
            .args(["config", "core.bare", "true"])
            .current_dir(&working_copy)
            .status()
            .expect("failed to make git repo non-bare");

        // Move the Git repo into jj
        let store = working_copy.join(".jj").join("repo").join("store");
        fs::create_dir_all(&store).expect("failed to create dir");
        fs::rename(working_copy.join(".git"), store.join("git")).expect("failed to move git repo");

        // Open repo from working copy, that contains the .jj directory
        let repo = Repository::init(working_copy).expect("failed to init repo");

        // macOS canonical path for temp directories is in /private
        // libgit2 forces the path to be canonical regardless of what we pass in
        if repo.inner.path().starts_with("/private") {
            assert_eq!(
                repo.inner.path().strip_prefix("/private"),
                store.join("git").strip_prefix("/"),
                "open git repo in .jj/repo/store/"
            );
        } else {
            assert_eq!(
                repo.inner.path(),
                store.join("git"),
                "open git repo in .jj/repo/store/"
            );
        }
    }

    #[test]
    fn propagate_error_if_no_repo_exist() {
        let temp_dir = TempDir::with_prefix("git-cliff-").expect("failed to create temp dir");

        let path = temp_dir.path().to_path_buf();

        let result = Repository::init(path.clone());

        assert!(result.is_err());
        if let Err(error) = result {
            assert!(
                error.to_string().contains(
                    format!("could not find repository at '{}'", path.display()).as_str()
                )
            );
        }
    }

    fn create_commit_with_files<'a>(
        repo: &'a Repository,
        files: Vec<(&'a str, &'a str)>,
    ) -> Commit<'a> {
        for (path, content) in files {
            if let Some(parent) = repo.path.join(path).parent() {
                std::fs::create_dir_all(parent).expect("failed to create dir");
            }
            std::fs::write(repo.path.join(path), content).expect("failed to write file");
        }

        let output = Command::new("git")
            .args(["add", "."])
            .current_dir(&repo.path)
            .output()
            .expect("failed to execute git add");
        assert!(output.status.success(), "git add failed {output:?}");

        let output = Command::new("git")
            .args(["commit", "--no-gpg-sign", "-m", "test commit"])
            .current_dir(&repo.path)
            .output()
            .expect("failed to execute git commit");
        assert!(output.status.success(), "git commit failed {output:?}");

        repo.inner
            .head()
            .and_then(|head| head.peel_to_commit())
            .expect("failed to get the last commit")
    }

    fn create_empty_commit(repo: &Repository) -> Commit<'_> {
        let output = Command::new("git")
            .args([
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "--message",
                "empty commit",
            ])
            .current_dir(&repo.path)
            .output()
            .expect("failed to execute git commit");
        assert!(output.status.success(), "git commit failed {output:?}");

        repo.inner
            .head()
            .and_then(|head| head.peel_to_commit())
            .expect("failed to get the last commit")
    }

    #[test]
    fn filter_git_blame_ignore_revs_removes_only_listed_commits() {
        let (repo, _temp_dir) = create_temp_repo();

        let normal_commit_1 = create_commit_with_files(&repo, vec![("file1.txt", "content1")]);
        let ignored_commit = create_commit_with_files(&repo, vec![("file2.txt", "content2")]);
        let normal_commit_2 = create_commit_with_files(&repo, vec![("file3.txt", "content3")]);

        // The ignore file lists the ignored commit but not the commit that
        // creates/updates the file itself, so the latter must be kept.
        let ignore_file_contents = format!("# comment\n{}\n", ignored_commit.id());
        let ignore_file_commit = create_commit_with_files(&repo, vec![(
            ".git-blame-ignore-revs",
            ignore_file_contents.as_str(),
        )]);

        let mut commits = repo
            .commits(None, None, None, false)
            .expect("failed to get commits");
        assert_eq!(commits.len(), 4, "sanity check before filtering");

        repo.filter_git_blame_ignore_revs(&mut commits);

        let remaining_ids: Vec<_> = commits.iter().map(git2::Commit::id).collect();
        assert!(remaining_ids.contains(&normal_commit_1.id()));
        assert!(remaining_ids.contains(&normal_commit_2.id()));
        assert!(
            !remaining_ids.contains(&ignored_commit.id()),
            "commit listed in .git-blame-ignore-revs should be filtered out"
        );
        assert!(
            remaining_ids.contains(&ignore_file_commit.id()),
            "unlisted commit that only touches .git-blame-ignore-revs should be kept"
        );
        assert_eq!(commits.len(), 3);
    }

    #[test]
    fn filter_git_blame_ignore_revs_matches_abbreviated_hashes() {
        let (repo, _temp_dir) = create_temp_repo();

        let ignored_commit = create_commit_with_files(&repo, vec![("file1.txt", "content1")]);
        create_commit_with_files(&repo, vec![("file2.txt", "content2")]);

        let abbreviated = ignored_commit.id().to_string()[..7].to_string();
        let ignore_file_contents = format!("# comment\n{abbreviated}\n");
        create_commit_with_files(&repo, vec![(
            ".git-blame-ignore-revs",
            ignore_file_contents.as_str(),
        )]);

        let mut commits = repo
            .commits(None, None, None, false)
            .expect("failed to get commits");
        assert_eq!(commits.len(), 3, "sanity check before filtering");

        repo.filter_git_blame_ignore_revs(&mut commits);

        let remaining_ids: Vec<_> = commits.iter().map(git2::Commit::id).collect();
        assert!(
            !remaining_ids.contains(&ignored_commit.id()),
            "commit with an abbreviated hash listed in .git-blame-ignore-revs should be filtered \
             out"
        );
        assert_eq!(commits.len(), 2);
    }

    #[test]
    fn filter_git_blame_ignore_revs_is_a_no_op_without_the_file() {
        let (repo, _temp_dir) = create_temp_repo();
        create_commit_with_files(&repo, vec![("file1.txt", "content1")]);

        let mut commits = repo
            .commits(None, None, None, false)
            .expect("failed to get commits");
        let before = commits.len();

        repo.filter_git_blame_ignore_revs(&mut commits);

        assert_eq!(
            commits.len(),
            before,
            "no .git-blame-ignore-revs file present"
        );
    }

    #[test]
    fn test_normalize_pattern() {
        let normalize = |input: &str| {
            Repository::normalize_pattern(Pattern::new(input).expect("valid pattern"))
                .as_str()
                .to_string()
        };

        assert_eq!(normalize("dir/"), "dir/**");
        assert_eq!(normalize("./dir/"), "dir/**");
        assert_eq!(normalize("./file.txt"), "file.txt");
        assert_eq!(normalize("dir/file.txt"), "dir/file.txt");
    }

    #[test]
    fn test_should_retain_commit() {
        let (repo, _temp_dir) = create_temp_repo();

        let new_pattern = |input: &str| {
            Repository::normalize_pattern(Pattern::new(input).expect("valid pattern"))
        };

        let first_commit = create_commit_with_files(&repo, vec![
            ("initial.txt", "initial content"),
            ("dir/initial.txt", "initial content"),
        ]);

        {
            let retain = repo.should_retain_commit(
                &first_commit,
                Some(vec![new_pattern("dir/")]).as_ref(),
                None,
            );
            assert!(retain, "include: dir/");
        }

        let commit = create_commit_with_files(&repo, vec![
            ("file1.txt", "content1"),
            ("file2.txt", "content2"),
            ("dir/file3.txt", "content3"),
            ("dir/subdir/file4.txt", "content4"),
        ]);

        {
            let retain = repo.should_retain_commit(&commit, None, None);
            assert!(retain, "no include/exclude patterns");
        }

        {
            let retain =
                repo.should_retain_commit(&commit, Some(vec![new_pattern("./")]).as_ref(), None);
            assert!(retain, "include: ./");
        }

        {
            let retain =
                repo.should_retain_commit(&commit, Some(vec![new_pattern("**")]).as_ref(), None);
            assert!(retain, "include: **");
        }

        {
            let retain =
                repo.should_retain_commit(&commit, Some(vec![new_pattern("*")]).as_ref(), None);
            assert!(retain, "include: *");
        }

        {
            let retain =
                repo.should_retain_commit(&commit, Some(vec![new_pattern("dir/")]).as_ref(), None);
            assert!(retain, "include: dir/");
        }

        {
            let retain =
                repo.should_retain_commit(&commit, Some(vec![new_pattern("dir/*")]).as_ref(), None);
            assert!(retain, "include: dir/*");
        }

        {
            let retain = repo.should_retain_commit(
                &commit,
                Some(vec![new_pattern("file1.txt")]).as_ref(),
                None,
            );
            assert!(retain, "include: file1.txt");
        }

        {
            let retain = repo.should_retain_commit(
                &commit,
                None,
                Some(vec![new_pattern("file1.txt")]).as_ref(),
            );
            assert!(retain, "exclude: file1.txt");
        }

        {
            let retain = repo.should_retain_commit(
                &commit,
                Some(vec![new_pattern("file1.txt")]).as_ref(),
                Some(vec![new_pattern("file2.txt")]).as_ref(),
            );
            assert!(retain, "include: file1.txt, exclude: file2.txt");
        }

        {
            let retain = repo.should_retain_commit(
                &commit,
                None,
                Some(vec![new_pattern("**/*.txt")]).as_ref(),
            );
            assert!(!retain, "exclude: **/*.txt");
        }

        let empty_commit = create_empty_commit(&repo);

        {
            let retain = repo.should_retain_commit(&empty_commit, None, None);
            assert!(retain, "empty commit, no include/exclude patterns");
        }

        {
            let retain = repo.should_retain_commit(
                &empty_commit,
                None,
                Some(vec![new_pattern("**/*.txt")]).as_ref(),
            );
            assert!(retain, "empty commit, exclude: **/*.txt");
        }

        {
            let retain = repo.should_retain_commit(
                &empty_commit,
                Some(vec![new_pattern("**")]).as_ref(),
                None,
            );
            assert!(!retain, "empty commit, include: **");
        }
    }

    fn run_git(dir: &Path, args: &[&str], envs: &[(&str, &str)]) {
        let mut cmd = Command::new("git");
        cmd.args(args).current_dir(dir);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let output = cmd.output().expect("failed to execute git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn topo_order_tags_linear_history() -> Result<()> {
        let (repo, temp_dir) = create_temp_repo();
        let path = temp_dir.path();
        let date = [
            ("GIT_AUTHOR_DATE", "1700000000 +0000"),
            ("GIT_COMMITTER_DATE", "1700000000 +0000"),
        ];

        run_git(
            path,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "feat: first",
            ],
            &date,
        );
        run_git(path, &["tag", "v0.1.0"], &[]);

        run_git(
            path,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "fix: second",
            ],
            &date,
        );
        run_git(path, &["tag", "v0.9.0"], &[]);

        run_git(
            path,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "docs: third",
            ],
            &date,
        );
        run_git(path, &["tag", "v0.10.0"], &[]);

        let tags = repo.tags(&None, true, false)?;
        let names: Vec<&str> = tags.values().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["v0.1.0", "v0.9.0", "v0.10.0"]);
        Ok(())
    }

    #[test]
    fn topo_order_tags_ignores_names_and_skewed_timestamps() -> Result<()> {
        let (repo, temp_dir) = create_temp_repo();
        let path = temp_dir.path();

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
                ("GIT_AUTHOR_DATE", "1700003000 +0000"),
                ("GIT_COMMITTER_DATE", "1700003000 +0000"),
            ],
        );
        run_git(path, &["tag", "z-first"], &[]);

        run_git(
            path,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "feat: second",
            ],
            &[
                ("GIT_AUTHOR_DATE", "1700002000 +0000"),
                ("GIT_COMMITTER_DATE", "1700002000 +0000"),
            ],
        );
        run_git(path, &["tag", "m-second"], &[]);

        run_git(
            path,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "feat: third",
            ],
            &[
                ("GIT_AUTHOR_DATE", "1700001000 +0000"),
                ("GIT_COMMITTER_DATE", "1700001000 +0000"),
            ],
        );
        run_git(path, &["tag", "a-third"], &[]);

        let topo_tags = repo.tags(&None, true, false)?;
        let topo_names: Vec<&str> = topo_tags.values().map(|t| t.name.as_str()).collect();
        assert_eq!(topo_names, vec!["z-first", "m-second", "a-third"]);

        let date_tags = repo.tags(&None, false, false)?;
        let date_names: Vec<&str> = date_tags.values().map(|t| t.name.as_str()).collect();
        assert_eq!(date_names, vec!["a-third", "m-second", "z-first"]);
        Ok(())
    }

    #[test]
    fn topo_order_tags_diverged_branches_preserves_sibling_order() -> Result<()> {
        let (repo, temp_dir) = create_temp_repo();
        let path = temp_dir.path();

        run_git(
            path,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "feat: add feature 1",
            ],
            &[
                ("GIT_AUTHOR_DATE", "1700000001 +0000"),
                ("GIT_COMMITTER_DATE", "1700000001 +0000"),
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
                "feat: add feature 2",
            ],
            &[
                ("GIT_AUTHOR_DATE", "1700000002 +0000"),
                ("GIT_COMMITTER_DATE", "1700000002 +0000"),
            ],
        );
        run_git(path, &["tag", "v0.2.0"], &[]);

        run_git(path, &["checkout", "v0.1.0"], &[]);
        run_git(
            path,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "fix: fix feature 1",
            ],
            &[
                ("GIT_AUTHOR_DATE", "1700000003 +0000"),
                ("GIT_COMMITTER_DATE", "1700000003 +0000"),
            ],
        );
        run_git(path, &["tag", "v0.1.1"], &[]);

        let topo_tags = repo.tags(&None, true, false)?;
        let topo_names: Vec<&str> = topo_tags.values().map(|t| t.name.as_str()).collect();
        assert_eq!(topo_names, vec!["v0.1.0", "v0.1.1", "v0.2.0"]);

        let date_tags = repo.tags(&None, false, false)?;
        let date_names: Vec<&str> = date_tags.values().map(|t| t.name.as_str()).collect();
        assert_eq!(date_names, vec!["v0.1.0", "v0.2.0", "v0.1.1"]);
        Ok(())
    }

    #[test]
    fn topo_order_tags_merge_diamond_and_untagged_commits() -> Result<()> {
        let (repo, temp_dir) = create_temp_repo();
        let path = temp_dir.path();
        let date = [
            ("GIT_AUTHOR_DATE", "1700000000 +0000"),
            ("GIT_COMMITTER_DATE", "1700000000 +0000"),
        ];

        run_git(
            path,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "feat: base",
            ],
            &date,
        );
        run_git(path, &["tag", "v0.1.0"], &[]);

        run_git(path, &["checkout", "-b", "side"], &[]);
        run_git(
            path,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "feat: side",
            ],
            &date,
        );
        run_git(path, &["tag", "v0.2.0"], &[]);

        run_git(path, &["checkout", "-"], &[]);
        run_git(
            path,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "chore: untagged",
            ],
            &date,
        );
        run_git(
            path,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "feat: main 0.9",
            ],
            &date,
        );
        run_git(path, &["tag", "v0.9.0"], &[]);

        run_git(
            path,
            &[
                "merge",
                "--no-ff",
                "--no-gpg-sign",
                "side",
                "-m",
                "Merge side",
            ],
            &date,
        );
        run_git(
            path,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "feat: 0.10",
            ],
            &date,
        );
        run_git(path, &["tag", "v0.10.0"], &[]);

        let tags = repo.tags(&None, true, false)?;
        let names: Vec<&str> = tags.values().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["v0.1.0", "v0.2.0", "v0.9.0", "v0.10.0"]);
        Ok(())
    }

    #[test]
    fn topo_order_tags_annotated_and_orphan_branches() -> Result<()> {
        let (repo, temp_dir) = create_temp_repo();
        let path = temp_dir.path();
        let date = [
            ("GIT_AUTHOR_DATE", "1700000000 +0000"),
            ("GIT_COMMITTER_DATE", "1700000000 +0000"),
        ];

        run_git(
            path,
            &["commit", "--allow-empty", "--no-gpg-sign", "-m", "feat: a1"],
            &date,
        );
        run_git(
            path,
            &["tag", "-a", "v0.9.0", "--no-sign", "-m", "release 0.9.0"],
            &date,
        );

        run_git(
            path,
            &["commit", "--allow-empty", "--no-gpg-sign", "-m", "feat: a2"],
            &date,
        );
        run_git(
            path,
            &["tag", "-a", "v0.10.0", "--no-sign", "-m", "release 0.10.0"],
            &date,
        );

        run_git(path, &["checkout", "--orphan", "other-root"], &[]);
        run_git(
            path,
            &["commit", "--allow-empty", "--no-gpg-sign", "-m", "feat: b1"],
            &date,
        );
        run_git(path, &["tag", "b-2"], &[]);

        run_git(
            path,
            &["commit", "--allow-empty", "--no-gpg-sign", "-m", "feat: b2"],
            &date,
        );
        run_git(path, &["tag", "b-1"], &[]);

        let tags = repo.tags(&None, true, false)?;
        let names: Vec<&str> = tags.values().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["b-2", "b-1", "v0.9.0", "v0.10.0"]);
        Ok(())
    }
}
