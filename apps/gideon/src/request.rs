use camelot_receipts::is_sha256_reference;
use camelot_vfs::VfsAttestation;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const MAX_CHECKS: usize = 64;

/// Unknown fields are refused, so a caller of the older API, which took an
/// unchecked `vfsAttestationId`, gets an error instead of a weaker verdict.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VerifyRequest {
    pub tenant_id: String,
    pub workspace_id: String,
    pub mission_id: String,
    pub task_id: String,
    pub manifest_hash: String,
    pub result_hash: String,
    #[serde(default)]
    pub vfs_attestation: Option<VfsAttestation>,
    pub authority_epoch: u64,
    pub executor_exit_code: i32,
    #[serde(default)]
    pub checks: Vec<EvidenceCheck>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EvidenceCheck {
    /// `receipt://` followed by the action type of the receipt that proves it.
    pub name: String,
    pub passed: bool,
    #[serde(default = "required_default")]
    pub required: bool,
    /// Must equal the receipt's result hash.
    #[serde(default)]
    pub evidence_hash: Option<String>,
    #[serde(default)]
    pub receipt_id: Option<Uuid>,
}

fn required_default() -> bool {
    true
}

/// The part of a check the verdict signs. Bifrost rebuilds this exact JSON, so
/// changing a field here changes the contract with it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JudgedCheck<'a> {
    name: &'a str,
    passed: bool,
    required: bool,
    evidence_hash: Option<&'a str>,
}

impl<'a> From<&'a EvidenceCheck> for JudgedCheck<'a> {
    fn from(check: &'a EvidenceCheck) -> Self {
        Self {
            name: &check.name,
            passed: check.passed,
            required: check.required,
            evidence_hash: check.evidence_hash.as_deref(),
        }
    }
}

fn valid_scope(value: &str) -> bool {
    let value = value.trim();
    !value.is_empty() && value.len() <= 160
}

impl VerifyRequest {
    /// Tenant, workspace, mission and task.
    pub fn scope(&self) -> [&str; 4] {
        [
            &self.tenant_id,
            &self.workspace_id,
            &self.mission_id,
            &self.task_id,
        ]
    }

    pub fn validate(&self) -> Result<(), String> {
        for (name, value) in [
            ("tenantId", &self.tenant_id),
            ("workspaceId", &self.workspace_id),
            ("missionId", &self.mission_id),
            ("taskId", &self.task_id),
        ] {
            if !valid_scope(value) {
                return Err(format!("invalid {name}"));
            }
        }
        if !is_sha256_reference(&self.manifest_hash) || !is_sha256_reference(&self.result_hash) {
            return Err("manifestHash and resultHash must be canonical sha256 references".into());
        }
        if self.checks.len() > MAX_CHECKS {
            return Err(format!("at most {MAX_CHECKS} checks are allowed"));
        }
        self.checks.iter().try_for_each(EvidenceCheck::validate)
    }
}

impl EvidenceCheck {
    fn validate(&self) -> Result<(), String> {
        if !valid_scope(&self.name) {
            return Err("verification check name is invalid".into());
        }
        match self.evidence_hash.as_deref() {
            Some(hash) if !is_sha256_reference(hash) => Err(format!(
                "check {} carries an invalid evidence hash",
                self.name
            )),
            _ => Ok(()),
        }
    }
}
