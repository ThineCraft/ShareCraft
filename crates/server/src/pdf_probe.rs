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
    let protected = file_is_protected(&bytes);
    if let Ok(mut map) = remembered().lock() {
        if map.len() >= REMEMBERED {
            map.clear();
        }
        map.insert(key, protected);
    }
    Ok(protected)
}

/// Whether the PDF file `bytes` is password-protected: the whole file is searched, since a
/// cross-reference stream's dictionary (which names the encryption) can sit anywhere before a
/// long stream (review I6). A false positive only keeps the file in the one-editor session.
pub(crate) fn file_is_protected(bytes: &[u8]) -> bool {
    names_encrypt(bytes)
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

    /// What the probe once searched: the first 4 KiB and the last 64 KiB.
    const HEAD_BYTES: usize = 4 * 1024;
    const TAIL_BYTES: usize = 64 * 1024;

    #[test]
    fn pdf_probe_finds_encrypt_in_trailer_and_xref_stream() {
        assert!(file_is_protected(CLASSIC));
        assert!(file_is_protected(XREF_STREAM));
    }

    #[test]
    fn pdf_probe_ignores_plain_pdf() {
        assert!(!file_is_protected(PLAIN));
    }

    /// A cross-reference stream's dictionary can sit far from the end of a large file, behind
    /// the stream data (review I6).
    #[test]
    fn pdf_probe_finds_encrypt_far_from_the_end() {
        let keep = XREF_STREAM.len().saturating_sub(30);
        let mut file: Vec<u8> = XREF_STREAM.iter().take(keep).copied().collect();
        file.extend(std::iter::repeat_n(b' ', TAIL_BYTES * 2));
        file.extend_from_slice(b"\nstartxref\n9\n%%EOF\n");
        file.splice(0..0, std::iter::repeat_n(b' ', HEAD_BYTES * 2));
        assert!(file_is_protected(&file));
        assert!(!file_is_protected(PLAIN));
    }

    #[test]
    fn pdf_probe_finds_encrypt_in_a_linearized_head() {
        let mut file = b"%PDF-1.7\n<< /Linearized 1 >>\ntrailer\n<< /Encrypt 4 0 R >>\n".to_vec();
        file.extend(std::iter::repeat_n(b' ', TAIL_BYTES * 2));
        assert!(file_is_protected(&file));
    }
}
