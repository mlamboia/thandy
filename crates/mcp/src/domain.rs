//! Shared domain helpers for the MCP service. Everything here operates on the
//! same SQLite settings and tables as the desktop application.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thandy_api_workbench::{
    ApiCollection, ApiFolder, ApiRequest, ApiWorkspace, CollectionEntry, ExportContent,
};
use thandy_storage::Storage;
use uuid::Uuid;

pub const WORKSPACE_SETTING: &str = "api.workspace";
pub const WORKSPACES_SETTING: &str = "api.workspaces";
pub const ACTIVE_WORKSPACE_SETTING: &str = "api.active_workspace";
pub const WEBHOOKS_SETTING: &str = "webhooks.endpoints";
pub const WEBHOOK_REQUESTS_SETTING: &str = "webhooks.requests";
pub const WEBHOOK_RETENTION_SETTING: &str = "webhooks.retention";
pub const CLIPBOARD_HISTORY_SETTING: &str = "clipboard.history";
pub const CLIPBOARD_LIMIT_SETTING: &str = "clipboard.limit";
pub const CLIPBOARD_PAUSED_SETTING: &str = "clipboard.paused";
pub const CLIPBOARD_SKIP_SENSITIVE_SETTING: &str = "clipboard.skip_sensitive";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WebhookEndpoint {
    pub id: Uuid,
    pub name: String,
    #[serde(default = "default_duration")]
    pub duration_hours: u16,
    #[serde(default = "default_webhook_status")]
    pub response_status: u16,
    #[serde(default = "default_webhook_content_type")]
    pub response_content_type: String,
    #[serde(default = "default_webhook_body")]
    pub response_body: String,
    #[serde(default)]
    pub active_until: Option<u64>,
}

impl WebhookEndpoint {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4(),
            name: name.into(),
            duration_hours: 4,
            response_status: 200,
            response_content_type: "application/json".to_owned(),
            response_body: "{\n  \"ok\": true\n}".to_owned(),
            active_until: None,
        }
    }

    pub fn is_active(&self, now: u64) -> bool {
        self.active_until.is_some_and(|until| until > now)
    }
}

fn default_duration() -> u16 {
    4
}

fn default_webhook_status() -> u16 {
    200
}

fn default_webhook_content_type() -> String {
    "application/json".to_owned()
}

fn default_webhook_body() -> String {
    "{\n  \"ok\": true\n}".to_owned()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WebhookRequest {
    pub id: Uuid,
    #[serde(default)]
    pub webhook_id: Uuid,
    pub received_at: u64,
    pub method: String,
    pub path: String,
    pub headers: Vec<WebhookHeader>,
    pub body: String,
    pub response_status: u16,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WebhookHeader {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone)]
pub struct WorkspaceState {
    pub workspaces: Vec<ApiWorkspace>,
    pub active_id: Uuid,
}

impl WorkspaceState {
    pub fn load(storage: &Storage) -> Result<Self, String> {
        let mut workspaces = match storage
            .get_setting::<Vec<ApiWorkspace>>(WORKSPACES_SETTING)
            .map_err(|error| error.to_string())?
        {
            Some(workspaces) => workspaces,
            None => storage
                .get_setting::<ApiWorkspace>(WORKSPACE_SETTING)
                .map_err(|error| error.to_string())?
                .map(|workspace| vec![workspace])
                .unwrap_or_default(),
        };
        if workspaces.is_empty() {
            let mut workspace = ApiWorkspace::new("Default workspace");
            workspace.add_collection("My APIs");
            workspaces.push(workspace);
        }
        for workspace in &mut workspaces {
            if workspace.collections.is_empty() {
                workspace.add_collection("My APIs");
            }
        }
        let preferred = storage
            .get_setting::<Uuid>(ACTIVE_WORKSPACE_SETTING)
            .map_err(|error| error.to_string())?;
        let active_id = preferred
            .filter(|id| workspaces.iter().any(|workspace| workspace.id == *id))
            .unwrap_or(workspaces[0].id);
        Ok(Self {
            workspaces,
            active_id,
        })
    }

    pub fn persist(&self, storage: &mut Storage) -> Result<(), String> {
        let active = self
            .workspaces
            .iter()
            .find(|workspace| workspace.id == self.active_id)
            .or_else(|| self.workspaces.first())
            .cloned()
            .unwrap_or_else(|| {
                let mut workspace = ApiWorkspace::new("Default workspace");
                workspace.add_collection("My APIs");
                workspace
            });
        storage
            .set_setting(WORKSPACES_SETTING, &self.workspaces)
            .and_then(|()| storage.set_setting(ACTIVE_WORKSPACE_SETTING, &active.id))
            .and_then(|()| storage.set_setting(WORKSPACE_SETTING, &active))
            .map_err(|error| error.to_string())
    }

    pub fn workspace(&self, id: Option<Uuid>) -> Result<&ApiWorkspace, String> {
        match id {
            Some(id) => self
                .workspaces
                .iter()
                .find(|workspace| workspace.id == id)
                .ok_or_else(|| format!("workspace {id} was not found")),
            None => self
                .workspaces
                .iter()
                .find(|workspace| workspace.id == self.active_id)
                .or_else(|| self.workspaces.first())
                .ok_or_else(|| "no workspace exists".to_owned()),
        }
    }

    pub fn workspace_mut(&mut self, id: Option<Uuid>) -> Result<&mut ApiWorkspace, String> {
        let resolved = match id {
            Some(id) => id,
            None => self.active_id,
        };
        if !self
            .workspaces
            .iter()
            .any(|workspace| workspace.id == resolved)
        {
            return Err(format!("workspace {resolved} was not found"));
        }
        self.workspaces
            .iter_mut()
            .find(|workspace| workspace.id == resolved)
            .ok_or_else(|| "workspace was not found".to_owned())
    }

    pub fn find_request_workspace(
        &self,
        request_id: Uuid,
    ) -> Option<(&ApiWorkspace, Uuid, Vec<Uuid>)> {
        for workspace in &self.workspaces {
            for collection in &workspace.collections {
                if let Some(path) = find_request_in_entries(&collection.entries, request_id) {
                    return Some((workspace, collection.id, path));
                }
            }
        }
        None
    }

    pub fn workspace_of_collection(&self, collection_id: Uuid) -> Option<Uuid> {
        self.workspaces
            .iter()
            .find(|workspace| workspace.find_collection(collection_id).is_some())
            .map(|workspace| workspace.id)
    }

    pub fn workspace_of_folder(&self, folder_id: Uuid) -> Option<(Uuid, Uuid, Vec<Uuid>)> {
        for workspace in &self.workspaces {
            for collection in &workspace.collections {
                if let Some(path) = find_folder_in_entries(&collection.entries, folder_id) {
                    return Some((workspace.id, collection.id, path));
                }
            }
        }
        None
    }
}

fn find_request_in_entries(entries: &[CollectionEntry], request_id: Uuid) -> Option<Vec<Uuid>> {
    for entry in entries {
        match entry {
            CollectionEntry::Request(request) if request.id == request_id => {
                return Some(Vec::new());
            }
            CollectionEntry::Request(_) => {}
            CollectionEntry::Folder(folder) => {
                if let Some(mut path) = find_request_in_entries(&folder.entries, request_id) {
                    path.insert(0, folder.id);
                    return Some(path);
                }
            }
        }
    }
    None
}

fn find_folder_in_entries(entries: &[CollectionEntry], folder_id: Uuid) -> Option<Vec<Uuid>> {
    for entry in entries {
        if let CollectionEntry::Folder(folder) = entry {
            if folder.id == folder_id {
                return Some(Vec::new());
            }
            if let Some(mut path) = find_folder_in_entries(&folder.entries, folder_id) {
                path.insert(0, folder.id);
                return Some(path);
            }
        }
    }
    None
}

pub fn find_folder_parent(entries: &[CollectionEntry], folder_id: Uuid) -> Option<Vec<Uuid>> {
    find_folder_in_entries(entries, folder_id)
}

pub fn rename_request_scope(
    workspace: &mut ApiWorkspace,
    request_id: Uuid,
    name: &str,
) -> Result<(), String> {
    let request = workspace
        .find_request_mut(request_id)
        .ok_or_else(|| format!("request {request_id} was not found"))?;
    request.name = name.to_owned();
    Ok(())
}

pub fn collect_entries_flat(entries: &[CollectionEntry]) -> (Vec<ApiFolder>, Vec<ApiRequest>) {
    let mut folders = Vec::new();
    let mut requests = Vec::new();
    for entry in entries {
        match entry {
            CollectionEntry::Folder(folder) => {
                folders.push(folder.clone());
                let (nested_folders, nested_requests) = collect_entries_flat(&folder.entries);
                folders.extend(nested_folders);
                requests.extend(nested_requests);
            }
            CollectionEntry::Request(request) => requests.push(request.as_ref().clone()),
        }
    }
    (folders, requests)
}

pub fn regenerate_workspace_ids(workspace: &mut ApiWorkspace) {
    workspace.id = Uuid::new_v4();
    regenerate_environment_ids(&mut workspace.environments);
    for variable in &mut workspace.variables {
        variable.id = Uuid::new_v4();
    }
    for collection in &mut workspace.collections {
        regenerate_collection_ids(collection);
    }
}

fn regenerate_environment_ids(environments: &mut [thandy_api_workbench::ApiEnvironment]) {
    for environment in environments {
        environment.id = Uuid::new_v4();
        for variable in &mut environment.variables {
            variable.id = Uuid::new_v4();
        }
    }
}

pub fn regenerate_collection_ids(collection: &mut ApiCollection) {
    collection.id = Uuid::new_v4();
    for variable in &mut collection.variables {
        variable.id = Uuid::new_v4();
    }
    regenerate_entries_ids(&mut collection.entries);
}

pub fn regenerate_folder_ids(folder: &mut ApiFolder) {
    folder.id = Uuid::new_v4();
    for variable in &mut folder.variables {
        variable.id = Uuid::new_v4();
    }
    regenerate_entries_ids(&mut folder.entries);
}

pub fn regenerate_request_id(request: &mut ApiRequest) {
    request.id = Uuid::new_v4();
    for variable in &mut request.variables {
        variable.id = Uuid::new_v4();
    }
}

fn regenerate_entries_ids(entries: &mut [CollectionEntry]) {
    for entry in entries {
        match entry {
            CollectionEntry::Folder(folder) => regenerate_folder_ids(folder),
            CollectionEntry::Request(request) => regenerate_request_id(request),
        }
    }
}

pub fn unique_name(base: &str, existing: impl Iterator<Item = impl AsRef<str>>) -> String {
    let existing = existing
        .map(|name| name.as_ref().to_owned())
        .collect::<BTreeSet<_>>();
    if !existing.contains(base) {
        return base.to_owned();
    }
    for suffix in 2..10_000 {
        let candidate = format!("{base} {suffix}");
        if !existing.contains(&candidate) {
            return candidate;
        }
    }
    format!("{base} {}", Uuid::new_v4())
}

pub fn import_content_into_state(
    state: &mut WorkspaceState,
    content: ExportContent,
    target_workspace: Option<Uuid>,
    target_collection: Option<Uuid>,
    target_folder: Option<Uuid>,
    storage: &mut Storage,
) -> Result<Value, String> {
    let mut result = serde_json::Map::new();
    match content {
        ExportContent::Workspace(mut imported) => {
            regenerate_workspace_ids(&mut imported);
            let workspace_id = imported.id;
            let globals = imported.variables.clone();
            if imported.collections.is_empty() && !globals.is_empty() {
                let mut collection = ApiCollection::new("Imported workspace variables");
                collection.variables = globals.clone();
                collection.id = Uuid::new_v4();
                imported.collections.push(collection);
            }
            for collection in &mut imported.collections {
                for variable in &globals {
                    if !collection
                        .variables
                        .iter()
                        .any(|item| item.name == variable.name)
                    {
                        let mut local = variable.clone();
                        local.id = Uuid::new_v4();
                        collection.variables.push(local);
                    }
                }
                let existing_names = state
                    .workspaces
                    .iter()
                    .flat_map(|workspace| workspace.collections.iter())
                    .map(|collection| collection.name.clone())
                    .collect::<Vec<_>>();
                collection.name = unique_name(&collection.name, existing_names.iter());
            }
            state.workspaces.push(imported);
            state.active_id = workspace_id;
            result.insert("workspace_id".to_owned(), json!(workspace_id));
        }
        ExportContent::Collection(mut collection) => {
            regenerate_collection_ids(&mut collection);
            let workspace = state.workspace_mut(target_workspace)?;
            let names = workspace
                .collections
                .iter()
                .map(|item| item.name.clone())
                .collect::<Vec<_>>();
            collection.name = unique_name(&collection.name, names.iter());
            let collection_id = collection.id;
            let workspace_id = workspace.id;
            workspace.collections.push(collection);
            let _ = storage;
            result.insert("workspace_id".to_owned(), json!(workspace_id));
            result.insert("collection_id".to_owned(), json!(collection_id));
        }
        ExportContent::Folder(mut folder) => {
            regenerate_folder_ids(&mut folder);
            let workspace = state.workspace_mut(target_workspace)?;
            let collection_id = target_collection.ok_or_else(|| {
                "import.package requires target_collection_id for folder packages".to_owned()
            })?;
            let collection = workspace
                .find_collection_mut(collection_id)
                .ok_or_else(|| format!("collection {collection_id} was not found"))?;
            let sibling_names = collection
                .entries
                .iter()
                .map(|entry| match entry {
                    CollectionEntry::Folder(folder) => folder.name.clone(),
                    CollectionEntry::Request(request) => request.name.clone(),
                })
                .collect::<Vec<_>>();
            folder.name = unique_name(&folder.name, sibling_names.iter());
            let folder_id = folder.id;
            if let Some(parent) = target_folder {
                let parent_folder = collection
                    .find_folder_mut(parent)
                    .ok_or_else(|| format!("folder {parent} was not found"))?;
                parent_folder.entries.push(CollectionEntry::Folder(folder));
            } else {
                collection.entries.push(CollectionEntry::Folder(folder));
            }
            result.insert("collection_id".to_owned(), json!(collection_id));
            result.insert("folder_id".to_owned(), json!(folder_id));
        }
        ExportContent::Request(mut request) => {
            regenerate_request_id(&mut request);
            let workspace = state.workspace_mut(target_workspace)?;
            let collection_id = target_collection.ok_or_else(|| {
                "import.package requires target_collection_id for request packages".to_owned()
            })?;
            let collection = workspace
                .find_collection_mut(collection_id)
                .ok_or_else(|| format!("collection {collection_id} was not found"))?;
            let request_id = request.id;
            let entries = match target_folder {
                Some(parent) => {
                    &mut collection
                        .find_folder_mut(parent)
                        .ok_or_else(|| format!("folder {parent} was not found"))?
                        .entries
                }
                None => &mut collection.entries,
            };
            entries.push(CollectionEntry::Request(Box::new(request)));
            result.insert("collection_id".to_owned(), json!(collection_id));
            result.insert("request_id".to_owned(), json!(request_id));
        }
        ExportContent::Shortcut(mut action) => {
            import_shortcut(state, &mut action, storage)?;
            result.insert("shortcut_id".to_owned(), json!(action.id));
        }
        ExportContent::Shortcuts(mut actions) => {
            let mut shortcuts = Vec::new();
            for mut action in actions.drain(..) {
                import_shortcut(state, &mut action, storage)?;
                shortcuts.push(action.id);
            }
            result.insert("shortcut_ids".to_owned(), json!(shortcuts));
        }
    }
    Ok(Value::Object(result))
}

fn import_shortcut(
    state: &mut WorkspaceState,
    action: &mut thandy_action_core::ActionDefinition,
    storage: &mut Storage,
) -> Result<(), String> {
    action.id = Uuid::new_v4();
    let existing_names = storage
        .list_actions()
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|action| action.name)
        .collect::<Vec<_>>();
    action.name = unique_name(&action.name, existing_names.iter());
    if let Some(snapshot) = action.platform.get("request_snapshot").cloned()
        && let Ok(mut request) = serde_json::from_value::<ApiRequest>(snapshot)
    {
        regenerate_request_id(&mut request);
        let request_id = request.id;
        let workspace = state.workspace_mut(None)?;
        if let Some(collection) = workspace.collections.first_mut() {
            collection
                .entries
                .push(CollectionEntry::Request(Box::new(request)));
            action
                .platform
                .insert("request_id".to_owned(), json!(request_id.to_string()));
        }
    }
    storage
        .save_action(action)
        .map_err(|error| error.to_string())
}

pub fn now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
