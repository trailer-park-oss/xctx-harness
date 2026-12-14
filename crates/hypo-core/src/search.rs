//! Session-level search. Messages are matched with SQLite FTS5 (porter
//! stemming), ranked by bm25 with a boost for user messages and recent days,
//! and grouped into sessions by their best message.

use crate::{
    record::Record,
    store::{self, Connection},
};
use anyhow::Result;
use regex::Regex;
use rusqlite::{OptionalExtension, params};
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
    /// `Recent`, `Phrase`, `Words` (all terms) or `Any` (some terms).
    pub matched: &'static str,
}

/// Rank sessions in `conn` against `query`; an empty query returns the most recent sessions.
pub fn search(conn: &Connection, query: &str, limit: usize) -> Result<Vec<SessionHit>> {
    let lowered = query.to_lowercase();
    let terms: Vec<&str> = WORD.find_iter(&lowered).map(|m| m.as_str()).collect();
    if terms.is_empty() {
        return Ok(recent(&store::load_all(conn)?, limit));
    }
    // `\w+` terms hold no quotes, so quoting them is enough to escape FTS syntax.
    let quoted: Vec<String> = terms.iter().map(|t| format!("\"{t}\"")).collect();
    // The last term is a prefix, so a half-typed word still matches.
    let joined = |sep: &str| format!("{}*", quoted.join(sep));
    let mut tiers = vec![("Words", joined(" "))];
    if terms.len() > 1 {
        tiers.insert(0, ("Phrase", format!("\"{}\"*", terms.join(" "))));
        tiers.push(("Any", joined(" OR ")));
    }

    let mut stmt = conn.prepare_cached(
        "WITH hits AS MATERIALIZED (
            SELECT a.rowid AS id, a.source, a.session,
                CASE WHEN a.session = '' THEN a.folder ELSE '' END AS fallback,
                bm25(activity_fts)
                    * CASE a.role WHEN 'user' THEN 1.5 ELSE 1.0 END
                    * (1.0 + 0.25 / (1.0 + max(0.0, julianday('now') - julianday(a.day)) / 30.0))
                    AS score
            FROM activity_fts JOIN activity a ON a.rowid = activity_fts.rowid
            WHERE activity_fts MATCH ?1)
         SELECT source, session, fallback, id, min(score) FROM hits
         GROUP BY source, session, fallback ORDER BY min(score) LIMIT ?2",
    )?;
    let mut seen: Vec<(String, String, String)> = Vec::new();
    let mut hits = Vec::new();
    for (kind, fts) in tiers {
        let rows: Vec<(String, String, String, i64)> = stmt
            .query_map(params![fts, (limit + seen.len()) as i64], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        for (source, session, fallback, best) in rows {
            if hits.len() == limit {
                return Ok(hits);
            }
            let key = (source, session, fallback);
            if seen.contains(&key) {
                continue;
            }
            hits.push(session_hit(conn, &key, best, &terms, kind)?);
            seen.push(key);
        }
    }
    Ok(hits)
}

fn session_hit(
    conn: &Connection,
    (source, session, fallback): &(String, String, String),
    best: i64,
    terms: &[&str],
    matched: &'static str,
) -> Result<SessionHit> {
    const SCOPE: &str =
        "FROM activity WHERE source = ?1 AND session = ?2 AND (?2 != '' OR folder = ?3)";
    let key = params![source, session, fallback];
    let turns: i64 = conn
        .prepare_cached(&format!("SELECT count(*) {SCOPE}"))?
        .query_row(key, |row| row.get(0))?;
    let (project, folder, day): (String, String, String) = conn
        .prepare_cached(&format!(
            "SELECT project, folder, day {SCOPE} ORDER BY day DESC, rowid DESC LIMIT 1"
        ))?
        .query_row(key, |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
    let title: String = conn
        .prepare_cached(&format!(
            "SELECT text {SCOPE} ORDER BY role != 'user', day, rowid LIMIT 1"
        ))?
        .query_row(key, |row| row.get(0))?;
    let text: Option<String> = conn
        .prepare_cached("SELECT text FROM activity WHERE rowid = ?1")?
        .query_row([best], |row| row.get(0))
        .optional()?;
    Ok(SessionHit {
        source: source.clone(),
        project,
        folder,
        session: session.clone(),
        day,
        turns: turns as usize,
        title: compact(&title, 100),
        snippet: excerpt(&text.unwrap_or_default(), terms, 240),
        matched,
    })
}

/// Group `records` (oldest first) into sessions, most recent first.
pub fn recent(records: &[Record], limit: usize) -> Vec<SessionHit> {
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
    let mut ranked: Vec<(usize, SessionHit)> = groups
        .values()
        .map(|indexes| {
            let last = *indexes.last().expect("groups are never empty");
            let first_user = indexes
                .iter()
                .find(|&&i| records[i].role == "user")
                .unwrap_or(&indexes[0]);
            let latest = &records[last];
            let hit = SessionHit {
                source: latest.source.clone(),
                project: latest.project.clone(),
                folder: latest.folder.clone(),
                session: latest.session.clone(),
                day: latest.day.clone(),
                turns: indexes.len(),
                title: compact(&records[*first_user].text, 100),
                snippet: compact(&latest.text, 240),
                matched: "Recent",
            };
            (last, hit)
        })
        .collect();
    ranked.sort_by(|a, b| b.1.day.cmp(&a.1.day).then_with(|| b.0.cmp(&a.0)));
    ranked.into_iter().take(limit).map(|(_, hit)| hit).collect()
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
    use super::{excerpt, search};
    use crate::{record::Record, store};
    use rusqlite::Connection;
    use std::path::Path;

    fn db(rows: &[(&str, &str, &str)]) -> Connection {
        let mut conn = store::open_at(Path::new(":memory:")).unwrap();
        let records: Vec<Record> = rows
            .iter()
            .map(|&(session, role, text)| Record {
                source: "Claude".into(),
                project: "p".into(),
                folder: "/p".into(),
                role: role.into(),
                text: text.into(),
                day: "2026-12-01".into(),
                session: session.into(),
            })
            .collect();
        store::store(&mut conn, &records).unwrap();
        conn
    }

    fn sessions(conn: &Connection, query: &str) -> Vec<(String, &'static str)> {
        search(conn, query, 10)
            .unwrap()
            .into_iter()
            .map(|h| (h.session, h.matched))
            .collect()
    }

    #[test]
    fn stems_words() {
        let conn = db(&[("a", "user", "the context was compacted")]);
        assert_eq!(sessions(&conn, "compaction"), [("a".into(), "Words")]);
        let conn = db(&[("a", "user", "context compaction")]);
        assert_eq!(sessions(&conn, "compacted"), [("a".into(), "Words")]);
    }

    #[test]
    fn phrase_beats_words_beats_any() {
        let conn = db(&[
            ("any", "user", "only the token appears"),
            ("words", "user", "token rotation must refresh"),
            ("phrase", "user", "refresh token now"),
            ("none", "user", "unrelated"),
        ]);
        assert_eq!(
            sessions(&conn, "refresh token"),
            [
                ("phrase".into(), "Phrase"),
                ("words".into(), "Words"),
                ("any".into(), "Any"),
            ]
        );
    }

    #[test]
    fn groups_by_session_with_title_and_turns() {
        let conn = db(&[
            ("a", "user", "first question"),
            ("a", "assistant", "about sqlite"),
            ("a", "assistant", "sqlite again"),
        ]);
        let hits = search(&conn, "sqlite", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(
            (hits[0].turns, hits[0].title.as_str()),
            (3, "first question")
        );
        assert_eq!(hits[0].day, "2026-12-01");
    }

    #[test]
    fn user_messages_rank_higher() {
        let conn = db(&[
            ("bot", "assistant", "deploy the widget"),
            ("me", "user", "deploy the widget"),
        ]);
        assert_eq!(sessions(&conn, "widget")[0].0, "me");
    }

    #[test]
    fn last_term_is_a_prefix() {
        let conn = db(&[("a", "user", "kubernetes cluster")]);
        assert_eq!(sessions(&conn, "kuber"), [("a".into(), "Words")]);
    }

    #[test]
    fn fts_syntax_is_quoted() {
        let conn = db(&[("a", "user", "near the end, foo bar")]);
        for query in [
            r#"""#,
            r#""foo"#,
            "-foo",
            "foo -bar",
            "NEAR(foo bar)",
            "*",
            "foo*",
            "AND OR NOT",
            "col:foo",
            "^foo",
        ] {
            assert!(search(&conn, query, 10).is_ok(), "{query}");
        }
        assert_eq!(sessions(&conn, "NEAR foo").len(), 1);
        assert_eq!(sessions(&conn, r#"-"bar""#).len(), 1);
    }

    #[test]
    fn triggers_follow_plain_sql() {
        let conn = db(&[]);
        // As the Python tool writes: plain INSERT/UPDATE/DELETE on `activity`.
        conn.execute(
            "INSERT INTO activity (id, source, project, folder, role, text, day, session)
             VALUES ('x', 'Codex', 'p', '/p', 'user', 'zebra stripes', '2026-12-01', 's')",
            [],
        )
        .unwrap();
        assert_eq!(sessions(&conn, "zebra").len(), 1);
        conn.execute("UPDATE activity SET text = 'lion mane' WHERE id = 'x'", [])
            .unwrap();
        assert!(sessions(&conn, "zebra").is_empty());
        assert_eq!(sessions(&conn, "lion").len(), 1);
        conn.execute("DELETE FROM activity WHERE id = 'x'", [])
            .unwrap();
        assert!(sessions(&conn, "lion").is_empty());
        conn.execute(
            "INSERT INTO activity_fts(activity_fts) VALUES ('integrity-check')",
            [],
        )
        .unwrap();
    }

    #[test]
    fn existing_rows_are_backfilled_and_version_kept() {
        let dir = std::env::temp_dir().join(format!("hypo-fts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.sqlite3");
        let _ = std::fs::remove_file(&path);
        {
            // A database written by the Python tool before the index existed.
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE activity (id TEXT PRIMARY KEY, day TEXT NOT NULL, source TEXT NOT NULL,
                    project TEXT NOT NULL, folder TEXT NOT NULL, role TEXT NOT NULL, text TEXT NOT NULL,
                    session TEXT NOT NULL DEFAULT '', stored_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
                 INSERT INTO activity (id, day, source, project, folder, role, text, session)
                    VALUES ('x', '2026-12-01', 'Codex', 'p', '/p', 'user', 'old backlog item', 's');
                 PRAGMA user_version = 2;",
            )
            .unwrap();
        }
        for _ in 0..2 {
            let conn = store::open_at(&path).unwrap();
            assert_eq!(sessions(&conn, "backlog").len(), 1);
            let version: i64 = conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(version, 2);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn empty_query_lists_recent_sessions() {
        let conn = db(&[("a", "user", "one"), ("b", "user", "two")]);
        let hits = search(&conn, "  ", 10).unwrap();
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|h| h.matched == "Recent"));
    }

    #[test]
    fn excerpt_keeps_the_match() {
        let text = format!("{} needle {}", "a ".repeat(300), "b ".repeat(300));
        let cut = excerpt(&text, &["needle"], 60);
        assert!(cut.contains("needle"), "{cut}");
        assert!(cut.starts_with("… ") && cut.ends_with(" …"));
        assert_eq!(excerpt("short text", &["text"], 60), "short text");
    }
}
