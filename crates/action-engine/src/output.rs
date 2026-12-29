use serde::Deserialize;
use thandy_action_core::ActionDefinition;
use thiserror::Error;
use uuid::Uuid;

use crate::{ExecutionResult, ResponseBody};

const DEFAULT_NOTIFICATION_PREVIEW: usize = 240;

/// A deterministic description of the side effects requested by an action.
/// The desktop layer executes these plans, keeping the shared engine free of
/// platform-specific clipboard, filesystem, and notification APIs.
#[derive(Debug, Clone, PartialEq)]
pub enum OutputAction {
    ShowResult,
    CopyText(String),
    SaveFile { path: String, bytes: Vec<u8> },
    Notify { title: String, body: String },
    Chain { action_id: Uuid, text: String },
}

pub fn plan_outputs(
    action: &ActionDefinition,
    result: &ExecutionResult,
) -> Result<Vec<OutputAction>, OutputError> {
    let text = result.body.display_text();
    let mut actions = Vec::with_capacity(action.outputs.len());
    for output in &action.outputs {
        match output.kind.as_str() {
            "show_result" => actions.push(OutputAction::ShowResult),
            "copy_to_clipboard" | "clipboard" => {
                actions.push(OutputAction::CopyText(text.clone()));
            }
            "save_file" | "file" => {
                let config: SaveFileConfig = serde_json::from_value(output.config.clone())
                    .map_err(|error| OutputError::InvalidConfig {
                        provider: "save_file",
                        message: error.to_string(),
                    })?;
                let path = expand_path(&config.path, action);
                if path.trim().is_empty() {
                    return Err(OutputError::InvalidConfig {
                        provider: "save_file",
                        message: "path cannot be empty".to_owned(),
                    });
                }
                actions.push(OutputAction::SaveFile {
                    path,
                    bytes: response_bytes(&result.body),
                });
            }
            "notify" | "notification" => {
                let config: NotifyConfig =
                    serde_json::from_value(output.config.clone()).map_err(|error| {
                        OutputError::InvalidConfig {
                            provider: "notify",
                            message: error.to_string(),
                        }
                    })?;
                let title = if config.title.trim().is_empty() {
                    action.name.clone()
                } else {
                    config.title.replace("{{action}}", &action.name)
                };
                let body = if config.body.trim().is_empty() {
                    truncate_chars(&text, DEFAULT_NOTIFICATION_PREVIEW)
                } else {
                    config.body.replace("{{result}}", &text)
                };
                actions.push(OutputAction::Notify { title, body });
            }
            "chain" | "chain_action" => {
                let config: ChainConfig =
                    serde_json::from_value(output.config.clone()).map_err(|error| {
                        OutputError::InvalidConfig {
                            provider: "chain",
                            message: error.to_string(),
                        }
                    })?;
                let action_id = Uuid::parse_str(config.action_id.trim()).map_err(|error| {
                    OutputError::InvalidConfig {
                        provider: "chain",
                        message: format!("invalid action id: {error}"),
                    }
                })?;
                actions.push(OutputAction::Chain {
                    action_id,
                    text: text.clone(),
                });
            }
            other => return Err(OutputError::Unsupported(other.to_owned())),
        }
    }
    Ok(actions)
}

fn response_bytes(body: &ResponseBody) -> Vec<u8> {
    match body {
        ResponseBody::Json(value) => serde_json::to_vec_pretty(value).unwrap_or_default(),
        ResponseBody::Text(value) => value.as_bytes().to_vec(),
        ResponseBody::Binary(bytes) => bytes.clone(),
    }
}

fn expand_path(path: &str, action: &ActionDefinition) -> String {
    let now = chrono::Utc::now();
    path.replace("{timestamp}", &now.timestamp().to_string())
        .replace("{date}", &now.format("%Y-%m-%d").to_string())
        .replace("{action}", &sanitize_filename(&action.name))
}

fn sanitize_filename(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | ' ') {
                character
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

fn truncate_chars(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        return value.to_owned();
    }
    let mut output = value.chars().take(limit).collect::<String>();
    output.push('…');
    output
}

#[derive(Deserialize)]
struct SaveFileConfig {
    #[serde(default)]
    path: String,
}

#[derive(Deserialize, Default)]
struct NotifyConfig {
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
}

#[derive(Deserialize)]
struct ChainConfig {
    action_id: String,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum OutputError {
    #[error("unsupported output provider '{0}'")]
    Unsupported(String),
    #[error("output provider '{provider}' has invalid configuration: {message}")]
    InvalidConfig {
        provider: &'static str,
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::{Value, json};

    use super::*;
    use crate::ResponseBody;

    fn result(body: ResponseBody) -> ExecutionResult {
        ExecutionResult {
            execution_id: Uuid::new_v4(),
            action_id: Uuid::new_v4(),
            status: 200,
            headers: BTreeMap::new(),
            content_type: "application/json".to_owned(),
            body,
            raw_body: None,
        }
    }

    fn action_with(outputs: Vec<thandy_action_core::ProviderConfig>) -> ActionDefinition {
        let mut action = ActionDefinition::new("Summarize");
        action.outputs = outputs;
        action
    }

    fn provider(kind: &str, config: Value) -> thandy_action_core::ProviderConfig {
        thandy_action_core::ProviderConfig {
            kind: kind.to_owned(),
            config,
        }
    }

    #[test]
    fn plans_clipboard_notification_and_show_result() {
        let action = action_with(vec![
            provider("show_result", json!({})),
            provider("copy_to_clipboard", json!({})),
            provider(
                "notify",
                json!({"title": "{{action}} done", "body": "{{result}}"}),
            ),
        ]);
        let result = result(ResponseBody::Json(json!({"answer": "ok"})));
        let plan = plan_outputs(&action, &result).expect("plan outputs");

        assert!(matches!(plan[0], OutputAction::ShowResult));
        assert!(
            matches!(&plan[1], OutputAction::CopyText(text) if text.contains("\"answer\": \"ok\""))
        );
        assert!(matches!(
            &plan[2],
            OutputAction::Notify { title, body } if title == "Summarize done" && body.contains("answer")
        ));
    }

    #[test]
    fn clipboard_copies_the_selected_json_value_without_quotes() {
        let action = action_with(vec![provider("copy_to_clipboard", json!({}))]);
        let result = result(ResponseBody::Json(json!("transcribed text")));
        let plan = plan_outputs(&action, &result).expect("plan clipboard");
        assert_eq!(
            plan,
            vec![OutputAction::CopyText("transcribed text".to_owned())]
        );
    }

    #[test]
    fn plans_files_with_placeholders_and_binary_bytes() {
        let action = action_with(vec![provider(
            "save_file",
            json!({"path": "/tmp/{action}-{date}.bin"}),
        )]);
        let result = result(ResponseBody::Binary(vec![1, 2, 3]));
        let plan = plan_outputs(&action, &result).expect("plan save");
        let OutputAction::SaveFile { path, bytes } = &plan[0] else {
            panic!("expected save action");
        };
        assert!(path.starts_with("/tmp/Summarize-"));
        assert!(path.ends_with(".bin"));
        assert_eq!(bytes, &vec![1, 2, 3]);
    }

    #[test]
    fn plans_action_chains_and_rejects_invalid_ids() {
        let target = Uuid::new_v4();
        let action = action_with(vec![provider("chain", json!({"action_id": target}))]);
        let result = result(ResponseBody::Text("hello".to_owned()));
        assert_eq!(
            plan_outputs(&action, &result).expect("plan chain"),
            vec![OutputAction::Chain {
                action_id: target,
                text: "hello".to_owned()
            }]
        );

        let invalid = action_with(vec![provider("chain", json!({"action_id": "nope"}))]);
        assert!(matches!(
            plan_outputs(&invalid, &result),
            Err(OutputError::InvalidConfig { .. })
        ));
    }

    #[test]
    fn rejects_unknown_outputs_and_empty_paths() {
        let result = result(ResponseBody::Text("hello".to_owned()));
        let unknown = action_with(vec![provider("teleport", json!({}))]);
        assert!(matches!(
            plan_outputs(&unknown, &result),
            Err(OutputError::Unsupported(_))
        ));
        let empty = action_with(vec![provider("save_file", json!({"path": " "}))]);
        assert!(matches!(
            plan_outputs(&empty, &result),
            Err(OutputError::InvalidConfig { .. })
        ));
    }
}
