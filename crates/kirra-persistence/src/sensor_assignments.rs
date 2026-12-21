//! Atomic provisioning for the two required Jetson-reported R2 sensors.
use super::{append_audit_event_tx, DurableWriteError, VerifierStore};
use rusqlite::params;
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct R2SensorAssignments {
    pub reporter_id: String,
    pub lidar_front: String,
    pub wheel_encoders: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum AssignmentOutcome {
    Created,
    AlreadyAssigned,
    Conflict,
    Invalid,
}

#[derive(Debug, Serialize)]
pub struct SensorHealthRow {
    pub sensor_id: String,
    pub hardware_id: Option<String>,
    pub reporter_id: Option<String>,
    pub reporter_active: bool,
    pub confidence_score: Option<f64>,
    pub hardware_fault_detected: Option<bool>,
    pub received_at_ms: Option<i64>,
}

impl VerifierStore {
    /// One SQLite snapshot, including expected sensors without a binding or report.
    pub fn r2_sensor_health(&self) -> rusqlite::Result<Vec<SensorHealthRow>> {
        let mut stmt = self.conn.prepare(
            "WITH expected(sensor_id) AS (VALUES ('lidar_front'), ('wheel_encoders'))
             SELECT e.sensor_id, a.hardware_id, a.reporter_id, p.principal_id IS NOT NULL,
                    h.confidence_score, h.hardware_fault_detected, h.received_at_ms
             FROM expected e
             LEFT JOIN sensor_report_assignments a ON a.sensor_id = e.sensor_id
             LEFT JOIN api_principals p ON p.principal_id = a.reporter_id
                  AND p.role = 'sensor_reporter' AND p.revoked_at_ms IS NULL
             LEFT JOIN sensor_reported_health h ON h.sensor_id = e.sensor_id
                  AND h.reporter_id = p.principal_id AND h.hardware_id = a.hardware_id
             ORDER BY e.sensor_id",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(SensorHealthRow {
                sensor_id: row.get(0)?,
                hardware_id: row.get(1)?,
                reporter_id: row.get(2)?,
                reporter_active: row.get(3)?,
                confidence_score: row.get(4)?,
                hardware_fault_detected: row.get(5)?,
                received_at_ms: row.get(6)?,
            })
        })?;
        rows.collect()
    }

    pub fn assign_r2_sensors(
        &mut self,
        pair: &R2SensorAssignments,
        actor: &str,
        held_epoch: u64,
        now_ms: i64,
    ) -> Result<AssignmentOutcome, DurableWriteError> {
        let ids = [&pair.reporter_id, &pair.lidar_front, &pair.wheel_encoders];
        if ids.iter().any(|id| {
            id.is_empty()
                || id.trim() != id.as_str()
                || id.contains('|')
                || id.chars().any(char::is_control)
        }) || pair.lidar_front == pair.wheel_encoders
        {
            return Ok(AssignmentOutcome::Invalid);
        }

        let conn = self.durable_conn.as_mut().unwrap_or(&mut self.conn);
        let tx = Self::audit_tx(conn)?;
        Self::assert_epoch_held(&tx, held_epoch)?;
        let active: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM api_principals
             WHERE principal_id=?1 AND role='sensor_reporter' AND revoked_at_ms IS NULL)",
            [&pair.reporter_id],
            |r| r.get(0),
        )?;
        if !active {
            return Ok(AssignmentOutcome::Conflict);
        }
        let mut inserted = 0;
        for (sensor, hardware) in [
            ("lidar_front", &pair.lidar_front),
            ("wheel_encoders", &pair.wheel_encoders),
        ] {
            let conflict: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM sensor_report_assignments
                 WHERE (sensor_id=?1 AND (hardware_id<>?2 OR reporter_id<>?3))
                    OR (hardware_id=?2 AND sensor_id<>?1))",
                params![sensor, hardware, pair.reporter_id],
                |r| r.get(0),
            )?;
            if conflict {
                return Ok(AssignmentOutcome::Conflict);
            }
            inserted += tx.execute(
                "INSERT INTO sensor_report_assignments(sensor_id,hardware_id,reporter_id)
                 VALUES (?1,?2,?3) ON CONFLICT(sensor_id) DO NOTHING",
                params![sensor, hardware, pair.reporter_id],
            )?;
        }
        if inserted == 0 {
            return Ok(AssignmentOutcome::AlreadyAssigned);
        }
        let payload = serde_json::json!({"actor": actor, "assignments": pair});
        append_audit_event_tx(
            &tx,
            "R2SensorPairAssigned",
            &payload.to_string(),
            now_ms,
            self.signing_key.as_ref(),
        )?;
        tx.commit()?;
        Ok(AssignmentOutcome::Created)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (VerifierStore, R2SensorAssignments, u64) {
        let mut store = VerifierStore::new(":memory:").unwrap();
        let epoch = store.try_claim_epoch(0, "r2", 1).unwrap().unwrap();
        store
            .register_api_principal("reporter", "hash", "sensor_reporter", 1)
            .unwrap();
        let pair = R2SensorAssignments {
            reporter_id: "reporter".into(),
            lidar_front: "2026031800100047".into(),
            wheel_encoders: "R2-BENCH-ENC-001".into(),
        };
        (store, pair, epoch)
    }

    fn count(store: &VerifierStore, sql: &str) -> i64 {
        store.conn.query_row(sql, [], |row| row.get(0)).unwrap()
    }

    #[test]
    fn exact_retry_has_one_domain_audit_and_two_bindings() {
        let (mut store, pair, epoch) = fixture();
        for expected in [
            AssignmentOutcome::Created,
            AssignmentOutcome::AlreadyAssigned,
        ] {
            assert_eq!(
                store
                    .assign_r2_sensors(&pair, "enrolling-admin", epoch, 2)
                    .unwrap(),
                expected
            );
        }
        assert_eq!(
            count(&store, "SELECT COUNT(*) FROM sensor_report_assignments"),
            2
        );
        let mut stmt = store
            .conn
            .prepare(
                "SELECT event_json FROM audit_log_chain WHERE event_type='R2SensorPairAssigned'",
            )
            .unwrap();
        let records: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&records[0]).unwrap(),
            serde_json::json!({"actor":"enrolling-admin","assignments":pair})
        );
    }

    #[test]
    fn second_sensor_conflict_preserves_existing_row_and_rolls_back_first() {
        let (mut store, pair, epoch) = fixture();
        store
            .insert_sensor_report_assignment("reporter", "wheel_encoders", "different")
            .unwrap();
        assert_eq!(
            store.assign_r2_sensors(&pair, "admin", epoch, 2).unwrap(),
            AssignmentOutcome::Conflict
        );
        assert_eq!(
            count(&store, "SELECT COUNT(*) FROM sensor_report_assignments"),
            1
        );
        assert_eq!(
            store
                .assigned_sensor_hardware_id("reporter", "wheel_encoders")
                .unwrap()
                .as_deref(),
            Some("different")
        );
        assert_eq!(
            count(
                &store,
                "SELECT COUNT(*) FROM audit_log_chain WHERE event_type='R2SensorPairAssigned'"
            ),
            0
        );
    }

    #[test]
    fn stale_epoch_and_ineligible_reporters_cannot_create_assignments() {
        let (mut store, mut pair, epoch) = fixture();
        assert!(matches!(
            store.assign_r2_sensors(&pair, "admin", 0, 2),
            Err(DurableWriteError::Fenced(_))
        ));
        store.revoke_api_principal("reporter", 2).unwrap();
        store
            .register_api_principal("reader", "other-hash", "auditor", 2)
            .unwrap();
        for id in ["reporter", "reader", "missing"] {
            pair.reporter_id = id.into();
            assert_eq!(
                store.assign_r2_sensors(&pair, "admin", epoch, 3).unwrap(),
                AssignmentOutcome::Conflict
            );
        }
        assert_eq!(
            count(&store, "SELECT COUNT(*) FROM sensor_report_assignments"),
            0
        );
    }

    #[test]
    fn snapshot_only_reports_current_authorized_observations() {
        let (mut store, pair, epoch) = fixture();
        let rows = store.r2_sensor_health().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.reporter_id.is_none()));
        store.assign_r2_sensors(&pair, "admin", epoch, 2).unwrap();
        assert!(store
            .record_assigned_sensor_health("reporter", "lidar_front", 0.5, true, 10)
            .unwrap());
        let rows = store.r2_sensor_health().unwrap();
        assert_eq!(rows[0].received_at_ms, Some(10));
        assert_eq!(rows[0].confidence_score, Some(0.5));
        assert_eq!(rows[0].hardware_fault_detected, Some(true));
        assert!(rows[1].reporter_active);
        assert_eq!(rows[1].received_at_ms, None);

        store.conn.execute(
            "UPDATE sensor_report_assignments SET hardware_id='replacement' WHERE sensor_id='lidar_front'",
            [],
        ).unwrap();
        let lidar = &store.r2_sensor_health().unwrap()[0];
        assert_eq!(lidar.hardware_id.as_deref(), Some("replacement"));
        assert_eq!(lidar.received_at_ms, None);
        assert!(store
            .record_assigned_sensor_health("reporter", "wheel_encoders", 1.0, false, 11)
            .unwrap());
        store.revoke_api_principal("reporter", 12).unwrap();
        let rows = store.r2_sensor_health().unwrap();
        assert!(rows
            .iter()
            .all(|r| !r.reporter_active && r.received_at_ms.is_none()));
    }

    #[test]
    fn failed_audit_rolls_back_both_grants() {
        let (mut store, pair, epoch) = fixture();
        store.conn.execute_batch(
            "CREATE TRIGGER refuse_assignment_audit BEFORE INSERT ON audit_log_chain
             WHEN NEW.event_type='R2SensorPairAssigned' BEGIN SELECT RAISE(ABORT,'test fault'); END;"
        ).unwrap();
        assert!(store.assign_r2_sensors(&pair, "admin", epoch, 2).is_err());
        assert_eq!(
            count(&store, "SELECT COUNT(*) FROM sensor_report_assignments"),
            0
        );
    }
}
