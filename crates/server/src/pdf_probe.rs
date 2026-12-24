//! Whether a PDF is password-protected, told from its first and last bytes.
//!
//! Password-protected PDFs stay one person at a time for now (PdfCraft design, D527): in a live
//! room the server would keep readable copies of what people change. A protected PDF names an
//! `/Encrypt` dictionary in its trailer, or in its cross-reference stream's dictionary, which
//! sit at the end of the file (and, in a linearized file, also near its start).

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use collab_core::ids::DocId;
use revisions::Content;

use crate::AppState;
use crate::api::ApiError;
use crate::api::content::{Current, current_content};

/// How many answers are remembered, by document and revision, before the memory starts over.
const REMEMBERED: usize = 4096;

/// Answers already found, by document and revision: a revision's bytes never change.
fn remembered() -> &'static Mutex<HashMap<(DocId, String), bool>> {
    static ANSWERS: OnceLock<Mutex<HashMap<(DocId, String), bool>>> = OnceLock::new();
    ANSWERS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Whether the current file of `doc` is a password-protected PDF. A document with no content
/// is not.
///
/// # Errors
/// `503 unavailable` when the bytes cannot be read.
pub(crate) async fn current_is_protected(state: &AppState, doc: DocId) -> Result<bool, ApiError> {
    let (revision, content) = match current_content(state, doc).await? {
        Current::Stored(stored) => (stored.revision.to_string(), stored.content),
        Current::External(ready) => (ready.revision.clone(), Content::Blob(ready.blob)),
        Current::None => return Ok(false),
    };
    let key = (doc, revision);
    if let Some(known) = remembered()
        .lock()
        .ok()
        .and_then(|map| map.get(&key).copied())
    {
        return Ok(known);
    }
    let bytes = state
        .blobs()
        .read_all(content)
        .await
        .map_err(|e| ApiError::unavailable(&e))?;
    let head = bytes.get(..bytes.len().min(HEAD_BYTES)).unwrap_or_default();
    let tail = bytes
        .get(bytes.len().saturating_sub(TAIL_BYTES)..)
        .unwrap_or_default();
    let protected = pdf_is_protected(head, tail);
    if let Ok(mut map) = remembered().lock() {
        if map.len() >= REMEMBERED {
            map.clear();
        }
        map.insert(key, protected);
    }
    Ok(protected)
}

/// How much of the start of a file is searched.
pub(crate) const HEAD_BYTES: usize = 4 * 1024;
/// How much of the end of a file is searched.
pub(crate) const TAIL_BYTES: usize = 64 * 1024;

/// Whether the name `/Encrypt` appears in `head` (the first [`HEAD_BYTES`]) or `tail` (the
/// last [`TAIL_BYTES`]). A false positive only keeps the file in the one-editor session, the
/// safe side.
pub(crate) fn pdf_is_protected(head: &[u8], tail: &[u8]) -> bool {
    names_encrypt(head) || names_encrypt(tail)
}

/// Whether `bytes` hold the PDF name `/Encrypt` itself, not a longer name such as
/// `/EncryptMetadata`: the next byte must end the name (white space, a delimiter, or the end).
fn names_encrypt(bytes: &[u8]) -> bool {
    const NAME: &[u8] = b"/Encrypt";
    bytes.windows(NAME.len()).enumerate().any(|(at, window)| {
        window == NAME
            && bytes
                .get(at + NAME.len())
                .is_none_or(|next| next.is_ascii_whitespace() || b"/<>[]()%{}".contains(next))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLASSIC: &[u8] = b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog >>\nendobj\nxref\n0 1\n\
        0000000000 65535 f \ntrailer\n<< /Size 5 /Root 1 0 R /Encrypt 4 0 R /ID [<00><00>] >>\n\
        startxref\n9\n%%EOF\n";
    const XREF_STREAM: &[u8] = b"%PDF-1.7\n9 0 obj\n<< /Type /XRef /Size 10 /W [1 2 1] \
        /Root 1 0 R /Encrypt<</Filter/Standard/V 5>> /Length 0 >>\nstream\n\nendstream\nendobj\n\
        startxref\n9\n%%EOF\n";
    const PLAIN: &[u8] = b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog /EncryptMetadata false >>\n\
        endobj\ntrailer\n<< /Size 2 /Root 1 0 R >>\nstartxref\n9\n%%EOF\n";

    fn ends(file: &[u8]) -> (&[u8], &[u8]) {
        let head = &file[..file.len().min(HEAD_BYTES)];
        let tail = &file[file.len().saturating_sub(TAIL_BYTES)..];
        (head, tail)
    }

    #[test]
    fn pdf_probe_finds_encrypt_in_trailer_and_xref_stream() {
        let (head, tail) = ends(CLASSIC);
        assert!(pdf_is_protected(head, tail));
        let (head, tail) = ends(XREF_STREAM);
        assert!(pdf_is_protected(head, tail));
    }

    #[test]
    fn pdf_probe_ignores_plain_pdf() {
        let (head, tail) = ends(PLAIN);
        assert!(!pdf_is_protected(head, tail));
    }

    #[test]
    fn pdf_probe_finds_encrypt_in_a_linearized_head() {
        let mut file = b"%PDF-1.7\n<< /Linearized 1 >>\ntrailer\n<< /Encrypt 4 0 R >>\n".to_vec();
        file.extend(std::iter::repeat_n(b' ', TAIL_BYTES * 2));
        let (head, tail) = ends(&file);
        assert!(pdf_is_protected(head, tail));
    }
}
