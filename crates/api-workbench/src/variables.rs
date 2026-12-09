use std::collections::{BTreeMap, BTreeSet};

use thiserror::Error;
use uuid::Uuid;

use crate::{ApiWorkspace, CollectionEntry, Variable, VariableKind};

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
    if let Some(environment) = workspace
        .active_environment
        .and_then(|id| workspace.find_environment(id))
    {
        apply_scope(&mut values, &environment.variables, "environment")?;
    }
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
        let value = match variable.kind {
            VariableKind::Text => variable.value.clone(),
            VariableKind::Select => select_value(variable, key, scope)?,
        };
        destination.insert(key.to_owned(), value);
    }
    Ok(())
}

/// Validates the option list of a select variable and returns the chosen
/// option. Values are trimmed so a stray space never reaches the request.
fn select_value(
    variable: &Variable,
    name: &str,
    scope: &'static str,
) -> Result<String, VariableError> {
    let mut options = BTreeSet::new();
    for option in &variable.options {
        let option = option.trim();
        if option.is_empty() {
            return Err(VariableError::EmptyOption {
                scope,
                name: name.to_owned(),
            });
        }
        if !options.insert(option.to_owned()) {
            return Err(VariableError::DuplicateOption {
                scope,
                name: name.to_owned(),
                option: option.to_owned(),
            });
        }
    }
    if options.is_empty() {
        return Err(VariableError::EmptyOptions {
            scope,
            name: name.to_owned(),
        });
    }
    let selected = variable.value.trim();
    let option = variable
        .options
        .iter()
        .map(|option| option.trim())
        .find(|option| *option == selected)
        .ok_or_else(|| VariableError::InvalidOption {
            scope,
            name: name.to_owned(),
        })?;
    Ok(option.to_owned())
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
    let Some(value) = values.get(name) else {
        if is_runtime_token(name) {
            return Ok(format!("{{{{{name}}}}}"));
        }
        return Err(VariableError::MissingVariable(name.to_owned()));
    };
    stack.push(name.to_owned());
    let resolved = expand(value, values, stack);
    stack.pop();
    resolved
}

/// Runtime tokens are resolved by the action engine after scoped variables are
/// flattened. They are allowed in variable values but are not part of the
/// workspace symbol table.
pub fn is_runtime_token(name: &str) -> bool {
    matches!(
        name,
        "timestamp"
            | "timestamp.iso"
            | "datetime"
            | "date"
            | "time"
            | "uuid"
            | "os"
            | "arch"
            | "execution.id"
            | "random.uuid"
            | "random.int"
    ) || ["input.", "selected.", "clipboard.", "secret.", "env."]
        .iter()
        .any(|prefix| name.starts_with(prefix))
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
    #[error("select variable '{name}' in {scope} scope needs at least one option")]
    EmptyOptions { scope: &'static str, name: String },
    #[error("select variable '{name}' in {scope} scope has an empty option")]
    EmptyOption { scope: &'static str, name: String },
    #[error("select variable '{name}' in {scope} scope repeats the option '{option}'")]
    DuplicateOption {
        scope: &'static str,
        name: String,
        option: String,
    },
    #[error("select variable '{name}' in {scope} scope must use one of its options")]
    InvalidOption { scope: &'static str, name: String },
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

    #[test]
    fn active_environment_overrides_globals_but_not_collections() {
        let mut workspace = ApiWorkspace::new("Test");
        workspace.variables.push(Variable::new("host", "global"));
        let environment_id = workspace.add_environment("Production");
        workspace
            .find_environment_mut(environment_id)
            .expect("environment")
            .variables
            .push(Variable::new("host", "production"));
        let collection_id = workspace.add_collection("Users");
        let request_id = workspace
            .find_collection_mut(collection_id)
            .expect("collection")
            .add_request(None, "List")
            .expect("request");

        let resolved = effective_variables(&workspace, collection_id, &[], request_id)
            .expect("resolve environment");
        assert_eq!(resolved["host"], "production");

        workspace
            .find_collection_mut(collection_id)
            .expect("collection")
            .variables
            .push(Variable::new("host", "collection"));
        let resolved = effective_variables(&workspace, collection_id, &[], request_id)
            .expect("resolve collection override");
        assert_eq!(resolved["host"], "collection");
    }

    #[test]
    fn select_variables_resolve_to_one_of_their_options() {
        let mut workspace = ApiWorkspace::new("Test");
        workspace
            .variables
            .push(Variable::select("region", "eu", ["us", " eu ", "br"]));
        let collection_id = workspace.add_collection("Users");
        let request_id = workspace
            .find_collection_mut(collection_id)
            .expect("collection")
            .add_request(None, "List")
            .expect("request");

        let resolved = effective_variables(&workspace, collection_id, &[], request_id)
            .expect("resolve select variable");
        assert_eq!(resolved["region"], "eu");
    }

    #[test]
    fn select_variables_reject_unusable_definitions() {
        let cases = [
            (
                Variable::select("region", "us", Vec::<String>::new()),
                "at least one option",
            ),
            (
                Variable::select("region", "us", ["us", " "]),
                "empty option",
            ),
            (
                Variable::select("region", "us", ["us", "eu", " us "]),
                "repeats",
            ),
        ];
        for (variable, expected) in cases {
            let mut workspace = ApiWorkspace::new("Test");
            workspace.variables.push(variable);
            let collection_id = workspace.add_collection("Users");
            let request_id = workspace
                .find_collection_mut(collection_id)
                .expect("collection")
                .add_request(None, "List")
                .expect("request");
            let error = effective_variables(&workspace, collection_id, &[], request_id)
                .expect_err("invalid select variable");
            assert!(
                error.to_string().contains(expected),
                "unexpected error: {error}"
            );
        }

        let mut workspace = ApiWorkspace::new("Test");
        let mut variable = Variable::select("region", "us", ["us", "eu"]);
        variable.value = "apac".to_owned();
        workspace.variables.push(variable);
        let collection_id = workspace.add_collection("Users");
        let request_id = workspace
            .find_collection_mut(collection_id)
            .expect("collection")
            .add_request(None, "List")
            .expect("request");
        assert!(matches!(
            effective_variables(&workspace, collection_id, &[], request_id),
            Err(VariableError::InvalidOption { .. })
        ));
    }

    #[test]
    fn runtime_tokens_survive_variable_resolution() {
        let values = BTreeMap::from([
            (
                "body".to_owned(),
                r#"{"at":"{{timestamp.iso}}","name":"{{input.text}}","key":"{{secret.api_key}}"}"#
                    .to_owned(),
            ),
            ("host".to_owned(), "{{env.THANDY_HOST}}".to_owned()),
        ]);
        let resolved = resolve_variables(&values).expect("resolve runtime tokens");
        assert_eq!(
            resolved["body"],
            r#"{"at":"{{timestamp.iso}}","name":"{{input.text}}","key":"{{secret.api_key}}"}"#
        );
        assert_eq!(resolved["host"], "{{env.THANDY_HOST}}");
        assert!(is_runtime_token("clipboard.text"));
        assert!(!is_runtime_token("not_defined"));
    }
}
