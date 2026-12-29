use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

pub const CURRENT_SCHEMA_VERSION: u32 = 1;

/// A serializable action pipeline. Provider configs are intentionally open-ended so
/// new input, execution, response, and output providers do not change this schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionDefinition {
    pub schema_version: u32,
    pub id: Uuid,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default = "default_category")]
    pub category: String,
    #[serde(default)]
    pub enabled: bool,
    pub trigger: ProviderConfig,
    pub input: ProviderConfig,
    #[serde(default)]
    pub preprocessing: Vec<ProviderConfig>,
    pub execution: ProviderConfig,
    pub response: ProviderConfig,
    #[serde(default)]
    pub outputs: Vec<ProviderConfig>,
    #[serde(default)]
    pub ui: UiPreferences,
    #[serde(default)]
    pub platform: BTreeMap<String, Value>,
}

impl ActionDefinition {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            id: Uuid::new_v4(),
            name: name.into(),
            description: String::new(),
            icon: None,
            category: default_category(),
            enabled: false,
            trigger: ProviderConfig::new("manual"),
            input: ProviderConfig::new("text_file"),
            preprocessing: Vec::new(),
            execution: ProviderConfig::new("http_request"),
            response: ProviderConfig::new("auto"),
            outputs: vec![ProviderConfig::new("show_result")],
            ui: UiPreferences::default(),
            platform: BTreeMap::new(),
        }
    }

    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.schema_version != CURRENT_SCHEMA_VERSION {
            return Err(ValidationError::UnsupportedSchema(self.schema_version));
        }
        if self.name.trim().is_empty() {
            return Err(ValidationError::EmptyName);
        }

        for (role, provider) in [
            ("trigger", &self.trigger),
            ("input", &self.input),
            ("execution", &self.execution),
            ("response", &self.response),
        ] {
            if provider.kind.trim().is_empty() {
                return Err(ValidationError::EmptyProviderType(role));
            }
        }
        if self
            .preprocessing
            .iter()
            .any(|provider| provider.kind.trim().is_empty())
        {
            return Err(ValidationError::EmptyProviderType("preprocessing"));
        }

        if self.outputs.is_empty() {
            return Err(ValidationError::MissingOutput);
        }
        if self
            .outputs
            .iter()
            .any(|output| output.kind.trim().is_empty())
        {
            return Err(ValidationError::EmptyProviderType("output"));
        }

        Ok(())
    }
}

fn default_category() -> String {
    "Custom".to_owned()
}

/// Accepts both JSON Pointer (`/result/text`) and the friendlier dot path
/// (`result.text`, `$.result.items[0].text`) used in the desktop UI.
///
/// Returns `None` for an empty filter and `Some("")` for the root (`$`).
pub fn normalize_json_pointer(input: &str) -> Option<String> {
    let input = input.trim();
    if input.is_empty() {
        return None;
    }
    if input.starts_with('/') {
        return Some(input.to_owned());
    }
    if input == "$" {
        return Some(String::new());
    }

    let path = input.strip_prefix("$.").unwrap_or(input);
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut chars = path.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '.' => {
                if !current.is_empty() {
                    segments.push(std::mem::take(&mut current));
                }
            }
            '[' => {
                if !current.is_empty() {
                    segments.push(std::mem::take(&mut current));
                }
                let mut inside = String::new();
                let mut quote = None;
                for next in chars.by_ref() {
                    if let Some(active) = quote {
                        if next == active {
                            quote = None;
                        } else {
                            inside.push(next);
                        }
                    } else if next == '\'' || next == '"' {
                        quote = Some(next);
                    } else if next == ']' {
                        break;
                    } else {
                        inside.push(next);
                    }
                }
                let trimmed = inside.trim();
                if !trimmed.is_empty() {
                    segments.push(trimmed.to_owned());
                }
            }
            other => current.push(other),
        }
    }
    if !current.is_empty() {
        segments.push(current);
    }
    if segments.is_empty() {
        return Some(String::new());
    }
    let mut pointer = String::new();
    for segment in segments {
        pointer.push('/');
        pointer.push_str(&segment.replace('~', "~0").replace('/', "~1"));
    }
    Some(pointer)
}

/// Configuration for a registered provider. The `config` value is retained as JSON,
/// including fields unknown to this version of the app.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderConfig {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default = "empty_object")]
    pub config: Value,
}

impl ProviderConfig {
    pub fn new(kind: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            config: empty_object(),
        }
    }
}

fn empty_object() -> Value {
    Value::Object(Default::default())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct UiPreferences {
    #[serde(default)]
    pub show_overlay: bool,
    #[serde(default)]
    pub close_after_success: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ExecutionState {
    Idle,
    WaitingInput,
    Capturing,
    Recording,
    Preprocessing,
    Executing,
    ProcessingResponse,
    PresentingResult,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ValidationError {
    #[error("action name cannot be empty")]
    EmptyName,
    #[error("unsupported action schema version {0}")]
    UnsupportedSchema(u32),
    #[error("the {0} provider type cannot be empty")]
    EmptyProviderType(&'static str),
    #[error("an action must have at least one output")]
    MissingOutput,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn action_round_trips_provider_extensions() {
        let mut action = ActionDefinition::new("Translate");
        action.execution.config = json!({
            "method": "POST",
            "url": "https://example.invalid/translate",
            "vendor_option": {"preserve_markdown": true}
        });

        let encoded = serde_json::to_string(&action).expect("serialize action");
        let decoded: ActionDefinition = serde_json::from_str(&encoded).expect("deserialize action");

        assert_eq!(decoded, action);
        assert_eq!(
            decoded.execution.config["vendor_option"]["preserve_markdown"],
            true
        );
    }

    #[test]
    fn json_pointers_accept_dot_paths_and_preserve_json_pointer_escapes() {
        assert_eq!(normalize_json_pointer("").as_deref(), None);
        assert_eq!(normalize_json_pointer("$").as_deref(), Some(""));
        assert_eq!(
            normalize_json_pointer("result.text").as_deref(),
            Some("/result/text")
        );
        assert_eq!(
            normalize_json_pointer("$.result.items[0].text").as_deref(),
            Some("/result/items/0/text")
        );
        assert_eq!(
            normalize_json_pointer("result[0]['first name']").as_deref(),
            Some("/result/0/first name")
        );
        assert_eq!(
            normalize_json_pointer("a.b/c~d").as_deref(),
            Some("/a/b~1c~0d")
        );
        assert_eq!(
            normalize_json_pointer("/data/items/0").as_deref(),
            Some("/data/items/0")
        );
    }

    #[test]
    fn validation_rejects_empty_names_and_outputs() {
        let mut action = ActionDefinition::new(" ");
        assert_eq!(action.validate(), Err(ValidationError::EmptyName));

        action.name = "Valid".to_owned();
        action.outputs.clear();
        assert_eq!(action.validate(), Err(ValidationError::MissingOutput));
    }
}
