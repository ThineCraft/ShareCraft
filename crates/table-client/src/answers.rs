//! Reading the server's answers, and the sentences for what it refuses.

use serde::de::DeserializeOwned;
use serde_json::Value;
use table_core::{ResolvedField, ResolvedType, from_json};
use uuid::Uuid;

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

/// The column, or group, an answer names as the cause of a refusal. The server writes the nil
/// identifier when it doesn't know which it was.
pub(crate) fn blamed_column(body: &Value) -> Option<Uuid> {
    let column: Uuid = body.get("column")?.as_str()?.parse().ok()?;
    (!column.is_nil()).then_some(column)
}

/// The field an answer names as the cause of a refusal.
pub(crate) fn blamed<'a>(body: &Value, resolved: &'a ResolvedType) -> Option<&'a ResolvedField> {
    resolved.field(blamed_column(body)?).map(|(field, _)| field)
}

/// Why the server refused a value. It names the field, unless that is `own`, beside which the
/// reason is shown.
pub(crate) fn invalid_value(body: &Value, own: Option<Uuid>, resolved: &ResolvedType) -> String {
    let reason = body
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("Check this item’s values.");
    match blamed(body, resolved).filter(|field| Some(field.column.id) != own) {
        Some(field) => format!("{}: {reason}", field.column.name),
        None => reason.to_owned(),
    }
}

/// The sentence for a request the server refused or never answered.
pub(crate) fn refusal(status: u16, error: &str, body: &Value, resolved: &ResolvedType) -> String {
    let text = match (status, error) {
        (0, _) => "The server could not be reached. Try again.",
        (401, _) => "You were signed out. Sign in and try again.",
        (_, "archived") => {
            "This site is archived, so nothing in it can be changed. An administrator can \
             reactivate it."
        }
        (_, "https_required") => {
            "This address must be opened with https://. Ask your administrator to check the proxy \
             settings."
        }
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
        (_, "quota_exceeded") => {
            "This site has no room left under its storage quota. Delete or purge what is not \
             needed, or ask an administrator for more."
        }
        (_, "unavailable" | "busy") => {
            "The server is busy or its database is unavailable. Try again in a moment."
        }
        (_, "bad_request" | "not_json") => {
            "The server could not read that request. Reload the page and try again."
        }
        (_, "invalid_time_zone") => {
            "That is not a known time zone. Use one like UTC or Europe/London."
        }
        (_, "invalid_request") => "That change is not allowed.",
        (_, "too_large") => "That is too large.",
        _ => "The server could not do that. Try again.",
    };
    text.to_owned()
}
