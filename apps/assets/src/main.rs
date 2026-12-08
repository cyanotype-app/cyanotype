//! Assets service: presigned multipart upload flow and asset reads. Routes live under `/assets/*`.
mod details;
mod janitor;
mod purge;
mod query_parse;
mod routes;
mod search;
#[cfg(test)]
mod testutil;
mod zip;

use anyhow::Result;
use axum::{Router, extract::FromRef, routing::get};
use cyanotype_core::{
    config::{self, DatabaseConfig, S3Config},
    db, manifest, metrics,
    storage::Storage,
    telemetry,
};
use cyanotype_service::http;
use sqlx::PgPool;
use std::sync::Arc;
use tokio::sync::Notify;

const SERVICE: &str = "cyanotype-assets";

/// Which of the optional features are on, for what builds SQL from stored rules or takes a scope: a smart album's people rule matches
/// nothing while People is off, its pets rule nothing while Pets is off, and a bulk action never reads a scope of an off feature as "no filter".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Features {
    pub faces: bool,
    pub pets: bool,
}

#[derive(Clone, FromRef)]
pub struct AppState {
    pub db: PgPool,
    pub storage: Storage,
    /// Days in the trash before a photo is deleted for good (`TRASH_RETENTION_DAYS`).
    pub trash_retention_days: i32,
    /// Wakes the janitor to run queued purges now instead of at its next hourly pass.
    pub purge_wake: Arc<Notify>,
    /// Query text to vector for semantic search.
    pub text: Arc<dyn search::TextEmbedder>,
    /// The search model, which model answers while a swap re-indexes, and what the query parser knows.
    pub search: Arc<search::SearchState>,
    /// People (docs/faces.md) is on: `FACES_ENABLED`. Off, its routes answer as if they did not exist.
    pub faces_enabled: bool,
    /// The face recognizer (`FACES_RECOGNIZER`): decides the model id, the index and the thresholds of every people query.
    #[from_ref(skip)]
    pub faces_model: &'static cyanotype_core::faces::Model,
    /// Pets (docs/pets.md) is on: `PETS_ENABLED`, on unless it says otherwise. Off, its routes answer as if they did not exist.
    #[from_ref(skip)]
    pub pets_enabled: bool,
}

impl AppState {
    pub fn features(&self) -> Features {
        Features {
            faces: self.faces_enabled,
            pets: self.pets_enabled,
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    telemetry::init(SERVICE);
    metrics::init(SERVICE);
    let db_cfg = DatabaseConfig::from_env()?;
    let s3_cfg = S3Config::from_env()?;
    let addr = config::bind_addr("ASSETS_BIND_ADDR", "0.0.0.0:3002");
    let trash_retention_days = config::trash_retention_days()?;
    tracing::info!(trash_retention_days, "trash retention");
    tracing::info!(database = %config::redact_url(&db_cfg.url), s3_bucket = %s3_cfg.bucket, bind_addr = %addr, "starting");
    // Schema is owned by `cyanotype migrate`; services never migrate on boot.
    let search = Arc::new(search::SearchState::from_env()?);
    // An unknown FACES_RECOGNIZER, or an InsightFace one without FACES_ACCEPT_INSIGHTFACE_LICENSE, stops the service here (also with faces off).
    let faces_model = cyanotype_core::faces::Model::from_env()?;
    // FACES_SMALL_FACES is the worker's to act on, but a value that is not a yes or a no stops this service too (the admin card shows it).
    cyanotype_core::faces::small_faces_from_env()?;
    // The check reads SigLIP 2's embeddings: with another search model there is nothing to read them with, and Pets is off.
    let pets_enabled =
        cyanotype_core::pets::enabled() && cyanotype_clip::zeroshot::PetCheck::for_model(search.model).is_some();
    if cyanotype_core::pets::enabled() && !pets_enabled {
        tracing::warn!(
            model = search.model.name(),
            "Pets is off: it reads SigLIP 2's embeddings and this search model has no pet prompts (docs/pets.md)"
        );
    }
    let state = AppState {
        db: db::connect(&db_cfg.url).await?,
        storage: Storage::new(&s3_cfg),
        trash_retention_days,
        purge_wake: Arc::new(Notify::new()),
        text: Arc::new(search::ClipText::new(
            std::env::var("SEARCH_THREADS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(2),
        )),
        search,
        faces_enabled: cyanotype_core::faces::enabled(),
        faces_model,
        pets_enabled,
    };
    tracing::info!(
        model = state.search.model.name(),
        switch_percent = state.search.switch_percent,
        "search model"
    );

    // Daily per-user recovery manifests for `cyanotype reindex` (docs/recovery.md). The first pass waits so that a
    // freshly restored database can be reconciled before anything is written from it.
    manifest::spawn(
        state.db.clone(),
        state.storage.clone(),
        manifest::keep_from_env()?,
        std::time::Duration::from_secs(15 * 60),
    );

    janitor::spawn(
        state.db.clone(),
        state.storage.clone(),
        trash_retention_days,
        state.purge_wake.clone(),
    );

    let app = Router::new()
        .route("/healthz", get(http::healthz))
        .merge(routes::routes());
    http::serve(http::with_http_layers(app).with_state(state), &addr).await
}
