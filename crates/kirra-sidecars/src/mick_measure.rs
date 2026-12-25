//! Stated distances: arithmetic for text that says exactly where to go, and a
//! check on model points for text that does not.
//!
//! **Why this exists.** Observed live against `POST /intent` on the R2 with the
//! deployed `phi3:3.8b`, repeatable at temperature 0:
//!
//! | text | model reply |
//! |---|---|
//! | `go to the point one meter ahead and one meter to the left` | `go_to 1,-1` (the RIGHT) |
//! | `turn left at the junction` | `go_to -120,45` |
//!
//! Both are in-schema and finite, so the fail-closed parse admits them, and
//! KIRRA bounds the resulting motion without knowing it is not what was asked.
//!
//! Two deterministic, pure passes close the gap:
//!   - [`parse_stated`] runs BEFORE the model. It matches a small grammar
//!     against the WHOLE utterance (a bare stop, or a verb followed by metre
//!     distances with a direction each) and otherwise returns `None`, so
//!     anything unrecognised still goes to the model.
//!   - [`check_model_point`] runs AFTER the model. A point is admitted only if
//!     its distances and sides were stated, or it is the caller's current goal.
//!
//! Defense in depth, not a safety boundary: Occy still grounds the intent and
//! KIRRA still bounds it. Frame: `x_m` is ahead, `y_m` is left.

use kirra_planner::{MickIntent, WorldContext};

use crate::mick_fence::strip_conversational_prefix;

/// Refusal token for a model point the operator did not state.
pub const UNSTATED_POINT: &str = "MICK_UNSTATED_POINT";

/// How far a model coordinate may sit from the stated value or current goal (m).
const POINT_TOLERANCE_M: f64 = 0.05;

const STOP_PHRASES: &[&str] = &[
    "stop",
    "stop now",
    "stop moving",
    "stop there",
    "stop and hold",
    "hold",
    "hold position",
    "halt",
    "freeze",
];

const VERBS: &[&str] = &["go", "drive", "move", "creep", "roll", "head", "proceed"];

/// Longest first, so a phrase is never half-consumed as a shorter one.
const DIRECTIONS: &[(&[&str], Direction)] = &[
    (&["to", "the", "left"], Direction::Left),
    (&["to", "your", "left"], Direction::Left),
    (&["to", "the", "right"], Direction::Right),
    (&["to", "your", "right"], Direction::Right),
    (&["straight", "ahead"], Direction::Ahead),
    (&["straight", "forward"], Direction::Ahead),
    (&["straight"], Direction::Ahead),
    (&["ahead"], Direction::Ahead),
    (&["forward"], Direction::Ahead),
    (&["forwards"], Direction::Ahead),
    (&["back"], Direction::Behind),
    (&["backward"], Direction::Behind),
    (&["backwards"], Direction::Behind),
    (&["behind"], Direction::Behind),
    (&["left"], Direction::Left),
    (&["right"], Direction::Right),
];

/// Words that make a stated number unsafe to take at face value: another unit,
/// a magnitude [`number`] does not read, a negation, or the operator's own side.
const UNREADABLE: &[&str] = &[
    "foot",
    "feet",
    "ft",
    "inch",
    "inches",
    "yard",
    "yards",
    "cm",
    "centimeter",
    "centimeters",
    "centimetre",
    "centimetres",
    "mm",
    "millimeter",
    "millimeters",
    "millimetre",
    "millimetres",
    "km",
    "kilometer",
    "kilometers",
    "kilometre",
    "kilometres",
    "mile",
    "miles",
    "hundred",
    "thousand",
    "dozen",
    "quarter",
    "third",
    "minus",
    "negative",
    "not",
    "dont",
    "never",
    "my",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Direction {
    Ahead,
    Behind,
    Left,
    Right,
}

/// Lowercase word and number tokens. Unlike [`crate::mick_fence::normalize`]
/// this keeps a decimal point inside a number (`1.5`) and splits `2m`. `None`
/// for a signed or comma-joined number, which has no single safe reading.
fn tokens(text: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = text
        .chars()
        .filter(|c| *c != '\'' && *c != '\u{2019}')
        .collect();
    let digit = |i: usize| chars.get(i).is_some_and(char::is_ascii_digit);
    let mut out: Vec<String> = Vec::new();
    let mut word = String::new();
    for (i, &c) in chars.iter().enumerate() {
        let after_digit = i > 0 && digit(i - 1);
        if matches!(c, '-' | '\u{2212}' | '\u{2013}') && digit(i + 1)
            || c == ',' && after_digit && digit(i + 1)
        {
            return None;
        }
        let keep = c.is_alphanumeric() || c == '.' && digit(i + 1);
        let numeric = |c: char| c.is_ascii_digit() || c == '.';
        let joins = word.chars().last().is_none_or(|p| numeric(p) == numeric(c));
        if !(word.is_empty() || keep && joins) {
            out.push(std::mem::take(&mut word));
        }
        if keep {
            word.extend(c.to_lowercase());
        }
    }
    if !word.is_empty() {
        out.push(word);
    }
    Some(out)
}

fn is_metre(token: &str) -> bool {
    matches!(token, "m" | "meter" | "meters" | "metre" | "metres")
}

fn small_number(token: &str) -> Option<f64> {
    const WORDS: [&str; 20] = [
        "zero",
        "one",
        "two",
        "three",
        "four",
        "five",
        "six",
        "seven",
        "eight",
        "nine",
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
        "nineteen",
    ];
    let index = WORDS.iter().position(|w| *w == token)?;
    u32::try_from(index).ok().map(f64::from)
}

fn tens(token: &str) -> Option<f64> {
    Some(match token {
        "twenty" => 20.0,
        "thirty" => 30.0,
        "forty" => 40.0,
        "fifty" => 50.0,
        "sixty" => 60.0,
        "seventy" => 70.0,
        "eighty" => 80.0,
        "ninety" => 90.0,
        _ => return None,
    })
}

/// Read one number off the front of `t`: its value and the tokens consumed.
fn number(t: &[&str]) -> Option<(f64, usize)> {
    let first = *t.first()?;
    if first == "half" {
        return Some((0.5, if t.get(1) == Some(&"a") { 2 } else { 1 }));
    }
    let (mut value, mut used) = if first.starts_with(|c: char| c.is_ascii_digit() || c == '.') {
        (first.parse::<f64>().ok().filter(|v| v.is_finite())?, 1)
    } else if let Some(ten) = tens(first) {
        match t.get(1).and_then(|w| small_number(w)) {
            Some(unit) if (1.0..10.0).contains(&unit) => (ten + unit, 2),
            _ => (ten, 1),
        }
    } else {
        (small_number(first)?, 1)
    };
    if t[used..].starts_with(&["and", "a", "half"]) {
        value += 0.5;
        used += 3;
    } else if t.get(used) == Some(&"point") {
        let tenth = t.get(used + 1).and_then(|w| small_number(w))?;
        if tenth >= 10.0 {
            return None;
        }
        value += tenth / 10.0;
        used += 2;
    }
    Some((value, used))
}

fn direction(t: &[&str]) -> Option<(Direction, usize)> {
    DIRECTIONS
        .iter()
        .find(|(phrase, _)| t.starts_with(phrase))
        .map(|(phrase, d)| (*d, phrase.len()))
}

/// Parse an utterance that, as a WHOLE, is a stop or a stated-distance drive.
/// `None` for everything else, including anything trailing (`... then stop`).
#[must_use]
pub fn parse_stated(text: &str) -> Option<MickIntent> {
    let joined = tokens(text)?.join(" ");
    let mut rest = strip_conversational_prefix(&joined).unwrap_or(&joined);
    for word in ["mick ", "please "] {
        rest = rest.strip_prefix(word).unwrap_or(rest);
    }
    rest = rest.strip_suffix(" please").unwrap_or(rest);
    if STOP_PHRASES.contains(&rest) {
        return Some(MickIntent::Hold);
    }

    let words: Vec<&str> = rest.split(' ').collect();
    let mut t = &words[..];
    if !VERBS.contains(t.first()?) {
        return None;
    }
    t = &t[1..];
    for lead in [["to", "the", "point"], ["to", "a", "point"]] {
        t = t.strip_prefix(&lead[..]).unwrap_or(t);
    }

    let (mut ahead, mut left): (Option<f64>, Option<f64>) = (None, None);
    let mut unit_said = false;
    while !t.is_empty() {
        if unit_said {
            t = t.strip_prefix(&["and"][..]).unwrap_or(t);
        }
        // One direction per distance, on either side of it.
        let before = direction(t);
        t = &t[before.map_or(0, |(_, n)| n)..];
        let (metres, used) = number(t).filter(|(m, _)| *m > 0.0)?;
        t = &t[used..];
        if t.first().is_some_and(|w| is_metre(w)) {
            t = &t[1..];
            unit_said = true;
        } else if !unit_said {
            return None;
        }
        let side = match before {
            Some((d, _)) => d,
            None => {
                let (d, n) = direction(t)?;
                t = &t[n..];
                d
            }
        };
        let (axis, value) = match side {
            Direction::Ahead => (&mut ahead, metres),
            Direction::Behind => (&mut ahead, -metres),
            Direction::Left => (&mut left, metres),
            Direction::Right => (&mut left, -metres),
        };
        if axis.replace(value).is_some() {
            return None; // two distances on one axis: a path, not a point
        }
    }
    if ahead.is_none() && left.is_none() {
        return None;
    }
    Some(MickIntent::GoTo {
        x_m: ahead.unwrap_or(0.0),
        y_m: left.unwrap_or(0.0),
    })
}

/// The wire slice for an intent [`parse_stated`] can produce.
#[must_use]
pub fn stated_json(intent: &MickIntent) -> Option<String> {
    match intent {
        MickIntent::Hold => Some(r#"{"intent":"hold"}"#.to_owned()),
        MickIntent::GoTo { x_m, y_m } => {
            Some(serde_json::json!({"intent": "go_to", "x_m": x_m, "y_m": y_m}).to_string())
        }
        _ => None,
    }
}

/// Refuse a model point whose distances or sides the operator never stated.
/// Intents that carry no point pass through untouched.
///
/// # Errors
/// [`UNSTATED_POINT`] when the point is not grounded in `text` or `ctx`.
pub fn check_model_point(
    text: &str,
    ctx: &WorldContext,
    intent: &MickIntent,
) -> Result<(), &'static str> {
    let (x, y) = match *intent {
        MickIntent::GoTo { x_m, y_m }
        | MickIntent::RouteTo { x_m, y_m }
        | MickIntent::Yield { x_m, y_m }
        | MickIntent::CrossWhenClear { x_m, y_m } => (x_m, y_m),
        _ => return Ok(()),
    };
    let near = |a: f64, b: f64| (a - b).abs() <= POINT_TOLERANCE_M;
    let has_goal = ctx.goal_ahead_m != 0.0 || ctx.goal_left_m != 0.0;
    if has_goal && near(x, ctx.goal_ahead_m) && near(y, ctx.goal_left_m) {
        return Ok(());
    }

    let owned = tokens(text).ok_or(UNSTATED_POINT)?;
    let t: Vec<&str> = owned.iter().map(String::as_str).collect();
    let said = |words: &[&str]| t.iter().any(|w| words.contains(w));
    if !t.iter().any(|w| is_metre(w)) || said(UNREADABLE) {
        return Err(UNSTATED_POINT);
    }
    let mut stated = Vec::new();
    let mut i = 0;
    while i < t.len() {
        match number(&t[i..]) {
            Some((v, used)) => {
                stated.push(v);
                i += used;
            }
            None => i += 1,
        }
    }
    let magnitude_ok = |v: f64| near(v, 0.0) || stated.iter().any(|s| near(v.abs(), *s));
    let behind = said(&["back", "backward", "backwards", "behind", "reverse"]);
    let (left, right) = (said(&["left"]), said(&["right"]));
    let x_side_ok = if behind { x < 0.0 } else { x >= 0.0 };
    let y_side_ok = match (left, right) {
        (true, false) => y > 0.0,
        (false, true) => y < 0.0,
        (false, false) => near(y, 0.0),
        (true, true) => false,
    };
    if magnitude_ok(x) && magnitude_ok(y) && x_side_ok && y_side_ok {
        Ok(())
    } else {
        Err(UNSTATED_POINT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn go_to(x_m: f64, y_m: f64) -> Option<MickIntent> {
        Some(MickIntent::GoTo { x_m, y_m })
    }

    fn ctx(goal_ahead_m: f64, goal_left_m: f64) -> WorldContext {
        WorldContext {
            ego_speed_mps: 0.0,
            posture: "NOMINAL",
            goal_ahead_m,
            goal_left_m,
            may_change_left: false,
            may_change_right: false,
            objects: Vec::new(),
            available_turns: Vec::new(),
        }
    }

    #[test]
    fn stated_distances_become_the_stated_point() {
        for (text, x, y) in [
            ("go to the point two meters straight ahead", 2.0, 0.0),
            // The live regression: phi3 answered 1,-1.
            (
                "go to the point one meter ahead and one meter to the left",
                1.0,
                1.0,
            ),
            ("go one meter ahead and one meter to the right", 1.0, -1.0),
            ("Mick, please creep forward one meter.", 1.0, 0.0),
            ("Hey Rabbit, drive forward 1.5m", 1.5, 0.0),
            ("move half a meter to the left", 0.0, 0.5),
            ("move three metres to your right please", 0.0, -3.0),
            ("go left two meters", 0.0, 2.0),
            ("go six meters ahead and two to the right", 6.0, -2.0),
            ("go back one and a half meters", -1.5, 0.0),
            ("drive ahead one point five meters", 1.5, 0.0),
            ("go twenty five meters ahead", 25.0, 0.0),
        ] {
            assert_eq!(parse_stated(text), go_to(x, y), "{text:?}");
        }
    }

    #[test]
    fn a_bare_stop_is_a_hold() {
        for text in ["stop", "Stop!", "rabbit, stop", "Mick stop", "please halt"] {
            assert_eq!(parse_stated(text), Some(MickIntent::Hold), "{text:?}");
        }
    }

    #[test]
    fn anything_not_wholly_understood_is_left_to_the_model() {
        for text in [
            "",
            "go",
            "go ahead",
            "turn left",
            "take us to the kitchen",
            "go two meters",
            "go three feet ahead",
            "go forward 1,5 meters",
            "go forward -2 meters",
            "go zero meters ahead",
            "don't go two meters ahead",
            "do not stop",
            "go two meters to my left",
            "go one hundred meters ahead",
            "go two meters ahead and then one meter ahead",
            "go forward five meters then stop",
            "go two meters ahead of the door",
            "go to bay 3",
        ] {
            assert_eq!(parse_stated(text), None, "{text:?}");
        }
    }

    #[test]
    fn invented_and_wrong_side_model_points_are_refused() {
        for (text, x_m, y_m) in [
            ("turn left at the junction", -120.0, 45.0),
            ("turn left", -4.0, 0.0),
            ("take us to the kitchen", -2.0, 0.0),
            ("go to bay 3", 3.0, 0.0),
            (
                "one meter ahead and one meter to the left, slowly",
                1.0,
                -1.0,
            ),
            ("three meters to the right would be good", 3.0, 0.0),
            ("ease up two meters", 50.0, 100.0),
            ("ease up two meters", -2.0, 0.0),
            ("ease up two feet, not two meters", 2.0, 0.0),
            ("back it up two meters", 2.0, 0.0),
            ("ease up twenty five meters", 5.0, 0.0),
            ("ease up one hundred meters", 1.0, 0.0),
        ] {
            for intent in [
                MickIntent::GoTo { x_m, y_m },
                MickIntent::RouteTo { x_m, y_m },
            ] {
                assert_eq!(
                    check_model_point(text, &ctx(0.0, 0.0), &intent),
                    Err(UNSTATED_POINT),
                    "{text:?} {intent:?}"
                );
            }
        }
    }

    #[test]
    fn stated_points_the_current_goal_and_pointless_intents_pass() {
        let two = MickIntent::GoTo { x_m: 2.0, y_m: 0.0 };
        assert!(check_model_point("ease up two meters", &ctx(0.0, 0.0), &two).is_ok());
        let goal = MickIntent::GoTo {
            x_m: 12.0,
            y_m: -2.0,
        };
        assert!(check_model_point("carry on", &ctx(12.0, -2.0), &goal).is_ok());
        assert!(check_model_point("turn left", &ctx(0.0, 0.0), &MickIntent::Hold).is_ok());
        assert!(check_model_point("pull over", &ctx(0.0, 0.0), &MickIntent::PullOver).is_ok());
    }

    #[test]
    fn the_wire_slice_reparses_to_the_same_intent() {
        for text in ["stop", "go one meter ahead and one meter to the right"] {
            let intent = parse_stated(text).expect("stated");
            let slice = stated_json(&intent).expect("wire form");
            assert_eq!(MickIntent::from_llm_json(&slice), Ok(intent));
        }
    }
}
