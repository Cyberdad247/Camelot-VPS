use crate::request::{EvidenceCheck, VerifyRequest};
use camelot_receipts::Receipt;
use camelot_vfs::{VfsAttestation, VFS_ATTESTATION_SCHEMA};
use chrono::{Duration, Utc};
use std::time::Duration as Timeout;
use uuid::Uuid;

const LEDGER_TIMEOUT: Timeout = Timeout::from_secs(3);
const MAX_ATTESTATION_AGE_SECONDS: i64 = 900;
const MAX_FUTURE_SKEW_SECONDS: i64 = 60;

/// Why a piece of evidence doesn't count.
#[derive(Debug, PartialEq, Eq)]
pub enum EvidenceError {
    /// It was looked at and proves nothing.
    Rejected(String),
    /// It couldn't be looked at. Trying again later may work.
    Unavailable(String),
}

fn rejected(reason: impl Into<String>) -> EvidenceError {
    EvidenceError::Rejected(reason.into())
}

/// The services whose signatures Gideon believes. The keys come from Gideon's
/// own settings: one named inside a receipt proves only that someone signed it.
pub struct EvidenceSource {
    http: reqwest::Client,
    receipt_url: String,
    receipt_key: String,
    vfs_key: String,
}

impl EvidenceSource {
    pub fn new(receipt_url: &str, receipt_key: &str, vfs_key: &str) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .timeout(LEDGER_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| format!("build receipt ledger client: {error}"))?;
        Ok(Self {
            http,
            receipt_url: receipt_url.trim().trim_end_matches('/').into(),
            receipt_key: public_key("CAMELOT_RECEIPT_PUBLIC_KEY", receipt_key)?,
            vfs_key: public_key("CAMELOT_VFS_PUBLIC_KEY", vfs_key)?,
        })
    }

    async fn fetch(&self, id: Uuid) -> Result<Receipt, EvidenceError> {
        let unavailable =
            |error| EvidenceError::Unavailable(format!("receipt ledger unavailable: {error}"));
        let response = self
            .http
            .get(format!("{}/receipts/{id}", self.receipt_url))
            .send()
            .await
            .map_err(unavailable)?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(rejected("the ledger has no such receipt"));
        }
        response
            .error_for_status()
            .map_err(unavailable)?
            .json()
            .await
            .map_err(unavailable)
    }

    /// Confirms that the ledger holds a receipt for this check, about this
    /// change, from the current epoch.
    pub async fn check_receipt(
        &self,
        request: &VerifyRequest,
        check: &EvidenceCheck,
    ) -> Result<(), EvidenceError> {
        let id = check
            .receipt_id
            .ok_or_else(|| rejected("no receipt was given"))?;
        let receipt = self.fetch(id).await?;
        if receipt.signer_public_key != self.receipt_key || receipt.verify_integrity().is_err() {
            return Err(rejected("the receipt was not signed by the trusted ledger"));
        }
        if receipt.receipt_id != id {
            return Err(rejected("the ledger returned another receipt"));
        }
        if receipt.manifest_hash != request.manifest_hash || scope_of(&receipt) != request.scope() {
            return Err(rejected("the receipt is for a different change"));
        }
        if check.name != format!("receipt://{}", receipt.action_type) {
            return Err(rejected("the receipt records a different kind of evidence"));
        }
        if check.evidence_hash.as_deref() != Some(receipt.result_hash.as_str()) {
            return Err(rejected("evidenceHash is not the receipt's result hash"));
        }
        if receipt.authority_epoch != request.authority_epoch {
            return Err(rejected("the receipt is from another epoch"));
        }
        Ok(())
    }

    /// Confirms that the VFS guardian recently allowed work in this workspace.
    /// It doesn't compare contents, because what a result is made of differs
    /// between callers. Bifrost compares the attestation with its own diff.
    pub fn check_attestation(
        &self,
        request: &VerifyRequest,
        attestation: &VfsAttestation,
    ) -> Result<(), String> {
        if attestation.schema_version != VFS_ATTESTATION_SCHEMA {
            return Err("unsupported VFS attestation schema".into());
        }
        if attestation.signer_public_key != self.vfs_key || attestation.verify_signature().is_err()
        {
            return Err("the VFS attestation was not signed by the trusted guardian".into());
        }
        if attestation.workspace_id.to_string() != request.workspace_id {
            return Err("the VFS attestation is for a different workspace".into());
        }
        if attestation.epoch != request.authority_epoch {
            return Err("the VFS attestation is from another epoch".into());
        }
        let age = Utc::now() - attestation.timestamp;
        if age > Duration::seconds(MAX_ATTESTATION_AGE_SECONDS)
            || age < Duration::seconds(-MAX_FUTURE_SKEW_SECONDS)
        {
            return Err("the VFS attestation is too old".into());
        }
        Ok(())
    }
}

fn public_key(name: &str, value: &str) -> Result<String, String> {
    let key = value.trim().to_ascii_lowercase();
    let bytes = key
        .as_bytes()
        .chunks(2)
        .collect::<std::collections::HashSet<_>>();
    let is_hex = key.len() == 64 && key.bytes().all(|byte| byte.is_ascii_hexdigit());
    // A real key never repeats itself this much. All zeros would.
    if !is_hex || bytes.len() < 8 {
        return Err(format!(
            "{name} must be a 32-byte Ed25519 public key in hex"
        ));
    }
    Ok(key)
}

fn scope_of(receipt: &Receipt) -> [&str; 4] {
    [
        &receipt.tenant_id,
        &receipt.workspace_id,
        &receipt.mission_id,
        &receipt.task_id,
    ]
}
