use serde::Deserialize;
use serde_json::Value;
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

pub(super) fn handle(
    kind: &str,
    options: &Value,
    content_type: &str,
    bytes: Vec<u8>,
) -> Result<ResponseBody, ResponseError> {
    let options: ResponseOptions = serde_json::from_value(options.clone())?;
    if kind == "binary" {
        return Ok(ResponseBody::Binary(bytes));
    }
    if kind == "text" {
        return String::from_utf8(bytes)
            .map(ResponseBody::Text)
            .map_err(|_| ResponseError::InvalidText);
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
                if let Some(pointer) = options.json_pointer {
                    value = value
                        .pointer(&pointer)
                        .cloned()
                        .ok_or(ResponseError::JsonPointerNotFound)?;
                }
                return Ok(ResponseBody::Json(value));
            }
            Err(error) if kind == "json" || options.json_pointer.is_some() => {
                return Err(ResponseError::InvalidJson(error.to_string()));
            }
            Err(_) => {}
        }
    }

    match String::from_utf8(bytes) {
        Ok(value) => Ok(ResponseBody::Text(value)),
        Err(error) => Ok(ResponseBody::Binary(error.into_bytes())),
    }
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
