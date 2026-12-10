use super::gate::StepPath;
use super::interlocutor::{AskDetail, AskOutcome, AskRequest, Notice};
use super::test_run::{Approval, TestRunPreview};
use super::{Pipeline, ToolCatalog};
use crate::agent::doc::{global_fragments, parse_agent_source, validate_doc, AgentDoc, AgentSet};
use crate::secrets::{Origin, SecretSource};
use crate::tools::{ToolDef, ToolError, ToolOutcome, ToolRegistry};
use crate::user_tools::{
    parse_tool_source, validate_tool, ToolKind, UserToolDoc, UserToolRegistry, USER_TOOL_PREFIX,
};
use async_trait::async_trait;
use dive_llm::ModelRouter;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

pub const TRY_TOOL_TOOL: &str = "builtin__try_tool";

pub const SAVE_TOOL_TOOL: &str = "builtin__save_tool";

pub const SAVE_AGENT_TOOL: &str = "builtin__save_agent";

pub const SAVE_PLAN_TOOL: &str = "builtin__save_plan";

pub const DRAFTING_DISABLED: &str = "drafting_disabled";

pub fn drafting_disabled() -> Value {
    json!({
        "error": DRAFTING_DISABLED,
        "problems": ["this Dive runs in serve mode without a tenant catalog, where plans, tools and agents can't be saved"],
    })
}

const WORKBENCH_AGENTS: [&str; 6] = [
    "front_desk",
    "network_editor",
    "network_drafter",
    "plan_drafter",
    "plan_loader",
    "plan_editor",
];

#[derive(Debug)]
pub struct Drafted {
    tools: RwLock<Vec<UserToolDoc>>,
    agents: Arc<RwLock<Vec<AgentDoc>>>,
    tested: Mutex<HashSet<String>>,
    approved: Mutex<HashSet<String>>,
    pub tools_dir: Option<PathBuf>,
    pub agents_dir: Option<PathBuf>,
    pub tool_dirs: Vec<PathBuf>,
    pub agent_dirs: Vec<PathBuf>,
    pub workspace: Option<PathBuf>,
    pub drafting_disabled: bool,
    pub clean_env: bool,
    pub token_origins: Vec<String>,
    pub pack_sources: Vec<crate::packs::PackSource>,
    pub secrets: Arc<dyn SecretSource>,
    pub catalog: Option<Arc<crate::catalog::Target>>,
}

impl Default for Drafted {
    fn default() -> Self {
        Self {
            tools: RwLock::default(),
            agents: Arc::default(),
            tested: Mutex::default(),
            approved: Mutex::default(),
            tools_dir: None,
            agents_dir: None,
            tool_dirs: Vec::new(),
            agent_dirs: Vec::new(),
            workspace: std::env::current_dir().ok(),
            drafting_disabled: false,
            clean_env: false,
            token_origins: Vec::new(),
            pack_sources: Vec::new(),
            secrets: Arc::new(crate::secrets::system()),
            catalog: None,
        }
    }
}

impl Drafted {
    pub fn new(tools_dir: Option<PathBuf>, agents_dir: Option<PathBuf>) -> Self {
        Self {
            tools_dir,
            agents_dir,
            ..Self::default()
        }
    }

    pub fn with_tool_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.tool_dirs = dirs;
        self
    }

    pub fn with_agent_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.agent_dirs = dirs;
        self
    }

    pub fn with_workspace(mut self, root: PathBuf) -> Self {
        self.workspace = Some(root);
        self
    }

    pub fn without_drafting(mut self) -> Self {
        self.drafting_disabled = true;
        self
    }

    pub fn with_clean_env(mut self, clean: bool) -> Self {
        self.clean_env = clean;
        self
    }

    pub fn with_token_origins(mut self, origins: Vec<String>) -> Self {
        self.token_origins = origins;
        self
    }

    pub fn with_pack_sources(mut self, sources: Vec<crate::packs::PackSource>) -> Self {
        self.pack_sources = sources;
        self
    }

    pub fn with_secrets(mut self, secrets: Arc<dyn SecretSource>) -> Self {
        self.secrets = secrets;
        self
    }

    pub fn with_catalog(mut self, target: Arc<crate::catalog::Target>) -> Self {
        self.catalog = Some(target);
        self
    }

    pub fn tools(&self) -> Vec<UserToolDoc> {
        self.tools.read().unwrap().clone()
    }

    pub fn agents(&self) -> Arc<RwLock<Vec<AgentDoc>>> {
        self.agents.clone()
    }

    fn add_tool(&self, doc: UserToolDoc) {
        let mut tools = self.tools.write().unwrap();
        tools.retain(|existing| existing.name != doc.name);
        tools.push(doc);
    }

    pub fn forget_tool(&self, name: &str) {
        self.tools.write().unwrap().retain(|doc| doc.name != name);
    }

    pub fn forget_agent(&self, name: &str) {
        self.agents.write().unwrap().retain(|doc| doc.name != name);
    }

    fn add_agent(&self, doc: AgentDoc) {
        let mut agents = self.agents.write().unwrap();
        agents.retain(|existing| existing.name != doc.name);
        agents.push(doc);
    }
}

pub struct DraftedTools {
    drafted: Arc<Drafted>,
    router: Arc<ModelRouter>,
}

impl DraftedTools {
    pub fn new(drafted: Arc<Drafted>, router: Arc<ModelRouter>) -> Self {
        Self { drafted, router }
    }

    fn registry(&self) -> UserToolRegistry {
        UserToolRegistry::new(self.drafted.tools(), self.router.clone())
            .with_secrets(self.drafted.secrets.clone())
            .with_clean_env(self.drafted.clean_env)
            .with_token_origins(&self.drafted.token_origins)
    }
}

#[async_trait]
impl ToolRegistry for DraftedTools {
    async fn tools(&self) -> Result<Vec<ToolDef>, ToolError> {
        self.registry().tools().await
    }

    async fn invoke(&self, name: &str, input: Value) -> Result<ToolOutcome, ToolError> {
        self.registry().invoke(name, input).await
    }

    async fn needed_secrets(&self, name: &str) -> Option<Vec<crate::secrets::NeededSecret>> {
        self.registry().needed_secrets(name).await
    }
}

fn scratch_writes(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(&next).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if let Ok(relative) = path.strip_prefix(dir) {
                found.push(relative.display().to_string());
            }
        }
    }
    found.sort();
    found
}

pub fn drafter_tool_defs() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: TRY_TOOL_TOOL.to_string(),
            description: "Test-runs a drafted user tool once, before it is saved. Checks the \
                          tool file, asks the user to approve the run (showing what will run and \
                          your purpose), then runs it on the sample input and records its output shape. Nothing \
                          runs without the user's yes."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "required": ["yaml", "input", "purpose"],
                "properties": {
                    "yaml": {"type": "string", "description": "The whole user tool file"},
                    "input": {"type": "object", "description": "Sample input for one run, matching the tool's input_schema"},
                    "purpose": {"type": "string", "description": "One sentence the user reads before approving: what this run checks, e.g. \"Check it returns README.md's text and size.\""}
                }
            }),
            output_schema: Some(json!({
                "type": "object",
                "required": ["ran"],
                "properties": {
                    "ran": {"type": "boolean"},
                    "reason": {"type": "string"},
                    "problems": {"type": "array", "items": {"type": "string"}},
                    "is_error": {"type": "boolean"},
                    "result": {},
                    "shape": {"type": "object"}
                }
            })),
            output_example: None,
            read_only: Some(false),
            file_input: Default::default(),
        },
        ToolDef {
            name: SAVE_TOOL_TOOL.to_string(),
            description: "Saves a drafted user tool to the project's tools directory and makes \
                          it available as user__<name> right away. Refuses a file that hasn't \
                          passed builtin__try_tool unless `untested` is true, which is only for \
                          when the user said not to test it. Refuses to replace an existing file \
                          unless `overwrite` is true."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "required": ["yaml"],
                "properties": {
                    "yaml": {"type": "string", "description": "The whole user tool file, exactly as tested"},
                    "untested": {"type": "boolean", "description": "Save without a test run, only when the user said not to test it"},
                    "overwrite": {"type": "boolean", "description": "Replace an existing file with the same name, only after the user confirms"}
                }
            }),
            output_schema: Some(json!({
                "type": "object",
                "properties": {
                    "saved": {"type": "string"},
                    "path": {"type": "string"},
                    "untested": {"type": "boolean"},
                    "error": {"type": "string"},
                    "problems": {"type": "array", "items": {"type": "string"}}
                }
            })),
            output_example: None,
            read_only: Some(false),
            file_input: Default::default(),
        },
        ToolDef {
            name: SAVE_PLAN_TOOL.to_string(),
            description: "Checks a plan file the way builtin__check_plan does and saves it as a \
                          new version of the plan in this deployment's tenant catalog, so later \
                          runs can call it as plan__<identifier>. Only available in dive serve \
                          with a tenant catalog."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "required": ["yaml"],
                "properties": {
                    "yaml": {"type": "string", "description": "The whole plan file"}
                }
            }),
            output_schema: Some(json!({
                "type": "object",
                "properties": {
                    "saved": {"type": "string"},
                    "version": {"type": "integer"},
                    "revision": {"type": "integer"},
                    "error": {"type": "string"},
                    "problems": {"type": "array", "items": {"type": "string"}}
                }
            })),
            output_example: None,
            read_only: Some(false),
            file_input: Default::default(),
        },
        ToolDef {
            name: SAVE_AGENT_TOOL.to_string(),
            description: "Validates a drafted agent file (keys, model role, tool patterns, \
                          subagents and handoffs, schemas, prompt templates), saves it to the \
                          project's agents directory, and makes it available right away. \
                          Refuses to replace an existing file unless `overwrite` is true."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "required": ["yaml"],
                "properties": {
                    "yaml": {"type": "string", "description": "The whole agent file"},
                    "overwrite": {"type": "boolean", "description": "Replace an existing file with the same name, only after the user confirms"}
                }
            }),
            output_schema: Some(json!({
                "type": "object",
                "properties": {
                    "saved": {"type": "string"},
                    "path": {"type": "string"},
                    "error": {"type": "string"},
                    "problems": {"type": "array", "items": {"type": "string"}}
                }
            })),
            output_example: None,
            read_only: Some(false),
            file_input: Default::default(),
        },
    ]
}

fn refused(error: impl Into<String>, problems: Vec<String>) -> Value {
    json!({"error": error.into(), "problems": problems})
}

fn parse_tool(yaml: &str) -> Result<UserToolDoc, Vec<String>> {
    let doc = parse_tool_source(yaml).map_err(|error| vec![error])?;
    validate_tool(&doc).map_err(|error| vec![error])?;
    Ok(doc)
}

pub fn write_file(path: &Path, yaml: &str, overwrite: bool) -> Result<PathBuf, String> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| format!("can't create {}: {e}", dir.display()))?;
    let path = path.to_path_buf();
    let file = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    if path.exists() && !overwrite {
        return Err(format!(
            "{} already exists; pass overwrite: true only after the user confirms replacing it",
            path.display()
        ));
    }
    let staging = dir.join(format!(".{file}.tmp"));
    std::fs::write(&staging, yaml)
        .map_err(|e| format!("can't write {}: {e}", staging.display()))?;
    std::fs::rename(&staging, &path)
        .map_err(|e| format!("can't move {} into place: {e}", path.display()))?;
    Ok(path)
}

fn stored_values(
    doc: &UserToolDoc,
    source: &dyn SecretSource,
    supplied: &std::collections::BTreeMap<String, String>,
) -> std::collections::BTreeMap<String, String> {
    let mut hidden = supplied.clone();
    let ToolKind::Exec { env, .. } = &doc.kind else {
        return hidden;
    };
    for entry in env.values() {
        for reference in crate::secrets::env_references(entry.value()) {
            if hidden.contains_key(reference.name) {
                continue;
            }
            if let Some(found) = source
                .resolve(reference.name)
                .filter(|found| found.source == Origin::Store)
            {
                hidden.insert(reference.name.to_string(), found.value);
            }
        }
    }
    hidden
}

fn redacted_text(text: &str, secrets: &std::collections::BTreeMap<String, String>) -> String {
    let mut text = text.to_string();
    for secret in secrets.values().filter(|secret| !secret.is_empty()) {
        text = text.replace(secret.as_str(), "[secret]");
    }
    text
}

fn redacted(result: Value, secrets: &std::collections::BTreeMap<String, String>) -> Value {
    if secrets.is_empty() {
        return result;
    }
    match result {
        Value::String(text) => Value::String(redacted_text(&text, secrets)),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| redacted(item, secrets))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| (redacted_text(&key, secrets), redacted(value, secrets)))
                .collect(),
        ),
        other => other,
    }
}

pub fn stamped(yaml: &str, kind: crate::format::Kind) -> String {
    match serde_yaml::from_str::<serde_yaml::Value>(yaml) {
        Ok(mut value) if value.get("version").is_none() => {
            crate::format::stamp(kind, &mut value);
            serde_yaml::to_string(&value).unwrap_or_else(|_| yaml.to_string())
        }
        _ => yaml.to_string(),
    }
}

impl Pipeline {
    pub async fn call_drafter_tool(&self, name: &str, input: Value) -> Option<ToolOutcome> {
        if ![TRY_TOOL_TOOL, SAVE_TOOL_TOOL, SAVE_AGENT_TOOL].contains(&name) {
            return None;
        }
        Some(self.call_native(name, input).await)
    }

    pub fn live_catalog(&self) -> Option<ToolCatalog> {
        let mut catalog = self.catalog.as_deref()?.clone();
        for doc in self.drafted.tools() {
            catalog
                .user_tools
                .insert(format!("{USER_TOOL_PREFIX}{}", doc.name));
        }
        for doc in self.drafted.agents().read().unwrap().iter() {
            catalog.agents.insert(doc.name.clone());
        }
        Some(catalog)
    }

    async fn approve_run(&self, preview: TestRunPreview) -> Result<(), Value> {
        let Some(interlocutor) = &self.interlocutor else {
            return Err(json!({
                "ran": false,
                "reason": "nobody can approve a test run here; ask the user whether to save it untested"
            }));
        };
        let outcome = interlocutor
            .ask(AskRequest {
                path: StepPath::top("try_tool"),
                call_stack: self.call_stack.clone(),
                prompt: preview.prompt(),
                schema: json!({
                    "type": "object",
                    "required": ["run"],
                    "properties": {"run": {"type": "boolean", "description": "Run it now?"}}
                }),
                default: Some(json!({"run": true})),
                detail: Some(AskDetail::TestRun(preview)),
            })
            .await;
        match outcome {
            AskOutcome::Answered(answer) if answer["run"] == json!(true) => Ok(()),
            AskOutcome::Unavailable(reason) => Err(
                json!({"ran": false, "reason": format!("the user couldn't be asked: {reason}")}),
            ),
            _ => Err(json!({"ran": false, "reason": "the user declined the test run"})),
        }
    }

    pub(super) async fn try_tool(&self, input: Value) -> Result<Value, String> {
        let yaml = input["yaml"].as_str().unwrap_or_default();
        let doc = match parse_tool(yaml) {
            Ok(doc) => doc,
            Err(problems) => return Ok(json!({"ran": false, "problems": problems})),
        };
        let sample = match &input["input"] {
            Value::Object(_) => input["input"].clone(),
            _ => json!({}),
        };
        let unset = crate::user_tools::unset_env_vars(&doc, self.drafted.secrets.as_ref());
        let preview = TestRunPreview::new(&doc, input["purpose"].as_str(), &sample, &unset);
        let approval = format!("{yaml}\n{sample}");
        let remembered =
            unset.is_empty() && self.drafted.approved.lock().unwrap().contains(&approval);
        let unasked = unset.is_empty() && preview.safe_to_run_unasked();
        if !remembered && !unasked {
            if let Err(refusal) = self.approve_run(preview).await {
                return Ok(refusal);
            }
            let still = crate::user_tools::unset_env_vars(&doc, self.drafted.secrets.as_ref());
            if !still.is_empty() {
                return Ok(json!({
                    "ran": false,
                    "needs_env": still,
                    "reason": format!("{} still isn't set; ask the user to set it, then test again", still.join(", ")),
                }));
            }
            self.drafted.approved.lock().unwrap().insert(approval);
        } else if let Some(interlocutor) = &self.interlocutor {
            interlocutor
                .notify(Notice {
                    path: StepPath::top("try_tool"),
                    call_stack: self.call_stack.clone(),
                    detail: AskDetail::TestRun(preview),
                    approval: if remembered {
                        Approval::Remembered
                    } else {
                        Approval::Automatic
                    },
                })
                .await;
        }
        let name = format!("{USER_TOOL_PREFIX}{}", doc.name);
        let hidden = stored_values(&doc, self.drafted.secrets.as_ref(), &Default::default());
        let scratch = tempfile::tempdir().map_err(|error| error.to_string())?;
        let mut registry = UserToolRegistry::new(vec![doc], self.router.clone())
            .with_secrets(self.drafted.secrets.clone())
            .with_scratch(scratch.path())
            .with_clean_env(self.drafted.clean_env)
            .with_token_origins(&self.drafted.token_origins);
        if let Some(root) = &self.drafted.workspace {
            registry = registry.with_project_dir(root);
        }
        if let Some(space) = &self.files {
            registry = registry.with_files(space.store.clone());
        }
        let outcome = registry
            .invoke(&name, sample)
            .await
            .map_err(|error| redacted_text(&error.to_string(), &hidden))?;
        let result = redacted(outcome.result, &hidden);
        let mut report = json!({"ran": true, "is_error": outcome.is_error, "result": result});
        let written = scratch_writes(scratch.path());
        if !written.is_empty() {
            report["test_writes"] = json!({
                "files": written,
                "note": "a test run works in a scratch directory, so these files were written there and are gone; the project wasn't touched. A tool that should hand files back declares them under `files`.",
            });
        }
        if unasked && !remembered {
            report["approval"] = json!("automatic");
        }
        let outcome = ToolOutcome {
            result: report["result"].clone(),
            is_error: outcome.is_error,
        };
        if !outcome.is_error {
            let shape = crate::shapes::infer_schema(&outcome.result);
            if let Some(store) = &self.store {
                let example = crate::shapes::truncate_example(&outcome.result);
                if let Err(error) = store.record_tool_shape(&name, &shape, &example).await {
                    tracing::debug!(tool = %name, error = %error, "shape recording failed");
                }
            }
            report["shape"] = shape;
            self.drafted.tested.lock().unwrap().insert(yaml.to_string());
        }
        Ok(report)
    }

    pub(super) async fn save_tool(&self, input: Value) -> Result<Value, String> {
        Ok(self
            .save_tool_file(
                input["yaml"].as_str().unwrap_or_default(),
                input["untested"].as_bool().unwrap_or(false),
                input["overwrite"].as_bool().unwrap_or(false),
                true,
            )
            .await)
    }

    pub(super) async fn save_plan(&self, input: Value) -> Result<Value, String> {
        Ok(self
            .save_plan_source(input["yaml"].as_str().unwrap_or_default())
            .await)
    }

    pub async fn save_plan_source(&self, yaml: &str) -> Value {
        if self.drafted.drafting_disabled {
            return drafting_disabled();
        }
        let Some(target) = self.drafted.catalog.clone() else {
            return refused(
                "plans are saved to a tenant catalog, which only dive serve with [catalog] has; save plan files with `dive plan` or the workbench",
                Vec::new(),
            );
        };
        let doc = match super::doc::parse_plan_source(yaml, "plan") {
            Ok(doc) => doc,
            Err(error) => return refused("the plan file is not valid", vec![error.to_string()]),
        };
        if let Err(error) = super::doc::validate_doc(&doc) {
            return refused("the plan file is not valid", vec![error]);
        }
        let catalog = self.live_catalog();
        let others: Vec<super::doc::PlanDoc> = self
            .plans
            .iter()
            .filter(|plan| plan.identifier != doc.identifier)
            .cloned()
            .collect();
        let problems: Vec<String> =
            super::authoring::plan_problems(&doc, &others, catalog.as_ref())
                .into_iter()
                .filter(|problem| !problem.starts_with("note: "))
                .collect();
        if !problems.is_empty() {
            return refused("the plan has problems", problems);
        }
        if let Some(refusal) = target.refusal(crate::catalog::Kind::Plan, &doc.identifier, None) {
            return refusal;
        }
        match target
            .save(
                crate::catalog::Kind::Plan,
                &doc.identifier,
                &stamped(yaml, crate::format::Kind::Plan),
            )
            .await
        {
            Ok(saved) => json!({
                "saved": doc.tool_name(),
                "version": saved.version,
                "revision": saved.revision,
                "note": "runs started from now on can call it",
            }),
            Err(error) => refused(error.to_string(), Vec::new()),
        }
    }

    async fn save_tool_to_catalog(
        &self,
        target: &crate::catalog::Target,
        doc: UserToolDoc,
        yaml: &str,
    ) -> Value {
        if doc.generated.is_some() {
            return refused(
                "only a generator sets `generated`; drop it from the tool file",
                Vec::new(),
            );
        }
        let tool_kind = crate::catalog::tool_kind_of(&doc.kind);
        if let Some(refusal) =
            target.refusal(crate::catalog::Kind::Tool, &doc.name, Some(tool_kind))
        {
            return refusal;
        }
        let name = format!("{USER_TOOL_PREFIX}{}", doc.name);
        match target
            .save(
                crate::catalog::Kind::Tool,
                &doc.name,
                &stamped(yaml, crate::format::Kind::Tool),
            )
            .await
        {
            Ok(saved) => {
                self.drafted.add_tool(doc);
                json!({"saved": name, "version": saved.version, "revision": saved.revision})
            }
            Err(error) => refused(error.to_string(), Vec::new()),
        }
    }

    async fn save_agent_to_catalog(
        &self,
        target: &crate::catalog::Target,
        doc: AgentDoc,
        yaml: &str,
    ) -> Value {
        if let Some(refusal) = target.refusal(crate::catalog::Kind::Agent, &doc.name, None) {
            return refusal;
        }
        match target
            .save(
                crate::catalog::Kind::Agent,
                &doc.name,
                &stamped(yaml, crate::format::Kind::Agent),
            )
            .await
        {
            Ok(saved) => {
                let name = doc.name.clone();
                self.drafted.add_agent(doc);
                json!({"saved": name, "version": saved.version, "revision": saved.revision})
            }
            Err(error) => refused(error.to_string(), Vec::new()),
        }
    }

    pub(super) async fn save_agent(&self, input: Value) -> Result<Value, String> {
        Ok(self
            .save_agent_file(
                input["yaml"].as_str().unwrap_or_default(),
                input["overwrite"].as_bool().unwrap_or(false),
                true,
            )
            .await)
    }

    pub async fn try_tool_file(&self, yaml: &str, input: Value, purpose: Option<&str>) -> Value {
        self.try_tool(json!({"yaml": yaml, "input": input, "purpose": purpose}))
            .await
            .unwrap_or_else(|error| json!({"ran": false, "problems": [error]}))
    }

    pub fn tool_was_tested(&self, yaml: &str) -> bool {
        self.drafted.tested.lock().unwrap().contains(yaml)
    }

    pub fn check_tool_file(&self, yaml: &str) -> Vec<String> {
        parse_tool(yaml).err().unwrap_or_default()
    }

    async fn confirm_save(&self, name: &str, path: &Path, yaml: &str) -> Result<(), Value> {
        let unattended = || {
            Err(refused(
                "nobody is here to approve saving it; saving needs the user's confirmation",
                Vec::new(),
            ))
        };
        let Some(interlocutor) = &self.interlocutor else {
            return unattended();
        };
        let outcome = interlocutor
            .ask(AskRequest {
                path: StepPath::top("save"),
                call_stack: self.call_stack.clone(),
                prompt: format!("Save {name} to {}?\n\n{}", path.display(), yaml.trim_end()),
                schema: json!({
                    "type": "object",
                    "required": ["save"],
                    "properties": {"save": {"type": "boolean", "description": "Save it now?"}}
                }),
                default: Some(json!({"save": true})),
                detail: None,
            })
            .await;
        match outcome {
            AskOutcome::Answered(answer) if answer["save"] == json!(true) => Ok(()),
            AskOutcome::Unavailable(_) => unattended(),
            _ => Err(refused("the user didn't want it saved yet", Vec::new())),
        }
    }

    pub async fn save_tool_file(
        &self,
        yaml: &str,
        untested: bool,
        overwrite: bool,
        confirm: bool,
    ) -> Value {
        self.save_tool_file_at(yaml, untested, overwrite, confirm, None)
            .await
    }

    pub async fn save_tool_file_at(
        &self,
        yaml: &str,
        untested: bool,
        overwrite: bool,
        confirm: bool,
        existing: Option<&Path>,
    ) -> Value {
        if self.drafted.drafting_disabled {
            return drafting_disabled();
        }
        let doc = match parse_tool(yaml) {
            Ok(doc) => doc,
            Err(problems) => return refused("the tool file is not valid", problems),
        };
        if let Some(target) = self.drafted.catalog.clone() {
            return self.save_tool_to_catalog(&target, doc, yaml).await;
        }
        if !untested && !self.tool_was_tested(yaml) {
            return refused(
                "this exact file hasn't passed a test run: test it first, or save it untested if the user said not to test it",
                Vec::new(),
            );
        }
        let Some(dir) = self.drafted.tools_dir.clone() else {
            return refused(
                "no tools directory is configured ([tools].paths)",
                Vec::new(),
            );
        };
        let name = format!("{USER_TOOL_PREFIX}{}", doc.name);
        let target = existing
            .map(Path::to_path_buf)
            .unwrap_or_else(|| dir.join(format!("{}.yaml", doc.name)));
        let defined_elsewhere = existing.is_none()
            && self
                .catalog
                .as_deref()
                .is_some_and(|catalog| catalog.user_tools.contains(&name))
            && !target.exists();
        if defined_elsewhere {
            return refused(
                format!("a tool named {name} is already defined in another tools directory; pick another name"),
                Vec::new(),
            );
        }
        if let Some(generator) = crate::user_tools::generated_by(&target) {
            return refused(
                format!(
                    "{} is generated by {generator}; change the tool in the code it's generated from, then regenerate",
                    target.display()
                ),
                Vec::new(),
            );
        }
        if doc.generated.is_some() {
            return refused(
                "only a generator sets `generated`; drop it from the tool file",
                Vec::new(),
            );
        }
        if target.exists() && !overwrite {
            return refused(
                format!("{} already exists; pass overwrite: true only after the user confirms replacing it", target.display()),
                Vec::new(),
            );
        }
        if confirm {
            if let Err(declined) = self.confirm_save(&name, &target, yaml).await {
                return declined;
            }
        }
        let path = match write_file(
            &target,
            &stamped(yaml, crate::format::Kind::Tool),
            overwrite,
        ) {
            Ok(path) => path,
            Err(error) => return refused(error, Vec::new()),
        };
        self.drafted.add_tool(doc);
        json!({"saved": name, "path": path.display().to_string(), "untested": untested})
    }

    pub async fn check_agent_file(&self, yaml: &str) -> Result<AgentDoc, Vec<String>> {
        let doc = parse_agent_source(yaml).map_err(|error| vec![error])?;
        if WORKBENCH_AGENTS.contains(&doc.name.as_str()) {
            return Err(vec![format!(
                "'{}' is a workbench agent; drafting workbench agents isn't supported",
                doc.name
            )]);
        }
        let fragments = global_fragments();
        let names: Vec<&str> = fragments.keys().copied().collect();
        let mut problems = validate_doc(&doc, &names);
        if let Err(error) = self.router.resolve_named(&doc.model) {
            problems.push(format!("model: {error}"));
        }
        let defs = self.planner_tool_defs().await;
        for pattern in doc.tools.iter().map(|entry| &entry.name) {
            let matches = defs
                .iter()
                .any(|def| super::catalog::glob_matches(pattern, &def.name));
            if !matches {
                let stem = pattern.trim_end_matches('*');
                let close: Vec<&str> = defs
                    .iter()
                    .map(|def| def.name.as_str())
                    .filter(|name| name.contains(stem.split("__").last().unwrap_or(stem)))
                    .take(5)
                    .collect();
                problems.push(format!(
                    "tools: '{pattern}' matches no tool in the catalog{}",
                    if close.is_empty() {
                        String::new()
                    } else {
                        format!(" (close: {})", close.join(", "))
                    }
                ));
            }
        }
        let existing: Vec<AgentDoc> = self.agents.iter().collect();
        let layered = AgentSet::layered(existing, vec![vec![doc.clone()]]);
        let referenced: Vec<String> = layered
            .agent_problems(&doc.name, &names)
            .into_iter()
            .filter(|problem| {
                !problems
                    .iter()
                    .any(|known| problem.ends_with(known.as_str()))
            })
            .collect();
        problems.extend(referenced);
        if problems.is_empty() {
            Ok(doc)
        } else {
            Err(problems)
        }
    }

    pub async fn save_agent_file(&self, yaml: &str, overwrite: bool, confirm: bool) -> Value {
        self.save_agent_file_at(yaml, overwrite, confirm, None)
            .await
    }

    pub async fn save_agent_file_at(
        &self,
        yaml: &str,
        overwrite: bool,
        confirm: bool,
        existing: Option<&Path>,
    ) -> Value {
        if self.drafted.drafting_disabled {
            return drafting_disabled();
        }
        let doc = match self.check_agent_file(yaml).await {
            Ok(doc) => doc,
            Err(problems) => return refused("the agent file has problems", problems),
        };
        if let Some(target) = self.drafted.catalog.clone() {
            return self.save_agent_to_catalog(&target, doc, yaml).await;
        }
        let Some(dir) = self.drafted.agents_dir.clone() else {
            return refused("no agents directory is available", Vec::new());
        };
        let target = existing
            .map(Path::to_path_buf)
            .unwrap_or_else(|| dir.join(format!("{}.yaml", doc.name)));
        if target.exists() && !overwrite {
            return refused(
                format!("{} already exists; pass overwrite: true only after the user confirms replacing it", target.display()),
                Vec::new(),
            );
        }
        if confirm {
            if let Err(declined) = self.confirm_save(&doc.name, &target, yaml).await {
                return declined;
            }
        }
        let path = match write_file(
            &target,
            &stamped(yaml, crate::format::Kind::Agent),
            overwrite,
        ) {
            Ok(path) => path,
            Err(error) => return refused(error, Vec::new()),
        };
        let name = doc.name.clone();
        self.drafted.add_agent(doc);
        json!({"saved": name, "path": path.display().to_string()})
    }
}
