use crate::chat::{ChatStart, EntryTap, JtiTaken, RunTaken, SessionBusy, TurnAs};
use crate::identity::RunOrigin;
use crate::ops::run::RunControl;
use crate::runtime::{PipelineHooks, Runtime};
use dive_core::agent::doc::{AgentDoc, AgentSource};
use dive_core::packs::Origin;
use dive_core::run::{Identity, RunToken};
use dive_core::store::{NewSession, RunMeta, SessionKind, SessionMeta, StoreError};
use dive_core::{EventSink, Store};
use serde::Serialize;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

pub const CONVERSATION_TITLE: &str = "Conversation";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AgentInfo {
    pub name: String,
    pub description: String,
    pub catalog_version: Option<u64>,
}

impl AgentInfo {
    fn of(doc: &AgentDoc) -> Self {
        Self {
            name: doc.name.clone(),
            description: doc.description.clone(),
            catalog_version: match doc.source {
                AgentSource::Catalog { version } => Some(version),
                _ => None,
            },
        }
    }
}

fn deployed(runtime: &Runtime) -> Vec<AgentDoc> {
    let packs = runtime.packs.pack_set();
    let mut docs: Vec<AgentDoc> = runtime
        .agent_set()
        .iter()
        .filter(|doc| !matches!(doc.source, AgentSource::Builtin))
        .filter(|doc| packs.shows(&Origin::Outside, &doc.name))
        .collect();
    docs.sort_by(|a, b| a.name.cmp(&b.name));
    docs
}

pub fn agents(runtime: &Runtime) -> Vec<AgentInfo> {
    deployed(runtime).iter().map(AgentInfo::of).collect()
}

pub fn agent(runtime: &Runtime, name: &str) -> Option<AgentInfo> {
    deployed(runtime)
        .iter()
        .find(|doc| doc.name == name)
        .map(AgentInfo::of)
}

pub async fn create(store: &dyn Store, identity: &Identity) -> Result<SessionMeta, StoreError> {
    store
        .create_session(NewSession::chat(
            CONVERSATION_TITLE,
            dive_core::agent::doc::CHAT_AGENT,
            identity,
        ))
        .await
}

#[derive(Debug, Clone)]
pub struct StartTurn {
    pub session: String,
    pub agent: String,
    pub message: String,
    pub run_id: String,
    pub identity: Identity,
    pub token: Option<RunToken>,
}

#[derive(Debug, thiserror::Error)]
pub enum TurnFailure {
    #[error("no conversation {0}")]
    NoConversation(String),
    #[error("conversation {0} belongs to another tenant")]
    OtherTenant(String),
    #[error("no model named '{0}'")]
    NoAgent(String),
    #[error("conversation {session} is busy: run {run} is still in progress")]
    Busy { run: String, session: String },
    #[error("run {run} already started")]
    Duplicate { run: String, session: String },
    #[error("this token's jti was already used")]
    JtiTaken,
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl From<StoreError> for TurnFailure {
    fn from(error: StoreError) -> Self {
        Self::Internal(anyhow::Error::new(error))
    }
}

fn taken(existing: RunMeta, tenant: &str) -> TurnFailure {
    if existing.tenant == tenant {
        TurnFailure::Duplicate {
            run: existing.id,
            session: existing.session,
        }
    } else {
        TurnFailure::JtiTaken
    }
}

pub async fn check_turn(
    runtime: &Arc<Runtime>,
    store: &Arc<dyn Store>,
    request: &StartTurn,
) -> Result<Arc<Runtime>, TurnFailure> {
    let session = store
        .get_session(&request.session)
        .await?
        .filter(|meta| meta.kind == SessionKind::Chat)
        .ok_or_else(|| TurnFailure::NoConversation(request.session.clone()))?;
    if session.tenant != request.identity.tenant {
        return Err(TurnFailure::OtherTenant(request.session.clone()));
    }
    let runtime = runtime
        .for_tenant(&request.identity.tenant, &request.identity.user)
        .await?;
    if agent(&runtime, &request.agent).is_none() {
        return Err(TurnFailure::NoAgent(request.agent.clone()));
    }
    if let Some(existing) = store.get_run(&request.run_id).await? {
        return Err(taken(existing, &request.identity.tenant));
    }
    if store.jti_used(&request.run_id).await? {
        return Err(TurnFailure::JtiTaken);
    }
    if let Some(run) = session.active_run {
        return Err(TurnFailure::Busy {
            run,
            session: session.id,
        });
    }
    Ok(runtime)
}

pub type TurnExecution = Pin<Box<dyn Future<Output = Result<(), TurnFailure>> + Send>>;

pub struct Turning {
    pub runtime: Arc<Runtime>,
    pub store: Arc<dyn Store>,
    pub request: StartTurn,
    pub control: RunControl,
    pub events: Arc<dyn EventSink>,
    pub tap: Option<EntryTap>,
    pub started: tokio::sync::oneshot::Sender<()>,
}

pub fn run_turn(turning: Turning) -> TurnExecution {
    Box::pin(async move {
        let Turning {
            runtime,
            store,
            request,
            control,
            events,
            tap,
            started,
        } = turning;
        let hooks = PipelineHooks {
            gate: None,
            interlocutor: None,
            cancel: Some(control.handle()),
        };
        let conversation = runtime.conversation(&store, events.clone(), hooks).await?;
        let mut session = ChatStart::resolve(
            &runtime,
            store.clone(),
            None,
            Some(Some(request.session.clone())),
        )
        .await?
        .with_origin(RunOrigin::plain(request.identity.clone()))
        .over(conversation, events, None, Some(control.handle()))
        .await?;
        session.set_active(&request.agent).await?;
        let turn = TurnAs {
            run_id: request.run_id.clone(),
            token: request.token,
            tap,
            started: Some(started),
            control: Some(control),
        };
        match session.send_as(&request.message, turn).await {
            Ok(_) => Ok(()),
            Err(error) => {
                if let Some(busy) = error.downcast_ref::<SessionBusy>() {
                    return Err(TurnFailure::Busy {
                        run: busy.run.clone(),
                        session: busy.session.clone(),
                    });
                }
                if error.downcast_ref::<JtiTaken>().is_some() {
                    return Err(TurnFailure::JtiTaken);
                }
                if error.downcast_ref::<RunTaken>().is_some() {
                    return Err(match store.get_run(&request.run_id).await? {
                        Some(existing) => taken(existing, &request.identity.tenant),
                        None => TurnFailure::JtiTaken,
                    });
                }
                Err(TurnFailure::Internal(error))
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packs::InstalledPacks;
    use crate::runtime::{Mode, RuntimeOptions, Workspace};

    fn runtime(root: &std::path::Path) -> Arc<Runtime> {
        let agents = root.join(".dive/agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(
            agents.join("helper.yaml"),
            "name: helper\ndescription: Answers questions.\nmodel: chat\ntools: []\nsystem_prompt: You help.\n",
        )
        .unwrap();
        let mut config = dive_config::Config::default();
        config.identity.deployment = Some("test".into());
        config.identity.environment = Some("test".into());
        let options = RuntimeOptions {
            storage_backend: Some("memory".to_string()),
            mode: Mode::Serve,
            ..Default::default()
        };
        Arc::new(
            Runtime::with_packs(config, InstalledPacks::default(), options)
                .unwrap()
                .on_workspace(&Workspace::new(root)),
        )
    }

    #[test]
    fn deployed_agents_are_the_projects_own_and_never_the_built_in_ones() {
        let root = tempfile::tempdir().unwrap();
        let runtime = runtime(root.path());
        let names: Vec<String> = agents(&runtime).into_iter().map(|a| a.name).collect();
        assert_eq!(names, vec!["helper".to_string()]);
        assert_eq!(
            agent(&runtime, "helper").unwrap().description,
            "Answers questions."
        );
        assert!(agent(&runtime, dive_core::agent::doc::CHAT_AGENT).is_none());
    }
}
