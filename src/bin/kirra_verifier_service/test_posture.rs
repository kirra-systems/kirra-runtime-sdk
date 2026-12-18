//! #1226 — test-only posture-freshness fixtures for the verifier-service suite.

/// #1226 — staleness window for test fixtures that seed a FRESH posture and then
/// drive handlers against it. The production 5 s TTL is a wall-clock window: a
/// test that seeds at `now_ms()` and is descheduled for >= 5 s (a loaded host, a
/// VM stall, a forward clock step) reads its own seed as stale and fails closed,
/// which is correct gate behaviour but a false test failure. 30 s keeps every
/// deliberately-stale fixture (all aged 60 s) stale. Tests that exercise the TTL
/// boundary itself must keep setting it explicitly.
#[cfg(test)]
pub(crate) const TEST_POSTURE_TTL_MS: u64 = 30_000;

/// Applies [`TEST_POSTURE_TTL_MS`] to a seeded entry's OWN `ttl_ms` (read by the
/// outer routing gate) — pair with `ServiceState::with_posture_cache_ttl_ms`
/// (read by `gate_posture`, the actuator envelope, `/metrics` and the feed).
#[cfg(test)]
pub(crate) fn with_test_ttl(
    entry: Option<kirra_verifier::posture_cache::CachedFleetPosture>,
) -> Option<kirra_verifier::posture_cache::CachedFleetPosture> {
    entry.map(|mut c| {
        c.ttl_ms = TEST_POSTURE_TTL_MS;
        c
    })
}
