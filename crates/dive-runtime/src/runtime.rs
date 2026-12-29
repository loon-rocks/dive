//! Shared wiring: config → providers → MCP registry → store → agent.

use anyhow::{Context, Result};
use dive_core::agent::conversation::Conversation;
use dive_core::pipeline::{doc::LoadedPlans, ExecutionGate, Interlocutor, Pipeline, ToolCatalog};
use dive_core::store::{Page, SessionFilter, SessionKind, SessionMeta};
use dive_core::toolbox::AgentToolbox;
use dive_core::usage::UsageLedger;
use dive_core::user_tools::UserToolRegistry;
use dive_core::{CompositeRegistry, EventSink, Store, ToolRegistry};
use dive_llm::ModelRouter;
use dive_mcp::McpManager;
use dive_store::{FileStore, MemoryStore, RecordingRegistry};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The interactive hooks a host can hand a [`Pipeline`]. Both are
/// optional and independent: `dive plan run` on a terminal installs an
/// interlocutor and no gate, the workbench installs both, and CI installs
/// neither.
#[derive(Default, Clone)]
pub struct PipelineHooks {
    pub gate: Option<Arc<dyn ExecutionGate>>,
    pub interlocutor: Option<Arc<dyn Interlocutor>>,
    pub cancel: Option<crate::cancel::CancelHandle>,
}

pub struct Runtime {
    pub config: dive_config::Config,
    pub registry: Arc<McpManager>,
    files: Arc<dyn dive_core::files::BlobStore>,
    router: Arc<ModelRouter>,
    /// The router's process-wide meter. Each run reports its own usage
    /// through [`Run::usage`](dive_core::run::Run::usage); this ledger keeps
    /// only calls made outside any run.
    pub usage: Arc<UsageLedger>,
    /// One warning per skipped plan file per command, even though several
    /// components (pipeline, toolbox, commands) each load the catalog.
    plans_warned: std::sync::atomic::AtomicBool,
    drafted: Arc<dive_core::pipeline::Drafted>,
    pub packs: Arc<crate::packs::InstalledPacks>,
    options: RuntimeOptions,
    project: Option<String>,
    root: Option<std::path::PathBuf>,
    identity: std::sync::OnceLock<dive_core::run::Identity>,
    origin: std::sync::OnceLock<crate::identity::RunOrigin>,
    workspace: Workspace,
    workspace_root: PathBuf,
    postgres: Arc<std::sync::OnceLock<Arc<dive_store::PgStore>>>,
    catalog: Option<Arc<dyn dive_core::catalog::Catalog>>,
    parse_cache: Arc<crate::tenant::ParseCache>,
    tenant: Option<Arc<crate::tenant::TenantCatalog>>,
}

impl Runtime {
    pub fn model_kind_of(&self, role: &str) -> Option<dive_config::ModelKind> {
        self.router.kind_of_role(role)
    }

    pub fn open(workspace: &Workspace, options: RuntimeOptions) -> Result<Self> {
        let loaded = match options.mode {
            Mode::Local => load_config(workspace)?,
            Mode::Serve => load_serve_config(workspace)?,
        };
        let packs = load_packs(&loaded)?;
        let root = (!workspace.is_global()).then(|| absolute_root(workspace));
        Ok(Self::with_packs(loaded.config, packs, options)?
            .on_workspace(workspace)
            .in_project(workspace.project())
            .in_root(root)
            .signing_in_for(workspace)
            .rooted())
    }

    fn rooted(self) -> Self {
        self.registry.use_root(self.workspace_dir());
        self
    }

    pub fn in_root(mut self, root: Option<std::path::PathBuf>) -> Self {
        self.root = root;
        self
    }

    pub fn signing_in_for(self, workspace: &Workspace) -> Self {
        self.registry.use_sign_ins(workspace_sign_ins(workspace));
        self
    }

    pub fn on_workspace(mut self, workspace: &Workspace) -> Self {
        self.workspace_root = absolute_root(workspace);
        self.workspace = workspace.clone();
        self.drafted = Arc::new(self.build_drafted());
        self
    }

    pub fn mode(&self) -> Mode {
        self.options.mode
    }

    pub fn serve_run(
        &self,
        user: &str,
        tenant: &str,
        token: Option<dive_core::run::RunToken>,
        events: Arc<dyn EventSink>,
    ) -> std::result::Result<Arc<dive_core::run::Run>, crate::identity::IdentityError> {
        let identity = crate::identity::serve(&self.config.identity, user, tenant)?;
        let run = dive_core::run::Run::new(identity, events);
        Ok(Arc::new(match token {
            Some(token) => run.with_token(token),
            None => run,
        }))
    }

    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub fn agent_dirs(&self) -> Vec<PathBuf> {
        match self.mode() {
            Mode::Local => self.workspace.agent_dirs(),
            Mode::Serve => dive_core::agent::doc::agent_dirs(
                Some(&self.workspace.root().join(dive_config::legacy::PROJECT_DIR)),
                None,
            ),
        }
    }

    fn layer_paths(&self, paths: &[PathBuf]) -> Vec<PathBuf> {
        paths
            .iter()
            .filter(|path| self.mode() == Mode::Local || self.in_workspace(path))
            .map(|path| self.rebased(path))
            .collect()
    }

    fn in_workspace(&self, path: &Path) -> bool {
        let path = dive_config::expand_tilde(path);
        path.is_relative()
            || path.starts_with(self.workspace.root())
            || path.starts_with(&self.workspace_root)
    }

    fn rebased(&self, path: &Path) -> PathBuf {
        let path = dive_config::expand_tilde(path);
        let root = self.workspace.root();
        if path.is_relative() && root != Path::new(".") {
            root.join(path.strip_prefix(".").unwrap_or(&path))
        } else {
            path
        }
    }

    fn build_drafted(&self) -> dive_core::pipeline::Drafted {
        let tool_dirs = self.tool_dirs();
        let agent_dirs = self.agent_dirs();
        let drafted = dive_core::pipeline::Drafted::new(
            tool_dirs.first().cloned(),
            agent_dirs.first().cloned(),
        )
        .with_tool_dirs(tool_dirs)
        .with_agent_dirs(agent_dirs)
        .with_workspace(self.workspace_root.clone())
        .with_pack_sources(
            self.packs
                .tool_docs()
                .into_iter()
                .map(|(source, _)| source)
                .collect(),
        )
        .with_secrets(Arc::new(
            dive_core::secrets::in_project(self.config.project.id.clone())
                .isolated(self.config.project.isolate),
        ))
        .with_token_origins(self.config.http.token_origins.clone());
        match (self.mode(), &self.tenant) {
            (Mode::Local, _) => drafted,
            (Mode::Serve, Some(tenant)) => drafted
                .with_catalog(tenant.target.clone())
                .with_clean_env(true),
            (Mode::Serve, None) => drafted.without_drafting().with_clean_env(true),
        }
    }

    pub fn in_project(mut self, project: Option<String>) -> Self {
        self.project = project;
        self
    }

    pub fn project(&self) -> Option<&str> {
        self.project.as_deref()
    }

    /// Build a runtime over an already-resolved config.
    ///
    /// The MCP server uses this to serve a *deliberately narrowed* config —
    /// see `mcp_server::project`.
    pub fn with_packs(
        config: dive_config::Config,
        packs: crate::packs::InstalledPacks,
        options: RuntimeOptions,
    ) -> Result<Self> {
        let router = ModelRouter::from_config(&config)?;
        Self::with_router(config, packs, options, router)
    }

    pub fn with_router(
        config: dive_config::Config,
        packs: crate::packs::InstalledPacks,
        options: RuntimeOptions,
        router: ModelRouter,
    ) -> Result<Self> {
        let loaded = dive_config::LoadedConfig {
            config,
            sources: Vec::new(),
            layers: Vec::new(),
            pack_layers: Vec::new(),
        };
        // The meter has to be installed before anything resolves a provider —
        // resolution is when providers get wrapped, so a meter added later
        // would silently miss whatever was already handed out.
        let usage = Arc::new(
            UsageLedger::new(loaded.config.pricing.clone())
                .with_content_capture(options.capture_content),
        );
        let files = crate::files::open(&loaded.config, storage_backend(&loaded.config, &options)?);
        let router = router
            .with_meter(usage.clone())
            .with_image_source(Arc::new(dive_core::files::FileImages(files.clone())));
        let registry = Arc::new(
            McpManager::new(loaded.config.mcp.clone())
                .with_files(files.clone())
                .with_sign_ins(system_sign_ins(None).isolated(loaded.config.project.isolate)),
        );
        let workspace = Workspace::current();
        let mut runtime = Self {
            config: loaded.config,
            registry,
            files,
            router: Arc::new(router),
            usage,
            plans_warned: std::sync::atomic::AtomicBool::new(false),
            drafted: Arc::new(dive_core::pipeline::Drafted::default()),
            packs: Arc::new(packs),
            options,
            project: None,
            root: None,
            identity: std::sync::OnceLock::new(),
            origin: std::sync::OnceLock::new(),
            workspace_root: absolute_root(&workspace),
            workspace,
            postgres: Arc::default(),
            catalog: None,
            parse_cache: Arc::default(),
            tenant: None,
        };
        runtime.catalog = runtime.open_catalog()?;
        runtime.drafted = Arc::new(runtime.build_drafted());
        Ok(runtime)
    }

    pub fn catalog(&self) -> Option<Arc<dyn dive_core::catalog::Catalog>> {
        self.catalog.clone()
    }

    #[cfg(test)]
    pub(crate) fn with_catalog(mut self, catalog: Arc<dyn dive_core::catalog::Catalog>) -> Self {
        self.catalog = Some(catalog);
        self
    }

    pub fn tenant(&self) -> Option<&Arc<crate::tenant::TenantCatalog>> {
        self.tenant.as_ref()
    }

    pub fn shared_names(&self) -> Result<dive_core::catalog::Shared> {
        use dive_core::catalog::Kind;
        let mut shared = dive_core::catalog::Shared::default();
        for doc in self.shared_plan_docs().docs {
            shared.insert(Kind::Plan, doc.identifier);
        }
        for doc in self.shared_tool_docs()?.user {
            shared.insert(Kind::Tool, doc.name);
        }
        for doc in self.shared_agent_set().iter() {
            shared.insert(Kind::Agent, doc.name);
        }
        Ok(shared)
    }

    pub fn catalog_policy(&self) -> dive_core::catalog::Policy {
        dive_core::catalog::Policy {
            tool_kinds: self.config.catalog.tool_kinds.clone(),
        }
    }

    pub async fn for_tenant(self: &Arc<Self>, tenant: &str, sub: &str) -> Result<Arc<Runtime>> {
        let Some(catalog) = self.catalog.clone() else {
            return Ok(self.clone());
        };
        if self.mode() != Mode::Serve {
            return Ok(self.clone());
        }
        let principal = dive_core::catalog::Principal {
            tenant: tenant.to_string(),
            sub: sub.to_string(),
        };
        let loaded = crate::tenant::load(
            catalog,
            &self.parse_cache,
            principal,
            self.shared_names()?,
            self.catalog_policy(),
        )
        .await?;
        for skipped in &loaded.skipped {
            tracing::warn!(tenant, "skipping a catalog definition — {skipped}");
        }
        Ok(Arc::new(self.scoped_to(Arc::new(loaded))))
    }

    fn scoped_to(&self, tenant: Arc<crate::tenant::TenantCatalog>) -> Runtime {
        let mut scoped = Runtime {
            config: self.config.clone(),
            registry: self.registry.clone(),
            files: self.files.clone(),
            router: self.router.clone(),
            usage: self.usage.clone(),
            plans_warned: std::sync::atomic::AtomicBool::new(true),
            drafted: self.drafted.clone(),
            packs: self.packs.clone(),
            options: self.options.clone(),
            project: self.project.clone(),
            root: self.root.clone(),
            identity: self.identity.clone(),
            origin: self.origin.clone(),
            workspace: self.workspace.clone(),
            workspace_root: self.workspace_root.clone(),
            postgres: self.postgres.clone(),
            catalog: self.catalog.clone(),
            parse_cache: self.parse_cache.clone(),
            tenant: Some(tenant),
        };
        scoped.drafted = Arc::new(scoped.build_drafted());
        scoped
    }

    pub fn host(&self) -> Host {
        self.options.host
    }

    pub fn identity(&self) -> dive_core::run::Identity {
        self.identity
            .get_or_init(|| {
                crate::identity::local(
                    &self.config.identity,
                    self.host().as_str(),
                    std::env::var("USER").ok(),
                    crate::identity::hostname,
                )
            })
            .clone()
    }

    pub fn run(&self, events: Arc<dyn EventSink>) -> Arc<dive_core::run::Run> {
        Arc::new(self.origin().open(events, None))
    }

    pub fn plan_run(&self, events: Arc<dyn EventSink>, plan: &str) -> Arc<dive_core::run::Run> {
        Arc::new(self.origin().open(events, Some(plan)))
    }

    pub fn origin(&self) -> crate::identity::RunOrigin {
        self.origin
            .get_or_init(|| {
                self.origin_as(None).unwrap_or_else(|error| {
                    tracing::warn!(error = %error, "runs carry no run token");
                    crate::identity::RunOrigin::plain(self.identity())
                })
            })
            .clone()
    }

    pub fn origin_as(&self, name: Option<&str>) -> Result<crate::identity::RunOrigin> {
        let plain = crate::identity::RunOrigin::plain(self.identity());
        if self.mode() == Mode::Serve {
            return Ok(plain);
        }
        let asked = name.or(self.options.acting_as.as_deref());
        let Some(name) = asked.or(self.config.dev.identity.as_deref()) else {
            return Ok(plain);
        };
        let environment = std::env::var("DIVE_ENV").ok();
        let production = crate::dev_key::is_production(environment.as_deref())
            || crate::dev_key::is_production(self.config.identity.environment.as_deref());
        if production {
            if asked.is_some() {
                anyhow::bail!("dev identities are refused in production (DIVE_ENV or [identity].environment); runs can't act as '{name}'");
            }
            return Ok(plain);
        }
        let identity = self.config.identities.get(name).cloned().with_context(|| {
            format!("no dev identity '{name}': add [identities.{name}] with a tenant and user to the config")
        })?;
        let data_dir = dive_config::expand_tilde(&self.config.settings.data_dir);
        let key = crate::dev_key::DevKey::load_or_create(&data_dir)?;
        let audience = self
            .config
            .serve
            .as_ref()
            .and_then(|serve| serve.audience.as_deref());
        Ok(crate::identity::RunOrigin::acting(
            self.identity(),
            crate::identity::Acting {
                name: name.to_string(),
                identity,
                minter: Arc::new(crate::dev_key::DevMinter::new(key, audience)),
            },
        ))
    }

    /// Gracefully close MCP connections. Call before returning from a
    /// command; skipping it orphans stdio MCP servers (their async-Drop
    /// cleanup never runs once the tokio runtime starts shutting down).
    pub async fn shutdown(&self) {
        self.registry.shutdown().await;
    }

    pub fn files(&self) -> Arc<dyn dive_core::files::BlobStore> {
        self.files.clone()
    }

    /// Open the configured runtime-state store.
    pub fn store(&self) -> Result<Arc<dyn Store>> {
        if storage_backend(&self.config, &self.options)? == dive_config::StorageBackend::Postgres {
            return Ok(self.postgres()?);
        }
        open_store(&self.config, &self.options, &self.identity())
    }

    fn postgres(&self) -> Result<Arc<dive_store::PgStore>> {
        if let Some(store) = self.postgres.get() {
            return Ok(store.clone());
        }
        let store = dive_store::PgStore::open(&postgres_settings(&self.config)?)
            .map_err(anyhow::Error::msg)?;
        Ok(self.postgres.get_or_init(|| Arc::new(store)).clone())
    }

    fn open_catalog(&self) -> Result<Option<Arc<dyn dive_core::catalog::Catalog>>> {
        Ok(match self.config.catalog.backend {
            dive_config::CatalogBackend::None => None,
            dive_config::CatalogBackend::Memory => Some(Arc::new(dive_store::MemoryCatalog::new())),
            dive_config::CatalogBackend::Postgres => {
                if storage_backend(&self.config, &self.options)?
                    != dive_config::StorageBackend::Postgres
                {
                    anyhow::bail!(
                        "[catalog].backend is postgres, which needs [storage].backend = \"postgres\""
                    );
                }
                Some(Arc::new(dive_store::PgCatalog::new(self.postgres()?)))
            }
        })
    }

    pub fn options(&self) -> &RuntimeOptions {
        &self.options
    }

    /// Base tool catalog (MCP servers + built-in tools + user-defined
    /// tools + installed packs), wrapped with shape recording.
    pub fn recording_registry(&self, store: &Arc<dyn Store>) -> Result<Arc<dyn ToolRegistry>> {
        let docs = self.tool_docs()?;
        let mut sources: Vec<Arc<dyn ToolRegistry>> = vec![
            Arc::new(dive_core::pipeline::DraftedTools::new(
                self.drafted.clone(),
                self.router.clone(),
            )) as Arc<dyn ToolRegistry>,
            self.registry.clone() as Arc<dyn ToolRegistry>,
            Arc::new(
                self.with_files(
                    UserToolRegistry::builtins(docs.builtins, self.router.clone())
                        .with_secrets(self.secrets()),
                ),
            ),
            Arc::new(self.with_files(
                UserToolRegistry::new(docs.user, self.router.clone()).with_secrets(self.secrets()),
            )),
            Arc::new(dive_core::list_tools::ListTools::new(self.router.clone())),
            Arc::new(dive_core::file_tools::FileTools::new(self.files.clone())),
        ];
        for (source, tools) in docs.packs {
            sources.push(Arc::new(
                self.with_files(
                    UserToolRegistry::pack(&source.name, tools, self.router.clone())
                        .with_secrets(self.secrets())
                        .with_pack_dir(&source.dir),
                ),
            ));
        }
        let base: Arc<dyn ToolRegistry> = Arc::new(CompositeRegistry::new(sources));
        Ok(match self.mode() {
            Mode::Local => Arc::new(RecordingRegistry::new(base, store.clone())),
            Mode::Serve => base,
        })
    }

    pub fn workspace_dir(&self) -> std::path::PathBuf {
        self.root
            .clone()
            .or_else(|| self.project.as_ref().map(std::path::PathBuf::from))
            .unwrap_or_else(|| dive_config::expand_tilde(std::path::Path::new("~/.config/dive")))
    }

    fn files_dir(&self) -> std::path::PathBuf {
        match (&self.root, &self.project) {
            (None, None) => self.workspace_dir().join("files"),
            _ => self.workspace_dir().join(".dive").join("files"),
        }
    }

    fn with_files(&self, registry: UserToolRegistry) -> UserToolRegistry {
        let registry = registry
            .with_files(self.files.clone())
            .with_clean_env(self.mode() == Mode::Serve)
            .with_token_origins(&self.config.http.token_origins);
        let root = self
            .root
            .clone()
            .or_else(|| self.project.as_ref().map(std::path::PathBuf::from));
        match root {
            Some(root) => registry.with_workspace(&root),
            None => registry,
        }
    }

    pub fn secrets(&self) -> Arc<dyn dive_core::secrets::SecretSource> {
        self.drafted.secrets.clone()
    }

    /// The directories user tools load from (`[tools].paths`, expanded).
    fn tool_dirs(&self) -> Vec<std::path::PathBuf> {
        self.layer_paths(&self.config.tools.paths)
    }

    pub fn tool_docs(&self) -> Result<dive_core::user_tools::ToolDocs> {
        let mut docs = self.shared_tool_docs()?;
        if let Some(tenant) = &self.tenant {
            docs.user.extend(tenant.tools.iter().cloned());
        }
        Ok(docs)
    }

    fn shared_tool_docs(&self) -> Result<dive_core::user_tools::ToolDocs> {
        let dirs = self.tool_dirs();
        let builtins = dive_core::user_tools::load_builtin_tools().map_err(anyhow::Error::msg)?;
        let overrides = dive_core::user_tools::load_user_tools(
            &dive_core::user_tools::builtin_override_dirs(&dirs),
        )
        .map_err(anyhow::Error::msg)?;
        let user = dive_core::user_tools::load_user_tools(&dirs).map_err(anyhow::Error::msg)?;
        Ok(dive_core::user_tools::ToolDocs {
            builtins: dive_core::user_tools::apply_tool_overrides(builtins, overrides)
                .map_err(anyhow::Error::msg)?,
            user,
            packs: self.packs.tool_docs(),
        })
    }

    /// The loadable-tool catalog for catalog-aware plan validation: what a
    /// plan step can actually resolve to at run time. Built from config
    /// alone — MCP servers are included by *name*, never connected to.
    pub fn tool_catalog(
        &self,
        plan_docs: &[dive_core::pipeline::doc::PlanDoc],
    ) -> Result<ToolCatalog> {
        let docs = self.tool_docs()?;
        let agent_set = self.agent_set();
        let mut input_schemas = std::collections::BTreeMap::new();
        let mut named = |prefix: &str, docs: Vec<dive_core::user_tools::UserToolDoc>| {
            docs.into_iter()
                .map(|doc| {
                    let name = format!("{prefix}{}", doc.name);
                    if let Some(schema) = doc.input_schema {
                        input_schemas.insert(name.clone(), schema);
                    }
                    name
                })
                .collect()
        };
        let mut builtin_tools: std::collections::BTreeSet<String> =
            named(dive_core::user_tools::BUILTIN_TOOL_PREFIX, docs.builtins);
        let user_tools = named(dive_core::user_tools::USER_TOOL_PREFIX, docs.user);
        for (source, tools) in docs.packs {
            let prefix =
                dive_core::packs::catalog_name(&source.name, dive_core::packs::ItemKind::Tool, "");
            named(&prefix, tools);
        }
        for def in dive_core::list_tools::list_tool_defs()
            .into_iter()
            .chain(dive_core::file_tools::file_tool_defs())
        {
            input_schemas.insert(def.name.clone(), def.input_schema);
            builtin_tools.insert(def.name);
        }
        for doc in plan_docs {
            if let Some(schema) = &doc.input_schema {
                input_schemas.insert(doc.tool_name(), schema.clone());
            }
        }
        for doc in agent_set.iter() {
            input_schemas.insert(doc.tool_name(), doc.subagent_input_schema());
        }
        Ok(ToolCatalog {
            builtin_tools,
            user_tools,
            plans: plan_docs
                .iter()
                .filter(|doc| doc.pack.is_none())
                .map(|d| d.identifier.clone())
                .collect(),
            mcp_servers: self.config.mcp.keys().cloned().collect(),
            agents: agent_set
                .iter()
                .filter(|doc| doc.source.pack().is_none())
                .map(|doc| doc.name.clone())
                .collect(),
            input_schemas,
            packs: self.packs.pack_set(),
        })
    }

    pub fn requirements(&self) -> Result<dive_core::requirements::Requirements> {
        let loaded = self.plan_docs();
        let catalog = self.tool_catalog(&loaded.docs)?;
        Ok(self.requirements_over(&loaded.docs, &self.agent_set(), &catalog))
    }

    pub fn requirements_over(
        &self,
        plans: &[dive_core::pipeline::doc::PlanDoc],
        agents: &dive_core::agent::doc::AgentSet,
        catalog: &ToolCatalog,
    ) -> dive_core::requirements::Requirements {
        let mut present = catalog.clone();
        present.builtin_tools.extend(
            crate::attach::ATTACH_TOOLS
                .iter()
                .map(|name| name.to_string()),
        );
        present.user_tools.extend(
            self.drafted
                .tools()
                .into_iter()
                .map(|doc| format!("{}{}", dive_core::user_tools::USER_TOOL_PREFIX, doc.name)),
        );
        dive_core::requirements::Requirements::compute(plans, agents, &present)
    }

    pub fn scope_of(&self, path: &std::path::Path) -> crate::scope::Scope {
        crate::scope::of_path(path, self.root.as_deref(), &global_config_dir())
    }

    pub fn list_context_or_default(&self) -> crate::scope::ListContext {
        self.list_context()
            .inspect_err(|error| tracing::warn!("listing without scope or requirements — {error}"))
            .unwrap_or_default()
    }

    pub fn list_context(&self) -> Result<crate::scope::ListContext> {
        let workspace = match &self.root {
            Some(root) => Workspace::new(root),
            None => Workspace::new(global_config_dir()),
        };
        let servers = self
            .config
            .mcp
            .keys()
            .map(|name| {
                let scope = match crate::ops::mcp::defined_in(&workspace, name) {
                    dive_mcp::SignInScope::Project => crate::scope::Scope::Project,
                    dive_mcp::SignInScope::Global => crate::scope::Scope::Global,
                };
                (name.clone(), scope)
            })
            .collect();
        let user_tools = self
            .tool_docs()?
            .user
            .into_iter()
            .filter_map(|doc| {
                let path = doc.path?;
                Some((
                    format!("{}{}", dive_core::user_tools::USER_TOOL_PREFIX, doc.name),
                    path,
                ))
            })
            .collect();
        Ok(crate::scope::ListContext {
            requirements: self.requirements()?,
            root: self.root.clone(),
            global_dir: global_config_dir(),
            servers,
            user_tools,
        })
    }

    pub fn agent_set(&self) -> dive_core::agent::doc::AgentSet {
        let tenant = self
            .tenant
            .iter()
            .flat_map(|tenant| tenant.agents.iter().cloned());
        self.shared_agent_set()
            .with_packs(tenant)
            .with_drafted(self.drafted.agents())
    }

    fn shared_agent_set(&self) -> dive_core::agent::doc::AgentSet {
        let sources = crate::workbench::agents::builtin_sources();
        let (set, errors) = dive_core::agent::doc::AgentSet::load(&sources, &self.agent_dirs());
        for error in errors {
            tracing::warn!("skipping agent file — {error}");
        }
        set.with_packs(self.packs.agents().cloned())
    }

    pub fn drafted(&self) -> Arc<dive_core::pipeline::Drafted> {
        self.drafted.clone()
    }

    /// Where new plan files are written: the first configured
    /// `[plans].paths` entry. None when nothing is configured, which makes
    /// "where would this go?" a caller-visible error rather than a guess.
    pub fn plans_dir(&self) -> Option<std::path::PathBuf> {
        self.plan_dirs().into_iter().next()
    }

    /// The file holding the plan with this identifier, anywhere in the
    /// configured plan directories — *including* plans the catalog refuses:
    /// ones hidden by unconfigured `requires_servers`, and ones that failed to
    /// load at all.
    ///
    /// Authoring has to be able to open a plan the runtime won't run, because
    /// that is precisely the plan someone needs to edit. Tries the
    /// conventional `<identifier>.yaml` name first, then reads the identifier
    /// out of every plan file in the directory.
    pub fn find_plan_file(&self, identifier: &str) -> Option<std::path::PathBuf> {
        let holds_it = |path: &std::path::Path| {
            dive_core::pipeline::authoring::on_disk_identifier(path).as_deref() == Some(identifier)
        };
        for dir in self.plan_dirs() {
            for extension in ["yaml", "yml"] {
                let candidate = dir.join(format!("{identifier}.{extension}"));
                if holds_it(&candidate) {
                    return Some(candidate);
                }
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            // Sorted so a duplicate identifier resolves the same way the
            // catalog loader resolves it: first file wins, deterministically.
            let mut candidates: Vec<std::path::PathBuf> = entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| {
                    matches!(
                        path.extension().and_then(|e| e.to_str()),
                        Some("yaml" | "yml")
                    )
                })
                .collect();
            candidates.sort();
            if let Some(found) = candidates.into_iter().find(|path| holds_it(path)) {
                return Some(found);
            }
        }
        None
    }

    pub fn plan_dirs(&self) -> Vec<PathBuf> {
        self.layer_paths(&self.config.plans.paths)
    }

    /// The plan catalog. Files that fail to load stay in `skipped` and are
    /// warned about here — a broken plan never takes the command down.
    pub fn plan_docs(&self) -> LoadedPlans {
        let mut loaded = self.shared_plan_docs();
        if let Some(tenant) = &self.tenant {
            for doc in &tenant.plans {
                if !loaded.docs.iter().any(|d| d.identifier == doc.identifier) {
                    loaded.docs.push(doc.clone());
                }
            }
        }
        loaded
    }

    fn shared_plan_docs(&self) -> LoadedPlans {
        let dirs = self.plan_dirs();
        let mut loaded = dive_core::pipeline::doc::load_plan_docs(&dirs);
        dive_core::pipeline::doc::add_builtin_plans(
            &mut loaded,
            dive_core::pipeline::doc::BUILTIN_PLANS,
        );
        for doc in self.packs.plans() {
            if loaded.docs.iter().any(|d| d.identifier == doc.identifier) {
                loaded
                    .skipped
                    .push(dive_core::pipeline::doc::DocError::Duplicate {
                        path: doc.source_label(),
                        identifier: doc.identifier.clone(),
                    });
            } else {
                loaded.docs.push(doc.clone());
            }
        }
        if !self
            .plans_warned
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            for error in &loaded.skipped {
                tracing::warn!("skipping plan file — {error}");
            }
        }
        loaded
    }

    /// The plan pipeline over the base registry (shape-recording MCP +
    /// user tools).
    pub async fn pipeline(
        &self,
        store: &Arc<dyn Store>,
        events: Arc<dyn EventSink>,
    ) -> Result<Arc<Pipeline>> {
        self.pipeline_with(store, events, PipelineHooks::default())
            .await
    }

    /// A pipeline carrying whichever interactive hooks the caller can
    /// serve: an [`ExecutionGate`](dive_core::pipeline::ExecutionGate)
    /// intercepting tool calls, an
    /// [`Interlocutor`](dive_core::pipeline::Interlocutor) answering
    /// `ask` steps, or neither (the CI shape).
    pub async fn pipeline_with(
        &self,
        store: &Arc<dyn Store>,
        events: Arc<dyn EventSink>,
        hooks: PipelineHooks,
    ) -> Result<Arc<Pipeline>> {
        let PipelineHooks {
            gate,
            interlocutor,
            cancel,
        } = hooks;
        let mut base = self.recording_registry(store)?;
        let mut gate = gate;
        if let Some(cancel) = &cancel {
            base = cancel.track(base);
            gate = Some(cancel.gate(gate));
        }
        let user_context = user_context_text(&self.config.user);
        let plans = self.plan_docs().docs;
        let catalog = self.tool_catalog(&plans)?;
        let agents = self.agent_set();
        let requirements = self.requirements_over(&plans, &agents, &catalog);
        Ok(Arc::new(Pipeline {
            router: self.router.clone(),
            registry: base,
            events,
            plans: Arc::new(plans),
            call_stack: Vec::new(),
            store: (self.mode() == Mode::Local).then(|| store.clone()),
            gate,
            interlocutor,
            catalog: Some(Arc::new(catalog)),
            requirements: Arc::new(requirements),
            user_context,
            current_date: chrono::Local::now().format("%Y-%m-%d").to_string(),
            max_attempts: self.config.settings.planning_attempts.max(1),
            max_agent_iterations: self.config.settings.max_agent_iterations,
            usage: self.usage.clone(),
            agents: Arc::new(agents),
            agent_depth: 0,
            always_loaded: Arc::new(self.config.tools.always_loaded.clone()),
            search_pool: None,
            drafted: self.drafted.clone(),
            packs: Arc::new(self.packs.pack_set()),
            origin: Default::default(),
            files: Some(dive_core::files::named::FileSpace {
                store: self.files.clone(),
                dir: self.files_dir(),
            }),
            replayed_tool_calls: Arc::default(),
        }))
    }

    pub async fn conversation(
        &self,
        store: &Arc<dyn Store>,
        events: Arc<dyn EventSink>,
        hooks: PipelineHooks,
    ) -> Result<Conversation> {
        let cancel = hooks.cancel.clone();
        let pipeline = self.pipeline_with(store, events.clone(), hooks).await?;
        let catalog: Arc<dyn ToolRegistry> =
            self.toolbox_over(store, &pipeline, cancel.as_ref())?;
        let mut conversation =
            self.conversation_over(pipeline.agents.clone(), catalog, pipeline, events);
        conversation.context = Some(crate::workbench::agents::design_context(
            conversation.agents.clone(),
            conversation.pipeline.clone(),
        ));
        Ok(conversation)
    }

    pub fn conversation_over(
        &self,
        agents: Arc<dive_core::agent::doc::AgentSet>,
        catalog: Arc<dyn ToolRegistry>,
        pipeline: Arc<Pipeline>,
        events: Arc<dyn EventSink>,
    ) -> Conversation {
        let now = session_date(chrono::Local::now());
        let mut prompt_overrides = std::collections::BTreeMap::new();
        if let Some(prompt) = deprecated_prompt(
            &agents,
            dive_core::agent::doc::CHAT_AGENT,
            "chat",
            self.config.prompts.chat.as_deref(),
            dive_core::prompts::DEFAULT_CHAT_PROMPT,
        ) {
            prompt_overrides.insert(
                dive_core::agent::doc::CHAT_AGENT.to_string(),
                dive_core::prompts::chat_system_prompt(&self.config.user, &now, Some(prompt)),
            );
        }
        Conversation {
            agents,
            catalog,
            pipeline,
            events,
            session: std::collections::BTreeMap::from([
                ("date", now),
                ("user", session_user(&self.config.user)),
            ]),
            prompt_overrides,
            context: None,
            default_max_iterations: self.config.settings.max_agent_iterations,
            progress_tools: Vec::new(),
            stop_tools: Vec::new(),
            standing_tools: Vec::new(),
            handoff_guard: None,
            files: Some(self.files()),
            trace: self.trace_content(),
            entries: None,
        }
    }

    pub fn trace_content(&self) -> dive_core::trace::Content {
        dive_core::trace::Content {
            keep: self.config.trace.content,
            clip: self.config.trace.clip_bytes,
        }
    }

    /// The agent's full tool catalog: MCP + user tools + plan tools +
    /// plan_and_execute.
    pub async fn toolbox(
        &self,
        store: &Arc<dyn Store>,
        events: Arc<dyn EventSink>,
    ) -> Result<Arc<AgentToolbox>> {
        self.toolbox_with(store, events, PipelineHooks::default())
            .await
    }

    pub async fn toolbox_with(
        &self,
        store: &Arc<dyn Store>,
        events: Arc<dyn EventSink>,
        hooks: PipelineHooks,
    ) -> Result<Arc<AgentToolbox>> {
        let cancel = hooks.cancel.clone();
        let pipeline = self.pipeline_with(store, events, hooks).await?;
        self.toolbox_over(store, &pipeline, cancel.as_ref())
    }

    pub(crate) fn toolbox_over(
        &self,
        store: &Arc<dyn Store>,
        pipeline: &Arc<Pipeline>,
        cancel: Option<&crate::cancel::CancelHandle>,
    ) -> Result<Arc<AgentToolbox>> {
        let mut base = self.recording_registry(store)?;
        if let Some(cancel) = cancel {
            base = cancel.track(base);
        }
        let plans = pipeline.plans.as_ref().clone();
        Ok(Arc::new(AgentToolbox::new(base, pipeline.clone(), plans)))
    }
}

fn user_context_text(user: &dive_config::UserConfig) -> String {
    let mut out = String::new();
    if let Some(name) = &user.name {
        out.push_str(&format!("Name: {name}\n"));
    }
    if let Some(context) = &user.context {
        out.push_str(context);
    }
    if out.is_empty() {
        out.push_str("(none provided)");
    }
    out
}

/// Open the configured runtime-state store. Backend selection:
/// `RuntimeOptions::storage_backend` (`file` | `memory` | `postgres`) wins
/// over `[storage].backend`; the default is plain files under `data_dir`.
pub fn open_store(
    config: &dive_config::Config,
    options: &RuntimeOptions,
    identity: &dive_core::run::Identity,
) -> Result<Arc<dyn Store>> {
    match storage_backend(config, options)? {
        dive_config::StorageBackend::Memory => Ok(Arc::new(MemoryStore::new())),
        dive_config::StorageBackend::Postgres => {
            if options.mode != Mode::Serve {
                shared_identity(&config.identity)?;
            }
            Ok(Arc::new(
                dive_store::PgStore::open(&postgres_settings(config)?)
                    .map_err(anyhow::Error::msg)?,
            ))
        }
        dive_config::StorageBackend::File => {
            let root = dive_config::expand_tilde(&config.settings.data_dir);
            let store = FileStore::open_as(&root, identity).map_err(anyhow::Error::msg)?;
            match store.reap_now() {
                Ok(reaped) => {
                    for done in reaped {
                        tracing::info!(run = %done.run, session = %done.session, status = done.status.as_str(), "reaped a run whose process stopped");
                    }
                }
                Err(e) => tracing::warn!(error = %e, "couldn't reap expired runs"),
            }
            Ok(Arc::new(store))
        }
    }
}

pub fn open_files(
    config: &dive_config::Config,
    options: &RuntimeOptions,
) -> Result<Arc<dyn dive_core::files::BlobStore>> {
    Ok(crate::files::open(
        config,
        storage_backend(config, options)?,
    ))
}

pub fn shared_identity(identity: &dive_config::IdentityConfig) -> Result<()> {
    let set = |value: &Option<String>| {
        value
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
    };
    let missing: Vec<&str> = [("user", &identity.user), ("tenant", &identity.tenant)]
        .into_iter()
        .filter(|(_, value)| !set(value))
        .map(|(name, _)| name)
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let keys = missing
        .iter()
        .map(|name| format!("[identity].{name}"))
        .collect::<Vec<_>>()
        .join(" and ");
    anyhow::bail!(
        "a shared Postgres store needs {keys} set in config, so every session records whose it is"
    )
}

pub fn postgres_settings(config: &dive_config::Config) -> Result<dive_store::PgSettings> {
    if let Some(missing) = config.storage.missing_env.first() {
        anyhow::bail!(
            "[storage].url needs {}, which is not set; set it, or store it with `dive secret set {}`",
            missing.var,
            missing.var
        );
    }
    let Some(url) = config.storage.url.as_deref().filter(|url| !url.is_empty()) else {
        anyhow::bail!("[storage].backend is postgres but [storage].url is not set");
    };
    Ok(dive_store::PgSettings {
        max_connections: config.storage.max_connections(),
        ..dive_store::PgSettings::new(url)
    })
}

pub async fn migrate_store(
    config: &dive_config::Config,
    options: &RuntimeOptions,
) -> Result<Option<i64>> {
    if storage_backend(config, options)? != dive_config::StorageBackend::Postgres {
        return Ok(None);
    }
    let store =
        dive_store::PgStore::open(&postgres_settings(config)?).map_err(anyhow::Error::msg)?;
    store.migrate().await.map(Some).map_err(anyhow::Error::msg)
}

pub fn storage_backend(
    config: &dive_config::Config,
    options: &RuntimeOptions,
) -> Result<dive_config::StorageBackend> {
    Ok(match options.storage_backend.as_deref() {
        Some("memory") => dive_config::StorageBackend::Memory,
        Some("file") => dive_config::StorageBackend::File,
        Some("postgres") => dive_config::StorageBackend::Postgres,
        Some(other) => {
            anyhow::bail!("DIVE_STORAGE must be 'file', 'memory' or 'postgres', got '{other}'")
        }
        None => config.storage.backend,
    })
}

/// Resolve which existing session to continue, if any.
///
/// `None` → new session; `Some(None)` (bare `--session`) → most recent chat
/// session, or a new one when none exist yet; `Some(Some(id))` → that
/// session or error.
pub async fn resolve_session(
    store: &dyn Store,
    session: Option<Option<String>>,
) -> Result<Option<SessionMeta>> {
    match session {
        None => Ok(None),
        Some(Some(id)) => {
            let meta = store
                .get_session(&id)
                .await?
                .with_context(|| format!("no session with id {id} (see `dive session list`)"))?;
            Ok(Some(meta))
        }
        Some(None) => latest_session(store, SessionKind::Chat).await,
    }
}

pub async fn latest_session(store: &dyn Store, kind: SessionKind) -> Result<Option<SessionMeta>> {
    let filter = SessionFilter {
        kind: Some(kind),
        ..SessionFilter::default()
    };
    Ok(store
        .list_sessions(&filter, Page::first(1))
        .await?
        .sessions
        .into_iter()
        .next())
}

pub fn deprecated_prompt<'a>(
    agents: &dive_core::agent::doc::AgentSet,
    agent: &str,
    field: &str,
    value: Option<&'a str>,
    shipped_default: &str,
) -> Option<&'a str> {
    let value = value.filter(|value| value.trim() != shipped_default.trim())?;
    let builtin = agents
        .get(agent)
        .is_some_and(|doc| doc.source == dive_core::agent::doc::AgentSource::Builtin);
    if !builtin {
        return None;
    }
    tracing::warn!(
        "[prompts].{field} is deprecated: run `dive agent show {agent}`, save it as \
         ./.dive/agents/{agent}.yaml, and edit its system_prompt instead"
    );
    Some(value)
}

pub fn starting_agent(
    session: Option<&SessionMeta>,
    requested: Option<&str>,
    known: &dyn Fn(&str) -> bool,
) -> Result<String> {
    match (session, requested) {
        (Some(meta), Some(agent)) if agent != meta.agent => anyhow::bail!(
            "session {} belongs to the {} agent — continue it without naming an agent \
             (it resumes with {}), or start a new session for {agent}",
            meta.id,
            meta.agent,
            meta.active_agent
        ),
        (Some(_), Some(owner)) => Ok(owner.to_string()),
        (Some(meta), None) if !known(&meta.active_agent) && known(&meta.agent) => {
            tracing::warn!(
                "session {} was last with the {} agent, which isn't available here; resuming with its first agent, {}",
                meta.id,
                meta.active_agent,
                meta.agent
            );
            Ok(meta.agent.clone())
        }
        (Some(meta), None) => Ok(meta.active_agent.clone()),
        (None, Some(agent)) => Ok(agent.to_string()),
        (None, None) => Ok(dive_core::agent::doc::CHAT_AGENT.to_string()),
    }
}

pub(crate) fn session_date<Tz: chrono::TimeZone>(now: chrono::DateTime<Tz>) -> String
where
    Tz::Offset: std::fmt::Display,
{
    now.format("%A, %B %e %Y").to_string()
}

fn session_user(user: &dive_config::UserConfig) -> String {
    let mut out = String::new();
    if let Some(name) = &user.name {
        out.push_str(&format!("The user's name is {name}.\n"));
    }
    if let Some(context) = &user.context {
        out.push_str(&format!(
            "\nAbout the user and their environment:\n{context}\n"
        ));
    }
    out
}

/// Derive a thread title from the first user message.
pub fn title_from(message: &str) -> String {
    let first_line = message.lines().next().unwrap_or_default().trim();
    let mut title: String = first_line.chars().take(60).collect();
    if first_line.chars().count() > 60 {
        title.push('…');
    }
    if title.is_empty() {
        title = "untitled".to_string();
    }
    title
}

pub fn load_packs(loaded: &dive_config::LoadedConfig) -> Result<crate::packs::InstalledPacks> {
    let packs = crate::packs::InstalledPacks::for_config(loaded)?;
    packs.warn();
    Ok(packs)
}

pub fn load_config(workspace: &Workspace) -> Result<dive_config::LoadedConfig> {
    let mut loaded = dive_config::load_from(&workspace.layers(), &dive_core::secrets::system())?;
    if workspace.is_global() {
        dive_config::without_project_paths(&mut loaded.config);
    }
    if workspace.is_isolated() {
        dive_config::without_global_paths(&mut loaded.config);
    }
    Ok(loaded)
}

pub fn load_serve_config(workspace: &Workspace) -> Result<dive_config::LoadedConfig> {
    let path = workspace
        .root()
        .join(dive_config::legacy::PROJECT_DIR)
        .join("config.toml");
    dive_config::load_from_without_legacy(&[path], &dive_core::secrets::system())
}

pub fn config_notices(loaded: &dive_config::LoadedConfig) -> Vec<String> {
    let global = dive_config::expand_tilde(&dive_config::global_config_path());
    let mut notices = Vec::new();
    for layer in &loaded.layers {
        if layer.version < dive_config::CONFIG_FORMAT {
            let flag = if layer.path == global {
                " --global"
            } else {
                ""
            };
            notices.push(format!(
                "{} is config version {}; run `dive config migrate{flag}` to bring it to {}",
                layer.path.display(),
                layer.version,
                dive_config::CONFIG_FORMAT
            ));
        }
        for note in &layer.notes {
            notices.push(format!("{}: {note}", layer.path.display()));
        }
    }
    notices
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    root: PathBuf,
}

impl Workspace {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn current() -> Self {
        Self::new(".")
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn is_global(&self) -> bool {
        is_global_dir(&self.root)
    }

    pub fn project(&self) -> Option<String> {
        if self.is_global() || !dive_config::legacy::project_dir(&self.root).is_dir() {
            return None;
        }
        let root = self
            .root
            .canonicalize()
            .unwrap_or_else(|_| self.root.clone());
        Some(root.to_string_lossy().into_owned())
    }

    pub fn is_isolated(&self) -> bool {
        !self.is_global() && dive_config::is_isolated(&self.project_config())
    }

    pub fn refuse_global_write(&self) -> Result<()> {
        if self.is_isolated() {
            anyhow::bail!(ISOLATED_GLOBAL_WRITE);
        }
        Ok(())
    }

    fn project_config(&self) -> PathBuf {
        dive_config::legacy::project_dir(&self.root).join("config.toml")
    }

    pub fn layers(&self) -> Vec<PathBuf> {
        if self.is_isolated() {
            vec![self.project_config()]
        } else {
            self.config_paths()
        }
    }

    pub fn agent_dirs(&self) -> Vec<PathBuf> {
        let project = (!self.is_global()).then(|| dive_config::legacy::project_dir(&self.root));
        let global = (!self.is_isolated()).then(global_config_dir);
        dive_core::agent::doc::agent_dirs(project.as_deref(), global.as_deref())
    }

    pub fn project_dir(&self) -> PathBuf {
        if self.is_global() {
            global_config_dir()
        } else {
            dive_config::legacy::project_dir(&self.root)
        }
    }

    pub fn config_paths(&self) -> Vec<PathBuf> {
        if self.is_global() {
            vec![dive_config::global_config_path()]
        } else {
            vec![dive_config::global_config_path(), self.project_config()]
        }
    }
}

fn absolute_root(workspace: &Workspace) -> PathBuf {
    std::path::absolute(workspace.root()).unwrap_or_else(|_| workspace.root().to_path_buf())
}

#[cfg(test)]
pub(crate) fn isolated_workspace(dir: &Path) -> Workspace {
    let project = dive_config::legacy::project_dir(dir);
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("config.toml"),
        format!(
            "version = {}\n[project]\nisolate = true\n",
            dive_config::CONFIG_FORMAT
        ),
    )
    .unwrap();
    Workspace::new(dir)
}

pub fn global_config_dir() -> PathBuf {
    dive_config::expand_tilde(&dive_config::global_config_path())
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

pub fn is_global_dir(dir: &Path) -> bool {
    dive_config::is_global_dir(dir)
}

pub const ISOLATED_GLOBAL_WRITE: &str = "this project is isolated, so it neither reads nor changes ~/.config/dive; run this from outside the project to change the global config";

pub fn system_sign_ins(project: Option<String>) -> dive_mcp::SignIns {
    dive_mcp::SignIns::new(
        Arc::new(dive_core::secrets::CredentialStore::system()),
        project,
    )
}

pub fn workspace_sign_ins(workspace: &Workspace) -> dive_mcp::SignIns {
    system_sign_ins(crate::secrets::project_id(workspace)).isolated(workspace.is_isolated())
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Local,
    Serve,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Host {
    #[default]
    Cli,
    Desktop,
}

impl Host {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Desktop => "desktop",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct RuntimeOptions {
    pub storage_backend: Option<String>,
    pub capture_content: bool,
    pub mode: Mode,
    pub host: Host,
    pub acting_as: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on_postgres(identity: dive_config::IdentityConfig) -> dive_config::Config {
        let mut config = dive_config::Config::default();
        config.storage.backend = dive_config::StorageBackend::Postgres;
        config.storage.url = Some("postgres://localhost:1/dive".to_string());
        config.identity = identity;
        config
    }

    #[tokio::test]
    async fn a_local_process_on_postgres_must_name_its_user_and_tenant() {
        let local = RuntimeOptions::default();
        let error = open_store(
            &on_postgres(Default::default()),
            &local,
            &Default::default(),
        )
        .err()
        .unwrap()
        .to_string();
        assert!(
            error.contains("[identity].user and [identity].tenant"),
            "{error}"
        );
        let blank = dive_config::IdentityConfig {
            user: Some("you@example.com".to_string()),
            tenant: Some("  ".to_string()),
            ..Default::default()
        };
        let error = open_store(&on_postgres(blank), &local, &Default::default())
            .err()
            .unwrap()
            .to_string();
        assert!(
            error.contains("[identity].tenant") && !error.contains("[identity].user"),
            "{error}"
        );
        let named = dive_config::IdentityConfig {
            user: Some("you@example.com".to_string()),
            tenant: Some("acme".to_string()),
            ..Default::default()
        };
        assert!(open_store(&on_postgres(named), &local, &Default::default()).is_ok());
    }

    #[tokio::test]
    async fn serve_takes_the_user_and_tenant_from_each_request_so_it_needs_neither() {
        let serve = RuntimeOptions {
            mode: Mode::Serve,
            ..RuntimeOptions::default()
        };
        assert!(open_store(
            &on_postgres(Default::default()),
            &serve,
            &Default::default()
        )
        .is_ok());
    }

    #[test]
    fn the_session_date_holds_for_the_whole_day_so_reopened_threads_keep_their_prompt_cache() {
        use chrono::TimeZone;
        let morning = chrono::Utc.with_ymd_and_hms(2026, 10, 18, 9, 4, 0).unwrap();
        let later = chrono::Utc.with_ymd_and_hms(2026, 10, 18, 9, 6, 1).unwrap();
        let evening = chrono::Utc
            .with_ymd_and_hms(2026, 10, 18, 23, 59, 59)
            .unwrap();
        assert_eq!(session_date(morning), "Sunday, October 18 2026");
        assert_eq!(session_date(later), session_date(morning));
        assert_eq!(session_date(evening), session_date(morning));
        let next_day = chrono::Utc.with_ymd_and_hms(2026, 10, 19, 0, 0, 0).unwrap();
        assert_ne!(session_date(next_day), session_date(morning));
    }

    fn project_with(name: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let dive = dir.path().join(".dive");
        for sub in ["agents", "plans", "tools"] {
            std::fs::create_dir_all(dive.join(sub)).unwrap();
        }
        std::fs::write(
            dive.join("agents").join(format!("{name}.yaml")),
            format!("name: {name}\ndescription: d\nmodel: chat\ntools: []\nsystem_prompt: x\n"),
        )
        .unwrap();
        std::fs::write(
            dive.join("plans").join(format!("{name}.yaml")),
            format!(
                "identifier: {name}\nname: {name}\ndescription: d\nsteps:\n  - id: E0\n    tool_name: builtin__reshape\n    input: {{}}\n    reasoning: r\n"
            ),
        )
        .unwrap();
        std::fs::write(
            dive.join("tools").join(format!("{name}.yaml")),
            format!("name: {name}\ndescription: d\nkind: exec\ncommand: \"true\"\n"),
        )
        .unwrap();
        dir
    }

    fn opened_on(dir: &Path) -> Runtime {
        let options = RuntimeOptions {
            storage_backend: Some("memory".to_string()),
            ..Default::default()
        };
        Runtime::with_packs(
            dive_config::Config::default(),
            crate::packs::InstalledPacks::default(),
            options,
        )
        .unwrap()
        .on_workspace(&Workspace::new(dir))
    }

    #[test]
    fn a_runtime_loads_agents_tools_and_plans_from_its_workspace_alone() {
        let alpha = project_with("alpha_item");
        let beta = project_with("beta_item");
        let runtime = opened_on(alpha.path());
        assert!(runtime.agent_set().get("alpha_item").is_some());
        assert!(runtime.agent_set().get("beta_item").is_none());
        let plans: Vec<String> = runtime
            .plan_docs()
            .docs
            .into_iter()
            .map(|doc| doc.identifier)
            .collect();
        assert!(plans.contains(&"alpha_item".to_string()), "{plans:?}");
        assert!(!plans.contains(&"beta_item".to_string()));
        let tools: Vec<String> = runtime
            .tool_docs()
            .unwrap()
            .user
            .into_iter()
            .map(|doc| doc.name)
            .collect();
        assert!(tools.contains(&"alpha_item".to_string()), "{tools:?}");
        assert!(!tools.contains(&"beta_item".to_string()));
        assert_eq!(
            runtime.agent_dirs()[0],
            alpha.path().join(".dive").join("agents")
        );
        assert_eq!(runtime.drafted().workspace.as_deref(), Some(alpha.path()));
        let other = opened_on(beta.path());
        assert!(other.agent_set().get("beta_item").is_some());
        assert!(other.agent_set().get("alpha_item").is_none());
    }

    fn serving(dir: &Path) -> Runtime {
        let options = RuntimeOptions {
            storage_backend: Some("memory".to_string()),
            mode: Mode::Serve,
            ..Default::default()
        };
        Runtime::open(&Workspace::new(dir), options).unwrap()
    }

    fn with_tool(dir: &Path, name: &str, body: &str) {
        std::fs::write(
            dir.join(".dive").join("tools").join(format!("{name}.yaml")),
            format!("name: {name}\ndescription: d\nkind: exec\n{body}"),
        )
        .unwrap();
    }

    #[test]
    fn serve_mode_reads_the_project_layer_alone() {
        let project = project_with("alpha_item");
        let runtime = serving(project.path());
        let global_agents = global_config_dir().join("agents");
        assert_eq!(
            runtime.agent_dirs(),
            [project.path().join(".dive").join("agents")]
        );
        assert!(opened_on(project.path())
            .agent_dirs()
            .contains(&global_agents));
        for dir in runtime.plan_dirs().iter().chain(&runtime.tool_dirs()) {
            assert!(dir.starts_with(project.path()), "{}", dir.display());
        }
        assert!(runtime.agent_set().get("alpha_item").is_some());
        assert!(runtime.agent_set().iter().all(|doc| match &doc.source {
            dive_core::agent::doc::AgentSource::File(path) => path.starts_with(project.path()),
            _ => true,
        }));
        let plans: Vec<String> = runtime
            .plan_docs()
            .docs
            .into_iter()
            .filter(|doc| doc.path.is_some())
            .map(|doc| doc.identifier)
            .collect();
        assert_eq!(plans, ["alpha_item"]);
    }

    #[tokio::test]
    async fn serve_mode_refuses_drafting_tools_and_agents() {
        let project = project_with("alpha_item");
        let runtime = serving(project.path());
        let store = runtime.store().unwrap();
        let toolbox = runtime
            .toolbox(&store, Arc::new(dive_core::NullSink))
            .await
            .unwrap();
        let tool = "name: drafted\ndescription: d\nkind: exec\ncommand: \"true\"\n";
        let outcome = toolbox
            .invoke(
                "builtin__save_tool",
                serde_json::json!({"yaml": tool, "untested": true}),
            )
            .await
            .unwrap();
        assert!(outcome.is_error);
        assert_eq!(outcome.result["error"], "drafting_disabled");
        let agent = "name: drafted\ndescription: d\nmodel: chat\ntools: []\nsystem_prompt: x\n";
        let outcome = toolbox
            .invoke("builtin__save_agent", serde_json::json!({"yaml": agent}))
            .await
            .unwrap();
        assert_eq!(outcome.result["error"], "drafting_disabled");
        let pipeline = runtime
            .pipeline(&store, Arc::new(dive_core::NullSink))
            .await
            .unwrap();
        assert_eq!(
            pipeline.save_tool_file(tool, true, false, false).await["error"],
            "drafting_disabled"
        );
        assert!(!project.path().join(".dive/tools/drafted.yaml").exists());
        assert!(!project.path().join(".dive/agents/drafted.yaml").exists());
    }

    async fn shapes_after_a_run(runtime: &Runtime) -> usize {
        let store = runtime.store().unwrap();
        let pipeline = runtime
            .pipeline(&store, Arc::new(dive_core::NullSink))
            .await
            .unwrap();
        let plan: dive_core::pipeline::Plan = serde_json::from_value(serde_json::json!([
            {"id": "E0", "toolName": "user__shaped", "input": {}},
        ]))
        .unwrap();
        pipeline
            .run_explicit("q", plan, dive_core::pipeline::Finish::Silent, None)
            .await
            .unwrap();
        store.tool_shapes().await.unwrap().len()
    }

    #[tokio::test]
    async fn serve_mode_records_no_shapes() {
        let project = project_with("alpha_item");
        with_tool(
            project.path(),
            "shaped",
            "command: echo\nargs: ['{\"a\": 1}']\noutput: json\n",
        );
        assert_eq!(shapes_after_a_run(&opened_on(project.path())).await, 1);
        assert_eq!(shapes_after_a_run(&serving(project.path())).await, 0);
    }

    async fn exec_env(runtime: &Runtime) -> Vec<String> {
        let store = runtime.store().unwrap();
        let pipeline = runtime
            .pipeline(&store, Arc::new(dive_core::NullSink))
            .await
            .unwrap();
        let plan: dive_core::pipeline::Plan = serde_json::from_value(serde_json::json!([
            {"id": "E0", "toolName": "user__env_dump", "input": {}},
        ]))
        .unwrap();
        let outcome = pipeline
            .run_explicit("q", plan, dive_core::pipeline::Finish::Silent, None)
            .await
            .unwrap();
        let result = &outcome.state.results["E0"];
        let text = result["text"].as_str().unwrap_or_default().to_string();
        let mut names: Vec<String> = text
            .lines()
            .filter_map(|line| line.split_once('=').map(|(name, _)| name.to_string()))
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn serve_mode_exec_tools_see_only_path_tmpdir_declared_vars_and_dive_variables() {
        let project = project_with("alpha_item");
        with_tool(
            project.path(),
            "env_dump",
            "command: env\noutput: text\nenv:\n  DECLARED_VAR: \"set\"\n",
        );
        let names = exec_env(&serving(project.path())).await;
        assert!(names.contains(&"DECLARED_VAR".to_string()), "{names:?}");
        assert!(names.contains(&"PATH".to_string()), "{names:?}");
        for name in &names {
            assert!(
                ["PATH", "TMPDIR", "DECLARED_VAR"].contains(&name.as_str())
                    || name.starts_with("DIVE_"),
                "serve mode leaked {name} into an exec tool: {names:?}"
            );
        }
        let local = exec_env(&opened_on(project.path())).await;
        assert!(
            local.len() > names.len(),
            "local mode keeps the process environment"
        );
    }

    #[test]
    fn a_local_run_with_no_identity_section_records_user_or_the_hostname() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = opened_on(dir.path());
        let identity = runtime.run(Arc::new(dive_core::NullSink)).identity.clone();
        let expected = std::env::var("USER")
            .ok()
            .filter(|user| !user.trim().is_empty())
            .or_else(crate::identity::hostname)
            .unwrap_or_else(|| "unknown".to_string());
        assert_eq!(identity.user, expected);
        assert_eq!(
            (identity.tenant.as_str(), identity.deployment.as_str()),
            ("local", "cli")
        );
        assert_eq!(identity.environment, "local");
        let desktop = Runtime::with_packs(
            dive_config::Config::default(),
            crate::packs::InstalledPacks::default(),
            RuntimeOptions {
                storage_backend: Some("memory".to_string()),
                host: Host::Desktop,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(desktop.identity().deployment, "desktop");
    }

    #[test]
    fn the_current_workspace_loads_the_same_layers_as_the_cli() {
        assert_eq!(
            Workspace::current().config_paths(),
            vec![
                dive_config::global_config_path(),
                dive_config::project_config_path()
            ]
        );
    }

    #[test]
    fn a_workspace_reads_the_project_layer_under_its_root() {
        let workspace = Workspace::new("/work/site");
        assert_eq!(workspace.root(), Path::new("/work/site"));
        assert_eq!(
            workspace.config_paths()[1],
            PathBuf::from("/work/site/.dive/config.toml")
        );
    }

    #[test]
    fn an_isolated_workspace_loads_only_its_own_layer() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join(".dive");
        std::fs::create_dir_all(&project).unwrap();
        let config = project.join("config.toml");
        std::fs::write(&config, "version = 9\n").unwrap();
        let workspace = Workspace::new(dir.path());
        assert!(!workspace.is_isolated());
        assert_eq!(workspace.layers(), workspace.config_paths());
        assert_eq!(workspace.agent_dirs().len(), 2);

        std::fs::write(&config, "version = 9\n[project]\nisolate = true\n").unwrap();
        assert!(workspace.is_isolated());
        assert_eq!(workspace.layers(), vec![config.clone()]);
        assert_eq!(workspace.config_paths().len(), 2);
        assert_eq!(workspace.agent_dirs(), vec![project.join("agents")]);

        let loaded = load_config(&workspace).unwrap();
        assert_eq!(loaded.sources, vec![config]);
        assert!(loaded.config.project.isolate);
        assert!(!loaded
            .config
            .plans
            .paths
            .iter()
            .chain(&loaded.config.tools.paths)
            .any(|path| dive_config::expand_tilde(path).starts_with(global_config_dir())));
    }

    #[test]
    fn the_global_config_dir_as_a_workspace_has_no_project_layer() {
        let workspace = Workspace::new(global_config_dir());
        assert!(workspace.is_global());
        assert_eq!(
            workspace.config_paths(),
            vec![dive_config::global_config_path()]
        );
        assert_eq!(workspace.project_dir(), global_config_dir());
    }

    #[test]
    fn a_workspace_with_a_graph_folder_is_a_project_named_by_its_canonical_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("site");
        std::fs::create_dir_all(root.join(".dive")).unwrap();
        let expected = root.canonicalize().unwrap().to_string_lossy().into_owned();
        assert_eq!(Workspace::new(&root).project(), Some(expected.clone()));
        assert_eq!(
            Workspace::new(root.join(".dive").join("..")).project(),
            Some(expected)
        );
    }

    #[test]
    fn a_folder_without_a_graph_folder_and_the_global_dir_are_global() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Workspace::new(dir.path()).project(), None);
        assert_eq!(Workspace::new(global_config_dir()).project(), None);
    }

    #[test]
    fn config_notices_name_old_layers_and_migration_notes() {
        let global = dive_config::expand_tilde(&dive_config::global_config_path());
        let project = PathBuf::from("/work/site/.dive/config.toml");
        let layer = |path: &PathBuf, version: u32, notes: Vec<String>| dive_config::LayerInfo {
            path: path.clone(),
            declared: Some(version),
            version,
            notes,
        };
        let loaded = dive_config::LoadedConfig {
            config: dive_config::Config::default(),
            sources: Vec::new(),
            layers: vec![
                layer(&global, 0, Vec::new()),
                layer(
                    &project,
                    dive_config::CONFIG_FORMAT,
                    vec!["renamed x".to_string()],
                ),
            ],
            pack_layers: Vec::new(),
        };
        let notices = config_notices(&loaded);
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(
            notices[0].contains("dive config migrate --global"),
            "{}",
            notices[0]
        );
        assert_eq!(notices[1], "/work/site/.dive/config.toml: renamed x");
    }

    fn session(agent: &str, active: &str) -> SessionMeta {
        let mut meta =
            dive_core::store::NewSession::chat("t", agent, &dive_core::run::Identity::default())
                .meta("t1".to_string(), 0);
        meta.active_agent = active.to_string();
        meta
    }

    #[test]
    fn a_session_resumes_with_its_active_agent_and_refuses_other_first_agents() {
        let meta = session("router", "poet");
        let all = |_: &str| true;
        assert_eq!(starting_agent(Some(&meta), None, &all).unwrap(), "poet");
        assert_eq!(
            starting_agent(Some(&meta), Some("router"), &all).unwrap(),
            "router",
            "naming the owner resumes with the owner"
        );
        let error = starting_agent(Some(&meta), Some("poet"), &all)
            .unwrap_err()
            .to_string();
        assert!(error.contains("belongs to the router agent"), "{error}");
        assert_eq!(starting_agent(None, Some("poet"), &all).unwrap(), "poet");
        assert_eq!(starting_agent(None, None, &all).unwrap(), "chat");
        let no_poet = |name: &str| name != "poet";
        assert_eq!(
            starting_agent(Some(&meta), None, &no_poet).unwrap(),
            "router",
            "an active agent that isn't available falls back to the owner"
        );
    }
}
