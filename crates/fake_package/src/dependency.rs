use cargo_metadata::{Dependency, DependencyKind};

#[derive(Clone, Debug)]
pub struct FakeDependency {
    name: String,
    kind: DependencyKind,
    req: String,
}

impl FakeDependency {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            kind: DependencyKind::Normal,
            req: "0.1.0".to_string(),
        }
    }

    /// Set the version requirement. `*` is what cargo records for a
    /// dependency declared as a bare path, which it strips from the
    /// published manifest.
    pub fn req(self, req: impl Into<String>) -> Self {
        Self {
            req: req.into(),
            ..self
        }
    }

    pub fn dev(self) -> Self {
        Self {
            kind: DependencyKind::Development,
            ..self
        }
    }
}

impl From<FakeDependency> for Dependency {
    fn from(dep: FakeDependency) -> Self {
        serde_json::from_value(serde_json::json!({
            "name": dep.name,
            "req": dep.req,
            "kind": dep.kind,
            "optional": false,
            "uses_default_features": true,
            "features": [],
        }))
        .unwrap()
    }
}
