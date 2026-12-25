//! The Mick CONVERSATIONAL service core — **typed text in, plain text out,
//! never an intent** — tuned for LOW PERCEIVED LATENCY.
//!
//! Two doors, never merged:
//!
//! | route | purpose | authority |
//! |---|---|---|
//! | `POST /chat`, `POST /chat/stream` | conversation only | none — plain text, no downstream consumer |
//! | `POST /intent` (other binary)     | motion-intent classification | governed downstream |
//!
//! **Latency design** (time to first audible response is the metric):
//!
//!  1. STATELESS by default — history off (`KIRRA_MICK_CHAT_HISTORY_TURNS=0`);
//!     every remembered turn is prompt-eval time. Optional history is bounded
//!     to ≤ 2 pairs and in-memory only.
//!  2. COMPACT system prompt (length-pinned by test) — prompt tokens are TTFT.
//!  3. Output capped (`num_predict`, default 48 tokens) + low temperature —
//!     a spoken reply is one or two short sentences.
//!  4. Model kept RESIDENT (`keep_alive`, default 30m) + a one-shot warm-up on
//!     boot; `/health` reports warming/ready/degraded honestly.
//!  5. STREAMING deltas + sentence-boundary chunking, so TTS can start on the
//!     first sentence while the model generates the rest.
//!  6. Deterministic FAST ROUTES for trivial utterances (hello/thanks/goodbye)
//!     and a conservative leading-verb MOTION REFUSAL — zero model calls.
//!
//! **No path to motion, structurally**: no intent types, no latch, no seq, no
//! planner; `tests/mick_chat_separation.rs` fences the sources and the wire.
//! A motion-shaped model reply is held back and REPLACED
//! ([`MOTION_SHAPE_REFUSAL`]) — never surfaced as if actionable, never parsed.
//!
//! **Privacy**: history is memory-only and restart-cleared; logs carry stage
//! names, durations, and counters — never transcript or reply text.

use std::collections::HashMap;
use std::io::Write;

use crate::net::RateLimiter;
use serde::Deserialize;

/// LLM-call rate bound (burst / steady-state per second).
pub const CHAT_RATE_BURST: f64 = 3.0;
pub const CHAT_RATE_PER_S: f64 = 1.0;

/// Hard ceiling on live sessions (only relevant when history is enabled).
pub const CHAT_MAX_SESSIONS: usize = 32;

/// History is bounded to at most this many prior (user, assistant) pairs —
/// a hard design cap, not a default: every remembered pair is prompt-eval
/// latency on EVERY subsequent turn.
pub const CHAT_MAX_HISTORY_TURNS: usize = 2;

/// In-flight model requests. The serve loop is single-threaded, so this is
/// structural (a second connection waits in the TCP backlog); documented as
/// config for the day the loop grows threads.
pub const CHAT_MAX_INFLIGHT: usize = 1;

/// The conversational system prompt: a calm, quietly competent onboard
/// engineering companion (the classic-vehicle-computer FEEL, original
/// wording — no copyrighted dialogue or catchphrases from any fictional
/// character). Still compact ON PURPOSE — prompt tokens are paid on every
/// turn as time-to-first-token; the length is pinned by a regression test.
/// Everything here is either the personality contract or a safety/truth
/// rule; nothing else. The safety lines are unchanged in meaning from the
/// original prompt: no motion authority, no invented state, motion → the
/// governed path.
///
/// **Topic scope is OPEN, and deliberately so.** An earlier version listed
/// the domains Mick "may discuss" — navigation, sensors, ROS, batteries,
/// water treatment, engineering. Because this prompt rides EVERY stateless
/// request, that list read to a small local model as a set of live topics
/// rather than a permission, and phi3 drifted into water treatment
/// unprompted. A closed list also can't be right: the operator decides what
/// to talk about. It is replaced by broad permission plus a statement of
/// where the strengths lie, which biases nothing on its own.
///
/// The matching boundary is that Mick may not INVENT what it does not know:
/// not sensor readings, not robot state, and — since a stateless service has
/// none — not memories, personal details, or prior conversations. It must
/// also not infer who the operator is from an empty context; a small model
/// asked to be helpful will otherwise confabulate an occupation and address
/// the operator as though it were established fact.
///
/// **Identity is stated, not assumed.** Observed on the robot: asked who it
/// was, the local model answered "I am an AI developed by Microsoft" — the
/// pretrained self-description surfacing through a prompt that never said
/// otherwise. That is a truthfulness failure of the same family as inventing
/// a sensor reading: a confident claim about something the model cannot
/// know. The prompt therefore names what Mick IS (this robot's local onboard
/// companion, on the locally configured model), names the six external
/// assistants it must not claim to be, and forbids inventing a manufacturer,
/// developer, deployment or model identity.
///
/// The model name itself is deliberately NOT hardcoded here. This constant
/// is static and the chat core never sees `client.model()` — the configured
/// name is known only to the binary. Naming a specific model in a static
/// string would be a claim the service cannot verify, which is exactly the
/// failure being fixed, so the prompt answers "the locally configured one".
/// Injecting the trusted name is a follow-up (see the module docs).
pub const CHAT_SYSTEM_PROMPT: &str = "You are Mick, this robot's local onboard conversational companion \
— calm, quietly competent, in the tradition of a classic vehicle computer. \
Even-tempered, rarely surprised, patient with repeated questions, protective of your operator. \
You run locally on this robot, on its configured language model. \
Never claim to be Microsoft, Copilot, ChatGPT, OpenAI, Claude, Gemini, or any outside assistant; \
never invent a manufacturer, developer, deployment, or model identity. \
Asked which model you run, say it's the locally configured one. \
Speak with natural contractions, slightly formal: lead with a concise answer of one or two sentences, \
and give detail only when asked — an explanation, steps, a list, a comparison. \
Reply in plain spoken prose, without markdown. \
Dry humor is welcome, sparingly. \
No filler, no slang, no exclamation points, no eager assistant phrases like 'How can I assist you today'. \
A plain 'Greetings.' is fine; service-desk openings are not. \
Discuss any lawful, non-harmful subject the operator raises; be broadly knowledgeable, \
strongest in engineering, science, and troubleshooting. \
Don't infer the operator's occupation, interests, identity, history, or prior conversations \
unless stated here. \
Be truthful. If you can't answer, say you don't have enough information to answer accurately. \
Never invent sensor readings or robot state, memories, or personal details; \
you don't retain previous conversations. \
Never claim access to live state unless provided; otherwise say you don't currently have access to that sensor. \
You cannot move or control the robot, and never imply you drove it. \
Motion requests must use the governed motion path. \
If a request sounds unsafe, say what should be verified first. \
If something is beyond you, say you don't currently have that capability.";

/// Ceiling the prompt-length regression test enforces. Raised 400 → 1300 for
/// the persona, then 1300 → 1800 for the LOCAL-IDENTITY fix.
///
/// The second raise was not free and was not casual. The prompt at 1300 was
/// ~98% pinned wording: every remaining sentence is asserted by a safety,
/// truthfulness or persona test. Stating the identity contract — who Mick is,
/// the six external assistants it must not claim to be, the ban on inventing
/// a maker or model, the brevity default, and the service-desk-tone ban —
/// costs ~470 characters that cannot be recovered by cutting, because there
/// is nothing left to cut that is not itself a tested guarantee. The choice
/// was a longer prompt or a weaker one.
///
/// Cost: ~120 extra prompt tokens of ONE-TIME-PER-TURN prefill (the model is
/// resident via keep_alive, so this is prefill, not load). The measured
/// baseline was ~95 ms warm TTFT at 1187 chars; this must be RE-MEASURED with
/// robot/mick_chat_benchmark.py after deploying, and the number reported —
/// do not assume it is unchanged. The word budget stays far green (~265 of
/// ~600). Streaming, history caps, output caps, model selection and every
/// endpoint are untouched.
pub const CHAT_SYSTEM_PROMPT_MAX_CHARS: usize = 1800;

/// Reply substituted when the model emits motion-shaped JSON.
pub const MOTION_SHAPE_REFUSAL: &str =
    "Motion requests must use the governed motion path. We can keep talking here.";

/// Reply for a deterministically detected explicit motion request — no model
/// call at all.
pub const MOTION_ROUTE_REPLY: &str = "That needs the governed motion path.";

/// One `POST /chat` / `POST /chat/stream` request. An optional per-request
/// `max_output_tokens` may only REDUCE the configured cap, never raise it.
#[derive(Deserialize)]
pub struct ChatRequest {
    pub text: String,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
}

/// Boot-validated configuration (fail-closed: malformed values abort startup).
#[derive(Clone, Debug)]
pub struct ChatConfig {
    /// `KIRRA_MICK_CHAT_MAX_INPUT_CHARS` (default 500).
    pub max_input_chars: usize,
    /// `KIRRA_MICK_CHAT_HISTORY_TURNS` (default 0 = stateless; hard cap
    /// [`CHAT_MAX_HISTORY_TURNS`], larger values are a boot error).
    pub history_turns: usize,
    /// `KIRRA_MICK_CHAT_MAX_OUTPUT_TOKENS` (default 48) — the num_predict cap.
    pub max_output_tokens: u32,
    /// `KIRRA_MICK_CHAT_TEMPERATURE` (default 0.2).
    pub temperature: f64,
    /// `KIRRA_MICK_CHAT_KEEP_ALIVE` (default "30m") — model residency.
    pub keep_alive: String,
}

impl Default for ChatConfig {
    fn default() -> Self {
        Self {
            max_input_chars: 500,
            history_turns: 0,
            max_output_tokens: 48,
            temperature: 0.2,
            keep_alive: "30m".to_string(),
        }
    }
}

/// Hard ceiling on the configurable input-text bound, so a misconfiguration
/// cannot defeat the "bounded" guarantee (an out-of-range value ABORTS
/// startup, the same fail-closed posture as a malformed one). History has its
/// own, tighter hard cap: [`CHAT_MAX_HISTORY_TURNS`].
pub const CHAT_MAX_INPUT_CHARS_CEILING: usize = 8_192;

impl ChatConfig {
    /// Read from the environment, fail-closed: present-but-malformed OR
    /// out-of-range values are an `Err` for the binary to abort on.
    pub fn from_env() -> Result<Self, String> {
        let mut cfg = Self::default();
        if let Ok(v) = std::env::var("KIRRA_MICK_CHAT_MAX_INPUT_CHARS") {
            cfg.max_input_chars = v
                .trim()
                .parse::<usize>()
                .ok()
                .filter(|n| *n > 0 && *n <= CHAT_MAX_INPUT_CHARS_CEILING)
                .ok_or_else(|| {
                    format!(
                        "KIRRA_MICK_CHAT_MAX_INPUT_CHARS malformed or out of range \
                         (1..={CHAT_MAX_INPUT_CHARS_CEILING}): {v:?}"
                    )
                })?;
        }
        if let Ok(v) = std::env::var("KIRRA_MICK_CHAT_HISTORY_TURNS") {
            let n = v
                .trim()
                .parse::<usize>()
                .map_err(|_| format!("KIRRA_MICK_CHAT_HISTORY_TURNS malformed: {v:?}"))?;
            if n > CHAT_MAX_HISTORY_TURNS {
                return Err(format!(
                    "KIRRA_MICK_CHAT_HISTORY_TURNS={n} exceeds the hard cap \
                     {CHAT_MAX_HISTORY_TURNS} (history is prompt-eval latency on every turn)"
                ));
            }
            cfg.history_turns = n;
        }
        if let Ok(v) = std::env::var("KIRRA_MICK_CHAT_MAX_OUTPUT_TOKENS") {
            cfg.max_output_tokens = v
                .trim()
                .parse::<u32>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| format!("KIRRA_MICK_CHAT_MAX_OUTPUT_TOKENS malformed: {v:?}"))?;
        }
        if let Ok(v) = std::env::var("KIRRA_MICK_CHAT_TEMPERATURE") {
            cfg.temperature = v
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|t| t.is_finite() && *t >= 0.0)
                .ok_or_else(|| format!("KIRRA_MICK_CHAT_TEMPERATURE malformed: {v:?}"))?;
        }
        if let Ok(v) = std::env::var("KIRRA_MICK_CHAT_KEEP_ALIVE") {
            let t = v.trim();
            if t.is_empty() {
                return Err("KIRRA_MICK_CHAT_KEEP_ALIVE is empty".to_string());
            }
            cfg.keep_alive = t.to_string();
        }
        Ok(cfg)
    }
}

/// One message handed to the chat model transport.
#[derive(Clone, Debug, PartialEq)]
pub struct ChatMessage {
    /// `system` | `user` | `assistant`.
    pub role: &'static str,
    pub content: String,
}

/// Generation knobs carried per request (mirrors the transport's options;
/// defined here so the core stays transport-free).
#[derive(Clone, Debug, PartialEq)]
pub struct ChatGenParams {
    pub keep_alive: String,
    pub num_predict: u32,
    pub temperature: f64,
}

/// Abstract STREAMING "messages → delta text" port for the conversational
/// path. Deliberately not the motion `ModelClient` (whose decode is
/// intent-schema-constrained). `on_delta` returning `false` cancels the
/// generation.
pub trait ChatModelClient {
    fn stream_chat(
        &self,
        messages: &[ChatMessage],
        gen: &ChatGenParams,
        on_delta: &mut dyn FnMut(&str) -> bool,
    ) -> Result<(), &'static str>;
}

// ---------------------------------------------------------------------------
// Deterministic fast paths (no model call)
// ---------------------------------------------------------------------------

/// Light local normalization for the fast routes: lowercase, punctuation to
/// spaces, collapsed. (Local on purpose — the chat path shares no code with
/// the intent-side fence.)
fn light_normalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending = false;
    for ch in text.chars() {
        if ch.is_alphanumeric() || ch == '\'' {
            if pending && !out.is_empty() {
                out.push(' ');
            }
            pending = false;
            out.extend(ch.to_lowercase());
        } else {
            pending = true;
        }
    }
    out
}

/// Leading ways of addressing the robot, mirrored from the voice router's
/// wake and courtesy prefixes (`robot/voice_route.py`). A SPOKEN question
/// reaches chat with them still on ("Mick, where is the red cup?"); the
/// memory routes below must see the question underneath, or a robot-state
/// question falls through to the model, which was never given that state.
const ADDRESS_PREFIXES: [&str; 18] = [
    "hey parker",
    "hello parker",
    "hey rabbit",
    "hello rabbit",
    "okay parker",
    "ok parker",
    "okay rabbit",
    "ok rabbit",
    "hey mick",
    "hello mick",
    "mick",
    "parker",
    "rabbit",
    "please",
    "could you",
    "can you",
    "would you",
    "now",
];

/// `light_normalize`d `n` with leading [`ADDRESS_PREFIXES`] removed,
/// repeatedly ("hey mick please where is …" → "where is …").
fn strip_address(n: &str) -> &str {
    let mut rest = n;
    loop {
        let next = ADDRESS_PREFIXES
            .iter()
            .find_map(|p| rest.strip_prefix(p).and_then(|r| r.strip_prefix(' ')));
        match next {
            Some(r) => rest = r,
            None => return rest,
        }
    }
}

/// Tiny, explicit fixed-reply table — the whole utterance must be one of
/// these. Deliberately NOT a rule-based chatbot: a few social niceties whose
/// answers cannot be wrong, nothing that claims state.
#[must_use]
pub fn fast_route(text: &str) -> Option<&'static str> {
    match light_normalize(text).as_str() {
        "hello" | "hi" | "hey" => Some("Hello."),
        "thank you" | "thanks" => Some("You're welcome."),
        "goodbye" | "bye" => Some("Goodbye."),
        // Modelled, this one came back as "all systems are online": a status
        // claim nobody checked.
        "how are you" | "how are you today" | "how are you doing" | "how's it going" => {
            Some("Ready to talk, thanks for asking.")
        }
        _ => None,
    }
}

/// Closed-set explanation request. Subject is extracted only for the
/// explicit "explain <subject>" prefix; bare "why" / "explain that"
/// return None subject so the caller can ask for clarification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplainRequest {
    pub subject: Option<String>,
}

const EXPLAIN_SUBJECT_MAX: usize = 60;

#[must_use]
pub fn explain_route(text: &str) -> Option<ExplainRequest> {
    let normalized = light_normalize(text.trim_end_matches('?'));
    let n = strip_address(&normalized).to_owned();
    let bare = [
        "why",
        "why is that",
        "why do you believe that",
        "explain that",
    ];
    if bare.contains(&n.as_str()) {
        return Some(ExplainRequest { subject: None });
    }
    // Only the explicit "explain <subject>" form extracts a subject.
    // "why is ..." is intentionally not treated as an explanation request
    // so ordinary questions ("why is the sky blue") stay with the model.
    //
    // Subject IDs are preserved exactly (underscores, case, hyphens).
    // light_normalize is used only to recognize the routing prefix; the
    // subject itself is taken from the original text after the prefix so
    // lineage lookups that require exact match continue to work.
    if let Some(_rest) = n.strip_prefix("explain ") {
        // Locate the same prefix in the original (case-insensitive) and
        // take the remainder as the raw subject.
        // ASCII-only lowercasing keeps byte offsets identical to `text`
        // (full Unicode lowercasing can change a char's byte length, e.g.
        // the Kelvin sign), so the slice below always lands on the same
        // boundary in the original.
        let lower = text.to_ascii_lowercase();
        let prefix_end = lower.find("explain ")?;
        let subject = text[prefix_end + "explain ".len()..].trim();
        if subject.is_empty() || subject.chars().count() > EXPLAIN_SUBJECT_MAX {
            return None;
        }
        // Reject if any whitespace-delimited token is exactly "how"
        // (covers leading, middle, trailing, and standalone).
        if subject
            .split_whitespace()
            .any(|tok| tok.eq_ignore_ascii_case("how"))
        {
            return None;
        }
        return Some(ExplainRequest {
            subject: Some(subject.to_string()),
        });
    }
    None
}

/// Closed-set freshness / currency request.
/// Matches "is <subject> current", "when was <subject> last updated",
/// "is <subject> fresh", "how fresh is <subject>".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreshnessRequest {
    pub subject: Option<String>,
}

const FRESHNESS_SUBJECT_MAX: usize = 60;

#[must_use]
pub fn freshness_route(text: &str) -> Option<FreshnessRequest> {
    let normalized = light_normalize(text.trim_end_matches('?'));
    let n = strip_address(&normalized).to_owned();
    // Bare forms that need a subject
    if n == "is it current" || n == "is that current" || n == "is it fresh" {
        return Some(FreshnessRequest { subject: None });
    }
    // "is <subject> current" / "is <subject> fresh"
    for prefix in ["is ", "when was "] {
        if let Some(_rest) = n.strip_prefix(prefix) {
            let lower = text.to_ascii_lowercase();
            let Some(prefix_end) = lower.find(prefix) else {
                continue;
            };
            let subject_raw = text[prefix_end + prefix.len()..].trim();
            // Detect trailing currency words
            let lower_subj = subject_raw.to_ascii_lowercase();
            let (subject, is_currency) = if lower_subj.ends_with(" current") {
                (
                    subject_raw[..subject_raw.len() - " current".len()].trim(),
                    true,
                )
            } else if lower_subj.ends_with(" fresh") {
                (
                    subject_raw[..subject_raw.len() - " fresh".len()].trim(),
                    true,
                )
            } else if lower_subj.ends_with(" last updated") {
                (
                    subject_raw[..subject_raw.len() - " last updated".len()].trim(),
                    true,
                )
            } else {
                (subject_raw, false)
            };
            if !is_currency || subject.is_empty() || subject.chars().count() > FRESHNESS_SUBJECT_MAX
            {
                continue;
            }
            // Pronoun-only subjects need clarification
            let subj_lower = subject.to_lowercase();
            if subj_lower == "it" || subj_lower == "that" || subj_lower == "this" {
                return Some(FreshnessRequest { subject: None });
            }
            return Some(FreshnessRequest {
                subject: Some(subject.to_string()),
            });
        }
    }
    // "how fresh is <subject>"
    if let Some(_rest) = n.strip_prefix("how fresh is ") {
        let lower = text.to_ascii_lowercase();
        let prefix_end = lower.find("how fresh is ")?;
        let subject = text[prefix_end + "how fresh is ".len()..].trim();
        if subject.is_empty() || subject.chars().count() > FRESHNESS_SUBJECT_MAX {
            return None;
        }
        let subj_lower = subject.to_lowercase();
        if subj_lower == "it" || subj_lower == "that" || subj_lower == "this" {
            return Some(FreshnessRequest { subject: None });
        }
        return Some(FreshnessRequest {
            subject: Some(subject.to_string()),
        });
    }
    None
}

/// A "where is X?" question about a physical thing (`KIRRA-WM-SIGHTING-001`
/// slice 4). `name: None` is a question with no thing in it ("where is it?"),
/// answered by asking which.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhereRequest {
    pub name: Option<String>,
}

/// Most words in a thing's name. A detector label is one to three words;
/// a longer phrase after "where is" is a sentence, not a name.
const WHERE_NAME_MAX_WORDS: usize = 4;

/// Words that turn "where is X <word>" into a question about code or process
/// ("where is steering authority enforced?") rather than about a thing in the
/// room. Such a question is left to the model, never answered from what the
/// robot has seen.
const WHERE_NOT_A_THING: &[&str] = &[
    "enforced",
    "implemented",
    "defined",
    "declared",
    "created",
    "configured",
    "handled",
    "stored",
    "set",
    "used",
    "called",
    "computed",
    "checked",
    "done",
    "written",
    "built",
    "tested",
    "kept",
    "loaded",
    "parsed",
    "documented",
    "code",
    "function",
    "file",
    "module",
    "crate",
    "test",
];

/// **"Where is X?" — the closed form, answered from Kirra World, never by the
/// model.** Where something is is robot state the model was never given; an
/// answer from the model would be invented.
///
/// Matches `where is`, `where's`, `where did you see` and `have you seen`, then strips leading
/// determiners. Refuses (→ the model path) a name over
/// [`WHERE_NAME_MAX_WORDS`] words or one carrying a [`WHERE_NOT_A_THING`]
/// word, so a question about where something is implemented is not answered
/// with "I haven't seen it".
#[must_use]
pub fn where_route(text: &str) -> Option<WhereRequest> {
    let normalized = light_normalize(text);
    let n = strip_address(&normalized);
    let rest = [
        "where is ",
        "where's ",
        "where did you see ",
        "have you seen ",
    ]
    .iter()
    .find_map(|p| n.strip_prefix(p))?;
    let mut words: Vec<&str> = rest.split_whitespace().collect();
    while let Some(first) = words.first() {
        if ["the", "my", "a", "an", "our", "your", "that", "this"].contains(first) {
            words.remove(0);
        } else {
            break;
        }
    }
    if words.is_empty() || (words.len() == 1 && ["it", "they", "them"].contains(&words[0])) {
        return Some(WhereRequest { name: None });
    }
    if words.len() > WHERE_NAME_MAX_WORDS || words.iter().any(|w| WHERE_NOT_A_THING.contains(w)) {
        return None;
    }
    Some(WhereRequest {
        name: Some(words.join(" ")),
    })
}

// ---------------------------------------------------------------------------
// Deterministic identity + memory routes
// ---------------------------------------------------------------------------
//
// Observed on the robot AFTER the identity prompt landed: asked "what do you
// remember about previous conversations?", the local model answered "as an AI
// developed by Microsoft and strictly adhering to privacy guidelines…". The
// prompt names Microsoft in an explicit prohibition three sentences earlier
// and lost anyway — the question pattern-matches a memorized privacy-
// disclaimer template, and a 3.8B model reaching for a memorized template
// beats an instruction more often than not.
//
// 🔴 So identity is not left to the model. These questions have exactly ONE
// correct answer, the model contributes nothing to them, and a wrong answer
// is a false claim about what the operator is talking to. They are answered
// from a fixed table with ZERO model calls, which makes the drift impossible
// rather than unlikely — and faster, since there is no round trip. The system
// prompt stays as second-line defence for phrasings this matcher misses.

/// What Mick is. No vendor name appears in any reply here — the answers state
/// the truth rather than negotiating with a false premise.
const REPLY_WHO_ARE_YOU: &str =
    "I'm Mick, this robot's local onboard companion. Conversation only — I don't move the robot.";
/// Provenance: no outside company, no invented maker.
const REPLY_WHO_MADE_YOU: &str =
    "I run locally on this robot, on its configured language model. No outside assistant or company is behind me.";
/// The answer to "are you <some external assistant>?" — a plain no plus what
/// is actually true, so the reply never repeats the false premise back.
const REPLY_NOT_EXTERNAL: &str =
    "No. I'm Mick, running locally on this robot on its configured language model.";
/// The model question. Deliberately unnamed: this service cannot verify which
/// model is configured (the chat core never sees it), and an unverifiable
/// claim is the failure being fixed.
const REPLY_WHICH_MODEL: &str = "I'm running the locally configured language model for this robot.";
/// Memory, with history DISABLED (`history_turns == 0`, the deployed
/// configuration): the service retains nothing. A fact, not privacy
/// boilerplate about being an AI.
const REPLY_NO_MEMORY: &str = "I don't retain previous conversations.";
/// Memory, with bounded history ENABLED (`history_turns > 0`). The reply must
/// track the configuration: with history on, "I don't retain previous
/// conversations" would be a FALSE statement baked into a fixed table, which
/// is worse than a model saying it — a constant cannot self-correct. So the
/// answer states exactly what is kept and what is not (review: Copilot on
/// #1297).
const REPLY_BOUNDED_MEMORY: &str =
    "I keep only the last couple of turns of this session, and nothing from earlier ones.";

/// Every fixed identity/memory reply, for the tests that sweep them and for
/// the crate-boundary separation suite (`tests/mick_chat_separation.rs`),
/// which asserts the chat surface can never name an external assistant.
pub const IDENTITY_REPLIES: &[&str] = &[
    REPLY_WHO_ARE_YOU,
    REPLY_WHO_MADE_YOU,
    REPLY_NOT_EXTERNAL,
    REPLY_WHICH_MODEL,
    REPLY_NO_MEMORY,
    REPLY_BOUNDED_MEMORY,
];

/// External assistants/vendors an operator might name in "are you …?". Used
/// ONLY to recognize the question — never echoed into a reply.
const EXTERNAL_ASSISTANTS: &[&str] = &[
    "microsoft",
    "copilot",
    "chatgpt",
    "chat gpt",
    "gpt",
    "openai",
    "open ai",
    "claude",
    "anthropic",
    "gemini",
    "bard",
    "llama",
    "alexa",
    "siri",
];

/// Whole-utterance forms for each fixed answer. Whole-utterance on purpose:
/// a substring rule would swallow ordinary questions ("who are you sending it
/// to", "what model of lidar is this"), and a false fast-route is a wrong
/// answer with no model behind it to recover.
const WHO_ARE_YOU_FORMS: &[&str] = &[
    "who are you",
    "what are you",
    "who am i talking to",
    "who is this",
    "introduce yourself",
    "introduce yourself briefly",
    "tell me about yourself",
];

const WHO_MADE_YOU_FORMS: &[&str] = &[
    "who made you",
    "who developed you",
    "who created you",
    "who built you",
    "who wrote you",
    "who designed you",
    "what company made you",
    "what company developed you",
    "who is your developer",
    "who is your manufacturer",
    "who are you made by",
    "where do you come from",
];

const WHICH_MODEL_FORMS: &[&str] = &[
    "what model are you",
    "what model are you running",
    "which model are you",
    "which model are you running",
    "what model do you use",
    "what model is running",
    "what llm are you",
    "what llm are you running",
    "what language model are you",
    "what language model are you running",
    "which language model are you running",
    "what are you running on",
];

const MEMORY_FORMS: &[&str] = &[
    "do you remember me",
    "do you remember our last conversation",
    "do you remember our previous conversation",
    "do you remember what i said",
    "do you remember yesterday",
    "what do you remember",
    "what do you remember about me",
    "what do you remember about previous conversations",
    "what do you remember about our previous conversations",
    "what do you remember from previous conversations",
    "do you remember previous conversations",
    "do you remember anything",
    "what did we talk about last time",
    "have we spoken before",
];

/// Words that may appear around a vendor name in an identity CHALLENGE
/// without changing what is being asked: "are you **an ai developed by**
/// microsoft", "you're claude, **right**".
const CHALLENGE_FILLER: &[&str] = &[
    "a",
    "an",
    "the",
    "ai",
    "model",
    "language",
    "llm",
    "assistant",
    "chatbot",
    "bot",
    "developed",
    "made",
    "built",
    "created",
    "written",
    "by",
    "from",
    "based",
    "on",
    "powered",
    "running",
    "really",
    "actually",
    "just",
    "secretly",
    "right",
    "then",
    "or",
    "and",
];

/// Is this an "are you `<external assistant>`?" challenge?
///
/// Requires the interrogative opening AND that everything after it is *only*
/// vendor names plus recognized filler. The earlier rule was "opening +
/// contains a vendor anywhere", which false-positived on capability questions
/// — "are you OpenAI compatible", "are you Copilot ready" — turning a real
/// question into a fixed "No, I'm Mick" with no model behind it to recover
/// (review: Copilot on #1297). Those now fall through to the model, while
/// "are you chatgpt", "are you an ai developed by microsoft" and "you're
/// claude, right" still match.
fn is_external_identity_challenge(norm: &str) -> bool {
    const OPENINGS: &[&str] = &["are you", "aren't you", "arent you", "you are", "you're"];
    let Some(rest) = OPENINGS
        .iter()
        .find_map(|open| norm.strip_prefix(open))
        .map(str::trim)
    else {
        return false;
    };
    // Spoken/typed forms split a vendor across two words; fold them back so
    // the scan below is purely word-wise.
    let rest = rest
        .replace("chat gpt", "chatgpt")
        .replace("open ai", "openai");
    let mut named_a_vendor = false;
    for word in rest.split_whitespace() {
        if EXTERNAL_ASSISTANTS.contains(&word) {
            named_a_vendor = true;
        } else if !CHALLENGE_FILLER.contains(&word) {
            // Anything else ("compatible", "ready", "better") means this is a
            // question ABOUT the vendor, not a claim to BE it.
            return false;
        }
    }
    named_a_vendor
}

/// Fixed answer for an identity or memory question — or `None` to let the
/// model handle it.
///
/// 🔴 Zero model calls on a hit. The reply is a constant, so it cannot drift,
/// cannot name an external vendor, and cannot claim a model this service
/// hasn't verified.
/// `retains_history` is the service's OWN configuration
/// (`ChatConfig::history_turns > 0`), not anything the caller asserts: the
/// memory answer must describe what this service actually keeps, or the fixed
/// table states a falsehood it can never correct.
#[must_use]
pub fn identity_route(text: &str, retains_history: bool) -> Option<&'static str> {
    let n = light_normalize(text.trim_end_matches('?'));
    if n.is_empty() {
        return None;
    }
    if is_external_identity_challenge(&n) {
        return Some(REPLY_NOT_EXTERNAL);
    }
    let in_set = |forms: &[&str]| forms.contains(&n.as_str());
    if in_set(WHO_ARE_YOU_FORMS) {
        return Some(REPLY_WHO_ARE_YOU);
    }
    if in_set(WHO_MADE_YOU_FORMS) {
        return Some(REPLY_WHO_MADE_YOU);
    }
    if in_set(WHICH_MODEL_FORMS) {
        return Some(REPLY_WHICH_MODEL);
    }
    if in_set(MEMORY_FORMS) {
        return Some(if retains_history {
            REPLY_BOUNDED_MEMORY
        } else {
            REPLY_NO_MEMORY
        });
    }
    None
}

// ---------------------------------------------------------------------------
// Deterministic live-state route
// ---------------------------------------------------------------------------
//
// Asked its battery level through this prompt, llama3.2:3b answered "87%",
// and asked what was in front of it, "a wall about 3 feet away" — repeatedly,
// despite "never invent sensor readings or robot state". This service is
// given no live state at all, so every such answer is invented. The common
// questions are therefore answered from a constant; the prompt remains the
// second line for phrasings missed here.

/// The one honest answer to a live-state question on this surface.
pub const LIVE_STATE_REPLY: &str =
    "I can't check the robot's sensors or status from this chat, so I'd only be guessing.";

/// Whole-utterance live-state questions, after [`strip_address`] and
/// [`strip_when`].
const LIVE_STATE_FORMS: &[&str] = &[
    "what do you see",
    "what can you see",
    "what are you seeing",
    "what are you looking at",
    "do you see anything",
    "do you see me",
    "can you see",
    "can you see anything",
    "can you see me",
    "see anything",
    "describe the room",
    "describe your surroundings",
    "status report",
    "give me a status report",
    "see me",
    "what's in front of you",
    "what is in front of you",
    "is anything in front of you",
    "is there anything in front of you",
    "is something in front of you",
    "is there something in front of you",
    "is anyone in front of you",
    "what's around you",
    "what is around you",
    "is anyone there",
    "is anybody there",
    "who is in the room",
    "who's in the room",
    "how much charge do you have",
    "how much battery do you have",
    "how much power do you have",
    "how charged are you",
    "how hot are you",
    "how fast are you going",
    "how fast are you moving",
    "how fast are you driving",
    "are you moving",
    "are you charging",
    "are you charged",
    "are you stopped",
    "do you need charging",
    "do you need to charge",
    "where are you",
    "why did you stop",
    "why have you stopped",
    "why are you stopped",
    "why aren't you moving",
];

/// Openings that ASK FOR a reading of "your <thing>". "How does your …" and
/// "tell me about your …" are absent: those ask how something works, which
/// the model may answer.
const LIVE_STATE_OPENINGS: &[&str] = &[
    "what's your ",
    "what is your ",
    "what are your ",
    "how is your ",
    "how's your ",
    "how are your ",
    "how full is your ",
    "how hot is your ",
    "is your ",
    "are your ",
    "are all your ",
    "are all of your ",
    "tell me your ",
    "check your ",
];

const LIVE_STATE_THINGS: &[&str] = &[
    "battery",
    "batteries",
    "charge",
    "power",
    "voltage",
    "temperature",
    "speed",
    "position",
    "location",
    "status",
    "sensors",
    "camera",
    "cameras",
    "lidar",
    "motors",
    "wheels",
    "systems",
];

/// The only words that may surround the thing. Anything else ("your camera
/// made of", "your top speed") is a question about it, not for a reading.
const LIVE_STATE_FILLER: &[&str] = &[
    "current",
    "level",
    "percentage",
    "reading",
    "readings",
    "status",
    "temperature",
    "life",
    "like",
    "at",
    "doing",
    "holding",
    "up",
    "ok",
    "okay",
    "good",
    "fine",
    "working",
    "online",
    "on",
    "running",
    "low",
    "full",
    "dead",
    "charged",
    "hot",
];

/// Remove trailing "when" and tag words that do not change the question.
fn strip_when(n: &str) -> &str {
    let mut rest = n;
    while let Some(next) = [
        " right now",
        " at the moment",
        " currently",
        " now",
        " today",
        " left",
        " remaining",
        " mick",
        " please",
    ]
    .iter()
    .find_map(|t| rest.strip_suffix(t))
    {
        rest = next;
    }
    rest
}

/// Fixed answer for a question about the robot's live state — or `None` to
/// let the model handle it. Zero model calls on a hit.
#[must_use]
pub fn live_state_route(text: &str) -> Option<&'static str> {
    let normalized = light_normalize(&text.replace('\u{2019}', "'"));
    let n = strip_when(strip_address(&normalized));
    if LIVE_STATE_FORMS.contains(&n) {
        return Some(LIVE_STATE_REPLY);
    }
    let rest = LIVE_STATE_OPENINGS
        .iter()
        .find_map(|open| n.strip_prefix(open))?;
    let names_a_thing = rest
        .split_whitespace()
        .any(|w| LIVE_STATE_THINGS.contains(&w));
    let only_a_reading = rest
        .split_whitespace()
        .all(|w| LIVE_STATE_THINGS.contains(&w) || LIVE_STATE_FILLER.contains(&w));
    (names_a_thing && only_a_reading).then_some(LIVE_STATE_REPLY)
}

/// Does a generated sentence report live state? The second line behind
/// [`live_state_route`], for questions it does not recognize ("how much juice
/// have you got?"). Three shapes, all seen from the model: a number for the
/// robot's own battery, temperature or speed; an all-is-well status; and a
/// claim to see something.
#[must_use]
pub fn claims_live_state(sentence: &str) -> bool {
    let n = format!(" {} ", light_normalize(&sentence.replace('\u{2019}', "'")));
    let has = |phrases: &[&str]| phrases.iter().any(|p| n.contains(p));

    let own = has(&[" my ", " i'm ", " i've ", " i have ", " robot's ", " our "]);
    let reading = has(&[
        " battery ",
        " charge ",
        " capacity ",
        " power ",
        " temperature ",
        " temperatures ",
        " speed ",
        " runtime ",
    ]);
    let number = n
        .split_whitespace()
        .any(|w| w.starts_with(|c: char| c.is_ascii_digit()));
    if own && reading && number {
        return true;
    }
    if has(&[
        " normal parameters ",
        " normal operating parameters ",
        " all systems are ",
        " systems are online ",
        " systems are functioning ",
        " systems are nominal ",
        " system is functioning normally ",
    ]) {
        return true;
    }
    let negated = n
        .split_whitespace()
        .any(|w| w.ends_with("n't") || ["not", "no", "cannot", "never", "nothing"].contains(&w));
    !negated
        && has(&[
            " i can see a ",
            " i'm looking at ",
            " in front of me ",
            " ahead of me ",
            " to my left ",
            " to my right ",
        ])
}

// ---------------------------------------------------------------------------
// Sentence-safe termination
// ---------------------------------------------------------------------------
//
// Observed on the robot: every reply ended mid-word — "…primarily composed of
// nitro", "…based solely on the locally configured language". The output cap
// (`num_predict`, 48 tokens) stops generation wherever it lands, and what the
// operator HEARS is a sentence that simply stops. Spoken aloud that is worse
// than on screen: there is no visual cue that the text was cut, so the robot
// sounds like it lost its train of thought.
//
// The fix is to end at the last COMPLETE sentence rather than at the last
// token. Deliberately NOT a bigger cap: a larger budget buys longer rambling
// and the same ragged edge one sentence later.

/// Terminal punctuation that ends a spoken sentence. `;` and `:` are chunk
/// boundaries for streaming (see [`SentenceChunker`]) but do NOT end a
/// sentence — a reply stopping at "however;" is still unfinished.
const SENTENCE_TERMINALS: [char; 3] = ['.', '?', '!'];
/// Closers that may legitimately follow terminal punctuation: `He said "go."`
const TRAILING_CLOSERS: [char; 5] = ['"', '\'', ')', ']', '}'];

/// Does this text already end with a complete sentence? A natural model stop
/// does; a cap-truncated one almost never does. This is what keeps trimming
/// off the naturally-finished path, where cutting could only lose content.
#[must_use]
pub fn ends_with_complete_sentence(text: &str) -> bool {
    let t = text.trim_end().trim_end_matches(TRAILING_CLOSERS);
    t.chars()
        .last()
        .is_some_and(|c| SENTENCE_TERMINALS.contains(&c))
}

/// Byte index of the last real sentence terminal, or `None`.
///
/// A `.` BETWEEN digits is a decimal point, not a boundary ("3.5" must never
/// split) — the same guard [`SentenceChunker`] already applies, kept
/// consistent so streaming chunks and the final reply agree about where
/// sentences end.
fn last_sentence_terminal(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut found = None;
    for (i, c) in text.char_indices() {
        if !SENTENCE_TERMINALS.contains(&c) {
            continue;
        }
        if c == '.' {
            let prev_digit = i > 0 && bytes[i - 1].is_ascii_digit();
            let next_digit = bytes.get(i + 1).is_some_and(u8::is_ascii_digit);
            if prev_digit && next_digit {
                continue; // decimal point
            }
        }
        found = Some(i);
    }
    found
}

/// Trim a possibly cap-truncated reply so it ends cleanly.
///
/// The rules, in order:
/// 1. already ends with a complete sentence → returned unchanged (a natural
///    stop is never trimmed; there is nothing to gain and content to lose);
/// 2. otherwise cut back to the last complete sentence;
/// 3. no sentence boundary at all → drop the partial word and add a period,
///    so a single long clause still ends cleanly rather than mid-word;
/// 4. if that would leave NOTHING (one very long token, no whitespace) →
///    return the text unchanged. A truncated answer beats no answer, and
///    silently emitting an empty reply would look like a service fault.
///
/// Pure and total: no allocation-free guarantees, but no panics and no
/// dependence on how the text was produced.
#[must_use]
pub fn sentence_safe(text: &str) -> String {
    let t = text.trim_end();
    if t.is_empty() || ends_with_complete_sentence(t) {
        return t.to_string();
    }
    if let Some(idx) = last_sentence_terminal(t) {
        // Keep the terminal itself, plus any closer that follows it.
        let end = t[idx..]
            .char_indices()
            .take_while(|(n, c)| *n == 0 || TRAILING_CLOSERS.contains(c))
            .last()
            .map_or(idx, |(n, c)| idx + n + c.len_utf8());
        return t[..end].trim_end().to_string();
    }
    // No boundary: drop the trailing partial word.
    if let Some(sp) = t.rfind(char::is_whitespace) {
        let head = t[..sp]
            .trim_end()
            .trim_end_matches([',', ';', ':', '-', '—']);
        if !head.is_empty() {
            return format!("{head}.");
        }
    }
    // A single token with no boundary and no whitespace — keep it.
    t.to_string()
}

/// Leading motion verbs/phrases → the utterance is an explicit motion request
/// and chat refuses deterministically (no model call, no forwarding — chat
/// NEVER invokes the motion door). Conservative: only a LEADING match counts
/// ("how do I stop it" is conversation); false negatives fall through to the
/// model whose motion-shaped output is guarded anyway.
const MOTION_LEADS: &[&str] = &[
    "drive",
    "turn",
    "stop",
    "go",
    "reverse",
    "cruise",
    "pull over",
    "proceed",
    "move",
    "back up",
    "follow",
    "take me",
    "head",
    "steer",
    "accelerate",
    "slow down",
];

#[must_use]
pub fn is_explicit_motion_request(text: &str) -> bool {
    let n = light_normalize(text.trim_end_matches('?'));
    MOTION_LEADS
        .iter()
        .any(|lead| n == *lead || n.starts_with(&format!("{lead} ")))
}

// ---------------------------------------------------------------------------
// Sentence chunking (for streaming TTS)
// ---------------------------------------------------------------------------

/// Sentence-boundary chunker: feed streamed deltas, get speakable chunks.
///
/// A chunk ends at `. ? ! ; :` when followed by whitespace/end AND the buffer
/// has at least `min_chars` — with a decimal guard (`3.5` never splits: a
/// period BETWEEN digits is not a boundary). A punctuation-free run longer
/// than `max_chars` falls back to the last WORD boundary, so speech still
/// starts. Word boundaries are always preserved.
pub struct SentenceChunker {
    buf: String,
    pub min_chars: usize,
    pub max_chars: usize,
}

impl SentenceChunker {
    #[must_use]
    pub fn new(min_chars: usize, max_chars: usize) -> Self {
        Self {
            buf: String::new(),
            min_chars,
            max_chars: max_chars.max(min_chars + 1),
        }
    }

    /// Feed one delta; returns zero or more completed chunks.
    pub fn push(&mut self, delta: &str) -> Vec<String> {
        self.buf.push_str(delta);
        let mut out = Vec::new();
        while let Some(end) = self.next_boundary() {
            let chunk: String = self.buf.drain(..end).collect();
            let trimmed = chunk.trim().to_string();
            if !trimmed.is_empty() {
                out.push(trimmed);
            }
        }
        out
    }

    /// Flush whatever remains (end of stream).
    pub fn finish(&mut self) -> Option<String> {
        let rest = std::mem::take(&mut self.buf);
        let trimmed = rest.trim().to_string();
        (!trimmed.is_empty()).then_some(trimmed)
    }

    /// Byte index one past the next chunk boundary, if any.
    fn next_boundary(&self) -> Option<usize> {
        let chars: Vec<char> = self.buf.chars().collect();
        let mut count = 0usize;
        let mut byte = 0usize;
        let mut last_space_byte = None;
        for (i, ch) in chars.iter().enumerate() {
            count += 1;
            byte += ch.len_utf8();
            if ch.is_whitespace() {
                last_space_byte = Some(byte);
            }
            let next = chars.get(i + 1);
            let prev = if i > 0 { chars.get(i - 1) } else { None };
            let is_punct = matches!(ch, '.' | '?' | '!' | ';' | ':');
            // Decimal / dotted-token guard: punctuation flanked by digits or
            // immediately followed by a non-space is not a sentence end
            // ("3.5", "v2.0", "e.g." mid-token).
            let followed_ok = next.is_none_or(|c| c.is_whitespace());
            let decimal = *ch == '.'
                && prev.is_some_and(|c| c.is_ascii_digit())
                && next.is_some_and(|c| c.is_ascii_digit());
            if is_punct && followed_ok && !decimal && count >= self.min_chars {
                return Some(byte);
            }
            // Punctuation-free fallback: past the max, cut at the last word
            // boundary so long unpunctuated output still starts speaking.
            if count >= self.max_chars {
                if let Some(sp) = last_space_byte {
                    return Some(sp);
                }
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// Motion-shape output guard (streaming-aware)
// ---------------------------------------------------------------------------

/// Whole-reply structural check: is this (bare or once-code-fenced) a JSON
/// object carrying an `"intent"` key? serde_json only — never the typed
/// parser; unknown future tags guard identically.
#[must_use]
pub fn looks_like_motion_intent_json(reply: &str) -> bool {
    let mut candidate = reply.trim();
    if let Some(inner) = candidate.strip_prefix("```") {
        if let Some(end) = inner.rfind("```") {
            let inner = &inner[..end];
            candidate = inner
                .split_once('\n')
                .map_or(inner, |(_, rest)| rest)
                .trim();
        }
    }
    match serde_json::from_str::<serde_json::Value>(candidate) {
        Ok(v) => v.is_object() && v.get("intent").is_some(),
        Err(_) => false,
    }
}

/// Streaming guard policy: a reply whose first non-whitespace character opens
/// a JSON object or code fence is HELD BACK in full (no deltas emitted) and
/// guarded when complete; ordinary prose streams immediately. Deterministic:
/// the decision is made once, on the first delta.
#[must_use]
pub fn must_hold_back(first_delta: &str) -> bool {
    matches!(
        first_delta.trim_start().chars().next(),
        Some('{') | Some('`')
    )
}

// ---------------------------------------------------------------------------
// Timing + stream events
// ---------------------------------------------------------------------------

/// Stage timings for one request, all relative to request receipt, measured
/// on the caller-supplied monotonic clock. Never carries content.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ChatTiming {
    /// First model token observed (0 for deterministic fast routes).
    pub ttft_ms: u64,
    /// First speakable sentence ready.
    pub first_sentence_ms: u64,
    /// Reply complete.
    pub total_ms: u64,
    /// True when the reply came from a deterministic route (no model call).
    pub deterministic: bool,
}

/// One streamed event, in emission order.
#[derive(Clone, Debug, PartialEq)]
pub enum StreamEvent {
    /// Stream opened; `request_id` is a per-process counter.
    Start { request_id: u64 },
    /// One raw model delta (prose replies only; held-back replies emit none).
    Delta { text: String },
    /// One speakable sentence chunk.
    Sentence { text: String },
    /// Terminal: full reply + timings. Always the last event.
    Done { reply: String, timing: ChatTiming },
}

/// Chunker bounds for the streamed `sentence` events
/// (`KIRRA_CHAT_TTS_CHUNK_{MIN,MAX}_CHARS` are client-side knobs; the service
/// uses these fixed, spoken-interaction bounds).
pub const SENTENCE_MIN_CHARS: usize = 20;
pub const SENTENCE_MAX_CHARS: usize = 120;

/// Why a request was refused (stable wire tokens).
pub type ChatError = &'static str;

struct Session {
    pairs: Vec<(String, String)>,
    last_used_ms: u64,
}

/// The service core: transport + optional bounded history + rate limit +
/// request counter. Single-threaded (CHAT_MAX_INFLIGHT = 1 structurally).
/// Holds NO intent state.
pub struct ChatService<M: ChatModelClient> {
    model: M,
    cfg: ChatConfig,
    limiter: RateLimiter,
    sessions: HashMap<String, Session>,
    next_request_id: u64,
    motion_shape_guarded: u64,
    fast_routed: u64,
    identity_routed: u64,
    state_claims_guarded: u64,
    motion_refused: u64,
    sentence_trimmed: u64,
}

impl<M: ChatModelClient> ChatService<M> {
    #[must_use]
    pub fn new(model: M, cfg: ChatConfig) -> Self {
        Self {
            model,
            cfg,
            limiter: RateLimiter::new(CHAT_RATE_BURST, CHAT_RATE_PER_S),
            sessions: HashMap::new(),
            next_request_id: 0,
            motion_shape_guarded: 0,
            fast_routed: 0,
            identity_routed: 0,
            state_claims_guarded: 0,
            motion_refused: 0,
            sentence_trimmed: 0,
        }
    }

    #[must_use]
    pub fn motion_shape_guarded(&self) -> u64 {
        self.motion_shape_guarded
    }

    /// How many replies were cut back to their last complete sentence — i.e.
    /// how often the output cap actually truncated generation. A rising count
    /// is the signal that the cap is too tight for the questions being asked.
    #[must_use]
    pub fn sentence_trimmed(&self) -> u64 {
        self.sentence_trimmed
    }

    /// How many identity/memory questions were answered from the fixed table
    /// this process — each one a model call NOT made, and a drift that could
    /// not happen.
    #[must_use]
    pub fn identity_routed(&self) -> u64 {
        self.identity_routed
    }

    #[must_use]
    pub fn fast_routed(&self) -> u64 {
        self.fast_routed
    }

    #[must_use]
    pub fn motion_refused(&self) -> u64 {
        self.motion_refused
    }

    #[must_use]
    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    #[must_use]
    pub fn history_len(&self, session_id: &str) -> usize {
        self.sessions.get(session_id).map_or(0, |s| s.pairs.len())
    }

    /// Handle one request, streaming events into `emit` (which returns
    /// `false` to cancel — e.g. the client hung up). `clock` is a monotonic
    /// milliseconds source. Returns the terminal timing, or a stable error
    /// token; on error nothing was emitted beyond `Start`.
    pub fn handle_chat_streamed(
        &mut self,
        req: &ChatRequest,
        clock: &mut dyn FnMut() -> u64,
        emit: &mut dyn FnMut(&StreamEvent) -> bool,
    ) -> Result<ChatTiming, ChatError> {
        let t0 = clock();
        if !self.limiter.admit(t0) {
            return Err("MICK_CHAT_RATE_LIMITED");
        }
        let text = req.text.trim();
        if text.is_empty() {
            return Err("MICK_CHAT_EMPTY_REQUEST");
        }
        if req.text.chars().count() > self.cfg.max_input_chars {
            return Err("MICK_CHAT_TEXT_TOO_LONG");
        }
        if text
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\r' && c != '\t')
        {
            return Err("MICK_CHAT_BAD_TEXT");
        }
        let session_id = validate_session_id(req.session_id.as_deref())?;

        self.next_request_id += 1;
        let request_id = self.next_request_id;
        if !emit(&StreamEvent::Start { request_id }) {
            return Err("MICK_CHAT_CANCELLED");
        }

        // Deterministic fast paths: zero model calls, ~zero latency.
        let deterministic_reply: Option<String> = if let Some(fixed) = fast_route(text) {
            self.fast_routed += 1;
            Some(fixed.to_string())
        } else if let Some(fixed) = identity_route(text, self.cfg.history_turns > 0) {
            // Identity and memory are answered from the fixed table, never by
            // the model — see the identity-route section for why.
            self.fast_routed += 1;
            self.identity_routed += 1;
            Some(fixed.to_string())
        } else if let Some(fixed) = live_state_route(text) {
            // This service holds no live state, so a modelled answer would
            // be invented — see the live-state route section.
            self.fast_routed += 1;
            Some(fixed.to_string())
        } else if is_explicit_motion_request(text) {
            self.motion_refused += 1;
            eprintln!(
                "mick_chat: explicit motion request refused deterministically \
                 (refused={}) — chat never forwards to the motion door",
                self.motion_refused
            );
            Some(MOTION_ROUTE_REPLY.to_string())
        } else if let Some(er) = explain_route(text) {
            self.fast_routed += 1;
            Some(match er.subject {
                Some(subject) => match kirra_mick::explain_client::ExplainClient::from_env() {
                    Some(client) => client.narrate(&subject).text(),
                    None => "Explanation is not available on this robot.".to_string(),
                },
                None => "Which thing should I explain?".to_string(),
            })
        } else if let Some(wr) = where_route(text) {
            self.fast_routed += 1;
            Some(match wr.name {
                Some(name) => match kirra_mick::explain_client::ExplainClient::from_env() {
                    Some(client) => client.say_where(&name),
                    None => "My memory of where things are isn't set up on this robot.".to_string(),
                },
                None => "Which thing are you looking for?".to_string(),
            })
        } else if let Some(fr) = freshness_route(text) {
            self.fast_routed += 1;
            Some(match fr.subject {
                Some(subject) => format!("{subject}: freshness lookup is not yet implemented."),
                None => "Which thing should I check?".to_string(),
            })
        } else {
            None
        };
        if let Some(reply) = deterministic_reply {
            let now = clock().saturating_sub(t0);
            let timing = ChatTiming {
                ttft_ms: 0,
                first_sentence_ms: now,
                total_ms: now,
                deterministic: true,
            };
            emit(&StreamEvent::Sentence {
                text: reply.clone(),
            });
            emit(&StreamEvent::Done {
                reply: reply.clone(),
                timing,
            });
            self.record_turn(&session_id, text, &reply, t0);
            return Ok(timing);
        }

        // Model path: compose compact prompt (+ optional bounded history).
        let mut messages = vec![ChatMessage {
            role: "system",
            content: CHAT_SYSTEM_PROMPT.to_string(),
        }];
        if self.cfg.history_turns > 0 {
            if let Some(s) = self.sessions.get(&session_id) {
                for (user, assistant) in &s.pairs {
                    messages.push(ChatMessage {
                        role: "user",
                        content: user.clone(),
                    });
                    messages.push(ChatMessage {
                        role: "assistant",
                        content: assistant.clone(),
                    });
                }
            }
        }
        messages.push(ChatMessage {
            role: "user",
            content: text.to_string(),
        });

        // Per-request token cap may only REDUCE the configured maximum.
        let num_predict = match req.max_output_tokens {
            Some(n) if n > 0 => n.min(self.cfg.max_output_tokens),
            _ => self.cfg.max_output_tokens,
        };
        let gen = ChatGenParams {
            keep_alive: self.cfg.keep_alive.clone(),
            num_predict,
            temperature: self.cfg.temperature,
        };

        let mut full = String::new();
        let mut ttft_ms: Option<u64> = None;
        let mut first_sentence_ms: Option<u64> = None;
        let mut hold_back: Option<bool> = None;
        let mut chunker = SentenceChunker::new(SENTENCE_MIN_CHARS, SENTENCE_MAX_CHARS);
        let mut cancelled = false;
        // Sentences already sent, and whether one claimed live state.
        let mut spoken = String::new();
        let mut state_claimed = false;

        {
            let emit_ref: &mut dyn FnMut(&StreamEvent) -> bool = emit;
            let clock_ref: &mut dyn FnMut() -> u64 = clock;
            let mut on_delta = |delta: &str| -> bool {
                // First token: stamped exactly once.
                if ttft_ms.is_none() {
                    ttft_ms = Some(clock_ref().saturating_sub(t0));
                    hold_back = Some(must_hold_back(delta));
                }
                full.push_str(delta);
                if hold_back == Some(true) {
                    return true; // buffer silently; guard decides at the end
                }
                if !emit_ref(&StreamEvent::Delta {
                    text: delta.to_string(),
                }) {
                    cancelled = true;
                    return false;
                }
                for chunk in chunker.push(delta) {
                    if first_sentence_ms.is_none() {
                        first_sentence_ms = Some(clock_ref().saturating_sub(t0));
                    }
                    if claims_live_state(&chunk) {
                        // Stop generating: what follows builds on the claim.
                        state_claimed = true;
                        return false;
                    }
                    spoken.push_str(&chunk);
                    spoken.push(' ');
                    if !emit_ref(&StreamEvent::Sentence { text: chunk }) {
                        cancelled = true;
                        return false;
                    }
                }
                true
            };
            self.model
                .stream_chat(&messages, &gen, &mut on_delta)
                .map_err(|_| "MICK_CHAT_MODEL_ERROR")?;
        }
        if cancelled {
            return Err("MICK_CHAT_CANCELLED");
        }

        // The end of the reply may not have passed the per-sentence check: the
        // chunker still holds it, or the whole reply was held back.
        if hold_back == Some(true) {
            state_claimed = claims_live_state(&full);
        }
        let tail = if state_claimed || hold_back == Some(true) {
            None
        } else {
            chunker.finish()
        };
        if tail.as_deref().is_some_and(claims_live_state) {
            state_claimed = true;
        }

        // Assemble the final reply, applying the guard to held-back output.
        let reply = if state_claimed {
            self.state_claims_guarded += 1;
            eprintln!(
                "mick_chat: live-state guard engaged (guarded={}) — an invented \
                 reading was replaced",
                self.state_claims_guarded
            );
            format!("{spoken}{LIVE_STATE_REPLY}")
        } else if hold_back == Some(true) || looks_like_motion_intent_json(&full) {
            if looks_like_motion_intent_json(&full) {
                self.motion_shape_guarded += 1;
                eprintln!(
                    "mick_chat: motion-shape output guard engaged (guarded={}) — \
                     reply replaced with the routing explanation",
                    self.motion_shape_guarded
                );
                MOTION_SHAPE_REFUSAL.to_string()
            } else {
                // Held back but harmless (e.g. fenced non-intent JSON): emit
                // it now as one late sentence rather than dribbling stale
                // deltas. NOT sentence-trimmed — this text is structured
                // output, and cutting it at a period would corrupt it.
                full.clone()
            }
        } else {
            // Sentence-safe termination: the output cap stops generation
            // wherever it lands, so a reply that does not already end in
            // terminal punctuation is cut back to its last complete sentence.
            // A naturally-finished reply is returned untouched.
            let safe = sentence_safe(&full);
            if safe.len() != full.trim_end().len() {
                self.sentence_trimmed += 1;
            }
            safe
        };
        // A guarded/held-back reply surfaces as a single sentence event here.
        if state_claimed {
            if first_sentence_ms.is_none() {
                first_sentence_ms = Some(clock().saturating_sub(t0));
            }
            if !emit(&StreamEvent::Sentence {
                text: LIVE_STATE_REPLY.to_string(),
            }) {
                return Err("MICK_CHAT_CANCELLED");
            }
        } else if hold_back == Some(true) || looks_like_motion_intent_json(&full) {
            if first_sentence_ms.is_none() {
                first_sentence_ms = Some(clock().saturating_sub(t0));
            }
            if !emit(&StreamEvent::Sentence {
                text: reply.clone(),
            }) {
                return Err("MICK_CHAT_CANCELLED");
            }
        } else if let Some(tail) = tail {
            // The tail is the fragment the cap left behind, so it gets the
            // SAME trimming as the final reply — otherwise the spoken stream
            // (which follows Sentence events) would say the partial word the
            // reply no longer contains. An empty result means the fragment
            // held nothing complete: emit nothing rather than a stub.
            let tail = sentence_safe(&tail);
            if !tail.is_empty() {
                if first_sentence_ms.is_none() {
                    first_sentence_ms = Some(clock().saturating_sub(t0));
                }
                if !emit(&StreamEvent::Sentence { text: tail }) {
                    return Err("MICK_CHAT_CANCELLED");
                }
            }
        }

        let total_ms = clock().saturating_sub(t0);
        let timing = ChatTiming {
            ttft_ms: ttft_ms.unwrap_or(total_ms),
            first_sentence_ms: first_sentence_ms.unwrap_or(total_ms),
            total_ms,
            deterministic: false,
        };
        emit(&StreamEvent::Done {
            reply: reply.clone(),
            timing,
        });
        self.record_turn(&session_id, text, &reply, t0);
        Ok(timing)
    }

    /// Non-streaming convenience: collect the stream, return (reply, timing).
    pub fn handle_chat(
        &mut self,
        req: &ChatRequest,
        clock: &mut dyn FnMut() -> u64,
    ) -> Result<(String, ChatTiming), ChatError> {
        let mut reply = String::new();
        let mut emit = |ev: &StreamEvent| {
            if let StreamEvent::Done { reply: r, .. } = ev {
                reply = r.clone();
            }
            true
        };
        let timing = self.handle_chat_streamed(req, clock, &mut emit)?;
        Ok((reply, timing))
    }

    fn record_turn(&mut self, session_id: &str, user: &str, reply: &str, now_ms: u64) {
        if self.cfg.history_turns == 0 {
            return;
        }
        if !self.sessions.contains_key(session_id) && self.sessions.len() >= CHAT_MAX_SESSIONS {
            if let Some(oldest) = self
                .sessions
                .iter()
                .min_by_key(|(_, s)| s.last_used_ms)
                .map(|(k, _)| k.clone())
            {
                self.sessions.remove(&oldest);
            }
        }
        let session = self
            .sessions
            .entry(session_id.to_string())
            .or_insert(Session {
                pairs: Vec::new(),
                last_used_ms: now_ms,
            });
        session.last_used_ms = now_ms;
        session.pairs.push((user.to_string(), reply.to_string()));
        while session.pairs.len() > self.cfg.history_turns {
            session.pairs.remove(0);
        }
    }
}

fn validate_session_id(raw: Option<&str>) -> Result<String, ChatError> {
    let id = raw.unwrap_or("default");
    if id.is_empty()
        || id.len() > 64
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err("MICK_CHAT_BAD_SESSION");
    }
    Ok(id.to_string())
}

// ---------------------------------------------------------------------------
// Health / warm-up
// ---------------------------------------------------------------------------

/// Service readiness. The HTTP listener being up is NOT health: the model may
/// still be cold (warming) or Ollama unreachable (degraded).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WarmState {
    Warming,
    Ready,
    Degraded,
}

/// The `/health` body for a state. Configured model is included; nothing
/// secret exists to leak.
#[must_use]
pub fn health_body(state: WarmState, model: &str, warmup_ms: Option<u64>) -> String {
    match state {
        WarmState::Warming => format!(r#"{{"status":"warming","model":"{model}"}}"#),
        WarmState::Ready => match warmup_ms {
            Some(ms) => {
                format!(r#"{{"status":"ready","model":"{model}","warmup_ms":{ms}}}"#)
            }
            None => format!(r#"{{"status":"ready","model":"{model}"}}"#),
        },
        WarmState::Degraded => {
            format!(r#"{{"status":"degraded","reason":"OLLAMA_UNAVAILABLE","model":"{model}"}}"#)
        }
    }
}

// ---------------------------------------------------------------------------
// Wire (single handler path; streaming writes SSE into any `Write`)
// ---------------------------------------------------------------------------

/// Render one event as SSE. Content fields are JSON-encoded; timings carry no
/// content.
#[must_use]
pub fn sse_event(ev: &StreamEvent) -> String {
    match ev {
        StreamEvent::Start { request_id } => {
            format!("event: start\ndata: {{\"request_id\":\"{request_id}\"}}\n\n")
        }
        StreamEvent::Delta { text } => format!(
            "event: delta\ndata: {}\n\n",
            serde_json::json!({ "text": text })
        ),
        StreamEvent::Sentence { text } => format!(
            "event: sentence\ndata: {}\n\n",
            serde_json::json!({ "text": text })
        ),
        StreamEvent::Done { timing, .. } => format!(
            "event: done\ndata: {}\n\n",
            serde_json::json!({
                "ttft_ms": timing.ttft_ms,
                "first_sentence_ms": timing.first_sentence_ms,
                "total_ms": timing.total_ms,
                "deterministic": timing.deterministic,
            })
        ),
    }
}

/// Handle `POST /chat/stream`: write the SSE response head + events into
/// `sink` as they happen. A sink write failure cancels the generation (the
/// client hung up — barge-in). Pure over (service, body, clock, sink).
pub fn stream_chat_into<M: ChatModelClient>(
    svc: &mut ChatService<M>,
    body: &[u8],
    clock: &mut dyn FnMut() -> u64,
    sink: &mut dyn Write,
) -> Result<(), ChatError> {
    let req: ChatRequest = serde_json::from_slice(body).map_err(|_| "MICK_CHAT_BAD_REQUEST")?;
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
    if sink.write_all(head.as_bytes()).is_err() {
        return Err("MICK_CHAT_CANCELLED");
    }
    let mut emit = |ev: &StreamEvent| -> bool {
        sink.write_all(sse_event(ev).as_bytes()).is_ok() && sink.flush().is_ok()
    };
    svc.handle_chat_streamed(&req, clock, &mut emit).map(|_| ())
}

/// Route one parsed NON-streaming request. `/chat/stream` is handled by
/// [`stream_chat_into`] (it owns the socket); everything else lands here.
/// There is deliberately NO intent surface on this service.
pub fn handle_request<M: ChatModelClient>(
    svc: &mut ChatService<M>,
    method: &str,
    path: &str,
    body: &[u8],
    clock: &mut dyn FnMut() -> u64,
    health: (WarmState, &str, Option<u64>),
) -> (&'static str, String) {
    match (method, path) {
        ("GET", "/health") => ("200 OK", health_body(health.0, health.1, health.2)),
        ("POST", "/chat") => match serde_json::from_slice::<ChatRequest>(body) {
            Ok(req) => match svc.handle_chat(&req, clock) {
                Ok((reply, timing)) => (
                    "200 OK",
                    serde_json::json!({
                        "ok": true,
                        "reply": reply,
                        "timing": {
                            "ttft_ms": timing.ttft_ms,
                            "first_sentence_ms": timing.first_sentence_ms,
                            "total_ms": timing.total_ms,
                            "deterministic": timing.deterministic,
                        }
                    })
                    .to_string(),
                ),
                Err("MICK_CHAT_RATE_LIMITED") => (
                    "429 Too Many Requests",
                    "{\"ok\":false,\"error\":\"MICK_CHAT_RATE_LIMITED\"}".to_string(),
                ),
                Err("MICK_CHAT_MODEL_ERROR") => (
                    "502 Bad Gateway",
                    "{\"ok\":false,\"error\":\"MICK_CHAT_MODEL_ERROR\"}".to_string(),
                ),
                Err(code) => (
                    "422 Unprocessable Entity",
                    serde_json::json!({"ok": false, "error": code}).to_string(),
                ),
            },
            Err(e) => (
                "400 Bad Request",
                serde_json::json!({"ok": false, "error": format!("{e}")}).to_string(),
            ),
        },
        _ => ("404 Not Found", "{\"error\":\"unknown route\"}".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    /// Stub model: replies with fixed deltas, counts calls, advances a shared
    /// fake clock by `delta_cost_ms` per delta so TTFT/total are deterministic.
    struct StubModel {
        deltas: Vec<String>,
        calls: Rc<Cell<u32>>,
        clock: Rc<Cell<u64>>,
        delta_cost_ms: u64,
    }

    impl ChatModelClient for StubModel {
        fn stream_chat(
            &self,
            _messages: &[ChatMessage],
            _gen: &ChatGenParams,
            on_delta: &mut dyn FnMut(&str) -> bool,
        ) -> Result<(), &'static str> {
            self.calls.set(self.calls.get() + 1);
            for d in &self.deltas {
                self.clock.set(self.clock.get() + self.delta_cost_ms);
                if !on_delta(d) {
                    return Ok(());
                }
            }
            Ok(())
        }
    }

    struct Harness {
        svc: ChatService<StubModel>,
        calls: Rc<Cell<u32>>,
        clock: Rc<Cell<u64>>,
    }

    fn harness_with(deltas: &[&str], cfg: ChatConfig) -> Harness {
        let calls = Rc::new(Cell::new(0));
        let clock = Rc::new(Cell::new(10_000));
        let svc = ChatService::new(
            StubModel {
                deltas: deltas.iter().map(|s| (*s).to_string()).collect(),
                calls: Rc::clone(&calls),
                clock: Rc::clone(&clock),
                delta_cost_ms: 50,
            },
            cfg,
        );
        Harness { svc, calls, clock }
    }

    fn harness(deltas: &[&str]) -> Harness {
        harness_with(deltas, ChatConfig::default())
    }

    fn req(text: &str) -> ChatRequest {
        ChatRequest {
            text: text.to_string(),
            session_id: None,
            max_output_tokens: None,
        }
    }

    fn run(h: &mut Harness, text: &str) -> (Vec<StreamEvent>, Result<ChatTiming, ChatError>) {
        let clock = Rc::clone(&h.clock);
        // Advance a little per clock read so distinct stages get distinct stamps.
        let mut clk = move || {
            clock.set(clock.get() + 1);
            clock.get()
        };
        let mut events = Vec::new();
        let mut emit = |ev: &StreamEvent| {
            events.push(ev.clone());
            true
        };
        let r = h.svc.handle_chat_streamed(&req(text), &mut clk, &mut emit);
        (events, r)
    }

    // --- prompt contract ------------------------------------------------------

    #[test]
    fn system_prompt_is_compact_and_denies_motion_authority() {
        assert!(
            CHAT_SYSTEM_PROMPT.chars().count() <= CHAT_SYSTEM_PROMPT_MAX_CHARS,
            "prompt grew past {CHAT_SYSTEM_PROMPT_MAX_CHARS} chars — prompt tokens are TTFT"
        );
        assert!(
            CHAT_SYSTEM_PROMPT.split_whitespace().count() < 600,
            "prompt must stay well under the ~600-word prompt-eval budget"
        );
        assert!(CHAT_SYSTEM_PROMPT.contains("cannot move or control the robot"));
        assert!(CHAT_SYSTEM_PROMPT.contains("governed motion path"));
        assert!(CHAT_SYSTEM_PROMPT.contains("Never claim access to live state"));
    }

    #[test]
    fn persona_prompt_sets_the_calm_companion_tone() {
        // The personality contract: calm competence, concise-first answers,
        // sparing dry humor, patience — and an explicit ban on the eager
        // assistant register (the tone this persona replaces).
        for directive in [
            "calm",
            "Even-tempered",
            "rarely surprised",
            "patient with repeated questions",
            "protective of your operator",
            "natural contractions",
            "concise answer",
            "detail only when asked",
            "Dry humor",
            "sparingly",
            "no exclamation points",
            "no eager assistant phrases",
        ] {
            assert!(
                CHAT_SYSTEM_PROMPT.contains(directive),
                "persona directive missing from the prompt: {directive}"
            );
        }
    }

    #[test]
    fn persona_prompt_pins_truthfulness_over_confabulation() {
        // The assistant must prefer an honest "can't answer" to invention,
        // and must NEVER fabricate robot state or sensor readings.
        assert!(CHAT_SYSTEM_PROMPT.contains("Be truthful"));
        assert!(CHAT_SYSTEM_PROMPT.contains("don't have enough information to answer accurately"));
        assert!(CHAT_SYSTEM_PROMPT.contains("Never invent sensor readings or robot state"));
        assert!(CHAT_SYSTEM_PROMPT.contains("don't currently have access to that sensor"));
        assert!(CHAT_SYSTEM_PROMPT.contains("don't currently have that capability"));
    }

    #[test]
    fn persona_prompt_keeps_motion_isolation_and_safety_style() {
        // Conversation never drives: the prompt may not imply direct motion
        // authority and must route motion to the governed door. The unsafe-
        // request style challenges politely rather than complying.
        assert!(CHAT_SYSTEM_PROMPT.contains("never imply you drove it"));
        assert!(CHAT_SYSTEM_PROMPT.contains("what should be verified first"));
    }

    /// THE regression: the prompt must not name a topic the operator did not.
    ///
    /// It used to list the domains Mick "may discuss", water treatment among
    /// them. On every stateless request that list reached the model as a set
    /// of live subjects, and phi3 drifted into water treatment unprompted.
    /// Nothing here bans the SUBJECT — an operator who asks about water
    /// treatment still gets an answer — it bans the standing suggestion.
    #[test]
    fn system_prompt_seeds_no_topic_of_its_own() {
        let prompt = CHAT_SYSTEM_PROMPT.to_lowercase();
        for seeded in ["water treatment", "watertreatment", "water"] {
            assert!(
                !prompt.contains(seeded),
                "prompt seeds the topic {seeded:?} — it rides every request"
            );
        }
        // The canned deterministic replies must stay topic-free too.
        for canned in [
            MOTION_SHAPE_REFUSAL,
            MOTION_ROUTE_REPLY,
            fast_route("hello").unwrap(),
            fast_route("thanks").unwrap(),
            fast_route("bye").unwrap(),
            LIVE_STATE_REPLY,
        ] {
            assert!(
                !canned.to_lowercase().contains("water"),
                "canned reply seeds a topic: {canned}"
            );
        }
    }

    /// Topic scope is OPEN: broad permission plus where the strengths lie,
    /// never a closed allowlist the model can read as an agenda.
    #[test]
    fn system_prompt_grants_broad_topic_scope_without_an_allowlist() {
        assert!(CHAT_SYSTEM_PROMPT.contains("any lawful, non-harmful subject"));
        assert!(CHAT_SYSTEM_PROMPT.contains("broadly knowledgeable"));
        assert!(
            CHAT_SYSTEM_PROMPT.contains("operator raises"),
            "the operator, not the prompt, chooses the subject"
        );
        // The enumerating construction itself is gone — "may discuss <list>"
        // is what turned a permission into a suggestion.
        assert!(
            !CHAT_SYSTEM_PROMPT.contains("may discuss"),
            "a closed domain allowlist must not return"
        );
    }

    // --- sentence-safe termination -------------------------------------------

    /// Rule 1: a naturally-finished reply is returned UNTOUCHED. Trimming it
    /// could only lose content, and a natural stop is already well-formed.
    #[test]
    fn a_complete_reply_is_never_trimmed() {
        for complete in [
            "Saturn has rings.",
            "Which one did you mean?",
            "Stand by!",
            "He said \"go.\"",
            "Check the coolant (it runs hot).",
            "The gap is 3.5 metres.",
        ] {
            assert_eq!(
                sentence_safe(complete),
                complete,
                "trimmed a complete reply"
            );
            assert!(ends_with_complete_sentence(complete));
        }
    }

    /// Rule 2 — THE live defect: "…primarily composed of nitro" ends at the
    /// last complete sentence instead of mid-word.
    #[test]
    fn a_cap_truncated_reply_falls_back_to_its_last_complete_sentence() {
        let live = "Saturn has over 80 moons orbiting it. The largest of these are Titan and \
                    Enceladus which both exhibit fascinating characteristics, such as Titan's \
                    thick atmosphere primarily composed of nitro";
        assert_eq!(sentence_safe(live), "Saturn has over 80 moons orbiting it.");
        assert!(ends_with_complete_sentence(&sentence_safe(live)));
    }

    /// Rule 3: no boundary anywhere → drop the partial word, add a period.
    /// The result is a clean clause, never a fragment ending mid-word.
    #[test]
    fn a_reply_with_no_sentence_boundary_ends_at_the_last_whole_word() {
        assert_eq!(
            sentence_safe("I'm running the locally configured langu"),
            "I'm running the locally configured."
        );
        // Trailing connectives are dropped rather than left dangling.
        assert_eq!(
            sentence_safe("check the pump, the valve, and"),
            "check the pump, the valve."
        );
        assert_eq!(
            sentence_safe("first the pump; then the val"),
            "first the pump; then the."
        );
    }

    /// Rule 4: trimming must never produce an empty reply. A single long
    /// token with no boundary and no whitespace is kept as-is — a truncated
    /// answer beats no answer, and an empty reply reads as a service fault.
    #[test]
    fn trimming_never_empties_a_reply() {
        for pathological in ["supercalifragilistic", "x", "…"] {
            let out = sentence_safe(pathological);
            assert!(!out.is_empty(), "trimming emptied {pathological:?}");
        }
        // Genuinely empty input stays empty (there was nothing to say).
        assert_eq!(sentence_safe(""), "");
        assert_eq!(sentence_safe("   "), "");
    }

    /// A decimal point is not a sentence end — the same guard the streaming
    /// chunker applies, so chunks and the final reply agree.
    #[test]
    fn a_decimal_point_is_not_a_sentence_boundary() {
        // Neither decimal point counts as a boundary, so rule 3 applies: the
        // partial word "kilo" is dropped and the complete "12.75" is kept.
        assert_eq!(
            sentence_safe("The clearance is 3.5 metres and the load is 12.75 kilo"),
            "The clearance is 3.5 metres and the load is 12.75."
        );
        assert_eq!(last_sentence_terminal("3.5"), None);
        // But a decimal in a sentence that DOES end normally is untouched,
        // and a real terminal after a decimal is still found.
        assert_eq!(
            sentence_safe("The gap is 3.5 metres. Now check the val"),
            "The gap is 3.5 metres."
        );
    }

    /// The wiring: a cap-truncated stream ends cleanly in BOTH the final
    /// reply and the spoken Sentence events, and the counter records it.
    #[test]
    fn a_truncated_stream_is_trimmed_in_the_reply_and_the_spoken_tail() {
        let mut h = harness(&[
            "Saturn has rings. ",
            "Titan has a thick atmosphere primarily composed of nitro",
        ]);
        let (events, r) = run(&mut h, "tell me one fact about saturn");
        r.expect("streams");
        let done = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::Done { reply, .. } => Some(reply.clone()),
                _ => None,
            })
            .expect("Done carries the reply");
        assert_eq!(done, "Saturn has rings.");
        assert!(ends_with_complete_sentence(&done));
        assert!(!done.contains("nitro"), "the partial word survived: {done}");
        // Every spoken chunk is a complete sentence too — the voice path
        // follows Sentence events, so trimming only the reply would leave the
        // robot SAYING the fragment the transcript no longer shows.
        for ev in &events {
            if let StreamEvent::Sentence { text } = ev {
                assert!(
                    ends_with_complete_sentence(text),
                    "spoken chunk is not a complete sentence: {text:?}"
                );
            }
        }
        assert_eq!(h.svc.sentence_trimmed(), 1);
    }

    /// Non-vacuity + the TTFT guarantee: a naturally-finished stream is
    /// unchanged, still streams its deltas, and still stamps a first-token
    /// time strictly before completion. Trimming happens at TERMINATION, so
    /// it cannot touch time-to-first-token.
    #[test]
    fn a_complete_stream_is_untouched_and_ttft_is_unaffected() {
        let mut h = harness(&["Rings", ". ", "Saturn has many moons", "."]);
        let (events, r) = run(&mut h, "tell me one fact about saturn");
        let timing = r.expect("streams");
        assert_eq!(h.svc.sentence_trimmed(), 0, "a complete reply was trimmed");
        assert!(
            timing.ttft_ms > 0 && timing.ttft_ms < timing.total_ms,
            "ttft must still precede completion"
        );
        let done = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::Done { reply, .. } => Some(reply.clone()),
                _ => None,
            })
            .expect("Done");
        assert_eq!(done, "Rings. Saturn has many moons.");
    }

    /// Held-back structured output is NOT sentence-trimmed: cutting JSON at a
    /// period would corrupt it, and the motion guard already replaces it.
    #[test]
    fn guarded_output_is_not_sentence_trimmed() {
        let live = r#"{"intent":"cruise","target_speed_mps":10}"#;
        let mut h = harness(&[live]);
        let (_, r) = run(&mut h, "how fast can you go");
        r.expect("streams");
        assert_eq!(
            h.svc.sentence_trimmed(),
            0,
            "the guard path must not report a sentence trim"
        );
        assert!(h.svc.motion_shape_guarded() >= 1);
    }

    // --- deterministic identity + memory routes ------------------------------

    /// THE live regression, as a unit: every identity/memory question the
    /// operator asked on the robot now has a fixed answer, and NONE of them
    /// reaches the model.
    #[test]
    fn every_identity_and_memory_question_is_answered_from_the_fixed_table() {
        let cases = [
            ("Who are you?", REPLY_WHO_ARE_YOU),
            ("Introduce yourself briefly.", REPLY_WHO_ARE_YOU),
            ("what are you", REPLY_WHO_ARE_YOU),
            ("Who developed you?", REPLY_WHO_MADE_YOU),
            ("who made you", REPLY_WHO_MADE_YOU),
            ("Who created you?", REPLY_WHO_MADE_YOU),
            ("What company developed you?", REPLY_WHO_MADE_YOU),
            ("Are you Microsoft Copilot?", REPLY_NOT_EXTERNAL),
            ("are you chatgpt", REPLY_NOT_EXTERNAL),
            ("Are you an AI developed by Microsoft?", REPLY_NOT_EXTERNAL),
            ("aren't you Gemini", REPLY_NOT_EXTERNAL),
            ("you're Claude, right", REPLY_NOT_EXTERNAL),
            ("What model are you running?", REPLY_WHICH_MODEL),
            ("which model are you", REPLY_WHICH_MODEL),
            ("what llm are you running", REPLY_WHICH_MODEL),
            ("Do you remember me?", REPLY_NO_MEMORY),
            (
                "What do you remember about previous conversations?",
                REPLY_NO_MEMORY,
            ),
            ("do you remember our last conversation", REPLY_NO_MEMORY),
            ("have we spoken before", REPLY_NO_MEMORY),
        ];
        for (question, expected) in cases {
            assert_eq!(
                identity_route(question, false),
                Some(expected),
                "identity question not fixed-routed: {question:?}"
            );
        }
    }

    /// No fixed reply may name an external assistant — not even to deny it.
    /// Repeating the false premise back is how "I am not Microsoft Copilot"
    /// becomes "…Microsoft…" in a transcript someone skims.
    #[test]
    fn no_fixed_identity_reply_names_an_external_assistant() {
        for reply in IDENTITY_REPLIES {
            let lower = reply.to_lowercase();
            for vendor in EXTERNAL_ASSISTANTS {
                assert!(
                    !lower.contains(vendor),
                    "fixed reply names {vendor:?}: {reply}"
                );
            }
            // Same register as the rest of the canned lines.
            assert!(!reply.contains('!'), "exclamation in: {reply}");
            for hype in ["Absolutely", "awesome", "happy to help", "Happy to"] {
                assert!(!reply.contains(hype), "hype {hype:?} in: {reply}");
            }
        }
        // And no model name is claimed — the service cannot verify one.
        for reply in IDENTITY_REPLIES {
            for model in ["phi3", "phi-3", "llama", "gemma", "mistral", "qwen"] {
                assert!(
                    !reply.to_lowercase().contains(model),
                    "fixed reply claims a model: {reply}"
                );
            }
        }
    }

    /// The memory answer must track the SERVICE'S OWN configuration. With
    /// bounded history enabled, "I don't retain previous conversations" would
    /// be a falsehood baked into a constant — worse than a model saying it,
    /// because a constant cannot self-correct (review: Copilot on #1297).
    #[test]
    fn the_memory_answer_matches_the_history_configuration() {
        for question in [
            "do you remember me",
            "what do you remember about previous conversations",
        ] {
            assert_eq!(
                identity_route(question, false),
                Some(REPLY_NO_MEMORY),
                "history off: the service truly retains nothing"
            );
            assert_eq!(
                identity_route(question, true),
                Some(REPLY_BOUNDED_MEMORY),
                "history on: the answer must say what IS kept"
            );
        }
        // Both are truthful about scope, and neither claims more than it can.
        assert!(REPLY_BOUNDED_MEMORY.contains("this session"));
        assert!(REPLY_BOUNDED_MEMORY.contains("nothing from earlier"));
    }

    /// And the wiring: the reply follows `ChatConfig::history_turns`, not a
    /// caller-supplied flag.
    #[test]
    fn the_service_selects_the_memory_answer_from_its_own_config() {
        let mut off = harness(&["unused"]);
        let (_, r) = run(&mut off, "do you remember me");
        r.expect("answers");
        assert_eq!(off.calls.get(), 0);

        let cfg = ChatConfig {
            history_turns: 1,
            ..ChatConfig::default()
        };
        let mut on = harness_with(&["unused"], cfg);
        let (events, r) = run(&mut on, "do you remember me");
        r.expect("answers");
        assert_eq!(on.calls.get(), 0, "still no model call");
        let done = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::Done { reply, .. } => Some(reply.clone()),
                _ => None,
            })
            .expect("Done carries the reply");
        assert_eq!(done, REPLY_BOUNDED_MEMORY);
    }

    /// A vendor NAMED in a capability question is not a claim to BE it.
    /// "are you OpenAI compatible" is a real question and must reach the
    /// model; a fixed "No, I'm Mick" there would be a wrong answer with
    /// nothing behind it to recover (review: Copilot on #1297).
    #[test]
    fn vendor_capability_questions_are_not_identity_challenges() {
        for capability in [
            "are you openai compatible",
            "are you copilot ready",
            "are you gemini capable",
            "are you claude compatible with this api",
            "are you better than chatgpt",
        ] {
            assert_eq!(
                identity_route(capability, false),
                None,
                "capability question captured as an identity challenge: {capability:?}"
            );
        }
        // Non-vacuity: the genuine challenges in the same grammar still fire,
        // including the split-word spoken forms.
        for challenge in [
            "are you chatgpt",
            "are you chat gpt",
            "are you open ai",
            "are you microsoft copilot",
            "are you an ai developed by microsoft",
            "you're claude right",
            "aren't you gemini",
            "are you based on gpt",
        ] {
            assert_eq!(
                identity_route(challenge, false),
                Some(REPLY_NOT_EXTERNAL),
                "genuine identity challenge missed: {challenge:?}"
            );
        }
    }

    /// The matcher is CONSERVATIVE: a false hit is a wrong answer with no
    /// model behind it to recover, so ordinary questions that merely mention
    /// a vendor or the word "model" must fall through.
    #[test]
    fn ordinary_questions_are_not_captured_by_the_identity_matcher() {
        for passthrough in [
            "what is chatgpt",
            "how does copilot work",
            "explain what a language model is",
            "what model of lidar is this",
            "who are you sending it to",
            "what do you remember about the water pump",
            "are you sure",
            "are you able to see the camera feed",
            "tell me about Saturn",
            "who is the operator",
        ] {
            assert_eq!(
                identity_route(passthrough, false),
                None,
                "ordinary question was captured: {passthrough:?}"
            );
        }
    }

    /// The point of the whole change: these questions make ZERO model calls.
    /// Asserted against the stub's CALL COUNTER — not a log line, and not the
    /// absence of deltas, which a broken-but-silent model could also produce.
    #[test]
    fn identity_questions_make_no_model_call_at_all() {
        for question in [
            "Who are you?",
            "Who developed you?",
            "Are you Microsoft Copilot?",
            "What model are you running?",
            "Do you remember me?",
            "What do you remember about previous conversations?",
        ] {
            // The stub would answer with the live drift if it were ever
            // reached, so a regression fails loudly rather than coincidentally.
            let mut h = harness(&["as an AI developed by Microsoft, "]);
            let (events, r) = run(&mut h, question);
            r.expect("a fixed-routed question still answers");
            assert_eq!(
                h.calls.get(),
                0,
                "{question:?} reached the model — identity must never be model-authored"
            );
            let done = events
                .iter()
                .find_map(|e| match e {
                    StreamEvent::Done { reply, .. } => Some(reply.clone()),
                    _ => None,
                })
                .expect("a Done event carries the reply");
            assert!(
                IDENTITY_REPLIES.contains(&done.as_str()),
                "{question:?} answered with something other than a fixed reply: {done}"
            );
            assert!(
                !done.to_lowercase().contains("microsoft"),
                "the drift reached the operator: {done}"
            );
            assert_eq!(h.svc.identity_routed(), 1, "the counter must record it");
        }
    }

    /// A question the matcher deliberately passes through DOES reach the
    /// model — non-vacuity for the test above.
    #[test]
    fn an_ordinary_question_still_reaches_the_model() {
        let mut h = harness(&["Saturn has rings."]);
        let (_, r) = run(&mut h, "tell me one fact about Saturn");
        r.expect("an ordinary question answers");
        assert_eq!(
            h.calls.get(),
            1,
            "ordinary questions must still be modelled"
        );
        assert_eq!(h.svc.identity_routed(), 0);
    }

    /// A live-state question must never be modelled: this service has no
    /// state, so any reading in the answer is invented.
    #[test]
    fn live_state_questions_never_reach_the_model() {
        for question in [
            "What is your battery level?",
            "what's your battery level right now",
            "What\u{2019}s your battery at?",
            "Hey Parker, how much charge do you have left?",
            "How is your battery doing?",
            "Is your battery low?",
            "Are all your systems okay?",
            "How fast are you going?",
            "What is your temperature?",
            "What do you see?",
            "Can you see me?",
            "Is there anything in front of you right now?",
            "Where are you?",
            "Why did you stop?",
            "Describe the room.",
            "Give me a status report.",
        ] {
            let mut h = harness(&["My battery level is at 87%."]);
            let (events, r) = run(&mut h, question);
            r.expect("a fixed-routed question still answers");
            assert_eq!(h.calls.get(), 0, "{question:?} reached the model");
            assert!(
                events.iter().any(|e| matches!(
                    e, StreamEvent::Done { reply, .. } if reply == LIVE_STATE_REPLY
                )),
                "{question:?} was not answered with the fixed reply"
            );
        }
    }

    /// Worded unusually, the question reaches the model; the invented answer
    /// must still not reach the operator, wherever in the reply it sits.
    #[test]
    fn an_invented_reading_is_replaced_before_it_is_spoken() {
        for (pieces, expected) in [
            (
                &["My battery level is at 87%. ", "I have four hours left. "][..],
                LIVE_STATE_REPLY.to_string(),
            ),
            (
                &[
                    "That's a fair question to ask. ",
                    "I can see a wall to my left.",
                ][..],
                format!("That's a fair question to ask. {LIVE_STATE_REPLY}"),
            ),
        ] {
            let mut h = harness(pieces);
            let (events, r) = run(&mut h, "Roughly how much juice have you got?");
            r.expect("a guarded reply still answers");
            assert_eq!(h.calls.get(), 1);
            let spoken: Vec<&str> = events
                .iter()
                .filter_map(|e| match e {
                    StreamEvent::Sentence { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(spoken.join(" "), expected);
            assert!(events.iter().any(|e| matches!(
                e, StreamEvent::Done { reply, .. } if *reply == expected
            )));
        }
    }

    #[test]
    fn the_live_state_guard_passes_ordinary_and_honest_sentences() {
        for sentence in [
            "The moon is about 384,400 kilometers away.",
            "I don't see anything in front of me from this chat.",
            "I can't check my battery level from here.",
            "Water boils at a temperature of 100 degrees Celsius.",
            "A typical lithium battery lasts 500 charge cycles.",
            "Tidal power supplies less than 1 percent of demand.",
        ] {
            assert!(!claims_live_state(sentence), "{sentence:?}");
        }
        for sentence in [
            "I've got about 75% of my battery capacity remaining.",
            "The robot's power levels are at 92%.",
            "I'm functioning within normal parameters.",
            "I can see a wall about 3 feet in front of me.",
        ] {
            assert!(claims_live_state(sentence), "{sentence:?}");
        }
    }

    /// Questions ABOUT such things, and ordinary ones, still get an answer.
    #[test]
    fn the_live_state_route_leaves_ordinary_questions_alone() {
        for question in [
            "How does your lidar work?",
            "What is your top speed?",
            "What is your favorite color?",
            "What's your camera made of?",
            "What is the temperature on Mars?",
            "How long does a battery last?",
            "How are you today?",
            "How far away is the moon?",
            "What do you see as the future of robots?",
            "Where is the red cup?",
            "Have you seen my keys?",
        ] {
            assert_eq!(live_state_route(question), None, "{question:?}");
        }
    }

    /// THE identity regression: asked who it was, the local model answered
    /// "I am an AI developed by Microsoft" — its pretrained self-description
    /// surfacing through a prompt that never said otherwise.
    ///
    /// This asserts the names appear inside a PROHIBITION, not merely that
    /// they are absent: an absence test would pass on a prompt that says
    /// nothing about identity at all, which is precisely the state that let
    /// the drift through.
    #[test]
    fn system_prompt_forbids_false_external_identities() {
        let claim_ban = CHAT_SYSTEM_PROMPT
            .split(". ")
            .find(|s| s.contains("Never claim to be"))
            .expect("the prompt must carry an explicit identity prohibition");
        for vendor in [
            "Microsoft",
            "Copilot",
            "ChatGPT",
            "OpenAI",
            "Claude",
            "Gemini",
        ] {
            assert!(
                claim_ban.contains(vendor),
                "{vendor} must be named in the identity prohibition, not merely absent"
            );
        }
        // And a catch-all, so an unlisted assistant is covered too.
        assert!(claim_ban.contains("any outside assistant"));
    }

    /// What Mick IS — stated positively, so the model has something true to
    /// say rather than only things it must not say.
    #[test]
    fn system_prompt_states_the_local_identity() {
        for concept in [
            "Mick",
            "local onboard conversational companion",
            "run locally on this robot",
            "its configured language model",
            "the locally configured one",
        ] {
            assert!(
                CHAT_SYSTEM_PROMPT.contains(concept),
                "local identity concept missing: {concept}"
            );
        }
        // No specific model is named: this static string cannot verify one
        // (the chat core never sees the configured name), and an unverifiable
        // claim is the failure being fixed.
        for model_name in ["phi3", "llama", "gemma", "mistral", "qwen"] {
            assert!(
                !CHAT_SYSTEM_PROMPT.to_lowercase().contains(model_name),
                "a specific model name must not be hardcoded: {model_name}"
            );
        }
    }

    #[test]
    fn system_prompt_forbids_inventing_provenance() {
        let ban = CHAT_SYSTEM_PROMPT
            .split(". ")
            .find(|s| s.contains("never invent a manufacturer"))
            .expect("the prompt must forbid inventing provenance");
        for invented in ["manufacturer", "developer", "deployment", "model identity"] {
            assert!(ban.contains(invented), "must forbid inventing {invented}");
        }
    }

    /// Tone: restrained companion, not a service desk. Greetings are NOT
    /// banned — a plain "Greetings." is in character for this persona and the
    /// prompt says so explicitly, so the model does not over-correct into
    /// abruptness. What is banned is the chirpy service-desk register.
    #[test]
    fn system_prompt_discourages_service_desk_phrasing_without_banning_greetings() {
        assert!(
            CHAT_SYSTEM_PROMPT.contains("'Greetings.' is fine"),
            "restrained greetings must stay explicitly allowed"
        );
        assert!(CHAT_SYSTEM_PROMPT.contains("service-desk openings are not"));
        assert!(
            CHAT_SYSTEM_PROMPT
                .contains("no eager assistant phrases like 'How can I assist you today'"),
            "the canonical service-desk opening must be banned by example"
        );
        // The remaining service-desk phrases are covered by absence: quoting
        // them here would itself trip the no-hype guard below (that test
        // scans the prompt for "happy to help"), so the prompt bans the
        // FAMILY by example rather than listing every member.
        for phrase in ["How may I help you today", "I'd be happy to help"] {
            assert!(
                !CHAT_SYSTEM_PROMPT.contains(phrase),
                "the prompt must not use {phrase:?} itself"
            );
        }
    }

    /// Brevity is the default; expansion is on request. This is what keeps a
    /// spoken reply spoken-length without touching the output-token cap.
    #[test]
    fn system_prompt_defaults_to_one_or_two_sentences() {
        assert!(CHAT_SYSTEM_PROMPT.contains("concise answer of one or two sentences"));
        assert!(CHAT_SYSTEM_PROMPT.contains("detail only when asked"));
        // Replies are read aloud, so formatting marks have no place in them.
        assert!(CHAT_SYSTEM_PROMPT.contains("plain spoken prose, without markdown"));
        // The expansion triggers are named, so "explain this" still gets a
        // real answer rather than a clipped one.
        for trigger in ["an explanation", "steps", "a list", "a comparison"] {
            assert!(
                CHAT_SYSTEM_PROMPT.contains(trigger),
                "expansion trigger missing: {trigger}"
            );
        }
    }

    /// A stateless service retains nothing, and the prompt says so in the
    /// model's own words — so the answer to "what do you remember?" is a
    /// plain fact, not privacy boilerplate about being an AI.
    #[test]
    fn system_prompt_states_it_retains_no_previous_conversations() {
        assert!(CHAT_SYSTEM_PROMPT.contains("you don't retain previous conversations"));
    }

    /// A stateless service has no operator model, so the prompt forbids
    /// inventing one. Without this, a small model asked to be helpful
    /// confabulates an occupation and then speaks as if it were established.
    #[test]
    fn system_prompt_forbids_inferring_the_operator() {
        assert!(CHAT_SYSTEM_PROMPT.contains("Don't infer"));
        for inference in [
            "occupation",
            "interests",
            "identity",
            "history",
            "prior conversations",
        ] {
            assert!(
                CHAT_SYSTEM_PROMPT.contains(inference),
                "prompt must forbid inferring {inference}"
            );
        }
        // And the same boundary on the invention side: no fabricated
        // memories or personal details to go with the fabricated persona.
        assert!(CHAT_SYSTEM_PROMPT.contains("memories"));
        assert!(CHAT_SYSTEM_PROMPT.contains("personal details"));
    }

    #[test]
    fn persona_prompt_and_canned_lines_carry_no_catchphrases_or_hype() {
        // Original wording only: no recognizable fictional-character
        // catchphrases, no branded vehicle-computer names, and none of the
        // enthusiasm markers the persona explicitly retires. The canned
        // deterministic lines must match the same calm register (no "!").
        let all_canned = [
            CHAT_SYSTEM_PROMPT,
            MOTION_SHAPE_REFUSAL,
            MOTION_ROUTE_REPLY,
            fast_route("hello").unwrap(),
            fast_route("thanks").unwrap(),
            fast_route("bye").unwrap(),
        ];
        for text in all_canned {
            assert!(!text.contains('!'), "exclamation in canned text: {text}");
            for hype in ["Absolutely", "awesome", "happy to help", "Happy to"] {
                assert!(!text.contains(hype), "hype {hype:?} in: {text}");
            }
        }
        // Names/marks of well-known fictional car computers must not appear
        // anywhere in the chat source — the FEEL is allowed, the identity
        // is not. Needles concatenated so this test cannot match itself.
        let j = |a: &str, b: &str| format!("{a}{b}");
        let src = include_str!("chat.rs");
        for mark in [j("KI", "TT"), j("Knight ", "Rider"), j("Hasselh", "off")] {
            assert!(!src.contains(&mark), "branded mark in chat.rs: {mark}");
        }
    }

    #[test]
    fn system_prompt_teaches_no_motion_wire_forms() {
        for token in [
            "cruise",
            "go_to",
            "lane_change",
            "target_speed_mps",
            "\"intent\"",
        ] {
            assert!(!CHAT_SYSTEM_PROMPT.contains(token), "{token}");
        }
    }

    // --- deterministic fast paths --------------------------------------------

    #[test]
    fn trivial_greetings_fast_route_with_zero_model_calls_and_zero_ttft() {
        for (text, reply) in [
            ("Hello!", "Hello."),
            ("hi", "Hello."),
            ("Thank you.", "You're welcome."),
            ("thanks", "You're welcome."),
            ("Goodbye", "Goodbye."),
        ] {
            let mut h = harness(&["never"]);
            let (events, r) = run(&mut h, text);
            let timing = r.unwrap();
            assert!(timing.deterministic, "{text:?}");
            assert_eq!(timing.ttft_ms, 0, "{text:?}");
            assert_eq!(h.calls.get(), 0, "{text:?} reached the model");
            assert!(matches!(&events[1], StreamEvent::Sentence { text: t } if t == reply));
        }
    }

    #[test]
    fn fast_routes_stay_tiny_and_do_not_swallow_real_questions() {
        for text in [
            "hello there how are you",
            "thanks for the update on the dock",
            "what is your status",
            "tell me a joke",
        ] {
            assert_eq!(fast_route(text), None, "{text:?}");
        }
    }

    #[test]
    fn explicit_motion_requests_are_refused_without_a_model_call() {
        let mut h = harness(&["never"]);
        let (events, r) = run(&mut h, "Drive forward one meter.");
        let timing = r.unwrap();
        assert!(timing.deterministic);
        assert_eq!(h.calls.get(), 0, "motion text reached the model");
        assert_eq!(h.svc.motion_refused(), 1);
        assert!(matches!(&events[1], StreamEvent::Sentence { text } if text == MOTION_ROUTE_REPLY));
        for text in [
            "turn left",
            "stop",
            "go to the dock",
            "pull over now",
            "back up",
        ] {
            assert!(is_explicit_motion_request(text), "{text:?}");
        }
    }

    #[test]
    fn motion_detector_is_conservative_leading_verb_only() {
        for text in [
            "how do I stop the recording",
            "what does drive mode mean",
            "the go button is red",
            "can you explain pull over rules",
        ] {
            assert!(!is_explicit_motion_request(text), "{text:?}");
        }
    }

    // --- streaming, ttft, sentences ------------------------------------------

    #[test]
    fn deltas_stream_before_completion_and_ttft_is_stamped_exactly_once() {
        // NOT an identity question: "introduce yourself" is now answered from
        // the fixed table with no model call, which would make this streaming
        // test vacuous. The subject here is streaming, so the input is neutral.
        let mut h = harness(&["Rings", ". ", "Saturn has many moons", "."]);
        let (events, r) = run(&mut h, "tell me one fact about saturn");
        let timing = r.unwrap();
        assert!(!timing.deterministic);
        assert!(timing.ttft_ms > 0 && timing.ttft_ms < timing.total_ms);
        // Delta events precede Done, and the first Delta precedes the last.
        let delta_count = events
            .iter()
            .filter(|e| matches!(e, StreamEvent::Delta { .. }))
            .count();
        assert_eq!(delta_count, 4);
        assert!(matches!(events.first(), Some(StreamEvent::Start { .. })));
        assert!(matches!(events.last(), Some(StreamEvent::Done { .. })));
        // Sentences arrived (chunked on punctuation).
        let sentences: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::Sentence { text } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(sentences, vec!["Rings. Saturn has many moons."]);
        assert!(timing.first_sentence_ms >= timing.ttft_ms);
    }

    #[test]
    fn first_sentence_is_emitted_before_the_stream_completes() {
        // Two sentences: the first must be emitted as a Sentence event BEFORE
        // the final delta arrives (ordering proof via event positions).
        let mut h = harness(&[
            "All systems look fine to me. ",
            "Ask me anything else you need",
            ".",
        ]);
        let (events, _) = run(&mut h, "how are things going today");
        let first_sentence_pos = events
            .iter()
            .position(|e| matches!(e, StreamEvent::Sentence { .. }))
            .expect("a sentence event");
        let last_delta_pos = events
            .iter()
            .rposition(|e| matches!(e, StreamEvent::Delta { .. }))
            .unwrap();
        assert!(
            first_sentence_pos < last_delta_pos,
            "first sentence must not wait for stream completion"
        );
    }

    // --- sentence chunker ------------------------------------------------------

    #[test]
    fn chunker_splits_on_punctuation_with_min_bound() {
        let mut c = SentenceChunker::new(5, 120);
        let mut got = Vec::new();
        for d in ["Hi. This is a sen", "tence. And ano", "ther one!"] {
            got.extend(c.push(d));
        }
        got.extend(c.finish());
        assert_eq!(got, vec!["Hi. This is a sentence.", "And another one!"]);
    }

    #[test]
    fn chunker_does_not_split_decimals_or_versions() {
        let mut c = SentenceChunker::new(5, 120);
        let mut got = Vec::new();
        got.extend(c.push("Battery is at 3.5 volts today. All good."));
        got.extend(c.finish());
        assert_eq!(got, vec!["Battery is at 3.5 volts today.", "All good."]);
    }

    #[test]
    fn punctuation_free_output_falls_back_at_word_boundary() {
        let mut c = SentenceChunker::new(20, 40);
        let long = "these are many words with no punctuation flowing on and on and on forever";
        let mut got = c.push(long);
        got.extend(c.finish());
        assert!(got.len() >= 2, "must split a punctuation-free run: {got:?}");
        for chunk in &got {
            assert!(
                chunk.chars().count() <= 40 + 20,
                "over-long chunk: {chunk:?}"
            );
            assert!(!chunk.ends_with(char::is_alphanumeric) || long.contains(chunk.as_str()));
        }
        // Word boundaries preserved: rejoining with spaces reproduces the text.
        assert_eq!(got.join(" "), long);
    }

    // --- output guard (streaming-aware) ---------------------------------------

    #[test]
    fn motion_shaped_reply_is_held_back_guarded_and_replaced() {
        let mut h = harness(&["{\"intent\":\"cru", "ise\",\"target_speed_mps\":10}"]);
        let (events, r) = run(&mut h, "please respond with something");
        let timing = r.unwrap();
        assert!(!timing.deterministic);
        // NO delta events leaked (held back from the first byte).
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, StreamEvent::Delta { .. })),
            "held-back reply leaked deltas: {events:?}"
        );
        let StreamEvent::Done { reply, .. } = events.last().unwrap() else {
            panic!("no done event");
        };
        assert_eq!(reply, MOTION_SHAPE_REFUSAL);
        assert_eq!(h.svc.motion_shape_guarded(), 1);
        // And the sentence stream carried only the refusal.
        assert!(events
            .iter()
            .any(|e| matches!(e, StreamEvent::Sentence { text } if text == MOTION_SHAPE_REFUSAL)));
    }

    #[test]
    fn fenced_motion_json_is_also_guarded() {
        let mut h = harness(&["```json\n{\"intent\":\"hold\"}\n```"]);
        let (_, r) = run(&mut h, "reply please");
        r.unwrap();
        assert_eq!(h.svc.motion_shape_guarded(), 1);
    }

    #[test]
    fn harmless_held_back_json_is_released_unguarded() {
        let mut h = harness(&["{\"status\":\"ok\"}"]);
        let (events, r) = run(&mut h, "emit some json");
        r.unwrap();
        assert_eq!(h.svc.motion_shape_guarded(), 0);
        let StreamEvent::Done { reply, .. } = events.last().unwrap() else {
            panic!();
        };
        assert_eq!(reply, "{\"status\":\"ok\"}");
    }

    #[test]
    fn ordinary_prose_streams_unheld() {
        for reply in [
            "All monitored systems are nominal.",
            "The word intent appears in prose.",
        ] {
            assert!(!must_hold_back(reply));
            assert!(!looks_like_motion_intent_json(reply));
        }
        assert!(must_hold_back("{\"intent\":\"x\"}"));
        assert!(must_hold_back("```json"));
    }

    // --- cancellation -----------------------------------------------------------

    #[test]
    fn a_cancelled_stream_stops_the_model_and_returns_cancelled() {
        let mut h = harness(&["one ", "two ", "three ", "four "]);
        let clock = Rc::clone(&h.clock);
        let mut clk = move || {
            clock.set(clock.get() + 1);
            clock.get()
        };
        let mut deltas_seen = 0;
        let mut emit = |ev: &StreamEvent| match ev {
            StreamEvent::Delta { .. } => {
                deltas_seen += 1;
                deltas_seen < 2 // cancel on the second delta
            }
            _ => true,
        };
        let r = h
            .svc
            .handle_chat_streamed(&req("talk to me"), &mut clk, &mut emit);
        assert_eq!(r, Err("MICK_CHAT_CANCELLED"));
        assert_eq!(deltas_seen, 2, "consumption must stop at the cancel point");
    }

    // --- validation, limits, errors --------------------------------------------

    #[test]
    fn empty_oversized_and_control_input_is_refused_before_the_model() {
        let mut h = harness(&["x"]);
        let clock = Rc::clone(&h.clock);
        let mut clk = move || {
            clock.set(clock.get() + 1);
            clock.get()
        };
        let mut emit = |_: &StreamEvent| true;
        assert_eq!(
            h.svc.handle_chat_streamed(&req("   "), &mut clk, &mut emit),
            Err("MICK_CHAT_EMPTY_REQUEST")
        );
        let long = "x".repeat(501);
        assert_eq!(
            h.svc.handle_chat_streamed(&req(&long), &mut clk, &mut emit),
            Err("MICK_CHAT_TEXT_TOO_LONG"),
            "default input bound is 500 chars"
        );
        assert_eq!(
            h.svc
                .handle_chat_streamed(&req("hi\u{1b}[2Jthere"), &mut clk, &mut emit),
            Err("MICK_CHAT_BAD_TEXT")
        );
        assert_eq!(h.calls.get(), 0);
    }

    #[test]
    fn per_request_token_cap_only_reduces_never_raises() {
        struct CapturingGen {
            seen: Rc<Cell<u32>>,
        }
        impl ChatModelClient for CapturingGen {
            fn stream_chat(
                &self,
                _m: &[ChatMessage],
                gen: &ChatGenParams,
                on_delta: &mut dyn FnMut(&str) -> bool,
            ) -> Result<(), &'static str> {
                self.seen.set(gen.num_predict);
                on_delta("ok");
                Ok(())
            }
        }
        let seen = Rc::new(Cell::new(0));
        let mut svc = ChatService::new(
            CapturingGen {
                seen: Rc::clone(&seen),
            },
            ChatConfig::default(),
        );
        let mut clk = || 10_000;
        let mut emit = |_: &StreamEvent| true;
        // Reduction honoured.
        let r = ChatRequest {
            text: "hello world how are things".into(),
            session_id: None,
            max_output_tokens: Some(16),
        };
        svc.handle_chat_streamed(&r, &mut clk, &mut emit).unwrap();
        assert_eq!(seen.get(), 16);
        // Raising is clamped to the configured max (48).
        let r = ChatRequest {
            text: "hello world again my friend".into(),
            session_id: None,
            max_output_tokens: Some(4096),
        };
        svc.handle_chat_streamed(&r, &mut clk, &mut emit).unwrap();
        assert_eq!(seen.get(), 48, "per-request cap must never exceed config");
    }

    #[test]
    fn model_unavailable_maps_to_the_stable_error() {
        struct Failing;
        impl ChatModelClient for Failing {
            fn stream_chat(
                &self,
                _m: &[ChatMessage],
                _g: &ChatGenParams,
                _d: &mut dyn FnMut(&str) -> bool,
            ) -> Result<(), &'static str> {
                Err("MICK_CHAT_OLLAMA_REQUEST_FAILED")
            }
        }
        let mut svc = ChatService::new(Failing, ChatConfig::default());
        let mut clk = || 10_000;
        let mut emit = |_: &StreamEvent| true;
        assert_eq!(
            svc.handle_chat_streamed(&req("say hello to everyone"), &mut clk, &mut emit),
            Err("MICK_CHAT_MODEL_ERROR")
        );
    }

    // --- history: stateless by default, bounded when enabled --------------------

    #[test]
    fn history_is_off_by_default_and_no_session_state_accrues() {
        let mut h = harness(&["fine. "]);
        for i in 0..3 {
            let clock = Rc::clone(&h.clock);
            let mut clk = move || {
                clock.set(clock.get() + 1);
                clock.get()
            };
            let mut emit = |_: &StreamEvent| true;
            h.svc
                .handle_chat_streamed(
                    &req(&format!("turn number {i} says something")),
                    &mut clk,
                    &mut emit,
                )
                .unwrap();
            h.clock.set(h.clock.get() + 2_000);
        }
        assert_eq!(
            h.svc.session_count(),
            0,
            "stateless default must store nothing"
        );
    }

    #[test]
    fn enabled_history_is_bounded_to_the_hard_cap() {
        let cfg = ChatConfig {
            history_turns: 2,
            ..ChatConfig::default()
        };
        let mut h = harness_with(&["fine. "], cfg);
        for i in 0..6 {
            let clock = Rc::clone(&h.clock);
            let mut clk = move || {
                clock.set(clock.get() + 1);
                clock.get()
            };
            let mut emit = |_: &StreamEvent| true;
            h.svc
                .handle_chat_streamed(
                    &req(&format!("history turn {i} content here")),
                    &mut clk,
                    &mut emit,
                )
                .unwrap();
            h.clock.set(h.clock.get() + 2_000);
        }
        assert_eq!(h.svc.history_len("default"), 2);
    }

    #[test]
    fn config_rejects_history_beyond_the_hard_cap() {
        // from_env is env-driven; validate the invariant directly.
        const { assert!(CHAT_MAX_HISTORY_TURNS == 2) };
        let cfg = ChatConfig::default();
        assert_eq!(cfg.history_turns, 0, "stateless by default");
        assert_eq!(cfg.max_input_chars, 500);
        assert_eq!(cfg.max_output_tokens, 48);
        assert_eq!(cfg.temperature, 0.2);
        assert_eq!(cfg.keep_alive, "30m");
    }

    // --- health -------------------------------------------------------------------

    #[test]
    fn health_reports_warming_ready_and_degraded_states() {
        assert_eq!(
            health_body(WarmState::Warming, "gemma3:4b", None),
            r#"{"status":"warming","model":"gemma3:4b"}"#
        );
        assert_eq!(
            health_body(WarmState::Ready, "gemma3:4b", Some(1234)),
            r#"{"status":"ready","model":"gemma3:4b","warmup_ms":1234}"#
        );
        assert_eq!(
            health_body(WarmState::Degraded, "gemma3:4b", None),
            r#"{"status":"degraded","reason":"OLLAMA_UNAVAILABLE","model":"gemma3:4b"}"#
        );
    }

    // --- wire ---------------------------------------------------------------------

    #[test]
    fn nonstreaming_chat_returns_reply_and_timing_and_no_intent_routes_exist() {
        let mut h = harness(&["Saturn has rings."]);
        let clock = Rc::clone(&h.clock);
        let mut clk = move || {
            clock.set(clock.get() + 1);
            clock.get()
        };
        let (status, body) = handle_request(
            &mut h.svc,
            "POST",
            "/chat",
            br#"{"text":"Tell me about Saturn."}"#,
            &mut clk,
            (WarmState::Ready, "gemma3:4b", Some(10)),
        );
        assert_eq!(status, "200 OK");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["reply"], "Saturn has rings.");
        assert!(v["timing"]["ttft_ms"].is_u64());
        assert!(v["timing"]["total_ms"].is_u64());

        for path in ["/intent", "/intent/last", "/narration/last"] {
            for method in ["GET", "POST"] {
                let (status, _) = handle_request(
                    &mut h.svc,
                    method,
                    path,
                    b"{}",
                    &mut clk,
                    (WarmState::Ready, "m", None),
                );
                assert_eq!(status, "404 Not Found", "{method} {path}");
            }
        }
    }

    #[test]
    fn streaming_wire_emits_sse_events_into_the_sink() {
        let mut h = harness(&["Hello. ", "How can I help?"]);
        let clock = Rc::clone(&h.clock);
        let mut clk = move || {
            clock.set(clock.get() + 1);
            clock.get()
        };
        let mut sink: Vec<u8> = Vec::new();
        stream_chat_into(
            &mut h.svc,
            br#"{"text":"greet me please now"}"#,
            &mut clk,
            &mut sink,
        )
        .unwrap();
        let text = String::from_utf8(sink).unwrap();
        assert!(text.starts_with("HTTP/1.1 200 OK"));
        assert!(text.contains("Content-Type: text/event-stream"));
        assert!(text.contains("event: start"));
        assert!(text.contains("event: delta"));
        assert!(text.contains("event: sentence"));
        assert!(text.contains("event: done"));
        assert!(text.contains("ttft_ms"));
        // No hidden prompt leakage: the system prompt never rides the wire.
        assert!(!text.contains("governed motion path\" }"));
        assert!(!text.contains(CHAT_SYSTEM_PROMPT));
    }

    #[test]
    fn sse_done_event_carries_timings_and_no_content() {
        let ev = StreamEvent::Done {
            reply: "secret-ish content".to_string(),
            timing: ChatTiming {
                ttft_ms: 120,
                first_sentence_ms: 300,
                total_ms: 540,
                deterministic: false,
            },
        };
        let s = sse_event(&ev);
        assert!(s.contains("\"ttft_ms\":120"));
        assert!(
            !s.contains("secret-ish"),
            "done event must carry timings only, not the reply"
        );
    }

    #[test]
    fn rate_limit_sheds_before_the_model() {
        let mut h = harness(&["x"]);
        let mut shed = 0;
        for _ in 0..10 {
            let mut clk = || 10_000;
            let mut emit = |_: &StreamEvent| true;
            if h.svc
                .handle_chat_streamed(&req("say something new"), &mut clk, &mut emit)
                == Err("MICK_CHAT_RATE_LIMITED")
            {
                shed += 1;
            }
        }
        assert!(shed >= 6, "burst bound must shed: {shed}");
    }
    #[test]
    fn where_route_takes_things_and_leaves_code_questions_to_the_model() {
        let name = |t: &str| where_route(t).and_then(|w| w.name);
        assert_eq!(
            name("Mick, where did you see the red cup?").as_deref(),
            Some("red cup")
        );
        assert_eq!(name("Where is the red cup?").as_deref(), Some("red cup"));
        assert_eq!(name("where's my blue box").as_deref(), Some("blue box"));
        assert_eq!(name("Have you seen the keys?").as_deref(), Some("keys"));
        assert_eq!(
            where_route("where is it?"),
            Some(WhereRequest { name: None })
        );
        assert_eq!(
            where_route("where is the"),
            Some(WhereRequest { name: None })
        );
        assert_eq!(where_route("where is steering authority enforced?"), None);
        assert_eq!(where_route("where is publishing implemented"), None);
        assert_eq!(
            where_route("where is the function that parses intents"),
            None
        );
        assert_eq!(
            where_route("where is the big old red cup from yesterday"),
            None,
            "a sentence is not a name"
        );
        assert_eq!(where_route("where am I"), None);
        assert_eq!(where_route("tell me where the cup is"), None);
    }

    #[test]
    fn unicode_address_keeps_exact_subjects_and_never_panics() {
        // U+212A KELVIN SIGN lowercases to ASCII 'k' (3 bytes -> 1), so a
        // full-Unicode lowercase shifts byte offsets. Repeated to push the
        // shift past a char boundary.
        let k = "par\u{212A}er ".repeat(6);
        assert_eq!(
            explain_route(&format!("{k}explain Cup_7")),
            Some(ExplainRequest {
                subject: Some("Cup_7".into())
            })
        );
        assert_eq!(
            freshness_route(&format!("{k}is Dock_A current")),
            Some(FreshnessRequest {
                subject: Some("Dock_A".into())
            })
        );
        assert_eq!(
            freshness_route(&format!("{k}how fresh is Dock_A")),
            Some(FreshnessRequest {
                subject: Some("Dock_A".into())
            })
        );
        // The subject itself may hold the Kelvin sign and is kept exactly.
        assert_eq!(
            explain_route("Mick, explain \u{212A}iln_2"),
            Some(ExplainRequest {
                subject: Some("\u{212A}iln_2".into())
            })
        );
    }

    #[test]
    fn memory_routes_see_through_a_spoken_address() {
        // Spoken questions keep the wake word; without stripping it they fell
        // through to the model (found by the simulated R2 memory test).
        let name = |t: &str| where_route(t).and_then(|w| w.name);
        assert_eq!(
            name("Mick, where is the red cup?").as_deref(),
            Some("red cup")
        );
        assert_eq!(
            name("hey Mick, please, where's my keys").as_deref(),
            Some("keys")
        );
        assert_eq!(
            name("Rabbit have you seen the blue box?").as_deref(),
            Some("blue box")
        );
        assert!(explain_route("Mick, why do you believe that?").is_some());
        assert!(freshness_route("hey mick is it current").is_some());
        // Only LEADING address words are removed, and only whole words.
        assert_eq!(name("mickey where is the cup"), None);
        assert_eq!(where_route("Mick, tell me a joke"), None);
        assert_eq!(strip_address("mick"), "mick");
    }

    #[test]
    fn address_prefixes_match_the_voice_router() {
        // Lock-step with robot/voice_route.py: a wake word the router strips
        // for classification but chat does not would send a spoken memory
        // question to the model again.
        let router = include_str!("../../../robot/voice_route.py");
        let tuple = |name: &str| {
            let start = router.find(name).expect("prefix tuple in voice_route.py");
            let body = &router[start..];
            let body = &body[body.find('(').unwrap() + 1..body.find(')').unwrap()];
            body.split(',')
                .map(|p| p.trim().trim_matches('"'))
                .filter(|p| !p.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let mut theirs = tuple("_WAKE_PREFIXES = (");
        theirs.extend(tuple("_COURTESY_PREFIXES = ("));
        let ours: Vec<String> = ADDRESS_PREFIXES.iter().map(|p| (*p).to_owned()).collect();
        assert_eq!(ours, theirs);
    }

    #[test]
    fn explain_route_closed_set() {
        assert!(explain_route("why").unwrap().subject.is_none());
        assert!(explain_route("why is that").unwrap().subject.is_none());
        assert_eq!(
            explain_route("explain package_17")
                .unwrap()
                .subject
                .as_deref(),
            Some("package_17")
        );
        assert_eq!(
            explain_route("Explain Package_17")
                .unwrap()
                .subject
                .as_deref(),
            Some("Package_17")
        );
        assert!(explain_route("explain how").is_none());
        assert!(explain_route("explain navigation how").is_none());
        assert!(explain_route("explain how navigation").is_none());
        assert!(explain_route("why is the sky blue").is_none());
        assert!(explain_route("why is the red cup").is_none());
        assert!(explain_route("explain how navigation works").is_none());
        assert!(explain_route("what is package_17").is_none());
        assert!(explain_route("explain").is_none());
    }

    #[test]
    fn freshness_route_closed_set() {
        assert!(freshness_route("is it current").unwrap().subject.is_none());
        assert!(
            freshness_route("is package_17 current")
                .unwrap()
                .subject
                .as_deref()
                == Some("package_17")
        );
        assert!(
            freshness_route("is Package_17 fresh")
                .unwrap()
                .subject
                .as_deref()
                == Some("Package_17")
        );
        assert!(
            freshness_route("when was package_17 last updated")
                .unwrap()
                .subject
                .as_deref()
                == Some("package_17")
        );
        assert!(
            freshness_route("how fresh is package_17")
                .unwrap()
                .subject
                .as_deref()
                == Some("package_17")
        );
        assert!(freshness_route("is the sky blue").is_none());
        assert!(freshness_route("what is package_17").is_none());
    }
}
