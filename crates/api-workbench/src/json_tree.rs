use serde_json::Value;

/// One visible line in the JSON response tree. `path` is a JSON Pointer that can
/// be persisted as a response filter and applied by the shared engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonRow {
    pub path: String,
    pub depth: usize,
    pub label: String,
    pub preview: String,
    pub kind: JsonKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonKind {
    Object,
    Array,
    String,
    Number,
    Boolean,
    Null,
    Root,
}

impl JsonKind {
    pub fn symbol(self) -> &'static str {
        match self {
            Self::Object => "{}",
            Self::Array => "[]",
            Self::String => "\"",
            Self::Number => "#",
            Self::Boolean => "✓",
            Self::Null => "∅",
            Self::Root => "◆",
        }
    }
}

/// Flattens a JSON value into rows suitable for a virtualized tree view. A
/// non-empty filter matches labels, previews, paths, and kinds; matching is
/// case-insensitive and keeps the original tree depth for indentation.
pub fn flatten(value: &Value, filter: &str) -> Vec<JsonRow> {
    let mut rows = Vec::new();
    push_row(value, "", 0, "$", &mut rows);
    let filter = filter.trim().to_lowercase();
    if filter.is_empty() {
        return rows;
    }
    rows.into_iter()
        .filter(|row| {
            row.label.to_lowercase().contains(&filter)
                || row.preview.to_lowercase().contains(&filter)
                || row.path.to_lowercase().contains(&filter)
                || row.kind.symbol().contains(&filter)
        })
        .collect()
}

/// Returns the JSON Pointer for a row, treating the synthetic root label as "".
pub fn pointer_for(row: &JsonRow) -> String {
    if row.kind == JsonKind::Root {
        String::new()
    } else {
        row.path.clone()
    }
}

fn push_row(value: &Value, path: &str, depth: usize, label: &str, rows: &mut Vec<JsonRow>) {
    let kind = match value {
        Value::Object(_) => JsonKind::Object,
        Value::Array(_) => JsonKind::Array,
        Value::String(_) => JsonKind::String,
        Value::Number(_) => JsonKind::Number,
        Value::Bool(_) => JsonKind::Boolean,
        Value::Null => JsonKind::Null,
    };
    let preview = match value {
        Value::Object(map) => format!("{{}} {} fields", map.len()),
        Value::Array(items) => format!("[] {} items", items.len()),
        Value::String(text) => format!("\"{}\"", truncate(text, 120)),
        other => truncate(&other.to_string(), 120),
    };
    rows.push(JsonRow {
        path: path.to_owned(),
        depth,
        label: label.to_owned(),
        preview,
        kind: if depth == 0 && path.is_empty() {
            JsonKind::Root
        } else {
            kind
        },
    });

    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let child_path = format!("{path}/{}", escape_pointer(key));
                push_row(child, &child_path, depth + 1, key, rows);
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                let child_path = format!("{path}/{index}");
                push_row(child, &child_path, depth + 1, &format!("[{index}]"), rows);
            }
        }
        _ => {}
    }
}

fn escape_pointer(value: &str) -> String {
    value.replace('~', "~0").replace('/', "~1")
}

fn truncate(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        return value.to_owned();
    }
    let mut output = value.chars().take(limit).collect::<String>();
    output.push('…');
    output
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn flattens_nested_values_with_escaped_json_pointers() {
        let value = json!({
            "user": {"a/b": {"~key": [10, true, null]}},
            "name": "Thandy"
        });
        let rows = flatten(&value, "");
        let paths = rows.iter().map(|row| row.path.as_str()).collect::<Vec<_>>();
        assert!(paths.contains(&"/user/a~1b/~0key/0"));
        assert!(paths.contains(&"/name"));
        let root = rows.first().expect("root row");
        assert_eq!(root.kind, JsonKind::Root);
        assert_eq!(pointer_for(root), "");
        assert_eq!(rows.len(), 8);
    }

    #[test]
    fn filters_by_key_value_path_and_kind() {
        let value =
            json!({"status": "ok", "count": 2, "items": [{"name": "Alpha"}, {"name": "Beta"}]});
        let status = flatten(&value, "status");
        assert_eq!(status.len(), 1);
        assert_eq!(status[0].preview, "\"ok\"");
        let alpha = flatten(&value, "alpha");
        assert_eq!(alpha.len(), 1);
        assert_eq!(pointer_for(&alpha[0]), "/items/0/name");
        assert_eq!(flatten(&value, "#").len(), 1);
    }

    #[test]
    fn flattens_large_documents_within_budget() {
        let items = (0..5_000)
            .map(|index| json!({"id": index, "name": format!("item-{index}")}))
            .collect::<Vec<_>>();
        let value = json!({"items": items});
        let started = std::time::Instant::now();
        let rows = flatten(&value, "");
        let elapsed = started.elapsed();
        assert_eq!(rows.len(), 15_002);
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "flattening 5000 items took {elapsed:?}"
        );
    }

    #[test]
    fn previews_are_bounded_for_large_strings() {
        let value = json!({"long": "x".repeat(500)});
        let rows = flatten(&value, "long");
        assert!(rows[0].preview.chars().count() <= 124);
    }
}
