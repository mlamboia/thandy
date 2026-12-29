use std::collections::BTreeMap;

use serde_json::{Map, Value, json};
use thiserror::Error;
use uuid::Uuid;

use crate::{
    ApiBody, ApiCollection, ApiEnvironment, ApiFolder, ApiKeyLocation, ApiRequest, ApiWorkspace,
    AuthConfig, CollectionEntry, KeyValue, MultipartField, Variable, VariableKind,
};

const COLLECTION_SCHEMA: &str =
    "https://schema.getpostman.com/json/collection/v2.1.0/collection.json";

/// Result of reading a Postman Collection, Environment, Globals or Data Dump
/// document. Unsupported Postman details are reported as warnings while all
/// supported request data is preserved.
#[derive(Debug, Clone, PartialEq)]
pub enum PostmanImport {
    Collection(ImportedCollection),
    Environment(ImportedEnvironment),
    Bundle {
        collections: Vec<ImportedCollection>,
        environments: Vec<ImportedEnvironment>,
        warnings: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ImportedCollection {
    pub collection: ApiCollection,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ImportedEnvironment {
    pub name: String,
    pub variables: Vec<Variable>,
    /// `true` for a Postman Globals document. Thandy stores globals as an
    /// environment so they can be enabled, edited or disabled as a group.
    pub globals: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Error)]
pub enum PostmanError {
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("this JSON file is not a Postman collection, environment, or data dump")]
    NotPostman,
}

/// Export the whole workspace as a Postman collection. Each Thandy collection
/// becomes a top-level folder so no requests are lost; export a single
/// collection when you want that collection itself as the Postman collection.
pub fn export_workspace(workspace: &ApiWorkspace) -> Value {
    let items = workspace
        .collections
        .iter()
        .map(export_collection_as_folder)
        .collect();
    collection_document(
        &workspace.name,
        workspace.id,
        &workspace.variables,
        items,
        None,
    )
}

pub fn export_collection(collection: &ApiCollection) -> Value {
    collection_document(
        &collection.name,
        collection.id,
        &collection.variables,
        export_entries(&collection.entries),
        collection.postman_extra.as_ref(),
    )
}

/// Export a folder as a collection containing the folder's requests directly.
pub fn export_folder(folder: &ApiFolder) -> Value {
    let mut extra = folder.postman_extra.as_ref().cloned();
    if let Some(Value::Object(map)) = extra.as_mut()
        && let Some(description) = map.remove("_info_description")
        && !map.contains_key("description")
    {
        map.insert("description".to_owned(), description);
    }
    collection_document(
        &folder.name,
        folder.id,
        &folder.variables,
        export_entries(&folder.entries),
        extra.as_ref(),
    )
}

/// Export a single request as a minimal Postman collection. Request-level
/// variables are also placed on the collection so Postman can resolve them.
pub fn export_request(request: &ApiRequest) -> Value {
    collection_document(
        &request.name,
        request.id,
        &request.variables,
        vec![export_request_item(request)],
        None,
    )
}

pub fn export_environment(environment: &ApiEnvironment) -> Value {
    environment_document(&environment.name, environment.id, &environment.variables)
}

pub fn export_globals(name: &str, variables: &[Variable]) -> Value {
    let mut document = environment_document(name, Uuid::new_v4(), variables);
    if let Some(object) = document.as_object_mut() {
        object.insert(
            "_postman_variable_scope".to_owned(),
            Value::String("globals".to_owned()),
        );
    }
    document
}

fn environment_document(name: &str, id: Uuid, variables: &[Variable]) -> Value {
    json!({
        "id": id.to_string(),
        "name": name,
        "values": variables.iter().map(export_environment_variable).collect::<Vec<_>>(),
        "_postman_variable_scope": "environment",
        "_postman_exported_using": format!("Thandy/{}", env!("CARGO_PKG_VERSION")),
    })
}

fn collection_document(
    name: &str,
    id: Uuid,
    variables: &[Variable],
    items: Vec<Value>,
    extra: Option<&Value>,
) -> Value {
    let mut info = Map::new();
    info.insert("_postman_id".to_owned(), Value::String(id.to_string()));
    info.insert("name".to_owned(), Value::String(name.to_owned()));
    info.insert(
        "schema".to_owned(),
        Value::String(COLLECTION_SCHEMA.to_owned()),
    );
    if let Some(description) = extra
        .and_then(Value::as_object)
        .and_then(|object| object.get("_info_description"))
    {
        info.insert("description".to_owned(), description.clone());
    }
    let mut root = Map::new();
    root.insert("info".to_owned(), Value::Object(info));
    root.insert("item".to_owned(), Value::Array(items));
    if !variables.is_empty() {
        root.insert(
            "variable".to_owned(),
            Value::Array(variables.iter().map(export_collection_variable).collect()),
        );
    }
    merge_extra(
        &mut root,
        extra,
        &["info", "item", "variable", "_info_description"],
    );
    Value::Object(root)
}

fn export_collection_as_folder(collection: &ApiCollection) -> Value {
    let mut folder = Map::new();
    folder.insert("name".to_owned(), Value::String(collection.name.clone()));
    if !collection.variables.is_empty() {
        folder.insert(
            "variable".to_owned(),
            Value::Array(
                collection
                    .variables
                    .iter()
                    .map(export_collection_variable)
                    .collect(),
            ),
        );
    }
    folder.insert(
        "item".to_owned(),
        Value::Array(export_entries(&collection.entries)),
    );
    if let Some(extra) = collection.postman_extra.as_ref().and_then(Value::as_object)
        && let Some(description) = extra.get("_info_description")
        && !extra.contains_key("description")
    {
        folder.insert("description".to_owned(), description.clone());
    }
    merge_extra(
        &mut folder,
        collection.postman_extra.as_ref(),
        &["name", "item", "variable", "_info_description"],
    );
    Value::Object(folder)
}

fn export_entries(entries: &[CollectionEntry]) -> Vec<Value> {
    entries
        .iter()
        .map(|entry| match entry {
            CollectionEntry::Folder(folder) => export_folder_item(folder),
            CollectionEntry::Request(request) => export_request_item(request),
        })
        .collect()
}

fn export_folder_item(folder: &ApiFolder) -> Value {
    let mut item = Map::new();
    item.insert("name".to_owned(), Value::String(folder.name.clone()));
    if !folder.variables.is_empty() {
        item.insert(
            "variable".to_owned(),
            Value::Array(
                folder
                    .variables
                    .iter()
                    .map(export_collection_variable)
                    .collect(),
            ),
        );
    }
    item.insert(
        "item".to_owned(),
        Value::Array(export_entries(&folder.entries)),
    );
    merge_extra(
        &mut item,
        folder.postman_extra.as_ref(),
        &["name", "item", "variable"],
    );
    Value::Object(item)
}

fn export_request_item(request: &ApiRequest) -> Value {
    let mut request_object = Map::new();
    request_object.insert(
        "method".to_owned(),
        Value::String(request.method.to_ascii_uppercase()),
    );
    request_object.insert("header".to_owned(), Value::Array(export_headers(request)));
    request_object.insert("url".to_owned(), export_url(request));
    if !request.description.is_empty() {
        request_object.insert(
            "description".to_owned(),
            Value::String(request.description.clone()),
        );
    }
    request_object.insert("auth".to_owned(), export_auth(&request.auth));
    if let Some(body) = export_body(&request.body) {
        request_object.insert("body".to_owned(), body);
    }
    merge_extra(
        &mut request_object,
        request
            .postman_extra
            .as_ref()
            .and_then(|extra| extra.get("request")),
        &["method", "header", "url", "auth", "body", "description"],
    );

    let mut item = Map::new();
    item.insert("name".to_owned(), Value::String(request.name.clone()));
    item.insert("request".to_owned(), Value::Object(request_object));
    item.insert("_thandy".to_owned(), request_thandy_meta(request));
    merge_extra(
        &mut item,
        request
            .postman_extra
            .as_ref()
            .and_then(|extra| extra.get("item")),
        &["name", "request", "_thandy"],
    );
    Value::Object(item)
}

fn request_thandy_meta(request: &ApiRequest) -> Value {
    json!({
        "schema": 1,
        "variables": serde_json::to_value(&request.variables).unwrap_or_else(|_| json!([])),
        "timeout_ms": request.timeout_ms,
        "max_response_bytes": request.max_response_bytes,
        "response_kind": request.response_kind,
        "json_pointer": request.json_pointer,
        "follow_redirects": request.follow_redirects,
    })
}

fn export_headers(request: &ApiRequest) -> Vec<Value> {
    let mut headers: Vec<Value> = request
        .headers
        .iter()
        .map(|header| {
            let mut item = Map::new();
            item.insert("key".to_owned(), Value::String(header.name.clone()));
            item.insert("value".to_owned(), Value::String(header.value.clone()));
            item.insert("type".to_owned(), Value::String("text".to_owned()));
            if !header.enabled {
                item.insert("disabled".to_owned(), Value::Bool(true));
            }
            if !header.description.is_empty() {
                item.insert(
                    "description".to_owned(),
                    Value::String(header.description.clone()),
                );
            }
            Value::Object(item)
        })
        .collect();
    let has_content_type = request
        .headers
        .iter()
        .any(|header| header.name.eq_ignore_ascii_case("content-type"));
    if !has_content_type {
        let content_type = match &request.body {
            ApiBody::Json { .. } => Some("application/json".to_owned()),
            ApiBody::Text { content_type, .. } => Some(content_type.clone()),
            ApiBody::FormUrlEncoded { .. } => Some("application/x-www-form-urlencoded".to_owned()),
            ApiBody::Multipart { .. } => Some("multipart/form-data".to_owned()),
            ApiBody::Binary {
                content_type: content_type @ Some(_),
                ..
            } => content_type.clone(),
            _ => None,
        };
        if let Some(content_type) = content_type.filter(|value| !value.trim().is_empty()) {
            headers.push(json!({
                "key": "Content-Type",
                "value": content_type,
                "type": "text"
            }));
        }
    }
    headers
}

fn export_url(request: &ApiRequest) -> Value {
    let (base, embedded_query) = split_url_query(&request.url);
    let mut query = embedded_query
        .as_deref()
        .map(parse_query_string)
        .unwrap_or_default();
    query.extend(request.query.iter().cloned());
    let raw = append_query(&base, &query);

    let mut url = Map::new();
    url.insert("raw".to_owned(), Value::String(raw.clone()));
    let without_fragment = raw.split('#').next().unwrap_or(&raw);
    let (before_query, _) = without_fragment
        .split_once('?')
        .unwrap_or((without_fragment, ""));
    if let Some((protocol, rest)) = before_query.split_once("://") {
        url.insert("protocol".to_owned(), Value::String(protocol.to_owned()));
        let (authority, path) = match rest.split_once('/') {
            Some((authority, path)) => (authority, Some(path)),
            None => (rest, None),
        };
        let (host, port) = split_authority(authority);
        if !host.is_empty() {
            url.insert("host".to_owned(), Value::Array(host_parts(host)));
        }
        if let Some(port) = port {
            url.insert("port".to_owned(), Value::String(port.to_owned()));
        }
        url.insert("path".to_owned(), Value::Array(path_parts(path)));
    } else if !before_query.is_empty() && !before_query.contains("://") {
        // Scheme-less URLs such as `{{baseUrl}}/v1/users` or
        // `localhost:3000/users` are common when a variable holds the origin.
        let (authority, path) = match before_query.split_once('/') {
            Some((authority, path)) => (authority, Some(path)),
            None => (before_query, None),
        };
        if authority.starts_with("{{") || authority.contains('.') || authority.contains(':') {
            let (host, port) = split_authority(authority);
            if !host.is_empty() {
                url.insert("host".to_owned(), Value::Array(host_parts(host)));
            }
            if let Some(port) = port {
                url.insert("port".to_owned(), Value::String(port.to_owned()));
            }
            url.insert("path".to_owned(), Value::Array(path_parts(path)));
        } else {
            url.insert(
                "path".to_owned(),
                Value::Array(path_parts(Some(before_query))),
            );
        }
    }
    if let Some((_, fragment)) = raw.split_once('#') {
        url.insert("hash".to_owned(), Value::String(fragment.to_owned()));
    }
    if !query.is_empty() {
        url.insert(
            "query".to_owned(),
            Value::Array(query.iter().map(export_query_item).collect()),
        );
    }
    Value::Object(url)
}

fn split_authority(authority: &str) -> (&str, Option<&str>) {
    // Keep template expressions like `{{host}}:8080` intact while splitting
    // a numeric port from a regular authority.
    if let Some((host, port)) = authority.rsplit_once(':')
        && !port.is_empty()
        && port.chars().all(|character| character.is_ascii_digit())
        && !host.ends_with("}}")
    {
        return (host, Some(port));
    }
    if let Some((host, port)) = authority.rsplit_once(':')
        && host.starts_with("{{")
        && host.ends_with("}}")
        && !port.is_empty()
        && port.chars().all(|character| character.is_ascii_digit())
    {
        return (host, Some(port));
    }
    (authority, None)
}

fn host_parts(host: &str) -> Vec<Value> {
    if host.is_empty() {
        return Vec::new();
    }
    if host.starts_with("{{") && host.ends_with("}}") {
        return vec![Value::String(host.to_owned())];
    }
    host.split('.')
        .filter(|part| !part.is_empty())
        .map(|part| Value::String(part.to_owned()))
        .collect()
}

fn path_parts(path: Option<&str>) -> Vec<Value> {
    path.unwrap_or("")
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(|segment| Value::String(segment.to_owned()))
        .collect()
}

fn export_query_item(query: &KeyValue) -> Value {
    let mut item = Map::new();
    item.insert("key".to_owned(), Value::String(query.name.clone()));
    item.insert("value".to_owned(), Value::String(query.value.clone()));
    if !query.enabled {
        item.insert("disabled".to_owned(), Value::Bool(true));
    }
    if !query.description.is_empty() {
        item.insert(
            "description".to_owned(),
            Value::String(query.description.clone()),
        );
    }
    Value::Object(item)
}

fn append_query(base: &str, query: &[KeyValue]) -> String {
    let enabled: Vec<String> = query
        .iter()
        .filter(|item| item.enabled)
        .map(|item| format!("{}={}", item.name, item.value))
        .collect();
    if enabled.is_empty() {
        return base.to_owned();
    }
    let (before_fragment, fragment) = match base.find('#') {
        Some(index) => (&base[..index], Some(&base[index..])),
        None => (base, None),
    };
    let separator = if before_fragment.contains('?') {
        '&'
    } else {
        '?'
    };
    let mut raw = String::with_capacity(base.len() + enabled.join("&").len() + 1);
    raw.push_str(before_fragment);
    raw.push(separator);
    raw.push_str(&enabled.join("&"));
    if let Some(fragment) = fragment {
        raw.push_str(fragment);
    }
    raw
}

fn split_url_query(raw: &str) -> (String, Option<String>) {
    let (before_fragment, fragment) = match raw.find('#') {
        Some(index) => (&raw[..index], Some(&raw[index..])),
        None => (raw, None),
    };
    let (base, query) = match before_fragment.find('?') {
        Some(index) => (
            &before_fragment[..index],
            Some(before_fragment[index + 1..].to_owned()),
        ),
        None => (before_fragment, None),
    };
    let mut base = base.to_owned();
    if let Some(fragment) = fragment {
        base.push_str(fragment);
    }
    (base, query)
}

fn export_auth(auth: &AuthConfig) -> Value {
    match auth {
        AuthConfig::None => json!({"type": "noauth"}),
        AuthConfig::Bearer { token } => json!({
            "type": "bearer",
            "bearer": [{"key": "token", "value": token, "type": "string"}]
        }),
        AuthConfig::Basic { username, password } => json!({
            "type": "basic",
            "basic": [
                {"key": "username", "value": username, "type": "string"},
                {"key": "password", "value": password, "type": "string"}
            ]
        }),
        AuthConfig::ApiKey {
            name,
            value,
            location,
        } => json!({
            "type": "apikey",
            "apikey": [
                {"key": "key", "value": name, "type": "string"},
                {"key": "value", "value": value, "type": "string"},
                {"key": "in", "value": match location {
                    ApiKeyLocation::Header => "header",
                    ApiKeyLocation::Query => "query",
                }, "type": "string"}
            ]
        }),
    }
}

fn export_body(body: &ApiBody) -> Option<Value> {
    match body {
        ApiBody::None => None,
        ApiBody::Json { raw } => Some(json!({
            "mode": "raw",
            "raw": raw,
            "options": {"raw": {"language": "json"}}
        })),
        ApiBody::Text { raw, .. } => Some(json!({
            "mode": "raw",
            "raw": raw,
            "options": {"raw": {"language": "text"}}
        })),
        ApiBody::FormUrlEncoded { fields } => Some(json!({
            "mode": "urlencoded",
            "urlencoded": fields.iter().map(export_form_field).collect::<Vec<_>>()
        })),
        ApiBody::Multipart { fields } => Some(json!({
            "mode": "formdata",
            "formdata": fields.iter().map(export_form_data_field).collect::<Vec<_>>()
        })),
        ApiBody::Binary { path, .. } => Some(json!({
            "mode": "file",
            "file": {"src": path}
        })),
    }
}

fn export_form_field(field: &KeyValue) -> Value {
    let mut item = Map::new();
    item.insert("key".to_owned(), Value::String(field.name.clone()));
    item.insert("value".to_owned(), Value::String(field.value.clone()));
    item.insert("type".to_owned(), Value::String("text".to_owned()));
    if !field.enabled {
        item.insert("disabled".to_owned(), Value::Bool(true));
    }
    if !field.description.is_empty() {
        item.insert(
            "description".to_owned(),
            Value::String(field.description.clone()),
        );
    }
    Value::Object(item)
}

fn export_form_data_field(field: &MultipartField) -> Value {
    let mut item = Map::new();
    item.insert("key".to_owned(), Value::String(field.name.clone()));
    if !field.enabled {
        item.insert("disabled".to_owned(), Value::Bool(true));
    }
    if field.kind == "file" {
        item.insert("type".to_owned(), Value::String("file".to_owned()));
        item.insert("src".to_owned(), Value::String(field.value.clone()));
        if let Some(content_type) = &field.content_type {
            item.insert(
                "contentType".to_owned(),
                Value::String(content_type.clone()),
            );
        }
    } else {
        item.insert("type".to_owned(), Value::String("text".to_owned()));
        item.insert("value".to_owned(), Value::String(field.value.clone()));
    }
    Value::Object(item)
}

fn export_collection_variable(variable: &Variable) -> Value {
    let mut item = Map::new();
    item.insert("key".to_owned(), Value::String(variable.name.clone()));
    item.insert("value".to_owned(), Value::String(variable.value.clone()));
    item.insert(
        "type".to_owned(),
        Value::String(if variable.secret {
            "secret".to_owned()
        } else {
            "string".to_owned()
        }),
    );
    if !variable.enabled {
        item.insert("disabled".to_owned(), Value::Bool(true));
    }
    if let Some(meta) = variable_thandy_meta(variable) {
        item.insert("_thandy".to_owned(), meta);
    }
    Value::Object(item)
}

fn export_environment_variable(variable: &Variable) -> Value {
    let mut item = Map::new();
    item.insert("key".to_owned(), Value::String(variable.name.clone()));
    item.insert("value".to_owned(), Value::String(variable.value.clone()));
    item.insert(
        "type".to_owned(),
        Value::String(if variable.secret {
            "secret".to_owned()
        } else {
            "default".to_owned()
        }),
    );
    item.insert("enabled".to_owned(), Value::Bool(variable.enabled));
    if let Some(meta) = variable_thandy_meta(variable) {
        item.insert("_thandy".to_owned(), meta);
    }
    Value::Object(item)
}

fn variable_thandy_meta(variable: &Variable) -> Option<Value> {
    if variable.kind == VariableKind::Text && !variable.secret {
        return None;
    }
    let mut meta = Map::new();
    if variable.secret {
        meta.insert("secret".to_owned(), Value::Bool(true));
    }
    if variable.kind == VariableKind::Select {
        meta.insert("kind".to_owned(), Value::String("select".to_owned()));
        meta.insert(
            "options".to_owned(),
            Value::Array(
                variable
                    .options
                    .iter()
                    .map(|option| Value::String(option.clone()))
                    .collect(),
            ),
        );
    }
    Some(Value::Object(meta))
}

fn merge_extra(target: &mut Map<String, Value>, extra: Option<&Value>, reserved: &[&str]) {
    let Some(Value::Object(extra)) = extra else {
        return;
    };
    for (key, value) in extra {
        if reserved.iter().any(|name| *name == key) {
            continue;
        }
        target.insert(key.clone(), value.clone());
    }
}

pub fn import_json(bytes: &[u8]) -> Result<PostmanImport, PostmanError> {
    let value: Value = serde_json::from_slice(bytes)?;
    import_value(&value)
}

pub fn import_value(value: &Value) -> Result<PostmanImport, PostmanError> {
    let Some(object) = value.as_object() else {
        return Err(PostmanError::NotPostman);
    };
    if object.get("item").is_some()
        && (object.get("info").is_some()
            || object.get("schema").is_none()
            || object.get("_postman_variable_scope").is_none())
    {
        return Ok(PostmanImport::Collection(import_collection_object(object)));
    }
    if object.get("values").is_some()
        && (object.get("_postman_variable_scope").is_some() || object.get("name").is_some())
    {
        return Ok(PostmanImport::Environment(import_environment_object(
            object, None,
        )));
    }
    if object.get("collections").is_some()
        || object.get("environments").is_some()
        || object.get("globals").is_some()
    {
        return Ok(import_bundle_object(object));
    }
    Err(PostmanError::NotPostman)
}

fn import_bundle_object(object: &Map<String, Value>) -> PostmanImport {
    let mut collections = Vec::new();
    let mut environments = Vec::new();
    let mut warnings = Vec::new();
    match object.get("collections") {
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(collection) = item.as_object() {
                    collections.push(import_collection_object(collection));
                } else {
                    warnings
                        .push("Skipped a data dump collection that was not an object.".to_owned());
                }
            }
        }
        Some(_) => warnings.push("Skipped invalid collections list in the data dump.".to_owned()),
        None => {}
    }
    match object.get("environments") {
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(environment) = item.as_object() {
                    environments.push(import_environment_object(
                        environment,
                        Some(POSTMAN_ENVIRONMENT_SCOPE),
                    ));
                } else {
                    warnings
                        .push("Skipped a data dump environment that was not an object.".to_owned());
                }
            }
        }
        Some(_) => warnings.push("Skipped invalid environments list in the data dump.".to_owned()),
        None => {}
    }
    match object.get("globals") {
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(environment) = item.as_object() {
                    environments.push(import_environment_object(environment, Some("globals")));
                } else {
                    warnings.push(
                        "Skipped a data dump globals entry that was not an object.".to_owned(),
                    );
                }
            }
        }
        Some(Value::Object(globals)) => {
            environments.push(import_environment_object(globals, Some("globals")));
        }
        Some(_) => warnings.push("Skipped invalid globals in the data dump.".to_owned()),
        None => {}
    }
    PostmanImport::Bundle {
        collections,
        environments,
        warnings,
    }
}

const POSTMAN_ENVIRONMENT_SCOPE: &str = "environment";

fn import_environment_object(
    object: &Map<String, Value>,
    forced_scope: Option<&str>,
) -> ImportedEnvironment {
    let mut warnings = Vec::new();
    let scope = forced_scope
        .or_else(|| {
            object
                .get("_postman_variable_scope")
                .and_then(Value::as_str)
        })
        .unwrap_or(POSTMAN_ENVIRONMENT_SCOPE);
    let globals = scope.eq_ignore_ascii_case("globals");
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if globals {
                "Postman globals".to_owned()
            } else {
                "Imported Postman environment".to_owned()
            }
        });
    let variables = match object.get("values") {
        Some(Value::Array(values)) => parse_variables_array(values, &mut warnings),
        Some(_) => {
            warnings.push(format!(
                "Environment '{name}' has an invalid values list; no variables were imported."
            ));
            Vec::new()
        }
        None => Vec::new(),
    };
    ImportedEnvironment {
        name,
        variables,
        globals,
        warnings,
    }
}

fn import_collection_object(object: &Map<String, Value>) -> ImportedCollection {
    let mut warnings = Vec::new();
    let info = object.get("info").and_then(Value::as_object);
    let name = info
        .and_then(|info| info.get("name"))
        .and_then(Value::as_str)
        .or_else(|| object.get("name").and_then(Value::as_str))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("Imported Postman collection")
        .to_owned();
    if let Some(schema) = info
        .and_then(|info| info.get("schema"))
        .and_then(Value::as_str)
        && !schema.contains("v2")
    {
        warnings.push(format!(
            "Collection schema '{schema}' is not Postman v2.1; imported fields that matched."
        ));
    }
    let variables = match object.get("variable") {
        Some(Value::Array(items)) => parse_variables_array(items, &mut warnings),
        Some(_) => {
            warnings.push(format!(
                "Collection '{name}' has an invalid variable list; no variables were imported."
            ));
            Vec::new()
        }
        None => Vec::new(),
    };
    let inherited_auth = parse_auth(
        object.get("auth"),
        None,
        &mut warnings,
        &format!("Collection '{name}'"),
    );
    let entries = parse_items(
        object.get("item"),
        inherited_auth,
        &mut warnings,
        &format!("Collection '{name}'"),
    );
    let mut extra = collect_extra(object, &["info", "item", "variable"]);
    if let Some(info) = info
        && let Some(description) = info.get("description")
    {
        extra.insert("_info_description".to_owned(), description.clone());
    }
    let collection = ApiCollection {
        id: Uuid::new_v4(),
        name,
        variables,
        entries,
        postman_extra: some_object(extra),
    };
    ImportedCollection {
        collection,
        warnings,
    }
}

fn parse_items(
    value: Option<&Value>,
    inherited_auth: Option<AuthConfig>,
    warnings: &mut Vec<String>,
    context: &str,
) -> Vec<CollectionEntry> {
    let Some(Value::Array(items)) = value else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for item in items {
        let Some(object) = item.as_object() else {
            warnings.push(format!(
                "{context}: skipped an item that was not an object."
            ));
            continue;
        };
        let name = object
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or("Imported item")
            .to_owned();
        if let Some(child_items) = object.get("item").and_then(Value::as_array) {
            let variables = match object.get("variable") {
                Some(Value::Array(items)) => parse_variables_array(items, warnings),
                _ => Vec::new(),
            };
            let folder_auth = parse_auth(
                object.get("auth"),
                inherited_auth.clone(),
                warnings,
                &format!("Folder '{name}'"),
            );
            let entries_in_folder = parse_items(
                Some(&Value::Array(child_items.clone())),
                folder_auth,
                warnings,
                &format!("Folder '{name}'"),
            );
            let extra = collect_extra(object, &["name", "item", "variable"]);
            entries.push(CollectionEntry::Folder(ApiFolder {
                id: Uuid::new_v4(),
                name,
                variables,
                entries: entries_in_folder,
                postman_extra: some_object(extra),
            }));
        } else if object.get("request").is_some() {
            entries.push(CollectionEntry::Request(Box::new(parse_request_item(
                object,
                inherited_auth.clone(),
                warnings,
            ))));
        } else {
            warnings.push(format!(
                "{context}: skipped item '{name}' because it has no request or items."
            ));
        }
    }
    entries
}

fn parse_request_item(
    item: &Map<String, Value>,
    inherited_auth: Option<AuthConfig>,
    warnings: &mut Vec<String>,
) -> ApiRequest {
    let request_value = item.get("request");
    let request_object = request_value.and_then(Value::as_object);
    let raw_request_url = match request_value {
        Some(Value::String(url)) => Some(url.as_str()),
        _ => None,
    };
    let name = item
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            raw_request_url
                .or_else(|| {
                    request_object
                        .and_then(|request| request.get("url"))
                        .and_then(Value::as_str)
                })
                .unwrap_or("Imported request")
                .to_owned()
        });
    let context = format!("Request '{name}'");
    let method = request_object
        .and_then(|request| request.get("method"))
        .and_then(Value::as_str)
        .map(|method| method.trim().to_ascii_uppercase())
        .filter(|method| !method.is_empty())
        .unwrap_or_else(|| "GET".to_owned());
    let description = request_object
        .and_then(|request| request.get("description"))
        .map(description_text)
        .or_else(|| item.get("description").map(description_text))
        .unwrap_or_default();
    let headers = parse_headers(
        request_object.and_then(|request| request.get("header")),
        warnings,
        &context,
    );
    let header_content_type = headers
        .iter()
        .find(|header| header.enabled && header.name.eq_ignore_ascii_case("content-type"))
        .map(|header| header.value.clone());
    let (url, query, mut variables) = match request_object.and_then(|request| request.get("url")) {
        Some(url) => parse_url(url, warnings, &context),
        None => raw_request_url
            .map(|raw| parse_url(&Value::String(raw.to_owned()), warnings, &context))
            .unwrap_or_default(),
    };
    let auth = parse_auth(
        request_object.and_then(|request| request.get("auth")),
        inherited_auth,
        warnings,
        &context,
    )
    .unwrap_or(AuthConfig::None);
    let body = parse_body(
        request_object.and_then(|request| request.get("body")),
        header_content_type.as_deref(),
        warnings,
        &context,
    );
    let mut headers = headers;
    filter_generated_content_type(&mut headers, &body);

    let meta = item.get("_thandy").and_then(Value::as_object);
    let mut timeout_ms = 30_000;
    let mut max_response_bytes = 10 * 1024 * 1024;
    let mut response_kind = "auto".to_owned();
    let mut json_pointer = None;
    let mut follow_redirects = true;
    if let Some(meta) = meta {
        if let Some(meta_variables) = meta.get("variables")
            && let Ok(imported) = serde_json::from_value::<Vec<Variable>>(meta_variables.clone())
        {
            for variable in imported {
                if let Some(existing) = variables.iter_mut().find(|item| item.name == variable.name)
                {
                    *existing = variable;
                } else {
                    variables.push(variable);
                }
            }
        }
        if let Some(value) = meta.get("timeout_ms").and_then(Value::as_u64) {
            timeout_ms = value.max(1);
        }
        if let Some(value) = meta
            .get("max_response_bytes")
            .and_then(Value::as_u64)
            .and_then(|value| usize::try_from(value).ok())
        {
            max_response_bytes = value.max(1);
        }
        if let Some(value) = meta.get("response_kind").and_then(Value::as_str)
            && matches!(value, "auto" | "json" | "text" | "binary")
        {
            response_kind = value.to_owned();
        }
        if let Some(value) = meta.get("json_pointer").and_then(Value::as_str) {
            json_pointer = Some(value.to_owned());
        }
        if let Some(value) = meta.get("follow_redirects").and_then(Value::as_bool) {
            follow_redirects = value;
        }
    }

    let mut extra = Map::new();
    let item_extra = collect_extra(item, &["name", "request", "_thandy"]);
    if !item_extra.is_empty() {
        extra.insert("item".to_owned(), Value::Object(item_extra));
    }
    if let Some(request) = request_object {
        let request_extra = collect_extra(
            request,
            &["method", "header", "url", "auth", "body", "description"],
        );
        if !request_extra.is_empty() {
            extra.insert("request".to_owned(), Value::Object(request_extra));
        }
    }

    ApiRequest {
        id: Uuid::new_v4(),
        name,
        description,
        method,
        url,
        query,
        headers,
        auth,
        body,
        variables,
        timeout_ms,
        max_response_bytes,
        response_kind,
        json_pointer,
        follow_redirects,
        postman_extra: some_object(extra),
    }
}

fn parse_headers(
    value: Option<&Value>,
    warnings: &mut Vec<String>,
    context: &str,
) -> Vec<KeyValue> {
    if let Some(Value::String(text)) = value {
        return text
            .lines()
            .filter_map(|line| {
                let line = line.trim();
                if line.is_empty() || line.starts_with("//") {
                    return None;
                }
                let (name, value) = line.split_once(':')?;
                if name.trim().is_empty() {
                    return None;
                }
                Some(KeyValue::new(name.trim(), value.trim()))
            })
            .collect();
    }
    let Some(Value::Array(items)) = value else {
        return Vec::new();
    };
    let mut headers = Vec::new();
    for item in items {
        let Some(object) = item.as_object() else {
            warnings.push(format!(
                "{context}: skipped a header that was not an object."
            ));
            continue;
        };
        let name = object
            .get("key")
            .or_else(|| object.get("name"))
            .map(value_to_string)
            .unwrap_or_default();
        let value = object.get("value").map(value_to_string).unwrap_or_default();
        if name.trim().is_empty() && value.trim().is_empty() {
            continue;
        }
        headers.push(KeyValue {
            name,
            value,
            enabled: !object
                .get("disabled")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            description: object
                .get("description")
                .map(description_text)
                .unwrap_or_default(),
        });
    }
    headers
}

fn parse_url(
    value: &Value,
    warnings: &mut Vec<String>,
    context: &str,
) -> (String, Vec<KeyValue>, Vec<Variable>) {
    let mut variables = Vec::new();
    let (raw, query_value) = match value {
        Value::String(url) => (url.clone(), None),
        Value::Object(object) => {
            if let Some(variable_items) = object.get("variable").and_then(Value::as_array) {
                for variable in variable_items {
                    let Some(item) = variable.as_object() else {
                        continue;
                    };
                    let name = item.get("key").map(value_to_string).unwrap_or_default();
                    if name.trim().is_empty() {
                        continue;
                    }
                    let value = item.get("value").map(value_to_string).unwrap_or_default();
                    variables.push(Variable::new(name, value));
                }
            }
            let query_value = object.get("query");
            let raw = object
                .get("raw")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| build_raw_url(object));
            (raw, query_value)
        }
        _ => (String::new(), None),
    };
    let (base, embedded_query) = split_url_query(&raw);
    let query = match query_value {
        Some(Value::Array(items)) => parse_query_items(items, warnings, context),
        Some(Value::String(query)) => parse_query_string(query),
        _ => embedded_query
            .as_deref()
            .map(parse_query_string)
            .unwrap_or_default(),
    };
    let base = replace_path_variables(&base, &variables);
    (base, query, variables)
}

fn build_raw_url(object: &Map<String, Value>) -> String {
    let mut raw = String::new();
    if let Some(protocol) = object
        .get("protocol")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        raw.push_str(protocol);
        raw.push_str("://");
    }
    if let Some(host) = object.get("host") {
        match host {
            Value::Array(parts) => {
                let parts: Vec<_> = parts.iter().map(value_to_string).collect();
                raw.push_str(&parts.join("."));
            }
            other => raw.push_str(&value_to_string(other)),
        }
    }
    if let Some(port) = object.get("port").filter(|port| !port.is_null()) {
        let port = value_to_string(port);
        if !port.is_empty() {
            raw.push(':');
            raw.push_str(&port);
        }
    }
    if let Some(path) = object.get("path") {
        let path = match path {
            Value::Array(parts) => {
                let parts: Vec<_> = parts
                    .iter()
                    .map(value_to_string)
                    .filter(|part| !part.is_empty())
                    .collect();
                parts.join("/")
            }
            other => value_to_string(other),
        };
        if !path.is_empty() {
            raw.push('/');
            raw.push_str(path.trim_start_matches('/'));
        }
    }
    if let Some(hash) = object
        .get("hash")
        .map(value_to_string)
        .filter(|hash| !hash.is_empty())
    {
        raw.push('#');
        raw.push_str(&hash);
    }
    raw
}

fn parse_query_items(items: &[Value], warnings: &mut Vec<String>, context: &str) -> Vec<KeyValue> {
    let mut query = Vec::new();
    for item in items {
        let Some(object) = item.as_object() else {
            warnings.push(format!(
                "{context}: skipped a query parameter that was not an object."
            ));
            continue;
        };
        let name = object.get("key").map(value_to_string).unwrap_or_default();
        let value = object.get("value").map(value_to_string).unwrap_or_default();
        if name.trim().is_empty() && value.trim().is_empty() {
            continue;
        }
        query.push(KeyValue {
            name,
            value,
            enabled: !object
                .get("disabled")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            description: object
                .get("description")
                .map(description_text)
                .unwrap_or_default(),
        });
    }
    query
}

fn parse_query_string(query: &str) -> Vec<KeyValue> {
    query
        .split('&')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (name, value) = part.split_once('=').unwrap_or((part, ""));
            KeyValue::new(percent_decode(name), percent_decode(value))
        })
        .collect()
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                output.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                if let (Some(high), Some(low)) =
                    (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
                {
                    output.push((high << 4) | low);
                    index += 3;
                } else {
                    output.push(b'%');
                    index += 1;
                }
            }
            byte => {
                output.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&output).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn replace_path_variables(url: &str, variables: &[Variable]) -> String {
    if variables.is_empty() || !url.contains(':') {
        return url.to_owned();
    }
    url.split('/')
        .map(|segment| {
            if let Some(name) = segment.strip_prefix(':')
                && variables.iter().any(|variable| variable.name == name)
            {
                return format!("{{{{{name}}}}}");
            }
            segment.to_owned()
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn parse_auth(
    value: Option<&Value>,
    inherited: Option<AuthConfig>,
    warnings: &mut Vec<String>,
    context: &str,
) -> Option<AuthConfig> {
    let Some(auth) = value else {
        return inherited;
    };
    let Some(object) = auth.as_object() else {
        return inherited;
    };
    let kind = object
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("inherit")
        .trim()
        .to_ascii_lowercase();
    match kind.as_str() {
        "" | "inherit" => inherited,
        "noauth" => None,
        "bearer" => {
            let fields = auth_fields(object.get("bearer"));
            let token = fields
                .get("token")
                .or_else(|| fields.get("value"))
                .cloned()
                .unwrap_or_default();
            Some(AuthConfig::Bearer { token })
        }
        "basic" => {
            let fields = auth_fields(object.get("basic"));
            Some(AuthConfig::Basic {
                username: fields.get("username").cloned().unwrap_or_default(),
                password: fields.get("password").cloned().unwrap_or_default(),
            })
        }
        "apikey" => {
            let fields = auth_fields(object.get("apikey"));
            let name = fields
                .get("key")
                .or_else(|| fields.get("name"))
                .cloned()
                .unwrap_or_default();
            let value = fields.get("value").cloned().unwrap_or_default();
            let location = match fields.get("in").map(String::as_str) {
                Some(location) if location.eq_ignore_ascii_case("query") => ApiKeyLocation::Query,
                _ => ApiKeyLocation::Header,
            };
            Some(AuthConfig::ApiKey {
                name,
                value,
                location,
            })
        }
        "oauth2" => {
            // Postman stores the current access token in the auth attribute
            // list. A static bearer token is the closest supported auth.
            let fields = auth_fields(object.get("oauth2"));
            let token = fields
                .get("accessToken")
                .or_else(|| fields.get("access_token"))
                .or_else(|| fields.get("token"))
                .filter(|token| !token.trim().is_empty())
                .cloned();
            let Some(token) = token else {
                warnings.push(format!(
                    "{context}: Postman OAuth2 auth has no access token yet; imported without auth."
                ));
                return None;
            };
            let in_query = fields
                .get("addTokenTo")
                .is_some_and(|target| target.eq_ignore_ascii_case("queryParams"));
            if in_query {
                warnings.push(format!(
                    "{context}: Postman OAuth2 query token mapped to an API key query parameter."
                ));
                Some(AuthConfig::ApiKey {
                    name: "access_token".to_owned(),
                    value: token,
                    location: ApiKeyLocation::Query,
                })
            } else {
                warnings.push(format!(
                    "{context}: Postman OAuth2 access token mapped to Bearer auth."
                ));
                Some(AuthConfig::Bearer { token })
            }
        }
        other => {
            warnings.push(format!(
                "{context}: Postman auth type '{other}' is not supported; imported without auth."
            ));
            None
        }
    }
}

fn auth_fields(value: Option<&Value>) -> BTreeMap<String, String> {
    let mut fields = BTreeMap::new();
    match value {
        Some(Value::Array(items)) => {
            for item in items {
                let Some(object) = item.as_object() else {
                    continue;
                };
                let Some(key) = object.get("key").and_then(Value::as_str) else {
                    continue;
                };
                if let Some(value) = object.get("value") {
                    fields.insert(key.to_owned(), value_to_string(value));
                }
            }
        }
        Some(Value::Object(object)) => {
            for (key, value) in object {
                fields.insert(key.clone(), value_to_string(value));
            }
        }
        Some(Value::String(value)) => {
            fields.insert("token".to_owned(), value.clone());
            fields.insert("value".to_owned(), value.clone());
        }
        _ => {}
    }
    fields
}

fn parse_body(
    value: Option<&Value>,
    header_content_type: Option<&str>,
    warnings: &mut Vec<String>,
    context: &str,
) -> ApiBody {
    let Some(body) = value.and_then(Value::as_object) else {
        return ApiBody::None;
    };
    let mode = body
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("none")
        .trim()
        .to_ascii_lowercase();
    match mode.as_str() {
        "" | "none" => ApiBody::None,
        "raw" => {
            let raw = body.get("raw").map(value_to_string).unwrap_or_default();
            let language = body
                .get("options")
                .and_then(Value::as_object)
                .and_then(|options| options.get("raw"))
                .and_then(Value::as_object)
                .and_then(|raw| raw.get("language"))
                .and_then(Value::as_str)
                .map(str::to_ascii_lowercase)
                .unwrap_or_else(|| {
                    let content_type = header_content_type.unwrap_or_default().to_ascii_lowercase();
                    if content_type.contains("json") || serde_json::from_str::<Value>(&raw).is_ok()
                    {
                        "json".to_owned()
                    } else if content_type.contains("xml") {
                        "xml".to_owned()
                    } else if content_type.contains("html") {
                        "html".to_owned()
                    } else {
                        "text".to_owned()
                    }
                });
            if language == "json" {
                if serde_json::from_str::<Value>(&raw).is_ok() {
                    ApiBody::Json { raw }
                } else {
                    warnings.push(format!(
                        "{context}: raw JSON body was not valid JSON; imported as text."
                    ));
                    ApiBody::Text {
                        raw,
                        content_type: header_content_type.unwrap_or("application/json").to_owned(),
                    }
                }
            } else {
                let default_content_type = match language.as_str() {
                    "xml" => "application/xml",
                    "html" => "text/html",
                    "javascript" => "application/javascript",
                    _ => "text/plain",
                };
                ApiBody::Text {
                    raw,
                    content_type: header_content_type
                        .unwrap_or(default_content_type)
                        .to_owned(),
                }
            }
        }
        "urlencoded" => {
            let fields = match body.get("urlencoded") {
                Some(Value::Array(items)) => parse_form_fields(items, warnings, context),
                Some(_) => {
                    warnings.push(format!(
                        "{context}: invalid URL-encoded body fields were skipped."
                    ));
                    Vec::new()
                }
                None => Vec::new(),
            };
            ApiBody::FormUrlEncoded { fields }
        }
        "formdata" => {
            let fields = match body.get("formdata") {
                Some(Value::Array(items)) => parse_multipart_fields(items, warnings, context),
                Some(_) => {
                    warnings.push(format!("{context}: invalid form-data fields were skipped."));
                    Vec::new()
                }
                None => Vec::new(),
            };
            ApiBody::Multipart { fields }
        }
        "file" => {
            let file = body.get("file").and_then(Value::as_object);
            let path = file
                .and_then(|file| file.get("src"))
                .map(source_paths)
                .unwrap_or_default()
                .into_iter()
                .next()
                .unwrap_or_default();
            if file
                .and_then(|file| file.get("src"))
                .is_some_and(|src| matches!(src, Value::Array(paths) if paths.len() > 1))
            {
                warnings.push(format!(
                    "{context}: only the first file was imported from Postman's file body."
                ));
            }
            ApiBody::Binary {
                path,
                content_type: header_content_type.map(str::to_owned),
            }
        }
        "graphql" => {
            let graphql = body.get("graphql").and_then(Value::as_object);
            let mut payload = Map::new();
            payload.insert(
                "query".to_owned(),
                Value::String(
                    graphql
                        .and_then(|graphql| graphql.get("query"))
                        .map(value_to_string)
                        .unwrap_or_default(),
                ),
            );
            if let Some(variables) = graphql.and_then(|graphql| graphql.get("variables")) {
                let text = value_to_string(variables);
                if !text.trim().is_empty() {
                    match serde_json::from_str::<Value>(&text) {
                        Ok(parsed) => {
                            payload.insert("variables".to_owned(), parsed);
                        }
                        Err(_) => {
                            warnings.push(format!(
                                "{context}: GraphQL variables were not valid JSON; kept as text."
                            ));
                            payload.insert("variables".to_owned(), Value::String(text));
                        }
                    }
                }
            }
            let raw = serde_json::to_string_pretty(&Value::Object(payload))
                .unwrap_or_else(|_| "{}".to_owned());
            warnings.push(format!(
                "{context}: GraphQL body was imported as a JSON body."
            ));
            ApiBody::Json { raw }
        }
        other => {
            warnings.push(format!(
                "{context}: Postman body mode '{other}' is not supported; body not imported."
            ));
            ApiBody::None
        }
    }
}

fn parse_form_fields(items: &[Value], warnings: &mut Vec<String>, context: &str) -> Vec<KeyValue> {
    let mut fields = Vec::new();
    for item in items {
        let Some(object) = item.as_object() else {
            warnings.push(format!(
                "{context}: skipped a URL-encoded field that was not an object."
            ));
            continue;
        };
        let name = object.get("key").map(value_to_string).unwrap_or_default();
        let value = object.get("value").map(value_to_string).unwrap_or_default();
        if name.trim().is_empty() && value.trim().is_empty() {
            continue;
        }
        fields.push(KeyValue {
            name,
            value,
            enabled: !object
                .get("disabled")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            description: object
                .get("description")
                .map(description_text)
                .unwrap_or_default(),
        });
    }
    fields
}

fn parse_multipart_fields(
    items: &[Value],
    warnings: &mut Vec<String>,
    context: &str,
) -> Vec<MultipartField> {
    let mut fields = Vec::new();
    for item in items {
        let Some(object) = item.as_object() else {
            warnings.push(format!(
                "{context}: skipped a form-data field that was not an object."
            ));
            continue;
        };
        let name = object.get("key").map(value_to_string).unwrap_or_default();
        let enabled = !object
            .get("disabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let kind = object
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("text")
            .to_ascii_lowercase();
        let content_type = object
            .get("contentType")
            .map(value_to_string)
            .filter(|value| !value.trim().is_empty());
        if kind == "file" {
            let mut paths = object.get("src").map(source_paths).unwrap_or_default();
            if paths.is_empty() {
                paths.push(String::new());
            }
            for path in paths {
                let filename = path
                    .rsplit(['/', '\\'])
                    .next()
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned);
                fields.push(MultipartField {
                    name: name.clone(),
                    kind: "file".to_owned(),
                    value: path,
                    enabled,
                    filename,
                    content_type: content_type.clone(),
                });
            }
        } else {
            fields.push(MultipartField {
                name,
                kind: "text".to_owned(),
                value: object.get("value").map(value_to_string).unwrap_or_default(),
                enabled,
                filename: None,
                content_type,
            });
        }
    }
    fields
}

fn source_paths(value: &Value) -> Vec<String> {
    match value {
        Value::Array(items) => items
            .iter()
            .map(value_to_string)
            .filter(|path| !path.is_empty())
            .collect(),
        Value::Null => Vec::new(),
        other => {
            let path = value_to_string(other);
            if path.is_empty() {
                Vec::new()
            } else {
                vec![path]
            }
        }
    }
}

fn filter_generated_content_type(headers: &mut Vec<KeyValue>, body: &ApiBody) {
    match body {
        ApiBody::Text { content_type, .. } => {
            headers.retain(|header| {
                !(header.name.eq_ignore_ascii_case("content-type")
                    && header.value.trim() == content_type.trim())
            });
        }
        ApiBody::Binary {
            content_type: Some(content_type),
            ..
        } => {
            headers.retain(|header| {
                !(header.name.eq_ignore_ascii_case("content-type")
                    && header.value.trim() == content_type.trim())
            });
        }
        ApiBody::Binary {
            content_type: None, ..
        } => {}
        ApiBody::Json { .. } => {
            headers.retain(|header| {
                !(header.name.eq_ignore_ascii_case("content-type")
                    && header
                        .value
                        .to_ascii_lowercase()
                        .starts_with("application/json"))
            });
        }
        ApiBody::FormUrlEncoded { .. } => {
            headers.retain(|header| {
                !(header.name.eq_ignore_ascii_case("content-type")
                    && header
                        .value
                        .to_ascii_lowercase()
                        .starts_with("application/x-www-form-urlencoded"))
            });
        }
        ApiBody::Multipart { .. } => {
            headers.retain(|header| {
                !(header.name.eq_ignore_ascii_case("content-type")
                    && header
                        .value
                        .to_ascii_lowercase()
                        .starts_with("multipart/form-data"))
            });
        }
        ApiBody::None => {}
    }
}

fn parse_variables_array(items: &[Value], warnings: &mut Vec<String>) -> Vec<Variable> {
    let mut variables: Vec<Variable> = Vec::new();
    for item in items {
        let Some(object) = item.as_object() else {
            warnings.push("Skipped a variable that was not an object.".to_owned());
            continue;
        };
        let name = object
            .get("key")
            .or_else(|| object.get("name"))
            .map(value_to_string)
            .unwrap_or_default();
        if name.trim().is_empty() {
            continue;
        }
        let mut variable = Variable::new(
            name,
            object.get("value").map(value_to_string).unwrap_or_default(),
        );
        variable.enabled = object
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| {
                !object
                    .get("disabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            });
        variable.secret = object
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| kind.eq_ignore_ascii_case("secret"));
        if let Some(meta) = object.get("_thandy").and_then(Value::as_object) {
            if meta.get("secret").and_then(Value::as_bool).unwrap_or(false) {
                variable.secret = true;
            }
            if meta.get("kind").and_then(Value::as_str) == Some("select") {
                let options: Vec<String> = meta
                    .get("options")
                    .and_then(Value::as_array)
                    .map(|options| options.iter().map(value_to_string).collect())
                    .unwrap_or_default();
                if options.is_empty() {
                    warnings.push(format!(
                        "Variable '{}' was a select with no options; imported as text.",
                        variable.name
                    ));
                } else {
                    variable.kind = VariableKind::Select;
                    variable.options = options;
                    variable.ensure_select_value();
                }
            }
        }
        if let Some(existing) = variables
            .iter_mut()
            .find(|existing| existing.name == variable.name)
        {
            *existing = variable;
        } else {
            variables.push(variable);
        }
    }
    variables
}

fn description_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Object(object) => object
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        Value::Array(items) => items
            .iter()
            .map(description_text)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn value_to_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        other => other.to_string(),
    }
}

fn collect_extra(object: &Map<String, Value>, reserved: &[&str]) -> Map<String, Value> {
    let mut extra = Map::new();
    for (key, value) in object {
        if !reserved.iter().any(|name| *name == key) {
            extra.insert(key.clone(), value.clone());
        }
    }
    extra
}

fn some_object(map: Map<String, Value>) -> Option<Value> {
    if map.is_empty() {
        None
    } else {
        Some(Value::Object(map))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request_with_everything() -> ApiRequest {
        let mut request = ApiRequest::new("Create user");
        request.description = "Creates a user.".to_owned();
        request.method = "POST".to_owned();
        request.url = "{{baseUrl}}/v1/users".to_owned();
        request.query.push(KeyValue {
            name: "dry_run".to_owned(),
            value: "true".to_owned(),
            enabled: false,
            description: "Preview only".to_owned(),
        });
        request.headers.push(KeyValue {
            name: "X-Trace".to_owned(),
            value: "{{trace}}".to_owned(),
            enabled: true,
            description: "Trace id".to_owned(),
        });
        request.auth = AuthConfig::ApiKey {
            name: "X-API-Key".to_owned(),
            value: "{{api_key}}".to_owned(),
            location: ApiKeyLocation::Header,
        };
        request.body = ApiBody::Json {
            raw: r#"{"name":"Ada"}"#.to_owned(),
        };
        request.variables.push(Variable::new("trace", "abc"));
        request.timeout_ms = 12_000;
        request.max_response_bytes = 2048;
        request.response_kind = "json".to_owned();
        request.json_pointer = Some("result.text".to_owned());
        request.follow_redirects = false;
        request.postman_extra = Some(json!({
            "item": {"event": [{"listen": "test", "script": {"type": "text/javascript", "exec": ["pm.test('ok', () => {});"]}}]},
            "request": {"protocolProfileBehavior": {"disableBodyPruning": true}}
        }));
        request
    }

    #[test]
    fn collection_round_trip_preserves_requests_folders_and_thandy_options() {
        let mut collection = ApiCollection::new("Users API");
        let folder_id = collection.add_folder(None, "Admin").expect("folder");
        let folder = collection
            .find_folder_mut(folder_id)
            .expect("folder exists");
        folder
            .variables
            .push(Variable::select("region", "eu", ["us", "eu"]));
        folder.postman_extra = Some(json!({"description": "Admin endpoints"}));
        collection.entries.push(CollectionEntry::Request(
            Box::new(request_with_everything()),
        ));
        collection.variables.push(Variable {
            secret: true,
            ..Variable::new("api_key", "secret-value")
        });
        collection.postman_extra = Some(json!({
            "event": [{"listen": "prerequest", "script": {"type": "text/javascript", "exec": ["console.log('hi');"]}}]
        }));

        let exported = export_collection(&collection);
        assert_eq!(exported["info"]["schema"], COLLECTION_SCHEMA);
        assert_eq!(exported["info"]["name"], "Users API");
        assert_eq!(exported["variable"][0]["key"], "api_key");
        assert_eq!(exported["variable"][0]["_thandy"]["secret"], true);
        assert_eq!(exported["event"][0]["listen"], "prerequest");

        let imported = import_value(&exported).expect("import collection");
        let PostmanImport::Collection(imported) = imported else {
            panic!("expected a collection");
        };
        let collection = imported.collection;
        assert_eq!(collection.name, "Users API");
        assert!(imported.warnings.is_empty(), "{:?}", imported.warnings);
        assert_eq!(collection.variables[0].name, "api_key");
        assert!(collection.variables[0].secret);
        assert_eq!(collection.event_count(), 1);
        assert_eq!(collection.entries.len(), 2);

        let CollectionEntry::Folder(folder) = &collection.entries[0] else {
            panic!("folder preserved");
        };
        assert_eq!(folder.name, "Admin");
        assert_eq!(folder.variables[0].kind, VariableKind::Select);
        assert_eq!(folder.variables[0].value, "eu");
        assert_eq!(
            folder.postman_extra.as_ref().unwrap()["description"],
            "Admin endpoints"
        );

        let CollectionEntry::Request(request) = &collection.entries[1] else {
            panic!("request preserved");
        };
        assert_eq!(request.method, "POST");
        assert_eq!(request.url, "{{baseUrl}}/v1/users");
        assert_eq!(request.query.len(), 1);
        assert!(!request.query[0].enabled);
        assert_eq!(request.description, "Creates a user.");
        assert_eq!(request.headers.len(), 1);
        assert_eq!(request.headers[0].name, "X-Trace");
        assert_eq!(
            request.auth,
            AuthConfig::ApiKey {
                name: "X-API-Key".to_owned(),
                value: "{{api_key}}".to_owned(),
                location: ApiKeyLocation::Header,
            }
        );
        assert_eq!(
            request.body,
            ApiBody::Json {
                raw: r#"{"name":"Ada"}"#.to_owned()
            }
        );
        assert_eq!(request.variables.len(), 1);
        assert_eq!(request.variables[0].name, "trace");
        assert_eq!(request.timeout_ms, 12_000);
        assert_eq!(request.max_response_bytes, 2048);
        assert_eq!(request.response_kind, "json");
        assert_eq!(request.json_pointer.as_deref(), Some("result.text"));
        assert!(!request.follow_redirects);
        assert_eq!(request.event_list()[0]["listen"], "test");
        assert_eq!(
            request.raw_request_extra()["protocolProfileBehavior"]["disableBodyPruning"],
            true
        );
    }

    #[test]
    fn imports_postman_collection_urls_auth_inheritance_and_bodies() {
        let document = json!({
            "info": {
                "_postman_id": "abc",
                "name": "Imported API",
                "description": "From Postman",
                "schema": "https://schema.getpostman.com/json/collection/v2.1.0/collection.json"
            },
            "auth": {
                "type": "bearer",
                "bearer": [{"key": "token", "value": "{{token}}", "type": "string"}]
            },
            "variable": [
                {"key": "token", "value": "secret", "type": "secret"},
                {"key": "env", "value": "prod", "type": "string"}
            ],
            "item": [
                {
                    "name": "Get user",
                    "request": {
                        "method": "GET",
                        "header": [
                            {"key": "Accept", "value": "application/json", "type": "text"},
                            {"key": "X-Off", "value": "1", "disabled": true}
                        ],
                        "url": {
                            "raw": "https://api.example.test/users/:id?verbose=true",
                            "protocol": "https",
                            "host": ["api", "example", "test"],
                            "path": ["users", ":id"],
                            "query": [
                                {"key": "verbose", "value": "true"},
                                {"key": "debug", "value": "1", "disabled": true}
                            ],
                            "variable": [{"key": "id", "value": "42"}]
                        },
                        "auth": {"type": "inherit"},
                        "description": {"content": "Reads a user"}
                    },
                    "event": [{"listen": "test", "script": {"exec": ["pm.test('ok', () => {});"]}}]
                },
                {
                    "name": "Upload",
                    "request": {
                        "method": "POST",
                        "auth": {"type": "noauth"},
                        "url": "https://api.example.test/upload",
                        "body": {
                            "mode": "formdata",
                            "formdata": [
                                {"key": "note", "type": "text", "value": "hello"},
                                {"key": "file", "type": "file", "src": "/tmp/report.pdf", "contentType": "application/pdf"}
                            ]
                        }
                    }
                },
                {
                    "name": "Form",
                    "request": {
                        "method": "POST",
                        "url": "https://api.example.test/form",
                        "body": {
                            "mode": "urlencoded",
                            "urlencoded": [{"key": "name", "value": "Ada", "type": "text"}]
                        }
                    }
                },
                {
                    "name": "Raw text",
                    "request": {
                        "method": "PUT",
                        "header": [{"key": "Content-Type", "value": "text/csv"}],
                        "url": "https://api.example.test/rows",
                        "body": {"mode": "raw", "raw": "a,b\n1,2", "options": {"raw": {"language": "text"}}}
                    }
                },
                {
                    "name": "GraphQL",
                    "request": {
                        "method": "POST",
                        "url": "https://api.example.test/graphql",
                        "body": {
                            "mode": "graphql",
                            "graphql": {"query": "query { viewer { id } }", "variables": "{\"id\": 1}"}
                        }
                    }
                }
            ]
        });

        let PostmanImport::Collection(imported) = import_value(&document).expect("import") else {
            panic!("collection expected");
        };
        assert_eq!(imported.collection.name, "Imported API");
        assert_eq!(imported.collection.variables.len(), 2);
        assert!(imported.collection.variables[0].secret);
        assert_eq!(
            imported.collection.postman_extra.as_ref().unwrap()["_info_description"],
            "From Postman"
        );
        assert_eq!(imported.collection.entries.len(), 5);

        let CollectionEntry::Request(user) = &imported.collection.entries[0] else {
            panic!("request");
        };
        assert_eq!(user.url, "https://api.example.test/users/{{id}}");
        assert_eq!(user.variables[0].name, "id");
        assert_eq!(user.variables[0].value, "42");
        assert_eq!(user.query.len(), 2);
        assert!(!user.query[1].enabled);
        assert_eq!(user.headers.len(), 2);
        assert!(!user.headers[1].enabled);
        assert_eq!(user.description, "Reads a user");
        assert_eq!(
            user.auth,
            AuthConfig::Bearer {
                token: "{{token}}".to_owned()
            }
        );
        assert_eq!(user.event_list()[0]["listen"], "test");

        let CollectionEntry::Request(upload) = &imported.collection.entries[1] else {
            panic!("upload request");
        };
        assert_eq!(upload.auth, AuthConfig::None);
        let ApiBody::Multipart { fields } = &upload.body else {
            panic!("multipart body");
        };
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[1].kind, "file");
        assert_eq!(fields[1].value, "/tmp/report.pdf");
        assert_eq!(fields[1].filename.as_deref(), Some("report.pdf"));
        assert_eq!(fields[1].content_type.as_deref(), Some("application/pdf"));

        let CollectionEntry::Request(form) = &imported.collection.entries[2] else {
            panic!("form request");
        };
        assert_eq!(
            form.body,
            ApiBody::FormUrlEncoded {
                fields: vec![KeyValue::new("name", "Ada")]
            }
        );

        let CollectionEntry::Request(raw) = &imported.collection.entries[3] else {
            panic!("raw request");
        };
        assert_eq!(
            raw.body,
            ApiBody::Text {
                raw: "a,b\n1,2".to_owned(),
                content_type: "text/csv".to_owned()
            }
        );
        assert!(raw.headers.is_empty());

        let CollectionEntry::Request(graphql) = &imported.collection.entries[4] else {
            panic!("graphql request");
        };
        let ApiBody::Json { raw } = &graphql.body else {
            panic!("graphql mapped to JSON");
        };
        let parsed: Value = serde_json::from_str(raw).expect("valid JSON");
        assert_eq!(parsed["query"], "query { viewer { id } }");
        assert_eq!(parsed["variables"]["id"], 1);
        assert!(imported.warnings.iter().any(|w| w.contains("GraphQL")));
    }

    #[test]
    fn environment_and_globals_round_trip_with_secret_disabled_and_select_values() {
        let mut environment = ApiEnvironment::new("Staging");
        environment
            .variables
            .push(Variable::new("baseUrl", "https://staging.test"));
        environment.variables.push(Variable {
            enabled: false,
            secret: true,
            ..Variable::new("token", "hidden")
        });
        environment
            .variables
            .push(Variable::select("region", "eu", ["us", "eu"]));
        let exported = export_environment(&environment);
        assert_eq!(exported["_postman_variable_scope"], "environment");
        assert_eq!(exported["values"][1]["type"], "secret");
        assert_eq!(exported["values"][1]["enabled"], false);
        assert_eq!(exported["values"][2]["_thandy"]["kind"], "select");

        let PostmanImport::Environment(imported) = import_value(&exported).expect("env") else {
            panic!("environment expected");
        };
        assert_eq!(imported.name, "Staging");
        assert!(!imported.globals);
        assert_eq!(imported.variables.len(), 3);
        assert_eq!(imported.variables[0].name, "baseUrl");
        assert_eq!(imported.variables[1].name, "token");
        assert!(imported.variables[1].secret);
        assert!(!imported.variables[1].enabled);
        assert_eq!(imported.variables[2].kind, VariableKind::Select);
        assert_eq!(imported.variables[2].options, vec!["us", "eu"]);

        let globals = json!({
            "values": [{"key": "host", "value": "example.test", "enabled": true, "type": "default"}],
            "_postman_variable_scope": "globals"
        });
        let PostmanImport::Environment(imported) = import_value(&globals).expect("globals") else {
            panic!("globals expected");
        };
        assert!(imported.globals);
        assert_eq!(imported.name, "Postman globals");
        assert_eq!(imported.variables[0].name, "host");
    }

    #[test]
    fn data_dumps_import_collections_and_environments_together() {
        let collection = export_collection(&ApiCollection::new("One"));
        let environment = export_environment(&ApiEnvironment::new("Dev"));
        let dump = json!({
            "collections": [collection],
            "environments": [environment],
        });
        let PostmanImport::Bundle {
            collections,
            environments,
            warnings,
        } = import_value(&dump).expect("bundle")
        else {
            panic!("bundle expected");
        };
        assert_eq!(collections.len(), 1);
        assert_eq!(collections[0].collection.name, "One");
        assert_eq!(environments.len(), 1);
        assert_eq!(environments[0].name, "Dev");
        assert!(warnings.is_empty());
    }

    #[test]
    fn workspace_export_keeps_collections_as_top_level_folders() {
        let mut workspace = ApiWorkspace::new("My workspace");
        workspace
            .variables
            .push(Variable::new("api", "https://example.test"));
        let collection_id = workspace.add_collection("Users");
        let collection = workspace
            .find_collection_mut(collection_id)
            .expect("collection");
        collection
            .entries
            .push(CollectionEntry::Request(Box::new(ApiRequest::new(
                "List users",
            ))));
        let exported = export_workspace(&workspace);
        assert_eq!(exported["info"]["name"], "My workspace");
        assert_eq!(exported["variable"][0]["key"], "api");
        assert_eq!(exported["item"][0]["name"], "Users");
        assert_eq!(exported["item"][0]["item"][0]["name"], "List users");

        let PostmanImport::Collection(imported) = import_value(&exported).expect("import") else {
            panic!("collection expected");
        };
        let CollectionEntry::Folder(users) = &imported.collection.entries[0] else {
            panic!("folder expected");
        };
        assert_eq!(users.name, "Users");
    }

    #[test]
    fn import_supports_oauth2_legacy_headers_url_fragments_and_data_dump_globals() {
        let document = json!({
            "info": {"name": "Legacy", "schema": "https://schema.getpostman.com/json/collection/v2.0.0/collection.json"},
            "item": [
                {
                    "name": "OAuth call",
                    "request": {
                        "method": "POST",
                        "header": "Accept: application/json\nX-Trace: abc",
                        "auth": {
                            "type": "oauth2",
                            "oauth2": [
                                {"key": "accessToken", "value": "{{token}}"},
                                {"key": "addTokenTo", "value": "header"}
                            ]
                        },
                        "url": {
                            "protocol": "https",
                            "host": ["api", "example", "test"],
                            "port": "8443",
                            "path": ["v1", "jobs"],
                            "query": [{"key": "page", "value": "2"}],
                            "hash": "section"
                        },
                        "body": {"mode": "raw", "raw": "{\"ok\":true}"}
                    }
                },
                {
                    "name": "Query OAuth",
                    "request": {
                        "method": "GET",
                        "auth": {
                            "type": "oauth2",
                            "oauth2": {"accessToken": "query-token", "addTokenTo": "queryParams"}
                        },
                        "url": "{{baseUrl}}/items"
                    }
                }
            ]
        });
        let PostmanImport::Collection(imported) = import_value(&document).expect("import") else {
            panic!("collection expected");
        };
        assert_eq!(imported.collection.entries.len(), 2);
        let CollectionEntry::Request(oauth) = &imported.collection.entries[0] else {
            panic!("request");
        };
        assert_eq!(
            oauth.auth,
            AuthConfig::Bearer {
                token: "{{token}}".to_owned()
            }
        );
        assert_eq!(oauth.url, "https://api.example.test:8443/v1/jobs#section");
        assert_eq!(oauth.query[0].name, "page");
        assert_eq!(oauth.headers[0].name, "Accept");
        assert_eq!(oauth.headers[1].name, "X-Trace");
        assert_eq!(
            oauth.body,
            ApiBody::Json {
                raw: "{\"ok\":true}".to_owned()
            }
        );
        assert!(
            imported
                .warnings
                .iter()
                .any(|warning| warning.contains("OAuth2"))
        );

        let CollectionEntry::Request(query_oauth) = &imported.collection.entries[1] else {
            panic!("request");
        };
        assert_eq!(
            query_oauth.auth,
            AuthConfig::ApiKey {
                name: "access_token".to_owned(),
                value: "query-token".to_owned(),
                location: ApiKeyLocation::Query
            }
        );
        assert_eq!(query_oauth.url, "{{baseUrl}}/items");

        let exported = export_request(oauth);
        assert_eq!(exported["item"][0]["request"]["url"]["port"], "8443");
        assert_eq!(exported["item"][0]["request"]["url"]["hash"], "section");
        assert_eq!(exported["item"][0]["request"]["url"]["protocol"], "https");

        let dump = json!({
            "collections": [export_collection(&imported.collection)],
            "environments": [],
            "globals": [{"values": [{"key": "tenant", "value": "acme", "enabled": true}]}]
        });
        let PostmanImport::Bundle {
            collections,
            environments,
            ..
        } = import_value(&dump).expect("dump")
        else {
            panic!("bundle expected");
        };
        assert_eq!(collections.len(), 1);
        assert_eq!(environments.len(), 1);
        assert!(environments[0].globals);
        assert_eq!(environments[0].variables[0].name, "tenant");
    }

    #[test]
    fn rejects_non_postman_json() {
        assert!(matches!(
            import_value(&json!({"hello": "world"})),
            Err(PostmanError::NotPostman)
        ));
    }

    trait CollectionTestExt {
        fn event_count(&self) -> usize;
    }

    impl CollectionTestExt for ApiCollection {
        fn event_count(&self) -> usize {
            self.postman_extra
                .as_ref()
                .and_then(|extra| extra.get("event"))
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0)
        }
    }

    trait RequestTestExt {
        fn event_list(&self) -> &Vec<Value>;
        fn raw_request_extra(&self) -> &Value;
    }

    impl RequestTestExt for ApiRequest {
        fn event_list(&self) -> &Vec<Value> {
            self.postman_extra
                .as_ref()
                .and_then(|extra| extra.get("item"))
                .and_then(|extra| extra.get("event"))
                .and_then(Value::as_array)
                .unwrap_or_else(|| {
                    static EMPTY: std::sync::OnceLock<Vec<Value>> = std::sync::OnceLock::new();
                    EMPTY.get_or_init(Vec::new)
                })
        }

        fn raw_request_extra(&self) -> &Value {
            static EMPTY: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
            self.postman_extra
                .as_ref()
                .and_then(|extra| extra.get("request"))
                .unwrap_or_else(|| EMPTY.get_or_init(|| json!({})))
        }
    }
}
