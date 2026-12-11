//! Run git as shell shell and parse its stdout.

mod cmd;
#[cfg(feature = "test_fixture")]
pub mod test_fixture;

use std::{
    collections::HashSet,
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    process::{Command, Stdio},
};

use anyhow::{Context, anyhow};
use camino::{Utf8Path, Utf8PathBuf};
use tracing::{Span, debug, instrument, trace, warn};

/// Summary of a git commit returned by [`Repo::commits_at_paths`].
#[derive(Debug, Clone)]
pub struct CommitSummary {
    pub hash: String,
    pub message: String,
    /// All paths touched by the commit (added, modified, or deleted).
    pub files: HashSet<Utf8PathBuf>,
    /// Paths touched by the commit that still exist in the commit's tree (status != `D`).
    pub non_deleted_files: HashSet<Utf8PathBuf>,
}

/// Repository
#[derive(Debug)]
pub struct Repo {
    /// Directory where you want to run git operations
    directory: Utf8PathBuf,
    /// Branch name before running any git operation
    original_branch: String,
    /// Remote name before running any git operation
    original_remote: String,
}

impl Repo {
    /// Returns an error if the directory doesn't contain any commit
    #[instrument(skip_all)]
    pub fn new(directory: impl AsRef<Utf8Path>) -> anyhow::Result<Self> {
        debug!("initializing directory {:?}", directory.as_ref());

        let (current_remote, current_branch) = Self::get_current_remote_and_branch(&directory)
            .context("cannot determine current branch")?;

        Ok(Self {
            directory: directory.as_ref().to_path_buf(),
            original_branch: current_branch,
            original_remote: current_remote,
        })
    }

    pub fn directory(&self) -> &Utf8Path {
        &self.directory
    }

    fn get_current_remote_and_branch(
        directory: impl AsRef<Utf8Path>,
    ) -> anyhow::Result<(String, String)> {
        match git_in_dir(
            directory.as_ref(),
            &[
                "rev-parse",
                "--abbrev-ref",
                "--symbolic-full-name",
                "@{upstream}",
            ],
        ) {
            Ok(output) => output
                .split_once('/')
                .map(|(remote, branch)| (remote.to_string(), branch.to_string()))
                .context("cannot determine current remote and branch"),

            Err(e) => {
                let err = e.to_string();
                if err.contains("fatal: no upstream configured for branch") {
                    let branch = get_current_branch(directory)?;
                    warn!("no upstream configured for branch {branch}");
                    Ok(("origin".to_string(), branch))
                } else if err.contains("fatal: ambiguous argument 'HEAD': unknown revision or path not in the working tree.") {
                    Err(anyhow!("git repository does not contain any commit."))
                } else {
                    Err(e)
                }
            }
        }
    }

    /// Check if there are uncommitted changes.
    pub fn is_clean(&self) -> anyhow::Result<()> {
        let changes = self.changes_except_typechanges()?;
        anyhow::ensure!(
            changes.is_empty(),
            "the working directory of this project has uncommitted changes. If these files are both committed and in .gitignore, either delete them or remove them from .gitignore.\n\
             If the list includes submodules, run `git ls-files -ci --exclude-standard` in the submodule to check if files in the submodule are both committed and in .gitignore.\n\
             Otherwise, please commit or stash these changes:\n{changes:?}"
        );
        Ok(())
    }

    pub fn checkout_new_branch(&self, branch: &str) -> anyhow::Result<()> {
        self.git(&["checkout", "-b", branch])?;
        Ok(())
    }

    pub fn delete_branch_in_remote(&self, branch: &str) -> anyhow::Result<()> {
        self.push(&format!(":refs/heads/{branch}"))
            .with_context(|| format!("can't delete temporary branch {branch}"))
    }

    pub fn add_all_and_commit(&self, message: &str) -> anyhow::Result<()> {
        self.git(&["add", "."])?;
        self.git(&["commit", "-m", message])?;
        Ok(())
    }

    pub fn disable_gpg_signing(&self) -> anyhow::Result<()> {
        self.git(&["config", "commit.gpgsign", "false"])
            .context("failed to disable commit gpg signing")?;
        self.git(&["config", "tag.gpgsign", "false"])
            .context("failed to disable tag gpg signing")?;
        Ok(())
    }

    /// Get the list of changed files.
    /// `filter` is applied for each line of `git status --porcelain`.
    /// Only changes for which `filter` returns true are returned.
    pub fn changes(&self, filter: impl FnMut(&&str) -> bool) -> anyhow::Result<Vec<String>> {
        let output = self.git(&["status", "--porcelain"])?;
        let changed_files = changed_files(&output, filter);
        Ok(changed_files)
    }

    /// Get files changed in the current commit
    pub fn files_of_current_commit(&self) -> anyhow::Result<HashSet<Utf8PathBuf>> {
        let output = self.git(&["show", "--oneline", "--name-only", "--pretty=format:"])?;
        let changed_files = output
            .lines()
            .map(|l| l.trim())
            .map(Utf8PathBuf::from)
            .collect();
        Ok(changed_files)
    }

    /// Return `(status, paths)` entries from `git diff --name-status <from> <to>`.
    pub fn diff_name_status(
        &self,
        from: &str,
        to: &str,
    ) -> anyhow::Result<Vec<(String, Vec<Utf8PathBuf>)>> {
        let output = self.git(&[
            "-c",
            "core.quotepath=false",
            "diff",
            "--name-status",
            from,
            to,
        ])?;
        let mut entries = Vec::new();
        for line in output.lines() {
            if line.is_empty() {
                continue;
            }
            let mut fields = line.split('\t');
            let Some(status) = fields.next() else {
                continue;
            };
            let paths: Vec<Utf8PathBuf> = fields.map(Utf8PathBuf::from).collect();
            if !paths.is_empty() {
                entries.push((status.to_string(), paths));
            }
        }
        Ok(entries)
    }

    pub fn changes_except_typechanges(&self) -> anyhow::Result<Vec<String>> {
        self.changes(|line| !line.starts_with("T "))
    }

    pub fn add<T: AsRef<str>>(&self, paths: &[T]) -> anyhow::Result<()> {
        let mut args = vec!["add"];
        let paths: Vec<&str> = paths.iter().map(|p| p.as_ref()).collect();
        args.extend(paths);
        self.git(&args)?;
        Ok(())
    }

    pub fn commit(&self, message: &str) -> anyhow::Result<()> {
        self.git(&["commit", "-m", message])?;
        Ok(())
    }

    pub fn commit_signed(&self, message: &str) -> anyhow::Result<()> {
        self.git(&["commit", "-s", "-m", message])?;
        Ok(())
    }

    pub fn push(&self, obj: &str) -> anyhow::Result<()> {
        self.git(&["push", &self.original_remote, obj])?;
        Ok(())
    }

    pub fn fetch(&self, obj: &str) -> anyhow::Result<()> {
        self.git(&["fetch", &self.original_remote, obj])
            .with_context(|| format!("failed to fetch {obj}"))?;
        Ok(())
    }

    pub fn force_push(&self, obj: &str) -> anyhow::Result<()> {
        // `--force-with-lease` is safer than `--force` because it will not overwrite
        // changes on the remote that you do not have locally.
        // In other words, it will only push if no one else has pushed changes to the remote
        // branch since you last pulled. If someone else has pushed changes, the command will fail,
        // preventing you from accidentally overwriting someone else's work.
        self.git(&["push", &self.original_remote, obj, "--force-with-lease"])
            .with_context(|| format!("failed to force-push {obj}"))?;
        Ok(())
    }

    #[instrument(skip(self))]
    pub fn checkout_head(&self) -> anyhow::Result<()> {
        self.checkout(&self.original_branch)?;
        Ok(())
    }

    /// Branch name before running any git operation.
    /// I.e. when the [`Repo`] was created.
    pub fn original_branch(&self) -> &str {
        &self.original_branch
    }

    /// Run a git command in the repository git directory
    pub fn git(&self, args: &[&str]) -> anyhow::Result<String> {
        git_in_dir(&self.directory, args)
    }

    /// Build a commit-graph with changed-path Bloom filters so path-scoped
    /// history walks (`git log -- <paths>`) and ancestry checks do not rescan
    /// the full tree history on every package.
    pub fn write_commit_graph(&self) {
        if let Err(err) = self.git(&["commit-graph", "write", "--reachable", "--changed-paths"]) {
            debug!("could not write git commit-graph: {err:#}");
        }
    }

    /// Return commits touching `paths` (newest first) together with each
    /// commit's hash, full message, and full set of touched files, in a single
    /// `git log` invocation without modifying the working tree.
    pub fn commits_at_paths(
        &self,
        paths: &[&Path],
        max_count: Option<u32>,
    ) -> anyhow::Result<Vec<CommitSummary>> {
        let max_count_str = max_count.map(|n| n.to_string());
        let mut args = vec![
            "-c",
            "core.quotepath=false",
            "log",
            "--format=%x1e%H%x1f%B%x1f",
            "--name-status",
            "--no-renames",
            "--full-diff",
            "--root",
        ];
        if let Some(ref max_str) = max_count_str {
            args.push("-n");
            args.push(max_str);
        }
        args.push("--");
        for p in paths {
            let path = p.to_str().context("invalid non-UTF-8 path")?;
            args.push(path);
        }

        let output = Command::new("git")
            .arg("-C")
            .arg(&self.directory)
            .args(&args)
            .output()
            .with_context(|| {
                format!(
                    "error while running git in directory `{:?}` with args `{args:?}`",
                    self.directory
                )
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("git log failed: {}", stderr.trim());
        }
        let stdout = String::from_utf8(output.stdout).context("non-UTF-8 git log output")?;
        let mut commits = Vec::new();
        for record in stdout.split('\x1e') {
            if record.is_empty() {
                continue;
            }
            let Some((hash, rest)) = record.split_once('\x1f') else {
                continue;
            };
            let Some((message, files_part)) = rest.rsplit_once('\x1f') else {
                continue;
            };
            let mut files = HashSet::new();
            let mut non_deleted_files = HashSet::new();
            for line in files_part.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                if let Some((status, path)) = line.split_once('\t') {
                    let path_buf = Utf8PathBuf::from(path);
                    if status != "D" {
                        non_deleted_files.insert(path_buf.clone());
                    }
                    files.insert(path_buf);
                }
            }
            commits.push(CommitSummary {
                hash: hash.trim().to_string(),
                message: message.trim().to_string(),
                files,
                non_deleted_files,
            });
        }
        Ok(commits)
    }

    /// Read git blobs for `<commit>:<path>` specs in a single `git cat-file --batch`
    /// process. Missing entries or non-blob objects yield `None`.
    pub fn read_blobs(&self, specs: &[String]) -> anyhow::Result<Vec<Option<Vec<u8>>>> {
        if specs.is_empty() {
            return Ok(Vec::new());
        }
        let mut child = Command::new("git")
            .arg("-C")
            .arg(&self.directory)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("failed to spawn git cat-file --batch")?;

        let mut stdin = child.stdin.take().context("missing cat-file stdin")?;
        let stdout = child.stdout.take().context("missing cat-file stdout")?;

        let results: anyhow::Result<Vec<Option<Vec<u8>>>> = std::thread::scope(|s| {
            let writer = s.spawn(move || -> anyhow::Result<()> {
                for spec in specs {
                    writeln!(stdin, "{spec}")?;
                }
                stdin.flush()?;
                Ok(())
            });

            let mut reader = BufReader::new(stdout);
            let mut out = Vec::with_capacity(specs.len());
            let mut header = String::new();
            for _ in specs {
                header.clear();
                let n = reader.read_line(&mut header)?;
                if n == 0 {
                    anyhow::bail!("unexpected EOF from git cat-file --batch");
                }
                let trimmed = header.trim_end_matches(['\r', '\n']);
                if trimmed.ends_with(" missing") {
                    out.push(None);
                    continue;
                }
                let mut parts = trimmed.split_whitespace();
                let _oid = parts.next();
                let obj_type = parts.next().unwrap_or("");
                let size: usize = parts
                    .next()
                    .context("missing object size from git cat-file --batch")?
                    .parse()
                    .context("invalid object size from git cat-file --batch")?;
                let mut buf = vec![0_u8; size];
                reader.read_exact(&mut buf)?;
                // Consume the single trailing LF written after every object payload.
                let mut lf = [0_u8; 1];
                reader.read_exact(&mut lf)?;
                if obj_type == "blob" {
                    out.push(Some(buf));
                } else {
                    out.push(None);
                }
            }
            writer.join().map_err(|payload| {
                let msg = payload
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                    .unwrap_or("unknown panic payload");
                anyhow!("git cat-file writer thread panicked: {msg}")
            })??;
            Ok(out)
        });

        let status = child.wait()?;
        if !status.success() {
            anyhow::bail!("git cat-file --batch exited with {status}");
        }
        results
    }

    /// Return all directories strictly inside `rel_dir` that contain a `Cargo.toml`
    /// at `commit` (relative to the repository root), without touching the working tree.
    pub fn nested_cargo_manifest_dirs_at_commit(
        &self,
        commit: &str,
        rel_dir: &Utf8Path,
    ) -> anyhow::Result<HashSet<Utf8PathBuf>> {
        let mut args = vec![
            "-c",
            "core.quotepath=false",
            "ls-tree",
            "-r",
            "--name-only",
            commit,
        ];
        let rel_str = rel_dir.as_str();
        if !rel_str.is_empty() {
            args.push("--");
            args.push(rel_str);
        }
        let output = self.git(&args)?;
        let mut dirs = HashSet::new();
        for line in output.lines() {
            let path = Utf8Path::new(line.trim());
            if path.file_name() == Some("Cargo.toml")
                && let Some(parent) = path.parent()
                && parent != rel_dir
            {
                dirs.insert(parent.to_path_buf());
            }
        }
        Ok(dirs)
    }

    pub fn stash_pop(&self) -> anyhow::Result<()> {
        self.git(&["stash", "pop"])?;
        Ok(())
    }

    /// Checkout to the latest commit.
    pub fn checkout_last_commit_at_paths(&self, paths: &[&Path]) -> anyhow::Result<()> {
        let previous_commit = self.last_commit_at_paths(paths)?;
        self.checkout(&previous_commit)?;
        Ok(())
    }

    fn last_commit_at_paths(&self, paths: &[&Path]) -> anyhow::Result<String> {
        self.nth_commit_at_paths(1, paths)
            .context("failed to get message of last commit")
    }

    fn previous_commit_at_paths(&self, paths: &[&Path]) -> anyhow::Result<String> {
        self.nth_commit_at_paths(2, paths)
            .context("failed to get message of previous commit")
    }

    pub fn checkout_previous_commit_at_paths(&self, paths: &[&Path]) -> anyhow::Result<()> {
        let commit = self.previous_commit_at_paths(paths)?;
        self.checkout(&commit)?;
        Ok(())
    }

    /// Checks out `object`, then moves every submodule to the commit the
    /// superproject records there.
    ///
    /// Historical commits are checked out in a copy of the repository to
    /// compare packages against the registry. A plain checkout keeps the
    /// working tree's current submodule contents under an old superproject
    /// commit, and a crate inside a submodule may then no longer resolve
    /// against that commit's `Cargo.lock`, which fails `cargo package` for
    /// every package. `git submodule update` fetches a recorded commit the
    /// local submodule clone lacks (`git checkout --recurse-submodules` would
    /// abort on it), and is a no-op for repositories without submodules.
    ///
    /// Before switching away from a commit that carries `.gitmodules`, every
    /// submodule working tree is deinitialized (`git submodule deinit --all
    /// --force`, keeping `.git/modules` intact) so checking out a newer commit
    /// where a former submodule became a regular tracked directory does not
    /// abort on untracked working-tree files. Single-file checkouts (such as
    /// reverting `Cargo.lock`) skip submodule operations altogether.
    ///
    /// The rewind is best effort: a superproject commit may record a
    /// submodule commit that no longer exists anywhere (the submodule's
    /// history was rewritten after the pin). Such a submodule stays at its
    /// current contents, with a warning, and whatever the caller does at that
    /// commit has to cope with the mismatch.
    #[instrument(skip(self))]
    pub fn checkout(&self, object: &str) -> anyhow::Result<()> {
        let is_file = self.directory.join(object).is_file();
        if !is_file
            && self.directory.join(".gitmodules").exists()
            && let Err(err) = self.git(&["submodule", "deinit", "--all", "--force"])
        {
            warn!(
                "submodules could not all be deinitialized before checking out {object}: {err:#}"
            );
        }
        self.git(&["checkout", object])
            .context("failed to checkout")?;
        if !is_file
            && self.directory.join(".gitmodules").exists()
            && let Err(err) = self.git(&["submodule", "update", "--init", "--recursive"])
        {
            warn!("submodules could not all be moved to the commits recorded at {object}: {err:#}");
        }
        Ok(())
    }

    /// Adds a detached git worktree at the given path checked out at the given object.
    pub fn add_worktree(&self, path: impl AsRef<str>, object: &str) -> anyhow::Result<()> {
        self.git(&["worktree", "add", "--detach", path.as_ref(), object])
            .context("failed to create git worktree")?;

        Ok(())
    }

    /// Removes a worktree that was created for this repository at the given path.
    pub fn remove_worktree(&self, path: impl AsRef<str>) -> anyhow::Result<()> {
        self.git(&["worktree", "remove", path.as_ref()])
            .context("failed to remove worktree")?;

        Ok(())
    }

    /// Get `nth` commit starting from `1`.
    #[instrument(
        skip(self)
        fields(
            nth_commit = tracing::field::Empty,
        )
    )]
    fn nth_commit_at_paths(&self, nth: usize, paths: &[&Path]) -> anyhow::Result<String> {
        let nth_str = nth.to_string();

        let git_args = {
            let mut git_args = vec!["log", "--format=%H", "-n", &nth_str, "--"];
            for p in paths {
                let path = p.to_str().expect("invalid path");
                git_args.push(path);
            }
            git_args
        };

        let commit_list = self.git(&git_args)?;
        let mut commits = commit_list.lines();
        let last_commit = commits.nth(nth - 1).context("not enough commits")?;

        Span::current().record("nth_commit", last_commit);
        debug!("nth_commit found");
        Ok(last_commit.to_string())
    }

    pub fn current_commit_message(&self) -> anyhow::Result<String> {
        self.git(&["log", "-1", "--pretty=format:%B"])
    }

    pub fn get_author_name(&self, commit_hash: &str) -> anyhow::Result<String> {
        self.get_commit_info("%an", commit_hash)
    }

    pub fn get_author_email(&self, commit_hash: &str) -> anyhow::Result<String> {
        self.get_commit_info("%ae", commit_hash)
    }

    pub fn get_committer_name(&self, commit_hash: &str) -> anyhow::Result<String> {
        self.get_commit_info("%cn", commit_hash)
    }

    pub fn get_committer_email(&self, commit_hash: &str) -> anyhow::Result<String> {
        self.get_commit_info("%ce", commit_hash)
    }

    fn get_commit_info(&self, info: &str, commit_hash: &str) -> anyhow::Result<String> {
        self.git(&["log", "-1", &format!("--pretty=format:{info}"), commit_hash])
    }

    /// Get the SHA1 of the current HEAD.
    pub fn current_commit_hash(&self) -> anyhow::Result<String> {
        self.git(&["log", "-1", "--pretty=format:%H"])
            .context("can't determine current commit hash")
    }

    /// Create a git tag (annotated)
    pub fn tag(&self, name: &str, message: &str) -> anyhow::Result<String> {
        self.git(&["tag", "-m", message, name])
    }

    /// Create a lightweight git tag (no message, just a reference to a commit)
    pub fn tag_lightweight(&self, name: &str) -> anyhow::Result<String> {
        self.git(&["tag", name])
    }

    /// Get the commit hash of the given tag
    pub fn get_tag_commit(&self, tag: &str) -> Option<String> {
        self.git(&["rev-list", "-n", "1", tag]).ok()
    }

    /// Returns all the tags in the repository in an unspecified order.
    pub fn get_all_tags(&self) -> Vec<String> {
        match self
            .git(&["tag", "--list"])
            .ok()
            .as_ref()
            .map(|output| output.trim())
        {
            None | Some("") => vec![],
            Some(output) => output.lines().map(|line| line.to_owned()).collect(),
        }
    }

    /// Check if a commit comes before another one.
    ///
    /// ## Example
    ///
    /// For this git log:
    /// ```txt
    /// commit d6ec399b80d44bf9c4391e4a9ead8482faa9bffd
    /// commit e880d8786cb16aa9a3f258e7503932445d708df7
    /// ```
    ///
    /// `git.is_ancestor("e880d8786cb16aa9a3f258e7503932445d708df7", "d6ec399b80d44bf9c4391e4a9ead8482faa9bffd")` returns true.
    pub fn is_ancestor(&self, maybe_ancestor_commit: &str, descendant_commit: &str) -> bool {
        self.git(&[
            "merge-base",
            "--is-ancestor",
            maybe_ancestor_commit,
            descendant_commit,
        ])
        .is_ok()
    }

    /// Name of the remote when the [`Repo`] was created.
    pub fn original_remote(&self) -> &str {
        &self.original_remote
    }

    /// Url of the remote when the [`Repo`] was created.
    pub fn original_remote_url(&self) -> anyhow::Result<String> {
        let param = format!("remote.{}.url", self.original_remote);
        self.git(&["config", "--get", &param])
    }

    pub fn tag_exists(&self, tag: &str) -> anyhow::Result<bool> {
        let output = self
            .git(&["tag", "-l", tag])
            .context("cannot determine if git tag exists")?;
        Ok(output.lines().count() >= 1)
    }

    pub fn get_branches_of_commit(&self, commit_hash: &str) -> anyhow::Result<Vec<String>> {
        let output = self.git(&["branch", "--contains", commit_hash])?;
        let branches = output
            .lines()
            .filter_map(|l| l.split_whitespace().last())
            .map(|s| s.to_string())
            .collect();
        Ok(branches)
    }
}

pub fn is_file_ignored(repo_path: &Utf8Path, file: &Utf8Path) -> bool {
    let file = file.as_str();

    git_in_dir(repo_path, &["check-ignore", "--no-index", file]).is_ok()
}

pub fn is_file_committed(repo_path: &Utf8Path, file: &Utf8Path) -> bool {
    let file = file.as_str();
    git_in_dir(repo_path, &["ls-files", "--error-unmatch", file]).is_ok()
}

fn changed_files(output: &str, filter: impl FnMut(&&str) -> bool) -> Vec<String> {
    output
        .lines()
        .map(|l| l.trim())
        // filter typechanges
        .filter(filter)
        .filter_map(|e| e.rsplit(' ').next())
        .map(|e| e.to_string())
        .collect()
}

#[instrument]
pub fn git_in_dir(dir: &Utf8Path, args: &[&str]) -> anyhow::Result<String> {
    let args: Vec<&str> = args.iter().map(|s| s.trim()).collect();
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(&args)
        .output()
        .with_context(|| {
            format!("error while running git in directory `{dir:?}` with args `{args:?}`")
        })?;
    trace!("git {:?}: output = {:?}", args, output);
    let stdout = cmd::string_from_bytes(output.stdout)?;
    if output.status.success() {
        Ok(stdout)
    } else {
        let mut error =
            format!("error while running git in directory `{dir:?}` with args `{args:?}");
        let stderr = cmd::string_from_bytes(output.stderr)?;
        if !stdout.is_empty() || !stderr.is_empty() {
            error.push(':');
        }
        if !stdout.is_empty() {
            error.push_str("\n- stdout: ");
            error.push_str(&stdout);
        }
        if !stderr.is_empty() {
            error.push_str("\n- stderr: ");
            error.push_str(&stderr);
        }
        Err(anyhow!(error))
    }
}

/// Get the name of the current branch.
fn get_current_branch(directory: impl AsRef<Utf8Path>) -> anyhow::Result<String> {
    git_in_dir(directory.as_ref(), &["rev-parse", "--abbrev-ref", "HEAD"]).map_err(|e| {
        if e.to_string().contains(
            "fatal: ambiguous argument 'HEAD': unknown revision or path not in the working tree.",
        ) {
            anyhow!("git repository does not contain any commit.")
        } else {
            e
        }
    })
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn inexistent_previous_commit_detected() {
        let repository_dir = tempdir().unwrap();
        let repo = Repo::init(&repository_dir);
        let file1 = repository_dir.as_ref().join("file1.txt");
        repo.checkout_previous_commit_at_paths(&[&file1])
            .unwrap_err();
    }

    #[test]
    fn previous_commit_is_retrieved() {
        test_logs::init();
        let repository_dir = tempdir().unwrap();
        let repo = Repo::init(&repository_dir);
        let file1 = repository_dir.as_ref().join("file1.txt");
        let file2 = repository_dir.as_ref().join("file2.txt");
        {
            fs_err::write(&file2, b"Hello, file2!-1").unwrap();
            repo.add_all_and_commit("file2-1").unwrap();
            fs_err::write(file1, b"Hello, file1!").unwrap();
            repo.add_all_and_commit("file1").unwrap();
            fs_err::write(&file2, b"Hello, file2!-2").unwrap();
            repo.add_all_and_commit("file2-2").unwrap();
        }
        repo.checkout_previous_commit_at_paths(&[&file2]).unwrap();
        assert_eq!(repo.current_commit_message().unwrap(), "file2-1");
    }

    #[test]
    fn current_commit_is_retrieved() {
        test_logs::init();
        let repository_dir = tempdir().unwrap();
        let repo = Repo::init(&repository_dir);
        let file1 = repository_dir.as_ref().join("file1.txt");

        let commit_message = r"feat: my feature

        message

        footer: small note";

        {
            fs_err::write(file1, b"Hello, file1!").unwrap();
            repo.add_all_and_commit(commit_message).unwrap();
        }
        assert_eq!(repo.current_commit_message().unwrap(), commit_message);
    }

    #[test]
    fn clean_project_is_recognized() {
        test_logs::init();
        let repository_dir = tempdir().unwrap();
        let repo = Repo::init(&repository_dir);
        repo.is_clean().unwrap();
    }

    #[test]
    fn dirty_project_is_recognized() {
        test_logs::init();
        let repository_dir = tempdir().unwrap();
        let repo = Repo::init(&repository_dir);
        let file1 = repository_dir.as_ref().join("file1.txt");
        fs_err::write(file1, b"Hello, file1!").unwrap();
        assert!(repo.is_clean().is_err());
    }

    #[test]
    fn changes_files_except_typechanges_are_detected() {
        let git_status_output = r"T CHANGELOG.md
M README.md
A  crates
D  crates/git_cmd/CHANGELOG.md
";
        let changed_files = changed_files(git_status_output, |line| !line.starts_with("T "));
        // `CHANGELOG.md` is ignored because it's a typechange
        let expected_changed_files = vec!["README.md", "crates", "crates/git_cmd/CHANGELOG.md"];
        assert_eq!(changed_files, expected_changed_files);
    }

    #[test]
    fn existing_tag_is_recognized() {
        test_logs::init();
        let repository_dir = tempdir().unwrap();
        let repo = Repo::init(&repository_dir);
        let file1 = repository_dir.as_ref().join("file1.txt");
        {
            fs_err::write(file1, b"Hello, file1!").unwrap();
            repo.add_all_and_commit("file1").unwrap();
        }
        let version = "v1.0.0";
        repo.tag(version, "test").unwrap();
        assert!(repo.tag_exists(version).unwrap());
    }

    #[test]
    fn non_existing_tag_is_recognized() {
        test_logs::init();
        let repository_dir = tempdir().unwrap();
        let repo = Repo::init(&repository_dir);
        let file1 = repository_dir.as_ref().join("file1.txt");
        {
            fs_err::write(file1, b"Hello, file1!").unwrap();
            repo.add_all_and_commit("file1").unwrap();
        }
        repo.tag("v1.0.0", "test").unwrap();
        assert!(!repo.tag_exists("v2.0.0").unwrap());
    }

    #[test]
    fn tags_are_retrieved() {
        test_logs::init();
        let repository_dir = tempdir().unwrap();
        let repo = Repo::init(&repository_dir);
        repo.tag("v1.0.0", "test").unwrap();
        let file1 = repository_dir.as_ref().join("file1.txt");
        {
            fs_err::write(file1, b"Hello, file1!").unwrap();
            repo.add_all_and_commit("file1").unwrap();
        }
        repo.tag("v1.0.1", "test2").unwrap();
        let tags = repo.get_all_tags();
        assert_eq!(tags, vec!["v1.0.0", "v1.0.1"]);
    }

    #[test]
    fn is_branch_of_commit_detected_correctly() {
        test_logs::init();
        let repository_dir = tempdir().unwrap();
        let repo = Repo::init(&repository_dir);
        let commit_hash = repo.current_commit_hash().unwrap();
        let branches = repo.get_branches_of_commit(&commit_hash).unwrap();
        assert_eq!(branches, vec![repo.original_branch()]);
    }

    #[test]
    fn checkout_clears_submodule_before_returning_to_tracked_directory() {
        test_logs::init();
        let sub_dir = tempdir().unwrap();
        let sub = Repo::init(&sub_dir);
        fs_err::write(sub_dir.as_ref().join(".gitignore"), b"target/\n").unwrap();
        fs_err::write(sub_dir.as_ref().join("README.md"), b"from submodule\n").unwrap();
        sub.add_all_and_commit("init submodule").unwrap();

        let parent_dir = tempdir().unwrap();
        let repo = Repo::init(&parent_dir);
        repo.git(&[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            sub_dir.as_ref().to_str().unwrap(),
            "backends/apple",
        ])
        .unwrap();
        repo.add_all_and_commit("add submodule").unwrap();
        let submodule_commit = repo.current_commit_hash().unwrap();

        // Replace the submodule with regular tracked files, matching a
        // monorepo migration where a submodule directory becomes in-tree.
        repo.git(&["submodule", "deinit", "--force", "backends/apple"])
            .unwrap();
        repo.git(&["rm", "--force", "backends/apple"]).unwrap();
        fs_err::create_dir_all(parent_dir.as_ref().join("backends/apple")).unwrap();
        fs_err::write(
            parent_dir.as_ref().join("backends/apple/.gitignore"),
            b"target/\n",
        )
        .unwrap();
        fs_err::write(
            parent_dir.as_ref().join("backends/apple/README.md"),
            b"in-tree\n",
        )
        .unwrap();
        repo.add_all_and_commit("inline backends/apple").unwrap();

        repo.checkout(&submodule_commit).unwrap();
        assert_eq!(
            fs_err::read_to_string(parent_dir.as_ref().join("backends/apple/README.md")).unwrap(),
            "from submodule\n"
        );

        repo.checkout_head().unwrap();
        assert_eq!(
            fs_err::read_to_string(parent_dir.as_ref().join("backends/apple/README.md")).unwrap(),
            "in-tree\n"
        );
    }

    #[test]
    fn write_commit_graph_creates_commit_graph_file() {
        test_logs::init();
        let repository_dir = tempdir().unwrap();
        let repo = Repo::init(&repository_dir);
        repo.write_commit_graph();
        let objects_info = repository_dir.as_ref().join(".git/objects/info");
        assert!(
            objects_info.join("commit-graph").exists()
                || objects_info.join("commit-graphs").exists(),
            "expected git commit-graph to be written under {objects_info:?}"
        );
    }

    #[test]
    fn commits_at_paths_read_blobs_and_nested_manifests_work_without_checkout() {
        test_logs::init();
        let dir = tempdir().unwrap();
        let repo = Repo::init(&dir);
        let root = dir.as_ref();
        fs_err::create_dir_all(root.join("pkg/sub/src")).unwrap();
        fs_err::create_dir_all(root.join("pkg/src")).unwrap();
        fs_err::write(
            root.join("pkg/Cargo.toml"),
            "[package]\nname = \"pkg\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs_err::write(root.join("pkg/src/lib.rs"), "pub fn a() {}\n").unwrap();
        fs_err::write(
            root.join("pkg/sub/Cargo.toml"),
            "[package]\nname = \"sub\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs_err::write(root.join("pkg/sub/src/lib.rs"), "pub fn b() {}\n").unwrap();
        repo.add_all_and_commit("feat: init pkg and sub").unwrap();
        let c1 = repo.current_commit_hash().unwrap();

        fs_err::write(root.join("pkg/src/old.rs"), "pub fn old() {}\n").unwrap();
        repo.add_all_and_commit("feat: add old.rs").unwrap();
        let c2 = repo.current_commit_hash().unwrap();

        fs_err::remove_file(root.join("pkg/src/old.rs")).unwrap();
        repo.add_all_and_commit("chore: remove old.rs").unwrap();
        let c3 = repo.current_commit_hash().unwrap();

        let commits = repo.commits_at_paths(&[Path::new("pkg")], None).unwrap();
        assert_eq!(commits.len(), 3);
        assert_eq!(commits[0].hash, c3);
        assert_eq!(commits[0].message, "chore: remove old.rs");
        assert!(commits[0].files.contains(Utf8Path::new("pkg/src/old.rs")));
        assert!(
            !commits[0]
                .non_deleted_files
                .contains(Utf8Path::new("pkg/src/old.rs"))
        );
        assert_eq!(commits[1].hash, c2);
        assert!(
            commits[1]
                .non_deleted_files
                .contains(Utf8Path::new("pkg/src/old.rs"))
        );
        assert_eq!(commits[2].hash, c1);

        let blobs = repo
            .read_blobs(&[
                format!("{c3}:pkg/Cargo.toml"),
                format!("{c3}:pkg/src/old.rs"),
                format!("{c2}:pkg/src/old.rs"),
            ])
            .unwrap();
        assert!(blobs[0].is_some());
        assert!(blobs[1].is_none());
        assert_eq!(blobs[2].as_deref(), Some(b"pub fn old() {}\n".as_slice()));

        let nested = repo
            .nested_cargo_manifest_dirs_at_commit(&c3, Utf8Path::new("pkg"))
            .unwrap();
        assert_eq!(nested, HashSet::from([Utf8PathBuf::from("pkg/sub")]));
    }
}
