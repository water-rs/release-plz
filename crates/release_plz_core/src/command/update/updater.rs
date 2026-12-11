use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use anyhow::Context as _;
use cargo::util::VersionExt as _;
use cargo_metadata::{
    Package, TargetKind,
    camino::{Utf8Path, Utf8PathBuf},
    semver::Version,
};
use cargo_utils::{CARGO_TOML, LocalManifest};
use git_cliff_core::{
    config::{ChangelogConfig, Config},
    contributor::RemoteContributor,
};
use git_cmd::{CommitSummary, Repo};
use next_version::NextVersion as _;
use rayon::iter::{IntoParallelRefMutIterator as _, ParallelIterator as _};
use std::sync::Once;
use tracing::{debug, info, instrument, warn};

use crate::{
    ChangelogBuilder, ChangelogRequest, ForgeType, NO_COMMIT_ID, PackagePath as _, Project, Remote,
    RepoUrl, UpdateResult,
    changelog_filler::{fill_commit, get_required_info},
    changelog_parser,
    command::update::changelog_update::OldChangelogs,
    diff::{Commit, Diff},
    fs_utils, lock_compare,
    registry_packages::{PackagesCollection, RegistryPackage},
    semver_check::{self, SemverCheck},
    toml_compare,
    version::NextVersionFromDiff as _,
};

use super::{
    PackagesToUpdate, PackagesUpdate, package_dependencies::PackageDependencies as _,
    update_request::UpdateRequest,
};

static SEMVER_CHECK_LOG_ONCE: Once = Once::new();

#[derive(Debug)]
pub struct Updater<'a> {
    pub project: &'a Project,
    pub req: &'a UpdateRequest,
}

impl Updater<'_> {
    #[instrument(skip_all)]
    pub async fn packages_to_update(
        &self,
        registry_packages: &PackagesCollection,
        repository: &Repo,
        local_manifest_path: &Utf8Path,
    ) -> anyhow::Result<PackagesUpdate> {
        debug!("calculating local packages");

        let packages_diffs = self
            .get_packages_diffs(registry_packages, repository)
            .await?;
        let version_groups = self.get_version_groups(&packages_diffs)?;
        debug!("version groups: {:?}", version_groups);

        let mut packages_to_check_for_deps: Vec<&Package> = vec![];
        let mut packages_to_update = PackagesUpdate::default();

        let workspace_version_pkgs: HashSet<String> = packages_diffs
            .iter()
            .filter(|(p, _)| {
                let local_manifest_path = p.package_path().unwrap().join(CARGO_TOML);
                let local_manifest = LocalManifest::try_new(&local_manifest_path).unwrap();
                local_manifest.version_is_inherited()
            })
            .map(|(p, _)| p.name.to_string())
            .collect();

        let new_workspace_version = self.new_workspace_version(
            local_manifest_path,
            &packages_diffs,
            &workspace_version_pkgs,
        )?;
        if let Some(new_workspace_version) = &new_workspace_version {
            packages_to_update.with_workspace_version(new_workspace_version.clone());
        }

        let mut old_changelogs = OldChangelogs::new();
        for (p, diff) in packages_diffs {
            let workspace_version_changed = new_workspace_version.as_ref().is_some_and(|v| {
                workspace_version_pkgs.contains(p.name.as_str()) && v != &p.version
            });
            if !workspace_version_changed
                && let Some(release_commits_regex) = self.req.release_commits()
                && !diff.any_commit_matches(release_commits_regex)
            {
                info!("{}: no commit matches the `release_commits` regex", p.name);
                // We need to update this package only if one of its dependencies has changed.
                packages_to_check_for_deps.push(p);
                continue;
            }
            let next_version = self.get_next_version(
                new_workspace_version.as_ref(),
                p,
                &workspace_version_pkgs,
                &version_groups,
                &diff,
            )?;
            debug!(
                "package: {}, diff: {diff:?}, next_version: {next_version}",
                p.name,
            );
            let current_version = p.version.clone();
            // Process package if:
            // - Version changes.
            // - Package is new.
            // - Version was already bumped with pending unreleased commits so that we update the changelog.
            let version_already_bumped = !diff.is_version_published && !diff.commits.is_empty();
            if next_version != current_version
                || !diff.registry_package_exists
                || version_already_bumped
            {
                if version_already_bumped {
                    info!(
                        "{}: updating changelog for version {current_version}{}",
                        p.name,
                        diff.semver_check.outcome_str()
                    );
                } else {
                    info!(
                        "{}: next version is {next_version}{}",
                        p.name,
                        diff.semver_check.outcome_str()
                    );
                }
                let update_result = self.calculate_update_result(
                    diff.commits,
                    next_version,
                    p,
                    diff.semver_check,
                    diff.registry_version,
                    &mut old_changelogs,
                )?;
                packages_to_update
                    .updates_mut()
                    .push((p.clone(), update_result));
            } else if diff.is_version_published {
                // We need to update this package only if one of its dependencies has changed.
                packages_to_check_for_deps.push(p);
            }
        }

        let changed_packages: Vec<(&Package, Version)> = packages_to_update
            .updates()
            .iter()
            .map(|(p, u)| (p, u.version.clone()))
            .collect();
        let dependent_packages =
            self.dependent_packages_update(&packages_to_check_for_deps, &changed_packages)?;
        packages_to_update.updates_mut().extend(dependent_packages);
        Ok(packages_to_update)
    }

    /// Get the highest next version of all packages for each version group.
    fn get_version_groups(
        &self,
        packages_diffs: &[(&Package, Diff)],
    ) -> anyhow::Result<HashMap<String, Version>> {
        let mut version_groups: HashMap<String, Version> = HashMap::new();

        for (pkg, diff) in packages_diffs {
            let pkg_config = self.req.get_package_config(&pkg.name);
            let version_updater = pkg_config.generic.version_updater()?;
            if let Some(version_group) = pkg_config.version_group {
                let next_pkg_ver = pkg.version.next_from_diff(diff, version_updater);
                match version_groups.entry(version_group.clone()) {
                    std::collections::hash_map::Entry::Occupied(v) => {
                        // maximum version of the group until now
                        let max = v.get();
                        if max < &next_pkg_ver {
                            version_groups.insert(version_group, next_pkg_ver);
                        }
                    }
                    std::collections::hash_map::Entry::Vacant(_) => {
                        version_groups.insert(version_group, next_pkg_ver);
                    }
                }
            }
        }

        Ok(version_groups)
    }

    fn new_workspace_version(
        &self,
        local_manifest_path: &Utf8Path,
        packages_diffs: &[(&Package, Diff)],
        workspace_version_pkgs: &HashSet<String>,
    ) -> anyhow::Result<Option<Version>> {
        let workspace_version = {
            let local_manifest = LocalManifest::try_new(local_manifest_path)?;
            local_manifest.get_workspace_version()
        };
        let mut new_versions = Vec::new();
        for workspace_package in workspace_version_pkgs {
            for (p, diff) in packages_diffs {
                if *workspace_package == *p.name {
                    let pkg_config = self.req.get_package_config(&p.name);
                    let version_updater = pkg_config.generic.version_updater()?;
                    let next = p.version.next_from_diff(diff, version_updater);
                    if let Some(workspace_version) = &workspace_version
                        && &next >= workspace_version
                    {
                        new_versions.push(next);
                    }
                }
            }
        }
        Ok(new_versions.into_iter().max())
    }

    async fn get_packages_diffs(
        &self,
        registry_packages: &PackagesCollection,
        repository: &Repo,
    ) -> anyhow::Result<Vec<(&Package, Diff)>> {
        repository.write_commit_graph();

        // Store diff for each package. This operation is not thread safe, so we do it in one
        // package at a time.

        let packages_diffs_res: anyhow::Result<Vec<(&Package, Diff)>> = self
            .packages_to_process()
            .iter()
            .map(|&p| {
                let diff = self
                    .get_diff(p, registry_packages, repository)
                    .with_context(|| {
                        format!("failed to retrieve difference of package {}", p.name)
                    })?;
                Ok((p, diff))
            })
            .collect();

        let mut packages_diffs = self.fill_commits(&packages_diffs_res?, repository).await?;
        let packages_commits: HashMap<String, Vec<Commit>> = packages_diffs
            .iter()
            .map(|(p, d)| (p.name.to_string(), d.commits.clone()))
            .collect();

        let semver_check_result: anyhow::Result<()> =
            packages_diffs.par_iter_mut().try_for_each(|(p, diff)| {
                let registry_package = registry_packages.get_package(&p.name);
                if let Some(registry_package) = registry_package {
                    let package_path = get_package_path(p, repository, self.project.root())
                        .context("can't retrieve package path")?;
                    let package_config = self.req.get_package_config(&p.name);
                    for pkg_to_include in &package_config.changelog_include {
                        if let Some(commits) = packages_commits.get(pkg_to_include) {
                            diff.add_commits(commits);
                        }
                    }
                    if should_check_semver(p, package_config.semver_check())
                        && diff.should_update_version()
                    {
                        let registry_package_path = registry_package
                            .package_path()
                            .context("can't retrieve registry package path")?;
                        // Log that we are checking semver only the first time.
                        SEMVER_CHECK_LOG_ONCE.call_once(|| {
                            tracing::info!(
                                "Checking API compatibility with cargo-semver-checks..."
                            );
                        });
                        let semver_check =
                            semver_check::run_semver_check(&package_path, registry_package_path)
                                .context("error while running cargo-semver-checks")?;
                        diff.set_semver_check(semver_check);
                    }
                }
                Ok(())
            });
        semver_check_result?;

        Ok(packages_diffs)
    }

    fn packages_to_process(&self) -> Vec<&Package> {
        // Collect packages that are either publishable or git-only, with de-duplication, order is important.
        let mut packages_to_process: Vec<&Package> = Vec::new();
        let mut package_names: HashSet<String> = HashSet::new();

        // Add publishable packages
        for p in self.project.publishable_packages() {
            if package_names.insert(p.name.to_string()) {
                packages_to_process.push(p);
            }
        }

        // Add git-only packages, not already added
        for p in self.project.workspace_packages() {
            if self.req.should_use_git_only(&p.name) && package_names.insert(p.name.to_string()) {
                packages_to_process.push(p);
            }
        }
        packages_to_process
    }

    async fn fill_commits<'a>(
        &self,
        packages_diffs: &[(&'a Package, Diff)],
        repository: &Repo,
    ) -> anyhow::Result<Vec<(&'a Package, Diff)>> {
        let git_client = self.req.git_client()?;
        let changelog_request: &ChangelogRequest = self.req.changelog_req();
        let mut all_commits: HashMap<String, &Commit> = HashMap::new();
        let mut packages_diffs = packages_diffs.to_owned();
        if let Some(changelog_config) = changelog_request.changelog_config.as_ref() {
            let required_info = get_required_info(&changelog_config.changelog);
            for (_package, diff) in &mut packages_diffs {
                for commit in &mut diff.commits {
                    fill_commit(
                        commit,
                        &required_info,
                        repository,
                        &mut all_commits,
                        git_client.as_ref(),
                    )
                    .await
                    .context(
                        "Failed to fetch the commit information required by the changelog template",
                    )?;
                }
            }
        }
        Ok(packages_diffs)
    }

    /// Return the update to apply to the packages that depend on the `initial_changed_packages`.
    ///
    /// ## Args
    ///
    /// - `packages_to_check_for_deps`: The packages that might need to be updated.
    ///   We update them if they depend on any of the `changed_packages`.
    ///   If they don't depend on any of the `changed_packages`, they are not updated
    ///   because they don't contain any new commits.
    /// - `initial_changed_packages`: The packages that have changed (i.e. contains commits).
    fn dependent_packages_update(
        &self,
        packages_to_check_for_deps: &[&Package],
        initial_changed_packages: &[(&Package, Version)],
    ) -> anyhow::Result<PackagesToUpdate> {
        let workspace_manifest = LocalManifest::try_new(self.req.local_manifest())?;
        let workspace_dependencies = workspace_manifest.get_workspace_dependency_table();

        let mut old_changelogs = OldChangelogs::new();
        let workspace_dir = crate::manifest_dir(self.req.local_manifest())?;

        // Track which packages have been processed
        let mut processed: HashSet<String> = initial_changed_packages
            .iter()
            .map(|(p, _)| p.name.to_string())
            .collect();

        let mut result = Vec::new();

        // Keep a copy of all packages that have changed so far
        let mut all_changed_packages: Vec<(&Package, Version)> = initial_changed_packages.to_vec();

        // Continue updating packages until no more dependencies to update are found
        loop {
            let mut any_package_updated = false;

            for p in packages_to_check_for_deps {
                // Skip packages we've already processed in previous iterations
                if processed.contains(p.name.as_ref()) {
                    continue;
                }

                // Check if this package depends on any changed package
                if let Ok(deps) = p.dependencies_to_update(
                    &all_changed_packages,
                    workspace_dependencies,
                    workspace_dir,
                ) && !deps.is_empty()
                {
                    // This package depends on changed packages, so it needs to be updated
                    let update =
                        self.calculate_package_update_result(&deps, p, &mut old_changelogs)?;

                    result.push(update.clone());

                    // Mark as changed so packages depending on it will be updated in the next iteration
                    all_changed_packages.push((p, update.1.version.clone()));
                    processed.insert(p.name.to_string());
                    any_package_updated = true;
                }
            }

            // If no packages were updated in this iteration, we're done
            if !any_package_updated {
                break;
            }
        }

        Ok(result)
    }

    fn calculate_package_update_result(
        &self,
        deps: &[&Package],
        p: &Package,
        old_changelogs: &mut OldChangelogs,
    ) -> anyhow::Result<(Package, UpdateResult)> {
        let deps: Vec<&str> = deps.iter().map(|d| d.name.as_str()).collect();
        let commits = {
            let change = format!(
                "chore: updated the following local packages: {}",
                deps.join(", ")
            );
            vec![Commit::new(NO_COMMIT_ID.to_string(), change)]
        };
        let next_version = if p.version.is_prerelease() {
            p.version.increment_prerelease()
        } else {
            p.version.increment_patch()
        };
        info!(
            "{}: dependencies changed. Next version is {next_version}",
            p.name
        );
        let update_result = self.calculate_update_result(
            commits,
            next_version,
            p,
            SemverCheck::Skipped,
            None, // No registry_version for dependency updates
            old_changelogs,
        )?;
        Ok((p.clone(), update_result))
    }

    fn calculate_update_result(
        &self,
        commits: Vec<Commit>,
        next_version: Version,
        p: &Package,
        semver_check: SemverCheck,
        registry_version: Option<Version>,
        old_changelogs: &mut OldChangelogs,
    ) -> Result<UpdateResult, anyhow::Error> {
        let changelog_path = self.req.changelog_path(p);
        let old_changelog: Option<String> = old_changelogs.get_or_read(&changelog_path);
        let update_result = self.update_result(
            commits,
            next_version,
            p,
            semver_check,
            registry_version,
            old_changelog.as_deref(),
        )?;
        if let Some(changelog) = &update_result.changelog {
            old_changelogs.insert(changelog_path, changelog.clone());
        }
        Ok(update_result)
    }

    /// This function needs `old_changelog` so that you can have changes of different
    /// packages in the same changelog.
    fn update_result(
        &self,
        commits: Vec<Commit>,
        version: Version,
        package: &Package,
        semver_check: SemverCheck,
        registry_version: Option<Version>,
        old_changelog: Option<&str>,
    ) -> anyhow::Result<UpdateResult> {
        let repo_url = self.req.repo_url();
        let release_link = {
            // Use registry_version for prev_tag when available (version already bumped case),
            // otherwise use package.version (normal case)
            let prev_version = registry_version
                .as_ref()
                .unwrap_or(&package.version)
                .to_string();
            let prev_tag = self.project.git_tag(&package.name, &prev_version)?;
            let next_tag = self.project.git_tag(&package.name, &version.to_string())?;
            repo_url.map(|r| r.git_release_link(&prev_tag, &next_tag))
        };

        let changelog_outcome = {
            let cfg = self.req.get_package_config(package.name.as_str());
            let changelog_req = cfg
                .should_update_changelog()
                .then_some(self.req.changelog_req().clone());
            let commits: Vec<Commit> = commits
                .into_iter()
                // If not conventional commit, only consider the first line of the commit message.
                .filter_map(|c| {
                    if c.is_conventional() {
                        Some(c)
                    } else {
                        c.message.lines().next().map(|line| Commit {
                            message: line.to_string(),
                            ..c
                        })
                    }
                })
                .collect();
            changelog_req
                .map(|r| {
                    get_changelog(
                        &commits,
                        &version,
                        Some(r),
                        old_changelog,
                        repo_url.map(|url| ChangelogRepo {
                            url,
                            forge: self.req.forge_type(),
                        }),
                        release_link.as_deref(),
                        package,
                    )
                })
                .transpose()
        }?;

        let (changelog, new_changelog_entry) = match changelog_outcome {
            Some((changelog, new_changelog_entry)) => (Some(changelog), Some(new_changelog_entry)),
            None => (None, None),
        };

        Ok(UpdateResult {
            version,
            changelog,
            semver_check,
            new_changelog_entry,
            registry_version,
        })
    }

    /// This operation is not thread-safe, because we do `git checkout` on the repository.
    #[instrument(
        skip_all,
        fields(package = %package.name)
    )]
    fn get_diff(
        &self,
        package: &Package,
        registry_packages: &PackagesCollection,
        repository: &Repo,
    ) -> anyhow::Result<Diff> {
        info!(
            "determining next version for {} {}",
            package.name, package.version
        );
        let package_path = get_package_path(package, repository, self.project.root())
            .context("failed to determine package path")?;

        let registry_package = registry_packages.get_registry_package(&package.name);
        let mut diff = Diff::new(registry_package.is_some());

        let git_tag = self
            .project
            .git_tag(&package.name, &package.version.to_string())?;
        let tag_commit = repository.get_tag_commit(&git_tag);

        // Check if git_only is enabled for this package
        let using_git_only = || self.req.should_use_git_only(&package.name);

        if tag_commit.is_some() && !using_git_only() {
            // Only check registry for packages that should be published
            // Skip this check if git_only is enabled (we don't use registry in that mode)
            let config = self.req.get_package_config(&package.name);
            if config.should_publish() {
                let registry_package = registry_package.with_context(|| format!("package `{}` not found in the registry, but the git tag {git_tag} exists. Consider running `cargo publish` manually to publish this package.", package.name))?;
                anyhow::ensure!(
                    package.version <= registry_package.package.version,
                    "local package `{}` has a greater version ({}) with respect to the registry package ({}), but the git tag {git_tag} exists. Consider running `cargo publish` manually to publish the new version of this package.",
                    package.name,
                    package.version,
                    registry_package.package.version
                );
            }
        }
        let mut checked_out_commit: Option<String> = None;
        let diff_res = self.get_package_diff(
            &package_path,
            package,
            registry_package,
            repository,
            tag_commit.as_deref(),
            &mut diff,
            &mut checked_out_commit,
        );
        if checked_out_commit.is_some() {
            repository
                .checkout_head()
                .context("can't checkout to head after calculating diff")?;
        }
        diff_res?;
        Ok(diff)
    }

    #[expect(clippy::too_many_arguments)]
    fn get_package_diff(
        &self,
        package_path: &Utf8Path,
        package: &Package,
        registry_package: Option<&RegistryPackage>,
        repository: &Repo,
        tag_commit: Option<&str>,
        diff: &mut Diff,
        checked_out_commit: &mut Option<String>,
    ) -> anyhow::Result<()> {
        let pathbufs_to_check = pathbufs_to_check(package_path, package)?;
        let paths_to_check: Vec<&Path> = pathbufs_to_check.iter().map(|p| p.as_ref()).collect();
        let max_analyze_commits = if registry_package.is_none() {
            match self.req.max_analyze_commits() {
                0 => None,
                n => Some(n),
            }
        } else {
            None
        };

        let commits = repository
            .commits_at_paths(&paths_to_check, max_analyze_commits)
            .context("Failed to retrieve the last commit of local repository.")?;
        if commits.is_empty() {
            anyhow::bail!("Failed to retrieve the last commit of local repository.");
        }

        let repo_dir = repository.directory();
        let package_rel_dir = fs_utils::strip_prefix(package_path, repo_dir)
            .context("failed to determine relative package path")?
            .to_path_buf();
        let own_manifest = own_manifest_rel_path(&package_rel_dir);

        let registry_cargo_toml_bytes: Option<Vec<u8>> = registry_package
            .and_then(|rp| rp.package.package_path().ok())
            .and_then(|p| fs_err::read(p.join(format!("{CARGO_TOML}.orig"))).ok());

        let mut cached_package_files: Option<CachedPackageFiles> = None;
        let mut nested_dirs: Option<HashSet<Utf8PathBuf>> = None;

        // Read `<commit>:<own_manifest>` and `<commit>:.gitmodules` in batches so
        // commits before the stopping point never pay for unnecessary worktree checkouts.
        const BLOB_BATCH_SIZE: usize = 128;
        'outer: for chunk in commits.chunks(BLOB_BATCH_SIZE) {
            let mut specs = Vec::with_capacity(chunk.len() * 2);
            for commit in chunk {
                specs.push(format!("{}:{own_manifest}", commit.hash));
                specs.push(format!("{}:.gitmodules", commit.hash));
            }
            let blobs = repository.read_blobs(&specs)?;

            for (idx, commit) in chunk.iter().enumerate() {
                let own_manifest_bytes = blobs[idx * 2].as_deref();
                let has_gitmodules = blobs[idx * 2 + 1].is_some();

                let Some(own_manifest_bytes) = own_manifest_bytes else {
                    debug!(
                        "stopping diff walk for `{}`: `{}` does not exist at commit {}",
                        package.name, own_manifest, commit.hash
                    );
                    break 'outer;
                };

                let current_commit_hash = commit.hash.as_str();
                let current_commit_message = commit.message.as_str();

                if let Some(registry_package) = registry_package {
                    debug!(
                        "package {} found in cargo registry",
                        registry_package.package.name
                    );
                    let registry_package_path = registry_package.package.package_path()?;

                    // Ask the cheap question first. A commit at or before the one
                    // the registry package was published from ends the walk on
                    // its own, so there is no reason to package the crate there —
                    // and doing so can fail: the checkout of an old commit keeps
                    // the working tree's current submodules, whose crates may no
                    // longer resolve against that commit's lockfile.
                    let commit_too_old = is_commit_too_old(
                        repository,
                        tag_commit,
                        registry_package.published_at_sha1(),
                        current_commit_hash,
                    );
                    let cargo_toml_matches = registry_cargo_toml_bytes
                        .as_deref()
                        .is_some_and(|reg_bytes| reg_bytes == own_manifest_bytes);
                    // Only check out the historical commit when its `Cargo.toml`
                    // actually matches the registry package's `Cargo.toml.orig`.
                    let are_packages_equal = !commit_too_old
                        && cargo_toml_matches
                        && {
                            ensure_checked_out(
                                repository,
                                checked_out_commit,
                                current_commit_hash,
                            )?;
                            match self.check_package_equality(
                                repository,
                                package,
                                package_path,
                                registry_package_path,
                            ) {
                                Ok(equal) => equal,
                                Err(err) => {
                                    warn!(
                                        "cannot compare `{}` at commit {current_commit_hash} with the registry package, treating it as changed: {err:#}",
                                        package.name
                                    );
                                    false
                                }
                            }
                        };
                    if are_packages_equal || commit_too_old {
                        debug!(
                            "next version calculated starting from commits after `{current_commit_hash}`"
                        );
                        if diff.commits.is_empty() {
                            // Even if the packages are equal, the Cargo.lock or Cargo.toml of the
                            // workspace might have changed.
                            // If the dependencies changed, we add a commit to the diff.
                            self.add_dependencies_update_if_any(
                                diff,
                                &registry_package.package,
                                package,
                                registry_package_path,
                            )?;
                        }
                        // The local package is identical to the registry one, which means that
                        // the package was published at this commit, so we will not count this commit
                        // as part of the release.
                        // We can process the next package.
                        break 'outer;
                    }
                    // When version is already bumped, we still collect commits to update the changelog,
                    // but mark that version should not be bumped further.
                    if package.version > registry_package.package.version
                        && diff.is_version_published
                    {
                        info!(
                            "{}: local version ({}) > registry version ({}). Only changelog will be updated.",
                            package.name, package.version, registry_package.package.version
                        );
                        diff.set_version_unpublished(registry_package.package.version.clone());
                    }
                }

                let in_pkg = self.are_commit_files_in_package(
                    package_path,
                    &package_rel_dir,
                    &own_manifest,
                    own_manifest_bytes,
                    has_gitmodules,
                    commit,
                    repository,
                    &mut cached_package_files,
                    &mut nested_dirs,
                    checked_out_commit,
                )?;
                if in_pkg {
                    debug!("packages contain different files");
                    diff.commits.push(Commit::new(
                        current_commit_hash.to_string(),
                        current_commit_message.to_string(),
                    ));
                }

                // If this commit touched any nested `Cargo.toml`, the parent
                // commit's set of nested packages may differ, so invalidate.
                if commit.files.iter().any(|p| {
                    p.file_name() == Some("Cargo.toml")
                        && p != &own_manifest
                        && p.starts_with(&package_rel_dir)
                }) {
                    nested_dirs = None;
                }
            }
        }
        Ok(())
    }

    fn check_package_equality(
        &self,
        repository: &Repo,
        package: &Package,
        package_path: &Utf8Path,
        registry_package_path: &Utf8Path,
    ) -> anyhow::Result<bool> {
        if !crate::package_compare::are_cargo_toml_equal(package_path, registry_package_path) {
            debug!("{}: Cargo.toml is different", package.name);
            return Ok(false);
        }
        if crate::is_readme_updated(&package.name, package_path, registry_package_path)? {
            debug!("{}: README updated", package.name);
            return Ok(false);
        }
        // We run `cargo package` when comparing packages, which can edit files, such as `Cargo.lock`.
        // Store its path so it can be reverted after comparison.
        let cargo_lock_path = self
            .get_cargo_lock_path(repository)
            .context("failed to determine Cargo.lock path")?;
        let are_packages_equal = crate::are_packages_equal(package_path, registry_package_path)
            .context("cannot compare packages")?;
        if let Some(cargo_lock_path) = cargo_lock_path.as_deref() {
            // Revert any changes to `Cargo.lock`
            repository
                .checkout(cargo_lock_path)
                .context("cannot revert changes introduced when comparing packages")?;
        }
        Ok(are_packages_equal)
    }

    /// If the dependencies changed, add a commit to the diff.
    fn add_dependencies_update_if_any(
        &self,
        diff: &mut Diff,
        registry_package: &Package,
        package: &Package,
        registry_package_path: &Utf8Path,
    ) -> anyhow::Result<()> {
        let are_toml_dependencies_updated = || {
            toml_compare::are_toml_dependencies_updated(
                &registry_package.dependencies,
                &package.dependencies,
            )
        };
        let are_lock_dependencies_updated = || {
            lock_compare::are_lock_dependencies_updated(
                &self.project.cargo_lock_path(),
                registry_package_path,
            )
            .context("Can't check if Cargo.lock dependencies are up to date")
        };
        if are_toml_dependencies_updated() {
            diff.commits.push(Commit::new(
                NO_COMMIT_ID.to_string(),
                "chore: update Cargo.toml dependencies".to_string(),
            ));
        } else if contains_executable(package) && are_lock_dependencies_updated()? {
            diff.commits.push(Commit::new(
                NO_COMMIT_ID.to_string(),
                "chore: update Cargo.lock dependencies".to_string(),
            ));
        } else {
            info!("{}: already up to date", package.name);
        }
        Ok(())
    }

    fn get_cargo_lock_path(&self, repository: &Repo) -> anyhow::Result<Option<String>> {
        let project_cargo_lock = self.project.cargo_lock_path();
        let relative_lock_path = fs_utils::strip_prefix(&project_cargo_lock, self.project.root())?;
        let repository_cargo_lock = repository.directory().join(relative_lock_path);
        if repository_cargo_lock.exists() {
            Ok(Some(repository_cargo_lock.to_string()))
        } else {
            Ok(None)
        }
    }

    fn get_next_version(
        &self,
        new_workspace_version: Option<&Version>,
        p: &Package,
        workspace_version_pkgs: &HashSet<String>,
        version_groups: &HashMap<String, Version>,
        diff: &Diff,
    ) -> anyhow::Result<Version> {
        let pkg_config = self.req.get_package_config(&p.name);
        let next_version = match new_workspace_version {
            Some(max_workspace_version) if workspace_version_pkgs.contains(p.name.as_str()) => {
                debug!(
                    "next version of {} is workspace version: {max_workspace_version}",
                    p.name
                );
                max_workspace_version.clone()
            }
            _ => {
                if let Some(version_group) = pkg_config.version_group {
                    version_groups
                        .get(&version_group)
                        .with_context(|| {
                            format!("failed to retrieve version for version group {version_group}")
                        })?
                        .clone()
                } else {
                    let version_updater = pkg_config.generic.version_updater()?;
                    p.version.next_from_diff(diff, version_updater)
                }
            }
        };
        Ok(next_version)
    }

    #[expect(clippy::too_many_arguments)]
    fn are_commit_files_in_package(
        &self,
        package_path: &Utf8Path,
        package_rel_dir: &Utf8Path,
        own_manifest: &Utf8Path,
        own_manifest_bytes: &[u8],
        has_gitmodules: bool,
        commit: &CommitSummary,
        repository: &Repo,
        cached_package_files: &mut Option<CachedPackageFiles>,
        nested_dirs: &mut Option<HashSet<Utf8PathBuf>>,
        checked_out_commit: &mut Option<String>,
    ) -> anyhow::Result<bool> {
        let changed_files = &commit.files;
        if changed_files.is_empty() {
            return Ok(false);
        }
        // A package's own `Cargo.toml` is always part of the packaged crate.
        if changed_files.contains(own_manifest) {
            return Ok(true);
        }

        // Fast path without checking out the working tree or running
        // `cargo package --list`: when the manifest has neither `package.include`
        // nor `package.exclude` and no `.gitmodules` is present at this commit,
        // Cargo packages every non-deleted tracked file inside `package_rel_dir`
        // that does not sit inside a nested sub-crate (excluding special Cargo
        // and ignore metadata files).
        if !has_gitmodules && manifest_has_no_include_exclude(own_manifest_bytes) {
            let dirs = match nested_dirs.as_ref() {
                Some(dirs) => dirs,
                None => {
                    let loaded = repository
                        .nested_cargo_manifest_dirs_at_commit(&commit.hash, package_rel_dir)?;
                    nested_dirs.insert(loaded)
                }
            };
            let is_root_pkg = package_rel_dir.as_str().is_empty();
            let mut has_ambiguous = false;
            for file in changed_files {
                let in_own_dir = file.starts_with(package_rel_dir)
                    && !is_inside_nested_dirs(dirs, package_rel_dir, file);
                if in_own_dir {
                    if !commit.non_deleted_files.contains(file) {
                        continue;
                    }
                    // `get_package_files` always filters out Cargo-synthesized files
                    // and `Cargo.lock`, and Cargo does not package `.gitignore`.
                    if matches!(
                        file.file_name(),
                        Some(
                            ".gitignore"
                                | ".gitmodules"
                                | "Cargo.lock"
                                | ".cargo_vcs_info.json"
                                | "Cargo.toml.orig"
                        )
                    ) {
                        continue;
                    }
                    if file.file_name() == Some(".ignore") {
                        has_ambiguous = true;
                        continue;
                    }
                    return Ok(true);
                } else if !is_root_pkg
                    && file.parent().is_none_or(|p| p.as_str().is_empty())
                    && is_possible_workspace_inherited_doc(file)
                {
                    // A root-level README or LICENSE file may be inherited by a
                    // member crate via `readme.workspace` / `license-file.workspace`.
                    has_ambiguous = true;
                }
            }
            if !has_ambiguous {
                return Ok(false);
            }
        }

        let hash = commit.hash.as_str();
        ensure_checked_out(repository, checked_out_commit, hash)?;
        let repo_dir = repository.directory();
        let cache_valid = cached_package_files
            .as_ref()
            .is_some_and(|cached| package_files_unchanged(repository, package_path, hash, cached));
        if !cache_valid {
            // We run `cargo package` to get package files, which can edit files, such as `Cargo.lock`.
            // Store its path so it can be reverted after comparison.
            let cargo_lock_path = self
                .get_cargo_lock_path(repository)
                .context("failed to determine Cargo.lock path")?;
            let package_files_res = get_package_files(package_path, repository);
            if let Some(cargo_lock_path) = cargo_lock_path.as_deref() {
                // Revert any changes to `Cargo.lock`
                repository
                    .checkout(cargo_lock_path)
                    .context("cannot revert changes introduced when comparing packages")?;
            }
            let Ok(package_files) = package_files_res.inspect_err(|e| {
                debug!("failed to get package files at commit {hash}: {e:?}");
            }) else {
                *cached_package_files = None;
                // `cargo package` can fail if the package doesn't contain a Cargo.toml file yet.
                return Ok(true);
            };
            let is_root_pkg = package_rel_dir.as_str().is_empty();
            let own_manifest_packaging =
                read_manifest_packaging_fingerprint(repo_dir, own_manifest, is_root_pkg);
            *cached_package_files = Some(CachedPackageFiles {
                commit_hash: hash.to_string(),
                files: package_files,
                workspace_package_section: read_workspace_package_section(repo_dir),
                own_manifest_packaging,
            });
        }
        let cached = cached_package_files
            .as_ref()
            .expect("cached_package_files populated above");
        Ok(!cached.files.is_disjoint(changed_files))
    }
}

fn is_possible_workspace_inherited_doc(path: &Utf8Path) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.starts_with("readme")
        || lower.starts_with("license")
        || lower.starts_with("licence")
        || lower.starts_with("copying")
        || lower.starts_with("notice")
}

fn ensure_checked_out(
    repository: &Repo,
    checked_out_commit: &mut Option<String>,
    hash: &str,
) -> anyhow::Result<()> {
    if checked_out_commit.as_deref() != Some(hash) {
        repository.checkout(hash)?;
        *checked_out_commit = Some(hash.to_string());
    }
    Ok(())
}

fn manifest_has_no_include_exclude(manifest_bytes: &[u8]) -> bool {
    let Ok(raw) = std::str::from_utf8(manifest_bytes) else {
        return false;
    };
    let Ok(doc) = toml::from_str::<toml::Value>(raw) else {
        return false;
    };
    let Some(pkg) = doc.get("package") else {
        return false;
    };
    pkg.get("include").is_none() && pkg.get("exclude").is_none()
}

fn is_inside_nested_dirs(
    nested_dirs: &HashSet<Utf8PathBuf>,
    package_rel_dir: &Utf8Path,
    path: &Utf8Path,
) -> bool {
    let Ok(rel) = path.strip_prefix(package_rel_dir) else {
        return false;
    };
    let mut dir = package_rel_dir.to_path_buf();
    let mut components = rel.components().peekable();
    while let Some(comp) = components.next() {
        if components.peek().is_none() {
            break;
        }
        dir.push(comp);
        if nested_dirs.contains(&dir) {
            return true;
        }
    }
    false
}

struct CachedPackageFiles {
    commit_hash: String,
    files: HashSet<Utf8PathBuf>,
    workspace_package_section: Option<String>,
    own_manifest_packaging: Option<ManifestPackagingFingerprint>,
}

#[derive(Debug, PartialEq, Eq)]
struct ManifestPackagingFingerprint {
    package_fields: Vec<(&'static str, Option<String>)>,
    targets: Vec<(&'static str, Option<String>)>,
    workspace_exclude: Option<String>,
}

fn own_manifest_rel_path(package_rel_dir: &Utf8Path) -> Utf8PathBuf {
    if package_rel_dir.as_str().is_empty() {
        Utf8PathBuf::from("Cargo.toml")
    } else {
        package_rel_dir.join("Cargo.toml")
    }
}

/// Extract only the fields of a package's own `Cargo.toml` that can affect
/// `cargo package --list`, so dependency bumps, feature edits, and workspace
/// dependency/patch changes do not invalidate the cached file list.
fn read_manifest_packaging_fingerprint(
    repo_dir: &Utf8Path,
    own_manifest: &Utf8Path,
    is_root_pkg: bool,
) -> Option<ManifestPackagingFingerprint> {
    const PACKAGE_KEYS: &[&str] = &[
        "name",
        "edition",
        "include",
        "exclude",
        "readme",
        "license-file",
        "build",
        "autobins",
        "autoexamples",
        "autotests",
        "autobenches",
        "default-run",
    ];
    const TARGET_KEYS: &[&str] = &["lib", "bin", "example", "test", "bench"];

    let raw = fs_err::read_to_string(repo_dir.join(own_manifest)).ok()?;
    let doc: toml::Value = toml::from_str(&raw).ok()?;
    let pkg = doc.get("package")?;
    let package_fields = PACKAGE_KEYS
        .iter()
        .map(|&k| (k, pkg.get(k).map(ToString::to_string)))
        .collect();
    let targets = TARGET_KEYS
        .iter()
        .map(|&k| (k, doc.get(k).map(ToString::to_string)))
        .collect();
    let workspace_exclude = if is_root_pkg {
        doc.get("workspace")
            .and_then(|w| w.get("exclude"))
            .map(ToString::to_string)
    } else {
        None
    };
    Some(ManifestPackagingFingerprint {
        package_fields,
        targets,
        workspace_exclude,
    })
}

/// Extract the `[workspace.package]` table from the root `Cargo.toml` so
/// unrelated root manifest edits (such as `[workspace.dependencies]` or
/// `[patch.crates-io]`) do not invalidate member crates' file-list caches.
fn read_workspace_package_section(repo_dir: &Utf8Path) -> Option<String> {
    let raw = fs_err::read_to_string(repo_dir.join("Cargo.toml")).ok()?;
    let doc: toml::Value = toml::from_str(&raw).ok()?;
    let section = doc.get("workspace")?.get("package")?;
    Some(section.to_string())
}

/// Returns `true` when the set of files `cargo package --list` produces for
/// `package_path` is guaranteed to be identical at `current_hash` and
/// `cached.commit_hash`, allowing `get_package_files` to reuse its cached result.
fn package_files_unchanged(
    repository: &Repo,
    package_path: &Utf8Path,
    current_hash: &str,
    cached: &CachedPackageFiles,
) -> bool {
    let Ok(entries) = repository.diff_name_status(current_hash, &cached.commit_hash) else {
        return false;
    };
    let repo_dir = repository.directory();
    let Ok(package_rel_dir) = fs_utils::strip_prefix(package_path, repo_dir) else {
        return false;
    };
    let is_root_pkg = package_rel_dir.as_str().is_empty();
    let own_manifest = own_manifest_rel_path(package_rel_dir);
    let mut workspace_package_checked = false;
    let mut own_manifest_checked = false;
    for (status, paths) in entries {
        for path in paths {
            let file_name = path.file_name();
            if file_name == Some("Cargo.toml") {
                if path == own_manifest {
                    if !own_manifest_checked {
                        own_manifest_checked = true;
                        let current = read_manifest_packaging_fingerprint(
                            repo_dir,
                            &own_manifest,
                            is_root_pkg,
                        );
                        if current.is_none() || current != cached.own_manifest_packaging {
                            return false;
                        }
                    }
                    if is_root_pkg && !workspace_package_checked {
                        workspace_package_checked = true;
                        if read_workspace_package_section(repo_dir)
                            != cached.workspace_package_section
                        {
                            return false;
                        }
                    }
                    continue;
                }
                if path.as_str() == "Cargo.toml" {
                    if !workspace_package_checked {
                        workspace_package_checked = true;
                        if read_workspace_package_section(repo_dir)
                            != cached.workspace_package_section
                        {
                            return false;
                        }
                    }
                    continue;
                }
                // A nested sub-crate's `Cargo.toml` affects this crate's
                // file list only when the sub-crate boundary is added/removed.
                if status != "M" && path.starts_with(package_rel_dir) {
                    return false;
                }
                continue;
            }
            if matches!(file_name, Some(".gitignore" | ".ignore")) {
                let parent = path.parent().unwrap_or(Utf8Path::new(""));
                let is_ancestor = package_rel_dir.starts_with(parent);
                let is_in_own_pkg = path.starts_with(package_rel_dir)
                    && !is_inside_nested_package(repo_dir, package_rel_dir, &path);
                if is_ancestor || is_in_own_pkg {
                    return false;
                }
                continue;
            }
            if status == "M" {
                continue;
            }
            if path.starts_with(package_rel_dir) {
                if !is_inside_nested_package(repo_dir, package_rel_dir, &path) {
                    return false;
                }
            } else if cached.files.contains(&path)
                || path.parent().is_none_or(|p| p.as_str().is_empty())
            {
                return false;
            }
        }
    }
    true
}

fn is_inside_nested_package(
    repo_dir: &Utf8Path,
    package_rel_dir: &Utf8Path,
    path: &Utf8Path,
) -> bool {
    let Ok(rel) = path.strip_prefix(package_rel_dir) else {
        return false;
    };
    let mut dir = repo_dir.join(package_rel_dir);
    let mut components = rel.components().peekable();
    while let Some(comp) = components.next() {
        // Stop before the file name itself.
        if components.peek().is_none() {
            break;
        }
        dir.push(comp);
        if dir.join("Cargo.toml").exists() {
            return true;
        }
    }
    false
}

/// Check if release-plz should check the semver compatibility of the package.
/// - `run_semver_check` is true if the user wants to run the semver check.
fn should_check_semver(package: &Package, run_semver_check: bool) -> bool {
    if run_semver_check && contains_library(package) {
        let is_cargo_semver_checks_installed = semver_check::is_cargo_semver_checks_installed();
        if !is_cargo_semver_checks_installed {
            warn!(
                "cargo-semver-checks not installed, skipping semver check. For more information, see https://release-plz.dev/docs/semver-check"
            );
        }
        return is_cargo_semver_checks_installed;
    }
    false
}

fn contains_executable(package: &Package) -> bool {
    contains_target_kind(package, &TargetKind::Bin)
}

fn contains_library(package: &Package) -> bool {
    contains_target_kind(package, &TargetKind::Lib)
}

fn contains_target_kind(package: &Package, target_kind: &TargetKind) -> bool {
    // We use target `kind` because target `crate_types` contains "Bin" if the kind is "Test".
    package.targets.iter().any(|t| t.kind.contains(target_kind))
}

/// Get files that belong to the package.
/// The paths are relative to the git repo root.
fn get_package_files(
    package_path: &Utf8Path,
    repository: &Repo,
) -> anyhow::Result<HashSet<Utf8PathBuf>> {
    // Get relative path of the crate with respect to the repository because we need to compare
    // files with the git output.
    let repository_dir = fs_utils::canonicalize_utf8(repository.directory())?;

    crate::get_cargo_package_files(package_path)?
        .into_iter()
        // Filter files synthesized or copied in by `cargo package` that aren't
        // tracked inside `package_path` (such as `Cargo.toml.orig`,
        // `.cargo_vcs_info.json`, workspace-generated `Cargo.lock`, or a
        // workspace-inherited `README.md` / `LICENSE`).
        .filter(|file| {
            file != "Cargo.toml.orig" && file != ".cargo_vcs_info.json" && file != "Cargo.lock"
        })
        .filter_map(|file| {
            let file_path = package_path.join(file);
            if !file_path.exists() {
                return None;
            }
            // Normalize path to handle symbolic links correctly.
            let normalized = match fs_utils::canonicalize_utf8(&file_path) {
                Ok(p) => p,
                Err(err) => return Some(Err(err)),
            };
            let Ok(relative_path) = normalized.strip_prefix(&repository_dir) else {
                return Some(Err(anyhow::anyhow!(
                    "failed to strip {repository_dir} from {normalized}"
                )));
            };
            Some(Ok(relative_path.to_path_buf()))
        })
        .collect()
}

/// Check if commit belongs to a previous version of the package.
/// `tag_commit` is the commit hash of the tag of the previous version.
/// `published_at_commit` is the commit hash where `cargo publish` ran.
fn is_commit_too_old(
    repository: &Repo,
    tag_commit: Option<&str>,
    published_at_commit: Option<&str>,
    current_commit_hash: &str,
) -> bool {
    if let Some(tag_commit) = tag_commit.as_ref()
        && repository.is_ancestor(current_commit_hash, tag_commit)
    {
        debug!(
            "stopping looking at git history because the current commit ({}) is an ancestor of the commit ({}) tagged with the previous version.",
            current_commit_hash, tag_commit
        );
        return true;
    }

    if let Some(published_commit) = published_at_commit.as_ref()
        && repository.is_ancestor(current_commit_hash, published_commit)
    {
        debug!(
            "stopping looking at git history because the current commit ({}) is an ancestor of the commit ({}) where the previous version was published.",
            current_commit_hash, published_commit
        );
        return true;
    }
    false
}

fn pathbufs_to_check(
    package_path: &Utf8Path,
    package: &Package,
) -> anyhow::Result<Vec<Utf8PathBuf>> {
    let mut paths = vec![package_path.to_path_buf()];
    if let Some(readme_path) = crate::local_readme_override(package, package_path)? {
        paths.push(readme_path);
    }
    Ok(paths)
}

struct ChangelogRepo<'a> {
    url: &'a RepoUrl,
    forge: ForgeType,
}

/// Return the following tuple:
/// - the entire changelog (with the new entries);
/// - the new changelog entry alone
///   (i.e. changelog body update without header and footer).
fn get_changelog(
    commits: &[Commit],
    next_version: &Version,
    changelog_req: Option<ChangelogRequest>,
    old_changelog: Option<&str>,
    repo: Option<ChangelogRepo<'_>>,
    release_link: Option<&str>,
    package: &Package,
) -> anyhow::Result<(String, String)> {
    let commits: Vec<git_cliff_core::commit::Commit> =
        commits.iter().map(|c| c.to_cliff_commit()).collect();
    let mut changelog_builder = ChangelogBuilder::new(
        commits.clone(),
        next_version.to_string(),
        package.name.to_string(),
    );
    if let Some(changelog_req) = changelog_req {
        if let Some(release_date) = changelog_req.release_date {
            changelog_builder = changelog_builder.with_release_date(release_date);
        }
        if let Some(config) = changelog_req.changelog_config {
            changelog_builder = changelog_builder.with_config(config);
        }
        if let Some(link) = release_link {
            changelog_builder = changelog_builder.with_release_link(link);
        }
        if let Some(repo) = repo {
            let repo_url = repo.url;
            let remote = Remote {
                owner: repo_url.owner.clone(),
                repo: repo_url.name.clone(),
                link: repo_url.full_host(),
                contributors: get_contributors(&commits),
            };
            changelog_builder = changelog_builder.with_remote(remote);

            let pr_link = repo_url.git_pr_link_for(repo.forge);
            changelog_builder = changelog_builder.with_pr_link(pr_link);
        }
        let is_package_published = next_version != &package.version;

        let last_version = old_changelog.and_then(|old_changelog| {
            changelog_parser::last_version_from_str(old_changelog)
                .ok()
                .flatten()
        });
        if is_package_published {
            let last_version = last_version.unwrap_or(package.version.to_string());
            changelog_builder = changelog_builder.with_previous_version(last_version);
        } else if let Some(last_version) = last_version
            && let Some(old_changelog) = old_changelog
            && last_version == next_version.to_string()
        {
            // If the next version is the same as the last version of the changelog,
            // don't update the changelog (returning the old one).
            // This can happen when no version of the package was published,
            // but the changelog already contains the changes of the initial version
            // of the package (e.g. because a release PR was merged).
            return Ok((old_changelog.to_string(), String::new()));
        }
    }
    let new_changelog = changelog_builder.build();
    let changelog = match old_changelog {
        Some(old_changelog) => new_changelog.prepend(old_changelog)?,
        None => new_changelog.generate()?, // Old changelog doesn't exist.
    };
    let body_only =
        new_changelog_entry(changelog_builder).context("can't determine changelog body")?;
    Ok((changelog, body_only.unwrap_or_default()))
}

fn new_changelog_entry(changelog_builder: ChangelogBuilder) -> anyhow::Result<Option<String>> {
    changelog_builder
        .config()
        .cloned()
        .map(|c| {
            let new_config = Config {
                changelog: ChangelogConfig {
                    // If we set None, later this will be overriden with the defaults.
                    // Instead we just want the body.
                    header: Some(String::new()),
                    footer: Some(String::new()),
                    ..c.changelog
                },
                ..c
            };
            let changelog = changelog_builder.with_config(new_config).build();
            changelog.generate().map(|entry| entry.trim().to_string())
        })
        .transpose()
}

fn get_contributors(commits: &[git_cliff_core::commit::Commit]) -> Vec<RemoteContributor> {
    let mut unique_contributors = HashSet::new();
    commits
        .iter()
        .filter_map(|c| c.remote.clone())
        // Filter out duplicate contributors.
        // `insert` returns false if the contributor is already in the set.
        .filter(|remote| unique_contributors.insert(remote.username.clone()))
        .collect()
}

fn get_package_path(
    package: &Package,
    repository: &Repo,
    project_root: &Utf8Path,
) -> anyhow::Result<Utf8PathBuf> {
    let package_path = package.package_path()?;
    get_repo_path(package_path, repository, project_root)
}

fn get_repo_path(
    old_path: &Utf8Path,
    repository: &Repo,
    project_root: &Utf8Path,
) -> anyhow::Result<Utf8PathBuf> {
    let relative_path = fs_utils::strip_prefix(old_path, project_root)
        .context("error while retrieving package_path")?;
    let result_path = repository.directory().join(relative_path);

    Ok(result_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_version_is_not_added_to_changelog() {
        let commits = vec![
            Commit::new(crate::NO_COMMIT_ID.to_string(), "fix: myfix".to_string()),
            Commit::new(crate::NO_COMMIT_ID.to_string(), "simple update".to_string()),
        ];

        let next_version = Version::new(1, 1, 0);
        let changelog_req = ChangelogRequest::default();

        let old = r"## [1.1.0] - 1970-01-01

### fix bugs
- my awesomefix

### other
- complex update
";
        let new = get_changelog(
            &commits,
            &next_version,
            Some(changelog_req),
            Some(old),
            None,
            None,
            &fake_package::FakePackage::new("my_package").into(),
        )
        .unwrap();
        assert_eq!(old, new.0);
    }

    #[test]
    fn package_files_cache_invalidates_only_on_structural_changes() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(&dir);
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        let pkg = root.join("graphics/cherenkov");
        let sub = pkg.join("gpu");
        fs_err::create_dir_all(pkg.join("src")).unwrap();
        fs_err::create_dir_all(sub.join("src")).unwrap();
        fs_err::write(
            pkg.join("Cargo.toml"),
            "[package]\nname = \"cherenkov\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs_err::write(pkg.join("src/lib.rs"), "pub fn a() {}\n").unwrap();
        fs_err::write(
            sub.join("Cargo.toml"),
            "[package]\nname = \"cherenkov-gpu\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs_err::write(sub.join("src/lib.rs"), "pub fn b() {}\n").unwrap();
        repo.add_all_and_commit("init crates").unwrap();
        let c_init = repo.current_commit_hash().unwrap();

        // 1. Modifying an existing source file in the crate keeps the file list unchanged.
        fs_err::write(pkg.join("src/lib.rs"), "pub fn a() { let _ = 1; }\n").unwrap();
        repo.add_all_and_commit("modify own lib").unwrap();
        let c_mod_own = repo.current_commit_hash().unwrap();

        // 2. Adding a new file inside a nested sub-crate keeps the parent crate's file list unchanged.
        fs_err::write(sub.join("src/extra.rs"), "pub fn c() {}\n").unwrap();
        repo.add_all_and_commit("add file in nested sub-crate")
            .unwrap();
        let c_add_sub = repo.current_commit_hash().unwrap();

        // 3. Adding a new file directly inside the crate invalidates the cache.
        fs_err::write(pkg.join("src/new.rs"), "pub fn d() {}\n").unwrap();
        repo.add_all_and_commit("add file in own crate").unwrap();
        let c_add_own = repo.current_commit_hash().unwrap();

        // 4. Editing only `[dependencies]` in own Cargo.toml keeps the cache valid.
        fs_err::write(
            pkg.join("Cargo.toml"),
            "[package]\nname = \"cherenkov\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = \"1\"\n",
        )
        .unwrap();
        repo.add_all_and_commit("edit Cargo.toml dependencies")
            .unwrap();
        let c_edit_deps = repo.current_commit_hash().unwrap();

        // 5. Editing packaging fields (like `exclude`) in own Cargo.toml invalidates the cache.
        fs_err::write(
            pkg.join("Cargo.toml"),
            "[package]\nname = \"cherenkov\"\nversion = \"0.1.0\"\nexclude = [\"benches/*\"]\n\n[dependencies]\nserde = \"1\"\n",
        )
        .unwrap();
        repo.add_all_and_commit("edit Cargo.toml exclude").unwrap();
        let c_edit_packaging = repo.current_commit_hash().unwrap();

        let cached_files: HashSet<Utf8PathBuf> = [
            Utf8PathBuf::from("graphics/cherenkov/Cargo.toml"),
            Utf8PathBuf::from("graphics/cherenkov/src/lib.rs"),
        ]
        .into_iter()
        .collect();

        // 6. Editing a sibling crate's Cargo.toml or adding workflow files outside
        // the crate must not invalidate this crate's cache.
        fs_err::create_dir_all(root.join("other/src")).unwrap();
        fs_err::write(
            root.join("other/Cargo.toml"),
            "[package]\nname = \"other\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs_err::create_dir_all(root.join(".github/workflows")).unwrap();
        fs_err::write(root.join(".github/workflows/ci.yml"), "name: CI\n").unwrap();
        repo.add_all_and_commit("add sibling crate and workflow")
            .unwrap();
        let c_unrelated = repo.current_commit_hash().unwrap();

        let own_manifest = Utf8Path::new("graphics/cherenkov/Cargo.toml");
        let mk_cache = |hash: &str| {
            repo.checkout(hash).unwrap();
            CachedPackageFiles {
                commit_hash: hash.to_string(),
                files: cached_files.clone(),
                workspace_package_section: read_workspace_package_section(&root),
                own_manifest_packaging: read_manifest_packaging_fingerprint(
                    &root,
                    own_manifest,
                    false,
                ),
            }
        };

        let cache_mod_own = mk_cache(&c_mod_own);
        repo.checkout(&c_init).unwrap();
        assert!(package_files_unchanged(
            &repo,
            &pkg,
            &c_init,
            &cache_mod_own
        ));

        let cache_add_sub = mk_cache(&c_add_sub);
        repo.checkout(&c_mod_own).unwrap();
        assert!(package_files_unchanged(
            &repo,
            &pkg,
            &c_mod_own,
            &cache_add_sub
        ));

        let cache_add_own = mk_cache(&c_add_own);
        repo.checkout(&c_add_sub).unwrap();
        assert!(!package_files_unchanged(
            &repo,
            &pkg,
            &c_add_sub,
            &cache_add_own
        ));

        let cache_edit_deps = mk_cache(&c_edit_deps);
        repo.checkout(&c_add_own).unwrap();
        assert!(package_files_unchanged(
            &repo,
            &pkg,
            &c_add_own,
            &cache_edit_deps
        ));

        let cache_edit_packaging = mk_cache(&c_edit_packaging);
        repo.checkout(&c_edit_deps).unwrap();
        assert!(!package_files_unchanged(
            &repo,
            &pkg,
            &c_edit_deps,
            &cache_edit_packaging
        ));

        let cache_unrelated = mk_cache(&c_unrelated);
        repo.checkout(&c_edit_packaging).unwrap();
        assert!(package_files_unchanged(
            &repo,
            &pkg,
            &c_edit_packaging,
            &cache_unrelated
        ));
    }
}
