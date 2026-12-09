//! Full-text search over sessions. One document per session, keyed by session id.
//!
//! The index holds the person's messages, the agent's replies and progress notes, and
//! plan and canvas bodies. Tool output stays out. A hit returns the whole document when
//! it is short, else the window of it with the most matches.

use aho_corasick::{AhoCorasick, MatchKind};
use rust_stemmers::{Algorithm, Stemmer};

use crate::db::SessionView;
use crate::transcript::Role;

/// Text past this is not indexed, which keeps a Postgres tsvector well under its 1 MB limit.
pub(crate) const INDEX_BYTES: usize = 400_000;
/// About 2,000 tokens. A longer document is cut to the window with the most matches.
pub(crate) const WINDOW_BYTES: usize = 8_000;
const MAX_TERMS: usize = 12;

/// The session as one plain-text document: each message, plan, and canvas in order.
pub(crate) fn document(view: &SessionView) -> String {
    let mut out = String::new();
    for (index, message) in view.messages.iter().enumerate() {
        let label = match message.role {
            Role::User => "[user]",
            Role::Assistant => "[assistant]",
        };
        let mut body: Vec<&str> = message.notes.iter().map(String::as_str).collect();
        body.push(&message.text);
        push_block(&mut out, label, &body);
        push_documents(&mut out, view, |after| after == index);
    }
    let count = view.messages.len();
    push_documents(&mut out, view, |after| after >= count);
    out.truncate(out.trim_end().len());
    out
}

fn push_documents(out: &mut String, view: &SessionView, here: impl Fn(usize) -> bool) {
    for plan in view.plans.iter().filter(|plan| here(plan.after_message)) {
        let label = format!("[plan: {}]", plan.title);
        let overview = plan.overview.as_deref().unwrap_or("");
        push_block(out, &label, &[overview, &plan.body]);
    }
    for canvas in view
        .canvases
        .iter()
        .filter(|canvas| here(canvas.after_message))
    {
        let label = format!("[canvas: {}]", canvas.title);
        push_block(out, &label, &[&canvas.body]);
    }
}

fn push_block(out: &mut String, label: &str, parts: &[&str]) {
    let parts: Vec<&str> = parts
        .iter()
        .map(|part| part.trim())
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        return;
    }
    out.push_str(label);
    out.push('\n');
    out.push_str(&parts.join("\n"));
    out.push_str("\n\n");
}

/// What gets indexed: the document, cut at `INDEX_BYTES`.
pub(crate) fn index_text(view: &SessionView) -> String {
    let mut text = document(view);
    if text.len() > INDEX_BYTES {
        text.truncate(floor_boundary(&text, INDEX_BYTES));
    }
    text
}

/// Distinct lowercase words of two or more characters. Only letters and digits survive,
/// so a term is safe inside an FTS5 or tsquery expression.
pub(crate) fn terms(query: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for word in query.split(|ch: char| !ch.is_alphanumeric()) {
        let word = word.to_lowercase();
        if word.chars().count() < 2 || found.contains(&word) {
            continue;
        }
        found.push(word);
        if found.len() == MAX_TERMS {
            break;
        }
    }
    found
}

/// Any term matches; ranking puts sessions with more of them first.
pub(crate) fn fts5_query(terms: &[String]) -> String {
    terms
        .iter()
        .map(|term| format!("\"{term}\""))
        .collect::<Vec<_>>()
        .join(" OR ")
}

pub(crate) fn tsquery(terms: &[String]) -> String {
    terms.join(" | ")
}

/// The whole document when it fits, else the `WINDOW_BYTES` around the densest run of
/// matches, cut at line breaks. The flag says whether anything was left out.
pub(crate) fn window(text: &str, terms: &[String]) -> (String, bool) {
    if text.len() <= WINDOW_BYTES {
        return (text.to_string(), false);
    }
    let (first, last) = densest(text, terms).unwrap_or((0, 0));
    let slack = WINDOW_BYTES.saturating_sub(last - first);
    let mut start = first.saturating_sub(slack / 2);
    let mut end = (start + WINDOW_BYTES).min(text.len());
    if end == text.len() {
        start = text.len().saturating_sub(WINDOW_BYTES);
    }
    start = ceil_boundary(text, start);
    end = floor_boundary(text, end);
    if start > 0 {
        if let Some(offset) = text[start..first.max(start)].find('\n') {
            start += offset + 1;
        }
    }
    if end < text.len() {
        if let Some(offset) = text[last.min(end)..end].rfind('\n') {
            end = last.min(end) + offset;
        }
    }
    let mut out = String::new();
    if start > 0 {
        out.push_str("…\n");
    }
    out.push_str(&text[start..end]);
    if end < text.len() {
        out.push_str("\n…");
    }
    (out, true)
}

/// Byte range from the first to the last match of the `WINDOW_BYTES` stretch that holds
/// the most distinct terms, then the most matches. Both indexes stem, so a hit on
/// "caching" may only say "cached": each term also matches by its Snowball stem, at the
/// start of a word.
fn densest(text: &str, terms: &[String]) -> Option<(usize, usize)> {
    let stemmer = Stemmer::create(Algorithm::English);
    let mut patterns = Vec::new();
    let mut term_of = Vec::new();
    for (index, term) in terms.iter().enumerate() {
        let stem = stemmer.stem(term);
        if stem != term.as_str() {
            patterns.push(stem.into_owned());
            term_of.push(index);
        }
        patterns.push(term.clone());
        term_of.push(index);
    }
    let matcher = AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .match_kind(MatchKind::LeftmostLongest)
        .build(&patterns)
        .ok()?;
    let found: Vec<(usize, usize, usize)> = matcher
        .find_iter(text)
        .filter(|hit| starts_word(text, hit.start()))
        .map(|hit| (hit.start(), hit.end(), term_of[hit.pattern().as_usize()]))
        .collect();
    let mut seen = vec![0_usize; terms.len()];
    let mut distinct = 0;
    let mut end = 0;
    let mut best: Option<((usize, usize), (usize, usize))> = None;
    for first in 0..found.len() {
        while end < found.len() && found[end].1 - found[first].0 <= WINDOW_BYTES {
            let term = found[end].2;
            distinct += usize::from(seen[term] == 0);
            seen[term] += 1;
            end += 1;
        }
        let score = (distinct, end - first);
        if best.is_none_or(|(most, _)| score > most) {
            best = Some((score, (found[first].0, found[end - 1].1)));
        }
        let term = found[first].2;
        seen[term] -= 1;
        distinct -= usize::from(seen[term] == 0);
    }
    best.map(|(_, range)| range)
}

fn starts_word(text: &str, at: usize) -> bool {
    !text[..at]
        .chars()
        .next_back()
        .is_some_and(char::is_alphanumeric)
}

fn floor_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::{Canvas, Message, Plan};

    fn message(role: Role, text: &str) -> Message {
        Message {
            role,
            text: text.to_string(),
            notes: Vec::new(),
            at: None,
        }
    }

    #[test]
    fn document_keeps_messages_plans_and_canvases_in_order() {
        let mut reply = message(Role::Assistant, "Dropped Redis.");
        reply.notes = vec!["Reading cache.rs.".to_string()];
        let view = SessionView {
            messages: vec![message(Role::User, "why is the cache slow"), reply],
            tool_calls: Vec::new(),
            plans: vec![Plan {
                title: "Cache layer".to_string(),
                overview: Some("Remove Redis".to_string()),
                body: "Use the in-process LRU.".to_string(),
                source: "CreatePlan".to_string(),
                after_message: 0,
            }],
            canvases: vec![Canvas {
                slug: "c".to_string(),
                title: "Latency".to_string(),
                body: "p99 fell".to_string(),
                source: "Write".to_string(),
                after_message: 7,
            }],
            ..SessionView::default()
        };
        assert_eq!(
            document(&view),
            "[user]\nwhy is the cache slow\n\n\
             [plan: Cache layer]\nRemove Redis\nUse the in-process LRU.\n\n\
             [assistant]\nReading cache.rs.\nDropped Redis.\n\n\
             [canvas: Latency]\np99 fell"
        );
    }

    #[test]
    fn terms_are_distinct_alphanumeric_words() {
        assert_eq!(
            terms("Why did we drop Redis? redis \"cache\"-layer a"),
            vec!["why", "did", "we", "drop", "redis", "cache", "layer"]
        );
        assert_eq!(fts5_query(&terms("redis cache")), "\"redis\" OR \"cache\"");
        assert_eq!(tsquery(&terms("redis cache")), "redis | cache");
    }

    #[test]
    fn a_short_document_comes_back_whole() {
        let (text, cut) = window("[user]\nhello redis", &terms("redis"));
        assert_eq!(text, "[user]\nhello redis");
        assert!(!cut);
    }

    #[test]
    fn a_long_document_is_cut_around_the_densest_matches() {
        let filler = "nothing to see here\n".repeat(1_000);
        let text = format!("{filler}we dropped Redis because the Redis TTLs drifted\n{filler}");
        let (window, cut) = window(&text, &terms("redis ttls"));
        assert!(cut);
        assert!(window.len() <= WINDOW_BYTES + 8);
        assert!(window.contains("we dropped Redis because the Redis TTLs drifted"));
        assert!(window.starts_with("…\nnothing"));
        assert!(window.ends_with("here\n…"));
    }

    #[test]
    fn the_window_finds_stemmed_forms_of_a_term() {
        let filler = "nothing to see here\n".repeat(1_000);
        let text = format!("{filler}the build cached every layer\n{filler}");
        let (window, _) = window(&text, &terms("caching"));
        assert!(window.contains("the build cached every layer"));
    }

    #[test]
    fn the_window_prefers_more_distinct_terms_over_more_matches() {
        let filler = "nothing to see here\n".repeat(1_000);
        let chatter = "we were between answers\n".repeat(400);
        let text = format!("{chatter}{filler}we dropped redis\n{filler}");
        let (window, _) = window(&text, &terms("we redis"));
        assert!(window.contains("we dropped redis"));
    }

    #[test]
    fn matches_start_at_a_word() {
        assert_eq!(densest("between answers", &terms("we")), None);
        assert_eq!(densest("so we left", &terms("we")), Some((3, 5)));
    }

    /// Times `document` and `window` on transcripts from typical to far past the index
    /// cap. Run with:
    /// `cargo test --release -p cadri-core --lib session_window_benchmark -- --ignored --nocapture`
    #[test]
    #[ignore = "performance benchmark; run in release"]
    fn session_window_benchmark() {
        use std::time::{Duration, Instant};

        const ROUNDS: u32 = 20;
        let line = "I read the cache layer and the TTLs drift when the pod restarts under load.";
        let few = terms("redis ttl drift");
        let many = terms("why did we drop redis cache layer ttl drift restart pod load");
        for bytes in [20_000, 400_000, 2_000_000] {
            let mut messages = Vec::new();
            let mut size = 0;
            while size < bytes {
                let text = format!("{line} Turn {} found nothing new.", messages.len());
                size += text.len() + 16;
                let role = if messages.len() % 2 == 0 {
                    Role::User
                } else {
                    Role::Assistant
                };
                messages.push(message(role, &text));
            }
            let view = SessionView {
                messages,
                ..SessionView::default()
            };
            let started = Instant::now();
            for _ in 0..ROUNDS {
                std::hint::black_box(document(&view));
            }
            let built = started.elapsed() / ROUNDS;
            let text = document(&view);
            for (label, terms) in [("3 terms", &few), ("12 terms", &many)] {
                let mut worst = Duration::ZERO;
                let started = Instant::now();
                for _ in 0..ROUNDS {
                    let round = Instant::now();
                    std::hint::black_box(window(&text, terms));
                    worst = worst.max(round.elapsed());
                }
                println!(
                    "{:>9} bytes, {label:>8}: document {built:>9.2?}, window mean {:>9.2?}, max {worst:>9.2?}",
                    text.len(),
                    started.elapsed() / ROUNDS,
                );
            }
        }
    }

    #[test]
    fn a_long_document_without_matches_starts_at_the_top() {
        let text = "é line\n".repeat(2_000);
        let (window, cut) = window(&text, &terms("absent"));
        assert!(cut);
        assert!(window.starts_with("é line"));
        assert!(window.ends_with("\n…"));
    }
}
