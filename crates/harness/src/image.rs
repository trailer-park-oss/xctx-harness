//! Image attachments for prompts: pasted file paths (drag-and-drop) and macOS clipboard images.

#[cfg(target_os = "macos")]
use anyhow::bail;
use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
#[cfg(target_os = "macos")]
use std::process::Command;
use std::{fs, path::Path};

const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageAttachment {
    pub label: String,
    pub mime_type: String,
    /// Standard base64-encoded image bytes.
    pub data: String,
    pub bytes: usize,
}

impl ImageAttachment {
    /// Writes the image to a temp file (named by its content, so the same image is written once) so the
    /// transcript can link to it: xctx previews it on hover and opens it on click.
    pub fn saved_copy(&self) -> Option<std::path::PathBuf> {
        let ext = self
            .mime_type
            .rsplit('/')
            .next()
            .filter(|e| e.chars().all(|c| c.is_ascii_alphanumeric()))?;
        let hash = self.data.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
        });
        let dir = std::env::temp_dir().join("harness-images");
        let path = dir.join(format!("{hash:016x}.{ext}"));
        if !path.exists() {
            let bytes = STANDARD.decode(&self.data).ok()?;
            fs::create_dir_all(&dir).ok()?;
            fs::write(&path, bytes).ok()?;
        }
        Some(path)
    }

    pub fn badge(&self, index: usize) -> String {
        let kb = (self.bytes / 1024).max(1);
        format!("[Image #{index}: {} · {kb}KB]", self.label)
    }
}

pub fn mime_for_path(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

pub fn from_path(path: &Path) -> Result<ImageAttachment> {
    let mime_type = mime_for_path(path)
        .with_context(|| format!("unsupported image format: {}", path.display()))?;
    let raw = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    ensure!(!raw.is_empty(), "image file is empty: {}", path.display());
    ensure!(
        raw.len() <= MAX_IMAGE_BYTES,
        "image too large ({} bytes, max {MAX_IMAGE_BYTES})",
        raw.len()
    );
    let label = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("image")
        .to_owned();
    Ok(ImageAttachment {
        label,
        mime_type: mime_type.to_owned(),
        bytes: raw.len(),
        data: STANDARD.encode(&raw),
    })
}

/// If `text` consists solely of one or more existing image file paths (as produced by dragging
/// files into a terminal or copying files in Finder), load them all. Otherwise returns `None`
/// so normal text pastes are untouched.
pub fn parse_pasted_paths(text: &str) -> Option<Vec<ImageAttachment>> {
    let tokens = split_shell_paths(text.trim());
    if tokens.is_empty() {
        return None;
    }
    let mut images = Vec::with_capacity(tokens.len());
    for token in tokens {
        let path = hypo_core::expand_home(&token);
        if !path.is_file() || mime_for_path(&path).is_none() {
            return None;
        }
        images.push(from_path(&path).ok()?);
    }
    Some(images)
}

/// Read an image from the system clipboard (macOS: PNG, TIFF converted to PNG, or copied image file).
/// Returns `Ok(None)` when the clipboard does not hold an image.
pub fn from_clipboard() -> Result<Option<ImageAttachment>> {
    #[cfg(target_os = "macos")]
    {
        macos_clipboard_image()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(None)
    }
}

#[cfg(target_os = "macos")]
fn macos_clipboard_image() -> Result<Option<ImageAttachment>> {
    let tmp = std::env::temp_dir().join(format!(
        "harness-clip-{}-{}.png",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let script = r#"
ObjC.import("AppKit");
function run(argv) {
    const outPath = argv[0];
    const pb = $.NSPasteboard.generalPasteboard;
    const png = pb.dataForType($.NSPasteboardTypePNG);
    if (png && !png.isNil()) {
        png.writeToFileAtomically(outPath, true);
        return "png";
    }
    const tiff = pb.dataForType($.NSPasteboardTypeTIFF);
    if (tiff && !tiff.isNil()) {
        const rep = $.NSBitmapImageRep.imageRepWithData(tiff);
        if (rep && !rep.isNil()) {
            const converted = rep.representationUsingTypeProperties($.NSBitmapImageFileTypePNG, $());
            if (converted && !converted.isNil()) {
                converted.writeToFileAtomically(outPath, true);
                return "png";
            }
        }
    }
    const urlStr = pb.stringForType($.NSPasteboardTypeFileURL);
    if (urlStr && !urlStr.isNil()) {
        const url = $.NSURL.URLWithString(urlStr);
        if (url && !url.isNil()) {
            return "file:" + ObjC.unwrap(url.path);
        }
    }
    return "none";
}
"#;
    let output = Command::new("osascript")
        .args(["-l", "JavaScript", "-e", script, "--"])
        .arg(&tmp)
        .output()
        .context("running osascript to read clipboard")?;
    if !output.status.success() {
        let _ = fs::remove_file(&tmp);
        let err = String::from_utf8_lossy(&output.stderr);
        bail!("clipboard read failed: {}", err.trim());
    }
    let kind = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if kind == "png" {
        let mut att = from_path(&tmp)?;
        let _ = fs::remove_file(&tmp);
        att.label = "clipboard.png".to_owned();
        return Ok(Some(att));
    }
    let _ = fs::remove_file(&tmp);
    if let Some(file_path) = kind.strip_prefix("file:") {
        let path = Path::new(file_path);
        if path.is_file() && mime_for_path(path).is_some() {
            return Ok(Some(from_path(path)?));
        }
    }
    Ok(None)
}

/// Splits shell-quoted or backslash-escaped paths (`'/a/b c.png' /d/e\ f.jpg`).
fn split_shell_paths(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = input.chars().peekable();
    let mut quote: Option<char> = None;

    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => quote = None,
            Some('\'') => cur.push(c),
            Some('"') => {
                if c == '\\'
                    && let Some(&next) = chars.peek()
                {
                    cur.push(next);
                    chars.next();
                } else {
                    cur.push(c);
                }
            }
            None => match c {
                '\'' | '"' => quote = Some(c),
                '\\' => {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                }
                c if c.is_whitespace() => {
                    if !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                }
                _ => cur.push(c),
            },
            _ => cur.push(c),
        }
    }
    if quote.is_some() {
        return Vec::new();
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_attachment_is_saved_once_for_the_transcript_link() {
        let img = ImageAttachment {
            label: "shot".into(),
            mime_type: "image/png".into(),
            data: STANDARD.encode(b"not really a png"),
            bytes: 16,
        };
        let path = img.saved_copy().unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"not really a png");
        assert_eq!(img.saved_copy().unwrap(), path);
        let odd = ImageAttachment {
            mime_type: "image/x.y z".into(),
            ..img
        };
        assert!(
            odd.saved_copy().is_none(),
            "the extension comes from the mime type, so it must be plain"
        );
    }

    #[test]
    fn parses_quoted_and_escaped_image_paths() {
        let dir = std::env::temp_dir().join(format!("harness-img-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("screen shot.png");
        fs::write(&path, b"\x89PNG\r\n\x1a\nfake").unwrap();

        let quoted = format!("'{}'", path.display());
        let imgs = parse_pasted_paths(&quoted).expect("quoted path");
        assert_eq!(imgs.len(), 1);
        assert_eq!(imgs[0].mime_type, "image/png");
        assert_eq!(imgs[0].label, "screen shot.png");

        let escaped = path.display().to_string().replace(' ', "\\ ");
        let imgs = parse_pasted_paths(&escaped).expect("escaped path");
        assert_eq!(imgs.len(), 1);

        assert!(parse_pasted_paths("hello world").is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
