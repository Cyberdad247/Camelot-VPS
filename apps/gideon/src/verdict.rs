use camelot_crypto::KeyPair;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const VERDICT_SCHEMA: &str = "gideon-verdict/1";

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum VerdictKind {
    Pass,
    Fail,
    Inconclusive,
    Quarantine,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct GideonVerdict {
    pub schema_version: String,
    pub verdict_id: Uuid,
    pub timestamp: DateTime<Utc>,
    pub tenant_id: String,
    pub workspace_id: String,
    pub mission_id: String,
    pub task_id: String,
    pub manifest_hash: String,
    pub result_hash: String,
    pub vfs_attestation_id: Option<String>,
    pub authority_epoch: u64,
    pub verdict: VerdictKind,
    pub reason: String,
    pub evidence_hash: String,
    pub verification_mode: String,
    pub formal_proof: bool,
    pub signer_public_key: String,
    pub signature: String,
}

impl GideonVerdict {
    fn signing_payload(&self) -> Result<Vec<u8>, String> {
        let mut unsigned = self.clone();
        unsigned.signature.clear();
        serde_json::to_vec(&unsigned).map_err(|error| format!("serialize Gideon verdict: {error}"))
    }

    pub fn sign_with(&mut self, signer: &KeyPair) -> Result<(), String> {
        self.signer_public_key = signer.public_key_hex();
        self.signature = format!("ed25519:{}", signer.sign_hex(&self.signing_payload()?));
        Ok(())
    }

    #[cfg(test)]
    pub fn verify_signature(&self) -> Result<(), String> {
        let signature = self
            .signature
            .strip_prefix("ed25519:")
            .ok_or_else(|| "verdict signature must use ed25519 prefix".to_string())?;
        camelot_crypto::verify_detached_hex(
            &self.signer_public_key,
            &self.signing_payload()?,
            signature,
        )
    }
}
