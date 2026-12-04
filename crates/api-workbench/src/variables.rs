use std::collections::{BTreeMap, BTreeSet};

use thiserror::Error;
use uuid::Uuid;

use crate::{ApiWorkspace, CollectionEntry, Variable};

/// Resolve global, collection, nested-folder, and request variables in increasing
/// specificity. A variable in a deeper scope overrides the same name above it.
pub fn effective_variables(
    workspace: &ApiWorkspace,
    collection_id: Uuid,
    folder_path: &[Uuid],
    request_id: Uuid,
) -> Result<BTreeMap<String, String>, VariableError> {
    let collection = workspace
        .find_collection(collection_id)
        .ok_or(VariableError::CollectionNotFound)?;
    let mut values = BTreeMap::new();
    apply_scope(&mut values, &workspace.variables, "global")?;
    apply_scope(&mut values, &collection.variables, "collection")?;

    let mut entries = &collection.entries;
    for folder_id in folder_path {
        let folder = entries
            .iter()
            .find_map(|entry| match entry {
                CollectionEntry::Folder(folder) if folder.id == *folder_id => Some(folder),
                _ => None,
            })
            .ok_or(VariableError::FolderNotFound)?;
        apply_scope(&mut values, &folder.variables, "folder")?;
        entries = &folder.entries;
    }

    let request = entries
        .iter()
        .find_map(|entry| match entry {
            CollectionEntry::Request(request) if request.id == request_id => Some(request),
            _ => None,
        })
        .ok_or(VariableError::RequestNotFound)?;
    apply_scope(&mut values, &request.variables, "request")?;
    resolve_variables(&values)
}

/// Resolve `{{name}}` references in variable values, detecting missing references,
/// malformed templates, and cycles before a request is sent.
pub fn resolve_variables(
    values: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, VariableError> {
    values
        .keys()
        .map(|key| Ok((key.clone(), resolve_one(key, values, &mut Vec::new())?)))
        .collect()
}

fn apply_scope(
    destination: &mut BTreeMap<String, String>,
    variables: &[Variable],
    scope: &'static str,
) -> Result<(), VariableError> {
    let mut seen = BTreeSet::new();
    for variable in variables.iter().filter(|variable| variable.enabled) {
        let key = variable.name.trim();
        if key.is_empty() {
            return Err(VariableError::EmptyName(scope));
        }
        if !seen.insert(key.to_owned()) {
            return Err(VariableError::DuplicateName {
                scope,
                name: key.to_owned(),
            });
        }
        destination.insert(key.to_owned(), variable.value.clone());
    }
    Ok(())
}

fn resolve_one(
    name: &str,
    values: &BTreeMap<String, String>,
    stack: &mut Vec<String>,
) -> Result<String, VariableError> {
    if stack.iter().any(|item| item == name) {
        let mut chain = stack.join(" → ");
        if !chain.is_empty() {
            chain.push_str(" → ");
        }
        chain.push_str(name);
        return Err(VariableError::Cycle(chain));
    }
    let value = values
        .get(name)
        .ok_or_else(|| VariableError::MissingVariable(name.to_owned()))?;
    stack.push(name.to_owned());
    let resolved = expand(value, values, stack);
    stack.pop();
    resolved
}

fn expand(
    value: &str,
    values: &BTreeMap<String, String>,
    stack: &mut Vec<String>,
) -> Result<String, VariableError> {
    let mut output = String::with_capacity(value.len());
    let mut remaining = value;
    while let Some(start) = remaining.find("{{") {
        output.push_str(&remaining[..start]);
        let after_start = &remaining[start + 2..];
        let Some(end) = after_start.find("}}") else {
            return Err(VariableError::MalformedTemplate);
        };
        let name = after_start[..end].trim();
        if name.is_empty() {
            return Err(VariableError::MalformedTemplate);
        }
        output.push_str(&resolve_one(name, values, stack)?);
        remaining = &after_start[end + 2..];
    }
    output.push_str(remaining);
    Ok(output)
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum VariableError {
    #[error("collection does not exist")]
    CollectionNotFound,
    #[error("folder is not inside the selected collection path")]
    FolderNotFound,
    #[error("request is not inside the selected collection path")]
    RequestNotFound,
    #[error("{0} variable name cannot be empty")]
    EmptyName(&'static str),
    #[error("duplicate variable '{name}' in {scope} scope")]
    DuplicateName { scope: &'static str, name: String },
    #[error("variable '{0}' is not defined")]
    MissingVariable(String),
    #[error("variable reference cycle: {0}")]
    Cycle(String),
    #[error("variable contains a malformed {{...}} expression")]
    MalformedTemplate,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ApiRequest;

    #[test]
    fn deeper_scopes_override_and_nested_variables_resolve() {
        let mut workspace = ApiWorkspace::new("Test");
        workspace
            .variables
            .push(Variable::new("host", "https://global.test"));
        let collection_id = workspace.add_collection("Users");
        let collection = workspace
            .find_collection_mut(collection_id)
            .expect("collection exists");
        collection.variables.push(Variable::new("version", "v1"));
        let folder_id = collection.add_folder(None, "Admin").expect("add folder");
        let folder = workspace.find_folder_mut(folder_id).expect("folder exists");
        folder
            .variables
            .push(Variable::new("base_url", "{{host}}/{{version}}/admin"));
        let request_id = workspace
            .find_folder_mut(folder_id)
            .expect("folder exists")
            .entries
            .push_and_return_request("List users");
        workspace
            .find_request_mut(request_id)
            .expect("request exists")
            .variables
            .push(Variable::new("version", "v2"));

        let resolved = effective_variables(&workspace, collection_id, &[folder_id], request_id)
            .expect("resolve scoped variables");
        assert_eq!(resolved["base_url"], "https://global.test/v2/admin");
        assert_eq!(resolved["version"], "v2");
    }

    trait TestEntries {
        fn push_and_return_request(&mut self, name: &str) -> Uuid;
    }

    impl TestEntries for Vec<CollectionEntry> {
        fn push_and_return_request(&mut self, name: &str) -> Uuid {
            let request = ApiRequest::new(name);
            let id = request.id;
            self.push(CollectionEntry::Request(Box::new(request)));
            id
        }
    }

    #[test]
    fn cycles_and_missing_variables_are_errors() {
        let values = BTreeMap::from([
            ("a".to_owned(), "{{b}}".to_owned()),
            ("b".to_owned(), "{{a}}".to_owned()),
        ]);
        assert!(matches!(
            resolve_variables(&values),
            Err(VariableError::Cycle(_))
        ));
        assert_eq!(
            resolve_variables(&BTreeMap::from([(
                "a".to_owned(),
                "{{not_defined}}".to_owned()
            )])),
            Err(VariableError::MissingVariable("not_defined".to_owned()))
        );
    }
}
