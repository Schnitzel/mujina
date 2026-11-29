//! API v0 endpoints.
//!
//! Version 0 signals an unstable API -- breaking changes are expected
//! until the miner reaches 1.0.

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use std::time::Duration;

use tokio::sync::oneshot;
use utoipa_axum::{router::OpenApiRouter, routes};

use super::commands::SchedulerCommand;
use super::server::SharedState;
use crate::api_client::types::{
    BoardSetting, BoardTelemetry, MinerPatchRequest, MinerTelemetry, PoolSettings, Settings,
    SettingsUpdate, SourceTelemetry,
};
use crate::settings::{self, POOL_PASS, POOL_URL, POOL_USER, SettingsFile};

/// Build the v0 API routes with OpenAPI metadata.
pub fn routes() -> OpenApiRouter<SharedState> {
    OpenApiRouter::new()
        .routes(routes!(health))
        .routes(routes!(get_miner, patch_miner))
        .routes(routes!(get_boards))
        .routes(routes!(get_board))
        .routes(routes!(get_sources))
        .routes(routes!(get_source))
        .routes(routes!(get_settings, put_settings))
}

/// Health check endpoint.
#[utoipa::path(
    get,
    path = "/health",
    tag = "health",
    responses(
        (status = OK, description = "Server is running", body = String),
    ),
)]
async fn health() -> &'static str {
    "OK"
}

/// Return the current miner state snapshot.
#[utoipa::path(
    get,
    path = "/miner",
    tag = "miner",
    responses(
        (status = OK, description = "Current miner telemetry", body = MinerTelemetry),
    ),
)]
async fn get_miner(State(state): State<SharedState>) -> Json<MinerTelemetry> {
    Json(state.miner_telemetry())
}

/// Apply partial updates to the miner configuration.
#[utoipa::path(
    patch,
    path = "/miner",
    tag = "miner",
    request_body = MinerPatchRequest,
    responses(
        (status = OK, description = "Updated miner telemetry", body = MinerTelemetry),
        (status = INTERNAL_SERVER_ERROR, description = "Command channel error"),
    ),
)]
async fn patch_miner(
    State(state): State<SharedState>,
    Json(req): Json<MinerPatchRequest>,
) -> Result<Json<MinerTelemetry>, StatusCode> {
    if let Some(paused) = req.paused {
        let (tx, rx) = oneshot::channel();
        let cmd = if paused {
            SchedulerCommand::PauseMining { reply: tx }
        } else {
            SchedulerCommand::ResumeMining { reply: tx }
        };
        state
            .scheduler_cmd_tx
            .send(cmd)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        // Result layers: timeout / channel-closed / command-error.
        let Ok(Ok(Ok(()))) = tokio::time::timeout(Duration::from_secs(5), rx).await else {
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        };
    }

    Ok(Json(state.miner_telemetry()))
}

/// Return all connected boards.
#[utoipa::path(
    get,
    path = "/boards",
    tag = "boards",
    responses(
        (status = OK, description = "List of connected boards", body = Vec<BoardTelemetry>),
    ),
)]
async fn get_boards(State(state): State<SharedState>) -> Json<Vec<BoardTelemetry>> {
    Json(
        state
            .board_registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .boards(),
    )
}

/// Return a single board by name, or 404 if not found.
#[utoipa::path(
    get,
    path = "/boards/{name}",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    responses(
        (status = OK, description = "Board details", body = BoardTelemetry),
        (status = NOT_FOUND, description = "Board not found"),
    ),
)]
async fn get_board(
    State(state): State<SharedState>,
    Path(name): Path<String>,
) -> Result<Json<BoardTelemetry>, StatusCode> {
    state
        .board_registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .boards()
        .into_iter()
        .find(|b| b.name == name)
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

/// Return all registered job sources.
#[utoipa::path(
    get,
    path = "/sources",
    tag = "sources",
    responses(
        (status = OK, description = "List of job sources", body = Vec<SourceTelemetry>),
    ),
)]
async fn get_sources(State(state): State<SharedState>) -> Json<Vec<SourceTelemetry>> {
    Json(state.miner_telemetry_rx.borrow().sources.clone())
}

/// Return a single source by name, or 404 if not found.
#[utoipa::path(
    get,
    path = "/sources/{name}",
    tag = "sources",
    params(
        ("name" = String, Path, description = "Source name"),
    ),
    responses(
        (status = OK, description = "Source details", body = SourceTelemetry),
        (status = NOT_FOUND, description = "Source not found"),
    ),
)]
async fn get_source(
    State(state): State<SharedState>,
    Path(name): Path<String>,
) -> Result<Json<SourceTelemetry>, StatusCode> {
    state
        .miner_telemetry_rx
        .borrow()
        .sources
        .iter()
        .find(|s| s.name == name)
        .cloned()
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

type ApiError = (StatusCode, String);

fn settings_path() -> Result<std::path::PathBuf, ApiError> {
    settings::configured().ok_or((
        StatusCode::NOT_FOUND,
        "no settings file configured (MUJINA_SETTINGS_FILE)".into(),
    ))
}

fn board_type() -> Option<String> {
    std::env::var("MUJINA_BOARD").ok().filter(|b| !b.is_empty())
}

fn settings_view(file: &SettingsFile) -> Settings {
    let board = board_type();
    let keys = board.as_deref().map(settings::board_keys).unwrap_or(&[]);
    Settings {
        pool: PoolSettings {
            url: file.values.get(POOL_URL).cloned().unwrap_or_default(),
            user: file.values.get(POOL_USER).cloned().unwrap_or_default(),
            password_set: file.values.get(POOL_PASS).is_some_and(|p| !p.is_empty()),
        },
        board: keys
            .iter()
            .map(|k| BoardSetting {
                name: k.name.into(),
                value: file.values.get(k.var).and_then(|v| k.parse(v)),
                min: k.min,
                max: k.max,
                step: k.step,
                live: k.live,
                choices: k.choices.iter().map(|c| c.to_string()).collect(),
            })
            .collect(),
        board_type: board,
        restarting: false,
    }
}

fn bad(msg: impl Into<String>) -> ApiError {
    (StatusCode::BAD_REQUEST, msg.into())
}

fn check_text(name: &str, v: &str, allow_empty: bool) -> Result<(), ApiError> {
    if (!allow_empty && v.is_empty()) || v.len() > 256 || v.chars().any(char::is_control) {
        return Err(bad(format!("invalid {name}")));
    }
    Ok(())
}

/// Return the persisted pool and board settings.
#[utoipa::path(
    get,
    path = "/settings",
    tag = "settings",
    responses(
        (status = OK, description = "Persisted settings", body = Settings),
        (status = NOT_FOUND, description = "No settings file configured"),
    ),
)]
async fn get_settings() -> Result<Json<Settings>, ApiError> {
    let path = settings_path()?;
    let file = SettingsFile::load(&path)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(settings_view(&file)))
}

/// Change pool and board settings.
///
/// Live board settings take effect while running. Any other change makes
/// the daemon exit gracefully shortly after replying (the chain powers
/// down); its supervisor starts it again with the new settings.
#[utoipa::path(
    put,
    path = "/settings",
    tag = "settings",
    request_body = SettingsUpdate,
    responses(
        (status = OK, description = "Saved; `restarting` tells whether the daemon restarts", body = Settings),
        (status = BAD_REQUEST, description = "Invalid setting"),
        (status = NOT_FOUND, description = "No settings file configured"),
    ),
)]
async fn put_settings(Json(req): Json<SettingsUpdate>) -> Result<Json<Settings>, ApiError> {
    let path = settings_path()?;
    let mut file = SettingsFile::load(&path)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let before = file.values.clone();
    if let Some(url) = &req.pool_url {
        check_text("pool URL", url, false)?;
        if !url.starts_with("stratum+tcp://") || url.contains(char::is_whitespace) {
            return Err(bad("pool URL must look like stratum+tcp://host:port"));
        }
        file.values.insert(POOL_URL.into(), url.clone());
    }
    if let Some(user) = &req.pool_user {
        check_text("pool user", user, false)?;
        if user.contains(char::is_whitespace) {
            return Err(bad("pool user must not contain spaces"));
        }
        file.values.insert(POOL_USER.into(), user.clone());
    }
    if let Some(pass) = &req.pool_password {
        check_text("pool password", pass, true)?;
        file.values.insert(POOL_PASS.into(), pass.clone());
    }
    let board = board_type();
    let keys = board.as_deref().map(settings::board_keys).unwrap_or(&[]);
    for (name, value) in &req.board {
        let Some(key) = keys.iter().find(|k| k.name == name) else {
            return Err(bad(format!("unknown board setting {name}")));
        };
        if !key.valid(*value) {
            return Err(bad(format!(
                "{name} must be in {}..{} in steps of {}",
                key.min, key.max, key.step
            )));
        }
        file.values.insert(key.var.into(), key.format(*value));
    }
    let live_vars: Vec<&str> = keys.iter().filter(|k| k.live).map(|k| k.var).collect();
    let restart = file
        .values
        .iter()
        .any(|(k, v)| before.get(k) != Some(v) && !live_vars.contains(&k.as_str()));
    file.save(&path)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let mut view = settings_view(&file);
    view.restarting = restart;
    if restart {
        tracing::info!(path = %path.display(), "Settings saved; restarting to apply them");
        tokio::spawn(async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let _ =
                nix::sys::signal::kill(nix::unistd::getpid(), nix::sys::signal::Signal::SIGTERM);
        });
    } else {
        tracing::info!(path = %path.display(), "Settings saved; applied live");
    }
    Ok(Json(view))
}
