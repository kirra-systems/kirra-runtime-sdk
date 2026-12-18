// src/verifier_store/posture.rs
// posture domain — split from verifier_store.rs (pure move).

use super::*;

/// #792 F5 — bounded retry budget for the INCIDENT-CLASS durable posture
/// write under `SQLITE_BUSY`/`SQLITE_LOCKED` contention (an HA peer write or
/// a `RESTART`/`TRUNCATE` checkpoint holding the writer lock past the 250 ms
/// `busy_timeout`). The write retries up to this many times, sleeping
/// [`DURABLE_BUSY_BACKOFF`] between attempts, BEFORE declaring the durability
/// degradation (the caller's `incident_durability_failures` counter + the
/// NORMAL-connection fallback, #772 F3). Retries fire ONLY on busy-class
/// errors ([`is_busy_error`]) — an I/O or corruption error is never worth a
/// blind replay.
///
/// OPERABILITY numbers, not safety numbers (the issue's "3×250 ms" sketch):
/// worst case adds `3 × (250 ms busy_timeout + 250 ms backoff)` = 1.5 s to
/// one incident-class write — well inside `PROMOTION_TIMEOUT_MS` (10 s), and
/// on a path that is rare by construction (posture TRANSITIONS only, never
/// the 20 Hz refresh traffic). The transition itself is NEVER suppressed by
/// this loop: exhaustion falls through to the existing count-and-fallback.
pub const DURABLE_BUSY_RETRIES: u32 = 3;
/// Backoff between busy retries — one full `busy_timeout` quantum, so a
/// checkpoint that just missed the window gets a real chance to finish.
pub const DURABLE_BUSY_BACKOFF: std::time::Duration = std::time::Duration::from_millis(250);

/// Is this rusqlite error the transient writer-contention class
/// (`SQLITE_BUSY` / `SQLITE_LOCKED`) that a bounded retry may clear (#792 F5)?
/// Everything else (I/O, corruption, constraint) is terminal for the attempt.
#[must_use]
pub fn is_busy_error(e: &rusqlite::Error) -> bool {
    matches!(
        e,
        rusqlite::Error::SqliteFailure(inner, _)
            if matches!(
                inner.code,
                rusqlite::ffi::ErrorCode::DatabaseBusy | rusqlite::ffi::ErrorCode::DatabaseLocked
            )
    )
}

/// One un-stamped chained posture event, borrowed — an element of a #1030
/// group commit ([`VerifierStore::save_posture_events_chained_batch`]). Field
/// meanings are exactly the arguments of
/// [`VerifierStore::save_posture_event_chained`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChainedPostureEvent<'a> {
    pub node_id: &'a str,
    pub event_type: &'a str,
    pub posture_json: &'a str,
    pub reason: Option<&'a str>,
    pub created_at_ms: u64,
}

impl VerifierStore {
    /// Plain (non-chained) posture-event insert. **TEST-ONLY** — gated
    /// `#[cfg(test)]` after the audit-chain-bypass fix so production code
    /// cannot reintroduce a write that misses the SHA-256 hash chain.
    /// Production writes go through `save_posture_event_chained` exclusively.
    #[cfg(any(test, feature = "test-support"))]
    pub fn save_posture_event(
        &self,
        node_id: &str,
        event_type: &str,
        posture_json: &str,
        reason: Option<&str>,
        created_at_ms: u64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO posture_events
             (node_id, event_type, posture_json, reason, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                node_id,
                event_type,
                posture_json,
                reason,
                created_at_ms as i64
            ],
        )?;
        Ok(())
    }

    pub fn load_node_history(&self, node_id: &str) -> Result<Vec<serde_json::Value>> {
        let mut stmt = self.conn.prepare(
            "SELECT event_type, posture_json, reason, created_at_ms
             FROM posture_events
             WHERE node_id = ?1
             ORDER BY created_at_ms DESC",
        )?;

        let rows = stmt.query_map(params![node_id], |row| {
            let event_type: String = row.get(0)?;
            let posture_json: String = row.get(1)?;
            let reason: Option<String> = row.get(2)?;
            let created_at_ms: i64 = row.get(3)?;

            let posture: serde_json::Value =
                serde_json::from_str(&posture_json).unwrap_or(serde_json::Value::Null);

            Ok(serde_json::json!({
                "event_type": event_type,
                "posture": posture,
                "reason": reason,
                "created_at_ms": created_at_ms as u64,
            }))
        })?;

        rows.collect()
    }

    pub fn count_recent_posture_events(&self, node_id: &str, since_ms: u64) -> Result<u64> {
        self.conn.query_row(
            "SELECT COUNT(*) FROM posture_events
             WHERE node_id = ?1 AND created_at_ms >= ?2",
            params![node_id, since_ms as i64],
            |row| {
                let n: i64 = row.get(0)?;
                Ok(n as u64)
            },
        )
    }

    /// #396 console analytics — posture-transition rows since `since_ms`, each
    /// carrying its `posture_json` (the resulting `FleetPosture`) and the row
    /// timestamp. The handler buckets these client-side over the window. Pure
    /// read; no new data class. Returns `(created_at_ms, posture_json)` ASC.
    pub fn load_posture_events_since(&self, since_ms: u64) -> Result<Vec<(u64, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT created_at_ms, posture_json FROM posture_events
             WHERE created_at_ms >= ?1
             ORDER BY created_at_ms ASC",
        )?;
        let rows = stmt.query_map(params![since_ms as i64], |row| {
            Ok((row.get::<_, i64>(0)? as u64, row.get::<_, String>(1)?))
        })?;
        rows.collect()
    }

    /// #396 console analytics — per-node posture-event counts since `since_ms`,
    /// the "flapping" leaderboard input. `(node_id, count)` DESC by count.
    pub fn count_posture_events_by_node_since(&self, since_ms: u64) -> Result<Vec<(String, u64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT node_id, COUNT(*) AS c FROM posture_events
             WHERE created_at_ms >= ?1
             GROUP BY node_id
             ORDER BY c DESC",
        )?;
        let rows = stmt.query_map(params![since_ms as i64], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
        })?;
        rows.collect()
    }

    pub fn load_all_posture_events(&self) -> Result<Vec<serde_json::Value>> {
        let mut stmt = self.conn.prepare(
            "SELECT node_id, event_type, posture_json, reason, created_at_ms
             FROM posture_events
             ORDER BY created_at_ms ASC",
        )?;

        let rows = stmt.query_map([], |row| {
            let node_id: String = row.get(0)?;
            let event_type: String = row.get(1)?;
            let posture_json: String = row.get(2)?;
            let reason: Option<String> = row.get(3)?;
            let created_at_ms: i64 = row.get(4)?;

            let posture: serde_json::Value =
                serde_json::from_str(&posture_json).unwrap_or(serde_json::Value::Null);

            Ok(serde_json::json!({
                "node_id": node_id,
                "event_type": event_type,
                "posture": posture,
                "reason": reason,
                "created_at_ms": created_at_ms as u64,
            }))
        })?;

        rows.collect()
    }

    /// Stages ONE posture row + its chained audit append into a caller-owned
    /// transaction (no commit). The single source of truth for the row shape,
    /// shared by the one-row [`Self::write_posture_event_chained_tx`] and the
    /// #1030 group-commit [`Self::save_posture_events_chained_batch`], so the two
    /// paths cannot drift. The audit append reads its predecessor INSIDE `tx`, so
    /// successive stagings in one transaction chain onto each other exactly as
    /// successive one-row transactions would.
    #[allow(clippy::too_many_arguments)] // faithful pass-through of the write's columns
    fn stage_posture_event_chained(
        tx: &rusqlite::Transaction<'_>,
        appender: &dyn AuditAppender,
        node_id: &str,
        event_type: &str,
        posture_json: &str,
        reason: Option<&str>,
        created_at_ms: u64,
    ) -> Result<()> {
        tx.execute(
            "INSERT INTO posture_events
             (node_id, event_type, posture_json, reason, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                node_id,
                event_type,
                posture_json,
                reason,
                created_at_ms as i64
            ],
        )?;
        appender.append_within(tx, event_type, posture_json, created_at_ms as i64)
    }

    /// #1030 — GROUP COMMIT of several un-stamped chained posture events in ONE
    /// `Immediate` transaction on the NORMAL connection (checkpoint-bounded
    /// durability, the same tier as [`Self::save_posture_event_chained`]).
    ///
    /// Each event is still its OWN posture row + its OWN signed, hash-chained
    /// audit entry, staged in slice order; the resulting chain bytes are
    /// identical to calling [`Self::save_posture_event_chained`] once per event in
    /// the same order — only the number of commits changes (N → 1).
    ///
    /// ALL-OR-NOTHING: any error aborts the whole transaction and NOTHING from the
    /// batch lands (no partial chain). The caller decides the recovery policy
    /// (the deny-arm audit writer falls back to one-row writes so one bad row
    /// cannot take its neighbours down). An empty slice is a no-op and opens no
    /// transaction. Deliberately NO generation stamp: stamped posture-engine
    /// writes carry a per-row high-water (#771 F2) and stay one-row.
    pub fn save_posture_events_chained_batch(
        &mut self,
        events: &[ChainedPostureEvent<'_>],
    ) -> Result<()> {
        Self::write_posture_events_batch_tx(
            &mut self.conn,
            &ChainedAuditAppender {
                signing_key: self.signing_key.as_ref(),
            },
            events,
        )
    }

    /// Body of [`Self::save_posture_events_chained_batch`] over an injected
    /// appender (the same seam as the one-row path), so the all-or-nothing
    /// rollback can be proven with an appender that faults mid-batch.
    pub(crate) fn write_posture_events_batch_tx(
        conn: &mut Connection,
        appender: &dyn AuditAppender,
        events: &[ChainedPostureEvent<'_>],
    ) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        let tx = Self::audit_tx(conn)?; // #685: Immediate — non-forking audit append
        for ev in events {
            Self::stage_posture_event_chained(
                &tx,
                appender,
                ev.node_id,
                ev.event_type,
                ev.posture_json,
                ev.reason,
                ev.created_at_ms,
            )?;
        }
        tx.commit()
    }

    /// Shared body of every chained posture-event write. Runs the posture-row
    /// INSERT, the injected audit append (via the `AuditAppender` seam), and (when
    /// `generation` is `Some`) the monotonic high-water UPSERT in ONE `Immediate`
    /// transaction on the GIVEN connection. Callers pass either the NORMAL `conn`
    /// (checkpoint-bounded durability, INV-12 throughput path) or the FULL
    /// `durable_conn` (per-commit fsync — hard-power-loss durable at write time,
    /// #772 F2). Threading the connection + appender as params keeps the durable and
    /// normal variants a single source of truth so they cannot drift.
    ///
    /// Returns whether the high-water ADVANCED (`false` when `generation` is
    /// `None`, or when the monotonic guard rejected a stale/equal generation).
    #[allow(clippy::too_many_arguments)] // faithful pass-through of the write's columns
    fn write_posture_event_chained_tx(
        conn: &mut Connection,
        // ADR-0035 Addendum A, Stage 2.5 step 1: the audit append now goes through
        // an INJECTED `AuditAppender` instead of a direct `AuditChainLinker` +
        // signing-key call. The store still owns the transaction (`tx` below), so
        // the posture row and the audit append stay all-or-nothing — the appender
        // only stages its rows into `tx`; this method's `tx.commit()` is what makes
        // them atomic. The production caller injects `ChainedAuditAppender`, so the
        // audit-chain bytes are byte-identical to the prior direct call.
        appender: &dyn AuditAppender,
        node_id: &str,
        event_type: &str,
        posture_json: &str,
        reason: Option<&str>,
        created_at_ms: u64,
        // #791 I1: the engine stamp `(generation, epoch)` — `None` for
        // un-stamped events (the plain `save_posture_event_chained` path).
        stamp: Option<(u64, u64)>,
    ) -> Result<bool> {
        let tx = Self::audit_tx(conn)?; // #685: Immediate — non-forking audit append
        Self::stage_posture_event_chained(
            &tx,
            appender,
            node_id,
            event_type,
            posture_json,
            reason,
            created_at_ms,
        )?;
        let advanced = match stamp {
            Some((g, epoch)) => {
                // Monotonic max-write — identical guard to `save_last_generation`,
                // but in THIS transaction so the stamp and its high-water commit
                // together (#771 F2).
                let changed = tx.execute(
                    "INSERT INTO posture_engine_state (key, value)
                     VALUES ('last_generation', ?1)
                     ON CONFLICT(key) DO UPDATE SET value = ?1
                     WHERE CAST(?1 AS INTEGER) > CAST(value AS INTEGER)",
                    params![g.to_string()],
                )?;
                // #791 I1 — record the HA epoch the high-water was last advanced
                // under, in the SAME transaction, with the same monotonic-max
                // guard. DIAGNOSTIC/forward-compat only: the epoch's durable
                // authority remains the `ha_state` row (single authority — this
                // copy never seeds the fence), and the generation guard above
                // deliberately stays generation-monotonic (a per-epoch floor
                // reset stays dormant while boot-seeding makes the counter
                // restart-monotonic; see ADR-0037 §5).
                tx.execute(
                    "INSERT INTO posture_engine_state (key, value)
                     VALUES ('last_epoch', ?1)
                     ON CONFLICT(key) DO UPDATE SET value = ?1
                     WHERE CAST(?1 AS INTEGER) > CAST(value AS INTEGER)",
                    params![epoch.to_string()],
                )?;
                changed > 0
            }
            None => false,
        };
        tx.commit()?;
        Ok(advanced)
    }

    /// Audit-chained posture-event insert. **All production posture-event
    /// writes MUST go through this (or a `_chained*` sibling)**; the non-chained
    /// inserter is `#[cfg(test)]`-only so events cannot bypass the audit chain.
    /// Writes the posture row and its `AuditChainLinker` entry in one transaction
    /// on the NORMAL connection (checkpoint-bounded durability).
    pub fn save_posture_event_chained(
        &mut self,
        node_id: &str,
        event_type: &str,
        posture_json: &str,
        reason: Option<&str>,
        created_at_ms: u64,
    ) -> Result<()> {
        // Disjoint field borrows: the tx borrows `self.conn`, the append reads
        // `self.signing_key` — different fields, so both live at once.
        Self::write_posture_event_chained_tx(
            &mut self.conn,
            &ChainedAuditAppender {
                signing_key: self.signing_key.as_ref(),
            },
            node_id,
            event_type,
            posture_json,
            reason,
            created_at_ms,
            None,
        )?;
        Ok(())
    }

    /// Like [`Self::save_posture_event_chained`], but ALSO advances the
    /// generation high-water in the SAME transaction (#771 F2). Folding the
    /// stamp and its high-water into one commit closes the cross-restart crash
    /// window the separate two-write path left open: a hard kill between the
    /// audit-event commit and the high-water UPSERT re-seeded from a STALE
    /// high-water on restart, so the durable audit chain could hold two events
    /// stamped with the same generation, or an already-broadcast generation
    /// could be re-issued. With one transaction the event and its high-water
    /// are all-or-nothing: a failed commit lands neither, and the caller (which
    /// gates cache/broadcast on success) fails closed.
    ///
    /// Returns whether the high-water ADVANCED (`true`) or the monotonic guard
    /// rejected `generation` as stale/equal (`false`, a benign concurrent-recalc
    /// race); either way the posture event + audit append committed.
    ///
    /// FAIL-CLOSED (#771 F4): a `generation` outside the storable INTEGER domain
    /// (`>= i64::MAX`) is rejected BEFORE the transaction — SQLite's
    /// `CAST(value AS INTEGER)` saturates at `i64::MAX`, so storing such a value
    /// would silently corrupt the monotonic guard itself. The whole write errors.
    #[allow(clippy::too_many_arguments)] // the (generation, epoch) stamp pushed this to 8
    pub fn save_posture_event_chained_with_generation(
        &mut self,
        node_id: &str,
        event_type: &str,
        posture_json: &str,
        reason: Option<&str>,
        created_at_ms: u64,
        generation: u64,
        epoch: u64,
    ) -> Result<bool> {
        // #771 F4 fail-closed domain guard — applied to BOTH stamp components
        // (the epoch rides the same CAST-guarded INTEGER upsert).
        if generation >= i64::MAX as u64 || epoch >= i64::MAX as u64 {
            return Err(rusqlite::Error::IntegralValueOutOfRange(0, i64::MAX));
        }
        Self::write_posture_event_chained_tx(
            &mut self.conn,
            &ChainedAuditAppender {
                signing_key: self.signing_key.as_ref(),
            },
            node_id,
            event_type,
            posture_json,
            reason,
            created_at_ms,
            Some((generation, epoch)),
        )
    }

    /// INCIDENT-CLASS durable variant of [`Self::save_posture_event_chained`]
    /// (#772 F2). Writes the row + audit link on the `synchronous=FULL`
    /// connection, so the COMMIT ITSELF fsyncs the WAL: the forensic row is
    /// hard-power-loss durable at write time, atomically, with no separate marker
    /// and no cross-connection piggyback inference. Use for post-incident forensic
    /// rows — never for the 20 Hz `POSTURE_CACHE_REFRESHED` traffic (INV-12
    /// throughput). On an in-memory store `durable_conn` is absent and this rides
    /// the main connection (semantics preserved for tests).
    pub fn save_posture_event_chained_durable(
        &mut self,
        node_id: &str,
        event_type: &str,
        posture_json: &str,
        reason: Option<&str>,
        created_at_ms: u64,
    ) -> Result<()> {
        #[cfg(any(test, feature = "test-support"))]
        {
            self.durable_posture_writes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self
                .fail_durable_posture_writes
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(Self::injected_durable_fault());
            }
        }
        // Disjoint field borrows: `durable_conn`/`conn` for the tx, `signing_key`
        // for the append; the retry counters are separate atomic fields.
        let conn = self.durable_conn.as_mut().unwrap_or(&mut self.conn);
        let mut attempt = 0u32;
        loop {
            // #792 F5 test seam: consume one injected busy-class fault per
            // ATTEMPT (inside the loop, so the retry path itself is testable
            // deterministically — no timing-sensitive lock juggling).
            #[cfg(any(test, feature = "test-support"))]
            let result = if Self::take_injected_busy(&self.injected_busy_faults) {
                Err(Self::injected_busy_fault())
            } else {
                Self::write_posture_event_chained_tx(
                    conn,
                    &ChainedAuditAppender {
                        signing_key: self.signing_key.as_ref(),
                    },
                    node_id,
                    event_type,
                    posture_json,
                    reason,
                    created_at_ms,
                    None,
                )
            };
            #[cfg(not(any(test, feature = "test-support")))]
            let result = Self::write_posture_event_chained_tx(
                conn,
                &ChainedAuditAppender {
                    signing_key: self.signing_key.as_ref(),
                },
                node_id,
                event_type,
                posture_json,
                reason,
                created_at_ms,
                None,
            );
            match result {
                // #792 F5: bounded busy retry BEFORE the caller declares the
                // durability degradation. Busy-class only; everything else is
                // terminal for this attempt.
                Err(ref e) if is_busy_error(e) && attempt < DURABLE_BUSY_RETRIES => {
                    attempt += 1;
                    #[cfg(any(test, feature = "test-support"))]
                    self.durable_busy_retries
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    std::thread::sleep(DURABLE_BUSY_BACKOFF);
                }
                other => {
                    other?;
                    return Ok(());
                }
            }
        }
    }

    /// INCIDENT-CLASS durable variant of
    /// [`Self::save_posture_event_chained_with_generation`] (#772 F2). Folds the
    /// posture row, audit link, AND generation high-water into one transaction on
    /// the `synchronous=FULL` connection — the atomic, evidence-grade replacement
    /// for the prior "NORMAL-commit then separate `fsync_wal_durable` marker"
    /// two-step (which left a crash window and rested on emergent whole-inode
    /// fsync semantics rather than a documented per-write guarantee). Use for a
    /// posture TRANSITION. Same `>= i64::MAX` fail-closed guard as the normal
    /// variant.
    #[allow(clippy::too_many_arguments)] // the (generation, epoch) stamp pushed this to 8
    pub fn save_posture_event_chained_with_generation_durable(
        &mut self,
        node_id: &str,
        event_type: &str,
        posture_json: &str,
        reason: Option<&str>,
        created_at_ms: u64,
        generation: u64,
        epoch: u64,
    ) -> Result<bool> {
        if generation >= i64::MAX as u64 || epoch >= i64::MAX as u64 {
            return Err(rusqlite::Error::IntegralValueOutOfRange(0, i64::MAX));
        }
        #[cfg(any(test, feature = "test-support"))]
        {
            self.durable_posture_writes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self
                .fail_durable_posture_writes
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(Self::injected_durable_fault());
            }
        }
        let conn = self.durable_conn.as_mut().unwrap_or(&mut self.conn);
        let mut attempt = 0u32;
        loop {
            #[cfg(any(test, feature = "test-support"))]
            let result = if Self::take_injected_busy(&self.injected_busy_faults) {
                Err(Self::injected_busy_fault())
            } else {
                Self::write_posture_event_chained_tx(
                    conn,
                    &ChainedAuditAppender {
                        signing_key: self.signing_key.as_ref(),
                    },
                    node_id,
                    event_type,
                    posture_json,
                    reason,
                    created_at_ms,
                    Some((generation, epoch)),
                )
            };
            #[cfg(not(any(test, feature = "test-support")))]
            let result = Self::write_posture_event_chained_tx(
                conn,
                &ChainedAuditAppender {
                    signing_key: self.signing_key.as_ref(),
                },
                node_id,
                event_type,
                posture_json,
                reason,
                created_at_ms,
                Some((generation, epoch)),
            );
            match result {
                // #792 F5: bounded busy retry — see save_posture_event_chained_durable.
                Err(ref e) if is_busy_error(e) && attempt < DURABLE_BUSY_RETRIES => {
                    attempt += 1;
                    #[cfg(any(test, feature = "test-support"))]
                    self.durable_busy_retries
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    std::thread::sleep(DURABLE_BUSY_BACKOFF);
                }
                other => return other,
            }
        }
    }

    /// TEST-ONLY (#792 F5): consume one injected busy-class fault, if any are
    /// armed. Free function over the field (not `&self`) so the call is legal
    /// while `durable_conn` is mutably borrowed (disjoint-field discipline).
    #[cfg(any(test, feature = "test-support"))]
    fn take_injected_busy(faults: &std::sync::atomic::AtomicU64) -> bool {
        faults
            .fetch_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |n| n.checked_sub(1),
            )
            .is_ok()
    }

    /// TEST-ONLY (#792 F5): the busy-class error the injection seam yields —
    /// classified by [`is_busy_error`] exactly as a real `SQLITE_BUSY` is.
    #[cfg(any(test, feature = "test-support"))]
    fn injected_busy_fault() -> rusqlite::Error {
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some("injected busy fault (#792 F5 test)".into()),
        )
    }

    /// TEST-ONLY (#792 F5): arm `n` injected busy-class faults — each durable
    /// write ATTEMPT (initial or retry) consumes one, so `n ≤ DURABLE_BUSY_RETRIES`
    /// exercises retry-then-succeed and `n > DURABLE_BUSY_RETRIES` exercises
    /// exhaustion-then-degradation.
    #[cfg(any(test, feature = "test-support"))]
    pub fn inject_durable_busy_faults(&self, n: u64) {
        self.injected_busy_faults
            .store(n, std::sync::atomic::Ordering::SeqCst);
    }

    /// TEST-ONLY (#792 F5): how many busy retries the durable posture writes
    /// have performed.
    #[cfg(any(test, feature = "test-support"))]
    pub fn durable_busy_retry_count(&self) -> u64 {
        self.durable_busy_retries
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// TEST-ONLY (#772 F6): how many incident-class durable posture-event writes
    /// this store has performed. The gating test asserts a TRANSITION bumps this
    /// and a `POSTURE_CACHE_REFRESHED` does not.
    #[cfg(any(test, feature = "test-support"))]
    pub fn durable_posture_write_count(&self) -> u64 {
        self.durable_posture_writes
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// TEST-ONLY (#772 F3): force the durable posture-event writes to fail at
    /// entry (no DB touch), so the recalc's fall-back-to-NORMAL-write path can be
    /// exercised without a real fsync/BUSY fault.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_fail_durable_posture_writes(&self, fail: bool) {
        self.fail_durable_posture_writes
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(any(test, feature = "test-support"))]
    fn injected_durable_fault() -> rusqlite::Error {
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR),
            Some("injected durable-write fault (#772 F3 test)".into()),
        )
    }

    pub fn load_last_generation(&self) -> Result<u64> {
        match self.conn.query_row(
            "SELECT value FROM posture_engine_state WHERE key = 'last_generation'",
            [],
            |row| row.get::<_, String>(0),
        ) {
            // FAIL-CLOSED parse (#771 review): a present-but-non-numeric value is
            // CORRUPTION, not a fresh store. The prior `unwrap_or(0)` read it as
            // "no history", silently reintroducing the restart time-reversal the
            // boot init exists to prevent. Only a genuinely absent row is 0.
            Ok(s) => {
                let parsed = s.parse::<u64>().map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?;
                // #771 F4: a numeric-but-out-of-domain value (`>= i64::MAX`) is
                // ALSO corruption, not a valid high-water. It parses cleanly but
                // (a) `init_generation_from_store` would compute `last + 1` — a
                // release-build wraparound to 0 with overflow-checks off, silently
                // failing OPEN to the very restart time-reversal this guard exists
                // to prevent; and (b) it breaks the store's own `CAST(value AS
                // INTEGER)` monotonic guard (SQLite saturates at i64::MAX). Reject
                // it fail-closed, exactly like the non-numeric case.
                if parsed >= i64::MAX as u64 {
                    return Err(rusqlite::Error::IntegralValueOutOfRange(0, i64::MAX));
                }
                Ok(parsed)
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(0),
            Err(e) => Err(e),
        }
    }

    /// Persist the posture generation high-water mark, monotonically.
    ///
    /// Returns `Ok(true)` if `generation` was PERSISTED (it was strictly greater
    /// than the stored value, or the row was created), `Ok(false)` if it was
    /// REJECTED as stale/regressing (a lower-or-equal generation). #695: the
    /// monotonic UPSERT silently no-ops on a stale write, so returning the
    /// rows-affected lets the caller distinguish a benign concurrent-recalc race
    /// from a genuine generation regression/time-reversal it may want to log.
    pub fn save_last_generation(&self, generation: u64) -> Result<bool> {
        // Monotonic max-write: never persist a generation lower than the one
        // already stored. Concurrent recalculations each claim a generation
        // then race to persist; a blind INSERT OR REPLACE let a slower thread
        // overwrite a higher value with its lower one, regressing the
        // cross-restart monotonicity that federation peers depend on.
        let changed = self.conn.execute(
            "INSERT INTO posture_engine_state (key, value)
             VALUES ('last_generation', ?1)
             ON CONFLICT(key) DO UPDATE SET value = ?1
             WHERE CAST(?1 AS INTEGER) > CAST(value AS INTEGER)",
            params![generation.to_string()],
        )?;
        // `changed` is 1 when the row was inserted (first write) or updated
        // (strictly-greater generation), 0 when the `WHERE` rejected a stale write.
        Ok(changed > 0)
    }

    /// Reads an arbitrary key from the posture_engine_state key-value store.
    /// Returns None if the key doesn't exist.
    pub fn load_engine_state(&self, key: &str) -> Result<Option<String>> {
        match self.conn.query_row(
            "SELECT value FROM posture_engine_state WHERE key = ?1",
            params![key],
            |row| row.get::<_, String>(0),
        ) {
            Ok(v) => Ok(Some(v)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Writes an arbitrary key to the posture_engine_state key-value store (upsert).
    pub fn save_engine_state(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO posture_engine_state (key, value) VALUES (?1, ?2)",
            params![key, value],
        )?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// WP-18 store-trait family — the `PostureEngineStateStore` seam.
//
// The PORTABLE subset of the posture family: the `posture_engine_state` KV store
// plus the MONOTONIC generation high-water (the cross-restart high-water federation
// peers depend on for generation ordering). These are the durable coordination
// primitives a non-SQLite backend must realize with identical semantics. The
// posture_events time-series — audit-chained on write (`save_posture_event_chained*`),
// serde_json projections on read — stays inherent + SQLite-specific, exactly as
// `NodeStore`/`FederationStore` leave the audit-chained writes inherent.
//
// The trait method names MATCH the inherent `VerifierStore` methods, so the SQLite
// impl's `self.method()` resolves to the INHERENT method (inherent wins over the
// trait) — delegation, not recursion.
// ---------------------------------------------------------------------------

/// The posture-engine-state storage contract — the arbitrary KV store plus the
/// monotonic generation high-water. Backend-agnostic durable coordination state.
pub trait PostureEngineStateStore {
    /// Backend error type (SQLite: `rusqlite::Error`; in-memory: [`InMemPostureStateError`]).
    /// Non-`Infallible` because `load_last_generation` must fail CLOSED on a corrupt
    /// high-water on both backends (a divergence there would allow restart generation
    /// time-reversal).
    type Error;

    /// Read the persisted posture generation high-water (0 when never written).
    fn load_last_generation(&self) -> std::result::Result<u64, Self::Error>;

    /// Persist the generation high-water MONOTONICALLY: `Ok(true)` iff it was stored
    /// (strictly greater than the current value, or first write), `Ok(false)` iff
    /// rejected as stale/equal (a lower-or-equal generation never regresses it).
    fn save_last_generation(&self, generation: u64) -> std::result::Result<bool, Self::Error>;

    /// Read an arbitrary engine-state key, or `None` if unset.
    fn load_engine_state(&self, key: &str) -> std::result::Result<Option<String>, Self::Error>;

    /// Upsert an arbitrary engine-state key (blind INSERT-OR-REPLACE — NOT the
    /// monotonic guard; that is [`Self::save_last_generation`]'s job).
    fn save_engine_state(&self, key: &str, value: &str) -> std::result::Result<(), Self::Error>;
}

/// The production SQLite backend: delegates to the inherent `VerifierStore`
/// methods. `self.method()` resolves to the INHERENT method (inherent wins over
/// the trait), so this is delegation, not recursion.
impl PostureEngineStateStore for VerifierStore {
    type Error = rusqlite::Error;

    fn load_last_generation(&self) -> Result<u64> {
        self.load_last_generation()
    }
    fn save_last_generation(&self, generation: u64) -> Result<bool> {
        self.save_last_generation(generation)
    }
    fn load_engine_state(&self, key: &str) -> Result<Option<String>> {
        self.load_engine_state(key)
    }
    fn save_engine_state(&self, key: &str, value: &str) -> Result<()> {
        self.save_engine_state(key, value)
    }
}

/// Error from the in-memory [`PostureEngineStateStore`]: a stored `last_generation`
/// that is non-numeric or out-of-domain (`>= i64::MAX`) — CORRUPTION, surfaced
/// fail-closed exactly as the SQLite backend's `load_last_generation` does (never
/// silently read as `0`, which would reintroduce the restart generation
/// time-reversal the high-water exists to prevent). Reachable through the trait
/// only via a blind `save_engine_state("last_generation", <non-numeric>)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InMemPostureStateError {
    /// The `last_generation` cell holds a value that is not a valid in-domain `u64`.
    CorruptGeneration(String),
}

impl core::fmt::Display for InMemPostureStateError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            InMemPostureStateError::CorruptGeneration(v) => write!(
                f,
                "in-memory posture_engine_state: corrupt last_generation value {v:?}"
            ),
        }
    }
}

impl std::error::Error for InMemPostureStateError {}

/// The in-memory [`PostureEngineStateStore`] backend — a portability-proof
/// reference modelling `posture_engine_state` as a `key → value` map, with the
/// generation high-water stored under the `last_generation` key (as the SQLite
/// backend does). Realizes the SAME monotonic-max + blind-upsert semantics WITHOUT
/// a database. Interior mutability (the trait methods are `&self`, matching the
/// SQLite `Connection`'s `&self` writes). Single-process.
///
/// `Error = InMemPostureStateError` (not `Infallible`) BECAUSE `last_generation` is
/// modelled as a string cell exactly like SQLite's `posture_engine_state.value`, so
/// a corrupt value written via a blind `save_engine_state` is REACHABLE — and
/// `load_last_generation` must fail CLOSED on it just as the SQLite backend does,
/// never silently read it as `0`. `save_last_generation` mirrors SQLite's CAST-based
/// guard (a corrupt current value counts as `0`, so a positive generation heals it —
/// SQLite does not error there either). Every method RECOVERS from a poisoned `Mutex`.
#[derive(Debug, Default)]
pub struct InMemoryPostureEngineStateStore {
    state: std::sync::Mutex<std::collections::HashMap<String, String>>,
}

impl PostureEngineStateStore for InMemoryPostureEngineStateStore {
    type Error = InMemPostureStateError;

    fn load_last_generation(&self) -> std::result::Result<u64, InMemPostureStateError> {
        match self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get("last_generation")
        {
            // Genuinely absent row → 0 (fresh store), exactly like SQLite's
            // `QueryReturnedNoRows => Ok(0)`.
            None => Ok(0),
            // Present but non-numeric OR out-of-domain (`>= i64::MAX`, which the
            // SQLite monotonic CAST guard cannot represent) → CORRUPTION, fail
            // closed. Mirrors `VerifierStore::load_last_generation`.
            Some(s) => {
                let parsed = s
                    .parse::<u64>()
                    .map_err(|_| InMemPostureStateError::CorruptGeneration(s.clone()))?;
                if parsed >= i64::MAX as u64 {
                    return Err(InMemPostureStateError::CorruptGeneration(s.clone()));
                }
                Ok(parsed)
            }
        }
    }
    fn save_last_generation(
        &self,
        generation: u64,
    ) -> std::result::Result<bool, InMemPostureStateError> {
        let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
        // Mirror the SQL `WHERE CAST(?1) > CAST(value)` guard: an ABSENT row inserts
        // unconditionally (first write); a PRESENT row's value is compared, with a
        // corrupt value counting as `0` (SQLite's `CAST('garbage') = 0`), so a
        // positive generation overwrites it. `save` never errors on corruption — only
        // `load` fails closed (matching the SQLite backend exactly).
        match map
            .get("last_generation")
            .map(|s| s.parse::<u64>().unwrap_or(0))
        {
            Some(cur) if generation <= cur => Ok(false),
            _ => {
                map.insert("last_generation".to_string(), generation.to_string());
                Ok(true)
            }
        }
    }
    fn load_engine_state(
        &self,
        key: &str,
    ) -> std::result::Result<Option<String>, InMemPostureStateError> {
        Ok(self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .cloned())
    }
    fn save_engine_state(
        &self,
        key: &str,
        value: &str,
    ) -> std::result::Result<(), InMemPostureStateError> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_string(), value.to_string());
        Ok(())
    }
}

/// The posture-engine-state contract, driven through the [`PostureEngineStateStore`]
/// trait so it runs IDENTICALLY against every backend: the generation high-water
/// (absent-is-zero, first-write, monotonic strict-advance, stale/equal reject) and
/// the arbitrary KV store (unknown-is-None, upsert-overwrite). The generation
/// high-water and the `last_generation` KV key are the SAME cell, so a blind
/// `save_engine_state` and the monotonic `save_last_generation` observe each other.
///
/// `pub` (not `#[cfg(test)]`) by design: the shared backend-conformance suite, like
/// the other store seams. Panics on any violation — call it from a test.
///
/// PRECONDITION: `store` must start empty.
pub fn assert_posture_engine_state_store_contract<S: PostureEngineStateStore>(store: &S)
where
    S::Error: core::fmt::Debug,
{
    // --- generation high-water ---
    assert_eq!(
        store.load_last_generation().unwrap(),
        0,
        "an unwritten high-water reads as 0"
    );
    assert!(
        store.save_last_generation(5).unwrap(),
        "first write persists"
    );
    assert_eq!(store.load_last_generation().unwrap(), 5);
    assert!(
        !store.save_last_generation(5).unwrap(),
        "equal generation is rejected (monotonic)"
    );
    assert!(
        !store.save_last_generation(3).unwrap(),
        "stale generation is rejected (monotonic)"
    );
    assert_eq!(store.load_last_generation().unwrap(), 5, "high-water held");
    assert!(
        store.save_last_generation(7).unwrap(),
        "strict advance persists"
    );
    assert_eq!(store.load_last_generation().unwrap(), 7);

    // --- arbitrary KV store ---
    assert!(store.load_engine_state("heartbeat").unwrap().is_none());
    store.save_engine_state("heartbeat", "1000").unwrap();
    assert_eq!(
        store.load_engine_state("heartbeat").unwrap().as_deref(),
        Some("1000")
    );
    // Blind upsert overwrites.
    store.save_engine_state("heartbeat", "2000").unwrap();
    assert_eq!(
        store.load_engine_state("heartbeat").unwrap().as_deref(),
        Some("2000")
    );
    // The generation high-water shares the `last_generation` cell — BOTH directions:
    // (a) a monotonic write is visible through the blind KV read,
    assert_eq!(
        store
            .load_engine_state("last_generation")
            .unwrap()
            .as_deref(),
        Some("7"),
        "the high-water is observable through the KV read (same cell)"
    );
    // (b) and a blind KV write on that cell is visible through the typed read — and
    // bypasses the monotonic guard (a LOWER value is accepted by the blind writer).
    store.save_engine_state("last_generation", "3").unwrap();
    assert_eq!(
        store.load_last_generation().unwrap(),
        3,
        "a blind KV write on the last_generation cell is observable via the typed read"
    );

    // --- fail-closed on corruption (a key SQLite invariant, posture.rs load path) ---
    // A non-numeric `last_generation` is CORRUPTION, surfaced as an ERROR by BOTH
    // backends — never silently read as 0 (which would allow restart generation
    // time-reversal). Terminal check: it leaves the cell corrupt.
    store
        .save_engine_state("last_generation", "not-a-number")
        .unwrap();
    assert!(
        store.load_last_generation().is_err(),
        "a corrupt high-water must fail closed on every backend, not read as 0"
    );
}

#[cfg(test)]
mod posture_engine_state_store_contract_tests {
    use super::*;

    #[test]
    fn sqlite_backend_satisfies_the_posture_engine_state_store_contract() {
        let store = VerifierStore::new(":memory:").expect("in-memory store");
        assert_posture_engine_state_store_contract(&store);
    }

    #[test]
    fn in_memory_backend_satisfies_the_posture_engine_state_store_contract() {
        assert_posture_engine_state_store_contract(&InMemoryPostureEngineStateStore::default());
    }
}

// ---------------------------------------------------------------------------
// ADR-0035 Addendum A, Stage 2.5 step 1 (prototype) — proof-of-mechanics that the
// injected `AuditAppender` seam (a) still produces a byte-identical, verifiable
// signed chain, (b) participates ATOMICALLY in the store's transaction (a failing
// appender rolls the posture row back too), and (c) receives the store's event.
// These drive the private `write_posture_event_chained_tx` with CUSTOM appenders,
// which is only possible because the append is now injected rather than hardwired.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod audit_appender_seam_tests {
    use super::*;
    use ed25519_dalek::SigningKey;

    fn count_posture_events(store: &VerifierStore) -> i64 {
        store
            .conn
            .query_row("SELECT COUNT(*) FROM posture_events", [], |r| r.get(0))
            .unwrap()
    }

    /// An appender that always fails — to prove the caller-owned transaction rolls
    /// back the posture row when the injected append errors (atomicity).
    struct FailingAppender;
    impl AuditAppender for FailingAppender {
        fn append_within(
            &self,
            _tx: &rusqlite::Transaction<'_>,
            _event_type: &str,
            _payload: &str,
            _created_at_ms: i64,
        ) -> rusqlite::Result<()> {
            Err(rusqlite::Error::QueryReturnedNoRows)
        }
    }

    /// An appender that records what it was asked to append (and stages no audit
    /// row) — to prove the store routes its event through the seam verbatim.
    struct RecordingAppender {
        seen: std::cell::RefCell<Vec<(String, String, i64)>>,
    }
    impl AuditAppender for RecordingAppender {
        fn append_within(
            &self,
            _tx: &rusqlite::Transaction<'_>,
            event_type: &str,
            payload: &str,
            created_at_ms: i64,
        ) -> rusqlite::Result<()> {
            self.seen.borrow_mut().push((
                event_type.to_string(),
                payload.to_string(),
                created_at_ms,
            ));
            Ok(())
        }
    }

    /// (a) The production path (which now injects `ChainedAuditAppender`) produces a
    /// signed chain that fully verifies — byte-identical to the prior direct call.
    #[test]
    fn chained_appender_seam_produces_a_verifiable_chain() {
        let mut store = VerifierStore::new(":memory:").expect("store");
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        store.set_signing_key(sk.clone());

        store
            .save_posture_event_chained(
                "node-1",
                "POSTURE_TRANSITION",
                "{\"p\":\"Nominal\"}",
                None,
                1_000,
            )
            .unwrap();

        let result = store
            .verify_audit_chain_full(Some(&sk.verifying_key()))
            .unwrap();
        assert!(
            result.verified(),
            "the chain built through the injected appender must fully verify"
        );
        assert_eq!(count_posture_events(&store), 1);
    }

    /// (b) THE CRUX: the injected append participates in the store's transaction.
    /// A failing appender aborts the whole write — the posture row is rolled back,
    /// so atomicity (the power-loss invariant) survives the dependency inversion.
    #[test]
    fn injected_appender_failure_rolls_back_the_posture_row_atomically() {
        let mut store = VerifierStore::new(":memory:").expect("store");
        assert_eq!(count_posture_events(&store), 0);

        let r = VerifierStore::write_posture_event_chained_tx(
            &mut store.conn,
            &FailingAppender,
            "node-1",
            "POSTURE_TRANSITION",
            "{}",
            None,
            1_000,
            None,
        );
        assert!(r.is_err(), "a failing appender must abort the write");
        assert_eq!(
            count_posture_events(&store),
            0,
            "the posture row must roll back with the failed audit append (atomic)"
        );
    }

    /// (c) The store routes its event through the seam verbatim (type + payload +
    /// timestamp), so any injected appender sees exactly what the table row carries.
    #[test]
    fn store_delegates_the_event_to_the_injected_appender() {
        let mut store = VerifierStore::new(":memory:").expect("store");
        let recorder = RecordingAppender {
            seen: std::cell::RefCell::new(Vec::new()),
        };
        VerifierStore::write_posture_event_chained_tx(
            &mut store.conn,
            &recorder,
            "node-1",
            "POSTURE_CACHE_REFRESHED",
            "{\"p\":\"Degraded\"}",
            None,
            4_242,
            None,
        )
        .unwrap();
        let seen = recorder.seen.borrow();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0],
            (
                "POSTURE_CACHE_REFRESHED".to_string(),
                "{\"p\":\"Degraded\"}".to_string(),
                4_242
            ),
            "the injected appender receives the row's event verbatim"
        );
    }
}
