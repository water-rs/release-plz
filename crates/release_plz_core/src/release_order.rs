use std::collections::HashSet;

use cargo_metadata::semver::VersionReq;
use cargo_metadata::{Dependency, DependencyKind, Package};
use tracing::debug;

/// Return packages in an order they can be released.
/// In the result, the packages are placed after all their dependencies.
/// Return an error if a circular dependency is detected.
pub fn release_order<'a>(packages: &'a [&Package]) -> anyhow::Result<Vec<&'a Package>> {
    let mut order = vec![];
    let mut passed = vec![];
    let droppable = cyclic_dev_edges(packages);
    for p in packages {
        release_order_inner(packages, p, &mut order, &mut passed, &droppable)?;
    }
    debug!(
        "Release order: {:?}",
        order.iter().map(|p| &p.name).collect::<Vec<_>>()
    );
    Ok(order)
}

/// The `passed` argument is used to track packages that you already visited to
/// detect circular dependencies.
fn release_order_inner<'a>(
    packages: &[&'a Package],
    pkg: &'a Package,
    order: &mut Vec<&'a Package>,
    passed: &mut Vec<&'a Package>,
    droppable: &HashSet<(String, String)>,
) -> anyhow::Result<()> {
    if is_package_in(pkg, order) {
        return Ok(());
    }
    passed.push(pkg);

    for edge in release_edges(pkg, packages) {
        if droppable.contains(&(pkg.name.to_string(), edge.dep.name.to_string())) {
            debug!(
                "ignoring the dev-dependency {} -> {}: it closes a cycle",
                pkg.name, edge.dep.name
            );
            continue;
        }
        anyhow::ensure!(
            !is_package_in(edge.dep, passed),
            "Circular dependency detected: {} -> {}",
            edge.dep.name,
            pkg.name,
        );
        release_order_inner(packages, edge.dep, order, passed, droppable)?;
    }

    order.push(pkg);
    passed.clear();
    Ok(())
}

/// Return the dependencies of `pkg` that are part of `packages` and must be
/// released before it. These are the same edges that [`release_order`] walks.
pub(crate) fn release_deps<'a>(pkg: &'a Package, packages: &[&'a Package]) -> Vec<&'a Package> {
    release_edges(pkg, packages)
        .into_iter()
        .map(|edge| edge.dep)
        .collect()
}

/// One ordering edge: the package that has to be released before `pkg`, and
/// whether a dev-dependency is the only reason for it.
struct ReleaseEdge<'a> {
    dep: &'a Package,
    dev_only: bool,
}

/// Return the ordering edges out of `pkg`: one per package of `packages` that
/// has to be released before it.
fn release_edges<'a>(pkg: &'a Package, packages: &[&'a Package]) -> Vec<ReleaseEdge<'a>> {
    let mut edges: Vec<ReleaseEdge<'a>> = vec![];
    for d in &pkg.dependencies {
        if !should_dep_be_released_before(d, pkg) {
            continue;
        }
        let Some(dep) = packages
            .iter()
            .find(|p| {
                d.name == *p.name
                  // Exclude the current package.
                  && p.name != pkg.name
            })
            .copied()
        else {
            continue;
        };
        let dev_only = d.kind == DependencyKind::Development && !is_dep_in_features(pkg, &d.name);
        // The same package can be both a normal and a dev-dependency. A
        // normal edge cannot be dropped, so it wins.
        match edges.iter_mut().find(|e| e.dep.name == dep.name) {
            Some(existing) => existing.dev_only &= dev_only,
            None => edges.push(ReleaseEdge { dep, dev_only }),
        }
    }
    edges
}

/// Return the dev-dependency edges that close a cycle, as
/// `(package, dependency)` name pairs.
///
/// A dev-dependency may legally point back at a package that depends on it,
/// and no release order satisfies such a cycle. Dropping those edges keeps
/// the wave working exactly as it did when every dev-dependency was ignored,
/// while the rest of them still order the wave.
fn cyclic_dev_edges(packages: &[&Package]) -> HashSet<(String, String)> {
    let mut cyclic = HashSet::new();
    for pkg in packages {
        for edge in release_edges(pkg, packages) {
            if edge.dev_only && reaches(edge.dep, pkg, packages) {
                cyclic.insert((pkg.name.to_string(), edge.dep.name.to_string()));
            }
        }
    }
    cyclic
}

/// Return true when `from` reaches `to` through the ordering edges.
fn reaches(from: &Package, to: &Package, packages: &[&Package]) -> bool {
    let mut seen: HashSet<String> = HashSet::new();
    let mut stack = vec![from];
    while let Some(pkg) = stack.pop() {
        if pkg.name == to.name {
            return true;
        }
        if !seen.insert(pkg.name.to_string()) {
            continue;
        }
        for edge in release_edges(pkg, packages) {
            stack.push(edge.dep);
        }
    }
    false
}

/// Return true if the package is part of a packages array.
/// This function exists because `package.contains(pkg)` is expensive,
/// because it compares the whole package struct.
fn is_package_in(pkg: &Package, packages: &[&Package]) -> bool {
    packages.iter().any(|p| p.name == pkg.name)
}

/// Check if the dependency is enabled in features.
fn is_dep_in_features(pkg: &Package, dep: &str) -> bool {
    pkg.features
        // Discard features name.
        .values()
        // Any feature contains the dependency in the format `dep/feature`.
        .any(|enabled_features| {
            enabled_features
                .iter()
                .filter_map(|feature| feature.split_once('/').map(|split| split.0))
                .any(|enabled_dependency| enabled_dependency == dep)
        })
}

/// Check if the dependency should be released before the current package.
fn should_dep_be_released_before(dep: &Dependency, pkg: &Package) -> bool {
    let kind_requires_it = match dep.kind {
        DependencyKind::Normal | DependencyKind::Build => true,
        // `cargo package` resolves dev-dependencies too: the `Cargo.lock` it
        // writes into the `.crate` has to name a version that exists in the
        // registry, so packaging fails outright while a dev-dependency's
        // requirement is unpublished. Cargo drops a dev-dependency from the
        // published manifest only when it carries no version requirement at
        // all, which is what a bare path declaration records.
        DependencyKind::Development => dep.req != VersionReq::STAR,
        _ => false,
    };
    kind_requires_it
      // `cargo-publish` also compiles a crate that a feature enables, even
      // when it appears only among the dev-dependencies.
      || is_dep_in_features(pkg, &dep.name)
}

#[cfg(test)]
mod tests {
    use fake_package::{FakeDependency, FakePackage};

    use super::*;
    use crate::publishable_packages_from_manifest;

    // Test the package release order in the release-plz workspace itself.
    #[test]
    fn workspace_release_order_is_correct() {
        let public_packages = publishable_packages_from_manifest("../../Cargo.toml").unwrap();
        let pkgs = &public_packages.iter().collect::<Vec<_>>();
        assert_eq!(
            order(pkgs),
            [
                "cargo_utils",
                "git_cmd",
                "test_logs",
                "next_version",
                "release_plz_core",
                "release-plz"
            ]
        );
    }

    /// Package
    fn pkg(name: &str, deps: &[FakeDependency]) -> Package {
        FakePackage::new(name)
            .with_dependencies(deps.to_vec())
            .into()
    }

    /// Dependency
    fn dep(name: &str) -> FakeDependency {
        FakeDependency::new(name)
    }

    /// Development dependency
    fn dev_dep(name: &str) -> FakeDependency {
        FakeDependency::new(name).dev()
    }

    fn order<'a>(pkgs: &'a [&'a Package]) -> Vec<&'a str> {
        release_order(pkgs)
            .unwrap()
            .iter()
            .map(|p| p.name.as_str())
            .collect()
    }

    // Diagrams created with https://asciiflow.com/

    /// A─►B
    #[test]
    fn single_package_is_returned() {
        let pkgs = [&pkg("a", &[dep("b")])];
        assert_eq!(order(&pkgs), ["a"]);
    }

    /// ┌──┐
    /// │  ▼
    /// A  B
    /// ▲  │
    /// └──┘
    #[test]
    fn two_packages_cycle_is_detected() {
        let pkgs = [&pkg("a", &[dep("b")]), &pkg("b", &[dep("a")])];
        expect_test::expect!["Circular dependency detected: a -> b"]
            .assert_eq(&release_order(&pkgs).unwrap_err().to_string());
    }

    /// ┌──┐
    /// │  ▼
    /// A  B (dev dependency)
    /// ▲  │
    /// └──┘
    #[test]
    fn two_packages_dev_cycle_is_ok() {
        let pkgs = [&pkg("a", &[dev_dep("b")]), &pkg("b", &[dep("a")])];
        assert_eq!(order(&pkgs), ["a", "b"]);

        // check if the order of the vector matters.
        let pkgs = [&pkg("b", &[dep("a")]), &pkg("a", &[dev_dep("b")])];
        assert_eq!(order(&pkgs), ["a", "b"]);
    }

    /// A──►B (dev dependency, with a version requirement)
    ///
    /// `cargo package` resolves dev-dependencies, so B's version has to be on
    /// the registry before A can be packaged.
    #[test]
    fn versioned_dev_dependency_is_released_first() {
        let pkgs = [&pkg("a", &[dev_dep("b")]), &pkg("b", &[])];
        assert_eq!(order(&pkgs), ["b", "a"]);

        // check if the order of the vector matters.
        let pkgs = [&pkg("b", &[]), &pkg("a", &[dev_dep("b")])];
        assert_eq!(order(&pkgs), ["b", "a"]);
    }

    /// A──►B (dev dependency, declared as a bare path)
    ///
    /// Cargo strips a dev-dependency with no version requirement from the
    /// published manifest, so it does not have to be released first.
    #[test]
    fn dev_dependency_without_a_version_requirement_does_not_order() {
        let pkgs = [&pkg("a", &[dev_dep("b").req("*")]), &pkg("b", &[dep("a")])];
        assert_eq!(order(&pkgs), ["a", "b"]);
    }

    /// ┌─────┐
    /// ▼     │
    /// A────►B
    /// │     ▲
    /// └─►C──┘
    #[test]
    fn three_packages_cycle_is_detected() {
        let pkgs = [
            &pkg("a", &[dep("b")]),
            &pkg("a", &[dep("c")]),
            &pkg("b", &[dep("a")]),
            &pkg("c", &[dep("b")]),
        ];
        expect_test::expect!["Circular dependency detected: a -> b"]
            .assert_eq(&release_order(&pkgs).unwrap_err().to_string());
    }

    /// A────►C
    /// │     ▲
    /// └─►B──┘
    #[test]
    fn three_packages_are_ordered() {
        let pkgs = [
            &pkg("a", &[dep("b")]),
            &pkg("b", &[dep("c")]),
            &pkg("c", &[]),
        ];
        assert_eq!(order(&pkgs), ["c", "b", "a"]);
    }

    /// ┌──┐
    /// │  ▼
    /// A  B (dev dependency)
    /// ▲  │
    /// └──┘
    #[test]
    fn two_packages_dev_cycle_with_package_in_features_is_detected() {
        let mut a = pkg("a", &[dev_dep("b")]);
        a.features = [("my_feat".to_string(), vec!["b/feat".to_string()])].into();
        let pkgs = [&a, &pkg("b", &[dep("a")])];
        expect_test::expect!["Circular dependency detected: a -> b"]
            .assert_eq(&release_order(&pkgs).unwrap_err().to_string());
    }

    /// ┌──┐
    /// │  ▼
    /// A  B (dev dependency)
    /// ▲  │
    /// └──┘
    #[test]
    fn two_packages_dev_cycle_with_random_feature_is_ok() {
        let mut a = pkg("a", &[dev_dep("b")]);
        a.features = [(
            "my_feat".to_string(),
            vec!["b".to_string(), "rand/b".to_string()],
        )]
        .into();
        let pkgs = [&a, &pkg("b", &[dep("a")])];
        assert_eq!(order(&pkgs), ["a", "b"]);
    }
}
