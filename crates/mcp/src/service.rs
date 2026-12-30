use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, Mutex},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Map, Value, json};
use thandy_action_core::{ActionDefinition, ProviderConfig, normalize_json_pointer};
use thandy_action_engine::{ActionEngine, ExecutionInput, ExecutionResult, ResponseBody};
use thandy_api_workbench::{
    ApiBody, ApiCollection, ApiRequest, ApiWorkspace, AuthConfig, CollectionEntry, ExportContent,
    ExportPackage, KeyValue, Variable, VariableKind, decrypt_export, effective_variables,
    encrypt_export, resolve_variables,
};
use thandy_storage::{ExecutionRecord, McpSessionRecord, Storage};
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    context::CallContext,
    domain::{
        ACTIVE_WORKSPACE_SETTING, WEBHOOK_REQUESTS_SETTING, WEBHOOK_RETENTION_SETTING,
        WEBHOOKS_SETTING, WORKSPACES_SETTING, WebhookEndpoint, WebhookRequest, WorkspaceState,
        collect_entries_flat, find_folder_parent, import_content_into_state, now_millis,
        now_seconds, regenerate_collection_ids, regenerate_folder_ids, regenerate_request_id,
        regenerate_workspace_ids, unique_name,
    },
    security::{Redactor, Scopes, SecretVault, validate_secret_name},
    webhook_runtime::WebhookRuntime,
};

#[derive(Debug, Error)]
pub enum ServiceError {
    #[error("{0}")]
    InvalidParams(String),
    #[error("{0}")]
    Forbidden(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Storage(String),
    #[error("{0}")]
    Internal(String),
    #[error("execution was cancelled")]
    Cancelled,
}

impl From<thandy_storage::StorageError> for ServiceError {
    fn from(error: thandy_storage::StorageError) -> Self {
        Self::Storage(error.to_string())
    }
}

impl From<serde_json::Error> for ServiceError {
    fn from(error: serde_json::Error) -> Self {
        Self::Internal(error.to_string())
    }
}

pub type ServiceResult<T> = Result<T, ServiceError>;

pub struct McpService {
    pub data_dir: PathBuf,
    pub storage: Arc<Mutex<Storage>>,
    pub engine: ActionEngine,
    vault: Mutex<SecretVault>,
    webhook_runtime: Mutex<Option<WebhookRuntime>>,
    workspace_lock: tokio::sync::Mutex<()>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutcome {
    pub is_error: bool,
    pub value: Value,
}

impl ToolOutcome {
    fn ok(value: Value) -> Self {
        Self {
            is_error: false,
            value,
        }
    }
}

impl McpService {
    pub fn open(data_dir: impl Into<PathBuf>) -> ServiceResult<Arc<Self>> {
        let data_dir = data_dir.into();
        std::fs::create_dir_all(&data_dir)
            .map_err(|error| ServiceError::Internal(format!("create data directory: {error}")))?;
        let mut storage = Storage::open(data_dir.join("thandy.sqlite3"))?;
        // Persist the lazily created default workspace once so its IDs remain
        // stable across processes and read-only calls.
        let state = WorkspaceState::load(&storage).map_err(ServiceError::Internal)?;
        let stored = storage
            .get_setting::<Vec<ApiWorkspace>>(WORKSPACES_SETTING)
            .map_err(|error| ServiceError::Storage(error.to_string()))?;
        let active = storage
            .get_setting::<uuid::Uuid>(ACTIVE_WORKSPACE_SETTING)
            .map_err(|error| ServiceError::Storage(error.to_string()))?;
        let needs_persist = stored.as_ref().is_none_or(Vec::is_empty)
            || active != Some(state.active_id)
            || stored.as_ref().is_some_and(|workspaces| {
                workspaces
                    .iter()
                    .any(|workspace| workspace.collections.is_empty())
            });
        if needs_persist {
            state
                .persist(&mut storage)
                .map_err(ServiceError::Internal)?;
        }
        let vault = SecretVault::open(&data_dir).map_err(ServiceError::Internal)?;
        let engine = ActionEngine::new(8, 10 * 1024 * 1024)
            .map_err(|error| ServiceError::Internal(error.to_string()))?;
        Ok(Arc::new(Self {
            data_dir,
            storage: Arc::new(Mutex::new(storage)),
            engine,
            vault: Mutex::new(vault),
            webhook_runtime: Mutex::new(None),
            workspace_lock: tokio::sync::Mutex::new(()),
        }))
    }

    pub fn with_storage<T>(
        &self,
        f: impl FnOnce(&Storage) -> ServiceResult<T>,
    ) -> ServiceResult<T> {
        let storage = self
            .storage
            .lock()
            .map_err(|_| ServiceError::Internal("storage lock poisoned".to_owned()))?;
        f(&storage)
    }

    pub fn with_storage_mut<T>(
        &self,
        f: impl FnOnce(&mut Storage) -> ServiceResult<T>,
    ) -> ServiceResult<T> {
        let mut storage = self
            .storage
            .lock()
            .map_err(|_| ServiceError::Internal("storage lock poisoned".to_owned()))?;
        f(&mut storage)
    }

    pub fn workspace_state(&self) -> ServiceResult<WorkspaceState> {
        self.with_storage(|storage| WorkspaceState::load(storage).map_err(ServiceError::Internal))
    }

    pub fn persist_state(&self, state: &WorkspaceState) -> ServiceResult<()> {
        self.with_storage_mut(|storage| state.persist(storage).map_err(ServiceError::Internal))
    }

    pub fn redactor(&self, state: Option<&WorkspaceState>) -> Redactor {
        let mut redactor = Redactor::new();
        if let Ok(vault) = self.vault.lock() {
            redactor.extend(vault.values().map(|(_, value)| value.to_owned()));
        }
        if let Some(state) = state {
            for workspace in &state.workspaces {
                for variable in &workspace.variables {
                    if variable.secret {
                        redactor.add_secret(variable.value.clone());
                    }
                }
                for environment in &workspace.environments {
                    for variable in &environment.variables {
                        if variable.secret {
                            redactor.add_secret(variable.value.clone());
                        }
                    }
                }
                for collection in &workspace.collections {
                    for variable in &collection.variables {
                        if variable.secret {
                            redactor.add_secret(variable.value.clone());
                        }
                    }
                    let (folders, requests) = collect_entries_flat(&collection.entries);
                    for folder in folders {
                        for variable in folder.variables {
                            if variable.secret {
                                redactor.add_secret(variable.value);
                            }
                        }
                    }
                    for request in requests {
                        for variable in request.variables {
                            if variable.secret {
                                redactor.add_secret(variable.value);
                            }
                        }
                    }
                }
            }
        }
        redactor
    }

    pub fn current_redactor(&self) -> Redactor {
        match self.workspace_state() {
            Ok(state) => self.redactor(Some(&state)),
            Err(_) => self.redactor(None),
        }
    }

    pub fn secret_names(&self) -> ServiceResult<Vec<String>> {
        let vault = self
            .vault
            .lock()
            .map_err(|_| ServiceError::Internal("vault lock poisoned".to_owned()))?;
        Ok(vault.names().map(str::to_owned).collect())
    }

    pub fn fail(message: impl Into<String>) -> ServiceError {
        ServiceError::Invalid(message.into())
    }

    fn require(ctx: &CallContext, scopes: &[&str]) -> ServiceResult<()> {
        ctx.scopes
            .require_all(scopes)
            .map_err(ServiceError::Forbidden)
    }

    fn audit(&self, session_id: &str, tool: &str, target: &str) {
        let _ = self.with_storage_mut(|storage| {
            storage.record_mcp_audit(session_id, tool, target, now_millis())?;
            Ok(())
        });
    }

    fn audit_tool(&self, ctx: &CallContext, tool: &str, target: &str) {
        self.audit(&ctx.session_id, tool, target);
    }

    // ---- Session management ------------------------------------------------

    pub fn create_session(
        &self,
        label: &str,
        client_name: &str,
        transport: &str,
        scopes: &Scopes,
    ) -> ServiceResult<(McpSessionRecord, String)> {
        let token = crate::security::generate_token();
        let token_hash = crate::security::hash_token(&token);
        let session = McpSessionRecord {
            id: crate::security::generate_session_id(),
            label: label.to_owned(),
            client_name: client_name.to_owned(),
            transport: transport.to_owned(),
            scopes: scopes.0.clone(),
            created_at: now_millis(),
            last_call_at: None,
            revoked_at: None,
        };
        self.with_storage_mut(|storage| {
            storage.create_mcp_session(&session, &token_hash)?;
            Ok(())
        })?;
        Ok((session, token))
    }

    pub fn authenticate(
        &self,
        token: &str,
        session_id: Option<&str>,
    ) -> ServiceResult<McpSessionRecord> {
        let token_hash = crate::security::hash_token(token);
        let session = self
            .with_storage(|storage| Ok(storage.find_mcp_session_by_token_hash(&token_hash)?))?
            .ok_or_else(|| ServiceError::Forbidden("invalid MCP token".to_owned()))?;
        if let Some(expected) = session_id
            && expected != session.id
        {
            return Err(ServiceError::Forbidden(
                "MCP token does not belong to this session".to_owned(),
            ));
        }
        if !session.is_active() {
            return Err(ServiceError::Forbidden(
                "this MCP session has been revoked".to_owned(),
            ));
        }
        Ok(session)
    }

    pub fn touch_session(&self, session_id: &str) -> ServiceResult<Option<McpSessionRecord>> {
        self.with_storage_mut(|storage| {
            if !storage.touch_mcp_session(session_id, now_millis())? {
                return Ok(None);
            }
            Ok(storage.get_mcp_session(session_id)?)
        })
    }

    pub fn session_is_active(&self, session_id: &str) -> bool {
        self.with_storage(|storage| Ok(storage.get_mcp_session(session_id)?))
            .ok()
            .flatten()
            .is_some_and(|session| session.is_active())
    }

    pub fn revoke_session(&self, session_id: &str) -> ServiceResult<bool> {
        self.with_storage_mut(|storage| Ok(storage.revoke_mcp_session(session_id, now_millis())?))
    }

    // ---- Tool dispatch -----------------------------------------------------

    pub async fn call_tool(
        &self,
        ctx: &CallContext,
        name: &str,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        let _workspace_guard = if is_workspace_mutation(name) {
            Some(self.workspace_lock.lock().await)
        } else {
            None
        };

        match name {
            "workspace.list" => self.tool_workspace_list(ctx, params),
            "workspace.get" => self.tool_workspace_get(ctx, params),
            "collection.list" => self.tool_collection_list(ctx, params),
            "folder.list" => self.tool_folder_list(ctx, params),
            "request.list" => self.tool_request_list(ctx, params),
            "request.get" => self.tool_request_get(ctx, params),
            "variable.list" => self.tool_variable_list(ctx, params),
            "variable.resolve" => self.tool_variable_resolve(ctx, params),
            "history.list" | "execution.list" => self.tool_history_list(ctx, params),
            "history.get" | "execution.get" => self.tool_history_get(ctx, params),
            "shortcut.list" => self.tool_shortcut_list(ctx, params),
            "webhook.list" => self.tool_webhook_list(ctx, params),
            "settings.get" => self.tool_settings_get(ctx, params),
            "response.inspect" => self.tool_response_inspect(ctx, params),
            "secret.list" => self.tool_secret_list(ctx, params),
            "workspace.create" => self.tool_workspace_create(ctx, params),
            "workspace.rename" => self.tool_workspace_rename(ctx, params),
            "workspace.duplicate" => self.tool_workspace_duplicate(ctx, params),
            "workspace.delete" => self.tool_workspace_delete(ctx, params),
            "collection.create" => self.tool_collection_create(ctx, params),
            "collection.rename" => self.tool_collection_rename(ctx, params),
            "collection.duplicate" => self.tool_collection_duplicate(ctx, params),
            "collection.delete" => self.tool_collection_delete(ctx, params),
            "collection.move" => self.tool_collection_move(ctx, params),
            "collection.reorder" => self.tool_collection_reorder(ctx, params),
            "folder.create" => self.tool_folder_create(ctx, params),
            "folder.rename" => self.tool_folder_rename(ctx, params),
            "folder.duplicate" => self.tool_folder_duplicate(ctx, params),
            "folder.delete" => self.tool_folder_delete(ctx, params),
            "folder.move" => self.tool_folder_move(ctx, params),
            "folder.reorder" => self.tool_folder_reorder(ctx, params),
            "request.create" => self.tool_request_create(ctx, params),
            "request.update" => self.tool_request_update(ctx, params),
            "request.duplicate" => self.tool_request_duplicate(ctx, params),
            "request.delete" => self.tool_request_delete(ctx, params),
            "request.move" => self.tool_request_move(ctx, params),
            "request.reorder" => self.tool_request_reorder(ctx, params),
            "environment.create" => self.tool_environment_create(ctx, params),
            "environment.rename" => self.tool_environment_rename(ctx, params),
            "environment.delete" => self.tool_environment_delete(ctx, params),
            "variable.set" => self.tool_variable_set(ctx, params),
            "variable.delete" => self.tool_variable_delete(ctx, params),
            "environment.select" => self.tool_environment_select(ctx, params),
            "history.clear" => self.tool_history_clear(ctx, params),
            "history.replay" => self.tool_history_replay(ctx, params).await,
            "shortcut.create" => self.tool_shortcut_create(ctx, params),
            "shortcut.update" => self.tool_shortcut_update(ctx, params),
            "shortcut.delete" => self.tool_shortcut_delete(ctx, params),
            "shortcut.run" => self.tool_shortcut_run(ctx, params).await,
            "webhook.create" => self.tool_webhook_create(ctx, params),
            "webhook.update" => self.tool_webhook_update(ctx, params),
            "webhook.delete" => self.tool_webhook_delete(ctx, params),
            "webhook.start" => self.tool_webhook_start(ctx, params),
            "webhook.stop" => self.tool_webhook_stop(ctx, params),
            "export.workspace" => self.tool_export_workspace(ctx, params),
            "export.collection" => self.tool_export_collection(ctx, params),
            "export.shortcuts" => self.tool_export_shortcuts(ctx, params),
            "import.package" => self.tool_import_package(ctx, params),
            "request.prepare" => self.tool_request_prepare(ctx, params),
            "request.send" => self.tool_request_send(ctx, params).await,
            "secret.set" => self.tool_secret_set(ctx, params),
            "secret.delete" => self.tool_secret_delete(ctx, params),
            _ => Err(ServiceError::InvalidParams(format!(
                "unknown tool '{name}'"
            ))),
        }
    }

    // ---- Read tools --------------------------------------------------------

    fn tool_workspace_list(
        &self,
        ctx: &CallContext,
        _params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["read"])?;
        let state = self.workspace_state()?;
        let workspaces = state
            .workspaces
            .iter()
            .map(|workspace| {
                json!({
                    "id": workspace.id,
                    "name": workspace.name,
                    "collection_count": workspace.collections.len(),
                    "environment_count": workspace.environments.len(),
                    "active_environment": workspace.active_environment,
                    "active": workspace.id == state.active_id,
                })
            })
            .collect::<Vec<_>>();
        Ok(ToolOutcome::ok(json!({
            "workspaces": workspaces,
            "active_workspace_id": state.active_id,
        })))
    }

    fn tool_workspace_get(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["read"])?;
        let state = self.workspace_state()?;
        let id = optional_uuid(params, &["workspace_id", "id"])?;
        let workspace = state.workspace(id).map_err(ServiceError::NotFound)?;
        let redactor = self.redactor(Some(&state));
        let mut value = serde_json::to_value(workspace)?;
        redactor.redact_value(&mut value);
        Ok(ToolOutcome::ok(value))
    }

    fn tool_collection_list(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["read"])?;
        let state = self.workspace_state()?;
        let workspace_id = optional_uuid(params, &["workspace_id"])?;
        let limit = pagination_limit(params)?;
        let offset = pagination_offset(params)?;
        let mut collections = Vec::new();
        let workspaces: Vec<&ApiWorkspace> = match workspace_id {
            Some(id) => vec![state.workspace(Some(id)).map_err(ServiceError::NotFound)?],
            None => state.workspaces.iter().collect(),
        };
        for workspace in workspaces {
            for collection in &workspace.collections {
                let (folders, requests) = collect_entries_flat(&collection.entries);
                collections.push(json!({
                    "id": collection.id,
                    "workspace_id": workspace.id,
                    "name": collection.name,
                    "folder_count": folders.len(),
                    "request_count": requests.len(),
                }));
            }
        }
        let total = collections.len();
        let page = collections
            .into_iter()
            .skip(offset)
            .take(limit)
            .collect::<Vec<_>>();
        let next_cursor = if offset + page.len() < total {
            Some(crate::tools::encode_cursor(offset + page.len()))
        } else {
            None
        };
        Ok(ToolOutcome::ok(json!({
            "collections": page,
            "total": total,
            "next_cursor": next_cursor,
        })))
    }

    fn tool_folder_list(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["read"])?;
        let state = self.workspace_state()?;
        let collection_id = required_uuid(params, &["collection_id"])?;
        let parent = optional_uuid(params, &["parent_folder_id", "folder_id"])?;
        let recursive = param_bool(params, "recursive").unwrap_or(false);
        let collection = state
            .workspaces
            .iter()
            .find_map(|workspace| workspace.find_collection(collection_id))
            .ok_or_else(|| {
                ServiceError::NotFound(format!("collection {collection_id} not found"))
            })?;
        let entries = match parent {
            Some(folder_id) => {
                &collection
                    .find_folder(folder_id)
                    .ok_or_else(|| ServiceError::NotFound(format!("folder {folder_id} not found")))?
                    .entries
            }
            None => &collection.entries,
        };
        let redactor = self.redactor(Some(&state));
        let mut folders = Vec::new();
        let mut requests = Vec::new();
        let (folders_found, requests_found) = if recursive {
            collect_entries_flat(entries)
        } else {
            let mut folders = Vec::new();
            let mut requests = Vec::new();
            for entry in entries {
                match entry {
                    CollectionEntry::Folder(folder) => folders.push(folder.clone()),
                    CollectionEntry::Request(request) => requests.push(request.as_ref().clone()),
                }
            }
            (folders, requests)
        };
        for folder in folders_found {
            let mut value = json!({
                "id": folder.id,
                "name": folder.name,
                "collection_id": collection_id,
                "parent_id": parent,
                "variables": folder.variables,
                "entries": folder.entries.len(),
            });
            redactor.redact_value(&mut value);
            folders.push(value);
        }
        for request in requests_found {
            let mut value = json!({
                "id": request.id,
                "name": request.name,
                "description": request.description,
                "method": request.method,
                "url": request.url,
            });
            redactor.redact_value(&mut value);
            requests.push(value);
        }
        Ok(ToolOutcome::ok(json!({
            "collection_id": collection_id,
            "folders": folders,
            "requests": requests,
        })))
    }

    fn tool_request_list(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["read"])?;
        let state = self.workspace_state()?;
        let workspace_id = optional_uuid(params, &["workspace_id"])?;
        let collection_id = optional_uuid(params, &["collection_id"])?;
        let folder_id = optional_uuid(params, &["folder_id"])?;
        let query = param_str(params, "query").unwrap_or("").to_lowercase();
        let method_filter = param_str(params, "method").map(str::to_uppercase);
        let limit = pagination_limit(params)?;
        let offset = pagination_offset(params)?;
        let mut rows = Vec::new();
        let workspaces: Vec<&ApiWorkspace> = match workspace_id {
            Some(id) => vec![state.workspace(Some(id)).map_err(ServiceError::NotFound)?],
            None => state.workspaces.iter().collect(),
        };
        for workspace in workspaces {
            for collection in &workspace.collections {
                if collection_id.is_some_and(|id| id != collection.id) {
                    continue;
                }
                let (folder_path, entries) = if let Some(folder_id) = folder_id {
                    let Some(folder) = collection.find_folder(folder_id) else {
                        continue;
                    };
                    let path =
                        find_folder_parent(&collection.entries, folder_id).unwrap_or_default();
                    (Some(path), &folder.entries)
                } else {
                    (None, &collection.entries)
                };
                let requests = match folder_id {
                    Some(_) => {
                        let mut out = Vec::new();
                        let (_, nested) = collect_entries_flat(entries);
                        out.extend(nested);
                        out
                    }
                    None => collect_entries_flat(&collection.entries).1,
                };
                for request in requests {
                    if let Some(method) = &method_filter
                        && request.method.to_uppercase() != *method
                    {
                        continue;
                    }
                    if !query.is_empty()
                        && !request.name.to_lowercase().contains(&query)
                        && !request.url.to_lowercase().contains(&query)
                    {
                        continue;
                    }
                    rows.push(json!({
                        "id": request.id,
                        "name": request.name,
                        "method": request.method,
                        "url": request.url,
                        "workspace_id": workspace.id,
                        "collection_id": collection.id,
                        "folder_id": folder_path.as_ref().and_then(|path| path.last().copied()),
                    }));
                }
            }
        }
        let total = rows.len();
        let redactor = self.redactor(Some(&state));
        let mut page = rows
            .into_iter()
            .skip(offset)
            .take(limit)
            .collect::<Vec<_>>();
        for row in &mut page {
            redactor.redact_value(row);
        }
        let next_cursor = if offset + page.len() < total {
            Some(crate::tools::encode_cursor(offset + page.len()))
        } else {
            None
        };
        Ok(ToolOutcome::ok(json!({
            "requests": page,
            "total": total,
            "next_cursor": next_cursor,
        })))
    }

    fn tool_request_get(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["read"])?;
        let state = self.workspace_state()?;
        let id = required_uuid(params, &["id", "request_id"])?;
        let (workspace, collection_id, folder_path) = state
            .find_request_workspace(id)
            .ok_or_else(|| ServiceError::NotFound(format!("request {id} not found")))?;
        let request = workspace
            .find_request(id)
            .ok_or_else(|| ServiceError::NotFound(format!("request {id} not found")))?;
        let redactor = self.redactor(Some(&state));
        let mut value = serde_json::to_value(request)?;
        redactor.redact_value(&mut value);
        let mut output = json!({
            "request": value,
            "workspace_id": workspace.id,
            "collection_id": collection_id,
            "folder_path": folder_path,
        });
        redactor.redact_value(&mut output);
        Ok(ToolOutcome::ok(output))
    }

    fn tool_variable_list(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["read"])?;
        let state = self.workspace_state()?;
        let workspace_id = optional_uuid(params, &["workspace_id"])?;
        let collection_id = optional_uuid(params, &["collection_id"])?;
        let folder_id = optional_uuid(params, &["folder_id"])?;
        let request_id = optional_uuid(params, &["request_id", "id"])?;
        let redactor = self.redactor(Some(&state));
        let mut scopes = Vec::new();
        let workspaces: Vec<&ApiWorkspace> = match workspace_id {
            Some(id) => vec![state.workspace(Some(id)).map_err(ServiceError::NotFound)?],
            None => state.workspaces.iter().collect(),
        };
        for workspace in workspaces {
            let mut workspace_value = json!({
                "scope": "workspace",
                "target_id": workspace.id,
                "variables": workspace.variables,
            });
            redactor.redact_value(&mut workspace_value);
            scopes.push(workspace_value);
            for environment in &workspace.environments {
                let mut value = json!({
                    "scope": "environment",
                    "target_id": environment.id,
                    "variables": environment.variables,
                });
                redactor.redact_value(&mut value);
                scopes.push(value);
            }
            for collection in &workspace.collections {
                if collection_id.is_some_and(|id| id != collection.id) {
                    continue;
                }
                let mut value = json!({
                    "scope": "collection",
                    "target_id": collection.id,
                    "variables": collection.variables,
                });
                redactor.redact_value(&mut value);
                scopes.push(value);
                let (folders, requests) = collect_entries_flat(&collection.entries);
                for folder in folders {
                    if folder_id.is_some_and(|id| id != folder.id) {
                        continue;
                    }
                    let mut value = json!({
                        "scope": "folder",
                        "target_id": folder.id,
                        "variables": folder.variables,
                    });
                    redactor.redact_value(&mut value);
                    scopes.push(value);
                }
                for request in requests {
                    if request_id.is_some_and(|id| id != request.id) {
                        continue;
                    }
                    let mut value = json!({
                        "scope": "request",
                        "target_id": request.id,
                        "variables": request.variables,
                    });
                    redactor.redact_value(&mut value);
                    scopes.push(value);
                }
            }
        }
        Ok(ToolOutcome::ok(json!({ "scopes": scopes })))
    }

    fn tool_variable_resolve(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["read"])?;
        let state = self.workspace_state()?;
        let workspace_id = optional_uuid(params, &["workspace_id"])?;
        let collection_id = optional_uuid(params, &["collection_id"])?;
        let folder_path = parse_uuid_array(params, "folder_path")?;
        let request_id = optional_uuid(params, &["request_id", "id"])?;
        let extra_variables = params
            .get("variables")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let workspace = state
            .workspace(workspace_id)
            .map_err(ServiceError::NotFound)?;
        let redactor = self.redactor(Some(&state));
        let mut secret_names = BTreeSet::new();
        let mut values = BTreeMap::new();
        let mut apply = |variables: &[Variable]| -> ServiceResult<()> {
            for variable in variables.iter().filter(|variable| variable.enabled) {
                let name = variable.name.trim();
                if name.is_empty() {
                    return Err(ServiceError::Invalid(
                        "a variable in scope has an empty name".to_owned(),
                    ));
                }
                if variable.secret {
                    secret_names.insert(name.to_owned());
                }
                values.insert(name.to_owned(), variable.resolved_value());
            }
            Ok(())
        };
        apply(&workspace.variables)?;
        if let Some(environment) = workspace
            .active_environment
            .and_then(|id| workspace.find_environment(id))
        {
            apply(&environment.variables)?;
        }
        let mut request = None;
        if let Some(collection_id) = collection_id {
            let collection = workspace.find_collection(collection_id).ok_or_else(|| {
                ServiceError::NotFound(format!("collection {collection_id} not found"))
            })?;
            apply(&collection.variables)?;
            let mut entries = &collection.entries;
            for folder_id in &folder_path {
                let folder = entries
                    .iter()
                    .find_map(|entry| match entry {
                        CollectionEntry::Folder(folder) if folder.id == *folder_id => Some(folder),
                        _ => None,
                    })
                    .ok_or_else(|| {
                        ServiceError::NotFound(format!("folder {folder_id} not found"))
                    })?;
                apply(&folder.variables)?;
                entries = &folder.entries;
            }
            if let Some(request_id) = request_id {
                request = entries.iter().find_map(|entry| match entry {
                    CollectionEntry::Request(request) if request.id == request_id => {
                        Some(request.as_ref())
                    }
                    _ => None,
                });
            }
        } else if let Some(request_id) = request_id {
            request = workspace.find_request(request_id);
        }
        if let Some(request) = request {
            apply(&request.variables)?;
            for variable in &request.variables {
                if variable.secret {
                    secret_names.insert(variable.name.clone());
                }
            }
        }
        if let Some(Value::Object(extra)) = params.get("variables") {
            for (key, value) in extra {
                let text = match value {
                    Value::String(text) => text.clone(),
                    Value::Number(number) => number.to_string(),
                    Value::Bool(flag) => flag.to_string(),
                    _ => continue,
                };
                values.insert(key.clone(), text);
            }
        }
        let resolved =
            resolve_variables(&values).map_err(|error| ServiceError::Invalid(error.to_string()))?;
        let resolved = resolved
            .into_iter()
            .map(|(name, value)| {
                let redacted = if secret_names.contains(&name) {
                    "[REDACTED]".to_owned()
                } else {
                    redactor.redact_text(&value)
                };
                (name, redacted)
            })
            .collect::<BTreeMap<_, _>>();
        let vault_secret_names = self
            .vault
            .lock()
            .map(|vault| vault.names().map(str::to_owned).collect::<Vec<_>>())
            .unwrap_or_default();
        Ok(ToolOutcome::ok(json!({
            "variables": resolved,
            "secret_names": secret_names,
            "vault_secret_names": vault_secret_names,
            "extra_variables": extra_variables.keys().cloned().collect::<Vec<_>>(),
        })))
    }

    fn tool_history_list(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["read"])?;
        let limit = pagination_limit(params)?;
        let offset = pagination_offset(params)?;
        let state = self.workspace_state()?;
        let redactor = self.redactor(Some(&state));
        let action_filter = param_str(params, "action_id");
        let state_filter = param_str(params, "state").map(str::to_uppercase);
        let records = self.with_storage(|storage| Ok(storage.list_executions(5_000)?))?;
        let filtered = records
            .into_iter()
            .filter(|record| action_filter.is_none_or(|id| record.action_id == id))
            .filter(|record| {
                state_filter
                    .as_ref()
                    .is_none_or(|state| record.state.eq_ignore_ascii_case(state))
            })
            .collect::<Vec<_>>();
        let total = filtered.len();
        let mut page = filtered
            .into_iter()
            .skip(offset)
            .take(limit)
            .collect::<Vec<_>>();
        let mut serialized = Vec::with_capacity(page.len());
        for record in page.drain(..) {
            let mut value = serde_json::to_value(&record)?;
            redactor.redact_value(&mut value);
            serialized.push(value);
        }
        let next_cursor = if offset + serialized.len() < total {
            Some(crate::tools::encode_cursor(offset + serialized.len()))
        } else {
            None
        };
        Ok(ToolOutcome::ok(json!({
            "executions": serialized,
            "total": total,
            "next_cursor": next_cursor,
        })))
    }

    fn tool_history_get(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["read"])?;
        let id = required_str(params, &["id", "execution_id"])?;
        let record = self
            .with_storage(|storage| Ok(storage.get_execution(id)?))?
            .ok_or_else(|| ServiceError::NotFound(format!("execution {id} not found")))?;
        let state = self.workspace_state()?;
        let redactor = self.redactor(Some(&state));
        let mut value = serde_json::to_value(record)?;
        redactor.redact_value(&mut value);
        Ok(ToolOutcome::ok(value))
    }

    fn tool_shortcut_list(&self, ctx: &CallContext, _params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["read"])?;
        let state = self.workspace_state()?;
        let redactor = self.redactor(Some(&state));
        let actions = self.with_storage(|storage| Ok(storage.list_actions()?))?;
        let mut shortcuts = Vec::new();
        for action in actions {
            let mut value = serde_json::to_value(&action)?;
            redactor.redact_value(&mut value);
            shortcuts.push(value);
        }
        Ok(ToolOutcome::ok(json!({ "shortcuts": shortcuts })))
    }

    fn tool_webhook_list(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["read"])?;
        let state = self.workspace_state()?;
        let redactor = self.redactor(Some(&state));
        let endpoints = self.with_storage(|storage| {
            Ok(storage
                .get_setting::<Vec<WebhookEndpoint>>(WEBHOOKS_SETTING)?
                .unwrap_or_default())
        })?;
        let now = now_seconds();
        let mut output = json!({
            "webhooks": endpoints.iter().map(|endpoint| json!({
                "id": endpoint.id,
                "name": endpoint.name,
                "duration_hours": endpoint.duration_hours,
                "response_status": endpoint.response_status,
                "response_content_type": endpoint.response_content_type,
                "response_body": endpoint.response_body,
                "active_until": endpoint.active_until,
                "active": endpoint.is_active(now),
            })).collect::<Vec<_>>(),
        });
        if param_bool(params, "include_requests").unwrap_or(false) {
            let requests = self.with_storage(|storage| {
                Ok(storage
                    .get_setting::<Vec<WebhookRequest>>(WEBHOOK_REQUESTS_SETTING)?
                    .unwrap_or_default())
            })?;
            output["requests"] = serde_json::to_value(requests)?;
        }
        redactor.redact_value(&mut output);
        Ok(ToolOutcome::ok(output))
    }

    fn tool_settings_get(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["read"])?;
        let state = self.workspace_state()?;
        let redactor = self.redactor(Some(&state));
        let known_keys = [
            "clipboard.limit",
            "clipboard.paused",
            "clipboard.skip_sensitive",
            "clipboard.history",
            "webhooks.retention",
            "webhooks.endpoints",
            "webhooks.requests",
        ];
        let requested = if let Some(key) = param_str(params, "key") {
            if !known_keys.contains(&key) && !key.starts_with("api.") && !key.starts_with("mcp.") {
                return Err(ServiceError::InvalidParams(format!(
                    "setting '{key}' is not readable through MCP"
                )));
            }
            vec![key]
        } else {
            known_keys.to_vec()
        };
        let mut settings = Map::new();
        for key in requested {
            let value = match key {
                "clipboard.limit" => self
                    .with_storage(|storage| Ok(storage.get_setting::<Value>(key)?))?
                    .unwrap_or(json!(100)),
                "clipboard.paused" => self
                    .with_storage(|storage| Ok(storage.get_setting::<Value>(key)?))?
                    .unwrap_or(json!(false)),
                "clipboard.skip_sensitive" => self
                    .with_storage(|storage| Ok(storage.get_setting::<Value>(key)?))?
                    .unwrap_or(json!(true)),
                "clipboard.history" => {
                    let mut history = self
                        .with_storage(|storage| Ok(storage.get_setting::<Value>(key)?))?
                        .unwrap_or(json!([]));
                    redactor.redact_value(&mut history);
                    if let Some(items) = history.as_array_mut() {
                        for item in items {
                            if let Some(object) = item.as_object_mut() {
                                // Clipboard history is not exposed in full through a
                                // broad settings read; keep only metadata.
                                if let Some(text) = object.get("text").and_then(Value::as_str) {
                                    let preview = if text.chars().count() > 40 {
                                        format!("{}…", text.chars().take(40).collect::<String>())
                                    } else {
                                        text.to_owned()
                                    };
                                    object.insert(
                                        "text".to_owned(),
                                        json!(redactor.redact_text(&preview)),
                                    );
                                }
                                if object.contains_key("png_base64") {
                                    object.insert("image_omitted".to_owned(), json!(true));
                                    object.remove("png_base64");
                                }
                            }
                        }
                    }
                    history
                }
                _ => self
                    .with_storage(|storage| Ok(storage.get_setting::<Value>(key)?))?
                    .unwrap_or(Value::Null),
            };
            settings.insert(key.to_owned(), value);
        }
        let mut output = json!({ "settings": settings });
        redactor.redact_value(&mut output);
        Ok(ToolOutcome::ok(output))
    }

    fn tool_response_inspect(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["read"])?;
        let state = self.workspace_state()?;
        let redactor = self.redactor(Some(&state));
        let status = params.get("status").and_then(Value::as_u64).unwrap_or(0);
        let content_type = param_str(params, "content_type").unwrap_or("").to_owned();
        let headers = params.get("headers").cloned().unwrap_or_else(|| json!({}));
        let raw_body = match params.get("body") {
            Some(Value::String(text)) => text.clone(),
            Some(value) => serde_json::to_string(value)?,
            None => String::new(),
        };
        let body_bytes = raw_body.len();
        let max_bytes = params
            .get("max_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(4_096) as usize;
        let max_bytes = max_bytes.clamp(64, 256 * 1024);
        let pointer = param_str(params, "json_pointer")
            .and_then(normalize_json_pointer)
            .or_else(|| {
                params
                    .get("json_pointer")
                    .and_then(Value::as_str)
                    .and_then(normalize_json_pointer)
            });
        let parsed = serde_json::from_str::<Value>(&raw_body).ok();
        let projection = match &parsed {
            Some(value) => {
                let redacted = redactor.redacted_copy(value);
                match pointer.as_deref() {
                    Some(pointer) => redacted.pointer(pointer).cloned(),
                    None => Some(redacted),
                }
            }
            None => None,
        };
        let preview_source = match &projection {
            Some(value) => serde_json::to_string_pretty(value)?,
            None => raw_body.clone(),
        };
        let preview_redacted = redactor.redact_text(&preview_source);
        let truncated = preview_redacted.len() > max_bytes;
        let mut preview = preview_redacted.clone();
        if truncated {
            let boundary = preview
                .char_indices()
                .map(|(index, _)| index)
                .take_while(|index| *index <= max_bytes)
                .last()
                .unwrap_or(0);
            preview.truncate(boundary);
        }
        let mut output = json!({
            "status": status,
            "headers": headers,
            "content_type": content_type,
            "body_size": body_bytes,
            "truncated": truncated,
            "preview": preview,
            "projection": projection,
            "json_pointer": pointer,
        });
        redactor.redact_value(&mut output);
        Ok(ToolOutcome::ok(output))
    }

    fn tool_secret_list(&self, ctx: &CallContext, _params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["read"])?;
        let names = self
            .vault
            .lock()
            .map_err(|_| ServiceError::Internal("vault lock poisoned".to_owned()))?
            .names()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        Ok(ToolOutcome::ok(json!({ "secrets": names })))
    }

    // ---- Mutating tools ----------------------------------------------------

    fn tool_workspace_create(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let name = required_str(params, &["name"])?.trim().to_owned();
        if name.is_empty() {
            return Err(ServiceError::InvalidParams(
                "name cannot be empty".to_owned(),
            ));
        }
        let mut state = self.workspace_state()?;
        let mut workspace = ApiWorkspace::new(name);
        workspace.add_collection("My APIs");
        let id = workspace.id;
        state.workspaces.push(workspace);
        state.active_id = id;
        self.persist_state(&state)?;
        self.audit_tool(ctx, "workspace.create", &id.to_string());
        Ok(ToolOutcome::ok(
            json!({ "id": id, "name": state.workspace(Some(id)).map_err(ServiceError::NotFound)?.name }),
        ))
    }

    fn tool_workspace_rename(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let id = optional_uuid(params, &["workspace_id", "id"])?;
        let name = required_str(params, &["name"])?.trim().to_owned();
        if name.is_empty() {
            return Err(ServiceError::InvalidParams(
                "name cannot be empty".to_owned(),
            ));
        }
        let mut state = self.workspace_state()?;
        let workspace = state.workspace_mut(id).map_err(ServiceError::NotFound)?;
        let id = workspace.id;
        workspace.name = name;
        self.persist_state(&state)?;
        self.audit_tool(ctx, "workspace.rename", &id.to_string());
        Ok(ToolOutcome::ok(json!({ "id": id })))
    }

    fn tool_workspace_duplicate(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let id = optional_uuid(params, &["workspace_id", "id"])?;
        let name = param_str(params, "name").map(str::to_owned);
        let mut state = self.workspace_state()?;
        let source = state.workspace(id).map_err(ServiceError::NotFound)?.clone();
        let mut duplicate = source.clone();
        regenerate_workspace_ids(&mut duplicate);
        let names = state
            .workspaces
            .iter()
            .map(|workspace| workspace.name.clone())
            .collect::<Vec<_>>();
        duplicate.name = unique_name(
            name.as_deref().unwrap_or(&format!("{} copy", source.name)),
            names.iter(),
        );
        let new_id = duplicate.id;
        state.workspaces.push(duplicate);
        self.persist_state(&state)?;
        self.audit_tool(ctx, "workspace.duplicate", &new_id.to_string());
        Ok(ToolOutcome::ok(
            json!({ "id": new_id, "source_id": source.id }),
        ))
    }

    fn tool_workspace_delete(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let id = required_uuid(params, &["workspace_id", "id"])?;
        let mut state = self.workspace_state()?;
        let index = state
            .workspaces
            .iter()
            .position(|workspace| workspace.id == id)
            .ok_or_else(|| ServiceError::NotFound(format!("workspace {id} not found")))?;
        if state.workspaces.len() <= 1 {
            return Err(ServiceError::Invalid(
                "cannot delete the last workspace".to_owned(),
            ));
        }
        state.workspaces.remove(index);
        if state.active_id == id {
            state.active_id = state.workspaces[0].id;
        }
        self.persist_state(&state)?;
        self.audit_tool(ctx, "workspace.delete", &id.to_string());
        Ok(ToolOutcome::ok(json!({ "deleted": id })))
    }

    fn tool_collection_create(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let workspace_id = optional_uuid(params, &["workspace_id"])?;
        let name = required_str(params, &["name"])?.trim().to_owned();
        if name.is_empty() {
            return Err(ServiceError::InvalidParams(
                "name cannot be empty".to_owned(),
            ));
        }
        let mut state = self.workspace_state()?;
        let workspace = state
            .workspace_mut(workspace_id)
            .map_err(ServiceError::NotFound)?;
        let names = workspace
            .collections
            .iter()
            .map(|collection| collection.name.clone())
            .collect::<Vec<_>>();
        let collection = ApiCollection::new(unique_name(&name, names.iter()));
        let id = collection.id;
        let workspace_id = workspace.id;
        workspace.collections.push(collection);
        self.persist_state(&state)?;
        self.audit_tool(ctx, "collection.create", &id.to_string());
        Ok(ToolOutcome::ok(
            json!({ "id": id, "workspace_id": workspace_id, "name": name }),
        ))
    }

    fn tool_collection_rename(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let id = required_uuid(params, &["id", "collection_id"])?;
        let name = required_str(params, &["name"])?.trim().to_owned();
        if name.is_empty() {
            return Err(ServiceError::InvalidParams(
                "name cannot be empty".to_owned(),
            ));
        }
        let mut state = self.workspace_state()?;
        let collection = state
            .workspaces
            .iter_mut()
            .find_map(|workspace| workspace.find_collection_mut(id))
            .ok_or_else(|| ServiceError::NotFound(format!("collection {id} not found")))?;
        collection.name = name;
        self.persist_state(&state)?;
        self.audit_tool(ctx, "collection.rename", &id.to_string());
        Ok(ToolOutcome::ok(json!({ "id": id })))
    }

    fn tool_collection_duplicate(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let id = required_uuid(params, &["id", "collection_id"])?;
        let target_workspace = optional_uuid(params, &["workspace_id"])?;
        let mut state = self.workspace_state()?;
        let source_workspace = state
            .workspace_of_collection(id)
            .ok_or_else(|| ServiceError::NotFound(format!("collection {id} not found")))?;
        let source = state
            .workspaces
            .iter()
            .find(|workspace| workspace.id == source_workspace)
            .and_then(|workspace| workspace.find_collection(id))
            .cloned()
            .ok_or_else(|| ServiceError::NotFound(format!("collection {id} not found")))?;
        let mut duplicate = source.clone();
        regenerate_collection_ids(&mut duplicate);
        let workspace = state
            .workspace_mut(target_workspace.or(Some(source_workspace)))
            .map_err(ServiceError::NotFound)?;
        let names = workspace
            .collections
            .iter()
            .map(|collection| collection.name.clone())
            .collect::<Vec<_>>();
        duplicate.name = unique_name(
            param_str(params, "name").unwrap_or(&format!("{} copy", source.name)),
            names.iter(),
        );
        let new_id = duplicate.id;
        let workspace_id = workspace.id;
        workspace.collections.push(duplicate);
        self.persist_state(&state)?;
        self.audit_tool(ctx, "collection.duplicate", &new_id.to_string());
        Ok(ToolOutcome::ok(
            json!({ "id": new_id, "workspace_id": workspace_id }),
        ))
    }

    fn tool_collection_delete(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let id = required_uuid(params, &["id", "collection_id"])?;
        let mut state = self.workspace_state()?;
        let mut removed = false;
        for workspace in &mut state.workspaces {
            if let Some(index) = workspace
                .collections
                .iter()
                .position(|collection| collection.id == id)
            {
                workspace.collections.remove(index);
                removed = true;
                break;
            }
        }
        if !removed {
            return Err(ServiceError::NotFound(format!("collection {id} not found")));
        }
        self.persist_state(&state)?;
        self.audit_tool(ctx, "collection.delete", &id.to_string());
        Ok(ToolOutcome::ok(json!({ "deleted": id })))
    }

    fn tool_collection_move(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let id = required_uuid(params, &["id", "collection_id"])?;
        let target_workspace = required_uuid(params, &["workspace_id", "target_workspace_id"])?;
        let mut state = self.workspace_state()?;
        let source_workspace = state
            .workspace_of_collection(id)
            .ok_or_else(|| ServiceError::NotFound(format!("collection {id} not found")))?;
        if source_workspace == target_workspace {
            return Ok(ToolOutcome::ok(
                json!({ "id": id, "workspace_id": target_workspace }),
            ));
        }
        let source_index = state
            .workspaces
            .iter()
            .position(|workspace| workspace.id == source_workspace)
            .ok_or_else(|| ServiceError::NotFound("source workspace not found".to_owned()))?;
        let collection_index = state.workspaces[source_index]
            .collections
            .iter()
            .position(|collection| collection.id == id)
            .ok_or_else(|| ServiceError::NotFound(format!("collection {id} not found")))?;
        let collection = state.workspaces[source_index]
            .collections
            .remove(collection_index);
        let target = state
            .workspace_mut(Some(target_workspace))
            .map_err(ServiceError::NotFound)?;
        let names = target
            .collections
            .iter()
            .map(|item| item.name.clone())
            .collect::<Vec<_>>();
        let mut collection = collection;
        collection.name = unique_name(&collection.name, names.iter());
        target.collections.push(collection);
        self.persist_state(&state)?;
        self.audit_tool(ctx, "collection.move", &id.to_string());
        Ok(ToolOutcome::ok(
            json!({ "id": id, "workspace_id": target_workspace }),
        ))
    }

    fn tool_collection_reorder(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        let result = self.reorder_collection(params);
        if result.is_ok() {
            let id = optional_uuid(params, &["id", "collection_id"])
                .ok()
                .flatten();
            self.audit_tool(
                ctx,
                "collection.reorder",
                &id.map(|value| value.to_string()).unwrap_or_default(),
            );
        }
        result
    }

    fn reorder_collection(&self, params: &Value) -> ServiceResult<ToolOutcome> {
        let id = required_uuid(params, &["id", "collection_id"])?;
        let index = required_index(params)?;
        let mut state = self.workspace_state()?;
        let workspace_id = state
            .workspace_of_collection(id)
            .ok_or_else(|| ServiceError::NotFound(format!("collection {id} not found")))?;
        let workspace = state
            .workspace_mut(Some(workspace_id))
            .map_err(ServiceError::NotFound)?;
        let current = workspace
            .collections
            .iter()
            .position(|item| item.id == id)
            .ok_or_else(|| ServiceError::NotFound(format!("collection {id} not found")))?;
        let item = workspace.collections.remove(current);
        let target = index.min(workspace.collections.len());
        workspace.collections.insert(target, item);
        self.persist_state(&state)?;
        Ok(ToolOutcome::ok(json!({ "id": id, "index": target })))
    }

    fn tool_folder_create(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let collection_id = required_uuid(params, &["collection_id"])?;
        let parent_folder_id = optional_uuid(params, &["parent_folder_id", "folder_id"])?;
        let name = required_str(params, &["name"])?.trim().to_owned();
        if name.is_empty() {
            return Err(ServiceError::InvalidParams(
                "name cannot be empty".to_owned(),
            ));
        }
        let mut state = self.workspace_state()?;
        let collection = state
            .workspaces
            .iter_mut()
            .find_map(|workspace| workspace.find_collection_mut(collection_id))
            .ok_or_else(|| {
                ServiceError::NotFound(format!("collection {collection_id} not found"))
            })?;
        let folder_id = collection
            .add_folder(parent_folder_id, name)
            .ok_or_else(|| ServiceError::Invalid("parent folder was not found".to_owned()))?;
        self.persist_state(&state)?;
        self.audit_tool(ctx, "folder.create", &folder_id.to_string());
        Ok(ToolOutcome::ok(
            json!({ "id": folder_id, "collection_id": collection_id }),
        ))
    }

    fn tool_folder_rename(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let id = required_uuid(params, &["id", "folder_id"])?;
        let name = required_str(params, &["name"])?.trim().to_owned();
        if name.is_empty() {
            return Err(ServiceError::InvalidParams(
                "name cannot be empty".to_owned(),
            ));
        }
        let mut state = self.workspace_state()?;
        let folder = state
            .workspaces
            .iter_mut()
            .find_map(|workspace| workspace.find_folder_mut(id))
            .ok_or_else(|| ServiceError::NotFound(format!("folder {id} not found")))?;
        folder.name = name;
        self.persist_state(&state)?;
        self.audit_tool(ctx, "folder.rename", &id.to_string());
        Ok(ToolOutcome::ok(json!({ "id": id })))
    }

    fn tool_folder_duplicate(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let id = required_uuid(params, &["id", "folder_id"])?;
        let mut state = self.workspace_state()?;
        let (workspace_id, collection_id, parent_path) = state
            .workspace_of_folder(id)
            .ok_or_else(|| ServiceError::NotFound(format!("folder {id} not found")))?;
        let source = state
            .workspaces
            .iter()
            .find(|workspace| workspace.id == workspace_id)
            .and_then(|workspace| workspace.find_folder(id))
            .cloned()
            .ok_or_else(|| ServiceError::NotFound(format!("folder {id} not found")))?;
        let mut duplicate = source.clone();
        regenerate_folder_ids(&mut duplicate);
        let parent_id = parent_path.last().copied();
        let collection = state
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == workspace_id)
            .and_then(|workspace| workspace.find_collection_mut(collection_id))
            .ok_or_else(|| {
                ServiceError::NotFound(format!("collection {collection_id} not found"))
            })?;
        let entries = match parent_id {
            Some(parent) => {
                &mut collection
                    .find_folder_mut(parent)
                    .ok_or_else(|| ServiceError::NotFound(format!("folder {parent} not found")))?
                    .entries
            }
            None => &mut collection.entries,
        };
        let sibling_names = entries
            .iter()
            .map(|entry| match entry {
                CollectionEntry::Folder(folder) => folder.name.clone(),
                CollectionEntry::Request(request) => request.name.clone(),
            })
            .collect::<Vec<_>>();
        duplicate.name = unique_name(
            param_str(params, "name").unwrap_or(&format!("{} copy", source.name)),
            sibling_names.iter(),
        );
        let new_id = duplicate.id;
        entries.push(CollectionEntry::Folder(duplicate));
        self.persist_state(&state)?;
        self.audit_tool(ctx, "folder.duplicate", &new_id.to_string());
        Ok(ToolOutcome::ok(json!({ "id": new_id })))
    }

    fn tool_folder_delete(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let id = required_uuid(params, &["id", "folder_id"])?;
        let mut state = self.workspace_state()?;
        let removed = state
            .workspaces
            .iter_mut()
            .any(|workspace| workspace.remove_entry(id));
        if !removed {
            return Err(ServiceError::NotFound(format!("folder {id} not found")));
        }
        self.persist_state(&state)?;
        self.audit_tool(ctx, "folder.delete", &id.to_string());
        Ok(ToolOutcome::ok(json!({ "deleted": id })))
    }

    fn tool_folder_move(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let id = required_uuid(params, &["id", "folder_id"])?;
        let target_collection_id =
            required_uuid(params, &["collection_id", "target_collection_id"])?;
        let target_folder_id = optional_uuid(params, &["parent_folder_id", "target_folder_id"])?;
        if target_folder_id == Some(id) {
            return Err(ServiceError::Invalid(
                "cannot move a folder into itself".to_owned(),
            ));
        }
        let mut state = self.workspace_state()?;
        let (workspace_id, source_collection_id, source_parent_path) = state
            .workspace_of_folder(id)
            .ok_or_else(|| ServiceError::NotFound(format!("folder {id} not found")))?;
        let parent = source_parent_path.last().copied();
        let source_collection = state
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == workspace_id)
            .and_then(|workspace| workspace.find_collection_mut(source_collection_id))
            .ok_or_else(|| ServiceError::NotFound("source collection not found".to_owned()))?;
        let folder_index = match parent {
            Some(parent) => source_collection
                .find_folder_mut(parent)
                .ok_or_else(|| ServiceError::NotFound("parent folder not found".to_owned()))?
                .entries
                .iter()
                .position(
                    |entry| matches!(entry, CollectionEntry::Folder(folder) if folder.id == id),
                ),
            None => source_collection.entries.iter().position(
                |entry| matches!(entry, CollectionEntry::Folder(folder) if folder.id == id),
            ),
        };
        let Some(folder_index) = folder_index else {
            return Err(ServiceError::NotFound(format!("folder {id} not found")));
        };
        let folder = match parent {
            Some(parent) => match source_collection
                .find_folder_mut(parent)
                .unwrap()
                .entries
                .remove(folder_index)
            {
                CollectionEntry::Folder(folder) => folder,
                _ => unreachable!(),
            },
            None => match source_collection.entries.remove(folder_index) {
                CollectionEntry::Folder(folder) => folder,
                _ => unreachable!(),
            },
        };
        let target_collection = state
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == workspace_id)
            .and_then(|workspace| workspace.find_collection_mut(target_collection_id))
            .ok_or_else(|| {
                ServiceError::NotFound(format!("collection {target_collection_id} not found"))
            })?;
        if let Some(target_parent) = target_folder_id {
            target_collection
                .find_folder_mut(target_parent)
                .ok_or_else(|| ServiceError::NotFound(format!("folder {target_parent} not found")))?
                .entries
                .push(CollectionEntry::Folder(folder));
        } else {
            target_collection
                .entries
                .push(CollectionEntry::Folder(folder));
        }
        self.persist_state(&state)?;
        self.audit_tool(ctx, "folder.move", &id.to_string());
        Ok(ToolOutcome::ok(
            json!({ "id": id, "collection_id": target_collection_id, "parent_folder_id": target_folder_id }),
        ))
    }

    fn tool_folder_reorder(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let id = required_uuid(params, &["id", "folder_id"])?;
        let index = required_index(params)?;
        let mut state = self.workspace_state()?;
        let (workspace_id, collection_id, parent_path) = state
            .workspace_of_folder(id)
            .ok_or_else(|| ServiceError::NotFound(format!("folder {id} not found")))?;
        let parent = parent_path.last().copied();
        let collection = state
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == workspace_id)
            .and_then(|workspace| workspace.find_collection_mut(collection_id))
            .ok_or_else(|| ServiceError::NotFound("collection not found".to_owned()))?;
        let entries = match parent {
            Some(parent) => {
                &mut collection
                    .find_folder_mut(parent)
                    .ok_or_else(|| ServiceError::NotFound("parent folder not found".to_owned()))?
                    .entries
            }
            None => &mut collection.entries,
        };
        let current = entries
            .iter()
            .position(|entry| entry_id(entry) == id)
            .ok_or_else(|| ServiceError::NotFound(format!("folder {id} not found")))?;
        let entry = entries.remove(current);
        let target = index.min(entries.len());
        entries.insert(target, entry);
        self.persist_state(&state)?;
        self.audit_tool(ctx, "folder.reorder", &id.to_string());
        Ok(ToolOutcome::ok(json!({ "id": id, "index": target })))
    }

    fn tool_request_create(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let collection_id = required_uuid(params, &["collection_id"])?;
        let folder_id = optional_uuid(params, &["folder_id", "parent_folder_id"])?;
        let name = required_str(params, &["name"])?.trim().to_owned();
        if name.is_empty() {
            return Err(ServiceError::InvalidParams(
                "name cannot be empty".to_owned(),
            ));
        }
        let mut request = ApiRequest::new(name);
        apply_request_fields(&mut request, params, false)?;
        if params.get("body").is_none() {
            request.body = ApiBody::None;
        }
        let mut state = self.workspace_state()?;
        let collection = state
            .workspaces
            .iter_mut()
            .find_map(|workspace| workspace.find_collection_mut(collection_id))
            .ok_or_else(|| {
                ServiceError::NotFound(format!("collection {collection_id} not found"))
            })?;
        let id = request.id;
        let entries = match folder_id {
            Some(parent) => {
                &mut collection
                    .find_folder_mut(parent)
                    .ok_or_else(|| ServiceError::NotFound(format!("folder {parent} not found")))?
                    .entries
            }
            None => &mut collection.entries,
        };
        entries.push(CollectionEntry::Request(Box::new(request)));
        self.persist_state(&state)?;
        self.audit_tool(ctx, "request.create", &id.to_string());
        Ok(ToolOutcome::ok(
            json!({ "id": id, "collection_id": collection_id, "folder_id": folder_id }),
        ))
    }

    fn tool_request_update(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let id = required_uuid(params, &["id", "request_id"])?;
        let mut state = self.workspace_state()?;
        let request = state
            .workspaces
            .iter_mut()
            .find_map(|workspace| workspace.find_request_mut(id))
            .ok_or_else(|| ServiceError::NotFound(format!("request {id} not found")))?;
        apply_request_fields(request, params, true)?;
        request.id = id;
        self.persist_state(&state)?;
        self.audit_tool(ctx, "request.update", &id.to_string());
        Ok(ToolOutcome::ok(json!({ "id": id })))
    }

    fn tool_request_duplicate(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let id = required_uuid(params, &["id", "request_id"])?;
        let target_collection = optional_uuid(params, &["collection_id"])?;
        let target_folder = optional_uuid(params, &["folder_id", "parent_folder_id"])?;
        let mut state = self.workspace_state()?;
        let (workspace_id, source_collection_id, _) = state
            .find_request_workspace(id)
            .map(|(workspace, collection_id, path)| (workspace.id, collection_id, path))
            .ok_or_else(|| ServiceError::NotFound(format!("request {id} not found")))?;
        let source = state
            .workspaces
            .iter()
            .find(|workspace| workspace.id == workspace_id)
            .and_then(|workspace| workspace.find_request(id))
            .cloned()
            .ok_or_else(|| ServiceError::NotFound(format!("request {id} not found")))?;
        let mut duplicate = source.clone();
        regenerate_request_id(&mut duplicate);
        let name = param_str(params, "name")
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{} copy", source.name));
        duplicate.name = name;
        let destination_collection = target_collection.unwrap_or(source_collection_id);
        let collection = state
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == workspace_id)
            .and_then(|workspace| workspace.find_collection_mut(destination_collection))
            .ok_or_else(|| {
                ServiceError::NotFound(format!("collection {destination_collection} not found"))
            })?;
        let new_id = duplicate.id;
        match target_folder {
            Some(folder_id) => collection
                .find_folder_mut(folder_id)
                .ok_or_else(|| ServiceError::NotFound(format!("folder {folder_id} not found")))?
                .entries
                .push(CollectionEntry::Request(Box::new(duplicate))),
            None => collection
                .entries
                .push(CollectionEntry::Request(Box::new(duplicate))),
        }
        self.persist_state(&state)?;
        self.audit_tool(ctx, "request.duplicate", &new_id.to_string());
        Ok(ToolOutcome::ok(
            json!({ "id": new_id, "collection_id": destination_collection }),
        ))
    }

    fn tool_request_delete(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let id = required_uuid(params, &["id", "request_id"])?;
        let mut state = self.workspace_state()?;
        let removed = state
            .workspaces
            .iter_mut()
            .any(|workspace| workspace.remove_entry(id));
        if !removed {
            return Err(ServiceError::NotFound(format!("request {id} not found")));
        }
        self.persist_state(&state)?;
        self.audit_tool(ctx, "request.delete", &id.to_string());
        Ok(ToolOutcome::ok(json!({ "deleted": id })))
    }

    fn tool_request_move(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let id = required_uuid(params, &["id", "request_id"])?;
        let collection_id = required_uuid(params, &["collection_id", "target_collection_id"])?;
        let folder_id = optional_uuid(params, &["folder_id", "target_folder_id"])?;
        let mut state = self.workspace_state()?;
        let workspace_id = state
            .find_request_workspace(id)
            .map(|(workspace, _, _)| workspace.id)
            .ok_or_else(|| ServiceError::NotFound(format!("request {id} not found")))?;
        let workspace = state
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == workspace_id)
            .ok_or_else(|| ServiceError::NotFound("workspace not found".to_owned()))?;
        if !workspace.move_request(id, collection_id, folder_id) {
            return Err(ServiceError::NotFound(
                "request, target collection or folder was not found".to_owned(),
            ));
        }
        self.persist_state(&state)?;
        self.audit_tool(ctx, "request.move", &id.to_string());
        Ok(ToolOutcome::ok(
            json!({ "id": id, "collection_id": collection_id, "folder_id": folder_id }),
        ))
    }

    fn tool_request_reorder(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let id = required_uuid(params, &["id", "request_id"])?;
        let index = required_index(params)?;
        let mut state = self.workspace_state()?;
        let (workspace_id, collection_id, folder_path) = state
            .find_request_workspace(id)
            .map(|(workspace, collection_id, path)| (workspace.id, collection_id, path))
            .ok_or_else(|| ServiceError::NotFound(format!("request {id} not found")))?;
        let parent = folder_path.last().copied();
        let collection = state
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == workspace_id)
            .and_then(|workspace| workspace.find_collection_mut(collection_id))
            .ok_or_else(|| ServiceError::NotFound("collection not found".to_owned()))?;
        let entries = match parent {
            Some(parent) => {
                &mut collection
                    .find_folder_mut(parent)
                    .ok_or_else(|| ServiceError::NotFound("folder not found".to_owned()))?
                    .entries
            }
            None => &mut collection.entries,
        };
        let current = entries
            .iter()
            .position(|entry| entry_id(entry) == id)
            .ok_or_else(|| ServiceError::NotFound(format!("request {id} not found")))?;
        let entry = entries.remove(current);
        let target = index.min(entries.len());
        entries.insert(target, entry);
        self.persist_state(&state)?;
        self.audit_tool(ctx, "request.reorder", &id.to_string());
        Ok(ToolOutcome::ok(json!({ "id": id, "index": target })))
    }

    fn tool_environment_create(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let workspace_id = optional_uuid(params, &["workspace_id"])?;
        let name = required_str(params, &["name"])?.trim().to_owned();
        if name.is_empty() {
            return Err(ServiceError::InvalidParams(
                "name cannot be empty".to_owned(),
            ));
        }
        let mut state = self.workspace_state()?;
        let workspace = state
            .workspace_mut(workspace_id)
            .map_err(ServiceError::NotFound)?;
        let id = workspace.add_environment(name);
        let workspace_id = workspace.id;
        self.persist_state(&state)?;
        self.audit_tool(ctx, "environment.create", &id.to_string());
        Ok(ToolOutcome::ok(
            json!({ "id": id, "workspace_id": workspace_id }),
        ))
    }

    fn tool_environment_rename(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let id = required_uuid(params, &["id", "environment_id"])?;
        let name = required_str(params, &["name"])?.trim().to_owned();
        if name.is_empty() {
            return Err(ServiceError::InvalidParams(
                "name cannot be empty".to_owned(),
            ));
        }
        let mut state = self.workspace_state()?;
        let environment = state
            .workspaces
            .iter_mut()
            .find_map(|workspace| workspace.find_environment_mut(id))
            .ok_or_else(|| ServiceError::NotFound(format!("environment {id} not found")))?;
        environment.name = name;
        self.persist_state(&state)?;
        self.audit_tool(ctx, "environment.rename", &id.to_string());
        Ok(ToolOutcome::ok(json!({ "id": id })))
    }

    fn tool_environment_delete(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let id = required_uuid(params, &["id", "environment_id"])?;
        let mut state = self.workspace_state()?;
        let mut removed = false;
        for workspace in &mut state.workspaces {
            if let Some(index) = workspace
                .environments
                .iter()
                .position(|environment| environment.id == id)
            {
                workspace.environments.remove(index);
                if workspace.active_environment == Some(id) {
                    workspace.active_environment =
                        workspace.environments.first().map(|item| item.id);
                }
                removed = true;
                break;
            }
        }
        if !removed {
            return Err(ServiceError::NotFound(format!(
                "environment {id} not found"
            )));
        }
        self.persist_state(&state)?;
        self.audit_tool(ctx, "environment.delete", &id.to_string());
        Ok(ToolOutcome::ok(json!({ "deleted": id })))
    }

    fn tool_environment_select(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let workspace_id = optional_uuid(params, &["workspace_id"])?;
        let environment_id = optional_uuid(params, &["environment_id", "id"])?;
        let mut state = self.workspace_state()?;
        let workspace = state
            .workspace_mut(workspace_id)
            .map_err(ServiceError::NotFound)?;
        if let Some(environment_id) = environment_id
            && workspace.find_environment(environment_id).is_none()
        {
            return Err(ServiceError::NotFound(format!(
                "environment {environment_id} not found"
            )));
        }
        workspace.active_environment = environment_id;
        let workspace_id = workspace.id;
        self.persist_state(&state)?;
        self.audit_tool(ctx, "environment.select", &workspace_id.to_string());
        Ok(ToolOutcome::ok(json!({
            "workspace_id": workspace_id,
            "active_environment": environment_id,
        })))
    }

    fn tool_variable_set(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let scope = required_str(params, &["scope"])?.to_ascii_lowercase();
        let secret = param_bool(params, "secret").unwrap_or(false)
            || param_bool(params, "write_only").unwrap_or(false);
        if secret {
            Self::require(ctx, &["secrets:write"])?;
        }
        let name = required_str(params, &["name"])?.trim().to_owned();
        if name.is_empty() {
            return Err(ServiceError::InvalidParams(
                "name cannot be empty".to_owned(),
            ));
        }
        let value = required_str(params, &["value"])?.to_owned();
        let kind = match param_str(params, "kind").unwrap_or("text") {
            "text" => VariableKind::Text,
            "select" => VariableKind::Select,
            other => {
                return Err(ServiceError::InvalidParams(format!(
                    "unknown variable kind '{other}'"
                )));
            }
        };
        let options = params
            .get("options")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let enabled = param_bool(params, "enabled").unwrap_or(true);
        let mode = param_str(params, "mode");
        let mut state = self.workspace_state()?;
        let target_variables = variable_scope_mut(&mut state, params, &scope)?;
        let existing = target_variables
            .iter()
            .position(|variable| variable.name == name);
        let variable_id;
        if existing.is_none() && mode == Some("update") {
            return Err(ServiceError::NotFound(format!(
                "variable '{name}' was not found in scope '{scope}'"
            )));
        }
        let mut effective_secret = secret;
        if let Some(index) = existing {
            let variable = &mut target_variables[index];
            variable.value = value;
            variable.enabled = enabled;
            if let Some(explicit) = param_bool(params, "secret") {
                variable.secret = explicit;
            } else if param_bool(params, "write_only") == Some(true) {
                variable.secret = true;
            }
            effective_secret = variable.secret;
            if param_str(params, "kind").is_some() {
                variable.kind = kind;
            }
            if params.get("options").is_some() {
                variable.options = options;
            }
            variable.ensure_select_value();
            variable_id = variable.id;
        } else {
            let mut variable = if kind == VariableKind::Select {
                Variable::select(name.clone(), value, options)
            } else {
                Variable::new(name.clone(), value)
            };
            variable.enabled = enabled;
            variable.secret = secret;
            variable_id = variable.id;
            target_variables.push(variable);
        }
        self.persist_state(&state)?;
        let target = params
            .get("target_id")
            .and_then(Value::as_str)
            .unwrap_or(&scope)
            .to_owned();
        self.audit_tool(ctx, "variable.set", &format!("{scope}:{target}:{name}"));
        Ok(ToolOutcome::ok(json!({
            "id": variable_id,
            "scope": scope,
            "name": name,
            "secret": effective_secret,
            "value": if effective_secret { json!("[REDACTED]") } else { json!(params.get("value")) },
        })))
    }

    fn tool_variable_delete(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let scope = required_str(params, &["scope"])?.to_ascii_lowercase();
        if scope == "vault" || scope == "secret" {
            return self.tool_secret_delete(ctx, params);
        }
        let name = required_str(params, &["name"])?.trim().to_owned();
        let id = optional_uuid(params, &["id"])?;
        let mut state = self.workspace_state()?;
        let variables = variable_scope_mut(&mut state, params, &scope)?;
        let before = variables.len();
        variables
            .retain(|variable| !(variable.name == name || id.is_some_and(|id| variable.id == id)));
        if variables.len() == before {
            return Err(ServiceError::NotFound(format!(
                "variable '{name}' was not found in scope '{scope}'"
            )));
        }
        self.persist_state(&state)?;
        self.audit_tool(ctx, "variable.delete", &format!("{scope}:{name}"));
        Ok(ToolOutcome::ok(json!({ "deleted": name, "scope": scope })))
    }

    fn tool_history_clear(&self, ctx: &CallContext, _params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let removed = self.with_storage_mut(|storage| Ok(storage.clear_executions()?))?;
        self.audit_tool(ctx, "history.clear", "");
        Ok(ToolOutcome::ok(json!({ "removed": removed })))
    }

    async fn tool_history_replay(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["execute"])?;
        let execution_id = required_str(params, &["id", "execution_id"])?;
        let record = self
            .with_storage(|storage| Ok(storage.get_execution(execution_id)?))?
            .ok_or_else(|| ServiceError::NotFound(format!("execution {execution_id} not found")))?;
        let action_id = Uuid::parse_str(&record.action_id).map_err(|_| {
            ServiceError::Invalid(format!(
                "execution {execution_id} does not reference a replayable request or shortcut"
            ))
        })?;
        let state = self.workspace_state()?;
        if state.find_request_workspace(action_id).is_some() {
            let (prepared, input) = self.prepare_request_execution(&state, action_id, params)?;
            let result = self
                .execute_action_with_audit(
                    ctx,
                    &prepared,
                    input,
                    params,
                    "history.replay",
                    execution_id,
                )
                .await?;
            return Ok(ToolOutcome::ok(result));
        }
        let action = self
            .with_storage(|storage| Ok(storage.list_actions()?))?
            .into_iter()
            .find(|action| action.id == action_id)
            .ok_or_else(|| {
                ServiceError::NotFound(format!(
                    "neither a request nor a shortcut matches execution target {action_id}"
                ))
            })?;
        let mut action = action;
        let input = if let Some(request_id) = request_id_from_action(&action) {
            let (prepared, input) = self.prepare_request_execution(&state, request_id, params)?;
            action.execution = prepared.execution;
            action.response = prepared.response;
            input
        } else {
            let input_text = param_str(params, "input_text")
                .or_else(|| param_str(params, "text"))
                .unwrap_or("")
                .to_owned();
            let mut input = ExecutionInput::default().with_text(input_text);
            if let Some(Value::Object(extra)) = params.get("variables") {
                for (key, value) in extra {
                    if let Some(text) = value.as_str() {
                        input.values.insert(key.clone(), json!(text));
                    }
                }
            }
            self.inject_vault(&mut input)?;
            input
        };
        let result = self
            .execute_action(ctx, &action, input, params, "history.replay", execution_id)
            .await?;
        Ok(ToolOutcome::ok(result))
    }

    fn tool_shortcut_create(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let mut action = if let Some(action) = params.get("action") {
            serde_json::from_value::<ActionDefinition>(action.clone())
                .map_err(|error| ServiceError::InvalidParams(format!("invalid action: {error}")))?
        } else {
            let name = required_str(params, &["name"])?.trim().to_owned();
            if name.is_empty() {
                return Err(ServiceError::InvalidParams(
                    "name cannot be empty".to_owned(),
                ));
            }
            let mut action = ActionDefinition::new(name);
            apply_action_fields(&mut action, params)?;
            action
        };
        if let Some(request_id) = optional_uuid(params, &["request_id"])? {
            link_action_to_request(self, &mut action, request_id, params)?;
        } else if params.get("request_id").is_some() {
            return Err(ServiceError::InvalidParams(
                "request_id must be a UUID".to_owned(),
            ));
        }
        action
            .validate()
            .map_err(|error| ServiceError::Invalid(error.to_string()))?;
        let id = action.id;
        self.with_storage_mut(|storage| {
            storage.save_action(&action)?;
            Ok(())
        })?;
        self.audit_tool(ctx, "shortcut.create", &id.to_string());
        let redactor = self.current_redactor();
        let mut value = serde_json::to_value(&action)?;
        redactor.redact_value(&mut value);
        Ok(ToolOutcome::ok(json!({ "id": id, "shortcut": value })))
    }

    fn tool_shortcut_update(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let id = required_uuid(params, &["id", "shortcut_id"])?;
        let mut actions = self.with_storage(|storage| Ok(storage.list_actions()?))?;
        let index = actions
            .iter()
            .position(|action| action.id == id)
            .ok_or_else(|| ServiceError::NotFound(format!("shortcut {id} not found")))?;
        let mut action = actions.remove(index);
        if let Some(patch) = params.get("action") {
            action = serde_json::from_value::<ActionDefinition>(patch.clone())
                .map_err(|error| ServiceError::InvalidParams(format!("invalid action: {error}")))?;
            action.id = id;
        }
        apply_action_fields(&mut action, params)?;
        if let Some(request_id) = optional_uuid(params, &["request_id"])? {
            link_action_to_request(self, &mut action, request_id, params)?;
        }
        action.id = id;
        action
            .validate()
            .map_err(|error| ServiceError::Invalid(error.to_string()))?;
        self.with_storage_mut(|storage| {
            storage.save_action(&action)?;
            Ok(())
        })?;
        self.audit_tool(ctx, "shortcut.update", &id.to_string());
        let redactor = self.current_redactor();
        let mut value = serde_json::to_value(&action)?;
        redactor.redact_value(&mut value);
        Ok(ToolOutcome::ok(json!({ "id": id, "shortcut": value })))
    }

    fn tool_shortcut_delete(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["write"])?;
        let id = required_uuid(params, &["id", "shortcut_id"])?;
        let deleted =
            self.with_storage_mut(|storage| Ok(storage.delete_action(&id.to_string())?))?;
        if !deleted {
            return Err(ServiceError::NotFound(format!("shortcut {id} not found")));
        }
        self.audit_tool(ctx, "shortcut.delete", &id.to_string());
        Ok(ToolOutcome::ok(json!({ "deleted": id })))
    }

    async fn tool_shortcut_run(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["execute"])?;
        let id = required_uuid(params, &["id", "shortcut_id"])?;
        let action = self
            .with_storage(|storage| Ok(storage.list_actions()?))?
            .into_iter()
            .find(|action| action.id == id)
            .ok_or_else(|| ServiceError::NotFound(format!("shortcut {id} not found")))?;
        let state = self.workspace_state()?;
        let mut action = action;
        let input = if let Some(request_id) = request_id_from_action(&action) {
            if state.find_request_workspace(request_id).is_some() {
                let (prepared, input) =
                    self.prepare_request_execution(&state, request_id, params)?;
                action.execution = prepared.execution;
                action.response = prepared.response;
                input
            } else {
                return Err(ServiceError::NotFound(format!(
                    "request {request_id} linked to the shortcut was not found"
                )));
            }
        } else {
            let input_text = param_str(params, "input_text")
                .or_else(|| param_str(params, "text"))
                .unwrap_or("")
                .to_owned();
            let mut input = ExecutionInput::default().with_text(input_text);
            if let Some(Value::Object(extra)) = params.get("variables") {
                for (key, value) in extra {
                    if let Some(text) = value.as_str() {
                        input.values.insert(key.clone(), json!(text));
                    }
                }
            }
            self.inject_vault(&mut input)?;
            input
        };
        let result = self
            .execute_action(ctx, &action, input, params, "shortcut.run", &id.to_string())
            .await?;
        Ok(ToolOutcome::ok(result))
    }

    fn tool_webhook_create(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["webhooks"])?;
        let name = required_str(params, &["name"])?.trim().to_owned();
        if name.is_empty() {
            return Err(ServiceError::InvalidParams(
                "name cannot be empty".to_owned(),
            ));
        }
        let mut endpoint = WebhookEndpoint::new(name);
        apply_webhook_fields(&mut endpoint, params)?;
        let id = endpoint.id;
        self.with_storage_mut(|storage| {
            let mut endpoints = storage
                .get_setting::<Vec<WebhookEndpoint>>(WEBHOOKS_SETTING)?
                .unwrap_or_default();
            endpoints.push(endpoint.clone());
            storage.set_setting(WEBHOOKS_SETTING, &endpoints)?;
            Ok(())
        })?;
        self.audit_tool(ctx, "webhook.create", &id.to_string());
        Ok(ToolOutcome::ok(json!({ "webhook": endpoint })))
    }

    fn tool_webhook_update(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["webhooks"])?;
        let id = required_uuid(params, &["id", "webhook_id"])?;
        let mut endpoints = self.with_storage(|storage| {
            Ok(storage
                .get_setting::<Vec<WebhookEndpoint>>(WEBHOOKS_SETTING)?
                .unwrap_or_default())
        })?;
        let endpoint = endpoints
            .iter_mut()
            .find(|endpoint| endpoint.id == id)
            .ok_or_else(|| ServiceError::NotFound(format!("webhook {id} not found")))?;
        apply_webhook_fields(endpoint, params)?;
        let updated = endpoint.clone();
        self.with_storage_mut(|storage| {
            storage.set_setting(WEBHOOKS_SETTING, &endpoints)?;
            Ok(())
        })?;
        self.sync_webhook_runtime(&endpoints);
        self.audit_tool(ctx, "webhook.update", &id.to_string());
        Ok(ToolOutcome::ok(json!({ "webhook": updated })))
    }

    fn tool_webhook_delete(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["webhooks"])?;
        let id = required_uuid(params, &["id", "webhook_id"])?;
        let mut endpoints = self.with_storage(|storage| {
            Ok(storage
                .get_setting::<Vec<WebhookEndpoint>>(WEBHOOKS_SETTING)?
                .unwrap_or_default())
        })?;
        let before = endpoints.len();
        endpoints.retain(|endpoint| endpoint.id != id);
        if endpoints.len() == before {
            return Err(ServiceError::NotFound(format!("webhook {id} not found")));
        }
        self.with_storage_mut(|storage| {
            storage.set_setting(WEBHOOKS_SETTING, &endpoints)?;
            let mut requests = storage
                .get_setting::<Vec<WebhookRequest>>(WEBHOOK_REQUESTS_SETTING)?
                .unwrap_or_default();
            requests.retain(|request| request.webhook_id != id);
            storage.set_setting(WEBHOOK_REQUESTS_SETTING, &requests)?;
            Ok(())
        })?;
        self.sync_webhook_runtime(&endpoints);
        self.audit_tool(ctx, "webhook.delete", &id.to_string());
        Ok(ToolOutcome::ok(json!({ "deleted": id })))
    }

    fn tool_webhook_start(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["webhooks"])?;
        let id = required_uuid(params, &["id", "webhook_id"])?;
        let mut endpoints = self.with_storage(|storage| {
            Ok(storage
                .get_setting::<Vec<WebhookEndpoint>>(WEBHOOKS_SETTING)?
                .unwrap_or_default())
        })?;
        let endpoint = endpoints
            .iter_mut()
            .find(|endpoint| endpoint.id == id)
            .ok_or_else(|| ServiceError::NotFound(format!("webhook {id} not found")))?;
        if let Some(duration) = params.get("duration_hours").and_then(Value::as_u64) {
            if !(1..=168).contains(&duration) {
                return Err(ServiceError::InvalidParams(
                    "duration_hours must be between 1 and 168".to_owned(),
                ));
            }
            endpoint.duration_hours = duration as u16;
        }
        if endpoint.duration_hours == 0 || endpoint.duration_hours > 168 {
            return Err(ServiceError::InvalidParams(
                "duration_hours must be between 1 and 168".to_owned(),
            ));
        }
        endpoint.active_until =
            Some(now_seconds().saturating_add(u64::from(endpoint.duration_hours) * 3_600));
        let updated = endpoint.clone();
        self.with_storage_mut(|storage| {
            storage.set_setting(WEBHOOKS_SETTING, &endpoints)?;
            Ok(())
        })?;
        let address = self.ensure_webhook_runtime(&endpoints)?;
        let local_url = format!("http://{address}/hooks/{id}");
        self.audit_tool(ctx, "webhook.start", &id.to_string());
        Ok(ToolOutcome::ok(json!({
            "webhook": updated,
            "local_url": local_url,
        })))
    }

    fn tool_webhook_stop(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["webhooks"])?;
        let id = required_uuid(params, &["id", "webhook_id"])?;
        let mut endpoints = self.with_storage(|storage| {
            Ok(storage
                .get_setting::<Vec<WebhookEndpoint>>(WEBHOOKS_SETTING)?
                .unwrap_or_default())
        })?;
        let endpoint = endpoints
            .iter_mut()
            .find(|endpoint| endpoint.id == id)
            .ok_or_else(|| ServiceError::NotFound(format!("webhook {id} not found")))?;
        endpoint.active_until = None;
        let updated = endpoint.clone();
        self.with_storage_mut(|storage| {
            storage.set_setting(WEBHOOKS_SETTING, &endpoints)?;
            Ok(())
        })?;
        self.sync_webhook_runtime(&endpoints);
        self.audit_tool(ctx, "webhook.stop", &id.to_string());
        Ok(ToolOutcome::ok(json!({ "webhook": updated })))
    }

    pub fn persist_webhook_request(&self, request: WebhookRequest) {
        let _ = self.with_storage_mut(|storage| {
            let retention = storage
                .get_setting::<usize>(WEBHOOK_RETENTION_SETTING)?
                .unwrap_or(20)
                .clamp(1, 1_000);
            let mut requests = storage
                .get_setting::<Vec<WebhookRequest>>(WEBHOOK_REQUESTS_SETTING)?
                .unwrap_or_default();
            requests.push(request);
            if requests.len() > retention {
                let excess = requests.len() - retention;
                requests.drain(0..excess);
            }
            storage.set_setting(WEBHOOK_REQUESTS_SETTING, &requests)?;
            Ok(())
        });
    }

    fn ensure_webhook_runtime(
        &self,
        endpoints: &[WebhookEndpoint],
    ) -> ServiceResult<std::net::SocketAddr> {
        let mut slot = self
            .webhook_runtime
            .lock()
            .map_err(|_| ServiceError::Internal("webhook runtime lock poisoned".to_owned()))?;
        if slot.is_none() {
            let requests = self.with_storage(|storage| {
                Ok(storage
                    .get_setting::<Vec<WebhookRequest>>(WEBHOOK_REQUESTS_SETTING)?
                    .unwrap_or_default())
            })?;
            let storage = Arc::clone(&self.storage);
            let runtime = WebhookRuntime::start(
                Arc::new(move |request: WebhookRequest| {
                    let Ok(mut storage) = storage.lock() else {
                        return;
                    };
                    let Ok(retention) = storage.get_setting::<usize>(WEBHOOK_RETENTION_SETTING)
                    else {
                        return;
                    };
                    let retention = retention.unwrap_or(20).clamp(1, 1_000);
                    let Ok(mut stored) =
                        storage.get_setting::<Vec<WebhookRequest>>(WEBHOOK_REQUESTS_SETTING)
                    else {
                        return;
                    };
                    let mut stored = stored.take().unwrap_or_default();
                    stored.push(request);
                    if stored.len() > retention {
                        let excess = stored.len() - retention;
                        stored.drain(0..excess);
                    }
                    let _ = storage.set_setting(WEBHOOK_REQUESTS_SETTING, &stored);
                }),
                requests,
            )
            .map_err(ServiceError::Internal)?;
            *slot = Some(runtime);
        }
        let runtime = slot.as_ref().expect("runtime initialized");
        runtime.update_endpoints(endpoints);
        Ok(runtime.address())
    }

    fn sync_webhook_runtime(&self, endpoints: &[WebhookEndpoint]) {
        if let Ok(slot) = self.webhook_runtime.lock()
            && let Some(runtime) = slot.as_ref()
        {
            runtime.update_endpoints(endpoints);
        }
    }

    fn tool_export_workspace(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["export"])?;
        let passphrase = required_str(params, &["passphrase"])?;
        let workspace_id = optional_uuid(params, &["workspace_id", "id"])?;
        let state = self.workspace_state()?;
        let workspace = state
            .workspace(workspace_id)
            .map_err(ServiceError::NotFound)?
            .clone();
        let package = ExportPackage::new(ExportContent::Workspace(workspace.clone()));
        let bytes = encrypt_export(&package, passphrase)
            .map_err(|error| ServiceError::Invalid(error.to_string()))?;
        self.audit_tool(ctx, "export.workspace", &workspace.id.to_string());
        Ok(ToolOutcome::ok(json!({
            "format": "thandy.thandy",
            "mime": "application/vnd.thandy.package+json",
            "filename": format!("{}.thandy", safe_filename(&workspace.name)),
            "bytes": bytes.len(),
            "package_base64": STANDARD.encode(bytes),
        })))
    }

    fn tool_export_collection(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["export"])?;
        let passphrase = required_str(params, &["passphrase"])?;
        let collection_id = required_uuid(params, &["collection_id", "id"])?;
        let state = self.workspace_state()?;
        let collection = state
            .workspaces
            .iter()
            .find_map(|workspace| workspace.find_collection(collection_id))
            .cloned()
            .ok_or_else(|| {
                ServiceError::NotFound(format!("collection {collection_id} not found"))
            })?;
        let package = ExportPackage::new(ExportContent::Collection(collection.clone()));
        let bytes = encrypt_export(&package, passphrase)
            .map_err(|error| ServiceError::Invalid(error.to_string()))?;
        self.audit_tool(ctx, "export.collection", &collection_id.to_string());
        Ok(ToolOutcome::ok(json!({
            "format": "thandy.thandy",
            "mime": "application/vnd.thandy.package+json",
            "filename": format!("{}.thandy", safe_filename(&collection.name)),
            "bytes": bytes.len(),
            "package_base64": STANDARD.encode(bytes),
        })))
    }

    fn tool_export_shortcuts(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["export"])?;
        let passphrase = required_str(params, &["passphrase"])?;
        let actions = self.with_storage(|storage| Ok(storage.list_actions()?))?;
        let package = ExportPackage::new(ExportContent::Shortcuts(actions));
        let bytes = encrypt_export(&package, passphrase)
            .map_err(|error| ServiceError::Invalid(error.to_string()))?;
        self.audit_tool(ctx, "export.shortcuts", "all");
        Ok(ToolOutcome::ok(json!({
            "format": "thandy.thandy",
            "mime": "application/vnd.thandy.package+json",
            "filename": "thandy-shortcuts.thandy",
            "bytes": bytes.len(),
            "package_base64": STANDARD.encode(bytes),
        })))
    }

    fn tool_import_package(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["export", "write"])?;
        let passphrase = required_str(params, &["passphrase"])?;
        let bytes = if let Some(encoded) = param_str(params, "package_base64") {
            STANDARD
                .decode(encoded)
                .map_err(|error| ServiceError::InvalidParams(format!("invalid base64: {error}")))?
        } else if let Some(encoded) = param_str(params, "package") {
            STANDARD
                .decode(encoded)
                .map_err(|error| ServiceError::InvalidParams(format!("invalid base64: {error}")))?
        } else {
            return Err(ServiceError::InvalidParams(
                "package_base64 is required".to_owned(),
            ));
        };
        let package = decrypt_export(&bytes, passphrase)
            .map_err(|error| ServiceError::Invalid(error.to_string()))?;
        let target_workspace = optional_uuid(params, &["workspace_id", "target_workspace_id"])?;
        let target_collection = optional_uuid(params, &["collection_id", "target_collection_id"])?;
        let target_folder = optional_uuid(params, &["folder_id", "target_folder_id"])?;
        let mut state = self.workspace_state()?;
        let result = self.with_storage_mut(|storage| {
            let result = import_content_into_state(
                &mut state,
                package.content.clone(),
                target_workspace,
                target_collection,
                target_folder,
                storage,
            )
            .map_err(ServiceError::Invalid)?;
            Ok(result)
        })?;
        self.persist_state(&state)?;
        self.audit_tool(ctx, "import.package", "package");
        Ok(ToolOutcome::ok(result))
    }

    fn tool_request_prepare(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["execute"])?;
        let request_id = required_uuid(params, &["id", "request_id"])?;
        let state = self.workspace_state()?;
        let (workspace, collection_id, folder_path) = state
            .find_request_workspace(request_id)
            .map(|(workspace, collection_id, folder_path)| {
                (workspace.id, collection_id, folder_path)
            })
            .ok_or_else(|| ServiceError::NotFound(format!("request {request_id} not found")))?;
        let workspace = state
            .workspace(Some(workspace))
            .map_err(ServiceError::NotFound)?;
        let request = workspace
            .find_request(request_id)
            .ok_or_else(|| ServiceError::NotFound(format!("request {request_id} not found")))?;
        let mut variables =
            resolve_request_variables(workspace, collection_id, &folder_path, request_id, params)?;
        self.inject_vault_variables(&mut variables)?;
        let prepared = request
            .prepare(&variables)
            .map_err(|error| ServiceError::Invalid(error.to_string()))?;
        let redactor = self.redactor(Some(&state));
        let mut action = serde_json::to_value(&prepared.action)?;
        redactor.redact_value(&mut action);
        let mut visible_variables = Map::new();
        for (key, value) in &variables {
            let redacted = redactor.redact_text(value);
            visible_variables.insert(key.clone(), json!(redacted));
        }
        Ok(ToolOutcome::ok(json!({
            "action": action,
            "variables": visible_variables,
            "input_keys": prepared.input.values.keys().cloned().collect::<Vec<_>>(),
        })))
    }

    async fn tool_request_send(
        &self,
        ctx: &CallContext,
        params: &Value,
    ) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["execute"])?;
        let request_id = required_uuid(params, &["id", "request_id"])?;
        let state = self.workspace_state()?;
        let (prepared, input) = self.prepare_request_execution(&state, request_id, params)?;
        let result = self
            .execute_action_with_audit(
                ctx,
                &prepared,
                input,
                params,
                "request.send",
                &request_id.to_string(),
            )
            .await?;
        Ok(ToolOutcome::ok(result))
    }

    fn prepare_request_execution(
        &self,
        state: &WorkspaceState,
        request_id: Uuid,
        params: &Value,
    ) -> ServiceResult<(ActionDefinition, ExecutionInput)> {
        let (workspace_id, collection_id, folder_path) = state
            .find_request_workspace(request_id)
            .map(|(workspace, collection_id, folder_path)| {
                (workspace.id, collection_id, folder_path)
            })
            .ok_or_else(|| ServiceError::NotFound(format!("request {request_id} not found")))?;
        let workspace = state
            .workspace(Some(workspace_id))
            .map_err(ServiceError::NotFound)?;
        let request = workspace
            .find_request(request_id)
            .ok_or_else(|| ServiceError::NotFound(format!("request {request_id} not found")))?;
        let mut variables =
            resolve_request_variables(workspace, collection_id, &folder_path, request_id, params)?;
        self.inject_vault_variables(&mut variables)?;
        let prepared = request
            .prepare(&variables)
            .map_err(|error| ServiceError::Invalid(error.to_string()))?;
        let mut input = prepared.input;
        let input_text = param_str(params, "input_text")
            .or_else(|| param_str(params, "text"))
            .unwrap_or("");
        input
            .values
            .insert("input.text".to_owned(), json!(input_text));
        input
            .values
            .insert("input.clipboard".to_owned(), json!(input_text));
        self.inject_vault(&mut input)?;
        Ok((prepared.action, input))
    }

    fn tool_secret_set(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["secrets:write"])?;
        let name = required_str(params, &["name"])?.to_owned();
        let value = required_str(params, &["value"])?.to_owned();
        let name = validate_secret_name(&name)
            .map_err(ServiceError::InvalidParams)?
            .to_owned();
        self.vault
            .lock()
            .map_err(|_| ServiceError::Internal("vault lock poisoned".to_owned()))?
            .set(&name, &value)
            .map_err(ServiceError::Invalid)?;
        self.audit_tool(ctx, "secret.set", &name);
        Ok(ToolOutcome::ok(json!({
            "name": name,
            "stored": true,
            "value": "[REDACTED]",
        })))
    }

    fn tool_secret_delete(&self, ctx: &CallContext, params: &Value) -> ServiceResult<ToolOutcome> {
        Self::require(ctx, &["secrets:write"])?;
        let name = required_str(params, &["name"])?.to_owned();
        let name = validate_secret_name(&name)
            .map_err(ServiceError::InvalidParams)?
            .to_owned();
        let mut vault = self
            .vault
            .lock()
            .map_err(|_| ServiceError::Internal("vault lock poisoned".to_owned()))?;
        let existed = vault.get(&name).is_some();
        vault.remove(&name).map_err(ServiceError::Invalid)?;
        drop(vault);
        self.audit_tool(ctx, "secret.delete", &name);
        Ok(ToolOutcome::ok(json!({
            "name": name,
            "deleted": existed,
        })))
    }

    fn inject_vault(&self, input: &mut ExecutionInput) -> ServiceResult<()> {
        let vault = self
            .vault
            .lock()
            .map_err(|_| ServiceError::Internal("vault lock poisoned".to_owned()))?;
        for (name, value) in vault.values() {
            input.values.insert(format!("secret.{name}"), json!(value));
        }
        Ok(())
    }

    async fn execute_action(
        &self,
        ctx: &CallContext,
        action: &ActionDefinition,
        input: ExecutionInput,
        params: &Value,
        audit_tool: &str,
        audit_target: &str,
    ) -> ServiceResult<Value> {
        self.execute_action_with_audit(ctx, action, input, params, audit_tool, audit_target)
            .await
    }

    async fn execute_action_with_audit(
        &self,
        ctx: &CallContext,
        action: &ActionDefinition,
        input: ExecutionInput,
        params: &Value,
        audit_tool: &str,
        audit_target: &str,
    ) -> ServiceResult<Value> {
        let mut action = action.clone();
        if let Some(timeout) = params.get("timeout_ms")
            && !timeout.is_null()
        {
            let timeout_ms = timeout.as_u64().ok_or_else(|| {
                ServiceError::InvalidParams("'timeout_ms' must be an integer".to_owned())
            })?;
            if timeout_ms == 0 || timeout_ms > 600_000 {
                return Err(ServiceError::InvalidParams(
                    "'timeout_ms' must be between 1 and 600000".to_owned(),
                ));
            }
            if !action.execution.config.is_object() {
                action.execution.config = json!({});
            }
            if let Some(config) = action.execution.config.as_object_mut() {
                config.insert("timeout_ms".to_owned(), json!(timeout_ms));
            }
        }
        let action = &action;
        let redactor = self.current_redactor();
        let started = now_millis();
        ctx.report_progress(0.05, Some(1.0), Some("Sending request"));
        let cancellation = CancellationToken::new();
        let child = cancellation.clone();
        let parent = ctx.cancellation.clone();
        let bridge = tokio::spawn(async move {
            tokio::select! {
                _ = parent.cancelled() => child.cancel(),
                _ = std::future::pending::<()>() => {}
            }
        });
        let result = tokio::select! {
            _ = ctx.cancellation.cancelled() => {
                bridge.abort();
                Err(thandy_action_engine::EngineError::Cancelled)
            }
            result = self.engine.execute(action, input, cancellation.clone()) => result,
        };
        bridge.abort();
        ctx.report_progress(0.95, Some(1.0), Some("Inspecting response"));
        let duration_ms = now_millis().saturating_sub(started);
        match result {
            Ok(response) => {
                let bytes_len = response.body.bytes().len() as i64;
                let summary = action_summary(action);
                let summary = redactor.redact_text(&summary);
                let _ = self.with_storage_mut(|storage| {
                    storage.record_execution(&ExecutionRecord {
                        id: response.execution_id.to_string(),
                        action_id: action.id.to_string(),
                        action_name: action.name.clone(),
                        request_summary: summary,
                        state: "COMPLETED".to_owned(),
                        status: Some(response.status),
                        started_at: started,
                        duration_ms,
                        response_bytes: bytes_len,
                        error: None,
                    })?;
                    Ok(())
                });
                self.audit_tool(ctx, audit_tool, audit_target);
                let value = execution_result_value(&response, &redactor);
                ctx.report_progress(1.0, Some(1.0), Some("Completed"));
                Ok(value)
            }
            Err(error) => {
                if matches!(error, thandy_action_engine::EngineError::Cancelled) {
                    let _ = self.with_storage_mut(|storage| {
                        storage.record_execution(&ExecutionRecord {
                            id: Uuid::new_v4().to_string(),
                            action_id: action.id.to_string(),
                            action_name: action.name.clone(),
                            request_summary: redactor.redact_text(&action_summary(action)),
                            state: "CANCELLED".to_owned(),
                            status: None,
                            started_at: started,
                            duration_ms,
                            response_bytes: 0,
                            error: Some("cancelled".to_owned()),
                        })?;
                        Ok(())
                    });
                    self.audit_tool(ctx, audit_tool, audit_target);
                    return Err(ServiceError::Cancelled);
                }
                let message = match &error {
                    thandy_action_engine::EngineError::Http(inner) if inner.is_timeout() => {
                        "request timed out".to_owned()
                    }
                    other => redactor.redact_text(&other.to_string()),
                };
                let execution_id = Uuid::new_v4().to_string();
                let _ = self.with_storage_mut(|storage| {
                    storage.record_execution(&ExecutionRecord {
                        id: execution_id.clone(),
                        action_id: action.id.to_string(),
                        action_name: action.name.clone(),
                        request_summary: redactor.redact_text(&action_summary(action)),
                        state: "FAILED".to_owned(),
                        status: None,
                        started_at: started,
                        duration_ms,
                        response_bytes: 0,
                        error: Some(message.clone()),
                    })?;
                    Ok(())
                });
                self.audit_tool(ctx, audit_tool, audit_target);
                Ok(json!({
                    "ok": false,
                    "execution_id": execution_id,
                    "action_id": action.id,
                    "action_name": action.name,
                    "status": null,
                    "error": message,
                    "state": "FAILED",
                }))
            }
        }
    }
}

fn is_workspace_mutation(tool: &str) -> bool {
    matches!(
        tool,
        "workspace.create"
            | "workspace.rename"
            | "workspace.duplicate"
            | "workspace.delete"
            | "collection.create"
            | "collection.rename"
            | "collection.duplicate"
            | "collection.delete"
            | "collection.move"
            | "collection.reorder"
            | "folder.create"
            | "folder.rename"
            | "folder.duplicate"
            | "folder.delete"
            | "folder.move"
            | "folder.reorder"
            | "request.create"
            | "request.update"
            | "request.duplicate"
            | "request.delete"
            | "request.move"
            | "request.reorder"
            | "environment.create"
            | "environment.rename"
            | "environment.delete"
            | "environment.select"
            | "variable.set"
            | "variable.delete"
            | "import.package"
    )
}

fn entry_id(entry: &CollectionEntry) -> Uuid {
    match entry {
        CollectionEntry::Folder(folder) => folder.id,
        CollectionEntry::Request(request) => request.id,
    }
}

fn action_summary(action: &ActionDefinition) -> String {
    let method = action
        .execution
        .config
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("REQUEST");
    let url = action
        .execution
        .config
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("");
    format!("{method} {url}")
}

fn execution_result_value(result: &ExecutionResult, redactor: &Redactor) -> Value {
    let body = match &result.body {
        ResponseBody::Json(value) => redactor.redacted_copy(value),
        ResponseBody::Text(text) => json!(redactor.redact_text(text)),
        ResponseBody::Binary(bytes) => json!({
            "encoding": "base64",
            "data": STANDARD.encode(bytes),
            "size": bytes.len(),
        }),
    };
    let raw_body = result.raw_body.as_ref().map(|raw| match raw {
        ResponseBody::Json(value) => redactor.redacted_copy(value),
        ResponseBody::Text(text) => json!(redactor.redact_text(text)),
        ResponseBody::Binary(bytes) => json!({
            "encoding": "base64",
            "data": STANDARD.encode(bytes),
            "size": bytes.len(),
        }),
    });
    let mut output = json!({
        "ok": true,
        "execution_id": result.execution_id,
        "action_id": result.action_id,
        "status": result.status,
        "headers": result.headers,
        "content_type": result.content_type,
        "body": body,
        "raw_body": raw_body,
        "body_size": result.body.bytes().len(),
    });
    redactor.redact_value(&mut output);
    output
}

impl McpService {
    fn inject_vault_variables(
        &self,
        variables: &mut BTreeMap<String, String>,
    ) -> ServiceResult<()> {
        let vault = self
            .vault
            .lock()
            .map_err(|_| ServiceError::Internal("vault lock poisoned".to_owned()))?;
        for (name, value) in vault.values() {
            variables.insert(format!("secret.{name}"), value.to_owned());
        }
        Ok(())
    }
}

fn param_str<'a>(params: &'a Value, name: &str) -> Option<&'a str> {
    params.get(name).and_then(Value::as_str)
}

fn param_bool(params: &Value, name: &str) -> Option<bool> {
    params.get(name).and_then(Value::as_bool)
}

fn required_str<'a>(params: &'a Value, names: &[&str]) -> ServiceResult<&'a str> {
    for name in names {
        if let Some(value) = params.get(*name) {
            if let Some(text) = value.as_str() {
                return Ok(text);
            }
            return Err(ServiceError::InvalidParams(format!(
                "'{name}' must be a string"
            )));
        }
    }
    Err(ServiceError::InvalidParams(format!(
        "missing required parameter '{}'",
        names[0]
    )))
}

fn optional_uuid(params: &Value, names: &[&str]) -> ServiceResult<Option<Uuid>> {
    for name in names {
        if let Some(value) = params.get(*name) {
            if value.is_null() {
                return Ok(None);
            }
            let text = value.as_str().ok_or_else(|| {
                ServiceError::InvalidParams(format!("'{name}' must be a UUID string"))
            })?;
            if text.trim().is_empty() {
                return Ok(None);
            }
            let uuid = Uuid::parse_str(text.trim()).map_err(|_| {
                ServiceError::InvalidParams(format!("'{name}' is not a valid UUID: {text}"))
            })?;
            return Ok(Some(uuid));
        }
    }
    Ok(None)
}

fn required_uuid(params: &Value, names: &[&str]) -> ServiceResult<Uuid> {
    optional_uuid(params, names)?.ok_or_else(|| {
        ServiceError::InvalidParams(format!("missing required parameter '{}'", names[0]))
    })
}

fn parse_uuid_array(params: &Value, name: &str) -> ServiceResult<Vec<Uuid>> {
    let Some(value) = params.get(name) else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let array = value.as_array().ok_or_else(|| {
        ServiceError::InvalidParams(format!("'{name}' must be an array of UUIDs"))
    })?;
    array
        .iter()
        .map(|item| {
            let text = item.as_str().ok_or_else(|| {
                ServiceError::InvalidParams(format!("'{name}' must be an array of UUIDs"))
            })?;
            Uuid::parse_str(text.trim()).map_err(|_| {
                ServiceError::InvalidParams(format!("'{name}' contains an invalid UUID: {text}"))
            })
        })
        .collect()
}

fn pagination_limit(params: &Value) -> ServiceResult<usize> {
    let value = params.get("limit").or_else(|| params.get("page_size"));
    let Some(value) = value else {
        return Ok(crate::tools::DEFAULT_PAGE_LIMIT);
    };
    if value.is_null() {
        return Ok(crate::tools::DEFAULT_PAGE_LIMIT);
    }
    let number = value.as_u64().ok_or_else(|| {
        ServiceError::InvalidParams("'limit' must be a positive integer".to_owned())
    })?;
    if number == 0 || number > crate::tools::MAX_PAGE_LIMIT as u64 {
        return Err(ServiceError::InvalidParams(format!(
            "'limit' must be between 1 and {}",
            crate::tools::MAX_PAGE_LIMIT
        )));
    }
    Ok(number as usize)
}

fn pagination_offset(params: &Value) -> ServiceResult<usize> {
    if let Some(cursor) = params.get("cursor") {
        if cursor.is_null() {
            // fall through to offset
        } else {
            let cursor = cursor.as_str().ok_or_else(|| {
                ServiceError::InvalidParams("'cursor' must be a string".to_owned())
            })?;
            if !cursor.is_empty() {
                return crate::tools::decode_cursor(cursor).map_err(ServiceError::InvalidParams);
            }
        }
    }
    let Some(offset) = params.get("offset") else {
        return Ok(0);
    };
    if offset.is_null() {
        return Ok(0);
    }
    offset.as_u64().map(|value| value as usize).ok_or_else(|| {
        ServiceError::InvalidParams("'offset' must be a non-negative integer".to_owned())
    })
}

fn required_index(params: &Value) -> ServiceResult<usize> {
    let value = params
        .get("index")
        .or_else(|| params.get("position"))
        .ok_or_else(|| {
            ServiceError::InvalidParams("missing required parameter 'index'".to_owned())
        })?;
    value.as_u64().map(|value| value as usize).ok_or_else(|| {
        ServiceError::InvalidParams("'index' must be a non-negative integer".to_owned())
    })
}

fn apply_request_fields(
    request: &mut ApiRequest,
    params: &Value,
    update: bool,
) -> ServiceResult<()> {
    if let Some(name) = params.get("name") {
        let name = name
            .as_str()
            .ok_or_else(|| ServiceError::InvalidParams("'name' must be a string".to_owned()))?;
        if name.trim().is_empty() {
            return Err(ServiceError::InvalidParams(
                "name cannot be empty".to_owned(),
            ));
        }
        if update || request.name.is_empty() {
            request.name = name.trim().to_owned();
        }
    }
    if let Some(description) = params.get("description")
        && !description.is_null()
    {
        request.description = description
            .as_str()
            .ok_or_else(|| {
                ServiceError::InvalidParams("'description' must be a string".to_owned())
            })?
            .to_owned();
    }
    if let Some(method) = params.get("method")
        && !method.is_null()
    {
        let method = method
            .as_str()
            .ok_or_else(|| ServiceError::InvalidParams("'method' must be a string".to_owned()))?;
        let method = method.trim().to_uppercase();
        if method.is_empty()
            || !method
                .chars()
                .all(|character| character.is_ascii_alphabetic())
        {
            return Err(ServiceError::InvalidParams(format!(
                "invalid HTTP method '{method}'"
            )));
        }
        request.method = method;
    }
    if let Some(url) = params.get("url")
        && !url.is_null()
    {
        request.url = url
            .as_str()
            .ok_or_else(|| ServiceError::InvalidParams("'url' must be a string".to_owned()))?
            .to_owned();
    }
    if let Some(query) = params.get("query") {
        request.query = parse_key_values(query, "query")?;
    }
    if let Some(headers) = params.get("headers") {
        request.headers = parse_key_values(headers, "headers")?;
    }
    if let Some(auth) = params.get("auth")
        && !auth.is_null()
    {
        request.auth = serde_json::from_value::<AuthConfig>(auth.clone())
            .map_err(|error| ServiceError::InvalidParams(format!("invalid auth: {error}")))?;
    }
    if let Some(body) = params.get("body")
        && !body.is_null()
    {
        request.body = serde_json::from_value::<ApiBody>(body.clone())
            .map_err(|error| ServiceError::InvalidParams(format!("invalid body: {error}")))?;
    }
    if let Some(variables) = params.get("variables")
        && let Some(array) = variables.as_array()
    {
        request.variables = serde_json::from_value::<Vec<Variable>>(Value::Array(array.clone()))
            .map_err(|error| ServiceError::InvalidParams(format!("invalid variables: {error}")))?;
    }
    if let Some(timeout) = params.get("timeout_ms")
        && !timeout.is_null()
    {
        let timeout = timeout.as_u64().ok_or_else(|| {
            ServiceError::InvalidParams("'timeout_ms' must be an integer".to_owned())
        })?;
        if timeout == 0 || timeout > 600_000 {
            return Err(ServiceError::InvalidParams(
                "'timeout_ms' must be between 1 and 600000".to_owned(),
            ));
        }
        request.timeout_ms = timeout;
    }
    if let Some(limit) = params.get("max_response_bytes")
        && !limit.is_null()
    {
        let limit = limit.as_u64().ok_or_else(|| {
            ServiceError::InvalidParams("'max_response_bytes' must be an integer".to_owned())
        })?;
        if limit == 0 || limit > 64 * 1024 * 1024 {
            return Err(ServiceError::InvalidParams(
                "'max_response_bytes' must be between 1 and 67108864".to_owned(),
            ));
        }
        request.max_response_bytes = limit as usize;
    }
    if let Some(kind) = params.get("response_kind")
        && !kind.is_null()
    {
        request.response_kind = kind
            .as_str()
            .ok_or_else(|| {
                ServiceError::InvalidParams("'response_kind' must be a string".to_owned())
            })?
            .to_owned();
    }
    if let Some(pointer) = params.get("json_pointer") {
        request.json_pointer = pointer.as_str().map(str::to_owned);
    }
    if let Some(follow) = params.get("follow_redirects")
        && !follow.is_null()
    {
        request.follow_redirects = follow.as_bool().ok_or_else(|| {
            ServiceError::InvalidParams("'follow_redirects' must be a boolean".to_owned())
        })?;
    }
    Ok(())
}

fn parse_key_values(value: &Value, field: &str) -> ServiceResult<Vec<KeyValue>> {
    if value.is_null() {
        return Ok(Vec::new());
    }
    let array = value
        .as_array()
        .ok_or_else(|| ServiceError::InvalidParams(format!("'{field}' must be an array")))?;
    let mut items = Vec::with_capacity(array.len());
    for item in array {
        if let Some(object) = item.as_object() {
            let name = object
                .get("name")
                .or_else(|| object.get("key"))
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    ServiceError::InvalidParams(format!("each '{field}' item needs a name"))
                })?;
            let value = object
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let enabled = object
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let description = object
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            items.push(KeyValue {
                name: name.to_owned(),
                value,
                enabled,
                description,
            });
        } else {
            return Err(ServiceError::InvalidParams(format!(
                "each '{field}' item must be an object"
            )));
        }
    }
    Ok(items)
}

fn parse_provider(value: &Value, role: &str) -> ServiceResult<ProviderConfig> {
    if let Some(kind) = value.as_str() {
        return Ok(ProviderConfig::new(kind));
    }
    if value.is_object() {
        return serde_json::from_value::<ProviderConfig>(value.clone())
            .map_err(|error| ServiceError::InvalidParams(format!("invalid {role}: {error}")));
    }
    Err(ServiceError::InvalidParams(format!(
        "'{role}' must be a string or provider object"
    )))
}

fn parse_providers(value: &Value, role: &str) -> ServiceResult<Vec<ProviderConfig>> {
    if value.is_null() {
        return Ok(Vec::new());
    }
    let array = value
        .as_array()
        .ok_or_else(|| ServiceError::InvalidParams(format!("'{role}' must be an array")))?;
    array
        .iter()
        .map(|item| parse_provider(item, role))
        .collect()
}

fn apply_action_fields(action: &mut ActionDefinition, params: &Value) -> ServiceResult<()> {
    if let Some(name) = params.get("name") {
        let name = name
            .as_str()
            .ok_or_else(|| ServiceError::InvalidParams("'name' must be a string".to_owned()))?;
        if name.trim().is_empty() {
            return Err(ServiceError::InvalidParams(
                "name cannot be empty".to_owned(),
            ));
        }
        action.name = name.trim().to_owned();
    }
    if let Some(description) = params.get("description").and_then(Value::as_str) {
        action.description = description.to_owned();
    }
    if let Some(icon) = params.get("icon") {
        action.icon = icon.as_str().map(str::to_owned);
    }
    if let Some(category) = params.get("category").and_then(Value::as_str) {
        action.category = category.to_owned();
    }
    if let Some(enabled) = params.get("enabled").and_then(Value::as_bool) {
        action.enabled = enabled;
    }
    for (field, role) in [
        ("trigger", "trigger"),
        ("input", "input"),
        ("execution", "execution"),
        ("response", "response"),
    ] {
        if let Some(value) = params.get(field)
            && !value.is_null()
        {
            let provider = parse_provider(value, role)?;
            match field {
                "trigger" => action.trigger = provider,
                "input" => action.input = provider,
                "execution" => action.execution = provider,
                "response" => action.response = provider,
                _ => {}
            }
        }
    }
    if let Some(value) = params.get("preprocessing") {
        action.preprocessing = parse_providers(value, "preprocessing")?;
    }
    if let Some(value) = params.get("outputs") {
        action.outputs = parse_providers(value, "outputs")?;
        if action.outputs.is_empty() {
            return Err(ServiceError::InvalidParams(
                "'outputs' must contain at least one output provider".to_owned(),
            ));
        }
    }
    // Convenience fields that map onto the HTTP execution provider.
    if action.execution.kind.is_empty() {
        action.execution = ProviderConfig::new("http_request");
    }
    if !action.execution.config.is_object() {
        action.execution.config = json!({});
    }
    let config = action
        .execution
        .config
        .as_object_mut()
        .expect("execution config is an object");
    for key in ["method", "url"] {
        if let Some(value) = params.get(key).and_then(Value::as_str) {
            config.insert(key.to_owned(), json!(value));
        }
    }
    if let Some(headers) = params.get("headers") {
        let headers = parse_key_values(headers, "headers")?;
        config.insert(
            "headers".to_owned(),
            json!(
                headers
                    .iter()
                    .map(|item| json!({"name": item.name, "value": item.value}))
                    .collect::<Vec<_>>()
            ),
        );
    }
    if let Some(query) = params.get("query") {
        let query = parse_key_values(query, "query")?;
        config.insert(
            "query".to_owned(),
            json!(
                query
                    .iter()
                    .map(|item| json!({"name": item.name, "value": item.value}))
                    .collect::<Vec<_>>()
            ),
        );
    }
    if let Some(body) = params.get("body") {
        if let Some(raw) = body.as_str() {
            config.insert("body".to_owned(), json!({"type": "text", "value": raw}));
        } else if body.is_object() {
            let body = if body.get("type").is_some() {
                body.clone()
            } else {
                json!({"type": "json", "value": body})
            };
            config.insert("body".to_owned(), body);
        }
    }
    for key in ["timeout_ms", "max_response_bytes", "follow_redirects"] {
        if let Some(value) = params.get(key)
            && !value.is_null()
        {
            config.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(pointer) = params.get("json_pointer") {
        let pointer = pointer.as_str().map(str::to_owned);
        if action.response.config.is_object() {
            if let Some(object) = action.response.config.as_object_mut() {
                object.insert("json_pointer".to_owned(), json!(pointer));
            }
        } else {
            action.response.config = json!({"json_pointer": pointer});
        }
    }
    if let Some(kind) = params.get("response_kind").and_then(Value::as_str) {
        action.response.kind = kind.to_owned();
    }
    Ok(())
}

fn apply_webhook_fields(endpoint: &mut WebhookEndpoint, params: &Value) -> ServiceResult<()> {
    if let Some(name) = params.get("name") {
        let name = name
            .as_str()
            .ok_or_else(|| ServiceError::InvalidParams("'name' must be a string".to_owned()))?;
        if name.trim().is_empty() {
            return Err(ServiceError::InvalidParams(
                "name cannot be empty".to_owned(),
            ));
        }
        endpoint.name = name.trim().to_owned();
    }
    if let Some(duration) = params.get("duration_hours")
        && !duration.is_null()
    {
        let duration = duration.as_u64().ok_or_else(|| {
            ServiceError::InvalidParams("'duration_hours' must be an integer".to_owned())
        })?;
        if !(1..=168).contains(&duration) {
            return Err(ServiceError::InvalidParams(
                "'duration_hours' must be between 1 and 168".to_owned(),
            ));
        }
        endpoint.duration_hours = duration as u16;
    }
    if let Some(status) = params.get("response_status")
        && !status.is_null()
    {
        let status = status.as_u64().ok_or_else(|| {
            ServiceError::InvalidParams("'response_status' must be an integer".to_owned())
        })?;
        if !(100..=599).contains(&status) {
            return Err(ServiceError::InvalidParams(
                "'response_status' must be between 100 and 599".to_owned(),
            ));
        }
        endpoint.response_status = status as u16;
    }
    if let Some(content_type) = params.get("response_content_type")
        && !content_type.is_null()
    {
        let content_type = content_type.as_str().ok_or_else(|| {
            ServiceError::InvalidParams("'response_content_type' must be a string".to_owned())
        })?;
        if content_type.trim().is_empty() {
            return Err(ServiceError::InvalidParams(
                "response_content_type cannot be empty".to_owned(),
            ));
        }
        endpoint.response_content_type = content_type.trim().to_owned();
    }
    if let Some(body) = params.get("response_body")
        && !body.is_null()
    {
        endpoint.response_body = body
            .as_str()
            .ok_or_else(|| {
                ServiceError::InvalidParams("'response_body' must be a string".to_owned())
            })?
            .to_owned();
    }
    Ok(())
}

fn variable_scope_mut<'a>(
    state: &'a mut WorkspaceState,
    params: &Value,
    scope: &str,
) -> ServiceResult<&'a mut Vec<Variable>> {
    match scope {
        "workspace" | "global" => {
            let workspace_id = optional_uuid(params, &["workspace_id"])?;
            Ok(&mut state
                .workspace_mut(workspace_id)
                .map_err(ServiceError::NotFound)?
                .variables)
        }
        "environment" => {
            let workspace_id = optional_uuid(params, &["workspace_id"])?;
            let workspace = state
                .workspace_mut(workspace_id)
                .map_err(ServiceError::NotFound)?;
            let environment_id = optional_uuid(params, &["environment_id", "target_id"])?
                .or(workspace.active_environment)
                .ok_or_else(|| {
                    ServiceError::NotFound("no active environment is selected".to_owned())
                })?;
            let environment = workspace
                .find_environment_mut(environment_id)
                .ok_or_else(|| {
                    ServiceError::NotFound(format!("environment {environment_id} not found"))
                })?;
            Ok(&mut environment.variables)
        }
        "collection" => {
            let id = optional_uuid(params, &["collection_id", "target_id"])?.ok_or_else(|| {
                ServiceError::InvalidParams(
                    "collection_id is required for the collection scope".to_owned(),
                )
            })?;
            let collection = state
                .workspaces
                .iter_mut()
                .find_map(|workspace| workspace.find_collection_mut(id))
                .ok_or_else(|| ServiceError::NotFound(format!("collection {id} not found")))?;
            Ok(&mut collection.variables)
        }
        "folder" => {
            let id = optional_uuid(params, &["folder_id", "target_id"])?.ok_or_else(|| {
                ServiceError::InvalidParams("folder_id is required for the folder scope".to_owned())
            })?;
            let folder = state
                .workspaces
                .iter_mut()
                .find_map(|workspace| workspace.find_folder_mut(id))
                .ok_or_else(|| ServiceError::NotFound(format!("folder {id} not found")))?;
            Ok(&mut folder.variables)
        }
        "request" => {
            let id = optional_uuid(params, &["request_id", "target_id"])?.ok_or_else(|| {
                ServiceError::InvalidParams(
                    "request_id is required for the request scope".to_owned(),
                )
            })?;
            let request = state
                .workspaces
                .iter_mut()
                .find_map(|workspace| workspace.find_request_mut(id))
                .ok_or_else(|| ServiceError::NotFound(format!("request {id} not found")))?;
            Ok(&mut request.variables)
        }
        other => Err(ServiceError::InvalidParams(format!(
            "unknown variable scope '{other}'; expected workspace, environment, collection, folder or request"
        ))),
    }
}

fn resolve_request_variables(
    workspace: &ApiWorkspace,
    collection_id: Uuid,
    folder_path: &[Uuid],
    request_id: Uuid,
    params: &Value,
) -> ServiceResult<BTreeMap<String, String>> {
    let mut variables = effective_variables(workspace, collection_id, folder_path, request_id)
        .map_err(|error| ServiceError::Invalid(error.to_string()))?;
    if let Some(Value::Object(extra)) = params.get("variables") {
        for (key, value) in extra {
            if let Some(text) = value.as_str() {
                variables.insert(key.clone(), text.to_owned());
            } else if value.is_number() || value.is_boolean() {
                variables.insert(key.clone(), value.to_string());
            } else if !value.is_null() {
                return Err(ServiceError::InvalidParams(format!(
                    "variable '{key}' must be a string, number or boolean"
                )));
            }
        }
    }
    let input_text = param_str(params, "input_text")
        .or_else(|| param_str(params, "text"))
        .unwrap_or("");
    variables.insert("input.text".to_owned(), input_text.to_owned());
    variables.insert("input.clipboard".to_owned(), input_text.to_owned());
    Ok(variables)
}

fn request_id_from_action(action: &ActionDefinition) -> Option<Uuid> {
    action
        .platform
        .get("request_id")
        .and_then(Value::as_str)
        .and_then(|value| Uuid::parse_str(value).ok())
}

fn link_action_to_request(
    service: &McpService,
    action: &mut ActionDefinition,
    request_id: Uuid,
    params: &Value,
) -> ServiceResult<()> {
    let state = service.workspace_state()?;
    let (workspace, collection_id, folder_path) = state
        .find_request_workspace(request_id)
        .ok_or_else(|| ServiceError::NotFound(format!("request {request_id} not found")))?;
    let request = workspace
        .find_request(request_id)
        .ok_or_else(|| ServiceError::NotFound(format!("request {request_id} not found")))?;
    action
        .platform
        .insert("request_id".to_owned(), json!(request_id.to_string()));
    if param_bool(params, "snapshot").unwrap_or(true) {
        action.platform.insert(
            "request_snapshot".to_owned(),
            serde_json::to_value(request)?,
        );
        action
            .platform
            .insert("collection_id".to_owned(), json!(collection_id.to_string()));
        action
            .platform
            .insert("folder_path".to_owned(), json!(folder_path));
    }
    Ok(())
}

fn safe_filename(name: &str) -> String {
    let mut output = String::new();
    for character in name.trim().chars() {
        if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
            output.push(character);
        } else if character.is_whitespace() {
            output.push('-');
        }
    }
    let output = output.trim_matches(['-', '.']).to_owned();
    if output.is_empty() {
        "thandy".to_owned()
    } else {
        output
    }
}
