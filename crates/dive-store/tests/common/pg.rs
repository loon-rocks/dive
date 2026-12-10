use dive_store::PgSettings;

pub async fn fresh_schema() -> Option<PgSettings> {
    let Ok(url) = std::env::var("DIVE_TEST_POSTGRES_URL") else {
        assert!(
            std::env::var_os("CI").is_none(),
            "DIVE_TEST_POSTGRES_URL must be set in CI"
        );
        return None;
    };
    let schema = format!("t_{}", uuid::Uuid::new_v4().simple());
    let admin = sqlx::PgPool::connect(&url).await.unwrap();
    sqlx::query(&format!("create schema {schema}"))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
    Some(PgSettings {
        schema: Some(schema),
        ..PgSettings::new(&url)
    })
}
