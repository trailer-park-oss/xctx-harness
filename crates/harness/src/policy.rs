//! Containment, not approval: `bash` runs under macOS `sandbox-exec` and `edit_file` is confined,
//! both to the working directory, temp dirs and the harness data dir. Reads and network stay open.

use anyhow::{Result, bail};
use hypo_core::store;
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
};

const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";
const PROFILE: &str = "(version 1)(allow default)(deny file-write*)\
    (allow file-write* (subpath (param \"CWD\")) (subpath (param \"DATA\")) \
    (subpath \"/private/tmp\") (subpath \"/private/var/folders\") \
    (literal \"/dev/null\") (literal \"/dev/tty\") (regex #\"^/dev/(fd|ttys[0-9]+)\"))";

static ON: AtomicBool = AtomicBool::new(false);

fn available() -> bool {
    cfg!(target_os = "macos") && Path::new(SANDBOX_EXEC).exists()
}

/// Sets the mode from `--sandbox`/`HARNESS_SANDBOX` (`on`|`off`); default on when available.
/// Returns a notice to show when the sandbox is not active.
pub fn init(setting: Option<&str>) -> Result<Option<String>> {
    let want = match setting {
        None | Some("") => available(),
        Some("on") => true,
        Some("off") => false,
        Some(other) => bail!("--sandbox expects `on` or `off`, got `{other}`"),
    };
    if want && !available() {
        bail!("--sandbox on needs {SANDBOX_EXEC} (macOS only); use --sandbox off");
    }
    ON.store(want, Ordering::Relaxed);
    Ok((!want).then(|| {
        "sandbox off: bash and edit_file can write anywhere (macOS enables it by default)".into()
    }))
}

fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

/// Resolves symlinks in the longest existing prefix and `..` in the rest.
fn canonical(path: &Path) -> PathBuf {
    if let Ok(real) = path.canonicalize() {
        return real;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => canonical(parent).join(name),
        (Some(parent), None) => canonical(parent)
            .parent()
            .map_or_else(|| PathBuf::from("/"), Path::to_path_buf),
        _ => path.to_path_buf(),
    }
}

fn roots(cwd: &Path) -> Vec<PathBuf> {
    [
        cwd,
        Path::new("/private/tmp"),
        Path::new("/private/var/folders"),
        &store::data_dir(),
    ]
    .into_iter()
    .map(canonical)
    .collect()
}

/// Checks `path` (resolved through symlinks, relative to `cwd`) is inside an allowed root.
pub fn check_path(cwd: &Path, path: &Path) -> Result<PathBuf> {
    let full = canonical(&cwd.join(path));
    if !on() || roots(cwd).iter().any(|root| full.starts_with(root)) {
        return Ok(full);
    }
    bail!(
        "denied by sandbox: {} is outside the working directory and temp dirs; \
         write inside {} (or restart with --sandbox off)",
        full.display(),
        cwd.display()
    )
}

/// `sh -c command` in `cwd`, wrapped in the sandbox when it is on.
pub fn shell(command: &str, cwd: &Path) -> Command {
    let cwd = canonical(cwd);
    let mut cmd;
    if on() {
        cmd = Command::new(SANDBOX_EXEC);
        cmd.arg("-D")
            .arg(format!("CWD={}", cwd.display()))
            .arg("-D")
            .arg(format!("DATA={}", canonical(&store::data_dir()).display()))
            .args(["-p", PROFILE, "sh"]);
    } else {
        cmd = Command::new("sh");
    }
    cmd.arg("-c").arg(command).current_dir(cwd);
    cmd
}

/// Adds a hint to a failed command's output when the sandbox probably caused it.
pub fn explain(text: String) -> String {
    if on() && text.contains("Operation not permitted") {
        format!("{text}\n[sandbox: writes are limited to the working directory and temp dirs]")
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            canonical(&std::env::temp_dir()).join(format!("harness-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn path_check_allows_inside_and_rejects_outside() {
        if !available() {
            return;
        }
        ON.store(true, Ordering::Relaxed);
        let dir = scratch("pol");
        assert!(check_path(&dir, Path::new("sub/a.txt")).is_ok());
        let home = PathBuf::from(std::env::var("HOME").unwrap());
        let err = check_path(&home, Path::new("/etc/hosts"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("denied by sandbox"), "{err}");
        assert!(check_path(&home, Path::new("../x")).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sandboxed_bash_cannot_write_outside_cwd() {
        if !available() {
            return;
        }
        ON.store(true, Ordering::Relaxed);
        let dir = scratch("sb");
        let home = std::env::var("HOME").unwrap();
        let target = format!("{home}/.harness-sandbox-test-{}", std::process::id());
        let out = shell(&format!("echo hi > ok.txt && echo no > '{target}'"), &dir)
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(dir.join("ok.txt").exists());
        assert!(!Path::new(&target).exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
