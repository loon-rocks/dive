use super::models::{
    blocked, edit, expand_key, key_state, merge_value, section, set_optional, KeyState, Layers,
    Origin,
};
use crate::runtime::Workspace;
use crate::secrets::Secrets;
use anyhow::Result;
use dive_config::secrets::SecretSource;
use dive_config::{FilesBackend, FilesConfig, StorageBackend};
use dive_core::files::BlobStore;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Instant;
use toml_edit::{value, Item, Table};

pub const ACCESS_KEY_NAME: &str = "DIVE_S3_ACCESS_KEY_ID";
pub const SECRET_KEY_NAME: &str = "DIVE_S3_SECRET_ACCESS_KEY";
pub const STORAGE_ENV: &str = "DIVE_STORAGE";
pub const POSTGRES_URL_NAME: &str = "DIVE_POSTGRES_URL";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeyEntry {
    pub value: Option<String>,
    pub names: Vec<String>,
    pub state: KeyState,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FilesEntry {
    pub backend: FilesBackend,
    pub endpoint: Option<String>,
    pub bucket: Option<String>,
    pub region: Option<String>,
    pub prefix: Option<String>,
    pub access_key_id: KeyEntry,
    pub secret_access_key: KeyEntry,
    pub origin: Origin,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StorageView {
    pub file: PathBuf,
    pub global_file: PathBuf,
    pub global_workspace: bool,
    pub blocked: Option<String>,
    pub state: StorageBackend,
    pub state_origin: Option<Origin>,
    pub env_override: Option<String>,
    pub url: Option<KeyEntry>,
    pub url_origin: Option<Origin>,
    pub max_connections: Option<u32>,
    pub max_connections_origin: Option<Origin>,
    pub data_dir: Option<String>,
    pub data_dir_origin: Option<Origin>,
    pub files: Option<FilesEntry>,
    pub problems: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilesEdit {
    pub backend: FilesBackend,
    pub endpoint: Option<String>,
    pub bucket: Option<String>,
    pub region: Option<String>,
    pub prefix: Option<String>,
    pub access_key_id: Option<String>,
    pub secret_access_key: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageEdit {
    pub state: Option<StorageBackend>,
    pub url: Option<String>,
    pub max_connections: Option<u32>,
    pub data_dir: Option<String>,
    pub files: Option<FilesEdit>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilesProbe {
    pub ok: bool,
    pub millis: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostgresProbe {
    pub ok: bool,
    pub millis: u64,
    pub schema: Option<i64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageUsage {
    pub sessions: u64,
    pub session_bytes: u64,
    pub files: u64,
    pub file_bytes: u64,
    pub cache_bytes: u64,
}

struct Merged {
    state: Option<(toml::Value, Origin)>,
    url: Option<(toml::Value, Origin)>,
    max_connections: Option<(toml::Value, Origin)>,
    data_dir: Option<(toml::Value, Origin)>,
    files: Option<(toml::Value, Origin)>,
    problems: Vec<String>,
}

fn read_layers(layers: &Layers) -> Merged {
    let mut merged = Merged {
        state: None,
        url: None,
        max_connections: None,
        data_dir: None,
        files: None,
        problems: Vec::new(),
    };
    for (path, origin) in layers.read_paths() {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let table: toml::Table = match text.parse() {
            Ok(table) => table,
            Err(error) => {
                merged
                    .problems
                    .push(format!("parsing {}: {error}", path.display()));
                continue;
            }
        };
        let storage = table.get("storage").and_then(toml::Value::as_table);
        if let Some(state) = storage.and_then(|storage| storage.get("backend")) {
            merged.state = Some((state.clone(), origin));
        }
        if let Some(url) = storage.and_then(|storage| storage.get("url")) {
            merged.url = Some((url.clone(), origin));
        }
        if let Some(max) = storage.and_then(|storage| storage.get("max_connections")) {
            merged.max_connections = Some((max.clone(), origin));
        }
        if let Some(dir) = table
            .get("settings")
            .and_then(toml::Value::as_table)
            .and_then(|settings| settings.get("data_dir"))
        {
            merged.data_dir = Some((dir.clone(), origin));
        }
        if let Some(files) = storage.and_then(|storage| storage.get("files")) {
            match &mut merged.files {
                Some((existing, existing_origin)) => {
                    merge_value(existing, files.clone());
                    *existing_origin = origin;
                }
                None => merged.files = Some((files.clone(), origin)),
            }
        }
    }
    merged
}

fn key_entry(raw: Option<String>, resolver: &dyn SecretSource) -> KeyEntry {
    let (names, state) = key_state(raw.as_deref(), resolver);
    KeyEntry {
        value: raw,
        names,
        state,
    }
}

pub fn view(workspace: &Workspace, secrets: &Secrets) -> StorageView {
    let resolver = crate::secrets::resolver_for(workspace, secrets);
    let mut view = view_layers(&Layers::of(workspace), &resolver);
    view.env_override = std::env::var(STORAGE_ENV)
        .ok()
        .filter(|value| !value.is_empty());
    view
}

pub fn view_layers(layers: &Layers, resolver: &dyn SecretSource) -> StorageView {
    let merged = read_layers(layers);
    let mut problems = merged.problems;
    let (state, state_origin) = match merged.state {
        Some((raw, origin)) => match raw.try_into::<StorageBackend>() {
            Ok(state) => (state, Some(origin)),
            Err(error) => {
                problems.push(format!("[storage].backend: {error}"));
                (StorageBackend::default(), Some(origin))
            }
        },
        None => (StorageBackend::default(), None),
    };
    let (url, url_origin) = match merged.url {
        Some((toml::Value::String(url), origin)) => {
            (Some(key_entry(Some(url), resolver)), Some(origin))
        }
        Some((_, origin)) => {
            problems.push("[storage].url must be a string".to_string());
            (None, Some(origin))
        }
        None => (None, None),
    };
    let (max_connections, max_connections_origin) = match merged.max_connections {
        Some((toml::Value::Integer(max), origin)) if max >= 1 => {
            (u32::try_from(max).ok(), Some(origin))
        }
        Some((_, origin)) => {
            problems
                .push("[storage].max_connections must be a whole number of at least 1".to_string());
            (None, Some(origin))
        }
        None => (None, None),
    };
    let (data_dir, data_dir_origin) = match merged.data_dir {
        Some((toml::Value::String(dir), origin)) => (Some(dir), Some(origin)),
        Some((_, origin)) => {
            problems.push("[settings].data_dir must be a string".to_string());
            (None, Some(origin))
        }
        None => (None, None),
    };
    let files = merged
        .files
        .and_then(|(raw, origin)| match raw.try_into::<FilesConfig>() {
            Ok(files) => Some(FilesEntry {
                backend: files.backend,
                endpoint: files.endpoint,
                bucket: files.bucket,
                region: files.region,
                prefix: files.prefix,
                access_key_id: key_entry(files.access_key_id, resolver),
                secret_access_key: key_entry(files.secret_access_key, resolver),
                origin,
            }),
            Err(error) => {
                problems.push(format!("[storage.files]: {error}"));
                None
            }
        });
    StorageView {
        file: layers.file.clone(),
        global_file: layers.global.clone(),
        global_workspace: layers.global_workspace,
        blocked: blocked(&layers.file),
        state,
        state_origin,
        env_override: None,
        url,
        url_origin,
        max_connections,
        max_connections_origin,
        data_dir,
        data_dir_origin,
        files,
        problems,
    }
}

fn backend_name<T: Serialize>(backend: T) -> String {
    serde_json::to_value(backend)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn prune(doc: &mut toml_edit::DocumentMut, name: &str) {
    if doc
        .get(name)
        .and_then(Item::as_table)
        .is_some_and(Table::is_empty)
    {
        doc.remove(name);
    }
}

pub fn save(workspace: &Workspace, change: &StorageEdit) -> Result<()> {
    save_in(&Layers::of(workspace), change)
}

pub fn save_in(layers: &Layers, change: &StorageEdit) -> Result<()> {
    edit(layers, |doc| {
        let storage = section(doc, "storage")?;
        match change.state {
            Some(state) => {
                storage.insert("backend", value(backend_name(state)));
            }
            None => {
                storage.remove("backend");
            }
        }
        set_optional(storage, "url", change.url.as_deref());
        match change.max_connections {
            Some(max) => {
                storage.insert("max_connections", value(i64::from(max.max(1))));
            }
            None => {
                storage.remove("max_connections");
            }
        }
        match &change.files {
            Some(files) => {
                let backend = files.backend;
                let mut entry = match storage.remove("files") {
                    Some(Item::Table(table)) => table,
                    Some(Item::Value(toml_edit::Value::InlineTable(inline))) => inline.into_table(),
                    _ => Table::new(),
                };
                entry.insert("backend", value(backend_name(backend)));
                let s3 = backend == FilesBackend::S3;
                fn field(text: &Option<String>, s3: bool) -> Option<&str> {
                    text.as_deref().filter(|_| s3)
                }
                set_optional(&mut entry, "endpoint", field(&files.endpoint, s3));
                set_optional(&mut entry, "bucket", field(&files.bucket, s3));
                set_optional(&mut entry, "region", field(&files.region, s3));
                set_optional(&mut entry, "prefix", field(&files.prefix, s3));
                set_optional(&mut entry, "access_key_id", field(&files.access_key_id, s3));
                set_optional(
                    &mut entry,
                    "secret_access_key",
                    field(&files.secret_access_key, s3),
                );
                storage.insert("files", Item::Table(entry));
            }
            None => {
                storage.remove("files");
            }
        }
        prune(doc, "storage");
        let settings = section(doc, "settings")?;
        set_optional(settings, "data_dir", change.data_dir.as_deref());
        prune(doc, "settings");
        Ok(())
    })
}

pub async fn probe(workspace: &Workspace, secrets: &Secrets, files: &FilesEdit) -> FilesProbe {
    let resolver = crate::secrets::resolver_for(workspace, secrets);
    probe_with(files, &resolver).await
}

pub async fn probe_with(files: &FilesEdit, resolver: &dyn SecretSource) -> FilesProbe {
    let started = Instant::now();
    let finish = |error: Option<String>| FilesProbe {
        ok: error.is_none(),
        millis: started.elapsed().as_millis() as u64,
        error,
    };
    if files.backend != FilesBackend::S3 {
        return finish(None);
    }
    let expand = |text: &Option<String>| expand_key(text.as_deref(), resolver);
    let config = match (|| -> Result<FilesConfig, String> {
        Ok(FilesConfig {
            backend: FilesBackend::S3,
            endpoint: expand(&files.endpoint)?,
            bucket: expand(&files.bucket)?,
            region: expand(&files.region)?,
            prefix: expand(&files.prefix)?,
            access_key_id: expand(&files.access_key_id)?,
            secret_access_key: expand(&files.secret_access_key)?,
            missing_env: Vec::new(),
        })
    })() {
        Ok(config) => config,
        Err(error) => return finish(Some(error)),
    };
    let scratch = match tempfile::tempdir() {
        Ok(scratch) => scratch,
        Err(error) => return finish(Some(format!("creating a scratch folder: {error}"))),
    };
    let store = match dive_store::ObjectFiles::from_config(&config, scratch.path()) {
        Ok(store) => store,
        Err(error) => return finish(Some(error.0)),
    };
    let payload = format!("dive storage probe {}", uuid::Uuid::new_v4()).into_bytes();
    let result = async {
        let stored = store.put(payload.clone(), "text/plain").await?;
        let read = store.get(&stored.blob).await;
        store.delete(&stored.blob).await?;
        if read? != payload {
            return Err(dive_core::files::FileError(
                "the bucket returned different bytes than were written".to_string(),
            ));
        }
        Ok(())
    }
    .await;
    finish(result.err().map(|error| error.0))
}

pub async fn probe_postgres(workspace: &Workspace, secrets: &Secrets, url: &str) -> PostgresProbe {
    let resolver = crate::secrets::resolver_for(workspace, secrets);
    probe_postgres_with(url, &resolver).await
}

pub async fn probe_postgres_with(url: &str, resolver: &dyn SecretSource) -> PostgresProbe {
    let started = Instant::now();
    let checked = tokio::time::timeout(PROBE_TIMEOUT, check_postgres(url, resolver)).await;
    let (schema, error) = checked.unwrap_or_else(|_| {
        (
            None,
            Some(format!(
                "no answer from the database in {} seconds",
                PROBE_TIMEOUT.as_secs()
            )),
        )
    });
    PostgresProbe {
        ok: error.is_none(),
        millis: started.elapsed().as_millis() as u64,
        schema,
        error,
    }
}

const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

async fn check_postgres(url: &str, resolver: &dyn SecretSource) -> (Option<i64>, Option<String>) {
    let url = match expand_key(Some(url), resolver) {
        Ok(Some(url)) => url,
        Ok(None) => return (None, Some("[storage].url is empty".to_string())),
        Err(error) => return (None, Some(error)),
    };
    let settings = dive_store::PgSettings {
        max_connections: 1,
        ..dive_store::PgSettings::new(&url)
    };
    if let Err(error) = settings.ping().await {
        return (None, Some(error.0));
    }
    let store = match dive_store::PgStore::open(&settings) {
        Ok(store) => store,
        Err(error) => return (None, Some(error.0)),
    };
    let schema = match store.schema().await {
        Ok(schema) => schema,
        Err(error) => return (None, Some(error.0)),
    };
    let wanted = dive_store::POSTGRES_SCHEMA;
    let refused = match schema {
        None => Some(
            "no Dive schema yet; run `dive store migrate`, or start `dive serve` against it"
                .to_string(),
        ),
        Some(found) if found < wanted => Some(format!(
            "schema {found}; this build of Dive needs schema {wanted}; run `dive store migrate`"
        )),
        Some(found) if found > wanted => Some(format!(
            "schema {found}; this build of Dive reads schema {wanted}"
        )),
        Some(_) => None,
    };
    if refused.is_some() {
        return (schema, refused);
    }
    match store.missing_grants().await {
        Ok(missing) if missing.grants.is_empty() => (schema, None),
        Ok(missing) => (schema, Some(lacking(&missing))),
        Err(error) => (schema, Some(error.0)),
    }
}

fn lacking(missing: &dive_store::Missing) -> String {
    let actions: Vec<String> = missing
        .grants
        .iter()
        .map(|(table, privilege)| match *privilege {
            "SELECT" => format!("read {table}"),
            "INSERT" => format!("insert into {table}"),
            "DELETE" => format!("delete from {table}"),
            other => format!("{} {table}", other.to_lowercase()),
        })
        .collect();
    format!("{} can't {}", missing.role, join_or(&actions))
}

fn join_or(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} or {last}", rest.join(", ")),
    }
}

fn walk(dir: &Path) -> (u64, u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (0, 0);
    };
    entries
        .flatten()
        .fold((0, 0), |(count, bytes), entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => {
                let (inner_count, inner_bytes) = walk(&entry.path());
                (count + inner_count, bytes + inner_bytes)
            }
            Ok(kind) if kind.is_file() => (
                count + 1,
                bytes + entry.metadata().map(|meta| meta.len()).unwrap_or(0),
            ),
            _ => (count, bytes),
        })
}

pub fn usage(data_dir: &Path) -> StorageUsage {
    let sessions_dir = data_dir.join("sessions");
    let sessions = std::fs::read_dir(&sessions_dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                .count() as u64
        })
        .unwrap_or(0);
    let (_, session_bytes) = walk(&sessions_dir);
    let (_, run_bytes) = walk(&data_dir.join("runs"));
    let (files, file_bytes) = walk(&dive_store::files_dir(data_dir));
    let (_, cache_bytes) = walk(&dive_store::cache_dir(data_dir));
    StorageUsage {
        sessions,
        session_bytes: session_bytes + run_bytes,
        files,
        file_bytes,
        cache_bytes,
    }
}

#[cfg(test)]
mod tests;
