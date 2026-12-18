// src/metrics.rs

use std::sync::atomic::{AtomicU64, Ordering};

use crate::verifier::FleetPosture;

/// WS-0.5 — why the posture-routing gate denied a request. Mirrors
/// `should_route_command`'s decision order exactly (see
/// `classify_gate_denial` in `gateway::policy_layer`), plus the HA
/// authority fence. A FIXED label set — Prometheus label cardinality
/// must stay bounded, so new deny causes get new variants here, never
/// free-form strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateDenialReason {
    /// The request classified as `OperationalCommand::Unknown` (denied in
    /// every posture, before the cache is even consulted).
    UnknownCommand,
    /// Posture cache held `None` (cold start / reset) or its lock was
    /// poisoned — no posture evidence, fail closed.
    PostureCacheEmpty,
    /// Posture cache entry aged past its TTL — stale evidence, fail closed.
    PostureCacheStale,
    /// Fleet posture is `LockedOut` — everything is denied.
    LockedOut,
    /// Fleet posture is `Degraded` and the command is a write that is not
    /// the decel-gated `ActuatorMotion` deferral (ADR-0011 Option A).
    DegradedWriteDenied,
    /// The HA authority fence rejected a mutation because this instance's
    /// held epoch is STALE (another instance legitimately promoted) or it is
    /// not Active — a genuine split-brain-prevention fence. An alert on
    /// `ha_fenced > 0` is a real "two writers contended" signal.
    HaFenced,
    /// #793 F7 — the HA actuator fence could not be EVALUATED because the
    /// durable epoch was unreadable (SQLite busy / store failure), NOT because
    /// this instance was superseded. Split from `HaFenced` so a flapping DB
    /// does not fire the split-brain alert: this is a store-availability
    /// signal, still fail-closed (the command is rejected + self-demote), but
    /// operationally distinct from a real epoch supersession.
    HaStoreUnavailable,
}

/// #793 F8 — why the posture-routing gate's effective posture is the
/// fail-closed synthetic `LockedOut` (or that it is a live verdict). Mirrors
/// the `Option<LockoutReason>` the silent snapshot resolver returns, collapsed
/// to a BOUNDED Prometheus label so `/metrics` can distinguish a stale cache
/// from an empty (cold-standby) one from a poisoned lock — the prior single
/// `posture_cache_stale` bit read `1` for all three, hiding the cause during
/// an incident. `Live` = a real DAG verdict (not fail-closed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostureStaleReason {
    /// The effective posture is a live DAG verdict (cache fresh) — not stale.
    Live,
    /// Cache entry aged past its TTL — stale evidence, fail closed.
    Stale,
    /// Cache held `None` (cold start / healthy PassiveStandby) — fail closed.
    Empty,
    /// Cache lock was poisoned (a panic held it) — no evidence, fail closed.
    Poisoned,
}

impl PostureStaleReason {
    /// True when the posture is fail-closed synthetic (any non-`Live` reason).
    #[must_use]
    pub fn is_stale(self) -> bool {
        !matches!(self, Self::Live)
    }

    /// The stable Prometheus `reason` label for the fail-closed states. `Live`
    /// has no fail-closed label (all three stale series read `0`).
    #[must_use]
    pub fn as_label(self) -> Option<&'static str> {
        match self {
            Self::Live => None,
            Self::Stale => Some("stale"),
            Self::Empty => Some("empty"),
            Self::Poisoned => Some("poisoned"),
        }
    }
}

/// Escape a string for use inside a quoted Prometheus label value
/// (text exposition format 0.0.4): `\` → `\\`, `"` → `\"`, newline → `\n`.
fn escape_label_value(raw: &str) -> String {
    let mut escaped = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            other => escaped.push(other),
        }
    }
    escaped
}

impl GateDenialReason {
    /// The stable Prometheus label value.
    pub fn as_label(self) -> &'static str {
        match self {
            Self::UnknownCommand => "unknown_command",
            Self::PostureCacheEmpty => "posture_cache_empty",
            Self::PostureCacheStale => "posture_cache_stale",
            Self::LockedOut => "locked_out",
            Self::DegradedWriteDenied => "degraded_write_denied",
            Self::HaFenced => "ha_fenced",
            Self::HaStoreUnavailable => "ha_store_unavailable",
        }
    }
}

/// WS-0.5 — point-in-time gauge values the `/metrics` handler reads from
/// live service state at scrape time (they are not accumulated counters).
/// Constructed by the binary's handler; passed to
/// [`FleetSafetyMetrics::format_prometheus`].
#[derive(Debug, Clone, Copy)]
pub struct FleetMetricsSnapshot {
    /// The EFFECTIVE routing posture (fail-closed: a cold / stale /
    /// poisoned cache reads as `LockedOut`, exactly as the gate treats it).
    pub effective_posture: FleetPosture,
    /// #793 F8 — WHY the effective posture is fail-closed synthetic (stale /
    /// empty / poisoned) or `Live` for a real DAG verdict. Rendered as the
    /// reason-labeled `kirra_posture_cache_stale{reason=…}` state gauge.
    pub stale_reason: PostureStaleReason,
    /// The posture generation from the cache (0 when the cache is cold).
    pub posture_generation: u64,
    /// True when this instance is Active (accepting mutations), false for
    /// PassiveStandby.
    pub mode_active: bool,
    /// `AppState::off_path_writes.audit_write_drops` — kinematic-deny audit
    /// records dropped on a Full/Closed audit-writer channel (A3). MUST be 0 when healthy.
    pub audit_write_drops: u64,
    /// `AppState::off_path_writes.capture_drops` — learning-capture records dropped
    /// on a Full/Closed capture channel (non-safety).
    pub capture_drops: u64,
    /// `AppState::off_path_writes.post_incident_write_failures` — post-incident
    /// forensic audit writes that could not be durably recorded (#104).
    pub post_incident_write_failures: u64,
    /// `AppState::off_path_writes.incident_durability_failures` — incident-class transitions
    /// whose FULL-connection durable write failed and fell back to the
    /// checkpoint-bounded write (WS-0.3 / #772 F3). Row is in the chain but not
    /// power-loss durable at write time. Distinct from the "missing" counters.
    pub incident_durability_failures: u64,
    /// `AppState::off_path_writes.command_source_write_failures` — command-source
    /// handoff audit writes that could not be durably recorded (#112).
    pub command_source_write_failures: u64,
}

/// WP-05 (MGA G-10) — a lock-free fixed-bucket latency histogram in the
/// Prometheus text format. FIXED buckets and NO dynamic labels (the same
/// cardinality discipline as the counter families): recording is three
/// relaxed atomic adds (`_count`, `_sum`, one bucket), allocation-free, safe
/// on any request path. Bounds span the
/// control plane's realistic range (100 µs .. 1 s); an observation past the
/// last bound lands in `+Inf` only. `le` values are emitted in SECONDS per
/// the Prometheus convention; `_sum` is converted from the accumulated
/// microseconds at format time.
#[derive(Debug)]
pub struct LatencyHistogram {
    /// NON-cumulative per-bucket counts; index i counts observations with
    /// `value_micros <= LATENCY_BUCKET_BOUNDS_MICROS[i]` and greater than the
    /// previous bound. Cumulation happens at format time (cheaper than
    /// cumulative `fetch_add` fan-out on the record path).
    buckets: [AtomicU64; LATENCY_BUCKET_BOUNDS_MICROS.len()],
    /// Observations above the last bound (the `+Inf`-only tail).
    overflow: AtomicU64,
    sum_micros: AtomicU64,
    count: AtomicU64,
}

/// Bucket upper bounds in microseconds, paired with their Prometheus `le`
/// label rendering in seconds. Kept as literals so the exposition is exact
/// (no float formatting drift).
const LATENCY_BUCKET_BOUNDS_MICROS: [(u64, &str); 11] = [
    (100, "0.0001"),
    (250, "0.00025"),
    (500, "0.0005"),
    (1_000, "0.001"),
    (2_500, "0.0025"),
    (5_000, "0.005"),
    (10_000, "0.01"),
    (25_000, "0.025"),
    (50_000, "0.05"),
    (100_000, "0.1"),
    (1_000_000, "1"),
];

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self {
            buckets: core::array::from_fn(|_| AtomicU64::new(0)),
            overflow: AtomicU64::new(0),
            sum_micros: AtomicU64::new(0),
            count: AtomicU64::new(0),
        }
    }
}

impl LatencyHistogram {
    /// Record one observation. Three relaxed atomic adds — no locks, no
    /// allocation, monotonic-duration input (`Instant::elapsed`).
    ///
    /// ORDER MATTERS for scrape validity: `_count` is bumped FIRST, the
    /// bucket LAST, so a concurrent scrape can never observe a finite
    /// `_bucket{le=...}` exceeding `+Inf`/`_count` (an invalid histogram).
    /// The benign inverse — `_count` momentarily ahead of the bucket sums
    /// for in-flight observations — is tolerated by Prometheus and heals on
    /// the next scrape (see `append_prometheus`).
    pub fn record_micros(&self, micros: u64) {
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum_micros.fetch_add(micros, Ordering::Relaxed);
        match LATENCY_BUCKET_BOUNDS_MICROS
            .iter()
            .position(|(b, _)| micros <= *b)
        {
            Some(i) => self.buckets[i].fetch_add(1, Ordering::Relaxed),
            None => self.overflow.fetch_add(1, Ordering::Relaxed),
        };
    }

    /// Total observations recorded (equals the `+Inf` bucket / `_count`).
    /// A cheap public accessor — used by tests and available to health/debug
    /// surfaces without parsing the exposition.
    pub fn observation_count(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }

    /// Append the Prometheus exposition for this histogram: HELP/TYPE, the
    /// CUMULATIVE `_bucket{le=...}` series ending in `+Inf`, then `_sum`
    /// (seconds) and `_count`. `node_id` must already be label-escaped (the
    /// caller escapes once for the whole scrape).
    pub fn append_prometheus(&self, out: &mut String, name: &str, desc: &str, node_id: &str) {
        use std::fmt::Write as _;
        let _ = writeln!(out, "# HELP kirra_{name} {desc}");
        let _ = writeln!(out, "# TYPE kirra_{name} histogram");
        let mut cumulative = 0u64;
        for (i, (_, le)) in LATENCY_BUCKET_BOUNDS_MICROS.iter().enumerate() {
            cumulative += self.buckets[i].load(Ordering::Relaxed);
            let _ = writeln!(
                out,
                "kirra_{name}_bucket{{node_id=\"{node_id}\",le=\"{le}\"}} {cumulative}"
            );
        }
        // `+Inf` must equal `_count`; read `count` once and reuse so the two
        // lines cannot disagree within one scrape. Under concurrent recording
        // the per-bucket sums may LAG `_count` by in-flight observations
        // (never exceed it — `record_micros` bumps `_count` first), which
        // Prometheus tolerates: counters are re-read next scrape.
        let count = self.count.load(Ordering::Relaxed);
        let _ = writeln!(
            out,
            "kirra_{name}_bucket{{node_id=\"{node_id}\",le=\"+Inf\"}} {count}"
        );
        let sum_seconds = self.sum_micros.load(Ordering::Relaxed) as f64 / 1_000_000.0;
        let _ = writeln!(
            out,
            "kirra_{name}_sum{{node_id=\"{node_id}\"}} {sum_seconds}"
        );
        let _ = writeln!(out, "kirra_{name}_count{{node_id=\"{node_id}\"}} {count}");
    }
}

/// WS-0.5 — the fleet-safety counter set behind `GET /metrics` on the
/// verifier binary. Lock-free atomics, incremented on the paths they
/// observe; formatted with [`format_prometheus`](Self::format_prometheus).
/// Lives on `AppState` so the posture engine, the routing gate, and the
/// HA promotion path can all reach it.
#[derive(Debug, Default)]
pub struct FleetSafetyMetrics {
    /// Committed posture TRANSITIONS by target posture (the periodic
    /// refresh traffic is not counted). Indexed: [Nominal, Degraded, LockedOut].
    transitions_nominal: AtomicU64,
    transitions_degraded: AtomicU64,
    transitions_locked_out: AtomicU64,
    /// Posture-routing gate denials (dropped commands) by reason.
    denials_unknown_command: AtomicU64,
    denials_posture_cache_empty: AtomicU64,
    denials_posture_cache_stale: AtomicU64,
    denials_locked_out: AtomicU64,
    denials_degraded_write: AtomicU64,
    denials_ha_fenced: AtomicU64,
    /// #793 F7 — actuator-fence denials where the epoch was UNREADABLE (store
    /// unavailable), split out of `denials_ha_fenced` so a flapping DB does not
    /// masquerade as split-brain.
    denials_ha_store_unavailable: AtomicU64,
    /// #793 F6 — the inner Degraded/kinematic actuator gate's `DenyBreach`
    /// denials, by `DenyCode`. Indexed by [`DenyCode::index`]; a bounded
    /// (fixed-cardinality) family, one atomic per code. These are the ONE write
    /// admitted under Degraded's denials, previously metrics-invisible.
    actuator_denials: [AtomicU64; kirra_core::kinematics_contract::DenyCode::ALL.len()],
    /// Completed standby→Active promotions (HA failover).
    ha_promotions: AtomicU64,
    /// #793 F6 — force-promotions REFUSED by the split-brain guard (a live peer
    /// heartbeat was advancing). An abort storm here is currently invisible; an
    /// alert on this rising signals a misconfigured/contended failover.
    ha_promotion_aborts: AtomicU64,
    /// #793 F6 — total `/metrics` scrapes served (a liveness/observability
    /// signal: a scraper that stops is detectable as this flat-lining).
    metrics_scrapes: AtomicU64,
    /// #1030 — deny-arm audit-writer GROUP COMMITS (multi-row transactions) and
    /// the rows they carried. `rows / commits` is the realised batching factor;
    /// both stay 0 while the queue never backs up (a lone job is a one-row write).
    audit_batch_commits: AtomicU64,
    audit_batch_rows: AtomicU64,
    /// #1030 — group commits whose transaction FAILED and were replayed one row
    /// at a time (so one bad row cannot take its neighbours down). MUST be 0 in a
    /// healthy deployment.
    audit_batch_fallbacks: AtomicU64,
    /// WP-05 (MGA G-10) — end-to-end HTTP request latency on the verifier
    /// plane (recorded by the binary's request-observability middleware,
    /// OUTSIDE the pure verdict kernel; includes posture-gate denials and
    /// load-shed 429s, which is the point — overload is when latency
    /// observability matters most).
    pub http_request_latency: LatencyHistogram,
    /// WP-05 (MGA G-10) — duration of the actuator safety-envelope
    /// evaluation on the deployed HTTP path (`enforce_actuator_safety_envelope`:
    /// posture resolve + contract selection + verdict + body rewrite). This is
    /// the deployed-path observability the WCET gate's host microbench cannot
    /// provide; it is NOT a WCET claim (async runtime jitter included).
    pub actuator_envelope_latency: LatencyHistogram,
}

impl FleetSafetyMetrics {
    pub fn new() -> Self {
        Self::default()
    }

    /// Count an ENFORCED-AND-BROADCAST posture transition (#774 F4). The posture
    /// engine calls this only inside its `cache_written && is_transition` block —
    /// the SAME gate as the SSE broadcast — so this counter reconciles exactly
    /// with what subscribers observe and with the cache generation. It does NOT
    /// count transitions that were audit-committed but never enforced (a
    /// PassiveStandby audits without broadcasting; an Active recalc can lose the
    /// monotonic cache CAS) — those live in the audit chain, not here.
    pub fn record_transition(&self, to: &FleetPosture) {
        let c = match to {
            FleetPosture::Nominal => &self.transitions_nominal,
            FleetPosture::Degraded => &self.transitions_degraded,
            FleetPosture::LockedOut => &self.transitions_locked_out,
        };
        c.fetch_add(1, Ordering::Relaxed);
    }

    /// Count a posture-routing gate denial (a dropped command).
    pub fn record_gate_denial(&self, reason: GateDenialReason) {
        let c = match reason {
            GateDenialReason::UnknownCommand => &self.denials_unknown_command,
            GateDenialReason::PostureCacheEmpty => &self.denials_posture_cache_empty,
            GateDenialReason::PostureCacheStale => &self.denials_posture_cache_stale,
            GateDenialReason::LockedOut => &self.denials_locked_out,
            GateDenialReason::DegradedWriteDenied => &self.denials_degraded_write,
            GateDenialReason::HaFenced => &self.denials_ha_fenced,
            GateDenialReason::HaStoreUnavailable => &self.denials_ha_store_unavailable,
        };
        c.fetch_add(1, Ordering::Relaxed);
    }

    /// #793 F6 — count an inner-gate `DenyBreach` actuator denial by code. The
    /// index is bounded by `DenyCode::ALL.len()` so the label cardinality is
    /// fixed. Called from `enforce_actuator_safety_envelope`'s DenyBreach arm.
    pub fn record_actuator_denial(&self, code: kirra_core::kinematics_contract::DenyCode) {
        self.actuator_denials[code.index()].fetch_add(1, Ordering::Relaxed);
    }

    /// #793 F6 — count a `/metrics` scrape (called once per served scrape).
    pub fn record_metrics_scrape(&self) {
        self.metrics_scrapes.fetch_add(1, Ordering::Relaxed);
    }

    /// Count a completed standby→Active promotion (HA failover).
    pub fn record_ha_promotion(&self) {
        self.ha_promotions.fetch_add(1, Ordering::Relaxed);
    }

    /// #793 F6 — count a force-promotion REFUSED by the split-brain guard (a
    /// live peer heartbeat was advancing).
    pub fn record_ha_promotion_abort(&self) {
        self.ha_promotion_aborts.fetch_add(1, Ordering::Relaxed);
    }

    /// #1030 — count one committed audit-writer group commit of `rows` rows.
    pub fn record_audit_batch_commit(&self, rows: usize) {
        self.audit_batch_commits.fetch_add(1, Ordering::Relaxed);
        self.audit_batch_rows
            .fetch_add(rows as u64, Ordering::Relaxed);
    }

    /// #1030 — count a failed group commit that fell back to one-row writes.
    pub fn record_audit_batch_fallback(&self) {
        self.audit_batch_fallbacks.fetch_add(1, Ordering::Relaxed);
    }

    /// #1030 — `(commits, rows, fallbacks)` of the audit-writer group commit.
    pub fn audit_batch_counts(&self) -> (u64, u64, u64) {
        (
            self.audit_batch_commits.load(Ordering::Relaxed),
            self.audit_batch_rows.load(Ordering::Relaxed),
            self.audit_batch_fallbacks.load(Ordering::Relaxed),
        )
    }

    #[cfg(test)]
    pub(crate) fn transition_count(&self, to: &FleetPosture) -> u64 {
        match to {
            FleetPosture::Nominal => &self.transitions_nominal,
            FleetPosture::Degraded => &self.transitions_degraded,
            FleetPosture::LockedOut => &self.transitions_locked_out,
        }
        .load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn ha_promotion_count(&self) -> u64 {
        self.ha_promotions.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn actuator_denial_count(
        &self,
        code: kirra_core::kinematics_contract::DenyCode,
    ) -> u64 {
        self.actuator_denials[code.index()].load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn ha_promotion_abort_count(&self) -> u64 {
        self.ha_promotion_aborts.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn metrics_scrape_count(&self) -> u64 {
        self.metrics_scrapes.load(Ordering::Relaxed)
    }

    /// Render the Prometheus text exposition (format 0.0.4) for the fleet-
    /// safety series: the accumulated counters in `self` plus the
    /// scrape-time gauges in `snap`. Same `kirra_` prefix and style as
    /// `LockFreeMetricsAggregator::format_prometheus_metrics`.
    pub fn format_prometheus(&self, node_id: &str, snap: &FleetMetricsSnapshot) -> String {
        use std::fmt::Write as _;
        // node_id comes from env/hostname — escape it per the Prometheus
        // text-format rules for quoted label values (`\` → `\\`, `"` → `\"`,
        // newline → `\n`), or a hostile/odd instance id breaks every scrape.
        let node_id = escape_label_value(node_id);
        let node_id = node_id.as_str();
        let mut out = String::with_capacity(4096);

        // One HELP/TYPE block, then one sample line per label value.
        let family =
            |out: &mut String, name: &str, mtype: &str, desc: &str, samples: &[(&str, u64)]| {
                let _ = writeln!(out, "# HELP kirra_{name} {desc}");
                let _ = writeln!(out, "# TYPE kirra_{name} {mtype}");
                for (labels, val) in samples {
                    if labels.is_empty() {
                        let _ = writeln!(out, "kirra_{name}{{node_id=\"{node_id}\"}} {val}");
                    } else {
                        let _ =
                            writeln!(out, "kirra_{name}{{node_id=\"{node_id}\",{labels}}} {val}");
                    }
                }
            };

        // --- gauges (scrape-time state) ---
        // #793 F8 — posture as a Prometheus STATE-SET (state=…, exactly one
        // series is 1), not a 0/1/2 value gauge (on which avg()/interpolation
        // was meaningless). Fail-closed: a cold/stale/poisoned cache is
        // locked_out here, exactly as the routing gate treats it.
        family(
            &mut out,
            "fleet_posture",
            "gauge",
            "Effective fleet routing posture as a state-set \
             (state=nominal|degraded|locked_out; exactly one series is 1; \
             fail-closed: a cold/stale/poisoned posture cache reads as locked_out)",
            &[
                (
                    "state=\"nominal\"",
                    u64::from(matches!(snap.effective_posture, FleetPosture::Nominal)),
                ),
                (
                    "state=\"degraded\"",
                    u64::from(matches!(snap.effective_posture, FleetPosture::Degraded)),
                ),
                (
                    "state=\"locked_out\"",
                    u64::from(matches!(snap.effective_posture, FleetPosture::LockedOut)),
                ),
            ],
        );
        // #793 F8 — the fail-closed CAUSE, labeled (reason=stale|empty|poisoned;
        // the active cause is 1, all 0 when live). Prior single bit read 1 for
        // all three, so an alert could not tell a stale cache from an empty
        // (cold-standby) one from a poisoned lock. `sum()` > 0 == fail-closed.
        family(
            &mut out,
            "posture_cache_stale",
            "gauge",
            "Effective posture is fail-closed synthetic (not a live DAG verdict), \
             labeled by cause (reason=stale|empty|poisoned; the active cause is 1, \
             all 0 when live; sum()>0 means fail-closed)",
            &[
                (
                    "reason=\"stale\"",
                    u64::from(matches!(snap.stale_reason, PostureStaleReason::Stale)),
                ),
                (
                    "reason=\"empty\"",
                    u64::from(matches!(snap.stale_reason, PostureStaleReason::Empty)),
                ),
                (
                    "reason=\"poisoned\"",
                    u64::from(matches!(snap.stale_reason, PostureStaleReason::Poisoned)),
                ),
            ],
        );
        family(
            &mut out,
            "posture_generation",
            "gauge",
            "Monotonic posture generation from the cache (0 when cold)",
            &[("", snap.posture_generation)],
        );
        family(
            &mut out,
            "mode_active",
            "gauge",
            "1 when this instance is Active (accepting mutations), 0 for PassiveStandby",
            &[("", u64::from(snap.mode_active))],
        );

        // --- counters (accumulated events) ---
        family(
            &mut out,
            "posture_transitions_total",
            "counter",
            "Enforced-and-broadcast fleet posture transitions by target posture \
             (reconciles with the SSE stream; periodic cache refreshes are not \
             transitions; audit-committed-but-unenforced transitions are in the audit chain)",
            &[
                (
                    "posture=\"nominal\"",
                    self.transitions_nominal.load(Ordering::Relaxed),
                ),
                (
                    "posture=\"degraded\"",
                    self.transitions_degraded.load(Ordering::Relaxed),
                ),
                (
                    "posture=\"locked_out\"",
                    self.transitions_locked_out.load(Ordering::Relaxed),
                ),
            ],
        );
        family(
            &mut out,
            "gate_denials_total",
            "counter",
            "Commands dropped by the posture-routing gate (HTTP 503) by fail-closed reason",
            &[
                (
                    "reason=\"unknown_command\"",
                    self.denials_unknown_command.load(Ordering::Relaxed),
                ),
                (
                    "reason=\"posture_cache_empty\"",
                    self.denials_posture_cache_empty.load(Ordering::Relaxed),
                ),
                (
                    "reason=\"posture_cache_stale\"",
                    self.denials_posture_cache_stale.load(Ordering::Relaxed),
                ),
                (
                    "reason=\"locked_out\"",
                    self.denials_locked_out.load(Ordering::Relaxed),
                ),
                (
                    "reason=\"degraded_write_denied\"",
                    self.denials_degraded_write.load(Ordering::Relaxed),
                ),
                (
                    "reason=\"ha_fenced\"",
                    self.denials_ha_fenced.load(Ordering::Relaxed),
                ),
                (
                    "reason=\"ha_store_unavailable\"",
                    self.denials_ha_store_unavailable.load(Ordering::Relaxed),
                ),
            ],
        );
        family(
            &mut out,
            "ha_promotions_total",
            "counter",
            "Completed standby-to-Active promotions (HA failover) performed by this instance",
            &[("", self.ha_promotions.load(Ordering::Relaxed))],
        );
        // #793 F6 — force-promotion aborts (split-brain guard refused over a
        // live peer). An abort storm was previously invisible.
        family(
            &mut out,
            "ha_promotion_aborts_total",
            "counter",
            "Force-promotions refused by the split-brain guard because a peer \
             heartbeat was actively advancing (#1099) — an abort storm here \
             signals a misconfigured/contended failover",
            &[("", self.ha_promotion_aborts.load(Ordering::Relaxed))],
        );
        // #793 F6 — total scrapes served (a scraper that stops flat-lines this).
        family(
            &mut out,
            "metrics_scrapes_total",
            "counter",
            "Total /metrics scrapes served by this instance",
            &[("", self.metrics_scrapes.load(Ordering::Relaxed))],
        );
        // #1030 — audit-writer group commit (batching factor + fallbacks).
        family(
            &mut out,
            "audit_batch_commits_total",
            "counter",
            "Deny-arm audit-writer group commits (several queued audit rows in ONE \
             transaction) (#1030)",
            &[("", self.audit_batch_commits.load(Ordering::Relaxed))],
        );
        family(
            &mut out,
            "audit_batch_rows_total",
            "counter",
            "Audit rows written through audit-writer group commits (#1030); \
             rows/commits is the realised batching factor",
            &[("", self.audit_batch_rows.load(Ordering::Relaxed))],
        );
        family(
            &mut out,
            "audit_batch_fallbacks_total",
            "counter",
            "Audit-writer group commits whose transaction failed and were replayed \
             one row at a time (#1030) — MUST be 0 in a healthy deployment",
            &[("", self.audit_batch_fallbacks.load(Ordering::Relaxed))],
        );
        // #793 F6 — the inner Degraded/kinematic actuator gate's DenyBreach
        // denials by DenyCode. A bounded, fixed-cardinality family: one series
        // per code (0 until it first fires), so the ONE write admitted under
        // Degraded no longer produces unobservable denials.
        {
            use kirra_core::kinematics_contract::DenyCode;
            let mut samples: Vec<(String, u64)> = Vec::with_capacity(DenyCode::ALL.len());
            for code in DenyCode::ALL {
                samples.push((
                    format!("code=\"{}\"", code.reason()),
                    self.actuator_denials[code.index()].load(Ordering::Relaxed),
                ));
            }
            let _ = writeln!(
                out,
                "# HELP kirra_actuator_denials_total Inadmissible actuator commands rejected by \
                 the kinematic safety gate (enforce_actuator_safety_envelope DenyBreach) by DenyCode"
            );
            let _ = writeln!(out, "# TYPE kirra_actuator_denials_total counter");
            for (labels, val) in &samples {
                let _ = writeln!(
                    out,
                    "kirra_actuator_denials_total{{node_id=\"{node_id}\",{labels}}} {val}"
                );
            }
        }

        // --- drop / write-failure counters already accumulated on AppState ---
        family(
            &mut out,
            "audit_write_drops_total",
            "counter",
            "Kinematic-deny audit records dropped on a full/closed audit-writer \
             channel (A3) — MUST be 0 in a healthy deployment",
            &[("", snap.audit_write_drops)],
        );
        family(
            &mut out,
            "capture_drops_total",
            "counter",
            "Learning-capture records dropped on a full/closed capture channel (non-safety)",
            &[("", snap.capture_drops)],
        );
        family(
            &mut out,
            "post_incident_write_failures_total",
            "counter",
            "Post-incident forensic audit writes that could not be durably recorded (#104) \
             — MUST be 0 in a healthy deployment",
            &[("", snap.post_incident_write_failures)],
        );
        family(
            &mut out,
            "incident_durability_failures_total",
            "counter",
            "Incident-class posture transitions whose power-loss-durable (FULL-connection) \
             write failed and fell back to the checkpoint-bounded write (WS-0.3 / #772) — the \
             row is in the chain but not power-loss durable at write time; MUST be 0 when healthy",
            &[("", snap.incident_durability_failures)],
        );
        family(
            &mut out,
            "command_source_write_failures_total",
            "counter",
            "Command-source handoff audit writes that could not be durably recorded (#112) \
             — MUST be 0 in a healthy deployment",
            &[("", snap.command_source_write_failures)],
        );

        // --- latency histograms (WP-05) ---
        self.http_request_latency.append_prometheus(
            &mut out,
            "http_request_duration_seconds",
            "End-to-end verifier HTTP request latency (includes posture-gate \
             denials and load-shed 429s; recorded outside the verdict kernel)",
            node_id,
        );
        self.actuator_envelope_latency.append_prometheus(
            &mut out,
            "actuator_envelope_duration_seconds",
            "Actuator safety-envelope evaluation latency on the deployed HTTP \
             path (posture resolve + contract + verdict + body rewrite; \
             deployed-path observability, NOT a WCET claim)",
            node_id,
        );

        out
    }
}

/// WP-15 (MGA G-19) — render the cert-principal lifecycle census as a Prometheus
/// gauge family (`kirra_cert_principals{state="…"}`), appended to `/metrics`
/// best-effort (mirrors `ota_campaign::campaign_metrics_prometheus`). A store-time
/// gauge, not an accumulated counter: it reports the registry's shape at scrape
/// time, so `kirra_cert_principals{state="expired"}` and `{state="expiring_soon"}`
/// alert on lapsed/lapsing mTLS credentials. `node_id` is label-escaped here (the
/// caller passes the raw instance id).
#[must_use]
pub fn cert_expiry_prometheus(
    node_id: &str,
    summary: &kirra_persistence::CertExpirySummary,
) -> String {
    use std::fmt::Write as _;
    let node_id = escape_label_value(node_id);
    let mut out = String::with_capacity(512);
    let _ = writeln!(
        out,
        "# HELP kirra_cert_principals mTLS cert-principal registry census by lifecycle \
         state (state=active|revoked|expired|expiring_soon|no_expiry; expired/expiring \
         alert on lapsed/lapsing client certs)"
    );
    let _ = writeln!(out, "# TYPE kirra_cert_principals gauge");
    for (state, val) in [
        ("active", summary.active),
        ("revoked", summary.revoked),
        ("expired", summary.expired),
        ("expiring_soon", summary.expiring_soon),
        ("no_expiry", summary.no_expiry),
    ] {
        let _ = writeln!(
            out,
            "kirra_cert_principals{{node_id=\"{node_id}\",state=\"{state}\"}} {val}"
        );
    }
    let _ = writeln!(
        out,
        "# HELP kirra_cert_principals_total Registered mTLS cert principals"
    );
    let _ = writeln!(out, "# TYPE kirra_cert_principals_total gauge");
    let _ = writeln!(
        out,
        "kirra_cert_principals_total{{node_id=\"{node_id}\"}} {}",
        summary.total
    );
    out
}

pub struct LockFreeMetricsAggregator {
    pub total_processed_frames: AtomicU64,
    pub envelope_clamping_events: AtomicU64,
    pub rate_limiting_events: AtomicU64,
    pub authentication_failures: AtomicU64,
    pub tracking_jitter_violations: AtomicU64,
    pub trust_score: AtomicU64,
    pub active_worker_threads: AtomicU64,
}

impl Default for LockFreeMetricsAggregator {
    fn default() -> Self {
        Self::new()
    }
}

impl LockFreeMetricsAggregator {
    pub fn new() -> Self {
        Self {
            total_processed_frames: AtomicU64::new(0),
            envelope_clamping_events: AtomicU64::new(0),
            rate_limiting_events: AtomicU64::new(0),
            authentication_failures: AtomicU64::new(0),
            tracking_jitter_violations: AtomicU64::new(0),
            trust_score: AtomicU64::new(100),
            active_worker_threads: AtomicU64::new(0),
        }
    }

    pub fn format_prometheus_metrics(&self, node_id: &str) -> String {
        let mut out = String::new();
        let write_metric = |buffer: &mut String, name: &str, mtype: &str, desc: &str, val: u64| {
            buffer.push_str(&format!("# HELP kirra_{} {}\n", name, desc));
            buffer.push_str(&format!("# TYPE kirra_{} {}\n", name, mtype));
            buffer.push_str(&format!(
                "kirra_{}{{node_id=\"{}\"}} {}\n",
                name, node_id, val
            ));
        };

        write_metric(
            &mut out,
            "processed_frames_total",
            "counter",
            "Total Modbus TCP write frames evaluated",
            self.total_processed_frames.load(Ordering::Relaxed),
        );
        write_metric(
            &mut out,
            "envelope_clamping_events_total",
            "counter",
            "Total entries matching out-of-envelope parameters",
            self.envelope_clamping_events.load(Ordering::Relaxed),
        );
        write_metric(
            &mut out,
            "rate_limiting_events_total",
            "counter",
            "Total entries triggering acceleration constraints",
            self.rate_limiting_events.load(Ordering::Relaxed),
        );
        write_metric(
            &mut out,
            "authentication_failures_total",
            "counter",
            "Total failed administrative override sequences",
            self.authentication_failures.load(Ordering::Relaxed),
        );
        write_metric(
            &mut out,
            "jitter_violations_total",
            "counter",
            "Total times runtime loops missed jitter margins",
            self.tracking_jitter_violations.load(Ordering::Relaxed),
        );
        write_metric(
            &mut out,
            "trust_score",
            "gauge",
            "Active mathematical safety trust score boundary",
            self.trust_score.load(Ordering::Relaxed),
        );
        write_metric(
            &mut out,
            "active_worker_threads",
            "gauge",
            "Concurrent thread saturation within worker pools",
            self.active_worker_threads.load(Ordering::Relaxed),
        );

        out
    }
}

// ---------------------------------------------------------------------------
// WP-05 tests — the latency histogram.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod latency_histogram_tests {
    use super::*;

    #[test]
    fn buckets_are_cumulative_and_inf_equals_count() {
        let h = LatencyHistogram::default();
        h.record_micros(50); // <= 100
        h.record_micros(100); // boundary is inclusive: <= 100
        h.record_micros(900); // <= 1_000
        h.record_micros(2_000_000); // past the last bound → +Inf only

        let mut out = String::new();
        h.append_prometheus(&mut out, "t_seconds", "test", "n1");

        // Cumulative: le="0.0001" sees 2, le="0.001" sees 3, le="1" still 3.
        assert!(
            out.contains("kirra_t_seconds_bucket{node_id=\"n1\",le=\"0.0001\"} 2"),
            "{out}"
        );
        assert!(
            out.contains("kirra_t_seconds_bucket{node_id=\"n1\",le=\"0.001\"} 3"),
            "{out}"
        );
        assert!(
            out.contains("kirra_t_seconds_bucket{node_id=\"n1\",le=\"1\"} 3"),
            "{out}"
        );
        // +Inf carries every observation and equals _count.
        assert!(
            out.contains("kirra_t_seconds_bucket{node_id=\"n1\",le=\"+Inf\"} 4"),
            "{out}"
        );
        assert!(
            out.contains("kirra_t_seconds_count{node_id=\"n1\"} 4"),
            "{out}"
        );
        assert_eq!(h.observation_count(), 4);
    }

    #[test]
    fn sum_is_converted_to_seconds() {
        let h = LatencyHistogram::default();
        h.record_micros(500_000);
        h.record_micros(1_500_000);
        let mut out = String::new();
        h.append_prometheus(&mut out, "t_seconds", "test", "n1");
        assert!(
            out.contains("kirra_t_seconds_sum{node_id=\"n1\"} 2"),
            "{out}"
        );
    }

    #[test]
    fn histograms_ride_the_fleet_exposition() {
        let m = FleetSafetyMetrics::new();
        m.http_request_latency.record_micros(1_000);
        m.actuator_envelope_latency.record_micros(200);
        let snap = FleetMetricsSnapshot {
            effective_posture: FleetPosture::Nominal,
            stale_reason: PostureStaleReason::Live,
            posture_generation: 1,
            mode_active: true,
            audit_write_drops: 0,
            capture_drops: 0,
            post_incident_write_failures: 0,
            incident_durability_failures: 0,
            command_source_write_failures: 0,
        };
        let out = m.format_prometheus("node-1", &snap);
        assert!(
            out.contains("# TYPE kirra_http_request_duration_seconds histogram"),
            "{out}"
        );
        assert!(out.contains("kirra_http_request_duration_seconds_count{node_id=\"node-1\"} 1"));
        assert!(out.contains("# TYPE kirra_actuator_envelope_duration_seconds histogram"));
        assert!(
            out.contains("kirra_actuator_envelope_duration_seconds_count{node_id=\"node-1\"} 1")
        );
    }
}

// ---------------------------------------------------------------------------
// WS-0.5 tests — the fleet-safety exposition.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod fleet_metrics_tests {
    use super::*;

    fn snap(posture: FleetPosture, stale: bool) -> FleetMetricsSnapshot {
        FleetMetricsSnapshot {
            effective_posture: posture,
            stale_reason: if stale {
                PostureStaleReason::Stale
            } else {
                PostureStaleReason::Live
            },
            posture_generation: 7,
            mode_active: true,
            audit_write_drops: 11,
            capture_drops: 12,
            post_incident_write_failures: 13,
            incident_durability_failures: 15,
            command_source_write_failures: 14,
        }
    }

    /// Every fleet-safety family is present with a HELP + TYPE block and a
    /// node_id label — the shape a Prometheus scraper parses.
    #[test]
    fn exposition_contains_every_family_with_help_and_type() {
        let m = FleetSafetyMetrics::new();
        let text = m.format_prometheus("node-a", &snap(FleetPosture::Nominal, false));
        for family in [
            "fleet_posture",
            "posture_cache_stale",
            "posture_generation",
            "mode_active",
            "posture_transitions_total",
            "gate_denials_total",
            "ha_promotions_total",
            "ha_promotion_aborts_total",
            "metrics_scrapes_total",
            "actuator_denials_total",
            "audit_write_drops_total",
            "capture_drops_total",
            "post_incident_write_failures_total",
            "incident_durability_failures_total",
            "command_source_write_failures_total",
            "audit_batch_commits_total",
            "audit_batch_rows_total",
            "audit_batch_fallbacks_total",
        ] {
            assert!(
                text.contains(&format!("# HELP kirra_{family} ")),
                "missing HELP for kirra_{family}:\n{text}"
            );
            assert!(
                text.contains(&format!("# TYPE kirra_{family} ")),
                "missing TYPE for kirra_{family}:\n{text}"
            );
            assert!(
                text.contains(&format!("kirra_{family}{{node_id=\"node-a\"")),
                "missing sample line for kirra_{family}:\n{text}"
            );
        }
    }

    /// #793 F8 — posture is a state-set: exactly one `state=…` series is 1 for
    /// the effective posture, the others 0.
    #[test]
    fn posture_state_set_marks_exactly_one_state() {
        let m = FleetSafetyMetrics::new();
        for (posture, on, off1, off2) in [
            (FleetPosture::Nominal, "nominal", "degraded", "locked_out"),
            (FleetPosture::Degraded, "degraded", "nominal", "locked_out"),
            (FleetPosture::LockedOut, "locked_out", "nominal", "degraded"),
        ] {
            let text = m.format_prometheus("n", &snap(posture, false));
            assert!(
                text.contains(&format!(
                    "kirra_fleet_posture{{node_id=\"n\",state=\"{on}\"}} 1\n"
                )),
                "posture {posture:?}: state={on} must be 1:\n{text}"
            );
            for off in [off1, off2] {
                assert!(
                    text.contains(&format!(
                        "kirra_fleet_posture{{node_id=\"n\",state=\"{off}\"}} 0\n"
                    )),
                    "posture {posture:?}: state={off} must be 0:\n{text}"
                );
            }
            // No legacy value-encoded gauge survives (avg()/interpolation trap).
            assert!(
                !text.contains("kirra_fleet_posture{node_id=\"n\"} "),
                "the value-encoded posture gauge must be gone:\n{text}"
            );
        }
    }

    /// #793 F8 — the stale gauge is labeled by CAUSE; the active reason is 1,
    /// all reasons 0 when the posture is live.
    #[test]
    fn posture_cache_stale_is_labeled_by_cause() {
        let m = FleetSafetyMetrics::new();
        for (reason, label) in [
            (PostureStaleReason::Stale, "stale"),
            (PostureStaleReason::Empty, "empty"),
            (PostureStaleReason::Poisoned, "poisoned"),
        ] {
            let mut s = snap(FleetPosture::LockedOut, true);
            s.stale_reason = reason;
            let text = m.format_prometheus("n", &s);
            assert!(
                text.contains(&format!(
                    "kirra_posture_cache_stale{{node_id=\"n\",reason=\"{label}\"}} 1\n"
                )),
                "reason {label} must be 1:\n{text}"
            );
        }
        // Live → every stale cause reads 0 (sum() == 0 → not fail-closed).
        let live = m.format_prometheus("n", &snap(FleetPosture::Nominal, false));
        for label in ["stale", "empty", "poisoned"] {
            assert!(
                live.contains(&format!(
                    "kirra_posture_cache_stale{{node_id=\"n\",reason=\"{label}\"}} 0\n"
                )),
                "live: reason {label} must be 0:\n{live}"
            );
        }
    }

    /// #793 F7 — a store-unavailable actuator fence is a DISTINCT label from a
    /// real split-brain `ha_fenced`, so a flapping DB does not fire that alert.
    #[test]
    fn ha_store_unavailable_is_a_distinct_denial_label() {
        assert_eq!(
            GateDenialReason::HaStoreUnavailable.as_label(),
            "ha_store_unavailable"
        );
        assert_ne!(
            GateDenialReason::HaFenced.as_label(),
            GateDenialReason::HaStoreUnavailable.as_label()
        );
        let m = FleetSafetyMetrics::new();
        m.record_gate_denial(GateDenialReason::HaStoreUnavailable);
        m.record_gate_denial(GateDenialReason::HaFenced);
        let text = m.format_prometheus("n", &snap(FleetPosture::Nominal, false));
        assert!(
            text.contains(
                "kirra_gate_denials_total{node_id=\"n\",reason=\"ha_store_unavailable\"} 1\n"
            ),
            "{text}"
        );
        assert!(
            text.contains("kirra_gate_denials_total{node_id=\"n\",reason=\"ha_fenced\"} 1\n"),
            "{text}"
        );
    }

    /// #793 F6 — the inner actuator gate's DenyBreach denials are metric-visible
    /// per DenyCode; every code exposes a series (0 until it fires), and a
    /// recorded denial lands on exactly its code.
    #[test]
    fn actuator_denials_are_visible_per_deny_code() {
        use kirra_core::kinematics_contract::DenyCode;
        let m = FleetSafetyMetrics::new();
        m.record_actuator_denial(DenyCode::DegradedSpeedIncreaseDenied);
        m.record_actuator_denial(DenyCode::DegradedSpeedIncreaseDenied);
        m.record_actuator_denial(DenyCode::DegradedReinitiationDenied);
        assert_eq!(
            m.actuator_denial_count(DenyCode::DegradedSpeedIncreaseDenied),
            2
        );
        assert_eq!(
            m.actuator_denial_count(DenyCode::DegradedReinitiationDenied),
            1
        );
        assert_eq!(m.actuator_denial_count(DenyCode::NanInfLinearVelocity), 0);

        let text = m.format_prometheus("n", &snap(FleetPosture::Nominal, false));
        // Every code exposes a series (bounded cardinality, 0 until fired).
        for code in DenyCode::ALL {
            assert!(
                text.contains(&format!(
                    "kirra_actuator_denials_total{{node_id=\"n\",code=\"{}\"}} ",
                    code.reason()
                )),
                "missing series for {}:\n{text}",
                code.reason()
            );
        }
        assert!(text.contains("kirra_actuator_denials_total{node_id=\"n\",code=\"DEGRADED_SPEED_INCREASE_DENIED\"} 2\n"), "{text}");
    }

    /// #793 F6 — scrape and promotion-abort counters are exposed and countable.
    #[test]
    fn scrapes_and_promotion_aborts_are_counted() {
        let m = FleetSafetyMetrics::new();
        m.record_metrics_scrape();
        m.record_metrics_scrape();
        m.record_ha_promotion_abort();
        assert_eq!(m.metrics_scrape_count(), 2);
        assert_eq!(m.ha_promotion_abort_count(), 1);
        let text = m.format_prometheus("n", &snap(FleetPosture::Nominal, false));
        assert!(
            text.contains("kirra_metrics_scrapes_total{node_id=\"n\"} 2\n"),
            "{text}"
        );
        assert!(
            text.contains("kirra_ha_promotion_aborts_total{node_id=\"n\"} 1\n"),
            "{text}"
        );
    }

    /// Recorded events land on exactly the right labeled sample.
    #[test]
    fn recorded_events_render_on_the_right_labels() {
        let m = FleetSafetyMetrics::new();
        m.record_transition(&FleetPosture::Degraded);
        m.record_transition(&FleetPosture::Degraded);
        m.record_transition(&FleetPosture::LockedOut);
        m.record_gate_denial(GateDenialReason::PostureCacheStale);
        m.record_gate_denial(GateDenialReason::LockedOut);
        m.record_gate_denial(GateDenialReason::LockedOut);
        m.record_gate_denial(GateDenialReason::LockedOut);
        m.record_ha_promotion();
        m.record_audit_batch_commit(3);
        m.record_audit_batch_commit(4);
        m.record_audit_batch_fallback();

        let text = m.format_prometheus("n", &snap(FleetPosture::Nominal, false));
        for expected in [
            "kirra_posture_transitions_total{node_id=\"n\",posture=\"nominal\"} 0\n",
            "kirra_posture_transitions_total{node_id=\"n\",posture=\"degraded\"} 2\n",
            "kirra_posture_transitions_total{node_id=\"n\",posture=\"locked_out\"} 1\n",
            "kirra_gate_denials_total{node_id=\"n\",reason=\"posture_cache_stale\"} 1\n",
            "kirra_gate_denials_total{node_id=\"n\",reason=\"locked_out\"} 3\n",
            "kirra_gate_denials_total{node_id=\"n\",reason=\"unknown_command\"} 0\n",
            "kirra_ha_promotions_total{node_id=\"n\"} 1\n",
            "kirra_audit_write_drops_total{node_id=\"n\"} 11\n",
            "kirra_capture_drops_total{node_id=\"n\"} 12\n",
            "kirra_post_incident_write_failures_total{node_id=\"n\"} 13\n",
            "kirra_incident_durability_failures_total{node_id=\"n\"} 15\n",
            "kirra_command_source_write_failures_total{node_id=\"n\"} 14\n",
            "kirra_audit_batch_commits_total{node_id=\"n\"} 2\n",
            "kirra_audit_batch_rows_total{node_id=\"n\"} 7\n",
            "kirra_audit_batch_fallbacks_total{node_id=\"n\"} 1\n",
        ] {
            assert!(
                text.contains(expected),
                "missing exact sample {expected:?} in:\n{text}"
            );
        }
    }

    /// A node_id carrying label-breaking characters (`"`, `\`, newline) is
    /// escaped per the text-format rules, so an odd/hostile instance id can
    /// neither corrupt the exposition nor inject extra samples.
    #[test]
    fn node_id_is_escaped_in_label_values() {
        let m = FleetSafetyMetrics::new();
        let text = m.format_prometheus(
            "bad\"id\\with\nnewline",
            &snap(FleetPosture::Nominal, false),
        );
        // #793 F8: fleet_posture is a state-set — the escaped node_id must
        // appear on a labeled series (here the degraded state, 0 for Nominal).
        assert!(
            text.contains(
                "kirra_fleet_posture{node_id=\"bad\\\"id\\\\with\\nnewline\",state=\"degraded\"} 0\n"
            ),
            "node_id must be escaped for the quoted label value; got:\n{text}"
        );
        // No raw newline may survive inside a sample line (it would split
        // the sample and inject a bogus line).
        assert!(
            !text.lines().any(|l| l.starts_with("newline")),
            "a raw newline in node_id must not split a sample line:\n{text}"
        );
    }

    /// WP-15 (MGA G-19) — the cert-expiry census renders one gauge sample per
    /// lifecycle state plus a total, with escaped node_id.
    #[test]
    fn cert_expiry_exposition_has_every_state_and_total() {
        use kirra_persistence::CertExpirySummary;
        let summary = CertExpirySummary {
            total: 5,
            active: 3,
            revoked: 1,
            expired: 1,
            expiring_soon: 2,
            no_expiry: 1,
        };
        let text = super::cert_expiry_prometheus("node-a", &summary);
        assert!(
            text.contains("# TYPE kirra_cert_principals gauge"),
            "{text}"
        );
        for (state, val) in [
            ("active", 3),
            ("revoked", 1),
            ("expired", 1),
            ("expiring_soon", 2),
            ("no_expiry", 1),
        ] {
            assert!(
                text.contains(&format!(
                    "kirra_cert_principals{{node_id=\"node-a\",state=\"{state}\"}} {val}\n"
                )),
                "missing state={state}:\n{text}"
            );
        }
        assert!(
            text.contains("kirra_cert_principals_total{node_id=\"node-a\"} 5\n"),
            "{text}"
        );
    }

    #[test]
    fn cert_expiry_exposition_escapes_node_id() {
        use kirra_persistence::CertExpirySummary;
        let text = super::cert_expiry_prometheus("bad\"id\nx", &CertExpirySummary::default());
        assert!(
            text.contains("node_id=\"bad\\\"id\\nx\""),
            "node_id must be escaped:\n{text}"
        );
        assert!(
            !text.lines().any(|l| l.starts_with("x\"")),
            "no raw newline splits a line:\n{text}"
        );
    }

    /// Label values are the stable snake_case codes (renaming one breaks
    /// every dashboard/alert built on it — pin the vocabulary).
    #[test]
    fn gate_denial_labels_are_pinned() {
        assert_eq!(
            GateDenialReason::UnknownCommand.as_label(),
            "unknown_command"
        );
        assert_eq!(
            GateDenialReason::PostureCacheEmpty.as_label(),
            "posture_cache_empty"
        );
        assert_eq!(
            GateDenialReason::PostureCacheStale.as_label(),
            "posture_cache_stale"
        );
        assert_eq!(GateDenialReason::LockedOut.as_label(), "locked_out");
        assert_eq!(
            GateDenialReason::DegradedWriteDenied.as_label(),
            "degraded_write_denied"
        );
        assert_eq!(GateDenialReason::HaFenced.as_label(), "ha_fenced");
        assert_eq!(
            GateDenialReason::HaStoreUnavailable.as_label(),
            "ha_store_unavailable"
        );
    }
}
