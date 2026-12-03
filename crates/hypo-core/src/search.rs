//! Session-level search over records. Subset of `search_memories` in
//! `hypomnema.py`: phrase, all-words and prefix matching (no typo tolerance yet).

use crate::record::Record;
use regex::Regex;
use serde::Serialize;
use std::{collections::HashMap, sync::LazyLock};

static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\w+").unwrap());

#[derive(Debug, Clone, Serialize)]
pub struct SessionHit {
    pub source: String,
    pub project: String,
    pub folder: String,
    pub session: String,
    /// Day of the session's latest message.
    pub day: String,
    pub turns: usize,
    /// First user message.
    pub title: String,
    pub snippet: String,
    /// `Recent`, `Phrase`, `Words` or `Prefix`.
    pub matched: &'static str,
}

const KINDS: [&str; 3] = ["Phrase", "Words", "Prefix"];

/// Group `records` (oldest first) into sessions and rank them against `query`.
/// An empty query returns the most recent sessions.
pub fn search(records: &[Record], query: &str, limit: usize) -> Vec<SessionHit> {
    let query = query.to_lowercase();
    let terms: Vec<&str> = WORD.find_iter(&query).map(|m| m.as_str()).collect();
    let phrase = terms.join(" ");

    // Sessions without an id are grouped per folder.
    let mut groups: HashMap<(&str, &str, &str), Vec<usize>> = HashMap::new();
    for (index, r) in records.iter().enumerate() {
        let fallback = if r.session.is_empty() {
            r.folder.as_str()
        } else {
            ""
        };
        groups
            .entry((r.source.as_str(), r.session.as_str(), fallback))
            .or_default()
            .push(index);
    }

    let mut ranked: Vec<(usize, usize, SessionHit)> = Vec::new(); // (tier, last index, hit)
    for indexes in groups.values() {
        let last = *indexes.last().expect("groups are never empty");
        let best = if terms.is_empty() {
            Some((0, last))
        } else {
            indexes
                .iter()
                .filter_map(|&i| quality(&terms, &phrase, &records[i].text).map(|tier| (tier, i)))
                .min()
        };
        let Some((tier, best)) = best else { continue };
        let first_user = indexes
            .iter()
            .find(|&&i| records[i].role == "user")
            .unwrap_or(&indexes[0]);
        let latest = &records[last];
        ranked.push((
            tier,
            last,
            SessionHit {
                source: latest.source.clone(),
                project: latest.project.clone(),
                folder: latest.folder.clone(),
                session: latest.session.clone(),
                day: latest.day.clone(),
                turns: indexes.len(),
                title: compact(&records[*first_user].text, 100),
                snippet: excerpt(&records[best].text, &terms, 240),
                matched: if terms.is_empty() {
                    "Recent"
                } else {
                    KINDS[tier]
                },
            },
        ));
    }
    ranked.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.2.day.cmp(&a.2.day))
            .then_with(|| b.1.cmp(&a.1))
    });
    ranked
        .into_iter()
        .take(limit)
        .map(|(_, _, hit)| hit)
        .collect()
}

/// 0 = phrase, 1 = every term is a word, 2 = every term prefixes a word.
fn quality(terms: &[&str], phrase: &str, text: &str) -> Option<usize> {
    let lowered = text.to_lowercase();
    if !terms.iter().all(|t| lowered.contains(t)) {
        return None; // cheap reject: every tier needs each term somewhere in the text
    }
    let words: Vec<&str> = WORD.find_iter(&lowered).map(|m| m.as_str()).collect();
    if words.join(" ").contains(phrase) {
        Some(0)
    } else if terms.iter().all(|t| words.contains(t)) {
        Some(1)
    } else if terms.iter().all(|t| words.iter().any(|w| w.starts_with(t))) {
        Some(2)
    } else {
        None
    }
}

/// Like `compact`, but a long text is cut around the first query term so the match survives.
fn excerpt(text: &str, terms: &[&str], limit: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = text.chars().collect();
    let lowered: Vec<char> = chars.iter().flat_map(|c| c.to_lowercase()).collect();
    // Lowercasing can change length (rare); then fall back to keeping both ends.
    if chars.len() <= limit || lowered.len() != chars.len() {
        return compact(&text, limit);
    }
    let lowered: String = lowered.into_iter().collect();
    let Some(at) = terms
        .iter()
        .filter_map(|t| lowered.find(t))
        .min()
        .map(|byte| lowered[..byte].chars().count())
    else {
        return compact(&text, limit);
    };
    let start = at.saturating_sub(limit / 6).min(chars.len() - limit);
    let end = start + limit;
    format!(
        "{}{}{}",
        if start > 0 { "… " } else { "" },
        chars[start..end].iter().collect::<String>(),
        if end < chars.len() { " …" } else { "" }
    )
}

/// Collapse whitespace; keep both ends of long text.
pub fn compact(text: &str, limit: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= limit {
        return text;
    }
    let half = limit / 2;
    format!(
        "{} … {}",
        chars[..half].iter().collect::<String>(),
        chars[chars.len() - half..].iter().collect::<String>()
    )
}

#[cfg(test)]
mod tests {
    use super::excerpt;

    #[test]
    fn excerpt_keeps_the_match() {
        let text = format!("{} needle {}", "a ".repeat(300), "b ".repeat(300));
        let cut = excerpt(&text, &["needle"], 60);
        assert!(cut.contains("needle"), "{cut}");
        assert!(cut.starts_with("… ") && cut.ends_with(" …"));
        assert_eq!(excerpt("short text", &["text"], 60), "short text");
    }
}
