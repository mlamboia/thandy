use serde::Deserialize;
use serde_json::Value;
use thandy_action_core::normalize_json_pointer;
use thiserror::Error;

#[derive(Debug, Clone, PartialEq)]
pub enum ResponseBody {
    Json(Value),
    Text(String),
    Binary(Vec<u8>),
}

impl ResponseBody {
    pub fn bytes(&self) -> Vec<u8> {
        match self {
            Self::Json(value) => serde_json::to_vec_pretty(value).unwrap_or_default(),
            Self::Text(value) => value.as_bytes().to_vec(),
            Self::Binary(bytes) => bytes.clone(),
        }
    }

    pub fn display_text(&self) -> String {
        match self {
            // A JSON string selected through a response filter should look
            // like the value itself, not like `"quoted JSON"`, especially when
            // it is copied straight to the clipboard.
            Self::Json(Value::String(value)) => value.clone(),
            Self::Json(value) => serde_json::to_string_pretty(value)
                .unwrap_or_else(|_| "Could not format JSON response".to_owned()),
            Self::Text(value) => value.clone(),
            Self::Binary(bytes) => format!("Binary response ({} bytes)", bytes.len()),
        }
    }
}

#[derive(Debug, Deserialize, Default)]
struct ResponseOptions {
    json_pointer: Option<String>,
}

pub(super) struct HandledResponse {
    pub body: ResponseBody,
    /// The full JSON value before a configured pointer filter was applied.
    /// Keeping it lets an interactive client widen or clear the filter without
    /// sending the request again.
    pub raw_body: Option<ResponseBody>,
}

pub(super) fn handle(
    kind: &str,
    options: &Value,
    content_type: &str,
    bytes: Vec<u8>,
) -> Result<HandledResponse, ResponseError> {
    let options: ResponseOptions = serde_json::from_value(options.clone())?;
    if kind == "binary" {
        return Ok(HandledResponse {
            body: ResponseBody::Binary(bytes),
            raw_body: None,
        });
    }
    if kind == "text" {
        let body = String::from_utf8(bytes)
            .map(ResponseBody::Text)
            .map_err(|_| ResponseError::InvalidText)?;
        return Ok(HandledResponse {
            body,
            raw_body: None,
        });
    }
    if kind != "auto" && kind != "json" {
        return Err(ResponseError::UnsupportedHandler(kind.to_owned()));
    }

    let looks_like_json = content_type.to_ascii_lowercase().contains("json")
        || bytes
            .iter()
            .copied()
            .find(|byte| !byte.is_ascii_whitespace())
            .is_some_and(|byte| byte == b'{' || byte == b'[');
    if looks_like_json || kind == "json" || options.json_pointer.is_some() {
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(mut value) => {
                let raw_value = value.clone();
                let mut filtered = false;
                if let Some(pointer) = options
                    .json_pointer
                    .as_deref()
                    .and_then(normalize_json_pointer)
                {
                    value = value
                        .pointer(&pointer)
                        .cloned()
                        .ok_or(ResponseError::JsonPointerNotFound)?;
                    filtered = true;
                }
                return Ok(HandledResponse {
                    body: ResponseBody::Json(value),
                    raw_body: filtered.then_some(ResponseBody::Json(raw_value)),
                });
            }
            Err(error) if kind == "json" || options.json_pointer.is_some() => {
                return Err(ResponseError::InvalidJson(error.to_string()));
            }
            Err(_) => {}
        }
    }

    let body = match String::from_utf8(bytes) {
        Ok(value) => ResponseBody::Text(value),
        Err(error) => ResponseBody::Binary(error.into_bytes()),
    };
    Ok(HandledResponse {
        body,
        raw_body: None,
    })
}

#[derive(Debug, Error)]
pub enum ResponseError {
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("response is not valid UTF-8 text")]
    InvalidText,
    #[error("response body is not valid JSON: {0}")]
    InvalidJson(String),
    #[error("JSON pointer did not match a response value")]
    JsonPointerNotFound,
    #[error("unsupported response handler '{0}'")]
    UnsupportedHandler(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dot_path_filters_json_and_selected_strings_are_unquoted() {
        let bytes =
            br#"{"fileName":"call.wav","result":{"score":0.9,"text":"hello world"}}"#.to_vec();
        let handled = handle(
            "auto",
            &serde_json::json!({"json_pointer": "result.text"}),
            "application/json",
            bytes.clone(),
        )
        .expect("filter JSON");
        assert_eq!(
            handled.body,
            ResponseBody::Json(Value::String("hello world".to_owned()))
        );
        assert_eq!(handled.body.display_text(), "hello world");
        assert!(matches!(
            &handled.raw_body,
            Some(ResponseBody::Json(Value::Object(map))) if map.contains_key("fileName")
        ));

        let whole = handle(
            "auto",
            &serde_json::json!({"json_pointer": "$.result"}),
            "application/json",
            bytes.clone(),
        )
        .expect("filter object");
        assert!(matches!(whole.body, ResponseBody::Json(Value::Object(_))));
        assert!(whole.body.display_text().contains("\"score\": 0.9"));

        let missing = handle(
            "auto",
            &serde_json::json!({"json_pointer": "result.missing"}),
            "application/json",
            bytes,
        );
        assert!(matches!(missing, Err(ResponseError::JsonPointerNotFound)));
    }
}
