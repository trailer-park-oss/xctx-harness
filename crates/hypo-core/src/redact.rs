//! Credential redaction. Port of `redact_sensitive`; the two `key = value`
//! patterns are rewritten without look-around (unsupported by `regex`).

use regex::{Captures, Regex};
use std::{borrow::Cow, sync::LazyLock};

const FIELD: &str = r"(?:api[_-]?key|access[_-]?token|auth[_-]?token|refresh[_-]?token|client[_-]?secret|password|passwd|secret|token)";

static FIXED: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    [
        (
            r"(?is)-----BEGIN [^-]+-----.*?-----END [^-]+-----",
            "[REDACTED KEY]",
        ),
        (
            r"(?i)(\bBearer\s+)[A-Za-z0-9._~+/=-]{12,}",
            "${1}[REDACTED]",
        ),
        (r"\b(?:sk|rk|pk)-[A-Za-z0-9_-]{16,}\b", "[REDACTED KEY]"),
        (
            r"\b(?:gh[pousr]_|github_pat_|xox[baprs]-)[A-Za-z0-9_-]{16,}\b",
            "[REDACTED TOKEN]",
        ),
        (r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b", "[REDACTED KEY]"),
        (r"\bAIza[0-9A-Za-z_-]{30,}\b", "[REDACTED KEY]"),
        (
            r"\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b",
            "[REDACTED TOKEN]",
        ),
    ]
    .into_iter()
    .map(|(pattern, replacement)| (Regex::new(pattern).unwrap(), replacement))
    .collect()
});
static QUOTED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?i)(\b{FIELD}\s*[:=]\s*)(?:"([^"']{{8,}})"|'([^"']{{8,}})')"#
    ))
    .unwrap()
});
static BARE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)(\b{FIELD}\s*[:=]\s*)([A-Za-z0-9._~+/=-]{{8,}})($|[\s,;}}])"
    ))
    .unwrap()
});

/// Returns the redacted text and how many values were replaced.
pub fn redact(text: &str) -> (String, usize) {
    let mut text = text.to_string();
    let mut count = 0;
    for (re, replacement) in FIXED.iter() {
        apply(&mut text, re, |c| {
            count += 1;
            let mut out = String::new();
            c.expand(replacement, &mut out);
            out
        });
    }
    apply(&mut text, &QUOTED, |c| {
        let (quote, value) = match c.get(2) {
            Some(v) => ('"', v.as_str()),
            None => ('\'', &c[3]),
        };
        if value.starts_with("[REDACTED") {
            return c[0].to_string();
        }
        count += 1;
        format!("{}{quote}[REDACTED]{quote}", &c[1])
    });
    apply(&mut text, &BARE, |c| {
        count += 1;
        format!("{}[REDACTED]{}", &c[1], &c[3])
    });
    (text, count)
}

fn apply(text: &mut String, re: &Regex, mut replace: impl FnMut(&Captures) -> String) {
    let replaced = match re.replace_all(text, |c: &Captures| replace(c)) {
        Cow::Owned(s) => s,
        Cow::Borrowed(_) => return,
    };
    *text = replaced;
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn redacts_known_shapes_and_leaves_prose() {
        let input = "key sk-abcdefghijklmnop1234 and Authorization: Bearer abcdefghijkl1234, password=\"hunter2hunter2\", token: abcd1234efgh; the token system is fine";
        let (out, count) = redact(input);
        assert_eq!(
            out,
            "key [REDACTED KEY] and Authorization: Bearer [REDACTED], password=\"[REDACTED]\", token: [REDACTED]; the token system is fine"
        );
        assert_eq!(count, 4);
    }
}
