use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiWorkspace {
    pub id: Uuid,
    pub name: String,
    #[serde(default)]
    pub variables: Vec<Variable>,
    #[serde(default)]
    pub environments: Vec<ApiEnvironment>,
    #[serde(default)]
    pub active_environment: Option<Uuid>,
    #[serde(default)]
    pub collections: Vec<ApiCollection>,
}

impl ApiWorkspace {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4(),
            name: name.into(),
            variables: Vec::new(),
            environments: Vec::new(),
            active_environment: None,
            collections: Vec::new(),
        }
    }

    pub fn add_environment(&mut self, name: impl Into<String>) -> Uuid {
        let environment = ApiEnvironment::new(name);
        let id = environment.id;
        self.environments.push(environment);
        self.active_environment.get_or_insert(id);
        id
    }

    pub fn find_environment(&self, id: Uuid) -> Option<&ApiEnvironment> {
        self.environments
            .iter()
            .find(|environment| environment.id == id)
    }

    pub fn find_environment_mut(&mut self, id: Uuid) -> Option<&mut ApiEnvironment> {
        self.environments
            .iter_mut()
            .find(|environment| environment.id == id)
    }

    pub fn add_collection(&mut self, name: impl Into<String>) -> Uuid {
        let collection = ApiCollection::new(name);
        let id = collection.id;
        self.collections.push(collection);
        id
    }

    pub fn find_request(&self, id: Uuid) -> Option<&ApiRequest> {
        self.collections
            .iter()
            .find_map(|collection| collection.find_request(id))
    }

    pub fn find_request_mut(&mut self, id: Uuid) -> Option<&mut ApiRequest> {
        self.collections
            .iter_mut()
            .find_map(|collection| collection.find_request_mut(id))
    }

    pub fn find_collection(&self, id: Uuid) -> Option<&ApiCollection> {
        self.collections
            .iter()
            .find(|collection| collection.id == id)
    }

    pub fn find_collection_mut(&mut self, id: Uuid) -> Option<&mut ApiCollection> {
        self.collections
            .iter_mut()
            .find(|collection| collection.id == id)
    }

    pub fn find_folder(&self, id: Uuid) -> Option<&ApiFolder> {
        self.collections
            .iter()
            .find_map(|collection| collection.find_folder(id))
    }

    pub fn find_folder_mut(&mut self, id: Uuid) -> Option<&mut ApiFolder> {
        self.collections
            .iter_mut()
            .find_map(|collection| collection.find_folder_mut(id))
    }

    pub fn remove_entry(&mut self, id: Uuid) -> bool {
        if let Some(index) = self
            .collections
            .iter()
            .position(|collection| collection.id == id)
        {
            self.collections.remove(index);
            return true;
        }
        for collection in &mut self.collections {
            if collection.remove_entry(id) {
                return true;
            }
        }
        false
    }

    pub fn move_request(
        &mut self,
        request_id: Uuid,
        target_collection_id: Uuid,
        target_folder_id: Option<Uuid>,
    ) -> bool {
        let Some(target_collection) = self.find_collection(target_collection_id) else {
            return false;
        };
        if target_folder_id.is_some_and(|id| target_collection.find_folder(id).is_none()) {
            return false;
        }

        let request = self
            .collections
            .iter_mut()
            .find_map(|collection| take_request(&mut collection.entries, request_id));
        let Some(request) = request else {
            return false;
        };

        let Some(target_collection) = self.find_collection_mut(target_collection_id) else {
            return false;
        };
        let entries = match target_folder_id {
            Some(folder_id) => {
                let Some(folder) = target_collection.find_folder_mut(folder_id) else {
                    return false;
                };
                &mut folder.entries
            }
            None => &mut target_collection.entries,
        };
        entries.push(CollectionEntry::Request(request));
        true
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiEnvironment {
    pub id: Uuid,
    pub name: String,
    #[serde(default)]
    pub variables: Vec<Variable>,
}

impl ApiEnvironment {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4(),
            name: name.into(),
            variables: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiCollection {
    pub id: Uuid,
    pub name: String,
    #[serde(default)]
    pub variables: Vec<Variable>,
    #[serde(default)]
    pub entries: Vec<CollectionEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub postman_extra: Option<Value>,
}

impl ApiCollection {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4(),
            name: name.into(),
            variables: Vec::new(),
            entries: Vec::new(),
            postman_extra: None,
        }
    }

    pub fn add_folder(
        &mut self,
        parent_folder: Option<Uuid>,
        name: impl Into<String>,
    ) -> Option<Uuid> {
        let folder = ApiFolder::new(name);
        let id = folder.id;
        let entries = match parent_folder {
            None => &mut self.entries,
            Some(parent) => &mut self.find_folder_mut(parent)?.entries,
        };
        entries.push(CollectionEntry::Folder(folder));
        Some(id)
    }

    pub fn add_request(
        &mut self,
        parent_folder: Option<Uuid>,
        name: impl Into<String>,
    ) -> Option<Uuid> {
        let request = ApiRequest::new(name);
        let id = request.id;
        let entries = match parent_folder {
            None => &mut self.entries,
            Some(parent) => &mut self.find_folder_mut(parent)?.entries,
        };
        entries.push(CollectionEntry::Request(Box::new(request)));
        Some(id)
    }

    pub fn find_request(&self, id: Uuid) -> Option<&ApiRequest> {
        self.entries.iter().find_map(|entry| match entry {
            CollectionEntry::Request(request) if request.id == id => Some(request.as_ref()),
            CollectionEntry::Folder(folder) => folder.find_request(id),
            _ => None,
        })
    }

    pub fn find_request_mut(&mut self, id: Uuid) -> Option<&mut ApiRequest> {
        self.entries.iter_mut().find_map(|entry| match entry {
            CollectionEntry::Request(request) if request.id == id => Some(request.as_mut()),
            CollectionEntry::Folder(folder) => folder.find_request_mut(id),
            _ => None,
        })
    }

    pub fn find_folder(&self, id: Uuid) -> Option<&ApiFolder> {
        self.entries.iter().find_map(|entry| match entry {
            CollectionEntry::Folder(folder) if folder.id == id => Some(folder),
            CollectionEntry::Folder(folder) => folder.find_folder(id),
            _ => None,
        })
    }

    pub fn find_folder_mut(&mut self, id: Uuid) -> Option<&mut ApiFolder> {
        for entry in &mut self.entries {
            if let CollectionEntry::Folder(folder) = entry {
                if folder.id == id {
                    return Some(folder);
                }
                if let Some(found) = folder.find_folder_mut(id) {
                    return Some(found);
                }
            }
        }
        None
    }

    pub fn remove_entry(&mut self, id: Uuid) -> bool {
        remove_from_entries(&mut self.entries, id)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiFolder {
    pub id: Uuid,
    pub name: String,
    #[serde(default)]
    pub variables: Vec<Variable>,
    #[serde(default)]
    pub entries: Vec<CollectionEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub postman_extra: Option<Value>,
}

impl ApiFolder {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4(),
            name: name.into(),
            variables: Vec::new(),
            entries: Vec::new(),
            postman_extra: None,
        }
    }

    pub fn add_folder(&mut self, name: impl Into<String>) -> Uuid {
        let folder = Self::new(name);
        let id = folder.id;
        self.entries.push(CollectionEntry::Folder(folder));
        id
    }

    pub fn add_request(&mut self, name: impl Into<String>) -> Uuid {
        let request = ApiRequest::new(name);
        let id = request.id;
        self.entries
            .push(CollectionEntry::Request(Box::new(request)));
        id
    }

    pub fn find_request(&self, id: Uuid) -> Option<&ApiRequest> {
        self.entries.iter().find_map(|entry| match entry {
            CollectionEntry::Request(request) if request.id == id => Some(request.as_ref()),
            CollectionEntry::Folder(folder) => folder.find_request(id),
            _ => None,
        })
    }

    pub fn find_request_mut(&mut self, id: Uuid) -> Option<&mut ApiRequest> {
        self.entries.iter_mut().find_map(|entry| match entry {
            CollectionEntry::Request(request) if request.id == id => Some(request.as_mut()),
            CollectionEntry::Folder(folder) => folder.find_request_mut(id),
            _ => None,
        })
    }

    pub fn find_folder(&self, id: Uuid) -> Option<&ApiFolder> {
        self.entries.iter().find_map(|entry| match entry {
            CollectionEntry::Folder(folder) if folder.id == id => Some(folder),
            CollectionEntry::Folder(folder) => folder.find_folder(id),
            _ => None,
        })
    }

    pub fn find_folder_mut(&mut self, id: Uuid) -> Option<&mut ApiFolder> {
        for entry in &mut self.entries {
            if let CollectionEntry::Folder(folder) = entry {
                if folder.id == id {
                    return Some(folder);
                }
                if let Some(found) = folder.find_folder_mut(id) {
                    return Some(found);
                }
            }
        }
        None
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum CollectionEntry {
    Folder(ApiFolder),
    Request(Box<ApiRequest>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiRequest {
    pub id: Uuid,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub method: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub query: Vec<KeyValue>,
    #[serde(default)]
    pub headers: Vec<KeyValue>,
    #[serde(default)]
    pub auth: AuthConfig,
    #[serde(default)]
    pub body: ApiBody,
    #[serde(default)]
    pub variables: Vec<Variable>,
    #[serde(default = "default_timeout")]
    pub timeout_ms: u64,
    #[serde(default = "default_response_limit")]
    pub max_response_bytes: usize,
    #[serde(default = "default_response_kind")]
    pub response_kind: String,
    #[serde(default)]
    pub json_pointer: Option<String>,
    #[serde(default = "default_true")]
    pub follow_redirects: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub postman_extra: Option<Value>,
}

impl ApiRequest {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4(),
            name: name.into(),
            description: String::new(),
            method: "GET".to_owned(),
            url: String::new(),
            query: Vec::new(),
            headers: Vec::new(),
            auth: AuthConfig::None,
            body: ApiBody::None,
            variables: Vec::new(),
            timeout_ms: default_timeout(),
            max_response_bytes: default_response_limit(),
            response_kind: default_response_kind(),
            json_pointer: None,
            follow_redirects: true,
            postman_extra: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeyValue {
    pub name: String,
    #[serde(default)]
    pub value: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub description: String,
}

impl KeyValue {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
            enabled: true,
            description: String::new(),
        }
    }
}

/// How a variable value is authored.
///
/// `Text` is a free-form value. `Select` keeps a list of allowed options next to
/// the variable (and therefore inside the workspace/request that owns it), so
/// the value can only be one of them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VariableKind {
    #[default]
    Text,
    Select,
}

impl VariableKind {
    pub const ALL: &'static [Self] = &[Self::Text, Self::Select];
}

impl std::fmt::Display for VariableKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Text => "Text",
            Self::Select => "Select",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Variable {
    pub id: Uuid,
    pub name: String,
    #[serde(default)]
    pub value: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub secret: bool,
    #[serde(default)]
    pub kind: VariableKind,
    #[serde(default)]
    pub options: Vec<String>,
}

impl Variable {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4(),
            name: name.into(),
            value: value.into(),
            enabled: true,
            secret: false,
            kind: VariableKind::Text,
            options: Vec::new(),
        }
    }

    /// Creates a select variable, defaulting to the first option when the
    /// provided value is not part of the list.
    pub fn select(
        name: impl Into<String>,
        value: impl Into<String>,
        options: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        let mut variable = Self::new(name, value);
        variable.kind = VariableKind::Select;
        variable.options = options.into_iter().map(Into::into).collect();
        variable.ensure_select_value();
        variable
    }

    /// Value produced when the variable is resolved. Select variables keep
    /// their chosen option; if it is missing, the first option is used so a
    /// half-edited variable never leaks an arbitrary value into a request.
    pub fn resolved_value(&self) -> String {
        if self.kind != VariableKind::Select {
            return self.value.clone();
        }
        let selected = self.value.trim();
        if self.options.iter().any(|option| option.trim() == selected) {
            return selected.to_owned();
        }
        self.options
            .first()
            .map(|option| option.trim().to_owned())
            .unwrap_or_default()
    }

    /// Keeps a select variable pointing at one of its options. Has no effect for
    /// text variables and does not create options on its own.
    pub fn ensure_select_value(&mut self) {
        if self.kind != VariableKind::Select || self.options.is_empty() {
            return;
        }
        let selected = self.value.trim();
        if !self.options.iter().any(|option| option.trim() == selected) {
            self.value = self.options[0].clone();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AuthConfig {
    #[default]
    None,
    Bearer {
        token: String,
    },
    Basic {
        username: String,
        password: String,
    },
    ApiKey {
        name: String,
        value: String,
        location: ApiKeyLocation,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiKeyLocation {
    Header,
    Query,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ApiBody {
    #[default]
    None,
    Json {
        raw: String,
    },
    Text {
        raw: String,
        #[serde(default = "default_content_type")]
        content_type: String,
    },
    FormUrlEncoded {
        fields: Vec<KeyValue>,
    },
    Multipart {
        fields: Vec<MultipartField>,
    },
    Binary {
        path: String,
        #[serde(default)]
        content_type: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MultipartField {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub value: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub content_type: Option<String>,
}

fn remove_from_entries(entries: &mut Vec<CollectionEntry>, id: Uuid) -> bool {
    if let Some(index) = entries.iter().position(|entry| match entry {
        CollectionEntry::Folder(folder) => folder.id == id,
        CollectionEntry::Request(request) => request.id == id,
    }) {
        entries.remove(index);
        return true;
    }
    entries.iter_mut().any(|entry| match entry {
        CollectionEntry::Folder(folder) => remove_from_entries(&mut folder.entries, id),
        CollectionEntry::Request(_) => false,
    })
}

fn take_request(entries: &mut Vec<CollectionEntry>, id: Uuid) -> Option<Box<ApiRequest>> {
    if let Some(index) = entries
        .iter()
        .position(|entry| matches!(entry, CollectionEntry::Request(request) if request.id == id))
    {
        let CollectionEntry::Request(request) = entries.remove(index) else {
            unreachable!();
        };
        return Some(request);
    }
    entries.iter_mut().find_map(|entry| match entry {
        CollectionEntry::Folder(folder) => take_request(&mut folder.entries, id),
        CollectionEntry::Request(_) => None,
    })
}

fn default_enabled() -> bool {
    true
}

fn default_true() -> bool {
    true
}

fn default_timeout() -> u64 {
    30_000
}

fn default_response_limit() -> usize {
    10 * 1024 * 1024
}

fn default_response_kind() -> String {
    "auto".to_owned()
}

fn default_content_type() -> String {
    "text/plain".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_variables_load_as_text_and_keep_their_value() {
        let variable: Variable = serde_json::from_value(serde_json::json!({
            "id": Uuid::new_v4(),
            "name": "host",
            "value": "https://api.test"
        }))
        .expect("legacy variable");

        assert_eq!(variable.kind, VariableKind::Text);
        assert!(variable.options.is_empty());
        assert_eq!(variable.resolved_value(), "https://api.test");
    }

    #[test]
    fn select_variables_survive_serialization_roundtrips() {
        let variable = Variable::select("region", "eu", ["us", "eu"]);
        let encoded = serde_json::to_string(&variable).expect("serialize");
        let decoded: Variable = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded, variable);
        assert_eq!(decoded.resolved_value(), "eu");
    }

    #[test]
    fn select_variables_keep_the_chosen_option_valid() {
        let mut variable = Variable::select("region", "apac", ["us", "eu"]);
        assert_eq!(variable.value, "us");
        variable.value = "eu".to_owned();
        variable.ensure_select_value();
        assert_eq!(variable.value, "eu");
        variable.value = "not-an-option".to_owned();
        variable.ensure_select_value();
        assert_eq!(variable.value, "us");
        assert_eq!(variable.resolved_value(), "us");
    }

    #[test]
    fn collections_support_nested_folders_requests_and_recursive_delete() {
        let mut workspace = ApiWorkspace::new("Workspace");
        let collection_id = workspace.add_collection("Users");
        let collection = workspace
            .find_collection_mut(collection_id)
            .expect("collection exists");
        let folder_id = collection
            .add_folder(None, "Admin")
            .expect("create root folder");
        let nested_id = workspace
            .find_folder_mut(folder_id)
            .expect("folder exists")
            .add_folder("Tokens");
        let request_id = workspace
            .find_folder_mut(nested_id)
            .expect("nested folder exists")
            .add_request("Refresh");

        assert_eq!(workspace.find_request(request_id).unwrap().name, "Refresh");
        assert!(workspace.remove_entry(nested_id));
        assert!(workspace.find_request(request_id).is_none());
        assert!(workspace.remove_entry(collection_id));
        assert!(workspace.collections.is_empty());
    }
}
