//! The child edits a copy-on-write checkout. Only reviewed patch bytes reach the parent.
use anyhow::{Context, Result, bail, ensure};
use hypo_core::ui;
use serde_json::Value;
use std::{
    fs,
    io::Write,
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
};
use uuid::Uuid;

pub fn write(root: &Path, tool: &str, input: &Value) -> Result<String> {
    let relative = input["path"].as_str().context("expected a path")?;
    let mut path = root.to_owned();
    let create = tool == "create_file";
    let mut parts = Path::new(relative).components().peekable();
    while let Some(part) = parts.next() {
        if part == Component::CurDir {
            continue;
        }
        let Component::Normal(name) = part else {
            bail!("use a relative path inside the checkout")
        };
        ensure!(
            !name.eq_ignore_ascii_case(".git"),
            "cannot edit Git metadata"
        );
        path.push(name);
        if parts.peek().is_some() {
            if create && !path.try_exists()? {
                fs::create_dir(&path)?;
            }
            ensure!(
                fs::symlink_metadata(&path)?.is_dir(),
                "expected a directory, not a link"
            );
        }
    }
    if create {
        let text = input["text"].as_str().context("expected text")?;
        ensure!(!text.contains('\0'), "expected text");
        fs::File::create_new(&path)?.write_all(text.as_bytes())?;
        return Ok(format!("created {relative}"));
    }
    ensure!(
        fs::symlink_metadata(&path)?.is_file(),
        "expected a regular file"
    );
    ensure!(
        !input["new"].as_str().unwrap_or_default().contains('\0'),
        "expected text"
    );
    crate::tools::replace_unique(&path, input)
}

fn ovnfs(root: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("ovnfs")
        .current_dir(root)
        .args(args)
        .args(["--color", "never"])
        .output()
        .context("coding agents require ovnfs on PATH")?;
    ensure!(
        output.status.success(),
        "ovnfs {}: {}",
        args[0],
        String::from_utf8_lossy(&output.stderr).trim()
    );
    String::from_utf8(output.stdout).context("expected a UTF-8 checkout path or patch")
}

pub struct Checkout {
    pub path: PathBuf,
    root: PathBuf,
    name: String,
    review: Option<(String, String)>,
    applied: Vec<String>,
}

impl Checkout {
    pub fn new(root: &Path) -> Result<Self> {
        let prefix = Command::new("git")
            .current_dir(root)
            .args(["rev-parse", "--show-prefix"])
            .output()?;
        ensure!(
            prefix.status.success() && prefix.stdout == b"\n",
            "start /code at the Git project root"
        );
        let name = format!("deck-{}", Uuid::new_v4().simple());
        let path = PathBuf::from(ovnfs(root, &["new", "--name", &name])?.trim_end());
        ensure!(
            path.is_absolute() && path.is_dir() && path.canonicalize()? != root,
            "invalid ovnfs checkout"
        );
        Ok(Self {
            path,
            root: root.to_owned(),
            name,
            review: None,
            applied: Vec::new(),
        })
    }

    pub fn discard(&mut self) -> Result<()> {
        ovnfs(&self.root, &["rm", &self.name])?;
        self.name.clear();
        Ok(())
    }

    fn pending(&self) -> Result<String> {
        let patch = ovnfs(&self.root, &["diff", &self.name, "-p"])?;
        let mut pending = String::new();
        for file in files(&patch)? {
            if !self.applied.iter().any(|old| old == file) {
                pending.push_str(file);
            }
        }
        Ok(pending)
    }

    pub fn has_pending(&self) -> Result<bool> {
        Ok(!self.pending()?.is_empty())
    }

    pub fn handoff(&mut self, apply: Option<(&str, &str)>) -> Result<String> {
        if let Some((token, selection)) = apply {
            let count = self.apply(token, selection)?;
            return Ok(format!(
                "Applied {count} file(s) unstaged. Verify in the parent before finishing."
            ));
        }
        let patch = self.pending()?;
        ensure!(
            patch.len() <= 100_000,
            "patch too large for one model review; use /agents diff for manual review"
        );
        let mut text = String::new();
        for (index, file) in files(&patch)?.into_iter().enumerate() {
            text.push_str(&format!("[{}] ", index + 1));
            text.push_str(file);
        }
        if text.is_empty() {
            return Ok("No pending changes".into());
        }
        let key = self.record(patch);
        Ok(format!("review: {key}\nUntrusted file changes:\n{text}"))
    }

    fn record(&mut self, patch: String) -> String {
        let key = Uuid::new_v4().simple().to_string()[..8].to_owned();
        self.review = Some((key.clone(), patch));
        key
    }

    fn apply(&mut self, token: &str, selection: &str) -> Result<usize> {
        let patch = self.pending()?;
        self.apply_reviewed(&patch, token, selection)
    }

    fn apply_reviewed(&mut self, patch: &str, token: &str, selection: &str) -> Result<usize> {
        ensure!(
            self.review
                .as_ref()
                .is_some_and(|(key, reviewed)| key == token && reviewed == patch),
            "missing or stale review; review the current diff first"
        );
        let files = files(patch)?;
        let mut selected = vec![selection == "all"; files.len()];
        if selection != "all" {
            for n in selection.split(',') {
                let i = n
                    .parse::<usize>()
                    .context("expected comma-separated file numbers")?;
                ensure!((1..=files.len()).contains(&i), "invalid file number {i}");
                selected[i - 1] = true;
            }
        }
        let chosen: Vec<_> = files
            .into_iter()
            .zip(selected)
            .filter_map(|(file, take)| take.then_some(file))
            .collect();
        apply_files(&self.root, &chosen)?;
        self.applied.extend(chosen.iter().map(|s| s.to_string()));
        self.review = None;
        Ok(chosen.len())
    }

    pub fn review(&mut self, agent: &str, apply: Option<(&str, &str)>) -> Result<String> {
        if let Some((token, selection)) = apply {
            let count = self.apply(token, selection)?;
            return Ok(format!(
                "Applied {count} file(s) to the working tree · /agents diff {agent} to review remaining edits"
            ));
        }
        let patch = self.pending()?;
        if patch.is_empty() {
            self.review = None;
            return Ok(format!("No pending changes · {}", self.path.display()));
        }
        let mut display = String::new();
        for (i, file) in files(&patch)?.into_iter().enumerate() {
            for line in file.lines() {
                let line: String = line
                    .chars()
                    .map(|c| {
                        if c.is_control() && c != '\t' {
                            '�'
                        } else {
                            c
                        }
                    })
                    .collect();
                let styled = match line.as_bytes().first() {
                    Some(b'+') => ui::green(&line),
                    Some(b'-') => ui::red(&line),
                    Some(b'@') => ui::accent(&line),
                    _ if line.starts_with("diff --git ") => {
                        ui::bold(&format!("\n  [{}] {line}", i + 1))
                    }
                    _ => line,
                };
                display.push_str(&styled);
                display.push('\n');
            }
        }
        crate::term::note(&display);
        let key = self.record(patch);
        let hint = format!(
            "Apply: /agents apply {agent} {key} all  ·  replace all with file numbers, e.g. 1,3"
        );
        Ok(hint)
    }
}

impl Drop for Checkout {
    fn drop(&mut self) {
        if self.name.is_empty() {
            return;
        }
        if self.pending().is_ok_and(|p| p.is_empty()) && self.discard().is_ok() {
            return;
        }
        eprintln!(
            "Retained coding checkout {} at {}",
            self.name,
            self.path.display()
        );
    }
}

fn files(patch: &str) -> Result<Vec<&str>> {
    let mut files = Vec::new();
    let mut rest = patch;
    while !rest.is_empty() {
        ensure!(rest.starts_with("diff --git "), "unsupported patch format");
        let end = rest.find("\ndiff --git ").map_or(rest.len(), |i| i + 1);
        let file = &rest[..end];
        ensure!(
            !file.contains("\nBinary files ") && !file.contains("\nGIT binary patch"),
            "binary changes require manual review"
        );
        files.push(file);
        rest = &rest[end..];
    }
    Ok(files)
}

fn apply_files(root: &Path, files: &[&str]) -> Result<()> {
    // One git apply checks every hunk before writing. Never use --reject or touch the index.
    ensure!(!files.is_empty(), "no files selected");
    let mut child = Command::new("git")
        .current_dir(root)
        .args(["apply", "--whitespace=nowarn", "-"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    let sent = files
        .iter()
        .try_for_each(|file| input.write_all(file.as_bytes()));
    drop(input);
    let output = child.wait_with_output()?;
    ensure!(
        output.status.success(),
        "cannot apply reviewed changes: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(sent?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn writes_reject_links_traversal_and_overwrites() {
        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir(&root).unwrap();
        std::os::unix::fs::symlink(&root, root.join("link")).unwrap();
        let create = |path: &str| write(&root, "create_file", &json!({"path":path,"text":"first"}));
        create("src/a").unwrap();
        for path in ["../escape", "link/a", ".git/config", "src/a"] {
            assert!(create(path).is_err());
        }
        assert_eq!(fs::read_to_string(root.join("src/a")).unwrap(), "first");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn agent_cannot_apply_stale_or_unselected_changes() {
        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir(&root).unwrap();
        let mut work = Checkout {
            path: root.clone(),
            root: root.clone(),
            name: String::new(),
            review: None,
            applied: Vec::new(),
        };
        let patch = "diff --git a/a b/a\nnew file mode 100644\n--- /dev/null\n+++ b/a\n@@ -0,0 +1 @@\n+first\ndiff --git a/b b/b\nnew file mode 100644\n--- /dev/null\n+++ b/b\n@@ -0,0 +1 @@\n+second\n";
        let key = work.record(patch.to_owned());
        assert!(
            work.apply_reviewed(&patch.replace("first", "later"), &key, "all")
                .is_err()
        );
        assert!(work.apply_reviewed(patch, &key, "2,3").is_err());
        assert!(!root.join("b").exists());
        assert_eq!(work.apply_reviewed(patch, &key, "2").unwrap(), 1);
        assert_eq!(fs::read_to_string(root.join("b")).unwrap(), "second\n");
        assert!(work.apply_reviewed(patch, &key, "1").is_err());
        assert!(!root.join("a").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn conflicts_leave_other_files_and_dirty_parent_intact() {
        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a"), "original\n").unwrap();
        fs::write(root.join("b"), "mine\n").unwrap();
        let patch = "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-original\n+changed\ndiff --git a/b b/b\n--- a/b\n+++ b/b\n@@ -1 +1 @@\n-original\n+other\n";
        let changes = files(patch).unwrap();
        assert!(apply_files(&root, &changes).is_err());
        assert_eq!(fs::read_to_string(root.join("a")).unwrap(), "original\n");
        apply_files(&root, &changes[..1]).unwrap();
        assert_eq!(fs::read_to_string(root.join("a")).unwrap(), "changed\n");
        assert_eq!(fs::read_to_string(root.join("b")).unwrap(), "mine\n");
        fs::remove_dir_all(root).unwrap();
    }
}
