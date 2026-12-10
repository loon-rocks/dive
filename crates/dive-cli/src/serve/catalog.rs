use super::auth::{Caller, Claims};
use super::error::{ErrorBody, ServeError};
use super::AppState;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use dive_core::catalog::{Kind, Principal};
use dive_runtime::ops::catalog::{self, CatalogFailure, Definition};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use utoipa::{IntoParams, ToSchema};

pub const READ_SCOPE: &str = "catalog:read";

pub const WRITE_SCOPE: &str = "catalog:write";

#[derive(Debug, Serialize, ToSchema)]
pub struct DefinitionBody {
    #[schema(example = "tool")]
    pub kind: String,
    #[schema(example = "lookup_order")]
    pub name: String,
    pub version: u64,
    #[schema(example = "ada@example.com")]
    pub author: String,
    #[schema(example = "tenant")]
    pub visibility: String,
    #[schema(example = "2026-12-09T17:02:11Z")]
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

impl From<Definition> for DefinitionBody {
    fn from(definition: Definition) -> Self {
        Self {
            kind: definition.kind.as_str().to_string(),
            name: definition.name,
            version: definition.version,
            author: definition.author,
            visibility: definition.visibility.to_string(),
            created_at: definition.created_at,
            source: definition.source,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct CatalogList {
    pub revision: u64,
    pub definitions: Vec<DefinitionBody>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct VersionList {
    pub versions: Vec<DefinitionBody>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct SaveBody {
    #[schema(example = "version: 5\nname: lookup_order\n…")]
    pub source: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SavedBody {
    pub kind: String,
    pub name: String,
    pub version: u64,
    pub revision: u64,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct LiveBody {
    pub version: u64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RevisionBody {
    pub revision: u64,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct ListQuery {
    pub kind: Option<String>,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct ShowQuery {
    pub version: Option<u64>,
}

fn principal(claims: &Claims) -> Principal {
    Principal {
        tenant: claims.tenant.clone(),
        sub: claims.sub.clone(),
    }
}

fn kind(text: &str) -> Result<Kind, ServeError> {
    Kind::parse(text).ok_or_else(|| {
        ServeError::NotFound(format!("no catalog kind '{text}'; use plan, agent or tool"))
    })
}

impl From<CatalogFailure> for ServeError {
    fn from(failure: CatalogFailure) -> Self {
        match failure {
            CatalogFailure::NoCatalog => ServeError::NotFound(failure.to_string()),
            CatalogFailure::NotFound(message) => ServeError::NotFound(message),
            CatalogFailure::Invalid { ref problems, .. } => ServeError::InvalidInput {
                message: failure.to_string(),
                problems: problems.clone(),
            },
            CatalogFailure::NameTaken(message) => ServeError::NameTaken(message),
            CatalogFailure::KindNotAllowed(message) => ServeError::KindNotAllowed(message),
            CatalogFailure::Internal(error) => ServeError::Internal(error),
        }
    }
}

#[utoipa::path(
    get,
    path = "/v1/catalog",
    tag = "catalog",
    params(ListQuery),
    security(("run_token" = ["catalog:read"])),
    responses(
        (status = 200, description = "The tenant's live definitions", body = CatalogList),
        (status = 401, description = "invalid_token", body = ErrorBody),
        (status = 403, description = "forbidden", body = ErrorBody),
        (status = 404, description = "not_found", body = ErrorBody),
    )
)]
pub async fn list(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ListQuery>,
    caller: Caller,
) -> Result<Json<CatalogList>, ServeError> {
    caller.claims.require(READ_SCOPE)?;
    let kind = query.kind.as_deref().map(kind).transpose()?;
    let listing = catalog::list(&state.runtime, &principal(&caller.claims), kind).await?;
    Ok(Json(CatalogList {
        revision: listing.revision,
        definitions: listing
            .definitions
            .into_iter()
            .map(DefinitionBody::from)
            .collect(),
    }))
}

#[utoipa::path(
    get,
    path = "/v1/catalog/{kind}/{name}",
    tag = "catalog",
    params(
        ("kind" = String, Path, description = "plan, agent or tool"),
        ("name" = String, Path, description = "The plan identifier, agent name or tool name without user__"),
        ShowQuery,
    ),
    security(("run_token" = ["catalog:read"])),
    responses(
        (status = 200, description = "The live definition, or the version asked for", body = DefinitionBody),
        (status = 401, description = "invalid_token", body = ErrorBody),
        (status = 403, description = "forbidden", body = ErrorBody),
        (status = 404, description = "not_found", body = ErrorBody),
    )
)]
pub async fn show(
    State(state): State<Arc<AppState>>,
    Path((kind_text, name)): Path<(String, String)>,
    Query(query): Query<ShowQuery>,
    caller: Caller,
) -> Result<Json<DefinitionBody>, ServeError> {
    caller.claims.require(READ_SCOPE)?;
    let found = catalog::show(
        &state.runtime,
        &principal(&caller.claims),
        kind(&kind_text)?,
        &name,
        query.version,
    )
    .await?;
    Ok(Json(found.into()))
}

#[utoipa::path(
    get,
    path = "/v1/catalog/{kind}/{name}/versions",
    tag = "catalog",
    params(
        ("kind" = String, Path, description = "plan, agent or tool"),
        ("name" = String, Path, description = "The definition's name"),
    ),
    security(("run_token" = ["catalog:read"])),
    responses(
        (status = 200, description = "Every version, oldest first", body = VersionList),
        (status = 401, description = "invalid_token", body = ErrorBody),
        (status = 403, description = "forbidden", body = ErrorBody),
        (status = 404, description = "not_found", body = ErrorBody),
    )
)]
pub async fn versions(
    State(state): State<Arc<AppState>>,
    Path((kind_text, name)): Path<(String, String)>,
    caller: Caller,
) -> Result<Json<VersionList>, ServeError> {
    caller.claims.require(READ_SCOPE)?;
    let versions = catalog::versions(
        &state.runtime,
        &principal(&caller.claims),
        kind(&kind_text)?,
        &name,
    )
    .await?;
    Ok(Json(VersionList {
        versions: versions.into_iter().map(DefinitionBody::from).collect(),
    }))
}

#[utoipa::path(
    put,
    path = "/v1/catalog/{kind}/{name}",
    tag = "catalog",
    params(
        ("kind" = String, Path, description = "plan, agent or tool"),
        ("name" = String, Path, description = "The definition's name, which the file must use too"),
    ),
    request_body = SaveBody,
    security(("run_token" = ["catalog:write"])),
    responses(
        (status = 201, description = "Saved as a new version, now live", body = SavedBody),
        (status = 401, description = "invalid_token", body = ErrorBody),
        (status = 403, description = "forbidden or tool_kind_not_allowed", body = ErrorBody),
        (status = 404, description = "not_found", body = ErrorBody),
        (status = 409, description = "name_taken", body = ErrorBody),
        (status = 422, description = "invalid_input", body = ErrorBody),
    )
)]
pub async fn save(
    State(state): State<Arc<AppState>>,
    Path((kind_text, name)): Path<(String, String)>,
    caller: Caller,
    Json(body): Json<SaveBody>,
) -> Result<(StatusCode, Json<SavedBody>), ServeError> {
    caller.claims.require(WRITE_SCOPE)?;
    let kind = kind(&kind_text)?;
    let saved = catalog::save(
        &state.runtime,
        &principal(&caller.claims),
        kind,
        &name,
        &body.source,
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(SavedBody {
            kind: kind.as_str().to_string(),
            name,
            version: saved.version,
            revision: saved.revision,
        }),
    ))
}

#[utoipa::path(
    put,
    path = "/v1/catalog/{kind}/{name}/live",
    tag = "catalog",
    params(
        ("kind" = String, Path, description = "plan, agent or tool"),
        ("name" = String, Path, description = "The definition's name"),
    ),
    request_body = LiveBody,
    security(("run_token" = ["catalog:write"])),
    responses(
        (status = 200, description = "The name points at that version", body = RevisionBody),
        (status = 401, description = "invalid_token", body = ErrorBody),
        (status = 403, description = "forbidden", body = ErrorBody),
        (status = 404, description = "not_found", body = ErrorBody),
    )
)]
pub async fn set_live(
    State(state): State<Arc<AppState>>,
    Path((kind_text, name)): Path<(String, String)>,
    caller: Caller,
    Json(body): Json<LiveBody>,
) -> Result<Json<RevisionBody>, ServeError> {
    caller.claims.require(WRITE_SCOPE)?;
    let revision = catalog::set_live(
        &state.runtime,
        &principal(&caller.claims),
        kind(&kind_text)?,
        &name,
        body.version,
    )
    .await?;
    Ok(Json(RevisionBody { revision }))
}

#[utoipa::path(
    delete,
    path = "/v1/catalog/{kind}/{name}",
    tag = "catalog",
    params(
        ("kind" = String, Path, description = "plan, agent or tool"),
        ("name" = String, Path, description = "The definition's name"),
    ),
    security(("run_token" = ["catalog:write"])),
    responses(
        (status = 200, description = "Removed; its versions are kept", body = RevisionBody),
        (status = 401, description = "invalid_token", body = ErrorBody),
        (status = 403, description = "forbidden", body = ErrorBody),
        (status = 404, description = "not_found", body = ErrorBody),
    )
)]
pub async fn remove(
    State(state): State<Arc<AppState>>,
    Path((kind_text, name)): Path<(String, String)>,
    caller: Caller,
) -> Result<Json<RevisionBody>, ServeError> {
    caller.claims.require(WRITE_SCOPE)?;
    let revision = catalog::remove(
        &state.runtime,
        &principal(&caller.claims),
        kind(&kind_text)?,
        &name,
    )
    .await?;
    Ok(Json(RevisionBody { revision }))
}
