//! The agent's complete tool catalog: base tools (MCP + built-ins) plus one
//! tool per plan document plus `plan_and_execute`.
//!
//! Plans are composable by design: plan steps may call `plan__*` tools and
//! `plan_and_execute` — the pipeline detects cycles via its call stack and
//! bounds nesting depth. Invocation logic lives in
//! [`Pipeline::call_plan`]/[`Pipeline::call_planner`]; this registry is a
//! thin adapter for the agent loop.

use crate::packs::Origin;
use crate::pipeline::{doc::PlanDoc, Pipeline};
use crate::tools::{ToolDef, ToolError, ToolOutcome, ToolRegistry};
use serde_json::{json, Value};
use std::sync::Arc;

pub const PLAN_TOOL_PREFIX: &str = "plan__";
pub const PLAN_AND_EXECUTE: &str = "plan_and_execute";

pub struct AgentToolbox {
    base: Arc<dyn ToolRegistry>,
    pipeline: Arc<Pipeline>,
    plans: Vec<PlanDoc>,
}

impl AgentToolbox {
    /// `pipeline.registry` must be `base` (or a wrapper of it).
    pub fn new(base: Arc<dyn ToolRegistry>, pipeline: Arc<Pipeline>, plans: Vec<PlanDoc>) -> Self {
        Self {
            base,
            pipeline,
            plans,
        }
    }

    pub fn refusal(&self, name: &str) -> Option<String> {
        self.pipeline.packs.refusal(&Origin::Outside, name)
    }

    fn plan_and_execute_def(&self) -> ToolDef {
        ToolDef {
            name: PLAN_AND_EXECUTE.to_string(),
            description: "Plan and execute a multi-step data-gathering task: a planner composes \
                          a validated sequence of tool calls with data flowing between steps, \
                          executes it (replanning on failures), and synthesizes an answer. Use \
                          for complex queries needing several dependent tool calls — prefer \
                          calling tools directly for simple lookups."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "required": ["query"],
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "The complete task, self-contained: include every name, id, timeframe, and constraint the planner needs (it cannot see the conversation)."
                    }
                }
            }),
            output_schema: None,
            output_example: None,
            read_only: None,
            file_input: Default::default(),
        }
    }
}

#[async_trait::async_trait]
impl ToolRegistry for AgentToolbox {
    async fn tools(&self) -> Result<Vec<ToolDef>, ToolError> {
        let mut defs = self.base.tools().await?;
        for doc in self
            .plans
            .iter()
            .filter(|doc| self.pipeline.requirements.plan_runnable(&doc.identifier))
        {
            defs.push(ToolDef {
                name: doc.tool_name(),
                description: doc.tool_description(),
                input_schema: doc.tool_input_schema(),
                output_schema: Some(doc.result_schema()),
                output_example: None,
                read_only: None,
                file_input: Default::default(),
            });
        }
        defs.push(self.plan_and_execute_def());
        defs.extend(crate::pipeline::drafter_tool_defs());
        self.pipeline
            .packs
            .retain_shown(&Origin::Outside, &mut defs);
        Ok(defs)
    }

    async fn invoke(&self, name: &str, input: Value) -> Result<ToolOutcome, ToolError> {
        if let Some(message) = self.refusal(name) {
            return Ok(ToolOutcome {
                result: json!({ "error": message }),
                is_error: true,
            });
        }
        if let Some(outcome) = self.pipeline.call_drafter_tool(name, input.clone()).await {
            return Ok(outcome);
        }
        if name == PLAN_AND_EXECUTE {
            let call = self.pipeline.call_planner(&input).await;
            return Ok(ToolOutcome {
                result: call.result,
                is_error: call.is_error,
            });
        }
        if let Some(identifier) = self.pipeline.packs.plan_target(name) {
            if self.plans.iter().any(|d| d.identifier == identifier) {
                let call = self.pipeline.call_plan(identifier, input).await;
                return Ok(ToolOutcome {
                    result: call.result,
                    is_error: call.is_error,
                });
            }
        }
        if let Some((_, crate::packs::ItemKind::Agent, _)) = self.pipeline.packs.routed(name) {
            let path = crate::pipeline::StepPath::top(name);
            let outcome = match self.pipeline.run_subagent(&path, name, input).await {
                Ok(run) => run.outcome,
                Err(crate::pipeline::DispatchError::Failed(message)) => ToolOutcome {
                    result: json!({ "error": message }),
                    is_error: true,
                },
                Err(crate::pipeline::DispatchError::Aborted { error }) => ToolOutcome {
                    result: json!({ "error": format!("agent '{name}' aborted"), "cause": error }),
                    is_error: true,
                },
            };
            return Ok(outcome);
        }
        self.base.invoke(name, input).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use dive_config::{ModelChoice, ModelRoles};
    use dive_llm::types::{ChatRequest, ChatResponse, EventStream, StopReason, Usage};
    use dive_llm::{ChatProvider, LlmError};
    use std::collections::HashMap;
    use std::sync::Mutex;

    struct EchoProvider;

    #[async_trait]
    impl ChatProvider for EchoProvider {
        async fn chat(&self, _req: ChatRequest) -> Result<ChatResponse, LlmError> {
            Ok(ChatResponse {
                content: Some("solved".into()),
                tool_calls: vec![],
                thinking: Vec::new(),
                structured: None,
                stop_reason: StopReason::EndTurn,
                usage: Usage::default(),
            })
        }
        async fn chat_stream(&self, req: ChatRequest) -> Result<EventStream, LlmError> {
            use futures::StreamExt;
            let response = self.chat(req).await?;
            Ok(
                futures::stream::iter(vec![Ok(dive_llm::types::StreamEvent::Completed(response))])
                    .boxed(),
            )
        }
    }

    struct BaseRegistry {
        invocations: Mutex<Vec<(String, Value)>>,
    }

    #[async_trait]
    impl ToolRegistry for BaseRegistry {
        async fn tools(&self) -> Result<Vec<ToolDef>, ToolError> {
            Ok(vec![ToolDef {
                name: "t__echo".into(),
                description: "echo".into(),
                input_schema: json!({"type": "object"}),
                output_schema: None,
                output_example: None,
                read_only: Some(true),
                file_input: Default::default(),
            }])
        }
        async fn invoke(&self, name: &str, input: Value) -> Result<ToolOutcome, ToolError> {
            self.invocations
                .lock()
                .unwrap()
                .push((name.to_string(), input.clone()));
            Ok(ToolOutcome {
                result: json!({"echoed": input}),
                is_error: false,
            })
        }
    }

    fn toolbox(doc: PlanDoc) -> (AgentToolbox, Arc<BaseRegistry>) {
        let base = Arc::new(BaseRegistry {
            invocations: Mutex::new(Vec::new()),
        });
        let mut providers: HashMap<String, Arc<dyn ChatProvider>> = HashMap::new();
        providers.insert("mock".into(), Arc::new(EchoProvider));
        let router = Arc::new(dive_llm::ModelRouter::with_providers(
            providers,
            ModelRoles::from([(
                "default",
                ModelChoice {
                    kind: None,
                    provider: "mock".into(),
                    model: "m".into(),
                    temperature: None,
                    description: None,
                    fallbacks: Vec::new(),
                    context_window: None,
                    images: None,
                },
            )]),
        ));
        let pipeline = Arc::new(Pipeline {
            router,
            registry: base.clone(),
            events: Arc::new(crate::NullSink),
            plans: Arc::new(vec![doc.clone()]),
            call_stack: Vec::new(),
            store: None,
            gate: None,
            interlocutor: None,
            catalog: None,
            requirements: Default::default(),
            user_context: String::new(),
            current_date: "2026-07-09".into(),
            max_attempts: 2,
            max_agent_iterations: 15,
            usage: std::sync::Arc::new(crate::usage::UsageLedger::unpriced()),
            agents: Arc::new(crate::agent::doc::AgentSet::default()),
            agent_depth: 0,
            always_loaded: Default::default(),
            search_pool: None,
            drafted: Default::default(),
            packs: Default::default(),
            origin: Default::default(),
            files: None,
            replayed_tool_calls: Arc::default(),
        });
        (AgentToolbox::new(base.clone(), pipeline, vec![doc]), base)
    }

    fn doc() -> PlanDoc {
        str::parse::<crate::pipeline::doc::PlanDoc>(
            r#"
identifier: demo
name: Demo
description: Echo the team name
input_schema:
  type: object
  required: [team]
  properties:
    team: { type: string }
steps:
  - id: E0
    tool_name: t__echo
    input: { q: "{{input.team}}" }
solver:
  query_to_answer: "What did the echo return?"
  data:
    result: "{{E0}}"
"#,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn exposes_plan_tools_and_plan_and_execute() {
        let (toolbox, _) = toolbox(doc());
        let defs = toolbox.tools().await.unwrap();
        let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
        assert!(names.contains(&"t__echo"));
        assert!(names.contains(&"plan__demo"));
        assert!(names.contains(&"plan_and_execute"));
    }

    #[tokio::test]
    async fn plan_tool_runs_the_pipeline_with_inputs() {
        let (toolbox, base) = toolbox(doc());
        let outcome = toolbox
            .invoke("plan__demo", json!({"team": "Platform"}))
            .await
            .unwrap();
        assert!(!outcome.is_error);
        assert_eq!(outcome.result["answer"], "solved");
        let invocations = base.invocations.lock().unwrap();
        assert_eq!(
            invocations[0].1,
            json!({"q": "Platform"}),
            "input root rendered"
        );
    }

    #[tokio::test]
    async fn missing_required_inputs_error_with_schema() {
        let (toolbox, base) = toolbox(doc());
        let outcome = toolbox.invoke("plan__demo", json!({})).await.unwrap();
        assert!(outcome.is_error);
        assert!(outcome.result["problems"][0]
            .as_str()
            .unwrap()
            .contains("team"));
        assert!(base.invocations.lock().unwrap().is_empty(), "no steps ran");
    }
}
