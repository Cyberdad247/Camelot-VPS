mod evidence;
mod judge;
mod request;
mod signer;
#[cfg(test)]
mod tests;
mod verdict;

use axum::{
    extract::{Request, State},
    http::{header::AUTHORIZATION, StatusCode},
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
    Json, Router,
};
use camelot_crypto::{hash_payload, KeyPair};
use camelot_epoch::EpochSource;
use chrono::Utc;
use evidence::EvidenceSource;
use request::{JudgedCheck, VerifyRequest};
use serde_json::{json, Value};
use std::{env, net::IpAddr, path::PathBuf, sync::Arc};
use subtle::ConstantTimeEq;
use tracing::info;
use uuid::Uuid;
use verdict::{GideonVerdict, VerdictKind, VERDICT_SCHEMA};

const MIN_TOKEN_LENGTH: usize = 24;

#[derive(Clone)]
struct AppState {
    signer: Arc<KeyPair>,
    token: Arc<String>,
    epoch_source: Arc<EpochSource>,
    evidence: Arc<EvidenceSource>,
}

type ApiError = (StatusCode, Json<Value>);

fn api_error(status: StatusCode, message: impl Into<String>) -> ApiError {
    (status, Json(json!({ "error": message.into() })))
}

async fn require_token(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let expected = format!("Bearer {}", state.token.as_str());
    let actual = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let authorized: bool = actual.as_bytes().ct_eq(expected.as_bytes()).into();
    if !authorized {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(next.run(request).await)
}

async fn health(State(state): State<AppState>) -> (StatusCode, Json<Value>) {
    match state.epoch_source.current_epoch() {
        Ok(authority_epoch) => (
            StatusCode::OK,
            Json(json!({
                "status": "ready",
                "service": "gideon",
                "schema": VERDICT_SCHEMA,
                "authorityEpoch": authority_epoch,
                "dynamicEpoch": state.epoch_source.is_dynamic(),
                "verificationMode": "evidence-gate",
                "formalProof": false,
                "signerPublicKey": state.signer.public_key_hex()
            })),
        ),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "not_ready",
                "service": "gideon",
                "reason": error
            })),
        ),
    }
}

async fn handle_verify(
    State(state): State<AppState>,
    Json(request): Json<VerifyRequest>,
) -> Result<Json<GideonVerdict>, ApiError> {
    request
        .validate()
        .map_err(|error| api_error(StatusCode::BAD_REQUEST, error))?;
    let epoch = state.epoch_source.current_epoch().map_err(|error| {
        let message = format!("authority epoch unavailable: {error}");
        api_error(StatusCode::SERVICE_UNAVAILABLE, message)
    })?;
    let (verdict, reason) = judge::judge(&request, epoch, &state.evidence)
        .await
        .map_err(|error| api_error(StatusCode::SERVICE_UNAVAILABLE, error))?;
    info!(task_id = ?request.task_id, ?verdict, ?reason, "verdict signed");
    signed_verdict(&state, request, verdict, reason)
        .map(Json)
        .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, error))
}

fn hash_checks(request: &VerifyRequest) -> Result<String, String> {
    let judged: Vec<JudgedCheck> = request.checks.iter().map(JudgedCheck::from).collect();
    serde_json::to_string(&judged)
        .map(|json| hash_payload(&json))
        .map_err(|error| format!("serialize checks: {error}"))
}

/// Named only when verified, so a verdict never lends weight to a bad one.
fn verified_attestation_id(state: &AppState, request: &VerifyRequest) -> Option<String> {
    let attestation = request.vfs_attestation.as_ref()?;
    let verified = state.evidence.check_attestation(request, attestation);
    verified
        .ok()
        .map(|()| attestation.attestation_id.to_string())
}

fn signed_verdict(
    state: &AppState,
    request: VerifyRequest,
    verdict: VerdictKind,
    reason: String,
) -> Result<GideonVerdict, String> {
    let mut response = GideonVerdict {
        schema_version: VERDICT_SCHEMA.into(),
        verdict_id: Uuid::new_v4(),
        timestamp: Utc::now(),
        vfs_attestation_id: verified_attestation_id(state, &request),
        evidence_hash: hash_checks(&request)?,
        tenant_id: request.tenant_id,
        workspace_id: request.workspace_id,
        mission_id: request.mission_id,
        task_id: request.task_id,
        manifest_hash: request.manifest_hash,
        result_hash: request.result_hash,
        authority_epoch: request.authority_epoch,
        verdict,
        reason,
        verification_mode: "evidence-gate".into(),
        formal_proof: false,
        signer_public_key: String::new(),
        signature: String::new(),
    };
    response.sign_with(&state.signer)?;
    Ok(response)
}

fn router(state: AppState) -> Router {
    let protected = Router::new()
        .route("/verify", post(handle_verify))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_token));
    Router::new()
        .route("/health", get(health))
        .merge(protected)
        .with_state(state)
}

fn required_setting(name: &str) -> Result<String, String> {
    env::var(name).map_err(|_| format!("{name} must be set"))
}

fn usable_token(token: String) -> Result<String, String> {
    // The example file's placeholder is public, and long enough to pass.
    if token.len() < MIN_TOKEN_LENGTH || token.starts_with("replace-with") {
        return Err("CAMELOT_GIDEON_TOKEN must contain 24 or more random characters".into());
    }
    Ok(token)
}

fn load_state() -> Result<AppState, String> {
    let token = usable_token(required_setting("CAMELOT_GIDEON_TOKEN")?)?;
    let evidence = EvidenceSource::new(
        &env::var("CAMELOT_RECEIPT_URL").unwrap_or_else(|_| "http://127.0.0.1:3001".into()),
        &required_setting("CAMELOT_RECEIPT_PUBLIC_KEY")?,
        &required_setting("CAMELOT_VFS_PUBLIC_KEY")?,
    )?;
    let epoch_source = EpochSource::from_environment()?;
    epoch_source.current_epoch()?;
    let key_path = PathBuf::from(
        env::var("CAMELOT_GIDEON_SIGNING_KEY")
            .unwrap_or_else(|_| "/var/lib/camelot/gideon/verdict-ed25519.key".into()),
    );
    Ok(AppState {
        signer: Arc::new(signer::load_or_create_signer(&key_path)?),
        token: Arc::new(token),
        epoch_source: Arc::new(epoch_source),
        evidence: Arc::new(evidence),
    })
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();
    let state = load_state().expect("configure Gideon");
    let host = env::var("CAMELOT_GIDEON_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let parsed_host: IpAddr = host
        .parse()
        .expect("CAMELOT_GIDEON_HOST must be an IP address");
    if !parsed_host.is_loopback() {
        panic!("Gideon must remain loopback-only behind Camelot controls");
    }
    let port = env::var("CAMELOT_GIDEON_PORT")
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(3011);
    let listener = tokio::net::TcpListener::bind((parsed_host, port))
        .await
        .expect("bind Gideon");
    info!(
        dynamic_epoch = state.epoch_source.is_dynamic(),
        signer_public_key = %state.signer.public_key_hex(),
        "Gideon evidence verification gate online; formal proof disabled"
    );
    axum::serve(listener, router(state))
        .await
        .expect("Gideon server failed");
}
