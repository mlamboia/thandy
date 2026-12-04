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
    fn validation_rejects_empty_names_and_outputs() {
        let mut action = ActionDefinition::new(" ");
        assert_eq!(action.validate(), Err(ValidationError::EmptyName));

        action.name = "Valid".to_owned();
        action.outputs.clear();
        assert_eq!(action.validate(), Err(ValidationError::MissingOutput));
    }
}
