#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteAction {
    OpenApi,
    OpenShortcuts,
    OpenWebhooks,
    OpenHistory,
    OpenMcp,
    OpenSettings,
    NewRequest,
    NewShortcut,
    RunRequest,
    CopyResponse,
    FocusTreeFilter,
    ClipboardHistory,
    ToggleClipboardPause,
    ClearClipboard,
    ExportSelection,
    ImportPostman,
    ExportPostman,
    CancelRun,
}

#[derive(Debug, Clone, Copy)]
pub struct Command {
    pub action: PaletteAction,
    pub title: &'static str,
    pub hint: &'static str,
    pub keywords: &'static str,
    pub shortcut: &'static str,
}

pub const COMMANDS: &[Command] = &[
    Command {
        action: PaletteAction::OpenApi,
        title: "Go to API Studio",
        hint: "Browse collections and send requests",
        keywords: "api requests collections workspace",
        shortcut: "Ctrl+1",
    },
    Command {
        action: PaletteAction::OpenShortcuts,
        title: "Go to Shortcuts",
        hint: "Manage actions and global hotkeys",
        keywords: "actions hotkeys automations",
        shortcut: "Ctrl+2",
    },
    Command {
        action: PaletteAction::OpenWebhooks,
        title: "Go to Webhooks",
        hint: "Receive requests on local and public endpoints",
        keywords: "hooks endpoint tunnel receive",
        shortcut: "Ctrl+3",
    },
    Command {
        action: PaletteAction::OpenHistory,
        title: "Go to Execution History",
        hint: "Inspect completed and failed runs",
        keywords: "runs results logs history",
        shortcut: "Ctrl+4",
    },
    Command {
        action: PaletteAction::OpenMcp,
        title: "Go to MCP Server",
        hint: "Manage agent sessions, scopes and audit log",
        keywords: "mcp agent model context protocol server",
        shortcut: "Ctrl+5",
    },
    Command {
        action: PaletteAction::OpenSettings,
        title: "Go to Settings",
        hint: "Startup, clipboard, secrets and transfer",
        keywords: "preferences configuration",
        shortcut: "Ctrl+6",
    },
    Command {
        action: PaletteAction::NewRequest,
        title: "New request",
        hint: "Create a request in the selected collection",
        keywords: "create add http",
        shortcut: "Ctrl+N",
    },
    Command {
        action: PaletteAction::NewShortcut,
        title: "New shortcut",
        hint: "Create an action with an input and hotkey",
        keywords: "action automation create",
        shortcut: "Ctrl+Shift+N",
    },
    Command {
        action: PaletteAction::RunRequest,
        title: "Run selected request",
        hint: "Send the current request and show the response",
        keywords: "send execute http",
        shortcut: "Ctrl+Enter",
    },
    Command {
        action: PaletteAction::CopyResponse,
        title: "Copy response to clipboard",
        hint: "Copy the visible response body",
        keywords: "copy clipboard response output",
        shortcut: "Ctrl+Shift+C",
    },
    Command {
        action: PaletteAction::FocusTreeFilter,
        title: "Focus request filter",
        hint: "Jump to the search box in the Requests tree",
        keywords: "search find filter tree requests",
        shortcut: "Ctrl+F",
    },
    Command {
        action: PaletteAction::ClipboardHistory,
        title: "Open clipboard history",
        hint: "Search and restore copied text",
        keywords: "copy paste clipboard",
        shortcut: "Ctrl+Alt+H",
    },
    Command {
        action: PaletteAction::ToggleClipboardPause,
        title: "Pause or resume clipboard monitoring",
        hint: "Stop recording copies temporarily",
        keywords: "privacy pause monitor",
        shortcut: "",
    },
    Command {
        action: PaletteAction::ClearClipboard,
        title: "Clear recent clipboard items",
        hint: "Favorites are preserved",
        keywords: "delete cleanup clipboard",
        shortcut: "",
    },
    Command {
        action: PaletteAction::ExportSelection,
        title: "Export encrypted selection",
        hint: "Save the current resource as a .thandy file",
        keywords: "backup transfer age",
        shortcut: "",
    },
    Command {
        action: PaletteAction::ImportPostman,
        title: "Import Postman JSON",
        hint: "Bring in a Postman collection, environment or data dump",
        keywords: "postman collection environment import migrate json",
        shortcut: "",
    },
    Command {
        action: PaletteAction::ExportPostman,
        title: "Export Postman JSON",
        hint: "Save the selected item as a Postman collection file",
        keywords: "postman collection export share json",
        shortcut: "",
    },
    Command {
        action: PaletteAction::CancelRun,
        title: "Cancel running request",
        hint: "Abort the active HTTP execution",
        keywords: "stop abort http",
        shortcut: "",
    },
];

/// Returns commands ranked by the first matching field. Exact title prefixes
/// rank before keyword matches so short queries behave predictably.
pub fn filter_commands(query: &str) -> Vec<Command> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return COMMANDS.to_vec();
    }
    let mut ranked = COMMANDS
        .iter()
        .filter_map(|command| {
            let title = command.title.to_lowercase();
            let hint = command.hint.to_lowercase();
            let keywords = command.keywords.to_lowercase();
            let score = if title.starts_with(&query) {
                0
            } else if title.contains(&query) {
                1
            } else if keywords
                .split_whitespace()
                .any(|word| word.starts_with(&query))
            {
                2
            } else if hint.contains(&query) || keywords.contains(&query) {
                3
            } else {
                return None;
            };
            Some((score, command.title, *command))
        })
        .collect::<Vec<_>>();
    ranked.sort_by_key(|(score, title, _)| (*score, *title));
    ranked.into_iter().map(|(_, _, command)| command).collect()
}

/// Moves the palette selection by `delta`, clamped to the available range.
/// The palette deliberately does not wrap at the ends so keyboard focus stays
/// visually stable.
pub fn move_selection(current: usize, delta: isize, count: usize) -> usize {
    if count == 0 {
        return 0;
    }
    if delta.is_negative() {
        current.saturating_sub(delta.unsigned_abs()).min(count - 1)
    } else {
        current.saturating_add(delta as usize).min(count - 1)
    }
}

/// Returns the command under the current selection for a query.
pub fn selected_command(query: &str, selection: usize) -> Option<Command> {
    filter_commands(query).get(selection).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_query_lists_every_command() {
        assert_eq!(filter_commands("  ").len(), COMMANDS.len());
    }

    #[test]
    fn title_matches_rank_above_keyword_matches() {
        let results = filter_commands("new");
        assert!(results.len() >= 2);
        assert_eq!(results[0].action, PaletteAction::NewRequest);
        assert_eq!(results[1].action, PaletteAction::NewShortcut);
    }

    #[test]
    fn selection_moves_without_wrapping_or_overflowing() {
        assert_eq!(move_selection(0, -1, 3), 0);
        assert_eq!(move_selection(0, 1, 3), 1);
        assert_eq!(move_selection(2, 1, 3), 2);
        assert_eq!(move_selection(1, 0, 3), 1);
        assert_eq!(move_selection(5, 1, 3), 2);
        assert_eq!(move_selection(1, -5, 3), 0);
        assert_eq!(move_selection(4, 1, 0), 0);
    }

    #[test]
    fn selected_command_is_bounded_by_filtered_results() {
        assert_eq!(
            selected_command("", 0).map(|command| command.action),
            Some(PaletteAction::OpenApi)
        );
        assert_eq!(
            selected_command("new", 1).map(|command| command.action),
            Some(PaletteAction::NewShortcut)
        );
        assert!(selected_command("new", 99).is_none());
        assert!(selected_command("nope-not-a-command", 0).is_none());
    }

    #[test]
    fn searches_actions_through_keywords_and_hints() {
        let results = filter_commands("hotkey");
        assert!(
            results
                .iter()
                .any(|command| command.action == PaletteAction::OpenShortcuts)
        );
        let results = filter_commands("privacy");
        assert_eq!(results[0].action, PaletteAction::ToggleClipboardPause);
        assert!(filter_commands("definitely-not-a-command").is_empty());
    }

    #[test]
    fn shortcuts_are_exposed_for_quick_actions() {
        let command = filter_commands("run selected")
            .into_iter()
            .find(|command| command.action == PaletteAction::RunRequest)
            .expect("run command");
        assert_eq!(command.shortcut, "Ctrl+Enter");
        assert!(
            COMMANDS
                .iter()
                .any(|command| command.action == PaletteAction::CopyResponse
                    && command.shortcut == "Ctrl+Shift+C")
        );
    }
}
