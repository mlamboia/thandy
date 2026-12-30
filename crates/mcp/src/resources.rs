//! MCP resources: workspace documents, request schemas, history and docs.

use serde_json::{Value, json};
use thandy_api_workbench::{
    ApiBody, ApiRequest, ApiWorkspace, CollectionEntry, ExportContent, ExportPackage,
};
use thandy_storage::ExecutionRecord;

use crate::{
    domain::{collect_entries_flat, find_folder_parent, now_millis},
    service::{McpService, ServiceError, ServiceResult},
};

pub const MIME_JSON: &str = "application/json";
pub const MIME_MARKDOWN: &str = "text/markdown";
pub const MIME_PACKAGE: &str = "application/vnd.thandy.package+json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceContents {
    pub uri: String,
    pub mime_type: String,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocTopic {
    RequestDsl,
    VariablePrecedence,
    ImportFormat,
}

impl DocTopic {
    pub const ALL: &'static [Self] = &[
        Self::RequestDsl,
        Self::VariablePrecedence,
        Self::ImportFormat,
    ];

    pub fn slug(self) -> &'static str {
        match self {
            Self::RequestDsl => "request-dsl",
            Self::VariablePrecedence => "variable-precedence",
            Self::ImportFormat => "import-format",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::RequestDsl => "Request DSL",
            Self::VariablePrecedence => "Variable precedence",
            Self::ImportFormat => "Import and export format",
        }
    }

    pub fn parse(slug: &str) -> Option<Self> {
        match slug {
            "request-dsl" => Some(Self::RequestDsl),
            "variable-precedence" => Some(Self::VariablePrecedence),
            "import-format" => Some(Self::ImportFormat),
            _ => None,
        }
    }

    pub fn body(self) -> &'static str {
        match self {
            Self::RequestDsl => REQUEST_DSL_DOC,
            Self::VariablePrecedence => VARIABLE_PRECEDENCE_DOC,
            Self::ImportFormat => IMPORT_FORMAT_DOC,
        }
    }
}

pub const REQUEST_DSL_DOC: &str = r#"# Thandy request DSL

Requests are JSON-friendly definitions accepted by the MCP tools and stored in
the SQLite workspace database.

- `method` is an HTTP method such as `GET`, `POST`, `PUT`, `PATCH` or `DELETE`.
- `url` supports `{{variable}}` interpolation.
- `headers` and `query` are arrays of `{ "name", "value", "enabled", "description" }`.
- `auth` is one of `{"type":"none"}`, `{"type":"bearer","token":"..."}`,
  `{"type":"basic","username":"...","password":"..."}` or
  `{"type":"api_key","name":"X-Key","value":"...","location":"header"|"query"}`.
- `body` is one of `{"type":"none"}`, `{"type":"json","raw":"{...}"}`,
  `{"type":"text","raw":"...","content_type":"text/plain"}`,
  `{"type":"form_url_encoded","fields":[...]}`,
  `{"type":"multipart","fields":[...]}` or
  `{"type":"binary","path":"...","content_type":"..."}`.
- `json_pointer` accepts JSON Pointer (`/result/text`) and dot paths (`result.text`).
- `timeout_ms` and `max_response_bytes` bound each execution.
- `follow_redirects` defaults to `true`.

Secret vault entries are referenced as `{{secret.NAME}}`. Values are injected at
execution time and are always redacted from MCP responses.
"#;

pub const VARIABLE_PRECEDENCE_DOC: &str = r#"# Variable precedence

Thandy resolves variables from the broadest to the most specific scope:

1. Workspace/global variables.
2. The active environment of the workspace.
3. Collection variables.
4. Folder variables from the root folder down to the request's parent folder.
5. Request variables.

Later scopes override earlier scopes with the same name. Disabled variables are
ignored. Select variables keep an explicit list of options; empty names,
duplicate names and unknown select values are rejected before a request is sent.

References use `{{name}}`. Nested references are resolved recursively and cycles
are reported as errors. Runtime inputs include `input.text`, `input.clipboard`
and `secret.<NAME>`; these cannot be overridden by an absent template scope.
"#;

pub const IMPORT_FORMAT_DOC: &str = r#"# Import and export format

Thandy exports encrypted `.thandy` packages. The outer envelope starts with the
magic bytes `THANDY-API-EXPORT\0\x01\n` followed by an age passphrase-encrypted
JSON document:

```json
{
  "format": "thandy-api",
  "schema_version": 1,
  "content": { "type": "workspace", "resource": { "...": "..." } }
}
```

`content.type` is one of `workspace`, `collection`, `folder`, `request`,
`shortcut` or `shortcuts`. Imports decrypt the package with the supplied
passphrase, validate the envelope and regenerate entity identifiers so imported
resources never collide with existing workspaces, collections, folders,
requests or shortcuts. Collections, folders and requests can be imported into
an explicit target workspace, collection and folder.

Postman Collection v2.1 and Environment JSON are also supported by the desktop
import/export flow. Scripts/events are preserved as metadata but never executed.
"#;

pub fn list_resources() -> Vec<Value> {
    let mut resources = Vec::new();
    for topic in DocTopic::ALL {
        resources.push(json!({
            "uri": format!("thandy://docs/{}", topic.slug()),
            "name": topic.title(),
            "description": format!("Thandy documentation: {}", topic.title()),
            "mimeType": MIME_MARKDOWN
        }));
    }
    resources
}

pub fn list_resource_templates() -> Vec<Value> {
    vec![
        json!({
            "uriTemplate": "thandy://workspace/{id}",
            "name": "Workspace document",
            "description": "A workspace with its variables, environments and collections.",
            "mimeType": MIME_JSON
        }),
        json!({
            "uriTemplate": "thandy://collection/{id}",
            "name": "Collection document",
            "description": "A collection with its folders, requests and scope variables.",
            "mimeType": MIME_JSON
        }),
        json!({
            "uriTemplate": "thandy://folder/{id}",
            "name": "Folder document",
            "description": "A folder with nested entries and scope variables.",
            "mimeType": MIME_JSON
        }),
        json!({
            "uriTemplate": "thandy://request/{id}",
            "name": "Request document",
            "description": "A request with its scope path and redacted values.",
            "mimeType": MIME_JSON
        }),
        json!({
            "uriTemplate": "thandy://request/{id}/schema",
            "name": "Request schema",
            "description": "Example request body and response shape for a request.",
            "mimeType": MIME_JSON
        }),
        json!({
            "uriTemplate": "thandy://history/{id}",
            "name": "History record",
            "description": "One redacted execution history record.",
            "mimeType": MIME_JSON
        }),
        json!({
            "uriTemplate": "thandy://execution/{id}",
            "name": "Execution record",
            "description": "One redacted execution record (alias of history).",
            "mimeType": MIME_JSON
        }),
        json!({
            "uriTemplate": "thandy://workspace/{id}/package",
            "name": "Redacted workspace package",
            "description": "Workspace package envelope with secret values redacted.",
            "mimeType": MIME_PACKAGE
        }),
    ]
}

pub fn read_resource(service: &McpService, uri: &str) -> ServiceResult<ResourceContents> {
    if let Some(rest) = uri.strip_prefix("thandy://docs/") {
        let topic = DocTopic::parse(rest).ok_or_else(|| {
            ServiceError::NotFound(format!("documentation topic '{rest}' not found"))
        })?;
        return Ok(ResourceContents {
            uri: uri.to_owned(),
            mime_type: MIME_MARKDOWN.to_owned(),
            text: topic.body().to_owned(),
        });
    }
    if let Some(rest) = uri.strip_prefix("thandy://workspace/") {
        if let Some(id) = rest.strip_suffix("/package") {
            let id = parse_uuid(id)?;
            let state = service.workspace_state()?;
            let workspace = state
                .workspace(Some(id))
                .map_err(ServiceError::NotFound)?
                .clone();
            let mut value =
                serde_json::to_value(ExportPackage::new(ExportContent::Workspace(workspace)))?;
            service.redactor(Some(&state)).redact_value(&mut value);
            return Ok(json_resource(uri, MIME_PACKAGE, &value));
        }
        let id = if rest == "active" || rest == "current" {
            None
        } else {
            Some(parse_uuid(rest)?)
        };
        let state = service.workspace_state()?;
        let workspace = state.workspace(id).map_err(ServiceError::NotFound)?;
        let mut value = serde_json::to_value(workspace)?;
        service.redactor(Some(&state)).redact_value(&mut value);
        return Ok(json_resource(uri, MIME_JSON, &value));
    }
    if let Some(rest) = uri.strip_prefix("thandy://collection/") {
        let id = parse_uuid(rest)?;
        let state = service.workspace_state()?;
        let (workspace, collection) = find_collection(&state.workspaces, id)
            .ok_or_else(|| ServiceError::NotFound(format!("collection {id} not found")))?;
        let mut value = json!({
            "workspace_id": workspace.id,
            "collection": collection,
        });
        service.redactor(Some(&state)).redact_value(&mut value);
        return Ok(json_resource(uri, MIME_JSON, &value));
    }
    if let Some(rest) = uri.strip_prefix("thandy://folder/") {
        let id = parse_uuid(rest)?;
        let state = service.workspace_state()?;
        let (workspace, collection, folder) = find_folder(&state.workspaces, id)
            .ok_or_else(|| ServiceError::NotFound(format!("folder {id} not found")))?;
        let parent_path = find_folder_parent(&collection.entries, id).unwrap_or_default();
        let mut value = json!({
            "workspace_id": workspace.id,
            "collection_id": collection.id,
            "parent_path": parent_path,
            "folder": folder,
        });
        service.redactor(Some(&state)).redact_value(&mut value);
        return Ok(json_resource(uri, MIME_JSON, &value));
    }
    if let Some(rest) = uri.strip_prefix("thandy://request/") {
        if let Some(id) = rest.strip_suffix("/schema") {
            let id = parse_uuid(id)?;
            let schema = request_schema(service, id)?;
            return Ok(json_resource(uri, MIME_JSON, &schema));
        }
        let id = parse_uuid(rest)?;
        let state = service.workspace_state()?;
        let workspace = state
            .workspaces
            .iter()
            .find(|workspace| workspace.find_request(id).is_some())
            .ok_or_else(|| ServiceError::NotFound(format!("request {id} not found")))?;
        let request = workspace
            .find_request(id)
            .ok_or_else(|| ServiceError::NotFound(format!("request {id} not found")))?;
        let (collection_id, folder_path) = request_location(workspace, id)
            .ok_or_else(|| ServiceError::NotFound(format!("request {id} not found")))?;
        let mut value = json!({
            "workspace_id": workspace.id,
            "collection_id": collection_id,
            "folder_path": folder_path,
            "request": request,
        });
        service.redactor(Some(&state)).redact_value(&mut value);
        return Ok(json_resource(uri, MIME_JSON, &value));
    }
    if let Some(rest) = uri
        .strip_prefix("thandy://history/")
        .or_else(|| uri.strip_prefix("thandy://execution/"))
    {
        let id = rest.trim();
        if id.is_empty() {
            return Err(ServiceError::NotFound("execution id is missing".to_owned()));
        }
        let state = service.workspace_state()?;
        let mut value = service
            .with_storage(|storage| Ok(storage.get_execution(id)?))?
            .map(serde_json::to_value)
            .transpose()?
            .ok_or_else(|| ServiceError::NotFound(format!("execution {id} not found")))?;
        service.redactor(Some(&state)).redact_value(&mut value);
        return Ok(json_resource(uri, MIME_JSON, &value));
    }
    Err(ServiceError::NotFound(format!(
        "resource '{uri}' is not available"
    )))
}

fn json_resource(uri: &str, mime_type: &str, value: &Value) -> ResourceContents {
    ResourceContents {
        uri: uri.to_owned(),
        mime_type: mime_type.to_owned(),
        text: serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_owned()),
    }
}

fn parse_uuid(input: &str) -> ServiceResult<uuid::Uuid> {
    uuid::Uuid::parse_str(input.trim())
        .map_err(|_| ServiceError::NotFound(format!("'{input}' is not a valid resource UUID")))
}

fn find_collection(
    workspaces: &[ApiWorkspace],
    id: uuid::Uuid,
) -> Option<(&ApiWorkspace, &thandy_api_workbench::ApiCollection)> {
    workspaces.iter().find_map(|workspace| {
        workspace
            .find_collection(id)
            .map(|collection| (workspace, collection))
    })
}

fn find_folder(
    workspaces: &[ApiWorkspace],
    id: uuid::Uuid,
) -> Option<(
    &ApiWorkspace,
    &thandy_api_workbench::ApiCollection,
    &thandy_api_workbench::ApiFolder,
)> {
    workspaces.iter().find_map(|workspace| {
        workspace.collections.iter().find_map(|collection| {
            collection
                .find_folder(id)
                .map(|folder| (workspace, collection, folder))
        })
    })
}

fn request_location(
    workspace: &ApiWorkspace,
    request_id: uuid::Uuid,
) -> Option<(uuid::Uuid, Vec<uuid::Uuid>)> {
    for collection in &workspace.collections {
        for entry in &collection.entries {
            match entry {
                CollectionEntry::Request(request) if request.id == request_id => {
                    return Some((collection.id, Vec::new()));
                }
                CollectionEntry::Folder(folder) => {
                    if let Some(path) = find_request_path(folder, request_id) {
                        let mut path = path;
                        path.insert(0, folder.id);
                        return Some((collection.id, path));
                    }
                }
                _ => {}
            }
        }
    }
    None
}

fn find_request_path(
    folder: &thandy_api_workbench::ApiFolder,
    request_id: uuid::Uuid,
) -> Option<Vec<uuid::Uuid>> {
    for entry in &folder.entries {
        match entry {
            CollectionEntry::Request(request) if request.id == request_id => {
                return Some(Vec::new());
            }
            CollectionEntry::Folder(child) => {
                if let Some(mut path) = find_request_path(child, request_id) {
                    path.insert(0, child.id);
                    return Some(path);
                }
            }
            _ => {}
        }
    }
    None
}

pub fn request_schema(service: &McpService, request_id: uuid::Uuid) -> ServiceResult<Value> {
    let state = service.workspace_state()?;
    let workspace = state
        .workspaces
        .iter()
        .find(|workspace| workspace.find_request(request_id).is_some())
        .ok_or_else(|| ServiceError::NotFound(format!("request {request_id} not found")))?;
    let request = workspace
        .find_request(request_id)
        .ok_or_else(|| ServiceError::NotFound(format!("request {request_id} not found")))?;
    let redactor = service.redactor(Some(&state));
    let example_body = match &request.body {
        ApiBody::Json { raw } => {
            serde_json::from_str::<Value>(raw).unwrap_or(json!({ "__raw": raw }))
        }
        ApiBody::Text { raw, content_type } => json!({
            "content_type": content_type,
            "example": raw
        }),
        ApiBody::FormUrlEncoded { fields } => json!(
            fields
                .iter()
                .map(|field| json!({"name": field.name, "example": field.value}))
                .collect::<Vec<_>>()
        ),
        ApiBody::Multipart { fields } => json!(
            fields
                .iter()
                .map(|field| json!({
                    "name": field.name,
                    "kind": field.kind,
                    "filename": field.filename,
                    "example": field.value
                }))
                .collect::<Vec<_>>()
        ),
        ApiBody::Binary { path, content_type } => json!({
            "binary": true,
            "content_type": content_type,
            "path_hint": path
        }),
        ApiBody::None => Value::Null,
    };
    let response_shape = if let Some(pointer) = &request.json_pointer {
        json!({
            "projection": pointer,
            "description": "Response filtered by json_pointer; the selected JSON value is returned."
        })
    } else {
        json!({
            "kind": request.response_kind,
            "description": "Response decoded according to response_kind."
        })
    };
    let executions = service.with_storage(|storage| Ok(storage.list_executions(1_000)?))?;
    let latest = executions
        .into_iter()
        .filter(|record| record.action_id == request_id.to_string())
        .max_by_key(|record| record.started_at);
    let mut value = json!({
        "request_id": request_id,
        "name": request.name,
        "method": request.method,
        "url": request.url,
        "authentication": request.auth,
        "example_headers": request.headers,
        "example_query": request.query,
        "example_body": example_body,
        "response_shape": response_shape,
        "json_pointer": request.json_pointer,
        "latest_execution": latest.map(execution_summary),
        "generated_at": now_millis(),
    });
    redactor.redact_value(&mut value);
    Ok(value)
}

fn execution_summary(record: ExecutionRecord) -> Value {
    json!({
        "id": record.id,
        "state": record.state,
        "status": record.status,
        "duration_ms": record.duration_ms,
        "response_bytes": record.response_bytes,
        "started_at": record.started_at,
        "error": record.error,
    })
}

pub fn workspace_entries_summary(workspace: &ApiWorkspace) -> Value {
    let collections = workspace
        .collections
        .iter()
        .map(|collection| {
            let (folders, requests) = collect_entries_flat(&collection.entries);
            json!({
                "id": collection.id,
                "name": collection.name,
                "folders": folders.iter().map(|folder| json!({"id": folder.id, "name": folder.name})).collect::<Vec<_>>(),
                "requests": requests.iter().map(ApiRequest::summary).collect::<Vec<_>>(),
            })
        })
        .collect::<Vec<_>>();
    json!({
        "id": workspace.id,
        "name": workspace.name,
        "variables": workspace.variables,
        "environments": workspace.environments.iter().map(|environment| json!({
            "id": environment.id,
            "name": environment.name,
            "variables": environment.variables,
        })).collect::<Vec<_>>(),
        "active_environment": workspace.active_environment,
        "collections": collections,
    })
}

trait RequestSummary {
    fn summary(&self) -> Value;
}

impl RequestSummary for ApiRequest {
    fn summary(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "method": self.method,
            "url": self.url,
            "description": self.description,
            "variables": self.variables,
        })
    }
}
