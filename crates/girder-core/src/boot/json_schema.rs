//! JSON Schema checks for host-visible configuration.
//!
//! Upstream asks ajv whether a value matches the schema a settings form published. Girder already
//! resolves the same document with [`crate::settings::config_schema`]. This module projects that
//! schema into JSON Schema and rejects a value the projection refuses, which is the failure a
//! client sees when a section does not match. It does not walk a Cordis schema graph and it does
//! not embed ajv.

use serde_json::{Value, json};

use crate::settings::config_schema::Schema;

/// The JSON Schema a dump of the host boot document prints.
#[must_use]
pub fn host_boot_schema() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "provider": { "type": "string" },
            "model": { "type": "string" },
            "endpoint": { "type": "string" },
            "maxTurns": { "type": "integer", "minimum": 1 }
        }
    })
}

/// Pretty form of [`host_boot_schema`].
#[must_use]
pub fn host_boot_schema_pretty() -> String {
    serde_json::to_string_pretty(&host_boot_schema()).unwrap_or_else(|_| "{}".to_owned())
}

/// Project `schema` into a JSON Schema document.
#[must_use]
pub fn project_schema(schema: &Schema) -> Value {
    crate::settings::config_schema::project_json_schema(schema)
}

/// Refuse `value` when the projected schema does.
///
/// `null` is missing, matching schemastery: a non-required null is accepted and a required null is
/// not. Open objects keep additional properties.
///
/// # Errors
///
/// The value fails a type, bound, required key, or composition the projection states.
pub fn check_schemastery(value: &Value, schema: &Schema) -> Result<(), String> {
    crate::settings::config_schema::check_json_schema(value, schema)
}

/// Validate `value` against a JSON Schema this module knows how to read.
///
/// # Errors
///
/// A keyword this module implements is not satisfied.
pub fn validate_json(schema: &Value, value: &Value, path: &str) -> Result<(), String> {
    crate::settings::config_schema::validate_json_schema(schema, value, path)
}

/// Refuse a host boot document whose fields are the wrong type.
///
/// # Errors
///
/// The document is not the object [`host_boot_schema`] describes.
pub fn check_boot_document(value: &Value) -> Result<(), String> {
    validate_json(&host_boot_schema(), value, "$")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::config_schema::{Kind, Schema};

    #[test]
    fn an_open_object_accepts_an_unknown_key_and_rejects_a_wrong_type() {
        let schema = Schema::of(Kind::Dict {
            entries: vec![(
                "count".to_owned(),
                Schema::of(Kind::Natural).min(1.0).required(),
            )],
            closed: false,
        });
        check_schemastery(&json!({"count": 2, "extra": true}), &schema).expect("open");
        let error = check_schemastery(&json!({"count": "nope"}), &schema).expect_err("type");
        assert!(
            error.contains("number") || error.contains("integer"),
            "{error}"
        );
        let missing = check_schemastery(&json!({}), &schema).expect_err("required");
        assert!(missing.contains("required"), "{missing}");
    }

    #[test]
    fn a_boot_document_rejects_a_string_where_a_turn_count_belongs() {
        check_boot_document(&json!({"model": "deepseek-chat", "maxTurns": 4})).expect("ok");
        assert!(check_boot_document(&json!({"maxTurns": "four"})).is_err());
    }
}
