use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt::Write;

/// One user/assistant message. Mirrors a row of the `activity` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub source: String,
    pub project: String,
    pub folder: String,
    pub role: String,
    pub text: String,
    /// Local date, `YYYY-MM-DD`.
    pub day: String,
    pub session: String,
}

impl Record {
    /// Row id. Byte-compatible with the Python implementation (sha256 of
    /// `json.dumps({day,folder,project,role,source,text}, sort_keys=True, ensure_ascii=False)`),
    /// so both versions can share one database.
    pub fn id(&self) -> String {
        let j = |s: &str| serde_json::to_string(s).expect("a str always serializes");
        let raw = format!(
            "{{\"day\": {}, \"folder\": {}, \"project\": {}, \"role\": {}, \"source\": {}, \"text\": {}}}",
            j(&self.day),
            j(&self.folder),
            j(&self.project),
            j(&self.role),
            j(&self.source),
            j(&self.text),
        );
        Sha256::digest(raw.as_bytes())
            .iter()
            .fold(String::with_capacity(64), |mut hex, byte| {
                let _ = write!(hex, "{byte:02x}");
                hex
            })
    }
}

#[cfg(test)]
mod tests {
    use super::Record;

    /// Expected value produced by `hypomnema.record_id` on the same record.
    #[test]
    fn id_matches_python() {
        let record = Record {
            source: "Claude".into(),
            project: "x".into(),
            folder: "/tmp/x".into(),
            role: "user".into(),
            text: "héllo \"q\"\nline\t\u{2028} \u{1} end".into(),
            day: "2026-01-02".into(),
            session: String::new(),
        };
        assert_eq!(
            record.id(),
            "e837e8a7f25ff90a81c9259fa7fad0657e1c94fb5fe2d7b6dcaa8e3850544eba"
        );
    }
}
