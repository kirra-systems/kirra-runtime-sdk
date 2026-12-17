//! **"Where is X?" — answered from Kirra World, on the World side of the seam.**
//!
//! `KIRRA-WM-SIGHTING-001` slice 4. Two typed questions, both through the
//! [`QueryEngine`]:
//!
//! 1. [`Resolve`] — which subject the operator's words name;
//! 2. [`Ask`] — what is currently known about that subject, with the RULED
//!    freshness (`(sighting, last_seen_at)` = 5 minutes).
//!
//! and one conversion: the `last_seen_at` answer becomes a
//! [`WhereIsOutcome`] carrying a place name and a recency CATEGORY. Nothing
//! numeric crosses to Mick — not an age, not a timestamp, not a generation —
//! so the renderer can say *"just now"* or *"a while ago"* and cannot ask a
//! second question with what it was given.
//!
//! Nothing here decides anything. The place is the stored object, the recency
//! is the validity the freshness table already resolved, and every refusal is
//! the family's own.

use kirra_explain_types::{SightingRecency, WhereIsOutcome};
use kirra_world_store::{Validity, WorldStore};

use crate::freshness::FreshnessSource;
use crate::query::{Ask, QueryEngine, Resolve};
use crate::read_view::{AskError, WorldLookup};
use crate::resolve::{ResolveLookup, MAX_NAME_CHARS};
use kirra_world_store::sighting_record::SIGHTING_PREDICATE_TOKEN;

/// Why a "where is" question was not asked.
#[derive(Debug)]
pub enum WhereIsError {
    /// The words were empty after normalization, or longer than
    /// [`MAX_NAME_CHARS`]. A caller-side fault.
    NotAName,
    /// The store could not be read.
    Read(AskError),
}

impl std::fmt::Display for WhereIsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAName => write!(
                f,
                "a name is required: at least one letter or digit, at most {MAX_NAME_CHARS} characters"
            ),
            Self::Read(e) => write!(f, "Kirra World could not be read: {e}"),
        }
    }
}

/// Answer "where is `name`?" at `now_ms`.
///
/// # Errors
///
/// [`WhereIsError::NotAName`] for a question that was not asked;
/// [`WhereIsError::Read`] when the store cannot answer. Every domain outcome —
/// seen, unseen, ambiguous, too many candidates to resolve — is an `Ok`.
pub fn where_is(
    store: &WorldStore,
    name: &str,
    now_ms: i64,
) -> Result<WhereIsOutcome, WhereIsError> {
    let engine = QueryEngine::new(store, FreshnessSource::Ruled);
    let subject = match engine
        .execute(Resolve {
            name: name.to_owned(),
        })
        .map_err(WhereIsError::Read)?
    {
        ResolveLookup::Resolved { subject } => subject,
        ResolveLookup::Ambiguous { candidates } => {
            return Ok(WhereIsOutcome::Ambiguous { candidates })
        }
        ResolveLookup::NotSeen => return Ok(WhereIsOutcome::NotSeen),
        ResolveLookup::NotAName => return Err(WhereIsError::NotAName),
        ResolveLookup::TooManyCandidates => {
            return Ok(WhereIsOutcome::Unavailable {
                reason: "too many seen things to match the name against".to_owned(),
            })
        }
    };

    let composed = engine
        .execute(Ask {
            subject: subject.clone(),
            now_ms,
        })
        .map_err(WhereIsError::Read)?;
    let WorldLookup::Answered(answers) = composed.lookup() else {
        // Resolve read the projection a moment ago; the ask found nothing at
        // this clock. Said as unseen, never invented.
        return Ok(WhereIsOutcome::NotSeen);
    };
    let Some(seen) = answers
        .iter()
        .find(|a| a.predicate() == Some(SIGHTING_PREDICATE_TOKEN))
    else {
        return Ok(WhereIsOutcome::NotSeen);
    };
    let Some(place) = seen.object() else {
        return Ok(WhereIsOutcome::Unavailable {
            reason: "the sighting names no place".to_owned(),
        });
    };
    let recency = match seen.validity() {
        Validity::Fresh => SightingRecency::Recent,
        Validity::Stale => SightingRecency::Stale,
        // A sighting is bounded by its ruled row, so neither occurs for one
        // written through RecordSighting. Refused rather than rendered: a
        // "where" answer that cannot say how recent it is says nothing.
        Validity::Expired | Validity::Timeless => {
            return Ok(WhereIsOutcome::Unavailable {
                reason: "the sighting's recency cannot be classified".to_owned(),
            })
        }
    };
    Ok(WhereIsOutcome::Located {
        subject,
        place: place.to_owned(),
        recency,
    })
}
