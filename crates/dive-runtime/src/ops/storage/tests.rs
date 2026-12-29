use super::*;
use dive_config::CONFIG_FORMAT;
use dive_core::secrets::MemorySecrets;

const GLOBAL: &str = r#"version = 5

[settings]
data_dir = "~/dive-data"

[storage]
backend = "memory"

[storage.files]
backend = "s3"
bucket = "dive-files"
region = "us-east-1"
access_key_id = "${DIVE_S3_ACCESS_KEY_ID}"
secret_access_key = "${DIVE_S3_SECRET_ACCESS_KEY}"
"#;

const PROJECT: &str = r#"version = 5

# keep this comment
[storage.files]
prefix = "acme"
"#;

fn layers(global: &str, project: Option<&str>) -> (tempfile::TempDir, Layers) {
    let dir = tempfile::tempdir().unwrap();
    let global_path = dir.path().join("global").join("config.toml");
    std::fs::create_dir_all(global_path.parent().unwrap()).unwrap();
    std::fs::write(&global_path, global).unwrap();
    let file = dir.path().join("site").join(".dive").join("config.toml");
    if let Some(project) = project {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, project).unwrap();
    }
    let layers = Layers {
        load_paths: vec![global_path.clone(), file.clone()],
        global: global_path,
        file,
        global_workspace: false,
        isolated: false,
    };
    (dir, layers)
}

fn resolver() -> MemorySecrets {
    MemorySecrets::store().with(ACCESS_KEY_NAME, "AKIA-value")
}

fn text(layers: &Layers) -> String {
    std::fs::read_to_string(&layers.file).unwrap()
}

fn s3_edit() -> FilesEdit {
    FilesEdit {
        backend: FilesBackend::S3,
        endpoint: Some("https://s3.example.test".into()),
        bucket: Some("bucket".into()),
        region: Some("garage".into()),
        prefix: Some("site".into()),
        access_key_id: Some(format!("${{{ACCESS_KEY_NAME}}}")),
        secret_access_key: Some(format!("${{{SECRET_KEY_NAME}}}")),
    }
}

#[test]
fn nothing_configured_shows_the_defaults() {
    let (_dir, layers) = layers("version = 5\n", None);
    let view = view_layers(&layers, &resolver());
    assert_eq!(view.state, StorageBackend::File);
    assert_eq!(view.state_origin, None);
    assert_eq!(view.data_dir, None);
    assert_eq!(view.data_dir_origin, None);
    assert_eq!(view.files, None);
    assert_eq!(view.blocked, None);
    assert!(view.problems.is_empty(), "{:?}", view.problems);
}

#[test]
fn the_project_layer_merges_over_global_and_records_where_each_part_comes_from() {
    let (_dir, layers) = layers(GLOBAL, Some(PROJECT));
    let view = view_layers(&layers, &resolver());
    assert_eq!(view.state, StorageBackend::Memory);
    assert_eq!(view.state_origin, Some(Origin::Global));
    assert_eq!(view.data_dir.as_deref(), Some("~/dive-data"));
    assert_eq!(view.data_dir_origin, Some(Origin::Global));
    let files = view.files.unwrap();
    assert_eq!(files.backend, FilesBackend::S3);
    assert_eq!(files.bucket.as_deref(), Some("dive-files"));
    assert_eq!(files.prefix.as_deref(), Some("acme"));
    assert_eq!(files.origin, Origin::Workspace);
}

#[test]
fn key_fields_report_whether_their_secrets_are_set() {
    let (_dir, layers) = layers(GLOBAL, None);
    let files = view_layers(&layers, &resolver()).files.unwrap();
    assert_eq!(files.access_key_id.state, KeyState::Set);
    assert_eq!(files.access_key_id.names, vec![ACCESS_KEY_NAME.to_string()]);
    assert_eq!(files.secret_access_key.state, KeyState::Missing);
    let plain = GLOBAL.replace("${DIVE_S3_ACCESS_KEY_ID}", "AKIA-in-file");
    let (_dir, layers) = self::layers(&plain, None);
    let files = view_layers(&layers, &resolver()).files.unwrap();
    assert_eq!(files.access_key_id.state, KeyState::InFile);
    assert!(files.access_key_id.names.is_empty());
}

#[test]
fn saving_writes_the_project_layer_and_keeps_its_comments() {
    let (_dir, layers) = layers(GLOBAL, Some(PROJECT));
    save_in(
        &layers,
        &StorageEdit {
            state: Some(StorageBackend::File),
            url: None,
            max_connections: None,
            data_dir: Some("~/elsewhere".into()),
            files: Some(s3_edit()),
        },
    )
    .unwrap();
    let written = text(&layers);
    assert!(written.contains("# keep this comment"), "{written}");
    assert!(written.contains("backend = \"file\""), "{written}");
    let view = view_layers(&layers, &resolver());
    assert_eq!(view.state, StorageBackend::File);
    assert_eq!(view.state_origin, Some(Origin::Workspace));
    assert_eq!(view.data_dir.as_deref(), Some("~/elsewhere"));
    let files = view.files.unwrap();
    assert_eq!(files.endpoint.as_deref(), Some("https://s3.example.test"));
    assert_eq!(files.prefix.as_deref(), Some("site"));
    assert_eq!(
        files.secret_access_key.value.as_deref(),
        Some("${DIVE_S3_SECRET_ACCESS_KEY}")
    );
}

#[test]
fn a_local_backend_drops_the_s3_fields() {
    let (_dir, layers) = layers("version = 5\n", Some(GLOBAL));
    let mut files = s3_edit();
    files.backend = FilesBackend::File;
    save_in(
        &layers,
        &StorageEdit {
            files: Some(files),
            ..StorageEdit::default()
        },
    )
    .unwrap();
    let written = text(&layers);
    assert!(!written.contains("bucket"), "{written}");
    assert!(!written.contains("access_key_id"), "{written}");
    let files = view_layers(&layers, &resolver()).files.unwrap();
    assert_eq!(files.backend, FilesBackend::File);
}

#[test]
fn clearing_every_choice_removes_the_sections_from_the_file() {
    let (_dir, layers) = layers("version = 5\n", Some(GLOBAL));
    save_in(&layers, &StorageEdit::default()).unwrap();
    let written = text(&layers);
    assert!(!written.contains("[storage"), "{written}");
    assert!(!written.contains("[settings"), "{written}");
    let view = view_layers(&layers, &resolver());
    assert_eq!(view.state_origin, None);
    assert_eq!(view.files, None);
}

#[test]
fn saving_creates_a_missing_project_file() {
    let (_dir, layers) = layers("version = 5\n", None);
    save_in(
        &layers,
        &StorageEdit {
            state: Some(StorageBackend::Memory),
            ..StorageEdit::default()
        },
    )
    .unwrap();
    assert!(
        text(&layers).starts_with(&format!("version = {}", dive_config::CONFIG_FORMAT)),
        "{}",
        text(&layers)
    );
    assert_eq!(
        view_layers(&layers, &resolver()).state,
        StorageBackend::Memory
    );
}

#[test]
fn a_newer_file_is_shown_but_never_edited() {
    let newer = format!("version = {}\n", CONFIG_FORMAT + 1);
    let (_dir, layers) = layers(GLOBAL, Some(&newer));
    assert!(view_layers(&layers, &resolver()).blocked.is_some());
    assert!(save_in(&layers, &StorageEdit::default()).is_err());
    assert_eq!(text(&layers), newer);
}

#[test]
fn usage_counts_sessions_and_their_runs_files_and_cache() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(usage(dir.path()), StorageUsage::default());
    for (path, bytes) in [
        ("sessions/a/session.json", 10),
        ("sessions/a/entries.jsonl", 30),
        ("sessions/b/session.json", 5),
        ("runs/r1.json", 4),
        ("threads/old/meta.json", 1000),
        ("files/one.png", 100),
        ("files/two.png", 50),
        ("cache/files/three.png", 7),
    ] {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![0u8; bytes]).unwrap();
    }
    assert_eq!(
        usage(dir.path()),
        StorageUsage {
            sessions: 2,
            session_bytes: 49,
            files: 2,
            file_bytes: 150,
            cache_bytes: 7,
        }
    );
}

#[tokio::test]
async fn local_backends_need_no_probe() {
    for backend in [FilesBackend::File, FilesBackend::Memory] {
        let probe = probe_with(
            &FilesEdit {
                backend,
                ..s3_edit()
            },
            &resolver(),
        )
        .await;
        assert!(probe.ok, "{probe:?}");
    }
}

#[tokio::test]
async fn a_probe_names_an_unset_secret() {
    let probe = probe_with(&s3_edit(), &resolver()).await;
    assert!(!probe.ok);
    assert!(
        probe.error.as_deref().unwrap().contains(SECRET_KEY_NAME),
        "{probe:?}"
    );
}

#[tokio::test]
async fn a_probe_writes_reads_and_deletes_in_a_real_bucket() {
    let var = |name: &str| std::env::var(format!("DIVE_TEST_S3_{name}")).ok();
    let (Some(bucket), Some(key), Some(secret)) = (var("BUCKET"), var("KEY_ID"), var("SECRET"))
    else {
        eprintln!("DIVE_TEST_S3_* unset; skipping the S3 probe");
        return;
    };
    let secrets = MemorySecrets::store()
        .with(ACCESS_KEY_NAME, &key)
        .with(SECRET_KEY_NAME, &secret);
    let edit = FilesEdit {
        endpoint: var("ENDPOINT"),
        bucket: Some(bucket),
        region: var("REGION"),
        prefix: Some(format!("ci/{}", uuid::Uuid::new_v4().simple())),
        ..s3_edit()
    };
    let probe = probe_with(&edit, &secrets).await;
    assert!(probe.ok, "{probe:?}");
}

#[test]
fn the_postgres_url_shows_its_secret_and_where_it_was_set() {
    let global =
        "version = 5\n\n[storage]\nbackend = \"postgres\"\nurl = \"${DIVE_POSTGRES_URL}\"\n";
    let (_dir, layers) = layers(global, None);
    let view = view_layers(&layers, &resolver());
    assert_eq!(view.state, StorageBackend::Postgres);
    assert_eq!(view.url_origin, Some(Origin::Global));
    let url = view.url.unwrap();
    assert_eq!(url.names, vec![POSTGRES_URL_NAME.to_string()]);
    assert_eq!(url.state, KeyState::Missing);
    let set = MemorySecrets::store().with(POSTGRES_URL_NAME, "postgres://x");
    let view = view_layers(&layers, &set);
    assert_eq!(view.url.unwrap().state, KeyState::Set);
    let exported = MemorySecrets::env().with(POSTGRES_URL_NAME, "postgres://x");
    let view = view_layers(&layers, &exported);
    assert_eq!(view.url.unwrap().state, KeyState::InEnv);
}

#[test]
fn the_pool_size_shows_where_it_was_set_and_saves_and_clears() {
    let global = "version = 5\n\n[storage]\nbackend = \"postgres\"\nmax_connections = 4\n";
    let (_dir, layers) = layers(global, None);
    let view = view_layers(&layers, &resolver());
    assert_eq!(view.max_connections, Some(4));
    assert_eq!(view.max_connections_origin, Some(Origin::Global));
    save_in(
        &layers,
        &StorageEdit {
            state: Some(StorageBackend::Postgres),
            max_connections: Some(2),
            ..StorageEdit::default()
        },
    )
    .unwrap();
    let view = view_layers(&layers, &resolver());
    assert_eq!(view.max_connections, Some(2));
    assert_eq!(view.max_connections_origin, Some(Origin::Workspace));
    save_in(
        &layers,
        &StorageEdit {
            state: Some(StorageBackend::Postgres),
            ..StorageEdit::default()
        },
    )
    .unwrap();
    assert!(
        !text(&layers).contains("max_connections"),
        "{}",
        text(&layers)
    );
}

#[test]
fn a_pool_size_below_one_is_a_problem() {
    let global = "version = 5\n\n[storage]\nmax_connections = 0\n";
    let (_dir, layers) = layers(global, None);
    let view = view_layers(&layers, &resolver());
    assert_eq!(view.max_connections, None);
    assert!(
        view.problems
            .iter()
            .any(|problem| problem.contains("max_connections")),
        "{:?}",
        view.problems
    );
}

#[test]
fn saving_writes_the_postgres_url_and_a_cleared_url_is_removed() {
    let (_dir, layers) = layers("version = 5\n", None);
    let reference = format!("${{{POSTGRES_URL_NAME}}}");
    save_in(
        &layers,
        &StorageEdit {
            state: Some(StorageBackend::Postgres),
            url: Some(reference.clone()),
            ..StorageEdit::default()
        },
    )
    .unwrap();
    let written = text(&layers);
    assert!(written.contains("backend = \"postgres\""), "{written}");
    assert!(
        written.contains(&format!("url = \"{reference}\"")),
        "{written}"
    );
    save_in(
        &layers,
        &StorageEdit {
            state: Some(StorageBackend::File),
            ..StorageEdit::default()
        },
    )
    .unwrap();
    assert!(!text(&layers).contains("url"), "{}", text(&layers));
}

#[tokio::test]
async fn a_postgres_probe_names_an_unset_url_secret() {
    let probe = probe_postgres_with("${DIVE_POSTGRES_URL}", &MemorySecrets::store()).await;
    assert!(!probe.ok);
    assert!(
        probe.error.as_deref().unwrap().contains(POSTGRES_URL_NAME),
        "{probe:?}"
    );
}

#[tokio::test]
async fn a_postgres_probe_reports_a_refused_connection() {
    let probe =
        probe_postgres_with("postgres://dive@127.0.0.1:1/dive", &MemorySecrets::store()).await;
    assert!(!probe.ok);
    assert_eq!(probe.schema, None);
    let error = probe.error.unwrap();
    assert!(!error.contains("no answer"), "{error}");
    assert!(probe.millis < 5_000, "{}", probe.millis);
}

#[test]
fn missing_grants_read_as_what_the_role_cannot_do() {
    let missing = dive_store::Missing {
        role: "dive_desktop".into(),
        grants: vec![("entries", "INSERT")],
    };
    assert_eq!(lacking(&missing), "dive_desktop can't insert into entries");
    let missing = dive_store::Missing {
        role: "dive_desktop".into(),
        grants: vec![
            ("sessions", "DELETE"),
            ("runs", "UPDATE"),
            ("entries", "SELECT"),
            ("spans_ord_seq", "USAGE"),
        ],
    };
    assert_eq!(
        lacking(&missing),
        "dive_desktop can't delete from sessions, update runs, read entries or use spans_ord_seq"
    );
}

async fn probe_schema(migrate: bool, newer: Option<i64>) -> Option<PostgresProbe> {
    let Ok(url) = std::env::var("DIVE_TEST_POSTGRES_URL") else {
        return None;
    };
    let schema = format!("t_{}", uuid::Uuid::new_v4().simple());
    let admin = sqlx::PgPool::connect(&url).await.unwrap();
    sqlx::query(&format!("create schema {schema}"))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
    if migrate {
        let store = dive_store::PgStore::open(&dive_store::PgSettings {
            schema: Some(schema.clone()),
            ..dive_store::PgSettings::new(&url)
        })
        .unwrap();
        store.migrate().await.unwrap();
    }
    if let Some(version) = newer {
        let admin = sqlx::PgPool::connect(&url).await.unwrap();
        sqlx::query(&format!("insert into {schema}._sqlx_migrations (version, description, success, checksum, execution_time) values ($1, 'future', true, '\\x00', 0)"))
            .bind(version)
            .execute(&admin)
            .await
            .unwrap();
        admin.close().await;
    }
    let separator = if url.contains('?') { '&' } else { '?' };
    let scoped = format!("{url}{separator}options=-c%20search_path%3D{schema}");
    Some(probe_postgres_with(&scoped, &MemorySecrets::store()).await)
}

#[tokio::test]
async fn a_postgres_probe_passes_a_migrated_database_and_names_its_schema() {
    let Some(probe) = probe_schema(true, None).await else {
        return;
    };
    assert!(probe.ok, "{probe:?}");
    assert_eq!(probe.schema, Some(dive_store::POSTGRES_SCHEMA));
}

#[tokio::test]
async fn a_postgres_probe_passes_a_database_a_newer_dive_migrated() {
    let Some(probe) = probe_schema(true, Some(99)).await else {
        return;
    };
    assert!(probe.ok, "{probe:?}");
    assert_eq!(probe.schema, Some(99));
}

#[tokio::test]
async fn a_postgres_probe_refuses_a_database_with_no_dive_schema() {
    let Some(probe) = probe_schema(false, None).await else {
        return;
    };
    assert!(!probe.ok);
    assert_eq!(probe.schema, None);
    assert!(
        probe
            .error
            .as_deref()
            .unwrap()
            .contains("dive store migrate"),
        "{probe:?}"
    );
}
