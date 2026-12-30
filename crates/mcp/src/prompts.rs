//! MCP prompt templates. Prompts only read redacted project data and never
//! reveal secret values.

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};

use crate::{
    domain::{collect_entries_flat, now_millis},
    resources::{request_schema, workspace_entries_summary},
    service::{McpService, ServiceError, ServiceResult},
};

#[derive(Debug, Clone)]
pub struct PromptResult {
    pub description: String,
    pub messages: Vec<Value>,
}

pub fn list_prompts() -> Vec<Value> {
    vec![
        json!({
            "name": "debug-failed-request",
            "title": "Debug failed request",
            "description": "Inspect an execution and its request snapshot, then propose a concrete fix.",
            "arguments": [
                {"name": "execution_id", "description": "Execution/history record ID", "required": true},
                {"name": "request_id", "description": "Optional request ID override", "required": false}
            ]
        }),
        json!({
            "name": "document-endpoint",
            "title": "Document endpoint",
            "description": "Generate Markdown documentation for an API request and its latest response metadata.",
            "arguments": [
                {"name": "request_id", "description": "API request ID", "required": true}
            ]
        }),
        json!({
            "name": "generate-tests",
            "title": "Generate tests",
            "description": "Derive happy-path and error-path test cases from a request definition.",
            "arguments": [
                {"name": "request_id", "description": "API request ID", "required": true}
            ]
        }),
        json!({
            "name": "migrate-collection",
            "title": "Migrate collection",
            "description": "Transform an imported collection into Thandy variables and environments.",
            "arguments": [
                {"name": "collection_id", "description": "Collection ID to migrate", "required": true}
            ]
        }),
        json!({
            "name": "review-secrets",
            "title": "Review secrets",
            "description": "Find secret names that are referenced but not defined, without revealing values.",
            "arguments": [
                {"name": "workspace_id", "description": "Optional workspace ID", "required": false}
            ]
        }),
    ]
}

pub fn get_prompt(
    service: &McpService,
    name: &str,
    arguments: &Value,
) -> ServiceResult<PromptResult> {
    let args = arguments.as_object().cloned().unwrap_or_default();
    let result = match name {
        "debug-failed-request" => debug_failed_request(service, &args)?,
        "document-endpoint" => document_endpoint(service, &args)?,
        "generate-tests" => generate_tests(service, &args)?,
        "migrate-collection" => migrate_collection(service, &args)?,
        "review-secrets" => review_secrets(service, &args)?,
        other => {
            return Err(ServiceError::NotFound(format!(
                "prompt '{other}' was not found"
            )));
        }
    };
    Ok(result)
}

fn required_argument<'a>(args: &'a Map<String, Value>, name: &str) -> ServiceResult<&'a str> {
    args.get(name)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            ServiceError::InvalidParams(format!("missing required prompt argument '{name}'"))
        })
}

fn text_result(description: &str, text: String) -> PromptResult {
    PromptResult {
        description: description.to_owned(),
        messages: vec![json!({
            "role": "user",
            "content": {
                "type": "text",
                "text": text
            }
        })],
    }
}

fn debug_failed_request(
    service: &McpService,
    args: &Map<String, Value>,
) -> ServiceResult<PromptResult> {
    let execution_id = required_argument(args, "execution_id")?;
    let record = service
        .with_storage(|storage| Ok(storage.get_execution(execution_id)?))?
        .ok_or_else(|| ServiceError::NotFound(format!("execution {execution_id} not found")))?;
    let state = service.workspace_state()?;
    let redactor = service.redactor(Some(&state));

    let request_id = args
        .get("request_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            uuid::Uuid::parse_str(&record.action_id)
                .ok()
                .map(|id| id.to_string())
        });
    let mut request_value = Value::Null;
    if let Some(id) = &request_id
        && let Ok(uuid) = uuid::Uuid::parse_str(id)
        && let Some((workspace, collection_id, folder_path)) = state.find_request_workspace(uuid)
        && let Some(request) = workspace.find_request(uuid)
    {
        let mut value = json!({
            "workspace_id": workspace.id,
            "collection_id": collection_id,
            "folder_path": folder_path,
            "request": request,
        });
        redactor.redact_value(&mut value);
        request_value = value;
    }

    let mut execution = serde_json::to_value(&record)?;
    redactor.redact_value(&mut execution);
    let context = json!({
        "execution": execution,
        "request": request_value,
    });
    let mut context_text = serde_json::to_string_pretty(&context)?;
    context_text = redactor.redact_text(&context_text);
    let prompt = format!(
        "Debug this Thandy API execution.\n\n\
         Redacted context:\n```json\n{context_text}\n```\n\n\
         Compare the execution metadata with the request definition (method, URL, \
         variables, auth, headers, body, timeout, redirect setting and JSON pointer). \
         Identify the most likely cause, list the exact redacted changes to apply, \
         and include a verification step. Do not invent secret values; reference \
         vault entries as {{{{secret.NAME}}}} instead."
    );
    Ok(text_result(
        "Inspect an execution, compare request snapshots and propose a fix.",
        prompt,
    ))
}

fn load_request_context(service: &McpService, request_id: &str) -> ServiceResult<(Value, Value)> {
    let uuid = uuid::Uuid::parse_str(request_id.trim()).map_err(|_| {
        ServiceError::InvalidParams(format!("'{request_id}' is not a valid request UUID"))
    })?;
    let state = service.workspace_state()?;
    let redactor = service.redactor(Some(&state));
    let (workspace, collection_id, folder_path) = state
        .find_request_workspace(uuid)
        .ok_or_else(|| ServiceError::NotFound(format!("request {uuid} not found")))?;
    let request = workspace
        .find_request(uuid)
        .ok_or_else(|| ServiceError::NotFound(format!("request {uuid} not found")))?;
    let mut request_value = json!({
        "workspace_id": workspace.id,
        "collection_id": collection_id,
        "folder_path": folder_path,
        "request": request,
    });
    redactor.redact_value(&mut request_value);
    let mut schema = request_schema(service, uuid)?;
    redactor.redact_value(&mut schema);
    Ok((request_value, schema))
}

fn document_endpoint(
    service: &McpService,
    args: &Map<String, Value>,
) -> ServiceResult<PromptResult> {
    let request_id = required_argument(args, "request_id")?;
    let (request_value, schema) = load_request_context(service, request_id)?;
    let mut context = json!({
        "request": request_value,
        "schema": schema,
    });
    let redactor = service.current_redactor();
    redactor.redact_value(&mut context);
    let context_text = redactor.redact_text(&serde_json::to_string_pretty(&context)?);
    let prompt = format!(
        "Write Markdown documentation for this Thandy API endpoint.\n\n\
         Redacted request and response shape:\n```json\n{context_text}\n```\n\n\
         Include title, method and path, description, authentication requirements, \
         all path/query/header/body parameters, variable scopes, a curl example \
         with placeholders, response fields, and error cases. Never include secret \
         values; use {{{{secret.NAME}}}} placeholders."
    );
    Ok(text_result(
        "Generate Markdown documentation from a request and its latest response.",
        prompt,
    ))
}

fn generate_tests(service: &McpService, args: &Map<String, Value>) -> ServiceResult<PromptResult> {
    let request_id = required_argument(args, "request_id")?;
    let (request_value, schema) = load_request_context(service, request_id)?;
    let mut context = json!({
        "request": request_value,
        "schema": schema,
    });
    let redactor = service.current_redactor();
    redactor.redact_value(&mut context);
    let context_text = redactor.redact_text(&serde_json::to_string_pretty(&context)?);
    let prompt = format!(
        "Derive a test plan for this Thandy request with happy-path and error-path \
         cases.\n\nRedacted request definition:\n```json\n{context_text}\n```\n\n\
         Include authentication/auth failure, validation failures (missing required \
         fields, malformed values), not-found, rate limiting and server errors. \
         Suggest concrete assertions for status code, headers and JSON pointer \
         projections. Reference secrets as {{{{secret.NAME}}}} only."
    );
    Ok(text_result(
        "Derive happy-path and error-path tests from a request.",
        prompt,
    ))
}

fn migrate_collection(
    service: &McpService,
    args: &Map<String, Value>,
) -> ServiceResult<PromptResult> {
    let collection_id = required_argument(args, "collection_id")?;
    let uuid = uuid::Uuid::parse_str(collection_id.trim()).map_err(|_| {
        ServiceError::InvalidParams(format!("'{collection_id}' is not a valid collection UUID"))
    })?;
    let state = service.workspace_state()?;
    let redactor = service.redactor(Some(&state));
    let (workspace, collection) = state
        .workspaces
        .iter()
        .find_map(|workspace| {
            workspace
                .find_collection(uuid)
                .map(|collection| (workspace, collection))
        })
        .ok_or_else(|| ServiceError::NotFound(format!("collection {uuid} not found")))?;
    let (folders, requests) = collect_entries_flat(&collection.entries);
    let mut summary = json!({
        "workspace_id": workspace.id,
        "workspace_variables": workspace.variables,
        "environments": workspace.environments,
        "active_environment": workspace.active_environment,
        "collection": {
            "id": collection.id,
            "name": collection.name,
            "variables": collection.variables,
            "folders": folders.iter().map(|folder| json!({"id": folder.id, "name": folder.name, "variables": folder.variables})).collect::<Vec<_>>(),
            "requests": requests.iter().map(|request| json!({
                "id": request.id,
                "name": request.name,
                "method": request.method,
                "url": request.url,
                "headers": request.headers,
                "query": request.query,
                "body": request.body,
                "auth": request.auth,
                "variables": request.variables,
                "description": request.description,
            })).collect::<Vec<_>>(),
        },
        "workspace_summary": workspace_entries_summary(workspace),
    });
    redactor.redact_value(&mut summary);
    let summary_text = redactor.redact_text(&serde_json::to_string_pretty(&summary)?);
    let prompt = format!(
        "Create a migration plan that turns this imported collection into Thandy \
         variables and environments.\n\nRedacted collection:\n```json\n{summary_text}\n```\n\n\
         Group environment-specific values such as hosts, ports, credentials and \
         tenant names into environments; hoist stable values to workspace scope; \
         preserve request-specific overrides. Return concrete `variable.set`, \
         `environment.create` and `request.update` calls using IDs where possible, \
         and mark secrets write-only with {{{{secret.NAME}}}} references."
    );
    Ok(text_result(
        "Transform an imported collection into Thandy variables and environments.",
        prompt,
    ))
}

fn review_secrets(service: &McpService, args: &Map<String, Value>) -> ServiceResult<PromptResult> {
    let workspace_id = args
        .get("workspace_id")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty());
    let state = service.workspace_state()?;
    let redactor = service.redactor(Some(&state));
    let workspace_filter = match workspace_id {
        Some(id) => Some(uuid::Uuid::parse_str(id.trim()).map_err(|_| {
            ServiceError::InvalidParams(format!("'{id}' is not a valid workspace UUID"))
        })?),
        None => None,
    };
    if let Some(id) = workspace_filter
        && !state.workspaces.iter().any(|workspace| workspace.id == id)
    {
        return Err(ServiceError::NotFound(format!("workspace {id} not found")));
    }

    let vault_names: BTreeSet<String> = service.secret_names()?.into_iter().collect();
    let mut defined_names: BTreeSet<String> = vault_names.clone();
    let mut referenced: BTreeSet<String> = BTreeSet::new();
    let mut workspace_summaries = Vec::new();

    for workspace in &state.workspaces {
        if workspace_filter.is_some_and(|id| id != workspace.id) {
            continue;
        }
        collect_secret_variables(&workspace.variables, &mut defined_names);
        for environment in &workspace.environments {
            collect_secret_variables(&environment.variables, &mut defined_names);
        }
        for collection in &workspace.collections {
            collect_secret_variables(&collection.variables, &mut defined_names);
            let (folders, requests) = collect_entries_flat(&collection.entries);
            for folder in &folders {
                collect_secret_variables(&folder.variables, &mut defined_names);
            }
            for request in &requests {
                collect_secret_variables(&request.variables, &mut defined_names);
            }
        }
        scan_references(&serde_json::to_value(workspace)?, &mut referenced);
        let mut summary = workspace_entries_summary(workspace);
        redactor.redact_value(&mut summary);
        workspace_summaries.push(summary);
    }
    let defined_without_vault: BTreeSet<String> = defined_names
        .iter()
        .filter(|name| !vault_names.contains(*name))
        .cloned()
        .collect();
    let missing: Vec<&String> = referenced
        .iter()
        .filter(|name| !defined_names.contains(*name))
        .collect();
    let unused_vault: Vec<&String> = vault_names
        .iter()
        .filter(|name| !referenced.contains(*name))
        .collect();
    let report = json!({
        "generated_at": now_millis(),
        "workspaces_reviewed": workspace_summaries.len(),
        "vault_secret_names": vault_names,
        "defined_secret_variable_names": defined_without_vault,
        "referenced_secret_names": referenced,
        "missing_secret_names": missing,
        "unused_vault_secret_names": unused_vault,
    });
    let report_text = serde_json::to_string_pretty(&report)?;
    let workspace_text = serde_json::to_string_pretty(&workspace_summaries)?;
    let prompt = format!(
        "Review the secret usage in this Thandy workspace without revealing values.\n\n\
         Secret report:\n```json\n{report_text}\n```\n\n\
         Redacted workspace structure:\n```json\n{workspace_text}\n```\n\n\
         List every referenced secret that is not defined, explain which requests \
         are affected, and propose `secret.set` calls with placeholder values. \
         Also mention unused vault entries that could be removed. Never print or \
         guess real secret values."
    );
    Ok(text_result(
        "Find secret names that are referenced but not defined, without revealing values.",
        prompt,
    ))
}

fn collect_secret_variables(
    variables: &[thandy_api_workbench::Variable],
    destination: &mut BTreeSet<String>,
) {
    for variable in variables.iter().filter(|variable| variable.secret) {
        let name = variable.name.trim();
        if !name.is_empty() {
            destination.insert(name.to_owned());
        }
    }
}

fn scan_references(value: &Value, destination: &mut BTreeSet<String>) {
    match value {
        Value::String(text) => extract_secret_references(text, destination),
        Value::Array(items) => {
            for item in items {
                scan_references(item, destination);
            }
        }
        Value::Object(object) => {
            for child in object.values() {
                scan_references(child, destination);
            }
        }
        _ => {}
    }
}

fn extract_secret_references(text: &str, destination: &mut BTreeSet<String>) {
    let mut remainder = text;
    while let Some(start) = remainder.find("{{") {
        let after_start = &remainder[start + 2..];
        let Some(end) = after_start.find("}}") else {
            break;
        };
        let name = after_start[..end].trim();
        if let Some(secret) = name.strip_prefix("secret.") {
            let secret = secret.trim();
            if !secret.is_empty() {
                destination.insert(secret.to_owned());
            }
        }
        remainder = &after_start[end + 2..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_catalog_has_required_arguments() {
        let prompts = list_prompts();
        assert_eq!(prompts.len(), 5);
        for prompt in prompts {
            assert!(prompt["name"].is_string());
            assert!(prompt["description"].is_string());
            assert!(prompt["arguments"].is_array());
        }
    }

    #[test]
    fn secret_reference_scanner_finds_nested_templates() {
        let mut found = BTreeSet::new();
        scan_references(
            &json!({
                "headers": [{"value": "{{secret.API_KEY}}"}],
                "nested": "{{secret.OTHER}} {{not.secret}}"
            }),
            &mut found,
        );
        assert!(found.contains("API_KEY"));
        assert!(found.contains("OTHER"));
        assert_eq!(found.len(), 2);
    }
}
