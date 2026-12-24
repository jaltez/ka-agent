//! Image inputs for a turn (`Submit.images`). An `@path` reference to an
//! image file is never expanded as text: the file rides along as an image
//! input when the model takes images, and when the model does not, the
//! turn's text says the file is saved and named. Both are resolved when
//! the turn is submitted, from the turn's own text — the reference is all
//! that the store, the queue and a retry carry — and read only inside the
//! sender's file scope.

use std::io::Read as _;
use std::path::Path;

use ka_agent_core::fs::{FileScope, Opened};

use crate::proto::ImagePayload;

/// The largest image one turn attaches: the attachment inbox's download
/// cap. The read is bounded at the source, so a larger file costs no more
/// than the cap.
pub const MAX_BYTES: usize = 20 * 1024 * 1024;

/// The most images one turn attaches, and the most bytes they may add up
/// to: one message names as many references as its characters allow, and
/// each is read and base64-encoded on the daemon's submit path.
pub const MAX_IMAGES: usize = 8;
pub const MAX_TOTAL_BYTES: usize = 32 * 1024 * 1024;

/// The image a file's name promises, among the formats every provider
/// takes. Any other file is not an image input, whatever its bytes.
pub fn media_type(path: &Path) -> Option<&'static str> {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("jpg" | "jpeg") => Some("image/jpeg"),
        Some("png") => Some("image/png"),
        Some("gif") => Some("image/gif"),
        Some("webp") => Some("image/webp"),
        _ => None,
    }
}

/// What a turn does with the image files its text names.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ImageInputs {
    /// One image input per distinct reference, in the order of the text.
    pub payloads: Vec<ImagePayload>,
    /// What the wire text says after the turn's own text about every image
    /// that did not ride along (nothing when they all did).
    pub notes: String,
}

/// The `@<path>` references of `text` that name image files, opened inside
/// `scope`. Under a model that takes images each becomes an image input;
/// under any other model nothing is read, and the note names every file as
/// saved and not attached. A reference that is refused, missing or of
/// another kind is left exactly as written — the channel's expansion has
/// already rendered its marker.
pub fn inputs(scope: &FileScope, text: &str, takes_images: bool) -> ImageInputs {
    let mut out = ImageInputs::default();
    // One file once, however many spellings name it (`./a.jpg`, `a.jpg`,
    // a link to it): the opened file's own path.
    let mut seen: Vec<std::path::PathBuf> = Vec::new();
    let mut attached = 0usize;
    for word in text.split_whitespace() {
        let Some(path) = reference_path(word) else {
            continue;
        };
        let Ok(Opened::File { file, real }) = scope.open_reference(path) else {
            continue;
        };
        let Some(kind) = media_type(&real) else {
            continue;
        };
        if seen.contains(&real) {
            continue;
        }
        seen.push(real.clone());
        if !takes_images {
            out.notes.push_str(&format!(
                "\n[ref {word}: image file, saved — not attached: this model takes no images]"
            ));
            continue;
        }
        let mut bytes = Vec::new();
        if file
            .take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .is_err()
        {
            out.notes.push_str(&format!("\n[ref {word}: unreadable]"));
        } else if bytes.len() > MAX_BYTES {
            out.notes.push_str(&format!(
                "\n[ref {word}: image file, saved — not attached: over the {} MB an image may have]",
                MAX_BYTES / (1024 * 1024)
            ));
        } else if out.payloads.len() >= MAX_IMAGES {
            out.notes.push_str(&format!(
                "\n[ref {word}: image file, saved — not attached: over the {MAX_IMAGES} images a message may attach]"
            ));
        } else if attached + bytes.len() > MAX_TOTAL_BYTES {
            out.notes.push_str(&format!(
                "\n[ref {word}: image file, saved — not attached: over the {} MB of images a message may attach]",
                MAX_TOTAL_BYTES / (1024 * 1024)
            ));
        } else {
            attached += bytes.len();
            out.payloads.push(ImagePayload::new(kind, &bytes));
        }
    }
    out
}

/// The path an `@<path>` word spells: a leading `@`, and none of the other
/// reference forms (`@turn:`, `@session:`, `@http(s)://`, `@kb:`).
fn reference_path(word: &str) -> Option<&str> {
    let rest = word.strip_prefix('@')?;
    let other_form = [
        "turn:", "t:", "session:", "s:", "http://", "https://", "kb:",
    ];
    (!other_form.iter().any(|form| rest.starts_with(form))).then_some(rest)
}

impl ImagePayload {
    /// The image input for `bytes` of `media_type`.
    pub fn new(media_type: impl Into<String>, bytes: &[u8]) -> Self {
        Self {
            data_base64: ka_engine::hands::generate_image::base64_encode(bytes),
            media_type: media_type.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::path::PathBuf;

    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ka-images-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("attachments")).unwrap();
        std::fs::write(dir.join("attachments/photo-1.jpg"), b"foobar").unwrap();
        std::fs::write(dir.join("attachments/notes.txt"), b"not an image").unwrap();
        dir
    }

    fn jpeg(data: &str) -> ImagePayload {
        ImagePayload {
            data_base64: data.into(),
            media_type: "image/jpeg".into(),
        }
    }

    #[test]
    fn the_image_type_is_the_names_promise() {
        assert_eq!(media_type(Path::new("a.jpg")), Some("image/jpeg"));
        assert_eq!(media_type(Path::new("a.JPEG")), Some("image/jpeg"));
        assert_eq!(media_type(Path::new("a.png")), Some("image/png"));
        assert_eq!(media_type(Path::new("a.gif")), Some("image/gif"));
        assert_eq!(media_type(Path::new("a.webp")), Some("image/webp"));
        assert_eq!(media_type(Path::new("a.txt")), None);
        assert_eq!(media_type(Path::new("a.svg")), None);
        assert_eq!(media_type(Path::new("a")), None);
    }

    #[test]
    fn a_payload_is_base64_bytes_with_their_type() {
        // RFC 4648 vectors
        assert_eq!(ImagePayload::new("image/png", b"").data_base64, "");
        assert_eq!(
            ImagePayload::new("image/png", b"foob").data_base64,
            "Zm9vYg=="
        );
        assert_eq!(
            ImagePayload::new("image/png", b"foobar"),
            ImagePayload {
                data_base64: "Zm9vYmFy".into(),
                media_type: "image/png".into()
            }
        );
    }

    #[test]
    fn under_a_vision_model_the_image_rides_along_and_nothing_is_said() {
        let dir = scratch("vision");
        let scope = FileScope::workspace_only(&dir);
        let out = inputs(
            &scope,
            "what is this?\n@attachments/photo-1.jpg and @attachments/notes.txt",
            true,
        );
        assert_eq!(out.notes, "");
        assert_eq!(out.payloads, vec![jpeg("Zm9vYmFy")]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_file_is_attached_once_and_a_message_attaches_at_most_so_many() {
        let dir = scratch("caps");
        for i in 0..12 {
            std::fs::write(dir.join(format!("attachments/p{i}.png")), b"png").unwrap();
        }
        let scope = FileScope::workspace_only(&dir);
        // one file by twelve spellings: one payload
        let spellings: Vec<String> = (0..12)
            .map(|i| format!("@{}{}", ".".repeat(1 + i % 2), "/attachments/photo-1.jpg"))
            .collect();
        let out = inputs(&scope, &spellings.join(" "), true);
        assert_eq!(out.payloads.len(), 1, "{:?}", out.notes);
        assert!(out.notes.is_empty());
        // twelve files: eight attached, four named as not attached
        let many: Vec<String> = (0..12).map(|i| format!("@attachments/p{i}.png")).collect();
        let out = inputs(&scope, &many.join(" "), true);
        assert_eq!(out.payloads.len(), MAX_IMAGES);
        assert_eq!(
            out.notes.matches("not attached").count(),
            4,
            "{}",
            out.notes
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn under_a_text_only_model_the_turn_names_the_saved_file_and_reads_nothing() {
        let dir = scratch("text-only");
        // a directory named as an image is no file to read either
        std::fs::create_dir_all(dir.join("attachments/dir.png")).unwrap();
        let scope = FileScope::workspace_only(&dir);
        let out = inputs(
            &scope,
            "what is this?\n@attachments/photo-1.jpg @attachments/dir.png @attachments/notes.txt",
            false,
        );
        assert!(out.payloads.is_empty());
        assert_eq!(
            out.notes,
            "\n[ref @attachments/photo-1.jpg: image file, saved — not attached: this model takes no images]"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_readable_image_references_count() {
        let dir = scratch("edges");
        let mut role = FileScope {
            roots: Some(vec![dir.join("elsewhere")]),
            ..FileScope::workspace_only(&dir)
        };
        std::fs::create_dir_all(dir.join("elsewhere")).unwrap();
        // outside the role's roots: untouched, said nothing
        let out = inputs(&role, "@attachments/photo-1.jpg", true);
        assert_eq!(out, ImageInputs::default(), "{out:?}");
        // the other reference forms are never paths, missing files nothing
        role.roots = Some(vec![dir.clone()]);
        let out = inputs(
            &role,
            "@turn:abc @t:abc @session:abc @s:abc @https://x/y.png @kb:y.png @missing.png @",
            true,
        );
        assert_eq!(out, ImageInputs::default(), "{out:?}");
        // the same image named twice rides along once
        let out = inputs(
            &role,
            "@attachments/photo-1.jpg @attachments/photo-1.jpg",
            true,
        );
        assert_eq!(out.payloads, vec![jpeg("Zm9vYmFy")]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_image_over_the_cap_is_named_not_read_whole() {
        let dir = scratch("cap");
        let big = dir.join("attachments/big.png");
        // sparse: the size is the point, not the bytes
        std::fs::File::create(&big)
            .unwrap()
            .set_len(MAX_BYTES as u64 + 1)
            .unwrap();
        let scope = FileScope::workspace_only(&dir);
        let out = inputs(&scope, "@attachments/big.png", true);
        assert!(out.payloads.is_empty());
        assert_eq!(
            out.notes,
            "\n[ref @attachments/big.png: image file, saved — not attached: over the 20 MB an image may have]"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
