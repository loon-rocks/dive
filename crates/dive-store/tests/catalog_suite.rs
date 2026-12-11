#[path = "common/pg.rs"]
mod pg;

use dive_core::catalog::{can_see, Catalog, CatalogError, Kind, Principal};
use dive_store::{MemoryCatalog, PgCatalog, PgStore};
use std::sync::Arc;

async fn postgres() -> Option<Arc<dyn Catalog>> {
    let settings = pg::fresh_schema().await?;
    let store = PgStore::open(&settings).unwrap();
    store.migrate().await.unwrap();
    Some(Arc::new(PgCatalog::new(Arc::new(store))))
}

async fn backends() -> Vec<(&'static str, Arc<dyn Catalog>)> {
    let mut backends: Vec<(&'static str, Arc<dyn Catalog>)> =
        vec![("memory", Arc::new(MemoryCatalog::new()))];
    if let Some(catalog) = postgres().await {
        backends.push(("postgres", catalog));
    }
    backends
}

fn names(live: &dive_core::catalog::Live) -> Vec<(Kind, String, u64)> {
    live.definitions
        .iter()
        .map(|def| (def.kind, def.name.clone(), def.version))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn saves_make_versions_and_rollback_and_remove_move_the_pointer() {
    for (backend, catalog) in backends().await {
        let first = catalog
            .save("acme", Kind::Tool, "lookup", "v: 1", "ada")
            .await
            .unwrap();
        assert_eq!((first.version, first.revision), (1, 1), "{backend}");
        let second = catalog
            .save("acme", Kind::Tool, "lookup", "v: 2", "bob")
            .await
            .unwrap();
        assert_eq!((second.version, second.revision), (2, 2), "{backend}");
        catalog
            .save("acme", Kind::Plan, "triage", "plan", "ada")
            .await
            .unwrap();

        let live = catalog.live("acme").await.unwrap();
        assert_eq!(live.revision, 3, "{backend}");
        assert_eq!(
            names(&live),
            [
                (Kind::Plan, "triage".to_string(), 1),
                (Kind::Tool, "lookup".to_string(), 2)
            ],
            "{backend}"
        );
        let current = catalog
            .get("acme", Kind::Tool, "lookup", None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (current.source.as_str(), current.author.as_str()),
            ("v: 2", "bob")
        );

        let versions = catalog
            .versions("acme", Kind::Tool, "lookup")
            .await
            .unwrap();
        assert_eq!(
            versions.iter().map(|v| v.version).collect::<Vec<_>>(),
            [1, 2],
            "{backend}"
        );

        assert_eq!(
            catalog
                .set_live("acme", Kind::Tool, "lookup", 1, "ada")
                .await
                .unwrap(),
            4,
            "{backend}"
        );
        let rolled = catalog
            .get("acme", Kind::Tool, "lookup", None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rolled.version, 1, "{backend}");
        assert!(matches!(
            catalog
                .set_live("acme", Kind::Tool, "lookup", 9, "ada")
                .await,
            Err(CatalogError::NotFound(_))
        ));

        assert_eq!(
            catalog
                .remove("acme", Kind::Plan, "triage", "ada")
                .await
                .unwrap(),
            Some(5),
            "{backend}"
        );
        assert_eq!(
            catalog
                .remove("acme", Kind::Plan, "triage", "ada")
                .await
                .unwrap(),
            None,
            "{backend}"
        );
        assert!(catalog
            .get("acme", Kind::Plan, "triage", None)
            .await
            .unwrap()
            .is_none());
        assert!(catalog
            .get("acme", Kind::Plan, "triage", Some(1))
            .await
            .unwrap()
            .is_some());

        let at_three = catalog.at("acme", 3).await.unwrap();
        assert_eq!(at_three.revision, 3, "{backend}");
        assert_eq!(
            names(&at_three),
            [
                (Kind::Plan, "triage".to_string(), 1),
                (Kind::Tool, "lookup".to_string(), 2)
            ],
            "{backend}"
        );
        let now = catalog.at("acme", 99).await.unwrap();
        assert_eq!(now.revision, 5, "{backend}");
        assert_eq!(
            names(&now),
            [(Kind::Tool, "lookup".to_string(), 1)],
            "{backend}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tenants_never_see_each_other() {
    for (backend, catalog) in backends().await {
        catalog
            .save("acme", Kind::Agent, "helper", "a", "ada")
            .await
            .unwrap();
        let other = catalog.live("globex").await.unwrap();
        assert_eq!(
            (other.revision, other.definitions.len()),
            (0, 0),
            "{backend}"
        );
        assert!(catalog
            .get("globex", Kind::Agent, "helper", None)
            .await
            .unwrap()
            .is_none());
        let saved = catalog
            .get("acme", Kind::Agent, "helper", None)
            .await
            .unwrap()
            .unwrap();
        let ada = Principal {
            tenant: "acme".into(),
            sub: "ada".into(),
        };
        let bob = Principal {
            tenant: "globex".into(),
            sub: "bob".into(),
        };
        assert!(can_see(&ada, &saved), "{backend}");
        assert!(!can_see(&bob, &saved), "{backend}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_saves_of_one_name_get_distinct_versions() {
    for (backend, catalog) in backends().await {
        let saves = (0..8).map(|n| {
            let catalog = catalog.clone();
            tokio::spawn(async move {
                catalog
                    .save("acme", Kind::Tool, "busy", &format!("v{n}"), "ada")
                    .await
                    .unwrap()
            })
        });
        let mut saved: Vec<_> = futures::future::join_all(saves)
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        saved.sort_by_key(|s| s.version);
        assert_eq!(
            saved.iter().map(|s| s.version).collect::<Vec<_>>(),
            (1..=8).collect::<Vec<_>>(),
            "{backend}"
        );
        let mut revisions: Vec<_> = saved.iter().map(|s| s.revision).collect();
        revisions.sort();
        revisions.dedup();
        assert_eq!(revisions.len(), 8, "{backend}");
    }
}
