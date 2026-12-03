use anyhow::{Result, bail};

/// Command that resumes `session` in the harness that created it.
pub fn command(source: &str, session: &str) -> Result<Vec<String>> {
    let (executable, flag) = match source {
        "Cursor" => ("agent", "--resume"),
        "Claude" => ("claude", "--resume"),
        "Codex" => ("codex", "resume"),
        "Copilot" => ("copilot", "--resume"),
        _ => bail!("{source} sessions cannot be resumed directly"),
    };
    Ok(vec![executable.into(), flag.into(), session.into()])
}
