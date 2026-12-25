use crate::PackageError;
use serde_json::{Map, Value};

const ALLOWED_UI_WIDGETS: &[&str] = &[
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

const ALLOWED_X_UI_KEYS: &[&str] = &[
    "widget",
    "placeholder",
    "help",
    "options",
    "labels",
    "unit",
    "group",
    "order",
    "visibleWhen",
    "visible_when",
];

pub(crate) fn validate_annotations(obj: &Map<String, Value>) -> Result<(), PackageError> {
    if let Some(format) = obj.get("format") {
        let name = format
            .as_str()
            .ok_or_else(|| PackageError::InvalidSchema("format must be a string".into()))?;
        if matches!(name, "password" | "cron") {
            return Err(PackageError::InvalidSchema(format!(
                "format `{name}` is not supported"
            )));
        }
    }
    if let Some(xui) = obj.get("x-ui") {
        validate_x_ui(xui)?;
    }
    Ok(())
}

fn validate_x_ui(xui: &Value) -> Result<(), PackageError> {
    let xmap = xui
        .as_object()
        .ok_or_else(|| PackageError::InvalidSchema("x-ui must be an object".into()))?;
    for k in xmap.keys() {
        if !ALLOWED_X_UI_KEYS.contains(&k.as_str()) {
            return Err(PackageError::InvalidSchema(format!(
                "unsupported x-ui key `{k}`"
            )));
        }
    }
    if let Some(w) = xmap.get("widget") {
        let ws = w
            .as_str()
            .ok_or_else(|| PackageError::InvalidSchema("x-ui.widget must be a string".into()))?;
        if !ALLOWED_UI_WIDGETS.contains(&ws) {
            return Err(PackageError::InvalidSchema(format!(
                "unsupported x-ui.widget `{ws}`"
            )));
        }
    }
    if let Some(vw) = xmap.get("visibleWhen").or_else(|| xmap.get("visible_when")) {
        validate_visible_when(vw)?;
    }
    Ok(())
}

fn validate_visible_when(vw: &Value) -> Result<(), PackageError> {
    let map = vw
        .as_object()
        .ok_or_else(|| PackageError::InvalidSchema("x-ui.visibleWhen must be an object".into()))?;
    for k in map.keys() {
        if !matches!(k.as_str(), "field" | "eq" | "equals" | "in") {
            return Err(PackageError::InvalidSchema(format!(
                "unsupported x-ui.visibleWhen key `{k}`"
            )));
        }
    }
    if map
        .get("field")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Err(PackageError::InvalidSchema(
            "x-ui.visibleWhen.field must be a non-empty string".into(),
        ));
    }
    Ok(())
}
