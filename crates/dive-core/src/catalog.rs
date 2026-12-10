use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Plan,
    Agent,
    Tool,
}

impl Kind {
    pub const ALL: [Kind; 3] = [Kind::Plan, Kind::Agent, Kind::Tool];

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Plan => "plan",
            Kind::Agent => "agent",
            Kind::Tool => "tool",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == text)
    }

    pub fn format(self) -> crate::format::Kind {
        match self {
            Kind::Plan => crate::format::Kind::Plan,
            Kind::Agent => crate::format::Kind::Agent,
            Kind::Tool => crate::format::Kind::Tool,
        }
    }
}

impl std::fmt::Display for Kind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    #[default]
    Tenant,
}

impl Visibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Visibility::Tenant => "tenant",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "tenant" => Some(Visibility::Tenant),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    pub tenant: String,
    pub sub: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Version {
    pub tenant: String,
    pub kind: Kind,
    pub name: String,
    pub version: u64,
    pub author: String,
    pub visibility: Visibility,
    pub created_at: i64,
    pub source: String,
}

pub fn can_see(principal: &Principal, version: &Version) -> bool {
    match version.visibility {
        Visibility::Tenant => principal.tenant == version.tenant,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Live {
    pub revision: u64,
    pub definitions: Vec<Version>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Saved {
    pub version: u64,
    pub revision: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error("{0}")]
    NotFound(String),
    #[error("catalog error: {0}")]
    Store(String),
}

#[async_trait]
pub trait Catalog: Send + Sync {
    async fn save(
        &self,
        tenant: &str,
        kind: Kind,
        name: &str,
        source: &str,
        author: &str,
    ) -> Result<Saved, CatalogError>;
    async fn live(&self, tenant: &str) -> Result<Live, CatalogError>;
    async fn get(
        &self,
        tenant: &str,
        kind: Kind,
        name: &str,
        version: Option<u64>,
    ) -> Result<Option<Version>, CatalogError>;
    async fn versions(
        &self,
        tenant: &str,
        kind: Kind,
        name: &str,
    ) -> Result<Vec<Version>, CatalogError>;
    async fn set_live(
        &self,
        tenant: &str,
        kind: Kind,
        name: &str,
        version: u64,
        by: &str,
    ) -> Result<u64, CatalogError>;
    async fn remove(
        &self,
        tenant: &str,
        kind: Kind,
        name: &str,
        by: &str,
    ) -> Result<Option<u64>, CatalogError>;
    async fn at(&self, tenant: &str, revision: u64) -> Result<Live, CatalogError>;
}

pub const NAME_TAKEN: &str = "name_taken";

pub const KIND_NOT_ALLOWED: &str = "tool_kind_not_allowed";

#[derive(Debug, Clone, Default)]
pub struct Policy {
    pub tool_kinds: Option<Vec<String>>,
}

impl Policy {
    pub fn allows(&self, tool_kind: &str) -> bool {
        self.tool_kinds
            .as_ref()
            .is_none_or(|kinds| kinds.iter().any(|kind| kind == tool_kind))
    }

    pub fn refusal(&self, tool_kind: &str) -> Option<String> {
        (!self.allows(tool_kind))
            .then(|| format!("this deployment doesn't let tenants save {tool_kind} tools"))
    }
}

#[derive(Debug, Clone, Default)]
pub struct Shared {
    pub names: BTreeSet<(Kind, String)>,
}

impl Shared {
    pub fn insert(&mut self, kind: Kind, name: impl Into<String>) {
        self.names.insert((kind, name.into()));
    }

    pub fn has(&self, kind: Kind, name: &str) -> bool {
        self.names.contains(&(kind, name.to_string()))
    }

    pub fn refusal(&self, kind: Kind, name: &str) -> Option<String> {
        self.has(kind, name).then(|| {
            format!("the deployment already has a {kind} named '{name}'; pick another name")
        })
    }
}

pub struct Target {
    pub catalog: Arc<dyn Catalog>,
    pub principal: Principal,
    pub shared: Shared,
    pub policy: Policy,
}

impl std::fmt::Debug for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Target")
            .field("principal", &self.principal)
            .finish_non_exhaustive()
    }
}

impl Target {
    pub fn refusal(&self, kind: Kind, name: &str, tool_kind: Option<&str>) -> Option<Value> {
        if let Some(problem) = self.shared.refusal(kind, name) {
            return Some(json!({"error": NAME_TAKEN, "problems": [problem]}));
        }
        let problem = tool_kind.and_then(|tool_kind| self.policy.refusal(tool_kind))?;
        Some(json!({"error": KIND_NOT_ALLOWED, "problems": [problem]}))
    }

    pub async fn save(&self, kind: Kind, name: &str, source: &str) -> Result<Saved, CatalogError> {
        self.catalog
            .save(
                &self.principal.tenant,
                kind,
                name,
                &crate::pipeline::stamped(source, kind.format()),
                &self.principal.sub,
            )
            .await
    }
}

pub fn tool_kind_of(kind: &crate::user_tools::ToolKind) -> &'static str {
    use crate::user_tools::ToolKind;
    match kind {
        ToolKind::Exec { .. } => "exec",
        ToolKind::Prompt { .. } => "prompt",
        ToolKind::Reshape { .. } => "reshape",
        ToolKind::Image { .. } => "image",
        ToolKind::Http { .. } => "http",
        ToolKind::Decision { .. } => "decision",
    }
}
