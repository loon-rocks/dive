use crate::postgres::PgStore;
use dive_core::catalog::{Catalog, CatalogError, Kind, Live, Saved, Version, Visibility};
use sqlx::postgres::PgRow;
use sqlx::{Postgres, Row, Transaction};
use std::sync::Arc;

type Tx = Transaction<'static, Postgres>;

pub struct PgCatalog {
    store: Arc<PgStore>,
}

fn failed(error: impl std::fmt::Display) -> CatalogError {
    CatalogError::Store(error.to_string())
}

fn db(error: sqlx::Error) -> CatalogError {
    CatalogError::Store(format!("postgres: {error}"))
}

const VERSION_COLUMNS: &str =
    "v.tenant, v.kind, v.name, v.version, v.author, v.visibility, v.created_at, v.source";

fn version_of(row: &PgRow) -> Result<Version, CatalogError> {
    let kind: String = row.try_get("kind").map_err(db)?;
    let visibility: String = row.try_get("visibility").map_err(db)?;
    Ok(Version {
        tenant: row.try_get("tenant").map_err(db)?,
        kind: Kind::parse(&kind).ok_or_else(|| failed(format!("unknown kind {kind}")))?,
        name: row.try_get("name").map_err(db)?,
        version: row.try_get::<i64, _>("version").map_err(db)? as u64,
        author: row.try_get("author").map_err(db)?,
        visibility: Visibility::parse(&visibility)
            .ok_or_else(|| failed(format!("unknown visibility {visibility}")))?,
        created_at: row.try_get("created_at").map_err(db)?,
        source: row.try_get("source").map_err(db)?,
    })
}

impl PgCatalog {
    pub fn new(store: Arc<PgStore>) -> Self {
        Self { store }
    }

    async fn read(&self) -> Result<Tx, CatalogError> {
        let mut tx = self.store.begin().await.map_err(|e| failed(e.0))?;
        sqlx::query("set transaction isolation level repeatable read")
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        Ok(tx)
    }

    async fn begin(&self) -> Result<(Tx, i64), CatalogError> {
        let mut tx = self.store.begin().await.map_err(|e| failed(e.0))?;
        let now = self.store.now(&mut tx).await.map_err(|e| failed(e.0))?;
        Ok((tx, now))
    }
}

async fn bump(tx: &mut Tx, tenant: &str) -> Result<u64, CatalogError> {
    let revision: i64 = sqlx::query_scalar(
        "insert into catalog_revisions (tenant, revision) values ($1, 1) on conflict (tenant) do update set revision = catalog_revisions.revision + 1 returning revision",
    )
    .bind(tenant)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    Ok(revision as u64)
}

#[expect(clippy::too_many_arguments)]
async fn point(
    tx: &mut Tx,
    revision: u64,
    tenant: &str,
    kind: Kind,
    name: &str,
    version: Option<u64>,
    by: &str,
    now: i64,
) -> Result<(), CatalogError> {
    match version {
        Some(version) => sqlx::query(
            "insert into catalog_live (tenant, kind, name, version) values ($1, $2, $3, $4) on conflict (tenant, kind, name) do update set version = excluded.version",
        )
        .bind(tenant)
        .bind(kind.as_str())
        .bind(name)
        .bind(version as i64)
        .execute(&mut **tx)
        .await
        .map_err(db)?,
        None => sqlx::query("delete from catalog_live where tenant = $1 and kind = $2 and name = $3")
            .bind(tenant)
            .bind(kind.as_str())
            .bind(name)
            .execute(&mut **tx)
            .await
            .map_err(db)?,
    };
    sqlx::query(
        "insert into catalog_changes (tenant, revision, kind, name, version, changed_by, changed_at) values ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(tenant)
    .bind(revision as i64)
    .bind(kind.as_str())
    .bind(name)
    .bind(version.map(|version| version as i64))
    .bind(by)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

async fn revision_of(tx: &mut Tx, tenant: &str) -> Result<u64, CatalogError> {
    let revision: Option<i64> =
        sqlx::query_scalar("select revision from catalog_revisions where tenant = $1")
            .bind(tenant)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db)?;
    Ok(revision.unwrap_or(0) as u64)
}

async fn has_version(
    tx: &mut Tx,
    tenant: &str,
    kind: Kind,
    name: &str,
    version: u64,
) -> Result<bool, CatalogError> {
    let found: Option<i64> = sqlx::query_scalar(
        "select version from catalog_versions where tenant = $1 and kind = $2 and name = $3 and version = $4",
    )
    .bind(tenant)
    .bind(kind.as_str())
    .bind(name)
    .bind(version as i64)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    Ok(found.is_some())
}

#[async_trait::async_trait]
impl Catalog for PgCatalog {
    async fn save(
        &self,
        tenant: &str,
        kind: Kind,
        name: &str,
        source: &str,
        author: &str,
    ) -> Result<Saved, CatalogError> {
        let (mut tx, now) = self.begin().await?;
        let revision = bump(&mut tx, tenant).await?;
        let version: i64 = sqlx::query_scalar(
            "select coalesce(max(version), 0) + 1 from catalog_versions where tenant = $1 and kind = $2 and name = $3",
        )
        .bind(tenant)
        .bind(kind.as_str())
        .bind(name)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        sqlx::query(
            "insert into catalog_versions (tenant, kind, name, version, source, author, visibility, created_at) values ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(tenant)
        .bind(kind.as_str())
        .bind(name)
        .bind(version)
        .bind(source)
        .bind(author)
        .bind(Visibility::Tenant.as_str())
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        point(
            &mut tx,
            revision,
            tenant,
            kind,
            name,
            Some(version as u64),
            author,
            now,
        )
        .await?;
        tx.commit().await.map_err(db)?;
        Ok(Saved {
            version: version as u64,
            revision,
        })
    }

    async fn live(&self, tenant: &str) -> Result<Live, CatalogError> {
        let mut tx = self.read().await?;
        let revision = revision_of(&mut tx, tenant).await?;
        let rows = sqlx::query(&format!(
            "select {VERSION_COLUMNS} from catalog_live l join catalog_versions v on v.tenant = l.tenant and v.kind = l.kind and v.name = l.name and v.version = l.version where l.tenant = $1 order by v.kind, v.name"
        ))
        .bind(tenant)
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(Live {
            revision,
            definitions: rows.iter().map(version_of).collect::<Result<_, _>>()?,
        })
    }

    async fn get(
        &self,
        tenant: &str,
        kind: Kind,
        name: &str,
        version: Option<u64>,
    ) -> Result<Option<Version>, CatalogError> {
        let (mut tx, _) = self.begin().await?;
        let by_version = format!(
            "select {VERSION_COLUMNS} from catalog_versions v where v.tenant = $1 and v.kind = $2 and v.name = $3 and v.version = $4"
        );
        let by_pointer = format!(
            "select {VERSION_COLUMNS} from catalog_live l join catalog_versions v on v.tenant = l.tenant and v.kind = l.kind and v.name = l.name and v.version = l.version where l.tenant = $1 and l.kind = $2 and l.name = $3"
        );
        let query = match version {
            Some(_) => sqlx::query(&by_version),
            None => sqlx::query(&by_pointer),
        }
        .bind(tenant)
        .bind(kind.as_str())
        .bind(name);
        let query = match version {
            Some(version) => query.bind(version as i64),
            None => query,
        };
        let row = query.fetch_optional(&mut *tx).await.map_err(db)?;
        tx.commit().await.map_err(db)?;
        row.as_ref().map(version_of).transpose()
    }

    async fn versions(
        &self,
        tenant: &str,
        kind: Kind,
        name: &str,
    ) -> Result<Vec<Version>, CatalogError> {
        let (mut tx, _) = self.begin().await?;
        let rows = sqlx::query(&format!(
            "select {VERSION_COLUMNS} from catalog_versions v where v.tenant = $1 and v.kind = $2 and v.name = $3 order by v.version"
        ))
        .bind(tenant)
        .bind(kind.as_str())
        .bind(name)
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        rows.iter().map(version_of).collect()
    }

    async fn set_live(
        &self,
        tenant: &str,
        kind: Kind,
        name: &str,
        version: u64,
        by: &str,
    ) -> Result<u64, CatalogError> {
        let (mut tx, now) = self.begin().await?;
        if !has_version(&mut tx, tenant, kind, name, version).await? {
            return Err(CatalogError::NotFound(format!(
                "{kind} '{name}' has no version {version}"
            )));
        }
        let revision = bump(&mut tx, tenant).await?;
        point(
            &mut tx,
            revision,
            tenant,
            kind,
            name,
            Some(version),
            by,
            now,
        )
        .await?;
        tx.commit().await.map_err(db)?;
        Ok(revision)
    }

    async fn remove(
        &self,
        tenant: &str,
        kind: Kind,
        name: &str,
        by: &str,
    ) -> Result<Option<u64>, CatalogError> {
        let (mut tx, now) = self.begin().await?;
        let live: Option<i64> = sqlx::query_scalar(
            "select version from catalog_live where tenant = $1 and kind = $2 and name = $3 for update",
        )
        .bind(tenant)
        .bind(kind.as_str())
        .bind(name)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        if live.is_none() {
            tx.rollback().await.map_err(db)?;
            return Ok(None);
        }
        let revision = bump(&mut tx, tenant).await?;
        point(&mut tx, revision, tenant, kind, name, None, by, now).await?;
        tx.commit().await.map_err(db)?;
        Ok(Some(revision))
    }

    async fn at(&self, tenant: &str, revision: u64) -> Result<Live, CatalogError> {
        let mut tx = self.read().await?;
        let current = revision_of(&mut tx, tenant).await?;
        let rows = sqlx::query(&format!(
            "select {VERSION_COLUMNS} from (select distinct on (kind, name) kind, name, version from catalog_changes where tenant = $1 and revision <= $2 order by kind, name, revision desc) p join catalog_versions v on v.tenant = $1 and v.kind = p.kind and v.name = p.name and v.version = p.version order by v.kind, v.name"
        ))
        .bind(tenant)
        .bind(revision as i64)
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(Live {
            revision: revision.min(current),
            definitions: rows.iter().map(version_of).collect::<Result<_, _>>()?,
        })
    }
}
