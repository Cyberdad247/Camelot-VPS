use crate::{
    router, usable_token,
    verdict::{GideonVerdict, VerdictKind},
    AppState, EvidenceSource,
};
use axum::{extract::Path, http::StatusCode, routing::get, Json, Router};
use camelot_crypto::KeyPair;
use camelot_epoch::EpochSource;
use camelot_receipts::{Receipt, ReceiptDraft};
use camelot_vfs::VfsAttestation;
use chrono::Duration;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

const TOKEN: &str = "test-only-token-0123456789abcdef";
const EPOCH: u64 = 3;
const CHECK: &str = "receipt://tests/unit";

fn sha(letter: char) -> String {
    format!("sha256:{}", letter.to_string().repeat(64))
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

/// Gideon running against a stand-in ledger, with one change fully proven.
struct Hub {
    url: String,
    ledger: KeyPair,
    guardian: KeyPair,
    workspace: Uuid,
    receipts: Arc<Mutex<Vec<Receipt>>>,
}

impl Hub {
    async fn start() -> Self {
        Self::start_with_ledger(None).await
    }

    async fn start_with_ledger(ledger_url: Option<&str>) -> Self {
        let receipts = Arc::new(Mutex::new(Vec::<Receipt>::new()));
        let held = receipts.clone();
        let find = move |Path(id): Path<Uuid>| async move {
            let held = held.lock().unwrap();
            let found = held.iter().find(|receipt| receipt.receipt_id == id);
            found.cloned().map(Json).ok_or(StatusCode::NOT_FOUND)
        };
        let stand_in = serve(Router::new().route("/receipts/:id", get(find))).await;
        let (ledger, guardian) = (KeyPair::generate(), KeyPair::generate());
        let source = EvidenceSource::new(
            ledger_url.unwrap_or(&stand_in),
            &ledger.public_key_hex(),
            &guardian.public_key_hex(),
        );
        let state = AppState {
            signer: Arc::new(KeyPair::generate()),
            token: Arc::new(TOKEN.into()),
            epoch_source: Arc::new(EpochSource::static_epoch(EPOCH).unwrap()),
            evidence: Arc::new(source.unwrap()),
        };
        Self {
            url: serve(router(state)).await,
            ledger,
            guardian,
            workspace: Uuid::new_v4(),
            receipts,
        }
    }

    /// Puts a receipt in the ledger, signed after `change` is applied.
    fn receipt(&self, change: impl FnOnce(&mut Receipt)) -> Uuid {
        let draft: ReceiptDraft = serde_json::from_value(json!({
            "tenantId": "tenant-a", "workspaceId": self.workspace, "missionId": "mission-a",
            "taskId": "task-a", "actorId": "sir_codex", "actionType": "tests/unit",
            "resourceUri": "vfs://a", "manifestHash": sha('a'), "resultHash": sha('c'),
            "authorityEpoch": EPOCH
        }))
        .unwrap();
        let mut receipt = Receipt::new_unsigned(draft, 0, None, String::new());
        change(&mut receipt);
        receipt.sign_with(&self.ledger).unwrap();
        let id = receipt.receipt_id;
        self.receipts.lock().unwrap().push(receipt);
        id
    }

    fn attestation(&self, signer: &KeyPair, change: impl FnOnce(&mut VfsAttestation)) -> Value {
        let mut attestation = VfsAttestation::new_unsigned(
            self.workspace,
            Uuid::new_v4(),
            EPOCH,
            format!("vfs://{}/a", self.workspace),
            sha('d'),
            Some(sha('b')),
            String::new(),
        );
        change(&mut attestation);
        attestation.sign_with(signer).unwrap();
        json!(attestation)
    }

    /// A request that earns a PASS.
    fn request(&self) -> Value {
        json!({
            "tenantId": "tenant-a", "workspaceId": self.workspace, "missionId": "mission-a",
            "taskId": "task-a", "manifestHash": sha('a'), "resultHash": sha('b'),
            "vfsAttestation": self.attestation(&self.guardian, |_| {}),
            "authorityEpoch": EPOCH, "executorExitCode": 0,
            "checks": [{
                "name": CHECK, "passed": true, "evidenceHash": sha('c'),
                "receiptId": self.receipt(|_| {})
            }]
        })
    }

    async fn post(&self, token: &str, body: &Value) -> reqwest::Response {
        let request = reqwest::Client::new().post(format!("{}/verify", self.url));
        request.bearer_auth(token).json(body).send().await.unwrap()
    }

    async fn verdict(&self, body: &Value) -> GideonVerdict {
        let response = self.post(TOKEN, body).await;
        assert_eq!(response.status().as_u16(), 200, "{body}");
        let verdict: GideonVerdict = response.json().await.unwrap();
        verdict.verify_signature().expect("signed verdict");
        verdict
    }

    async fn is_unproven(&self, body: &Value, why: &str) {
        let verdict = self.verdict(body).await;
        assert_eq!(verdict.verdict, VerdictKind::Inconclusive, "{why}");
        assert!(verdict.reason.contains(why), "{} / {why}", verdict.reason);
    }
}

#[tokio::test]
async fn passes_proven_work_and_signs_exactly_what_bifrost_rebuilds() {
    let hub = Hub::start().await;
    let request = hub.request();
    let verdict = hub.verdict(&request).await;
    assert_eq!(verdict.verdict, VerdictKind::Pass, "{}", verdict.reason);
    let attestation = &request["vfsAttestation"]["attestation_id"];
    assert_eq!(verdict.vfs_attestation_id.as_deref(), attestation.as_str());
    // No receiptId in here: Bifrost hashes these four fields, in this order.
    let signed = format!(
        r#"[{{"name":"{CHECK}","passed":true,"required":true,"evidenceHash":"{}"}}]"#,
        sha('c')
    );
    assert_eq!(verdict.evidence_hash, camelot_crypto::hash_payload(&signed));
}

#[tokio::test]
async fn needs_the_token() {
    let hub = Hub::start().await;
    for token in ["", "wrong", &TOKEN[1..]] {
        let response = hub.post(token, &hub.request()).await;
        assert_eq!(response.status().as_u16(), 401, "{token}");
    }
    for weak in ["", "short", "replace-with-at-least-24-random-characters"] {
        assert!(usable_token(weak.into()).is_err(), "{weak}");
    }
}

#[tokio::test]
async fn a_claim_without_a_receipt_proves_nothing() {
    let hub = Hub::start().await;
    let claim = json!([{ "name": "trust me", "passed": true }]);
    let invented = json!([{
        "name": CHECK, "passed": true, "evidenceHash": sha('c'), "receiptId": Uuid::new_v4()
    }]);
    let optional = json!([{ "name": "trust me", "passed": true, "required": false }]);
    for (checks, why) in [
        (claim, "no receipt was given"),
        (invented, "no such receipt"),
        (optional, "no required verification checks"),
        (json!([]), "no required verification checks"),
    ] {
        let mut request = hub.request();
        request["checks"] = checks;
        hub.is_unproven(&request, why).await;
    }
}

#[tokio::test]
async fn a_receipt_counts_only_for_its_own_change_and_check() {
    let hub = Hub::start().await;
    let another = "different change";
    let cases = [
        (hub.receipt(|r| r.manifest_hash = sha('f')), another),
        (hub.receipt(|r| r.task_id = "task-b".into()), another),
        (hub.receipt(|r| r.workspace_id = "other".into()), another),
        (hub.receipt(|r| r.tenant_id = "tenant-b".into()), another),
        (hub.receipt(|r| r.mission_id = "mission-b".into()), another),
        (
            hub.receipt(|r| r.action_type = "tests/lint".into()),
            "different kind",
        ),
        (hub.receipt(|r| r.result_hash = sha('f')), "result hash"),
        (hub.receipt(|r| r.authority_epoch = 2), "another epoch"),
    ];
    for (id, why) in cases {
        let mut request = hub.request();
        request["checks"][0]["receiptId"] = json!(id);
        hub.is_unproven(&request, why).await;
    }
}

#[tokio::test]
async fn a_forged_or_edited_receipt_is_refused() {
    let hub = Hub::start().await;
    let edited = hub.receipt(|_| {});
    let forged = hub.receipt(|_| {});
    for receipt in hub.receipts.lock().unwrap().iter_mut() {
        if receipt.receipt_id == edited {
            receipt.actor_id = "someone-else".into();
        } else if receipt.receipt_id == forged {
            receipt.sign_with(&KeyPair::generate()).unwrap();
        }
    }
    for id in [edited, forged] {
        let mut request = hub.request();
        request["checks"][0]["receiptId"] = json!(id);
        hub.is_unproven(&request, "not signed by the trusted ledger")
            .await;
    }
}

#[tokio::test]
async fn a_bad_file_check_is_refused_and_never_named() {
    let hub = Hub::start().await;
    let old = |a: &mut VfsAttestation| a.timestamp -= Duration::hours(1);
    let future = |a: &mut VfsAttestation| a.timestamp += Duration::hours(1);
    let cases = [
        (Value::Null, "no VFS preflight"),
        (
            hub.attestation(&KeyPair::generate(), |_| {}),
            "trusted guardian",
        ),
        (
            hub.attestation(&hub.guardian, |a| a.workspace_id = Uuid::new_v4()),
            "different workspace",
        ),
        (
            hub.attestation(&hub.guardian, |a| a.epoch = 2),
            "another epoch",
        ),
        (hub.attestation(&hub.guardian, old), "too old"),
        (hub.attestation(&hub.guardian, future), "too old"),
    ];
    for (attestation, why) in cases {
        let mut request = hub.request();
        request["vfsAttestation"] = attestation;
        hub.is_unproven(&request, why).await;
        assert_eq!(hub.verdict(&request).await.vfs_attestation_id, None);
    }
}

#[tokio::test]
async fn reported_failures_and_stale_epochs_still_count() {
    let hub = Hub::start().await;
    for (field, value, expected) in [
        ("executorExitCode", json!(1), VerdictKind::Fail),
        ("authorityEpoch", json!(4), VerdictKind::Quarantine),
        (
            "checks",
            json!([{ "name": "tests", "passed": false }]),
            VerdictKind::Fail,
        ),
    ] {
        let mut request = hub.request();
        request[field] = value;
        assert_eq!(hub.verdict(&request).await.verdict, expected, "{field}");
    }
}

#[tokio::test]
async fn signs_nothing_when_the_ledger_is_down_or_the_request_is_malformed() {
    let hub = Hub::start_with_ledger(Some("http://127.0.0.1:1")).await;
    let response = hub.post(TOKEN, &hub.request()).await;
    assert_eq!(response.status().as_u16(), 503);

    for (field, value, expected) in [
        ("manifestHash", json!("sha256:short"), 400),
        ("taskId", json!(" "), 400),
        ("vfsAttestationId", json!("i made this up"), 422),
    ] {
        let mut request = hub.request();
        request[field] = value;
        let response = hub.post(TOKEN, &request).await;
        assert_eq!(response.status().as_u16(), expected, "{field}");
    }
}

#[test]
fn refuses_unusable_keys() {
    let good = KeyPair::generate().public_key_hex();
    for bad in ["", "replace-with-key", &"0".repeat(64), &good[..62]] {
        assert!(EvidenceSource::new("http://127.0.0.1", bad, &good).is_err());
        assert!(EvidenceSource::new("http://127.0.0.1", &good, bad).is_err());
    }
}
