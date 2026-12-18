use plugin_package::{PackageError, validate_config_schema, validate_config_values};
use serde_json::json;

#[test]
fn sch_01_valid_bounded_schema_with_local_defs_and_ref() {
    let raw = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$defs": {
            "SiteId": { "type": "string", "minLength": 1, "maxLength": 64 }
        },
        "type": "object",
        "additionalProperties": false,
        "required": ["sites", "interval_secs"],
        "properties": {
            "sites": {
                "type": "array",
                "minItems": 1,
                "maxItems": 8,
                "uniqueItems": true,
                "items": { "$ref": "#/$defs/SiteId" },
                "x-ui": { "widget": "site" }
            },
            "interval_secs": {
                "type": "integer",
                "minimum": 60,
                "maximum": 86400,
                "default": 3600,
                "x-ui": { "widget": "interval" }
            },
            "ratio": { "type": "number", "minimum": 0.5, "maximum": 10.0 },
            "mode": { "type": "string", "enum": ["fast", "safe"], "pattern": "^[a-z]+$" },
            "dry_run": { "type": "boolean", "default": true }
        }
    });
    let schema = validate_config_schema(&raw).expect("valid bounded schema");
    assert_eq!(schema.schema_revision().len(), 64);
    assert!(!schema.canonical_json().is_empty());
}

#[test]
fn sch_02_remote_and_non_local_refs_rejected() {
    for bad_ref in [
        "https://example.com/a.json",
        "http://example.com/a.json",
        "file:///etc/passwd",
        "../other.json",
        "#/properties/other",
    ] {
        let raw = json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "x": { "$ref": bad_ref }
            }
        });
        assert!(
            matches!(
                validate_config_schema(&raw),
                Err(PackageError::InvalidSchema(_))
            ),
            "expected InvalidSchema for ref `{bad_ref}`"
        );
    }
}

#[test]
fn sch_03_recursive_and_dangling_defs_rejected() {
    let direct_cycle = json!({
        "$defs": {
            "Node": {
                "type": "object",
                "additionalProperties": false,
                "properties": { "next": { "$ref": "#/$defs/Node" } }
            }
        },
        "type": "object",
        "additionalProperties": false,
        "properties": { "root": { "$ref": "#/$defs/Node" } }
    });
    assert!(matches!(
        validate_config_schema(&direct_cycle),
        Err(PackageError::InvalidSchema(_))
    ));

    let mutual_cycle = json!({
        "$defs": {
            "A": { "type": "object", "additionalProperties": false, "properties": { "b": { "$ref": "#/$defs/B" } } },
            "B": { "type": "object", "additionalProperties": false, "properties": { "a": { "$ref": "#/$defs/A" } } }
        },
        "type": "object",
        "additionalProperties": false,
        "properties": { "start": { "$ref": "#/$defs/A" } }
    });
    assert!(matches!(
        validate_config_schema(&mutual_cycle),
        Err(PackageError::InvalidSchema(_))
    ));

    let dangling = json!({
        "type": "object",
        "additionalProperties": false,
        "properties": { "x": { "$ref": "#/$defs/Missing" } }
    });
    assert!(matches!(
        validate_config_schema(&dangling),
        Err(PackageError::InvalidSchema(_))
    ));
}

#[test]
fn sch_04_excessive_nesting_depth_rejected() {
    let mut node = json!({ "type": "string" });
    for _ in 0..18 {
        node = json!({
            "type": "object",
            "additionalProperties": false,
            "properties": { "nested": node }
        });
    }
    assert!(matches!(
        validate_config_schema(&node),
        Err(PackageError::InvalidSchema(_))
    ));
}

#[test]
fn sch_05_unsupported_keywords_and_cron_format_rejected() {
    for kw in [
        "oneOf",
        "anyOf",
        "allOf",
        "not",
        "if",
        "patternProperties",
        "dependencies",
    ] {
        let mut obj = serde_json::Map::new();
        obj.insert("type".into(), json!("object"));
        obj.insert(kw.into(), json!([]));
        assert!(
            matches!(
                validate_config_schema(&serde_json::Value::Object(obj)),
                Err(PackageError::InvalidSchema(_))
            ),
            "expected InvalidSchema for keyword {kw}"
        );
    }

    let cron_schema = json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "sched": { "type": "string", "format": "cron" }
        }
    });
    assert!(matches!(
        validate_config_schema(&cron_schema),
        Err(PackageError::InvalidSchema(_))
    ));
}

#[test]
fn sch_06_x_ui_widget_whitelist_enforced() {
    let valid_widgets = [
        "text",
        "textarea",
        "select",
        "multi-select",
        "site",
        "downloader",
        "library",
        "subscribe",
        "interval",
        "bytes",
    ];
    for w in valid_widgets {
        let raw = json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "f": { "type": "string", "x-ui": { "widget": w } }
            }
        });
        assert!(
            validate_config_schema(&raw).is_ok(),
            "widget {w} should pass"
        );
    }

    for bad in ["html", "script", "cron", "custom", "password"] {
        let raw = json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "f": { "type": "string", "x-ui": { "widget": bad } }
            }
        });
        assert!(matches!(
            validate_config_schema(&raw),
            Err(PackageError::InvalidSchema(_))
        ));
    }
}

#[test]
fn sch_07_config_value_validation_defaults_and_field_errors() {
    let raw = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["interval_secs", "tags"],
        "properties": {
            "interval_secs": { "type": "integer", "minimum": 60, "maximum": 86400, "default": 3600 },
            "tags": {
                "type": "array",
                "minItems": 1,
                "maxItems": 3,
                "uniqueItems": true,
                "items": { "type": "string", "minLength": 2, "pattern": "^[a-z]+$" }
            }
        }
    });
    let schema = validate_config_schema(&raw).expect("schema");

    // Initial creation materializes default
    let created = schema
        .validate_values(&json!({ "tags": ["pt"] }), true)
        .expect("defaults materialized");
    assert_eq!(created["interval_secs"], json!(3600));

    // Update does NOT backfill defaults
    let missing_on_update = schema
        .validate_values(&json!({ "tags": ["pt"] }), false)
        .unwrap_err();
    assert!(
        missing_on_update
            .iter()
            .any(|e| e.path == "/values/interval_secs" && e.code == "required")
    );

    // Unknown field, minimum, uniqueItems, pattern
    let errs = validate_config_values(
        &schema,
        &json!({
            "interval_secs": 30,
            "tags": ["AB", "AB"],
            "extra": true
        }),
    )
    .unwrap_err();
    let PackageError::InvalidConfig { fields } = errs else {
        panic!("expected InvalidConfig");
    };
    assert!(
        fields
            .iter()
            .any(|f| f.path == "/values/interval_secs" && f.code == "minimum")
    );
    assert!(
        fields
            .iter()
            .any(|f| f.path == "/values/extra" && f.code == "additionalProperties")
    );
    assert!(
        fields
            .iter()
            .any(|f| f.path == "/values/tags" && f.code == "uniqueItems")
    );
    assert!(
        fields
            .iter()
            .any(|f| f.path == "/values/tags/0" && f.code == "pattern")
    );
}

#[test]
fn sch_14_invalid_default_type_and_bounds_rejected() {
    let bad_defaults = [
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": { "count": { "type": "integer", "default": "not-an-int" } }
        }),
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": { "count": { "type": "integer", "minimum": 10, "default": 5 } }
        }),
    ];
    for raw in bad_defaults {
        assert!(
            matches!(
                validate_config_schema(&raw),
                Err(PackageError::InvalidSchema(_))
            ),
            "expected InvalidSchema for {raw}"
        );
    }
}

#[test]
fn sch_16_ref_sibling_required_and_unreferenced_defs_keywords() {
    let ref_required_raw = json!({
        "$defs": {
            "Auth": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "label": { "type": "string" },
                    "preset": { "type": "string" }
                }
            }
        },
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "auth": { "$ref": "#/$defs/Auth", "required": ["preset"] },
            "backup_auth": { "$ref": "#/$defs/Auth" }
        }
    });
    let ref_schema = validate_config_schema(&ref_required_raw).expect("ref required schema");
    let errors = ref_schema
        .validate_values(&json!({ "auth": {} }), false)
        .unwrap_err();
    assert!(
        errors
            .iter()
            .any(|e| e.path == "/values/auth/preset" && e.code == "required")
    );
    assert!(
        ref_schema
            .validate_values(&json!({ "backup_auth": {} }), false)
            .is_ok()
    );

    for bad_kw in ["$schema", "$defs"] {
        let mut def_map = serde_json::Map::new();
        def_map.insert("type".into(), json!("string"));
        def_map.insert(bad_kw.into(), json!({}));
        let raw = json!({
            "$defs": { "Unused": serde_json::Value::Object(def_map) },
            "type": "object",
            "additionalProperties": false,
            "properties": { "host": { "type": "string" } }
        });
        assert!(
            matches!(
                validate_config_schema(&raw),
                Err(PackageError::InvalidSchema(_))
            ),
            "expected InvalidSchema for unreferenced $defs containing {bad_kw}"
        );
    }
}

#[test]
fn deleted_config_annotations_are_rejected() {
    for annotation in [
        json!({"x-secret": true}),
        json!({"x-ui": {"secret": true}}),
        json!({"x-ui": {"secret": false}}),
        json!({"x-ui": {"widget": "password"}}),
        json!({"format": "password"}),
        json!({"writeOnly": true}),
    ] {
        let mut field = annotation.as_object().unwrap().clone();
        field.insert("type".into(), json!("string"));
        let raw = json!({"type": "object", "$defs": {"Unused": field.clone()}, "properties": {"label": field.clone()}});
        assert!(
            matches!(
                validate_config_schema(&raw),
                Err(PackageError::InvalidSchema(_))
            ),
            "{raw}"
        );

        let indirect = json!({"type": "object", "$defs": {"Unused": field}, "properties": {}});
        assert!(
            matches!(
                validate_config_schema(&indirect),
                Err(PackageError::InvalidSchema(_))
            ),
            "{indirect}"
        );
    }
}

#[test]
fn values_keep_explicit_false_zero_and_empty_string() {
    let schema = validate_config_schema(&json!({
        "type": "object",
        "required": ["enabled", "count", "title"],
        "properties": {
            "enabled": {"type": "boolean", "default": true},
            "count": {"type": "integer", "default": 3},
            "title": {"type": "string", "default": "default title"}
        }
    }))
    .unwrap();
    let explicit = json!({"enabled": false, "count": 0, "title": ""});
    assert_eq!(schema.validate_values(&explicit, true).unwrap(), explicit);
    assert_eq!(
        schema.validate_values(&json!({}), true).unwrap(),
        json!({"enabled": true, "count": 3, "title": "default title"})
    );
    assert!(schema.validate_values(&json!({}), false).is_err());
}
