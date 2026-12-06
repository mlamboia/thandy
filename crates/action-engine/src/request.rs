use std::{path::PathBuf, time::Duration};

use reqwest::{
    Client, Method, RequestBuilder,
    header::{HeaderName, HeaderValue},
    multipart::{Form, Part},
};
use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;
use tokio::fs;
use tokio_util::io::ReaderStream;
use uuid::Uuid;

use crate::ExecutionInput;

#[derive(Debug, Deserialize)]
pub(super) struct HttpRequestConfig {
    #[serde(default = "default_method")]
    method: String,
    url: String,
    #[serde(default)]
    headers: Vec<HttpHeader>,
    #[serde(default)]
    query: Vec<HttpParameter>,
    #[serde(default)]
    body: RequestBody,
    timeout_ms: Option<u64>,
    #[serde(default)]
    follow_redirects: Option<bool>,
    pub(super) max_response_bytes: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HttpHeader {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HttpParameter {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RequestBody {
    #[default]
    None,
    Text {
        value: String,
        content_type: Option<String>,
    },
    Form {
        fields: Vec<HttpParameter>,
    },
    Json {
        value: Value,
    },
    Multipart {
        fields: Vec<MultipartField>,
    },
    Binary {
        path: String,
        content_type: Option<String>,
    },
}

#[derive(Debug, Clone, Deserialize)]
pub struct MultipartField {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: MultipartValueKind,
    pub value: String,
    pub filename: Option<String>,
    pub content_type: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MultipartValueKind {
    Text,
    File,
}

impl Default for HttpRequestConfig {
    fn default() -> Self {
        Self {
            method: default_method(),
            url: String::new(),
            headers: Vec::new(),
            query: Vec::new(),
            body: RequestBody::None,
            timeout_ms: None,
            follow_redirects: None,
            max_response_bytes: None,
        }
    }
}

fn default_method() -> String {
    "POST".to_owned()
}

pub(super) async fn build(
    client: &Client,
    config: HttpRequestConfig,
    input: &ExecutionInput,
    execution_id: Uuid,
) -> Result<RequestBuilder, RequestError> {
    if config.url.trim().is_empty() {
        return Err(RequestError::EmptyUrl);
    }

    let method = Method::from_bytes(config.method.trim().as_bytes())
        .map_err(|error| RequestError::InvalidMethod(error.to_string()))?;
    let url = resolve_template(&config.url, input)?;
    let isolated_client;
    let client = if config.follow_redirects == Some(false) {
        isolated_client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("Thandy/", env!("CARGO_PKG_VERSION")))
            .build()?;
        &isolated_client
    } else {
        client
    };
    let mut request = client.request(method, url);

    for header in config.headers {
        let name = HeaderName::from_bytes(header.name.trim().as_bytes())
            .map_err(|error| RequestError::InvalidHeaderName(error.to_string()))?;
        let value = resolve_template(&header.value, input)?;
        let value = HeaderValue::from_str(&value)
            .map_err(|error| RequestError::InvalidHeaderValue(error.to_string()))?;
        request = request.header(name, value);
    }

    if !config.query.is_empty() {
        let query = config
            .query
            .iter()
            .map(|item| {
                Ok((
                    resolve_template(&item.name, input)?,
                    resolve_template(&item.value, input)?,
                ))
            })
            .collect::<Result<Vec<_>, RequestError>>()?;
        request = request.query(&query);
    }

    request = match config.body {
        RequestBody::None => request,
        RequestBody::Text {
            value,
            content_type,
        } => {
            let value = resolve_template(&value, input)?;
            let mut request = request.body(value);
            if let Some(content_type) = content_type {
                request = request.header(
                    reqwest::header::CONTENT_TYPE,
                    resolve_template(&content_type, input)?,
                );
            }
            request
        }
        RequestBody::Form { fields } => {
            let fields = fields
                .iter()
                .map(|item| {
                    Ok((
                        resolve_template(&item.name, input)?,
                        resolve_template(&item.value, input)?,
                    ))
                })
                .collect::<Result<Vec<_>, RequestError>>()?;
            request.form(&fields)
        }
        RequestBody::Json { value } => {
            let value = resolve_json_templates(value, input)?;
            request.json(&value)
        }
        RequestBody::Multipart { fields } => {
            let form = build_multipart(fields, input, execution_id).await?;
            request.multipart(form)
        }
        RequestBody::Binary { path, content_type } => {
            let path = resolve_template(&path, input)?;
            let path = resolve_file_path(&path, input)?;
            let metadata =
                fs::metadata(&path)
                    .await
                    .map_err(|source| RequestError::FileAccess {
                        path: path.clone(),
                        source,
                    })?;
            let file = fs::File::open(&path)
                .await
                .map_err(|source| RequestError::FileAccess {
                    path: path.clone(),
                    source,
                })?;
            let stream = ReaderStream::new(file);
            let request = request
                .body(reqwest::Body::wrap_stream(stream))
                .header(reqwest::header::CONTENT_LENGTH, metadata.len());
            if let Some(content_type) = content_type {
                let content_type = resolve_template(&content_type, input)?;
                request.header(reqwest::header::CONTENT_TYPE, content_type)
            } else {
                request
            }
        }
    };

    if let Some(timeout_ms) = config.timeout_ms {
        if timeout_ms == 0 {
            return Err(RequestError::ZeroTimeout);
        }
        request = request.timeout(Duration::from_millis(timeout_ms));
    }

    Ok(request)
}

async fn build_multipart(
    fields: Vec<MultipartField>,
    input: &ExecutionInput,
    execution_id: Uuid,
) -> Result<Form, RequestError> {
    let mut form = Form::new();
    for field in fields {
        let name = resolve_template(&field.name, input)?;
        match field.kind {
            MultipartValueKind::Text => {
                form = form.text(name, resolve_template(&field.value, input)?);
            }
            MultipartValueKind::File => {
                let resolved = resolve_template(&field.value, input)?;
                let path = resolve_file_path(&resolved, input)?;
                let metadata =
                    fs::metadata(&path)
                        .await
                        .map_err(|source| RequestError::FileAccess {
                            path: path.clone(),
                            source,
                        })?;
                let file =
                    fs::File::open(&path)
                        .await
                        .map_err(|source| RequestError::FileAccess {
                            path: path.clone(),
                            source,
                        })?;
                let stream = ReaderStream::new(file);
                let part =
                    Part::stream_with_length(reqwest::Body::wrap_stream(stream), metadata.len());
                let part = if let Some(filename) = field.filename {
                    part.file_name(resolve_template(&filename, input)?)
                } else if let Some(filename) = path.file_name().and_then(|value| value.to_str()) {
                    part.file_name(filename.to_owned())
                } else {
                    part.file_name(format!("upload-{execution_id}"))
                };
                let part = if let Some(content_type) = field.content_type {
                    part.mime_str(&resolve_template(&content_type, input)?)
                        .map_err(|error| RequestError::InvalidContentType(error.to_string()))?
                } else {
                    part
                };
                form = form.part(name, part);
            }
        }
    }
    Ok(form)
}

fn resolve_file_path(value: &str, input: &ExecutionInput) -> Result<PathBuf, RequestError> {
    if let Some(path) = input.files.get(value) {
        return Ok(path.clone());
    }
    if let Some(path) = input
        .files
        .values()
        .find(|path| path.to_string_lossy() == value)
    {
        return Ok(path.clone());
    }
    if value.is_empty() {
        return Err(RequestError::FileNotProvided(value.to_owned()));
    }
    Ok(PathBuf::from(value))
}

pub(super) fn resolve_template(
    template: &str,
    input: &ExecutionInput,
) -> Result<String, RequestError> {
    let mut result = String::with_capacity(template.len());
    let mut remainder = template;
    while let Some(start) = remainder.find("{{") {
        result.push_str(&remainder[..start]);
        let after_start = &remainder[start + 2..];
        let Some(end) = after_start.find("}}") else {
            return Err(RequestError::UnclosedVariable);
        };
        let name = after_start[..end].trim();
        if name.is_empty() {
            return Err(RequestError::EmptyVariable);
        }
        let rendered = if let Some(value) = input.values.get(name) {
            match value {
                Value::String(value) => value.clone(),
                value => serde_json::to_string(value)?,
            }
        } else {
            dynamic_value(name)?.ok_or_else(|| RequestError::MissingVariable(name.to_owned()))?
        };
        result.push_str(&rendered);
        remainder = &after_start[end + 2..];
    }
    result.push_str(remainder);
    Ok(result)
}

fn dynamic_value(name: &str) -> Result<Option<String>, RequestError> {
    let value = match name {
        "timestamp" => chrono::Utc::now().timestamp().to_string(),
        "timestamp.iso" | "datetime" => chrono::Utc::now().to_rfc3339(),
        "date" => chrono::Utc::now().format("%Y-%m-%d").to_string(),
        "time" => chrono::Utc::now().format("%H:%M:%S").to_string(),
        "uuid" | "random.uuid" => Uuid::new_v4().to_string(),
        "os" => std::env::consts::OS.to_owned(),
        "arch" => std::env::consts::ARCH.to_owned(),
        "random.int" => {
            let bytes = Uuid::new_v4().into_bytes();
            let value = u64::from_le_bytes(bytes[..8].try_into().expect("eight bytes"));
            (value % 1_000_001).to_string()
        }
        _ if name.starts_with("env.") => {
            let key = &name[4..];
            if key.is_empty() {
                return Err(RequestError::EmptyVariable);
            }
            std::env::var(key).map_err(|_| RequestError::MissingEnvironment(key.to_owned()))?
        }
        _ => return Ok(None),
    };
    Ok(Some(value))
}

fn resolve_json_templates(value: Value, input: &ExecutionInput) -> Result<Value, RequestError> {
    match value {
        Value::String(template) => Ok(Value::String(resolve_template(&template, input)?)),
        Value::Array(items) => items
            .into_iter()
            .map(|item| resolve_json_templates(item, input))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        Value::Object(items) => items
            .into_iter()
            .map(|(key, value)| Ok((key, resolve_json_templates(value, input)?)))
            .collect::<Result<serde_json::Map<_, _>, RequestError>>()
            .map(Value::Object),
        other => Ok(other),
    }
}

#[derive(Debug, Error)]
pub enum RequestError {
    #[error("HTTP request URL cannot be empty")]
    EmptyUrl,
    #[error("invalid HTTP method: {0}")]
    InvalidMethod(String),
    #[error("invalid HTTP header name: {0}")]
    InvalidHeaderName(String),
    #[error("invalid HTTP header value: {0}")]
    InvalidHeaderValue(String),
    #[error("invalid multipart content type: {0}")]
    InvalidContentType(String),
    #[error("request timeout must be greater than zero")]
    ZeroTimeout,
    #[error("template variable '{0}' was not provided")]
    MissingVariable(String),
    #[error("environment variable '{0}' is not set")]
    MissingEnvironment(String),
    #[error("template contains an empty variable name")]
    EmptyVariable,
    #[error("template contains an unclosed variable")]
    UnclosedVariable,
    #[error("input file '{0}' is not available")]
    FileNotProvided(String),
    #[error("could not access input file {path}: {source}")]
    FileAccess {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Client(#[from] reqwest::Error),
}
