use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::Value;
use thandy_action_core::ProviderConfig;
use thiserror::Error;

use crate::ExecutionInput;

const MAX_PREPROCESSED_TEXT_BYTES: usize = 8 * 1024 * 1024;

/// Applies the ordered preprocessing pipeline from an action to the textual
/// execution input. Non-text inputs (files, screenshots, audio) are preserved.
pub fn apply(steps: &[ProviderConfig], input: &mut ExecutionInput) -> Result<(), PreprocessError> {
    for (index, step) in steps.iter().enumerate() {
        let Some(text) = input.values.get("input.text").and_then(Value::as_str) else {
            // A pipeline still applies to empty text so append/prepend can seed it.
            let mut current = String::new();
            current = apply_one(step, current, index)?;
            if !current.is_empty() {
                input
                    .values
                    .insert("input.text".to_owned(), Value::String(current));
            }
            continue;
        };
        let output = apply_one(step, text.to_owned(), index)?;
        if output.len() > MAX_PREPROCESSED_TEXT_BYTES {
            return Err(PreprocessError::TooLarge {
                step: index,
                limit: MAX_PREPROCESSED_TEXT_BYTES,
            });
        }
        input
            .values
            .insert("input.text".to_owned(), Value::String(output));
    }
    Ok(())
}

fn apply_one(step: &ProviderConfig, text: String, index: usize) -> Result<String, PreprocessError> {
    match step.kind.as_str() {
        "trim" => Ok(text.trim().to_owned()),
        "uppercase" => Ok(text.to_uppercase()),
        "lowercase" => Ok(text.to_lowercase()),
        "prepend" => {
            let config: ValueConfig =
                serde_json::from_value(step.config.clone()).map_err(|error| {
                    PreprocessError::InvalidConfig {
                        step: index,
                        message: error.to_string(),
                    }
                })?;
            Ok(format!("{}{text}", config.value))
        }
        "append" => {
            let config: ValueConfig =
                serde_json::from_value(step.config.clone()).map_err(|error| {
                    PreprocessError::InvalidConfig {
                        step: index,
                        message: error.to_string(),
                    }
                })?;
            Ok(format!("{text}{}", config.value))
        }
        "replace" => {
            let config: ReplaceConfig =
                serde_json::from_value(step.config.clone()).map_err(|error| {
                    PreprocessError::InvalidConfig {
                        step: index,
                        message: error.to_string(),
                    }
                })?;
            if config.from.is_empty() {
                return Err(PreprocessError::InvalidConfig {
                    step: index,
                    message: "replace.from cannot be empty".to_owned(),
                });
            }
            Ok(text.replace(&config.from, &config.to))
        }
        "truncate" => {
            let config: TruncateConfig =
                serde_json::from_value(step.config.clone()).map_err(|error| {
                    PreprocessError::InvalidConfig {
                        step: index,
                        message: error.to_string(),
                    }
                })?;
            if config.max_chars == 0 {
                return Err(PreprocessError::InvalidConfig {
                    step: index,
                    message: "truncate.max_chars must be greater than zero".to_owned(),
                });
            }
            if text.chars().count() <= config.max_chars {
                return Ok(text);
            }
            let mut output = text.chars().take(config.max_chars).collect::<String>();
            output.push_str(&config.suffix);
            Ok(output)
        }
        "base64_encode" => Ok(STANDARD.encode(text.as_bytes())),
        "base64_decode" => {
            let bytes =
                STANDARD
                    .decode(text.trim())
                    .map_err(|error| PreprocessError::InvalidBase64 {
                        step: index,
                        message: error.to_string(),
                    })?;
            String::from_utf8(bytes).map_err(|_| PreprocessError::InvalidBase64 {
                step: index,
                message: "decoded bytes are not UTF-8".to_owned(),
            })
        }
        "json_pointer" => {
            let config: PointerConfig =
                serde_json::from_value(step.config.clone()).map_err(|error| {
                    PreprocessError::InvalidConfig {
                        step: index,
                        message: error.to_string(),
                    }
                })?;
            let value: Value =
                serde_json::from_str(&text).map_err(|error| PreprocessError::InvalidJson {
                    step: index,
                    message: error.to_string(),
                })?;
            let selected =
                value
                    .pointer(&config.pointer)
                    .ok_or_else(|| PreprocessError::PointerNotFound {
                        step: index,
                        pointer: config.pointer.clone(),
                    })?;
            Ok(match selected {
                Value::String(value) => value.clone(),
                other => other.to_string(),
            })
        }
        "strip_html" => Ok(strip_html(&text)),
        other => Err(PreprocessError::Unsupported(other.to_owned())),
    }
}

fn strip_html(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut in_tag = false;
    for character in text.chars() {
        match character {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => output.push(character),
            _ => {}
        }
    }
    output
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
}

#[derive(Deserialize)]
struct ValueConfig {
    #[serde(default)]
    value: String,
}

#[derive(Deserialize)]
struct ReplaceConfig {
    from: String,
    #[serde(default)]
    to: String,
}

#[derive(Deserialize)]
struct TruncateConfig {
    max_chars: usize,
    #[serde(default)]
    suffix: String,
}

#[derive(Deserialize)]
struct PointerConfig {
    pointer: String,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PreprocessError {
    #[error("unsupported preprocessing provider '{0}'")]
    Unsupported(String),
    #[error("preprocessing step {step} has invalid configuration: {message}")]
    InvalidConfig { step: usize, message: String },
    #[error("preprocessing step {step} contains invalid base64: {message}")]
    InvalidBase64 { step: usize, message: String },
    #[error("preprocessing step {step} expected JSON: {message}")]
    InvalidJson { step: usize, message: String },
    #[error("preprocessing step {step} JSON pointer '{pointer}' did not match")]
    PointerNotFound { step: usize, pointer: String },
    #[error("preprocessing step {step} produced more than {limit} bytes")]
    TooLarge { step: usize, limit: usize },
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn step(kind: &str) -> ProviderConfig {
        ProviderConfig::new(kind)
    }

    #[test]
    fn transforms_text_in_order_and_preserves_files() {
        let mut input = ExecutionInput::default()
            .with_text("  <b>Hello</b> World  ")
            .with_file("input.file", "/tmp/example.bin");
        let steps = vec![
            step("trim"),
            step("strip_html"),
            ProviderConfig {
                kind: "replace".to_owned(),
                config: json!({"from": "World", "to": "Thandy"}),
            },
            step("uppercase"),
            ProviderConfig {
                kind: "truncate".to_owned(),
                config: json!({"max_chars": 11, "suffix": "…"}),
            },
        ];

        apply(&steps, &mut input).expect("apply preprocessing");
        assert_eq!(input.values["input.text"], "HELLO THAND…");
        assert_eq!(
            input.files["input.file"],
            std::path::PathBuf::from("/tmp/example.bin")
        );
    }

    #[test]
    fn base64_and_json_pointer_round_trip() {
        let mut input = ExecutionInput::default().with_text(r#"{"body":{"text":"português"}}"#);
        apply(
            &[
                ProviderConfig {
                    kind: "json_pointer".to_owned(),
                    config: json!({"pointer": "/body/text"}),
                },
                step("base64_encode"),
            ],
            &mut input,
        )
        .expect("extract and encode");
        let encoded = input.values["input.text"]
            .as_str()
            .expect("text")
            .to_owned();
        assert!(STANDARD.decode(&encoded).is_ok());

        apply(&[step("base64_decode")], &mut input).expect("decode");
        assert_eq!(input.values["input.text"], "português");
    }

    #[test]
    fn invalid_providers_and_configs_are_reported() {
        let mut input = ExecutionInput::default().with_text("value");
        assert!(matches!(
            apply(&[step("not_a_provider")], &mut input),
            Err(PreprocessError::Unsupported(_))
        ));
        assert!(matches!(
            apply(
                &[ProviderConfig {
                    kind: "truncate".to_owned(),
                    config: json!({"max_chars": 0}),
                }],
                &mut input
            ),
            Err(PreprocessError::InvalidConfig { .. })
        ));
        input
            .values
            .insert("input.text".to_owned(), Value::String("{}".to_owned()));
        assert!(matches!(
            apply(
                &[ProviderConfig {
                    kind: "json_pointer".to_owned(),
                    config: json!({"pointer": "/missing"}),
                }],
                &mut input
            ),
            Err(PreprocessError::PointerNotFound { .. })
        ));
    }

    #[test]
    fn preprocessing_can_create_text_from_an_empty_input() {
        let mut input = ExecutionInput::default();
        apply(
            &[ProviderConfig {
                kind: "prepend".to_owned(),
                config: json!({"value": "job-"}),
            }],
            &mut input,
        )
        .expect("seed text");
        assert_eq!(input.values["input.text"], "job-");
    }
}
