//! Overall decision per call: the table in docs/design/rules.md#decision-per-call.

use crate::check::{Checker, Verdict};
use crate::model::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Ask(String),
    Deny(String),
    /// The hook stays silent; Claude decides.
    Silent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub decision: Decision,
    /// "Split it"/"could not parse" denial: subject to the loop guard.
    pub retry: bool,
}

impl Outcome {
    fn new(decision: Decision) -> Self {
        Outcome { decision, retry: false }
    }

    fn retry(reason: String) -> Self {
        Outcome { decision: Decision::Deny(reason), retry: true }
    }
}

/// Decision categories for the log and `corpus-diff` tables; plus errors before a decision: `bad-input`,
/// `settings-error`, `panic`.
pub const CATEGORIES: &[&str] =
    &["allow", "silent", "split", "unparsed", "ask", "ask-dynamic", "ask-script", "ask-flag", "ask-repeat", "deny", "bad-input", "settings-error", "panic"];

const UNKNOWN_FLAG: &str = "cannot tell where the command inside starts";

/// Decision category: kind of denial or prompt, without the command text.
pub fn category(o: &Outcome) -> &'static str {
    match &o.decision {
        Decision::Allow => "allow",
        Decision::Silent => "silent",
        Decision::Deny(r) if o.retry && r.starts_with("Could not parse") => "unparsed",
        Decision::Deny(_) if o.retry => "split",
        Decision::Deny(_) => "deny",
        Decision::Ask(r) if r.contains(UNKNOWN_FLAG) => "ask-flag",
        Decision::Ask(r) if r.contains("cannot read script") => "ask-script",
        Decision::Ask(r) if r.contains("built at runtime") => "ask-dynamic",
        Decision::Ask(_) => "ask",
    }
}

/// Segment state for the "split it" advice.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Seg {
    /// No parts.
    Empty,
    Allowed,
    Pending,
}

pub fn decide(a: &Analysis, command: &str, checker: &Checker) -> Outcome {
    let seg_text = |i: usize| a.segments.get(i).map(|s| short(&s.text)).unwrap_or_default();
    let verdicts: Vec<Option<Verdict>> = a
        .parts
        .iter()
        .map(|p| match &p.kind {
            PartKind::Command(c) => Some(checker.check(c)),
            // The script's text is unknown, but a nested rule (`docker * (bash /opt/*)`) allows running it.
            PartKind::ScriptUnreadable { path, launcher, .. } if checker.allows_unread(launcher, path) => Some(Verdict::Allow),
            _ => None,
        })
        .collect();

    for (p, v) in a.parts.iter().zip(&verdicts) {
        if let Some(Verdict::Deny(rule)) = v {
            return Outcome::new(Decision::Deny(format!("Blocked: `{}` matches deny rule {rule}.", seg_text(p.segment))));
        }
    }
    if let Some(reason) = a.parts.iter().find_map(|p| match &p.kind {
        PartKind::Unparsed { reason } => Some(reason),
        _ => None,
    }) {
        return Outcome::retry(format!(
            "Could not parse this command ({reason}). Split it into simple commands and run them as separate tool calls."
        ));
    }
    for (p, v) in a.parts.iter().zip(&verdicts) {
        match &p.kind {
            _ if v.is_some() => {}
            PartKind::UnknownFlag { wrapper, flag } => {
                return Outcome::new(Decision::Ask(format!("`{}`: unknown flag {flag} of `{wrapper}`, {UNKNOWN_FLAG}.", seg_text(p.segment))));
            }
            PartKind::Dynamic { reason } => {
                return Outcome::new(Decision::Ask(format!("`{}`: command is built at runtime ({reason}).", seg_text(p.segment))));
            }
            PartKind::ScriptUnreadable { path, reason, .. } => {
                return Outcome::new(Decision::Ask(format!("`{}`: cannot read script {path} ({reason}).", seg_text(p.segment))));
            }
            _ => {}
        }
    }
    if a.parts.is_empty() {
        return Outcome::new(Decision::Silent);
    }

    let mut segs = vec![Seg::Empty; a.segments.len().max(1)];
    for (p, v) in a.parts.iter().zip(&verdicts) {
        let i = p.segment.min(segs.len() - 1);
        let allowed = matches!(v, Some(Verdict::Allow));
        segs[i] = match (segs[i], allowed) {
            (Seg::Pending, _) | (_, false) => Seg::Pending,
            _ => Seg::Allowed,
        };
    }
    let counted = segs.iter().filter(|s| **s != Seg::Empty).count();

    if counted == 1 {
        let ask = a.parts.iter().zip(&verdicts).find_map(|(p, v)| match v {
            Some(Verdict::Ask(rule)) => Some((p.segment, rule)),
            _ => None,
        });
        if let Some((seg, rule)) = ask {
            return Outcome::new(Decision::Ask(format!("`{}` matches ask rule {rule}.", seg_text(seg))));
        }
    }
    if segs.iter().all(|s| *s != Seg::Pending) {
        return Outcome::new(Decision::Allow);
    }
    if counted == 1 {
        return Outcome::new(Decision::Silent);
    }
    Outcome::retry(split_advice(a, command, &segs))
}

/// Consecutive allowed segments go in one call, each unallowed one separately; an empty segment goes with the
/// next one.
fn split_advice(a: &Analysis, command: &str, segs: &[Seg]) -> String {
    let mut key = vec![0usize; segs.len()];
    let mut group = 0;
    let mut prev: Option<Seg> = None;
    for (i, s) in segs.iter().enumerate() {
        if *s == Seg::Empty {
            continue;
        }
        if !(*s == Seg::Allowed && prev == Some(Seg::Allowed)) {
            group += 1;
        }
        key[i] = group;
        prev = Some(*s);
    }
    // Empty ones take the key of the next non-empty one; at the tail, of the previous one.
    let mut next = 0;
    for i in (0..segs.len()).rev() {
        if segs[i] == Seg::Empty {
            key[i] = next;
        } else {
            next = key[i];
        }
    }
    let mut last = 0;
    for k in key.iter_mut() {
        if *k == 0 {
            *k = last;
        } else {
            last = *k;
        }
    }

    let mut lines = Vec::new();
    let mut i = 0;
    while i < segs.len() {
        let mut j = i;
        while j + 1 < segs.len() && key[j + 1] == key[i] {
            j += 1;
        }
        let text = match (a.segments.get(i), a.segments.get(j)) {
            (Some(s), Some(e)) if e.span.end <= command.len() && s.span.start <= e.span.end => command[s.span.start..e.span.end].trim().to_string(),
            _ => command.trim().to_string(),
        };
        let pending = segs[i..=j].contains(&Seg::Pending);
        let note = if pending { " (needs approval)" } else { " (pre-approved)" };
        lines.push(format!("{}. `{}`{note}", lines.len() + 1, excerpt(&text)));
        i = j + 1;
    }
    format!(
        "This compound command mixes pre-approved parts with parts that need approval. Run each of these as a \
         separate tool call, so approval applies to a simple command:\n{}",
        lines.join("\n")
    )
}

/// For the advice: verbatim if under 300 chars, otherwise the beginning.
fn excerpt(s: &str) -> String {
    if s.chars().count() <= 300 { s.to_string() } else { s.chars().take(299).collect::<String>() + "…" }
}

/// One line, at most 200 chars.
fn short(s: &str) -> String {
    let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= 200 { one } else { one.chars().take(199).collect::<String>() + "…" }
}
