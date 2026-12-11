use serde_json::Value;

use crate::dom::Element;
use crate::error::{Result, XodError};

/// Parses a XOD JSON `$root` envelope document (PLAN-046 section 4.3).
pub fn parse_json(buf: &[u8]) -> Result<Option<Element>> {
    let text = std::str::from_utf8(buf)?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let val: Value = serde_json::from_str(text).map_err(|e| XodError::Codec {
        encoding: "json",
        message: e.to_string(),
    })?;
    let Some(root) = val.get("$root") else {
        return Ok(None);
    };
    if root.is_null() {
        return Ok(None);
    }
    Ok(Some(parse_element(root)?))
}

fn parse_element(v: &Value) -> Result<Element> {
    let obj = v.as_object().ok_or_else(|| XodError::Codec {
        encoding: "json",
        message: "expected JSON object for element".to_string(),
    })?;
    let name = obj
        .get("$name")
        .and_then(Value::as_str)
        .ok_or_else(|| XodError::Codec {
            encoding: "json",
            message: "element missing string '$name'".to_string(),
        })?
        .to_string();
    let mut el = Element::new(name);

    if let Some(attrs) = obj.get("$attrs").and_then(Value::as_object) {
        for (k, av) in attrs {
            let s = av.as_str().ok_or_else(|| XodError::Codec {
                encoding: "json",
                message: format!("attribute '{k}' is not a string"),
            })?;
            el.attrs.push((k.clone(), s.to_string()));
        }
    }

    if let Some(children) = obj.get("$children").and_then(Value::as_array) {
        for c in children {
            el.children.push(parse_element(c)?);
        }
    }

    if let Some(val) = obj.get("$value") {
        if !val.is_null() {
            let s = val.as_str().ok_or_else(|| XodError::Codec {
                encoding: "json",
                message: "'$value' is not a string".to_string(),
            })?;
            el.text = Some(s.to_string());
        }
    }

    el.cdata = obj.get("$cdata").and_then(Value::as_bool).unwrap_or(false);
    Ok(el)
}

/// Serializes an [`Element`] tree into XOD's JSON `$root` envelope (PLAN-046 section 4.3).
pub fn write_json(root: &Element) -> Result<Vec<u8>> {
    let mut envelope = serde_json::Map::new();
    envelope.insert("$root".to_string(), element_to_json(root));
    serde_json::to_vec(&Value::Object(envelope)).map_err(|e| XodError::Codec {
        encoding: "json",
        message: e.to_string(),
    })
}

fn element_to_json(el: &Element) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("$name".to_string(), Value::String(el.name.clone()));
    if !el.attrs.is_empty() {
        let mut attrs = serde_json::Map::new();
        for (k, v) in &el.attrs {
            attrs.insert(k.clone(), Value::String(v.clone()));
        }
        obj.insert("$attrs".to_string(), Value::Object(attrs));
    }
    if !el.children.is_empty() {
        obj.insert(
            "$children".to_string(),
            Value::Array(el.children.iter().map(element_to_json).collect()),
        );
    } else {
        if let Some(ref text) = el.text {
            obj.insert("$value".to_string(), Value::String(text.clone()));
        }
        if el.cdata {
            obj.insert("$cdata".to_string(), Value::Bool(true));
        }
    }
    Value::Object(obj)
}
