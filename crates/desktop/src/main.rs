mod clipboard_monitor;
mod clipboard_writer;
mod curl_import;
mod desktop_integration;
mod hotkeys;
mod i18n;
mod ipc;
mod keyring;
mod outputs;
mod palette;
mod platform;
mod preview;
mod recorder;
mod screenshot_editor;
mod screenshot_portal;
mod secret_vault;
mod startup;
mod theme;
#[cfg_attr(not(target_os = "linux"), path = "tray_unsupported.rs")]
mod tray;
mod tunnel;
mod webhook;

use std::{
    cell::RefCell,
    collections::HashMap,
    error::Error,
    fs,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::Engine as _;
use directories::ProjectDirs;
use iced::futures::sink::SinkExt;
use iced::widget::{
    button as iced_button, checkbox, column, container, mouse_area, row, rule, scrollable, sensor,
    text, text_editor, text_input,
};
use iced::{Alignment, Background, Border, Color, Element, Length, Task, Theme};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use thandy_action_core::{ActionDefinition, ProviderConfig};
use thandy_action_engine::{ActionEngine, ExecutionResult, plan_outputs};
use thandy_api_workbench::{
    ApiBody, ApiCollection, ApiEnvironment, ApiFolder, ApiKeyLocation, ApiRequest, ApiWorkspace,
    AuthConfig, CollectionEntry, ExportContent, ExportPackage, ImportedCollection,
    ImportedEnvironment, KeyValue, MultipartField, PostmanImport, PreparedRequest, Variable,
    VariableKind, decrypt_export, effective_variables, encrypt_export,
    export_collection as export_postman_collection,
    export_environment as export_postman_environment, export_folder as export_postman_folder,
    export_request as export_postman_request, export_workspace as export_postman_workspace,
    flatten as flatten_json, import_postman_json, pointer_for,
};
use thandy_storage::{ExecutionRecord, McpAuditRecord, McpSessionRecord, Storage};
use tokio::runtime::{Builder, Runtime};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use webhook::{WebhookEndpoint, WebhookRequest, WebhookService};

const WORKSPACE_SETTING: &str = "api.workspace";
const WORKSPACES_SETTING: &str = "api.workspaces";
const ACTIVE_WORKSPACE_SETTING: &str = "api.active_workspace";
const AUTOSTART_PROMPTED_SETTING: &str = "desktop.autostart_prompted";
const CLIPBOARD_HISTORY_SETTING: &str = "clipboard.history";
const THEME_SETTING: &str = "ui.theme";
const LOCALE_SETTING: &str = "ui.locale";
const CLIPBOARD_LIMIT_SETTING: &str = "clipboard.limit";
const CLIPBOARD_PAUSED_SETTING: &str = "clipboard.paused";
const CLIPBOARD_SKIP_SENSITIVE_SETTING: &str = "clipboard.skip_sensitive";
const WEBHOOKS_SETTING: &str = "webhooks.endpoints";
const WEBHOOK_REQUESTS_SETTING: &str = "webhooks.requests";
const WEBHOOK_RETENTION_SETTING: &str = "webhooks.retention";
const DEFAULT_CLIPBOARD_HISTORY_LIMIT: usize = 100;
const CLIPBOARD_HISTORY_MIN: usize = 10;
const CLIPBOARD_HISTORY_MAX: usize = 1_000;
const CLIPBOARD_ROW_HEIGHT: f32 = 58.0;
const CLIPBOARD_ROW_SPACING: f32 = 3.0;
/// Keys Thandy already uses for its own global actions.
const RESERVED_SHORTCUTS: [&str; 3] = ["Ctrl+Alt+H", "Ctrl+Alt+K", "Ctrl+Alt+F"];
const EXECUTION_HISTORY_LIMIT: usize = 500;
const MAX_JSON_TREE_ROWS: usize = 600;
const WEBHOOK_REQUEST_LIMIT: usize = 20;
const HTTP_METHODS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];

fn main() -> Result<(), Box<dyn Error>> {
    let project_dirs = ProjectDirs::from("com", "Thandy", "Thandy")
        .ok_or("could not determine the operating-system data directory")?;
    let data_dir = project_dirs.data_dir().to_path_buf();
    let socket_path = ipc::socket_path(&data_dir);

    // Argument parsing and the single-instance hand-off deliberately happen
    // before SQLite, the workspace document or the secret vault are opened.
    // A hotkey invocation can therefore exit in a few milliseconds when Thandy
    // is already running in the background.
    let mut launch_in_background = false;
    let mut initial_command = None;
    let activation_token = std::env::var("XDG_ACTIVATION_TOKEN").ok();
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        let command = match argument.as_str() {
            "--background" => {
                launch_in_background = true;
                None
            }
            "--run-action" => arguments
                .next()
                .and_then(|id| Uuid::parse_str(&id).ok())
                .map(ipc::Command::RunAction),
            "--toggle-clipboard-history" => Some(ipc::Command::ToggleClipboardHistory),
            "--favorite-clipboard-history" => Some(ipc::Command::FavoriteClipboardHistory),
            "--toggle-main-window" => Some(ipc::Command::ToggleMainWindow),
            "--show-main-window" => Some(ipc::Command::ShowMainWindow),
            _ => None,
        };
        if command.is_some() {
            initial_command = command;
            break;
        }
    }
    let command_for_existing_instance = initial_command
        .clone()
        .or_else(|| (!launch_in_background).then_some(ipc::Command::ShowMainWindow));
    if let Some(command) = command_for_existing_instance
        && ipc::forward_existing(&socket_path, command, activation_token.as_deref()).is_ok()
    {
        return Ok(());
    }

    fs::create_dir_all(&data_dir)?;
    let storage = Rc::new(RefCell::new(Storage::open(
        data_dir.join("thandy.sqlite3"),
    )?));
    let (workspaces, active_workspace_id) = {
        let database = storage.borrow();
        let mut workspaces = match database.get_setting::<Vec<ApiWorkspace>>(WORKSPACES_SETTING)? {
            Some(workspaces) => workspaces,
            None => database
                .get_setting::<ApiWorkspace>(WORKSPACE_SETTING)?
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
        let preferred = database.get_setting::<Uuid>(ACTIVE_WORKSPACE_SETTING)?;
        let active_id = preferred
            .filter(|id| workspaces.iter().any(|workspace| workspace.id == *id))
            .unwrap_or(workspaces[0].id);
        (workspaces, active_id)
    };
    let app_storage = Rc::clone(&storage);
    let actions = storage.borrow().list_actions()?;

    match ipc::start_server(&socket_path) {
        Ok(()) => {}
        Err(error) if error == "Another Thandy instance is already running." => return Ok(()),
        Err(error) => return Err(std::io::Error::other(error).into()),
    }

    // Icon/desktop-entry installation and GNOME shortcut repair spawn several
    // subprocesses and resize nine PNGs. None of that is needed before the
    // first frame, so it runs in the background after the socket is live.
    let integration_actions = actions.clone();
    if let Err(error) = std::thread::Builder::new()
        .name("thandy-desktop-integration".to_owned())
        .spawn(move || {
            if let Err(error) = desktop_integration::install() {
                eprintln!("Could not install desktop integration: {error}");
            }
            for action in &integration_actions {
                if action.trigger.kind != "global_shortcut" {
                    continue;
                }
                let Some(hotkey) = action
                    .trigger
                    .config
                    .get("hotkey")
                    .and_then(serde_json::Value::as_str)
                else {
                    continue;
                };
                if let Err(error) = desktop_integration::install_action_launcher(action.id)
                    .and_then(|_| {
                        hotkeys::configure_action_shortcut(action.id, &action.name, hotkey)
                    })
                {
                    eprintln!("Could not restore shortcut '{}': {error}", action.name);
                }
            }
        })
    {
        eprintln!("Could not start desktop integration worker: {error}");
    }

    // The StatusNotifierItem tray is optional: headless sessions and desktops
    // without an AppIndicator host keep working, and the worker retries if a
    // watcher appears later.
    if let Err(error) = start_tray() {
        eprintln!("System tray unavailable: {error}");
    }

    if let Some(command) = &initial_command {
        launch_in_background = matches!(
            command,
            ipc::Command::ToggleClipboardHistory | ipc::Command::FavoriteClipboardHistory
        );
    }
    iced::daemon(
        move || {
            let app = App::new(
                Rc::clone(&app_storage),
                workspaces.clone(),
                active_workspace_id,
                actions.clone(),
                initial_command.clone(),
                launch_in_background,
                activation_token.clone(),
            );
            (app, Task::none())
        },
        App::update,
        App::view,
    )
    .title(App::window_title)
    .theme(|app: &App, _window| app_theme(app.theme_mode))
    .subscription(App::subscription)
    .run()?;
    Ok(())
}

struct TrayBridge {
    receiver: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<tray::TrayAction>>>,
}

static TRAY_BRIDGE: OnceLock<TrayBridge> = OnceLock::new();
static TRAY_HANDLE: OnceLock<Mutex<Option<tray::TrayHandle>>> = OnceLock::new();

fn start_tray() -> Result<(), String> {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    TRAY_BRIDGE
        .set(TrayBridge {
            receiver: Mutex::new(Some(receiver)),
        })
        .map_err(|_| "The tray bridge has already been started.".to_owned())?;
    let handle = tray::spawn(move |action| {
        let _ = sender.send(action);
    })?;
    let _ = TRAY_HANDLE.set(Mutex::new(Some(handle)));
    Ok(())
}

fn tray_stream() -> impl iced::futures::Stream<Item = tray::TrayAction> {
    iced::stream::channel(8, async |mut output| {
        let Some(bridge) = TRAY_BRIDGE.get() else {
            return;
        };
        let mut receiver = {
            let Ok(mut receiver) = bridge.receiver.lock() else {
                return;
            };
            let Some(receiver) = receiver.take() else {
                return;
            };
            receiver
        };
        while let Some(action) = receiver.recv().await {
            if output.send(action).await.is_err() {
                break;
            }
        }
    })
}

fn tray_action_command(action: tray::TrayAction) -> Option<ipc::Command> {
    match action {
        tray::TrayAction::ShowMain => Some(ipc::Command::ShowMainWindow),
        tray::TrayAction::ToggleMain => Some(ipc::Command::ToggleMainWindow),
        tray::TrayAction::ToggleClipboard => Some(ipc::Command::ToggleClipboardHistory),
        tray::TrayAction::FavoriteClipboard => Some(ipc::Command::FavoriteClipboardHistory),
        tray::TrayAction::Quit => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Selection {
    Workspace,
    Collection(Uuid),
    Folder(Uuid),
    Request(Uuid),
    Shortcut(Uuid),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DropPosition {
    Before,
    Inside,
    After,
}

fn drop_position_for(target: Selection, local_y: f32) -> DropPosition {
    match target {
        Selection::Collection(_) => DropPosition::Inside,
        Selection::Folder(_) => {
            if local_y < 8.0 {
                DropPosition::Before
            } else if local_y > TREE_ROW_HEIGHT - 8.0 {
                DropPosition::After
            } else {
                DropPosition::Inside
            }
        }
        Selection::Request(_) => {
            if local_y < TREE_ROW_HEIGHT / 2.0 {
                DropPosition::Before
            } else {
                DropPosition::After
            }
        }
        Selection::Workspace | Selection::Shortcut(_) => DropPosition::Inside,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditorTab {
    Params,
    Headers,
    Auth,
    Body,
    Variables,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShortcutInputKind {
    Screenshot,
    AudioRecording,
    TextFile,
    Clipboard,
    SelectedText,
    SelectedFile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScreenshotBackground {
    Aurora,
    Midnight,
    Light,
    Transparent,
}

impl ScreenshotBackground {
    const ALL: &'static [Self] = &[Self::Aurora, Self::Midnight, Self::Light, Self::Transparent];

    fn label(self) -> &'static str {
        match self {
            Self::Aurora => "Aurora",
            Self::Midnight => "Midnight",
            Self::Light => "Light",
            Self::Transparent => "Transparent",
        }
    }
}

impl std::fmt::Display for ScreenshotBackground {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.label())
    }
}

/// Window chrome the capture can be wrapped in, like a mockup shot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ScreenshotFrame {
    #[default]
    None,
    MacOs,
    Windows,
    Linux,
}

impl ScreenshotFrame {
    const ALL: &'static [Self] = &[Self::None, Self::MacOs, Self::Windows, Self::Linux];

    fn label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::MacOs => "macOS",
            Self::Windows => "Windows",
            Self::Linux => "Linux",
        }
    }

    fn is_framed(self) -> bool {
        !matches!(self, Self::None)
    }
}

impl std::fmt::Display for ScreenshotFrame {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.label())
    }
}

/// Geometry shared by the renderer and the annotation offset logic.
const SHOT_PADDING: u32 = 48;
const FRAME_MARGIN: u32 = 34;
const FRAME_HEADER: u32 = 40;
const FRAME_RADIUS: u32 = 12;

/// Top-left corner of the screenshot content inside the composed bitmap.
fn screenshot_content_origin(frame: ScreenshotFrame) -> (f32, f32) {
    match frame {
        ScreenshotFrame::None => (SHOT_PADDING as f32, SHOT_PADDING as f32),
        _ => (FRAME_MARGIN as f32, (FRAME_MARGIN + FRAME_HEADER) as f32),
    }
}

/// Annotation tools available on the screenshot canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ScreenshotTool {
    #[default]
    Pen,
    Highlighter,
    Line,
    Arrow,
    Rectangle,
    Ellipse,
}

impl ScreenshotTool {
    const ALL: &'static [Self] = &[
        Self::Pen,
        Self::Highlighter,
        Self::Line,
        Self::Arrow,
        Self::Rectangle,
        Self::Ellipse,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Pen => "Pen",
            Self::Highlighter => "Marker",
            Self::Line => "Line",
            Self::Arrow => "Arrow",
            Self::Rectangle => "Square",
            Self::Ellipse => "Circle",
        }
    }

    fn shortcut(self) -> &'static str {
        match self {
            Self::Pen => "1",
            Self::Highlighter => "2",
            Self::Line => "3",
            Self::Arrow => "4",
            Self::Rectangle => "5",
            Self::Ellipse => "6",
        }
    }
}

/// Swatches offered by the annotator. The first one matches the app accent.
const SCREENSHOT_COLORS: [[u8; 4]; 8] = [
    screenshot_editor::ANNOTATION_COLOR,
    [255, 92, 122, 255],
    [62, 224, 176, 255],
    [255, 200, 87, 255],
    [96, 165, 250, 255],
    [255, 138, 76, 255],
    [255, 255, 255, 255],
    [10, 12, 20, 255],
];

/// Stroke widths offered by the annotator toolbar.
const SCREENSHOT_THICKNESSES: [(u32, &str); 4] =
    [(2, "Thin"), (4, "Medium"), (8, "Thick"), (14, "Bold")];

/// Blur presets for the whole capture.
const SCREENSHOT_BLUR_STRENGTHS: [(u32, &str); 3] = [(3, "Soft"), (6, "Medium"), (12, "Strong")];

const TREE_ROW_HEIGHT: f32 = 30.0;

impl ShortcutInputKind {
    const ALL: &'static [Self] = &[
        Self::Screenshot,
        Self::AudioRecording,
        Self::TextFile,
        Self::Clipboard,
        Self::SelectedText,
        Self::SelectedFile,
    ];

    fn provider_kind(self) -> &'static str {
        match self {
            Self::Screenshot => "screenshot",
            Self::AudioRecording => "audio_recording",
            Self::TextFile => "text_file",
            Self::Clipboard => "clipboard",
            Self::SelectedText => "selected_text",
            Self::SelectedFile => "selected_file",
        }
    }

    fn from_provider_kind(kind: &str) -> Self {
        match kind {
            "screenshot" => Self::Screenshot,
            "audio_recording" | "audio" => Self::AudioRecording,
            "clipboard" => Self::Clipboard,
            "selected_text" => Self::SelectedText,
            "selected_file" => Self::SelectedFile,
            _ => Self::TextFile,
        }
    }

    /// One-line explanation shown under the input picker so the choice is
    /// understandable without reading documentation.
    fn explanation(self) -> &'static str {
        match self {
            Self::Screenshot => {
                "opens the screenshot editor so you can crop or annotate before sending."
            }
            Self::AudioRecording => {
                "records your voice (or lets you attach an audio file) and sends it as an attachment."
            }
            Self::TextFile => "opens a window to type text or attach files.",
            Self::Clipboard => {
                "sends the copied text straight to the request without opening a window. This is not the clipboard history (Ctrl+Alt+H)."
            }
            Self::SelectedText => {
                "sends the text currently highlighted in another app (the primary selection)."
            }
            Self::SelectedFile => "sends the file copied in your file manager.",
        }
    }
}

impl std::fmt::Display for ShortcutInputKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Screenshot => "Screenshot",
            Self::AudioRecording => "Audio recording",
            Self::TextFile => "Text / file",
            Self::Clipboard => "Clipboard text",
            Self::SelectedText => "Selected text (primary selection)",
            Self::SelectedFile => "Selected file (file manager clipboard)",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum EditableRows {
    Query,
    Headers,
    Form,
    Variables,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum InputTarget {
    ShortcutHotkey,
    ExportPassword,
    ImportPassword,
    WebhookRetention,
    PaletteQuery,
    ShortcutRequestFilter,
    ShortcutName,
    WebhookName,
    WebhookDuration,
    WebhookStatus,
    WebhookContentType,
    ClipboardSearch,
    ClipboardLimit,
    SecretName,
    SecretValue,
    Timeout,
    ResponseLimit,
    JsonPointer,
    ShortcutJsonPointer,
    ShortcutOutputSave,
    TreeFilter,
    Method,
    Url,
    RequestName,
    RequestDescription,
    AuthName,
    AuthValue,
    WorkspaceName,
    RowName(EditableRows, usize),
    RowValue(EditableRows, usize),
    VariableOption(usize, usize),
    MultipartName(usize),
    MultipartValue(usize),
    BodyContentType,
    BinaryPath,
    BinaryContentType,
    RenameBuffer,
}

#[derive(Debug, Clone, Copy)]
enum MultipartFileTarget {
    Append,
    Replace(usize),
}

impl InputTarget {
    fn widget_id(self) -> iced::widget::Id {
        iced::widget::Id::from(format!("thandy.input.{self:?}"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum EditableTarget {
    Input(InputTarget),
    RequestBody,
    WebhookResponseBody,
}

impl EditableTarget {
    fn widget_id(self) -> iced::widget::Id {
        match self {
            Self::Input(target) => target.widget_id(),
            Self::RequestBody => iced::widget::Id::new("thandy.editor.request-body"),
            Self::WebhookResponseBody => {
                iced::widget::Id::new("thandy.editor.webhook-response-body")
            }
        }
    }
}

#[derive(Default)]
struct EditHistory {
    undo: Vec<String>,
    redo: Vec<String>,
}

impl EditHistory {
    fn record(&mut self, before: String, after: &str) {
        if before == after {
            return;
        }
        self.undo.push(before);
        if self.undo.len() > 100 {
            self.undo.remove(0);
        }
        self.redo.clear();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResponseTab {
    Body,
    Tree,
    Headers,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowKind {
    Main,
    ClipboardHistory,
    ShortcutInput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppSection {
    Api,
    Shortcuts,
    Webhooks,
    History,
    Mcp,
    Settings,
}

#[derive(Debug, Clone, Copy)]
enum CreateKind {
    Workspace,
    Environment,
    Collection,
    Folder,
    Request,
    Webhook,
}

impl CreateKind {
    fn label(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::Environment => "environment",
            Self::Collection => "collection",
            Self::Folder => "folder",
            Self::Request => "request",
            Self::Webhook => "webhook",
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Dialog {
    Create(CreateKind),
    DeleteItem(Selection),
    DeleteWebhook(Uuid),
    ClearExecutions,
    ClearCopies(WindowKind),
}

impl Dialog {
    fn window(self) -> WindowKind {
        match self {
            Self::ClearCopies(window) => window,
            _ => WindowKind::Main,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct NamedChoice {
    id: Option<Uuid>,
    name: String,
}

impl std::fmt::Display for NamedChoice {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContextAction {
    Export,
    ExportPostman,
    NewFolder,
    NewRequest,
    CreateShortcut,
    Duplicate,
    Rename,
    Delete,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ClipboardItem {
    #[serde(default)]
    text: String,
    copied_at: u64,
    favorite: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    image_png_base64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    image_width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    image_height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    image_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    html: Option<String>,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

impl ClipboardItem {
    fn text_item(text: String, copied_at: u64, favorite: bool) -> Self {
        Self {
            text,
            copied_at,
            favorite,
            image_png_base64: None,
            image_width: None,
            image_height: None,
            image_sha256: None,
            files: Vec::new(),
            html: None,
        }
    }

    fn image_item(png: &[u8], width: u32, height: u32, copied_at: u64, favorite: bool) -> Self {
        Self {
            text: String::new(),
            copied_at,
            favorite,
            image_png_base64: Some(base64::engine::general_purpose::STANDARD.encode(png)),
            image_width: Some(width),
            image_height: Some(height),
            image_sha256: Some(sha256_hex(png)),
            files: Vec::new(),
            html: None,
        }
    }

    fn files_item(files: Vec<String>, copied_at: u64, favorite: bool) -> Self {
        Self {
            text: String::new(),
            copied_at,
            favorite,
            image_png_base64: None,
            image_width: None,
            image_height: None,
            image_sha256: None,
            files,
            html: None,
        }
    }

    fn rich_item(html: String, text: String, copied_at: u64, favorite: bool) -> Self {
        Self {
            text,
            copied_at,
            favorite,
            image_png_base64: None,
            image_width: None,
            image_height: None,
            image_sha256: None,
            files: Vec::new(),
            html: Some(html),
        }
    }

    fn is_image(&self) -> bool {
        self.image_png_base64.is_some()
    }

    fn is_files(&self) -> bool {
        !self.files.is_empty()
    }

    fn is_rich(&self) -> bool {
        self.html.is_some()
    }

    fn identity(&self) -> String {
        if !self.files.is_empty() {
            format!("files:{}", sha256_hex(self.files.join("\0").as_bytes()))
        } else if let Some(html) = &self.html {
            format!("rich:{}", sha256_hex(html.as_bytes()))
        } else if let Some(hash) = &self.image_sha256 {
            format!("image:{hash}")
        } else if let Some(encoded) = &self.image_png_base64 {
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .unwrap_or_default();
            format!("image:{}", sha256_hex(&decoded))
        } else {
            self.text.clone()
        }
    }

    fn image_bytes(&self) -> Option<Vec<u8>> {
        let encoded = self.image_png_base64.as_ref()?;
        base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .ok()
    }

    fn image_label(&self) -> String {
        match (self.image_width, self.image_height) {
            (Some(width), Some(height)) => format!("Image {width}×{height} · PNG"),
            _ => "Image · PNG".to_owned(),
        }
    }

    fn display_name(&self) -> String {
        if self.is_image() {
            return self.image_label();
        }
        if self.is_files() {
            let names = self
                .files
                .iter()
                .take(3)
                .map(|path| {
                    std::path::Path::new(path)
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.clone())
                })
                .collect::<Vec<_>>()
                .join(", ");
            let suffix = if self.files.len() > 3 { ", …" } else { "" };
            return format!(
                "{} {} · {names}{suffix}",
                self.files.len(),
                if self.files.len() == 1 {
                    "file"
                } else {
                    "files"
                }
            );
        }
        if self.is_rich() {
            let preview = self.text.chars().take(32).collect::<String>();
            return if preview.is_empty() {
                "Rich text · HTML".to_owned()
            } else {
                format!("Rich text · HTML · {preview}")
            };
        }
        if self.text.chars().count() > 40 {
            format!("{}…", self.text.chars().take(40).collect::<String>())
        } else {
            self.text.clone()
        }
    }

    fn matches_search(&self, search: &str) -> bool {
        if search.is_empty() {
            return true;
        }
        if self.is_image() {
            let label = format!("image screenshot png {}", self.image_label()).to_lowercase();
            return label.contains(search);
        }
        if self.is_files() {
            let label = format!("file files {}", self.files.join(" ")).to_lowercase();
            return label.contains(search);
        }
        if let Some(html) = &self.html {
            return self.text.to_lowercase().contains(search)
                || html.to_lowercase().contains(search)
                || "rich text html".contains(search);
        }
        self.text.to_lowercase().contains(search)
    }
}

fn set_system_clipboard_image(image: &image::RgbaImage) -> Result<(), String> {
    clipboard_writer::set_image(image)
}

struct ActiveExecution {
    action_id: Option<Uuid>,
    action_name: String,
    request_summary: String,
    started_at: i64,
    started: Instant,
}

#[derive(Default)]
enum AudioFeedback {
    #[default]
    Idle,
    Finalizing,
    Sending,
    Error(String),
    Response {
        status: u16,
        body: String,
        copied: bool,
    },
}

impl AudioFeedback {
    fn busy(&self) -> bool {
        matches!(self, Self::Finalizing | Self::Sending)
    }

    fn sent(&self) -> bool {
        matches!(
            self,
            Self::Response {
                status: 200..=299,
                ..
            }
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoldPhase {
    Recording,
    Finalizing,
    Sending,
}

struct HoldRecording {
    id: u64,
    action_id: Uuid,
    phase: HoldPhase,
    recorder: Option<recorder::Recorder>,
    last_trigger: Instant,
    saw_repeat: bool,
    repeat: hotkeys::KeyboardRepeat,
}

impl HoldRecording {
    fn toggle_mode(&self) -> bool {
        !self.repeat.enabled
    }

    fn should_stop(&self, now: Instant) -> bool {
        self.phase == HoldPhase::Recording
            && !self.toggle_mode()
            && self.recorder.is_some()
            && hold_release_due(self.last_trigger, now, self.saw_repeat, self.repeat)
    }
}

fn hold_quiet_timeout(repeat: hotkeys::KeyboardRepeat, saw_repeat: bool) -> Duration {
    let first_repeat_gap = if saw_repeat {
        Duration::ZERO
    } else {
        repeat.delay
    };
    first_repeat_gap + repeat.interval * 4 + Duration::from_millis(120)
}

fn hold_release_due(
    last_trigger: Instant,
    now: Instant,
    saw_repeat: bool,
    repeat: hotkeys::KeyboardRepeat,
) -> bool {
    now.saturating_duration_since(last_trigger) >= hold_quiet_timeout(repeat, saw_repeat)
}

struct App {
    storage: Rc<RefCell<Storage>>,
    actions: Vec<ActionDefinition>,
    workspaces: Vec<ApiWorkspace>,
    workspace: ApiWorkspace,
    selection: Selection,
    tab: EditorTab,
    request_options_open: bool,
    response_tab: ResponseTab,
    response_hex_mode: bool,
    tree_filter: String,
    dialog: Option<Dialog>,
    dialog_name: String,
    body_editor: text_editor::Content,
    request_name: String,
    request_description: String,
    method: String,
    url: String,
    binary_content_type: String,
    body_content_type: String,
    export_password: String,
    import_password: String,
    status: String,
    response: String,
    response_headers: String,
    response_status: String,
    runtime: Option<Arc<Runtime>>,
    engine: Option<ActionEngine>,
    active_cancellation: Option<CancellationToken>,
    export_busy: bool,
    import_busy: bool,
    postman_busy: bool,
    postman_warnings: Vec<String>,
    windows: HashMap<iced::window::Id, WindowKind>,
    main_window_id: Option<iced::window::Id>,
    clipboard_window_id: Option<iced::window::Id>,
    shortcut_input_window_id: Option<iced::window::Id>,
    shortcut_input_action_id: Option<Uuid>,
    shortcut_input_editor: text_editor::Content,
    shortcut_input_files: Vec<PathBuf>,
    shortcut_screenshot_original: Option<PathBuf>,
    shortcut_screenshot_preview: Option<PathBuf>,
    shortcut_screenshot_background: ScreenshotBackground,
    shortcut_screenshot_frame: ScreenshotFrame,
    screenshot_tool: ScreenshotTool,
    screenshot_color: [u8; 4],
    screenshot_thickness: u32,
    screenshot_blur_strength: u32,
    screenshot_preview_handle: Option<iced::widget::image::Handle>,
    screenshot_canvas_size: iced::Size,
    screenshot_pointer: Option<iced::Point>,
    screenshot_drag: Option<ScreenshotDrag>,
    temporary_upload_files: Vec<PathBuf>,
    startup_prompt_pending: bool,
    clipboard_items: Vec<ClipboardItem>,
    system_clipboard_enabled: bool,
    /// Captures writes that would have gone to the system clipboard while
    /// `system_clipboard_enabled` is disabled (tests and headless runs).
    clipboard_test_writes: Vec<String>,
    screenshot_clipboard_key: Option<String>,
    screenshot_clipboard_status: String,
    clipboard_search: String,
    clipboard_feedback: String,
    clipboard_scroll_id: iced::widget::Id,
    clipboard_scroll_start: usize,
    clipboard_visible_rows: usize,
    selected_clipboard_text: Option<String>,
    last_used_clipboard_text: Option<String>,
    clipboard_window_focused: bool,
    initial_command: Option<ipc::Command>,
    launch_in_background: bool,
    theme_mode: theme::ThemeMode,
    locale: i18n::Locale,
    pending_activation_token: Option<String>,
    boot_processed: bool,
    section: AppSection,
    context_menu_target: Option<Selection>,
    window_width: f32,
    startup_enabled: bool,
    shortcut_form_open: bool,
    shortcut_name: String,
    shortcut_input_kind: ShortcutInputKind,
    shortcut_file_path: String,
    shortcut_upload_files: Vec<PathBuf>,
    shortcut_upload_text: Option<String>,
    shortcut_hotkey: String,
    shortcut_hotkey_feedback: String,
    shortcut_capture_active: bool,
    shortcut_capture_alt: [bool; 2],
    shortcut_show_advanced: bool,
    shortcut_hold_to_record: bool,
    shortcut_json_pointer: String,
    shortcut_request_id: Option<Uuid>,
    shortcut_editing_id: Option<Uuid>,
    shortcut_picker_open: bool,
    shortcut_request_filter: String,
    renaming: Option<Selection>,
    rename_buffer: String,
    dragging_entry: Option<Uuid>,
    drag_hover_target: Option<(Selection, f32)>,
    drag_generation: u64,
    webhooks: Vec<WebhookEndpoint>,
    selected_webhook_id: Option<Uuid>,
    webhook_name: String,
    webhook_duration: String,
    webhook_status: String,
    webhook_content_type: String,
    webhook_body_editor: text_editor::Content,
    webhook_requests: Vec<WebhookRequest>,
    selected_webhook_request: Option<Uuid>,
    webhook_retention: usize,
    webhook_retention_input: String,
    webhook_service: Option<WebhookService>,
    mcp_sessions: Vec<McpSessionRecord>,
    mcp_audit: Vec<McpAuditRecord>,
    mcp_feedback: String,
    data_dir: PathBuf,
    execution_records: Vec<ExecutionRecord>,
    active_execution: Option<ActiveExecution>,
    launch_action: Option<(Uuid, String)>,
    pending_chain: Option<(Uuid, String)>,
    response_content_type: String,
    response_bytes: Vec<u8>,
    response_json: Option<serde_json::Value>,
    response_raw_json: Option<serde_json::Value>,
    clipboard_limit: usize,
    clipboard_limit_input: String,
    clipboard_paused: bool,
    clipboard_skip_sensitive: bool,
    recorder: Option<recorder::Recorder>,
    recording_elapsed: String,
    recorded_audio_files: Vec<PathBuf>,
    audio_feedback: AudioFeedback,
    hold_recording: Option<HoldRecording>,
    next_hold_id: u64,
    screenshot_editor: Option<screenshot_editor::ScreenshotEditor>,
    palette_open: bool,
    palette_query: String,
    palette_selection: usize,
    secret_vault: Option<secret_vault::SecretVault>,
    auth_secret_visible: bool,
    secret_name: String,
    secret_value: String,
    secret_feedback: String,
    edit_environment_scope: bool,
    shortcut_preprocess_trim: bool,
    shortcut_preprocess_uppercase: bool,
    shortcut_preprocess_strip_html: bool,
    shortcut_preprocess_base64: bool,
    shortcut_output_copy: bool,
    shortcut_output_notify: bool,
    shortcut_output_save: String,
    timeout_input: String,
    response_limit_input: String,
    json_pointer_input: String,
    tunnel_process: Option<std::process::Child>,
    tunnel_events: Arc<std::sync::Mutex<std::collections::VecDeque<tunnel::Event>>>,
    tunnel_url: Option<String>,
    tunnel_installing: bool,
    edit_histories: HashMap<EditableTarget, EditHistory>,
}

impl App {
    fn new(
        storage: Rc<RefCell<Storage>>,
        mut workspaces: Vec<ApiWorkspace>,
        active_workspace_id: Uuid,
        actions: Vec<ActionDefinition>,
        initial_command: Option<ipc::Command>,
        launch_in_background: bool,
        pending_activation_token: Option<String>,
    ) -> Self {
        let workspace = workspaces
            .iter()
            .find(|workspace| workspace.id == active_workspace_id)
            .or_else(|| workspaces.first())
            .cloned()
            .unwrap_or_else(|| {
                let mut workspace = ApiWorkspace::new("Default workspace");
                workspace.add_collection("My APIs");
                workspace
            });
        if workspaces.is_empty() {
            workspaces.push(workspace.clone());
        }
        let startup_prompt_dismissed = storage
            .borrow()
            .get_setting::<bool>(AUTOSTART_PROMPTED_SETTING)
            .ok()
            .flatten()
            .unwrap_or(false);
        let startup_enabled = startup::is_enabled().unwrap_or(false);
        let webhooks = storage
            .borrow()
            .get_setting::<Vec<WebhookEndpoint>>(WEBHOOKS_SETTING)
            .ok()
            .flatten()
            .unwrap_or_default();
        let webhook_requests = storage
            .borrow()
            .get_setting::<Vec<WebhookRequest>>(WEBHOOK_REQUESTS_SETTING)
            .ok()
            .flatten()
            .unwrap_or_default();
        let webhook_retention = storage
            .borrow()
            .get_setting::<usize>(WEBHOOK_RETENTION_SETTING)
            .ok()
            .flatten()
            .unwrap_or(WEBHOOK_REQUEST_LIMIT)
            .clamp(1, 1_000);
        let clipboard_items = storage
            .borrow()
            .get_setting::<Vec<ClipboardItem>>(CLIPBOARD_HISTORY_SETTING)
            .ok()
            .flatten()
            .unwrap_or_default();
        let last_used_clipboard_text = clipboard_items
            .iter()
            .max_by_key(|item| item.copied_at)
            .map(ClipboardItem::identity);
        let clipboard_limit = storage
            .borrow()
            .get_setting::<usize>(CLIPBOARD_LIMIT_SETTING)
            .ok()
            .flatten()
            .unwrap_or(DEFAULT_CLIPBOARD_HISTORY_LIMIT)
            .clamp(CLIPBOARD_HISTORY_MIN, CLIPBOARD_HISTORY_MAX);
        let clipboard_paused = storage
            .borrow()
            .get_setting::<bool>(CLIPBOARD_PAUSED_SETTING)
            .ok()
            .flatten()
            .unwrap_or(false);
        let clipboard_skip_sensitive = storage
            .borrow()
            .get_setting::<bool>(CLIPBOARD_SKIP_SENSITIVE_SETTING)
            .ok()
            .flatten()
            .unwrap_or(true);
        let execution_records = storage
            .borrow()
            .list_executions(EXECUTION_HISTORY_LIMIT)
            .unwrap_or_default();
        let mcp_sessions = storage.borrow().list_mcp_sessions(true).unwrap_or_default();
        let mcp_audit = storage.borrow().list_mcp_audit(100).unwrap_or_default();
        let data_dir = ProjectDirs::from("com", "Thandy", "Thandy")
            .map(|directories| directories.data_dir().to_path_buf())
            .unwrap_or_else(|| std::env::temp_dir().join("thandy"));
        let (secret_vault, secret_feedback) = match secret_vault::SecretVault::open(&data_dir) {
            Ok(vault) => (Some(vault), String::new()),
            Err(error) => (None, format!("Secret vault unavailable: {error}")),
        };
        let theme_mode = storage
            .borrow()
            .get_setting::<theme::ThemeMode>(THEME_SETTING)
            .ok()
            .flatten()
            .unwrap_or_else(|| {
                theme::ThemeMode::parse(&std::env::var("THANDY_THEME").unwrap_or_default())
            });
        theme::set_active(theme_mode);
        let locale = storage
            .borrow()
            .get_setting::<i18n::Locale>(LOCALE_SETTING)
            .ok()
            .flatten()
            .unwrap_or_else(|| {
                std::env::var("THANDY_LOCALE")
                    .ok()
                    .filter(|value| !value.trim().is_empty())
                    .map_or_else(i18n::Locale::from_env, |value| i18n::Locale::parse(&value))
            });
        debug_assert!(i18n::catalogue_len() > 0);
        let selection = Selection::Workspace;
        let mut app = Self {
            storage,
            actions,
            workspaces,
            workspace,
            selection,
            tab: EditorTab::Params,
            request_options_open: false,
            response_tab: ResponseTab::Body,
            response_hex_mode: false,
            tree_filter: String::new(),
            dialog: None,
            dialog_name: String::new(),
            body_editor: text_editor::Content::new(),
            request_name: String::new(),
            request_description: String::new(),
            method: "GET".to_owned(),
            url: String::new(),
            binary_content_type: String::new(),
            body_content_type: "text/plain".to_owned(),
            export_password: String::new(),
            import_password: String::new(),
            status: "Workspace ready · saved on this device".to_owned(),
            response: String::new(),
            response_headers: String::new(),
            response_status: String::new(),
            runtime: None,
            engine: None,
            active_cancellation: None,
            export_busy: false,
            import_busy: false,
            postman_busy: false,
            postman_warnings: Vec::new(),
            windows: HashMap::new(),
            main_window_id: None,
            clipboard_window_id: None,
            shortcut_input_window_id: None,
            shortcut_input_action_id: None,
            shortcut_input_editor: text_editor::Content::new(),
            shortcut_input_files: Vec::new(),
            shortcut_screenshot_original: None,
            shortcut_screenshot_preview: None,
            shortcut_screenshot_background: ScreenshotBackground::Aurora,
            shortcut_screenshot_frame: ScreenshotFrame::None,
            screenshot_tool: ScreenshotTool::default(),
            screenshot_color: SCREENSHOT_COLORS[0],
            screenshot_thickness: 4,
            screenshot_blur_strength: 6,
            screenshot_preview_handle: None,
            screenshot_canvas_size: iced::Size::new(780.0, 300.0),
            screenshot_pointer: None,
            screenshot_drag: None,
            temporary_upload_files: Vec::new(),
            startup_prompt_pending: !startup_prompt_dismissed && !startup_enabled,
            clipboard_items,
            system_clipboard_enabled: true,
            clipboard_test_writes: Vec::new(),
            screenshot_clipboard_key: None,
            screenshot_clipboard_status: String::new(),
            clipboard_search: String::new(),
            clipboard_feedback: String::new(),
            clipboard_scroll_id: iced::widget::Id::unique(),
            clipboard_scroll_start: 0,
            clipboard_visible_rows: 7,
            selected_clipboard_text: None,
            last_used_clipboard_text,
            clipboard_window_focused: false,
            initial_command,
            launch_in_background,
            theme_mode,
            locale,
            pending_activation_token,
            boot_processed: false,
            section: AppSection::Api,
            context_menu_target: None,
            window_width: 1200.0,
            startup_enabled,
            shortcut_form_open: false,
            shortcut_name: String::new(),
            shortcut_input_kind: ShortcutInputKind::TextFile,
            shortcut_file_path: String::new(),
            shortcut_upload_files: Vec::new(),
            shortcut_upload_text: None,
            shortcut_hotkey: String::new(),
            shortcut_hotkey_feedback: String::new(),
            shortcut_capture_active: false,
            shortcut_capture_alt: [false; 2],
            shortcut_show_advanced: false,
            shortcut_hold_to_record: true,
            shortcut_json_pointer: String::new(),
            shortcut_request_id: None,
            shortcut_editing_id: None,
            shortcut_picker_open: false,
            shortcut_request_filter: String::new(),
            renaming: None,
            rename_buffer: String::new(),
            dragging_entry: None,
            drag_hover_target: None,
            drag_generation: 0,
            selected_webhook_id: webhooks.first().map(|webhook| webhook.id),
            webhooks,
            webhook_name: String::new(),
            webhook_duration: "4".to_owned(),
            webhook_status: "200".to_owned(),
            webhook_content_type: "application/json".to_owned(),
            webhook_body_editor: text_editor::Content::new(),
            webhook_requests,
            selected_webhook_request: None,
            webhook_retention,
            webhook_retention_input: webhook_retention.to_string(),
            webhook_service: None,
            mcp_sessions,
            mcp_audit,
            mcp_feedback: String::new(),
            data_dir,
            execution_records,
            active_execution: None,
            launch_action: None,
            pending_chain: None,
            response_content_type: String::new(),
            response_bytes: Vec::new(),
            response_json: None,
            response_raw_json: None,
            clipboard_limit,
            clipboard_limit_input: clipboard_limit.to_string(),
            clipboard_paused,
            clipboard_skip_sensitive,
            recorder: None,
            recording_elapsed: String::new(),
            recorded_audio_files: Vec::new(),
            audio_feedback: AudioFeedback::Idle,
            hold_recording: None,
            next_hold_id: 1,
            screenshot_editor: None,
            palette_open: false,
            palette_query: String::new(),
            palette_selection: 0,
            secret_vault,
            auth_secret_visible: false,
            secret_name: String::new(),
            secret_value: String::new(),
            secret_feedback,
            edit_environment_scope: false,
            shortcut_preprocess_trim: false,
            shortcut_preprocess_uppercase: false,
            shortcut_preprocess_strip_html: false,
            shortcut_preprocess_base64: false,
            shortcut_output_copy: true,
            shortcut_output_notify: false,
            shortcut_output_save: String::new(),
            timeout_input: String::new(),
            response_limit_input: String::new(),
            json_pointer_input: String::new(),
            tunnel_process: None,
            tunnel_events: Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
            tunnel_url: None,
            tunnel_installing: false,
            edit_histories: HashMap::new(),
        };
        app.select(Selection::Workspace);
        if app.selected_webhook_id.is_some() {
            app.load_selected_webhook();
        }
        app.resume_active_webhooks();
        app.persist_workspace("Workspace ready · saved on this device");
        app
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::BootFinished => {
                if self.boot_processed {
                    return Task::none();
                }
                self.boot_processed = true;
                match self.initial_command.clone() {
                    Some(ipc::Command::ToggleClipboardHistory) => {
                        return self.toggle_clipboard_window();
                    }
                    Some(ipc::Command::FavoriteClipboardHistory) => {
                        self.pending_activation_token = None;
                        self.favorite_last_clipboard_item();
                    }
                    Some(ipc::Command::ToggleMainWindow | ipc::Command::ShowMainWindow) => {
                        return self.open_main_window();
                    }
                    Some(ipc::Command::RunAction(id)) => {
                        return self.handle_run_action(id);
                    }
                    None if self.launch_in_background => {}
                    None => return self.open_main_window(),
                }
            }
            Message::Select(selection) => {
                self.context_menu_target = None;
                self.auth_secret_visible = false;
                self.select(selection);
                if self.section == AppSection::Shortcuts
                    && let Selection::Shortcut(id) = selection
                {
                    self.load_request_shortcut(id);
                }
            }
            Message::SectionChanged(section) => {
                self.section = section;
                self.context_menu_target = None;
                self.shortcut_picker_open = false;
                // Leaving the shortcuts section must stop listening for a key,
                // otherwise the next keystroke elsewhere would be captured.
                self.shortcut_capture_active = false;
                self.shortcut_hotkey_feedback.clear();
                if section == AppSection::Mcp {
                    self.refresh_mcp_data();
                }
            }
            Message::WindowResized(id, size) => {
                if self.main_window_id == Some(id) {
                    self.window_width = size.width;
                }
            }
            Message::WindowEvent(id, event) => {
                if self.main_window_id == Some(id)
                    && self.shortcut_capture_active
                    && matches!(event, iced::window::Event::Unfocused)
                {
                    self.shortcut_capture_active = false;
                    self.shortcut_hotkey_feedback =
                        "Recording stopped when Thandy lost focus. Type the shortcut or record again."
                            .to_owned();
                }
                if self.clipboard_window_id == Some(id) {
                    match event {
                        iced::window::Event::Focused => self.clipboard_window_focused = true,
                        iced::window::Event::Unfocused => {
                            self.clipboard_window_focused = false;
                            return Task::perform(
                                async move {
                                    tokio::time::sleep(Duration::from_millis(120)).await;
                                },
                                move |_| Message::CloseHistoryIfUnfocused(id),
                            );
                        }
                        _ => {}
                    }
                }
            }
            Message::CloseHistoryIfUnfocused(id) => {
                if self.clipboard_window_id == Some(id) && !self.clipboard_window_focused {
                    return self.close_window(id);
                }
            }
            Message::HistoryKeyPressed {
                window_id,
                key,
                physical_key,
                text,
                mut modifiers,
                captured,
            } => {
                if self
                    .dialog
                    .is_some_and(|dialog| self.windows.get(&window_id) == Some(&dialog.window()))
                {
                    if key.as_ref()
                        == iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape)
                    {
                        self.dialog = None;
                    }
                    return Task::none();
                }
                if self.screenshot_editor_window_active(window_id) {
                    return self.handle_screenshot_editor_key(
                        key,
                        physical_key,
                        modifiers,
                        captured,
                    );
                }
                if self.main_window_id == Some(window_id) {
                    if self.shortcut_capture_active {
                        if self.shortcut_capture_alt[0] {
                            modifiers |= iced::keyboard::Modifiers::ALT;
                        } else if self.shortcut_capture_alt[1]
                            && !modifiers.alt()
                            && key.as_ref()
                                != iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape)
                        {
                            self.shortcut_hotkey_feedback =
                                "Right Alt is AltGr on this layout. Use left Alt to record Ctrl+Alt."
                                    .to_owned();
                            return Task::none();
                        }
                        return match shortcut_capture_key(&key, physical_key, modifiers) {
                            Some(message) => self.update(message),
                            None => Task::none(),
                        };
                    }
                    if modifiers.command()
                        && !modifiers.alt()
                        && let Some(character) = key.to_latin(physical_key)
                        && let key @ ('z' | 'y') = character.to_ascii_lowercase()
                    {
                        let redo = key == 'y' || modifiers.shift();
                        return Task::batch(self.editable_targets().into_iter().map(|target| {
                            iced::widget::operation::is_focused(target.widget_id()).map(
                                move |focused| Message::FocusedWidgetForUndo {
                                    target,
                                    focused,
                                    redo,
                                },
                            )
                        }));
                    }
                    if self.shortcut_picker_open
                        && !self.palette_open
                        && key.as_ref()
                            == iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape)
                    {
                        return self.update(Message::ToggleShortcutRequestPicker);
                    }
                    use iced::keyboard::key::{Code, Named, Physical};
                    let command_key = modifiers.command() && !modifiers.alt();
                    let palette_key = command_key
                        && !modifiers.shift()
                        && physical_key == Physical::Code(Code::KeyK);
                    let palette_alias = command_key
                        && modifiers.shift()
                        && physical_key == Physical::Code(Code::KeyP);
                    if palette_key || palette_alias {
                        return self.update(Message::PaletteToggle);
                    }
                    if self.palette_open {
                        match key.as_ref() {
                            iced::keyboard::Key::Named(Named::Escape) => {
                                return self.update(Message::PaletteClose);
                            }
                            iced::keyboard::Key::Named(Named::ArrowDown) => {
                                return self.update(Message::PaletteDown);
                            }
                            iced::keyboard::Key::Named(Named::ArrowUp) => {
                                return self.update(Message::PaletteUp);
                            }
                            iced::keyboard::Key::Named(Named::Enter) => {
                                return self.update(Message::PaletteAccept);
                            }
                            _ => {}
                        }
                        return Task::none();
                    }
                    if command_key {
                        let section = match physical_key {
                            Physical::Code(Code::Digit1) if !modifiers.shift() => {
                                Some(AppSection::Api)
                            }
                            Physical::Code(Code::Digit2) if !modifiers.shift() => {
                                Some(AppSection::Shortcuts)
                            }
                            Physical::Code(Code::Digit3) if !modifiers.shift() => {
                                Some(AppSection::Webhooks)
                            }
                            Physical::Code(Code::Digit4) if !modifiers.shift() => {
                                Some(AppSection::History)
                            }
                            Physical::Code(Code::Digit5) if !modifiers.shift() => {
                                Some(AppSection::Mcp)
                            }
                            Physical::Code(Code::Digit6) if !modifiers.shift() => {
                                Some(AppSection::Settings)
                            }
                            Physical::Code(Code::Comma) if !modifiers.shift() => {
                                Some(AppSection::Settings)
                            }
                            _ => None,
                        };
                        if let Some(section) = section {
                            return self.update(Message::SectionChanged(section));
                        }
                        match (physical_key, modifiers.shift()) {
                            (Physical::Code(Code::KeyN), true) => {
                                return self.begin_request_shortcut_task();
                            }
                            (Physical::Code(Code::KeyN), false) => {
                                self.section = AppSection::Api;
                                return self.update(Message::OpenDialog(Dialog::Create(
                                    CreateKind::Request,
                                )));
                            }
                            (Physical::Code(Code::KeyF), false) => {
                                self.section = AppSection::Api;
                                return iced::widget::operation::focus(
                                    InputTarget::TreeFilter.widget_id(),
                                );
                            }
                            (Physical::Code(Code::KeyC), true) => {
                                return self.update(Message::CopyResponse);
                            }
                            (Physical::Code(Code::Enter), false)
                            | (Physical::Code(Code::NumpadEnter), false) => {
                                self.section = AppSection::Api;
                                return self.run_request();
                            }
                            _ => {}
                        }
                    }
                }
                if self.clipboard_window_id == Some(window_id) && self.clipboard_window_focused {
                    return self.handle_history_key(key, physical_key, text, modifiers, captured);
                }
            }
            Message::ShortcutAltChanged {
                window_id,
                side,
                pressed,
            } => {
                if self.main_window_id == Some(window_id) && self.shortcut_capture_active {
                    self.shortcut_capture_alt[side] = pressed;
                }
            }
            Message::FocusedWidgetForUndo {
                target,
                focused,
                redo,
            } => {
                if focused && let Some(value) = self.step_edit_history(target, redo) {
                    return self.apply_edit_value(target, value);
                }
            }
            Message::InputChanged(target, value) => {
                let target = EditableTarget::Input(target);
                if let Some(previous) = self.editable_value(target) {
                    self.edit_histories
                        .entry(target)
                        .or_default()
                        .record(previous, &value);
                }
                return self.apply_edit_value(target, value);
            }
            Message::PasteRequestUrl(value) => match curl_import::parse(&value) {
                Ok(Some(curl)) => self.import_curl_request(curl),
                Ok(None) => {
                    return self.update(Message::InputChanged(InputTarget::Url, value));
                }
                Err(error) => {
                    self.status = format!("Could not import cURL: {error}");
                }
            },
            Message::OpenContextMenu(selection) => {
                self.context_menu_target = Some(selection);
                self.renaming = None;
            }
            Message::ContextAction(selection, action) => {
                return self.context_action(selection, action);
            }
            Message::StartEntryDrag(id) => {
                self.dragging_entry = Some(id);
                self.drag_hover_target = None;
                self.drag_generation = self.drag_generation.wrapping_add(1);
                self.context_menu_target = None;
                self.renaming = None;
                self.status =
                    "Drag above or below an item to reorder, or onto a folder to move inside."
                        .to_owned();
            }
            Message::DragHoverOn(target, local_y) => {
                if self.dragging_entry.is_some() {
                    let position = drop_position_for(target, local_y);
                    let previous = self
                        .drag_hover_target
                        .map(|(selection, y)| (selection, drop_position_for(selection, y)));
                    self.drag_hover_target = Some((target, local_y));
                    if previous != Some((target, position)) {
                        let name = self
                            .selection_name(target)
                            .unwrap_or_else(|| "item".to_owned());
                        let where_to = match position {
                            DropPosition::Before => format!("before {name}"),
                            DropPosition::After => format!("after {name}"),
                            DropPosition::Inside => format!("inside {name}"),
                        };
                        self.status = format!("Release to move the item {where_to}.");
                    }
                }
            }
            Message::DropEntryOn(target) => self.drop_entry_on(target),
            Message::CancelEntryDrag => {
                if self.dragging_entry.take().is_some() {
                    self.drag_hover_target = None;
                    self.drag_generation = self.drag_generation.wrapping_add(1);
                    self.status = "Drag canceled.".to_owned();
                }
            }
            Message::CancelStaleDrag(generation) => {
                if self.dragging_entry.is_some() && self.drag_generation == generation {
                    self.dragging_entry = None;
                    self.drag_hover_target = None;
                    self.drag_generation = self.drag_generation.wrapping_add(1);
                    self.status = "Drag canceled.".to_owned();
                }
            }
            Message::RenameInputChanged(value) => self.rename_buffer = value,
            Message::CommitRename => self.commit_rename(),
            Message::CreateRequestShortcut => self.begin_request_shortcut(),
            Message::CreateRequestShortcutWithInput(kind) => {
                self.begin_request_shortcut_with_input(kind)
            }
            Message::CancelShortcutEdit => {
                self.shortcut_editing_id = None;
                self.shortcut_form_open = false;
                self.shortcut_name.clear();
                self.shortcut_file_path.clear();
                self.shortcut_hotkey.clear();
                self.shortcut_hotkey_feedback.clear();
                self.shortcut_capture_active = false;
                self.shortcut_show_advanced = false;
                self.shortcut_hold_to_record = true;
                self.shortcut_json_pointer.clear();
                self.shortcut_request_id = None;
                self.shortcut_picker_open = false;
            }
            Message::ShortcutNameChanged(value) => self.shortcut_name = value,
            Message::ShortcutInputKindChanged(value) => {
                self.shortcut_input_kind = value;
                if matches!(value, ShortcutInputKind::AudioRecording) {
                    self.shortcut_output_copy = true;
                }
            }
            Message::ShortcutHoldToRecordToggled(value) => self.shortcut_hold_to_record = value,
            Message::ShortcutJsonPointerChanged(value) => self.shortcut_json_pointer = value,
            Message::HoldRecordingTick => {
                let should_stop = self
                    .hold_recording
                    .as_ref()
                    .is_some_and(|hold| hold.should_stop(Instant::now()));
                if should_stop {
                    return self.stop_hold_recording();
                }
            }
            Message::HoldRecordingFinished(id, result) => {
                return self.finish_hold_recording(id, result);
            }
            Message::ScreenshotCaptured(action_id, result) => match result {
                Ok(path) => {
                    self.shortcut_screenshot_original = Some(path);
                    self.screenshot_clipboard_key = None;
                    self.shortcut_screenshot_background = ScreenshotBackground::Aurora;
                    self.shortcut_screenshot_frame = ScreenshotFrame::None;
                    self.screenshot_tool = ScreenshotTool::default();
                    self.screenshot_color = SCREENSHOT_COLORS[0];
                    self.screenshot_thickness = 4;
                    self.screenshot_blur_strength = 6;
                    self.screenshot_drag = None;
                    self.screenshot_pointer = None;
                    if let Err(error) = self.reset_screenshot_editor() {
                        self.status = format!("Could not prepare screenshot editor: {error}");
                    } else {
                        self.status = "Screenshot captured. Pick a tool and drag on the preview to draw, or send it as is.".to_owned();
                        return self.open_shortcut_input_window(action_id);
                    }
                }
                Err(error) => self.status = format!("Screenshot capture failed: {error}"),
            },
            Message::ScreenshotBackgroundChanged(background) => {
                self.shortcut_screenshot_background = background;
                if let Err(error) = self.rebuild_screenshot_base((0.0, 0.0)) {
                    self.status = format!("Could not update screenshot preview: {error}");
                } else {
                    self.status = "Background updated. Your annotations were kept.".to_owned();
                }
            }
            Message::ScreenshotFrameChanged(frame) => {
                if self.shortcut_screenshot_frame == frame {
                    return Task::none();
                }
                let (previous_x, previous_y) =
                    screenshot_content_origin(self.shortcut_screenshot_frame);
                self.shortcut_screenshot_frame = frame;
                let (next_x, next_y) = screenshot_content_origin(frame);
                if let Err(error) =
                    self.rebuild_screenshot_base((next_x - previous_x, next_y - previous_y))
                {
                    self.status = format!("Could not update screenshot preview: {error}");
                } else {
                    self.status = match frame {
                        ScreenshotFrame::None => {
                            "Window header removed. Your annotations were kept.".to_owned()
                        }
                        _ => format!(
                            "{} window header added. Your annotations were kept.",
                            frame.label()
                        ),
                    };
                }
            }
            Message::ScreenshotToolChanged(tool) => {
                self.screenshot_tool = tool;
                self.status = match tool {
                    ScreenshotTool::Pen => {
                        "Pen selected. Drag on the preview to draw freehand.".to_owned()
                    }
                    ScreenshotTool::Highlighter => {
                        "Marker selected. Drag across the preview to highlight with a translucent stroke."
                            .to_owned()
                    }
                    ScreenshotTool::Line => {
                        "Line selected. Drag from where the line starts to where it ends."
                            .to_owned()
                    }
                    ScreenshotTool::Arrow => {
                        "Arrow selected. Drag from the tail to the point the arrow should hit."
                            .to_owned()
                    }
                    ScreenshotTool::Rectangle => {
                        "Square selected. Drag from one corner to the opposite corner.".to_owned()
                    }
                    ScreenshotTool::Ellipse => {
                        "Circle selected. Drag across the area to outline an oval.".to_owned()
                    }
                };
            }
            Message::ScreenshotColorChanged(color) => self.screenshot_color = color,
            Message::ScreenshotThicknessChanged(thickness) => {
                self.screenshot_thickness = thickness;
            }
            Message::ScreenshotCanvasResized(size) => self.screenshot_canvas_size = size,
            Message::ScreenshotPointerMoved(position) => {
                self.screenshot_pointer = Some(position);
                if self.screenshot_drag.is_some() {
                    let point = self.screenshot_clamped_point(position);
                    if let Some(drag) = self.screenshot_drag.as_mut() {
                        drag.current = point;
                        if matches!(
                            self.screenshot_tool,
                            ScreenshotTool::Pen | ScreenshotTool::Highlighter
                        ) {
                            drag.points.push(point);
                        }
                    }
                    self.refresh_screenshot_handle_with_draft();
                }
            }
            Message::ScreenshotPointerPressed => {
                if let Some(position) = self.screenshot_pointer
                    && let Some(start) = self.screenshot_image_point(position)
                {
                    self.screenshot_drag = Some(ScreenshotDrag {
                        start,
                        current: start,
                        points: vec![start],
                    });
                    self.status = "Drawing… release the mouse button to commit.".to_owned();
                }
            }
            Message::ScreenshotPointerReleased => {
                let Some(drag) = self.screenshot_drag.take() else {
                    if self.dragging_entry.is_some() {
                        let generation = self.drag_generation;
                        return Task::perform(
                            async move {
                                tokio::time::sleep(Duration::from_millis(200)).await;
                            },
                            move |()| Message::CancelStaleDrag(generation),
                        );
                    }
                    return Task::none();
                };
                let shape = screenshot_drag_shape(
                    self.screenshot_tool,
                    self.screenshot_color,
                    self.screenshot_thickness,
                    &drag,
                );
                let Some(shape) = shape else {
                    self.status =
                        "Keep the button pressed while you move to draw a shape.".to_owned();
                    self.refresh_screenshot_handle_with_draft();
                    return Task::none();
                };
                if let Some(editor) = self.screenshot_editor.as_mut() {
                    editor.add_shape(shape);
                }
                match self.sync_screenshot_preview() {
                    Ok(()) => {
                        self.status =
                            "Drawing added. Drag again for another mark, or send it.".to_owned()
                    }
                    Err(error) => self.status = error,
                }
            }
            Message::ScreenshotPointerExited => self.screenshot_pointer = None,
            Message::PickShortcutFile => {
                return Task::perform(
                    async {
                        rfd::AsyncFileDialog::new()
                            .set_title("Choose a file to send with this shortcut")
                            .pick_file()
                            .await
                            .map(|file| file.path().to_path_buf())
                    },
                    Message::ShortcutFilePicked,
                );
            }
            Message::ShortcutFilePicked(path) => {
                if let Some(path) = path {
                    self.shortcut_file_path = path.to_string_lossy().into_owned();
                }
            }
            Message::ClearShortcutFile => self.shortcut_file_path.clear(),
            Message::ShortcutInputBodyAction(action) => {
                self.shortcut_input_editor.perform(action);
            }
            Message::ShortcutInputPickFiles => {
                let Some(window) = self.shortcut_input_window_id else {
                    return Task::none();
                };
                return Task::perform(
                    async {
                        rfd::AsyncFileDialog::new()
                            .set_title("Attach files to this API request")
                            .pick_files()
                            .await
                            .map(|files| {
                                files
                                    .into_iter()
                                    .map(|file| file.path().to_path_buf())
                                    .collect::<Vec<_>>()
                            })
                    },
                    move |paths| Message::ShortcutInputFilesPicked(window, paths),
                );
            }
            Message::ShortcutInputFilesPicked(window, paths) => {
                if self.shortcut_input_window_id == Some(window)
                    && !self.audio_feedback.busy()
                    && let Some(paths) = paths
                {
                    for path in paths {
                        if !self.shortcut_input_files.contains(&path) {
                            self.shortcut_input_files.push(path);
                            self.audio_feedback = AudioFeedback::Idle;
                        }
                    }
                }
            }
            Message::ShortcutInputFileRemoved(index) => {
                if !self.audio_feedback.busy() && index < self.shortcut_input_files.len() {
                    let path = self.shortcut_input_files.remove(index);
                    if let Some(recorded) = self
                        .recorded_audio_files
                        .iter()
                        .position(|file| *file == path)
                    {
                        self.recorded_audio_files.remove(recorded);
                        let _ = fs::remove_file(path);
                    }
                    self.audio_feedback = AudioFeedback::Idle;
                }
            }
            Message::ShortcutInputSubmit => return self.submit_shortcut_input(),
            Message::ShortcutInputCancel => {
                if let Some(id) = self.shortcut_input_window_id {
                    return self.close_window(id);
                }
            }
            Message::StartShortcutKeyCapture => {
                self.shortcut_capture_active = true;
                self.shortcut_capture_alt = [false; 2];
                self.shortcut_hotkey_feedback.clear();
            }
            Message::CancelShortcutKeyCapture => {
                self.shortcut_capture_active = false;
                self.shortcut_hotkey_feedback.clear();
            }
            Message::ShortcutHotkeyChanged(value) => {
                self.shortcut_hotkey = value;
                self.shortcut_capture_active = false;
                self.shortcut_hotkey_feedback.clear();
            }
            Message::ShortcutKeyRejected(reason) => {
                if self.shortcut_capture_active {
                    self.shortcut_hotkey_feedback = reason;
                }
            }
            Message::ToggleShortcutAdvanced => {
                self.shortcut_show_advanced = !self.shortcut_show_advanced;
            }
            Message::ShortcutKeyCaptured(value) if self.shortcut_capture_active => {
                self.shortcut_hotkey = value;
                self.shortcut_hotkey_feedback.clear();
                self.shortcut_capture_active = false;
            }
            Message::ShortcutKeyCaptured(_) => {}
            Message::ClearShortcutKey => {
                self.shortcut_hotkey.clear();
                self.shortcut_hotkey_feedback.clear();
                self.shortcut_capture_active = false;
            }
            Message::ShortcutRequestFilterChanged(value) => self.shortcut_request_filter = value,
            Message::ToggleShortcutRequestPicker => {
                self.shortcut_picker_open = !self.shortcut_picker_open;
                if self.shortcut_picker_open {
                    self.shortcut_capture_active = false;
                    self.shortcut_request_filter.clear();
                    return iced::widget::operation::focus(
                        InputTarget::ShortcutRequestFilter.widget_id(),
                    );
                }
            }
            Message::ShortcutRequestSelected(id) => {
                self.shortcut_request_id = Some(id);
                self.shortcut_json_pointer = self
                    .workspace
                    .find_request(id)
                    .and_then(|request| request.json_pointer.clone())
                    .unwrap_or_default();
                self.shortcut_picker_open = false;
                self.shortcut_request_filter.clear();
            }
            Message::SaveRequestShortcut => self.save_request_shortcut(),
            Message::RunRequestShortcut(id) => return self.run_request_shortcut(id),
            Message::SelectWebhook(id) => self.select_webhook(id),
            Message::WebhookNameChanged(value) => {
                self.webhook_name = value.clone();
                if let Some(webhook) = self.selected_webhook_mut() {
                    webhook.name = value;
                    self.persist_webhooks("Webhook saved.");
                }
            }
            Message::WebhookDurationChanged(value) => {
                self.webhook_duration = value.clone();
                if let Ok(duration) = value.parse::<u16>()
                    && (1..=168).contains(&duration)
                    && let Some(webhook) = self.selected_webhook_mut()
                {
                    webhook.duration_hours = duration;
                    self.persist_webhooks("Webhook duration saved.");
                }
            }
            Message::WebhookStatusChanged(value) => {
                self.webhook_status = value.clone();
                if let Ok(status) = value.parse::<u16>()
                    && (200..=599).contains(&status)
                    && !matches!(status, 204 | 304)
                    && let Some(webhook) = self.selected_webhook_mut()
                {
                    webhook.response_status = status;
                    self.persist_webhooks("Webhook response saved.");
                }
            }
            Message::WebhookContentTypeChanged(value) => {
                self.webhook_content_type = value.clone();
                if let Some(webhook) = self.selected_webhook_mut() {
                    webhook.response_content_type = value;
                    self.persist_webhooks("Webhook response saved.");
                }
            }
            Message::WebhookBodyAction(action) => {
                let previous = self.webhook_body_editor.text();
                self.webhook_body_editor.perform(action);
                let body = self.webhook_body_editor.text();
                self.record_edit(EditableTarget::WebhookResponseBody, previous, &body);
                if let Some(webhook) = self.selected_webhook_mut() {
                    webhook.response_body = body;
                    self.persist_webhooks("Webhook response saved.");
                }
            }
            Message::StartWebhook => self.start_selected_webhook(),
            Message::StopWebhook => self.stop_selected_webhook(),
            Message::InstallTunnelTool => {
                if self.tunnel_installing {
                    return Task::none();
                }
                self.tunnel_installing = true;
                self.status = "Downloading and verifying cloudflared…".to_owned();
                return Task::perform(tunnel::download_cloudflared(), Message::TunnelToolInstalled);
            }
            Message::TunnelToolInstalled(result) => {
                self.tunnel_installing = false;
                match result {
                    Ok(path) => {
                        self.status = "Free public tunnel is ready.".to_owned();
                        if self
                            .webhooks
                            .iter()
                            .any(|webhook| webhook.is_active(current_epoch_seconds()))
                        {
                            self.start_tunnel(path);
                        }
                    }
                    Err(error) => self.status = format!("Could not install tunnel helper: {error}"),
                }
            }
            Message::WebhookTick => self.refresh_webhook_state(),
            Message::WebhookRetentionChanged(value) => {
                self.webhook_retention_input = value.clone();
                if let Ok(limit) = value.parse::<usize>()
                    && (1..=1_000).contains(&limit)
                {
                    self.webhook_retention = limit;
                    if let Some(service) = &self.webhook_service {
                        service.set_request_limit(limit);
                    }
                    self.trim_webhook_requests();
                    self.persist_webhook_requests();
                    if let Err(error) = self
                        .storage
                        .borrow_mut()
                        .set_setting(WEBHOOK_RETENTION_SETTING, &limit)
                    {
                        self.status = format!("Could not save webhook history limit: {error}");
                    } else {
                        self.status = format!("Keep the latest {limit} webhook requests.");
                    }
                }
            }
            Message::CopyWebhookUrl => self.copy_selected_webhook_url(),
            Message::SelectWebhookRequest(id) => self.selected_webhook_request = Some(id),
            Message::WindowOpened(id) => {
                return iced::window::gain_focus(id);
            }
            Message::WindowClosed(id) => self.forget_window(id),
            Message::WindowCloseRequested(id) => return self.close_window(id),
            Message::CloseWindow(id) => return self.close_window(id),
            Message::DragWindow(id) => return iced::window::drag(id),
            Message::MinimizeWindow(id) => return iced::window::minimize(id, true),
            Message::ToggleMaximizeWindow(id) => {
                return iced::window::toggle_maximize(id);
            }
            Message::TrayAction(action) => {
                if action == tray::TrayAction::Quit {
                    if let Some(handle) = TRAY_HANDLE
                        .get()
                        .and_then(|handle| handle.lock().ok().and_then(|mut slot| slot.take()))
                    {
                        handle.close();
                    }
                    return iced::exit();
                }
                if let Some(command) = tray_action_command(action) {
                    return self.update(Message::LocalCommand(ipc::Invocation {
                        command,
                        activation_token: None,
                    }));
                }
            }
            Message::Hotkey(event) => match event {
                hotkeys::Event::ToggleClipboardHistory => {
                    return self.toggle_clipboard_window();
                }
                hotkeys::Event::FavoriteClipboardHistory => {
                    self.favorite_last_clipboard_item();
                    if self.clipboard_window_id.is_some() {
                        return self.scroll_to_clipboard_selection();
                    }
                }
                hotkeys::Event::ToggleMainWindow => return self.toggle_main_window(),
                hotkeys::Event::Unavailable(error) => {
                    self.status = error;
                    if self.main_window_id.is_none() {
                        return self.open_main_window();
                    }
                }
            },
            Message::LocalCommand(invocation) => {
                let activation_token = invocation.activation_token;
                match invocation.command {
                    ipc::Command::ToggleClipboardHistory => {
                        self.pending_activation_token = activation_token;
                        return self.toggle_clipboard_window();
                    }
                    ipc::Command::FavoriteClipboardHistory => {
                        self.pending_activation_token = None;
                        self.favorite_last_clipboard_item();
                        if self.clipboard_window_id.is_some() {
                            return self.scroll_to_clipboard_selection();
                        }
                    }
                    ipc::Command::ToggleMainWindow => {
                        self.pending_activation_token = activation_token;
                        return self.toggle_main_window();
                    }
                    ipc::Command::ShowMainWindow => {
                        self.pending_activation_token = activation_token;
                        return self.open_main_window();
                    }
                    ipc::Command::RunAction(id) => {
                        self.pending_activation_token = activation_token;
                        return self.handle_run_action(id);
                    }
                }
            }
            Message::ClipboardEvent(event) => match event {
                clipboard_monitor::Event::Text(value) => {
                    if self.clipboard_paused {
                        // Monitoring keeps running so resuming is instant, but
                        // paused copies are intentionally discarded.
                    } else if self.clipboard_skip_sensitive
                        && clipboard_monitor::looks_sensitive(&value)
                    {
                        self.status =
                            "A token-like clipboard value was skipped by the privacy filter."
                                .to_owned();
                    } else {
                        self.record_clipboard_text(value);
                    }
                }
                clipboard_monitor::Event::Image { png, width, height } => {
                    if !self.clipboard_paused {
                        self.record_clipboard_image(png, width, height, None);
                    }
                }
                clipboard_monitor::Event::Files(files) => {
                    if !self.clipboard_paused {
                        self.record_clipboard_files(files);
                    }
                }
                clipboard_monitor::Event::Rich { html, text } => {
                    if self.clipboard_paused {
                        // Monitoring keeps running so resuming is instant.
                    } else if self.clipboard_skip_sensitive
                        && !text.is_empty()
                        && clipboard_monitor::looks_sensitive(&text)
                    {
                        self.status =
                            "A token-like rich clipboard value was skipped by the privacy filter."
                                .to_owned();
                    } else {
                        self.record_clipboard_rich(html, text);
                    }
                }
                clipboard_monitor::Event::Unavailable(error) => {
                    self.status = format!("Clipboard history unavailable: {error}");
                }
            },
            Message::ClipboardPauseToggled(paused) => {
                self.clipboard_paused = paused;
                let _ = self
                    .storage
                    .borrow_mut()
                    .set_setting(CLIPBOARD_PAUSED_SETTING, &paused);
                self.status = if paused {
                    "Clipboard monitoring paused.".to_owned()
                } else {
                    "Clipboard monitoring resumed.".to_owned()
                };
            }
            Message::ToggleClipboardPause => {
                self.clipboard_paused = !self.clipboard_paused;
                let _ = self
                    .storage
                    .borrow_mut()
                    .set_setting(CLIPBOARD_PAUSED_SETTING, &self.clipboard_paused);
                self.status = if self.clipboard_paused {
                    "Clipboard monitoring paused.".to_owned()
                } else {
                    "Clipboard monitoring resumed.".to_owned()
                };
            }
            Message::ClipboardSkipSensitiveToggled(enabled) => {
                self.clipboard_skip_sensitive = enabled;
                let _ = self
                    .storage
                    .borrow_mut()
                    .set_setting(CLIPBOARD_SKIP_SENSITIVE_SETTING, &enabled);
                self.status = if enabled {
                    "Privacy filter enabled for token-like clipboard values.".to_owned()
                } else {
                    "Privacy filter disabled.".to_owned()
                };
            }
            Message::ClipboardLimitChanged(value) => {
                self.clipboard_limit_input = value;
                if let Ok(limit) = self.clipboard_limit_input.parse::<usize>() {
                    let limit = limit.clamp(CLIPBOARD_HISTORY_MIN, CLIPBOARD_HISTORY_MAX);
                    self.clipboard_limit = limit;
                    self.trim_clipboard_history();
                    self.persist_clipboard_history();
                    let _ = self
                        .storage
                        .borrow_mut()
                        .set_setting(CLIPBOARD_LIMIT_SETTING, &limit);
                }
            }
            Message::ClearExecutionHistory => match self.storage.borrow_mut().clear_executions() {
                Ok(removed) => {
                    self.execution_records.clear();
                    self.status = format!("Cleared {removed} execution records.");
                }
                Err(error) => self.status = format!("Could not clear history: {error}"),
            },
            Message::StartupPermission(enable) => {
                self.answer_startup_permission(enable);
            }
            Message::StartupSettingChanged(enable) => {
                self.answer_startup_permission(enable);
            }
            Message::RefreshShortcuts => {
                self.status = match hotkeys::refresh_shortcuts() {
                    Ok(()) => "Global shortcuts registered for this desktop session.".to_owned(),
                    Err(error) => format!("Could not register shortcuts: {error}"),
                };
            }
            Message::ClipboardSearchChanged(value) => {
                self.set_clipboard_search(value);
                return self.scroll_to_clipboard_selection();
            }
            Message::ClipboardItemSelected(index) => {
                return self.select_clipboard_item(index);
            }
            Message::ClipboardFavoriteToggled(index) => {
                self.toggle_clipboard_favorite(index);
                return self.scroll_to_clipboard_selection();
            }
            Message::ClipboardListResized(height) => {
                let rows = (height / Self::clipboard_row_step()).floor().max(1.0) as usize;
                self.clipboard_visible_rows = rows;
                return self.scroll_to_clipboard_selection();
            }
            Message::ClipboardScrolled(offset_y) => {
                if self.clipboard_window_id.is_some() {
                    let step = Self::clipboard_row_step();
                    let count = self.matching_clipboard_indices().len();
                    let max_start = count.saturating_sub(self.clipboard_visible_rows.max(1));
                    let start = (offset_y / step).round().max(0.0) as usize;
                    self.clipboard_scroll_start = start.min(max_start);
                }
            }
            Message::ClearClipboardHistory => {
                self.clipboard_items.retain(|item| item.favorite);
                if self
                    .last_used_clipboard_text
                    .as_ref()
                    .is_some_and(|selected| {
                        !self
                            .clipboard_items
                            .iter()
                            .any(|item| item.identity() == *selected)
                    })
                {
                    self.last_used_clipboard_text = None;
                }
                self.set_clipboard_search(String::new());
                self.persist_clipboard_history();
                return self.scroll_to_clipboard_selection();
            }
            Message::TreeFilterChanged(value) => self.tree_filter = value,
            Message::ResponseTab(tab) => self.response_tab = tab,
            Message::ToggleResponseHex => self.response_hex_mode = !self.response_hex_mode,
            Message::ThemeModeChanged(mode) => {
                self.theme_mode = mode;
                theme::set_active(mode);
                let _ = self.storage.borrow_mut().set_setting(THEME_SETTING, &mode);
            }
            Message::LocaleChanged(locale) => {
                self.locale = locale;
                let _ = self
                    .storage
                    .borrow_mut()
                    .set_setting(LOCALE_SETTING, &locale);
            }
            Message::ToggleRequestOptions => self.request_options_open = !self.request_options_open,
            Message::OpenDialog(dialog) => {
                self.context_menu_target = None;
                self.renaming = None;
                self.palette_open = false;
                self.shortcut_capture_active = false;
                self.dialog = Some(dialog);
                if matches!(dialog, Dialog::Create(_)) {
                    self.dialog_name.clear();
                }
                // A missing name field on confirmations leaves the background unfocused.
                return iced::widget::operation::focus(dialog_name_id());
            }
            Message::DialogNameChanged(name) => self.dialog_name = name,
            Message::CloseDialog => self.dialog = None,
            Message::SubmitDialog => {
                if matches!(self.dialog, Some(Dialog::Create(_)))
                    && self.dialog_name.trim().is_empty()
                {
                    return Task::none();
                }
                match self.dialog.take() {
                    Some(Dialog::Create(kind)) => {
                        let name = std::mem::take(&mut self.dialog_name);
                        self.create_named_item(kind, name.trim());
                    }
                    Some(Dialog::DeleteItem(target)) => {
                        return self.update(Message::ConfirmDelete(target));
                    }
                    Some(Dialog::DeleteWebhook(id)) if self.selected_webhook_id == Some(id) => {
                        self.delete_selected_webhook();
                    }
                    Some(Dialog::ClearExecutions) => {
                        return self.update(Message::ClearExecutionHistory);
                    }
                    Some(Dialog::ClearCopies(_)) => {
                        return self.update(Message::ClearClipboardHistory);
                    }
                    _ => {}
                }
            }
            Message::SwitchWorkspace(id) => {
                if let Some(workspace) = self
                    .workspaces
                    .iter()
                    .find(|workspace| workspace.id == id)
                    .cloned()
                {
                    self.workspace = workspace;
                    self.edit_environment_scope = self.workspace.active_environment.is_some();
                    self.select(Selection::Workspace);
                    self.persist_workspace("Workspace switched.");
                }
            }
            Message::CloseContextMenu => {
                self.context_menu_target = None;
                self.renaming = None;
            }
            Message::ConfirmDelete(target) => {
                match target {
                    Selection::Workspace => {
                        if self.workspaces.len() > 1 {
                            self.workspaces
                                .retain(|workspace| workspace.id != self.workspace.id);
                            self.workspace = self.workspaces[0].clone();
                            self.select(Selection::Workspace);
                            self.persist_workspace("Workspace deleted.");
                        } else {
                            self.status = "Keep at least one workspace.".to_owned();
                        }
                    }
                    Selection::Collection(id) | Selection::Folder(id) | Selection::Request(id) => {
                        if self.workspace.remove_entry(id) {
                            self.selection = Selection::Workspace;
                            self.select(Selection::Workspace);
                            self.persist_workspace("Item deleted.");
                        }
                    }
                    Selection::Shortcut(id) => {
                        self.shortcut_editing_id = None;
                        self.shortcut_form_open = false;
                        self.shortcut_name.clear();
                        self.shortcut_request_id = None;
                        let delete_result =
                            { self.storage.borrow_mut().delete_action(&id.to_string()) };
                        match delete_result {
                            Ok(true) => {
                                self.actions.retain(|action| action.id != id);
                                let hotkey_cleanup = hotkeys::remove_gnome_action_shortcut(id)
                                    .and_then(|_| desktop_integration::remove_action_launcher(id));
                                self.select(Selection::Workspace);
                                self.status = hotkey_cleanup.map_or_else(
                                    |error| format!("Shortcut deleted; could not clear its key binding: {error}"),
                                    |_| "Shortcut deleted.".to_owned(),
                                );
                            }
                            Ok(false) => self.status = "Shortcut was already removed.".to_owned(),
                            Err(error) => {
                                self.status = format!("Could not delete shortcut: {error}")
                            }
                        }
                    }
                }
            }
            Message::Tab(tab) => self.tab = tab,
            Message::WorkspaceNameChanged(value) => {
                self.workspace.name = value;
                self.persist_workspace("Workspace saved.");
            }
            Message::SelectedNameChanged(value) => {
                self.request_name = value.clone();
                match self.selection {
                    Selection::Collection(id) => {
                        if let Some(item) = self.workspace.find_collection_mut(id) {
                            item.name = value;
                        }
                    }
                    Selection::Folder(id) => {
                        if let Some(item) = self.workspace.find_folder_mut(id) {
                            item.name = value;
                        }
                    }
                    Selection::Request(id) => {
                        if let Some(item) = self.workspace.find_request_mut(id) {
                            item.name = value;
                        }
                    }
                    Selection::Workspace => {}
                    Selection::Shortcut(_) => {}
                }
                self.persist_workspace("Changes saved.");
            }
            Message::RequestDescriptionChanged(value) => {
                self.request_description = value.clone();
                if let Some(request) = self.selected_request_mut() {
                    request.description = value;
                }
                self.persist_workspace("Request saved.");
            }
            Message::MethodChanged(value) => {
                self.method = value.clone();
                if let Some(request) = self.selected_request_mut() {
                    request.method = value;
                }
                self.persist_workspace("Request saved.");
            }
            Message::UrlChanged(value) => {
                self.url = value.clone();
                if let Some(request) = self.selected_request_mut() {
                    request.url = value;
                }
                self.persist_workspace("Request saved.");
            }
            Message::RowNameChanged(target, index, value) => {
                self.edit_row_name(target, index, value);
                self.persist_workspace("Changes saved.");
            }
            Message::RowValueChanged(target, index, value) => {
                self.edit_row_value(target, index, value);
                self.persist_workspace("Changes saved.");
            }
            Message::RowEnabledChanged(target, index, enabled) => {
                self.edit_row_enabled(target, index, enabled);
                self.persist_workspace("Changes saved.");
            }
            Message::VariableKindChanged(index, kind) => {
                self.edit_variable_kind(index, kind);
                self.persist_workspace("Changes saved.");
            }
            Message::VariableOptionChanged(index, option, value) => {
                self.edit_variable_option(index, option, value);
                self.persist_workspace("Changes saved.");
            }
            Message::VariableOptionAdded(index) => {
                self.add_variable_option(index);
                self.persist_workspace("Changes saved.");
            }
            Message::VariableOptionRemoved(index, option) => {
                self.remove_variable_option(index, option);
                self.persist_workspace("Changes saved.");
            }
            Message::AddRow(target) => {
                self.edit_histories.clear();
                self.add_row(target);
                self.persist_workspace("Row added.");
            }
            Message::RemoveRow(target, index) => {
                self.edit_histories.clear();
                self.remove_row(target, index);
                self.persist_workspace("Row removed.");
            }
            Message::BodyAction(action) => {
                let previous = self.body_editor.text();
                self.body_editor.perform(action);
                let value = self.body_editor.text();
                self.record_edit(EditableTarget::RequestBody, previous, &value);
                if let Some(request) = self.selected_request_mut() {
                    match &mut request.body {
                        ApiBody::Json { raw } | ApiBody::Text { raw, .. } => *raw = value,
                        ApiBody::FormUrlEncoded { fields } => *fields = parse_key_values(&value),
                        ApiBody::Multipart { fields } => *fields = parse_multipart(&value),
                        ApiBody::None | ApiBody::Binary { .. } => {}
                    }
                }
                self.persist_workspace("Request saved.");
            }
            Message::FormatRequestBody(pretty) => {
                let original = self.body_editor.text();
                match serde_json::from_str::<serde_json::Value>(&original) {
                    Ok(value) => {
                        let formatted = if pretty {
                            serde_json::to_string_pretty(&value)
                        } else {
                            serde_json::to_string(&value)
                        };
                        match formatted {
                            Ok(formatted) => {
                                self.record_edit(EditableTarget::RequestBody, original, &formatted);
                                self.set_request_body_editor_text(formatted);
                                self.status = if pretty {
                                    "JSON formatted with 2-space indentation.".to_owned()
                                } else {
                                    "JSON compacted.".to_owned()
                                };
                            }
                            Err(error) => {
                                self.status = format!("Could not format JSON: {error}");
                            }
                        }
                    }
                    Err(error) => {
                        self.status = format!("Invalid JSON: {error}");
                    }
                }
            }
            Message::ValidateRequestBody => {
                self.status =
                    match serde_json::from_str::<serde_json::Value>(&self.body_editor.text()) {
                        Ok(_) => "Valid JSON body.".to_owned(),
                        Err(error) => format!("Invalid JSON: {error}"),
                    };
            }
            Message::CopyRequestBody => {
                let body = self.body_editor.text();
                self.status = match self.copy_text_to_system(&body) {
                    Ok(()) => "Request body copied.".to_owned(),
                    Err(error) => format!("Could not copy request body: {error}"),
                };
            }
            Message::BodyBinaryPathChanged(value) => {
                if let Some(request) = self.selected_request_mut()
                    && let ApiBody::Binary { path, .. } = &mut request.body
                {
                    *path = value;
                }
                self.persist_workspace("Request saved.");
            }
            Message::AuthFieldChanged(target, value) => {
                if let Some(request) = self.selected_request_mut() {
                    let field = match (&mut request.auth, target) {
                        (AuthConfig::Bearer { token }, InputTarget::AuthValue) => token,
                        (AuthConfig::Basic { username, .. }, InputTarget::AuthName)
                        | (AuthConfig::ApiKey { name: username, .. }, InputTarget::AuthName) => {
                            username
                        }
                        (AuthConfig::Basic { password, .. }, InputTarget::AuthValue)
                        | (
                            AuthConfig::ApiKey {
                                value: password, ..
                            },
                            InputTarget::AuthValue,
                        ) => password,
                        _ => return Task::none(),
                    };
                    *field = value;
                    self.persist_workspace("Authorization saved.");
                }
            }
            Message::ToggleAuthSecretVisibility => {
                self.auth_secret_visible = !self.auth_secret_visible;
            }
            Message::AuthKind(kind) => {
                self.auth_secret_visible = false;
                if let Some(request) = self.selected_request_mut() {
                    if auth_kind(&request.auth) == kind {
                        return Task::none();
                    }
                    request.auth = match kind.as_str() {
                        "Bearer" => AuthConfig::Bearer {
                            token: String::new(),
                        },
                        "Basic" => AuthConfig::Basic {
                            username: String::new(),
                            password: String::new(),
                        },
                        "API key · header" | "API key · query" => {
                            let (name, value) = match &request.auth {
                                AuthConfig::ApiKey { name, value, .. } => {
                                    (name.clone(), value.clone())
                                }
                                _ => (String::new(), String::new()),
                            };
                            AuthConfig::ApiKey {
                                name,
                                value,
                                location: if kind == "API key · header" {
                                    ApiKeyLocation::Header
                                } else {
                                    ApiKeyLocation::Query
                                },
                            }
                        }
                        _ => AuthConfig::None,
                    };
                }
                self.edit_histories
                    .remove(&EditableTarget::Input(InputTarget::AuthName));
                self.edit_histories
                    .remove(&EditableTarget::Input(InputTarget::AuthValue));
                self.persist_workspace("Authorization saved.");
            }
            Message::BodyKind(kind) => {
                if self
                    .selected_request()
                    .is_some_and(|request| body_kind(&request.body) == kind)
                {
                    return Task::none();
                }
                self.edit_histories.remove(&EditableTarget::RequestBody);
                let existing = self.body_editor.text();
                if let Some(request) = self.selected_request_mut() {
                    let previous_body = request.body.clone();
                    request.body = match kind.as_str() {
                        "JSON" => ApiBody::Json { raw: existing },
                        "Text" => ApiBody::Text {
                            raw: existing,
                            content_type: "text/plain".to_owned(),
                        },
                        "Form" | "URL encoded" => ApiBody::FormUrlEncoded {
                            fields: match previous_body {
                                ApiBody::FormUrlEncoded { fields } => fields,
                                _ => parse_key_values(&existing),
                            },
                        },
                        "Multipart" => ApiBody::Multipart {
                            fields: match previous_body {
                                ApiBody::Multipart { fields } => fields,
                                _ => parse_multipart(&existing),
                            },
                        },
                        "Binary" | "Raw file" => match previous_body {
                            binary @ ApiBody::Binary { .. } => binary,
                            _ => ApiBody::Binary {
                                path: String::new(),
                                content_type: None,
                            },
                        },
                        _ => ApiBody::None,
                    };
                }
                self.refresh_selection_editors();
                self.persist_workspace("Request saved.");
            }
            Message::AddMultipartField => {
                self.edit_histories.clear();
                if let Some(request) = self.selected_request_mut()
                    && let ApiBody::Multipart { fields } = &mut request.body
                {
                    fields.push(MultipartField {
                        name: String::new(),
                        kind: "text".to_owned(),
                        value: String::new(),
                        enabled: true,
                        filename: None,
                        content_type: None,
                    });
                }
                self.refresh_selection_editors();
                self.persist_workspace("Multipart field added.");
            }
            Message::MultipartNameChanged(index, value) => {
                if let Some(request) = self.selected_request_mut()
                    && let ApiBody::Multipart { fields } = &mut request.body
                    && let Some(field) = fields.get_mut(index)
                {
                    field.name = value;
                }
                self.refresh_selection_editors();
                self.persist_workspace("Multipart field saved.");
            }
            Message::MultipartValueChanged(index, value) => {
                if let Some(request) = self.selected_request_mut()
                    && let ApiBody::Multipart { fields } = &mut request.body
                    && let Some(field) = fields.get_mut(index)
                {
                    if field.kind == "file" {
                        field.filename = PathBuf::from(&value)
                            .file_name()
                            .and_then(|filename| filename.to_str())
                            .map(str::to_owned);
                    }
                    field.value = value;
                }
                self.refresh_selection_editors();
                self.persist_workspace("Multipart field saved.");
            }
            Message::MultipartEnabledChanged(index, enabled) => {
                if let Some(request) = self.selected_request_mut()
                    && let ApiBody::Multipart { fields } = &mut request.body
                    && let Some(field) = fields.get_mut(index)
                {
                    field.enabled = enabled;
                }
                self.persist_workspace("Multipart field saved.");
            }
            Message::RemoveMultipartField(index) => {
                self.edit_histories.clear();
                if let Some(request) = self.selected_request_mut()
                    && let ApiBody::Multipart { fields } = &mut request.body
                    && index < fields.len()
                {
                    fields.remove(index);
                }
                self.refresh_selection_editors();
                self.persist_workspace("Multipart field removed.");
            }
            Message::PickMultipartFiles(target) => {
                return Task::perform(
                    async move {
                        match target {
                            MultipartFileTarget::Append => rfd::AsyncFileDialog::new()
                                .set_title("Import files into multipart body")
                                .pick_files()
                                .await
                                .map(|files| {
                                    files
                                        .into_iter()
                                        .map(|file| file.path().to_path_buf())
                                        .collect::<Vec<_>>()
                                }),
                            MultipartFileTarget::Replace(_) => rfd::AsyncFileDialog::new()
                                .set_title("Choose multipart file")
                                .pick_file()
                                .await
                                .map(|file| vec![file.path().to_path_buf()]),
                        }
                    },
                    move |paths| Message::MultipartFilesPicked(target, paths),
                );
            }
            Message::MultipartFilesPicked(target, paths) => {
                let Some(paths) = paths else {
                    return Task::none();
                };
                let mut changed = false;
                if let Some(request) = self.selected_request_mut()
                    && let ApiBody::Multipart { fields } = &mut request.body
                {
                    match target {
                        MultipartFileTarget::Append => {
                            for path in paths {
                                fields.push(multipart_file_field(path));
                                changed = true;
                            }
                        }
                        MultipartFileTarget::Replace(index) => {
                            if let (Some(path), Some(field)) =
                                (paths.into_iter().next(), fields.get_mut(index))
                            {
                                let imported = multipart_file_field(path);
                                field.kind = "file".to_owned();
                                field.value = imported.value;
                                field.filename = imported.filename;
                                field.content_type = imported.content_type;
                                changed = true;
                            }
                        }
                    }
                }
                if changed {
                    self.edit_histories.clear();
                    self.refresh_selection_editors();
                    self.persist_workspace("Multipart files imported.");
                }
            }
            Message::PickBinaryFile => {
                return Task::perform(
                    async move {
                        rfd::AsyncFileDialog::new()
                            .set_title("Choose raw request body file")
                            .pick_file()
                            .await
                            .map(|file| file.path().to_path_buf())
                    },
                    Message::BinaryFilePicked,
                );
            }
            Message::BinaryFilePicked(path) => {
                if let Some(path) = path
                    && let Some(request) = self.selected_request_mut()
                    && let ApiBody::Binary {
                        path: request_path, ..
                    } = &mut request.body
                {
                    *request_path = path.to_string_lossy().into_owned();
                    self.refresh_selection_editors();
                    self.persist_workspace("Raw request file selected.");
                }
            }
            Message::BinaryContentTypeChanged(value) => {
                self.binary_content_type = value.clone();
                if let Some(request) = self.selected_request_mut()
                    && let ApiBody::Binary { content_type, .. } = &mut request.body
                {
                    *content_type = (!value.trim().is_empty()).then_some(value);
                }
                self.persist_workspace("Request saved.");
            }
            Message::BodyContentTypeChanged(value) => {
                self.body_content_type = value.clone();
                if let Some(request) = self.selected_request_mut()
                    && let ApiBody::Text { content_type, .. } = &mut request.body
                {
                    *content_type = value;
                }
                self.persist_workspace("Request saved.");
            }
            Message::ExportPasswordChanged(value) => self.export_password = value,
            Message::ImportPasswordChanged(value) => self.import_password = value,
            Message::Export => return self.begin_export(),
            Message::ExportAllShortcuts => {
                let shortcuts = self
                    .actions
                    .iter()
                    .filter(|action| action.trigger.kind == "global_shortcut")
                    .filter_map(|action| self.shortcut_with_current_request(action.id))
                    .collect::<Vec<_>>();
                if shortcuts.is_empty() {
                    self.status = "There are no saved shortcuts to export.".to_owned();
                    return Task::none();
                }
                return self
                    .begin_export_package(ExportPackage::new(ExportContent::Shortcuts(shortcuts)));
            }
            Message::ExportPathSelected(package, path) => {
                if let Some(path) = path {
                    if self.export_password.is_empty() {
                        self.export_busy = false;
                        self.status = "Enter an export passphrase first.".to_owned();
                        return Task::none();
                    }
                    let password = self.export_password.clone();
                    self.status = "Encrypting export…".to_owned();
                    return Task::perform(
                        async move {
                            tokio::task::spawn_blocking(move || {
                                let bytes = encrypt_export(&package, &password)
                                    .map_err(|error| error.to_string())?;
                                fs::write(&path, bytes).map_err(|error| error.to_string())
                            })
                            .await
                            .map_err(|error| error.to_string())?
                        },
                        Message::ExportFinished,
                    );
                } else {
                    self.export_busy = false;
                    self.status = "Export canceled.".to_owned();
                }
            }
            Message::ExportFinished(result) => {
                self.export_busy = false;
                self.status = match result {
                    Ok(()) => {
                        self.export_password.clear();
                        "Encrypted Thandy export saved.".to_owned()
                    }
                    Err(error) => format!("Export failed: {error}"),
                };
            }
            Message::Import => return self.begin_import(),
            Message::ImportFileSelected(result) => match result {
                Ok(Some(bytes)) => {
                    if self.import_password.is_empty() {
                        self.import_busy = false;
                        self.status = "Enter the import passphrase first.".to_owned();
                        return Task::none();
                    }
                    self.import_busy = true;
                    self.status = "Decrypting Thandy export…".to_owned();
                    let password = self.import_password.clone();
                    return Task::perform(
                        async move {
                            tokio::task::spawn_blocking(move || {
                                decrypt_export(&bytes, &password).map_err(|error| error.to_string())
                            })
                            .await
                            .map_err(|error| error.to_string())?
                        },
                        Message::ImportFinished,
                    );
                }
                Ok(None) => {
                    self.import_busy = false;
                    self.status = "Import canceled.".to_owned();
                }
                Err(error) => {
                    self.import_busy = false;
                    self.status = format!("Could not read export: {error}");
                }
            },
            Message::ImportFinished(result) => {
                self.import_busy = false;
                match result {
                    Ok(package) => {
                        self.import_password.clear();
                        match self.import_package(package.content) {
                            Ok(()) => self.persist_workspace("Import added to this workspace."),
                            Err(error) => self.status = error,
                        }
                    }
                    Err(error) => self.status = format!("Import failed: {error}"),
                }
            }
            Message::PostmanImport => return self.begin_postman_import(),
            Message::PostmanImportFileSelected(result) => match result {
                Ok(Some(bytes)) => {
                    if self.postman_busy {
                        return Task::none();
                    }
                    self.postman_busy = true;
                    self.postman_warnings.clear();
                    self.status = "Reading Postman JSON…".to_owned();
                    return Task::perform(
                        async move {
                            tokio::task::spawn_blocking(move || {
                                import_postman_json(&bytes).map_err(|error| error.to_string())
                            })
                            .await
                            .map_err(|error| error.to_string())?
                        },
                        Message::PostmanImportFinished,
                    );
                }
                Ok(None) => {
                    self.postman_busy = false;
                    self.status = "Postman import canceled.".to_owned();
                }
                Err(error) => {
                    self.postman_busy = false;
                    self.status = format!("Could not read Postman file: {error}");
                }
            },
            Message::PostmanImportFinished(result) => {
                self.postman_busy = false;
                match result {
                    Ok(imported) => {
                        self.apply_postman_import(imported);
                    }
                    Err(error) => self.status = format!("Postman import failed: {error}"),
                }
            }
            Message::PostmanExport => return self.begin_postman_export(),
            Message::PostmanExportEnvironment => {
                if let Some(environment) = self
                    .workspace
                    .active_environment
                    .and_then(|id| self.workspace.find_environment(id))
                {
                    let document = export_postman_environment(environment);
                    let path_name = format!(
                        "{}.postman_environment.json",
                        safe_file_stem(&environment.name)
                    );
                    self.postman_busy = true;
                    self.status = "Choose where to save the Postman environment…".to_owned();
                    let document_for_dialog = document.clone();
                    return Task::perform(
                        async move {
                            rfd::AsyncFileDialog::new()
                                .add_filter("Postman environment", &["json"])
                                .set_file_name(path_name)
                                .save_file()
                                .await
                                .map(|handle| handle.path().to_path_buf())
                        },
                        move |path| {
                            Message::PostmanExportPathSelected(document_for_dialog.clone(), path)
                        },
                    );
                }
            }
            Message::PostmanExportPathSelected(document, path) => match path {
                Some(path) => {
                    self.status = "Saving Postman JSON…".to_owned();
                    return Task::perform(
                        async move {
                            tokio::task::spawn_blocking(move || {
                                let bytes = serde_json::to_vec_pretty(&document)
                                    .map_err(|error| error.to_string())?;
                                fs::write(&path, bytes).map_err(|error| error.to_string())?;
                                Ok::<_, String>(path)
                            })
                            .await
                            .map_err(|error| error.to_string())?
                        },
                        Message::PostmanExportFinished,
                    );
                }
                None => {
                    self.postman_busy = false;
                    self.status = "Postman export canceled.".to_owned();
                }
            },
            Message::PostmanExportFinished(result) => {
                self.postman_busy = false;
                self.status = match result {
                    Ok(path) => format!("Postman JSON saved to {}.", path.display()),
                    Err(error) => format!("Postman export failed: {error}"),
                };
            }
            Message::ClearPostmanWarnings => {
                self.postman_warnings.clear();
                self.status = "Postman import notes cleared.".to_owned();
            }
            Message::RunRequest => return self.run_request(),
            Message::CopyResponse => return self.copy_response_to_clipboard(),
            Message::CancelRun => {
                if let Some(cancellation) = &self.active_cancellation {
                    cancellation.cancel();
                    self.status = "Cancellation requested.".to_owned();
                }
            }
            Message::RequestFinished(result) => {
                let audio_upload = matches!(self.audio_feedback, AudioFeedback::Sending);
                let meta = self.active_execution.take();
                let background_audio_id =
                    meta.as_ref()
                        .and_then(|meta| meta.action_id)
                        .filter(|action_id| {
                            self.hold_recording.as_ref().is_some_and(|hold| {
                                hold.phase == HoldPhase::Sending && hold.action_id == *action_id
                            })
                        });
                let background_name = background_audio_id
                    .and_then(|action_id| {
                        self.actions
                            .iter()
                            .find(|action| action.id == action_id)
                            .map(|action| action.name.clone())
                    })
                    .unwrap_or_else(|| "Audio shortcut".to_owned());
                if background_audio_id.is_some() {
                    self.hold_recording = None;
                }
                if audio_upload {
                    self.audio_feedback = match &result {
                        Ok(result) => AudioFeedback::Response {
                            status: result.status,
                            body: result.body.display_text(),
                            copied: false,
                        },
                        Err(error) => AudioFeedback::Error(error.clone()),
                    };
                }
                self.active_cancellation = None;
                for path in self.temporary_upload_files.drain(..) {
                    let _ = fs::remove_file(path);
                }
                match result {
                    Ok(result) => {
                        self.show_result(&result);
                        let audio_action = meta
                            .as_ref()
                            .and_then(|meta| meta.action_id)
                            .and_then(|action_id| {
                                self.actions.iter().find(|action| action.id == action_id)
                            })
                            .is_some_and(|action| is_audio_input_kind(&action.input.kind));
                        let audio_shortcut =
                            audio_upload || background_audio_id.is_some() || audio_action;
                        if audio_shortcut && !(200..300).contains(&result.status) {
                            self.record_execution(
                                meta.as_ref(),
                                Some(result.status),
                                self.response_bytes.len() as i64,
                                Some(format!("Audio upload returned HTTP {}.", result.status)),
                                "FAILED",
                            );
                            // The user still expects the API response on their
                            // clipboard after recording, even when the endpoint
                            // answered with an error status.
                            let report = self.execute_output_plan(&[
                                thandy_action_engine::OutputAction::CopyText(
                                    result.body.display_text(),
                                ),
                            ]);
                            let copied = report.copied > 0;
                            let mut notes = Vec::new();
                            if copied {
                                notes.push("copied to clipboard".to_owned());
                            }
                            if audio_upload {
                                self.mark_audio_response_copied(copied);
                            }
                            for error in report.errors {
                                notes.push(format!("output error: {error}"));
                            }
                            if !notes.is_empty() {
                                self.status = format!("{} · {}", self.status, notes.join(" · "));
                            }
                            if background_audio_id.is_some() {
                                let message = if copied {
                                    format!(
                                        "The audio upload failed with HTTP {}. Response copied to clipboard.",
                                        result.status
                                    )
                                } else {
                                    format!(
                                        "The audio upload failed with HTTP {}. Could not copy the response to the clipboard.",
                                        result.status
                                    )
                                };
                                self.notify_background(&background_name, &message);
                            }
                            return Task::none();
                        }
                        let mut output_notes = Vec::new();
                        let mut chain = None;
                        let mut plan = Vec::new();
                        if let Some(action_id) = meta.as_ref().and_then(|meta| meta.action_id)
                            && let Some(action) = self
                                .actions
                                .iter()
                                .find(|action| action.id == action_id)
                                .cloned()
                        {
                            match plan_outputs(&action, &result) {
                                Ok(planned) => plan = planned,
                                Err(error) => output_notes.push(format!("output error: {error}")),
                            }
                        }
                        // Audio recordings always leave the API response on the
                        // clipboard, including shortcuts saved before the copy
                        // output became the default.
                        if audio_shortcut
                            && !plan.iter().any(|action| {
                                matches!(action, thandy_action_engine::OutputAction::CopyText(_))
                            })
                        {
                            plan.push(thandy_action_engine::OutputAction::CopyText(
                                result.body.display_text(),
                            ));
                        }
                        if !plan.is_empty() {
                            let report = self.execute_output_plan(&plan);
                            if audio_upload {
                                self.mark_audio_response_copied(report.copied > 0);
                            }
                            if report.copied > 0 {
                                output_notes.push("copied to clipboard".to_owned());
                            }
                            for path in &report.saved {
                                output_notes.push(format!("saved {}", path.display()));
                            }
                            if report.notifications > 0 {
                                output_notes.push("notification sent".to_owned());
                            }
                            for error in report.errors {
                                output_notes.push(format!("output error: {error}"));
                            }
                            chain = report.chains.into_iter().next();
                        }
                        if !output_notes.is_empty() {
                            self.status = format!("{} · {}", self.status, output_notes.join(" · "));
                        }
                        self.record_execution(
                            meta.as_ref(),
                            Some(result.status),
                            result.body.bytes().len() as i64,
                            None,
                            "COMPLETED",
                        );
                        if let Some((action_id, text)) = chain {
                            self.pending_chain = Some((action_id, text.clone()));
                            return Task::done(Message::RunChain(action_id, text));
                        }
                    }
                    Err(error) => {
                        let cancelled = error.to_ascii_lowercase().contains("cancel");
                        self.response_status = if cancelled {
                            "Request cancelled".to_owned()
                        } else {
                            "Request failed".to_owned()
                        };
                        self.response = error.clone();
                        self.response_bytes.clear();
                        self.response_json = None;
                        self.response_raw_json = None;
                        self.status = format!("Request failed: {error}");
                        if background_audio_id.is_some() {
                            let message = if cancelled {
                                "The audio upload was canceled.".to_owned()
                            } else {
                                format!("Could not send the recorded audio: {error}")
                            };
                            self.notify_background(&background_name, &message);
                        }
                        self.record_execution(
                            meta.as_ref(),
                            None,
                            0,
                            Some(error.clone()),
                            if cancelled { "CANCELLED" } else { "FAILED" },
                        );
                    }
                }
            }
            Message::RunChain(action_id, text) => {
                self.pending_chain = None;
                return self.run_action_with_text(action_id, text);
            }
            Message::StartAudioRecording
                if self.recorder.is_none() && !self.audio_feedback.busy() =>
            {
                match recorder::Recorder::start() {
                    Ok(started) => {
                        self.recorder = Some(started);
                        self.recording_elapsed = "00:00".to_owned();
                        self.audio_feedback = AudioFeedback::Idle;
                    }
                    Err(error) => self.audio_feedback = AudioFeedback::Error(error),
                }
            }
            Message::StartAudioRecording => {}
            Message::StopAudioRecording => {
                let (Some(started), Some(window)) =
                    (self.recorder.take(), self.shortcut_input_window_id)
                else {
                    return Task::none();
                };
                self.audio_feedback = AudioFeedback::Finalizing;
                return Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || started.stop())
                            .await
                            .map_err(|error| error.to_string())?
                    },
                    move |result| Message::AudioRecordingFinished(window, result),
                );
            }
            Message::AudioRecordingFinished(window, result) => {
                if self.shortcut_input_window_id != Some(window) {
                    if let Ok(path) = result {
                        let _ = fs::remove_file(path);
                    }
                    return Task::none();
                }
                self.recording_elapsed.clear();
                match result {
                    Ok(path) => {
                        self.recorded_audio_files.push(path.clone());
                        self.shortcut_input_files.push(path);
                        self.audio_feedback = AudioFeedback::Idle;
                    }
                    Err(error) => self.audio_feedback = AudioFeedback::Error(error),
                }
            }
            Message::AudioRecordingTick => {
                if let Some(started) = &self.recorder {
                    let seconds = started.elapsed().as_secs();
                    self.recording_elapsed = format!("{:02}:{:02}", seconds / 60, seconds % 60);
                }
            }
            Message::ScreenshotUndo => {
                return self.edit_screenshot("Last action undone.", |editor| {
                    editor.undo();
                });
            }
            Message::ScreenshotRedo => {
                return self.edit_screenshot("Action restored.", |editor| {
                    editor.redo();
                });
            }
            Message::ScreenshotClear => {
                return self.edit_screenshot(
                    "Drawings cleared. Undo brings them back.",
                    |editor| {
                        editor.clear_shapes();
                    },
                );
            }
            Message::ScreenshotBlur => {
                let sigma = self.screenshot_blur_strength.max(1) as f32;
                return self.edit_screenshot("Background blurred.", |editor| {
                    editor.blur(sigma);
                });
            }
            Message::ScreenshotBlurStrengthChanged(strength) => {
                self.screenshot_blur_strength = strength;
                self.status = format!("Blur strength set to {strength}px. Press Blur to apply it.");
            }
            Message::ScreenshotCropSquare => {
                return self.edit_screenshot(
                    "Cropped to a centered square. Drawings were cleared so they stay aligned.",
                    |editor| {
                        editor.crop_center_square();
                    },
                );
            }
            Message::ScreenshotCropWide => {
                return self.edit_screenshot(
                    "Cropped to 16:9. Drawings were cleared so they stay aligned.",
                    |editor| {
                        let _ = editor.crop_center_aspect(16, 9);
                    },
                );
            }
            Message::ScreenshotCropStandard => {
                return self.edit_screenshot(
                    "Cropped to 4:3. Drawings were cleared so they stay aligned.",
                    |editor| {
                        let _ = editor.crop_center_aspect(4, 3);
                    },
                );
            }
            Message::ScreenshotReset => {
                match self.reset_screenshot_editor() {
                    Ok(()) => {
                        self.status = "Screenshot reset to the original capture.".to_owned();
                    }
                    Err(error) => self.status = error,
                }
                return Task::none();
            }
            Message::ScreenshotSave => {
                if let Some(editor) = &self.screenshot_editor {
                    match editor.save_png(&self.data_dir.join("screenshots")) {
                        Ok(path) => self.status = format!("Screenshot saved to {}", path.display()),
                        Err(error) => self.status = error,
                    }
                } else if let Some(path) = &self.shortcut_screenshot_preview {
                    self.status = format!("Screenshot ready at {}", path.display());
                } else {
                    self.status = "There is no screenshot to save.".to_owned();
                }
            }
            Message::ScreenshotCopy => {
                let Some(image) = self
                    .screenshot_editor
                    .as_ref()
                    .map(|editor| editor.render())
                else {
                    self.status = "There is no screenshot to copy.".to_owned();
                    return Task::none();
                };
                let feedback = self.publish_screenshot_to_clipboard(&image);
                self.status = feedback.clone();
                self.screenshot_clipboard_status = feedback;
            }
            Message::PaletteToggle => {
                if self.palette_open {
                    self.palette_open = false;
                } else {
                    self.palette_open = true;
                    self.palette_query.clear();
                    self.palette_selection = 0;
                    return iced::widget::operation::focus(InputTarget::PaletteQuery.widget_id());
                }
            }
            Message::PaletteQueryChanged(value) => {
                self.palette_query = value;
                self.palette_selection = 0;
            }
            Message::PaletteUp => {
                let count = palette::filter_commands(&self.palette_query).len();
                self.palette_selection = palette::move_selection(self.palette_selection, -1, count);
            }
            Message::PaletteDown => {
                let count = palette::filter_commands(&self.palette_query).len();
                self.palette_selection = palette::move_selection(self.palette_selection, 1, count);
            }
            Message::PaletteAccept => {
                if let Some(command) =
                    palette::selected_command(&self.palette_query, self.palette_selection)
                {
                    self.palette_open = false;
                    return Task::done(Message::PaletteCommand(command.action));
                }
            }
            Message::PaletteClose => self.palette_open = false,
            Message::PaletteCommand(action) => {
                use palette::PaletteAction;
                self.palette_open = false;
                match action {
                    PaletteAction::OpenApi
                    | PaletteAction::OpenShortcuts
                    | PaletteAction::OpenWebhooks
                    | PaletteAction::OpenHistory
                    | PaletteAction::OpenMcp
                    | PaletteAction::OpenSettings => {
                        let section = match action {
                            PaletteAction::OpenApi => AppSection::Api,
                            PaletteAction::OpenShortcuts => AppSection::Shortcuts,
                            PaletteAction::OpenWebhooks => AppSection::Webhooks,
                            PaletteAction::OpenHistory => AppSection::History,
                            PaletteAction::OpenMcp => AppSection::Mcp,
                            _ => AppSection::Settings,
                        };
                        return self.update(Message::SectionChanged(section));
                    }
                    PaletteAction::NewRequest => {
                        self.section = AppSection::Api;
                        return self
                            .update(Message::OpenDialog(Dialog::Create(CreateKind::Request)));
                    }
                    PaletteAction::NewShortcut => self.begin_request_shortcut(),
                    PaletteAction::RunRequest => {
                        self.section = AppSection::Api;
                        return self.run_request();
                    }
                    PaletteAction::CopyResponse => return self.update(Message::CopyResponse),
                    PaletteAction::FocusTreeFilter => {
                        self.section = AppSection::Api;
                        return iced::widget::operation::focus(InputTarget::TreeFilter.widget_id());
                    }
                    PaletteAction::ClipboardHistory => return self.toggle_clipboard_window(),
                    PaletteAction::ToggleClipboardPause => {
                        return self.update(Message::ToggleClipboardPause);
                    }
                    PaletteAction::ClearClipboard => {
                        return self
                            .update(Message::OpenDialog(Dialog::ClearCopies(WindowKind::Main)));
                    }
                    PaletteAction::ExportSelection => return self.begin_export(),
                    PaletteAction::ImportPostman => return self.begin_postman_import(),
                    PaletteAction::ExportPostman => return self.begin_postman_export(),
                    PaletteAction::CancelRun => return self.update(Message::CancelRun),
                }
            }
            Message::SecretNameChanged(value) => self.secret_name = value,
            Message::SecretValueChanged(value) => self.secret_value = value,
            Message::SaveSecret => {
                let name = self.secret_name.clone();
                let value = self.secret_value.clone();
                let Some(vault) = self.secret_vault.as_mut() else {
                    self.status = "The secret vault is unavailable.".to_owned();
                    return Task::none();
                };
                match vault.set(&name, &value) {
                    Ok(()) => {
                        self.secret_name.clear();
                        self.secret_value.clear();
                        self.secret_feedback =
                            format!("Secret '{name}' saved encrypted on this device.");
                        self.status = self.secret_feedback.clone();
                    }
                    Err(error) => {
                        self.secret_feedback = error.clone();
                        self.status = error;
                    }
                }
            }
            Message::DeleteSecret(name) => {
                let Some(vault) = self.secret_vault.as_mut() else {
                    return Task::none();
                };
                match vault.remove(&name) {
                    Ok(()) => {
                        self.secret_feedback = format!("Secret '{name}' removed.");
                        self.status = self.secret_feedback.clone();
                    }
                    Err(error) => self.status = error,
                }
            }
            Message::ShortcutTrimToggled(value) => self.shortcut_preprocess_trim = value,
            Message::ShortcutUppercaseToggled(value) => self.shortcut_preprocess_uppercase = value,
            Message::ShortcutStripHtmlToggled(value) => self.shortcut_preprocess_strip_html = value,
            Message::ShortcutBase64Toggled(value) => self.shortcut_preprocess_base64 = value,
            Message::ShortcutOutputSaveChanged(value) => self.shortcut_output_save = value,
            Message::ShortcutOutputCopyToggled(value) => {
                self.shortcut_output_copy =
                    value || matches!(self.shortcut_input_kind, ShortcutInputKind::AudioRecording);
            }
            Message::ShortcutOutputNotifyToggled(value) => self.shortcut_output_notify = value,
            Message::TimeoutChanged(value) => {
                self.timeout_input = value;
                if let Ok(timeout) = self.timeout_input.parse::<u64>()
                    && timeout > 0
                    && let Some(request) = self.selected_request_mut()
                {
                    request.timeout_ms = timeout;
                    self.persist_workspace("Request timeout saved.");
                }
            }
            Message::ResponseLimitChanged(value) => {
                self.response_limit_input = value;
                if let Ok(limit) = self.response_limit_input.parse::<usize>()
                    && limit > 0
                    && let Some(request) = self.selected_request_mut()
                {
                    request.max_response_bytes = limit.min(100 * 1024 * 1024);
                    self.persist_workspace("Response limit saved.");
                }
            }
            Message::JsonPointerChanged(value) => {
                self.json_pointer_input = value;
                let normalized =
                    thandy_action_core::normalize_json_pointer(&self.json_pointer_input);
                if let Some(request) = self.selected_request_mut() {
                    request.json_pointer = normalized.clone();
                    self.persist_workspace("JSON filter saved.");
                }
                if normalized.is_none() {
                    if self.apply_json_pointer_to_current_response(None) {
                        self.status =
                            "Showing and copying the whole JSON response again.".to_owned();
                    }
                } else if self.apply_json_pointer_to_current_response(normalized.as_deref()) {
                    self.status = format!(
                        "Showing and copying only {} for this response.",
                        normalized.unwrap_or_default()
                    );
                } else if self.response_raw_json.is_some() {
                    self.status =
                        "JSON field not found in the current response; filter saved for the next run."
                            .to_owned();
                }
            }
            Message::ResponseKindChanged(value) => {
                if let Some(request) = self.selected_request_mut() {
                    request.response_kind = value;
                    self.persist_workspace("Response handler saved.");
                }
            }
            Message::FollowRedirectsToggled(value) => {
                if let Some(request) = self.selected_request_mut() {
                    request.follow_redirects = value;
                    self.persist_workspace("Redirect policy saved.");
                }
            }
            Message::EnvironmentSelected(environment) => {
                self.workspace.active_environment = environment;
                self.edit_environment_scope = environment.is_some();
                self.persist_workspace("Active environment changed.");
            }
            Message::ToggleEnvironmentScope => {
                self.edit_environment_scope = !self.edit_environment_scope;
            }
            Message::JsonPointerSelected(pointer) => {
                let normalized = thandy_action_core::normalize_json_pointer(&pointer);
                self.json_pointer_input = normalized.clone().unwrap_or_default();
                if let Some(request) = self.selected_request_mut() {
                    request.json_pointer = normalized.clone();
                }
                let applied = self.apply_json_pointer_to_current_response(normalized.as_deref());
                self.persist_workspace("JSON field filter saved.");
                self.status = match normalized {
                    None => match applied {
                        true => "Showing and copying the whole JSON response again.".to_owned(),
                        false => "JSON filter cleared.".to_owned(),
                    },
                    Some(pointer) if applied => {
                        format!("Showing and copying only {pointer} for this response.")
                    }
                    Some(pointer) => format!(
                        "Saved JSON field {pointer}; it was not found in the current response."
                    ),
                };
            }
            Message::BackupDatabase => {
                let directory = self.data_dir.join("backups");
                let _ = fs::create_dir_all(&directory);
                let path =
                    directory.join(format!("thandy-{}.sqlite3.bak", current_epoch_seconds()));
                let result = self.storage.borrow().backup_to(&path).map(|()| path);
                return Task::done(Message::BackupFinished(
                    result.map_err(|error| error.to_string()),
                ));
            }
            Message::BackupFinished(result) => match result {
                Ok(path) => self.status = format!("Database backup written to {}", path.display()),
                Err(error) => self.status = format!("Backup failed: {error}"),
            },
            Message::McpRefresh => {
                self.refresh_mcp_data();
                self.mcp_feedback = "MCP sessions and audit refreshed.".to_owned();
            }
            Message::McpRevokeSession(session_id) => {
                let timestamp = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as i64;
                let result = self
                    .storage
                    .borrow_mut()
                    .revoke_mcp_session(&session_id, timestamp);
                self.mcp_feedback = match result {
                    Ok(true) => format!("Revoked MCP session {session_id}."),
                    Ok(false) => {
                        format!("MCP session {session_id} was already revoked or does not exist.")
                    }
                    Err(error) => format!("Could not revoke MCP session: {error}"),
                };
                self.refresh_mcp_data();
            }
        }
        Task::none()
    }

    fn tr(&self, english: &'static str) -> &'static str {
        i18n::t(self.locale, english)
    }

    fn response_preview_is_hex(&self) -> bool {
        if self.response_content_type.starts_with("image/") && !self.response_bytes.is_empty() {
            self.response_hex_mode
        } else if preview::is_binary(&self.response_bytes) {
            !self.response_hex_mode
        } else {
            self.response_hex_mode
        }
    }

    fn refresh_mcp_data(&mut self) {
        let (sessions, audit) = {
            let storage = self.storage.borrow();
            (
                storage.list_mcp_sessions(true).unwrap_or_default(),
                storage.list_mcp_audit(100).unwrap_or_default(),
            )
        };
        self.mcp_sessions = sessions;
        self.mcp_audit = audit;
    }

    fn subscription(&self) -> iced::Subscription<Message> {
        let mut subscriptions = vec![
            iced::window::close_events().map(Message::WindowClosed),
            iced::window::close_requests().map(Message::WindowCloseRequested),
            hotkeys::subscription().map(Message::Hotkey),
            ipc::subscription().map(Message::LocalCommand),
            iced::Subscription::run(tray_stream).map(Message::TrayAction),
            clipboard_monitor::subscription().map(Message::ClipboardEvent),
            iced::event::listen_with(history_keyboard_event),
            iced::event::listen_with(screenshot_release_event),
            iced::window::events().map(|(id, event)| Message::WindowEvent(id, event)),
            iced::Subscription::run(boot_stream).map(|()| Message::BootFinished),
            iced::window::resize_events().map(|(id, size)| Message::WindowResized(id, size)),
            iced::time::every(Duration::from_secs(1)).map(|_| Message::WebhookTick),
            iced::time::every(Duration::from_secs(1)).map(|_| Message::AudioRecordingTick),
        ];
        if self
            .hold_recording
            .as_ref()
            .is_some_and(|hold| hold.phase == HoldPhase::Recording && hold.recorder.is_some())
        {
            subscriptions.push(
                iced::time::every(Duration::from_millis(20)).map(|_| Message::HoldRecordingTick),
            );
        }
        iced::Subscription::batch(subscriptions)
    }

    fn window_title(&self, id: iced::window::Id) -> String {
        match self.windows.get(&id) {
            Some(WindowKind::ClipboardHistory) => "Thandy · Clipboard History".to_owned(),
            Some(WindowKind::ShortcutInput) => "Thandy · Shortcut input".to_owned(),
            Some(WindowKind::Main) | None => "Thandy · API Studio".to_owned(),
        }
    }

    fn main_window_settings(activation_token: Option<String>) -> iced::window::Settings {
        let mut settings = iced::window::Settings {
            size: (1180.0, 760.0).into(),
            min_size: Some((850.0, 540.0).into()),
            position: iced::window::Position::Centered,
            maximized: true,
            decorations: false,
            transparent: true,
            icon: Some(app_window_icon()),
            platform_specific: iced::window::settings::PlatformSpecific {
                application_id: "thandy".to_owned(),
                ..iced::window::settings::PlatformSpecific::default()
            },
            ..iced::window::Settings::default()
        };
        apply_activation_token(&mut settings, activation_token);
        settings
    }

    fn clipboard_window_settings(activation_token: Option<String>) -> iced::window::Settings {
        let mut settings = iced::window::Settings {
            size: (620.0, 600.0).into(),
            min_size: Some((460.0, 360.0).into()),
            position: iced::window::Position::Centered,
            resizable: false,
            decorations: false,
            transparent: true,
            level: iced::window::Level::AlwaysOnTop,
            icon: Some(app_window_icon()),
            platform_specific: iced::window::settings::PlatformSpecific {
                application_id: "thandy-history".to_owned(),
                ..iced::window::settings::PlatformSpecific::default()
            },
            ..iced::window::Settings::default()
        };
        apply_activation_token(&mut settings, activation_token);
        settings
    }

    fn shortcut_input_window_settings(
        activation_token: Option<String>,
        input_kind: &str,
    ) -> iced::window::Settings {
        let (size, min_size) = match input_kind {
            "screenshot" => ((1120.0, 780.0), (860.0, 620.0)),
            "audio_recording" | "audio" => ((620.0, 520.0), (460.0, 360.0)),
            _ => ((620.0, 520.0), (460.0, 360.0)),
        };
        let mut settings = iced::window::Settings {
            size: size.into(),
            min_size: Some(min_size.into()),
            position: iced::window::Position::Centered,
            decorations: false,
            transparent: true,
            level: iced::window::Level::AlwaysOnTop,
            icon: Some(app_window_icon()),
            platform_specific: iced::window::settings::PlatformSpecific {
                application_id: "thandy-input".to_owned(),
                ..iced::window::settings::PlatformSpecific::default()
            },
            ..iced::window::Settings::default()
        };
        apply_activation_token(&mut settings, activation_token);
        settings
    }

    fn open_main_window(&mut self) -> Task<Message> {
        if let Some(id) = self.main_window_id {
            self.pending_activation_token = None;
            return iced::window::gain_focus(id);
        }
        let (id, task) = iced::window::open(Self::main_window_settings(
            self.pending_activation_token.take(),
        ));
        self.main_window_id = Some(id);
        self.windows.insert(id, WindowKind::Main);
        task.map(move |_| Message::WindowOpened(id))
    }

    fn toggle_main_window(&mut self) -> Task<Message> {
        if let Some(id) = self.main_window_id {
            self.pending_activation_token = None;
            self.close_window(id)
        } else {
            self.open_main_window()
        }
    }

    /// Reads the system clipboard right before the history window opens, so the
    /// item the user just copied is present and selected even if the 450 ms
    /// polling loop has not seen it yet.
    fn sync_clipboard_from_system(&mut self) {
        if self.clipboard_paused {
            return;
        }
        let Ok(mut clipboard) = arboard::Clipboard::new() else {
            return;
        };
        match clipboard_monitor::read_snapshot(&mut clipboard) {
            clipboard_monitor::Snapshot::Text(value) => {
                if self.clipboard_skip_sensitive && clipboard_monitor::looks_sensitive(&value) {
                    return;
                }
                if self.last_used_clipboard_text.as_deref() == Some(value.as_str()) {
                    return;
                }
                self.record_clipboard_text(value);
            }
            clipboard_monitor::Snapshot::Image { png, width, height } => {
                self.record_clipboard_image(png, width, height, None);
            }
            clipboard_monitor::Snapshot::Files(files) => {
                let identity = ClipboardItem::files_item(files.clone(), 0, false).identity();
                if self.last_used_clipboard_text.as_deref() != Some(identity.as_str()) {
                    self.record_clipboard_files(files);
                }
            }
            clipboard_monitor::Snapshot::Rich { html, text } => {
                if self.clipboard_skip_sensitive
                    && !text.is_empty()
                    && clipboard_monitor::looks_sensitive(&text)
                {
                    return;
                }
                let identity =
                    ClipboardItem::rich_item(html.clone(), text.clone(), 0, false).identity();
                if self.last_used_clipboard_text.as_deref() != Some(identity.as_str()) {
                    self.record_clipboard_rich(html, text);
                }
            }
            clipboard_monitor::Snapshot::Empty
            | clipboard_monitor::Snapshot::Busy
            | clipboard_monitor::Snapshot::Error(_) => {}
        }
    }

    fn initial_clipboard_selection(&self) -> Option<String> {
        self.last_used_clipboard_text
            .as_ref()
            .filter(|selected| {
                self.clipboard_items
                    .iter()
                    .any(|item| item.identity() == **selected)
            })
            .cloned()
            .or_else(|| {
                self.clipboard_items
                    .iter()
                    .max_by_key(|item| item.copied_at)
                    .map(ClipboardItem::identity)
            })
    }

    fn toggle_clipboard_window(&mut self) -> Task<Message> {
        if let Some(id) = self.clipboard_window_id {
            self.pending_activation_token = None;
            return self.close_window(id);
        }
        self.sync_clipboard_from_system();
        self.clipboard_search.clear();
        // Start on the item that is currently in the clipboard (the one the user
        // just copied), not on the first row, which may be an older favorite.
        self.selected_clipboard_text = self.initial_clipboard_selection();
        self.clipboard_scroll_start = 0;
        self.ensure_clipboard_selection_visible();
        self.clipboard_window_focused = true;
        let (id, task) = iced::window::open(Self::clipboard_window_settings(
            self.pending_activation_token.take(),
        ));
        self.clipboard_window_id = Some(id);
        self.windows.insert(id, WindowKind::ClipboardHistory);
        task.map(move |_| Message::WindowOpened(id))
    }

    fn open_shortcut_input_window(&mut self, action_id: Uuid) -> Task<Message> {
        if let Some(id) = self.shortcut_input_window_id
            && (self.shortcut_input_action_id == Some(action_id) || self.shortcut_input_is_audio())
        {
            return iced::window::gain_focus(id);
        }
        self.shortcut_input_action_id = Some(action_id);
        self.shortcut_input_editor = text_editor::Content::new();
        self.shortcut_input_files.clear();
        if let Some(id) = self.shortcut_input_window_id {
            return iced::window::gain_focus(id);
        }
        let input_kind = self
            .actions
            .iter()
            .find(|action| action.id == action_id)
            .map(|action| action.input.kind.as_str())
            .unwrap_or("text_file");
        let (id, task) = iced::window::open(Self::shortcut_input_window_settings(
            self.pending_activation_token.take(),
            input_kind,
        ));
        self.shortcut_input_window_id = Some(id);
        self.windows.insert(id, WindowKind::ShortcutInput);
        task.map(move |_| Message::WindowOpened(id))
    }

    fn close_window(&mut self, id: iced::window::Id) -> Task<Message> {
        self.forget_window(id);
        iced::window::close(id)
    }

    fn forget_window(&mut self, id: iced::window::Id) {
        if self
            .dialog
            .is_some_and(|dialog| self.windows.get(&id) == Some(&dialog.window()))
        {
            self.dialog = None;
        }
        self.windows.remove(&id);
        if self.main_window_id == Some(id) {
            self.main_window_id = None;
        }
        if self.clipboard_window_id == Some(id) {
            self.clipboard_window_id = None;
            self.clipboard_window_focused = false;
        }
        if self.shortcut_input_window_id == Some(id) {
            self.shortcut_input_window_id = None;
            self.shortcut_input_action_id = None;
            self.shortcut_input_files.clear();
            self.shortcut_input_editor = text_editor::Content::new();
            self.recorder = None;
            self.recording_elapsed.clear();
            if matches!(self.audio_feedback, AudioFeedback::Sending) {
                self.temporary_upload_files
                    .append(&mut self.recorded_audio_files);
            } else {
                for path in self.recorded_audio_files.drain(..) {
                    let _ = fs::remove_file(path);
                }
            }
            self.audio_feedback = AudioFeedback::Idle;
            self.shortcut_screenshot_original = None;
            if let Some(path) = self.shortcut_screenshot_preview.take() {
                let _ = fs::remove_file(path);
            }
            self.screenshot_editor = None;
            self.screenshot_clipboard_key = None;
            self.screenshot_preview_handle = None;
            self.screenshot_drag = None;
            self.screenshot_pointer = None;
            self.shortcut_screenshot_background = ScreenshotBackground::Aurora;
            self.shortcut_screenshot_frame = ScreenshotFrame::None;
            self.screenshot_tool = ScreenshotTool::default();
            self.screenshot_color = SCREENSHOT_COLORS[0];
            self.screenshot_thickness = 4;
            self.screenshot_blur_strength = 6;
        }
    }

    fn answer_startup_permission(&mut self, enable: bool) {
        if (enable || self.startup_enabled)
            && let Err(error) = startup::set_enabled(enable)
        {
            self.status = format!("Could not update startup setting: {error}");
            return;
        }
        let result = self
            .storage
            .borrow_mut()
            .set_setting(AUTOSTART_PROMPTED_SETTING, &true);
        self.startup_prompt_pending = false;
        self.startup_enabled = enable;
        self.status = match result {
            Ok(()) if enable => "Thandy will start with your computer.".to_owned(),
            Ok(()) => "Startup preference saved.".to_owned(),
            Err(error) => format!("Could not save startup preference: {error}"),
        };
    }

    fn context_action(&mut self, selection: Selection, action: ContextAction) -> Task<Message> {
        match action {
            ContextAction::Delete => {
                return self.update(Message::OpenDialog(Dialog::DeleteItem(selection)));
            }
            ContextAction::Export => {
                self.select(selection);
                self.section = AppSection::Settings;
                self.context_menu_target = None;
            }
            ContextAction::ExportPostman => {
                self.select(selection);
                self.context_menu_target = None;
                return self.begin_postman_export();
            }
            ContextAction::NewFolder => {
                self.select(selection);
                self.context_menu_target = None;
                return self.update(Message::OpenDialog(Dialog::Create(CreateKind::Folder)));
            }
            ContextAction::NewRequest => {
                self.select(selection);
                self.context_menu_target = None;
                return self.update(Message::OpenDialog(Dialog::Create(CreateKind::Request)));
            }
            ContextAction::CreateShortcut => {
                self.select(selection);
                self.context_menu_target = None;
                self.begin_request_shortcut();
            }
            ContextAction::Duplicate => self.duplicate_selection(selection),
            ContextAction::Rename => {
                self.renaming = Some(selection);
                self.rename_buffer = self.selection_name(selection).unwrap_or_default();
            }
        }
        Task::none()
    }

    fn selection_name(&self, selection: Selection) -> Option<String> {
        match selection {
            Selection::Collection(id) => self
                .workspace
                .find_collection(id)
                .map(|item| item.name.clone()),
            Selection::Folder(id) => self.workspace.find_folder(id).map(|item| item.name.clone()),
            Selection::Request(id) => self
                .workspace
                .find_request(id)
                .map(|item| item.name.clone()),
            Selection::Shortcut(id) => self
                .actions
                .iter()
                .find(|item| item.id == id)
                .map(|item| item.name.clone()),
            Selection::Workspace => Some(self.workspace.name.clone()),
        }
    }

    fn commit_rename(&mut self) {
        let Some(selection) = self.renaming.take() else {
            return;
        };
        let name = self.rename_buffer.trim().to_owned();
        if name.is_empty() {
            self.status = "Enter a name before saving.".to_owned();
            return;
        }
        match selection {
            Selection::Workspace => self.workspace.name = name,
            Selection::Collection(id) => {
                if let Some(item) = self.workspace.find_collection_mut(id) {
                    item.name = name;
                }
            }
            Selection::Folder(id) => {
                if let Some(item) = self.workspace.find_folder_mut(id) {
                    item.name = name;
                }
            }
            Selection::Request(id) => {
                if let Some(item) = self.workspace.find_request_mut(id) {
                    item.name = name;
                }
            }
            Selection::Shortcut(id) => {
                if let Some(action) = self.actions.iter_mut().find(|item| item.id == id) {
                    action.name = name;
                    match self.storage.borrow_mut().save_action(action) {
                        Ok(()) => self.status = "Shortcut renamed.".to_owned(),
                        Err(error) => self.status = format!("Could not rename shortcut: {error}"),
                    }
                }
                return;
            }
        }
        self.context_menu_target = None;
        self.persist_workspace("Item renamed.");
    }

    fn duplicate_selection(&mut self, selection: Selection) {
        match selection {
            Selection::Request(id) => {
                let Some(mut request) = self.workspace.find_request(id).cloned() else {
                    return;
                };
                let Some((collection_id, parent_id)) = find_request_parent(&self.workspace, id)
                else {
                    return;
                };
                regenerate_request_id(&mut request);
                let siblings = sibling_names(&self.workspace, collection_id, parent_id);
                request.name = unique_name(
                    &format!("{} copy", request.name),
                    siblings.iter().map(String::as_str),
                );
                let new_id = request.id;
                if append_entry(
                    &mut self.workspace,
                    collection_id,
                    parent_id,
                    CollectionEntry::Request(Box::new(request)),
                ) {
                    self.select(Selection::Request(new_id));
                    self.persist_workspace("Request duplicated.");
                }
            }
            Selection::Folder(id) => {
                let Some(mut folder) = self.workspace.find_folder(id).cloned() else {
                    return;
                };
                let Some((collection_id, parent_id)) = find_folder_location(&self.workspace, id)
                else {
                    return;
                };
                regenerate_folder_ids(&mut folder);
                let siblings = folder_names_by_parent(&self.workspace, collection_id, parent_id);
                folder.name = unique_name(
                    &format!("{} copy", folder.name),
                    siblings.iter().map(String::as_str),
                );
                let new_id = folder.id;
                if append_entry(
                    &mut self.workspace,
                    collection_id,
                    parent_id,
                    CollectionEntry::Folder(folder),
                ) {
                    self.select(Selection::Folder(new_id));
                    self.persist_workspace("Folder duplicated.");
                }
            }
            Selection::Collection(id) => {
                let Some(mut collection) = self.workspace.find_collection(id).cloned() else {
                    return;
                };
                regenerate_collection_ids(&mut collection);
                collection.name = unique_name(
                    &format!("{} copy", collection.name),
                    self.workspace
                        .collections
                        .iter()
                        .map(|item| item.name.as_str()),
                );
                let new_id = collection.id;
                self.workspace.collections.push(collection);
                self.select(Selection::Collection(new_id));
                self.persist_workspace("Collection duplicated.");
            }
            Selection::Shortcut(id) => {
                let Some(mut action) = self.actions.iter().find(|item| item.id == id).cloned()
                else {
                    return;
                };
                action.id = Uuid::new_v4();
                action.name = unique_name(
                    &format!("{} copy", action.name),
                    self.actions.iter().map(|item| item.name.as_str()),
                );
                if let Some(config) = action.trigger.config.as_object_mut() {
                    config.remove("hotkey");
                }
                let save_result = { self.storage.borrow_mut().save_action(&action) };
                match save_result {
                    Ok(()) => {
                        let new_id = action.id;
                        self.actions.push(action);
                        self.actions.sort_by_key(|item| item.name.to_lowercase());
                        self.select(Selection::Shortcut(new_id));
                        self.status =
                            "Shortcut duplicated. Assign a different key combination to run it."
                                .to_owned();
                    }
                    Err(error) => self.status = format!("Could not duplicate shortcut: {error}"),
                }
            }
            Selection::Workspace => {
                self.status = "Duplicate a collection or an item inside it.".to_owned()
            }
        }
        self.context_menu_target = None;
    }

    fn drop_entry_on(&mut self, target: Selection) {
        let Some(entry_id) = self.dragging_entry.take() else {
            return;
        };
        self.drag_generation = self.drag_generation.wrapping_add(1);
        let local_y = self
            .drag_hover_target
            .take()
            .filter(|(selection, _)| *selection == target)
            .map_or(TREE_ROW_HEIGHT / 2.0, |(_, y)| y);
        let selected_entry = if self.workspace.find_folder(entry_id).is_some() {
            Selection::Folder(entry_id)
        } else {
            Selection::Request(entry_id)
        };
        if selected_entry == target {
            self.status = "Drop the item on another item to move it.".to_owned();
            return;
        }
        let target_entry_id = match target {
            Selection::Folder(id) | Selection::Request(id) => Some(id),
            Selection::Collection(_) => None,
            Selection::Workspace | Selection::Shortcut(_) => None,
        };
        if target_entry_id == Some(entry_id) {
            self.status = "Drop the item on another item to move it.".to_owned();
            return;
        }
        let position = drop_position_for(target, local_y);
        let is_folder = matches!(selected_entry, Selection::Folder(_));
        let (moved, description) = match (target, position) {
            (Selection::Collection(collection_id), _) => (
                self.move_entry_into(entry_id, collection_id, None),
                if is_folder {
                    "Folder moved to the collection."
                } else {
                    "Request moved to the collection."
                },
            ),
            (Selection::Folder(folder_id), DropPosition::Inside) => {
                let destination_collection =
                    find_folder_location(&self.workspace, folder_id).map(|(id, _)| id);
                match destination_collection {
                    Some(collection_id) => (
                        self.move_entry_into(entry_id, collection_id, Some(folder_id)),
                        if is_folder {
                            "Folder moved inside the folder."
                        } else {
                            "Request moved inside the folder."
                        },
                    ),
                    None => (false, "The destination folder no longer exists."),
                }
            }
            (Selection::Folder(folder_id), position) => (
                self.workspace.move_entry_before_after(
                    entry_id,
                    folder_id,
                    position == DropPosition::After,
                ),
                if is_folder {
                    "Folder reordered."
                } else {
                    "Request reordered."
                },
            ),
            (Selection::Request(request_id), position) => (
                self.workspace.move_entry_before_after(
                    entry_id,
                    request_id,
                    position == DropPosition::After,
                ),
                if is_folder {
                    "Folder reordered."
                } else {
                    "Request reordered."
                },
            ),
            _ => (false, "Drop the item on a request, folder, or collection."),
        };
        if moved {
            self.select(selected_entry);
            self.persist_workspace(description);
        } else {
            self.status = if is_folder && matches!(target, Selection::Folder(_)) {
                "Could not move the folder there. A folder cannot be placed inside itself or its subfolders."
                    .to_owned()
            } else {
                "The item is already there, or the destination is no longer available.".to_owned()
            };
        }
    }

    fn move_entry_into(
        &mut self,
        entry_id: Uuid,
        collection_id: Uuid,
        folder_id: Option<Uuid>,
    ) -> bool {
        if self.workspace.entry_parent(entry_id) == Some((collection_id, folder_id)) {
            return false;
        }
        if self.workspace.find_folder(entry_id).is_some() {
            self.workspace
                .move_folder(entry_id, collection_id, folder_id)
        } else {
            self.workspace
                .move_request(entry_id, collection_id, folder_id)
        }
    }

    fn entry_label(&self, id: Uuid) -> String {
        if let Some(request) = self.workspace.find_request(id) {
            format!("{} {}", request.method, request.name)
        } else if let Some(folder) = self.workspace.find_folder(id) {
            folder.name.clone()
        } else {
            "item".to_owned()
        }
    }

    fn begin_request_shortcut(&mut self) {
        self.begin_request_shortcut_with_input(ShortcutInputKind::TextFile);
    }

    fn begin_request_shortcut_task(&mut self) -> Task<Message> {
        self.begin_request_shortcut();
        Task::none()
    }

    fn begin_request_shortcut_with_input(&mut self, input_kind: ShortcutInputKind) {
        self.shortcut_editing_id = None;
        self.shortcut_form_open = true;
        self.shortcut_input_kind = input_kind;
        self.shortcut_file_path.clear();
        self.shortcut_capture_active = false;
        self.shortcut_hotkey_feedback.clear();
        self.shortcut_show_advanced = false;
        self.shortcut_hold_to_record = true;
        self.shortcut_preprocess_trim = false;
        self.shortcut_preprocess_uppercase = false;
        self.shortcut_preprocess_strip_html = false;
        self.shortcut_preprocess_base64 = false;
        self.shortcut_output_copy = true;
        self.shortcut_output_notify = false;
        self.shortcut_output_save.clear();
        self.shortcut_hotkey.clear();
        self.shortcut_request_id = match self.selection {
            Selection::Request(id) => Some(id),
            _ => None,
        };
        self.shortcut_json_pointer = self
            .shortcut_request_id
            .and_then(|id| self.workspace.find_request(id))
            .and_then(|request| request.json_pointer.clone())
            .unwrap_or_default();
        self.shortcut_name = self
            .shortcut_request_id
            .and_then(|id| self.workspace.find_request(id))
            .map(|request| format!("{} shortcut", request.name))
            .unwrap_or_else(|| "New shortcut".to_owned());
        self.shortcut_picker_open = false;
        self.section = AppSection::Shortcuts;
        self.status =
            "Choose the API request, then click the key button and press a combination.".to_owned();
    }

    fn load_request_shortcut(&mut self, id: Uuid) {
        let Some(action) = self.actions.iter().find(|action| action.id == id) else {
            return;
        };
        let request_id = request_id_from_shortcut(action);
        self.shortcut_editing_id = request_id.map(|_| id);
        self.shortcut_form_open = request_id.is_some();
        self.shortcut_name = action.name.clone();
        self.shortcut_input_kind = ShortcutInputKind::from_provider_kind(&action.input.kind);
        self.shortcut_file_path = action
            .input
            .config
            .get("file_path")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        self.shortcut_hold_to_record = action_hold_to_record(action);
        self.shortcut_hotkey = action
            .trigger
            .config
            .get("hotkey")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        self.shortcut_capture_active = false;
        self.shortcut_hotkey_feedback.clear();
        self.shortcut_show_advanced = false;
        self.shortcut_request_id = request_id;
        self.shortcut_json_pointer = request_id
            .and_then(|id| self.workspace.find_request(id))
            .and_then(|request| request.json_pointer.clone())
            .unwrap_or_default();
        self.shortcut_picker_open = false;
        self.shortcut_preprocess_trim = action.preprocessing.iter().any(|step| step.kind == "trim");
        self.shortcut_preprocess_uppercase = action
            .preprocessing
            .iter()
            .any(|step| step.kind == "uppercase");
        self.shortcut_preprocess_strip_html = action
            .preprocessing
            .iter()
            .any(|step| step.kind == "strip_html");
        self.shortcut_preprocess_base64 = action
            .preprocessing
            .iter()
            .any(|step| step.kind == "base64_encode");
        self.shortcut_output_copy = is_audio_input_kind(&action.input.kind)
            || action
                .outputs
                .iter()
                .any(|output| output.kind == "copy_to_clipboard");
        self.shortcut_output_notify = action.outputs.iter().any(|output| output.kind == "notify");
        self.shortcut_output_save = action
            .outputs
            .iter()
            .find(|output| output.kind == "save_file")
            .and_then(|output| output.config.get("path"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();
    }

    /// Returns the reasons why the shortcut form cannot be saved yet, in the
    /// same order as the numbered steps. Used for the inline checklist so the
    /// user never has to guess why the save button does nothing.
    fn shortcut_form_issues(&self) -> Vec<String> {
        let mut issues = Vec::new();
        let request_missing = match self.shortcut_request_id {
            Some(id) => self.workspace.find_request(id).is_none(),
            None => true,
        };
        if request_missing {
            issues.push("Step 2: choose the request that will receive the capture.".to_owned());
        } else if let Some(issue) = self
            .shortcut_request_id
            .and_then(|id| self.workspace.find_request(id))
            .and_then(|request| request.variables.iter().find_map(variable_issue))
        {
            issues.push(format!("Step 2: fix the request variables — {issue}"));
        }
        if self.shortcut_name.trim().is_empty() {
            issues.push("Step 3: give the shortcut a name.".to_owned());
        }
        let hotkey = self.shortcut_hotkey.trim();
        if hotkey.is_empty() {
            issues.push("Step 3: enter a shortcut such as Ctrl+Alt+R or Ctrl+Space.".to_owned());
        } else if let Err(error) = hotkeys::gnome_binding(hotkey) {
            issues.push(format!("Step 3: {error}"));
        } else if shortcut_hotkey_conflict(hotkey, self.shortcut_editing_id, &self.actions) {
            issues.push(
                "Step 3: that combination is already used by Thandy or another shortcut. Capture a different one."
                    .to_owned(),
            );
        }
        issues
    }

    fn save_request_shortcut(&mut self) {
        let name = self.shortcut_name.trim().to_owned();
        let hotkey = self.shortcut_hotkey.trim();
        let Some(request_id) = self.shortcut_request_id else {
            self.status = "Choose a request before saving this shortcut.".to_owned();
            return;
        };
        let Some(mut request) = self.workspace.find_request(request_id).cloned() else {
            self.status = "The selected request no longer exists.".to_owned();
            return;
        };
        request.json_pointer =
            thandy_action_core::normalize_json_pointer(&self.shortcut_json_pointer);
        if name.is_empty() {
            self.status = "Enter a name for this shortcut.".to_owned();
            return;
        }
        if hotkey.is_empty() {
            self.status = "Record a keyboard shortcut before saving.".to_owned();
            return;
        }
        let hotkey = match hotkeys::normalize_shortcut(hotkey) {
            Ok(hotkey) => hotkey,
            Err(error) => {
                self.status = format!("That keyboard shortcut is not supported: {error}");
                return;
            }
        };
        if shortcut_hotkey_conflict(&hotkey, self.shortcut_editing_id, &self.actions) {
            self.status =
                "That key combination is already assigned. Choose another one.".to_owned();
            return;
        }
        if let Some(conflict) = hotkeys::gnome_shortcut_conflict(self.shortcut_editing_id, &hotkey)
        {
            self.shortcut_hotkey_feedback.clone_from(&conflict);
            self.status = conflict;
            return;
        }
        let mut action = self
            .shortcut_editing_id
            .and_then(|id| self.actions.iter().find(|action| action.id == id).cloned())
            .unwrap_or_else(|| ActionDefinition::new(&name));
        action.name = name;
        action.description = request.description.clone();
        action.category = "Shortcut".to_owned();
        action.enabled = true;
        action.trigger = ProviderConfig {
            kind: "global_shortcut".to_owned(),
            config: json!({"hotkey": hotkey.clone()}),
        };
        action.input = ProviderConfig {
            kind: self.shortcut_input_kind.provider_kind().to_owned(),
            config: shortcut_input_config(&self.shortcut_file_path, self.shortcut_hold_to_record),
        };
        action.execution = ProviderConfig::new("http_request");
        let (preprocessing, outputs) = shortcut_pipeline(ShortcutPipelineOptions {
            trim: self.shortcut_preprocess_trim,
            uppercase: self.shortcut_preprocess_uppercase,
            strip_html: self.shortcut_preprocess_strip_html,
            base64: self.shortcut_preprocess_base64,
            copy: self.shortcut_output_copy
                || is_audio_input_kind(self.shortcut_input_kind.provider_kind()),
            notify: self.shortcut_output_notify,
            save_path: &self.shortcut_output_save,
        });
        action.preprocessing = preprocessing;
        action.outputs = outputs;
        action.platform.insert(
            "request_snapshot".to_owned(),
            match serde_json::to_value(&request) {
                Ok(value) => value,
                Err(error) => {
                    self.status = format!("Could not save the shortcut request: {error}");
                    return;
                }
            },
        );
        action
            .platform
            .insert("request_id".to_owned(), json!(request.id.to_string()));
        let save_result = { self.storage.borrow_mut().save_action(&action) };
        match save_result {
            Ok(()) => {
                let id = action.id;
                let shortcut_setup = desktop_integration::install_action_launcher(id)
                    .and_then(|_| hotkeys::configure_action_shortcut(id, &action.name, &hotkey));
                if let Some(existing) = self.actions.iter_mut().find(|item| item.id == id) {
                    *existing = action;
                } else {
                    self.actions.push(action);
                }
                self.actions.sort_by_key(|item| item.name.to_lowercase());
                self.shortcut_editing_id = Some(id);
                self.shortcut_hotkey = hotkey.clone();
                self.shortcut_hotkey_feedback.clear();
                let json_pointer = request.json_pointer.clone();
                self.shortcut_json_pointer = json_pointer.clone().unwrap_or_default();
                if let Some(saved) = self.workspace.find_request_mut(request_id) {
                    saved.json_pointer = json_pointer;
                }
                self.persist_workspace("Shortcut and response filter saved.");
                self.select(Selection::Shortcut(id));
                self.status = match shortcut_setup {
                    Ok(()) => format!("Shortcut saved. Press {hotkey} to run it."),
                    Err(error) => {
                        format!("Shortcut saved, but Thandy could not register {hotkey}: {error}")
                    }
                };
            }
            Err(error) => self.status = format!("Could not save shortcut: {error}"),
        }
    }

    fn handle_run_action(&mut self, id: Uuid) -> Task<Message> {
        let action = self.actions.iter().find(|action| action.id == id).cloned();
        if let Some(action) = &action
            && action_starts_hold_recording(action)
        {
            return self.trigger_hold_recording(action);
        }
        let run = self.run_request_shortcut(id);
        // Input capture kinds either open their own dedicated window
        // (screenshot, audio, text/file) or run directly from the current
        // selection/clipboard. Only shortcuts that need the main UI to show a
        // result or an error should raise it.
        let raises_main_window = action
            .as_ref()
            .is_none_or(|action| !shortcut_input_uses_own_surface(&action.input.kind));
        if raises_main_window {
            let show = self.open_main_window();
            Task::batch([show, run])
        } else {
            run
        }
    }

    fn notify_background(&self, title: &str, body: &str) {
        let _ = outputs::execute(
            &[thandy_action_engine::OutputAction::Notify {
                title: title.to_owned(),
                body: body.to_owned(),
            }],
            &self.data_dir,
        );
    }

    fn trigger_hold_recording(&mut self, action: &ActionDefinition) -> Task<Message> {
        if let Some(hold) = self.hold_recording.as_ref() {
            if hold.action_id != action.id || hold.phase != HoldPhase::Recording {
                return Task::none();
            }
            if hold.toggle_mode() {
                return self.stop_hold_recording();
            }
            if let Some(hold) = self.hold_recording.as_mut() {
                hold.last_trigger = Instant::now();
                hold.saw_repeat = true;
            }
            return Task::none();
        }
        if self.active_cancellation.is_some() {
            self.notify_background(
                &action.name,
                "Another Thandy request is still running. Try again when it finishes.",
            );
            return Task::none();
        }
        if self.recorder.is_some() {
            self.notify_background(
                &action.name,
                "The audio window is already recording. Finish it before using the hold shortcut.",
            );
            return Task::none();
        }
        let repeat = hotkeys::keyboard_repeat_settings();
        match recorder::Recorder::start() {
            Ok(recorder) => {
                let id = self.next_hold_id;
                self.next_hold_id += 1;
                let hotkey = action
                    .trigger
                    .config
                    .get("hotkey")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("the shortcut");
                self.hold_recording = Some(HoldRecording {
                    id,
                    action_id: action.id,
                    phase: HoldPhase::Recording,
                    recorder: Some(recorder),
                    last_trigger: Instant::now(),
                    saw_repeat: false,
                    repeat,
                });
                self.status = if repeat.enabled {
                    format!("Recording. Release {hotkey} to send to {}.", action.name)
                } else {
                    format!(
                        "Recording. Press {hotkey} again to send to {}.",
                        action.name
                    )
                };
                Task::none()
            }
            Err(error) => {
                self.status = format!("Could not start background recording: {error}");
                self.notify_background(
                    &action.name,
                    &format!("Could not start recording: {error}"),
                );
                Task::none()
            }
        }
    }

    fn stop_hold_recording(&mut self) -> Task<Message> {
        let Some(hold) = self.hold_recording.as_mut() else {
            return Task::none();
        };
        if hold.phase != HoldPhase::Recording {
            return Task::none();
        }
        let Some(recorder) = hold.recorder.take() else {
            return Task::none();
        };
        let id = hold.id;
        hold.phase = HoldPhase::Finalizing;
        self.status = "Finishing recording…".to_owned();
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || recorder.stop())
                    .await
                    .map_err(|error| error.to_string())?
            },
            move |result| Message::HoldRecordingFinished(id, result),
        )
    }

    fn finish_hold_recording(&mut self, id: u64, result: Result<PathBuf, String>) -> Task<Message> {
        let matching = self
            .hold_recording
            .as_ref()
            .is_some_and(|hold| hold.id == id && hold.phase == HoldPhase::Finalizing);
        if !matching {
            if let Ok(path) = result {
                let _ = fs::remove_file(path);
            }
            return Task::none();
        }
        let action = self
            .hold_recording
            .as_ref()
            .and_then(|hold| {
                self.actions
                    .iter()
                    .find(|action| action.id == hold.action_id)
            })
            .cloned();
        let Some(action) = action else {
            self.hold_recording = None;
            if let Ok(path) = result {
                let _ = fs::remove_file(path);
            }
            return Task::none();
        };
        match result {
            Err(error) => {
                self.hold_recording = None;
                self.status = format!("Recording failed: {error}");
                self.notify_background(
                    &action.name,
                    &format!("Could not finish recording: {error}"),
                );
                Task::none()
            }
            Ok(path) => {
                let Some(request_id) = request_id_from_shortcut(&action) else {
                    self.hold_recording = None;
                    let _ = fs::remove_file(path);
                    self.notify_background(
                        &action.name,
                        "This shortcut is not linked to a saved request anymore.",
                    );
                    return Task::none();
                };
                if self.workspace.find_request(request_id).is_none() {
                    self.hold_recording = None;
                    let _ = fs::remove_file(path);
                    self.notify_background(
                        &action.name,
                        "The linked API request is missing from this workspace.",
                    );
                    return Task::none();
                }
                if self.active_cancellation.is_some() {
                    self.hold_recording = None;
                    let _ = fs::remove_file(path);
                    self.notify_background(
                        &action.name,
                        "Another Thandy request is still running. The recording was discarded.",
                    );
                    return Task::none();
                }
                if let Some(hold) = self.hold_recording.as_mut() {
                    hold.phase = HoldPhase::Sending;
                }
                self.temporary_upload_files.push(path.clone());
                let run = self.launch_shortcut_request(
                    action.id,
                    action.name.clone(),
                    request_id,
                    vec![path.clone()],
                    None,
                );
                if self.active_cancellation.is_none() {
                    self.hold_recording = None;
                    self.temporary_upload_files.retain(|file| file != &path);
                    let _ = fs::remove_file(&path);
                    let message = self.status.clone();
                    self.notify_background(&action.name, &message);
                    return Task::none();
                }
                run
            }
        }
    }

    fn run_request_shortcut(&mut self, id: Uuid) -> Task<Message> {
        let Some(action) = self.actions.iter().find(|action| action.id == id).cloned() else {
            self.status = "This shortcut no longer exists.".to_owned();
            return Task::none();
        };
        let Some(request_id) = request_id_from_shortcut(&action) else {
            self.status = "This shortcut is not linked to a saved request.".to_owned();
            return Task::none();
        };
        if self.workspace.find_request(request_id).is_none() {
            self.status = "The linked API request is missing from this workspace.".to_owned();
            return Task::none();
        }
        let file_path = action
            .input
            .config
            .get("file_path")
            .and_then(serde_json::Value::as_str)
            .filter(|path| !path.trim().is_empty());
        let Some(file_path) = file_path else {
            return match action.input.kind.as_str() {
                "text_file" | "api_request" => self.open_shortcut_input_window(id),
                "clipboard" => match read_system_clipboard() {
                    Ok(text) if !text.trim().is_empty() => self.launch_shortcut_request(
                        action.id,
                        action.name.clone(),
                        request_id,
                        Vec::new(),
                        Some(text),
                    ),
                    Ok(_) => {
                        self.status = "The clipboard is empty.".to_owned();
                        Task::none()
                    }
                    Err(error) => {
                        self.status = format!("Could not read the clipboard: {error}");
                        Task::none()
                    }
                },
                "selected_file" => match read_selected_file() {
                    Ok(path) => self.launch_shortcut_request(
                        action.id,
                        action.name.clone(),
                        request_id,
                        vec![path],
                        None,
                    ),
                    Err(error) => {
                        self.status = error;
                        Task::none()
                    }
                },
                "selected_text" => match read_primary_selection() {
                    Ok(text) if !text.trim().is_empty() => self.launch_shortcut_request(
                        action.id,
                        action.name.clone(),
                        request_id,
                        Vec::new(),
                        Some(text),
                    ),
                    Ok(_) => {
                        self.status =
                            "No primary selection was found. Select text in another app first."
                                .to_owned();
                        Task::none()
                    }
                    Err(error) => {
                        self.status = format!("Could not read the selected text: {error}");
                        Task::none()
                    }
                },
                "screenshot" => {
                    Task::perform(screenshot_portal::capture_interactive(), move |result| {
                        Message::ScreenshotCaptured(id, result)
                    })
                }
                "audio_recording" | "audio" => self.open_shortcut_input_window(id),
                _ => {
                    self.status = format!(
                        "{} input is not supported by this shortcut yet.",
                        shortcut_input_label(&action.input.kind)
                    );
                    Task::none()
                }
            };
        };
        self.launch_shortcut_request(
            action.id,
            action.name.clone(),
            request_id,
            vec![PathBuf::from(file_path)],
            None,
        )
    }

    fn launch_shortcut_request(
        &mut self,
        action_id: Uuid,
        action_name: String,
        request_id: Uuid,
        files: Vec<PathBuf>,
        text: Option<String>,
    ) -> Task<Message> {
        if self.active_cancellation.is_some() {
            self.status =
                "A request is already running. Wait for it to finish, then try again.".to_owned();
            return Task::none();
        }
        self.shortcut_upload_files = files;
        self.shortcut_upload_text = text;
        self.launch_action = Some((action_id, action_name));
        self.section = AppSection::Api;
        self.select(Selection::Request(request_id));
        self.run_request()
    }

    fn shortcut_input_is_audio(&self) -> bool {
        self.actions.iter().any(|action| {
            Some(action.id) == self.shortcut_input_action_id
                && matches!(action.input.kind.as_str(), "audio_recording" | "audio")
        })
    }

    fn submit_shortcut_input(&mut self) -> Task<Message> {
        let audio = self.shortcut_input_is_audio();
        if audio
            && (self.audio_feedback.busy() || self.audio_feedback.sent() || self.recorder.is_some())
        {
            return Task::none();
        }
        let already_running = self.active_cancellation.is_some();
        let run = self.send_shortcut_input();
        if already_running || self.active_cancellation.is_none() {
            if audio {
                self.audio_feedback = AudioFeedback::Error(self.status.clone());
            }
            return run;
        }
        if audio {
            self.audio_feedback = AudioFeedback::Sending;
            return run;
        }
        if let Some(path) = self.shortcut_screenshot_preview.take() {
            self.temporary_upload_files.push(path);
        }
        let close = self
            .shortcut_input_window_id
            .map(|id| self.close_window(id))
            .unwrap_or_else(Task::none);
        Task::batch([run, close])
    }

    fn send_shortcut_input(&mut self) -> Task<Message> {
        let Some(action_id) = self.shortcut_input_action_id else {
            self.status = "This shortcut input window is no longer active.".to_owned();
            return Task::none();
        };
        let Some(request_id) = self
            .actions
            .iter()
            .find(|action| action.id == action_id)
            .and_then(request_id_from_shortcut)
        else {
            self.status = "This shortcut is not linked to a saved API request.".to_owned();
            return Task::none();
        };
        let text = self.shortcut_input_editor.text();
        let action_kind = self
            .actions
            .iter()
            .find(|action| action.id == action_id)
            .map(|action| action.input.kind.as_str())
            .unwrap_or("text_file");
        let mut input_files = self.shortcut_input_files.clone();
        if action_kind == "screenshot"
            && let Some(path) = self.shortcut_screenshot_preview.clone()
        {
            input_files.insert(0, path);
        }
        let text_is_relevant = action_kind == "text_file" || action_kind == "api_request";
        if input_files.is_empty() && (!text_is_relevant || text.trim().is_empty()) {
            self.status = "Enter text or attach at least one file.".to_owned();
            return Task::none();
        }

        let action_name = self
            .actions
            .iter()
            .find(|action| action.id == action_id)
            .map(|action| action.name.clone())
            .unwrap_or_else(|| "Shortcut".to_owned());
        self.launch_shortcut_request(
            action_id,
            action_name,
            request_id,
            input_files,
            (text_is_relevant && !text.trim().is_empty()).then_some(text),
        )
    }

    fn reset_screenshot_editor(&mut self) -> Result<(), String> {
        let original = self
            .shortcut_screenshot_original
            .clone()
            .ok_or_else(|| "No screenshot is open in the editor.".to_owned())?;
        if let Some(previous) = self.shortcut_screenshot_preview.take() {
            let _ = fs::remove_file(previous);
        }
        let base = render_screenshot_base(
            &original,
            self.shortcut_screenshot_background,
            self.shortcut_screenshot_frame,
        )?;
        self.screenshot_editor = Some(screenshot_editor::ScreenshotEditor::from_image(base));
        self.shortcut_screenshot_preview = Some(screenshot_preview_path()?);
        self.sync_screenshot_preview()
    }

    /// Rebuilds the background composition from the untouched capture while
    /// keeping the drawings the user already added on top of it. `shift` moves
    /// the annotations when the content itself moves (window header toggle).
    fn rebuild_screenshot_base(&mut self, shift: (f32, f32)) -> Result<(), String> {
        let original = self
            .shortcut_screenshot_original
            .clone()
            .ok_or_else(|| "No screenshot is open in the editor.".to_owned())?;
        let base = render_screenshot_base(
            &original,
            self.shortcut_screenshot_background,
            self.shortcut_screenshot_frame,
        )?;
        if let Some(editor) = self.screenshot_editor.as_mut() {
            editor.replace_base(base);
            if shift != (0.0, 0.0) {
                editor.translate_shapes(shift.0, shift.1);
            }
        } else {
            self.screenshot_editor = Some(screenshot_editor::ScreenshotEditor::from_image(base));
        }
        if self.shortcut_screenshot_preview.is_none() {
            self.shortcut_screenshot_preview = Some(screenshot_preview_path()?);
        }
        self.sync_screenshot_preview()
    }

    /// Writes the current composition to the upload file and refreshes the
    /// in-memory handle so the preview repaints without decoding the PNG again.
    fn sync_screenshot_preview(&mut self) -> Result<(), String> {
        let (path, image) = {
            let editor = self
                .screenshot_editor
                .as_ref()
                .ok_or_else(|| "There is no screenshot to edit.".to_owned())?;
            let path = self
                .shortcut_screenshot_preview
                .as_ref()
                .ok_or_else(|| "The screenshot preview file is missing.".to_owned())?
                .clone();
            editor.save_png_to(&path)?;
            (path, editor.render())
        };
        let _ = path;
        let (width, height) = image.dimensions();
        self.screenshot_preview_handle = Some(iced::widget::image::Handle::from_rgba(
            width,
            height,
            image.as_raw().clone(),
        ));
        self.screenshot_clipboard_status = self.publish_screenshot_to_clipboard(&image);
        Ok(())
    }

    /// Mirrors the composed screenshot to the system clipboard and records it
    /// in clipboard history. Editing updates the same history entry instead of
    /// adding a new row for every stroke.
    fn publish_screenshot_to_clipboard(&mut self, image: &image::RgbaImage) -> String {
        let (width, height) = image.dimensions();
        let png = match clipboard_monitor::encode_png(image) {
            Ok(png) => png,
            Err(error) => return format!("Could not encode screenshot for clipboard: {error}"),
        };
        let replacement = self.screenshot_clipboard_key.clone();
        let key = self.record_clipboard_image(png, width, height, replacement);
        self.screenshot_clipboard_key = key;
        if !self.system_clipboard_enabled {
            return format!(
                "Screenshot stored in clipboard history ({}×{}).",
                width, height
            );
        }
        match set_system_clipboard_image(image) {
            Ok(()) => format!(
                "Screenshot copied to clipboard and history ({}×{}).",
                width, height
            ),
            Err(error) => {
                format!("Screenshot saved to clipboard history, but clipboard copy failed: {error}")
            }
        }
    }

    fn screenshot_image_rect(&self) -> iced::Rectangle {
        let image = self
            .screenshot_editor
            .as_ref()
            .map(|editor| editor.dimensions())
            .unwrap_or((1, 1));
        fit_image_rect(self.screenshot_canvas_size, image)
    }

    fn screenshot_image_point(&self, position: iced::Point) -> Option<(f32, f32)> {
        let rect = self.screenshot_image_rect();
        if !rect.contains(position) {
            return None;
        }
        let (width, height) = self
            .screenshot_editor
            .as_ref()
            .map(|editor| editor.dimensions())
            .unwrap_or((1, 1));
        let scale = rect.width / width.max(1) as f32;
        Some((
            ((position.x - rect.x) / scale).clamp(0.0, width.saturating_sub(1) as f32),
            ((position.y - rect.y) / scale).clamp(0.0, height.saturating_sub(1) as f32),
        ))
    }

    fn screenshot_clamped_point(&self, position: iced::Point) -> (f32, f32) {
        let rect = self.screenshot_image_rect();
        let (width, height) = self
            .screenshot_editor
            .as_ref()
            .map(|editor| editor.dimensions())
            .unwrap_or((1, 1));
        let scale = rect.width / width.max(1) as f32;
        (
            ((position.x - rect.x) / scale).clamp(0.0, width.saturating_sub(1) as f32),
            ((position.y - rect.y) / scale).clamp(0.0, height.saturating_sub(1) as f32),
        )
    }

    /// Live preview: composes committed shapes plus the shape still being
    /// dragged, without touching the upload file until the drag ends.
    fn refresh_screenshot_handle_with_draft(&mut self) {
        let Some(editor) = self.screenshot_editor.as_ref() else {
            return;
        };
        let mut image = editor.render();
        if let Some(drag) = self.screenshot_drag.as_ref()
            && let Some(shape) = screenshot_drag_shape(
                self.screenshot_tool,
                self.screenshot_color,
                self.screenshot_thickness,
                drag,
            )
        {
            screenshot_editor::draw_shape_on(&mut image, &shape);
        }
        let (width, height) = image.dimensions();
        self.screenshot_preview_handle = Some(iced::widget::image::Handle::from_rgba(
            width,
            height,
            image.into_raw(),
        ));
    }

    fn create_named_item(&mut self, kind: CreateKind, name: &str) {
        let selection = match kind {
            CreateKind::Workspace => {
                let mut workspace = ApiWorkspace::new(name);
                workspace.add_collection("My APIs");
                self.workspace = workspace.clone();
                self.workspaces.push(workspace);
                self.edit_environment_scope = false;
                Selection::Workspace
            }
            CreateKind::Environment => {
                let id = self.workspace.add_environment(name);
                self.workspace.active_environment = Some(id);
                self.edit_environment_scope = true;
                Selection::Workspace
            }
            CreateKind::Collection => Selection::Collection(self.workspace.add_collection(name)),
            CreateKind::Folder | CreateKind::Request => {
                let (collection_id, parent) = self.folder_target();
                let collection_id = if self.workspace.collections.is_empty() {
                    self.workspace.add_collection("My APIs")
                } else {
                    collection_id
                };
                let selection =
                    self.workspace
                        .find_collection_mut(collection_id)
                        .and_then(|collection| match kind {
                            CreateKind::Folder => {
                                collection.add_folder(parent, name).map(Selection::Folder)
                            }
                            _ => collection.add_request(parent, name).map(Selection::Request),
                        });
                let Some(selection) = selection else {
                    self.status =
                        "Could not create the item. Choose a collection or folder.".to_owned();
                    return;
                };
                if matches!(selection, Selection::Request(_)) {
                    self.tab = EditorTab::Params;
                }
                selection
            }
            CreateKind::Webhook => {
                self.create_webhook(name);
                return;
            }
        };
        self.select(selection);
        let status = match kind {
            CreateKind::Environment => "Environment created. Add its variables here.",
            CreateKind::Workspace => "Workspace created.",
            CreateKind::Collection => "Collection created.",
            CreateKind::Folder => "Folder created.",
            CreateKind::Request => "Request created.",
            CreateKind::Webhook => unreachable!(),
        };
        self.persist_workspace(status);
    }

    fn create_webhook(&mut self, name: &str) {
        self.edit_histories
            .remove(&EditableTarget::WebhookResponseBody);
        let endpoint = WebhookEndpoint::new(name);
        let id = endpoint.id;
        self.webhooks.push(endpoint);
        self.selected_webhook_id = Some(id);
        self.selected_webhook_request = None;
        self.load_selected_webhook();
        self.persist_webhooks("Webhook created. Set the response and start its 4-hour URL.");
    }

    fn select_webhook(&mut self, id: Uuid) {
        if self.webhooks.iter().any(|webhook| webhook.id == id) {
            self.edit_histories
                .remove(&EditableTarget::WebhookResponseBody);
            self.selected_webhook_id = Some(id);
            self.selected_webhook_request = None;
            self.load_selected_webhook();
        }
    }

    fn load_selected_webhook(&mut self) {
        let Some(webhook) = self.selected_webhook().cloned() else {
            return;
        };
        self.webhook_name = webhook.name.clone();
        self.webhook_duration = webhook.duration_hours.to_string();
        self.webhook_status = webhook.response_status.to_string();
        self.webhook_content_type = webhook.response_content_type.clone();
        self.webhook_body_editor = text_editor::Content::with_text(&webhook.response_body);
    }

    fn selected_webhook(&self) -> Option<&WebhookEndpoint> {
        let id = self.selected_webhook_id?;
        self.webhooks.iter().find(|webhook| webhook.id == id)
    }

    fn selected_webhook_mut(&mut self) -> Option<&mut WebhookEndpoint> {
        let id = self.selected_webhook_id?;
        self.webhooks.iter_mut().find(|webhook| webhook.id == id)
    }

    fn persist_webhooks(&mut self, message: &str) {
        if let Some(service) = &self.webhook_service {
            service.update_endpoints(&self.webhooks);
        }
        self.status = match self
            .storage
            .borrow_mut()
            .set_setting(WEBHOOKS_SETTING, &self.webhooks)
        {
            Ok(()) => message.to_owned(),
            Err(error) => format!("Could not save webhooks: {error}"),
        };
    }

    fn ensure_webhook_service(&mut self) -> Result<(), String> {
        if self.webhook_service.is_none() {
            self.webhook_service = Some(WebhookService::start(
                self.webhook_retention,
                self.webhook_requests.clone(),
            )?);
        }
        if let Some(service) = &self.webhook_service {
            service.update_endpoints(&self.webhooks);
        }
        Ok(())
    }

    fn start_tunnel(&mut self, executable: PathBuf) {
        if self.tunnel_process.is_some() {
            return;
        }
        if let Err(error) = self.ensure_webhook_service() {
            self.status = error;
            return;
        }
        let Some(service) = &self.webhook_service else {
            return;
        };
        self.tunnel_url = None;
        match tunnel::spawn_tunnel(
            &executable,
            service.address(),
            Arc::clone(&self.tunnel_events),
        ) {
            Ok(process) => {
                self.tunnel_process = Some(process);
                self.status = "Starting the public webhook tunnel…".to_owned();
            }
            Err(error) => self.status = error,
        }
    }

    fn start_selected_webhook(&mut self) {
        let Some(id) = self.selected_webhook_id else {
            self.status = "Create a webhook before starting it.".to_owned();
            return;
        };
        let Ok(duration) = self.webhook_duration.trim().parse::<u16>() else {
            self.status = "Duration must be a whole number from 1 to 168 hours.".to_owned();
            return;
        };
        if !(1..=168).contains(&duration) {
            self.status = "Duration must be between 1 and 168 hours.".to_owned();
            return;
        }
        let now = current_epoch_seconds();
        if let Some(webhook) = self.webhooks.iter_mut().find(|webhook| webhook.id == id) {
            webhook.duration_hours = duration;
            webhook.active_until = Some(now.saturating_add(u64::from(duration) * 3_600));
        }
        if let Err(error) = self.ensure_webhook_service() {
            self.status = error;
            return;
        }
        self.persist_webhooks("Webhook activated. Starting its public URL…");
        if let Some(path) = tunnel::find_cloudflared() {
            self.start_tunnel(path);
        } else {
            self.status =
                "Webhook is active locally. Install the free tunnel helper to make it public."
                    .to_owned();
        }
    }

    fn stop_selected_webhook(&mut self) {
        if let Some(webhook) = self.selected_webhook_mut() {
            webhook.active_until = None;
        }
        self.persist_webhooks("Webhook stopped.");
        self.refresh_webhook_state();
    }

    fn delete_selected_webhook(&mut self) {
        let Some(id) = self.selected_webhook_id.take() else {
            return;
        };
        self.webhooks.retain(|webhook| webhook.id != id);
        self.webhook_requests
            .retain(|request| request.webhook_id != id);
        self.selected_webhook_request = None;
        self.selected_webhook_id = self.webhooks.first().map(|webhook| webhook.id);
        self.load_selected_webhook();
        self.persist_webhook_requests();
        self.persist_webhooks("Webhook deleted.");
        self.refresh_webhook_state();
    }

    fn resume_active_webhooks(&mut self) {
        let now = current_epoch_seconds();
        let mut expired = false;
        for webhook in &mut self.webhooks {
            if webhook.active_until.is_some_and(|until| until <= now) {
                webhook.active_until = None;
                expired = true;
            }
        }
        if expired {
            self.persist_webhooks("Expired webhooks were stopped.");
        }
        if self.webhooks.iter().any(|webhook| webhook.is_active(now)) {
            match self.ensure_webhook_service() {
                Ok(()) => {
                    if let Some(path) = tunnel::find_cloudflared() {
                        self.start_tunnel(path);
                    }
                }
                Err(error) => self.status = error,
            }
        }
    }

    fn refresh_webhook_state(&mut self) {
        let now = current_epoch_seconds();
        let mut expired = false;
        for webhook in &mut self.webhooks {
            if webhook.active_until.is_some_and(|until| until <= now) {
                webhook.active_until = None;
                expired = true;
            }
        }
        if expired {
            self.persist_webhooks("Webhook duration ended.");
        }

        if let Ok(mut events) = self.tunnel_events.lock() {
            while let Some(event) = events.pop_front() {
                match event {
                    tunnel::Event::PublicUrl(url) => {
                        self.tunnel_url = Some(url);
                        self.status = "Public webhook URL is ready.".to_owned();
                    }
                }
            }
        }
        if let Some(process) = &mut self.tunnel_process
            && matches!(process.try_wait(), Ok(Some(_)))
        {
            self.tunnel_process = None;
            self.tunnel_url = None;
            if self.webhooks.iter().any(|webhook| webhook.is_active(now)) {
                self.status =
                    "The public tunnel stopped. Reapply the webhook to start a new URL.".to_owned();
            }
        }
        if let Some(service) = &self.webhook_service {
            service.update_endpoints(&self.webhooks);
            let requests = service.requests();
            if requests != self.webhook_requests {
                self.webhook_requests = requests;
                self.trim_webhook_requests();
                self.persist_webhook_requests();
            }
        }
        if !self.webhooks.iter().any(|webhook| webhook.is_active(now)) {
            self.stop_tunnel_process();
            self.webhook_service = None;
            self.tunnel_url = None;
        }
    }

    fn stop_tunnel_process(&mut self) {
        if let Some(mut process) = self.tunnel_process.take() {
            let _ = process.kill();
            let _ = process.wait();
        }
    }

    fn trim_webhook_requests(&mut self) {
        if self.webhook_requests.len() > self.webhook_retention {
            let remove_count = self.webhook_requests.len() - self.webhook_retention;
            self.webhook_requests.drain(0..remove_count);
        }
    }

    fn persist_webhook_requests(&mut self) {
        if let Err(error) = self
            .storage
            .borrow_mut()
            .set_setting(WEBHOOK_REQUESTS_SETTING, &self.webhook_requests)
        {
            self.status = format!("Could not save webhook history: {error}");
        }
    }

    fn copy_selected_webhook_url(&mut self) {
        let Some(webhook) = self.selected_webhook() else {
            return;
        };
        let Some(base) = &self.tunnel_url else {
            self.status = "Start the public tunnel before copying the URL.".to_owned();
            return;
        };
        let url = format!("{base}/hooks/{}", webhook.id);
        match self.copy_text_to_system(&url) {
            Ok(()) => self.status = "Webhook URL copied.".to_owned(),
            Err(error) => self.status = format!("Could not copy webhook URL: {error}"),
        }
    }

    fn copy_response_to_clipboard(&mut self) -> Task<Message> {
        if self.response.is_empty() {
            self.status = "There is no response to copy yet.".to_owned();
            return Task::none();
        }
        let text = self.response.clone();
        match self.copy_text_to_system(&text) {
            Ok(()) => self.status = "Response copied to clipboard.".to_owned(),
            Err(error) => self.status = format!("Could not copy the response: {error}"),
        }
        Task::none()
    }

    /// Writes text through the persistent clipboard owner. When the system
    /// clipboard is disabled (tests/headless), records the value instead so
    /// UI and output flows still report a successful copy.
    fn copy_text_to_system(&mut self, text: &str) -> Result<(), String> {
        if self.system_clipboard_enabled {
            clipboard_writer::set_text(text)
        } else {
            self.clipboard_test_writes.push(text.to_owned());
            Ok(())
        }
    }

    /// Executes a planned output list, keeping clipboard writes on the
    /// persistent owner and capturing them in tests instead of touching the
    /// desktop clipboard.
    fn execute_output_plan(
        &mut self,
        plan: &[thandy_action_engine::OutputAction],
    ) -> outputs::OutputReport {
        if self.system_clipboard_enabled {
            outputs::execute(plan, &self.data_dir)
        } else {
            let mut captured = Vec::new();
            let report = outputs::execute_with(plan, &self.data_dir, |text| {
                captured.push(text.to_owned());
                Ok(())
            });
            self.clipboard_test_writes.extend(captured);
            report
        }
    }

    fn mark_audio_response_copied(&mut self, copied: bool) {
        if let AudioFeedback::Response { copied: state, .. } = &mut self.audio_feedback {
            *state = copied;
        }
    }

    fn record_clipboard_text(&mut self, value: String) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.record_clipboard_entry(ClipboardItem::text_item(value, now, false));
    }

    fn record_clipboard_files(&mut self, files: Vec<String>) {
        let files = files
            .into_iter()
            .filter(|path| !path.trim().is_empty())
            .collect::<Vec<_>>();
        if files.is_empty() {
            return;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.record_clipboard_entry(ClipboardItem::files_item(files, now, false));
    }

    fn record_clipboard_rich(&mut self, html: String, text: String) {
        if html.trim().is_empty() {
            return;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.record_clipboard_entry(ClipboardItem::rich_item(html, text, now, false));
    }

    fn record_clipboard_entry(&mut self, mut item: ClipboardItem) {
        let identity = item.identity();
        let favorite = self
            .clipboard_items
            .iter()
            .find(|existing| !existing.is_image() && existing.identity() == identity)
            .is_some_and(|existing| existing.favorite);
        item.favorite = favorite;
        self.last_used_clipboard_text = Some(identity.clone());
        self.clipboard_items
            .retain(|existing| existing.is_image() || existing.identity() != identity);
        self.clipboard_items.insert(0, item);
        self.clipboard_items.sort_by(|left, right| {
            right
                .favorite
                .cmp(&left.favorite)
                .then_with(|| right.copied_at.cmp(&left.copied_at))
        });
        self.trim_clipboard_history();
        self.set_clipboard_search(self.clipboard_search.clone());
        self.persist_clipboard_history();
    }

    /// Stores a PNG clipboard image, deduplicating identical images and
    /// optionally replacing the previous item produced by the screenshot
    /// editor so edits update one history entry instead of spamming the list.
    fn record_clipboard_image(
        &mut self,
        png: Vec<u8>,
        width: u32,
        height: u32,
        replacement_key: Option<String>,
    ) -> Option<String> {
        if png.is_empty() || png.len() > clipboard_monitor::MAX_IMAGE_PNG_BYTES {
            return None;
        }
        let candidate = ClipboardItem::image_item(&png, width, height, 0, false);
        let identity = candidate.identity();
        let mut favorite = false;
        let previous_last = self.last_used_clipboard_text.clone();
        let previous_selected = self.selected_clipboard_text.clone();
        self.clipboard_items.retain(|item| {
            let item_identity = item.identity();
            let matches_identity = item_identity == identity;
            let matches_replacement = replacement_key
                .as_deref()
                .is_some_and(|key| key == item_identity);
            if matches_identity || matches_replacement {
                favorite |= item.favorite;
                false
            } else {
                true
            }
        });
        self.clipboard_items.insert(
            0,
            ClipboardItem::image_item(
                &png,
                width,
                height,
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
                favorite,
            ),
        );
        self.last_used_clipboard_text = Some(identity.clone());
        if previous_selected.is_none()
            || previous_selected.as_deref() == replacement_key.as_deref()
            || previous_selected.as_deref() == Some(identity.as_str())
        {
            self.selected_clipboard_text = Some(identity.clone());
        }
        if previous_last.is_some_and(|key| key != identity) {
            // Keep the newly copied image as the current item.
            self.selected_clipboard_text
                .get_or_insert_with(|| identity.clone());
        }
        self.clipboard_items.sort_by(|left, right| {
            right
                .favorite
                .cmp(&left.favorite)
                .then_with(|| right.copied_at.cmp(&left.copied_at))
        });
        self.trim_clipboard_history();
        self.set_clipboard_search(self.clipboard_search.clone());
        self.persist_clipboard_history();
        Some(identity)
    }

    fn toggle_clipboard_favorite(&mut self, index: usize) {
        if let Some(item) = self.clipboard_items.get_mut(index) {
            item.favorite = !item.favorite;
        }
        self.sort_and_trim_clipboard_history();
        self.persist_clipboard_history();
    }

    fn favorite_last_clipboard_item(&mut self) {
        let latest = self
            .last_used_clipboard_text
            .as_ref()
            .and_then(|selected| {
                self.clipboard_items
                    .iter()
                    .position(|item| item.identity() == *selected)
            })
            .or_else(|| {
                self.clipboard_items
                    .iter()
                    .enumerate()
                    .max_by_key(|(_, item)| item.copied_at)
                    .map(|(index, _)| index)
            });
        let Some(index) = latest else {
            self.status = "Copy or select an item before favoriting it.".to_owned();
            self.clipboard_feedback = self.status.clone();
            return;
        };
        let item = &mut self.clipboard_items[index];
        let already_favorite = item.favorite;
        item.favorite = true;
        self.last_used_clipboard_text = Some(item.identity());
        let name = item.display_name();
        self.sort_and_trim_clipboard_history();
        self.set_clipboard_search(self.clipboard_search.clone());
        self.persist_clipboard_history();
        if already_favorite {
            self.status = format!("Already a favorite: {name}");
        } else {
            self.status = format!("Added to favorites: {name}");
        }
        self.clipboard_feedback = self.status.clone();
    }

    fn sort_and_trim_clipboard_history(&mut self) {
        self.clipboard_items.sort_by(|left, right| {
            right
                .favorite
                .cmp(&left.favorite)
                .then_with(|| right.copied_at.cmp(&left.copied_at))
        });
        self.trim_clipboard_history();
        // Favoriting moves the item to the top: keep the selection and the
        // scroll window in sync with the new order.
        self.set_clipboard_search(self.clipboard_search.clone());
    }

    fn trim_clipboard_history(&mut self) {
        let mut recent_count = 0;
        self.clipboard_items.retain(|item| {
            if item.favorite {
                true
            } else {
                recent_count += 1;
                recent_count <= self.clipboard_limit
            }
        });
    }

    fn set_clipboard_search(&mut self, value: String) {
        self.clipboard_search = value;
        let matching = self.matching_clipboard_indices();
        if !self
            .selected_clipboard_text
            .as_ref()
            .is_some_and(|selected| {
                matching
                    .iter()
                    .any(|index| self.clipboard_items[*index].identity() == *selected)
            })
        {
            self.selected_clipboard_text = matching
                .first()
                .map(|index| self.clipboard_items[*index].identity());
        }
        self.ensure_clipboard_selection_visible();
    }

    fn clipboard_row_step() -> f32 {
        CLIPBOARD_ROW_HEIGHT + CLIPBOARD_ROW_SPACING
    }

    fn matching_clipboard_indices(&self) -> Vec<usize> {
        let search = self.clipboard_search.trim().to_lowercase();
        self.clipboard_items
            .iter()
            .enumerate()
            .filter(|(_, item)| item.matches_search(&search))
            .map(|(index, _)| index)
            .collect()
    }

    fn selected_clipboard_position(&self) -> Option<usize> {
        let selected = self.selected_clipboard_text.as_ref()?;
        self.matching_clipboard_indices()
            .iter()
            .position(|index| self.clipboard_items[*index].identity() == *selected)
    }

    /// Keeps the scroll window around the selection using fixed-height rows, so
    /// one arrow key press always moves exactly one row on screen.
    fn ensure_clipboard_selection_visible(&mut self) {
        let rows = self.clipboard_visible_rows.max(1);
        let count = self.matching_clipboard_indices().len();
        let max_start = count.saturating_sub(rows);
        let Some(position) = self.selected_clipboard_position() else {
            self.clipboard_scroll_start = self.clipboard_scroll_start.min(max_start);
            return;
        };
        if position < self.clipboard_scroll_start {
            self.clipboard_scroll_start = position;
        } else if position >= self.clipboard_scroll_start + rows {
            self.clipboard_scroll_start = position + 1 - rows;
        }
        self.clipboard_scroll_start = self.clipboard_scroll_start.min(max_start);
    }

    fn move_clipboard_selection(&mut self, direction: isize) {
        let matching = self.matching_clipboard_indices();
        if matching.is_empty() {
            self.selected_clipboard_text = None;
            self.clipboard_scroll_start = 0;
            return;
        }
        let current = self.selected_clipboard_text.as_ref().and_then(|selected| {
            matching
                .iter()
                .position(|index| self.clipboard_items[*index].identity() == *selected)
        });
        let position = match current {
            Some(position) => position
                .saturating_add_signed(direction)
                .min(matching.len() - 1),
            None if direction < 0 => matching.len() - 1,
            None => 0,
        };
        self.selected_clipboard_text = Some(self.clipboard_items[matching[position]].identity());
        self.ensure_clipboard_selection_visible();
    }

    /// Scrolls the list to the exact pixel offset of the first visible row.
    fn scroll_to_clipboard_selection(&self) -> Task<Message> {
        let y = self.clipboard_scroll_start as f32 * Self::clipboard_row_step();
        iced::widget::operation::scroll_to(
            self.clipboard_scroll_id.clone(),
            iced::widget::scrollable::AbsoluteOffset { x: 0.0, y },
        )
    }

    fn screenshot_editor_window_active(&self, window_id: iced::window::Id) -> bool {
        self.shortcut_input_window_id == Some(window_id)
            && self.windows.get(&window_id) == Some(&WindowKind::ShortcutInput)
            && self
                .shortcut_input_action_id
                .and_then(|id| self.actions.iter().find(|action| action.id == id))
                .is_some_and(|action| action.input.kind == "screenshot")
    }

    fn handle_screenshot_editor_key(
        &mut self,
        key: iced::keyboard::Key,
        physical_key: iced::keyboard::key::Physical,
        modifiers: iced::keyboard::Modifiers,
        _captured: bool,
    ) -> Task<Message> {
        use iced::keyboard::key::{Code, Named, Physical};
        let command = modifiers.command() && !modifiers.alt();
        if command {
            match (
                shortcut_key_label(&key, physical_key).as_deref(),
                modifiers.shift(),
            ) {
                (Some("Z"), false) => {
                    return self.update(Message::ScreenshotUndo);
                }
                (Some("Z"), true) | (Some("Y"), _) => {
                    return self.update(Message::ScreenshotRedo);
                }
                (Some("C"), _) => {
                    return self.update(Message::ScreenshotCopy);
                }
                (Some("S"), _) => {
                    return self.update(Message::ScreenshotSave);
                }
                _ => {}
            }
            if key == iced::keyboard::Key::Named(Named::Enter) {
                return self.update(Message::ShortcutInputSubmit);
            }
        }
        if key == iced::keyboard::Key::Named(Named::Escape) {
            if self.screenshot_drag.take().is_some() {
                self.refresh_screenshot_handle_with_draft();
                self.status = "Drawing canceled.".to_owned();
                return Task::none();
            }
            return self.update(Message::ShortcutInputCancel);
        }
        if modifiers.control() || modifiers.alt() || modifiers.logo() {
            return Task::none();
        }
        let tool = match physical_key {
            Physical::Code(Code::Digit1) => Some(ScreenshotTool::Pen),
            Physical::Code(Code::Digit2) => Some(ScreenshotTool::Highlighter),
            Physical::Code(Code::Digit3) => Some(ScreenshotTool::Line),
            Physical::Code(Code::Digit4) => Some(ScreenshotTool::Arrow),
            Physical::Code(Code::Digit5) => Some(ScreenshotTool::Rectangle),
            Physical::Code(Code::Digit6) => Some(ScreenshotTool::Ellipse),
            Physical::Code(Code::KeyP) => Some(ScreenshotTool::Pen),
            Physical::Code(Code::KeyH) => Some(ScreenshotTool::Highlighter),
            Physical::Code(Code::KeyL) => Some(ScreenshotTool::Line),
            Physical::Code(Code::KeyA) => Some(ScreenshotTool::Arrow),
            Physical::Code(Code::KeyR) => Some(ScreenshotTool::Rectangle),
            Physical::Code(Code::KeyE) => Some(ScreenshotTool::Ellipse),
            _ => None,
        };
        if let Some(tool) = tool {
            return self.update(Message::ScreenshotToolChanged(tool));
        }
        match physical_key {
            Physical::Code(Code::BracketLeft) => {
                if let Some(index) = SCREENSHOT_THICKNESSES
                    .iter()
                    .position(|(value, _)| *value == self.screenshot_thickness)
                    .and_then(|index| index.checked_sub(1))
                {
                    self.screenshot_thickness = SCREENSHOT_THICKNESSES[index].0;
                    self.status = format!("Stroke width set to {}px.", self.screenshot_thickness);
                }
            }
            Physical::Code(Code::BracketRight) => {
                if let Some(index) = SCREENSHOT_THICKNESSES
                    .iter()
                    .position(|(value, _)| *value == self.screenshot_thickness)
                    .map(|index| (index + 1).min(SCREENSHOT_THICKNESSES.len() - 1))
                {
                    self.screenshot_thickness = SCREENSHOT_THICKNESSES[index].0;
                    self.status = format!("Stroke width set to {}px.", self.screenshot_thickness);
                }
            }
            _ => {}
        }
        Task::none()
    }

    fn handle_history_key(
        &mut self,
        key: iced::keyboard::Key,
        physical_key: iced::keyboard::key::Physical,
        text: Option<String>,
        modifiers: iced::keyboard::Modifiers,
        captured: bool,
    ) -> Task<Message> {
        if modifiers.control()
            && modifiers.alt()
            && physical_key == iced::keyboard::key::Physical::Code(iced::keyboard::key::Code::KeyF)
        {
            self.favorite_last_clipboard_item();
            return self.scroll_to_clipboard_selection();
        }

        match key.as_ref() {
            iced::keyboard::Key::Named(iced::keyboard::key::Named::ArrowDown) => {
                self.move_clipboard_selection(1);
                return self.scroll_to_clipboard_selection();
            }
            iced::keyboard::Key::Named(iced::keyboard::key::Named::ArrowUp) => {
                self.move_clipboard_selection(-1);
                return self.scroll_to_clipboard_selection();
            }
            iced::keyboard::Key::Named(iced::keyboard::key::Named::Enter) => {
                if let Some(selected) = &self.selected_clipboard_text
                    && let Some(index) = self
                        .clipboard_items
                        .iter()
                        .position(|item| item.identity() == *selected)
                {
                    return self.select_clipboard_item(index);
                }
            }
            iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape) => {
                if self.clipboard_search.is_empty() {
                    if let Some(id) = self.clipboard_window_id {
                        return self.close_window(id);
                    }
                } else {
                    self.set_clipboard_search(String::new());
                    return self.scroll_to_clipboard_selection();
                }
            }
            iced::keyboard::Key::Named(iced::keyboard::key::Named::Backspace) if !captured => {
                let mut search = self.clipboard_search.clone();
                search.pop();
                self.set_clipboard_search(search);
                return self.scroll_to_clipboard_selection();
            }
            iced::keyboard::Key::Character(_)
                if !captured && !modifiers.control() && !modifiers.alt() && !modifiers.logo() =>
            {
                if let Some(text) = text {
                    let typed = text
                        .chars()
                        .filter(|character| !character.is_control())
                        .collect::<String>();
                    if !typed.is_empty() {
                        let mut search = self.clipboard_search.clone();
                        search.push_str(&typed);
                        self.set_clipboard_search(search);
                        return self.scroll_to_clipboard_selection();
                    }
                }
            }
            _ => {}
        }
        Task::none()
    }

    fn persist_clipboard_history(&mut self) {
        if let Err(error) = self
            .storage
            .borrow_mut()
            .set_setting(CLIPBOARD_HISTORY_SETTING, &self.clipboard_items)
        {
            self.status = format!("Could not save clipboard history: {error}");
        }
    }

    fn select_clipboard_item(&mut self, index: usize) -> Task<Message> {
        let Some(item) = self.clipboard_items.get(index).cloned() else {
            return Task::none();
        };
        let identity = item.identity();
        self.last_used_clipboard_text = Some(identity);
        let result = if !self.system_clipboard_enabled {
            Ok(())
        } else if item.is_image() {
            item.image_bytes()
                .ok_or_else(|| "stored image data is missing".to_owned())
                .and_then(|png| {
                    image::load_from_memory(&png)
                        .map_err(|error| format!("invalid stored PNG: {error}"))
                        .map(|decoded| decoded.to_rgba8())
                })
                .and_then(|image| set_system_clipboard_image(&image))
        } else if item.is_files() {
            let paths = item
                .files
                .iter()
                .map(std::path::PathBuf::from)
                .collect::<Vec<_>>();
            clipboard_writer::set_files(paths)
        } else if let Some(html) = &item.html {
            let html = html.clone();
            let text = item.text.clone();
            clipboard_writer::set_html(html, (!text.is_empty()).then_some(text))
        } else {
            clipboard_writer::set_text(item.text.clone())
        };
        match result {
            Ok(()) => {
                self.status = if item.is_image() {
                    "Image restored to clipboard.".to_owned()
                } else if item.is_files() {
                    "Files restored to clipboard.".to_owned()
                } else if item.is_rich() {
                    "Rich text restored to clipboard.".to_owned()
                } else {
                    "Clipboard item restored.".to_owned()
                };
                if let Some(id) = self.clipboard_window_id {
                    return self.close_window(id);
                }
            }
            Err(error) => self.status = format!("Could not restore clipboard item: {error}"),
        }
        Task::none()
    }

    fn select(&mut self, selection: Selection) {
        self.edit_histories.clear();
        self.selection = selection;
        self.refresh_selection_editors();
    }

    fn refresh_selection_editors(&mut self) {
        match self.selection {
            Selection::Workspace => {
                self.request_name.clear();
                self.url.clear();
            }
            Selection::Collection(id) => {
                if let Some(collection) = self.workspace.find_collection(id) {
                    self.request_name = collection.name.clone();
                }
            }
            Selection::Folder(id) => {
                if let Some(folder) = self.workspace.find_folder(id) {
                    self.request_name = folder.name.clone();
                }
            }
            Selection::Request(id) => {
                if let Some(request) = self.workspace.find_request(id) {
                    self.request_name = request.name.clone();
                    self.request_description = request.description.clone();
                    self.method = request.method.clone();
                    self.url = request.url.clone();
                    self.body_editor = text_editor::Content::with_text(&format_body(&request.body));
                    self.binary_content_type = match &request.body {
                        ApiBody::Binary { content_type, .. } => {
                            content_type.clone().unwrap_or_default()
                        }
                        _ => String::new(),
                    };
                    self.body_content_type = match &request.body {
                        ApiBody::Text { content_type, .. } => content_type.clone(),
                        _ => "text/plain".to_owned(),
                    };
                    self.timeout_input = request.timeout_ms.to_string();
                    self.response_limit_input = request.max_response_bytes.to_string();
                    self.json_pointer_input = request.json_pointer.clone().unwrap_or_default();
                }
            }
            Selection::Shortcut(id) => {
                if let Some(action) = self.actions.iter().find(|action| action.id == id) {
                    self.request_name = action.name.clone();
                }
            }
        }
    }

    fn editable_targets(&self) -> Vec<EditableTarget> {
        let mut targets = vec![
            InputTarget::ExportPassword,
            InputTarget::ImportPassword,
            InputTarget::WebhookRetention,
            InputTarget::ShortcutRequestFilter,
            InputTarget::ShortcutHotkey,
            InputTarget::ShortcutName,
            InputTarget::WebhookName,
            InputTarget::WebhookDuration,
            InputTarget::WebhookStatus,
            InputTarget::WebhookContentType,
            InputTarget::ClipboardSearch,
            InputTarget::TreeFilter,
            InputTarget::PaletteQuery,
            InputTarget::ClipboardLimit,
            InputTarget::SecretName,
            InputTarget::SecretValue,
            InputTarget::Timeout,
            InputTarget::ResponseLimit,
            InputTarget::JsonPointer,
            InputTarget::ShortcutJsonPointer,
            InputTarget::ShortcutOutputSave,
            InputTarget::Method,
            InputTarget::Url,
            InputTarget::RequestName,
            InputTarget::RequestDescription,
            InputTarget::AuthName,
            InputTarget::AuthValue,
            InputTarget::WorkspaceName,
            InputTarget::BodyContentType,
            InputTarget::BinaryPath,
            InputTarget::BinaryContentType,
            InputTarget::RenameBuffer,
        ]
        .into_iter()
        .map(EditableTarget::Input)
        .collect::<Vec<_>>();

        if let Some(request) = self.selected_request() {
            for (kind, count) in [
                (EditableRows::Query, request.query.len()),
                (EditableRows::Headers, request.headers.len()),
                (
                    EditableRows::Form,
                    match &request.body {
                        ApiBody::FormUrlEncoded { fields } => fields.len(),
                        _ => 0,
                    },
                ),
            ] {
                for index in 0..count {
                    targets.push(EditableTarget::Input(InputTarget::RowName(kind, index)));
                    targets.push(EditableTarget::Input(InputTarget::RowValue(kind, index)));
                }
            }
            if let ApiBody::Multipart { fields } = &request.body {
                for index in 0..fields.len() {
                    targets.push(EditableTarget::Input(InputTarget::MultipartName(index)));
                    targets.push(EditableTarget::Input(InputTarget::MultipartValue(index)));
                }
            }
        }

        for index in 0..self.selected_variables().len() {
            targets.push(EditableTarget::Input(InputTarget::RowName(
                EditableRows::Variables,
                index,
            )));
            targets.push(EditableTarget::Input(InputTarget::RowValue(
                EditableRows::Variables,
                index,
            )));
        }
        targets.extend([
            EditableTarget::RequestBody,
            EditableTarget::WebhookResponseBody,
        ]);
        targets
    }

    fn selected_request(&self) -> Option<&ApiRequest> {
        match self.selection {
            Selection::Request(id) => self.workspace.find_request(id),
            _ => None,
        }
    }

    fn editable_value(&self, target: EditableTarget) -> Option<String> {
        match target {
            EditableTarget::Input(target) => match target {
                InputTarget::ExportPassword => Some(self.export_password.clone()),
                InputTarget::ImportPassword => Some(self.import_password.clone()),
                InputTarget::PaletteQuery => Some(self.palette_query.clone()),
                InputTarget::ClipboardLimit => Some(self.clipboard_limit_input.clone()),
                InputTarget::SecretName => Some(self.secret_name.clone()),
                InputTarget::SecretValue => Some(self.secret_value.clone()),
                InputTarget::Timeout => Some(self.timeout_input.clone()),
                InputTarget::ResponseLimit => Some(self.response_limit_input.clone()),
                InputTarget::JsonPointer => Some(self.json_pointer_input.clone()),
                InputTarget::ShortcutJsonPointer => Some(self.shortcut_json_pointer.clone()),
                InputTarget::ShortcutOutputSave => Some(self.shortcut_output_save.clone()),
                InputTarget::WebhookRetention => Some(self.webhook_retention_input.clone()),
                InputTarget::ShortcutRequestFilter => Some(self.shortcut_request_filter.clone()),
                InputTarget::ShortcutName => Some(self.shortcut_name.clone()),
                InputTarget::ShortcutHotkey => Some(self.shortcut_hotkey.clone()),
                InputTarget::WebhookName => Some(self.webhook_name.clone()),
                InputTarget::WebhookDuration => Some(self.webhook_duration.clone()),
                InputTarget::WebhookStatus => Some(self.webhook_status.clone()),
                InputTarget::WebhookContentType => Some(self.webhook_content_type.clone()),
                InputTarget::ClipboardSearch => Some(self.clipboard_search.clone()),
                InputTarget::TreeFilter => Some(self.tree_filter.clone()),
                InputTarget::Method => Some(self.method.clone()),
                InputTarget::Url => Some(self.url.clone()),
                InputTarget::RequestName => Some(self.request_name.clone()),
                InputTarget::RequestDescription => Some(self.request_description.clone()),
                InputTarget::WorkspaceName => Some(self.workspace.name.clone()),
                InputTarget::RowName(kind, index) => self.row_input_value(kind, index, true),
                InputTarget::RowValue(kind, index) => self.row_input_value(kind, index, false),
                InputTarget::VariableOption(index, option) => self
                    .selected_variables()
                    .get(index)
                    .and_then(|variable| variable.options.get(option))
                    .cloned(),
                InputTarget::MultipartName(index) => {
                    self.selected_request()
                        .and_then(|request| match &request.body {
                            ApiBody::Multipart { fields } => {
                                fields.get(index).map(|field| field.name.clone())
                            }
                            _ => None,
                        })
                }
                InputTarget::MultipartValue(index) => {
                    self.selected_request()
                        .and_then(|request| match &request.body {
                            ApiBody::Multipart { fields } => {
                                fields.get(index).map(|field| field.value.clone())
                            }
                            _ => None,
                        })
                }
                InputTarget::BodyContentType => Some(self.body_content_type.clone()),
                InputTarget::BinaryPath => {
                    self.selected_request()
                        .and_then(|request| match &request.body {
                            ApiBody::Binary { path, .. } => Some(path.clone()),
                            _ => None,
                        })
                }
                InputTarget::BinaryContentType => Some(self.binary_content_type.clone()),
                InputTarget::AuthName => match &self.selected_request()?.auth {
                    AuthConfig::Basic { username, .. } => Some(username.clone()),
                    AuthConfig::ApiKey { name, .. } => Some(name.clone()),
                    _ => None,
                },
                InputTarget::AuthValue => match &self.selected_request()?.auth {
                    AuthConfig::Bearer { token } => Some(token.clone()),
                    AuthConfig::Basic { password, .. } => Some(password.clone()),
                    AuthConfig::ApiKey { value, .. } => Some(value.clone()),
                    AuthConfig::None => None,
                },
                InputTarget::RenameBuffer => Some(self.rename_buffer.clone()),
            },
            EditableTarget::RequestBody => self.selected_request().map(|_| self.body_editor.text()),
            EditableTarget::WebhookResponseBody => self
                .selected_webhook_id
                .map(|_| self.webhook_body_editor.text()),
        }
    }

    fn row_input_value(&self, kind: EditableRows, index: usize, name: bool) -> Option<String> {
        if kind == EditableRows::Variables {
            return self.selected_variables().get(index).map(|row| {
                if name {
                    row.name.clone()
                } else {
                    row.value.clone()
                }
            });
        }
        let request = self.selected_request()?;
        let row = match kind {
            EditableRows::Query => request.query.get(index),
            EditableRows::Headers => request.headers.get(index),
            EditableRows::Form => match &request.body {
                ApiBody::FormUrlEncoded { fields } => fields.get(index),
                _ => None,
            },
            EditableRows::Variables => None,
        }?;
        Some(if name {
            row.name.clone()
        } else {
            row.value.clone()
        })
    }

    fn input_message(target: InputTarget, value: String) -> Message {
        match target {
            InputTarget::ExportPassword => Message::ExportPasswordChanged(value),
            InputTarget::ImportPassword => Message::ImportPasswordChanged(value),
            InputTarget::PaletteQuery => Message::PaletteQueryChanged(value),
            InputTarget::ClipboardLimit => Message::ClipboardLimitChanged(value),
            InputTarget::SecretName => Message::SecretNameChanged(value),
            InputTarget::SecretValue => Message::SecretValueChanged(value),
            InputTarget::Timeout => Message::TimeoutChanged(value),
            InputTarget::ResponseLimit => Message::ResponseLimitChanged(value),
            InputTarget::JsonPointer => Message::JsonPointerChanged(value),
            InputTarget::ShortcutJsonPointer => Message::ShortcutJsonPointerChanged(value),
            InputTarget::ShortcutOutputSave => Message::ShortcutOutputSaveChanged(value),
            InputTarget::WebhookRetention => Message::WebhookRetentionChanged(value),
            InputTarget::ShortcutRequestFilter => Message::ShortcutRequestFilterChanged(value),
            InputTarget::ShortcutName => Message::ShortcutNameChanged(value),
            InputTarget::ShortcutHotkey => Message::ShortcutHotkeyChanged(value),
            InputTarget::WebhookName => Message::WebhookNameChanged(value),
            InputTarget::WebhookDuration => Message::WebhookDurationChanged(value),
            InputTarget::WebhookStatus => Message::WebhookStatusChanged(value),
            InputTarget::WebhookContentType => Message::WebhookContentTypeChanged(value),
            InputTarget::ClipboardSearch => Message::ClipboardSearchChanged(value),
            InputTarget::TreeFilter => Message::TreeFilterChanged(value),
            InputTarget::Method => Message::MethodChanged(value),
            InputTarget::Url => Message::UrlChanged(value),
            InputTarget::RequestName => Message::SelectedNameChanged(value),
            InputTarget::RequestDescription => Message::RequestDescriptionChanged(value),
            InputTarget::AuthName | InputTarget::AuthValue => {
                Message::AuthFieldChanged(target, value)
            }
            InputTarget::WorkspaceName => Message::WorkspaceNameChanged(value),
            InputTarget::RowName(kind, index) => Message::RowNameChanged(kind, index, value),
            InputTarget::RowValue(kind, index) => Message::RowValueChanged(kind, index, value),
            InputTarget::VariableOption(index, option) => {
                Message::VariableOptionChanged(index, option, value)
            }
            InputTarget::MultipartName(index) => Message::MultipartNameChanged(index, value),
            InputTarget::MultipartValue(index) => Message::MultipartValueChanged(index, value),
            InputTarget::BodyContentType => Message::BodyContentTypeChanged(value),
            InputTarget::BinaryPath => Message::BodyBinaryPathChanged(value),
            InputTarget::BinaryContentType => Message::BinaryContentTypeChanged(value),
            InputTarget::RenameBuffer => Message::RenameInputChanged(value),
        }
    }

    fn record_edit(&mut self, target: EditableTarget, before: String, after: &str) {
        self.edit_histories
            .entry(target)
            .or_default()
            .record(before, after);
    }

    fn import_curl_request(&mut self, curl: curl_import::CurlRequest) {
        if self.selected_request().is_none() {
            self.status = "Select an API request before pasting a cURL command.".to_owned();
            return;
        }

        let method = curl.method.clone();
        let url = curl.url.clone();
        let header_count = curl.headers.len();
        let body_label = match &curl.body {
            ApiBody::None => None,
            ApiBody::Json { .. } => Some("JSON"),
            ApiBody::Text { .. } => Some("text"),
            ApiBody::FormUrlEncoded { .. } => Some("URL encoded"),
            ApiBody::Multipart { .. } => Some("multipart"),
            ApiBody::Binary { .. } => Some("raw file"),
        };
        let next_tab = if body_label.is_some() {
            EditorTab::Body
        } else if !matches!(&curl.auth, AuthConfig::None) {
            EditorTab::Auth
        } else if !curl.headers.is_empty() {
            EditorTab::Headers
        } else {
            EditorTab::Params
        };
        let summary = format!(
            "Imported cURL: {method} {url} · {header_count} headers{}.",
            body_label.map_or_else(String::new, |label| format!(" · {label} body")),
        );

        if let Some(request) = self.selected_request_mut() {
            request.method = curl.method;
            request.url = curl.url;
            request.query = curl.query;
            request.headers = curl.headers;
            request.auth = curl.auth;
            request.body = curl.body;
            request.timeout_ms = curl.timeout_ms;
        }
        self.edit_histories.clear();
        self.tab = next_tab;
        self.refresh_selection_editors();

        let status = if curl.warnings.is_empty() {
            summary
        } else {
            format!("{summary} Not imported: {}", curl.warnings.join(" "))
        };
        self.persist_workspace(&status);
    }

    fn step_edit_history(&mut self, target: EditableTarget, redo: bool) -> Option<String> {
        let current = self.editable_value(target)?;
        let history = self.edit_histories.get_mut(&target)?;
        let (source, destination) = if redo {
            (&mut history.redo, &mut history.undo)
        } else {
            (&mut history.undo, &mut history.redo)
        };
        let value = source.pop()?;
        destination.push(current);
        Some(value)
    }

    fn apply_edit_value(&mut self, target: EditableTarget, value: String) -> Task<Message> {
        match target {
            EditableTarget::Input(target) => self.update(Self::input_message(target, value)),
            EditableTarget::RequestBody => {
                self.set_request_body_editor_text(value);
                Task::none()
            }
            EditableTarget::WebhookResponseBody => {
                self.set_webhook_body_editor_text(value);
                Task::none()
            }
        }
    }

    fn set_request_body_editor_text(&mut self, value: String) {
        self.body_editor = text_editor::Content::with_text(&value);
        if let Some(request) = self.selected_request_mut() {
            match &mut request.body {
                ApiBody::Json { raw } | ApiBody::Text { raw, .. } => *raw = value,
                ApiBody::FormUrlEncoded { fields } => *fields = parse_key_values(&value),
                ApiBody::Multipart { fields } => *fields = parse_multipart(&value),
                ApiBody::None | ApiBody::Binary { .. } => {}
            }
        }
        self.persist_workspace("Request saved.");
    }

    fn set_webhook_body_editor_text(&mut self, value: String) {
        self.webhook_body_editor = text_editor::Content::with_text(&value);
        if let Some(webhook) = self.selected_webhook_mut() {
            webhook.response_body = value;
            self.persist_webhooks("Webhook saved.");
        }
    }

    fn selected_request_mut(&mut self) -> Option<&mut ApiRequest> {
        match self.selection {
            Selection::Request(id) => self.workspace.find_request_mut(id),
            _ => None,
        }
    }

    fn selected_variables_mut(&mut self) -> Option<&mut Vec<Variable>> {
        match self.selection {
            Selection::Workspace if self.edit_environment_scope => self
                .workspace
                .active_environment
                .and_then(|id| {
                    self.workspace
                        .environments
                        .iter_mut()
                        .find(|env| env.id == id)
                })
                .map(|environment| &mut environment.variables),
            Selection::Workspace => Some(&mut self.workspace.variables),
            Selection::Collection(id) => {
                Some(&mut self.workspace.find_collection_mut(id)?.variables)
            }
            Selection::Folder(id) => Some(&mut self.workspace.find_folder_mut(id)?.variables),
            Selection::Request(id) => Some(&mut self.workspace.find_request_mut(id)?.variables),
            Selection::Shortcut(_) => None,
        }
    }

    fn edit_row_name(&mut self, target: EditableRows, index: usize, value: String) {
        match target {
            EditableRows::Query | EditableRows::Headers | EditableRows::Form => {
                let Some(request) = self.selected_request_mut() else {
                    return;
                };
                let rows = match target {
                    EditableRows::Query => Some(&mut request.query),
                    EditableRows::Headers => Some(&mut request.headers),
                    EditableRows::Form => match &mut request.body {
                        ApiBody::FormUrlEncoded { fields } => Some(fields),
                        _ => None,
                    },
                    EditableRows::Variables => None,
                };
                if let Some(row) = rows.and_then(|rows| rows.get_mut(index)) {
                    row.name = value;
                }
            }
            EditableRows::Variables => {
                if let Some(variable) = self
                    .selected_variables_mut()
                    .and_then(|variables| variables.get_mut(index))
                {
                    variable.name = value;
                }
            }
        }
        if target == EditableRows::Form {
            self.refresh_selection_editors();
        }
    }

    fn edit_row_value(&mut self, target: EditableRows, index: usize, value: String) {
        match target {
            EditableRows::Query | EditableRows::Headers | EditableRows::Form => {
                let Some(request) = self.selected_request_mut() else {
                    return;
                };
                let rows = match target {
                    EditableRows::Query => Some(&mut request.query),
                    EditableRows::Headers => Some(&mut request.headers),
                    EditableRows::Form => match &mut request.body {
                        ApiBody::FormUrlEncoded { fields } => Some(fields),
                        _ => None,
                    },
                    EditableRows::Variables => None,
                };
                if let Some(row) = rows.and_then(|rows| rows.get_mut(index)) {
                    row.value = value;
                }
            }
            EditableRows::Variables => {
                if let Some(variable) = self
                    .selected_variables_mut()
                    .and_then(|variables| variables.get_mut(index))
                {
                    variable.value = value;
                }
            }
        }
        if target == EditableRows::Form {
            self.refresh_selection_editors();
        }
    }

    fn edit_variable_kind(&mut self, index: usize, kind: VariableKind) {
        let Some(variable) = self
            .selected_variables_mut()
            .and_then(|variables| variables.get_mut(index))
        else {
            return;
        };
        variable.kind = kind;
        if kind == VariableKind::Select {
            let current = variable.value.trim().to_owned();
            if !current.is_empty()
                && !variable
                    .options
                    .iter()
                    .any(|option| option.trim() == current)
            {
                variable.options.push(current);
            }
            variable.ensure_select_value();
        }
    }

    fn edit_variable_option(&mut self, index: usize, option: usize, value: String) {
        let Some(variable) = self
            .selected_variables_mut()
            .and_then(|variables| variables.get_mut(index))
        else {
            return;
        };
        let Some(slot) = variable.options.get_mut(option) else {
            return;
        };
        let was_selected = variable.value.trim() == slot.trim();
        *slot = value.clone();
        if was_selected {
            variable.value = value;
        } else {
            variable.ensure_select_value();
        }
    }

    fn add_variable_option(&mut self, index: usize) {
        let Some(variable) = self
            .selected_variables_mut()
            .and_then(|variables| variables.get_mut(index))
        else {
            return;
        };
        // Start empty: a placeholder value could be saved and silently sent to
        // the request. The inline warning asks the user to fill it in.
        variable.options.push(String::new());
        variable.ensure_select_value();
    }

    fn remove_variable_option(&mut self, index: usize, option: usize) {
        let Some(variable) = self
            .selected_variables_mut()
            .and_then(|variables| variables.get_mut(index))
        else {
            return;
        };
        if option < variable.options.len() {
            variable.options.remove(option);
        }
        variable.ensure_select_value();
    }

    fn edit_row_enabled(&mut self, target: EditableRows, index: usize, enabled: bool) {
        match target {
            EditableRows::Query | EditableRows::Headers | EditableRows::Form => {
                let Some(request) = self.selected_request_mut() else {
                    return;
                };
                let rows = match target {
                    EditableRows::Query => Some(&mut request.query),
                    EditableRows::Headers => Some(&mut request.headers),
                    EditableRows::Form => match &mut request.body {
                        ApiBody::FormUrlEncoded { fields } => Some(fields),
                        _ => None,
                    },
                    EditableRows::Variables => None,
                };
                if let Some(row) = rows.and_then(|rows| rows.get_mut(index)) {
                    row.enabled = enabled;
                }
            }
            EditableRows::Variables => {
                if let Some(variable) = self
                    .selected_variables_mut()
                    .and_then(|variables| variables.get_mut(index))
                {
                    variable.enabled = enabled;
                }
            }
        }
        if target == EditableRows::Form {
            self.refresh_selection_editors();
        }
    }

    fn add_row(&mut self, target: EditableRows) {
        match target {
            EditableRows::Query | EditableRows::Headers | EditableRows::Form => {
                if let Some(request) = self.selected_request_mut() {
                    match target {
                        EditableRows::Query => request.query.push(KeyValue::new("", "")),
                        EditableRows::Headers => request.headers.push(KeyValue::new("", "")),
                        EditableRows::Form => {
                            if !matches!(&request.body, ApiBody::FormUrlEncoded { .. }) {
                                request.body = ApiBody::FormUrlEncoded { fields: Vec::new() };
                            }
                            if let ApiBody::FormUrlEncoded { fields } = &mut request.body {
                                fields.push(KeyValue::new("", ""));
                            }
                        }
                        EditableRows::Variables => {}
                    }
                }
            }
            EditableRows::Variables => {
                if let Some(variables) = self.selected_variables_mut() {
                    variables.push(Variable::new("", ""));
                }
            }
        }
        if target == EditableRows::Form {
            self.refresh_selection_editors();
        }
    }

    fn remove_row(&mut self, target: EditableRows, index: usize) {
        match target {
            EditableRows::Query | EditableRows::Headers | EditableRows::Form => {
                let Some(request) = self.selected_request_mut() else {
                    return;
                };
                let rows = match target {
                    EditableRows::Query => Some(&mut request.query),
                    EditableRows::Headers => Some(&mut request.headers),
                    EditableRows::Form => match &mut request.body {
                        ApiBody::FormUrlEncoded { fields } => Some(fields),
                        _ => None,
                    },
                    EditableRows::Variables => None,
                };
                if let Some(rows) = rows
                    && index < rows.len()
                {
                    rows.remove(index);
                }
            }
            EditableRows::Variables => {
                if let Some(variables) = self.selected_variables_mut()
                    && index < variables.len()
                {
                    variables.remove(index);
                }
            }
        }
        if target == EditableRows::Form {
            self.refresh_selection_editors();
        }
    }

    fn folder_target(&self) -> (Uuid, Option<Uuid>) {
        match self.selection {
            Selection::Collection(id) => (id, None),
            Selection::Folder(folder_id) => self
                .workspace
                .collections
                .iter()
                .find_map(|collection| {
                    collection
                        .find_folder(folder_id)
                        .map(|_| (collection.id, Some(folder_id)))
                })
                .unwrap_or((self.default_collection_id(), None)),
            Selection::Request(request_id) => find_request_parent(&self.workspace, request_id)
                .unwrap_or((self.default_collection_id(), None)),
            Selection::Workspace | Selection::Shortcut(_) => (self.default_collection_id(), None),
        }
    }

    fn default_collection_id(&self) -> Uuid {
        self.workspace
            .collections
            .first()
            .map(|item| item.id)
            .unwrap_or_else(Uuid::new_v4)
    }

    fn persist_workspace(&mut self, message: &str) {
        if let Some(saved) = self
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == self.workspace.id)
        {
            *saved = self.workspace.clone();
        } else {
            self.workspaces.push(self.workspace.clone());
        }
        let result = {
            let mut storage = self.storage.borrow_mut();
            storage
                .set_setting(WORKSPACES_SETTING, &self.workspaces)
                .and_then(|()| storage.set_setting(ACTIVE_WORKSPACE_SETTING, &self.workspace.id))
                .and_then(|()| storage.set_setting(WORKSPACE_SETTING, &self.workspace))
        };
        match result {
            Ok(()) => self.status = message.to_owned(),
            Err(error) => self.status = format!("Could not save workspace: {error}"),
        }
    }

    fn begin_export(&mut self) -> Task<Message> {
        let Some(package) = self.export_selection() else {
            self.status =
                "Select a workspace, collection, folder, or request to export.".to_owned();
            return Task::none();
        };
        self.begin_export_package(package)
    }

    fn begin_export_package(&mut self, package: ExportPackage) -> Task<Message> {
        if self.export_password.is_empty() {
            self.status = "Enter an export passphrase first.".to_owned();
            return Task::none();
        }
        self.export_busy = true;
        self.status = "Choose where to save the encrypted export…".to_owned();
        Task::perform(
            async move {
                rfd::AsyncFileDialog::new()
                    .add_filter("Thandy encrypted export", &["thandy"])
                    .set_file_name("thandy-export.thandy")
                    .save_file()
                    .await
                    .map(|handle| handle.path().to_path_buf())
            },
            move |path| Message::ExportPathSelected(package.clone(), path),
        )
    }

    fn begin_import(&mut self) -> Task<Message> {
        if self.import_password.is_empty() {
            self.status = "Enter an import passphrase first.".to_owned();
            return Task::none();
        }
        self.import_busy = true;
        self.status = "Choose a Thandy encrypted export…".to_owned();
        Task::perform(
            async move {
                let Some(handle) = rfd::AsyncFileDialog::new()
                    .add_filter("Thandy encrypted export", &["thandy"])
                    .pick_file()
                    .await
                else {
                    return Ok(None);
                };
                let metadata = tokio::fs::metadata(handle.path())
                    .await
                    .map_err(|error| error.to_string())?;
                if metadata.len() > 64 * 1024 * 1024 {
                    return Err("Thandy export exceeds the 64 MiB import limit".to_owned());
                }
                let bytes = handle.read().await;
                Ok(Some(bytes))
            },
            Message::ImportFileSelected,
        )
    }

    fn export_selection(&self) -> Option<ExportPackage> {
        let content = match self.selection {
            Selection::Workspace => ExportContent::Workspace(self.workspace.clone()),
            Selection::Collection(id) => {
                ExportContent::Collection(self.workspace.find_collection(id)?.clone())
            }
            Selection::Folder(id) => ExportContent::Folder(self.workspace.find_folder(id)?.clone()),
            Selection::Request(id) => {
                ExportContent::Request(self.workspace.find_request(id)?.clone())
            }
            Selection::Shortcut(id) => {
                ExportContent::Shortcut(self.shortcut_with_current_request(id)?)
            }
        };
        Some(ExportPackage::new(content))
    }

    fn shortcut_with_current_request(&self, id: Uuid) -> Option<ActionDefinition> {
        let mut action = self
            .actions
            .iter()
            .find(|action| action.id == id && action.trigger.kind == "global_shortcut")?
            .clone();
        if let Some(request_id) = request_id_from_shortcut(&action)
            && let Some(request) = self.workspace.find_request(request_id)
            && let Ok(snapshot) = serde_json::to_value(request)
        {
            action
                .platform
                .insert("request_snapshot".to_owned(), snapshot);
        }
        Some(action)
    }

    fn import_package(&mut self, content: ExportContent) -> Result<(), String> {
        match content {
            ExportContent::Workspace(mut imported) => {
                regenerate_workspace_ids(&mut imported);
                let imported_globals = imported.variables;
                if imported.collections.is_empty() && !imported_globals.is_empty() {
                    let mut collection = ApiCollection::new("Imported workspace variables");
                    collection.variables = imported_globals.clone();
                    collection.name = unique_name(
                        &collection.name,
                        self.workspace
                            .collections
                            .iter()
                            .map(|item| item.name.as_str()),
                    );
                    self.workspace.collections.push(collection);
                }
                for mut collection in imported.collections {
                    for variable in &imported_globals {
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
                    collection.name = unique_name(
                        &collection.name,
                        self.workspace.collections.iter().map(|c| c.name.as_str()),
                    );
                    self.workspace.collections.push(collection);
                }
            }
            ExportContent::Collection(mut collection) => {
                regenerate_collection_ids(&mut collection);
                collection.name = unique_name(
                    &collection.name,
                    self.workspace.collections.iter().map(|c| c.name.as_str()),
                );
                let id = collection.id;
                self.workspace.collections.push(collection);
                self.select(Selection::Collection(id));
            }
            ExportContent::Folder(mut folder) => {
                regenerate_folder_ids(&mut folder);
                let (collection_id, parent_id) = self.folder_target();
                let collection = self
                    .workspace
                    .find_collection_mut(collection_id)
                    .ok_or("select or create a collection before importing a folder")?;
                let sibling_names = folder_names(collection, parent_id);
                folder.name = unique_name(&folder.name, sibling_names.iter().map(String::as_str));
                let id = folder.id;
                if let Some(parent) = parent_id {
                    collection
                        .find_folder_mut(parent)
                        .ok_or("selected folder no longer exists")?
                        .entries
                        .push(CollectionEntry::Folder(folder));
                } else {
                    collection.entries.push(CollectionEntry::Folder(folder));
                }
                self.select(Selection::Folder(id));
            }
            ExportContent::Request(mut request) => {
                regenerate_request_id(&mut request);
                let (collection_id, parent_id) = self.folder_target();
                let collection = self
                    .workspace
                    .find_collection_mut(collection_id)
                    .ok_or("select or create a collection before importing a request")?;
                let id = request.id;
                if let Some(parent) = parent_id {
                    collection
                        .find_folder_mut(parent)
                        .ok_or("selected folder no longer exists")?
                        .entries
                        .push(CollectionEntry::Request(Box::new(request)));
                } else {
                    collection
                        .entries
                        .push(CollectionEntry::Request(Box::new(request)));
                }
                self.select(Selection::Request(id));
            }
            ExportContent::Shortcut(mut action) => {
                if action.trigger.kind != "global_shortcut" {
                    return Err("This encrypted file does not contain a saved shortcut".to_owned());
                }
                action.id = Uuid::new_v4();
                action.name = unique_name(
                    &action.name,
                    self.actions.iter().map(|item| item.name.as_str()),
                );
                self.restore_shortcut_request(&mut action, &mut HashMap::new())?;
                self.storage
                    .borrow_mut()
                    .save_action(&action)
                    .map_err(|error| error.to_string())?;
                let id = action.id;
                self.actions.push(action);
                self.actions.sort_by_key(|item| item.name.to_lowercase());
                self.select(Selection::Shortcut(id));
            }
            ExportContent::Shortcuts(mut actions) => {
                if actions
                    .iter()
                    .any(|action| action.trigger.kind != "global_shortcut")
                {
                    return Err(
                        "This encrypted file contains an item that is not a shortcut".to_owned(),
                    );
                }
                let mut imported_requests = HashMap::new();
                for action in &mut actions {
                    action.id = Uuid::new_v4();
                    action.name = unique_name(
                        &action.name,
                        self.actions.iter().map(|item| item.name.as_str()),
                    );
                    self.restore_shortcut_request(action, &mut imported_requests)?;
                    self.storage
                        .borrow_mut()
                        .save_action(action)
                        .map_err(|error| error.to_string())?;
                    self.actions.push(action.clone());
                }
                self.actions.sort_by_key(|item| item.name.to_lowercase());
                self.select(Selection::Workspace);
            }
        }
        Ok(())
    }

    fn begin_postman_import(&mut self) -> Task<Message> {
        if self.postman_busy {
            return Task::none();
        }
        self.postman_busy = true;
        self.postman_warnings.clear();
        self.status = "Choose a Postman JSON file to import…".to_owned();
        Task::perform(
            async move {
                let Some(handle) = rfd::AsyncFileDialog::new()
                    .add_filter("Postman JSON", &["json"])
                    .pick_file()
                    .await
                else {
                    return Ok(None);
                };
                let metadata = tokio::fs::metadata(handle.path())
                    .await
                    .map_err(|error| error.to_string())?;
                if metadata.len() > 64 * 1024 * 1024 {
                    return Err("Postman file exceeds the 64 MiB import limit".to_owned());
                }
                let bytes = handle.read().await;
                Ok(Some(bytes))
            },
            Message::PostmanImportFileSelected,
        )
    }

    fn begin_postman_export(&mut self) -> Task<Message> {
        if self.postman_busy {
            return Task::none();
        }
        let Some((document, path_name)) = self.postman_export_document() else {
            self.status = "Select a workspace, collection, folder, request, or saved shortcut request to export to Postman.".to_owned();
            return Task::none();
        };
        self.postman_busy = true;
        self.status = "Choose where to save the Postman JSON…".to_owned();
        let document_for_dialog = document.clone();
        Task::perform(
            async move {
                rfd::AsyncFileDialog::new()
                    .add_filter("Postman JSON", &["json"])
                    .set_file_name(path_name)
                    .save_file()
                    .await
                    .map(|handle| handle.path().to_path_buf())
            },
            move |path| Message::PostmanExportPathSelected(document_for_dialog.clone(), path),
        )
    }

    fn postman_export_document(&self) -> Option<(serde_json::Value, String)> {
        let (document, name, suffix) = match self.selection {
            Selection::Workspace => (
                export_postman_workspace(&self.workspace),
                self.workspace.name.clone(),
                "postman_collection.json",
            ),
            Selection::Collection(id) => {
                let collection = self.workspace.find_collection(id)?;
                (
                    export_postman_collection(collection),
                    collection.name.clone(),
                    "postman_collection.json",
                )
            }
            Selection::Folder(id) => {
                let folder = self.workspace.find_folder(id)?;
                (
                    export_postman_folder(folder),
                    folder.name.clone(),
                    "postman_collection.json",
                )
            }
            Selection::Request(id) => {
                let request = self.workspace.find_request(id)?;
                (
                    export_postman_request(request),
                    request.name.clone(),
                    "postman_collection.json",
                )
            }
            Selection::Shortcut(id) => {
                let action = self
                    .actions
                    .iter()
                    .find(|action| action.id == id && action.trigger.kind == "global_shortcut")?;
                let request = request_id_from_shortcut(action)
                    .and_then(|request_id| self.workspace.find_request(request_id))
                    .cloned()
                    .or_else(|| {
                        action
                            .platform
                            .get("request_snapshot")
                            .and_then(|snapshot| {
                                serde_json::from_value::<ApiRequest>(snapshot.clone()).ok()
                            })
                    })?;
                (
                    export_postman_request(&request),
                    request.name.clone(),
                    "postman_collection.json",
                )
            }
        };
        Some((document, format!("{}.{suffix}", safe_file_stem(&name))))
    }

    fn apply_postman_import(&mut self, imported: PostmanImport) {
        let mut warnings = Vec::new();
        let mut collections_added = 0usize;
        let mut requests_added = 0usize;
        let mut environments_added = 0usize;
        let mut imported_environment_target = None;

        let mut add_collection = |this: &mut Self, item: ImportedCollection| {
            let mut collection = item.collection;
            regenerate_collection_ids(&mut collection);
            collection.name = unique_name(
                &collection.name,
                this.workspace.collections.iter().map(|c| c.name.as_str()),
            );
            let id = collection.id;
            requests_added += count_entries_requests(&collection.entries);
            this.workspace.collections.push(collection);
            collections_added += 1;
            Some(id)
        };
        let mut add_environment = |this: &mut Self, imported: ImportedEnvironment| {
            let mut environment = ApiEnvironment {
                id: Uuid::new_v4(),
                name: imported.name,
                variables: imported.variables,
            };
            for variable in &mut environment.variables {
                variable.id = Uuid::new_v4();
            }
            environment.name = unique_name(
                &environment.name,
                this.workspace.environments.iter().map(|e| e.name.as_str()),
            );
            let id = environment.id;
            this.workspace.environments.push(environment);
            environments_added += 1;
            Some(id)
        };

        match imported {
            PostmanImport::Collection(item) => {
                warnings.extend(item.warnings.iter().cloned());
                if let Some(id) = add_collection(self, item) {
                    self.select(Selection::Collection(id));
                }
            }
            PostmanImport::Environment(item) => {
                warnings.extend(item.warnings.iter().cloned());
                imported_environment_target = add_environment(self, item);
                if let Some(id) = imported_environment_target {
                    self.workspace.active_environment = Some(id);
                    self.edit_environment_scope = true;
                }
                self.select(Selection::Workspace);
            }
            PostmanImport::Bundle {
                collections,
                environments,
                warnings: bundle_warnings,
            } => {
                warnings.extend(bundle_warnings);
                for item in collections {
                    warnings.extend(item.warnings.iter().cloned());
                    if add_collection(self, item).is_some() {
                        // Selection is chosen below once every item is added.
                    }
                }
                for item in environments {
                    warnings.extend(item.warnings.iter().cloned());
                    if imported_environment_target.is_none() {
                        imported_environment_target = add_environment(self, item);
                    } else if let Some(id) = add_environment(self, item) {
                        let _ = id;
                    }
                }
                if self.workspace.active_environment.is_none()
                    && let Some(id) = imported_environment_target
                {
                    self.workspace.active_environment = Some(id);
                }
                self.select(Selection::Workspace);
                if collections_added == 0 && environments_added > 0 {
                    self.edit_environment_scope = true;
                }
                if let Some(first_collection) = self.workspace.collections.last()
                    && collections_added > 0
                    && environments_added == 0
                {
                    let id = first_collection.id;
                    self.select(Selection::Collection(id));
                }
            }
        }
        let mut summary = Vec::new();
        if collections_added > 0 {
            summary.push(format!(
                "{collections_added} collection{} ({requests_added} request{})",
                if collections_added == 1 { "" } else { "s" },
                if requests_added == 1 { "" } else { "s" }
            ));
        }
        if environments_added > 0 {
            summary.push(format!(
                "{environments_added} environment{}",
                if environments_added == 1 { "" } else { "s" }
            ));
        }
        let status = if summary.is_empty() {
            "The Postman file did not contain any importable requests or variables.".to_owned()
        } else if warnings.is_empty() {
            format!("Imported from Postman: {}.", summary.join(" and "))
        } else {
            format!(
                "Imported from Postman: {} · {} note{}.",
                summary.join(" and "),
                warnings.len(),
                if warnings.len() == 1 { "" } else { "s" }
            )
        };
        self.postman_warnings = warnings;
        self.persist_workspace(&status);
    }

    fn restore_shortcut_request(
        &mut self,
        action: &mut ActionDefinition,
        imported_requests: &mut HashMap<Uuid, Uuid>,
    ) -> Result<(), String> {
        let Some(old_id) = request_id_from_shortcut(action) else {
            return Ok(());
        };
        if self.workspace.find_request(old_id).is_some() {
            return Ok(());
        }
        if let Some(new_id) = imported_requests.get(&old_id) {
            action
                .platform
                .insert("request_id".to_owned(), json!(new_id.to_string()));
            if action.input.kind == "api_request" {
                action.input.config["request_id"] = json!(new_id.to_string());
            }
            if let Some(request) = self.workspace.find_request(*new_id)
                && let Ok(snapshot) = serde_json::to_value(request)
            {
                action
                    .platform
                    .insert("request_snapshot".to_owned(), snapshot);
            }
            return Ok(());
        }
        let snapshot = action
            .platform
            .get("request_snapshot")
            .cloned()
            .ok_or_else(|| "This shortcut export does not contain its API request.".to_owned())?;
        let mut request: ApiRequest = serde_json::from_value(snapshot)
            .map_err(|error| format!("Could not read the linked API request: {error}"))?;
        if request.id != old_id {
            return Err("The shortcut export contains a mismatched API request.".to_owned());
        }
        regenerate_request_id(&mut request);
        let (collection_id, parent_id) = self.folder_target();
        let siblings = sibling_names(&self.workspace, collection_id, parent_id);
        request.name = unique_name(&request.name, siblings.iter().map(String::as_str));
        let new_id = request.id;
        if !append_entry(
            &mut self.workspace,
            collection_id,
            parent_id,
            CollectionEntry::Request(Box::new(request.clone())),
        ) {
            return Err("Could not add the linked request to this workspace.".to_owned());
        }
        imported_requests.insert(old_id, new_id);
        action
            .platform
            .insert("request_id".to_owned(), json!(new_id.to_string()));
        if action.input.kind == "api_request" {
            action.input.config["request_id"] = json!(new_id.to_string());
        }
        action.platform.insert(
            "request_snapshot".to_owned(),
            serde_json::to_value(request)
                .map_err(|error| format!("Could not save the imported request: {error}"))?,
        );
        Ok(())
    }

    fn run_request(&mut self) -> Task<Message> {
        if self.active_cancellation.is_some() {
            self.status =
                "A request is already running. Cancel it before starting another.".to_owned();
            return Task::none();
        }
        let launch_action = self.launch_action.take();
        let shortcut_upload_files = std::mem::take(&mut self.shortcut_upload_files);
        let shortcut_upload_text = self.shortcut_upload_text.take();
        let (collection_id, folder_path, request_id) =
            match find_request_path(&self.workspace, self.selection) {
                Some(path) => path,
                None => {
                    self.status = "Select a request first.".to_owned();
                    return Task::none();
                }
            };
        let variables =
            match effective_variables(&self.workspace, collection_id, &folder_path, request_id) {
                Ok(variables) => variables,
                Err(error) => {
                    self.status = format!("Variables are invalid: {error}");
                    return Task::none();
                }
            };
        let request = match self.workspace.find_request(request_id) {
            Some(request) => request,
            None => return Task::none(),
        };
        let request_name = request.name.clone();
        let request_summary = format!("{} {}", request.method, request.url);
        let mut prepared = match request.prepare(&variables) {
            Ok(prepared) => prepared,
            Err(error) => {
                self.status = format!("Could not prepare request: {error}");
                return Task::none();
            }
        };
        self.inject_runtime_inputs(&mut prepared.input);
        if let Some((action_id, _)) = &launch_action
            && let Some(shortcut) = self.actions.iter().find(|action| action.id == *action_id)
        {
            prepared.action.preprocessing = shortcut.preprocessing.clone();
            if let Some(text) = &shortcut_upload_text {
                let key = match shortcut.input.kind.as_str() {
                    "selected_text" => "input.selected_text",
                    "clipboard" => "input.clipboard",
                    _ => "input.text",
                };
                prepared.input.values.insert(key.to_owned(), json!(text));
            }
            if shortcut.input.kind == "selected_file"
                && let Some(path) = shortcut_upload_files.first()
            {
                prepared.input.values.insert(
                    "input.selected_file".to_owned(),
                    json!(path.to_string_lossy()),
                );
            }
        }
        if !shortcut_upload_files.is_empty() {
            attach_upload_files(
                &mut prepared,
                &shortcut_upload_files,
                shortcut_upload_text.as_deref(),
            );
        } else if let Some(text) = shortcut_upload_text {
            attach_input_text(&mut prepared, &text);
        }
        if self.runtime.is_none() {
            match Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("thandy-api")
                .enable_all()
                .build()
            {
                Ok(runtime) => self.runtime = Some(Arc::new(runtime)),
                Err(error) => {
                    self.status = format!("Could not start async runtime: {error}");
                    return Task::none();
                }
            }
        }
        if self.engine.is_none() {
            match ActionEngine::new(4, 25 * 1024 * 1024) {
                Ok(engine) => self.engine = Some(engine),
                Err(error) => {
                    self.status = format!("Could not initialize HTTP client: {error}");
                    return Task::none();
                }
            }
        }
        let runtime = Arc::clone(self.runtime.as_ref().expect("runtime initialized"));
        let engine = self.engine.as_ref().expect("engine initialized").clone();
        let cancellation = CancellationToken::new();
        self.active_cancellation = Some(cancellation.clone());
        self.active_execution = Some(ActiveExecution {
            action_id: launch_action.as_ref().map(|(id, _)| *id),
            action_name: launch_action
                .as_ref()
                .map(|(_, name)| name.clone())
                .unwrap_or_else(|| request_name.clone()),
            request_summary,
            started_at: current_epoch_seconds() as i64,
            started: Instant::now(),
        });
        self.response.clear();
        self.response_headers.clear();
        self.response_status.clear();
        self.response_json = None;
        self.response_raw_json = None;
        self.response_hex_mode = false;
        self.status = "Sending request…".to_owned();
        Task::perform(
            async move {
                runtime
                    .spawn(async move {
                        engine
                            .execute(&prepared.action, prepared.input, cancellation)
                            .await
                    })
                    .await
                    .map_err(|error| format!("execution task failed: {error}"))?
                    .map_err(|error| error.to_string())
            },
            Message::RequestFinished,
        )
    }

    fn apply_json_pointer_to_current_response(&mut self, pointer: Option<&str>) -> bool {
        let Some(raw) = self.response_raw_json.clone() else {
            return false;
        };
        let selected = match pointer {
            Some(pointer) => raw.pointer(pointer).cloned(),
            None => Some(raw),
        };
        let Some(value) = selected else {
            return false;
        };
        let body = thandy_action_engine::ResponseBody::Json(value);
        self.response = body.display_text();
        self.response_bytes = body.bytes();
        self.response_json = match &body {
            thandy_action_engine::ResponseBody::Json(value) => Some(value.clone()),
            _ => None,
        };
        true
    }

    fn show_result(&mut self, result: &ExecutionResult) {
        self.response_status = format!("HTTP {}", result.status);
        self.response = result.body.display_text();
        self.response_content_type = result.content_type.clone();
        self.response_bytes = result.body.bytes().to_vec();
        self.response_json = match &result.body {
            thandy_action_engine::ResponseBody::Json(value) => Some(value.clone()),
            thandy_action_engine::ResponseBody::Text(text) => serde_json::from_str(text).ok(),
            thandy_action_engine::ResponseBody::Binary(_) => None,
        };
        self.response_raw_json = match &result.raw_body {
            Some(thandy_action_engine::ResponseBody::Json(value)) => Some(value.clone()),
            Some(thandy_action_engine::ResponseBody::Text(text)) => serde_json::from_str(text).ok(),
            _ => self.response_json.clone(),
        };
        let body_size = self.response_bytes.len();
        self.status = format!("{} · {} bytes", self.response_status, body_size);
        self.response_headers = result
            .headers
            .iter()
            .map(|(name, value)| format!("{name}: {value}"))
            .collect::<Vec<_>>()
            .join("\n");
    }

    fn inject_runtime_inputs(&self, input: &mut thandy_action_engine::ExecutionInput) {
        let clipboard = self
            .selected_clipboard_text
            .as_ref()
            .and_then(|selected| {
                if let Some(item) = self
                    .clipboard_items
                    .iter()
                    .find(|item| item.identity() == *selected)
                {
                    (!item.is_image()).then(|| item.text.clone())
                } else if selected.starts_with("image:") {
                    None
                } else {
                    Some(selected.clone())
                }
            })
            .or_else(|| {
                self.clipboard_items
                    .iter()
                    .filter(|item| !item.is_image())
                    .max_by_key(|item| item.copied_at)
                    .map(|item| item.text.clone())
            });
        if let Some(text) = clipboard {
            input.values.insert(
                "input.clipboard".to_owned(),
                serde_json::Value::String(text),
            );
        }
        if let Some(vault) = &self.secret_vault {
            for (name, value) in vault.values() {
                input.values.insert(
                    format!("secret.{name}"),
                    serde_json::Value::String(value.to_owned()),
                );
            }
        }
    }

    fn record_execution(
        &mut self,
        meta: Option<&ActiveExecution>,
        status: Option<u16>,
        response_bytes: i64,
        error: Option<String>,
        state: &str,
    ) {
        let Some(meta) = meta else {
            return;
        };
        let record = ExecutionRecord {
            id: Uuid::new_v4().to_string(),
            action_id: meta
                .action_id
                .map(|id| id.to_string())
                .unwrap_or_else(|| "direct".to_owned()),
            action_name: meta.action_name.clone(),
            request_summary: meta.request_summary.clone(),
            state: state.to_owned(),
            status,
            started_at: meta.started_at,
            duration_ms: meta.started.elapsed().as_millis().min(i64::MAX as u128) as i64,
            response_bytes,
            error,
        };
        let recorded = self.storage.borrow_mut().record_execution(&record);
        match recorded {
            Ok(()) => {
                self.execution_records.insert(0, record);
                self.execution_records.truncate(EXECUTION_HISTORY_LIMIT);
                let _ = self
                    .storage
                    .borrow_mut()
                    .prune_executions(EXECUTION_HISTORY_LIMIT);
            }
            Err(error) => self.status = format!("Could not record execution: {error}"),
        }
    }

    fn edit_screenshot(
        &mut self,
        success: &'static str,
        operation: impl FnOnce(&mut screenshot_editor::ScreenshotEditor),
    ) -> Task<Message> {
        let Some(editor) = self.screenshot_editor.as_mut() else {
            self.status = "There is no screenshot to edit.".to_owned();
            return Task::none();
        };
        operation(editor);
        match self.sync_screenshot_preview() {
            Ok(()) => self.status = success.to_owned(),
            Err(error) => self.status = error,
        }
        Task::none()
    }

    fn run_action_with_text(&mut self, action_id: Uuid, text: String) -> Task<Message> {
        let Some(mut action) = self
            .actions
            .iter()
            .find(|action| action.id == action_id)
            .cloned()
        else {
            self.status = "The chained action no longer exists.".to_owned();
            return Task::none();
        };
        if self.active_cancellation.is_some() {
            self.status = "A request is already running.".to_owned();
            return Task::none();
        }
        let mut input = thandy_action_engine::ExecutionInput::default().with_text(text.clone());
        if action
            .execution
            .config
            .get("url")
            .and_then(serde_json::Value::as_str)
            .is_none()
            && let Some(snapshot) = action.platform.get("request_snapshot")
        {
            let request = match serde_json::from_value::<ApiRequest>(snapshot.clone()) {
                Ok(request) => request,
                Err(error) => {
                    self.status = format!("Could not read chained request snapshot: {error}");
                    return Task::none();
                }
            };
            let variables = find_request_path(&self.workspace, Selection::Request(request.id))
                .and_then(|(collection_id, folder_path, request_id)| {
                    effective_variables(&self.workspace, collection_id, &folder_path, request_id)
                        .ok()
                })
                .unwrap_or_else(|| {
                    let mut variables = std::collections::BTreeMap::new();
                    for variable in &self.workspace.variables {
                        if variable.enabled {
                            variables.insert(variable.name.clone(), variable.resolved_value());
                        }
                    }
                    for variable in &request.variables {
                        if variable.enabled {
                            variables.insert(variable.name.clone(), variable.resolved_value());
                        }
                    }
                    variables
                });
            match request.prepare(&variables) {
                Ok(prepared) => {
                    let mut prepared_action = prepared.action;
                    prepared_action.id = action.id;
                    prepared_action.name = action.name.clone();
                    prepared_action.description = action.description.clone();
                    prepared_action.preprocessing = action.preprocessing.clone();
                    prepared_action.outputs = action.outputs.clone();
                    action = prepared_action;
                    input = prepared.input.with_text(text);
                }
                Err(error) => {
                    self.status = format!("Could not prepare chained action: {error}");
                    return Task::none();
                }
            }
        }
        if self.runtime.is_none() {
            match Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("thandy-chain")
                .enable_all()
                .build()
            {
                Ok(runtime) => self.runtime = Some(Arc::new(runtime)),
                Err(error) => {
                    self.status = format!("Could not start async runtime: {error}");
                    return Task::none();
                }
            }
        }
        if self.engine.is_none() {
            match ActionEngine::new(4, 25 * 1024 * 1024) {
                Ok(engine) => self.engine = Some(engine),
                Err(error) => {
                    self.status = format!("Could not initialize HTTP client: {error}");
                    return Task::none();
                }
            }
        }
        let runtime = Arc::clone(self.runtime.as_ref().expect("runtime initialized"));
        let engine = self.engine.as_ref().expect("engine initialized").clone();
        let cancellation = CancellationToken::new();
        self.active_cancellation = Some(cancellation.clone());
        self.active_execution = Some(ActiveExecution {
            action_id: Some(action.id),
            action_name: action.name.clone(),
            request_summary: "chained action".to_owned(),
            started_at: current_epoch_seconds() as i64,
            started: Instant::now(),
        });
        self.response.clear();
        self.response_headers.clear();
        self.response_status.clear();
        self.response_hex_mode = false;
        self.status = format!("Running chained action {}…", action.name);
        self.inject_runtime_inputs(&mut input);
        Task::perform(
            async move {
                runtime
                    .spawn(async move { engine.execute(&action, input, cancellation).await })
                    .await
                    .map_err(|error| format!("execution task failed: {error}"))?
                    .map_err(|error| error.to_string())
            },
            Message::RequestFinished,
        )
    }

    fn view(&self, window_id: iced::window::Id) -> Element<'_, Message> {
        let kind = self
            .windows
            .get(&window_id)
            .copied()
            .unwrap_or(WindowKind::Main);
        let page = match kind {
            WindowKind::ClipboardHistory => self.clipboard_view(window_id),
            WindowKind::ShortcutInput => self.shortcut_input_view(window_id),
            WindowKind::Main => self.main_view(window_id),
        };
        match self.dialog {
            Some(dialog) if dialog.window() == kind => self.dialog_view(page, dialog),
            _ => iced::widget::stack![page].into(),
        }
    }

    fn dialog_view<'a>(
        &'a self,
        page: Element<'a, Message>,
        dialog: Dialog,
    ) -> Element<'a, Message> {
        let (title, description, action) = match dialog {
            Dialog::Create(kind) => (
                format!("New {}", kind.label()),
                match kind {
                    CreateKind::Folder | CreateKind::Request => {
                        let (collection, parent) = self.folder_target();
                        let destination = parent
                            .and_then(|id| {
                                self.workspace
                                    .find_folder(id)
                                    .map(|folder| folder.name.as_str())
                            })
                            .or_else(|| {
                                self.workspace
                                    .find_collection(collection)
                                    .map(|item| item.name.as_str())
                            })
                            .unwrap_or("My APIs");
                        format!("Add this {} to {destination}.", kind.label())
                    }
                    CreateKind::Environment => {
                        "Use separate values for development, staging, or production.".to_owned()
                    }
                    CreateKind::Workspace => {
                        "Keep a separate set of collections, requests, and environments.".to_owned()
                    }
                    CreateKind::Collection => {
                        "Group related requests and folders in this workspace.".to_owned()
                    }
                    CreateKind::Webhook => {
                        "Set up an endpoint to receive requests and return a response.".to_owned()
                    }
                },
                "Create",
            ),
            Dialog::DeleteItem(selection) => (
                "Delete item?".to_owned(),
                format!(
                    "“{}” and any items inside it will be permanently deleted.",
                    self.selection_name(selection).unwrap_or_default()
                ),
                "Delete",
            ),
            Dialog::DeleteWebhook(_) => (
                "Delete webhook?".to_owned(),
                format!(
                    "“{}” and its received requests will be permanently deleted.",
                    self.webhook_name
                ),
                "Delete",
            ),
            Dialog::ClearExecutions => (
                "Clear execution history?".to_owned(),
                "All saved run records will be removed. Your requests and shortcuts will stay."
                    .to_owned(),
                "Clear history",
            ),
            Dialog::ClearCopies(_) => (
                "Clear recent copies?".to_owned(),
                "Thandy will remove recent copies from its history. Favorites will stay."
                    .to_owned(),
                "Clear recent copies",
            ),
        };
        let creating = matches!(dialog, Dialog::Create(_));
        let ready = !creating || !self.dialog_name.trim().is_empty();
        let mut content = column![
            text(title).size(22).color(theme::text_color()),
            text(description).size(13).color(theme::muted()),
        ]
        .spacing(12);
        if creating {
            content = content.push(labeled_control(
                "Name",
                text_input("Enter a name", &self.dialog_name)
                    .id(dialog_name_id())
                    .on_input(Message::DialogNameChanged)
                    .on_submit(Message::SubmitDialog)
                    .padding([8, 10])
                    .style(input_style)
                    .width(Length::Fill),
            ));
        }
        let actions = row![
            iced::widget::Space::new().width(Length::Fill),
            button(self.tr("Cancel")).on_press(Message::CloseDialog),
            button(action)
                .style(if creating {
                    primary_button_style
                } else {
                    danger_button_style
                })
                .on_press_maybe(ready.then_some(Message::SubmitDialog)),
        ]
        .spacing(8);
        modal_overlay(page, content.push(actions), 440, Message::CloseDialog)
    }

    fn main_view(&self, window_id: iced::window::Id) -> Element<'_, Message> {
        let compact = self.window_width < 1100.0;
        let brand = mouse_area(
            row![
                brand_icon(32.0),
                text(self.tr("Thandy")).size(15).color(theme::text_color()),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        )
        .on_press(Message::DragWindow(window_id))
        .interaction(iced::mouse::Interaction::Grab);

        let titlebar = row![
            brand,
            iced::widget::Space::new().width(Length::Fixed(if compact { 8.0 } else { 20.0 })),
            button(text(self.tr("API Studio")).size(12))
                .style(if self.section == AppSection::Api {
                    selected_button_style
                } else {
                    neutral_button_style
                })
                .on_press(Message::SectionChanged(AppSection::Api)),
            button(text(self.tr("Shortcuts")).size(12))
                .style(if self.section == AppSection::Shortcuts {
                    selected_button_style
                } else {
                    neutral_button_style
                })
                .on_press(Message::SectionChanged(AppSection::Shortcuts)),
            button(text(self.tr("Webhooks")).size(12))
                .style(if self.section == AppSection::Webhooks {
                    selected_button_style
                } else {
                    neutral_button_style
                })
                .on_press(Message::SectionChanged(AppSection::Webhooks)),
            button(text(self.tr("History")).size(12))
                .style(if self.section == AppSection::History {
                    selected_button_style
                } else {
                    neutral_button_style
                })
                .on_press(Message::SectionChanged(AppSection::History)),
            button(text(self.tr("MCP")).size(12))
                .style(if self.section == AppSection::Mcp {
                    selected_button_style
                } else {
                    neutral_button_style
                })
                .on_press(Message::SectionChanged(AppSection::Mcp)),
            button(text(self.tr("Settings")).size(12))
                .style(if self.section == AppSection::Settings {
                    selected_button_style
                } else {
                    neutral_button_style
                })
                .on_press(Message::SectionChanged(AppSection::Settings)),
            iced::widget::Space::new().width(Length::Fill),
            text("Ctrl+Alt+H").size(10).color(theme::muted()),
            button(text(self.tr("Clipboard history")).size(12))
                .style(neutral_button_style)
                .on_press(Message::Hotkey(hotkeys::Event::ToggleClipboardHistory,)),
            text("│").size(12).color(theme::border()),
            button("—").on_press(Message::MinimizeWindow(window_id)),
            button("□").on_press(Message::ToggleMaximizeWindow(window_id)),
            button("×")
                .style(danger_button_style)
                .on_press(Message::CloseWindow(window_id)),
        ]
        .spacing(4)
        .align_y(Alignment::Center);

        let content: Element<'_, Message> = match self.section {
            AppSection::Settings => self.settings_view(),
            AppSection::Shortcuts => self.shortcuts_view(),
            AppSection::Webhooks => self.webhooks_view(),
            AppSection::History => self.history_view(),
            AppSection::Mcp => self.mcp_view(),
            AppSection::Api => row![
                container(self.navigation())
                    .width(Length::Fixed(if compact { 232.0 } else { 280.0 }))
                    .height(Length::Fill)
                    .padding(if compact { 8 } else { 10 })
                    .style(sidebar_style),
                column![
                    container(self.editor_panel())
                        .width(Length::Fill)
                        .height(Length::FillPortion(7))
                        .padding(if compact { 8 } else { 10 })
                        .style(panel_style),
                    matches!(self.selection, Selection::Request(_)).then(|| container(
                        self.response_panel()
                    )
                    .width(Length::Fill)
                    .height(Length::FillPortion(3))
                    .padding(if compact { 8 } else { 10 })
                    .style(panel_style)),
                ]
                .spacing(8)
                .width(Length::Fill)
                .height(Length::Fill),
            ]
            .spacing(8)
            .height(Length::Fill)
            .into(),
        };

        let footer = row![
            text("●").size(8).color(theme::accent()),
            text(&self.status).size(11).color(theme::muted()),
        ]
        .spacing(7)
        .align_y(Alignment::Center);

        let mut page = column![container(titlebar).padding([1, 3])]
            .spacing(5)
            .padding(if compact { 4 } else { 6 })
            .width(Length::Fill)
            .height(Length::Fill);
        if self.startup_prompt_pending {
            page = page.push(self.startup_prompt_panel());
        }
        page = page.push(content).push(footer);

        let page: Element<'_, Message> = container(page)
            .style(|_| container::Style {
                background: Some(Background::Color(theme::canvas())),
                ..container::Style::default()
            })
            .width(Length::Fill)
            .height(Length::Fill)
            .into();
        if !self.palette_open {
            return iced::widget::stack![page].into();
        }
        let commands = palette::filter_commands(&self.palette_query);
        let mut list = column![].spacing(2);
        if commands.is_empty() {
            list = list.push(
                text(self.tr("No command matches this search."))
                    .size(12)
                    .color(theme::muted()),
            );
        }
        for (index, command) in commands.iter().enumerate() {
            let selected = index == self.palette_selection;
            let trailing: Element<'_, Message> = if !command.shortcut.is_empty() {
                shortcut_key(command.shortcut)
            } else if selected {
                shortcut_key("↵")
            } else {
                text("").size(1).into()
            };
            let item = row![
                column![
                    text(self.tr(command.title))
                        .size(13)
                        .color(theme::text_color()),
                    text(self.tr(command.hint)).size(11).color(theme::muted()),
                ]
                .spacing(2),
                iced::widget::Space::new().width(Length::Fill),
                trailing,
            ]
            .spacing(8)
            .align_y(Alignment::Center);
            list = list.push(
                button(item)
                    .style(if selected {
                        selected_button_style
                    } else {
                        neutral_button_style
                    })
                    .width(Length::Fill)
                    .on_press(Message::PaletteCommand(command.action)),
            );
        }
        let dialog = column![
            row![
                text(self.tr("COMMAND PALETTE"))
                    .size(10)
                    .color(theme::muted()),
                iced::widget::Space::new().width(Length::Fill),
                text("Ctrl+K · Esc").size(10).color(theme::muted()),
            ]
            .align_y(Alignment::Center),
            input(
                InputTarget::PaletteQuery,
                "Type a command, section or action…",
                &self.palette_query,
            ),
            scrollable(list).height(Length::Fixed(300.0)),
            text("↑ ↓ navigate · Enter run")
                .size(10)
                .color(theme::muted()),
        ]
        .spacing(9);
        modal_overlay(page, dialog, 620, Message::PaletteClose)
    }

    fn history_view(&self) -> Element<'_, Message> {
        let mut rows = column![].spacing(5);
        for record in self.execution_records.iter().take(EXECUTION_HISTORY_LIMIT) {
            let state_color = match record.state.as_str() {
                "COMPLETED" => theme::success(),
                "CANCELLED" => Color::from_rgb8(246, 188, 96),
                _ => theme::danger(),
            };
            let status = record
                .status
                .map(|status| format!("HTTP {status}"))
                .unwrap_or_else(|| "no response".to_owned());
            let mut details = column![
                row![
                    text(record.action_name.clone())
                        .size(13)
                        .color(theme::text_color()),
                    text(record.state.clone()).size(10).color(state_color),
                    iced::widget::Space::new().width(Length::Fill),
                    text(if record.duration_ms >= 1000 {
                        format!("{:.1} s", record.duration_ms as f64 / 1000.0)
                    } else {
                        format!("{} ms", record.duration_ms)
                    })
                    .size(11)
                    .color(theme::muted()),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
                text(record.request_summary.clone())
                    .size(11)
                    .color(theme::muted()),
            ]
            .spacing(2);
            if let Some(error) = &record.error {
                details = details.push(text(error.clone()).size(11).color(theme::danger()));
            }
            rows = rows.push(
                container(
                    row![
                        details.width(Length::Fill),
                        column![
                            text(status).size(10).color(theme::muted()),
                            text(format!(
                                "{} · {} B",
                                format_relative_time(record.started_at),
                                record.response_bytes
                            ))
                            .size(10)
                            .color(theme::muted()),
                        ]
                        .spacing(2)
                        .align_x(Alignment::End),
                    ]
                    .spacing(10)
                    .align_y(Alignment::Center),
                )
                .padding([6, 8])
                .style(elevated_style),
            );
        }
        if self.execution_records.is_empty() {
            rows = rows.push(
                container(
                    column![
                        text(self.tr("No executions recorded yet"))
                            .size(15)
                            .color(theme::text_color()),
                        text(self.tr(
                            "Requests sent from API Studio, shortcuts and chains appear here."
                        ))
                        .size(12)
                        .color(theme::muted()),
                    ]
                    .spacing(5),
                )
                .padding(12),
            );
        }

        container(
            scrollable(
                column![
                    row![
                        column![
                            text(self.tr("Execution History"))
                                .size(24)
                                .color(theme::text_color()),
                            text(self.tr("Local run log with status, duration, size and errors."))
                                .size(12)
                                .color(theme::muted()),
                        ]
                        .spacing(2),
                        iced::widget::Space::new().width(Length::Fill),
                        button(self.tr("Clear history")).on_press_maybe(
                            (!self.execution_records.is_empty())
                                .then_some(Message::OpenDialog(Dialog::ClearExecutions))
                        ),
                    ]
                    .align_y(Alignment::Center),
                    rule::horizontal(1).style(subtle_rule_style),
                    rows,
                ]
                .spacing(10)
                .padding([6, 4]),
            )
            .height(Length::Fill),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .padding(if self.window_width < 1100.0 { 8 } else { 12 })
        .style(panel_style)
        .into()
    }

    fn mcp_view(&self) -> Element<'_, Message> {
        let active_sessions = self
            .mcp_sessions
            .iter()
            .filter(|session| session.revoked_at.is_none())
            .count();
        let mut session_rows = column![].spacing(5);
        for session in &self.mcp_sessions {
            let active = session.revoked_at.is_none();
            let status_color = if active {
                theme::success()
            } else {
                theme::muted()
            };
            let scopes = if session.scopes.is_empty() {
                "no scopes".to_owned()
            } else {
                session.scopes.join(" · ")
            };
            let last_call = session
                .last_call_at
                .map(|timestamp| format!("last call {}", format_relative_time(timestamp / 1000)))
                .unwrap_or_else(|| "never called".to_owned());
            let created = format_relative_time(session.created_at / 1000);
            let mut right = column![
                text(if active { "Active" } else { "Revoked" })
                    .size(10)
                    .color(status_color),
                text(format!("{} · {}", session.transport, session.client_name))
                    .size(10)
                    .color(theme::muted()),
            ]
            .spacing(2)
            .align_x(Alignment::End);
            if active {
                right = right.push(
                    button(text(self.tr("Revoke")).size(11))
                        .style(danger_button_style)
                        .on_press(Message::McpRevokeSession(session.id.clone())),
                );
            }
            let details = column![
                row![
                    text(session.label.clone())
                        .size(13)
                        .color(theme::text_color()),
                    text(session.id.clone()).size(10).color(theme::muted()),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
                text(format!("Scopes: {scopes}"))
                    .size(11)
                    .color(theme::muted()),
                text(format!("created {created} · {last_call}"))
                    .size(10)
                    .color(theme::muted()),
            ]
            .spacing(2);
            session_rows = session_rows.push(
                container(
                    row![details.width(Length::Fill), right]
                        .spacing(10)
                        .align_y(Alignment::Center),
                )
                .padding([6, 8])
                .style(elevated_style),
            );
        }
        if self.mcp_sessions.is_empty() {
            session_rows = session_rows.push(
                container(
                    column![
                        text(self.tr("No MCP sessions yet")).size(15).color(theme::text_color()),
                        text(
                            "Create one with `thandy-mcp sessions create` or start a transport, for example `thandy-mcp --stdio`."
                        )
                        .size(12)
                        .color(theme::muted()),
                    ]
                    .spacing(5),
                )
                .padding(12),
            );
        }

        let mut audit_rows = column![].spacing(4);
        for record in &self.mcp_audit {
            let target = if record.target.is_empty() {
                "—".to_owned()
            } else {
                record.target.clone()
            };
            audit_rows = audit_rows.push(
                container(
                    row![
                        column![
                            text(record.tool.clone())
                                .size(12)
                                .color(theme::text_color()),
                            text(format!("{target} · session {}", record.session_id))
                                .size(10)
                                .color(theme::muted()),
                        ]
                        .spacing(1)
                        .width(Length::Fill),
                        text(format_relative_time(record.timestamp / 1000))
                            .size(10)
                            .color(theme::muted()),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                )
                .padding([5, 8])
                .style(elevated_style),
            );
        }
        if self.mcp_audit.is_empty() {
            audit_rows = audit_rows.push(
                container(
                    text(self.tr("No mutating or execution tool calls recorded yet."))
                        .size(12)
                        .color(theme::muted()),
                )
                .padding(10),
            );
        }

        let mut body = column![
            row![
                column![
                    text(self.tr("MCP Server")).size(24).color(theme::text_color()),
                    text(
                        "Local Model Context Protocol sessions, scoped bearer credentials and append-only tool audit."
                    )
                    .size(12)
                    .color(theme::muted()),
                ]
                .spacing(2),
                iced::widget::Space::new().width(Length::Fill),
                button(self.tr("Refresh")).on_press(Message::McpRefresh),
            ]
            .align_y(Alignment::Center),
            rule::horizontal(1).style(subtle_rule_style),
        ]
        .spacing(10)
        .padding([6, 4]);
        if !self.mcp_feedback.is_empty() {
            body = body.push(
                text(self.mcp_feedback.clone())
                    .size(11)
                    .color(theme::muted()),
            );
        }
        body = body.push(
            container(
                column![
                    row![
                        text(self.tr("Sessions"))
                            .size(14)
                            .color(theme::text_color()),
                        iced::widget::Space::new().width(Length::Fill),
                        text(format!(
                            "{active_sessions} active · {} total",
                            self.mcp_sessions.len()
                        ))
                        .size(10)
                        .color(theme::muted()),
                    ]
                    .align_y(Alignment::Center),
                    session_rows,
                ]
                .spacing(8),
            )
            .padding(10)
            .style(elevated_style),
        );
        body = body.push(
            container(
                column![
                    row![
                        text(self.tr("Audit log")).size(14).color(theme::text_color()),
                        iced::widget::Space::new().width(Length::Fill),
                        text(format!("{} recent entries", self.mcp_audit.len()))
                            .size(10)
                            .color(theme::muted()),
                    ]
                    .align_y(Alignment::Center),
                    text("Only mutating and execution tool calls are recorded; reads are not audited.")
                        .size(11)
                        .color(theme::muted()),
                    audit_rows,
                ]
                .spacing(8),
            )
            .padding(10)
            .style(elevated_style),
        );

        container(scrollable(body).height(Length::Fill))
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(if self.window_width < 1100.0 { 8 } else { 12 })
            .style(panel_style)
            .into()
    }

    fn settings_view(&self) -> Element<'_, Message> {
        let mut language_buttons = row![].spacing(6);
        for locale in i18n::Locale::ALL {
            language_buttons = language_buttons.push(
                button(locale.label())
                    .style(if self.locale == locale {
                        selected_button_style
                    } else {
                        neutral_button_style
                    })
                    .on_press(Message::LocaleChanged(locale)),
            );
        }
        let appearance = column![
            text(self.tr("Appearance")).size(17).color(theme::text_color()),
            text(self.tr("Choose a light or dark theme and the interface language. Changes apply immediately and are saved on this device."))
                .size(12)
                .color(theme::muted()),
            row![
                labeled_control(
                    self.tr("Theme"),
                    row![
                        button(self.tr("Dark theme"))
                            .style(if self.theme_mode == theme::ThemeMode::Dark {
                                selected_button_style
                            } else {
                                neutral_button_style
                            })
                            .on_press(Message::ThemeModeChanged(theme::ThemeMode::Dark)),
                        button(self.tr("Light theme"))
                            .style(if self.theme_mode == theme::ThemeMode::Light {
                                selected_button_style
                            } else {
                                neutral_button_style
                            })
                            .on_press(Message::ThemeModeChanged(theme::ThemeMode::Light)),
                    ]
                    .spacing(6),
                ),
                labeled_control(self.tr("Language"), language_buttons),
            ]
            .spacing(18)
            .align_y(Alignment::End),
        ]
        .spacing(8);
        let mut secret_rows = column![].spacing(4);
        if let Some(vault) = &self.secret_vault {
            let mut count = 0;
            for name in vault.names() {
                count += 1;
                secret_rows = secret_rows.push(
                    row![
                        text(format!("{{{{secret.{name}}}}}"))
                            .font(iced::Font::MONOSPACE)
                            .size(12)
                            .color(theme::text_color()),
                        iced::widget::Space::new().width(Length::Fill),
                        text("••••••••").size(12).color(theme::muted()),
                        button(self.tr("Delete")).on_press(Message::DeleteSecret(name.to_owned())),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                );
            }
            if count == 0 {
                secret_rows = secret_rows.push(
                    text(self.tr("No secrets stored yet."))
                        .size(12)
                        .color(theme::muted()),
                );
            }
        } else {
            secret_rows = secret_rows.push(
                text(self.tr("The encrypted vault could not be opened."))
                    .size(12)
                    .color(theme::danger()),
            );
        }
        let secrets = column![
            text(self.tr("Encrypted secret vault")).size(17).color(theme::text_color()),
            text("Secrets are encrypted with age on this device and referenced as {{secret.NAME}} in requests, headers, bodies and shortcuts.")
                .size(12)
                .color(theme::muted()),
            secret_rows,
            row![
                labeled_control(self.tr("Secret name"),
                    input(InputTarget::SecretName, "e.g. API_TOKEN", &self.secret_name)),
                labeled_control(self.tr("Secret value"),
                    input(InputTarget::SecretValue, "Enter a value", &self.secret_value).secure(true)),
                button(self.tr("Save secret"))
                    .style(primary_button_style)
                    .on_press(Message::SaveSecret),
            ]
            .spacing(8)
            .align_y(Alignment::End),
            text(if self.secret_feedback.is_empty() {
                "Values are never written to workspace JSON or SQLite settings."
            } else {
                &self.secret_feedback
            })
            .size(11)
            .color(if self.secret_feedback.is_empty() {
                theme::muted()
            } else {
                theme::accent()
            }),
        ]
        .spacing(8);

        let clipboard_settings = column![
            text(self.tr("Clipboard history")).size(17).color(theme::text_color()),
            text(self.tr("Copied text, PNG images, files and rich HTML are stored locally. Pause monitoring for private sessions or enable the token filter for text."))
                .size(12)
                .color(theme::muted()),
            row![
                labeled_control("Recent item limit (10–1,000)",
                    input(InputTarget::ClipboardLimit, "100", &self.clipboard_limit_input)
                        .width(Length::Fixed(180.0))),
                checkbox(self.clipboard_paused)
                    .label(self.tr("Pause monitoring"))
                    .on_toggle(Message::ClipboardPauseToggled),
                checkbox(self.clipboard_skip_sensitive)
                    .label(self.tr("Skip token-like values"))
                    .on_toggle(Message::ClipboardSkipSensitiveToggled),
            ]
            .spacing(14)
            .align_y(Alignment::End),
            row![
                button(self.tr("Clear recent copies")).on_press_maybe(
                    self.clipboard_items.iter().any(|item| !item.favorite).then_some(
                        Message::OpenDialog(Dialog::ClearCopies(WindowKind::Main)),
                    ),
                ),
                text(format!("{} items stored", self.clipboard_items.len()))
                    .size(11)
                    .color(theme::muted()),
            ]
            .spacing(10)
            .align_y(Alignment::Center),
        ]
        .spacing(8);

        let backup = column![
            text(self.tr("Local database"))
                .size(17)
                .color(theme::text_color()),
            text(self.tr("Write a consistent SQLite backup to the Thandy data folder."))
                .size(12)
                .color(theme::muted()),
            button(self.tr("Back up database")).on_press(Message::BackupDatabase),
        ]
        .spacing(7);

        let transfer = column![
            text(self.tr("Encrypted transfer"))
                .size(17)
                .color(theme::text_color()),
            text(self.tr("Export the current selection or import a Thandy archive."))
                .size(12)
                .color(theme::muted()),
            row![
                labeled_control(
                    "Export passphrase",
                    input(
                        InputTarget::ExportPassword,
                        "Choose a passphrase",
                        &self.export_password
                    )
                    .secure(true)
                ),
                button(if self.export_busy {
                    "Encrypting…"
                } else {
                    "Export selection"
                })
                .style(primary_button_style)
                .on_press_maybe((!self.export_busy).then_some(Message::Export)),
            ]
            .spacing(8)
            .align_y(Alignment::End),
            row![
                labeled_control(
                    "Import passphrase",
                    input(
                        InputTarget::ImportPassword,
                        "Enter the archive passphrase",
                        &self.import_password
                    )
                    .secure(true)
                ),
                button(if self.import_busy {
                    "Opening…"
                } else {
                    "Import archive"
                })
                .on_press_maybe((!self.import_busy).then_some(Message::Import)),
            ]
            .spacing(8)
            .align_y(Alignment::End),
        ]
        .spacing(8);

        let postman_notes: Element<'_, Message> = if self.postman_warnings.is_empty() {
            text("Postman scripts, events, examples and unsupported fields are kept in the workspace for future round-trips.")
                .size(11)
                .color(theme::muted())
                .into()
        } else {
            let mut notes = column![
                row![
                    text(format!(
                        "{} note{} from the last Postman import",
                        self.postman_warnings.len(),
                        if self.postman_warnings.len() == 1 {
                            ""
                        } else {
                            "s"
                        }
                    ))
                    .size(11)
                    .color(theme::accent()),
                    iced::widget::Space::new().width(Length::Fill),
                    button(self.tr("Dismiss"))
                        .style(neutral_button_style)
                        .on_press(Message::ClearPostmanWarnings),
                ]
                .align_y(Alignment::Center),
            ]
            .spacing(4);
            for warning in self.postman_warnings.iter().take(8) {
                notes = notes.push(text(format!("• {warning}")).size(11).color(theme::muted()));
            }
            if self.postman_warnings.len() > 8 {
                notes = notes.push(
                    text(format!(
                        "…and {} more note{}.",
                        self.postman_warnings.len() - 8,
                        if self.postman_warnings.len() - 8 == 1 {
                            ""
                        } else {
                            "s"
                        }
                    ))
                    .size(11)
                    .color(theme::muted()),
                );
            }
            container(notes).padding(8).style(elevated_style).into()
        };
        let selection_label = match self.selection {
            Selection::Workspace => format!("workspace · {}", self.workspace.name),
            _ => self
                .selection_name(self.selection)
                .unwrap_or_else(|| "selected item".to_owned()),
        };
        let postman = column![
            text(self.tr("Postman")).size(17).color(theme::text_color()),
            text("Import a Postman Collection (v2.1), environment, globals, or data dump. Export the selected item as Postman collection JSON.")
                .size(12)
                .color(theme::muted()),
            text(format!("Export selection: {selection_label}"))
                .size(11)
                .color(theme::muted()),
            row![
                button(if self.postman_busy {
                    "Working…"
                } else {
                    "Import Postman JSON"
                })
                .style(primary_button_style)
                .on_press_maybe((!self.postman_busy).then_some(Message::PostmanImport)),
                button(self.tr("Export Postman JSON"))
                    .on_press_maybe((!self.postman_busy).then_some(Message::PostmanExport)),
                button(self.tr("Export active environment"))
                    .on_press_maybe(
                        (!self.postman_busy && self.workspace.active_environment.is_some())
                            .then_some(Message::PostmanExportEnvironment)
                    ),
            ]
            .spacing(8)
            .wrap(),
            postman_notes,
        ]
        .spacing(8);

        let shortcuts = column![
            text(self.tr("Keyboard shortcuts"))
                .size(17)
                .color(theme::text_color()),
            row![
                text(self.tr("Clipboard history"))
                    .size(13)
                    .color(theme::text_color()),
                iced::widget::Space::new().width(Length::Fill),
                shortcut_key("Ctrl + Alt + H"),
            ]
            .align_y(Alignment::Center),
            row![
                text(self.tr("Show or hide Thandy"))
                    .size(13)
                    .color(theme::text_color()),
                iced::widget::Space::new().width(Length::Fill),
                shortcut_key("Ctrl + Alt + K"),
            ]
            .align_y(Alignment::Center),
            row![
                text(self.tr("Favorite last clipboard item"))
                    .size(13)
                    .color(theme::text_color()),
                iced::widget::Space::new().width(Length::Fill),
                shortcut_key("Ctrl + Alt + F"),
            ]
            .align_y(Alignment::Center),
            button(self.tr("Reapply global shortcuts")).on_press(Message::RefreshShortcuts),
        ]
        .spacing(8);

        let startup = column![
            text(self.tr("Startup")).size(17).color(theme::text_color()),
            checkbox(self.startup_enabled)
                .label(self.tr("Start Thandy when I sign in"))
                .on_toggle(Message::StartupSettingChanged),
        ]
        .spacing(8);

        let shortcuts_export = column![
            text(self.tr("Saved shortcuts"))
                .size(17)
                .color(theme::text_color()),
            text(self.tr("Export all saved shortcuts as an encrypted Thandy file."))
                .size(12)
                .color(theme::muted()),
            button(self.tr("Export all shortcuts")).on_press(Message::ExportAllShortcuts),
        ]
        .spacing(8);

        let webhook_history = column![
            text(self.tr("Webhook history"))
                .size(17)
                .color(theme::text_color()),
            text(self.tr("Choose how many received requests Thandy keeps locally."))
                .size(12)
                .color(theme::muted()),
            labeled_control(
                "Request limit (1–1,000)",
                input(
                    InputTarget::WebhookRetention,
                    "20",
                    &self.webhook_retention_input
                )
                .width(Length::Fixed(180.0))
            ),
        ]
        .spacing(7);

        container(
            scrollable(
                column![
                    text(self.tr("Settings"))
                        .size(24)
                        .color(theme::text_color()),
                    text(self.tr("Local preferences and encrypted data transfer."))
                        .size(12)
                        .color(theme::muted()),
                    rule::horizontal(1).style(subtle_rule_style),
                    appearance,
                    rule::horizontal(1).style(subtle_rule_style),
                    clipboard_settings,
                    rule::horizontal(1).style(subtle_rule_style),
                    secrets,
                    rule::horizontal(1).style(subtle_rule_style),
                    backup,
                    rule::horizontal(1).style(subtle_rule_style),
                    transfer,
                    rule::horizontal(1).style(subtle_rule_style),
                    postman,
                    rule::horizontal(1).style(subtle_rule_style),
                    shortcuts,
                    rule::horizontal(1).style(subtle_rule_style),
                    startup,
                    rule::horizontal(1).style(subtle_rule_style),
                    shortcuts_export,
                    rule::horizontal(1).style(subtle_rule_style),
                    webhook_history,
                ]
                .spacing(12)
                .padding(iced::Padding {
                    top: 6.0,
                    right: 16.0,
                    bottom: 6.0,
                    left: 4.0,
                }),
            )
            .height(Length::Fill),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .padding(if self.window_width < 1100.0 { 8 } else { 12 })
        .style(panel_style)
        .into()
    }

    fn shortcuts_view(&self) -> Element<'_, Message> {
        let shortcuts = self
            .actions
            .iter()
            .filter(|action| action.trigger.kind == "global_shortcut")
            .collect::<Vec<_>>();
        let mut list = column![].spacing(3);
        if shortcuts.is_empty() {
            list = list.push(
                text(self.tr("Your saved shortcuts will appear here."))
                    .size(12)
                    .color(theme::muted()),
            );
        } else {
            for action in shortcuts {
                let active = self.selection == Selection::Shortcut(action.id);
                let hotkey = action
                    .trigger
                    .config
                    .get("hotkey")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let meta = if hotkey.is_empty() {
                    shortcut_input_label(&action.input.kind).to_owned()
                } else {
                    format!("{hotkey}  ·  {}", shortcut_input_label(&action.input.kind))
                };
                list = list.push(
                    button(
                        row![
                            text("↗").size(13).color(theme::accent()),
                            column![
                                text(&action.name).size(12).color(theme::text_color()),
                                text(meta).size(10).color(theme::muted()),
                            ]
                            .spacing(2),
                        ]
                        .spacing(8)
                        .align_y(Alignment::Center),
                    )
                    .style(if active {
                        selected_button_style
                    } else {
                        neutral_button_style
                    })
                    .on_press(Message::Select(Selection::Shortcut(action.id)))
                    .width(Length::Fill),
                );
            }
        }
        let sidebar = column![
            row![
                text(self.tr("MY SHORTCUTS")).size(11).color(theme::muted()),
                iced::widget::Space::new().width(Length::Fill),
                button(text(self.tr("＋ New shortcut")).size(12))
                    .style(accent_button_style)
                    .on_press(Message::CreateRequestShortcut),
            ]
            .align_y(Alignment::Center),
            scrollable(list).height(Length::Fill),
        ]
        .spacing(8)
        .height(Length::Fill);

        let editing_existing = self.shortcut_editing_id.is_some();
        let selected_action = self
            .shortcut_editing_id
            .and_then(|id| self.actions.iter().find(|action| action.id == id));
        let form_open = self.shortcut_form_open || editing_existing;
        let details: Element<'_, Message> = if form_open {
            let selected_request = self
                .shortcut_request_id
                .and_then(|id| self.workspace.find_request(id));
            let request_label = selected_request.map_or_else(
                || "No request chosen yet".to_owned(),
                |request| format!("{}  ·  {} {}", request.name, request.method, request.url),
            );
            let input_label = shortcut_input_label(self.shortcut_input_kind.provider_kind());
            let request_phrase = selected_request.map_or_else(
                || "the request you pick in step 2".to_owned(),
                |request| format!("{} ({} {})", request.name, request.method, request.url),
            );
            let background_audio =
                matches!(self.shortcut_input_kind, ShortcutInputKind::AudioRecording)
                    && self.shortcut_hold_to_record;
            let summary_line = if self.shortcut_hotkey.is_empty() {
                if background_audio {
                    format!(
                        "Record audio in the background and send it to {request_phrase} when you release the key — the trigger key is still missing."
                    )
                } else {
                    format!(
                        "Capture {input_label}, send it to {request_phrase} — the trigger key is still missing."
                    )
                }
            } else if background_audio {
                format!(
                    "Hold {} to record in the background and send the audio to {} when you release it.",
                    self.shortcut_hotkey, request_phrase
                )
            } else {
                format!(
                    "Press {} to capture {input_label} and send it to {request_phrase}.",
                    self.shortcut_hotkey
                )
            };

            let summary = container(
                column![
                    text(self.tr("AT A GLANCE")).size(10).color(theme::muted()),
                    text(summary_line).size(12).color(theme::text_color()),
                    text("The key works from any app while Thandy is running.")
                        .size(11)
                        .color(theme::muted()),
                ]
                .spacing(4),
            )
            .padding([10, 12])
            .width(Length::Fill)
            .style(|_| container::Style {
                background: Some(Background::Color(theme::accent_dark())),
                border: Border::default().rounded(6),
                ..container::Style::default()
            });

            let mut capture_controls = column![
                iced::widget::pick_list(
                    ShortcutInputKind::ALL,
                    Some(self.shortcut_input_kind),
                    Message::ShortcutInputKindChanged,
                )
                .text_size(13)
                .padding([7, 9])
                .style(method_pick_style)
                .menu_style(pick_menu_style)
                .width(Length::Fill),
                text(format!(
                    "{}: {}",
                    self.shortcut_input_kind,
                    self.shortcut_input_kind.explanation()
                ))
                .size(11)
                .color(theme::muted()),
            ]
            .spacing(6);
            if matches!(self.shortcut_input_kind, ShortcutInputKind::AudioRecording) {
                capture_controls = capture_controls
                    .push(
                        checkbox(self.shortcut_hold_to_record)
                            .label(self.tr("Start recording when I press the shortcut"))
                            .text_size(13)
                            .on_toggle(Message::ShortcutHoldToRecordToggled),
                    )
                    .push(
                        text(if self.shortcut_hold_to_record {
                            "Records in the background while you hold the key and sends automatically when you release it. If keyboard repeat is off, press once to start and again to send."
                        } else {
                            "Opens the small audio window so you can record, review and send manually."
                        })
                        .size(11)
                        .color(theme::muted()),
                    );
            }
            let capture_step = shortcut_step(
                "STEP 1",
                "What should this shortcut capture?",
                "Pick where the content comes from. Screenshot, audio and text/file can open a small window first; clipboard, selected text and background recording are collected silently.",
                capture_controls.into(),
            );

            let request_step = shortcut_step(
                "STEP 2",
                "Which request receives it?",
                match self.shortcut_input_kind {
                    ShortcutInputKind::AudioRecording if self.shortcut_hold_to_record => {
                        "Choose a saved request with an upload URL. When you release the shortcut, the recording is uploaded automatically as multipart form data."
                    }
                    ShortcutInputKind::Screenshot
                    | ShortcutInputKind::AudioRecording
                    | ShortcutInputKind::SelectedFile => {
                        "Choose a saved request with an upload URL. Thandy sends the file as multipart form data."
                    }
                    ShortcutInputKind::TextFile => {
                        "Choose a saved request. Text is available as {{input.text}}; attachments are sent as multipart form data."
                    }
                    _ => {
                        "Choose a saved request. Use {{input.text}} in its body to include the captured text."
                    }
                },
                column![
                    button(
                        row![
                            column![
                                text(request_label).size(13).color(theme::text_color()),
                                text(if selected_request.is_some() {
                                    "Click to choose another request"
                                } else {
                                    "Choose from the requests saved in API Studio"
                                })
                                .size(10)
                                .color(theme::muted()),
                            ]
                            .spacing(3),
                            iced::widget::Space::new().width(Length::Fill),
                            text("⌕").size(20).color(theme::accent()),
                        ]
                        .align_y(Alignment::Center),
                    )
                    .style(if selected_request.is_some() {
                        selected_button_style
                    } else {
                        neutral_button_style
                    })
                    .on_press(Message::ToggleShortcutRequestPicker)
                    .width(Length::Fill)
                    .padding([8, 10]),
                ]
                .spacing(6)
                .into(),
            );

            let clear_key: Element<'_, Message> = if self.shortcut_hotkey.is_empty() {
                iced::widget::Space::new().into()
            } else {
                button(self.tr("Clear"))
                    .on_press(Message::ClearShortcutKey)
                    .into()
            };
            let trigger_input = if self.shortcut_capture_active {
                text_input("Press your shortcut…", "")
                    .style(input_style)
                    .size(13)
                    .padding([7, 9])
            } else {
                input(
                    InputTarget::ShortcutHotkey,
                    "e.g. Ctrl+Alt+R or Ctrl+Space",
                    &self.shortcut_hotkey,
                )
            };
            let key_step = shortcut_step(
                "STEP 3",
                "Choose the trigger key and name it",
                "The key works from any app while Thandy is running. The name appears in the list on the left.",
                column![
                    text(self.tr("Trigger key")).size(12).color(theme::muted()),
                    row![
                        trigger_input.width(Length::Fill),
                        button(if self.shortcut_capture_active {
                            "Stop recording"
                        } else {
                            "Record keys"
                        })
                        .style(if self.shortcut_capture_active {
                            selected_button_style
                        } else {
                            neutral_button_style
                        })
                        .padding([8, 12])
                        .on_press(if self.shortcut_capture_active {
                            Message::CancelShortcutKeyCapture
                        } else {
                            Message::StartShortcutKeyCapture
                        }),
                        clear_key,
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                    text(if !self.shortcut_hotkey_feedback.is_empty() {
                        self.shortcut_hotkey_feedback.as_str()
                    } else if self.shortcut_capture_active {
                        "Hold Ctrl, Alt, Shift, or Super and press a letter, number, Space, or F1–F12. Press Esc to cancel."
                    } else {
                        "Record or type a shortcut. Use left Alt on keyboards with AltGr. If the desktop uses a combination, choose another one."
                    })
                    .size(11)
                    .width(Length::Fill)
                    .color(if self.shortcut_hotkey_feedback.is_empty() {
                        theme::muted()
                    } else {
                        theme::danger()
                    }),
                    text(self.tr("Shortcut name")).size(12).color(theme::muted()),
                    input(
                        InputTarget::ShortcutName,
                        "e.g. Send screenshot to support",
                        &self.shortcut_name,
                    ),
                ]
                .spacing(7)
                .into(),
            );

            let advanced_content: Element<'_, Message> = column![
                text(self.tr("Fixed file (optional)")).size(12).color(theme::muted()),
                row![
                    button(if self.shortcut_file_path.is_empty() {
                        "No file selected · use the input window instead"
                    } else {
                        self.shortcut_file_path.as_str()
                    })
                    .width(Length::Fill)
                    .on_press(Message::PickShortcutFile),
                    button(self.tr("Choose file"))
                        .style(selected_button_style)
                        .on_press(Message::PickShortcutFile),
                    button(self.tr("Clear")).on_press(Message::ClearShortcutFile),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
                text("When set, Thandy always sends this file as multipart `file` and skips the input window.")
                    .size(11)
                    .color(theme::muted()),
                text(self.tr("Transform the text before sending")).size(12).color(theme::muted()),
                row![
                    checkbox(self.shortcut_preprocess_trim)
                        .label(self.tr("Trim"))
                        .on_toggle(Message::ShortcutTrimToggled),
                    checkbox(self.shortcut_preprocess_uppercase)
                        .label(self.tr("Uppercase"))
                        .on_toggle(Message::ShortcutUppercaseToggled),
                    checkbox(self.shortcut_preprocess_strip_html)
                        .label(self.tr("Strip HTML"))
                        .on_toggle(Message::ShortcutStripHtmlToggled),
                    checkbox(self.shortcut_preprocess_base64)
                        .label(self.tr("Base64 encode"))
                        .on_toggle(Message::ShortcutBase64Toggled),
                ]
                .spacing(12)
                .wrap(),
                text(self.tr("JSON field to show and copy (optional)")).size(12).color(theme::muted()),
                input(
                    InputTarget::ShortcutJsonPointer,
                    "e.g. result.text or /result/text",
                    &self.shortcut_json_pointer,
                ),
                text("When set, both the response display and the clipboard receive only this field. Leave empty to use the whole response.")
                    .size(11)
                    .color(theme::muted()),
                text(self.tr("After the response")).size(12).color(theme::muted()),
                row![
                    checkbox(self.shortcut_output_copy)
                        .label(self.tr("Copy response to clipboard"))
                        .on_toggle(Message::ShortcutOutputCopyToggled),
                    checkbox(self.shortcut_output_notify)
                        .label(self.tr("Notify"))
                        .on_toggle(Message::ShortcutOutputNotifyToggled),
                    input(
                        InputTarget::ShortcutOutputSave,
                        "Save result to file · optional path",
                        &self.shortcut_output_save,
                    )
                    .width(Length::Fill),
                ]
                .spacing(10)
                .align_y(Alignment::Center),
                text("Copy response to clipboard is on by default. It copies the selected JSON field, or the whole response when no field is set.")
                    .size(11)
                    .color(theme::muted()),
                text("Paths support {timestamp}, {date} and {action}. Relative paths are saved under the Thandy data folder.")
                    .size(11)
                    .color(theme::muted()),
            ]
            .spacing(8)
            .into();
            let advanced_body: Element<'_, Message> = if self.shortcut_show_advanced {
                advanced_content
            } else {
                text("Fixed file, JSON field, text cleanup, and response outputs.")
                    .size(11)
                    .color(theme::muted())
                    .into()
            };
            let advanced = container(
                column![
                    button(if self.shortcut_show_advanced {
                        "▾ Hide advanced options"
                    } else {
                        "▸ Show advanced options"
                    })
                    .on_press(Message::ToggleShortcutAdvanced),
                    advanced_body,
                ]
                .spacing(8),
            )
            .padding(10)
            .width(Length::Fill)
            .style(panel_style);

            let mut form = column![
                text(if editing_existing {
                    "Edit shortcut"
                } else {
                    "New shortcut"
                })
                .size(23)
                .color(theme::text_color()),
                text("Build it in three steps: choose what to capture, the request that receives it, and the key that triggers it.")
                    .size(12)
                    .color(theme::muted()),
                summary,
                capture_step,
                request_step,
                key_step,
                advanced,
            ]
            .spacing(10)
            .padding([0, 2]);
            if editing_existing {
                form = form.push(
                    text(selected_action.map_or("", |action| action.description.as_str()))
                        .size(12)
                        .color(theme::muted()),
                );
            }
            form = form.push(
                text("Saved shortcuts appear on the left and keep working even when the main window is closed.")
                    .size(11)
                    .color(theme::muted()),
            );
            let issues = self.shortcut_form_issues();
            let validation: Element<'_, Message> = if issues.is_empty() {
                container(
                    row![
                        text("✓").size(13).color(theme::success()),
                        text("Everything is set. Save to register this key with GNOME.")
                            .size(11)
                            .color(theme::success()),
                    ]
                    .spacing(7)
                    .align_y(Alignment::Center),
                )
                .padding([7, 10])
                .width(Length::Fill)
                .style(|_| container::Style {
                    background: Some(Background::Color(theme::active_tokens().status_success_bg)),
                    border: Border::default().rounded(6),
                    ..container::Style::default()
                })
                .into()
            } else {
                let mut checklist =
                    column![text("TO FINISH").size(10).color(theme::muted())].spacing(3);
                for issue in &issues {
                    checklist = checklist.push(
                        text(format!("• {issue}"))
                            .size(11)
                            .color(theme::text_color()),
                    );
                }
                checklist = checklist.push(
                    text("Saving now would stop on the first item above.")
                        .size(10)
                        .color(theme::muted()),
                );
                container(checklist)
                    .padding([7, 10])
                    .width(Length::Fill)
                    .style(|_| container::Style {
                        background: Some(Background::Color(
                            theme::active_tokens().status_danger_bg,
                        )),
                        border: Border::default().rounded(6),
                        ..container::Style::default()
                    })
                    .into()
            };
            let mut form_actions = row![
                button(self.tr("Save shortcut"))
                    .style(primary_button_style)
                    .on_press(Message::SaveRequestShortcut),
                button(self.tr("Cancel")).on_press(Message::CancelShortcutEdit),
                iced::widget::Space::new().width(Length::Fill),
            ]
            .spacing(9)
            .align_y(Alignment::Center);
            if let Some(id) = self.shortcut_editing_id {
                form_actions = form_actions
                    .push(
                        container(
                            iced::widget::Space::new()
                                .width(Length::Fixed(1.0))
                                .height(Length::Fixed(18.0)),
                        )
                        .style(|_| container::Style {
                            background: Some(Background::Color(theme::border())),
                            ..container::Style::default()
                        }),
                    )
                    .push(button(self.tr("Run request")).on_press(Message::RunRequestShortcut(id)))
                    .push(button(self.tr("Export…")).on_press(Message::ContextAction(
                        Selection::Shortcut(id),
                        ContextAction::Export,
                    )))
                    .push(
                        button(self.tr("Delete"))
                            .style(danger_button_style)
                            .on_press(Message::OpenDialog(Dialog::DeleteItem(
                                Selection::Shortcut(id),
                            ))),
                    );
            }
            if let Some(action) = selected_action {
                form = form.push(
                    text(format!("Saved shortcut · {}", action.id))
                        .size(10)
                        .color(theme::muted()),
                );
            }
            column![
                scrollable(form.padding(iced::Padding {
                    right: 12.0,
                    bottom: 10.0,
                    ..iced::Padding::default()
                }))
                .height(Length::Fill),
                validation,
                form_actions,
            ]
            .spacing(8)
            .height(Length::Fill)
            .into()
        } else {
            let selected = match self.selection {
                Selection::Shortcut(id) => self.actions.iter().find(|item| item.id == id),
                _ => None,
            };
            if let Some(action) = selected {
                let request_id = request_id_from_shortcut(action);
                let request_summary = request_id
                    .and_then(|id| self.workspace.find_request(id))
                    .map(|request| {
                        format!("{}  ·  {} {}", request.name, request.method, request.url)
                    })
                    .unwrap_or_else(|| {
                        format!("{} input", shortcut_input_label(&action.input.kind))
                    });
                let hotkey_label = action
                    .trigger
                    .config
                    .get("hotkey")
                    .and_then(serde_json::Value::as_str)
                    .map(|hotkey| format!("Press {hotkey} to run this action."))
                    .unwrap_or_else(|| "No keyboard shortcut is assigned yet.".to_owned());
                column![
                    text(&action.name).size(24).color(theme::text_color()),
                    text(format!("{} input", shortcut_input_label(&action.input.kind)))
                        .size(12)
                        .color(theme::accent()),
                    text(request_summary).size(13).color(theme::muted()),
                    text(hotkey_label).size(12).color(theme::accent()),
                    if request_id.is_none() {
                        text("This input type is saved as an action, but its runtime is not available yet.")
                            .size(12)
                            .color(theme::muted())
                    } else {
                        text(action.description.as_str()).size(12).color(theme::muted())
                    },
                    row![
                        button(self.tr("Run request"))
                            .style(accent_button_style)
                            .on_press_maybe(request_id.map(|_| Message::RunRequestShortcut(action.id))),
                        button(self.tr("Edit"))
                            .on_press_maybe(request_id.map(|_| Message::Select(Selection::Shortcut(action.id)))),
                        iced::widget::Space::new().width(Length::Fill),
                        button(self.tr("Export…")).on_press(Message::ContextAction(
                            Selection::Shortcut(action.id),
                            ContextAction::Export,
                        )),
                        button(self.tr("Delete")).style(danger_button_style).on_press(
                            Message::ContextAction(
                                Selection::Shortcut(action.id),
                                ContextAction::Delete,
                            )
                        ),
                    ]
                    .spacing(10)
                    .align_y(Alignment::Center),
                ]
                .spacing(12)
                .into()
            } else {
                let cards = [
                    (
                        "Screenshot",
                        "Capture the screen, crop or annotate, then send.",
                        ShortcutInputKind::Screenshot,
                    ),
                    (
                        "Audio recording",
                        "Record your voice or attach an audio file.",
                        ShortcutInputKind::AudioRecording,
                    ),
                    (
                        "Text / file",
                        "Type text or attach files in a small window.",
                        ShortcutInputKind::TextFile,
                    ),
                    (
                        "Clipboard text",
                        "Send the text that is already copied — no window opens.",
                        ShortcutInputKind::Clipboard,
                    ),
                    (
                        "Selected text",
                        "Send the text you highlighted in another app.",
                        ShortcutInputKind::SelectedText,
                    ),
                    (
                        "Selected file",
                        "Send the file you copied in your file manager.",
                        ShortcutInputKind::SelectedFile,
                    ),
                ];
                let columns = if self.window_width < 760.0 {
                    1
                } else if self.window_width < 1100.0 {
                    2
                } else {
                    3
                };
                let mut grid = column![].spacing(8).width(Length::Fill);
                for chunk in cards.chunks(columns) {
                    grid = grid.push(
                        row(chunk.iter().map(|(title, description, kind)| {
                            shortcut_input_card(
                                title,
                                description,
                                "Configure",
                                Some(Message::CreateRequestShortcutWithInput(*kind)),
                            )
                        }))
                        .spacing(8)
                        .width(Length::Fill),
                    );
                }
                let input_cards: Element<'_, Message> = grid.into();
                column![
                    text(self.tr("Shortcuts")).size(25).color(theme::text_color()),
                    text("A shortcut is a trigger key + a capture + a saved request. Press the key anywhere and Thandy gathers the input, runs the request, and applies the outputs you chose.")
                        .size(13)
                        .color(theme::muted()),
                    container(
                        row![
                            text("1  Press the key").size(12).color(theme::text_color()),
                            text("→").size(12).color(theme::muted()),
                            text("2  Capture the input").size(12).color(theme::text_color()),
                            text("→").size(12).color(theme::muted()),
                            text("3  Run the request").size(12).color(theme::text_color()),
                            text("→").size(12).color(theme::muted()),
                            text("4  Show, copy or notify").size(12).color(theme::text_color()),
                        ]
                        .spacing(8)
                        .align_y(Alignment::Center)
                        .wrap(),
                    )
                    .padding([10, 12])
                    .width(Length::Fill)
                    .style(context_menu_style),
                    text("Start by choosing what you want to capture:")
                        .size(12)
                        .color(theme::muted()),
                    input_cards,
                    text("Need a request first? Create one in API Studio and reuse it here.")
                        .size(11)
                        .color(theme::muted()),
                ]
                .spacing(12)
                .into()
            }
        };

        let page: Element<'_, Message> = row![
            container(sidebar)
                .width(Length::Fixed(if self.window_width < 1100.0 {
                    232.0
                } else {
                    280.0
                }))
                .height(Length::Fill)
                .padding(10)
                .style(sidebar_style),
            container(details)
                .width(Length::Fill)
                .height(Length::Fill)
                .padding(if self.window_width < 1100.0 { 12 } else { 18 })
                .style(panel_style),
        ]
        .spacing(8)
        .height(Length::Fill)
        .into();

        if self.shortcut_picker_open {
            let filter = self.shortcut_request_filter.trim().to_lowercase();
            let mut results = column![].spacing(5);
            let mut result_count = 0usize;
            for (id, label) in request_choices(&self.workspace) {
                if !filter.is_empty() && !label.to_lowercase().contains(&filter) {
                    continue;
                }
                let Some(request) = self.workspace.find_request(id) else {
                    continue;
                };
                result_count += 1;
                let location = label.split("  ·  ").next().unwrap_or(&label).to_owned();
                let method = request.method.to_uppercase();
                let method_color = match method.as_str() {
                    "GET" => Color::from_rgb8(112, 185, 255),
                    "POST" => theme::accent(),
                    "PUT" | "PATCH" => Color::from_rgb8(246, 188, 96),
                    "DELETE" => theme::danger(),
                    _ => theme::muted(),
                };
                results = results.push(
                    button(
                        row![
                            column![
                                text(&request.name).size(13).color(theme::text_color()),
                                text(format!("{}  {}", method, request.url))
                                    .size(11)
                                    .color(theme::muted()),
                                text(location).size(10).color(theme::muted()),
                            ]
                            .spacing(3),
                            iced::widget::Space::new().width(Length::Fill),
                            text(self.tr("Select")).size(11).color(
                                if self.shortcut_request_id == Some(id) {
                                    theme::accent()
                                } else {
                                    method_color
                                }
                            ),
                        ]
                        .align_y(Alignment::Center),
                    )
                    .style(if self.shortcut_request_id == Some(id) {
                        selected_button_style
                    } else {
                        neutral_button_style
                    })
                    .on_press(Message::ShortcutRequestSelected(id))
                    .width(Length::Fill),
                );
            }
            if result_count == 0 {
                results = results.push(
                    container(
                        column![
                            text(self.tr("No requests found"))
                                .size(13)
                                .color(theme::text_color()),
                            text(self.tr("Try a different name, method, URL, or folder."))
                                .size(11)
                                .color(theme::muted()),
                        ]
                        .spacing(4),
                    )
                    .padding(14),
                );
            }
            let dialog = column![
                row![
                    column![
                        text(self.tr("Choose a request"))
                            .size(20)
                            .color(theme::text_color()),
                        text("Select the saved API request this shortcut should run.")
                            .size(12)
                            .color(theme::muted()),
                    ]
                    .spacing(4),
                    iced::widget::Space::new().width(Length::Fill),
                    button("×").on_press(Message::ToggleShortcutRequestPicker),
                ]
                .align_y(Alignment::Center),
                input(
                    InputTarget::ShortcutRequestFilter,
                    "Search requests, methods, URLs, and folders",
                    &self.shortcut_request_filter,
                ),
                scrollable(results).height(Length::Fixed(248.0)),
                row![
                    text(format!(
                        "{result_count} {}",
                        if result_count == 1 {
                            "request"
                        } else {
                            "requests"
                        }
                    ))
                    .size(11)
                    .color(theme::muted()),
                    iced::widget::Space::new().width(Length::Fill),
                    button(self.tr("Cancel")).on_press(Message::ToggleShortcutRequestPicker),
                ]
                .align_y(Alignment::Center),
            ]
            .spacing(12);
            modal_overlay(page, dialog, 620, Message::ToggleShortcutRequestPicker)
        } else {
            iced::widget::stack![page].into()
        }
    }

    fn shortcut_input_view(&self, window_id: iced::window::Id) -> Element<'_, Message> {
        let action = self
            .shortcut_input_action_id
            .and_then(|id| self.actions.iter().find(|action| action.id == id));
        let request_id = action.and_then(request_id_from_shortcut);
        let request_name = request_id
            .and_then(|id| self.workspace.find_request(id))
            .map_or("API request".to_owned(), |request| request.name.clone());
        let input_kind = action
            .map(|action| action.input.kind.as_str())
            .unwrap_or("text_file");
        if matches!(input_kind, "audio_recording" | "audio") {
            return self.audio_input_view(window_id, &request_name);
        }
        let title = match input_kind {
            "screenshot" => "SCREENSHOT EDITOR",
            _ => "TEXT / FILE INPUT",
        };
        let mut attachments = column![].spacing(4);
        for (index, path) in self.shortcut_input_files.iter().enumerate() {
            let filename = path
                .file_name()
                .and_then(|filename| filename.to_str())
                .unwrap_or("File");
            attachments = attachments.push(
                row![
                    text(filename).size(12).color(theme::text_color()),
                    text(path.to_string_lossy().to_string())
                        .size(10)
                        .color(theme::muted()),
                    iced::widget::Space::new().width(Length::Fill),
                    button(self.tr("Remove")).on_press(Message::ShortcutInputFileRemoved(index)),
                ]
                .spacing(7)
                .align_y(Alignment::Center),
            );
        }
        let input_details: Element<'_, Message> = match input_kind {
            "screenshot" => {
                let annotator: Element<'_, Message> = match self.screenshot_preview_handle.clone()
                {
                    Some(handle) => {
                        let preview = iced::widget::image(handle)
                            .content_fit(iced::ContentFit::Contain)
                            .width(Length::Fill)
                            .height(Length::Fill);
                        let measured = sensor(preview)
                            .on_show(Message::ScreenshotCanvasResized)
                            .on_resize(Message::ScreenshotCanvasResized);
                        mouse_area(measured)
                            .on_press(Message::ScreenshotPointerPressed)
                            .on_release(Message::ScreenshotPointerReleased)
                            .on_move(Message::ScreenshotPointerMoved)
                            .on_exit(Message::ScreenshotPointerExited)
                            .interaction(iced::mouse::Interaction::Crosshair)
                            .into()
                    }
                    None => container(
                        text(self.tr("Screenshot preview unavailable")).color(theme::muted()),
                    )
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .center_x(Length::Fill)
                    .center_y(Length::Fill)
                    .into(),
                };

                let preview_stage = container(annotator)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .padding(10)
                    .style(|_| container::Style {
                        background: Some(Background::Color(Color::from_rgba8(
                            11, 14, 22, 0.85,
                        ))),
                        border: Border::default()
                            .rounded(10)
                            .width(1)
                            .color(theme::border()),
                        ..container::Style::default()
                    });

                let can_undo = self
                    .screenshot_editor
                    .as_ref()
                    .is_some_and(|editor| editor.can_undo());
                let can_redo = self
                    .screenshot_editor
                    .as_ref()
                    .is_some_and(|editor| editor.can_redo());

                let mut tool_rows: Vec<Element<'_, Message>> = Vec::new();
                for chunk in ScreenshotTool::ALL.chunks(3) {
                    let mut buttons: Vec<Element<'_, Message>> = Vec::new();
                    for tool in chunk {
                        buttons.push(
                            button(text(format!(
                                "{} · {}",
                                tool.shortcut(),
                                self.tr(tool.label())
                            ))
                            .size(12))
                                .style(if self.screenshot_tool == *tool {
                                    selected_button_style
                                } else {
                                    neutral_button_style
                                })
                                .on_press(Message::ScreenshotToolChanged(*tool))
                                .width(Length::Fill)
                                .into(),
                        );
                    }
                    tool_rows.push(row(buttons).spacing(6).into());
                }

                let mut size_row: Vec<Element<'_, Message>> = Vec::new();
                for (value, label) in SCREENSHOT_THICKNESSES {
                    size_row.push(
                        button(text(self.tr(label)).size(12))
                            .style(if self.screenshot_thickness == value {
                                selected_button_style
                            } else {
                                neutral_button_style
                            })
                            .on_press(Message::ScreenshotThicknessChanged(value))
                            .width(Length::Fill)
                            .into(),
                    );
                }

                let mut color_rows: Vec<Element<'_, Message>> = Vec::new();
                for chunk in SCREENSHOT_COLORS.chunks(4) {
                    let mut swatches: Vec<Element<'_, Message>> = Vec::new();
                    for rgba in chunk {
                        let rgba = *rgba;
                        let selected = self.screenshot_color == rgba;
                        swatches.push(
                            button("")
                                .width(Length::Fill)
                                .height(Length::Fixed(24.0))
                                .padding(0)
                                .style(move |_theme, status| {
                                    let width = if selected
                                        || status == iced::widget::button::Status::Hovered
                                    {
                                        2.0
                                    } else {
                                        1.0
                                    };
                                    iced::widget::button::Style {
                                        background: Some(Background::Color(Color::from_rgba8(
                                            rgba[0],
                                            rgba[1],
                                            rgba[2],
                                            rgba[3] as f32 / 255.0,
                                        ))),
                                        border: Border::default().rounded(8).width(width).color(
                                            if selected {
                                                Color::WHITE
                                            } else {
                                                Color::from_rgba8(255, 255, 255, 0.30)
                                            },
                                        ),
                                        ..iced::widget::button::Style::default()
                                    }
                                })
                                .on_press(Message::ScreenshotColorChanged(rgba))
                                .into(),
                        );
                    }
                    color_rows.push(row(swatches).spacing(6).into());
                }

                let canvas_section = editor_section(
                    self.tr("CANVAS"),
                    column![
                        row![
                            container(labeled_control(
                                self.tr("Background"),
                                iced::widget::pick_list(
                                    ScreenshotBackground::ALL,
                                    Some(self.shortcut_screenshot_background),
                                    Message::ScreenshotBackgroundChanged,
                                )
                                .text_size(12)
                                .padding([7, 9])
                                .style(method_pick_style)
                                .menu_style(pick_menu_style)
                                .width(Length::Fill),
                            ))
                            .width(Length::Fill),
                            container(labeled_control(
                                self.tr("Window header"),
                                iced::widget::pick_list(
                                    ScreenshotFrame::ALL,
                                    Some(self.shortcut_screenshot_frame),
                                    Message::ScreenshotFrameChanged,
                                )
                                .text_size(12)
                                .padding([7, 9])
                                .style(method_pick_style)
                                .menu_style(pick_menu_style)
                                .width(Length::Fill),
                            ))
                            .width(Length::Fill),
                        ]
                        .spacing(8),
                        text(self.tr("Wrap the capture in a macOS, Windows or Linux title bar."))
                            .size(11)
                            .color(theme::muted()),
                    ]
                    .spacing(8),
                );

                let draw_section = editor_section(
                    self.tr("DRAW"),
                    column![
                        column![
                            text(self.tr("Tool")).size(10).color(theme::muted()),
                            column(tool_rows).spacing(6),
                        ]
                        .spacing(4),
                        column![
                            text(self.tr("Stroke")).size(10).color(theme::muted()),
                            row(size_row).spacing(6),
                        ]
                        .spacing(4),
                        column![
                            text(self.tr("Color")).size(10).color(theme::muted()),
                            column(color_rows).spacing(5),
                        ]
                        .spacing(4),
                        text(self.tr("Pick a tool, then drag on the preview on the left to draw. Marker uses a translucent wide stroke."))
                            .size(11)
                            .color(theme::muted()),
                    ]
                    .spacing(10),
                );

                let crop_row: Vec<Element<'_, Message>> = vec![
                    button("1:1")
                        .style(neutral_button_style)
                        .on_press(Message::ScreenshotCropSquare)
                        .into(),
                    button("16:9")
                        .style(neutral_button_style)
                        .on_press(Message::ScreenshotCropWide)
                        .into(),
                    button("4:3")
                        .style(neutral_button_style)
                        .on_press(Message::ScreenshotCropStandard)
                        .into(),
                ];
                let mut blur_buttons: Vec<Element<'_, Message>> = Vec::new();
                for (strength, label) in SCREENSHOT_BLUR_STRENGTHS {
                    blur_buttons.push(
                        button(text(self.tr(label)).size(12))
                            .style(if self.screenshot_blur_strength == strength {
                                selected_button_style
                            } else {
                                neutral_button_style
                            })
                            .on_press(Message::ScreenshotBlurStrengthChanged(strength))
                            .into(),
                    );
                }

                let adjust_section = editor_section(
                    self.tr("ADJUST"),
                    column![
                        row![
                            button(self.tr("Undo"))
                                .on_press_maybe(can_undo.then_some(Message::ScreenshotUndo)),
                            button(self.tr("Redo"))
                                .on_press_maybe(can_redo.then_some(Message::ScreenshotRedo)),
                            button(self.tr("Clear drawings"))
                                .on_press(Message::ScreenshotClear),
                            iced::widget::Space::new().width(Length::Fill),
                        ]
                        .spacing(6)
                        .wrap(),
                        column![
                            text(self.tr("Crop")).size(10).color(theme::muted()),
                            row(crop_row).spacing(6),
                        ]
                        .spacing(4),
                        column![
                            text(self.tr("Blur")).size(10).color(theme::muted()),
                            row![
                                row(blur_buttons).spacing(6),
                                button(self.tr("Blur")).on_press(Message::ScreenshotBlur),
                            ]
                            .spacing(8)
                            .align_y(Alignment::Center),
                        ]
                        .spacing(4),
                        row![
                            button(self.tr("Reset image")).on_press(Message::ScreenshotReset),
                            iced::widget::Space::new().width(Length::Fill),
                        ]
                        .spacing(6),
                        row![
                            button(self.tr("Copy to clipboard"))
                                .style(primary_button_style)
                                .on_press(Message::ScreenshotCopy),
                            button(self.tr("Save copy")).on_press(Message::ScreenshotSave),
                        ]
                        .spacing(6),
                        text(self.tr("The original capture stays untouched. Background, crop and drawings are rendered into the copy that gets uploaded and copied to the clipboard."))
                            .size(11)
                            .color(theme::muted()),
                        text(if self.screenshot_clipboard_status.is_empty() {
                            self.tr("The capture is copied to your clipboard automatically.")
                        } else {
                            self.screenshot_clipboard_status.as_str()
                        })
                        .size(11)
                        .color(theme::accent()),
                        text(if self.status.is_empty() {
                            self.tr("Ready.")
                        } else {
                            self.status.as_str()
                        })
                        .size(11)
                        .color(theme::muted()),
                    ]
                    .spacing(10),
                );

                let shortcuts_section = editor_section(
                    self.tr("SHORTCUTS"),
                    column![
                        text(self.tr("Ctrl+Z undo · Ctrl+Shift+Z or Ctrl+Y redo"))
                            .size(11)
                            .color(theme::text_color()),
                        text(self.tr("1–6 tools · Ctrl+C copy · Ctrl+S save · Esc close"))
                            .size(11)
                            .color(theme::text_color()),
                        text(self.tr("Ctrl+Enter send · drag on the preview to draw"))
                            .size(11)
                            .color(theme::text_color()),
                    ]
                    .spacing(5),
                );

                let controls = scrollable(
                    column![
                        canvas_section,
                        draw_section,
                        adjust_section,
                        shortcuts_section,
                    ]
                    .spacing(12),
                )
                .height(Length::Fill)
                .width(Length::Fill);

                row![
                    preview_stage,
                    container(controls)
                        .width(Length::Fixed(372.0))
                        .height(Length::Fill),
                ]
                .spacing(12)
                .height(Length::Fill)
                .width(Length::Fill)
                .into()
            }
            _ => column![
                text("Text").size(12).color(theme::muted()),
                text_editor(&self.shortcut_input_editor)
                    .placeholder("Write or paste text…")
                    .on_action(Message::ShortcutInputBodyAction)
                    .font(iced::Font::MONOSPACE)
                    .size(13)
                    .style(editor_style)
                    .height(Length::Fill),
                row![
                    text(self.tr("Attachments")).size(12).color(theme::muted()),
                    iced::widget::Space::new().width(Length::Fill),
                    button(self.tr("＋ Add files")).on_press(Message::ShortcutInputPickFiles),
                ]
                .align_y(Alignment::Center),
                scrollable(attachments).height(Length::Fixed(100.0)),
                text("Text is available to the request as {{input.text}}. Attachments are sent as multipart file fields.")
                    .size(11)
                    .color(theme::muted()),
            ]
            .spacing(8)
            .height(Length::Fill)
            .into(),
        };
        let content = column![
            self.window_titlebar(window_id, title, false),
            column![
                text(action.map_or("Shortcut input", |action| action.name.as_str()))
                    .size(20)
                    .color(theme::text_color()),
                text(format!("This input will be sent with {request_name}."))
                    .size(12)
                    .color(theme::muted()),
                input_details,
                row![
                    button(self.tr("Cancel")).on_press(Message::ShortcutInputCancel),
                    iced::widget::Space::new().width(Length::Fill),
                    button(text(format!("Send with {request_name}  →")))
                        .style(primary_button_style)
                        .on_press(Message::ShortcutInputSubmit),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            ]
            .spacing(10)
            .padding(12)
            .height(Length::Fill),
        ]
        .spacing(10)
        .height(Length::Fill);

        container(content)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(12)
            .style(panel_style)
            .into()
    }

    fn audio_input_view(
        &self,
        window: iced::window::Id,
        request_name: &str,
    ) -> Element<'_, Message> {
        let recording = self.recorder.is_some();
        let busy = self.audio_feedback.busy();
        let sending = matches!(self.audio_feedback, AudioFeedback::Sending);
        let sent = self.audio_feedback.sent();
        let can_send = !busy && !sent && !recording && !self.shortcut_input_files.is_empty();

        let mut attachments = column![].spacing(6);
        for (index, path) in self.shortcut_input_files.iter().enumerate() {
            let filename = if self.recorded_audio_files.contains(path) {
                format!("Microphone recording {} · WAV", index + 1)
            } else {
                path.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            };
            attachments = attachments.push(
                row![
                    text(filename)
                        .size(13)
                        .color(theme::text_color())
                        .width(Length::Fill),
                    button(self.tr("Remove")).on_press_maybe(
                        (!busy).then_some(Message::ShortcutInputFileRemoved(index))
                    ),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            );
        }
        if self.shortcut_input_files.is_empty() {
            attachments = attachments.push(
                text(self.tr("No audio attached yet."))
                    .size(13)
                    .color(theme::muted()),
            );
        }

        let response = match &self.audio_feedback {
            AudioFeedback::Response {
                status,
                body,
                copied,
            } => Some(editor_section(
                self.tr("RESPONSE"),
                column![
                    row![
                        text(if sent {
                            format!("Audio sent · HTTP {status}")
                        } else {
                            format!("Upload failed · HTTP {status}")
                        })
                        .size(15)
                        .color(if sent {
                            theme::success()
                        } else {
                            theme::danger()
                        }),
                        iced::widget::Space::new().width(Length::Fill),
                        text(if *copied {
                            self.tr("Copied to clipboard")
                        } else {
                            self.tr("Not copied")
                        })
                        .size(11)
                        .color(if *copied {
                            theme::accent()
                        } else {
                            theme::danger()
                        }),
                    ]
                    .align_y(Alignment::Center),
                    text(if body.trim().is_empty() {
                        self.tr("The server returned no response body.")
                    } else {
                        body
                    })
                    .size(13)
                    .color(theme::text_color()),
                    text(if *copied {
                        self.tr("API response copied to clipboard.")
                    } else {
                        self.tr("Could not copy the API response to the clipboard.")
                    })
                    .size(11)
                    .color(if *copied {
                        theme::accent()
                    } else {
                        theme::danger()
                    }),
                ]
                .spacing(8),
            )),
            _ => None,
        };
        let capture = editor_section(
            self.tr("MICROPHONE"),
            column![
                text(if recording {
                    format!("Recording · {}", self.recording_elapsed)
                } else if matches!(self.audio_feedback, AudioFeedback::Finalizing) {
                    "Finishing recording…".to_owned()
                } else {
                    "Record a new clip or attach an audio file.".to_owned()
                })
                .size(14)
                .color(if recording {
                    theme::danger()
                } else {
                    theme::text_color()
                }),
                row![
                    if recording {
                        button(self.tr("Stop recording"))
                            .style(danger_button_style)
                            .on_press(Message::StopAudioRecording)
                    } else {
                        button(self.tr("Start recording"))
                            .style(accent_button_style)
                            .on_press_maybe((!busy).then_some(Message::StartAudioRecording))
                    },
                    button(self.tr("Choose audio file")).on_press_maybe(
                        (!busy && !recording).then_some(Message::ShortcutInputPickFiles)
                    ),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            ]
            .spacing(10),
        );
        let feedback = match &self.audio_feedback {
            AudioFeedback::Error(error) => Some(text(error).size(12).color(theme::danger())),
            AudioFeedback::Sending => Some(
                text(self.tr("Uploading audio and waiting for the API response…"))
                    .size(12)
                    .color(theme::muted()),
            ),
            AudioFeedback::Response { .. } if !sent => Some(
                text(self.tr("Your audio is still attached. Check the response and try again."))
                    .size(12)
                    .color(theme::muted()),
            ),
            AudioFeedback::Response { status, .. } => Some(
                text(format!("Audio sent · HTTP {status}"))
                    .size(12)
                    .color(theme::success()),
            ),
            _ => None,
        };
        let send_button = if sending {
            button(self.tr("Sending…")).style(primary_button_style)
        } else if sent {
            button(self.tr("Done"))
                .style(primary_button_style)
                .on_press(Message::ShortcutInputCancel)
        } else {
            button(self.tr("Send audio"))
                .style(primary_button_style)
                .on_press_maybe(can_send.then_some(Message::ShortcutInputSubmit))
        };
        container(
            column![
                self.window_titlebar(window, "AUDIO RECORDING", false),
                column![
                    text(self.tr("Record or upload audio"))
                        .size(22)
                        .color(theme::text_color()),
                    text(format!("Send to {request_name}"))
                        .size(13)
                        .color(theme::muted()),
                ]
                .spacing(4),
                scrollable(
                    column![
                        response,
                        capture,
                        editor_section(self.tr("ATTACHMENTS"), attachments),
                    ]
                    .spacing(12)
                    .padding(iced::Padding {
                        right: 12.0,
                        ..iced::Padding::default()
                    })
                )
                .height(Length::Fill),
                rule::horizontal(1).style(subtle_rule_style),
                feedback,
                row![
                    if sending {
                        Some(button(self.tr("Cancel upload")).on_press(Message::CancelRun))
                    } else if sent {
                        None
                    } else {
                        Some(button(self.tr("Cancel")).on_press(Message::ShortcutInputCancel))
                    },
                    iced::widget::Space::new().width(Length::Fill),
                    send_button,
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            ]
            .spacing(12),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .padding(14)
        .style(panel_style)
        .into()
    }

    fn webhooks_view(&self) -> Element<'_, Message> {
        let now = current_epoch_seconds();
        let mut endpoint_list = column![].spacing(3);
        for endpoint in &self.webhooks {
            let active = endpoint.is_active(now);
            let selected = self.selected_webhook_id == Some(endpoint.id);
            endpoint_list = endpoint_list.push(
                button(
                    row![
                        text(if active { "●" } else { "○" })
                            .size(10)
                            .color(if active {
                                theme::success()
                            } else {
                                theme::muted()
                            }),
                        column![
                            text(&endpoint.name).size(12).color(theme::text_color()),
                            text(if active { "Active" } else { "Stopped" })
                                .size(10)
                                .color(theme::muted()),
                        ]
                        .spacing(1),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                )
                .style(if selected {
                    selected_button_style
                } else {
                    neutral_button_style
                })
                .on_press(Message::SelectWebhook(endpoint.id))
                .width(Length::Fill),
            );
        }
        let sidebar = column![
            row![
                text(self.tr("ENDPOINTS")).size(11).color(theme::muted()),
                iced::widget::Space::new().width(Length::Fill),
                button(self.tr("＋ Webhook"))
                    .style(accent_button_style)
                    .on_press(Message::OpenDialog(Dialog::Create(CreateKind::Webhook))),
            ]
            .align_y(Alignment::Center),
            scrollable(endpoint_list).height(Length::Fill),
            text(self.tr("Each endpoint gets its own stable path."))
                .size(10)
                .color(theme::muted()),
        ]
        .spacing(8)
        .height(Length::Fill);

        let details: Element<'_, Message> = if let Some(webhook) = self.selected_webhook() {
            let active = webhook.is_active(now);
            let status_label = if active {
                let remaining = webhook.active_until.unwrap_or(now).saturating_sub(now);
                format!(
                    "Active · {}h {}m left",
                    remaining / 3_600,
                    (remaining % 3_600) / 60
                )
            } else {
                "Stopped".to_owned()
            };
            let endpoint_url = self
                .tunnel_url
                .as_ref()
                .filter(|_| active)
                .map(|base| format!("{base}/hooks/{}", webhook.id));
            let mut config = column![
                row![
                    column![
                        text(&webhook.name).size(22).color(theme::text_color()),
                        text(status_label).size(11).color(if active {
                            theme::success()
                        } else {
                            theme::muted()
                        }),
                    ]
                    .spacing(2),
                    iced::widget::Space::new().width(Length::Fill),
                    button(self.tr("Delete"))
                        .style(danger_button_style)
                        .on_press(Message::OpenDialog(Dialog::DeleteWebhook(webhook.id))),
                ]
                .align_y(Alignment::Center),
                row![
                    labeled_control(
                        "Name",
                        input(InputTarget::WebhookName, "Webhook name", &self.webhook_name)
                            .width(Length::FillPortion(3))
                    ),
                    labeled_control(
                        "Duration (hours)",
                        input(InputTarget::WebhookDuration, "4", &self.webhook_duration)
                            .width(Length::Fixed(120.0))
                    ),
                    labeled_control(
                        "HTTP status",
                        input(InputTarget::WebhookStatus, "200", &self.webhook_status)
                            .width(Length::Fixed(104.0))
                    ),
                ]
                .spacing(10),
                labeled_control(
                    "Response content type",
                    input(
                        InputTarget::WebhookContentType,
                        "application/json",
                        &self.webhook_content_type
                    )
                ),
                text(self.tr("Response body"))
                    .size(12)
                    .color(theme::muted()),
                text_editor(&self.webhook_body_editor)
                    .id(EditableTarget::WebhookResponseBody.widget_id())
                    .placeholder("Response body returned to every request")
                    .on_action(Message::WebhookBodyAction)
                    .font(iced::Font::MONOSPACE)
                    .size(12)
                    .style(editor_style)
                    .height(Length::Fixed(110.0)),
                row![
                    button(if active {
                        "Stop endpoint"
                    } else {
                        "Start public URL"
                    })
                    .style(if active {
                        neutral_button_style
                    } else {
                        accent_button_style
                    })
                    .on_press(if active {
                        Message::StopWebhook
                    } else {
                        Message::StartWebhook
                    }),
                    endpoint_url
                        .as_ref()
                        .map(|_| button(self.tr("Copy URL")).on_press(Message::CopyWebhookUrl)),
                    if tunnel::find_cloudflared().is_none() {
                        Some(
                            button(if self.tunnel_installing {
                                "Installing…"
                            } else {
                                "Install free tunnel"
                            })
                            .on_press_maybe(
                                (!self.tunnel_installing).then_some(Message::InstallTunnelTool),
                            ),
                        )
                    } else {
                        None
                    },
                ]
                .spacing(8),
            ]
            .spacing(10);
            if let Some(url) = endpoint_url {
                config = config.push(text(url).size(11).color(theme::accent()));
            } else {
                config = config.push(
                    text(format!("Endpoint path: /hooks/{}", webhook.id))
                        .size(11)
                        .color(theme::muted()),
                );
            }
            config = config.push(
                text("The public hostname is temporary; this webhook path stays the same. Anyone with the URL can send requests.")
                    .size(10)
                    .color(theme::muted()),
            );
            let mut received = column![
                row![
                    text(self.tr("Recent requests"))
                        .size(14)
                        .color(theme::text_color()),
                    iced::widget::Space::new().width(Length::Fill),
                    text(format!(
                        "{} / {}",
                        self.webhook_requests
                            .iter()
                            .filter(|request| request.webhook_id == webhook.id)
                            .count(),
                        self.webhook_retention
                    ))
                    .size(10)
                    .color(theme::muted()),
                ]
                .align_y(Alignment::Center),
            ]
            .spacing(3);
            let logs = self
                .webhook_requests
                .iter()
                .enumerate()
                .filter(|(_, request)| request.webhook_id == webhook.id)
                .collect::<Vec<_>>();
            if logs.is_empty() {
                received = received.push(
                    text(self.tr("Requests sent to this URL will appear here."))
                        .size(11)
                        .color(theme::muted()),
                );
            } else {
                for (_, request) in logs.into_iter().rev() {
                    let time = format_timestamp(request.received_at);
                    received = received.push(
                        button(
                            row![
                                text(&request.method)
                                    .font(iced::Font::MONOSPACE)
                                    .size(10)
                                    .color(theme::accent()),
                                text(format!("{}  ·  {}", request.response_status, time))
                                    .size(10)
                                    .color(theme::muted()),
                                iced::widget::Space::new().width(Length::Fill),
                                text(&request.path).size(10).color(theme::text_color()),
                            ]
                            .spacing(7)
                            .align_y(Alignment::Center),
                        )
                        .style(if self.selected_webhook_request == Some(request.id) {
                            selected_button_style
                        } else {
                            neutral_button_style
                        })
                        .on_press(Message::SelectWebhookRequest(request.id))
                        .width(Length::Fill),
                    );
                    if self.selected_webhook_request == Some(request.id) {
                        received = received.push(
                            container(
                                scrollable(
                                    column![
                                        text(self.tr("Request headers"))
                                            .size(10)
                                            .color(theme::muted()),
                                        text(
                                            request
                                                .headers
                                                .iter()
                                                .map(|header| format!(
                                                    "{}: {}",
                                                    header.name, header.value
                                                ))
                                                .collect::<Vec<_>>()
                                                .join("\n")
                                        )
                                        .font(iced::Font::MONOSPACE)
                                        .size(10)
                                        .color(theme::text_color()),
                                        text(self.tr("Request body"))
                                            .size(10)
                                            .color(theme::muted()),
                                        text(if request.body.is_empty() {
                                            "(empty)"
                                        } else {
                                            &request.body
                                        })
                                        .font(iced::Font::MONOSPACE)
                                        .size(10)
                                        .color(theme::text_color()),
                                    ]
                                    .spacing(4),
                                )
                                .height(Length::Fixed(100.0)),
                            )
                            .padding(6)
                            .style(elevated_style),
                        );
                    }
                }
            }
            scrollable(
                column![
                    config,
                    rule::horizontal(1).style(subtle_rule_style),
                    received,
                ]
                .spacing(14)
                .padding(iced::Padding {
                    right: 12.0,
                    ..iced::Padding::default()
                }),
            )
            .height(Length::Fill)
            .into()
        } else {
            column![
                text(self.tr("Webhooks")).size(25).color(theme::text_color()),
                text("Create a public endpoint, choose the response, then start it for up to 168 hours.")
                    .size(13)
                    .color(theme::muted()),
                button(self.tr("Create webhook"))
                    .style(primary_button_style)
                    .on_press(Message::OpenDialog(Dialog::Create(CreateKind::Webhook))),
            ]
            .spacing(10)
            .into()
        };

        row![
            container(sidebar)
                .width(Length::Fixed(if self.window_width < 1100.0 {
                    232.0
                } else {
                    280.0
                }))
                .height(Length::Fill)
                .padding(10)
                .style(sidebar_style),
            container(details)
                .width(Length::Fill)
                .height(Length::Fill)
                .padding(if self.window_width < 1100.0 { 10 } else { 14 })
                .style(panel_style),
        ]
        .spacing(8)
        .height(Length::Fill)
        .into()
    }

    fn window_titlebar(
        &self,
        window_id: iced::window::Id,
        title: &'static str,
        main_window: bool,
    ) -> Element<'_, Message> {
        let drag_region = mouse_area(
            row![
                brand_icon(24.0),
                text(title).size(14).color(theme::text_color()),
                iced::widget::Space::new().width(Length::Fill),
            ]
            .spacing(9)
            .align_y(Alignment::Center)
            .width(Length::Fill),
        )
        .on_press(Message::DragWindow(window_id))
        .interaction(iced::mouse::Interaction::Grab);

        let mut controls = row![].spacing(6).align_y(Alignment::Center);
        if main_window {
            controls = controls
                .push(button("—").on_press(Message::MinimizeWindow(window_id)))
                .push(button("□").on_press(Message::ToggleMaximizeWindow(window_id)));
        }
        controls = controls.push(
            button("×")
                .style(danger_button_style)
                .on_press(Message::CloseWindow(window_id)),
        );

        container(
            row![drag_region, controls]
                .spacing(6)
                .align_y(Alignment::Center),
        )
        .style(panel_style)
        .padding([3, 6])
        .into()
    }

    fn startup_prompt_panel(&self) -> Element<'_, Message> {
        container(
            row![
                column![
                    text(self.tr("Start Thandy with your computer?"))
                        .size(15)
                        .color(theme::text_color()),
                    text("It will stay in the background so global shortcuts keep working.")
                        .size(12)
                        .color(theme::muted()),
                ]
                .spacing(2),
                iced::widget::Space::new().width(Length::Fill),
                button(self.tr("Not now")).on_press(Message::StartupPermission(false)),
                button(self.tr("Allow startup"))
                    .style(primary_button_style)
                    .on_press(Message::StartupPermission(true)),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        )
        .style(panel_style)
        .padding([8, 10])
        .into()
    }

    fn clipboard_view(&self, window_id: iced::window::Id) -> Element<'_, Message> {
        let mut entries = column![].spacing(CLIPBOARD_ROW_SPACING);
        let visible_indices = self.matching_clipboard_indices();
        let visible_count = visible_indices.len();
        for index in visible_indices {
            let item = &self.clipboard_items[index];
            let identity = item.identity();
            let content: Element<'_, Message> = if item.is_image() {
                let thumbnail: Element<'_, Message> = match item.image_bytes() {
                    Some(bytes) => {
                        iced::widget::image(iced::widget::image::Handle::from_bytes(bytes))
                            .width(Length::Fixed(52.0))
                            .height(Length::Fixed(36.0))
                            .content_fit(iced::ContentFit::Contain)
                            .into()
                    }
                    None => text("PNG").size(12).color(theme::muted()).into(),
                };
                row![
                    thumbnail,
                    column![
                        text(item.image_label()).size(12).color(theme::text_color()),
                        text(self.tr("Image copied to clipboard"))
                            .size(10)
                            .color(theme::muted()),
                    ]
                    .spacing(1),
                ]
                .spacing(8)
                .align_y(Alignment::Center)
                .into()
            } else if item.is_files() {
                column![
                    text(item.display_name())
                        .size(13)
                        .color(theme::text_color()),
                    text(format!(
                        "{} file{} copied to clipboard · paths are restored with the selection",
                        item.files.len(),
                        if item.files.len() == 1 { "" } else { "s" }
                    ))
                    .size(10)
                    .color(theme::muted()),
                ]
                .spacing(1)
                .into()
            } else if item.is_rich() {
                column![
                    text(item.display_name())
                        .size(13)
                        .color(theme::text_color()),
                    text("Rich text (HTML + plain fallback) copied to clipboard")
                        .size(10)
                        .color(theme::muted()),
                ]
                .spacing(1)
                .into()
            } else {
                let preview = item.text.chars().take(220).collect::<String>();
                let preview = if item.text.chars().count() > 220 {
                    format!("{preview}…")
                } else {
                    preview
                };
                text(preview).size(13).color(theme::text_color()).into()
            };
            entries = entries.push(
                container(
                    row![
                        button(content)
                            .padding([2, 4])
                            .style(
                                if self.selected_clipboard_text.as_deref()
                                    == Some(identity.as_str())
                                {
                                    selected_button_style
                                } else {
                                    neutral_button_style
                                }
                            )
                            .on_press(Message::ClipboardItemSelected(index))
                            .width(Length::Fill),
                        button(if item.favorite { "★" } else { "☆" })
                            .style(if item.favorite {
                                selected_button_style
                            } else {
                                neutral_button_style
                            })
                            .on_press(Message::ClipboardFavoriteToggled(index)),
                    ]
                    .spacing(7)
                    .align_y(Alignment::Center),
                )
                .height(Length::Fixed(CLIPBOARD_ROW_HEIGHT))
                .clip(true)
                .padding([4, 6]),
            );
        }
        if visible_count == 0 {
            entries = entries.push(
                container(
                    column![
                        text(if self.clipboard_items.is_empty() {
                            "Your copied text, images, files and rich text will appear here."
                        } else {
                            "No clipboard items match this search."
                        })
                        .size(14)
                        .color(theme::text_color()),
                        text(self.tr("Select an item to restore it to the clipboard."))
                            .size(12)
                            .color(theme::muted()),
                    ]
                    .spacing(6),
                )
                .padding(10),
            );
        }

        container(
            column![
                self.window_titlebar(window_id, self.tr("CLIPBOARD HISTORY"), false),
                row![
                    column![
                        text(self.tr("Recent copies")).size(18).color(theme::text_color()),
                        text(format!(
                            "{visible_count} {} · Type to filter · ↑ ↓ to navigate · Enter to copy · Esc closes",
                            if visible_count == 1 { "item" } else { "items" }
                        ))
                        .size(12)
                        .color(theme::muted()),
                    ]
                    .spacing(2),
                    iced::widget::Space::new().width(Length::Fill),
                    button(self.tr("Clear recent"))
                        .style(neutral_button_style)
                        .on_press_maybe(self.clipboard_items.iter().any(|item| !item.favorite).then_some(
                            Message::OpenDialog(Dialog::ClearCopies(WindowKind::ClipboardHistory)),
                        )),
                ]
                .align_y(Alignment::Center),
                input(
                    InputTarget::ClipboardSearch,
                    "Search clipboard history",
                    &self.clipboard_search,
                ),
                text(if self.clipboard_feedback.is_empty() {
                    "Ctrl+Alt+F favorites the last used copy."
                } else {
                    &self.clipboard_feedback
                })
                .size(11)
                .color(if self.clipboard_feedback.is_empty() {
                    theme::muted()
                } else {
                    theme::accent()
                }),
                sensor(
                    scrollable(entries)
                        .id(self.clipboard_scroll_id.clone())
                        .on_scroll(|viewport| {
                            Message::ClipboardScrolled(viewport.absolute_offset().y)
                        })
                        .height(Length::Fill),
                )
                .on_show(|size| Message::ClipboardListResized(size.height))
                .on_resize(|size| Message::ClipboardListResized(size.height)),
            ]
            .spacing(8)
            .padding(8)
            .width(Length::Fill)
            .height(Length::Fill),
        )
        .style(|_| container::Style {
            background: Some(Background::Color(theme::canvas())),
            ..container::Style::default()
        })
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    fn response_panel(&self) -> Element<'_, Message> {
        let tokens = theme::active_tokens();
        let (badge_text, badge_color, badge_background) = if self.response_status.is_empty() {
            ("Waiting for request", theme::muted(), theme::panel_raised())
        } else if self.response_status.starts_with("HTTP 2") {
            (
                self.response_status.as_str(),
                tokens.success,
                tokens.status_success_bg,
            )
        } else if self.response_status.starts_with("HTTP 3") {
            (
                self.response_status.as_str(),
                tokens.warning,
                tokens.status_warning_bg,
            )
        } else {
            (
                self.response_status.as_str(),
                tokens.danger,
                tokens.status_danger_bg,
            )
        };
        let badge = container(text(badge_text).size(12).color(badge_color))
            .style(move |_| container::Style {
                background: Some(Background::Color(badge_background)),
                border: Border::default().rounded(7),
                ..container::Style::default()
            })
            .padding([5, 9]);
        let body: Element<'_, Message> = if self.response_status.is_empty() {
            container(
                column![
                    text(self.tr("Response appears here"))
                        .size(16)
                        .color(theme::text_color()),
                    text(self.tr("Send a request to inspect its status, headers and body."))
                        .size(13)
                        .color(theme::muted()),
                ]
                .spacing(6)
                .align_x(Alignment::Center),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .into()
        } else {
            match self.response_tab {
                ResponseTab::Body | ResponseTab::Headers => {
                    if self.response_tab == ResponseTab::Body
                        && self.response_content_type.starts_with("image/")
                        && !self.response_bytes.is_empty()
                        && !self.response_preview_is_hex()
                    {
                        container(
                            iced::widget::image(iced::widget::image::Handle::from_bytes(
                                self.response_bytes.clone(),
                            ))
                            .content_fit(iced::ContentFit::Contain)
                            .width(Length::Fill)
                            .height(Length::Fill),
                        )
                        .padding([8, 10])
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .style(elevated_style)
                        .into()
                    } else if self.response_tab == ResponseTab::Body
                        && self.response_preview_is_hex()
                    {
                        let hex = preview::format_hex(&self.response_bytes, 64 * 1024);
                        container(
                            scrollable(response_preview_lines(&hex, false)).height(Length::Fill),
                        )
                        .padding([8, 10])
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .style(elevated_style)
                        .into()
                    } else if self.response_tab == ResponseTab::Body {
                        container(
                            scrollable(response_preview_lines(&self.response, true))
                                .height(Length::Fill),
                        )
                        .padding([8, 10])
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .style(elevated_style)
                        .into()
                    } else {
                        container(
                            scrollable(response_preview_lines(&self.response_headers, false))
                                .height(Length::Fill),
                        )
                        .padding([8, 10])
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .style(elevated_style)
                        .into()
                    }
                }
                ResponseTab::Tree => {
                    if let Some(value) = &self.response_json {
                        let rows = flatten_json(value, "");
                        let total = rows.len();
                        let mut tree = column![].spacing(1);
                        for row in rows.iter().take(MAX_JSON_TREE_ROWS) {
                            let pointer = pointer_for(row);
                            let indent = "  ".repeat(row.depth);
                            let label = format!(
                                "{indent}{} {}  {}",
                                row.kind.symbol(),
                                row.label,
                                row.preview
                            );
                            tree = tree.push(
                                button(text(label).font(iced::Font::MONOSPACE).size(11).color(
                                    if row.depth == 0 {
                                        theme::accent()
                                    } else {
                                        theme::text_color()
                                    },
                                ))
                                .style(neutral_button_style)
                                .width(Length::Fill)
                                .on_press(Message::JsonPointerSelected(pointer)),
                            );
                        }
                        if total > MAX_JSON_TREE_ROWS {
                            tree = tree.push(
                                text(format!(
                                    "Showing {} of {} rows. Use a JSON Pointer filter to narrow the result.",
                                    MAX_JSON_TREE_ROWS, total
                                ))
                                .size(10)
                                .color(theme::muted()),
                            );
                        }
                        container(scrollable(tree).height(Length::Fill))
                            .padding([8, 10])
                            .width(Length::Fill)
                            .height(Length::Fill)
                            .style(elevated_style)
                            .into()
                    } else {
                        container(
                            column![
                                text(self.tr("This response is not JSON."))
                                    .size(14)
                                    .color(theme::text_color()),
                                text(self.tr("Switch to Body to inspect the raw content."))
                                    .size(12)
                                    .color(theme::muted()),
                            ]
                            .spacing(5),
                        )
                        .padding([8, 10])
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .style(elevated_style)
                        .into()
                    }
                }
            }
        };

        column![
            row![
                column![
                    text(self.tr("RESPONSE")).size(11).color(theme::muted()),
                    badge,
                ]
                .spacing(3),
                iced::widget::Space::new().width(Length::Fill),
                labeled_control(
                    "JSON field filter",
                    input(
                        InputTarget::JsonPointer,
                        "e.g. result.text",
                        &self.json_pointer_input
                    )
                    .width(Length::Fixed(190.0))
                ),
                button(self.tr("Copy")).on_press_maybe(
                    (!self.response_status.is_empty()).then_some(Message::CopyResponse),
                ),
                button(if self.response_preview_is_hex() {
                    "Text"
                } else {
                    "Hex"
                })
                .style(if self.response_preview_is_hex() {
                    selected_button_style
                } else {
                    neutral_button_style
                })
                .on_press_maybe(
                    (!self.response_bytes.is_empty()).then_some(Message::ToggleResponseHex),
                ),
                response_tab_button(
                    self.tr("Body"),
                    self.response_tab == ResponseTab::Body,
                    ResponseTab::Body
                ),
                response_tab_button(
                    self.tr("Tree"),
                    self.response_tab == ResponseTab::Tree,
                    ResponseTab::Tree
                ),
                response_tab_button(
                    self.tr("Headers"),
                    self.response_tab == ResponseTab::Headers,
                    ResponseTab::Headers
                ),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
            rule::horizontal(1).style(|_| rule::Style {
                color: theme::border(),
                radius: 0.0.into(),
                fill_mode: rule::FillMode::Full,
                snap: false,
            }),
            body,
        ]
        .spacing(8)
        .height(Length::Fill)
        .into()
    }

    fn navigation(&self) -> Element<'_, Message> {
        let workspaces: Vec<_> = self
            .workspaces
            .iter()
            .map(|workspace| NamedChoice {
                id: Some(workspace.id),
                name: workspace.name.clone(),
            })
            .collect();
        let workspace = workspaces
            .iter()
            .find(|choice| choice.id == Some(self.workspace.id))
            .cloned();
        let environments: Vec<_> = std::iter::once(NamedChoice {
            id: None,
            name: "No environment".to_owned(),
        })
        .chain(
            self.workspace
                .environments
                .iter()
                .map(|environment| NamedChoice {
                    id: Some(environment.id),
                    name: environment.name.clone(),
                }),
        )
        .collect();
        let environment = environments
            .iter()
            .find(|choice| choice.id == self.workspace.active_environment)
            .cloned();

        let mut items = column![
            row![
                text(self.tr("WORKSPACE")).size(11).color(theme::muted()),
                iced::widget::Space::new().width(Length::Fill),
                button(text(self.tr("＋ New")).size(12))
                    .on_press(Message::OpenDialog(Dialog::Create(CreateKind::Workspace))),
            ]
            .align_y(Alignment::Center),
            iced::widget::pick_list(workspaces, workspace, |choice: NamedChoice| {
                Message::SwitchWorkspace(choice.id.expect("workspace choices always have an ID"))
            })
            .text_size(12)
            .width(Length::Fill)
            .style(method_pick_style)
            .menu_style(pick_menu_style),
            row![
                text(self.tr("ENVIRONMENT")).size(11).color(theme::muted()),
                iced::widget::Space::new().width(Length::Fill),
                button(text(self.tr("＋ New")).size(12))
                    .on_press(Message::OpenDialog(Dialog::Create(CreateKind::Environment))),
            ]
            .align_y(Alignment::Center),
            iced::widget::pick_list(environments, environment, |choice: NamedChoice| {
                Message::EnvironmentSelected(choice.id)
            })
            .text_size(12)
            .width(Length::Fill)
            .style(method_pick_style)
            .menu_style(pick_menu_style),
            rule::horizontal(1).style(subtle_rule_style),
            row![
                text(self.tr("COLLECTIONS")).size(11).color(theme::muted()),
                iced::widget::Space::new().width(Length::Fill),
                button(self.tr("＋ Request"))
                    .style(accent_button_style)
                    .on_press(Message::OpenDialog(Dialog::Create(CreateKind::Request))),
            ]
            .spacing(4)
            .align_y(Alignment::Center),
            row![
                button(self.tr("＋ Collection"))
                    .on_press(Message::OpenDialog(Dialog::Create(CreateKind::Collection))),
                button(self.tr("＋ Folder"))
                    .on_press(Message::OpenDialog(Dialog::Create(CreateKind::Folder))),
            ]
            .spacing(4),
        ];
        items = items.push(input(
            InputTarget::TreeFilter,
            "Filter collections and requests",
            &self.tree_filter,
        ));
        if let Some(dragged_id) = self.dragging_entry {
            let label = self.entry_label(dragged_id);
            items = items.push(
                container(
                    column![
                        text(format!("{} {label}", self.tr("Moving")))
                            .size(11)
                            .color(theme::accent()),
                        text(self.tr("Drop above or below an item to reorder, or onto a folder to move inside."))
                            .size(10)
                            .color(theme::muted()),
                        button(self.tr("Cancel"))
                            .on_press(Message::CancelEntryDrag)
                            .width(Length::Fill),
                    ]
                    .spacing(5),
                )
                .padding(8)
                .width(Length::Fill)
                .style(context_menu_style),
            );
        }
        items = items.push(self.tree_button("Workspace variables", Selection::Workspace, 0));
        for collection in &self.workspace.collections {
            if !self.matches_tree_filter(&collection.name)
                && !collection
                    .entries
                    .iter()
                    .any(|entry| self.entry_matches_filter(entry))
            {
                continue;
            }
            items = items.push(self.tree_button(
                format!("▦  {}", collection.name),
                Selection::Collection(collection.id),
                0,
            ));
            items = self.append_entries(items, &collection.entries, 1);
        }
        scrollable(items.spacing(6).padding(iced::Padding {
            right: 12.0,
            ..iced::Padding::default()
        }))
        .height(Length::Fill)
        .into()
    }

    fn matches_tree_filter(&self, value: &str) -> bool {
        self.tree_filter.trim().is_empty()
            || value
                .to_lowercase()
                .contains(&self.tree_filter.trim().to_lowercase())
    }

    fn entry_matches_filter(&self, entry: &CollectionEntry) -> bool {
        match entry {
            CollectionEntry::Folder(folder) => {
                self.matches_tree_filter(&folder.name)
                    || folder
                        .entries
                        .iter()
                        .any(|entry| self.entry_matches_filter(entry))
            }
            CollectionEntry::Request(request) => {
                self.matches_tree_filter(&request.name)
                    || self.matches_tree_filter(&request.method)
                    || self.matches_tree_filter(&request.url)
            }
        }
    }

    fn append_entries<'a>(
        &'a self,
        mut list: iced::widget::Column<'a, Message>,
        entries: &'a [CollectionEntry],
        depth: usize,
    ) -> iced::widget::Column<'a, Message> {
        for entry in entries {
            match entry {
                CollectionEntry::Folder(folder) => {
                    if !self.matches_tree_filter(&folder.name)
                        && !folder
                            .entries
                            .iter()
                            .any(|entry| self.entry_matches_filter(entry))
                    {
                        continue;
                    }
                    list = list.push(self.tree_button(
                        format!("▰  {}", folder.name),
                        Selection::Folder(folder.id),
                        depth,
                    ));
                    list = self.append_entries(list, &folder.entries, depth + 1);
                }
                CollectionEntry::Request(request) => {
                    if !self.matches_tree_filter(&request.name)
                        && !self.matches_tree_filter(&request.method)
                        && !self.matches_tree_filter(&request.url)
                    {
                        continue;
                    }
                    list = list.push(self.request_tree_button(request, depth));
                }
            }
        }
        list
    }

    fn tree_button<'a>(
        &'a self,
        label: impl Into<String>,
        selection: Selection,
        depth: usize,
    ) -> Element<'a, Message> {
        let label = label.into();
        let active = self.selection == selection;
        let drag_handle: Element<'a, Message> = if let Selection::Folder(id) = selection {
            mouse_area(text("⠿").size(13).color(theme::muted()))
                .on_press(Message::StartEntryDrag(id))
                .interaction(iced::mouse::Interaction::Grab)
                .into()
        } else {
            iced::widget::Space::new().width(Length::Fixed(13.0)).into()
        };
        let item = button(
            row![
                iced::widget::Space::new().width(Length::Fixed((depth.saturating_mul(12)) as f32)),
                text(if active { "›" } else { "" })
                    .size(15)
                    .color(theme::accent()),
                drag_handle,
                text(label).size(13).color(theme::text_color()),
            ]
            .spacing(5)
            .align_y(Alignment::Center),
        )
        .style(if active {
            selected_button_style
        } else {
            neutral_button_style
        })
        .on_press(Message::Select(selection))
        .width(Length::Fill)
        .into();
        self.context_menu_row(selection, item)
    }

    fn request_tree_button<'a>(
        &'a self,
        request: &'a ApiRequest,
        depth: usize,
    ) -> Element<'a, Message> {
        let method = request.method.to_uppercase();
        let method_color = match method.as_str() {
            "GET" => Color::from_rgb8(112, 185, 255),
            "POST" => theme::accent(),
            "PUT" | "PATCH" => Color::from_rgb8(246, 188, 96),
            "DELETE" => theme::danger(),
            _ => theme::muted(),
        };
        let method_background = if method_color == theme::accent() {
            theme::accent_dark()
        } else {
            theme::panel_raised()
        };
        let active = self.selection == Selection::Request(request.id);
        let method_badge = container(
            text(method)
                .font(iced::Font::MONOSPACE)
                .size(10)
                .color(method_color),
        )
        .style(move |_| container::Style {
            background: Some(Background::Color(method_background)),
            border: Border::default().rounded(4),
            ..container::Style::default()
        })
        .padding([3, 5]);
        let drag_handle = mouse_area(text("⠿").size(13).color(theme::muted()))
            .on_press(Message::StartEntryDrag(request.id))
            .interaction(iced::mouse::Interaction::Grab);
        let item = button(
            row![
                iced::widget::Space::new().width(Length::Fixed((depth.saturating_mul(12)) as f32)),
                text(if active { "›" } else { "" })
                    .size(15)
                    .color(theme::accent()),
                drag_handle,
                method_badge,
                text(&request.name).size(12).color(theme::text_color()),
            ]
            .spacing(5)
            .align_y(Alignment::Center),
        )
        .padding([5, 8])
        .style(if active {
            selected_button_style
        } else {
            neutral_button_style
        })
        .on_press(Message::Select(Selection::Request(request.id)))
        .width(Length::Fill)
        .into();
        self.context_menu_row(Selection::Request(request.id), item)
    }

    fn context_menu_row<'a>(
        &'a self,
        selection: Selection,
        item: Element<'a, Message>,
    ) -> Element<'a, Message> {
        let mut row = mouse_area(item).on_right_press(Message::OpenContextMenu(selection));
        if self.dragging_entry.is_some()
            && matches!(
                selection,
                Selection::Collection(_) | Selection::Folder(_) | Selection::Request(_)
            )
        {
            row = row
                .on_move(move |point| Message::DragHoverOn(selection, point.y))
                .on_release(Message::DropEntryOn(selection))
                .interaction(iced::mouse::Interaction::Grabbing);
        } else if matches!(selection, Selection::Collection(_) | Selection::Folder(_)) {
            row = row.interaction(iced::mouse::Interaction::Pointer);
        }
        let mut row: Element<'_, Message> = row.into();
        if self.dragging_entry.is_some()
            && let Some((target, local_y)) = self.drag_hover_target
            && target == selection
        {
            let position = drop_position_for(selection, local_y);
            let background = match position {
                DropPosition::Inside => theme::accent_dark(),
                DropPosition::Before | DropPosition::After => theme::accent_surface(),
            };
            let border = theme::accent();
            row = container(row)
                .width(Length::Fill)
                .style(move |_| container::Style {
                    background: Some(Background::Color(background)),
                    border: Border::default().rounded(6).width(2).color(border),
                    ..container::Style::default()
                })
                .into();
        }
        if self.context_menu_target != Some(selection) {
            return row;
        }

        let menu: Element<'_, Message> = if self.renaming == Some(selection) {
            column![
                input(InputTarget::RenameBuffer, "Name", &self.rename_buffer)
                    .on_submit(Message::CommitRename)
                    .size(12)
                    .padding([5, 7])
                    .style(input_style),
                button(self.tr("Save name"))
                    .style(primary_button_style)
                    .on_press(Message::CommitRename)
                    .width(Length::Fill),
                button(self.tr("Cancel")).on_press(Message::CloseContextMenu),
            ]
            .spacing(3)
            .into()
        } else {
            let mut actions = column![]
                .spacing(2)
                .push(
                    button(self.tr("Export…"))
                        .on_press(Message::ContextAction(selection, ContextAction::Export))
                        .width(Length::Fill),
                )
                .push(
                    button(self.tr("Export as Postman JSON…"))
                        .on_press(Message::ContextAction(
                            selection,
                            ContextAction::ExportPostman,
                        ))
                        .width(Length::Fill),
                );
            if matches!(selection, Selection::Collection(_) | Selection::Folder(_)) {
                actions = actions
                    .push(
                        button(self.tr("New request"))
                            .on_press(Message::ContextAction(selection, ContextAction::NewRequest))
                            .width(Length::Fill),
                    )
                    .push(
                        button(self.tr("New folder"))
                            .on_press(Message::ContextAction(selection, ContextAction::NewFolder))
                            .width(Length::Fill),
                    );
            }
            if matches!(selection, Selection::Request(_)) {
                actions = actions.push(
                    button(self.tr("Create shortcut"))
                        .style(primary_button_style)
                        .on_press(Message::ContextAction(
                            selection,
                            ContextAction::CreateShortcut,
                        ))
                        .width(Length::Fill),
                );
            }
            if !matches!(selection, Selection::Workspace) {
                actions = actions
                    .push(
                        button(self.tr("Duplicate"))
                            .on_press(Message::ContextAction(selection, ContextAction::Duplicate))
                            .width(Length::Fill),
                    )
                    .push(
                        button(self.tr("Rename"))
                            .on_press(Message::ContextAction(selection, ContextAction::Rename))
                            .width(Length::Fill),
                    );
            }
            actions = actions.push(
                button(self.tr("Delete"))
                    .style(danger_button_style)
                    .on_press(Message::ContextAction(selection, ContextAction::Delete))
                    .width(Length::Fill),
            );
            actions.into()
        };
        column![
            row,
            container(menu)
                .width(Length::Fill)
                .padding([5, 6])
                .style(context_menu_style)
        ]
        .spacing(2)
        .into()
    }

    fn editor_panel(&self) -> Element<'_, Message> {
        match self.selection {
            Selection::Request(id) => {
                let compact = self.window_width < 1100.0;
                let sending = self.active_cancellation.is_some();
                let request = self.workspace.find_request(id);
                let body: Element<'_, Message> = match self.tab {
                    EditorTab::Params => self.key_value_panel(
                        request.map(|item| item.query.as_slice()).unwrap_or(&[]),
                        EditableRows::Query,
                        "Query parameters",
                        "Add parameter",
                        "Add query parameters to this request.",
                    ),
                    EditorTab::Headers => self.key_value_panel(
                        request.map(|item| item.headers.as_slice()).unwrap_or(&[]),
                        EditableRows::Headers,
                        "Headers",
                        "Add header",
                        "Add headers such as Accept or Content-Type.",
                    ),
                    EditorTab::Auth => scrollable(self.auth_panel(request).padding([0, 10]))
                        .height(Length::Fill)
                        .into(),
                    EditorTab::Body => self.body_panel(request),
                    EditorTab::Variables => self.variable_panel(
                        "Request scope",
                        "These values override variables from folders, collection, and workspace.",
                    ),
                };
                column![
                    row![
                        column![
                            text(self.tr("REQUEST")).size(11).color(theme::muted()),
                            input(InputTarget::RequestName, "Request name", &self.request_name)
                                .size(21)
                                .padding([0, 0])
                                .style(request_title_input_style)
                                .width(Length::Fixed(if compact { 270.0 } else { 420.0 })),
                        ]
                        .spacing(3),
                        iced::widget::Space::new().width(Length::Fill),
                        text(self.tr("Saved")).size(11).color(theme::accent()),
                    ]
                    .align_y(Alignment::Center),
                    row![
                        iced::widget::pick_list(
                            HTTP_METHODS,
                            Some(self.method.as_str()),
                            |method| Message::MethodChanged(method.to_owned()),
                        )
                        .text_size(13)
                        .padding([7, 9])
                        .style(method_pick_style)
                        .menu_style(pick_menu_style)
                        .width(Length::Fixed(if compact {
                            96.0
                        } else {
                            112.0
                        })),
                        input(InputTarget::Url, "https://api.example.com/path", &self.url,)
                            .width(Length::Fill),
                        button(if sending { "Cancel" } else { "Send  →" })
                            .style(if sending {
                                danger_button_style
                            } else {
                                primary_button_style
                            })
                            .on_press(if sending {
                                Message::CancelRun
                            } else {
                                Message::RunRequest
                            }),
                    ]
                    .spacing(if compact { 5 } else { 8 })
                    .align_y(Alignment::Center),
                    row![
                        input(
                            InputTarget::RequestDescription,
                            "Description (optional)",
                            &self.request_description,
                        ),
                        button(text(if self.request_options_open { "▾ Options" } else { "▸ Options" }).size(12))
                            .on_press(Message::ToggleRequestOptions),
                    ].spacing(8).align_y(Alignment::Center),
                    self.request_options_open.then(|| column![
                        row![
                            labeled_control("Timeout (ms)", input(InputTarget::Timeout, "30000", &self.timeout_input)
                                .width(Length::Fixed(104.0))),
                            labeled_control("Max response (bytes)", input(
                                InputTarget::ResponseLimit, "10485760", &self.response_limit_input,
                            ).width(Length::Fixed(132.0))),
                            labeled_control("Response format", iced::widget::pick_list(
                                &["auto", "json", "text", "binary"][..],
                                Some(request
                                    .map(|request| request.response_kind.as_str())
                                    .unwrap_or("auto")),
                                |kind| Message::ResponseKindChanged(kind.to_owned()),
                            )
                            .text_size(11)
                            .padding([7, 9])
                            .width(Length::Fixed(108.0))
                            .style(method_pick_style)
                            .menu_style(pick_menu_style)),
                            checkbox(
                                request
                                    .map(|request| request.follow_redirects)
                                    .unwrap_or(true),
                            )
                            .label(self.tr("Follow redirects"))
                            .on_toggle(Message::FollowRedirectsToggled),
                        ]
                        .spacing(10)
                        .align_y(Alignment::End),
                        text("Max response limits how much of a large body Thandy reads and stores (10485760 bytes = 10 MB).")
                            .size(10)
                            .color(theme::muted()),
                    ]
                    .spacing(5)),
                    rule::horizontal(1).style(|_| rule::Style {
                        color: theme::border(),
                        radius: 0.0.into(),
                        fill_mode: rule::FillMode::Full,
                        snap: false,
                    }),
                    row![
                        tab_button("Params", self.tab == EditorTab::Params, EditorTab::Params),
                        tab_button(
                            "Headers",
                            self.tab == EditorTab::Headers,
                            EditorTab::Headers
                        ),
                        tab_button("Auth", self.tab == EditorTab::Auth, EditorTab::Auth),
                        tab_button("Body", self.tab == EditorTab::Body, EditorTab::Body),
                        tab_button(
                            "Variables",
                            self.tab == EditorTab::Variables,
                            EditorTab::Variables
                        ),
                    ]
                    .spacing(7)
                    .align_y(Alignment::Center),
                    container(body)
                        .style(elevated_style)
                        .padding(if compact { 8 } else { 10 })
                        .width(Length::Fill)
                        .height(Length::Fill),
                ]
                .spacing(if compact { 8 } else { 10 })
                .height(Length::Fill)
                .into()
            }
            Selection::Workspace => column![
                text(self.tr("WORKSPACE")).size(11).color(theme::muted()),
                text(self.tr("Workspace settings")).size(22).color(theme::text_color()),
                input(
                    InputTarget::WorkspaceName,
                    "Workspace name",
                    &self.workspace.name,
                )
                .width(Length::Fixed(360.0)),
                row![
                    button(self.tr("Global variables"))
                        .style(if self.edit_environment_scope {
                            neutral_button_style
                        } else {
                            selected_button_style
                        })
                        .on_press_maybe(
                            self.edit_environment_scope
                                .then_some(Message::ToggleEnvironmentScope),
                        ),
                    button(text(format!(
                        "Environment · {}",
                        self.workspace
                            .active_environment
                            .and_then(|id| self
                                .workspace
                                .environments
                                .iter()
                                .find(|environment| environment.id == id))
                            .map_or("none selected", |environment| environment.name.as_str())
                    )))
                    .style(if self.edit_environment_scope {
                        selected_button_style
                    } else {
                        neutral_button_style
                    })
                    .on_press_maybe(
                        (self.workspace.active_environment.is_some()
                            && !self.edit_environment_scope)
                            .then_some(Message::ToggleEnvironmentScope),
                    ),
                ]
                .spacing(6),
                self.variable_panel(
                    if self.edit_environment_scope {
                        "Environment scope"
                    } else {
                        "Global scope"
                    },
                    if self.edit_environment_scope {
                        "Only active when this environment is selected. Overrides globals, collections, folders and requests."
                    } else {
                        "Available to every collection. More specific scopes override these values."
                    },
                ),
            ]
            .spacing(8)
            .height(Length::Fill)
            .into(),
            Selection::Collection(_) => column![
                text(self.tr("COLLECTION")).size(11).color(theme::muted()),
                text(self.tr("Collection settings")).size(22).color(theme::text_color()),
                input(
                    InputTarget::RequestName,
                    "Collection name",
                    &self.request_name
                )
                .width(Length::Fixed(360.0)),
                self.variable_panel(
                    "Collection scope",
                    "Inherited by every folder and request in this collection.",
                ),
            ]
            .spacing(8)
            .height(Length::Fill)
            .into(),
            Selection::Folder(_) => column![
                text(self.tr("FOLDER")).size(11).color(theme::muted()),
                text(self.tr("Folder settings")).size(22).color(theme::text_color()),
                input(InputTarget::RequestName, "Folder name", &self.request_name)
                    .width(Length::Fixed(360.0)),
                self.variable_panel(
                    "Folder scope",
                    "Inherited by nested folders and requests inside this folder.",
                ),
            ]
            .spacing(8)
            .height(Length::Fill)
            .into(),
            Selection::Shortcut(id) => {
                let action = self.actions.iter().find(|action| action.id == id);
                column![
                    text(self.tr("SAVED SHORTCUT")).size(11).color(theme::muted()),
                    text(action.map(|item| item.name.as_str()).unwrap_or("Shortcut")).size(22),
                    text(action.map(|item| item.description.as_str()).unwrap_or(""))
                        .size(14)
                        .color(theme::muted()),
                    text(
                        action
                            .map(|item| format!("Trigger: {}", item.trigger.kind))
                            .unwrap_or_default()
                    )
                    .size(13),
                    button(self.tr("Export selected"))
                        .style(primary_button_style)
                        .on_press(Message::Export),
                ]
                .spacing(8)
                .height(Length::Fill)
                .into()
            }
        }
    }

    fn key_value_panel<'a>(
        &'a self,
        rows: &'a [KeyValue],
        target: EditableRows,
        title: &'static str,
        add_label: &'static str,
        empty_message: &'static str,
    ) -> Element<'a, Message> {
        let mut content = column![
            row![
                column![
                    text(title).size(16).color(theme::text_color()),
                    text(self.tr("Use {{variable}} to insert scoped values."))
                        .size(12)
                        .color(theme::muted()),
                ]
                .spacing(3),
                iced::widget::Space::new().width(Length::Fill),
                button(text(format!("＋ {add_label}")))
                    .style(accent_button_style)
                    .on_press(Message::AddRow(target)),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
            row![
                text("ON")
                    .size(10)
                    .color(theme::muted())
                    .width(Length::Fixed(40.0)),
                text("KEY")
                    .size(10)
                    .color(theme::muted())
                    .width(Length::FillPortion(2)),
                text("VALUE")
                    .size(10)
                    .color(theme::muted())
                    .width(Length::FillPortion(3)),
                text("").width(Length::Fixed(38.0)),
            ]
            .spacing(8)
            .padding([4, 8]),
        ]
        .spacing(8);

        if rows.is_empty() {
            content = content.push(
                container(text(empty_message).size(13).color(theme::muted()))
                    .width(Length::Fill)
                    .padding(10),
            );
        } else {
            for (index, item) in rows.iter().enumerate() {
                let row = row![
                    checkbox(item.enabled)
                        .on_toggle(move |enabled| Message::RowEnabledChanged(
                            target, index, enabled
                        ))
                        .width(Length::Fixed(40.0)),
                    input(InputTarget::RowName(target, index), "Key", &item.name,)
                        .width(Length::FillPortion(2)),
                    input(InputTarget::RowValue(target, index), "Value", &item.value,)
                        .width(Length::FillPortion(3)),
                    button("×")
                        .style(danger_button_style)
                        .on_press(Message::RemoveRow(target, index)),
                ]
                .spacing(8)
                .align_y(Alignment::Center);
                content = content.push(container(row).padding([3, 2]));
            }
        }
        scrollable(content.padding(iced::Padding {
            right: 12.0,
            ..iced::Padding::default()
        }))
        .height(Length::Fill)
        .into()
    }

    fn multipart_panel<'a>(&'a self, fields: &'a [MultipartField]) -> Element<'a, Message> {
        let mut content = column![
            row![
                column![
                    text(self.tr("Multipart form-data"))
                        .size(14)
                        .color(theme::text_color()),
                    text("Send named text fields and file parts together.")
                        .size(11)
                        .color(theme::muted()),
                ]
                .spacing(2),
                iced::widget::Space::new().width(Length::Fill),
                button(self.tr("＋ Text field"))
                    .style(neutral_button_style)
                    .on_press(Message::AddMultipartField),
                button(self.tr("＋ Import files"))
                    .style(accent_button_style)
                    .on_press(Message::PickMultipartFiles(MultipartFileTarget::Append)),
            ]
            .spacing(7)
            .align_y(Alignment::Center),
            row![
                text("ON")
                    .size(10)
                    .color(theme::muted())
                    .width(Length::Fixed(40.0)),
                text("PART NAME")
                    .size(10)
                    .color(theme::muted())
                    .width(Length::FillPortion(2)),
                text("VALUE / FILE PATH")
                    .size(10)
                    .color(theme::muted())
                    .width(Length::FillPortion(3)),
                text("").width(Length::Fixed(102.0)),
                text("").width(Length::Fixed(38.0)),
            ]
            .spacing(7)
            .padding([4, 8]),
        ]
        .spacing(7);

        if fields.is_empty() {
            content = content.push(
                container(
                    text(self.tr("Add a text field or import one or more files."))
                        .size(12)
                        .color(theme::muted()),
                )
                .padding(10)
                .width(Length::Fill),
            );
        } else {
            for (index, field) in fields.iter().enumerate() {
                let is_file = field.kind == "file";
                let row = row![
                    checkbox(field.enabled)
                        .on_toggle(move |enabled| {
                            Message::MultipartEnabledChanged(index, enabled)
                        })
                        .width(Length::Fixed(40.0)),
                    input(
                        InputTarget::MultipartName(index),
                        if is_file {
                            "File field name"
                        } else {
                            "Field name"
                        },
                        &field.name,
                    )
                    .width(Length::FillPortion(2)),
                    input(
                        InputTarget::MultipartValue(index),
                        if is_file { "/path/to/file" } else { "Value" },
                        &field.value,
                    )
                    .width(Length::FillPortion(3)),
                    button(if is_file {
                        "Replace file"
                    } else {
                        "Choose file"
                    })
                    .style(neutral_button_style)
                    .on_press(Message::PickMultipartFiles(
                        MultipartFileTarget::Replace(index),
                    )),
                    button("×")
                        .style(danger_button_style)
                        .on_press(Message::RemoveMultipartField(index)),
                ]
                .spacing(7)
                .align_y(Alignment::Center);
                content = content.push(container(row).padding([3, 2]));
            }
        }
        scrollable(content.spacing(7)).height(Length::Fill).into()
    }

    fn selected_variables(&self) -> &[Variable] {
        match self.selection {
            Selection::Workspace if self.edit_environment_scope => self
                .workspace
                .active_environment
                .and_then(|id| self.workspace.environments.iter().find(|env| env.id == id))
                .map_or(&[], |environment| environment.variables.as_slice()),
            Selection::Workspace => &self.workspace.variables,
            Selection::Collection(id) => self
                .workspace
                .find_collection(id)
                .map_or(&[], |item| &item.variables),
            Selection::Folder(id) => self
                .workspace
                .find_folder(id)
                .map_or(&[], |item| &item.variables),
            Selection::Request(id) => self
                .workspace
                .find_request(id)
                .map_or(&[], |item| &item.variables),
            Selection::Shortcut(_) => &[],
        }
    }

    fn variable_panel(
        &self,
        title: &'static str,
        description: &'static str,
    ) -> Element<'_, Message> {
        let variables = self.selected_variables();
        let scope = match self.selection {
            Selection::Workspace if self.edit_environment_scope => "environment",
            Selection::Workspace => "workspace",
            Selection::Collection(_) => "collection",
            Selection::Folder(_) => "folder",
            Selection::Request(_) => "request",
            Selection::Shortcut(_) => "shortcut",
        };
        let mut content = column![
            row![
                column![
                    text(title).size(16).color(theme::text_color()),
                    text(description).size(12).color(theme::muted()),
                ]
                .spacing(3),
                iced::widget::Space::new().width(Length::Fill),
                button(self.tr("＋ Add variable"))
                    .style(accent_button_style)
                    .on_press(Message::AddRow(EditableRows::Variables)),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        ]
        .spacing(10);
        if variables.is_empty() {
            content = content.push(
                container(
                    column![
                        text(self.tr("No variables in this scope yet")).size(14).color(theme::text_color()),
                        text("Click “＋ Add variable”, name it (for example api_key) and type a value.")
                            .size(12)
                            .color(theme::muted()),
                        text(format!(
                            "Use {{{{api_key}}}} wherever you would paste the value. These live in the {scope}; closer scopes win: request › folder › collection › workspace or environment."
                        ))
                        .size(12)
                        .color(theme::muted()),
                    ]
                    .spacing(5),
                )
                .padding(12)
                .width(Length::Fill)
                .style(panel_style),
            );
        } else {
            content = content.push(
                text(format!(
                    "Use {{{{name}}}} anywhere in a request. Thandy substitutes the value at send time; these live in the {scope}, and closer scopes win."
                ))
                .size(11)
                .color(theme::muted()),
            );
            for (index, variable) in variables.iter().enumerate() {
                let value_control: Element<'_, Message> = if variable.kind == VariableKind::Select {
                    let selected = variable
                        .options
                        .iter()
                        .find(|option| option.trim() == variable.value.trim())
                        .cloned();
                    iced::widget::pick_list(variable.options.clone(), selected, move |value| {
                        Message::RowValueChanged(EditableRows::Variables, index, value)
                    })
                    .placeholder("Choose a value")
                    .text_size(13)
                    .padding([7, 9])
                    .style(method_pick_style)
                    .menu_style(pick_menu_style)
                    .width(Length::FillPortion(3))
                    .into()
                } else {
                    input(
                        InputTarget::RowValue(EditableRows::Variables, index),
                        "Value",
                        &variable.value,
                    )
                    .width(Length::FillPortion(3))
                    .into()
                };
                let header = row![
                    checkbox(variable.enabled)
                        .on_toggle(move |enabled| Message::RowEnabledChanged(
                            EditableRows::Variables,
                            index,
                            enabled
                        ))
                        .width(Length::Fixed(40.0)),
                    input(
                        InputTarget::RowName(EditableRows::Variables, index),
                        "Variable name",
                        &variable.name,
                    )
                    .width(Length::FillPortion(2)),
                    value_control,
                    column![
                        text("Type").size(10).color(theme::muted()),
                        iced::widget::pick_list(
                            VariableKind::ALL,
                            Some(variable.kind),
                            move |kind| Message::VariableKindChanged(index, kind),
                        )
                        .text_size(12)
                        .padding([7, 6])
                        .style(method_pick_style)
                        .menu_style(pick_menu_style)
                        .width(Length::Fill),
                    ]
                    .spacing(2)
                    .width(Length::Fixed(84.0)),
                    button("×")
                        .style(danger_button_style)
                        .on_press(Message::RemoveRow(EditableRows::Variables, index)),
                ]
                .spacing(8)
                .align_y(Alignment::Center);
                let token = String::from("{{") + &variable.name + "}}";
                let resolved = variable.resolved_value();
                let (preview, preview_color) = if variable.name.trim().is_empty() {
                    (
                        "Give this variable a name so you can reference it.".to_owned(),
                        theme::danger(),
                    )
                } else if !variable.enabled {
                    (
                        format!("{token} is turned off and will not be replaced."),
                        theme::muted(),
                    )
                } else if resolved.trim().is_empty() {
                    (
                        format!("{token} has no value yet — requests would send it empty."),
                        theme::danger(),
                    )
                } else {
                    (format!("Send {token} → “{resolved}”"), theme::muted())
                };
                let mut card =
                    column![header, text(preview).size(11).color(preview_color)].spacing(6);
                if variable.kind == VariableKind::Select {
                    let mut options = column![
                        text(self.tr("Allowed values"))
                            .size(11)
                            .color(theme::muted())
                    ]
                    .spacing(4);
                    for (option_index, option) in variable.options.iter().enumerate() {
                        options = options.push(
                            row![
                                input(
                                    InputTarget::VariableOption(index, option_index),
                                    "Option",
                                    option,
                                )
                                .width(Length::Fill),
                                button(text(self.tr("Remove")).size(11))
                                    .style(neutral_button_style)
                                    .on_press(Message::VariableOptionRemoved(index, option_index)),
                            ]
                            .spacing(6)
                            .align_y(Alignment::Center),
                        );
                    }
                    options = options.push(
                        row![
                            button(text(self.tr("＋ Add option")).size(11))
                                .style(neutral_button_style)
                                .on_press(Message::VariableOptionAdded(index)),
                            text("The request always uses the chosen option.")
                                .size(11)
                                .color(theme::muted()),
                        ]
                        .spacing(8)
                        .align_y(Alignment::Center),
                    );
                    if let Some(issue) = variable_issue(variable) {
                        options = options.push(
                            text(format!("Needs attention: {issue}"))
                                .size(11)
                                .color(theme::danger()),
                        );
                    }
                    card = card.push(options);
                }
                content = content.push(
                    container(card)
                        .padding([8, 10])
                        .width(Length::Fill)
                        .style(panel_style),
                );
            }
        }
        scrollable(content.spacing(8).padding(iced::Padding {
            right: 12.0,
            ..iced::Padding::default()
        }))
        .height(Length::Fill)
        .into()
    }

    fn auth_panel<'a>(
        &'a self,
        request: Option<&'a ApiRequest>,
    ) -> iced::widget::Column<'a, Message> {
        let auth = request
            .map(|request| &request.auth)
            .unwrap_or(&AuthConfig::None);
        let mut panel = column![labeled_control(
            "Authorization type",
            iced::widget::pick_list(
                &[
                    "None",
                    "Bearer",
                    "Basic",
                    "API key · header",
                    "API key · query"
                ][..],
                Some(auth_kind(auth)),
                |kind| Message::AuthKind(kind.to_owned()),
            )
            .width(Length::Fixed(196.0))
            .text_size(13)
            .style(method_pick_style)
            .menu_style(pick_menu_style)
        ),]
        .spacing(12);
        let secret_visible = self.auth_secret_visible;
        let secret_input = |placeholder: &'static str, value: &str| -> Element<'_, Message> {
            row![
                input(InputTarget::AuthValue, placeholder, value)
                    .secure(!secret_visible)
                    .width(Length::Fill),
                button(text(if secret_visible { "Hide" } else { "Show" }).size(11))
                    .style(neutral_button_style)
                    .on_press(Message::ToggleAuthSecretVisibility),
            ]
            .spacing(6)
            .align_y(Alignment::Center)
            .into()
        };
        let fields: Element<'_, Message> = match auth {
            AuthConfig::Bearer { token } => labeled_control(
                "Bearer token",
                secret_input("Token or {{token}}", token),
            ),
            AuthConfig::Basic { username, password } => row![
                labeled_control("Username", input(InputTarget::AuthName, "Username", username)),
                labeled_control(
                    "Password",
                    secret_input("Password or {{password}}", password),
                ),
            ]
            .spacing(10)
            .into(),
            AuthConfig::ApiKey { name, value, location } => row![
                labeled_control(
                    if *location == ApiKeyLocation::Header { "Header name" } else { "Parameter name" },
                    input(InputTarget::AuthName,
                        if *location == ApiKeyLocation::Header { "X-API-Key" } else { "api_key" }, name)),
                labeled_control(
                    "Key value",
                    secret_input("Key or {{api_key}}", value),
                ),
            ]
            .spacing(10)
            .into(),
            AuthConfig::None => text("No authorization will be added. Choose a type if the endpoint requires credentials.")
                .size(12).color(theme::muted()).into(),
        };
        panel = panel.push(fields);
        if !matches!(auth, AuthConfig::None) {
            panel = panel.push(
                text("Use {{variable}} for a reusable value or {{secret.NAME}} for a vault entry.")
                    .size(12)
                    .color(theme::muted()),
            );
        }
        panel
    }

    fn body_panel<'a>(&'a self, request: Option<&'a ApiRequest>) -> Element<'a, Message> {
        let selected = request.map_or("None", |request| body_kind(&request.body));
        let mut panel = column![labeled_control(
            "Body format",
            iced::widget::pick_list(
                &[
                    "None",
                    "JSON",
                    "Text",
                    "URL encoded",
                    "Multipart",
                    "Raw file"
                ][..],
                Some(selected),
                |kind| Message::BodyKind(kind.to_owned()),
            )
            .width(Length::Fixed(196.0))
            .text_size(13)
            .style(method_pick_style)
            .menu_style(pick_menu_style)
        ),]
        .spacing(10);
        match request.map(|r| &r.body) {
            Some(ApiBody::Json { .. }) => {
                panel = panel
                    .push(
                        row![
                            text(self.tr("JSON body")).size(11).color(theme::muted()),
                            iced::widget::Space::new().width(Length::Fill),
                            button(text(self.tr("Validate")).size(11))
                                .style(neutral_button_style)
                                .on_press(Message::ValidateRequestBody),
                            button(text(self.tr("Copy")).size(11))
                                .style(neutral_button_style)
                                .on_press(Message::CopyRequestBody),
                            button(text(self.tr("Prettify")).size(11))
                                .style(neutral_button_style)
                                .on_press(Message::FormatRequestBody(true)),
                            button(text(self.tr("Minify")).size(11))
                                .style(neutral_button_style)
                                .on_press(Message::FormatRequestBody(false)),
                        ]
                        .spacing(5)
                        .align_y(Alignment::Center),
                    )
                    .push(
                        text_editor(&self.body_editor)
                            .id(EditableTarget::RequestBody.widget_id())
                            .placeholder("JSON request body…")
                            .on_action(Message::BodyAction)
                            .key_binding(|press| {
                                if matches!(
                                    press.key.as_ref(),
                                    iced::keyboard::Key::Named(iced::keyboard::key::Named::Tab)
                                ) && !press.modifiers.shift()
                                {
                                    Some(text_editor::Binding::Sequence(vec![
                                        text_editor::Binding::Insert(' '),
                                        text_editor::Binding::Insert(' '),
                                    ]))
                                } else {
                                    text_editor::Binding::from_key_press(press)
                                }
                            })
                            .font(iced::Font::MONOSPACE)
                            .size(13)
                            .style(editor_style)
                            .height(Length::Fill),
                    )
            }
            Some(ApiBody::Text { .. }) => {
                panel = panel
                    .push(input(
                        InputTarget::BodyContentType,
                        "Content-Type",
                        &self.body_content_type,
                    ))
                    .push(
                        text_editor(&self.body_editor)
                            .id(EditableTarget::RequestBody.widget_id())
                            .placeholder("Text request body…")
                            .on_action(Message::BodyAction)
                            .font(iced::Font::MONOSPACE)
                            .size(13)
                            .style(editor_style)
                            .height(Length::Fill),
                    )
            }
            Some(ApiBody::FormUrlEncoded { fields }) => {
                panel = panel.push(self.key_value_panel(
                    fields,
                    EditableRows::Form,
                    "URL encoded fields",
                    "Add field",
                    "Add fields to send with this request.",
                ));
            }
            Some(ApiBody::Multipart { fields }) => {
                panel = panel.push(self.multipart_panel(fields));
            }
            Some(ApiBody::Binary { path, .. }) => {
                panel = panel
                    .push(text(self.tr("Raw file body")).size(13))
                    .push(
                        text("Sends one file as the entire request body, without form fields.")
                            .size(11)
                            .color(theme::muted()),
                    )
                    .push(
                        row![
                            input(InputTarget::BinaryPath, "/path/to/file", path)
                                .width(Length::Fill),
                            button(self.tr("Choose file"))
                                .style(neutral_button_style)
                                .on_press(Message::PickBinaryFile),
                        ]
                        .spacing(7)
                        .align_y(Alignment::Center),
                    )
                    .push(input(
                        InputTarget::BinaryContentType,
                        "Content-Type (optional)",
                        &self.binary_content_type,
                    ))
            }
            _ => panel = panel.push(text(self.tr("This request sends no body.")).size(13)),
        }
        panel.into()
    }
}

// Colors come from the active design-token palette in `theme` so the whole
// application can switch between the dark and light themes at runtime.

fn boot_stream() -> impl iced::futures::Stream<Item = ()> {
    iced::stream::channel(1, async |mut output| {
        let _ = output.send(()).await;
    })
}

fn apply_activation_token(settings: &mut iced::window::Settings, token: Option<String>) {
    #[cfg(target_os = "linux")]
    {
        settings.platform_specific.activation_token = token;
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (settings, token);
    }
}

fn app_theme(mode: theme::ThemeMode) -> Theme {
    Theme::custom("Thandy", theme::palette(mode))
}

fn preview_color(kind: preview::HighlightKind) -> Color {
    use preview::HighlightKind;
    let tokens = theme::active_tokens();
    match kind {
        HighlightKind::Plain => tokens.text,
        HighlightKind::Key => tokens.accent,
        HighlightKind::String => tokens.success,
        HighlightKind::Number => tokens.warning,
        HighlightKind::Bool => tokens.accent,
        HighlightKind::Null => tokens.muted,
        HighlightKind::Punctuation => tokens.muted,
    }
}

/// Renders a monospaced response preview. JSON bodies are tokenised into
/// coloured spans; plain text, headers and hex dumps stay one span per line.
fn response_preview_lines(body: &str, highlight_json: bool) -> Element<'static, Message> {
    const MAX_PREVIEW_LINES: usize = 2_000;
    let lines = if highlight_json {
        preview::syntax_lines(body)
    } else {
        body.split_terminator('\n')
            .map(|line| vec![(line.to_owned(), preview::HighlightKind::Plain)])
            .collect()
    };
    let total = lines.len();
    let mut content = column![].spacing(1).width(Length::Fill);
    for spans in lines.into_iter().take(MAX_PREVIEW_LINES) {
        let mut line = row![].spacing(0);
        for (segment, kind) in spans {
            line = line.push(
                text(segment)
                    .font(iced::Font::MONOSPACE)
                    .size(12)
                    .color(preview_color(kind)),
            );
        }
        content = content.push(line);
    }
    if total > MAX_PREVIEW_LINES {
        content = content.push(
            text(format!(
                "Showing first {MAX_PREVIEW_LINES} of {total} lines. Use the JSON filter or copy the response for the rest."
            ))
            .size(11)
            .color(theme::muted()),
        );
    }
    content.into()
}

fn button<'a>(content: impl Into<Element<'a, Message>>) -> iced::widget::Button<'a, Message> {
    iced_button(content)
        .padding([4, 7])
        .style(neutral_button_style)
}

/// Keep the field's name visible after the user enters a value.
fn labeled_control<'a>(
    label: &'static str,
    control: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    column![text(label).size(10).color(theme::muted()), control.into()]
        .spacing(4)
        .into()
}

/// A titled card with generous padding, so the editor reads as sections
/// instead of one dense wall of controls.
fn editor_section<'a>(
    title: &'static str,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    container(column![text(title).size(10).color(theme::muted()), content.into()].spacing(9))
        .padding([11, 14])
        .width(Length::Fill)
        .style(|_| container::Style {
            background: Some(Background::Color(theme::surface())),
            border: Border::default()
                .rounded(10)
                .width(1)
                .color(theme::border()),
            ..container::Style::default()
        })
        .into()
}

fn panel_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(theme::surface())),
        border: Border::default().rounded(6),
        ..container::Style::default()
    }
}

fn sidebar_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(theme::surface())),
        border: Border::default().rounded(6),
        ..container::Style::default()
    }
}

fn elevated_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(theme::panel())),
        border: Border::default().rounded(6),
        ..container::Style::default()
    }
}

fn context_menu_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(theme::panel_raised())),
        border: Border::default().rounded(6),
        ..container::Style::default()
    }
}

fn subtle_rule_style(_theme: &Theme) -> rule::Style {
    rule::Style {
        color: theme::subtle_rule(),
        radius: 0.0.into(),
        fill_mode: rule::FillMode::Full,
        snap: false,
    }
}

fn shortcut_key(label: &'static str) -> Element<'static, Message> {
    container(text(label).size(11).color(theme::accent()))
        .padding([3, 7])
        .style(context_menu_style)
        .into()
}

fn brand_icon(size: f32) -> Element<'static, Message> {
    iced::widget::image(iced::widget::image::Handle::from_bytes(
        include_bytes!("../../../Ícone de Chat Roxo em Gradiente.png").as_slice(),
    ))
    .width(Length::Fixed(size))
    .height(Length::Fixed(size))
    .into()
}

fn app_window_icon() -> iced::window::Icon {
    let image = image::load_from_memory(include_bytes!(
        "../../../Ícone de Chat Roxo em Gradiente.png"
    ))
    .expect("embedded Thandy mark must be a valid PNG")
    .resize_exact(512, 512, image::imageops::FilterType::Lanczos3)
    .into_rgba8();
    iced::window::icon::from_rgba(image.into_raw(), 512, 512)
        .expect("embedded Thandy window icon must be valid RGBA")
}

fn neutral_button_style(
    _theme: &Theme,
    status: iced::widget::button::Status,
) -> iced::widget::button::Style {
    use iced::widget::button::Status;
    let background = match status {
        Status::Hovered => Some(Background::Color(theme::panel_raised())),
        Status::Pressed => Some(Background::Color(theme::accent_dark())),
        _ => None,
    };
    iced::widget::button::Style {
        background,
        text_color: if status == Status::Disabled {
            theme::muted()
        } else {
            theme::text_color()
        },
        border: Border::default().rounded(6),
        ..iced::widget::button::Style::default()
    }
}

fn selected_button_style(
    _theme: &Theme,
    status: iced::widget::button::Status,
) -> iced::widget::button::Style {
    let background = if status == iced::widget::button::Status::Hovered {
        theme::active_tokens().selected_hover
    } else {
        theme::accent_dark()
    };
    iced::widget::button::Style {
        background: Some(Background::Color(background)),
        text_color: theme::accent(),
        border: Border::default().rounded(6),
        ..iced::widget::button::Style::default()
    }
}

fn accent_button_style(
    _theme: &Theme,
    status: iced::widget::button::Status,
) -> iced::widget::button::Style {
    use iced::widget::button::Status;

    let (background, border, text_color) = match status {
        Status::Hovered => (
            theme::accent_surface_hover(),
            theme::accent_border_hover(),
            theme::active_tokens().accent_button_hover_text,
        ),
        Status::Pressed => (
            theme::active_tokens().accent_button_pressed,
            theme::accent_border_hover(),
            theme::active_tokens().accent_button_hover_text,
        ),
        _ => (
            theme::accent_surface(),
            theme::accent_border(),
            theme::accent_text(),
        ),
    };
    iced::widget::button::Style {
        background: Some(Background::Color(background)),
        text_color,
        border: Border::default().rounded(7).width(1).color(border),
        ..iced::widget::button::Style::default()
    }
}

/// The one action that commits a screen (send, save). Same hue family as the
/// quiet chips, but solid enough to read as the primary choice on the row.
fn primary_button_style(
    _theme: &Theme,
    status: iced::widget::button::Status,
) -> iced::widget::button::Style {
    use iced::widget::button::Status;

    if status == Status::Disabled {
        return iced::widget::button::Style {
            background: Some(Background::Color(theme::panel_raised())),
            text_color: theme::muted(),
            border: Border::default().rounded(7).width(1).color(theme::border()),
            ..iced::widget::button::Style::default()
        };
    }
    let tokens = theme::active_tokens();
    let (background, border) = match status {
        Status::Hovered => (tokens.primary_button_hover, tokens.accent_border_hover),
        Status::Pressed => (tokens.primary_button_pressed, tokens.accent_border_hover),
        _ => (tokens.primary_button, tokens.accent_border),
    };
    iced::widget::button::Style {
        background: Some(Background::Color(background)),
        text_color: tokens.primary_text,
        border: Border::default().rounded(7).width(1).color(border),
        ..iced::widget::button::Style::default()
    }
}

fn danger_button_style(
    _theme: &Theme,
    status: iced::widget::button::Status,
) -> iced::widget::button::Style {
    let tokens = theme::active_tokens();
    let background = if status == iced::widget::button::Status::Hovered {
        tokens.danger_button_hover_bg
    } else {
        tokens.danger_button_bg
    };
    iced::widget::button::Style {
        background: Some(Background::Color(background)),
        text_color: theme::danger(),
        border: Border::default().rounded(6),
        ..iced::widget::button::Style::default()
    }
}

fn input_style(
    _theme: &Theme,
    status: iced::widget::text_input::Status,
) -> iced::widget::text_input::Style {
    let focused = matches!(status, iced::widget::text_input::Status::Focused { .. });
    let border_color = if focused {
        theme::accent()
    } else {
        theme::border()
    };
    iced::widget::text_input::Style {
        background: Background::Color(theme::input()),
        border: Border::default()
            .rounded(6)
            .width(if focused { 1 } else { 0 })
            .color(border_color),
        icon: theme::muted(),
        placeholder: theme::muted(),
        value: theme::text_color(),
        selection: theme::selection(),
    }
}

fn editor_style(
    _theme: &Theme,
    status: iced::widget::text_editor::Status,
) -> iced::widget::text_editor::Style {
    let focused = matches!(status, iced::widget::text_editor::Status::Focused { .. });
    let border_color = if focused {
        theme::accent()
    } else {
        theme::border()
    };
    iced::widget::text_editor::Style {
        background: Background::Color(theme::input()),
        border: Border::default()
            .rounded(7)
            .width(if focused { 1 } else { 0 })
            .color(border_color),
        placeholder: theme::muted(),
        value: theme::text_color(),
        selection: theme::selection(),
    }
}

fn request_title_input_style(
    _theme: &Theme,
    status: iced::widget::text_input::Status,
) -> iced::widget::text_input::Style {
    let focused = matches!(status, iced::widget::text_input::Status::Focused { .. });
    iced::widget::text_input::Style {
        background: Background::Color(if focused {
            Color::from_rgba8(168, 85, 247, 0.05)
        } else {
            Color::TRANSPARENT
        }),
        border: Border::default()
            .rounded(4)
            .width(if focused { 1 } else { 0 })
            .color(if focused {
                theme::accent()
            } else {
                Color::TRANSPARENT
            }),
        icon: theme::muted(),
        placeholder: theme::muted(),
        value: theme::text_color(),
        selection: theme::selection(),
    }
}

/// Dropdown surface for every `pick_list`.
///
/// The iced default menu is translucent, so the form behind it shows through
/// and two labels overlap. A solid panel keeps the options readable.
fn pick_menu_style(_theme: &Theme) -> iced::widget::overlay::menu::Style {
    iced::widget::overlay::menu::Style {
        background: Background::Color(theme::panel_raised()),
        border: Border::default().rounded(6).width(1).color(theme::border()),
        text_color: theme::text_color(),
        selected_text_color: theme::text_color(),
        selected_background: Background::Color(theme::accent_dark()),
        shadow: iced::Shadow {
            color: theme::active_tokens().shadow,
            offset: iced::Vector::new(0.0, 6.0),
            blur_radius: 14.0,
        },
    }
}

fn method_pick_style(
    _theme: &Theme,
    status: iced::widget::pick_list::Status,
) -> iced::widget::pick_list::Style {
    let hovered = matches!(
        status,
        iced::widget::pick_list::Status::Hovered
            | iced::widget::pick_list::Status::Opened { is_hovered: true }
    );
    iced::widget::pick_list::Style {
        text_color: theme::text_color(),
        placeholder_color: theme::muted(),
        handle_color: theme::accent(),
        background: Background::Color(if hovered {
            theme::panel_raised()
        } else {
            theme::input()
        }),
        border: Border::default()
            .rounded(6)
            .width(if hovered { 1 } else { 0 })
            .color(if hovered {
                theme::accent()
            } else {
                theme::border()
            }),
    }
}

fn modal_card_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(theme::modal_card())),
        border: Border::default()
            .rounded(14)
            .width(1)
            .color(theme::accent_border()),
        ..container::Style::default()
    }
}

fn modal_scrim_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(theme::scrim())),
        ..container::Style::default()
    }
}

fn modal_overlay<'a>(
    page: Element<'a, Message>,
    content: impl Into<Element<'a, Message>>,
    width: u32,
    close: Message,
) -> Element<'a, Message> {
    let scrim = iced::widget::opaque(
        mouse_area(
            container(iced::widget::Space::new())
                .width(Length::Fill)
                .height(Length::Fill)
                .style(modal_scrim_style),
        )
        .on_press(close),
    );
    let card = iced::widget::opaque(
        container(content)
            .width(Length::Fill)
            .max_width(width)
            .padding(20)
            .style(modal_card_style),
    );
    let centered = container(card)
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .padding(20);
    iced::widget::stack![page, scrim, centered].into()
}

fn dialog_name_id() -> iced::widget::Id {
    iced::widget::Id::new("thandy.dialog.name")
}

fn input<'a>(
    target: InputTarget,
    placeholder: &str,
    value: &str,
) -> iced::widget::TextInput<'a, Message> {
    let input = text_input(placeholder, value)
        .id(target.widget_id())
        .on_input(move |value| Message::InputChanged(target, value))
        .size(13)
        .padding([7, 9])
        .style(input_style);
    if target == InputTarget::Url {
        input.on_paste(Message::PasteRequestUrl)
    } else {
        input
    }
}

fn variable_issue(variable: &Variable) -> Option<String> {
    if variable.kind != VariableKind::Select {
        return None;
    }
    if variable.options.is_empty() {
        return Some("add at least one allowed value.".to_owned());
    }
    let mut seen = std::collections::BTreeSet::new();
    for option in &variable.options {
        let option = option.trim();
        if option.is_empty() {
            return Some("fill in or remove the empty option.".to_owned());
        }
        if !seen.insert(option) {
            return Some(format!("remove the repeated option \"{option}\"."));
        }
    }
    if !variable
        .options
        .iter()
        .any(|option| option.trim() == variable.value.trim())
    {
        return Some("choose one of the allowed values.".to_owned());
    }
    None
}

fn shortcut_step<'a>(
    number: &'static str,
    title: &'static str,
    hint: &'static str,
    body: Element<'a, Message>,
) -> Element<'a, Message> {
    container(
        column![
            row![
                container(text(number).size(10).color(theme::accent()))
                    .padding([3, 7])
                    .style(|_| container::Style {
                        background: Some(Background::Color(theme::accent_dark())),
                        border: Border::default().rounded(4),
                        ..container::Style::default()
                    }),
                text(title).size(15).color(theme::text_color()),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
            text(hint).size(11).color(theme::muted()),
            body,
        ]
        .spacing(7),
    )
    .padding(12)
    .width(Length::Fill)
    .style(context_menu_style)
    .into()
}

fn shortcut_input_card(
    title: &'static str,
    description: &'static str,
    status: &'static str,
    action: Option<Message>,
) -> Element<'static, Message> {
    let status_color = if action.is_some() {
        theme::success()
    } else {
        theme::muted()
    };
    let content = column![
        row![
            text(title).size(13).color(theme::text_color()),
            iced::widget::Space::new().width(Length::Fill),
            text(status).size(10).color(status_color),
        ]
        .align_y(Alignment::Center),
        text(description).size(11).color(theme::muted()),
    ]
    .spacing(6)
    .width(Length::Fill);

    if let Some(action) = action {
        button(content)
            .padding(12)
            .style(neutral_button_style)
            .on_press(action)
            .width(Length::Fill)
            .into()
    } else {
        container(content)
            .padding(12)
            .style(context_menu_style)
            .width(Length::Fill)
            .into()
    }
}

fn tab_button(label: &'static str, active: bool, tab: EditorTab) -> Element<'static, Message> {
    button(text(label).size(13))
        .style(if active {
            selected_button_style
        } else {
            neutral_button_style
        })
        .on_press(Message::Tab(tab))
        .into()
}

fn response_tab_button(
    label: &'static str,
    active: bool,
    tab: ResponseTab,
) -> Element<'static, Message> {
    button(text(label).size(12))
        .style(if active {
            selected_button_style
        } else {
            neutral_button_style
        })
        .on_press(Message::ResponseTab(tab))
        .into()
}

fn parse_key_values(text: &str) -> Vec<KeyValue> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() {
                return None;
            }
            let enabled = !line.starts_with('#');
            let line = line.strip_prefix('#').unwrap_or(line).trim();
            let (name, value) = line.split_once('=')?;
            Some(KeyValue {
                name: name.trim().to_owned(),
                value: value.trim().to_owned(),
                enabled,
                description: String::new(),
            })
        })
        .collect()
}

struct ShortcutPipelineOptions<'a> {
    trim: bool,
    uppercase: bool,
    strip_html: bool,
    base64: bool,
    copy: bool,
    notify: bool,
    save_path: &'a str,
}

/// Builds the ordered preprocessing and output plan for a request shortcut.
/// Keeping this pure makes the toggle-to-provider mapping directly testable.
fn shortcut_pipeline(
    options: ShortcutPipelineOptions<'_>,
) -> (Vec<ProviderConfig>, Vec<ProviderConfig>) {
    let mut preprocessing = Vec::new();
    if options.trim {
        preprocessing.push(ProviderConfig::new("trim"));
    }
    if options.uppercase {
        preprocessing.push(ProviderConfig::new("uppercase"));
    }
    if options.strip_html {
        preprocessing.push(ProviderConfig::new("strip_html"));
    }
    if options.base64 {
        preprocessing.push(ProviderConfig::new("base64_encode"));
    }
    let mut outputs = vec![ProviderConfig::new("show_result")];
    if options.copy {
        outputs.push(ProviderConfig::new("copy_to_clipboard"));
    }
    if options.notify {
        outputs.push(ProviderConfig::new("notify"));
    }
    if !options.save_path.trim().is_empty() {
        outputs.push(ProviderConfig {
            kind: "save_file".to_owned(),
            config: json!({"path": options.save_path.trim()}),
        });
    }
    (preprocessing, outputs)
}

fn format_key_values(values: &[KeyValue]) -> String {
    values
        .iter()
        .map(|item| {
            format!(
                "{}{}={}",
                if item.enabled { "" } else { "#" },
                item.name,
                item.value
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_multipart(text: &str) -> Vec<MultipartField> {
    parse_key_values(text)
        .into_iter()
        .map(|pair| {
            if let Some(path) = pair.value.strip_prefix('@') {
                MultipartField {
                    name: pair.name,
                    kind: "file".to_owned(),
                    value: path.to_owned(),
                    enabled: pair.enabled,
                    filename: PathBuf::from(path)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .map(str::to_owned),
                    content_type: None,
                }
            } else {
                MultipartField {
                    name: pair.name,
                    kind: "text".to_owned(),
                    value: pair.value,
                    enabled: pair.enabled,
                    filename: None,
                    content_type: None,
                }
            }
        })
        .collect()
}

fn multipart_file_field(path: PathBuf) -> MultipartField {
    let filename = path
        .file_name()
        .and_then(|filename| filename.to_str())
        .map(str::to_owned);
    let name = path
        .file_stem()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .or(filename.as_deref())
        .unwrap_or("file")
        .to_owned();
    MultipartField {
        name,
        kind: "file".to_owned(),
        value: path.to_string_lossy().into_owned(),
        enabled: true,
        filename,
        content_type: None,
    }
}

fn format_body(body: &ApiBody) -> String {
    match body {
        ApiBody::None => String::new(),
        ApiBody::Json { raw } | ApiBody::Text { raw, .. } => raw.clone(),
        ApiBody::FormUrlEncoded { fields } => format_key_values(fields),
        ApiBody::Multipart { fields } => fields
            .iter()
            .map(|field| {
                format!(
                    "{}{}={}",
                    if field.enabled { "" } else { "#" },
                    field.name,
                    if field.kind == "file" {
                        format!("@{}", field.value)
                    } else {
                        field.value.clone()
                    }
                )
            })
            .collect::<Vec<_>>()
            .join("\n"),
        ApiBody::Binary { path, .. } => path.clone(),
    }
}

fn auth_kind(auth: &AuthConfig) -> &'static str {
    match auth {
        AuthConfig::None => "None",
        AuthConfig::Bearer { .. } => "Bearer",
        AuthConfig::Basic { .. } => "Basic",
        AuthConfig::ApiKey {
            location: ApiKeyLocation::Header,
            ..
        } => "API key · header",
        AuthConfig::ApiKey {
            location: ApiKeyLocation::Query,
            ..
        } => "API key · query",
    }
}

fn body_kind(body: &ApiBody) -> &'static str {
    match body {
        ApiBody::None => "None",
        ApiBody::Json { .. } => "JSON",
        ApiBody::Text { .. } => "Text",
        ApiBody::FormUrlEncoded { .. } => "URL encoded",
        ApiBody::Multipart { .. } => "Multipart",
        ApiBody::Binary { .. } => "Raw file",
    }
}

fn unique_name<'a>(base: &str, existing: impl Iterator<Item = &'a str>) -> String {
    let names: Vec<String> = existing.map(|name| name.to_lowercase()).collect();
    if !names.contains(&base.to_lowercase()) {
        return base.to_owned();
    }
    let mut index = 2;
    loop {
        let name = format!("{base} ({index})");
        if !names.contains(&name.to_lowercase()) {
            return name;
        }
        index += 1;
    }
}

fn count_entries_requests(entries: &[CollectionEntry]) -> usize {
    entries
        .iter()
        .map(|entry| match entry {
            CollectionEntry::Request(_) => 1,
            CollectionEntry::Folder(folder) => count_entries_requests(&folder.entries),
        })
        .sum()
}

fn safe_file_stem(value: &str) -> String {
    let stem: String = value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                character
            } else {
                '-'
            }
        })
        .collect();
    let stem = stem.trim_matches('-').to_owned();
    if stem.is_empty() {
        "thandy".to_owned()
    } else {
        stem
    }
}

fn request_id_from_shortcut(action: &ActionDefinition) -> Option<Uuid> {
    if action.trigger.kind != "global_shortcut" {
        return None;
    }
    action
        .platform
        .get("request_id")
        .or_else(|| action.input.config.get("request_id"))
        .and_then(serde_json::Value::as_str)
        .and_then(|id| Uuid::parse_str(id).ok())
}

fn shortcut_hotkey_conflict(
    hotkey: &str,
    editing_id: Option<Uuid>,
    actions: &[ActionDefinition],
) -> bool {
    let Ok(hotkey) = hotkeys::normalize_shortcut(hotkey) else {
        return false;
    };
    RESERVED_SHORTCUTS
        .iter()
        .any(|reserved| *reserved == hotkey)
        || actions.iter().any(|action| {
            Some(action.id) != editing_id
                && action
                    .trigger
                    .config
                    .get("hotkey")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|existing| hotkeys::normalize_shortcut(existing).ok())
                    .is_some_and(|existing| existing == hotkey)
        })
}

fn shortcut_input_label(kind: &str) -> &'static str {
    match kind {
        "text_file" => "Text / file",
        "screenshot" => "Screenshot",
        "audio_recording" => "Audio recording",
        "api_request" => "Text / file",
        "clipboard" => "Clipboard",
        "selected_text" => "Selected text",
        _ => "Custom",
    }
}

fn shortcut_input_config(file_path: &str, hold_to_record: bool) -> serde_json::Value {
    json!({
        "file_path": file_path,
        "hold_to_record": hold_to_record,
    })
}

fn is_audio_input_kind(kind: &str) -> bool {
    matches!(kind, "audio_recording" | "audio")
}

/// Input kinds that open their own capture window or gather input directly
/// without needing the main API Studio window.
fn shortcut_input_uses_own_surface(kind: &str) -> bool {
    matches!(
        kind,
        "screenshot"
            | "audio_recording"
            | "audio"
            | "text_file"
            | "api_request"
            | "clipboard"
            | "selected_text"
            | "selected_file"
    )
}

/// Audio shortcuts record in the background on key press by default. Older
/// shortcuts saved before this option existed keep the same behavior, while an
/// explicit `false` opens the audio window as before.
fn action_hold_to_record(action: &ActionDefinition) -> bool {
    is_audio_input_kind(&action.input.kind)
        && action
            .input
            .config
            .get("hold_to_record")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true)
}

fn action_starts_hold_recording(action: &ActionDefinition) -> bool {
    action.trigger.kind == "global_shortcut"
        && action_hold_to_record(action)
        && action
            .input
            .config
            .get("file_path")
            .and_then(serde_json::Value::as_str)
            .is_none_or(|path| path.trim().is_empty())
}

fn attach_input_text(prepared: &mut PreparedRequest, text: &str) {
    prepared.input = std::mem::take(&mut prepared.input).with_text(text.to_owned());
    if prepared.action.execution.config["body"]["type"] == "none" {
        prepared.action.execution.config["body"] = json!({
            "type": "text",
            "value": "{{input.text}}",
            "content_type": "text/plain"
        });
    } else if prepared.action.execution.config["body"]["type"] == "multipart"
        && let Some(fields) = prepared.action.execution.config["body"]["fields"].as_array_mut()
    {
        fields.push(json!({
            "name": "text",
            "type": "text",
            "value": "{{input.text}}"
        }));
    }
}

/// In-progress drag, in image coordinates.
struct ScreenshotDrag {
    start: (f32, f32),
    current: (f32, f32),
    points: Vec<(f32, f32)>,
}

fn fit_image_rect(canvas: iced::Size, image: (u32, u32)) -> iced::Rectangle {
    let image_width = image.0.max(1) as f32;
    let image_height = image.1.max(1) as f32;
    let scale = (canvas.width / image_width).min(canvas.height / image_height);
    let width = image_width * scale;
    let height = image_height * scale;
    iced::Rectangle {
        x: (canvas.width - width) / 2.0,
        y: (canvas.height - height) / 2.0,
        width,
        height,
    }
}

fn screenshot_drag_shape(
    tool: ScreenshotTool,
    color: [u8; 4],
    thickness: u32,
    drag: &ScreenshotDrag,
) -> Option<screenshot_editor::Shape> {
    let distance =
        ((drag.current.0 - drag.start.0).powi(2) + (drag.current.1 - drag.start.1).powi(2)).sqrt();
    match tool {
        ScreenshotTool::Pen if drag.points.len() >= 2 => Some(screenshot_editor::Shape::Stroke {
            points: drag.points.clone(),
            color,
            width: thickness,
        }),
        ScreenshotTool::Highlighter if drag.points.len() >= 2 => {
            Some(screenshot_editor::Shape::Stroke {
                points: drag.points.clone(),
                color: [color[0], color[1], color[2], 105],
                width: thickness.saturating_mul(4).max(10),
            })
        }
        ScreenshotTool::Line if distance >= 2.0 => Some(screenshot_editor::Shape::Line {
            start: drag.start,
            end: drag.current,
            color,
            width: thickness,
        }),
        ScreenshotTool::Arrow if distance >= 2.0 => Some(screenshot_editor::Shape::Arrow {
            start: drag.start,
            end: drag.current,
            color,
            width: thickness,
        }),
        ScreenshotTool::Rectangle if distance >= 2.0 => Some(screenshot_editor::Shape::Rectangle {
            start: drag.start,
            end: drag.current,
            color,
            width: thickness,
        }),
        ScreenshotTool::Ellipse if distance >= 2.0 => Some(screenshot_editor::Shape::Ellipse {
            start: drag.start,
            end: drag.current,
            color,
            width: thickness,
        }),
        _ => None,
    }
}

fn render_screenshot_base(
    original_path: &std::path::Path,
    background: ScreenshotBackground,
    frame: ScreenshotFrame,
) -> Result<image::RgbaImage, String> {
    let screenshot = image::open(original_path)
        .map_err(|error| format!("could not open screenshot: {error}"))?
        .into_rgba8();
    let (width, height) = screenshot.dimensions();
    let (canvas_width, canvas_height) = if frame.is_framed() {
        (
            width.saturating_add(FRAME_MARGIN * 2),
            height
                .saturating_add(FRAME_HEADER)
                .saturating_add(FRAME_MARGIN * 2),
        )
    } else {
        (
            width.saturating_add(SHOT_PADDING * 2),
            height.saturating_add(SHOT_PADDING * 2),
        )
    };
    let mut canvas = screenshot_background_canvas(canvas_width, canvas_height, background);
    if frame.is_framed() {
        draw_window_frame(&mut canvas, &screenshot, background, frame);
    } else {
        image::imageops::overlay(
            &mut canvas,
            &screenshot,
            SHOT_PADDING.into(),
            SHOT_PADDING.into(),
        );
    }
    Ok(canvas)
}

fn screenshot_background_canvas(
    canvas_width: u32,
    canvas_height: u32,
    background: ScreenshotBackground,
) -> image::RgbaImage {
    let mut canvas = image::ImageBuffer::new(canvas_width, canvas_height);
    for y in 0..canvas_height {
        let y_ratio = if canvas_height > 1 {
            y as f32 / (canvas_height - 1) as f32
        } else {
            0.0
        };
        for x in 0..canvas_width {
            let x_ratio = if canvas_width > 1 {
                x as f32 / (canvas_width - 1) as f32
            } else {
                0.0
            };
            let pixel = match background {
                ScreenshotBackground::Aurora => {
                    blend_rgb([47, 16, 96], [207, 72, 226], (x_ratio + y_ratio) / 2.0)
                }
                ScreenshotBackground::Midnight => {
                    blend_rgb([15, 23, 42], [67, 56, 202], (x_ratio + y_ratio) / 2.0)
                }
                ScreenshotBackground::Light => {
                    blend_rgb([248, 250, 252], [221, 214, 254], (x_ratio + y_ratio) / 2.0)
                }
                ScreenshotBackground::Transparent => [0, 0, 0],
            };
            let alpha = if background == ScreenshotBackground::Transparent {
                0
            } else {
                255
            };
            canvas.put_pixel(x, y, image::Rgba([pixel[0], pixel[1], pixel[2], alpha]));
        }
    }
    canvas
}

struct ChromeColors {
    body: [u8; 4],
    header: [u8; 4],
    title: [u8; 4],
    divider: [u8; 4],
    control: [u8; 4],
}

fn chrome_colors(background: ScreenshotBackground) -> ChromeColors {
    if matches!(
        background,
        ScreenshotBackground::Aurora | ScreenshotBackground::Midnight
    ) {
        ChromeColors {
            body: [26, 28, 35, 255],
            header: [40, 43, 52, 255],
            title: [226, 229, 238, 255],
            divider: [255, 255, 255, 16],
            control: [222, 226, 235, 255],
        }
    } else {
        ChromeColors {
            body: [255, 255, 255, 255],
            header: [243, 244, 246, 255],
            title: [38, 41, 50, 255],
            divider: [0, 0, 0, 18],
            control: [72, 76, 86, 255],
        }
    }
}

fn draw_window_frame(
    canvas: &mut image::RgbaImage,
    screenshot: &image::RgbaImage,
    background: ScreenshotBackground,
    frame: ScreenshotFrame,
) {
    let colors = chrome_colors(background);
    let (width, height) = screenshot.dimensions();
    let x = FRAME_MARGIN;
    let y = FRAME_MARGIN;
    let window_width = width.max(1);
    let window_height = height.saturating_add(FRAME_HEADER);
    let radius = FRAME_RADIUS
        .min(window_width / 2)
        .min(window_height / 2)
        .max(1);

    // Soft drop shadow: a few translucent rounded layers under the window.
    for layer in 0..7u32 {
        let grow = layer;
        fill_round_rect(
            canvas,
            x.saturating_sub(grow),
            (y + 5).saturating_sub(grow / 2),
            window_width.saturating_add(grow * 2),
            window_height.saturating_add(grow * 2),
            [radius.saturating_add(grow / 2); 4],
            [0, 0, 0, 9],
        );
    }

    // Window body, header and hairline divider.
    fill_round_rect(
        canvas,
        x,
        y,
        window_width,
        window_height,
        [radius; 4],
        colors.body,
    );
    fill_round_rect(
        canvas,
        x,
        y,
        window_width,
        FRAME_HEADER,
        [radius, radius, 0, 0],
        colors.header,
    );
    fill_rect_alpha(
        canvas,
        i64::from(x),
        i64::from(y + FRAME_HEADER - 1),
        i64::from(window_width),
        1,
        colors.divider,
    );

    // The capture itself, with rounded bottom corners to match the window.
    overlay_screenshot(
        canvas,
        screenshot,
        x,
        y + FRAME_HEADER,
        [0, 0, radius, radius],
    );
    draw_window_controls(canvas, x, y, window_width, frame, &colors);
}

fn draw_window_controls(
    canvas: &mut image::RgbaImage,
    x: u32,
    y: u32,
    width: u32,
    frame: ScreenshotFrame,
    colors: &ChromeColors,
) {
    let center_y = y + FRAME_HEADER / 2;
    match frame {
        ScreenshotFrame::None => {}
        ScreenshotFrame::MacOs => {
            for (offset, color) in [
                (22, [255, 95, 87, 255]),
                (42, [254, 188, 46, 255]),
                (62, [40, 200, 64, 255]),
            ] {
                fill_circle(canvas, i64::from(x + offset), i64::from(center_y), 6, color);
            }
        }
        ScreenshotFrame::Windows => {
            let scale = 2;
            let title = "SCREENSHOT";
            if width > 260 {
                draw_text(
                    canvas,
                    x + 16,
                    center_y.saturating_sub(7 * scale / 2),
                    title,
                    scale,
                    colors.title,
                );
            }
            let strip = 138;
            let start = x + width.saturating_sub(strip);
            let cell = 46;
            let min_center = start + cell / 2;
            fill_rect_alpha(
                canvas,
                i64::from(min_center.saturating_sub(5)),
                i64::from(center_y),
                10,
                1,
                colors.control,
            );
            let max_center = start + cell + cell / 2;
            stroke_rect(
                canvas,
                i64::from(max_center.saturating_sub(4)),
                i64::from(center_y.saturating_sub(4)),
                9,
                9,
                colors.control,
            );
            let close_center = start + cell * 2 + cell / 2;
            draw_cross(canvas, close_center, center_y, 5, colors.control);
        }
        ScreenshotFrame::Linux => {
            let scale = 2;
            let title = "SCREENSHOT";
            let text_width = title.chars().count() as u32 * 6 * scale;
            draw_text(
                canvas,
                x + width.saturating_sub(text_width) / 2,
                center_y.saturating_sub(7 * scale / 2),
                title,
                scale,
                colors.title,
            );
            let close_center = x + width.saturating_sub(24);
            let dark = colors.body[0] < 128;
            fill_circle(
                canvas,
                i64::from(close_center),
                i64::from(center_y),
                12,
                if dark {
                    [255, 255, 255, 22]
                } else {
                    [0, 0, 0, 16]
                },
            );
            draw_cross(canvas, close_center, center_y, 4, colors.control);
        }
    }
}

fn blend_pixel(image: &mut image::RgbaImage, x: i64, y: i64, color: [u8; 4]) {
    if x < 0 || y < 0 {
        return;
    }
    let (width, height) = image.dimensions();
    if x as u32 >= width || y as u32 >= height {
        return;
    }
    let source_alpha = f32::from(color[3]) / 255.0;
    if source_alpha <= 0.0 {
        return;
    }
    let pixel = image.get_pixel_mut(x as u32, y as u32);
    let destination_alpha = f32::from(pixel[3]) / 255.0;
    let out_alpha = source_alpha + destination_alpha * (1.0 - source_alpha);
    for channel in 0..3 {
        let source = f32::from(color[channel]);
        let destination = f32::from(pixel[channel]);
        let blended = (source * source_alpha
            + destination * destination_alpha * (1.0 - source_alpha))
            / out_alpha.max(f32::EPSILON);
        pixel[channel] = blended.round().clamp(0.0, 255.0) as u8;
    }
    pixel[3] = (out_alpha * 255.0).round().clamp(0.0, 255.0) as u8;
}

fn fill_rect_alpha(
    image: &mut image::RgbaImage,
    x: i64,
    y: i64,
    width: i64,
    height: i64,
    color: [u8; 4],
) {
    for py in y..y.saturating_add(height) {
        for px in x..x.saturating_add(width) {
            blend_pixel(image, px, py, color);
        }
    }
}

fn stroke_rect(
    image: &mut image::RgbaImage,
    x: i64,
    y: i64,
    width: i64,
    height: i64,
    color: [u8; 4],
) {
    if width <= 0 || height <= 0 {
        return;
    }
    fill_rect_alpha(image, x, y, width, 1, color);
    fill_rect_alpha(image, x, y + height - 1, width, 1, color);
    fill_rect_alpha(image, x, y, 1, height, color);
    fill_rect_alpha(image, x + width - 1, y, 1, height, color);
}

fn fill_circle(
    image: &mut image::RgbaImage,
    center_x: i64,
    center_y: i64,
    radius: i64,
    color: [u8; 4],
) {
    for offset_y in -radius..=radius {
        for offset_x in -radius..=radius {
            if offset_x * offset_x + offset_y * offset_y <= radius * radius {
                blend_pixel(image, center_x + offset_x, center_y + offset_y, color);
            }
        }
    }
}

fn draw_cross(
    image: &mut image::RgbaImage,
    center_x: u32,
    center_y: u32,
    size: i64,
    color: [u8; 4],
) {
    for step in -size..=size {
        blend_pixel(
            image,
            i64::from(center_x) + step,
            i64::from(center_y) + step,
            color,
        );
        blend_pixel(
            image,
            i64::from(center_x) + step,
            i64::from(center_y) - step,
            color,
        );
    }
}

fn round_rect_mask(
    px: u32,
    py: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    radii: [u32; 4],
) -> bool {
    if px < x || py < y {
        return false;
    }
    let fx = (px - x) as f32 + 0.5;
    let fy = (py - y) as f32 + 0.5;
    let fw = f32::from(u16::try_from(width).unwrap_or(u16::MAX));
    let fh = f32::from(u16::try_from(height).unwrap_or(u16::MAX));
    if fx >= fw || fy >= fh {
        return false;
    }
    let (radius, center_x, center_y) = if fx < radii[0] as f32 && fy < radii[0] as f32 {
        (radii[0] as f32, radii[0] as f32, radii[0] as f32)
    } else if fx > fw - radii[1] as f32 && fy < radii[1] as f32 {
        (radii[1] as f32, fw - radii[1] as f32, radii[1] as f32)
    } else if fx > fw - radii[2] as f32 && fy > fh - radii[2] as f32 {
        (radii[2] as f32, fw - radii[2] as f32, fh - radii[2] as f32)
    } else if fx < radii[3] as f32 && fy > fh - radii[3] as f32 {
        (radii[3] as f32, radii[3] as f32, fh - radii[3] as f32)
    } else {
        return true;
    };
    if radius <= 0.0 {
        return true;
    }
    let dx = fx - center_x;
    let dy = fy - center_y;
    dx * dx + dy * dy <= radius * radius
}

fn fill_round_rect(
    image: &mut image::RgbaImage,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    radii: [u32; 4],
    color: [u8; 4],
) {
    for py in y..y.saturating_add(height) {
        for px in x..x.saturating_add(width) {
            if round_rect_mask(px, py, x, y, width, height, radii) {
                blend_pixel(image, i64::from(px), i64::from(py), color);
            }
        }
    }
}

fn overlay_screenshot(
    canvas: &mut image::RgbaImage,
    screenshot: &image::RgbaImage,
    x: u32,
    y: u32,
    radii: [u32; 4],
) {
    let (width, height) = screenshot.dimensions();
    for sy in 0..height {
        for sx in 0..width {
            if round_rect_mask(sx, sy, 0, 0, width, height, radii) {
                let pixel = screenshot.get_pixel(sx, sy).0;
                blend_pixel(
                    canvas,
                    i64::from(x) + i64::from(sx),
                    i64::from(y) + i64::from(sy),
                    pixel,
                );
            }
        }
    }
}

fn draw_text(image: &mut image::RgbaImage, x: u32, y: u32, text: &str, scale: u32, color: [u8; 4]) {
    let scale = scale.max(1);
    let mut cursor = x;
    for character in text.chars() {
        if let Some(columns) = glyph(character) {
            for (column, bits) in columns.iter().enumerate() {
                for row in 0..7u32 {
                    if bits & (1 << row) != 0 {
                        fill_rect_alpha(
                            image,
                            i64::from(cursor) + i64::from(column as u32 * scale),
                            i64::from(y) + i64::from(row * scale),
                            i64::from(scale),
                            i64::from(scale),
                            color,
                        );
                    }
                }
            }
        }
        cursor = cursor.saturating_add(6 * scale);
    }
}

/// Compact 5x7 uppercase font, one byte per column with the top row in bit 0.
fn glyph(character: char) -> Option<[u8; 5]> {
    Some(match character {
        'A' => [0x7E, 0x11, 0x11, 0x11, 0x7E],
        'B' => [0x7F, 0x49, 0x49, 0x49, 0x36],
        'C' => [0x3E, 0x41, 0x41, 0x41, 0x22],
        'D' => [0x7F, 0x41, 0x41, 0x22, 0x1C],
        'E' => [0x7F, 0x49, 0x49, 0x49, 0x41],
        'F' => [0x7F, 0x09, 0x09, 0x09, 0x01],
        'G' => [0x3E, 0x41, 0x49, 0x49, 0x7A],
        'H' => [0x7F, 0x08, 0x08, 0x08, 0x7F],
        'I' => [0x00, 0x41, 0x7F, 0x41, 0x00],
        'J' => [0x20, 0x40, 0x41, 0x3F, 0x01],
        'K' => [0x7F, 0x08, 0x14, 0x22, 0x41],
        'L' => [0x7F, 0x40, 0x40, 0x40, 0x40],
        'M' => [0x7F, 0x02, 0x0C, 0x02, 0x7F],
        'N' => [0x7F, 0x04, 0x08, 0x10, 0x7F],
        'O' => [0x3E, 0x41, 0x41, 0x41, 0x3E],
        'P' => [0x7F, 0x09, 0x09, 0x09, 0x06],
        'Q' => [0x3E, 0x41, 0x51, 0x21, 0x5E],
        'R' => [0x7F, 0x09, 0x19, 0x29, 0x46],
        'S' => [0x46, 0x49, 0x49, 0x49, 0x31],
        'T' => [0x01, 0x01, 0x7F, 0x01, 0x01],
        'U' => [0x3F, 0x40, 0x40, 0x40, 0x3F],
        'V' => [0x1F, 0x20, 0x40, 0x20, 0x1F],
        'W' => [0x7F, 0x20, 0x18, 0x20, 0x7F],
        'X' => [0x63, 0x14, 0x08, 0x14, 0x63],
        'Y' => [0x03, 0x04, 0x78, 0x04, 0x03],
        'Z' => [0x61, 0x51, 0x49, 0x45, 0x43],
        _ => return None,
    })
}

fn screenshot_preview_path() -> Result<PathBuf, String> {
    let output_dir = std::env::temp_dir().join("thandy");
    fs::create_dir_all(&output_dir)
        .map_err(|error| format!("could not create screenshot preview folder: {error}"))?;
    Ok(output_dir.join(format!("screenshot-preview-{}.png", Uuid::new_v4())))
}

fn blend_rgb(start: [u8; 3], end: [u8; 3], ratio: f32) -> [u8; 3] {
    let ratio = ratio.clamp(0.0, 1.0);
    std::array::from_fn(|index| {
        (f32::from(start[index]) + (f32::from(end[index]) - f32::from(start[index])) * ratio)
            .round() as u8
    })
}

fn attach_upload_files(prepared: &mut PreparedRequest, paths: &[PathBuf], text: Option<&str>) {
    let body = &mut prepared.action.execution.config["body"];
    let mut fields = if body.get("type").and_then(serde_json::Value::as_str) == Some("multipart") {
        body.get("fields")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    if let Some(text) = text {
        prepared.input = std::mem::take(&mut prepared.input).with_text(text.to_owned());
        fields.push(json!({
            "name": "text",
            "type": "text",
            "value": "{{input.text}}"
        }));
    }

    for (index, path) in paths.iter().enumerate() {
        let variable = if index == 0 {
            "input.file".to_owned()
        } else {
            format!("input.file_{}", index + 1)
        };
        let filename = path
            .file_name()
            .and_then(|filename| filename.to_str())
            .unwrap_or("upload.bin");
        let content_type = path
            .extension()
            .and_then(|extension| extension.to_str())
            .filter(|extension| extension.eq_ignore_ascii_case("wav"))
            .map(|_| "audio/wav");
        fields.push(json!({
            "name": "file",
            "type": "file",
            "value": format!("{{{{{variable}}}}}"),
            "filename": filename,
            "content_type": content_type
        }));
        prepared.input = std::mem::take(&mut prepared.input).with_file(variable, path.clone());
    }

    *body = json!({"type": "multipart", "fields": fields});
    if let Some(headers) = prepared
        .action
        .execution
        .config
        .get_mut("headers")
        .and_then(serde_json::Value::as_array_mut)
    {
        headers.retain(|header| {
            !header
                .get("name")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|name| name.eq_ignore_ascii_case("content-type"))
        });
    }
}

fn request_choices(workspace: &ApiWorkspace) -> Vec<(Uuid, String)> {
    let mut choices = Vec::new();
    for collection in &workspace.collections {
        collect_request_choices(&collection.entries, &collection.name, &mut choices);
    }
    choices
}

fn collect_request_choices(
    entries: &[CollectionEntry],
    parent_path: &str,
    choices: &mut Vec<(Uuid, String)>,
) {
    for entry in entries {
        match entry {
            CollectionEntry::Request(request) => choices.push((
                request.id,
                format!(
                    "{parent_path}  ·  {} {}  {}",
                    request.method, request.name, request.url
                ),
            )),
            CollectionEntry::Folder(folder) => collect_request_choices(
                &folder.entries,
                &format!("{parent_path} / {}", folder.name),
                choices,
            ),
        }
    }
}

fn find_folder_location(workspace: &ApiWorkspace, target: Uuid) -> Option<(Uuid, Option<Uuid>)> {
    workspace.collections.iter().find_map(|collection| {
        find_folder_location_in_entries(&collection.entries, collection.id, None, target)
    })
}

fn find_folder_location_in_entries(
    entries: &[CollectionEntry],
    collection_id: Uuid,
    parent_id: Option<Uuid>,
    target: Uuid,
) -> Option<(Uuid, Option<Uuid>)> {
    for entry in entries {
        if let CollectionEntry::Folder(folder) = entry {
            if folder.id == target {
                return Some((collection_id, parent_id));
            }
            if let Some(location) = find_folder_location_in_entries(
                &folder.entries,
                collection_id,
                Some(folder.id),
                target,
            ) {
                return Some(location);
            }
        }
    }
    None
}

fn sibling_names(
    workspace: &ApiWorkspace,
    collection_id: Uuid,
    parent_id: Option<Uuid>,
) -> Vec<String> {
    let Some(collection) = workspace.find_collection(collection_id) else {
        return Vec::new();
    };
    let entries = parent_id
        .and_then(|id| {
            collection
                .find_folder(id)
                .map(|folder| folder.entries.as_slice())
        })
        .unwrap_or(&collection.entries);
    entries
        .iter()
        .map(|entry| match entry {
            CollectionEntry::Folder(folder) => folder.name.clone(),
            CollectionEntry::Request(request) => request.name.clone(),
        })
        .collect()
}

fn folder_names_by_parent(
    workspace: &ApiWorkspace,
    collection_id: Uuid,
    parent_id: Option<Uuid>,
) -> Vec<String> {
    workspace
        .find_collection(collection_id)
        .map(|collection| folder_names(collection, parent_id))
        .unwrap_or_default()
}

fn append_entry(
    workspace: &mut ApiWorkspace,
    collection_id: Uuid,
    parent_id: Option<Uuid>,
    entry: CollectionEntry,
) -> bool {
    let Some(collection) = workspace.find_collection_mut(collection_id) else {
        return false;
    };
    let entries = match parent_id {
        Some(id) => match collection.find_folder_mut(id) {
            Some(folder) => &mut folder.entries,
            None => return false,
        },
        None => &mut collection.entries,
    };
    entries.push(entry);
    true
}

fn command_exists(command: &str) -> bool {
    platform::command_exists(command)
}

fn read_selected_file() -> Result<PathBuf, String> {
    if let Ok(mut clipboard) = arboard::Clipboard::new()
        && let Ok(paths) = clipboard.get().file_list()
        && let Some(path) = paths.into_iter().next()
    {
        return Ok(path);
    }
    let mime_commands: &[(&str, &[&str])] = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        &[("wl-paste", &["--type", "text/uri-list", "--no-newline"])]
    } else {
        &[(
            "xclip",
            &["-o", "-selection", "clipboard", "-t", "text/uri-list"],
        )]
    };
    for (command, args) in mime_commands {
        if !command_exists(command) {
            continue;
        }
        if let Ok(output) = std::process::Command::new(command).args(*args).output()
            && output.status.success()
        {
            let text = String::from_utf8_lossy(&output.stdout);
            for line in text.lines().filter(|line| line.starts_with("file://")) {
                if let Ok(url) = url::Url::parse(line.trim())
                    && let Ok(path) = url.to_file_path()
                {
                    return Ok(path);
                }
            }
        }
    }
    if let Ok(text) = read_system_clipboard() {
        for line in text.lines() {
            let candidate = PathBuf::from(line.trim());
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err("No selected file was found. Copy a file in your file manager first.".to_owned())
}

fn read_system_clipboard() -> Result<String, String> {
    arboard::Clipboard::new()
        .and_then(|mut clipboard| clipboard.get_text())
        .map_err(|error| error.to_string())
}

fn read_primary_selection() -> Result<String, String> {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let candidates = platform::primary_selection_commands(wayland);
    let mut last_error = "no primary-selection helper is installed".to_owned();
    for (command, args) in &candidates {
        if !platform::command_exists(command) {
            continue;
        }
        match std::process::Command::new(command).args(args).output() {
            Ok(output) if output.status.success() => {
                return String::from_utf8(output.stdout)
                    .map_err(|_| "the primary selection is not UTF-8 text".to_owned());
            }
            Ok(_) => last_error = format!("{command} could not read the primary selection"),
            Err(error) => last_error = format!("{command}: {error}"),
        }
    }
    Err(last_error)
}

fn current_epoch_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn format_relative_time(timestamp: i64) -> String {
    format_relative_time_at(timestamp, current_epoch_seconds() as i64)
}

fn format_relative_time_at(timestamp: i64, now: i64) -> String {
    let delta = (now - timestamp).max(0);
    if delta < 60 {
        "just now".to_owned()
    } else if delta < 3_600 {
        format!("{} min ago", delta / 60)
    } else if delta < 86_400 {
        format!("{} h ago", delta / 3_600)
    } else {
        format!("{} d ago", delta / 86_400)
    }
}

fn format_timestamp(timestamp: u64) -> String {
    let seconds = timestamp % 86_400;
    format!(
        "{:02}:{:02}:{:02} UTC",
        seconds / 3_600,
        (seconds % 3_600) / 60,
        seconds % 60,
    )
}

fn folder_names(collection: &ApiCollection, parent: Option<Uuid>) -> Vec<String> {
    let entries = parent
        .and_then(|id| {
            collection
                .find_folder(id)
                .map(|folder| folder.entries.as_slice())
        })
        .unwrap_or(&collection.entries);
    entries
        .iter()
        .filter_map(|entry| match entry {
            CollectionEntry::Folder(folder) => Some(folder.name.clone()),
            CollectionEntry::Request(_) => None,
        })
        .collect()
}

fn find_request_parent(workspace: &ApiWorkspace, request_id: Uuid) -> Option<(Uuid, Option<Uuid>)> {
    for collection in &workspace.collections {
        if let Some(parent) = find_request_parent_in_entries(&collection.entries, request_id, None)
        {
            return Some((collection.id, parent));
        }
    }
    None
}

fn find_request_parent_in_entries(
    entries: &[CollectionEntry],
    request_id: Uuid,
    parent: Option<Uuid>,
) -> Option<Option<Uuid>> {
    for entry in entries {
        match entry {
            CollectionEntry::Request(request) if request.id == request_id => return Some(parent),
            CollectionEntry::Folder(folder) => {
                if let Some(found) =
                    find_request_parent_in_entries(&folder.entries, request_id, Some(folder.id))
                {
                    return Some(found);
                }
            }
            _ => {}
        }
    }
    None
}

fn find_request_path(
    workspace: &ApiWorkspace,
    selection: Selection,
) -> Option<(Uuid, Vec<Uuid>, Uuid)> {
    let Selection::Request(request_id) = selection else {
        return None;
    };
    workspace.collections.iter().find_map(|collection| {
        find_request_path_entries(&collection.entries, collection.id, &[], request_id)
    })
}

fn find_request_path_entries(
    entries: &[CollectionEntry],
    collection_id: Uuid,
    parents: &[Uuid],
    target: Uuid,
) -> Option<(Uuid, Vec<Uuid>, Uuid)> {
    for entry in entries {
        match entry {
            CollectionEntry::Request(request) if request.id == target => {
                return Some((collection_id, parents.to_vec(), target));
            }
            CollectionEntry::Folder(folder) => {
                let mut path = parents.to_vec();
                path.push(folder.id);
                if let Some(found) =
                    find_request_path_entries(&folder.entries, collection_id, &path, target)
                {
                    return Some(found);
                }
            }
            _ => {}
        }
    }
    None
}

fn regenerate_workspace_ids(workspace: &mut ApiWorkspace) {
    workspace.id = Uuid::new_v4();
    for collection in &mut workspace.collections {
        regenerate_collection_ids(collection);
    }
    for variable in &mut workspace.variables {
        variable.id = Uuid::new_v4();
    }
}

fn regenerate_collection_ids(collection: &mut ApiCollection) {
    collection.id = Uuid::new_v4();
    for variable in &mut collection.variables {
        variable.id = Uuid::new_v4();
    }
    for entry in &mut collection.entries {
        regenerate_entry_ids(entry);
    }
}

fn regenerate_folder_ids(folder: &mut ApiFolder) {
    folder.id = Uuid::new_v4();
    for variable in &mut folder.variables {
        variable.id = Uuid::new_v4();
    }
    for entry in &mut folder.entries {
        regenerate_entry_ids(entry);
    }
}

fn regenerate_request_id(request: &mut ApiRequest) {
    request.id = Uuid::new_v4();
    for variable in &mut request.variables {
        variable.id = Uuid::new_v4();
    }
}

fn regenerate_entry_ids(entry: &mut CollectionEntry) {
    match entry {
        CollectionEntry::Folder(folder) => regenerate_folder_ids(folder),
        CollectionEntry::Request(request) => regenerate_request_id(request),
    }
}

impl Drop for App {
    fn drop(&mut self) {
        if let Some(cancellation) = &self.active_cancellation {
            cancellation.cancel();
        }
        self.stop_tunnel_process();
    }
}

#[derive(Debug, Clone)]
enum Message {
    BootFinished,
    Select(Selection),
    SectionChanged(AppSection),
    WindowResized(iced::window::Id, iced::Size),
    WindowEvent(iced::window::Id, iced::window::Event),
    CloseHistoryIfUnfocused(iced::window::Id),
    HistoryKeyPressed {
        window_id: iced::window::Id,
        key: iced::keyboard::Key,
        physical_key: iced::keyboard::key::Physical,
        text: Option<String>,
        modifiers: iced::keyboard::Modifiers,
        captured: bool,
    },
    ShortcutAltChanged {
        window_id: iced::window::Id,
        side: usize,
        pressed: bool,
    },
    FocusedWidgetForUndo {
        target: EditableTarget,
        focused: bool,
        redo: bool,
    },
    InputChanged(InputTarget, String),
    PasteRequestUrl(String),
    FormatRequestBody(bool),
    ValidateRequestBody,
    CopyRequestBody,
    OpenContextMenu(Selection),
    ContextAction(Selection, ContextAction),
    StartEntryDrag(Uuid),
    DragHoverOn(Selection, f32),
    DropEntryOn(Selection),
    CancelEntryDrag,
    CancelStaleDrag(u64),
    RenameInputChanged(String),
    CommitRename,
    CreateRequestShortcut,
    CreateRequestShortcutWithInput(ShortcutInputKind),
    ShortcutNameChanged(String),
    ShortcutInputKindChanged(ShortcutInputKind),
    ShortcutHoldToRecordToggled(bool),
    ShortcutJsonPointerChanged(String),
    HoldRecordingTick,
    HoldRecordingFinished(u64, Result<PathBuf, String>),
    ScreenshotCaptured(Uuid, Result<PathBuf, String>),
    ScreenshotBackgroundChanged(ScreenshotBackground),
    ScreenshotFrameChanged(ScreenshotFrame),
    ScreenshotToolChanged(ScreenshotTool),
    ScreenshotColorChanged([u8; 4]),
    ScreenshotThicknessChanged(u32),
    ScreenshotCanvasResized(iced::Size),
    ScreenshotPointerMoved(iced::Point),
    ScreenshotPointerPressed,
    ScreenshotPointerReleased,
    ScreenshotPointerExited,
    ScreenshotClear,
    PickShortcutFile,
    ShortcutFilePicked(Option<PathBuf>),
    ClearShortcutFile,
    ShortcutInputBodyAction(text_editor::Action),
    ShortcutInputPickFiles,
    ShortcutInputFilesPicked(iced::window::Id, Option<Vec<PathBuf>>),
    ShortcutInputFileRemoved(usize),
    ShortcutInputSubmit,
    ShortcutInputCancel,
    StartShortcutKeyCapture,
    ShortcutHotkeyChanged(String),
    ShortcutKeyCaptured(String),
    ShortcutKeyRejected(String),
    ToggleShortcutAdvanced,
    CancelShortcutKeyCapture,
    ClearShortcutKey,
    ShortcutRequestFilterChanged(String),
    ToggleShortcutRequestPicker,
    ShortcutRequestSelected(Uuid),
    SaveRequestShortcut,
    CancelShortcutEdit,
    RunRequestShortcut(Uuid),
    SelectWebhook(Uuid),
    WebhookNameChanged(String),
    WebhookDurationChanged(String),
    WebhookStatusChanged(String),
    WebhookContentTypeChanged(String),
    WebhookBodyAction(text_editor::Action),
    StartWebhook,
    StopWebhook,
    InstallTunnelTool,
    TunnelToolInstalled(Result<PathBuf, String>),
    WebhookTick,
    WebhookRetentionChanged(String),
    CopyWebhookUrl,
    SelectWebhookRequest(Uuid),
    WindowOpened(iced::window::Id),
    WindowClosed(iced::window::Id),
    WindowCloseRequested(iced::window::Id),
    CloseWindow(iced::window::Id),
    DragWindow(iced::window::Id),
    MinimizeWindow(iced::window::Id),
    ToggleMaximizeWindow(iced::window::Id),
    Hotkey(hotkeys::Event),
    LocalCommand(ipc::Invocation),
    TrayAction(tray::TrayAction),
    ClipboardEvent(clipboard_monitor::Event),
    StartupPermission(bool),
    StartupSettingChanged(bool),
    RefreshShortcuts,
    ClipboardSearchChanged(String),
    ClipboardItemSelected(usize),
    ClipboardFavoriteToggled(usize),
    ClipboardListResized(f32),
    ClipboardScrolled(f32),
    ClearClipboardHistory,
    OpenDialog(Dialog),
    CloseDialog,
    SubmitDialog,
    DialogNameChanged(String),
    TreeFilterChanged(String),
    SwitchWorkspace(Uuid),
    CloseContextMenu,
    ConfirmDelete(Selection),
    Tab(EditorTab),
    ResponseTab(ResponseTab),
    ToggleResponseHex,
    ThemeModeChanged(theme::ThemeMode),
    LocaleChanged(i18n::Locale),
    ToggleRequestOptions,
    WorkspaceNameChanged(String),
    SelectedNameChanged(String),
    RequestDescriptionChanged(String),
    MethodChanged(String),
    UrlChanged(String),
    BodyAction(text_editor::Action),
    RowNameChanged(EditableRows, usize, String),
    RowValueChanged(EditableRows, usize, String),
    RowEnabledChanged(EditableRows, usize, bool),
    VariableKindChanged(usize, VariableKind),
    VariableOptionChanged(usize, usize, String),
    VariableOptionAdded(usize),
    VariableOptionRemoved(usize, usize),
    AddRow(EditableRows),
    RemoveRow(EditableRows, usize),
    AuthFieldChanged(InputTarget, String),
    AuthKind(String),
    ToggleAuthSecretVisibility,
    BodyKind(String),
    AddMultipartField,
    MultipartNameChanged(usize, String),
    MultipartValueChanged(usize, String),
    MultipartEnabledChanged(usize, bool),
    RemoveMultipartField(usize),
    PickMultipartFiles(MultipartFileTarget),
    MultipartFilesPicked(MultipartFileTarget, Option<Vec<PathBuf>>),
    PickBinaryFile,
    BinaryFilePicked(Option<PathBuf>),
    BodyBinaryPathChanged(String),
    BinaryContentTypeChanged(String),
    BodyContentTypeChanged(String),
    ExportPasswordChanged(String),
    ImportPasswordChanged(String),
    Export,
    ExportAllShortcuts,
    ExportPathSelected(ExportPackage, Option<PathBuf>),
    ExportFinished(Result<(), String>),
    Import,
    ImportFileSelected(Result<Option<Vec<u8>>, String>),
    ImportFinished(Result<ExportPackage, String>),
    PostmanImport,
    PostmanImportFileSelected(Result<Option<Vec<u8>>, String>),
    PostmanImportFinished(Result<PostmanImport, String>),
    PostmanExport,
    PostmanExportEnvironment,
    PostmanExportPathSelected(serde_json::Value, Option<PathBuf>),
    PostmanExportFinished(Result<PathBuf, String>),
    ClearPostmanWarnings,
    RunRequest,
    CopyResponse,
    CancelRun,
    RequestFinished(Result<ExecutionResult, String>),
    RunChain(Uuid, String),
    ClearExecutionHistory,
    ClipboardPauseToggled(bool),
    ClipboardSkipSensitiveToggled(bool),
    ClipboardLimitChanged(String),
    ToggleClipboardPause,
    StartAudioRecording,
    StopAudioRecording,
    AudioRecordingFinished(iced::window::Id, Result<PathBuf, String>),
    AudioRecordingTick,
    ScreenshotUndo,
    ScreenshotRedo,
    ScreenshotBlur,
    ScreenshotBlurStrengthChanged(u32),
    ScreenshotCropSquare,
    ScreenshotCropWide,
    ScreenshotCropStandard,
    ScreenshotReset,
    ScreenshotSave,
    ScreenshotCopy,
    PaletteToggle,
    PaletteQueryChanged(String),
    PaletteUp,
    PaletteDown,
    PaletteAccept,
    PaletteClose,
    PaletteCommand(palette::PaletteAction),
    SecretNameChanged(String),
    SecretValueChanged(String),
    SaveSecret,
    DeleteSecret(String),
    ShortcutTrimToggled(bool),
    ShortcutUppercaseToggled(bool),
    ShortcutStripHtmlToggled(bool),
    ShortcutBase64Toggled(bool),
    ShortcutOutputSaveChanged(String),
    ShortcutOutputCopyToggled(bool),
    ShortcutOutputNotifyToggled(bool),
    TimeoutChanged(String),
    ResponseLimitChanged(String),
    JsonPointerChanged(String),
    ResponseKindChanged(String),
    FollowRedirectsToggled(bool),
    EnvironmentSelected(Option<Uuid>),
    ToggleEnvironmentScope,
    JsonPointerSelected(String),
    BackupDatabase,
    BackupFinished(Result<PathBuf, String>),
    McpRefresh,
    McpRevokeSession(String),
}

fn history_keyboard_event(
    event: iced::Event,
    status: iced::event::Status,
    window_id: iced::window::Id,
) -> Option<Message> {
    use iced::keyboard::{
        Event::{KeyPressed, KeyReleased},
        key::{Code, Physical},
    };
    let alt = match &event {
        iced::Event::Keyboard(KeyPressed { physical_key, .. }) => Some((*physical_key, true)),
        iced::Event::Keyboard(KeyReleased { physical_key, .. }) => Some((*physical_key, false)),
        _ => None,
    };
    if let Some((physical, pressed)) = alt
        && let Physical::Code(code @ (Code::AltLeft | Code::AltRight)) = physical
    {
        return Some(Message::ShortcutAltChanged {
            window_id,
            side: usize::from(code == Code::AltRight),
            pressed,
        });
    }
    let iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
        key,
        physical_key,
        modifiers,
        text,
        ..
    }) = event
    else {
        return None;
    };
    Some(Message::HistoryKeyPressed {
        window_id,
        key,
        physical_key,
        text: text.map(|text| text.to_string()),
        modifiers,
        captured: status == iced::event::Status::Captured,
    })
}

fn shortcut_key_label(
    key: &iced::keyboard::Key,
    physical_key: iced::keyboard::key::Physical,
) -> Option<String> {
    use iced::keyboard::key::{Code, Named, Physical};

    if physical_key == Physical::Code(Code::Space)
        || *key == iced::keyboard::Key::Named(Named::Space)
    {
        return Some("Space".to_owned());
    }
    if let Physical::Code(code) = physical_key {
        let letter = match code {
            Code::KeyA => Some('A'),
            Code::KeyB => Some('B'),
            Code::KeyC => Some('C'),
            Code::KeyD => Some('D'),
            Code::KeyE => Some('E'),
            Code::KeyF => Some('F'),
            Code::KeyG => Some('G'),
            Code::KeyH => Some('H'),
            Code::KeyI => Some('I'),
            Code::KeyJ => Some('J'),
            Code::KeyK => Some('K'),
            Code::KeyL => Some('L'),
            Code::KeyM => Some('M'),
            Code::KeyN => Some('N'),
            Code::KeyO => Some('O'),
            Code::KeyP => Some('P'),
            Code::KeyQ => Some('Q'),
            Code::KeyR => Some('R'),
            Code::KeyS => Some('S'),
            Code::KeyT => Some('T'),
            Code::KeyU => Some('U'),
            Code::KeyV => Some('V'),
            Code::KeyW => Some('W'),
            Code::KeyX => Some('X'),
            Code::KeyY => Some('Y'),
            Code::KeyZ => Some('Z'),
            Code::Digit0 => Some('0'),
            Code::Digit1 => Some('1'),
            Code::Digit2 => Some('2'),
            Code::Digit3 => Some('3'),
            Code::Digit4 => Some('4'),
            Code::Digit5 => Some('5'),
            Code::Digit6 => Some('6'),
            Code::Digit7 => Some('7'),
            Code::Digit8 => Some('8'),
            Code::Digit9 => Some('9'),
            _ => None,
        };
        if let Some(letter) = letter {
            return Some(letter.to_string());
        }
    }

    let function_key = match key {
        iced::keyboard::Key::Named(Named::F1) => Some(1),
        iced::keyboard::Key::Named(Named::F2) => Some(2),
        iced::keyboard::Key::Named(Named::F3) => Some(3),
        iced::keyboard::Key::Named(Named::F4) => Some(4),
        iced::keyboard::Key::Named(Named::F5) => Some(5),
        iced::keyboard::Key::Named(Named::F6) => Some(6),
        iced::keyboard::Key::Named(Named::F7) => Some(7),
        iced::keyboard::Key::Named(Named::F8) => Some(8),
        iced::keyboard::Key::Named(Named::F9) => Some(9),
        iced::keyboard::Key::Named(Named::F10) => Some(10),
        iced::keyboard::Key::Named(Named::F11) => Some(11),
        iced::keyboard::Key::Named(Named::F12) => Some(12),
        _ => None,
    };
    if let Some(number) = function_key {
        return Some(format!("F{number}"));
    }

    let character = key.to_latin(physical_key)?;
    character
        .is_ascii_alphanumeric()
        .then(|| character.to_ascii_uppercase().to_string())
}

fn screenshot_release_event(
    event: iced::Event,
    _status: iced::event::Status,
    _window_id: iced::window::Id,
) -> Option<Message> {
    match event {
        iced::Event::Mouse(iced::mouse::Event::ButtonReleased(iced::mouse::Button::Left)) => {
            Some(Message::ScreenshotPointerReleased)
        }
        _ => None,
    }
}

fn shortcut_capture_key(
    key: &iced::keyboard::Key,
    physical_key: iced::keyboard::key::Physical,
    modifiers: iced::keyboard::Modifiers,
) -> Option<Message> {
    if *key == iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape) {
        return Some(Message::CancelShortcutKeyCapture);
    }
    if matches!(
        key,
        iced::keyboard::Key::Named(
            iced::keyboard::key::Named::Control
                | iced::keyboard::key::Named::Alt
                | iced::keyboard::key::Named::AltGraph
                | iced::keyboard::key::Named::Shift
                | iced::keyboard::key::Named::Super
        )
    ) {
        return None;
    }
    let Some(key_label) = shortcut_key_label(key, physical_key) else {
        return Some(Message::ShortcutKeyRejected(
            "Unsupported key. Use a letter, number, Space, or F1–F12.".to_owned(),
        ));
    };
    if !modifiers.control() && !modifiers.alt() && !modifiers.shift() && !modifiers.logo() {
        return Some(Message::ShortcutKeyRejected(format!(
            "Hold at least one modifier (Ctrl, Alt, Shift or Super). For example: Ctrl+Alt+{key_label}."
        )));
    }
    let mut parts = Vec::with_capacity(5);
    if modifiers.control() {
        parts.push("Ctrl".to_owned());
    }
    if modifiers.alt() {
        parts.push("Alt".to_owned());
    }
    if modifiers.shift() {
        parts.push("Shift".to_owned());
    }
    if modifiers.logo() {
        parts.push("Super".to_owned());
    }
    parts.push(key_label);
    let display = parts.join("+");
    if RESERVED_SHORTCUTS
        .iter()
        .any(|reserved| reserved.eq_ignore_ascii_case(&display))
    {
        return Some(Message::ShortcutKeyRejected(
            "That combination is already used by Thandy: Ctrl+Alt+H opens the clipboard history, Ctrl+Alt+K shows the main window and Ctrl+Alt+F favorites the last item. Choose another one."
                .to_owned(),
        ));
    }
    if let Err(error) = hotkeys::gnome_binding(&display) {
        return Some(Message::ShortcutKeyRejected(format!(
            "Unsupported combination: {error}"
        )));
    }
    Some(Message::ShortcutKeyCaptured(display))
}

#[cfg(test)]
mod tests {
    use super::*;
    use thandy_api_workbench::import_postman_value;

    #[test]
    fn mcp_panel_lists_sessions_audit_and_revokes_in_one_click() {
        let mut app = test_app();
        let session = McpSessionRecord {
            id: "mcp-panel-session".to_owned(),
            label: "Agent".to_owned(),
            client_name: "desktop-test".to_owned(),
            transport: "stdio".to_owned(),
            scopes: vec!["read".to_owned(), "write".to_owned()],
            created_at: 1_700_000_000_000,
            last_call_at: Some(1_700_000_010_000),
            revoked_at: None,
        };
        app.storage
            .borrow_mut()
            .create_mcp_session(&session, "panel-token-hash")
            .unwrap();
        app.storage
            .borrow_mut()
            .record_mcp_audit(
                "mcp-panel-session",
                "workspace.create",
                "workspace:1",
                1_700_000_011_000,
            )
            .unwrap();

        let _ = app.update(Message::SectionChanged(AppSection::Mcp));
        assert_eq!(app.section, AppSection::Mcp);
        assert_eq!(app.mcp_sessions.len(), 1);
        assert_eq!(app.mcp_sessions[0].label, "Agent");
        assert_eq!(app.mcp_audit.len(), 1);
        assert_eq!(app.mcp_audit[0].tool, "workspace.create");

        let _ = app.update(Message::McpRevokeSession(session.id.clone()));
        assert!(app.mcp_sessions[0].revoked_at.is_some());
        assert!(app.mcp_feedback.contains("Revoked MCP session"));
        assert!(
            !app.storage
                .borrow()
                .list_mcp_sessions(false)
                .unwrap()
                .iter()
                .any(|item| item.id == session.id)
        );

        let _ = app.update(Message::McpRefresh);
        assert!(app.mcp_feedback.contains("refreshed"));
    }

    #[test]
    fn workspaces_are_persisted_and_switching_updates_active_id() {
        let storage = Rc::new(RefCell::new(
            Storage::in_memory().expect("open in-memory DB"),
        ));
        let mut first = ApiWorkspace::new("First");
        first.add_collection("One");
        let first_id = first.id;
        let mut second = ApiWorkspace::new("Second");
        second.add_collection("Two");
        let second_id = second.id;
        let mut app = App::new(
            Rc::clone(&storage),
            vec![first, second],
            first_id,
            Vec::new(),
            None,
            false,
            None,
        );

        assert_eq!(
            storage
                .borrow()
                .get_setting::<Vec<ApiWorkspace>>(WORKSPACES_SETTING)
                .unwrap()
                .unwrap()
                .len(),
            2
        );
        let _ = app.update(Message::SwitchWorkspace(second_id));

        assert_eq!(app.workspace.id, second_id);
        assert_eq!(
            storage
                .borrow()
                .get_setting::<Uuid>(ACTIVE_WORKSPACE_SETTING)
                .unwrap(),
            Some(second_id)
        );
    }

    #[test]
    fn importing_workspace_keeps_existing_globals_and_localizes_imported_globals() {
        let storage = Rc::new(RefCell::new(
            Storage::in_memory().expect("open in-memory DB"),
        ));
        let mut current = ApiWorkspace::new("Current");
        current
            .variables
            .push(Variable::new("host", "https://local.example"));
        current.add_collection("Local APIs");
        let current_id = current.id;
        let mut app = App::new(
            storage,
            vec![current],
            current_id,
            Vec::new(),
            None,
            false,
            None,
        );

        let mut imported = ApiWorkspace::new("Imported");
        imported
            .variables
            .push(Variable::new("host", "https://remote.example"));
        let collection_id = imported.add_collection("Remote APIs");
        let request_id = imported
            .find_collection_mut(collection_id)
            .expect("collection exists")
            .add_request(None, "List users")
            .expect("request created");
        imported
            .find_request_mut(request_id)
            .expect("request exists")
            .url = "{{host}}/users".to_owned();
        let old_collection_id = collection_id;
        let old_request_id = request_id;

        app.import_package(ExportContent::Workspace(imported))
            .expect("workspace import succeeds");

        assert_eq!(app.workspace.variables[0].value, "https://local.example");
        let imported_collection = app
            .workspace
            .collections
            .iter()
            .find(|item| item.name == "Remote APIs")
            .expect("imported collection exists");
        assert_ne!(imported_collection.id, old_collection_id);
        assert_eq!(
            imported_collection.variables[0].value,
            "https://remote.example"
        );
        let CollectionEntry::Request(imported_request) = &imported_collection.entries[0] else {
            panic!("imported request is present at collection root");
        };
        assert_ne!(imported_request.id, old_request_id);
        assert_eq!(imported_request.url, "{{host}}/users");
    }

    #[test]
    fn relative_times_are_human_readable_and_clamp_future_values() {
        let now = 1_700_000_000;
        assert_eq!(format_relative_time_at(now - 5, now), "just now");
        assert_eq!(format_relative_time_at(now - 120, now), "2 min ago");
        assert_eq!(format_relative_time_at(now - 7_200, now), "2 h ago");
        assert_eq!(format_relative_time_at(now - 172_800, now), "2 d ago");
        assert_eq!(format_relative_time_at(now + 500, now), "just now");
    }

    #[test]
    fn hold_recording_waits_for_the_gnome_repeat_stream_then_releases() {
        let repeat = hotkeys::KeyboardRepeat {
            enabled: true,
            delay: Duration::from_millis(500),
            interval: Duration::from_millis(30),
        };
        let start = Instant::now();
        // Before the first auto-repeat fires, wait long enough for the repeat
        // delay plus a few missed repeats before calling the key released.
        assert!(!hold_release_due(
            start,
            start + Duration::from_millis(700),
            false,
            repeat
        ));
        assert!(hold_release_due(
            start,
            start + Duration::from_millis(740),
            false,
            repeat
        ));
        // Once repeats have started, the key releases after a short quiet gap.
        assert!(!hold_release_due(
            start,
            start + Duration::from_millis(200),
            true,
            repeat
        ));
        assert!(hold_release_due(
            start,
            start + Duration::from_millis(240),
            true,
            repeat
        ));

        let disabled = hotkeys::KeyboardRepeat {
            enabled: false,
            ..repeat
        };
        let hold = HoldRecording {
            id: 1,
            action_id: Uuid::new_v4(),
            phase: HoldPhase::Recording,
            recorder: None,
            last_trigger: start,
            saw_repeat: false,
            repeat: disabled,
        };
        assert!(hold.toggle_mode());
        assert!(!hold.should_stop(start + Duration::from_secs(10)));
    }

    #[test]
    fn audio_shortcut_defaults_to_background_recording_and_copies_the_result() {
        let mut app = test_app();
        app.create_named_item(CreateKind::Request, "Transcribe");
        let Selection::Request(request_id) = app.selection else {
            panic!("request selected");
        };
        app.selected_request_mut().unwrap().json_pointer = Some("result.text".to_owned());
        app.begin_request_shortcut_with_input(ShortcutInputKind::AudioRecording);
        assert!(app.shortcut_hold_to_record);
        assert!(app.shortcut_output_copy);
        assert_eq!(app.shortcut_json_pointer, "result.text");

        let mut audio = ActionDefinition::new("Record audio");
        audio.trigger = ProviderConfig::new("global_shortcut");
        audio.input = ProviderConfig::new("audio_recording");
        audio
            .platform
            .insert("request_id".to_owned(), json!(request_id.to_string()));
        assert!(action_starts_hold_recording(&audio));
        audio.input.config = json!({"hold_to_record": false});
        assert!(!action_starts_hold_recording(&audio));
        audio.input.config = json!({"hold_to_record": true, "file_path": "/tmp/fixed.wav"});
        assert!(!action_starts_hold_recording(&audio));
    }

    #[test]
    fn loading_a_shortcut_restores_hold_copy_and_json_pointer_options() {
        let mut app = test_app();
        app.create_named_item(CreateKind::Request, "Transcribe");
        let Selection::Request(request_id) = app.selection else {
            panic!("request selected");
        };
        app.selected_request_mut().unwrap().json_pointer = Some("/result/text".to_owned());
        let mut action = ActionDefinition::new("Voice note");
        action.trigger = ProviderConfig {
            kind: "global_shortcut".to_owned(),
            config: json!({"hotkey": "Ctrl+Space"}),
        };
        action.input = ProviderConfig {
            kind: "audio_recording".to_owned(),
            config: json!({"hold_to_record": false}),
        };
        action.outputs = vec![ProviderConfig::new("copy_to_clipboard")];
        action
            .platform
            .insert("request_id".to_owned(), json!(request_id.to_string()));
        let action_id = action.id;
        app.actions.push(action);

        app.load_request_shortcut(action_id);
        assert!(!app.shortcut_hold_to_record);
        assert!(app.shortcut_output_copy);
        assert_eq!(app.shortcut_json_pointer, "/result/text");
    }

    #[test]
    fn selecting_a_json_field_filters_the_display_and_persists_to_the_request() {
        let mut app = test_app();
        app.create_named_item(CreateKind::Request, "Transcribe");
        let full = json!({
            "fileName": "call.wav",
            "id": 42,
            "result": {"score": 0.9, "text": "hello"}
        });
        let result = ExecutionResult {
            execution_id: Uuid::new_v4(),
            action_id: Uuid::new_v4(),
            status: 200,
            headers: std::collections::BTreeMap::new(),
            content_type: "application/json".to_owned(),
            body: thandy_action_engine::ResponseBody::Json(full.clone()),
            raw_body: None,
        };
        app.show_result(&result);
        assert!(app.response.contains("call.wav"));

        let _ = app.update(Message::JsonPointerSelected("/result/text".to_owned()));
        assert_eq!(app.response, "hello");
        assert_eq!(app.response_json, Some(json!("hello")));
        assert_eq!(
            app.selected_request().unwrap().json_pointer.as_deref(),
            Some("/result/text")
        );
        assert_eq!(app.json_pointer_input, "/result/text");

        let _ = app.update(Message::JsonPointerSelected(String::new()));
        assert!(app.response.contains("call.wav"));
        assert_eq!(app.selected_request().unwrap().json_pointer, None);
    }

    #[test]
    fn filtering_a_live_response_can_be_widened_back_to_the_full_json() {
        let mut app = test_app();
        app.create_named_item(CreateKind::Request, "Transcribe");
        let full = json!({
            "fileName": "call.wav",
            "result": {"score": 0.9, "text": "hello"}
        });
        let result = ExecutionResult {
            execution_id: Uuid::new_v4(),
            action_id: Uuid::new_v4(),
            status: 200,
            headers: std::collections::BTreeMap::new(),
            content_type: "application/json".to_owned(),
            body: thandy_action_engine::ResponseBody::Json(json!("hello")),
            raw_body: Some(thandy_action_engine::ResponseBody::Json(full.clone())),
        };
        app.show_result(&result);
        assert_eq!(app.response, "hello");
        assert_eq!(app.response_raw_json.as_ref(), Some(&full));

        let _ = app.update(Message::JsonPointerChanged("result.score".to_owned()));
        assert_eq!(app.response, "0.9");
        assert_eq!(app.json_pointer_input, "result.score");

        let _ = app.update(Message::JsonPointerChanged(String::new()));
        assert!(app.response.contains("call.wav"));
        assert_eq!(app.response_json.as_ref(), Some(&full));
        assert!(app.status.contains("whole JSON"));
    }

    #[test]
    fn postman_import_adds_collections_and_environments_with_round_trip_export() {
        let mut app = test_app();
        let collection_doc = json!({
            "info": {
                "name": "Postman API",
                "schema": "https://schema.getpostman.com/json/collection/v2.1.0/collection.json"
            },
            "variable": [{"key": "baseUrl", "value": "https://api.example.test"}],
            "item": [
                {
                    "name": "List items",
                    "request": {
                        "method": "GET",
                        "url": {
                            "raw": "{{baseUrl}}/items?limit=10",
                            "host": ["{{baseUrl}}"],
                            "path": ["items"],
                            "query": [{"key": "limit", "value": "10"}]
                        },
                        "header": [{"key": "Accept", "value": "application/json"}]
                    }
                },
                {
                    "name": "Admin",
                    "item": [
                        {
                            "name": "Create item",
                            "request": {
                                "method": "POST",
                                "url": "{{baseUrl}}/items",
                                "auth": {"type": "bearer", "bearer": [{"key": "token", "value": "abc"}]},
                                "body": {
                                    "mode": "raw",
                                    "raw": "{\"name\":\"Ada\"}",
                                    "options": {"raw": {"language": "json"}}
                                }
                            }
                        }
                    ]
                }
            ]
        });
        let imported = import_postman_value(&collection_doc).expect("collection import");
        app.apply_postman_import(imported);
        assert_eq!(app.workspace.collections.len(), 2);
        let imported_collection = app
            .workspace
            .collections
            .iter()
            .find(|collection| collection.name == "Postman API")
            .expect("imported collection");
        assert_eq!(imported_collection.variables[0].name, "baseUrl");
        let Selection::Collection(selected) = app.selection else {
            panic!("imported collection selected");
        };
        assert_eq!(selected, imported_collection.id);

        let exported = app
            .postman_export_document()
            .expect("selected collection exports");
        assert_eq!(
            exported.0["info"]["schema"],
            "https://schema.getpostman.com/json/collection/v2.1.0/collection.json"
        );
        assert_eq!(exported.0["item"].as_array().unwrap().len(), 2);
        assert_eq!(exported.1, "Postman-API.postman_collection.json");

        let environment_doc = json!({
            "name": "Staging",
            "values": [
                {"key": "baseUrl", "value": "https://staging.example.test", "enabled": true, "type": "default"},
                {"key": "token", "value": "hidden", "enabled": true, "type": "secret"}
            ],
            "_postman_variable_scope": "environment"
        });
        let imported = import_postman_value(&environment_doc).expect("environment import");
        app.apply_postman_import(imported);
        assert_eq!(app.workspace.environments.len(), 1);
        let environment = &app.workspace.environments[0];
        assert_eq!(environment.name, "Staging");
        assert!(environment.variables[1].secret);
        assert_eq!(app.workspace.active_environment, Some(environment.id));
        assert!(app.edit_environment_scope);
        assert!(app.status.contains("1 environment"));
    }

    #[test]
    fn background_hold_submission_cleans_up_without_opening_the_audio_window() {
        let mut app = test_app();
        app.create_named_item(CreateKind::Request, "Transcribe");
        let Selection::Request(request_id) = app.selection else {
            panic!("request selected");
        };
        app.selected_request_mut().unwrap().url = "http://127.0.0.1/transcribe".to_owned();
        let mut action = ActionDefinition::new("Voice note");
        action.trigger = ProviderConfig::new("global_shortcut");
        action.input = ProviderConfig::new("audio_recording");
        action
            .platform
            .insert("request_id".to_owned(), json!(request_id.to_string()));
        let action_id = action.id;
        app.actions.push(action);

        let path = std::env::temp_dir().join(format!("thandy-hold-{}.wav", Uuid::new_v4()));
        fs::write(&path, b"RIFF").expect("write temporary recording");
        app.hold_recording = Some(HoldRecording {
            id: 9,
            action_id,
            phase: HoldPhase::Finalizing,
            recorder: None,
            last_trigger: Instant::now(),
            saw_repeat: true,
            repeat: hotkeys::KeyboardRepeat::default(),
        });
        let _task = app.finish_hold_recording(9, Ok(path.clone()));
        assert_eq!(
            app.hold_recording.as_ref().unwrap().phase,
            HoldPhase::Sending
        );
        assert!(app.active_cancellation.is_some());
        assert!(app.temporary_upload_files.contains(&path));
        assert!(app.shortcut_input_window_id.is_none());
        assert!(matches!(app.audio_feedback, AudioFeedback::Idle));

        let result = ExecutionResult {
            execution_id: Uuid::new_v4(),
            action_id,
            status: 200,
            headers: std::collections::BTreeMap::new(),
            content_type: "application/json".to_owned(),
            body: thandy_action_engine::ResponseBody::Json(json!({"text": "done"})),
            raw_body: None,
        };
        let _ = app.update(Message::RequestFinished(Ok(result)));
        assert!(app.hold_recording.is_none());
        assert!(app.active_cancellation.is_none());
        assert!(!path.exists());
        assert!(app.shortcut_input_window_id.is_none());
    }

    #[test]
    fn shortcut_toggles_map_to_ordered_preprocessing_and_outputs() {
        assert_eq!(shortcut_input_config("", true)["hold_to_record"], true);
        assert_eq!(
            shortcut_input_config("/tmp/a.wav", false)["hold_to_record"],
            false
        );
        let mut audio = ActionDefinition::new("Record");
        audio.input = ProviderConfig {
            kind: "audio_recording".to_owned(),
            config: json!({}),
        };
        assert!(action_hold_to_record(&audio));
        audio.input.config = json!({"hold_to_record": false});
        assert!(!action_hold_to_record(&audio));
        audio.input.kind = "text_file".to_owned();
        audio.input.config = json!({"hold_to_record": true});
        assert!(!action_hold_to_record(&audio));
        let (preprocessing, outputs) = shortcut_pipeline(ShortcutPipelineOptions {
            trim: true,
            uppercase: true,
            strip_html: true,
            base64: true,
            copy: true,
            notify: true,
            save_path: "  results/{action}.json  ",
        });
        assert_eq!(
            preprocessing
                .iter()
                .map(|provider| provider.kind.as_str())
                .collect::<Vec<_>>(),
            vec!["trim", "uppercase", "strip_html", "base64_encode"]
        );
        assert_eq!(
            outputs
                .iter()
                .map(|provider| provider.kind.as_str())
                .collect::<Vec<_>>(),
            vec!["show_result", "copy_to_clipboard", "notify", "save_file"]
        );
        assert_eq!(outputs[3].config["path"], "results/{action}.json");

        let (preprocessing, outputs) = shortcut_pipeline(ShortcutPipelineOptions {
            trim: false,
            uppercase: false,
            strip_html: false,
            base64: false,
            copy: false,
            notify: false,
            save_path: "   ",
        });
        assert!(preprocessing.is_empty());
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].kind, "show_result");
    }

    #[test]
    fn runtime_input_values_include_clipboard_and_secrets_only_when_available() {
        let temp = std::env::temp_dir().join(format!(
            "thandy-runtime-{}-{}",
            std::process::id(),
            current_epoch_seconds()
        ));
        let storage = Rc::new(RefCell::new(
            Storage::in_memory().expect("open in-memory DB"),
        ));
        let mut workspace = ApiWorkspace::new("Runtime");
        workspace.add_collection("API");
        let workspace_id = workspace.id;
        let mut app = App::new(
            storage,
            vec![workspace],
            workspace_id,
            Vec::new(),
            None,
            false,
            None,
        );
        app.secret_vault = None;
        app.selected_clipboard_text = None;
        app.clipboard_items.clear();

        let mut empty = thandy_action_engine::ExecutionInput::default();
        app.inject_runtime_inputs(&mut empty);
        assert!(empty.values.is_empty());

        app.selected_clipboard_text = Some("copied value".to_owned());
        let mut vault = secret_vault::SecretVault::open(&temp).expect("open vault");
        vault.set("api_key", "secret value").expect("store secret");
        app.secret_vault = Some(vault);
        let mut input = thandy_action_engine::ExecutionInput::default().with_text("prompt");
        app.inject_runtime_inputs(&mut input);
        assert_eq!(input.values["input.clipboard"], "copied value");
        assert_eq!(input.values["input.text"], "prompt");
        assert_eq!(input.values["secret.api_key"], "secret value");
        assert!(!input.values.contains_key("input.selected_text"));
        let _ = std::fs::remove_dir_all(temp);
    }

    #[test]
    fn shortcut_key_labels_prefer_the_physical_key() {
        use iced::keyboard::key::{Code, Physical};

        // On layouts where Ctrl+Alt produces a typographic character (AltGr),
        // the physical key must still win so the captured chord stays usable.
        let key = iced::keyboard::Key::Character("®".into());
        assert_eq!(
            shortcut_key_label(&key, Physical::Code(Code::KeyR)).as_deref(),
            Some("R")
        );

        let key = iced::keyboard::Key::Character("7".into());
        assert_eq!(
            shortcut_key_label(&key, Physical::Code(Code::Digit7)).as_deref(),
            Some("7")
        );

        let key = iced::keyboard::Key::Named(iced::keyboard::key::Named::F5);
        assert_eq!(
            shortcut_key_label(&key, Physical::Code(Code::F5)).as_deref(),
            Some("F5")
        );

        let key = iced::keyboard::Key::Character(";".into());
        assert_eq!(
            shortcut_key_label(&key, Physical::Code(Code::Semicolon)),
            None
        );
    }

    #[test]
    fn screenshot_pointer_drag_adds_annotation_and_writes_the_upload_copy() {
        let mut app = test_app();
        let image = image::RgbaImage::from_pixel(200, 100, image::Rgba([30, 30, 30, 255]));
        let directory = std::env::temp_dir().join(format!("thandy-drag-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).expect("temp dir");
        let preview = directory.join("preview.png");

        app.screenshot_editor = Some(screenshot_editor::ScreenshotEditor::from_image(image));
        app.shortcut_screenshot_preview = Some(preview.clone());
        app.screenshot_canvas_size = iced::Size::new(400.0, 200.0);
        app.screenshot_pointer = Some(iced::Point::new(100.0, 100.0));

        let _ = app.update(Message::ScreenshotPointerPressed);
        let _ = app.update(Message::ScreenshotPointerMoved(iced::Point::new(
            300.0, 180.0,
        )));
        let _ = app.update(Message::ScreenshotPointerReleased);

        let editor = app.screenshot_editor.as_ref().expect("editor");
        assert_eq!(editor.shapes().len(), 1);
        assert!(preview.exists());

        let _ = app.update(Message::ScreenshotUndo);
        assert!(
            app.screenshot_editor
                .as_ref()
                .expect("editor")
                .shapes()
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(directory);
    }

    fn test_app() -> App {
        let storage = Rc::new(RefCell::new(
            Storage::in_memory().expect("open in-memory DB"),
        ));
        let mut workspace = ApiWorkspace::new("Test");
        workspace.add_collection("API");
        let workspace_id = workspace.id;
        let mut app = App::new(
            storage,
            vec![workspace],
            workspace_id,
            Vec::new(),
            None,
            false,
            None,
        );
        app.system_clipboard_enabled = false;
        app.theme_mode = theme::ThemeMode::Dark;
        theme::set_active(theme::ThemeMode::Dark);
        app.locale = i18n::Locale::En;
        app
    }

    #[test]
    fn theme_switching_updates_tokens_and_persists_the_choice() {
        let mut app = test_app();
        let dark_canvas = theme::canvas();
        let _ = app.update(Message::ThemeModeChanged(theme::ThemeMode::Light));
        assert_eq!(app.theme_mode, theme::ThemeMode::Light);
        assert_eq!(theme::active(), theme::ThemeMode::Light);
        assert_ne!(theme::canvas(), dark_canvas);
        assert_eq!(
            app.storage
                .borrow()
                .get_setting::<theme::ThemeMode>(THEME_SETTING)
                .expect("read theme setting"),
            Some(theme::ThemeMode::Light)
        );
        let _ = app.update(Message::ThemeModeChanged(theme::ThemeMode::Dark));
        assert_eq!(theme::active(), theme::ThemeMode::Dark);
        assert_eq!(theme::canvas(), dark_canvas);
        assert_eq!(
            app.storage
                .borrow()
                .get_setting::<theme::ThemeMode>(THEME_SETTING)
                .expect("read theme setting"),
            Some(theme::ThemeMode::Dark)
        );
    }

    #[test]
    fn locale_switching_translates_labels_and_persists_the_choice() {
        let mut app = test_app();
        assert_eq!(app.tr("Settings"), "Settings");
        let _ = app.update(Message::LocaleChanged(i18n::Locale::PtBr));
        assert_eq!(app.locale, i18n::Locale::PtBr);
        assert_eq!(app.tr("Settings"), "Configurações");
        assert_eq!(
            app.tr("Clipboard history"),
            "Histórico da área de transferência"
        );
        assert_eq!(
            app.storage
                .borrow()
                .get_setting::<i18n::Locale>(LOCALE_SETTING)
                .expect("read locale setting"),
            Some(i18n::Locale::PtBr)
        );
        let _ = app.update(Message::LocaleChanged(i18n::Locale::En));
        assert_eq!(app.tr("Settings"), "Settings");
    }

    #[test]
    fn response_hex_toggle_switches_binary_previews_and_resets_per_request() {
        let mut app = test_app();
        app.response = "{\"ok\":true}".to_owned();
        app.response_bytes = b"{\"ok\":true}".to_vec();
        app.response_content_type = "application/json".to_owned();
        assert!(!app.response_preview_is_hex());
        let _ = app.update(Message::ToggleResponseHex);
        assert!(app.response_hex_mode);
        assert!(app.response_preview_is_hex());
        let _ = app.update(Message::ToggleResponseHex);
        assert!(!app.response_hex_mode);

        // Binary bodies default to the hex dump and the toggle reveals raw text.
        app.response_content_type = "application/octet-stream".to_owned();
        app.response_bytes = vec![0, 1, 2, 0xff, 0x10];
        app.response_hex_mode = false;
        assert!(app.response_preview_is_hex());
        let _ = app.update(Message::ToggleResponseHex);
        assert!(!app.response_preview_is_hex());

        // Images start on the picture preview and open the hex viewer on demand.
        app.response_content_type = "image/png".to_owned();
        app.response_bytes = vec![0x89, b'P', b'N', b'G', 13, 10, 26, 10];
        app.response_hex_mode = false;
        assert!(!app.response_preview_is_hex());
        let _ = app.update(Message::ToggleResponseHex);
        assert!(app.response_preview_is_hex());
    }

    #[test]
    fn audio_upload_keeps_its_window_and_attachment_through_failure_and_retry() {
        let mut app = test_app();
        app.create_named_item(CreateKind::Request, "Transcription");
        let Selection::Request(request_id) = app.selection else {
            panic!("request was not selected");
        };
        app.selected_request_mut().unwrap().url = "http://127.0.0.1/transcribe".to_owned();
        let mut shortcut = ActionDefinition::new("Record audio");
        shortcut.trigger = ProviderConfig::new("global_shortcut");
        shortcut.input = ProviderConfig::new("audio_recording");
        shortcut
            .platform
            .insert("request_id".to_owned(), json!(request_id));
        app.shortcut_input_action_id = Some(shortcut.id);
        app.actions.push(shortcut);
        let window = iced::window::Id::unique();
        app.shortcut_input_window_id = Some(window);
        let file = PathBuf::from("recording.wav");
        app.shortcut_input_files.push(file.clone());

        let _ = app.submit_shortcut_input();
        assert!(matches!(app.audio_feedback, AudioFeedback::Sending));
        assert_eq!(app.shortcut_input_window_id, Some(window));
        let _ = app.update(Message::RequestFinished(Err(
            "Connection refused".to_owned()
        )));
        assert!(matches!(app.audio_feedback, AudioFeedback::Error(_)));
        assert_eq!(app.shortcut_input_files, vec![file]);
        assert_eq!(app.shortcut_input_window_id, Some(window));

        let _ = app.submit_shortcut_input();
        assert!(matches!(app.audio_feedback, AudioFeedback::Sending));
    }

    #[test]
    fn creation_requires_a_name_and_only_saves_on_confirmation() {
        let mut app = test_app();
        let collection_id = app.workspace.collections[0].id;
        let _ = app.update(Message::OpenDialog(Dialog::Create(CreateKind::Request)));
        let _ = app.update(Message::DialogNameChanged("  ".to_owned()));
        let _ = app.update(Message::SubmitDialog);
        assert!(app.dialog.is_some());
        assert!(app.workspace.collections[0].entries.is_empty());

        let _ = app.update(Message::DialogNameChanged("  Fetch profile  ".to_owned()));
        let _ = app.update(Message::SubmitDialog);
        let Selection::Request(id) = app.selection else {
            panic!("new request was not selected");
        };
        assert_eq!(app.folder_target(), (collection_id, None));
        assert_eq!(
            app.workspace.find_request(id).unwrap().name,
            "Fetch profile"
        );
        assert!(app.dialog.is_none());
    }

    #[test]
    fn auth_fields_preserve_values_when_switching_api_key_location() {
        let mut app = test_app();
        app.create_named_item(CreateKind::Request, "Fetch profile");
        let _ = app.update(Message::AuthKind("API key · header".to_owned()));
        let _ = app.update(Message::InputChanged(
            InputTarget::AuthName,
            "X-API-Key".to_owned(),
        ));
        let _ = app.update(Message::InputChanged(
            InputTarget::AuthValue,
            "{{secret.API_KEY}}=".to_owned(),
        ));
        let _ = app.update(Message::AuthKind("API key · query".to_owned()));

        assert_eq!(
            app.selected_request().unwrap().auth,
            AuthConfig::ApiKey {
                name: "X-API-Key".to_owned(),
                value: "{{secret.API_KEY}}=".to_owned(),
                location: ApiKeyLocation::Query,
            }
        );
    }

    #[test]
    fn clipboard_history_stores_searches_deduplicates_and_replaces_images() {
        let mut app = test_app();
        let first = image::RgbaImage::from_pixel(4, 3, image::Rgba([10, 20, 30, 255]));
        let first_png = clipboard_monitor::encode_png(&first).expect("png");
        let first_key = app
            .record_clipboard_image(first_png.clone(), 4, 3, None)
            .expect("record image");
        assert_eq!(app.clipboard_items.len(), 1);
        let item = &app.clipboard_items[0];
        assert!(item.is_image());
        assert_eq!(item.identity(), first_key);
        assert_eq!(item.image_width, Some(4));
        assert_eq!(item.image_height, Some(3));
        assert_eq!(item.image_bytes().as_deref(), Some(first_png.as_slice()));
        assert_eq!(
            app.last_used_clipboard_text.as_deref(),
            Some(first_key.as_str())
        );

        // The same image is deduplicated instead of filling the limit.
        let duplicate_key = app
            .record_clipboard_image(first_png.clone(), 4, 3, None)
            .expect("dedup image");
        assert_eq!(duplicate_key, first_key);
        assert_eq!(app.clipboard_items.len(), 1);

        app.toggle_clipboard_favorite(0);
        app.clipboard_search = "image".to_owned();
        assert_eq!(app.matching_clipboard_indices(), vec![0]);
        app.clipboard_search = "4×3".to_owned();
        assert_eq!(app.matching_clipboard_indices(), vec![0]);

        // Editing a screenshot replaces its tracked image item and keeps favorite.
        let second = image::RgbaImage::from_pixel(4, 3, image::Rgba([200, 20, 30, 255]));
        let second_png = clipboard_monitor::encode_png(&second).expect("png");
        let second_key = app
            .record_clipboard_image(second_png.clone(), 4, 3, Some(first_key.clone()))
            .expect("replace image");
        assert_ne!(second_key, first_key);
        assert_eq!(app.clipboard_items.len(), 1);
        assert!(app.clipboard_items[0].favorite);
        assert_eq!(
            app.clipboard_items[0].image_bytes().as_deref(),
            Some(second_png.as_slice())
        );

        // The persisted JSON includes the PNG payload and reloads identically.
        let stored = serde_json::to_string(&app.clipboard_items).expect("serialize");
        let reloaded: Vec<ClipboardItem> = serde_json::from_str(&stored).expect("deserialize");
        assert_eq!(reloaded[0].identity(), second_key);
        assert_eq!(
            reloaded[0].image_bytes().as_deref(),
            Some(second_png.as_slice())
        );

        // Legacy text-only rows still deserialize with default image fields.
        let legacy: ClipboardItem =
            serde_json::from_str(r#"{"text":"legacy","copied_at":1,"favorite":false}"#)
                .expect("legacy item");
        assert!(!legacy.is_image());
        assert!(legacy.files.is_empty());
        assert!(legacy.html.is_none());
        assert_eq!(legacy.identity(), "legacy");

        // Images never become the runtime input.clipboard text value.
        app.clipboard_search.clear();
        app.record_clipboard_text("plain text".to_owned());
        app.selected_clipboard_text = Some(second_key.clone());
        let mut input = thandy_action_engine::ExecutionInput::default();
        app.inject_runtime_inputs(&mut input);
        assert_eq!(input.values["input.clipboard"], "plain text");

        let _ = app.update(Message::ClipboardItemSelected(0));
        assert_eq!(app.status, "Image restored to clipboard.");
    }

    #[test]
    fn clipboard_history_stores_files_and_rich_html_with_dedupe_and_restore() {
        let mut app = test_app();
        let files = vec!["/tmp/report.pdf".to_owned(), "/tmp/diagram.png".to_owned()];
        app.record_clipboard_files(files.clone());
        assert_eq!(app.clipboard_items.len(), 1);
        let files_key = app.clipboard_items[0].identity();
        assert!(files_key.starts_with("files:"));
        assert!(app.clipboard_items[0].is_files());
        assert!(!app.clipboard_items[0].is_image());
        assert_eq!(app.clipboard_items[0].files, files);
        assert!(app.clipboard_items[0].display_name().contains("2 files"));
        assert!(app.clipboard_items[0].display_name().contains("report.pdf"));
        app.toggle_clipboard_favorite(0);
        app.clipboard_search = "diagram".to_owned();
        assert_eq!(app.matching_clipboard_indices(), vec![0]);

        // Same file list deduplicates and keeps the favourite flag.
        app.record_clipboard_files(files.clone());
        assert_eq!(app.clipboard_items.len(), 1);
        assert!(app.clipboard_items[0].favorite);

        // Rich text keeps its HTML and plain fallback in a separate entry.
        app.clipboard_search.clear();
        app.record_clipboard_rich(
            "<p>Hello <b>world</b></p>".to_owned(),
            "Hello world".to_owned(),
        );
        assert_eq!(app.clipboard_items.len(), 2);
        let rich = app
            .clipboard_items
            .iter()
            .find(|item| item.is_rich())
            .expect("rich item");
        assert_eq!(rich.html.as_deref(), Some("<p>Hello <b>world</b></p>"));
        assert_eq!(rich.text, "Hello world");
        assert!(rich.identity().starts_with("rich:"));
        let rich_key = rich.identity();
        app.clipboard_search = "world".to_owned();
        assert_eq!(
            app.matching_clipboard_indices()
                .into_iter()
                .map(|index| app.clipboard_items[index].identity())
                .collect::<Vec<_>>(),
            vec![rich_key.clone()]
        );

        // Plain text with identical prose does not collide with the rich entry.
        app.clipboard_search.clear();
        app.record_clipboard_text("Hello world".to_owned());
        assert_eq!(app.clipboard_items.len(), 3);
        let stored = serde_json::to_string(&app.clipboard_items).expect("serialize");
        let reloaded: Vec<ClipboardItem> = serde_json::from_str(&stored).expect("deserialize");
        assert!(reloaded.iter().any(|item| item.files == files));
        assert!(
            reloaded
                .iter()
                .any(|item| item.html.as_deref() == Some("<p>Hello <b>world</b></p>"))
        );

        // Restoring works through the disabled system clipboard in tests and
        // reports the content-specific status.
        let file_index = app
            .clipboard_items
            .iter()
            .position(|item| item.is_files())
            .expect("file item");
        let _ = app.update(Message::ClipboardItemSelected(file_index));
        assert_eq!(app.status, "Files restored to clipboard.");
        let rich_index = app
            .clipboard_items
            .iter()
            .position(|item| item.is_rich())
            .expect("rich item");
        let _ = app.update(Message::ClipboardItemSelected(rich_index));
        assert_eq!(app.status, "Rich text restored to clipboard.");
        let _ = app.update(Message::ClipboardItemSelected(
            app.clipboard_items
                .iter()
                .position(|item| item.text == "Hello world" && !item.is_rich())
                .expect("plain text item"),
        ));
        assert_eq!(app.status, "Clipboard item restored.");
    }

    #[test]
    fn screenshot_edits_mirror_one_image_to_clipboard_history() {
        let mut app = test_app();
        let image = image::RgbaImage::from_pixel(8, 6, image::Rgba([30, 40, 50, 255]));
        let directory = std::env::temp_dir().join(format!("thandy-shot-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).expect("temp dir");
        let preview = directory.join("preview.png");
        app.screenshot_editor = Some(screenshot_editor::ScreenshotEditor::from_image(image));
        app.shortcut_screenshot_preview = Some(preview.clone());
        app.sync_screenshot_preview().expect("sync preview");
        assert_eq!(app.clipboard_items.len(), 1);
        assert!(app.clipboard_items[0].is_image());
        assert!(app.screenshot_clipboard_key.is_some());
        assert!(
            app.screenshot_clipboard_status
                .contains("clipboard history")
        );
        let first_key = app.screenshot_clipboard_key.clone();

        app.screenshot_editor.as_mut().expect("editor").add_shape(
            screenshot_editor::Shape::Stroke {
                points: vec![(0.0, 0.0), (4.0, 3.0)],
                color: screenshot_editor::ANNOTATION_COLOR,
                width: 2,
            },
        );
        app.sync_screenshot_preview().expect("sync after edit");
        assert_eq!(
            app.clipboard_items.len(),
            1,
            "edits update one history item"
        );
        assert_ne!(app.screenshot_clipboard_key, first_key);
        assert!(preview.exists());

        let _ = app.update(Message::ScreenshotCopy);
        assert!(app.status.contains("clipboard history"));
        let _ = std::fs::remove_dir_all(directory);
    }

    fn clipboard_item(text: &str, copied_at: u64, favorite: bool) -> ClipboardItem {
        ClipboardItem::text_item(text.to_owned(), copied_at, favorite)
    }

    #[test]
    fn clipboard_window_starts_on_the_current_item_not_the_first_row() {
        let mut app = test_app();
        // Favorites are listed first, but the user just copied the newest item.
        app.clipboard_items = vec![
            clipboard_item("pinned favorite", 1, true),
            clipboard_item("older copy", 2, false),
            clipboard_item("just copied", 3, false),
        ];

        app.last_used_clipboard_text = Some("just copied".to_owned());
        assert_eq!(
            app.initial_clipboard_selection().as_deref(),
            Some("just copied")
        );

        // If the tracked copy vanished (e.g. history cleared), the newest wins.
        app.last_used_clipboard_text = Some("not stored anymore".to_owned());
        assert_eq!(
            app.initial_clipboard_selection().as_deref(),
            Some("just copied")
        );
    }

    #[test]
    fn select_variables_are_defined_inside_the_request() {
        let mut app = test_app();
        let collection_id = app.workspace.collections[0].id;
        let request_id = app
            .workspace
            .find_collection_mut(collection_id)
            .expect("collection")
            .add_request(None, "List")
            .expect("request");
        app.selection = Selection::Request(request_id);

        let _ = app.update(Message::AddRow(EditableRows::Variables));
        let _ = app.update(Message::RowNameChanged(
            EditableRows::Variables,
            0,
            "region".to_owned(),
        ));
        let _ = app.update(Message::RowValueChanged(
            EditableRows::Variables,
            0,
            "eu".to_owned(),
        ));
        let _ = app.update(Message::VariableKindChanged(0, VariableKind::Select));
        let _ = app.update(Message::VariableOptionAdded(0));
        let _ = app.update(Message::VariableOptionChanged(0, 1, "us".to_owned()));

        let variable = app
            .workspace
            .find_request(request_id)
            .and_then(|request| request.variables.first())
            .expect("request variable");
        assert_eq!(variable.kind, VariableKind::Select);
        assert_eq!(variable.options, vec!["eu".to_owned(), "us".to_owned()]);
        assert_eq!(variable.value, "eu");

        // Editing the selected option moves the value with it, and removing it
        // falls back to the next option instead of keeping a dangling value.
        let _ = app.update(Message::VariableOptionChanged(0, 0, "br".to_owned()));
        let _ = app.update(Message::VariableOptionRemoved(0, 0));
        let variable = app
            .workspace
            .find_request(request_id)
            .and_then(|request| request.variables.first())
            .expect("request variable");
        assert_eq!(variable.options, vec!["us".to_owned()]);
        assert_eq!(variable.value, "us");

        let resolved = effective_variables(&app.workspace, collection_id, &[], request_id)
            .expect("resolve request variable");
        assert_eq!(resolved["region"], "us");
    }

    #[test]
    fn select_variable_issues_are_explained_before_running() {
        let mut variable = Variable::select("region", "us", ["us", "eu"]);
        assert_eq!(variable_issue(&variable), None);

        variable.options.push(" us ".to_owned());
        assert!(
            variable_issue(&variable)
                .expect("duplicate option")
                .contains("repeated")
        );

        variable.options = vec![String::new()];
        assert!(
            variable_issue(&variable)
                .expect("empty option")
                .contains("empty")
        );

        variable.options.clear();
        assert!(
            variable_issue(&variable)
                .expect("missing options")
                .contains("at least one")
        );

        assert_eq!(variable_issue(&Variable::new("host", "")), None);
    }

    #[test]
    fn clipboard_navigation_scrolls_one_row_per_keypress() {
        let mut app = test_app();
        app.clipboard_items = (0..12)
            .map(|index| clipboard_item(&format!("item {index}"), 12 - index as u64, false))
            .collect();
        app.clipboard_search.clear();
        app.clipboard_visible_rows = 4;
        app.selected_clipboard_text = Some("item 4".to_owned());
        app.clipboard_scroll_start = 0;
        app.ensure_clipboard_selection_visible();
        assert_eq!(app.clipboard_scroll_start, 1);

        for expected in 2..=4 {
            app.move_clipboard_selection(1);
            assert_eq!(app.clipboard_scroll_start, expected);
        }
        assert_eq!(
            app.selected_clipboard_text.as_deref(),
            Some("item 7"),
            "each keypress must move exactly one item"
        );

        // Moving back up one row keeps the window still while the item is visible.
        app.move_clipboard_selection(-1);
        assert_eq!(app.clipboard_scroll_start, 4);
        assert_eq!(app.selected_clipboard_text.as_deref(), Some("item 6"));

        // Leaving the window from above scrolls exactly one row as well.
        app.clipboard_scroll_start = 5;
        app.selected_clipboard_text = Some("item 4".to_owned());
        app.move_clipboard_selection(-1);
        assert_eq!(app.clipboard_scroll_start, 3);
    }

    #[test]
    fn shortcut_hotkey_conflicts_are_detected_before_saving() {
        assert!(!shortcut_hotkey_conflict("Ctrl+Alt+R", None, &[]));
        assert!(shortcut_hotkey_conflict("Ctrl+Alt+H", None, &[]));
        assert!(shortcut_hotkey_conflict("ctrl+alt+k", None, &[]));
        assert!(shortcut_hotkey_conflict("alt + control + f", None, &[]));

        let mut action = ActionDefinition::new("Existing");
        action.trigger = ProviderConfig {
            kind: "global_shortcut".to_owned(),
            config: json!({"hotkey": "Ctrl+Alt+R"}),
        };
        let action_id = action.id;
        let actions = vec![action];
        assert!(shortcut_hotkey_conflict("Ctrl+Alt+R", None, &actions));
        assert!(!shortcut_hotkey_conflict(
            "Ctrl+Alt+R",
            Some(action_id),
            &actions
        ));
    }

    fn key_pressed(
        key: iced::keyboard::Key,
        physical_key: iced::keyboard::key::Physical,
        modifiers: iced::keyboard::Modifiers,
    ) -> iced::Event {
        iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key,
            location: iced::keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        })
    }

    fn capture(event: iced::Event) -> Option<Message> {
        let iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
            key,
            physical_key,
            modifiers,
            ..
        }) = event
        else {
            return None;
        };
        shortcut_capture_key(&key, physical_key, modifiers)
    }

    #[test]
    fn shortcut_recorder_accepts_ctrl_space_and_ctrl_alt_in_the_main_window() {
        use iced::keyboard::key::{Code, Named, Physical};
        use iced::keyboard::{Key, Modifiers};

        let mut app = test_app();
        let main_window = iced::window::Id::unique();
        app.main_window_id = Some(main_window);

        for (key, code, modifiers, expected) in [
            (
                Key::Named(Named::Space),
                Code::Space,
                Modifiers::CTRL,
                "Ctrl+Space",
            ),
            (
                Key::Character("®".into()),
                Code::KeyR,
                Modifiers::CTRL | Modifiers::ALT,
                "Ctrl+Alt+R",
            ),
        ] {
            let _ = app.update(Message::StartShortcutKeyCapture);
            let event = key_pressed(key, Physical::Code(code), modifiers);
            let status = iced::event::Status::Captured;
            let message =
                history_keyboard_event(event.clone(), status, iced::window::Id::unique()).unwrap();
            let _ = app.update(message);
            assert!(app.shortcut_capture_active);

            let message = history_keyboard_event(event, status, main_window).unwrap();
            let _ = app.update(message);
            assert_eq!(app.shortcut_hotkey, expected);
            assert!(!app.shortcut_capture_active);
        }

        assert_eq!(
            hotkeys::gnome_binding("control + space").unwrap(),
            "<Control>space"
        );
        assert_eq!(
            hotkeys::gnome_binding("Alt+Ctrl+R").unwrap(),
            "<Control><Alt>r"
        );
        assert_eq!(
            hotkeys::normalize_shortcut(" Alt + Control + r ").unwrap(),
            "Ctrl+Alt+R"
        );
        assert!(hotkeys::gnome_binding("Space").is_err());
    }

    #[test]
    fn shortcut_recorder_keeps_physical_left_alt_and_does_not_silently_drop_altgr() {
        use iced::keyboard::key::{Code, Named, Physical};
        use iced::keyboard::{Key, Modifiers};

        let mut app = test_app();
        let window = iced::window::Id::unique();
        app.main_window_id = Some(window);
        let send_key = |app: &mut App, key, code, modifiers| {
            let message = history_keyboard_event(
                key_pressed(key, Physical::Code(code), modifiers),
                iced::event::Status::Ignored,
                window,
            )
            .unwrap();
            let _ = app.update(message);
        };

        let _ = app.update(Message::StartShortcutKeyCapture);
        send_key(
            &mut app,
            Key::Named(Named::Alt),
            Code::AltLeft,
            Modifiers::CTRL,
        );
        send_key(
            &mut app,
            Key::Character("r".into()),
            Code::KeyR,
            Modifiers::CTRL,
        );
        assert_eq!(app.shortcut_hotkey, "Ctrl+Alt+R");
        assert!(!app.shortcut_capture_active);

        let _ = app.update(Message::StartShortcutKeyCapture);
        send_key(
            &mut app,
            Key::Named(Named::AltGraph),
            Code::AltRight,
            Modifiers::CTRL,
        );
        send_key(
            &mut app,
            Key::Character("p".into()),
            Code::KeyP,
            Modifiers::CTRL,
        );
        assert!(app.shortcut_capture_active);
        assert!(app.shortcut_hotkey_feedback.contains("AltGr"));
        assert_eq!(app.shortcut_hotkey, "Ctrl+Alt+R");
    }

    #[test]
    fn shortcut_capture_uses_physical_keys_and_function_keys() {
        use iced::keyboard::Modifiers;
        use iced::keyboard::key::{Code, Named, Physical};

        // Ctrl+Alt on ABNT2 can produce a typographic character; the physical
        // key must still produce the chord the user can actually register.
        let event = key_pressed(
            iced::keyboard::Key::Character("®".into()),
            Physical::Code(Code::KeyR),
            Modifiers::CTRL | Modifiers::ALT,
        );
        assert!(matches!(
            capture(event),
            Some(Message::ShortcutKeyCaptured(value)) if value == "Ctrl+Alt+R"
        ));

        let event = key_pressed(
            iced::keyboard::Key::Named(Named::F5),
            Physical::Code(Code::F5),
            Modifiers::SHIFT,
        );
        assert!(matches!(
            capture(event),
            Some(Message::ShortcutKeyCaptured(value)) if value == "Shift+F5"
        ));
    }

    #[test]
    fn shortcut_capture_explains_why_a_key_was_not_used() {
        use iced::keyboard::Modifiers;
        use iced::keyboard::key::{Code, Named, Physical};

        let event = key_pressed(
            iced::keyboard::Key::Character("r".into()),
            Physical::Code(Code::KeyR),
            Modifiers::NONE,
        );
        assert!(matches!(
            capture(event),
            Some(Message::ShortcutKeyRejected(reason)) if reason.contains("modifier")
        ));

        let event = key_pressed(
            iced::keyboard::Key::Character("h".into()),
            Physical::Code(Code::KeyH),
            Modifiers::CTRL | Modifiers::ALT,
        );
        assert!(matches!(
            capture(event),
            Some(Message::ShortcutKeyRejected(reason)) if reason.contains("already used")
        ));

        let event = key_pressed(
            iced::keyboard::Key::Named(Named::Enter),
            Physical::Code(Code::Enter),
            Modifiers::CTRL,
        );
        assert!(matches!(
            capture(event),
            Some(Message::ShortcutKeyRejected(reason)) if reason.contains("Unsupported key")
        ));

        let event = key_pressed(
            iced::keyboard::Key::Named(Named::Escape),
            Physical::Code(Code::Escape),
            Modifiers::NONE,
        );
        assert!(matches!(
            capture(event),
            Some(Message::CancelShortcutKeyCapture)
        ));
    }

    #[test]
    fn screenshot_canvas_maps_points_and_builds_dragged_shapes() {
        let canvas = iced::Size::new(400.0, 300.0);
        let rect = fit_image_rect(canvas, (800, 400));
        assert!((rect.x - 0.0).abs() < 0.01);
        assert!((rect.y - 50.0).abs() < 0.01);
        assert!((rect.width - 400.0).abs() < 0.01);
        assert!((rect.height - 200.0).abs() < 0.01);

        let drag = ScreenshotDrag {
            start: (10.0, 10.0),
            current: (110.0, 60.0),
            points: vec![(10.0, 10.0), (50.0, 40.0), (110.0, 60.0)],
        };
        assert!(matches!(
            screenshot_drag_shape(ScreenshotTool::Rectangle, [1, 2, 3, 255], 4, &drag),
            Some(screenshot_editor::Shape::Rectangle { start, end, width, .. })
                if start == (10.0, 10.0) && end == (110.0, 60.0) && width == 4
        ));
        assert!(matches!(
            screenshot_drag_shape(ScreenshotTool::Pen, [1, 2, 3, 255], 2, &drag),
            Some(screenshot_editor::Shape::Stroke { points, .. }) if points.len() == 3
        ));

        let still = ScreenshotDrag {
            start: (5.0, 5.0),
            current: (5.0, 5.0),
            points: vec![(5.0, 5.0)],
        };
        assert!(screenshot_drag_shape(ScreenshotTool::Line, [1, 2, 3, 255], 4, &still).is_none());
        assert!(screenshot_drag_shape(ScreenshotTool::Pen, [1, 2, 3, 255], 4, &still).is_none());
    }

    #[test]
    fn screenshot_content_origin_follows_the_frame_chrome() {
        assert_eq!(
            screenshot_content_origin(ScreenshotFrame::None),
            (SHOT_PADDING as f32, SHOT_PADDING as f32)
        );
        for frame in [
            ScreenshotFrame::MacOs,
            ScreenshotFrame::Windows,
            ScreenshotFrame::Linux,
        ] {
            assert_eq!(
                screenshot_content_origin(frame),
                (FRAME_MARGIN as f32, (FRAME_MARGIN + FRAME_HEADER) as f32)
            );
        }
    }

    #[test]
    fn screenshot_frames_wrap_the_capture_without_touching_its_pixels() {
        let dir = std::env::temp_dir().join(format!("thandy-frame-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("shot.png");
        let mut pixels = image::RgbaImage::new(20, 10);
        for pixel in pixels.pixels_mut() {
            *pixel = image::Rgba([10, 20, 30, 255]);
        }
        pixels.save(&path).expect("save test screenshot");

        let plain =
            render_screenshot_base(&path, ScreenshotBackground::Aurora, ScreenshotFrame::None)
                .expect("render plain");
        assert_eq!(
            plain.dimensions(),
            (20 + SHOT_PADDING * 2, 10 + SHOT_PADDING * 2)
        );
        assert_eq!(
            plain.get_pixel(SHOT_PADDING, SHOT_PADDING).0,
            [10, 20, 30, 255]
        );

        for frame in [
            ScreenshotFrame::MacOs,
            ScreenshotFrame::Windows,
            ScreenshotFrame::Linux,
        ] {
            let framed =
                render_screenshot_base(&path, ScreenshotBackground::Aurora, frame).expect("render");
            assert_eq!(
                framed.dimensions(),
                (20 + FRAME_MARGIN * 2, 10 + FRAME_HEADER + FRAME_MARGIN * 2)
            );
            assert_eq!(
                framed
                    .get_pixel(FRAME_MARGIN, FRAME_MARGIN + FRAME_HEADER)
                    .0,
                [10, 20, 30, 255]
            );
        }

        let _ = std::fs::remove_dir_all(dir);
    }

    fn send_key(
        app: &mut App,
        window: iced::window::Id,
        key: iced::keyboard::Key,
        code: iced::keyboard::key::Code,
        modifiers: iced::keyboard::Modifiers,
    ) {
        let event = key_pressed(key, iced::keyboard::key::Physical::Code(code), modifiers);
        let message = history_keyboard_event(event, iced::event::Status::Ignored, window)
            .expect("key event produces a message");
        let _ = app.update(message);
    }

    fn audio_shortcut_test_app(outputs: Vec<ProviderConfig>) -> (App, Uuid) {
        let mut app = test_app();
        app.create_named_item(CreateKind::Request, "Transcription");
        let Selection::Request(request_id) = app.selection else {
            panic!("request was not selected");
        };
        app.selected_request_mut().unwrap().url = "http://127.0.0.1/transcribe".to_owned();
        let mut shortcut = ActionDefinition::new("Record audio");
        shortcut.trigger = ProviderConfig::new("global_shortcut");
        shortcut.input = ProviderConfig::new("audio_recording");
        shortcut.outputs = outputs;
        shortcut
            .platform
            .insert("request_id".to_owned(), json!(request_id));
        let action_id = shortcut.id;
        app.actions.push(shortcut);
        app.shortcut_input_action_id = Some(action_id);
        let window = iced::window::Id::unique();
        app.shortcut_input_window_id = Some(window);
        app.windows.insert(window, WindowKind::ShortcutInput);
        app.shortcut_input_files
            .push(PathBuf::from("recording.wav"));
        (app, action_id)
    }

    fn finish_audio_upload(app: &mut App, action_id: Uuid, status: u16, body: serde_json::Value) {
        let _ = app.submit_shortcut_input();
        assert!(matches!(app.audio_feedback, AudioFeedback::Sending));
        assert!(app.active_execution.is_some());
        let result = ExecutionResult {
            execution_id: Uuid::new_v4(),
            action_id,
            status,
            headers: std::collections::BTreeMap::new(),
            content_type: "application/json".to_owned(),
            body: thandy_action_engine::ResponseBody::Json(body),
            raw_body: None,
        };
        let _ = app.update(Message::RequestFinished(Ok(result)));
    }

    fn screenshot_editor_test_app() -> (App, iced::window::Id, PathBuf) {
        let mut app = test_app();
        app.create_named_item(CreateKind::Request, "Upload shot");
        let Selection::Request(request_id) = app.selection else {
            panic!("request was not selected");
        };
        let mut action = ActionDefinition::new("Annotate screenshot");
        action.trigger = ProviderConfig::new("global_shortcut");
        action.input = ProviderConfig::new("screenshot");
        action
            .platform
            .insert("request_id".to_owned(), json!(request_id));
        let action_id = action.id;
        app.actions.push(action);
        app.shortcut_input_action_id = Some(action_id);
        let window = iced::window::Id::unique();
        app.shortcut_input_window_id = Some(window);
        app.windows.insert(window, WindowKind::ShortcutInput);
        let directory = std::env::temp_dir().join(format!("thandy-editor-keys-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).expect("create temp dir");
        let image = image::RgbaImage::from_pixel(200, 100, image::Rgba([30, 40, 50, 255]));
        app.screenshot_editor = Some(screenshot_editor::ScreenshotEditor::from_image(image));
        app.shortcut_screenshot_preview = Some(directory.join("preview.png"));
        app.sync_screenshot_preview().expect("sync preview");
        app.screenshot_canvas_size = iced::Size::new(400.0, 200.0);
        (app, window, directory)
    }

    #[test]
    fn audio_upload_copies_success_non_success_and_legacy_responses_once() {
        // Legacy actions saved without an explicit copy output still copy.
        let (mut app, action_id) = audio_shortcut_test_app(Vec::new());
        finish_audio_upload(&mut app, action_id, 200, json!({"text": "hello"}));
        assert_eq!(app.clipboard_test_writes.len(), 1);
        assert!(app.clipboard_test_writes[0].contains("\"hello\""));
        assert!(matches!(
            &app.audio_feedback,
            AudioFeedback::Response {
                status: 200,
                copied: true,
                ..
            }
        ));
        assert!(app.status.contains("copied to clipboard"));
        assert!(app.audio_feedback.sent());

        // Configured copy output is not duplicated by the audio safeguard.
        let (mut app, action_id) = audio_shortcut_test_app(vec![
            ProviderConfig::new("show_result"),
            ProviderConfig::new("copy_to_clipboard"),
        ]);
        finish_audio_upload(&mut app, action_id, 201, json!("created"));
        assert_eq!(app.clipboard_test_writes, vec!["created".to_owned()]);
        assert!(matches!(
            &app.audio_feedback,
            AudioFeedback::Response {
                status: 201,
                copied: true,
                ..
            }
        ));

        // Error statuses still copy the server response to the clipboard.
        let (mut app, action_id) = audio_shortcut_test_app(Vec::new());
        finish_audio_upload(&mut app, action_id, 422, json!({"error": "unclear audio"}));
        assert_eq!(app.clipboard_test_writes.len(), 1);
        assert!(app.clipboard_test_writes[0].contains("unclear audio"));
        assert!(matches!(
            &app.audio_feedback,
            AudioFeedback::Response {
                status: 422,
                copied: true,
                ..
            }
        ));
        assert!(!app.audio_feedback.sent());
        assert!(app.status.contains("copied to clipboard"));
        assert_eq!(app.execution_records[0].state, "FAILED");

        // Audio actions that use a fixed recording file also copy the response
        // even when the saved action has no explicit output list.
        let (mut app, action_id) = audio_shortcut_test_app(Vec::new());
        let fixed = std::env::temp_dir().join(format!("thandy-fixed-{}.wav", Uuid::new_v4()));
        fs::write(&fixed, b"RIFF").expect("write fixed recording");
        if let Some(action) = app.actions.iter_mut().find(|action| action.id == action_id) {
            action.input.config = json!({"file_path": fixed.to_string_lossy()});
        }
        let _task = app.run_request_shortcut(action_id);
        assert!(app.active_execution.is_some());
        let result = ExecutionResult {
            execution_id: Uuid::new_v4(),
            action_id,
            status: 200,
            headers: std::collections::BTreeMap::new(),
            content_type: "text/plain".to_owned(),
            body: thandy_action_engine::ResponseBody::Text("fixed audio reply".to_owned()),
            raw_body: None,
        };
        let _ = app.update(Message::RequestFinished(Ok(result)));
        assert_eq!(
            app.clipboard_test_writes,
            vec!["fixed audio reply".to_owned()]
        );
        let _ = fs::remove_file(fixed);
    }

    #[test]
    fn audio_shortcut_form_keeps_clipboard_copy_enabled() {
        let mut app = test_app();
        app.begin_request_shortcut_with_input(ShortcutInputKind::AudioRecording);
        assert!(app.shortcut_output_copy);
        let _ = app.update(Message::ShortcutOutputCopyToggled(false));
        assert!(
            app.shortcut_output_copy,
            "audio shortcuts must always copy the API response"
        );
        let _ = app.update(Message::ShortcutInputKindChanged(
            ShortcutInputKind::TextFile,
        ));
        let _ = app.update(Message::ShortcutOutputCopyToggled(false));
        assert!(!app.shortcut_output_copy);
        let _ = app.update(Message::ShortcutInputKindChanged(
            ShortcutInputKind::AudioRecording,
        ));
        assert!(app.shortcut_output_copy);
    }

    #[test]
    fn background_hold_audio_response_is_copied_to_clipboard() {
        // The existing hold-recording flow also copies through the test sink.
        let mut app = test_app();
        app.create_named_item(CreateKind::Request, "Transcribe");
        let Selection::Request(request_id) = app.selection else {
            panic!("request selected");
        };
        app.selected_request_mut().unwrap().url = "http://127.0.0.1/transcribe".to_owned();
        let mut action = ActionDefinition::new("Voice note");
        action.trigger = ProviderConfig::new("global_shortcut");
        action.input = ProviderConfig::new("audio_recording");
        action
            .platform
            .insert("request_id".to_owned(), json!(request_id.to_string()));
        let action_id = action.id;
        app.actions.push(action);
        let path = std::env::temp_dir().join(format!("thandy-hold-copy-{}.wav", Uuid::new_v4()));
        fs::write(&path, b"RIFF").expect("write temporary recording");
        app.hold_recording = Some(HoldRecording {
            id: 11,
            action_id,
            phase: HoldPhase::Finalizing,
            recorder: None,
            last_trigger: Instant::now(),
            saw_repeat: true,
            repeat: hotkeys::KeyboardRepeat::default(),
        });
        let _task = app.finish_hold_recording(11, Ok(path.clone()));
        let result = ExecutionResult {
            execution_id: Uuid::new_v4(),
            action_id,
            status: 200,
            headers: std::collections::BTreeMap::new(),
            content_type: "application/json".to_owned(),
            body: thandy_action_engine::ResponseBody::Json(json!({"text": "done"})),
            raw_body: None,
        };
        let _ = app.update(Message::RequestFinished(Ok(result)));
        assert_eq!(app.clipboard_test_writes.len(), 1);
        assert!(app.clipboard_test_writes[0].contains("done"));
    }

    #[test]
    fn screenshot_shortcut_does_not_open_the_main_window() {
        let mut app = test_app();
        app.create_named_item(CreateKind::Request, "Analyze screenshot");
        let Selection::Request(request_id) = app.selection else {
            panic!("request was not selected");
        };
        let mut action = ActionDefinition::new("Capture screenshot");
        action.trigger = ProviderConfig::new("global_shortcut");
        action.input = ProviderConfig::new("screenshot");
        action
            .platform
            .insert("request_id".to_owned(), json!(request_id));
        let action_id = action.id;
        app.actions.push(action);
        assert!(app.main_window_id.is_none());
        let _capture = app.handle_run_action(action_id);
        assert!(
            app.main_window_id.is_none(),
            "launching a screenshot shortcut must not raise the main window"
        );
    }

    #[test]
    fn screenshot_editor_shortcuts_undo_redo_tools_and_cancel_drawing() {
        use iced::keyboard::key::{Code, Named};
        use iced::keyboard::{Key, Modifiers};

        let (mut app, window, directory) = screenshot_editor_test_app();
        let shape = screenshot_editor::Shape::Stroke {
            points: vec![(10.0, 10.0), (40.0, 40.0)],
            color: [255, 0, 0, 255],
            width: 4,
        };
        app.screenshot_editor
            .as_mut()
            .expect("editor")
            .add_shape(shape);
        assert_eq!(app.screenshot_editor.as_ref().unwrap().shapes().len(), 1);

        send_key(
            &mut app,
            window,
            Key::Character("z".into()),
            Code::KeyZ,
            Modifiers::CTRL,
        );
        assert!(app.screenshot_editor.as_ref().unwrap().shapes().is_empty());
        assert_eq!(app.status, "Last action undone.");

        send_key(
            &mut app,
            window,
            Key::Character("z".into()),
            Code::KeyZ,
            Modifiers::CTRL | Modifiers::SHIFT,
        );
        assert_eq!(app.screenshot_editor.as_ref().unwrap().shapes().len(), 1);
        assert_eq!(app.status, "Action restored.");

        send_key(
            &mut app,
            window,
            Key::Character("z".into()),
            Code::KeyZ,
            Modifiers::CTRL,
        );
        send_key(
            &mut app,
            window,
            Key::Character("y".into()),
            Code::KeyY,
            Modifiers::CTRL,
        );
        assert_eq!(
            app.screenshot_editor.as_ref().unwrap().shapes().len(),
            1,
            "Ctrl+Y redoes after undo"
        );

        send_key(
            &mut app,
            window,
            Key::Character("2".into()),
            Code::Digit2,
            Modifiers::NONE,
        );
        assert_eq!(app.screenshot_tool, ScreenshotTool::Highlighter);
        send_key(
            &mut app,
            window,
            Key::Character("e".into()),
            Code::KeyE,
            Modifiers::NONE,
        );
        assert_eq!(app.screenshot_tool, ScreenshotTool::Ellipse);
        send_key(
            &mut app,
            window,
            Key::Character("p".into()),
            Code::KeyP,
            Modifiers::NONE,
        );
        assert_eq!(app.screenshot_tool, ScreenshotTool::Pen);

        send_key(
            &mut app,
            window,
            Key::Character("]".into()),
            Code::BracketRight,
            Modifiers::NONE,
        );
        assert_eq!(app.screenshot_thickness, 8);
        send_key(
            &mut app,
            window,
            Key::Character("]".into()),
            Code::BracketRight,
            Modifiers::NONE,
        );
        assert_eq!(app.screenshot_thickness, 14);
        send_key(
            &mut app,
            window,
            Key::Character("[".into()),
            Code::BracketLeft,
            Modifiers::NONE,
        );
        assert_eq!(app.screenshot_thickness, 8);

        send_key(
            &mut app,
            window,
            Key::Character("c".into()),
            Code::KeyC,
            Modifiers::CTRL,
        );
        assert!(app.status.contains("clipboard history"));

        app.screenshot_pointer = Some(iced::Point::new(100.0, 100.0));
        let _ = app.update(Message::ScreenshotPointerPressed);
        assert!(app.screenshot_drag.is_some());
        send_key(
            &mut app,
            window,
            Key::Named(Named::Escape),
            Code::Escape,
            Modifiers::NONE,
        );
        assert!(app.screenshot_drag.is_none());
        assert_eq!(app.status, "Drawing canceled.");

        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn main_window_shortcuts_navigate_sections_dialogs_and_palette() {
        use iced::keyboard::key::{Code, Named};
        use iced::keyboard::{Key, Modifiers};

        let mut app = test_app();
        let window = iced::window::Id::unique();
        app.main_window_id = Some(window);

        for (code, character, expected) in [
            (Code::Digit1, "1", AppSection::Api),
            (Code::Digit2, "2", AppSection::Shortcuts),
            (Code::Digit3, "3", AppSection::Webhooks),
            (Code::Digit4, "4", AppSection::History),
            (Code::Digit5, "5", AppSection::Mcp),
            (Code::Digit6, "6", AppSection::Settings),
        ] {
            send_key(
                &mut app,
                window,
                Key::Character(character.into()),
                code,
                Modifiers::CTRL,
            );
            assert_eq!(app.section, expected);
        }

        app.section = AppSection::Api;
        send_key(
            &mut app,
            window,
            Key::Character(",".into()),
            Code::Comma,
            Modifiers::CTRL,
        );
        assert_eq!(app.section, AppSection::Settings);

        send_key(
            &mut app,
            window,
            Key::Character("P".into()),
            Code::KeyP,
            Modifiers::CTRL | Modifiers::SHIFT,
        );
        assert!(app.palette_open);
        send_key(
            &mut app,
            window,
            Key::Named(Named::Escape),
            Code::Escape,
            Modifiers::NONE,
        );
        assert!(!app.palette_open);

        send_key(
            &mut app,
            window,
            Key::Character("n".into()),
            Code::KeyN,
            Modifiers::CTRL,
        );
        assert_eq!(app.section, AppSection::Api);
        assert!(matches!(
            app.dialog,
            Some(Dialog::Create(CreateKind::Request))
        ));
        app.dialog = None;

        send_key(
            &mut app,
            window,
            Key::Character("n".into()),
            Code::KeyN,
            Modifiers::CTRL | Modifiers::SHIFT,
        );
        assert_eq!(app.section, AppSection::Shortcuts);
        assert!(app.shortcut_form_open);

        app.section = AppSection::Settings;
        send_key(
            &mut app,
            window,
            Key::Character("f".into()),
            Code::KeyF,
            Modifiers::CTRL,
        );
        assert_eq!(app.section, AppSection::Api);

        app.response = "copied by shortcut".to_owned();
        app.response_status = "HTTP 200".to_owned();
        app.clipboard_test_writes.clear();
        send_key(
            &mut app,
            window,
            Key::Character("c".into()),
            Code::KeyC,
            Modifiers::CTRL | Modifiers::SHIFT,
        );
        assert_eq!(
            app.clipboard_test_writes,
            vec!["copied by shortcut".to_owned()]
        );
        assert_eq!(app.status, "Response copied to clipboard.");

        app.create_named_item(CreateKind::Request, "Run by shortcut");
        app.selected_request_mut().unwrap().url = "http://127.0.0.1/run".to_owned();
        send_key(
            &mut app,
            window,
            Key::Named(Named::Enter),
            Code::Enter,
            Modifiers::CTRL,
        );
        assert!(app.active_execution.is_some());
        assert_eq!(app.status, "Sending request…");
        let _ = app.update(Message::RequestFinished(Err("stopped in test".into())));
    }

    #[test]
    fn palette_commands_close_and_run_response_copy_and_new_items() {
        use palette::PaletteAction;

        let mut app = test_app();
        for (action, expected) in [
            (PaletteAction::OpenApi, AppSection::Api),
            (PaletteAction::OpenShortcuts, AppSection::Shortcuts),
            (PaletteAction::OpenWebhooks, AppSection::Webhooks),
            (PaletteAction::OpenHistory, AppSection::History),
            (PaletteAction::OpenMcp, AppSection::Mcp),
            (PaletteAction::OpenSettings, AppSection::Settings),
        ] {
            app.palette_open = true;
            let _ = app.update(Message::PaletteCommand(action));
            assert!(!app.palette_open);
            assert_eq!(app.section, expected);
        }

        app.section = AppSection::Settings;
        app.palette_open = true;
        let _ = app.update(Message::PaletteCommand(PaletteAction::FocusTreeFilter));
        assert!(!app.palette_open);
        assert_eq!(app.section, AppSection::Api);

        app.palette_open = true;
        let _ = app.update(Message::PaletteCommand(PaletteAction::NewRequest));
        assert!(!app.palette_open);
        assert!(matches!(
            app.dialog,
            Some(Dialog::Create(CreateKind::Request))
        ));
        app.dialog = None;

        app.palette_open = true;
        let _ = app.update(Message::PaletteCommand(PaletteAction::NewShortcut));
        assert!(!app.palette_open);
        assert!(app.shortcut_form_open);
        assert_eq!(app.section, AppSection::Shortcuts);

        app.response = "palette response".to_owned();
        app.response_status = "HTTP 200".to_owned();
        app.clipboard_test_writes.clear();
        app.palette_open = true;
        let _ = app.update(Message::PaletteCommand(PaletteAction::CopyResponse));
        assert!(!app.palette_open);
        assert_eq!(
            app.clipboard_test_writes,
            vec!["palette response".to_owned()]
        );

        app.create_named_item(CreateKind::Request, "Palette run");
        app.selected_request_mut().unwrap().url = "http://127.0.0.1/palette".to_owned();
        app.palette_open = true;
        let _ = app.update(Message::PaletteCommand(PaletteAction::RunRequest));
        assert!(!app.palette_open);
        assert!(app.active_execution.is_some());
        let _ = app.update(Message::RequestFinished(Err("stopped in test".into())));
    }

    #[test]
    fn copy_response_without_response_explains_why_nothing_was_copied() {
        let mut app = test_app();
        app.clipboard_test_writes.clear();
        let _ = app.update(Message::CopyResponse);
        assert!(app.clipboard_test_writes.is_empty());
        assert_eq!(app.status, "There is no response to copy yet.");
    }

    #[test]
    fn tree_drop_positions_follow_row_zones() {
        let collection = Selection::Collection(Uuid::new_v4());
        let folder = Selection::Folder(Uuid::new_v4());
        let request = Selection::Request(Uuid::new_v4());
        assert_eq!(drop_position_for(collection, 0.0), DropPosition::Inside);
        assert_eq!(drop_position_for(folder, 2.0), DropPosition::Before);
        assert_eq!(drop_position_for(folder, 15.0), DropPosition::Inside);
        assert_eq!(drop_position_for(folder, 28.0), DropPosition::After);
        assert_eq!(drop_position_for(request, 10.0), DropPosition::Before);
        assert_eq!(drop_position_for(request, 15.0), DropPosition::After);
    }

    #[test]
    fn tree_drag_and_drop_reorders_and_moves_requests_and_folders() {
        let mut app = test_app();
        let collection_id = app.workspace.collections[0].id;
        let (first, second, folder, nested, child_folder) = {
            let collection = app
                .workspace
                .find_collection_mut(collection_id)
                .expect("collection");
            let first = collection.add_request(None, "First").expect("first");
            let second = collection.add_request(None, "Second").expect("second");
            let folder = collection.add_folder(None, "Folder").expect("folder");
            let nested = collection
                .add_request(Some(folder), "Nested")
                .expect("nested");
            let child_folder = collection
                .add_folder(Some(folder), "Child")
                .expect("child folder");
            (first, second, folder, nested, child_folder)
        };
        let root_names = |app: &App| {
            app.workspace
                .find_collection(collection_id)
                .expect("collection")
                .entries
                .iter()
                .map(|entry| match entry {
                    CollectionEntry::Folder(folder) => format!("folder:{}", folder.name),
                    CollectionEntry::Request(request) => format!("request:{}", request.name),
                })
                .collect::<Vec<_>>()
        };

        // Reorder a request before its sibling.
        let _ = app.update(Message::StartEntryDrag(second));
        assert_eq!(app.dragging_entry, Some(second));
        let _ = app.update(Message::DragHoverOn(Selection::Request(first), 2.0));
        assert!(app.status.contains("before First"));
        let _ = app.update(Message::DropEntryOn(Selection::Request(first)));
        assert!(app.dragging_entry.is_none());
        assert_eq!(app.status, "Request reordered.");
        assert_eq!(
            root_names(&app),
            ["request:Second", "request:First", "folder:Folder"]
        );
        assert_eq!(app.selection, Selection::Request(second));
        assert_eq!(
            app.storage
                .borrow()
                .get_setting::<ApiWorkspace>(WORKSPACE_SETTING)
                .expect("read workspace"),
            Some(app.workspace.clone())
        );

        // Reorder a folder before a request.
        let _ = app.update(Message::StartEntryDrag(folder));
        let _ = app.update(Message::DragHoverOn(Selection::Request(second), 2.0));
        assert!(app.status.contains("before Second"));
        let _ = app.update(Message::DropEntryOn(Selection::Request(second)));
        assert_eq!(app.status, "Folder reordered.");
        assert_eq!(
            root_names(&app),
            ["folder:Folder", "request:Second", "request:First"]
        );

        // Dropping above a request moves a nested request to that level.
        let _ = app.update(Message::StartEntryDrag(nested));
        let _ = app.update(Message::DragHoverOn(Selection::Request(first), 2.0));
        let _ = app.update(Message::DropEntryOn(Selection::Request(first)));
        assert_eq!(app.status, "Request reordered.");
        assert_eq!(
            root_names(&app),
            [
                "folder:Folder",
                "request:Second",
                "request:Nested",
                "request:First"
            ]
        );

        // Dropping in the middle of a folder moves a request inside it.
        let _ = app.update(Message::StartEntryDrag(first));
        let _ = app.update(Message::DragHoverOn(Selection::Folder(folder), 15.0));
        assert!(app.status.contains("inside Folder"));
        let _ = app.update(Message::DropEntryOn(Selection::Folder(folder)));
        assert_eq!(app.status, "Request moved inside the folder.");
        assert_eq!(
            app.workspace.entry_parent(first),
            Some((collection_id, Some(folder)))
        );

        // A folder cannot be dropped inside its own descendant.
        let _ = app.update(Message::StartEntryDrag(folder));
        let _ = app.update(Message::DragHoverOn(Selection::Folder(child_folder), 15.0));
        let _ = app.update(Message::DropEntryOn(Selection::Folder(child_folder)));
        assert!(app.status.contains("cannot be placed inside itself"));
        assert_eq!(
            app.workspace.entry_parent(folder),
            Some((collection_id, None))
        );

        // Dropping onto a collection moves the entry back to its root.
        let _ = app.update(Message::StartEntryDrag(first));
        let _ = app.update(Message::DragHoverOn(
            Selection::Collection(collection_id),
            14.0,
        ));
        let _ = app.update(Message::DropEntryOn(Selection::Collection(collection_id)));
        assert_eq!(app.status, "Request moved to the collection.");
        assert_eq!(
            app.workspace.entry_parent(first),
            Some((collection_id, None))
        );
        assert_eq!(
            root_names(&app),
            [
                "folder:Folder",
                "request:Second",
                "request:Nested",
                "request:First"
            ]
        );

        let _ = app.update(Message::StartEntryDrag(child_folder));
        let _ = app.update(Message::DragHoverOn(
            Selection::Collection(collection_id),
            14.0,
        ));
        let _ = app.update(Message::DropEntryOn(Selection::Collection(collection_id)));
        assert_eq!(app.status, "Folder moved to the collection.");
        assert_eq!(
            app.workspace.entry_parent(child_folder),
            Some((collection_id, None))
        );
        assert_eq!(
            root_names(&app),
            [
                "folder:Folder",
                "request:Second",
                "request:Nested",
                "request:First",
                "folder:Child"
            ]
        );

        // Canceling and stale drag timers clear the drag state safely.
        let _ = app.update(Message::StartEntryDrag(first));
        let generation = app.drag_generation;
        let _ = app.update(Message::DragHoverOn(Selection::Request(second), 2.0));
        assert!(app.drag_hover_target.is_some());
        let _ = app.update(Message::CancelStaleDrag(generation.wrapping_sub(1)));
        assert_eq!(app.dragging_entry, Some(first));
        let _ = app.update(Message::CancelStaleDrag(generation));
        assert!(app.dragging_entry.is_none());
        assert!(app.drag_hover_target.is_none());

        let _ = app.update(Message::StartEntryDrag(first));
        let _ = app.update(Message::DragHoverOn(Selection::Folder(folder), 15.0));
        let _ = app.update(Message::CancelEntryDrag);
        assert!(app.dragging_entry.is_none());
        assert!(app.drag_hover_target.is_none());
        assert_eq!(app.status, "Drag canceled.");
    }
}
