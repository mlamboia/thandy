use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use zbus::{
    blocking::{Connection, connection::Builder},
    fdo,
    zvariant::{ObjectPath, OwnedValue, Structure, Value},
};

const ITEM_PATH: &str = "/StatusNotifierItem";
const MENU_PATH: &str = "/MenuBar";
const WATCHER_NAME: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const WATCHER_RETRY: Duration = Duration::from_secs(2);

const ROOT_ID: i32 = 0;
const SEPARATOR_ID: i32 = 4;
const MENU_IDS: [i32; 5] = [1, 2, 3, SEPARATOR_ID, 5];
const MENU_REVISION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ShowMain,
    ToggleMain,
    ToggleClipboard,
    FavoriteClipboard,
    Quit,
}

const MENU_ENTRIES: [(&str, TrayAction); 4] = [
    ("Show Thandy", TrayAction::ShowMain),
    ("Toggle clipboard history", TrayAction::ToggleClipboard),
    (
        "Favorite last clipboard item",
        TrayAction::FavoriteClipboard,
    ),
    ("Quit Thandy", TrayAction::Quit),
];

/// The tray's clickable menu entries in display order.
pub fn menu_entries() -> &'static [(&'static str, TrayAction)] {
    &MENU_ENTRIES
}

enum WorkerMessage {
    Action(TrayAction),
    Stop,
}

pub struct TrayHandle {
    messages: Sender<WorkerMessage>,
    worker: Option<JoinHandle<()>>,
    #[cfg_attr(not(test), allow(dead_code))]
    registered: Arc<AtomicBool>,
}

impl TrayHandle {
    pub fn close(self) {
        drop(self);
    }

    /// Whether a watcher has accepted the item registration.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_registered(&self) -> bool {
        self.registered.load(Ordering::Acquire)
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        let _ = self.messages.send(WorkerMessage::Stop);
        if let Some(worker) = self.worker.take()
            && worker.thread().id() != thread::current().id()
        {
            let _ = worker.join();
        }
    }
}

/// Starts serving the tray item on the session bus and delivers actions on its worker thread.
pub fn spawn(on_action: impl Fn(TrayAction) + Send + 'static) -> Result<TrayHandle, String> {
    let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").ok();
    spawn_at(validate_bus_address(address.as_deref())?, on_action)
}

fn validate_bus_address(address: Option<&str>) -> Result<&str, String> {
    address
        .filter(|address| !address.trim().is_empty())
        .ok_or_else(|| "DBUS_SESSION_BUS_ADDRESS is not set; system tray is unavailable".to_owned())
}

fn service_name() -> String {
    static NEXT_ITEM: AtomicUsize = AtomicUsize::new(1);
    let item = NEXT_ITEM.fetch_add(1, Ordering::Relaxed);
    format!("org.kde.StatusNotifierItem-{}-{item}", std::process::id())
}

fn spawn_at(
    address: &str,
    on_action: impl Fn(TrayAction) + Send + 'static,
) -> Result<TrayHandle, String> {
    let builder = Builder::address(address)
        .map_err(|error| format!("Invalid system tray session bus address: {error}"))?;
    let service = service_name();
    let (messages, inbox) = mpsc::channel();
    let (startup, ready) = mpsc::sync_channel(1);
    let registered = Arc::new(AtomicBool::new(false));
    let worker_registered = Arc::clone(&registered);
    let item = StatusNotifierItem {
        messages: messages.clone(),
        icon: icon_pixmap(),
    };
    let menu = MenuBar(messages.clone());

    let worker = thread::Builder::new()
        .name("thandy-tray".into())
        .spawn(move || {
            let connection = builder
                .method_timeout(WATCHER_RETRY)
                .serve_at(ITEM_PATH, item)
                .and_then(|builder| builder.serve_at(MENU_PATH, menu))
                .and_then(Builder::build)
                .and_then(|connection| {
                    connection.request_name_with_flags(
                        service.as_str(),
                        fdo::RequestNameFlags::DoNotQueue.into(),
                    )?;
                    Ok(connection)
                });
            let connection = match connection {
                Ok(connection) => connection,
                Err(error) => {
                    let _ = startup.send(Err(format!("Could not serve the system tray: {error}")));
                    return;
                }
            };

            register_with_watcher(&connection, &service, &worker_registered);
            if startup.send(Ok(())).is_ok() {
                run_worker(&connection, &service, &worker_registered, inbox, on_action);
            }
            let _ = connection.close();
        })
        .map_err(|error| format!("Could not start the system tray worker: {error}"))?;

    let handle = TrayHandle {
        messages,
        worker: Some(worker),
        registered,
    };
    ready
        .recv()
        .map_err(|_| "System tray worker exited during startup".to_owned())??;
    Ok(handle)
}

fn register_with_watcher(connection: &Connection, service: &str, registered: &AtomicBool) {
    if connection
        .call_method(
            Some(WATCHER_NAME),
            WATCHER_PATH,
            Some(WATCHER_NAME),
            "RegisterStatusNotifierItem",
            &(service,),
        )
        .is_ok()
    {
        registered.store(true, Ordering::Release);
    }
}

fn run_worker(
    connection: &Connection,
    service: &str,
    registered: &AtomicBool,
    inbox: Receiver<WorkerMessage>,
    on_action: impl Fn(TrayAction),
) {
    let mut next_retry = Instant::now() + WATCHER_RETRY;
    loop {
        let message = if registered.load(Ordering::Acquire) {
            inbox.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else {
            inbox.recv_timeout(next_retry.saturating_duration_since(Instant::now()))
        };
        match message {
            Ok(WorkerMessage::Action(action)) => on_action(action),
            Ok(WorkerMessage::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
        // A watcher may start after Thandy. Retry until it accepts the registration.
        if !registered.load(Ordering::Acquire) && Instant::now() >= next_retry {
            register_with_watcher(connection, service, registered);
            next_retry = Instant::now() + WATCHER_RETRY;
        }
    }
}

type Pixmap = (i32, i32, Vec<u8>);

fn icon_pixmap() -> Vec<Pixmap> {
    const SIZE: usize = 48;
    const RGBA: &[u8; SIZE * SIZE * 4] =
        include_bytes!("../../../assets/icons/thandy-icon-48.rgba");
    // StatusNotifierItem expects ARGB32 pixels in network byte order.
    let argb = RGBA
        .as_slice()
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|pixel| [pixel[3], pixel[0], pixel[1], pixel[2]])
        .collect();
    vec![(SIZE as i32, SIZE as i32, argb)]
}

struct StatusNotifierItem {
    messages: Sender<WorkerMessage>,
    icon: Vec<Pixmap>,
}

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl StatusNotifierItem {
    #[zbus(property)]
    fn category(&self) -> &str {
        "ApplicationStatus"
    }

    #[zbus(property)]
    fn id(&self) -> &str {
        "thandy"
    }

    #[zbus(property)]
    fn title(&self) -> &str {
        "Thandy"
    }

    #[zbus(property)]
    fn status(&self) -> &str {
        "Active"
    }

    #[zbus(property)]
    fn icon_name(&self) -> &str {
        "thandy"
    }

    #[zbus(property)]
    fn icon_pixmap(&self) -> Vec<Pixmap> {
        self.icon.clone()
    }

    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn menu(&self) -> fdo::Result<ObjectPath<'static>> {
        ObjectPath::try_from(MENU_PATH).map_err(|error| fdo::Error::Failed(error.to_string()))
    }

    fn activate(&self, x: i32, y: i32) {
        let _ = (x, y);
        let _ = self
            .messages
            .send(WorkerMessage::Action(TrayAction::ToggleMain));
    }

    fn secondary_activate(&self, x: i32, y: i32) {
        let _ = (x, y);
        let _ = self
            .messages
            .send(WorkerMessage::Action(TrayAction::ToggleClipboard));
    }

    fn context_menu(&self, x: i32, y: i32) {
        // The host renders the exported MenuBar.
        let _ = (x, y);
    }

    #[zbus(signal)]
    async fn new_icon(emitter: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_status(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        status: &str,
    ) -> zbus::Result<()>;
}

type Properties = HashMap<&'static str, Value<'static>>;
type Layout = (i32, Properties, Vec<Value<'static>>);
type MenuEvent = (i32, String, OwnedValue, u32);

fn menu_entry(id: i32) -> Option<(&'static str, TrayAction)> {
    let index = match id {
        1..=3 => (id - 1) as usize,
        5 => 3,
        _ => return None,
    };
    menu_entries().get(index).copied()
}

fn known_id(id: i32) -> bool {
    id == ROOT_ID || MENU_IDS.contains(&id)
}

fn invalid_id(id: i32) -> fdo::Error {
    fdo::Error::InvalidArgs(format!("Unknown tray menu item {id}"))
}

fn item_properties(id: i32, names: &[String]) -> Properties {
    let mut properties = Properties::new();
    if id == ROOT_ID {
        properties.insert("children-display", Value::from("submenu"));
    } else if id == SEPARATOR_ID {
        properties.insert("type", Value::from("separator"));
    } else if let Some((label, _)) = menu_entry(id) {
        properties.insert("label", Value::from(label));
    }
    if !names.is_empty() {
        properties.retain(|name, _| names.iter().any(|requested| requested == name));
    }
    properties
}

fn item_layout(id: i32, depth: i32, property_names: &[String]) -> Layout {
    let children = if id == ROOT_ID && depth != 0 {
        MENU_IDS
            .iter()
            .map(|&child| Value::from(Structure::from(item_layout(child, 0, property_names))))
            .collect()
    } else {
        Vec::new()
    };
    (id, item_properties(id, property_names), children)
}

fn event_action(id: i32, event_id: &str) -> Option<TrayAction> {
    if event_id == "clicked" {
        menu_entry(id).map(|(_, action)| action)
    } else {
        None
    }
}

struct MenuBar(Sender<WorkerMessage>);

#[zbus::interface(name = "com.canonical.dbusmenu")]
impl MenuBar {
    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }

    #[zbus(property)]
    fn status(&self) -> &str {
        "normal"
    }

    #[zbus(property)]
    fn text_direction(&self) -> &str {
        "ltr"
    }

    #[zbus(out_args("revision", "layout"))]
    fn get_layout(
        &self,
        parent_id: i32,
        recursion_depth: i32,
        property_names: Vec<String>,
    ) -> fdo::Result<(u32, Layout)> {
        if !known_id(parent_id) {
            return Err(invalid_id(parent_id));
        }
        Ok((
            MENU_REVISION,
            item_layout(parent_id, recursion_depth, &property_names),
        ))
    }

    fn get_group_properties(
        &self,
        mut ids: Vec<i32>,
        property_names: Vec<String>,
    ) -> Vec<(i32, Properties)> {
        if ids.is_empty() {
            ids.push(ROOT_ID);
            ids.extend(MENU_IDS);
        }
        ids.into_iter()
            .filter(|&id| known_id(id))
            .map(|id| (id, item_properties(id, &property_names)))
            .collect()
    }

    fn get_property(&self, id: i32, name: &str) -> fdo::Result<Value<'static>> {
        if !known_id(id) {
            return Err(invalid_id(id));
        }
        if let Some(value) = item_properties(id, &[]).remove(name) {
            return Ok(value);
        }
        match name {
            "type" => Ok(Value::from("standard")),
            "enabled" | "visible" => Ok(Value::from(true)),
            "label" | "icon-name" | "toggle-type" | "children-display" => Ok(Value::from("")),
            "icon-data" => Ok(Value::from(Vec::<u8>::new())),
            "shortcut" => Ok(Value::from(Vec::<Vec<&str>>::new())),
            "toggle-state" => Ok(Value::from(-1_i32)),
            "disposition" => Ok(Value::from("normal")),
            _ => Err(fdo::Error::UnknownProperty(name.to_owned())),
        }
    }

    fn event(&self, id: i32, event_id: &str, data: OwnedValue, timestamp: u32) -> fdo::Result<()> {
        let _ = (data, timestamp);
        self.dispatch_event(id, event_id)
    }

    fn event_group(&self, events: Vec<MenuEvent>) -> Vec<i32> {
        events
            .into_iter()
            .filter_map(|(id, event_id, _, _)| self.dispatch_event(id, &event_id).err().map(|_| id))
            .collect()
    }

    fn about_to_show(&self, id: i32) -> fdo::Result<bool> {
        if !known_id(id) {
            return Err(invalid_id(id));
        }
        Ok(false)
    }

    #[zbus(out_args("updates_needed", "id_errors"))]
    fn about_to_show_group(&self, ids: Vec<i32>) -> (Vec<i32>, Vec<i32>) {
        (
            Vec::new(),
            ids.into_iter().filter(|&id| !known_id(id)).collect(),
        )
    }
}

impl MenuBar {
    fn dispatch_event(&self, id: i32, event_id: &str) -> fdo::Result<()> {
        if !known_id(id) {
            return Err(invalid_id(id));
        }
        if let Some(action) = event_action(id, event_id) {
            let _ = self.0.send(WorkerMessage::Action(action));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_labels_and_clicked_actions_match_the_layout_ids() {
        let ids = [1, 2, 3, 5];
        let expected = [
            ("Show Thandy", TrayAction::ShowMain),
            ("Toggle clipboard history", TrayAction::ToggleClipboard),
            (
                "Favorite last clipboard item",
                TrayAction::FavoriteClipboard,
            ),
            ("Quit Thandy", TrayAction::Quit),
        ];
        assert_eq!(menu_entries(), expected);
        for (id, (label, action)) in ids.into_iter().zip(expected) {
            assert_eq!(item_properties(id, &[])["label"], Value::from(label));
            assert_eq!(event_action(id, "clicked"), Some(action));
            assert_eq!(event_action(id, "hovered"), None);
        }
        for id in [ROOT_ID, SEPARATOR_ID, -1, 6] {
            assert_eq!(event_action(id, "clicked"), None);
        }
    }

    #[test]
    fn layout_preserves_order_and_filters_properties_and_depth() {
        let (_, root, children) = item_layout(ROOT_ID, -1, &[]);
        assert_eq!(root["children-display"], Value::from("submenu"));
        let ids = children
            .into_iter()
            .map(|child| {
                let child = Structure::try_from(child).unwrap();
                i32::try_from(&child.fields()[0]).unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(ids, MENU_IDS);
        assert_eq!(
            item_properties(SEPARATOR_ID, &[])["type"],
            Value::from("separator")
        );
        let (_, root, children) = item_layout(ROOT_ID, 0, &["label".into()]);
        assert!(root.is_empty());
        assert!(children.is_empty());
    }

    #[test]
    fn service_names_are_unique_and_paths_are_valid() {
        let first = service_name();
        let second = service_name();
        assert!(first.starts_with(&format!(
            "org.kde.StatusNotifierItem-{}-",
            std::process::id()
        )));
        assert_ne!(first, second);
        assert!(zbus::names::WellKnownName::try_from(first.as_str()).is_ok());
        for path in [ITEM_PATH, MENU_PATH, WATCHER_PATH] {
            assert!(ObjectPath::try_from(path).is_ok());
        }
    }

    #[test]
    fn missing_bus_address_returns_an_error() {
        assert!(validate_bus_address(None).is_err());
        assert!(validate_bus_address(Some("")).is_err());
        assert!(validate_bus_address(Some(" ")).is_err());
        let address = "unix:path=/some/session-bus";
        assert_eq!(validate_bus_address(Some(address)).unwrap(), address);
    }

    #[cfg(unix)]
    #[test]
    fn serves_the_item_and_menu_when_a_watcher_starts_later() {
        use std::{
            io::{BufRead, BufReader},
            process::{Child, Command, Stdio},
        };
        use zbus::blocking::Proxy;

        struct Bus(Child);

        impl Drop for Bus {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        struct Watcher(Sender<String>);

        #[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
        impl Watcher {
            fn register_status_notifier_item(&self, service: String) {
                self.0.send(service).unwrap();
            }
        }

        let mut bus = match Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .spawn()
        {
            Ok(child) => Bus(child),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => panic!("Could not start private session bus: {error}"),
        };
        let mut address = String::new();
        BufReader::new(bus.0.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        let address = address.trim();
        let wait = Duration::from_secs(5);

        let (actions, received_actions) = mpsc::channel();
        let tray = spawn_at(address, move |action| actions.send(action).unwrap()).unwrap();
        assert!(!tray.is_registered());

        let (watcher, registrations) = mpsc::channel();
        let connection = Builder::address(address)
            .unwrap()
            .name(WATCHER_NAME)
            .unwrap()
            .serve_at(WATCHER_PATH, Watcher(watcher))
            .unwrap()
            .method_timeout(wait)
            .build()
            .unwrap();
        let service = registrations.recv_timeout(wait).unwrap();
        let item = Proxy::new(
            &connection,
            service.as_str(),
            ITEM_PATH,
            "org.kde.StatusNotifierItem",
        )
        .unwrap();
        assert_eq!(item.get_property::<String>("IconName").unwrap(), "thandy");
        assert_eq!(
            item.get_property::<zbus::zvariant::OwnedObjectPath>("Menu")
                .unwrap()
                .as_str(),
            MENU_PATH
        );
        item.call::<_, _, ()>("Activate", &(0i32, 0i32)).unwrap();
        assert_eq!(
            received_actions.recv_timeout(wait).unwrap(),
            TrayAction::ToggleMain
        );

        let menu = Proxy::new(
            &connection,
            service.as_str(),
            MENU_PATH,
            "com.canonical.dbusmenu",
        )
        .unwrap();
        type WireLayout = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);
        let (revision, (root, _, children)): (u32, WireLayout) = menu
            .call("GetLayout", &(ROOT_ID, -1i32, Vec::<String>::new()))
            .unwrap();
        assert_eq!(revision, MENU_REVISION);
        assert_eq!(root, ROOT_ID);
        assert_eq!(children.len(), MENU_IDS.len());
        let errors: Vec<i32> = menu
            .call(
                "EventGroup",
                &(vec![(5i32, "clicked", Value::from(0i32), 0u32)],),
            )
            .unwrap();
        assert!(errors.is_empty());
        assert_eq!(
            received_actions.recv_timeout(wait).unwrap(),
            TrayAction::Quit
        );
        assert!(tray.is_registered());
        tray.close();

        let bus_proxy = zbus::blocking::fdo::DBusProxy::new(&connection).unwrap();
        assert!(
            !bus_proxy
                .name_has_owner(service.as_str().try_into().unwrap())
                .unwrap()
        );
    }
}
