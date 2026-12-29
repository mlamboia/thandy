mod export;
mod json_tree;
mod model;
mod postman;
mod variables;

pub use export::{
    ExportContent, ExportPackage, decrypt_bytes, decrypt_export, encrypt_bytes, encrypt_export,
};
pub use json_tree::{JsonKind, JsonRow, flatten, pointer_for};
pub use model::{
    ApiBody, ApiCollection, ApiEnvironment, ApiFolder, ApiKeyLocation, ApiRequest, ApiWorkspace,
    AuthConfig, CollectionEntry, KeyValue, MultipartField, Variable, VariableKind,
};
pub use postman::{
    ImportedCollection, ImportedEnvironment, PostmanError, PostmanImport, export_collection,
    export_environment, export_folder, export_globals, export_request, export_workspace,
    import_json as import_postman_json, import_value as import_postman_value,
};
pub use variables::{VariableError, effective_variables, resolve_variables};

use std::collections::BTreeMap;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use thandy_action_core::{ActionDefinition, ProviderConfig, normalize_json_pointer};
use thandy_action_engine::ExecutionInput;

#[derive(Debug, Clone)]
pub struct PreparedRequest {
    pub action: ActionDefinition,
    pub input: ExecutionInput,
}

impl ApiRequest {
    /// Convert an API request and its scoped variables into the shared HTTP engine contract.
    pub fn prepare(
        &self,
        variables: &BTreeMap<String, String>,
    ) -> Result<PreparedRequest, RequestPreparationError> {
        let auth_header = match &self.auth {
            AuthConfig::Bearer { .. } | AuthConfig::Basic { .. } => Some("authorization"),
            AuthConfig::ApiKey {
                name,
                location: ApiKeyLocation::Header,
                ..
            } => Some(name.as_str()),
            _ => None,
        };
        let auth_query = match &self.auth {
            AuthConfig::ApiKey {
                name,
                location: ApiKeyLocation::Query,
                ..
            } => Some(name.as_str()),
            _ => None,
        };
        let mut headers = self
            .headers
            .iter()
            .filter(|item| item.enabled)
            .filter(|item| !auth_header.is_some_and(|name| item.name.eq_ignore_ascii_case(name)))
            .map(|item| json!({"name": item.name, "value": item.value}))
            .collect::<Vec<_>>();
        let mut query = self
            .query
            .iter()
            .filter(|item| item.enabled)
            .filter(|item| !auth_query.is_some_and(|name| item.name == name))
            .map(|item| json!({"name": item.name, "value": item.value}))
            .collect::<Vec<_>>();

        match &self.auth {
            AuthConfig::None => {}
            AuthConfig::Bearer { token } => headers.push(json!({
                "name": "Authorization",
                "value": format!("Bearer {token}")
            })),
            AuthConfig::Basic { username, password } => {
                let username = render_variables(username, variables)?;
                let password = render_variables(password, variables)?;
                let credentials = STANDARD.encode(format!("{username}:{password}"));
                headers.push(json!({
                    "name": "Authorization",
                    "value": format!("Basic {credentials}")
                }));
            }
            AuthConfig::ApiKey {
                name,
                value,
                location,
            } => match location {
                ApiKeyLocation::Header => headers.push(json!({"name": name, "value": value})),
                ApiKeyLocation::Query => query.push(json!({"name": name, "value": value})),
            },
        }

        let body = match &self.body {
            ApiBody::None => json!({"type": "none"}),
            ApiBody::Json { raw } => {
                let value = serde_json::from_str::<Value>(raw)
                    .map_err(|error| RequestPreparationError::InvalidJsonBody(error.to_string()))?;
                json!({"type": "json", "value": value})
            }
            ApiBody::Text { raw, content_type } => json!({
                "type": "text",
                "value": raw,
                "content_type": content_type
            }),
            ApiBody::FormUrlEncoded { fields } => json!({
                "type": "form",
                "fields": fields.iter().filter(|item| item.enabled).map(|item| json!({"name": item.name, "value": item.value})).collect::<Vec<_>>()
            }),
            ApiBody::Multipart { fields } => json!({
                "type": "multipart",
                "fields": fields.iter().filter(|item| item.enabled).map(|item| json!({"name": item.name, "type": item.kind, "value": item.value, "filename": item.filename, "content_type": item.content_type})).collect::<Vec<_>>()
            }),
            ApiBody::Binary { path, content_type } => json!({
                "type": "binary",
                "path": path,
                "content_type": content_type
            }),
        };

        let mut action = ActionDefinition::new(&self.name);
        action.id = self.id;
        action.description = self.description.clone();
        action.category = "API Request".to_owned();
        action.enabled = true;
        action.trigger = ProviderConfig::new("manual");
        action.input = ProviderConfig::new("api_request");
        action.execution = ProviderConfig {
            kind: "http_request".to_owned(),
            config: json!({
                "method": self.method,
                "url": self.url,
                "headers": headers,
                "query": query,
                "body": body,
                "timeout_ms": self.timeout_ms,
                "max_response_bytes": self.max_response_bytes,
                "follow_redirects": self.follow_redirects
            }),
        };
        let json_pointer = self
            .json_pointer
            .as_deref()
            .and_then(normalize_json_pointer);
        action.response = ProviderConfig {
            kind: self.response_kind.clone(),
            config: json!({"json_pointer": json_pointer}),
        };

        let mut input = ExecutionInput::default();
        for (key, value) in variables {
            input
                .values
                .insert(key.clone(), Value::String(value.clone()));
        }

        Ok(PreparedRequest { action, input })
    }
}

fn render_variables(
    text: &str,
    variables: &BTreeMap<String, String>,
) -> Result<String, RequestPreparationError> {
    let mut result = String::with_capacity(text.len());
    let mut remainder = text;
    while let Some(start) = remainder.find("{{") {
        result.push_str(&remainder[..start]);
        let after_start = &remainder[start + 2..];
        let Some(end) = after_start.find("}}") else {
            return Err(RequestPreparationError::InvalidTemplate);
        };
        let key = after_start[..end].trim();
        let value = variables
            .get(key)
            .ok_or_else(|| RequestPreparationError::MissingVariable(key.to_owned()))?;
        result.push_str(value);
        remainder = &after_start[end + 2..];
    }
    result.push_str(remainder);
    Ok(result)
}

#[derive(Debug, thiserror::Error)]
pub enum RequestPreparationError {
    #[error("request body is not valid JSON: {0}")]
    InvalidJsonBody(String),
    #[error("request template contains an unclosed variable")]
    InvalidTemplate,
    #[error("request references missing variable '{0}'")]
    MissingVariable(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_preparation_keeps_method_body_and_auth_in_one_engine_config() {
        let mut request = ApiRequest::new("Create item");
        request.method = "POST".to_owned();
        request.url = "{{api_url}}/items".to_owned();
        request.auth = AuthConfig::Bearer {
            token: "{{token}}".to_owned(),
        };
        request
            .headers
            .push(KeyValue::new("authorization", "Bearer stale"));
        request.headers.push(KeyValue::new("X-Trace", "123"));
        request.body = ApiBody::Json {
            raw: r#"{"name":"{{input.name}}"}"#.to_owned(),
        };
        let variables = BTreeMap::from([
            ("api_url".to_owned(), "https://api.example.test".to_owned()),
            ("token".to_owned(), "secret".to_owned()),
            ("input.name".to_owned(), "new item".to_owned()),
        ]);

        let prepared = request.prepare(&variables).expect("prepare API request");
        assert_eq!(prepared.action.execution.kind, "http_request");
        assert_eq!(prepared.action.execution.config["method"], "POST");
        assert_eq!(
            prepared.action.execution.config["headers"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            prepared.action.execution.config["headers"][0]["name"],
            "X-Trace"
        );
        assert_eq!(
            prepared.action.execution.config["headers"][1]["value"],
            "Bearer {{token}}"
        );
        assert_eq!(
            prepared.action.execution.config["body"]["value"]["name"],
            "{{input.name}}"
        );
        assert_eq!(prepared.input.values["api_url"], "https://api.example.test");
    }

    #[test]
    fn api_key_auth_replaces_same_named_query_parameter() {
        let mut request = ApiRequest::new("Get item");
        request.query.push(KeyValue::new("key", "stale"));
        request.query.push(KeyValue::new("page", "2"));
        request.auth = AuthConfig::ApiKey {
            name: "key".to_owned(),
            value: "{{api_key}}".to_owned(),
            location: ApiKeyLocation::Query,
        };
        let variables = BTreeMap::from([("api_key".to_owned(), "secret".to_owned())]);

        let prepared = request
            .prepare(&variables)
            .expect("prepare API key request");
        let query = prepared.action.execution.config["query"]
            .as_array()
            .unwrap();
        assert_eq!(query.len(), 2);
        assert_eq!(query[0]["name"], "page");
        assert_eq!(query[1]["name"], "key");
        assert_eq!(query[1]["value"], "{{api_key}}");
    }

    #[test]
    fn response_filter_accepts_dot_paths_and_stays_persisted() {
        let mut request = ApiRequest::new("Transcribe");
        request.json_pointer = Some("result.text".to_owned());
        let prepared = request
            .prepare(&BTreeMap::new())
            .expect("prepare filtered request");
        assert_eq!(
            prepared.action.response.config["json_pointer"],
            "/result/text"
        );

        request.json_pointer = Some("/result/score".to_owned());
        let prepared = request
            .prepare(&BTreeMap::new())
            .expect("prepare pointer request");
        assert_eq!(
            prepared.action.response.config["json_pointer"],
            "/result/score"
        );
    }
}
