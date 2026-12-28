use super::agent::PLANNER_TOOL;
use super::catalog::glob_matches;
use super::gate::StepPath;
use super::native_tools::{native_tool_defs, tool_error};
use super::{DispatchError, Pipeline};
use crate::agent::deferral;
use crate::agent::doc::{
    global_fragments, input_problems, render_system_prompt, AgentDoc, CHAT_AGENT,
};
use crate::agent::task::{run_task_agent, TaskError, TaskSpec, TaskTools};
use crate::tools::{ToolDef, ToolOutcome};
use crate::usage::CallSite;
use async_trait::async_trait;
use dive_llm::types::{ChatMessage, ToolCall, ToolSpec};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

pub const AGENT_TOOL_PREFIX: &str = "agent__";

pub const MAX_SUBAGENT_DEPTH: usize = 3;

pub fn named_agent_tool_def(doc: &AgentDoc) -> ToolDef {
    ToolDef {
        name: doc.tool_name(),
        description: doc.description.clone(),
        input_schema: doc.subagent_input_schema(),
        output_schema: Some(doc.subagent_output_schema()),
        output_example: None,
        read_only: None,
        file_input: crate::tools::FileInput::Model(doc.model.clone()),
    }
}

impl Pipeline {
    pub(super) fn agent_tool_defs(&self) -> Vec<ToolDef> {
        self.agents
            .iter()
            .filter(|doc| doc.name != CHAT_AGENT)
            .filter(|doc| self.requirements.agent_runnable(&doc.name))
            .map(|doc| named_agent_tool_def(&doc))
            .collect()
    }

    pub(super) async fn call_agent(
        &self,
        path: &StepPath,
        name: &str,
        input: Value,
        parent_call_path: Option<String>,
    ) -> Result<ToolOutcome, DispatchError> {
        let call_path_base = match parent_call_path {
            Some(parent) => format!("{parent}/agent:{name}"),
            None => crate::run::step_path(&self.call_stack, &path.to_string()),
        };
        Ok(self
            .run_subagent_at(path, name, input, call_path_base)
            .await?
            .outcome)
    }

    pub(crate) async fn run_subagent(
        &self,
        path: &StepPath,
        name: &str,
        input: Value,
    ) -> Result<SubagentRun, DispatchError> {
        let call_path_base = match crate::run::call_path() {
            Some(parent) => format!("{parent}/agent:{name}"),
            None => crate::run::step_path(&self.call_stack, &path.to_string()),
        };
        self.run_subagent_at(path, name, input, call_path_base)
            .await
    }

    async fn run_subagent_at(
        &self,
        path: &StepPath,
        name: &str,
        input: Value,
        call_path_base: String,
    ) -> Result<SubagentRun, DispatchError> {
        let failed = |message: String| Ok(SubagentRun::refused(message));
        if self.agent_depth >= MAX_SUBAGENT_DEPTH {
            return failed(format!(
                "agent '{name}' not started: subagents nest at most {MAX_SUBAGENT_DEPTH} deep"
            ));
        }
        let Some(doc) = self.agents.get(name) else {
            return failed(format!("no agent named '{name}'"));
        };
        if let Some(refusal) = self
            .requirements
            .refusal(&crate::requirements::Item::Agent(name.to_string()))
        {
            return failed(refusal.to_string());
        }
        let problems = input_problems(&doc.subagent_input_schema(), &input);
        if !problems.is_empty() {
            return failed(format!(
                "invalid input for agent '{name}': {}",
                problems.join("; ")
            ));
        }
        let session = BTreeMap::from([
            ("date", self.current_date.clone()),
            ("user", self.user_context.clone()),
        ]);
        let system = match render_system_prompt(&doc, &global_fragments(), &session) {
            Ok(system) => system,
            Err(error) => return failed(error),
        };
        let prompt = match &doc.input_schema {
            None => input["prompt"].as_str().unwrap_or_default().to_string(),
            Some(_) => serde_json::to_string_pretty(&input).unwrap_or_default(),
        };
        let mut child = self.clone();
        child.agent_depth += 1;
        child.origin = crate::packs::Origin::of(doc.source.pack());
        let (tools, pool) = child.agent_tools(&doc).await;
        child.search_pool = Some(pool);
        let allowed: BTreeSet<String> = tools.iter().map(|tool| tool.name.clone()).collect();
        let spec = TaskSpec {
            model: doc.model.clone(),
            system,
            prompt,
            tools,
            max_iterations: doc.max_iterations.or(Some(self.max_agent_iterations)),
            output_schema: doc.output_schema.clone(),
        };
        let agent_path = path.nested(&doc.tool_name(), None);
        let empty = Map::new();
        let tools = AgentTools {
            pipeline: &child,
            path: &agent_path,
            call_path_base,
            scope: &empty,
            allowed: &allowed,
            brief_search: !deferral::lists_search(&doc.tool_names()),
        };
        let site = CallSite::role(doc.model.clone())
            .at(path.to_string())
            .in_plans(&self.call_stack);
        match run_task_agent(&spec, &self.router, &site, self.events.as_ref(), &tools).await {
            Ok(outcome) => Ok(SubagentRun {
                outcome: if outcome.final_ {
                    ToolOutcome {
                        result: outcome.output.clone(),
                        is_error: false,
                    }
                } else {
                    ToolOutcome {
                        result: json!({
                            "error": format!("agent '{name}' ran out of rounds before answering"),
                            "partial": outcome.output,
                        }),
                        is_error: true,
                    }
                },
                output: outcome.output,
                messages: outcome.messages,
                final_: outcome.final_,
            }),
            Err(TaskError::Failed(message)) => failed(format!("agent '{name}' failed: {message}")),
            Err(TaskError::Aborted(error)) => Err(DispatchError::Aborted { error }),
        }
    }

    async fn agent_tools(&self, doc: &AgentDoc) -> (Vec<ToolSpec>, std::sync::Arc<Vec<ToolDef>>) {
        let mut candidates = self.registry.tools().await.unwrap_or_default();
        candidates.extend(native_tool_defs());
        candidates.extend(self.callable_plan_defs());
        self.packs.retain_shown(&self.origin, &mut candidates);
        let search = candidates
            .iter()
            .find(|tool| tool.name == deferral::SEARCH_TOOL)
            .cloned();
        let mut defs: Vec<ToolDef> = candidates
            .into_iter()
            .filter(|tool| tool.name != PLANNER_TOOL)
            .filter(|tool| {
                doc.tools
                    .iter()
                    .any(|entry| glob_matches(&entry.name, &tool.name))
            })
            .collect();
        let subagents: Vec<ToolDef> = doc
            .subagents
            .iter()
            .filter_map(|target| self.agents.get(target))
            .filter(|target| self.packs.shows(&self.origin, &target.name))
            .map(|target| named_agent_tool_def(&target))
            .collect();
        let mut standing: Vec<String> = self.always_loaded.to_vec();
        standing.extend(doc.pre_loaded());
        standing.extend(subagents.iter().map(|def| def.name.clone()));
        let own = deferral::deferrable(&defs, &standing)
            .into_iter()
            .cloned()
            .collect();
        let pool = self
            .agent_search_pool(own, deferral::lists_search(&doc.tool_names()))
            .await;
        defs.extend(subagents);
        deferral::with_search(&mut defs, &standing, search);
        (deferral::specs(defs, &standing), pool)
    }
}

pub struct SubagentRun {
    pub outcome: ToolOutcome,
    pub output: Value,
    pub messages: Vec<ChatMessage>,
    pub final_: bool,
}

impl SubagentRun {
    fn refused(message: String) -> Self {
        Self {
            outcome: tool_error(message),
            output: Value::Null,
            messages: Vec::new(),
            final_: false,
        }
    }
}

struct AgentTools<'a> {
    pipeline: &'a Pipeline,
    path: &'a StepPath,
    call_path_base: String,
    scope: &'a Map<String, Value>,
    allowed: &'a BTreeSet<String>,
    brief_search: bool,
}

#[async_trait]
impl TaskTools for AgentTools<'_> {
    async fn execute(&self, calls: &[ToolCall], round: u32) -> Result<Vec<ChatMessage>, TaskError> {
        let mut offered: Vec<(usize, &ToolCall)> = Vec::new();
        let mut refused: Vec<(usize, ChatMessage)> = Vec::new();
        for (index, call) in calls.iter().enumerate() {
            if self.allowed.contains(&call.name) {
                offered.push((index, call));
            } else {
                refused.push((
                    index,
                    ChatMessage::ToolResult {
                        tool_call_id: call.id.clone(),
                        content: json!({ "error": format!("tool '{}' is not available to this agent", call.name) }),
                        is_error: true,
                    },
                ));
            }
        }
        let executed = self
            .pipeline
            .execute_agent_tools_indexed(
                &offered,
                self.path,
                &self.call_path_base,
                round,
                self.scope,
                self.brief_search,
            )
            .await?;
        let mut results: Vec<(usize, ChatMessage)> = offered
            .into_iter()
            .map(|(index, _)| index)
            .zip(executed)
            .chain(refused)
            .collect();
        results.sort_by_key(|(index, _)| *index);
        Ok(results.into_iter().map(|(_, message)| message).collect())
    }
}
