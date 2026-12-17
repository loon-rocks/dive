use super::artifact::{self, ArtifactKind, Prepared, Tester, FAIL_TEST, TEST_NETWORK};
use super::event::WorkbenchEvent;
use super::network::{Network, Node};
use super::tools::SharedDraft;
use crate::attachment::{Acted, Called};
use crate::evidence::{Evidence, Item};
use dive_config::{ModelKind, Role};
use dive_core::pipeline::condition::{check_gate, DecideGate, Gate};
use dive_core::pipeline::Pipeline;
use dive_llm::decision::LikelihoodCriteria;
use dive_llm::ModelRouter;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedSender;

const VERDICT_PROMPT: &str = include_str!("prompts/test_verdict.md");
const DECISION_PROMPT: &str = include_str!("prompts/test_decision.md");
const SUCCESS_FALLBACK: &str = include_str!("prompts/test_success.md");
const SHOWN_CHARS: usize = 6000;
const PURPOSE: &str = "Check the edits against the evidence's call.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Judge {
    Decider,
    Judge,
}

impl Judge {
    pub fn of(router: &ModelRouter) -> Self {
        if router.kind_of_role(Role::Decider.as_str()) == Some(ModelKind::Decision) {
            Self::Decider
        } else {
            Self::Judge
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    pub passed: bool,
    pub reason: Option<String>,
    pub probability: Option<f64>,
    pub judge: Judge,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Before {
    Error(String),
    Output(Value),
}

pub struct Answered<'a> {
    pub kind: ArtifactKind,
    pub success: &'a str,
    pub input: &'a Value,
    pub answer: &'a str,
    pub before: Option<&'a Before>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub arguments: Value,
    pub before: Option<Before>,
}

fn shown(value: &Value) -> String {
    let text = match value {
        Value::String(text) => text.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    };
    let total = text.chars().count();
    if total <= SHOWN_CHARS {
        return text;
    }
    format!(
        "{}\n(the first {SHOWN_CHARS} of {total} characters)",
        text.chars().take(SHOWN_CHARS).collect::<String>()
    )
}

fn parsed(answer: &str) -> Value {
    serde_json::from_str(answer).unwrap_or_else(|_| Value::String(answer.to_string()))
}

fn before(output: &Option<Value>, error: &Option<String>) -> Option<Before> {
    match (error, output) {
        (Some(error), _) => Some(Before::Error(error.clone())),
        (None, Some(output)) => Some(Before::Output(output.clone())),
        (None, None) => None,
    }
}

fn message_of(input: &Value) -> Option<String> {
    let text = match input {
        Value::Null => return None,
        Value::String(text) => text.clone(),
        Value::Object(fields) => match fields.get("message").and_then(Value::as_str) {
            Some(message) => message.to_string(),
            None => input.to_string(),
        },
        other => other.to_string(),
    };
    (!text.trim().is_empty()).then_some(text)
}

fn changes_only(network: &Network, item: &Item) -> bool {
    let changed: Vec<&Node> = network.nodes.iter().filter(|node| node.changed()).collect();
    !changed.is_empty()
        && changed
            .iter()
            .all(|node| node.kind == item.kind && node.names(&item.name))
}

pub fn target(
    network: &Network,
    evidence: Option<&Evidence>,
    given: &Value,
) -> Result<Target, String> {
    let chosen = evidence.map(|evidence| {
        let focused = evidence
            .focus
            .as_ref()
            .and_then(|focus| Some((focus, focus.item.as_ref()?)))
            .filter(|(_, item)| changes_only(network, item));
        match focused {
            Some((focus, item)) => (
                item.clone(),
                focus.input.clone(),
                before(&focus.output, &focus.error),
            ),
            None => (
                evidence.item.clone(),
                evidence.input.clone(),
                before(&evidence.output, &evidence.error),
            ),
        }
    });
    let entry = given["entry"]
        .as_str()
        .map(str::to_string)
        .or_else(|| chosen.as_ref().map(|(item, _, _)| item.name.clone()))
        .ok_or("there is no evidence to test against: pass `entry`, with `message` for an agent or `input` for a plan or tool")?;
    let node = network
        .nodes
        .iter()
        .find(|node| node.names(&entry))
        .ok_or_else(|| format!("`entry` must name an item in the network, not '{entry}'"))?;
    let chosen = chosen.filter(|(item, _, _)| item.kind == node.kind && node.names(&item.name));
    let mut arguments = json!({"entry": node.name, "purpose": PURPOSE});
    match node.kind {
        ArtifactKind::Agent => {
            let message = given["message"]
                .as_str()
                .map(str::to_string)
                .or_else(|| chosen.as_ref().and_then(|(_, input, _)| message_of(input)))
                .ok_or_else(|| format!("`message` is required to test the agent {}", node.name))?;
            arguments["message"] = json!(message);
        }
        _ => {
            let input = match (&given["input"], &chosen) {
                (Value::Object(_), _) => given["input"].clone(),
                (_, Some((_, input @ Value::Object(_), _))) => input.clone(),
                _ => json!({}),
            };
            arguments["input"] = input;
        }
    }
    Ok(Target {
        arguments,
        before: chosen.and_then(|(_, _, before)| before),
    })
}

pub fn success_line(network: &Network) -> String {
    network
        .restate
        .as_ref()
        .map(|restate| restate.success.trim())
        .filter(|success| !success.is_empty())
        .unwrap_or(SUCCESS_FALLBACK.trim())
        .to_string()
}

pub async fn judge(router: &ModelRouter, answered: &Answered<'_>) -> Result<Verdict, String> {
    let judge = Judge::of(router);
    let outcome = match judge {
        Judge::Decider => {
            let mut state = json!({
                "success": answered.success,
                "input": answered.input,
                "answer": parsed(answered.answer),
            });
            if let Some(before) = answered.before {
                state["before"] = json!(before);
            }
            let gate = DecideGate {
                question: DECISION_PROMPT
                    .trim()
                    .replace("{kind}", answered.kind.label()),
                state: Some(state),
                model: None,
                criteria: Some(LikelihoodCriteria {
                    yes: "The answer meets the success line".to_string(),
                    no: "The answer falls short of the success line".to_string(),
                }),
                min_confidence: None,
                options: None,
            };
            check_gate(Gate::Decide(&gate), router).await?
        }
        Judge::Judge => {
            let before = answered
                .before
                .map(|before| match before {
                    Before::Error(error) => format!(
                        "\n## Before the edit\nThe same call stopped with this error:\n{}\n",
                        shown(&json!(error))
                    ),
                    Before::Output(output) => format!(
                        "\n## Before the edit\nThe same call returned:\n{}\n",
                        shown(output)
                    ),
                })
                .unwrap_or_default();
            let question = VERDICT_PROMPT
                .replace("{kind}", answered.kind.label())
                .replace("{success}", answered.success)
                .replace("{input}", &shown(answered.input))
                .replace("{answer}", &shown(&parsed(answered.answer)))
                .replace("{before}", &before);
            check_gate(
                Gate::Infer {
                    question: &question,
                    model: None,
                },
                router,
            )
            .await?
        }
    };
    let reason = outcome.reason.or_else(|| {
        outcome
            .probability
            .filter(|_| !outcome.triggered)
            .map(|probability| {
                format!(
                    "the decision model put the chance that the answer meets the success line at {:.0}%",
                    probability * 100.0
                )
            })
    });
    Ok(Verdict {
        passed: outcome.triggered,
        reason,
        probability: outcome.probability,
        judge,
    })
}

fn at_fault(network: &Network, entry: &Node, ran: &[String]) -> Vec<String> {
    let changed: Vec<String> = network
        .nodes
        .iter()
        .filter(|node| node.changed())
        .filter(|node| ran.contains(&node.name) || ran.contains(&node.catalog_name()))
        .map(|node| node.name.clone())
        .collect();
    if changed.is_empty() {
        vec![entry.name.clone()]
    } else {
        changed
    }
}

pub async fn test(
    draft: &SharedDraft,
    pipeline: &Pipeline,
    tester: &Tester,
    tx: &UnboundedSender<WorkbenchEvent>,
    evidence: Option<&Evidence>,
    given: &Value,
) -> Result<Acted, String> {
    let network = draft.lock().unwrap().network.clone();
    let Target { arguments, before } = target(&network, evidence, given)?;
    let case = match artifact::prepare_test(draft, pipeline, tx, &arguments).await? {
        Prepared::Ready(case) => case,
        Prepared::MissingSecrets(report) => {
            return Ok(Acted {
                result: json!({
                    "passed": false,
                    "entry": arguments["entry"],
                    "status": "missing_secrets",
                    "missing_secrets": report["missing_secrets"],
                    "answer": null,
                    "reason": null,
                }),
                calls: vec![Called {
                    name: TEST_NETWORK.to_string(),
                    arguments,
                    result: report,
                }],
            });
        }
    };
    let tested = artifact::run_test(draft, pipeline, tester, tx, &case).await?;
    let verdict = if tested.run.passed {
        let success = success_line(&network);
        let shown_input = arguments
            .get("message")
            .unwrap_or(&arguments["input"])
            .clone();
        let answered = Answered {
            kind: case.node.kind,
            success: &success,
            input: &shown_input,
            answer: &tested.run.answer,
            before: before.as_ref(),
        };
        match judge(&pipeline.router, &answered).await {
            Ok(verdict) => Some(verdict),
            Err(problem) => {
                draft.lock().unwrap().network.testing = None;
                artifact::publish(draft, tx);
                return Err(format!(
                    "the test ran, but its answer couldn't be judged: {problem}"
                ));
            }
        }
    } else {
        None
    };
    let report = tested.report();
    let run = tested.run.clone();
    artifact::record_test(draft, tx, tested.run);
    let mut calls = vec![Called {
        name: TEST_NETWORK.to_string(),
        arguments,
        result: report,
    }];
    let passed = run.passed && verdict.as_ref().is_some_and(|verdict| verdict.passed);
    let reason = verdict.as_ref().and_then(|verdict| verdict.reason.clone());
    if run.passed && !passed {
        let nodes = at_fault(&network, &case.node, &run.ran);
        let said = reason.clone().unwrap_or_default();
        draft.lock().unwrap().network.fail_last_test(&said, &nodes);
        artifact::publish(draft, tx);
        calls.push(Called {
            name: FAIL_TEST.to_string(),
            arguments: json!({"reason": said, "nodes": nodes}),
            result: json!({"failed": nodes, "reason": said}),
        });
    }
    let mut result = json!({
        "passed": passed,
        "entry": case.node.name,
        "answer": run.answer,
        "reason": reason,
        "errored": !run.passed,
        "judge": verdict.as_ref().map(|verdict| verdict.judge),
        "ran": run.ran,
    });
    if let Some(probability) = verdict.as_ref().and_then(|verdict| verdict.probability) {
        result["probability"] = json!(probability);
    }
    if !tested.steps.is_empty() {
        result["steps"] = json!(tested.steps);
    }
    Ok(Acted { result, calls })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evidence::Focus;
    use crate::workbench::artifact::Existing;
    use crate::workbench::network::Origin;
    use async_trait::async_trait;
    use dive_config::{ModelChoice, ModelRoles};
    use dive_llm::decision::{Answer, DecisionRequest, DecisionResponse};
    use dive_llm::types::{ChatRequest, ChatResponse, EventStream, StopReason, Usage};
    use dive_llm::{ChatProvider, DecisionProvider, LlmError};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    const PLAN: &str = "identifier: digest\nname: Digest\ndescription: d\nsteps: []\n";
    const TOOL: &str = "name: fetch\ndescription: Fetches\nkind: exec\ncommand: cat\n";
    const AGENT: &str =
        "name: desk\ndescription: Answers\nmodel: default\ntools: []\nsystem_prompt: You answer.\n";

    fn opened(name: &str, yaml: &str) -> Existing {
        Existing {
            yaml: yaml.to_string(),
            editing: None,
            name: name.to_string(),
            origin: Origin::File,
        }
    }

    fn network(changed: &[(ArtifactKind, &str, &str)]) -> Network {
        let mut network = Network::default();
        for (kind, name, yaml) in [
            (ArtifactKind::Plan, "digest", PLAN),
            (ArtifactKind::Tool, "fetch", TOOL),
            (ArtifactKind::Agent, "desk", AGENT),
        ] {
            network.open(kind, opened(name, yaml), Vec::new());
        }
        for (kind, name, yaml) in changed {
            network
                .put_draft(*kind, name, format!("{yaml}version: 1\n"), Vec::new())
                .unwrap();
        }
        network
    }

    fn evidence() -> Evidence {
        Evidence {
            thread: "t1".to_string(),
            call: None,
            item: Item {
                kind: ArtifactKind::Plan,
                name: "digest".to_string(),
            },
            input: json!({"since": "v1"}),
            output: Some(json!({"summary": "nothing"})),
            error: None,
            trace: Vec::new(),
            turn: false,
            focus: Some(Focus {
                span: "s".to_string(),
                name: "user__fetch".to_string(),
                step: Some("E1".to_string()),
                model: None,
                item: Some(Item {
                    kind: ArtifactKind::Tool,
                    name: "fetch".to_string(),
                }),
                input: json!({"url": "https://example.com"}),
                output: None,
                error: Some("timed out".to_string()),
            }),
        }
    }

    #[test]
    fn the_test_targets_the_evidence_s_item_with_its_input() {
        let network = network(&[
            (ArtifactKind::Plan, "digest", PLAN),
            (ArtifactKind::Tool, "fetch", TOOL),
        ]);
        let target = target(&network, Some(&evidence()), &json!({})).unwrap();
        assert_eq!(target.arguments["entry"], json!("digest"));
        assert_eq!(target.arguments["input"], json!({"since": "v1"}));
        assert_eq!(
            target.before,
            Some(Before::Output(json!({"summary": "nothing"})))
        );
    }

    #[test]
    fn a_change_only_inside_the_focus_s_item_tests_that_item_with_the_focus_s_input() {
        let network = network(&[(ArtifactKind::Tool, "fetch", TOOL)]);
        let target = target(&network, Some(&evidence()), &json!({})).unwrap();
        assert_eq!(target.arguments["entry"], json!("fetch"));
        assert_eq!(
            target.arguments["input"],
            json!({"url": "https://example.com"})
        );
        assert_eq!(target.before, Some(Before::Error("timed out".to_string())));
    }

    #[test]
    fn an_agent_is_tested_with_the_turn_s_message_and_given_values_win() {
        let network = network(&[(ArtifactKind::Agent, "desk", AGENT)]);
        let mut turn = evidence();
        turn.focus = None;
        turn.turn = true;
        turn.item = Item {
            kind: ArtifactKind::Agent,
            name: "desk".to_string(),
        };
        turn.input = json!("what changed this week?");
        let target = super::target(&network, Some(&turn), &json!({})).unwrap();
        assert_eq!(target.arguments["entry"], json!("desk"));
        assert_eq!(
            target.arguments["message"],
            json!("what changed this week?")
        );

        let given =
            super::target(&network, Some(&turn), &json!({"message": "and last week?"})).unwrap();
        assert_eq!(given.arguments["message"], json!("and last week?"));

        let elsewhere = super::target(&network, Some(&turn), &json!({"entry": "digest"})).unwrap();
        assert_eq!(elsewhere.arguments["entry"], json!("digest"));
        assert_eq!(elsewhere.arguments["input"], json!({}));
        assert!(elsewhere.before.is_none());
    }

    #[test]
    fn without_evidence_the_test_needs_an_entry() {
        let network = network(&[(ArtifactKind::Plan, "digest", PLAN)]);
        assert!(target(&network, None, &json!({})).is_err());
        let given = target(
            &network,
            None,
            &json!({"entry": "plan__digest", "input": {"a": 1}}),
        )
        .unwrap();
        assert_eq!(given.arguments["entry"], json!("digest"));
        assert_eq!(given.arguments["input"], json!({"a": 1}));
        assert!(target(&network, None, &json!({"entry": "desk"})).is_err());
    }

    struct Verdicts(Mutex<Vec<Value>>, Mutex<Vec<String>>);

    #[async_trait]
    impl ChatProvider for Verdicts {
        async fn chat(&self, request: ChatRequest) -> Result<ChatResponse, LlmError> {
            self.1
                .lock()
                .unwrap()
                .push(serde_json::to_string(&request.messages).unwrap_or_default());
            let structured =
                self.0.lock().unwrap().pop().ok_or_else(|| {
                    LlmError::Unsupported("no chat model in this test".to_string())
                })?;
            Ok(ChatResponse {
                content: None,
                tool_calls: Vec::new(),
                thinking: Vec::new(),
                structured: Some(structured),
                stop_reason: StopReason::EndTurn,
                usage: Usage::default(),
            })
        }

        async fn chat_stream(&self, request: ChatRequest) -> Result<EventStream, LlmError> {
            use futures::StreamExt;
            let response = self.chat(request).await?;
            Ok(
                futures::stream::iter(vec![Ok(dive_llm::types::StreamEvent::Completed(response))])
                    .boxed(),
            )
        }
    }

    struct Likely(f64, Mutex<Vec<DecisionRequest>>);

    #[async_trait]
    impl DecisionProvider for Likely {
        async fn decide(&self, req: DecisionRequest) -> Result<DecisionResponse, LlmError> {
            self.1.lock().unwrap().push(req.clone());
            Ok(DecisionResponse {
                answers: req
                    .questions
                    .keys()
                    .map(|name| {
                        (
                            name.clone(),
                            Answer::Likelihood {
                                probability: self.0,
                            },
                        )
                    })
                    .collect(),
                model: String::new(),
                usage: Default::default(),
            })
        }
    }

    fn choice(provider: &str, kind: Option<ModelKind>) -> ModelChoice {
        ModelChoice {
            kind,
            provider: provider.to_string(),
            model: format!("{provider}-model"),
            temperature: None,
            description: None,
            fallbacks: Vec::new(),
            context_window: None,
            images: None,
        }
    }

    fn router(chat: Arc<Verdicts>, decider: Option<Arc<Likely>>) -> ModelRouter {
        let mut roles = vec![("default".to_string(), choice("chat", None))];
        if decider.is_some() {
            roles.push((
                "decider".to_string(),
                choice("ts", Some(ModelKind::Decision)),
            ));
        }
        let router = ModelRouter::with_providers(
            HashMap::from([("chat".to_string(), chat as Arc<dyn ChatProvider>)]),
            roles.into_iter().collect::<ModelRoles>(),
        );
        match decider {
            Some(decider) => router.with_deciders(HashMap::from([(
                "ts".to_string(),
                decider as Arc<dyn DecisionProvider>,
            )])),
            None => router,
        }
    }

    fn answered<'a>(input: &'a Value, before: Option<&'a Before>) -> Answered<'a> {
        Answered {
            kind: ArtifactKind::Plan,
            success: "Lists every change since v1",
            input,
            answer: "{\"summary\": \"two changes\"}",
            before,
        }
    }

    #[tokio::test]
    async fn the_decider_judges_when_one_is_configured() {
        let chat = Arc::new(Verdicts(Mutex::new(Vec::new()), Mutex::new(Vec::new())));
        let decider = Arc::new(Likely(0.2, Mutex::new(Vec::new())));
        let router = router(chat.clone(), Some(decider.clone()));
        let input = json!({"since": "v1"});
        let before = Before::Output(json!({"summary": "nothing"}));
        let verdict = judge(&router, &answered(&input, Some(&before)))
            .await
            .unwrap();
        assert_eq!(verdict.judge, Judge::Decider);
        assert!(!verdict.passed);
        assert_eq!(verdict.probability, Some(0.2));
        assert!(verdict.reason.unwrap().contains("20%"));
        assert!(chat.1.lock().unwrap().is_empty(), "no chat model was asked");
        let asked = decider.1.lock().unwrap();
        assert_eq!(asked.len(), 1);
        assert_eq!(
            asked[0].state["success"],
            json!("Lists every change since v1")
        );
        assert_eq!(asked[0].state["answer"], json!({"summary": "two changes"}));
        assert_eq!(
            asked[0].state["before"],
            json!({"output": {"summary": "nothing"}})
        );
    }

    #[tokio::test]
    async fn the_judge_role_answers_when_there_is_no_decider() {
        let chat = Arc::new(Verdicts(
            Mutex::new(vec![
                json!({"verdict": true, "reason": "Both changes are listed."}),
            ]),
            Mutex::new(Vec::new()),
        ));
        let router = router(chat.clone(), None);
        let input = json!({"since": "v1"});
        let before = Before::Error("timed out".to_string());
        let verdict = judge(&router, &answered(&input, Some(&before)))
            .await
            .unwrap();
        assert_eq!(verdict.judge, Judge::Judge);
        assert!(verdict.passed);
        assert_eq!(verdict.reason.as_deref(), Some("Both changes are listed."));
        assert_eq!(verdict.probability, None);
        let asked = chat.1.lock().unwrap();
        assert_eq!(asked.len(), 1);
        assert!(
            asked[0].contains("Lists every change since v1"),
            "{}",
            asked[0]
        );
        assert!(asked[0].contains("timed out"), "{}", asked[0]);
        assert!(asked[0].contains("two changes"), "{}", asked[0]);
    }

    #[test]
    fn the_success_line_falls_back_when_nothing_was_sketched() {
        assert_eq!(success_line(&Network::default()), SUCCESS_FALLBACK.trim());
    }
}
