//! Reading the server's answers, and the sentences for what it refuses.

use serde::de::DeserializeOwned;
use serde_json::Value;
use table_core::{ResolvedField, ResolvedType, from_json};

pub(crate) fn succeeded(status: u16) -> bool {
    (200..300).contains(&status)
}

/// Takes `name` out of an answer, or `None` when it is absent or of another type. A `null` is
/// absent unless `T` has a place for it.
pub(crate) fn take<T: DeserializeOwned>(body: &mut Value, name: &str) -> Option<T> {
    from_json(body.get_mut(name)?.take()).ok()
}

/// The code the server gives for a refusal, or an empty text.
pub(crate) fn error_code(body: &Value) -> String {
    body.get("error")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// The field an answer names as the cause of a refusal.
pub(crate) fn blamed<'a>(body: &Value, resolved: &'a ResolvedType) -> Option<&'a ResolvedField> {
    let column = body.get("column")?.as_str()?.parse().ok()?;
    resolved.field(column).map(|(field, _)| field)
}

/// The sentence for a request the server refused or never answered.
pub(crate) fn refusal(status: u16, error: &str, body: &Value, resolved: &ResolvedType) -> String {
    let text = match (status, error) {
        (0, _) => "The server could not be reached. Try again.",
        (401, _) => "You were signed out. Sign in and try again.",
        (403, _) => "You don’t have permission to do that.",
        (404, _) => "That could not be found. Reload the page and try again.",
        (_, "type_broken") => {
            "This list’s content type can’t be read, so the list can’t be used until an \
             administrator repairs the type."
        }
        (_, "structure_pending") => {
            "This list’s structure is being updated. Try again in a moment."
        }
        (_, "invalid_view") => match blamed(body, resolved) {
            Some(field) => {
                return format!(
                    "The view’s setting for {} can’t be used. Change or remove it and try again.",
                    field.column.name
                );
            }
            None => "This view’s filters or sort can’t be used. Change them and try again.",
        },
        _ => "The server could not do that. Try again.",
    };
    text.to_owned()
}
