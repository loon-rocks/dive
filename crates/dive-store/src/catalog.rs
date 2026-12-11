use dive_core::catalog::{Catalog, CatalogError, Kind, Live, Saved, Version, Visibility};
use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

#[derive(Default)]
pub struct MemoryCatalog {
    tenants: Mutex<HashMap<String, Tenant>>,
}

#[derive(Default)]
struct Tenant {
    revision: u64,
    versions: BTreeMap<(Kind, String), Vec<Version>>,
    live: BTreeMap<(Kind, String), u64>,
    changes: Vec<(u64, Kind, String, Option<u64>)>,
}

impl Tenant {
    fn change(&mut self, kind: Kind, name: &str, version: Option<u64>) -> u64 {
        self.revision += 1;
        let key = (kind, name.to_string());
        match version {
            Some(version) => self.live.insert(key, version),
            None => self.live.remove(&key),
        };
        self.changes
            .push((self.revision, kind, name.to_string(), version));
        self.revision
    }

    fn version(&self, kind: Kind, name: &str, version: u64) -> Option<&Version> {
        self.versions
            .get(&(kind, name.to_string()))?
            .iter()
            .find(|found| found.version == version)
    }

    fn live_at(&self, revision: u64) -> Live {
        let mut pointers: BTreeMap<(Kind, String), Option<u64>> = BTreeMap::new();
        for (at, kind, name, version) in &self.changes {
            if *at <= revision {
                pointers.insert((*kind, name.clone()), *version);
            }
        }
        Live {
            revision: revision.min(self.revision),
            definitions: pointers
                .into_iter()
                .filter_map(|((kind, name), version)| self.version(kind, &name, version?).cloned())
                .collect(),
        }
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl MemoryCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    fn with<T>(&self, tenant: &str, work: impl FnOnce(&mut Tenant) -> T) -> T {
        let mut tenants = self
            .tenants
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        work(tenants.entry(tenant.to_string()).or_default())
    }
}

#[async_trait::async_trait]
impl Catalog for MemoryCatalog {
    async fn save(
        &self,
        tenant: &str,
        kind: Kind,
        name: &str,
        source: &str,
        author: &str,
    ) -> Result<Saved, CatalogError> {
        Ok(self.with(tenant, |state| {
            let versions = state.versions.entry((kind, name.to_string())).or_default();
            let version = versions.last().map_or(1, |last| last.version + 1);
            versions.push(Version {
                tenant: tenant.to_string(),
                kind,
                name: name.to_string(),
                version,
                author: author.to_string(),
                visibility: Visibility::Tenant,
                created_at: now(),
                source: source.to_string(),
            });
            let revision = state.change(kind, name, Some(version));
            Saved { version, revision }
        }))
    }

    async fn live(&self, tenant: &str) -> Result<Live, CatalogError> {
        Ok(self.with(tenant, |state| state.live_at(state.revision)))
    }

    async fn get(
        &self,
        tenant: &str,
        kind: Kind,
        name: &str,
        version: Option<u64>,
    ) -> Result<Option<Version>, CatalogError> {
        Ok(self.with(tenant, |state| {
            let version = version.or_else(|| state.live.get(&(kind, name.to_string())).copied())?;
            state.version(kind, name, version).cloned()
        }))
    }

    async fn versions(
        &self,
        tenant: &str,
        kind: Kind,
        name: &str,
    ) -> Result<Vec<Version>, CatalogError> {
        Ok(self.with(tenant, |state| {
            state
                .versions
                .get(&(kind, name.to_string()))
                .cloned()
                .unwrap_or_default()
        }))
    }

    async fn set_live(
        &self,
        tenant: &str,
        kind: Kind,
        name: &str,
        version: u64,
        _by: &str,
    ) -> Result<u64, CatalogError> {
        self.with(tenant, |state| {
            if state.version(kind, name, version).is_none() {
                return Err(CatalogError::NotFound(format!(
                    "{kind} '{name}' has no version {version}"
                )));
            }
            Ok(state.change(kind, name, Some(version)))
        })
    }

    async fn remove(
        &self,
        tenant: &str,
        kind: Kind,
        name: &str,
        _by: &str,
    ) -> Result<Option<u64>, CatalogError> {
        Ok(self.with(tenant, |state| {
            state
                .live
                .contains_key(&(kind, name.to_string()))
                .then(|| state.change(kind, name, None))
        }))
    }

    async fn at(&self, tenant: &str, revision: u64) -> Result<Live, CatalogError> {
        Ok(self.with(tenant, |state| state.live_at(revision)))
    }
}
