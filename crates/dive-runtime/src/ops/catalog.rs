use crate::runtime::Runtime;
use dive_core::agent::doc::{global_fragments, parse_agent_source, validate_doc as agent_problems};
use dive_core::catalog::{can_see, tool_kind_of, CatalogError, Kind, Principal, Saved, Version};
use dive_core::pipeline::authoring::plan_problems;
use dive_core::pipeline::doc::parse_plan_source;
use dive_core::pipeline::stamped;
use dive_core::user_tools::parse_tool_source;
use serde::Serialize;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum CatalogFailure {
    #[error("this deployment has no tenant catalog; set [catalog].backend")]
    NoCatalog,
    #[error("{0}")]
    NotFound(String),
    #[error("the {kind} file has problems")]
    Invalid { kind: Kind, problems: Vec<String> },
    #[error("{0}")]
    NameTaken(String),
    #[error("{0}")]
    KindNotAllowed(String),
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl From<CatalogError> for CatalogFailure {
    fn from(error: CatalogError) -> Self {
        match error {
            CatalogError::NotFound(message) => Self::NotFound(message),
            CatalogError::Store(message) => Self::Internal(anyhow::anyhow!(message)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Definition {
    pub kind: Kind,
    pub name: String,
    pub version: u64,
    pub author: String,
    pub visibility: &'static str,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

impl Definition {
    fn of(version: Version, with_source: bool) -> Self {
        Self {
            kind: version.kind,
            name: version.name,
            version: version.version,
            author: version.author,
            visibility: version.visibility.as_str(),
            created_at: chrono::DateTime::from_timestamp_millis(version.created_at)
                .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
                .unwrap_or_default(),
            source: with_source.then_some(version.source),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Listing {
    pub revision: u64,
    pub definitions: Vec<Definition>,
}

fn catalog(runtime: &Runtime) -> Result<Arc<dyn dive_core::catalog::Catalog>, CatalogFailure> {
    runtime.catalog().ok_or(CatalogFailure::NoCatalog)
}

fn missing(kind: Kind, name: &str) -> CatalogFailure {
    CatalogFailure::NotFound(format!("the tenant has no {kind} named '{name}'"))
}

pub async fn list(
    runtime: &Runtime,
    principal: &Principal,
    kind: Option<Kind>,
) -> Result<Listing, CatalogFailure> {
    let live = catalog(runtime)?.live(&principal.tenant).await?;
    Ok(Listing {
        revision: live.revision,
        definitions: live
            .definitions
            .into_iter()
            .filter(|version| can_see(principal, version))
            .filter(|version| kind.is_none_or(|kind| kind == version.kind))
            .map(|version| Definition::of(version, false))
            .collect(),
    })
}

pub async fn show(
    runtime: &Runtime,
    principal: &Principal,
    kind: Kind,
    name: &str,
    version: Option<u64>,
) -> Result<Definition, CatalogFailure> {
    let found = catalog(runtime)?
        .get(&principal.tenant, kind, name, version)
        .await?
        .filter(|found| can_see(principal, found));
    match (found, version) {
        (Some(found), _) => Ok(Definition::of(found, true)),
        (None, Some(version)) => Err(CatalogFailure::NotFound(format!(
            "the tenant's {kind} '{name}' has no version {version}"
        ))),
        (None, None) => Err(missing(kind, name)),
    }
}

pub async fn versions(
    runtime: &Runtime,
    principal: &Principal,
    kind: Kind,
    name: &str,
) -> Result<Vec<Definition>, CatalogFailure> {
    let versions: Vec<Definition> = catalog(runtime)?
        .versions(&principal.tenant, kind, name)
        .await?
        .into_iter()
        .filter(|version| can_see(principal, version))
        .map(|version| Definition::of(version, false))
        .collect();
    if versions.is_empty() {
        return Err(missing(kind, name));
    }
    Ok(versions)
}

fn invalid(kind: Kind, problems: Vec<String>) -> CatalogFailure {
    CatalogFailure::Invalid { kind, problems }
}

fn named(kind: Kind, found: &str, name: &str) -> Result<(), CatalogFailure> {
    if found == name {
        return Ok(());
    }
    Err(invalid(
        kind,
        vec![format!("the file names the {kind} '{found}', not '{name}'")],
    ))
}

async fn checked(
    runtime: &Arc<Runtime>,
    principal: &Principal,
    kind: Kind,
    name: &str,
    source: &str,
) -> Result<(), CatalogFailure> {
    match kind {
        Kind::Tool => {
            let doc = parse_tool_source(source).map_err(|problem| invalid(kind, vec![problem]))?;
            dive_core::user_tools::validate_tool(&doc)
                .map_err(|problem| invalid(kind, vec![problem]))?;
            named(kind, &doc.name, name)?;
            if doc.generated.is_some() {
                return Err(invalid(
                    kind,
                    vec!["only a generator sets `generated`; drop it from the tool file".into()],
                ));
            }
            if let Some(problem) = runtime.catalog_policy().refusal(tool_kind_of(&doc.kind)) {
                return Err(CatalogFailure::KindNotAllowed(problem));
            }
        }
        Kind::Agent => {
            let doc = parse_agent_source(source).map_err(|problem| invalid(kind, vec![problem]))?;
            named(kind, &doc.name, name)?;
            let fragments = global_fragments();
            let names: Vec<&str> = fragments.keys().copied().collect();
            let problems = agent_problems(&doc, &names);
            if !problems.is_empty() {
                return Err(invalid(kind, problems));
            }
        }
        Kind::Plan => {
            let doc = parse_plan_source(source, name)
                .map_err(|error| invalid(kind, vec![error.to_string()]))?;
            dive_core::pipeline::doc::validate_doc(&doc)
                .map_err(|problem| invalid(kind, vec![problem]))?;
            named(kind, &doc.identifier, name)?;
            let view = runtime
                .for_tenant(&principal.tenant, &principal.sub)
                .await?;
            let others: Vec<_> = view
                .plan_docs()
                .docs
                .into_iter()
                .filter(|other| other.identifier != doc.identifier)
                .collect();
            let tools = view.tool_catalog(&others)?;
            let problems: Vec<String> = plan_problems(&doc, &others, Some(&tools))
                .into_iter()
                .filter(|problem| !problem.starts_with("note: "))
                .collect();
            if !problems.is_empty() {
                return Err(invalid(kind, problems));
            }
        }
    }
    Ok(())
}

pub async fn save(
    runtime: &Arc<Runtime>,
    principal: &Principal,
    kind: Kind,
    name: &str,
    source: &str,
) -> Result<Saved, CatalogFailure> {
    let catalog = catalog(runtime)?;
    if let Some(problem) = runtime.shared_names()?.refusal(kind, name) {
        return Err(CatalogFailure::NameTaken(problem));
    }
    checked(runtime, principal, kind, name, source).await?;
    let format = match kind {
        Kind::Plan => dive_core::format::Kind::Plan,
        Kind::Agent => dive_core::format::Kind::Agent,
        Kind::Tool => dive_core::format::Kind::Tool,
    };
    Ok(catalog
        .save(
            &principal.tenant,
            kind,
            name,
            &stamped(source, format),
            &principal.sub,
        )
        .await?)
}

pub async fn set_live(
    runtime: &Runtime,
    principal: &Principal,
    kind: Kind,
    name: &str,
    version: u64,
) -> Result<u64, CatalogFailure> {
    Ok(catalog(runtime)?
        .set_live(&principal.tenant, kind, name, version, &principal.sub)
        .await?)
}

pub async fn remove(
    runtime: &Runtime,
    principal: &Principal,
    kind: Kind,
    name: &str,
) -> Result<u64, CatalogFailure> {
    catalog(runtime)?
        .remove(&principal.tenant, kind, name, &principal.sub)
        .await?
        .ok_or_else(|| missing(kind, name))
}
