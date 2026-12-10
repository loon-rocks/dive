use crate::cli::StoreCommand;
use crate::commands::outcome::{report, Outcome};
use anyhow::Result;
use dive_config::StorageBackend;
use dive_runtime::runtime;
use serde_json::json;

pub async fn run(command: StoreCommand) -> Result<()> {
    match command {
        StoreCommand::Migrate { json } => report(migrate().await?, json),
    }
}

async fn migrate() -> Result<Outcome> {
    let config = crate::host::load_config()?.config;
    let options = crate::host::options();
    let backend = runtime::storage_backend(&config, &options)?;
    if backend != StorageBackend::Postgres {
        return Ok(Outcome::rejected(json!({
            "error": "only a postgres store has a schema to migrate; set [storage].backend = \"postgres\" or DIVE_STORAGE=postgres",
        })));
    }
    runtime::migrate_store(&config, &options).await?;
    Ok(Outcome::raw(
        format!(
            "the postgres store is at schema {}\n",
            dive_store::POSTGRES_SCHEMA
        ),
        json!({ "schema": dive_store::POSTGRES_SCHEMA }),
    ))
}
