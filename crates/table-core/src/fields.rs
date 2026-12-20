//! Column definitions, content types as resolved for one list, and the people and times on them.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::convert::ConvertRule;
use crate::json::tagged_enum;

const SCHEMA_VERSION: u32 = 1;

/// A person credited on a revision.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Author {
    /// Stable identifier; used for the commit email `<id>@sharecraft.invalid`.
    pub id: String,
    /// Display name.
    pub name: String,
}

/// When something happened and who did it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Stamp {
    /// The moment, as an RFC 3339 timestamp.
    pub at: String,
    /// The person.
    pub by: Author,
}

/// Whether a definition belongs to the organisation or to one site.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    /// Available across the organisation.
    Org,
    /// Belongs to the named site.
    Site(Uuid),
}

/// A decimal kept as text so JSON storage cannot round it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Decimal(String);

impl Decimal {
    /// The validated decimal text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for Decimal {
    type Err = ParseDecimalError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let unsigned = value.strip_prefix(['-', '+']).unwrap_or(value);
        let mut parts = unsigned.split('.');
        let whole = parts.next().unwrap_or_default();
        let fraction = parts.next();
        let valid = !whole.is_empty()
            && whole.bytes().all(|byte| byte.is_ascii_digit())
            && fraction.is_none_or(|digits| {
                !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
            })
            && parts.next().is_none();
        valid
            .then(|| Decimal(value.to_owned()))
            .ok_or(ParseDecimalError)
    }
}

impl TryFrom<String> for Decimal {
    type Error = ParseDecimalError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<Decimal> for String {
    fn from(value: Decimal) -> Self {
        value.0
    }
}

impl fmt::Display for Decimal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Text that is not a plain decimal number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("a decimal must contain digits with an optional sign and fractional part")]
pub struct ParseDecimalError;

/// One choice offered by a choice column.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    /// The stored and displayed value.
    pub value: String,
    /// An optional display colour.
    pub colour: Option<String>,
}

tagged_enum! {
    "kind", ColumnKindFields;
    /// A column's value kind and its settings.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum ColumnKind {
        /// Text, on one line or several.
        Text {
            /// Whether the editor accepts several lines.
            multiline: bool,
            /// The largest accepted character count.
            max_length: u32,
        },
        /// An arbitrary decimal number.
        Number {
            /// Fixed decimal places, or unrestricted when absent.
            decimals: Option<u8>,
            /// The inclusive minimum.
            min: Option<Decimal>,
            /// The inclusive maximum.
            max: Option<Decimal>,
        },
        /// A monetary decimal.
        Currency {
            /// The currency code.
            code: String,
            /// Fixed decimal places, from zero through four.
            decimals: u8,
        },
        /// A calendar date, optionally including a time.
        Date {
            /// Whether the value includes a time.
            time: bool,
        },
        /// A boolean value.
        YesNo {
            /// The default value.
            default: bool,
        },
        /// One or several values selected from a fixed set.
        Choice {
            /// Choices in display order.
            choices: Vec<Choice>,
            /// Whether several choices may be selected.
            multiple: bool,
        },
        /// One or several people or groups.
        Person {
            /// Whether several principals may be selected.
            multiple: bool,
            /// Whether groups may be selected too.
            groups: bool,
        },
        /// An item in another list.
        Lookup {
            /// The target list.
            list: Uuid,
            /// The target column shown to readers.
            shown: Uuid,
        },
    }
}

/// A reusable column definition stored under `columns/`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ColumnRecord {
    /// Format version; currently 1.
    pub schema: u32,
    /// The column's lasting identifier.
    pub id: Uuid,
    /// Where the definition belongs.
    pub level: Level,
    /// Display name.
    pub name: String,
    /// Explanatory text.
    pub description: String,
    /// Gallery group used to find the column.
    pub group: String,
    /// Value kind and settings.
    pub kind: ColumnKind,
    /// When and by whom it was created.
    pub created: Stamp,
    /// Its latest change, if any.
    pub changed: Option<Stamp>,
    /// The column that took this one's place when its kind changed; the column is then hidden
    /// from pickers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced_by: Option<Uuid>,
}

/// A record in a content type that one column replaces another, and how the values follow.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Replacement {
    /// The column that was replaced.
    pub old: Uuid,
    /// The column that replaces it.
    pub new: Uuid,
    /// How an old value becomes a new one.
    pub rule: ConvertRule,
    /// The type version that made the replacement.
    pub version: u32,
}

/// Whether `name` is a usable display name: 1 to 120 characters, no surrounding spaces, no
/// trailing dot, and no control character or path separator.
#[must_use]
pub fn valid_name(name: &str) -> bool {
    let trimmed = name.trim();
    (1..=120).contains(&trimmed.chars().count())
        && trimmed == name
        && !trimmed.ends_with('.')
        && !trimmed
            .chars()
            .any(|character| character.is_control() || "\"*:<>?/\\|".contains(character))
}

impl ColumnRecord {
    /// Checks whether this record can be stored in the schema ref.
    ///
    /// # Errors
    /// Returns a short description when the schema version, name, or kind settings are invalid.
    pub fn validate(&self) -> Result<(), String> {
        self.problem().map_or(Ok(()), Err)
    }

    fn problem(&self) -> Option<String> {
        if self.schema != SCHEMA_VERSION {
            return Some(format!("unknown schema {}", self.schema));
        }
        if !valid_name(&self.name) {
            return Some(format!("invalid column name {:?}", self.name));
        }
        match &self.kind {
            ColumnKind::Text {
                multiline,
                max_length,
            } if *max_length == 0 || *max_length > if *multiline { 65_536 } else { 4_000 } => {
                Some(format!("invalid text maximum {max_length}"))
            }
            ColumnKind::Currency { code, decimals }
                if code.len() != 3
                    || !code.bytes().all(|byte| byte.is_ascii_uppercase())
                    || *decimals > 4 =>
            {
                Some(format!(
                    "invalid currency settings {code:?}, {decimals} decimals"
                ))
            }
            ColumnKind::Choice { choices, .. } if choices.len() > 200 => {
                Some("more than 200 choices".into())
            }
            _ => None,
        }
    }
}

/// How a column is used by a content type.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FieldUse {
    /// The column definition.
    pub column: Uuid,
    /// Whether an item must contain a value.
    pub required: bool,
    /// Whether the field is hidden from ordinary forms.
    pub hidden: bool,
    /// The value of an item or entry that is saved without one. A field that was emptied on purpose
    /// is sent as null and stays empty.
    pub default: Option<Value>,
    /// Whether ordinary editors may change it.
    pub read_only: bool,
    /// Whether lists index it.
    pub indexed: bool,
    /// Whether its value must be unique within a list.
    pub unique: bool,
}

/// A content type with every inherited change applied.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResolvedType {
    /// The requested type's identifier.
    pub id: Uuid,
    /// The requested type's structure version.
    pub version: u32,
    /// The requested type followed by each ancestor, with their current versions.
    pub chain: Vec<(Uuid, u32)>,
    /// The replacements recorded by the whole chain, the base type's first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replaced: Vec<Replacement>,
    /// The item itself, containing its fields and nested groups.
    pub root: ResolvedGroup,
}

/// One item or named group in a resolved content-type tree.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResolvedGroup {
    /// The type or group's lasting identifier.
    pub id: Uuid,
    /// Display name.
    pub name: String,
    /// Whether an item may hold several entries of this group.
    pub repeating: bool,
    /// Fields directly in this group.
    pub fields: Vec<ResolvedField>,
    /// Groups directly in this group.
    pub groups: Vec<ResolvedGroup>,
}

/// A column definition and the settings for this use of it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResolvedField {
    /// The reusable column definition.
    pub column: ColumnRecord,
    /// Settings belonging to this use in the content type.
    pub uses: FieldUse,
}

impl ResolvedType {
    /// Finds a resolved field and the group that directly contains it.
    #[must_use]
    pub fn field(&self, column: Uuid) -> Option<(&ResolvedField, &ResolvedGroup)> {
        field_in(&self.root, column)
    }

    /// Finds the item root or a nested group by identifier.
    #[must_use]
    pub fn group(&self, id: Uuid) -> Option<&ResolvedGroup> {
        group_in(&self.root, id)
    }
}

/// Finds a field in `group` or in a group nested under it, with the group that directly holds it.
#[must_use]
pub fn field_in(group: &ResolvedGroup, column: Uuid) -> Option<(&ResolvedField, &ResolvedGroup)> {
    if let Some(field) = group.fields.iter().find(|field| field.column.id == column) {
        return Some((field, group));
    }
    group
        .groups
        .iter()
        .find_map(|child| field_in(child, column))
}

/// Finds `group` or a group nested under it by identifier.
#[must_use]
pub fn group_in(group: &ResolvedGroup, id: Uuid) -> Option<&ResolvedGroup> {
    if group.id == id {
        return Some(group);
    }
    group.groups.iter().find_map(|child| group_in(child, id))
}
