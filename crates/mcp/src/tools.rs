//! MCP tool catalog, JSON schemas and cursor pagination.
//!
//! The schemas are kept in one place and snapshot tested. The validator only
//! accepts the JSON-Schema subset used by this server, which keeps argument
//! validation strict without pulling in a schema runtime.

use std::collections::BTreeSet;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Map, Value, json};

pub const DEFAULT_PAGE_LIMIT: usize = 50;
pub const MAX_PAGE_LIMIT: usize = 500;

pub fn encode_cursor(offset: usize) -> String {
    URL_SAFE_NO_PAD.encode(format!("offset:{offset}"))
}

pub fn decode_cursor(cursor: &str) -> Result<usize, String> {
    let bytes = URL_SAFE_NO_PAD
        .decode(cursor)
        .map_err(|_| "invalid pagination cursor".to_owned())?;
    let text = String::from_utf8(bytes).map_err(|_| "invalid pagination cursor".to_owned())?;
    let offset = text
        .strip_prefix("offset:")
        .ok_or_else(|| "invalid pagination cursor".to_owned())?
        .parse::<usize>()
        .map_err(|_| "invalid pagination cursor".to_owned())?;
    Ok(offset)
}

fn string() -> Value {
    json!({"type": "string"})
}

fn boolean() -> Value {
    json!({"type": "boolean"})
}

fn object() -> Value {
    json!({"type": "object"})
}

fn string_array() -> Value {
    json!({"type": "array", "items": {"type": "string"}})
}

fn key_value_array() -> Value {
    json!({
        "type": "array",
        "items": {
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": {"type": "string", "minLength": 1},
                "value": {"type": "string"},
                "enabled": {"type": "boolean"},
                "description": {"type": "string"}
            },
            "additionalProperties": false
        }
    })
}

fn schema(required: &[&str], properties: Value) -> Value {
    let mut schema = json!({
        "type": "object",
        "properties": properties,
        "additionalProperties": false
    });
    if !required.is_empty() {
        schema["required"] = json!(required);
    }
    schema
}

fn props(entries: Vec<(&str, Value)>) -> Value {
    let mut map = Map::new();
    for (name, value) in entries {
        map.insert(name.to_owned(), value);
    }
    Value::Object(map)
}

fn pagination_props() -> Vec<(&'static str, Value)> {
    vec![
        (
            "limit",
            json!({"type": "integer", "minimum": 1, "maximum": MAX_PAGE_LIMIT}),
        ),
        ("cursor", string()),
        ("offset", json!({"type": "integer", "minimum": 0})),
    ]
}

fn request_field_props() -> Vec<(&'static str, Value)> {
    vec![
        ("description", string()),
        ("method", string()),
        ("url", string()),
        ("headers", key_value_array()),
        ("query", key_value_array()),
        ("auth", object()),
        ("body", object()),
        ("variables", json!({"type": "array", "items": object()})),
        (
            "timeout_ms",
            json!({"type": "integer", "minimum": 1, "maximum": 600000}),
        ),
        (
            "max_response_bytes",
            json!({"type": "integer", "minimum": 1, "maximum": 67108864}),
        ),
        ("response_kind", string()),
        ("json_pointer", string()),
        ("follow_redirects", boolean()),
    ]
}

fn action_field_props() -> Vec<(&'static str, Value)> {
    vec![
        ("name", json!({"type": "string", "minLength": 1})),
        ("description", string()),
        ("icon", string()),
        ("category", string()),
        ("enabled", boolean()),
        ("trigger", object()),
        ("input", object()),
        ("execution", object()),
        ("response", object()),
        ("preprocessing", json!({"type": "array", "items": object()})),
        ("outputs", json!({"type": "array", "items": object()})),
        ("request_id", string()),
        ("snapshot", boolean()),
        ("method", string()),
        ("url", string()),
        ("headers", key_value_array()),
        ("query", key_value_array()),
        ("body", object()),
        (
            "timeout_ms",
            json!({"type": "integer", "minimum": 1, "maximum": 600000}),
        ),
        (
            "max_response_bytes",
            json!({"type": "integer", "minimum": 1, "maximum": 67108864}),
        ),
        ("follow_redirects", boolean()),
        ("json_pointer", string()),
        ("response_kind", string()),
    ]
}

fn webhook_field_props() -> Vec<(&'static str, Value)> {
    vec![
        ("name", json!({"type": "string", "minLength": 1})),
        (
            "duration_hours",
            json!({"type": "integer", "minimum": 1, "maximum": 168}),
        ),
        (
            "response_status",
            json!({"type": "integer", "minimum": 100, "maximum": 599}),
        ),
        (
            "response_content_type",
            json!({"type": "string", "minLength": 1}),
        ),
        ("response_body", string()),
    ]
}

fn tool(
    name: &str,
    description: &str,
    scopes: &[&str],
    read_only: bool,
    destructive: bool,
    input_schema: Value,
) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": input_schema,
        "outputSchema": {
            "type": "object",
            "description": format!("Structured result returned by {name}.")
        },
        "annotations": {
            "title": name,
            "readOnlyHint": read_only,
            "destructiveHint": destructive,
            "idempotentHint": read_only,
            "openWorldHint": name == "request.send" || name == "request.prepare" || name == "shortcut.run" || name == "history.replay"
        },
        "_meta": {
            "thandy/scopes": scopes
        }
    })
}

pub fn required_scopes(tool: &Value) -> Vec<&str> {
    tool.get("_meta")
        .and_then(|meta| meta.get("thandy/scopes"))
        .and_then(Value::as_array)
        .map(|scopes| scopes.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

pub fn list_tools() -> Vec<Value> {
    let mut tools = Vec::new();
    let mut add = |name: &str,
                   description: &str,
                   scopes: &[&str],
                   read_only: bool,
                   destructive: bool,
                   input_schema: Value| {
        tools.push(tool(
            name,
            description,
            scopes,
            read_only,
            destructive,
            input_schema,
        ));
    };

    add(
        "workspace.list",
        "List API workspaces stored in Thandy.",
        &["read"],
        true,
        false,
        schema(&[], props(vec![])),
    );
    add(
        "workspace.get",
        "Get one workspace, including its collections and environments. Secret variable values are redacted.",
        &["read"],
        true,
        false,
        schema(&[], props(vec![("workspace_id", string())])),
    );
    add(
        "collection.list",
        "List API collections with folder and request counts.",
        &["read"],
        true,
        false,
        schema(
            &[],
            props({
                let mut entries = vec![("workspace_id", string())];
                entries.extend(pagination_props());
                entries
            }),
        ),
    );
    add(
        "folder.list",
        "List folders and requests directly inside a collection or folder.",
        &["read"],
        true,
        false,
        schema(
            &["collection_id"],
            props(vec![
                ("collection_id", string()),
                ("parent_folder_id", string()),
                ("recursive", boolean()),
            ]),
        ),
    );
    add(
        "request.list",
        "Search requests by workspace, collection, folder, method or text.",
        &["read"],
        true,
        false,
        schema(
            &[],
            props({
                let mut entries = vec![
                    ("workspace_id", string()),
                    ("collection_id", string()),
                    ("folder_id", string()),
                    ("query", string()),
                    ("method", string()),
                ];
                entries.extend(pagination_props());
                entries
            }),
        ),
    );
    add(
        "request.get",
        "Get one request with its scope path. Secret values are redacted.",
        &["read"],
        true,
        false,
        schema(&["request_id"], props(vec![("request_id", string())])),
    );
    add(
        "variable.list",
        "List variables grouped by workspace, environment, collection, folder and request scope. Secret values are redacted.",
        &["read"],
        true,
        false,
        schema(
            &[],
            props(vec![
                ("workspace_id", string()),
                ("collection_id", string()),
                ("folder_id", string()),
                ("request_id", string()),
            ]),
        ),
    );
    add(
        "variable.resolve",
        "Resolve effective variables with Thandy's precedence rules. Secret values are redacted.",
        &["read"],
        true,
        false,
        schema(
            &[],
            props(vec![
                ("workspace_id", string()),
                ("collection_id", string()),
                ("folder_id", string()),
                ("folder_path", string_array()),
                ("request_id", string()),
                (
                    "variables",
                    json!({"type": "object", "additionalProperties": {"type": ["string", "number", "boolean"]}}),
                ),
            ]),
        ),
    );
    for (name, description) in [
        (
            "history.list",
            "List recent execution history with redaction.",
        ),
        (
            "execution.list",
            "List recent executions (alias of history.list).",
        ),
    ] {
        add(
            name,
            description,
            &["read"],
            true,
            false,
            schema(
                &[],
                props({
                    let mut entries = vec![("action_id", string()), ("state", string())];
                    entries.extend(pagination_props());
                    entries
                }),
            ),
        );
    }
    for (name, description) in [
        ("history.get", "Inspect one execution record."),
        (
            "execution.get",
            "Inspect one execution record (alias of history.get).",
        ),
    ] {
        add(
            name,
            description,
            &["read"],
            true,
            false,
            schema(&["execution_id"], props(vec![("execution_id", string())])),
        );
    }
    add(
        "shortcut.list",
        "List shortcuts and their provider configuration with secrets redacted.",
        &["read"],
        true,
        false,
        schema(&[], props(vec![])),
    );
    add(
        "webhook.list",
        "List webhook endpoints and optionally their received requests.",
        &["read"],
        true,
        false,
        schema(&[], props(vec![("include_requests", boolean())])),
    );
    add(
        "settings.get",
        "Read safe application settings through a whitelist.",
        &["read"],
        true,
        false,
        schema(&[], props(vec![("key", string())])),
    );
    add(
        "response.inspect",
        "Inspect an HTTP response using status, headers, size and an optional JSON pointer projection.",
        &["read"],
        true,
        false,
        schema(
            &[],
            props(vec![
                (
                    "status",
                    json!({"type": "integer", "minimum": 0, "maximum": 999}),
                ),
                ("headers", object()),
                ("content_type", string()),
                ("body", json!({})),
                ("json_pointer", string()),
                (
                    "max_bytes",
                    json!({"type": "integer", "minimum": 64, "maximum": 262144}),
                ),
            ]),
        ),
    );
    add(
        "secret.list",
        "List secret vault entry names. Values are never returned.",
        &["read"],
        true,
        false,
        schema(&[], props(vec![])),
    );

    add(
        "workspace.create",
        "Create an API workspace and make it active.",
        &["write"],
        false,
        false,
        schema(
            &["name"],
            props(vec![("name", json!({"type": "string", "minLength": 1}))]),
        ),
    );
    add(
        "workspace.rename",
        "Rename an API workspace.",
        &["write"],
        false,
        false,
        schema(
            &["name"],
            props(vec![
                ("workspace_id", string()),
                ("name", json!({"type": "string", "minLength": 1})),
            ]),
        ),
    );
    add(
        "workspace.duplicate",
        "Duplicate a workspace with fresh entity IDs.",
        &["write"],
        false,
        false,
        schema(
            &[],
            props(vec![("workspace_id", string()), ("name", string())]),
        ),
    );
    add(
        "workspace.delete",
        "Delete a workspace. The last workspace cannot be removed.",
        &["write"],
        false,
        true,
        schema(&["workspace_id"], props(vec![("workspace_id", string())])),
    );

    add(
        "collection.create",
        "Create a collection in a workspace.",
        &["write"],
        false,
        false,
        schema(
            &["name"],
            props(vec![
                ("workspace_id", string()),
                ("name", json!({"type": "string", "minLength": 1})),
            ]),
        ),
    );
    add(
        "collection.rename",
        "Rename a collection.",
        &["write"],
        false,
        false,
        schema(
            &["collection_id", "name"],
            props(vec![
                ("collection_id", string()),
                ("name", json!({"type": "string", "minLength": 1})),
            ]),
        ),
    );
    add(
        "collection.duplicate",
        "Duplicate a collection into the same or another workspace.",
        &["write"],
        false,
        false,
        schema(
            &["collection_id"],
            props(vec![
                ("collection_id", string()),
                ("workspace_id", string()),
                ("name", string()),
            ]),
        ),
    );
    add(
        "collection.delete",
        "Recursively delete a collection and everything inside it.",
        &["write"],
        false,
        true,
        schema(&["collection_id"], props(vec![("collection_id", string())])),
    );
    add(
        "collection.move",
        "Move a collection to another workspace.",
        &["write"],
        false,
        false,
        schema(
            &["collection_id", "workspace_id"],
            props(vec![
                ("collection_id", string()),
                ("workspace_id", string()),
            ]),
        ),
    );
    add(
        "collection.reorder",
        "Move a collection to another position inside its workspace.",
        &["write"],
        false,
        false,
        schema(
            &["collection_id", "index"],
            props(vec![
                ("collection_id", string()),
                ("index", json!({"type": "integer", "minimum": 0})),
            ]),
        ),
    );

    add(
        "folder.create",
        "Create a folder inside a collection or another folder.",
        &["write"],
        false,
        false,
        schema(
            &["collection_id", "name"],
            props(vec![
                ("collection_id", string()),
                ("parent_folder_id", string()),
                ("name", json!({"type": "string", "minLength": 1})),
            ]),
        ),
    );
    add(
        "folder.rename",
        "Rename a folder.",
        &["write"],
        false,
        false,
        schema(
            &["folder_id", "name"],
            props(vec![
                ("folder_id", string()),
                ("name", json!({"type": "string", "minLength": 1})),
            ]),
        ),
    );
    add(
        "folder.duplicate",
        "Duplicate a folder and its contents.",
        &["write"],
        false,
        false,
        schema(
            &["folder_id"],
            props(vec![("folder_id", string()), ("name", string())]),
        ),
    );
    add(
        "folder.delete",
        "Recursively delete a folder and everything inside it.",
        &["write"],
        false,
        true,
        schema(&["folder_id"], props(vec![("folder_id", string())])),
    );
    add(
        "folder.move",
        "Move a folder into another collection or folder.",
        &["write"],
        false,
        false,
        schema(
            &["folder_id", "collection_id"],
            props(vec![
                ("folder_id", string()),
                ("collection_id", string()),
                ("parent_folder_id", string()),
            ]),
        ),
    );
    add(
        "folder.reorder",
        "Move a folder to another position inside its parent.",
        &["write"],
        false,
        false,
        schema(
            &["folder_id", "index"],
            props(vec![
                ("folder_id", string()),
                ("index", json!({"type": "integer", "minimum": 0})),
            ]),
        ),
    );

    add(
        "request.create",
        "Create an API request inside a collection or folder.",
        &["write"],
        false,
        false,
        schema(
            &["collection_id", "name"],
            props({
                let mut entries = vec![
                    ("collection_id", string()),
                    ("folder_id", string()),
                    ("name", json!({"type": "string", "minLength": 1})),
                ];
                entries.extend(request_field_props());
                entries
            }),
        ),
    );
    add(
        "request.update",
        "Patch fields of an API request.",
        &["write"],
        false,
        false,
        schema(
            &["request_id"],
            props({
                let mut entries = vec![("request_id", string())];
                entries.extend(request_field_props());
                entries
            }),
        ),
    );
    add(
        "request.duplicate",
        "Duplicate a request, optionally into another collection or folder.",
        &["write"],
        false,
        false,
        schema(
            &["request_id"],
            props(vec![
                ("request_id", string()),
                ("collection_id", string()),
                ("folder_id", string()),
                ("name", string()),
            ]),
        ),
    );
    add(
        "request.delete",
        "Delete an API request.",
        &["write"],
        false,
        true,
        schema(&["request_id"], props(vec![("request_id", string())])),
    );
    add(
        "request.move",
        "Move a request into another collection or folder.",
        &["write"],
        false,
        false,
        schema(
            &["request_id", "collection_id"],
            props(vec![
                ("request_id", string()),
                ("collection_id", string()),
                ("folder_id", string()),
            ]),
        ),
    );
    add(
        "request.reorder",
        "Move a request to another position inside its parent.",
        &["write"],
        false,
        false,
        schema(
            &["request_id", "index"],
            props(vec![
                ("request_id", string()),
                ("index", json!({"type": "integer", "minimum": 0})),
            ]),
        ),
    );

    add(
        "environment.create",
        "Create an environment in a workspace.",
        &["write"],
        false,
        false,
        schema(
            &["name"],
            props(vec![
                ("workspace_id", string()),
                ("name", json!({"type": "string", "minLength": 1})),
            ]),
        ),
    );
    add(
        "environment.rename",
        "Rename an environment.",
        &["write"],
        false,
        false,
        schema(
            &["environment_id", "name"],
            props(vec![
                ("environment_id", string()),
                ("name", json!({"type": "string", "minLength": 1})),
            ]),
        ),
    );
    add(
        "environment.delete",
        "Delete an environment.",
        &["write"],
        false,
        true,
        schema(
            &["environment_id"],
            props(vec![("environment_id", string())]),
        ),
    );
    add(
        "environment.select",
        "Select the active environment for a workspace, or clear it.",
        &["write"],
        false,
        false,
        schema(
            &[],
            props(vec![
                ("workspace_id", string()),
                ("environment_id", string()),
            ]),
        ),
    );

    add(
        "variable.set",
        "Create or update a variable in a workspace, environment, collection, folder or request scope.",
        &["write"],
        false,
        false,
        schema(
            &["scope", "name", "value"],
            props(vec![
                (
                    "scope",
                    json!({"type": "string", "enum": ["workspace", "global", "environment", "collection", "folder", "request"]}),
                ),
                ("target_id", string()),
                ("workspace_id", string()),
                ("environment_id", string()),
                ("collection_id", string()),
                ("folder_id", string()),
                ("request_id", string()),
                ("name", json!({"type": "string", "minLength": 1})),
                ("value", string()),
                ("secret", boolean()),
                (
                    "kind",
                    json!({"type": "string", "enum": ["text", "select"]}),
                ),
                ("options", string_array()),
                ("enabled", boolean()),
                (
                    "mode",
                    json!({"type": "string", "enum": ["create", "update"]}),
                ),
            ]),
        ),
    );
    add(
        "variable.delete",
        "Delete a variable by name or ID from a variable scope.",
        &["write"],
        false,
        true,
        schema(
            &["scope", "name"],
            props(vec![
                (
                    "scope",
                    json!({"type": "string", "enum": ["workspace", "global", "environment", "collection", "folder", "request", "vault", "secret"]}),
                ),
                ("target_id", string()),
                ("workspace_id", string()),
                ("environment_id", string()),
                ("collection_id", string()),
                ("folder_id", string()),
                ("request_id", string()),
                ("name", json!({"type": "string", "minLength": 1})),
                ("id", string()),
            ]),
        ),
    );

    add(
        "history.clear",
        "Clear execution history.",
        &["write"],
        false,
        true,
        schema(&[], props(vec![])),
    );
    add(
        "history.replay",
        "Replay a previous execution using its originating shortcut and current workspace data.",
        &["execute"],
        false,
        false,
        schema(
            &["execution_id"],
            props(vec![
                ("execution_id", string()),
                ("input_text", string()),
                ("text", string()),
                (
                    "variables",
                    json!({"type": "object", "additionalProperties": {"type": "string"}}),
                ),
                (
                    "timeout_ms",
                    json!({"type": "integer", "minimum": 1, "maximum": 600000}),
                ),
            ]),
        ),
    );

    add(
        "shortcut.create",
        "Create a shortcut and optionally link it to an API request.",
        &["write"],
        false,
        false,
        schema(
            &[],
            props({
                let mut entries = action_field_props();
                entries.push(("action", object()));
                entries
            }),
        ),
    );
    add(
        "shortcut.update",
        "Update a shortcut and optionally relink it to an API request.",
        &["write"],
        false,
        false,
        schema(
            &["shortcut_id"],
            props({
                let mut entries = vec![("shortcut_id", string())];
                entries.extend(action_field_props());
                entries.push(("action", object()));
                entries
            }),
        ),
    );
    add(
        "shortcut.delete",
        "Delete a shortcut.",
        &["write"],
        false,
        true,
        schema(&["shortcut_id"], props(vec![("shortcut_id", string())])),
    );
    add(
        "shortcut.run",
        "Execute a shortcut with the normal preprocessing, HTTP, response and output pipeline.",
        &["execute"],
        false,
        false,
        schema(
            &["shortcut_id"],
            props(vec![
                ("shortcut_id", string()),
                ("input_text", string()),
                ("text", string()),
                (
                    "variables",
                    json!({"type": "object", "additionalProperties": {"type": "string"}}),
                ),
                (
                    "timeout_ms",
                    json!({"type": "integer", "minimum": 1, "maximum": 600000}),
                ),
            ]),
        ),
    );

    add(
        "webhook.create",
        "Create a webhook endpoint with a configurable response.",
        &["webhooks"],
        false,
        false,
        schema(&["name"], props(webhook_field_props())),
    );
    add(
        "webhook.update",
        "Update a webhook endpoint.",
        &["webhooks"],
        false,
        false,
        schema(
            &["webhook_id"],
            props({
                let mut entries = vec![("webhook_id", string())];
                entries.extend(webhook_field_props());
                entries
            }),
        ),
    );
    add(
        "webhook.delete",
        "Delete a webhook endpoint and its received requests.",
        &["webhooks"],
        false,
        true,
        schema(&["webhook_id"], props(vec![("webhook_id", string())])),
    );
    add(
        "webhook.start",
        "Start a webhook endpoint for a bounded number of hours.",
        &["webhooks"],
        false,
        false,
        schema(
            &["webhook_id"],
            props(vec![
                ("webhook_id", string()),
                (
                    "duration_hours",
                    json!({"type": "integer", "minimum": 1, "maximum": 168}),
                ),
            ]),
        ),
    );
    add(
        "webhook.stop",
        "Stop a webhook endpoint.",
        &["webhooks"],
        false,
        false,
        schema(&["webhook_id"], props(vec![("webhook_id", string())])),
    );

    add(
        "export.workspace",
        "Export a workspace into an encrypted .thandy package.",
        &["export"],
        false,
        false,
        schema(
            &["passphrase"],
            props(vec![
                ("passphrase", json!({"type": "string", "minLength": 1})),
                ("workspace_id", string()),
            ]),
        ),
    );
    add(
        "export.collection",
        "Export a collection into an encrypted .thandy package.",
        &["export"],
        false,
        false,
        schema(
            &["collection_id", "passphrase"],
            props(vec![
                ("collection_id", string()),
                ("passphrase", json!({"type": "string", "minLength": 1})),
            ]),
        ),
    );
    add(
        "export.shortcuts",
        "Export all shortcuts into an encrypted .thandy package.",
        &["export"],
        false,
        false,
        schema(
            &["passphrase"],
            props(vec![(
                "passphrase",
                json!({"type": "string", "minLength": 1}),
            )]),
        ),
    );
    add(
        "import.package",
        "Decrypt and import a .thandy package. Imported IDs are regenerated.",
        &["export", "write"],
        false,
        false,
        schema(
            &["passphrase", "package_base64"],
            props(vec![
                ("passphrase", json!({"type": "string", "minLength": 1})),
                ("package_base64", string()),
                ("workspace_id", string()),
                ("collection_id", string()),
                ("folder_id", string()),
            ]),
        ),
    );

    add(
        "request.prepare",
        "Render a request with effective variables and return the HTTP action that would be sent.",
        &["execute"],
        true,
        false,
        schema(
            &["request_id"],
            props(vec![
                ("request_id", string()),
                ("input_text", string()),
                ("text", string()),
                (
                    "variables",
                    json!({"type": "object", "additionalProperties": {"type": "string"}}),
                ),
            ]),
        ),
    );
    add(
        "request.send",
        "Send a request using the normal preprocessing, auth, timeout, cancellation and response pipeline.",
        &["execute"],
        false,
        true,
        schema(
            &["request_id"],
            props(vec![
                ("request_id", string()),
                ("input_text", string()),
                ("text", string()),
                (
                    "variables",
                    json!({"type": "object", "additionalProperties": {"type": "string"}}),
                ),
                (
                    "timeout_ms",
                    json!({"type": "integer", "minimum": 1, "maximum": 600000}),
                ),
            ]),
        ),
    );

    add(
        "secret.set",
        "Store a write-only secret in the encrypted vault.",
        &["secrets:write"],
        false,
        false,
        schema(
            &["name", "value"],
            props(vec![
                ("name", json!({"type": "string", "minLength": 1})),
                ("value", json!({"type": "string", "minLength": 1})),
            ]),
        ),
    );
    add(
        "secret.delete",
        "Delete a secret from the encrypted vault.",
        &["secrets:write"],
        false,
        true,
        schema(
            &["name"],
            props(vec![("name", json!({"type": "string", "minLength": 1}))]),
        ),
    );

    tools
}

pub fn find_tool(name: &str) -> Option<Value> {
    list_tools().into_iter().find(|tool| tool["name"] == name)
}

pub fn tool_names() -> BTreeSet<String> {
    list_tools()
        .into_iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
        .collect()
}

/// Validate arguments against the subset of JSON Schema used by `list_tools`.
pub fn validate_arguments(tool_name: &str, arguments: &Value) -> Result<(), String> {
    let tool = find_tool(tool_name).ok_or_else(|| format!("unknown tool '{tool_name}'"))?;
    let schema = &tool["inputSchema"];
    let mut path = String::from("arguments");
    validate_value(schema, arguments, &mut path)
        .map_err(|message| format!("invalid arguments for {tool_name}: {message}"))
}

fn validate_value(schema: &Value, value: &Value, path: &mut String) -> Result<(), String> {
    if let Some(branches) = schema.get("anyOf").and_then(Value::as_array) {
        let mut errors = Vec::new();
        for branch in branches {
            if validate_value(branch, value, path).is_ok() {
                break;
            } else {
                errors.push("one of the expected shapes".to_owned());
            }
        }
        if errors.len() == branches.len() {
            return Err(format!("{path} does not match any allowed shape"));
        }
        return Ok(());
    }
    if let Some(branches) = schema.get("oneOf").and_then(Value::as_array) {
        let mut matched = 0;
        for branch in branches {
            if validate_value(branch, value, path).is_ok() {
                matched += 1;
            }
        }
        if matched != 1 {
            return Err(format!("{path} must match exactly one allowed shape"));
        }
        return Ok(());
    }
    if let Some(expected) = schema.get("enum").and_then(Value::as_array)
        && !expected.iter().any(|item| item == value)
    {
        return Err(format!("{path} must be one of {expected:?}"));
    }
    let Some(kind) = schema.get("type") else {
        return Ok(());
    };
    let kinds: Vec<&str> = match kind {
        Value::String(text) => vec![text.as_str()],
        Value::Array(items) => items.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    if kinds.is_empty() {
        return Ok(());
    }
    let matches_kind = kinds.iter().any(|kind| match *kind {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "null" => value.is_null(),
        _ => true,
    });
    if !matches_kind {
        return Err(format!(
            "{path} must be {} but was {}",
            kinds.join(" or "),
            json_type(value)
        ));
    }
    match value {
        Value::Object(object) => {
            if let Some(required) = schema.get("required").and_then(Value::as_array) {
                for key in required.iter().filter_map(Value::as_str) {
                    if !object.contains_key(key) {
                        return Err(format!("{path}.{key} is required"));
                    }
                }
            }
            let properties = schema.get("properties").and_then(Value::as_object);
            for (key, child) in object {
                if let Some(property_schema) = properties.and_then(|properties| properties.get(key))
                {
                    let previous = path.len();
                    path.push('.');
                    path.push_str(key);
                    validate_value(property_schema, child, path)?;
                    path.truncate(previous);
                } else if schema.get("additionalProperties").and_then(Value::as_bool) == Some(false)
                {
                    return Err(format!("{path}.{key} is not a recognised parameter"));
                } else if let Some(additional) = schema.get("additionalProperties")
                    && let Some(additional_schema) = additional.as_object()
                {
                    let previous = path.len();
                    path.push('.');
                    path.push_str(key);
                    validate_value(&Value::Object(additional_schema.clone()), child, path)?;
                    path.truncate(previous);
                }
            }
        }
        Value::Array(items) => {
            if let Some(min) = schema.get("minItems").and_then(Value::as_u64)
                && (items.len() as u64) < min
            {
                return Err(format!("{path} must contain at least {min} items"));
            }
            if let Some(max) = schema.get("maxItems").and_then(Value::as_u64)
                && (items.len() as u64) > max
            {
                return Err(format!("{path} must contain at most {max} items"));
            }
            if let Some(item_schema) = schema.get("items") {
                for (index, item) in items.iter().enumerate() {
                    let previous = path.len();
                    path.push('[');
                    path.push_str(&index.to_string());
                    path.push(']');
                    validate_value(item_schema, item, path)?;
                    path.truncate(previous);
                }
            }
        }
        Value::String(text) => {
            let length = text.chars().count() as u64;
            if let Some(min) = schema.get("minLength").and_then(Value::as_u64)
                && length < min
            {
                return Err(format!("{path} must be at least {min} characters"));
            }
            if let Some(max) = schema.get("maxLength").and_then(Value::as_u64)
                && length > max
            {
                return Err(format!("{path} must be at most {max} characters"));
            }
        }
        Value::Number(number) => {
            if let Some(minimum) = schema.get("minimum").and_then(Value::as_f64)
                && number.as_f64().is_some_and(|value| value < minimum)
            {
                return Err(format!("{path} must be >= {minimum}"));
            }
            if let Some(maximum) = schema.get("maximum").and_then(Value::as_f64)
                && number.as_f64().is_some_and(|value| value > maximum)
            {
                return Err(format!("{path} must be <= {maximum}"));
            }
        }
        _ => {}
    }
    Ok(())
}

fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(number) if number.is_i64() || number.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_names_are_unique_and_scopes_are_valid() {
        let tools = list_tools();
        let mut names = BTreeSet::new();
        for tool in &tools {
            let name = tool["name"].as_str().expect("tool name");
            assert!(names.insert(name.to_owned()), "duplicate tool {name}");
            assert!(tool["inputSchema"].is_object());
            assert!(tool["outputSchema"].is_object());
            let scopes = required_scopes(tool);
            assert!(!scopes.is_empty());
            for scope in scopes {
                assert!(crate::security::SCOPES.contains(&scope), "{name}: {scope}");
            }
        }
        assert!(names.contains("request.send"));
        assert!(names.contains("workspace.delete"));
        assert!(names.contains("environment.select"));
    }

    #[test]
    fn schemas_snapshot_matches() {
        let rendered = serde_json::to_string_pretty(&list_tools()).expect("serialize tools");
        let expected = include_str!("../tests/snapshots/tools_list.json");
        assert_eq!(rendered.trim(), expected.trim());
    }

    #[test]
    fn argument_validation_rejects_unknown_and_missing_parameters() {
        assert!(validate_arguments("workspace.list", &json!({})).is_ok());
        let error = validate_arguments("workspace.create", &json!({})).expect_err("missing name");
        assert!(error.contains("name"));
        let error = validate_arguments("workspace.create", &json!({"name": "x", "extra": true}))
            .expect_err("unknown field");
        assert!(error.contains("not a recognised"));
        assert!(validate_arguments("request.send", &json!({"request_id": "abc"})).is_ok());
        assert!(validate_arguments("request.send", &json!({"request_id": 42})).is_err());
        assert!(
            validate_arguments(
                "variable.set",
                &json!({"scope": "workspace", "name": "x", "value": "y"})
            )
            .is_ok()
        );
        assert!(
            validate_arguments(
                "variable.set",
                &json!({"scope": "root", "name": "x", "value": "y"})
            )
            .is_err()
        );
    }

    #[test]
    fn cursors_round_trip_and_reject_garbage() {
        let cursor = encode_cursor(42);
        assert_eq!(decode_cursor(&cursor).unwrap(), 42);
        assert!(decode_cursor("not-a-cursor!").is_err());
        assert!(decode_cursor(&URL_SAFE_NO_PAD.encode("offset:abc")).is_err());
    }
}
