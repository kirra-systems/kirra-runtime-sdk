//! **`Resolve` — a spoken name to the subject Kirra World holds it under.**
//!
//! `KIRRA-WM-SIGHTING-001` slice 4. An operator asks *"where is the red cup?"*;
//! the store holds sightings under the detector's label, which may be spelled
//! `red cup`, `Red Cup` or `red_cup`. This family decides which subject, if
//! any, that question is about. It decides nothing else: where the thing was
//! and how fresh that is are the ordinary `Ask` family's answer.
//!
//! # The contract is the destination resolver's, on purpose
//!
//! The §8 re-audit named `Resolve` as *"name/alias resolution, reusing the
//! destination-resolver contract"*. So the match rule is that contract's
//! `normalize_query` — ASCII-lowercase, every run of non-alphanumerics one
//! space, trimmed — and an EXACT match after it. No prefixes, no substrings,
//! no edit distance: *"cup"* does not resolve to *"red cup"*, for the same
//! reason *"kitchen"* does not resolve to *"kitchen table"*. A fuzzy match
//! would be this module choosing which object the operator meant.
//!
//! The rule is copied rather than shared: the destination resolver lives in
//! `kirra-sidecars`, behind the bidirectional fence, and a World crate taking
//! that dependency would put the doer's tree in the evidence store's build.
//! [`normalize_name`] is the fifteen-line copy, pinned by its own tests.
//!
//! # Context: sightings
//!
//! The blueprint's signature is `Resolve(NameOrAlias, Context)`. The only
//! context with a consumer today is *"things the robot has seen"*, so the
//! candidate set is the subjects currently holding a sighting — not every
//! subject in the store. Widening it is additive when a second consumer asks.
//!
//! # Every outcome is distinct
//!
//! Like the destination resolver's `ResolveOutcome`, never an `Option`:
//! *"two things are called that"*, *"nothing is called that"* and *"I could
//! not look"* are different sentences, and a caller handed one in place of
//! another says something false.

use kirra_world_store::snapshot::SnapshotCoordinate;
use kirra_world_store::WorldStore;

use crate::read_view::AskError;

/// Most sighting subjects `Resolve` will match a name against.
///
/// A detector vocabulary is tens to low hundreds of labels; this is an order
/// of magnitude above that. Past it the store is asked for one more than the
/// ceiling and the question is REFUSED ([`ResolveLookup::TooManyCandidates`])
/// rather than answered against part of the set — a partial set can turn an
/// ambiguous name into a resolved one, or a seen thing into an unseen one.
pub const RESOLVE_CANDIDATE_CEILING: usize = 4_096;

/// Longest name considered, in characters, matching the destination
/// resolver's plumbing bound.
pub const MAX_NAME_CHARS: usize = 120;

/// The destination resolver's normalization, copied (see the module docs):
/// ASCII-lowercase, non-alphanumerics collapse to single spaces, trimmed.
#[must_use]
pub fn normalize_name(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(c.to_ascii_lowercase());
        } else {
            pending_space = true;
        }
    }
    out
}

/// What a name resolved to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveLookup {
    /// Exactly one subject carries this name.
    Resolved {
        /// The subject, as stored.
        subject: String,
    },
    /// More than one subject normalizes to this name. Named, in subject order,
    /// so the operator can be asked which.
    Ambiguous {
        /// The subjects that tied.
        candidates: Vec<String>,
    },
    /// No subject holding a sighting carries this name.
    NotSeen,
    /// The name is empty after normalization, or longer than
    /// [`MAX_NAME_CHARS`]. A question that was not asked, not an empty answer.
    NotAName,
    /// More sighting subjects exist than [`RESOLVE_CANDIDATE_CEILING`]; the
    /// question is refused rather than answered against part of the set.
    TooManyCandidates,
}

/// Resolve `name`, returning the lookup and the snapshot coordinate it was
/// resolved against — so a caller combining it with a second read can tell
/// whether both saw the same state (see `where_is`).
pub(crate) fn resolve_sighting_name(
    store: &WorldStore,
    name: &str,
) -> Result<(ResolveLookup, SnapshotCoordinate), AskError> {
    let snapshot = store.read_snapshot().map_err(AskError::Store)?;
    let coordinate = snapshot.coordinate().map_err(AskError::Store)?;
    if name.chars().count() > MAX_NAME_CHARS {
        return Ok((ResolveLookup::NotAName, coordinate));
    }
    let wanted = normalize_name(name);
    if wanted.is_empty() {
        return Ok((ResolveLookup::NotAName, coordinate));
    }
    let subjects = snapshot
        .sighting_subjects(RESOLVE_CANDIDATE_CEILING + 1)
        .map_err(AskError::Store)?;
    if subjects.len() > RESOLVE_CANDIDATE_CEILING {
        return Ok((ResolveLookup::TooManyCandidates, coordinate));
    }
    let mut matches: Vec<String> = subjects
        .into_iter()
        .filter(|s| normalize_name(s) == wanted)
        .collect();
    let lookup = match matches.len() {
        0 => ResolveLookup::NotSeen,
        1 => ResolveLookup::Resolved {
            subject: matches.remove(0),
        },
        _ => ResolveLookup::Ambiguous {
            candidates: matches,
        },
    };
    Ok((lookup, coordinate))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The same vectors the destination resolver's normalization is held to,
    /// so the copy cannot drift quietly from the contract it claims.
    #[test]
    fn normalization_matches_the_destination_contract() {
        assert_eq!(normalize_name("The Kitchen!"), "the kitchen");
        assert_eq!(normalize_name("  red_cup  "), "red cup");
        assert_eq!(normalize_name("Red--Cup"), "red cup");
        assert_eq!(normalize_name("cup #2"), "cup 2");
        assert_eq!(normalize_name("?!"), "");
        assert_eq!(normalize_name("café"), "caf");
    }
}
