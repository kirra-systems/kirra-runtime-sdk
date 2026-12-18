//! Typed access to the existing append-only event log.

use kirra_world::kind::{BodyError, ObservationKind, TypedBody};
use rusqlite::OptionalExtension;

use crate::{
    claim_from_row, ClaimStatus, EventId, FrameId, MapId, NewEvent, ObservationId, ProjectedClaim,
    StoreError, SubjectRef, TrustAxes, WorldStore, WriterClass, CLAIM_COLUMNS,
};

/// A producer's stable wire encoding. These exact bytes enter the audit chain.
pub trait EncodeObservation: TypedBody {
    /// Encode an admitted body without changing its schema.
    fn encode(&self) -> Result<String, BodyError>;
}

/// Metadata for [`WorldStore::append_observation`]. The body owns the kind,
/// schema version and payload so the caller cannot supply conflicting tags.
#[derive(Debug, Clone)]
pub struct ObservationRow<'a> {
    /// Record identity.
    pub event_id: &'a EventId,
    /// Observation identity.
    pub observation_id: &'a ObservationId,
    /// Transaction time.
    pub txn_time_ms: i64,
    /// Start of validity.
    pub valid_from_ms: i64,
    /// Optional end of validity.
    pub valid_to_ms: Option<i64>,
    /// Producer identity.
    pub source: &'a str,
    /// Producer version.
    pub source_version: &'a str,
    /// Writer authority.
    pub writer_class: WriterClass,
    /// Claim status.
    pub claim_status: ClaimStatus,
    /// Cited observation IDs.
    pub provenance: &'a [&'a str],
    /// Coordinate frame, required for spatial observations.
    pub frame_id: Option<&'a FrameId>,
    /// Map identity.
    pub map_id: Option<&'a MapId>,
    /// Subject token.
    pub subject: &'a str,
    /// Optional typed subject label.
    pub subject_ref: Option<&'a SubjectRef>,
    /// Relationship predicate.
    pub predicate: Option<&'a str>,
    /// Relationship object.
    pub object: Option<&'a str>,
    /// Retention class.
    pub retention_class: &'a str,
    /// Stored trust axes.
    pub trust: Option<&'a TrustAxes>,
}

fn check_shape(
    kind: ObservationKind,
    frame: bool,
    predicate: Option<&str>,
    object: Option<&str>,
) -> Result<(), StoreError> {
    if kind.requires_frame() && !frame {
        return Err(StoreError::SpatialClaimNeedsFrame);
    }
    if kind.uses_predicate_object()
        && (predicate.unwrap_or_default().is_empty() || object.unwrap_or_default().is_empty())
    {
        return Err(StoreError::ObservationBody(BodyError::Invalid(
            "relationship requires a predicate and object".into(),
        )));
    }
    Ok(())
}

impl ProjectedClaim {
    /// Classify the stored token without losing the original text on newer rows.
    pub fn observation_kind(&self) -> ObservationKind {
        ObservationKind::from_token(&self.kind)
    }
}

impl WorldStore {
    /// Admit and encode before entering the normal append and hashing path.
    pub fn append_observation<B: EncodeObservation>(
        &mut self,
        row: &ObservationRow<'_>,
        body: &B,
    ) -> Result<i64, StoreError> {
        let kind = B::KIND.as_str().ok_or_else(|| {
            StoreError::ObservationBody(BodyError::Invalid("unrecognised kind".into()))
        })?;
        check_shape(B::KIND, row.frame_id.is_some(), row.predicate, row.object)?;
        body.validate().map_err(StoreError::ObservationBody)?;
        let payload = body.encode().map_err(StoreError::ObservationBody)?;
        self.append(&NewEvent {
            kind,
            payload_schema: i64::from(B::SCHEMA_VERSION),
            payload: &payload,
            event_id: row.event_id,
            observation_id: row.observation_id,
            txn_time_ms: row.txn_time_ms,
            valid_from_ms: row.valid_from_ms,
            valid_to_ms: row.valid_to_ms,
            source: row.source,
            source_version: row.source_version,
            writer_class: row.writer_class,
            claim_status: row.claim_status,
            provenance: row.provenance,
            frame_id: row.frame_id,
            map_id: row.map_id,
            subject: row.subject,
            subject_ref: row.subject_ref,
            predicate: row.predicate,
            object: row.object,
            retention_class: row.retention_class,
            trust: row.trust,
        })
    }

    /// Read metadata and body in one SQLite snapshot. Only absence returns
    /// `None`. Reject incompatible tags before calling the producer's decoder.
    /// Use [`Self::claim_at_generation`] for opaque or unknown events.
    pub fn observation_at_generation<B: TypedBody>(
        &self,
        generation: i64,
        decode: impl FnOnce(&str) -> Result<B, BodyError>,
    ) -> Result<Option<(ProjectedClaim, B)>, StoreError> {
        let sql = format!(
            "SELECT {CLAIM_COLUMNS}, payload_schema FROM world_events WHERE generation = ?1"
        );
        let row = self
            .conn
            .query_row(&sql, [generation], |r| {
                Ok((claim_from_row(r)?, r.get::<_, i64>("payload_schema")?))
            })
            .optional()?;
        let Some((claim, schema)) = row else {
            return Ok(None);
        };
        let kind = claim.observation_kind();
        if kind != B::KIND || kind == ObservationKind::Unrecognised {
            return Err(StoreError::ObservationBody(BodyError::KindMismatch {
                expected: B::KIND,
                offered: kind,
            }));
        }
        let version = u32::try_from(schema).map_err(|_| {
            StoreError::ObservationBody(BodyError::Invalid(format!("invalid schema {schema}")))
        })?;
        if version != B::SCHEMA_VERSION {
            return Err(StoreError::ObservationBody(BodyError::UnsupportedVersion {
                supported: B::SCHEMA_VERSION,
                offered: version,
            }));
        }
        check_shape(
            kind,
            claim.frame_id.is_some(),
            claim.predicate.as_deref(),
            claim.object.as_deref(),
        )?;
        let body = decode(&claim.payload).map_err(StoreError::ObservationBody)?;
        body.admit(kind, version)
            .map_err(StoreError::ObservationBody)?;
        Ok(Some((claim, body)))
    }
}
