//! Serde adapters that read a provider-defined JSON value into its compact text.
//!
//! Typed bindings cannot carry `serde_json::Value`, so a field whose payload is a
//! provider-defined JSON value stores that value as compact JSON text. A stored field is
//! written as that text, which is what every binding decodes, and read from either the
//! value itself or the text, so a response and its replay agree. The provider request
//! rebuilds the value from the text where the API expects the object.

use serde_json::Value;

/// The compact JSON text of `value`.
pub(crate) fn encode(value: &Value) -> String {
    value.to_string()
}

/// The compact text a JSON value is read as: a string is already text, any other value is
/// its compact JSON.
fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        value => encode(value),
    }
}

/// An `Option<String>` that holds one JSON value: `{"block": {"type": "text"}}` reads as
/// `Some("{\"type\":\"text\"}")` and `{"block": "{\"type\":\"text\"}"}` reads the same.
pub(crate) mod option {
    use serde::Deserialize;
    use serde::Deserializer;
    use serde_json::Value;

    use super::text;

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
    where
        D: Deserializer<'de>,
    {
        Ok(match Value::deserialize(deserializer)? {
            Value::Null => None,
            value => Some(text(&value)),
        })
    }
}
