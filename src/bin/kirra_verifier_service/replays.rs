// src/bin/kirra_verifier_service/replays.rs
//
// Forensic cycle replay for the mission console — `GET /console/replays` and
// `GET /console/replays/{id}`.
//
// Serves the #1215 cycle-record evidence the R2 witnesses already write
// (`cycle_record_path` on occy_doer / the interceptor → stage-event JSONL) and
// the joined artifacts / sealed `IncidentCapture`s built from them, so an
// operator can step through a recorded session cycle by cycle: perception →
// proposal → release → actuation, with the verdict and every chain finding.
//
// The view runs the SAME functions as `kirra-replay --joined`:
// `kirra_cycle_record::join_cycles` for raw stage events and
// `consistency::verify_artifact` / `verify_record` for every record — so the
// console can never show a different consistency verdict than the CLI.
//
// SAFETY BOUNDARY: strictly read-only observability. Nothing here touches
// posture, the store, a release, or an actuator; a failure answers an error to
// the reader and changes nothing else. SCOPE_AUDIT_READ-gated (it exposes the
// raw commands a release authorized — the same exposure class as
// `/console/audit` and `/verdicts/{id}`), posture-exempt through the
// `/console/` prefix so it stays readable under LockedOut, which is exactly
// when someone needs to see why the robot stopped.
//
// Directory: `KIRRA_REPLAY_DIR`. Unset/empty → 503 (not configured), never a
// guessed default path. Only regular files directly inside the directory are
// served (no symlinks, no sub-paths, a strict name grammar), each capped at
// `REPLAY_MAX_FILE_BYTES`. A malformed line is REPORTED with its line number,
// never silently dropped (the cycle-record crate's own rule).

use super::*;
use std::path::Path;

use kirra_cycle_record::consistency::{verify_artifact, verify_record, ConsistencyFinding};
use kirra_cycle_record::{
    join_cycles, parse_events_jsonl, CaptureTrigger, IncidentCapture, JoinedCycleRecord,
};

/// Per-recording size cap. At ~300 B per stage event this is ~28k events
/// (~7k cycles, ~12 min at 10 Hz) — far more than one incident window (the
/// ring holds 4096 events). Larger files answer 413 rather than being read.
pub(crate) const REPLAY_MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// Upper bound on listed recordings (newest first), so a directory that grows
/// without retention can't produce an unbounded listing.
pub(crate) const REPLAY_MAX_LISTED: usize = 500;

/// Max recording-name length.
const REPLAY_MAX_ID_LEN: usize = 128;

/// What a recording file holds, decided by extension then by shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReplaySource {
    /// Raw `StageEvent` JSONL as the witnesses emit it (joined here).
    StageEvents,
    /// A `Vec<JoinedCycleRecord>` artifact (verified here, not trusted).
    JoinedArtifact,
    /// A sealed `IncidentCapture` (trigger + joined cycles).
    IncidentCapture,
}

/// One row of the listing.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ReplayEntry {
    pub id: String,
    /// From the extension only (`.jsonl` → stage events, `.json` → a joined
    /// artifact or incident capture; the shape is decided when it is opened).
    pub format: &'static str,
    pub bytes: u64,
    /// File mtime (ms since epoch), 0 if the platform can't report it.
    pub modified_ms: u64,
    /// Over `REPLAY_MAX_FILE_BYTES`: listed so it isn't invisible, but opening
    /// it answers 413.
    pub too_large: bool,
}

/// One cycle as the console renders it: the joined record verbatim, plus the
/// re-derived consistency findings and the trigger conditions it satisfies.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ReplayCycle {
    pub record: JoinedCycleRecord,
    pub findings: Vec<ConsistencyFinding>,
    pub triggers: Vec<CaptureTrigger>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ParseErrorRow {
    pub line: usize,
    pub error: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ReplaySummaryView {
    pub records: usize,
    pub complete: usize,
    pub partial: usize,
    pub with_findings: usize,
    pub with_anomalies: usize,
}

/// The full replay of one recording.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ReplayView {
    pub id: String,
    pub source: ReplaySource,
    /// The capture's trigger (incident captures only).
    pub trigger: Option<CaptureTrigger>,
    /// Ring evictions before the capture sealed (incident captures only).
    pub events_evicted_before_capture: Option<u64>,
    /// Malformed JSONL lines, by line number (stage-event files only).
    pub parse_errors: Vec<ParseErrorRow>,
    pub summary: ReplaySummaryView,
    /// The `kirra-replay --joined` exit-code question: every line parsed AND
    /// every record verified clean.
    pub consistent: bool,
    pub cycles: Vec<ReplayCycle>,
}

/// Why a replay read failed. Mapped to a status + a GENERIC body (no paths).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReplayError {
    NotConfigured,
    BadId,
    NotFound,
    TooLarge,
    Unparseable,
    Io,
}

impl ReplayError {
    fn status(&self) -> StatusCode {
        match self {
            ReplayError::NotConfigured => StatusCode::SERVICE_UNAVAILABLE,
            ReplayError::BadId => StatusCode::BAD_REQUEST,
            ReplayError::NotFound => StatusCode::NOT_FOUND,
            ReplayError::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            ReplayError::Unparseable => StatusCode::UNPROCESSABLE_ENTITY,
            ReplayError::Io => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
    fn message(&self) -> &'static str {
        match self {
            ReplayError::NotConfigured => "replay directory not configured (KIRRA_REPLAY_DIR)",
            ReplayError::BadId => "invalid recording id",
            ReplayError::NotFound => "recording not found",
            ReplayError::TooLarge => "recording exceeds the replay size cap",
            ReplayError::Unparseable => {
                "recording is neither stage-event JSONL, a joined-cycle array, nor an incident capture"
            }
            ReplayError::Io => "replay directory read failed",
        }
    }
    fn into_response(self) -> Response {
        (self.status(), Json(json!({ "error": self.message() }))).into_response()
    }
}

/// The recording-name grammar: `[A-Za-z0-9._-]`, no leading dot, bounded,
/// ending `.json` or `.jsonl`. Rejects every separator and `..` by
/// construction, so a name can only ever address a file directly inside the
/// configured directory.
pub(crate) fn valid_replay_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= REPLAY_MAX_ID_LEN
        && !id.starts_with('.')
        && !id.contains("..")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && replay_format(id).is_some()
}

fn replay_format(id: &str) -> Option<&'static str> {
    if id.ends_with(".jsonl") {
        Some("stage_events")
    } else if id.ends_with(".json") {
        Some("joined")
    } else {
        None
    }
}

fn mtime_ms(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// List the recordings directly inside `dir`, newest first, capped.
/// Entries that are not regular files (symlinks included) or whose names fail
/// the grammar are not evidence this view serves and are skipped.
pub(crate) fn list_replays(dir: &Path) -> Result<Vec<ReplayEntry>, ReplayError> {
    let rd = std::fs::read_dir(dir).map_err(|_| ReplayError::Io)?;
    let mut out = Vec::new();
    for entry in rd {
        let entry = entry.map_err(|_| ReplayError::Io)?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !valid_replay_id(&name) {
            continue;
        }
        // symlink_metadata: a symlink is NOT followed (it could point outside
        // the directory) and is skipped.
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        out.push(ReplayEntry {
            format: replay_format(&name).unwrap_or("joined"),
            id: name,
            bytes: meta.len(),
            modified_ms: mtime_ms(&meta),
            too_large: meta.len() > REPLAY_MAX_FILE_BYTES,
        });
    }
    out.sort_by(|a, b| b.modified_ms.cmp(&a.modified_ms).then(a.id.cmp(&b.id)));
    out.truncate(REPLAY_MAX_LISTED);
    Ok(out)
}

/// Open one recording and replay it: join (stage events) or re-verify (joined
/// artifact / incident capture), then attach per-record findings.
pub(crate) fn load_replay(dir: &Path, id: &str) -> Result<ReplayView, ReplayError> {
    if !valid_replay_id(id) {
        return Err(ReplayError::BadId);
    }
    let path = dir.join(id);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(ReplayError::NotFound),
        Err(_) => return Err(ReplayError::Io),
    };
    if !meta.file_type().is_file() {
        return Err(ReplayError::NotFound);
    }
    if meta.len() > REPLAY_MAX_FILE_BYTES {
        return Err(ReplayError::TooLarge);
    }
    let text = std::fs::read_to_string(&path).map_err(|_| ReplayError::Io)?;
    replay_from_text(id, &text)
}

/// The pure half of [`load_replay`] (no I/O) — unit-tested directly.
pub(crate) fn replay_from_text(id: &str, text: &str) -> Result<ReplayView, ReplayError> {
    let (source, records, trigger, evicted, parse_errors) = if id.ends_with(".jsonl") {
        let (events, errors) = parse_events_jsonl(text);
        let parse_errors: Vec<ParseErrorRow> = errors
            .into_iter()
            .map(|(line, error)| ParseErrorRow { line, error })
            .collect();
        (
            ReplaySource::StageEvents,
            join_cycles(&events),
            None,
            None,
            parse_errors,
        )
    } else if let Ok(cap) = serde_json::from_str::<IncidentCapture>(text) {
        (
            ReplaySource::IncidentCapture,
            cap.cycles,
            Some(cap.trigger),
            Some(cap.events_evicted_before_capture),
            Vec::new(),
        )
    } else if let Ok(recs) = serde_json::from_str::<Vec<JoinedCycleRecord>>(text) {
        (ReplaySource::JoinedArtifact, recs, None, None, Vec::new())
    } else {
        return Err(ReplayError::Unparseable);
    };

    let artifact = verify_artifact(&records);
    let with_anomalies = records.iter().filter(|r| !r.anomalies.is_empty()).count();
    let consistent = artifact.is_consistent() && parse_errors.is_empty();
    let cycles: Vec<ReplayCycle> = records
        .into_iter()
        .map(|record| ReplayCycle {
            findings: verify_record(&record),
            triggers: record.triggers(),
            record,
        })
        .collect();

    Ok(ReplayView {
        id: id.to_string(),
        source,
        trigger,
        events_evicted_before_capture: evicted,
        parse_errors,
        summary: ReplaySummaryView {
            records: artifact.records,
            complete: artifact.complete,
            partial: artifact.partial,
            with_findings: artifact.findings.len(),
            with_anomalies,
        },
        consistent,
        cycles,
    })
}

/// `KIRRA_REPLAY_DIR`, read per request (a read, never a write — INV-13).
/// Unset or blank → not configured (fail-closed: no default directory).
fn replay_dir_from_env() -> Option<std::path::PathBuf> {
    std::env::var("KIRRA_REPLAY_DIR")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
}

/// GET /console/replays — the recordings available for replay.
pub(crate) async fn console_replays(State(_svc): State<Arc<ServiceState>>) -> Response {
    let Some(dir) = replay_dir_from_env() else {
        return ReplayError::NotConfigured.into_response();
    };
    match tokio::task::spawn_blocking(move || list_replays(&dir)).await {
        Ok(Ok(entries)) => Json(json!({
            "recordings": entries,
            "max_file_bytes": REPLAY_MAX_FILE_BYTES,
        }))
        .into_response(),
        Ok(Err(e)) => e.into_response(),
        Err(_) => ReplayError::Io.into_response(),
    }
}

/// GET /console/replays/{id} — one recording, joined and verified.
pub(crate) async fn console_replay(
    State(_svc): State<Arc<ServiceState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let Some(dir) = replay_dir_from_env() else {
        return ReplayError::NotConfigured.into_response();
    };
    if !valid_replay_id(&id) {
        return ReplayError::BadId.into_response();
    }
    match tokio::task::spawn_blocking(move || load_replay(&dir, &id)).await {
        Ok(Ok(view)) => Json(view).into_response(),
        Ok(Err(e)) => e.into_response(),
        Err(_) => ReplayError::Io.into_response(),
    }
}

/// The replay routes, with the SAME gate as `/console/audit`
/// (SCOPE_AUDIT_READ + secure transport): the recorded chain carries the raw
/// commands a release authorized. Merged into the posture-exempt console plane
/// so it stays readable under LockedOut. GET-only.
pub(crate) fn console_replay_routes(svc_state: &Arc<ServiceState>) -> Router<Arc<ServiceState>> {
    Router::new()
        .route("/console/replays", get(console_replays))
        .route("/console/replays/{id}", get(console_replay))
        .layer(middleware::from_fn_with_state(
            svc_state.clone(),
            require_audit_scope,
        ))
        .layer(middleware::from_fn_with_state(
            svc_state.clone(),
            require_secure_transport,
        ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIGEST_E: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    const DIGEST_P: &str = "pppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppp";

    /// One complete, admitted, actuated cycle + one checker-refused cycle, as
    /// the witnesses would emit them (shuffled order — the join is order-free).
    fn session_jsonl() -> String {
        [
            json!({"stage":"actuation","release_sequence":7,"release_nonce":70,
                   "outcome":"ACTUATED","issued_linear_mps":0.25,"issued_angular_rad_s":0.0,
                   "t_wall_ms":1_000_040u64}),
            json!({"stage":"perception","scan_sequence":11,"camera_sequence":3,
                   "tracker_generation":1,"evidence_digest":DIGEST_E,
                   "raw_speed_cap_mps":0.4,"stabilized_speed_cap_mps":0.3,
                   "object_count":2,"camera_healthy":true,
                   "t_wall_ms":1_000_000u64,"stage_duration_ms":12}),
            json!({"stage":"proposal","scan_sequence":11,"proposal_digest":DIGEST_P,
                   "evidence_digest":DIGEST_E,"verdict":"Accept","admitted":true,
                   "reason_code":null,"t_wall_ms":1_000_015u64,"stage_duration_ms":9}),
            json!({"stage":"release","scan_sequence":11,"proposal_digest":DIGEST_P,
                   "evidence_digest":DIGEST_E,"release_sequence":7,"release_nonce":70,
                   "linear_mps":0.25,"angular_rad_s":0.0,"expires_at_ms":1_000_300u64,
                   "t_wall_ms":1_000_030u64,"stage_duration_ms":4}),
            json!({"stage":"perception","scan_sequence":12,"camera_sequence":4,
                   "tracker_generation":1,"evidence_digest":DIGEST_E,
                   "raw_speed_cap_mps":0.0,"stabilized_speed_cap_mps":0.0,
                   "object_count":5,"camera_healthy":false,
                   "t_wall_ms":1_000_100u64,"stage_duration_ms":12}),
            json!({"stage":"proposal","scan_sequence":12,"proposal_digest":DIGEST_P,
                   "evidence_digest":DIGEST_E,"verdict":"MRCFallback","admitted":false,
                   "reason_code":"TRAJECTORY_OBSTACLE","t_wall_ms":1_000_110u64,
                   "stage_duration_ms":9}),
        ]
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join("\n")
    }

    /// The console contract session: every stage, all three actuation
    /// outcomes, both completeness kinds, a chain anomaly, a consistency
    /// finding, capture triggers, a liveness-ramp orphan and a malformed line —
    /// so a renamed field on a RARE shape reds the console test too.
    fn contract_session_jsonl() -> String {
        let e2 = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
        let mut lines: Vec<String> = [
            // scan 21 — complete, admitted, actuated exactly as released.
            json!({"stage":"perception","scan_sequence":21,"camera_sequence":9,
                   "tracker_generation":2,"evidence_digest":DIGEST_E,
                   "raw_speed_cap_mps":0.5,"stabilized_speed_cap_mps":0.35,
                   "object_count":1,"camera_healthy":true,
                   "t_wall_ms":1_766_073_600_000u64,"stage_duration_ms":14}),
            json!({"stage":"proposal","scan_sequence":21,"proposal_digest":DIGEST_P,
                   "evidence_digest":DIGEST_E,"verdict":"Accept","admitted":true,
                   "reason_code":null,"t_wall_ms":1_766_073_600_018u64,"stage_duration_ms":11}),
            json!({"stage":"release","scan_sequence":21,"proposal_digest":DIGEST_P,
                   "evidence_digest":DIGEST_E,"release_sequence":40,"release_nonce":4001,
                   "linear_mps":0.3,"angular_rad_s":0.1,"expires_at_ms":1_766_073_600_330u64,
                   "t_wall_ms":1_766_073_600_026u64,"stage_duration_ms":5,
                   "gateway_capture_ref":{"decision_seq":812,"proposal_digest":DIGEST_P,
                                          "source":"capture/session.jsonl"},
                   "consumer_epoch":3}),
            json!({"stage":"actuation","release_sequence":40,"release_nonce":4001,
                   "outcome":"ACTUATED","issued_linear_mps":0.3,"issued_angular_rad_s":0.1,
                   "t_wall_ms":1_766_073_600_031u64}),
            // scan 22 — the checker refused (MRC fallback): no release, no actuation.
            json!({"stage":"perception","scan_sequence":22,"camera_sequence":10,
                   "tracker_generation":2,"evidence_digest":DIGEST_E,
                   "raw_speed_cap_mps":0.0,"stabilized_speed_cap_mps":0.0,
                   "object_count":4,"camera_healthy":false,
                   "t_wall_ms":1_766_073_600_100u64,"stage_duration_ms":15}),
            json!({"stage":"proposal","scan_sequence":22,"proposal_digest":DIGEST_P,
                   "evidence_digest":DIGEST_E,"verdict":"MRCFallback","admitted":false,
                   "reason_code":"TRAJECTORY_OBSTACLE_IN_PATH",
                   "t_wall_ms":1_766_073_600_112u64,"stage_duration_ms":10}),
            // scan 23 — digest disagreement + a release above the stabilized cap,
            // refused at the consumer chokepoint.
            json!({"stage":"perception","scan_sequence":23,"camera_sequence":null,
                   "tracker_generation":3,"evidence_digest":e2,
                   "raw_speed_cap_mps":0.4,"stabilized_speed_cap_mps":0.2,
                   "object_count":0,"camera_healthy":null,
                   "t_wall_ms":1_766_073_600_200u64,"stage_duration_ms":13}),
            json!({"stage":"proposal","scan_sequence":23,"proposal_digest":DIGEST_P,
                   "evidence_digest":DIGEST_E,"verdict":"Accept","admitted":true,
                   "reason_code":null,"t_wall_ms":1_766_073_600_215u64,"stage_duration_ms":9}),
            json!({"stage":"release","scan_sequence":23,"proposal_digest":DIGEST_P,
                   "evidence_digest":DIGEST_E,"release_sequence":41,"release_nonce":4101,
                   "linear_mps":0.5,"angular_rad_s":0.0,"expires_at_ms":1_766_073_600_520u64,
                   "t_wall_ms":1_766_073_600_222u64,"stage_duration_ms":4}),
            json!({"stage":"actuation","release_sequence":41,"release_nonce":4101,
                   "outcome":{"REFUSED":{"reason":"TOKEN_EXPIRED"}},
                   "t_wall_ms":1_766_073_600_240u64}),
            // releases stopped — the consumer's SS-002 liveness ramp acted alone.
            json!({"stage":"actuation","release_sequence":42,"release_nonce":0,
                   "outcome":"LIVENESS_RAMP","issued_linear_mps":0.1,"issued_angular_rad_s":0.0,
                   "t_wall_ms":1_766_073_600_600u64}),
        ]
        .iter()
        .map(|v| v.to_string())
        .collect();
        lines.push("{\"stage\":\"perception\",\"truncated".to_string());
        lines.join("\n")
    }

    fn contract_fixture() -> Vec<ReplayView> {
        let events = replay_from_text("r2-session.jsonl", &contract_session_jsonl())
            .expect("contract session replays");
        let cap = IncidentCapture {
            trigger: CaptureTrigger::TokenRejection,
            cycles: events.cycles.iter().map(|c| c.record.clone()).collect(),
            events_evicted_before_capture: 0,
        };
        let incident = replay_from_text(
            "incident-token-rejection.json",
            &serde_json::to_string(&cap).expect("serialize capture"),
        )
        .expect("contract capture replays");
        vec![events, incident]
    }

    /// **The console replay contract.** `contracts/console_replay_v1.json` is
    /// what this view serializes to; `console/lib/replay/replay.test.mjs`
    /// decodes the same file with the hand-written TypeScript contract. A Rust
    /// change that renames or reshapes a field the console reads moves the
    /// fixture and reds a test on each side (the `world_relations_v1` pattern).
    /// Regenerate with `KIRRA_BLESS_CONTRACTS=1` — then fix the console too.
    #[test]
    fn console_replay_contract_fixture_is_current() {
        let fixture = contract_fixture();
        // The fixture must actually exercise the rare shapes.
        let ev = &fixture[0];
        assert_eq!(ev.parse_errors.len(), 1);
        assert!(ev.cycles.iter().any(|c| !c.findings.is_empty()));
        assert!(ev.cycles.iter().any(|c| !c.record.anomalies.is_empty()));
        assert!(ev.cycles.iter().any(|c| c.record.scan_sequence == 0));
        assert_eq!(fixture[1].trigger, Some(CaptureTrigger::TokenRejection));

        let expected = serde_json::to_string_pretty(&fixture).expect("serialize");
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("contracts/console_replay_v1.json");
        if std::env::var_os("KIRRA_BLESS_CONTRACTS").is_some() {
            std::fs::write(&path, format!("{expected}\n")).expect("write fixture");
        }
        let found = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
        assert_eq!(
            found.trim(),
            expected.trim(),
            "\n\nthe console replay fixture is out of date: the replay wire shape \
             changed, so console/lib/replay/replay.ts must change with it. Re-run with \
             KIRRA_BLESS_CONTRACTS=1 and update the console decoder.\n"
        );
    }

    #[test]
    fn id_grammar_confines_reads_to_the_directory() {
        assert!(valid_replay_id("r2-run_2026-12-18.jsonl"));
        assert!(valid_replay_id("incident.42.json"));
        for bad in [
            "",
            "../etc/passwd.json",
            "a/b.json",
            "a\\b.json",
            ".hidden.json",
            "a..b.json",
            "notes.txt",
            "noext",
            "sp ace.json",
            "nul\0.json",
        ] {
            assert!(!valid_replay_id(bad), "{bad:?} must be rejected");
        }
        assert!(!valid_replay_id(&format!("{}.json", "a".repeat(200))));
    }

    #[test]
    fn stage_events_are_joined_and_verified_like_kirra_replay() {
        let view = replay_from_text("s.jsonl", &session_jsonl()).expect("replays");
        assert_eq!(view.source, ReplaySource::StageEvents);
        assert_eq!(view.summary.records, 2);
        assert_eq!(view.summary.complete, 1);
        assert_eq!(view.summary.partial, 1);
        assert!(view.consistent, "a clean session verifies clean");
        let c0 = &view.cycles[0];
        assert_eq!(c0.record.scan_sequence, 11);
        assert!(
            c0.record.actuation.is_some(),
            "actuation joined via release id"
        );
        assert!(c0.findings.is_empty());
        let c1 = &view.cycles[1];
        assert_eq!(
            c1.triggers,
            vec![CaptureTrigger::DenyVerdict, CaptureTrigger::MrcEntry]
        );
        // Same verdict as the CLI path (`replay_joined_artifact` → verify_artifact).
        let artifact = serde_json::to_string(
            &view
                .cycles
                .iter()
                .map(|c| c.record.clone())
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let rejoined = replay_from_text("a.json", &artifact).unwrap();
        assert_eq!(rejoined.source, ReplaySource::JoinedArtifact);
        assert!(rejoined.consistent);
    }

    #[test]
    fn malformed_lines_are_reported_never_dropped() {
        let text = format!("{}\n{{not json\n", session_jsonl());
        let view = replay_from_text("s.jsonl", &text).expect("partial replay");
        assert_eq!(view.parse_errors.len(), 1);
        assert_eq!(view.parse_errors[0].line, 7);
        assert!(
            !view.consistent,
            "a parse error fails the consistency verdict"
        );
    }

    #[test]
    fn edited_artifact_is_detected_not_trusted() {
        let view = replay_from_text("s.jsonl", &session_jsonl()).unwrap();
        let mut recs: Vec<JoinedCycleRecord> =
            view.cycles.iter().map(|c| c.record.clone()).collect();
        // Tamper: the release now authorizes more than the stabilized cap.
        recs[0].release.as_mut().unwrap().linear_mps = 2.0;
        let text = serde_json::to_string(&recs).unwrap();
        let v = replay_from_text("t.json", &text).unwrap();
        assert!(!v.consistent);
        assert_eq!(v.summary.with_findings, 1);
        assert!(v.cycles[0].findings.iter().any(|f| matches!(
            f,
            ConsistencyFinding::ReleasedCommandExceedsStabilizedCap { .. }
        )));
    }

    #[test]
    fn incident_capture_carries_its_trigger() {
        let view = replay_from_text("s.jsonl", &session_jsonl()).unwrap();
        let cap = IncidentCapture {
            trigger: CaptureTrigger::DenyVerdict,
            cycles: view.cycles.iter().map(|c| c.record.clone()).collect(),
            events_evicted_before_capture: 3,
        };
        let v = replay_from_text("inc.json", &serde_json::to_string(&cap).unwrap()).unwrap();
        assert_eq!(v.source, ReplaySource::IncidentCapture);
        assert_eq!(v.trigger, Some(CaptureTrigger::DenyVerdict));
        assert_eq!(v.events_evicted_before_capture, Some(3));
    }

    #[test]
    fn unparseable_json_fails_closed() {
        assert_eq!(
            replay_from_text("x.json", "{\"hello\":1}").unwrap_err(),
            ReplayError::Unparseable
        );
    }

    #[test]
    fn listing_and_loading_stay_inside_the_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("run.jsonl"), session_jsonl()).unwrap();
        std::fs::write(dir.join("notes.txt"), "ignored").unwrap();
        std::fs::create_dir(dir.join("sub.json")).unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.json"), "[]").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path().join("secret.json"), dir.join("link.json"))
            .unwrap();

        let listed = list_replays(dir).unwrap();
        let ids: Vec<&str> = listed.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, vec!["run.jsonl"], "only regular, well-named files");
        assert_eq!(listed[0].format, "stage_events");

        assert!(load_replay(dir, "run.jsonl").unwrap().consistent);
        assert_eq!(
            load_replay(dir, "gone.json").unwrap_err(),
            ReplayError::NotFound
        );
        assert_eq!(
            load_replay(dir, "sub.json").unwrap_err(),
            ReplayError::NotFound
        );
        #[cfg(unix)]
        assert_eq!(
            load_replay(dir, "link.json").unwrap_err(),
            ReplayError::NotFound,
            "a symlink is never followed"
        );
        assert_eq!(
            load_replay(dir, "../secret.json").unwrap_err(),
            ReplayError::BadId
        );
    }

    #[test]
    fn oversized_recording_answers_too_large() {
        let tmp = tempfile::tempdir().unwrap();
        let f = std::fs::File::create(tmp.path().join("big.jsonl")).unwrap();
        f.set_len(REPLAY_MAX_FILE_BYTES + 1).unwrap();
        assert!(list_replays(tmp.path()).unwrap()[0].too_large);
        assert_eq!(
            load_replay(tmp.path(), "big.jsonl").unwrap_err(),
            ReplayError::TooLarge
        );
    }
}
