use dive_core::agent::doc::{parse_agent_source, AgentDoc, AgentSource};
use dive_core::catalog::{
    can_see, tool_kind_of, Catalog, Kind, Policy, Principal, Shared, Target, Version,
};
use dive_core::pipeline::doc::{parse_plan_source, validate_doc, PlanDoc};
use dive_core::user_tools::{parse_tool_source, validate_tool, UserToolDoc};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Debug)]
pub struct TenantCatalog {
    pub revision: u64,
    pub tools: Vec<UserToolDoc>,
    pub plans: Vec<PlanDoc>,
    pub agents: Vec<AgentDoc>,
    pub skipped: Vec<String>,
    pub versions: HashMap<(Kind, String), u64>,
    pub target: Arc<Target>,
}

impl TenantCatalog {
    pub fn pin(&self) -> dive_core::store::CatalogPin {
        dive_core::store::CatalogPin {
            revision: self.revision,
            skipped: self.skipped.clone(),
        }
    }

    pub fn has_plan(&self, identifier: &str) -> bool {
        self.plans.iter().any(|plan| plan.identifier == identifier)
    }

    pub fn version_of(&self, kind: Kind, name: &str) -> Option<u64> {
        self.versions.get(&(kind, name.to_string())).copied()
    }
}

#[derive(Debug, Clone)]
enum Parsed {
    Plan(Box<PlanDoc>),
    Agent(Box<AgentDoc>),
    Tool(Box<UserToolDoc>),
}

type Key = (String, Kind, String, u64);

#[derive(Default)]
pub struct ParseCache {
    parsed: Mutex<HashMap<Key, Result<Parsed, String>>>,
}

impl ParseCache {
    fn parse(&self, version: &Version) -> Result<Parsed, String> {
        let key = (
            version.tenant.clone(),
            version.kind,
            version.name.clone(),
            version.version,
        );
        let mut parsed = self
            .parsed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        parsed.entry(key).or_insert_with(|| parse(version)).clone()
    }
}

pub fn parse_definition(kind: Kind, name: &str, source: &str) -> Result<(), String> {
    parse(&Version {
        tenant: String::new(),
        kind,
        name: name.to_string(),
        version: 0,
        author: String::new(),
        visibility: Default::default(),
        created_at: 0,
        source: source.to_string(),
    })
    .map(|_| ())
}

fn parse(version: &Version) -> Result<Parsed, String> {
    let (parsed, named) = match version.kind {
        Kind::Plan => {
            let doc = parse_plan_source(&version.source, &version.name)
                .map_err(|error| error.to_string())?;
            validate_doc(&doc)?;
            let named = doc.identifier.clone();
            (Parsed::Plan(Box::new(doc)), named)
        }
        Kind::Agent => {
            let mut doc = parse_agent_source(&version.source)?;
            doc.source = AgentSource::Catalog {
                version: version.version,
            };
            let named = doc.name.clone();
            (Parsed::Agent(Box::new(doc)), named)
        }
        Kind::Tool => {
            let doc = parse_tool_source(&version.source)?;
            validate_tool(&doc)?;
            let named = doc.name.clone();
            (Parsed::Tool(Box::new(doc)), named)
        }
    };
    if named != version.name {
        return Err(format!(
            "the {} file is named '{named}', not '{}'",
            version.kind, version.name
        ));
    }
    Ok(parsed)
}

pub async fn load(
    catalog: Arc<dyn Catalog>,
    cache: &ParseCache,
    principal: Principal,
    shared: Shared,
    policy: Policy,
) -> anyhow::Result<TenantCatalog> {
    let live = catalog.live(&principal.tenant).await?;
    let mut tenant = TenantCatalog {
        revision: live.revision,
        tools: Vec::new(),
        plans: Vec::new(),
        agents: Vec::new(),
        skipped: Vec::new(),
        versions: HashMap::new(),
        target: Arc::new(Target {
            catalog,
            principal: principal.clone(),
            shared: shared.clone(),
            policy: policy.clone(),
        }),
    };
    for version in live
        .definitions
        .iter()
        .filter(|version| can_see(&principal, version))
    {
        let label = format!("{} '{}' v{}", version.kind, version.name, version.version);
        if let Some(problem) = shared.refusal(version.kind, &version.name) {
            tenant.skipped.push(format!("{label}: {problem}"));
            continue;
        }
        let parsed = cache.parse(version);
        if parsed.is_ok() {
            tenant
                .versions
                .insert((version.kind, version.name.clone()), version.version);
        }
        match parsed {
            Err(problem) => tenant.skipped.push(format!("{label}: {problem}")),
            Ok(Parsed::Plan(doc)) => tenant.plans.push(*doc),
            Ok(Parsed::Agent(doc)) => tenant.agents.push(*doc),
            Ok(Parsed::Tool(doc)) => match policy.refusal(tool_kind_of(&doc.kind)) {
                Some(problem) => tenant.skipped.push(format!("{label}: {problem}")),
                None => tenant.tools.push(*doc),
            },
        }
    }
    Ok(tenant)
}
