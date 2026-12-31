use crate::{
    evidence::{EvidenceError, EvidenceSource},
    request::VerifyRequest,
    verdict::VerdictKind,
};

type Judgement = (VerdictKind, String);

/// Decides on a well-formed request. `Err` means the evidence couldn't be read,
/// so there is nothing to sign.
///
/// A caller can lower its own verdict by reporting a failure, but only evidence
/// that Gideon verified itself can raise it to PASS.
pub async fn judge(
    request: &VerifyRequest,
    current_epoch: u64,
    source: &EvidenceSource,
) -> Result<Judgement, String> {
    if let Some(judgement) = judge_report(request, current_epoch) {
        return Ok(judgement);
    }
    Ok(match prove(request, source).await {
        Ok(()) => {
            let reason = "every required check has a verified receipt from the current epoch";
            (VerdictKind::Pass, reason.into())
        }
        Err(EvidenceError::Rejected(reason)) => (VerdictKind::Inconclusive, reason),
        Err(EvidenceError::Unavailable(reason)) => return Err(reason),
    })
}

/// Succeeds only if everything a PASS rests on was verified here.
async fn prove(request: &VerifyRequest, source: &EvidenceSource) -> Result<(), EvidenceError> {
    let rejected = |reason: &str| EvidenceError::Rejected(reason.into());
    let attestation = request
        .vfs_attestation
        .as_ref()
        .ok_or_else(|| rejected("no VFS preflight attestation was supplied"))?;
    source
        .check_attestation(request, attestation)
        .map_err(EvidenceError::Rejected)?;
    if !request.checks.iter().any(|check| check.required) {
        return Err(rejected("no required verification checks were supplied"));
    }
    for check in &request.checks {
        if !check.required {
            continue;
        }
        source
            .check_receipt(request, check)
            .await
            .map_err(|error| match error {
                EvidenceError::Rejected(why) => {
                    EvidenceError::Rejected(format!("{} is unproven: {why}", check.name))
                }
                unavailable => unavailable,
            })?;
    }
    Ok(())
}

/// What the caller's own report already rules out.
fn judge_report(request: &VerifyRequest, current_epoch: u64) -> Option<Judgement> {
    if request.authority_epoch != current_epoch {
        let reason = "authority epoch mismatch; result is fenced from promotion";
        return Some((VerdictKind::Quarantine, reason.into()));
    }
    if request.executor_exit_code != 0 {
        let reason = format!("executor exited with code {}", request.executor_exit_code);
        return Some((VerdictKind::Fail, reason));
    }
    let failed = request.checks.iter().find(|c| c.required && !c.passed)?;
    let reason = format!("required verification check failed: {}", failed.name);
    Some((VerdictKind::Fail, reason))
}
