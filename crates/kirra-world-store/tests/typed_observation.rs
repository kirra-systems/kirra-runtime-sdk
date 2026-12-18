//! Persistence and admission across the typed and legacy entry points.

use kirra_world::kind::{BodyError, ObservationKind, TypedBody};
use kirra_world_store::{
    ClaimStatus, EncodeObservation, EventId, FrameId, NewEvent, ObservationId, ObservationRow,
    StoreError, WorldStore, WriterClass,
};

struct Label(String);

impl TypedBody for Label {
    const KIND: ObservationKind = ObservationKind::Attribute;
    const SCHEMA_VERSION: u32 = 3;

    fn validate(&self) -> Result<(), BodyError> {
        if self.0.is_empty() {
            return Err(BodyError::Invalid("empty label".into()));
        }
        Ok(())
    }
}

impl EncodeObservation for Label {
    fn encode(&self) -> Result<String, BodyError> {
        Ok(self.0.clone())
    }
}

fn row<'a>(event: &'a EventId, obs: &'a ObservationId) -> ObservationRow<'a> {
    ObservationRow {
        event_id: event,
        observation_id: obs,
        txn_time_ms: 1700000000000,
        valid_from_ms: 1700000000000,
        valid_to_ms: None,
        source: "scanner",
        source_version: "1",
        writer_class: WriterClass::Sensor,
        claim_status: ClaimStatus::Confirmed,
        provenance: &[],
        frame_id: None,
        map_id: None,
        subject: "cup",
        subject_ref: None,
        predicate: None,
        object: None,
        retention_class: "raw",
        trust: None,
    }
}

fn legacy(store: &mut WorldStore, kind: &str, schema: i64, payload: &str) -> i64 {
    let event = EventId::new("ev-label".to_string()).unwrap();
    let obs = ObservationId::new("obs-label".to_string()).unwrap();
    store
        .append(&NewEvent {
            event_id: &event,
            observation_id: &obs,
            txn_time_ms: 1700000000000,
            valid_from_ms: 1700000000000,
            valid_to_ms: None,
            source: "scanner",
            source_version: "1",
            writer_class: WriterClass::Sensor,
            claim_status: ClaimStatus::Confirmed,
            provenance: &[],
            frame_id: None,
            map_id: None,
            kind,
            subject: "cup",
            subject_ref: None,
            predicate: None,
            object: None,
            payload,
            payload_schema: schema,
            retention_class: "raw",
            trust: None,
        })
        .unwrap()
}

fn memory() -> WorldStore {
    WorldStore::open(std::path::Path::new(":memory:")).unwrap()
}

#[test]
fn typed_and_legacy_writes_have_identical_chains_and_reopen() {
    let event = EventId::new("ev-label".to_string()).unwrap();
    let obs = ObservationId::new("obs-label".to_string()).unwrap();
    let mut digest = None;
    for typed in [false, true] {
        let path = std::env::temp_dir().join(format!("kirra-{}.sqlite", ulid::Ulid::new()));
        let mut store = WorldStore::open(&path).unwrap();
        let value = " red cup\n";
        let generation = if typed {
            store
                .append_observation(&row(&event, &obs), &Label(value.into()))
                .unwrap()
        } else {
            legacy(&mut store, "observation", 3, value)
        };
        drop(store);
        let store = WorldStore::open(&path).unwrap();
        store.verify_chain().unwrap();
        let head = store.head_chain().unwrap();
        assert_eq!(digest.get_or_insert(head.clone()), &head);
        let (claim, label) = store
            .observation_at_generation(generation, |s| Ok(Label(s.into())))
            .unwrap()
            .unwrap();
        assert_eq!(claim.kind, "observation");
        assert_eq!(label.0, value);
        assert!(store
            .observation_at_generation::<Label>(generation + 1, |_| unreachable!())
            .unwrap()
            .is_none());
        drop(store);
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn incompatible_tags_never_reach_the_decoder() {
    for (kind, schema) in [
        ("future", 4),
        ("relationship", 3),
        ("observation", 4),
        ("observation", -1),
        ("observation", 4294967299),
    ] {
        let mut store = memory();
        let g = legacy(&mut store, kind, schema, "opaque");
        let raw = store.claim_at_generation(g).unwrap().unwrap();
        assert_eq!(raw.kind, kind);
        let result = store.observation_at_generation::<Label>(g, |_| unreachable!());
        match kind {
            "future" | "relationship" => assert!(matches!(
                result,
                Err(StoreError::ObservationBody(BodyError::KindMismatch { .. }))
            )),
            _ if schema == 4 => assert!(matches!(
                result,
                Err(StoreError::ObservationBody(BodyError::UnsupportedVersion {
                    supported: 3,
                    offered: 4
                }))
            )),
            _ => assert!(matches!(
                result,
                Err(StoreError::ObservationBody(BodyError::Invalid(_)))
            )),
        }
    }
}

#[test]
fn invalid_content_is_refused_on_both_paths() {
    let mut store = memory();
    let event = EventId::new("ev-label".to_string()).unwrap();
    let obs = ObservationId::new("obs-label".to_string()).unwrap();
    let before = store.head_chain().unwrap();
    assert!(matches!(
        store.append_observation(&row(&event, &obs), &Label(String::new())),
        Err(StoreError::ObservationBody(BodyError::Invalid(_)))
    ));
    assert_eq!(store.head_chain().unwrap(), before);
    let g = legacy(&mut store, "observation", 3, "");
    assert!(matches!(
        store.observation_at_generation(g, |s| Ok(Label(s.into()))),
        Err(StoreError::ObservationBody(BodyError::Invalid(_)))
    ));
}

struct Location;

impl TypedBody for Location {
    const KIND: ObservationKind = ObservationKind::Spatial;
    const SCHEMA_VERSION: u32 = 1;
}

impl EncodeObservation for Location {
    fn encode(&self) -> Result<String, BodyError> {
        Ok("{}".into())
    }
}

#[test]
fn spatial_writes_still_require_a_frame() {
    let mut store = memory();
    let event = EventId::new("ev-location".to_string()).unwrap();
    let obs = ObservationId::new("obs-location".to_string()).unwrap();
    let frame = FrameId::new("map-frame".to_string()).unwrap();
    let mut metadata = row(&event, &obs);
    assert!(matches!(
        store.append_observation(&metadata, &Location),
        Err(StoreError::SpatialClaimNeedsFrame)
    ));
    metadata.frame_id = Some(&frame);
    let g = store.append_observation(&metadata, &Location).unwrap();
    let (claim, _) = store
        .observation_at_generation(g, |_| Ok(Location))
        .unwrap()
        .unwrap();
    assert_eq!(claim.frame_id.as_deref(), Some("map-frame"));
}

struct Link;

impl TypedBody for Link {
    const KIND: ObservationKind = ObservationKind::Relationship;
    const SCHEMA_VERSION: u32 = 1;
}

impl EncodeObservation for Link {
    fn encode(&self) -> Result<String, BodyError> {
        Ok("{}".into())
    }
}

#[test]
fn relationship_requires_both_columns_and_preserves_decoder_errors() {
    let mut store = memory();
    let event = EventId::new("ev-link".to_string()).unwrap();
    let obs = ObservationId::new("obs-link".to_string()).unwrap();
    let mut metadata = row(&event, &obs);
    metadata.predicate = Some("near");
    assert!(matches!(
        store.append_observation(&metadata, &Link),
        Err(StoreError::ObservationBody(BodyError::Invalid(_)))
    ));
    metadata.object = Some("desk");
    let g = store.append_observation(&metadata, &Link).unwrap();
    let decode = |_: &str| Err(BodyError::Invalid("malformed link".into()));
    let result = store.observation_at_generation::<Link>(g, decode);
    assert!(matches!(
        result,
        Err(StoreError::ObservationBody(BodyError::Invalid(message))) if message == "malformed link"
    ));
    let (claim, _) = store
        .observation_at_generation(g, |_| Ok(Link))
        .unwrap()
        .unwrap();
    assert_eq!(claim.predicate.as_deref(), Some("near"));
    assert_eq!(claim.object.as_deref(), Some("desk"));
}
