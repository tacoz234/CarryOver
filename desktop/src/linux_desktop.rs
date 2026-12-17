//! Linux desktop integration, separate from clipboard transport.
use crate::control::Command;
use crate::window::UserEvent;
use anyhow::{Context, Result};
use dbus::arg::{PropMap, RefArg, Variant};
use dbus::blocking::Connection;
use dbus::channel::{MatchingReceiver, Sender};
use dbus::message::MatchRule;
use dbus_crossroads::Crossroads;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tao::event_loop::EventLoopProxy;

type Pixmaps = Vec<(i32, i32, Vec<u8>)>;
type MenuLayoutNode = (i32, PropMap, Vec<Variant<Box<dyn RefArg>>>);

const MENU_PATH: &str = "/MenuBar";
const MENU_OPEN: i32 = 1;
const MENU_PAUSE: i32 = 2;
const MENU_SEPARATOR: i32 = 3;
const MENU_QUIT: i32 = 4;

struct Item {
    activate: Box<dyn Fn(i32, i32) + Send>,
    tooltip: Arc<Mutex<String>>,
    icons: Pixmaps,
}

struct MenuState {
    proxy: EventLoopProxy<UserEvent>,
    paused: Arc<AtomicBool>,
    revision: Arc<AtomicU32>,
}

fn prop_str(value: &str) -> Variant<Box<dyn RefArg>> {
    Variant(Box::new(value.to_owned()))
}

fn prop_bool(value: bool) -> Variant<Box<dyn RefArg>> {
    Variant(Box::new(value))
}

fn prop_i32(value: i32) -> Variant<Box<dyn RefArg>> {
    Variant(Box::new(value))
}

fn menu_properties(id: i32, paused: bool) -> PropMap {
    let mut props: PropMap = HashMap::new();
    match id {
        0 => {
            props.insert("children-display".into(), prop_str("submenu"));
        }
        MENU_OPEN => {
            props.insert("label".into(), prop_str("Open Carryover"));
            props.insert("enabled".into(), prop_bool(true));
            props.insert("visible".into(), prop_bool(true));
        }
        MENU_PAUSE => {
            props.insert("label".into(), prop_str("Pause Syncing"));
            props.insert("enabled".into(), prop_bool(true));
            props.insert("visible".into(), prop_bool(true));
            props.insert("toggle-type".into(), prop_str("checkmark"));
            props.insert("toggle-state".into(), prop_i32(i32::from(paused)));
        }
        MENU_SEPARATOR => {
            props.insert("type".into(), prop_str("separator"));
            props.insert("visible".into(), prop_bool(true));
        }
        MENU_QUIT => {
            props.insert("label".into(), prop_str("Quit Carryover"));
            props.insert("enabled".into(), prop_bool(true));
            props.insert("visible".into(), prop_bool(true));
        }
        _ => {}
    }
    props
}

fn filter_properties(mut props: PropMap, wanted: &[String]) -> PropMap {
    if !wanted.is_empty() {
        props.retain(|key, _| wanted.iter().any(|name| name == key));
    }
    props
}

fn build_layout(
    parent_id: i32,
    recursion_depth: i32,
    wanted: &[String],
    paused: bool,
) -> MenuLayoutNode {
    let props = filter_properties(menu_properties(parent_id, paused), wanted);
    let children = if parent_id == 0 && recursion_depth != 0 {
        [MENU_OPEN, MENU_PAUSE, MENU_SEPARATOR, MENU_QUIT]
            .into_iter()
            .map(|id| {
                let child: MenuLayoutNode = (
                    id,
                    filter_properties(menu_properties(id, paused), wanted),
                    Vec::new(),
                );
                Variant(Box::new(child) as Box<dyn RefArg>)
            })
            .collect()
    } else {
        Vec::new()
    };
    (parent_id, props, children)
}

fn dispatch_menu_event(proxy: &EventLoopProxy<UserEvent>, id: i32, event_id: &str) {
    if event_id != "clicked" {
        return;
    }
    match id {
        MENU_OPEN => {
            let _ = proxy.send_event(UserEvent::Control(Command::Open));
        }
        MENU_PAUSE => {
            let _ = proxy.send_event(UserEvent::TrayTogglePause);
        }
        MENU_QUIT => {
            let _ = proxy.send_event(UserEvent::TrayQuit);
        }
        _ => {}
    }
}

/// StatusNotifierItem gives us Activate for left-click popups and a standard
/// com.canonical.dbusmenu on `/MenuBar` so right-clicking the tray icon in KDE
/// Plasma (and AppIndicator hosts) always offers Open, Pause, and Quit.
pub struct Tray {
    tooltip: Arc<Mutex<String>>,
    paused: Arc<AtomicBool>,
    revision: Arc<AtomicU32>,
    dirty: Arc<AtomicBool>,
    menu_dirty: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Tray {
    pub fn new(proxy: EventLoopProxy<UserEvent>) -> Result<Self> {
        let connection =
            Connection::new_session().context("couldn't connect to the desktop session bus")?;
        let name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
        connection.request_name(&name, false, true, false)?;
        let tooltip = Arc::new(Mutex::new("Carryover".into()));
        let paused = Arc::new(AtomicBool::new(false));
        let revision = Arc::new(AtomicU32::new(1));
        let stopped = Arc::new(AtomicBool::new(false));
        let dirty = Arc::new(AtomicBool::new(false));
        let menu_dirty = Arc::new(AtomicBool::new(false));
        // Use the app's orange icon so it is distinct from KDE's clipboard manager.
        let image = image::load_from_memory(include_bytes!("../../assets/icon.png"))?
            .resize(64, 64, image::imageops::FilterType::Lanczos3)
            .to_rgba8();
        let (width, height) = image.dimensions();
        let pixels = image
            .pixels()
            .flat_map(|p| [p[3], p[0], p[1], p[2]])
            .collect();
        let menu_proxy = proxy.clone();
        let item = Item {
            activate: Box::new(move |x, y| {
                let _ = proxy.send_event(UserEvent::TrayActivate { x, y });
            }),
            tooltip: tooltip.clone(),
            icons: vec![(width as i32, height as i32, pixels)],
        };
        let menu_state = MenuState {
            proxy: menu_proxy,
            paused: paused.clone(),
            revision: revision.clone(),
        };
        let stop = stopped.clone();
        let changed = dirty.clone();
        let menu_changed = menu_dirty.clone();
        let menu_revision = revision.clone();
        let thread = std::thread::spawn(move || {
            let mut crossroads = Crossroads::new();
            let interface = crossroads.register(
                "org.kde.StatusNotifierItem",
                |b: &mut dbus_crossroads::IfaceBuilder<Item>| {
                    b.property::<String, _>("Category")
                        .get(|_, _| Ok("ApplicationStatus".into()));
                    b.property::<String, _>("Id")
                        .get(|_, _| Ok("carryover".into()));
                    b.property::<String, _>("Title")
                        .get(|_, _| Ok("Carryover".into()));
                    b.property::<String, _>("Status")
                        .get(|_, _| Ok("Active".into()));
                    b.property::<i32, _>("WindowId").get(|_, _| Ok(0));
                    b.property::<bool, _>("ItemIsMenu").get(|_, _| Ok(false));
                    b.property::<dbus::Path<'static>, _>("Menu")
                        .get(|_, _| Ok(dbus::Path::from(MENU_PATH)));
                    b.property::<String, _>("IconName")
                        .get(|_, _| Ok(String::new()));
                    b.property::<String, _>("IconThemePath")
                        .get(|_, _| Ok(String::new()));
                    b.property::<Pixmaps, _>("IconPixmap")
                        .get(|_, item| Ok(item.icons.clone()));
                    b.property::<String, _>("AttentionIconName")
                        .get(|_, _| Ok(String::new()));
                    b.property::<Pixmaps, _>("AttentionIconPixmap")
                        .get(|_, _| Ok(Vec::new()));
                    b.property::<String, _>("OverlayIconName")
                        .get(|_, _| Ok(String::new()));
                    b.property::<Pixmaps, _>("OverlayIconPixmap")
                        .get(|_, _| Ok(Vec::new()));
                    b.property::<(String, Pixmaps, String, String), _>("ToolTip")
                        .get(|_, item| {
                            Ok((
                                String::new(),
                                item.icons.clone(),
                                "Carryover".into(),
                                item.tooltip.lock().unwrap().clone(),
                            ))
                        });
                    for method in ["Activate", "SecondaryActivate", "ContextMenu"] {
                        b.method(method, ("x", "y"), (), |_, item, (x, y): (i32, i32)| {
                            (item.activate)(x, y);
                            Ok(())
                        });
                    }
                    b.method(
                        "Scroll",
                        ("delta", "orientation"),
                        (),
                        |_, _, _: (i32, String)| Ok(()),
                    );
                    b.signal::<(), _>("NewToolTip", ());
                },
            );
            let menu_interface = crossroads.register(
                "com.canonical.dbusmenu",
                |b: &mut dbus_crossroads::IfaceBuilder<MenuState>| {
                    b.property::<u32, _>("Version").get(|_, _| Ok(3));
                    b.property::<String, _>("TextDirection")
                        .get(|_, _| Ok("ltr".into()));
                    b.property::<String, _>("Status")
                        .get(|_, _| Ok("normal".into()));
                    b.property::<Vec<String>, _>("IconThemePath")
                        .get(|_, _| Ok(Vec::new()));
                    b.method(
                        "GetLayout",
                        ("parentId", "recursionDepth", "propertyNames"),
                        ("revision", "layout"),
                        |_,
                         state,
                         (parent_id, recursion_depth, property_names): (i32, i32, Vec<String>)| {
                            let revision = state.revision.load(Ordering::Relaxed);
                            let paused = state.paused.load(Ordering::Relaxed);
                            Ok((
                                revision,
                                build_layout(parent_id, recursion_depth, &property_names, paused),
                            ))
                        },
                    );
                    b.method(
                        "GetGroupProperties",
                        ("ids", "propertyNames"),
                        ("properties",),
                        |_, state, (ids, property_names): (Vec<i32>, Vec<String>)| {
                            let paused = state.paused.load(Ordering::Relaxed);
                            let ids = if ids.is_empty() {
                                vec![0, MENU_OPEN, MENU_PAUSE, MENU_SEPARATOR, MENU_QUIT]
                            } else {
                                ids
                            };
                            let list: Vec<(i32, PropMap)> = ids
                                .into_iter()
                                .map(|id| {
                                    (
                                        id,
                                        filter_properties(
                                            menu_properties(id, paused),
                                            &property_names,
                                        ),
                                    )
                                })
                                .collect();
                            Ok((list,))
                        },
                    );
                    b.method(
                        "GetProperty",
                        ("id", "name"),
                        ("value",),
                        |_, state, (id, name): (i32, String)| {
                            let paused = state.paused.load(Ordering::Relaxed);
                            let Some(value) = menu_properties(id, paused).remove(&name) else {
                                return Err(dbus_crossroads::MethodErr::invalid_arg(&format!(
                                    "unknown menu property {name} on item {id}"
                                )));
                            };
                            Ok((value,))
                        },
                    );
                    b.method(
                        "Event",
                        ("id", "eventId", "data", "timestamp"),
                        (),
                        |_,
                         state,
                         (id, event_id, _data, _timestamp): (
                            i32,
                            String,
                            Variant<Box<dyn RefArg>>,
                            u32,
                        )| {
                            dispatch_menu_event(&state.proxy, id, &event_id);
                            Ok(())
                        },
                    );
                    b.method(
                        "EventGroup",
                        ("events",),
                        ("idErrors",),
                        |_,
                         state,
                         (events,): (Vec<(i32, String, Variant<Box<dyn RefArg>>, u32)>,)| {
                            for (id, event_id, _data, _timestamp) in events {
                                dispatch_menu_event(&state.proxy, id, &event_id);
                            }
                            Ok((Vec::<i32>::new(),))
                        },
                    );
                    b.method(
                        "AboutToShow",
                        ("id",),
                        ("needUpdate",),
                        |_, _, (_id,): (i32,)| Ok((false,)),
                    );
                    b.method(
                        "AboutToShowGroup",
                        ("ids",),
                        ("updatesNeeded", "idErrors"),
                        |_, _, (_ids,): (Vec<i32>,)| Ok((Vec::<i32>::new(), Vec::<i32>::new())),
                    );
                    b.signal::<(u32, i32), _>("LayoutUpdated", ("revision", "parent"));
                },
            );
            crossroads.insert("/StatusNotifierItem", &[interface], item);
            crossroads.insert(MENU_PATH, &[menu_interface], menu_state);
            connection.start_receive(
                MatchRule::new_method_call(),
                Box::new(move |message, connection| {
                    let _ = crossroads.handle_message(message, connection);
                    true
                }),
            );
            let mut watcher = String::new();
            let mut next_register = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                if Instant::now() >= next_register {
                    let bus = connection.with_proxy(
                        "org.freedesktop.DBus",
                        "/org/freedesktop/DBus",
                        Duration::from_millis(500),
                    );
                    let owner: Result<(String,), _> = bus.method_call(
                        "org.freedesktop.DBus",
                        "GetNameOwner",
                        ("org.kde.StatusNotifierWatcher",),
                    );
                    let owner = owner.map(|(name,)| name).unwrap_or_default();
                    if owner != watcher {
                        if owner.is_empty() {
                            watcher.clear();
                        } else {
                            let proxy = connection.with_proxy(
                                "org.kde.StatusNotifierWatcher",
                                "/StatusNotifierWatcher",
                                Duration::from_millis(500),
                            );
                            let result: Result<(), _> = proxy.method_call(
                                "org.kde.StatusNotifierWatcher",
                                "RegisterStatusNotifierItem",
                                (&name,),
                            );
                            if result.is_ok() {
                                watcher = owner;
                            }
                        }
                    }
                    next_register = Instant::now() + Duration::from_secs(2);
                }
                if changed.swap(false, Ordering::Relaxed) {
                    let signal = dbus::Message::new_signal(
                        "/StatusNotifierItem",
                        "org.kde.StatusNotifierItem",
                        "NewToolTip",
                    )
                    .unwrap();
                    let _ = connection.send(signal);
                }
                if menu_changed.swap(false, Ordering::Relaxed) {
                    let rev = menu_revision.load(Ordering::Relaxed);
                    let signal = dbus::Message::new_signal(
                        MENU_PATH,
                        "com.canonical.dbusmenu",
                        "LayoutUpdated",
                    )
                    .unwrap()
                    .append2(rev, 0i32);
                    let _ = connection.send(signal);
                }
                if let Err(error) = connection.process(Duration::from_millis(100)) {
                    eprintln!("Linux tray disconnected: {error}");
                    break;
                }
            }
        });
        Ok(Self {
            tooltip,
            paused,
            revision,
            stopped,
            dirty,
            menu_dirty,
            thread: Some(thread),
        })
    }
    pub fn set_tooltip(&self, value: Option<String>) -> Result<()> {
        *self.tooltip.lock().unwrap() = value.unwrap_or_default();
        self.dirty.store(true, Ordering::Relaxed);
        Ok(())
    }
    pub fn set_paused(&self, paused: bool) {
        if self.paused.swap(paused, Ordering::Relaxed) != paused {
            self.revision.fetch_add(1, Ordering::Relaxed);
            self.menu_dirty.store(true, Ordering::Relaxed);
        }
    }
}
impl Drop for Tray {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dbusmenu_layout_includes_open_pause_and_quit_items() {
        let (root_id, root_props, children) = build_layout(0, -1, &[], false);
        assert_eq!(root_id, 0);
        assert_eq!(
            root_props
                .get("children-display")
                .and_then(|v| v.0.as_str()),
            Some("submenu")
        );
        assert_eq!(children.len(), 4);

        let open = menu_properties(MENU_OPEN, false);
        assert_eq!(
            open.get("label").and_then(|v| v.0.as_str()),
            Some("Open Carryover")
        );
        let pause_off = menu_properties(MENU_PAUSE, false);
        assert_eq!(pause_off.get("toggle-state").and_then(|v| v.0.as_i64()), Some(0));
        let pause_on = menu_properties(MENU_PAUSE, true);
        assert_eq!(pause_on.get("toggle-state").and_then(|v| v.0.as_i64()), Some(1));
        let quit = menu_properties(MENU_QUIT, false);
        assert_eq!(
            quit.get("label").and_then(|v| v.0.as_str()),
            Some("Quit Carryover")
        );

        let filtered = filter_properties(quit, &[String::from("label")]);
        assert_eq!(filtered.len(), 1);
        assert!(filtered.contains_key("label"));
    }
}
