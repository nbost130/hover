//! Reads another application's controls over AT-SPI2, the Linux
//! accessibility bus. On Wayland an application only knows positions inside
//! its own window, so every rectangle is moved by the window's position from
//! the compositor.
use crate::model::{short, Rect, Span, Target, WindowInfo};
use anyhow::{ensure, Context, Result};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};
use zbus::{
    blocking::{connection, Connection},
    zvariant::{OwnedObjectPath, OwnedValue, Value},
};

mod role {
    pub const CHECK_BOX: u32 = 7;
    pub const CHECK_MENU_ITEM: u32 = 8;
    pub const COMBO_BOX: u32 = 11;
    pub const DIALOG: u32 = 16;
    pub const FRAME: u32 = 23;
    pub const LABEL: u32 = 29;
    pub const LIST_ITEM: u32 = 32;
    pub const MENU_ITEM: u32 = 35;
    pub const PAGE_TAB: u32 = 37;
    pub const PASSWORD_TEXT: u32 = 40;
    pub const PUSH_BUTTON: u32 = 43;
    pub const RADIO_BUTTON: u32 = 44;
    pub const RADIO_MENU_ITEM: u32 = 45;
    pub const SLIDER: u32 = 51;
    pub const SPIN_BUTTON: u32 = 52;
    pub const TABLE_CELL: u32 = 56;
    pub const TERMINAL: u32 = 60;
    pub const TEXT: u32 = 61;
    pub const TOGGLE_BUTTON: u32 = 62;
    pub const WINDOW: u32 = 69;
    pub const PARAGRAPH: u32 = 73;
    pub const ENTRY: u32 = 79;
    pub const DOCUMENT_FRAME: u32 = 82;
    pub const HEADING: u32 = 83;
    pub const LINK: u32 = 88;
    pub const TREE_ITEM: u32 = 91;
    pub const DOCUMENT_SPREADSHEET: u32 = 92;
    pub const DOCUMENT_PRESENTATION: u32 = 93;
    pub const DOCUMENT_TEXT: u32 = 94;
    pub const DOCUMENT_WEB: u32 = 95;
    pub const DOCUMENT_EMAIL: u32 = 96;
    pub const STATIC: u32 = 116;
    pub const PUSH_BUTTON_MENU: u32 = 129;
    pub const SWITCH: u32 = 130;
}

mod state {
    pub const ACTIVE: u32 = 1;
    pub const EDITABLE: u32 = 7;
    pub const ENABLED: u32 = 8;
    pub const FOCUSED: u32 = 12;
    pub const SENSITIVE: u32 = 24;
    pub const SHOWING: u32 = 25;
}

/// AT-SPI sends its state set as two 32-bit words.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct States(u64);

impl States {
    pub fn from_words(words: &[u32]) -> Self {
        Self(
            words.first().copied().unwrap_or(0) as u64
                | (words.get(1).copied().unwrap_or(0) as u64) << 32,
        )
    }
    pub fn has(self, bit: u32) -> bool {
        bit < 64 && self.0 & (1 << bit) != 0
    }
    #[cfg(test)]
    pub fn of(bits: &[u32]) -> Self {
        Self(bits.iter().fold(0, |acc, b| acc | 1 << b))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Password,
    Field,
    Link,
    Button,
    Document,
    Text,
    Other,
}

pub(super) fn kind(role: u32, states: States) -> Kind {
    use role::*;
    match role {
        PASSWORD_TEXT => Kind::Password,
        TEXT | ENTRY | SPIN_BUTTON | TERMINAL | COMBO_BOX if states.has(state::EDITABLE) => {
            Kind::Field
        }
        LINK => Kind::Link,
        PUSH_BUTTON | TOGGLE_BUTTON | RADIO_BUTTON | CHECK_BOX | LIST_ITEM | TREE_ITEM
        | PAGE_TAB | MENU_ITEM | CHECK_MENU_ITEM | RADIO_MENU_ITEM | SLIDER | COMBO_BOX
        | PUSH_BUTTON_MENU | SWITCH => Kind::Button,
        DOCUMENT_FRAME
        | DOCUMENT_WEB
        | DOCUMENT_TEXT
        | DOCUMENT_EMAIL
        | DOCUMENT_SPREADSHEET
        | DOCUMENT_PRESENTATION => {
            if states.has(state::EDITABLE) {
                Kind::Field
            } else {
                Kind::Document
            }
        }
        LABEL | PARAGRAPH | HEADING | STATIC | TABLE_CELL | TEXT | TERMINAL => Kind::Text,
        _ => Kind::Other,
    }
}

/// How far to move an application's window-relative rectangles. Toolkits
/// that draw their own shadows report a frame larger than the window the
/// compositor places, with the extra split evenly around it. X11 clients
/// report screen positions, which this also handles.
pub(super) fn offset(window: Rect, frame: Rect) -> (f64, f64) {
    if !frame.valid() {
        return (window.x, window.y);
    }
    let margin_x = ((frame.w - window.w) / 2.).max(0.);
    let margin_y = ((frame.h - window.h) / 2.).max(0.);
    (window.x - frame.x - margin_x, window.y - frame.y - margin_y)
}

/// Controls with no name of their own, such as list rows, take the text
/// drawn inside them.
pub(super) fn fill_labels(targets: &mut [Target], spans: &[Span]) {
    for target in targets.iter_mut().filter(|t| t.label.trim().is_empty()) {
        let inside: Vec<&str> = spans
            .iter()
            .filter(|s| s.rect.valid() && target.rect.contains(s.rect.center()))
            .map(|s| s.text.as_str())
            .take(3)
            .collect();
        target.label = short(&inside.join(" "), 420);
    }
}

/// Which of an application's windows is the compositor's window: the right
/// size, then the same title, then the active one. With several equal
/// candidates it refuses, because mapping another window's controls onto
/// this one would send clicks to the wrong places.
pub(super) fn pick_frame(frames: &[(String, Rect, bool)], win: &WindowInfo) -> Option<usize> {
    let fits = |r: &Rect| {
        r.valid()
            && r.w >= win.bounds.w - 4.
            && r.h >= win.bounds.h - 4.
            && r.w <= win.bounds.w + 120.
            && r.h <= win.bounds.h + 120.
    };
    let sized: Vec<usize> = (0..frames.len()).filter(|&i| fits(&frames[i].1)).collect();
    let titled: Vec<usize> = sized
        .iter()
        .copied()
        .filter(|&i| frames[i].0 == win.title)
        .collect();
    let pool = if titled.is_empty() { sized } else { titled };
    match pool.as_slice() {
        [one] => Some(*one),
        _ => {
            let active: Vec<usize> = pool.iter().copied().filter(|&i| frames[i].2).collect();
            (active.len() == 1).then(|| active[0])
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Node {
    bus: String,
    path: OwnedObjectPath,
}

/// One text field from the last scan, kept to check where typing will land.
#[derive(Clone, Debug)]
pub(super) struct Field {
    pub rect: Rect,
    pub node: Node,
}

#[derive(Default)]
pub(super) struct Scan {
    pub targets: Vec<Target>,
    pub spans: Vec<Span>,
    pub fields: Vec<Field>,
    pub field_values: Vec<String>,
    pub document: Option<Rect>,
    pub restricted: bool,
    /// Something in the window could not be read: a failed read, a child
    /// that is not reachable, a list cut short or the time budget. A partial
    /// scan cannot prove the window holds no password field.
    pub partial: bool,
}

struct Facts {
    node: Node,
    role: u32,
    states: States,
    children: Vec<Node>,
    /// Every read for this node succeeded and its child list is whole.
    complete: bool,
}

const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const BUDGET: Duration = Duration::from_millis(700);
const MAX_NODES: usize = 3000;
const WORKERS: usize = 8;

/// What a scan reads from the accessibility tree. Every read can fail, and a
/// failure is never taken as an empty answer. `Ok(None)` means the node does
/// not offer that interface, which is a real answer.
pub(super) trait Tree: Sync {
    fn states(&self, node: &Node) -> Result<States>;
    fn role(&self, node: &Node) -> Result<u32>;
    fn child_count(&self, node: &Node) -> Result<i32>;
    /// `None` stands for a child the application listed but did not expose.
    fn children(&self, node: &Node) -> Result<Vec<Option<Node>>>;
    fn name(&self, node: &Node) -> Result<String>;
    fn extents(&self, node: &Node) -> Result<Option<Rect>>;
    fn text(&self, node: &Node, limit: i32) -> Result<Option<String>>;
}

pub(super) struct Atspi {
    conn: Connection,
    apps: Mutex<HashMap<u32, Node>>,
}

fn session() -> Result<Connection> {
    Ok(connection::Builder::session()?
        .method_timeout(Duration::from_millis(800))
        .build()?)
}

/// Whether toolkits that ask (Chromium, Firefox, Qt) expose their controls.
pub(super) fn enabled() -> Result<bool> {
    let reply = session()?.call_method(
        Some("org.a11y.Bus"),
        "/org/a11y/bus",
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &("org.a11y.Status", "IsEnabled"),
    )?;
    let value: OwnedValue = reply.body().deserialize()?;
    Ok(bool::try_from(value).unwrap_or(false))
}

/// Asks every application started from now on to publish its controls.
pub(super) fn enable() -> Result<()> {
    session()?.call_method(
        Some("org.a11y.Bus"),
        "/org/a11y/bus",
        Some("org.freedesktop.DBus.Properties"),
        "Set",
        &("org.a11y.Status", "IsEnabled", Value::from(true)),
    )?;
    Ok(())
}

/// The application answered that it has no such interface or method.
fn absent(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<zbus::Error>(),
        Some(zbus::Error::MethodError(name, _, _))
            if matches!(
                name.as_str(),
                "org.freedesktop.DBus.Error.UnknownMethod"
                    | "org.freedesktop.DBus.Error.UnknownInterface"
                    | "org.freedesktop.DBus.Error.UnknownProperty"
                    | "org.freedesktop.DBus.Error.NotSupported"
            )
    )
}

fn optional<T>(read: Result<T>) -> Result<Option<T>> {
    match read {
        Ok(value) => Ok(Some(value)),
        Err(e) if absent(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

fn node_of((bus, path): (String, OwnedObjectPath)) -> Option<Node> {
    (!bus.is_empty() && path.as_str() != "/org/a11y/atspi/null").then_some(Node { bus, path })
}

impl Tree for Atspi {
    fn states(&self, node: &Node) -> Result<States> {
        let words = self.call::<_, Vec<u32>>(node, ACCESSIBLE, "GetState", &())?;
        ensure!(words.len() == 2, "Incomplete accessibility states");
        Ok(States::from_words(&words))
    }
    fn role(&self, node: &Node) -> Result<u32> {
        self.call(node, ACCESSIBLE, "GetRole", &())
    }
    fn child_count(&self, node: &Node) -> Result<i32> {
        Ok(i32::try_from(self.property(
            node,
            ACCESSIBLE,
            "ChildCount",
        )?)?)
    }
    fn children(&self, node: &Node) -> Result<Vec<Option<Node>>> {
        Ok(self
            .call::<_, Vec<(String, OwnedObjectPath)>>(node, ACCESSIBLE, "GetChildren", &())?
            .into_iter()
            .map(node_of)
            .collect())
    }
    fn name(&self, node: &Node) -> Result<String> {
        Ok(String::try_from(self.property(node, ACCESSIBLE, "Name")?)?)
    }
    fn extents(&self, node: &Node) -> Result<Option<Rect>> {
        let read = optional(self.call::<_, (i32, i32, i32, i32)>(
            node,
            "org.a11y.atspi.Component",
            "GetExtents",
            &(1u32,),
        ))?;
        Ok(read.and_then(|(x, y, w, h)| {
            (x > i32::MIN / 2 && y > i32::MIN / 2 && w > 0 && h > 0).then_some(Rect {
                x: x as f64,
                y: y as f64,
                w: w as f64,
                h: h as f64,
            })
        }))
    }
    fn text(&self, node: &Node, limit: i32) -> Result<Option<String>> {
        Ok(optional(self.call::<_, String>(
            node,
            "org.a11y.atspi.Text",
            "GetText",
            &(0i32, limit),
        ))?
        .map(|t| t.replace('\u{fffc}', " ").trim().to_owned()))
    }
}

/// A node's children, and whether that list is whole: it was read, every
/// entry is reachable and it holds as many as the node says it has.
fn listed<T: Tree>(tree: &T, node: &Node) -> (Vec<Node>, bool) {
    let Ok(entries) = tree.children(node) else {
        return (Vec::new(), false);
    };
    let whole = entries.iter().all(Option::is_some)
        && tree
            .child_count(node)
            .is_ok_and(|n| usize::try_from(n).is_ok_and(|n| n == entries.len()));
    (entries.into_iter().flatten().collect(), whole)
}

fn facts<T: Tree>(tree: &T, nodes: Vec<Node>, deadline: Instant) -> (Vec<Facts>, bool) {
    let chunk = nodes.len().div_ceil(WORKERS).max(1);
    let expected = nodes.len();
    let read = |node: &Node| -> Facts {
        let unread = |node: &Node| Facts {
            node: node.clone(),
            role: 0,
            states: States::default(),
            children: Vec::new(),
            complete: false,
        };
        if Instant::now() > deadline {
            return unread(node);
        }
        let Ok(states) = tree.states(node) else {
            return unread(node);
        };
        if !states.has(state::SHOWING) {
            return Facts {
                states,
                ..unread(node)
            }
            .whole();
        }
        let role = tree.role(node);
        let (children, whole) = listed(tree, node);
        Facts {
            node: node.clone(),
            complete: role.is_ok() && whole,
            role: role.unwrap_or(0),
            states,
            children,
        }
    };
    let all: Vec<Facts> = std::thread::scope(|s| {
        let handles: Vec<_> = nodes
            .chunks(chunk)
            .map(|part| s.spawn(move || part.iter().map(read).collect::<Vec<_>>()))
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap_or_default())
            .collect()
    });
    // A worker that died loses its nodes, which makes the scan partial.
    let whole = all.len() == expected;
    (all, whole)
}

impl Facts {
    /// A node that is not shown hides its whole subtree, which is a
    /// complete answer.
    fn whole(self) -> Self {
        Self {
            complete: true,
            ..self
        }
    }
}

/// Reads the shown controls and text under `frame`, moving each rectangle by
/// `(dx, dy)` into layout coordinates.
pub(super) fn walk<T: Tree>(
    tree: &T,
    frame: &Node,
    win: &WindowInfo,
    (dx, dy): (f64, f64),
) -> Scan {
    let start = Instant::now();
    let deadline = start + 2 * BUDGET;
    let (mut level, mut partial) = {
        let (children, whole) = listed(tree, frame);
        (children, !whole)
    };
    let mut seen = 0;
    let mut found: Vec<(Facts, Kind)> = Vec::new();
    while !level.is_empty() {
        if seen >= MAX_NODES || start.elapsed() > BUDGET {
            partial = true;
            break;
        }
        if level.len() > MAX_NODES - seen {
            level.truncate(MAX_NODES - seen);
            partial = true;
        }
        seen += level.len();
        let mut next = Vec::new();
        let (read, whole) = facts(tree, std::mem::take(&mut level), deadline);
        partial |= !whole;
        for facts in read {
            partial |= !facts.complete;
            if !facts.states.has(state::SHOWING) {
                continue;
            }
            next.extend(facts.children.iter().cloned());
            let k = kind(facts.role, facts.states);
            found.push((facts, k));
        }
        level = next;
    }
    let mut scan = Scan::default();
    type Detail = Option<(String, Option<Rect>, String)>;
    let details: Vec<Detail> = {
        let wanted: Vec<&(Facts, Kind)> = found.iter().collect();
        let chunk = wanted.len().div_ceil(WORKERS).max(1);
        let read = |(f, k): &&(Facts, Kind)| -> Detail {
            if Instant::now() > deadline {
                return None;
            }
            let name = tree.name(&f.node).ok()?;
            let rect = tree.extents(&f.node).ok()?;
            let text = match k {
                Kind::Field => tree.text(&f.node, -1).ok()?.unwrap_or_default(),
                Kind::Text if name.trim().is_empty() => {
                    tree.text(&f.node, 1600).ok()?.unwrap_or_default()
                }
                _ => String::new(),
            };
            Some((name, rect, text))
        };
        std::thread::scope(|s| {
            let handles: Vec<_> = wanted
                .chunks(chunk)
                .map(|part| s.spawn(move || part.iter().map(read).collect::<Vec<_>>()))
                .collect();
            // Details are matched to nodes by position, so a worker that
            // died is replaced by unread entries of the same length.
            handles
                .into_iter()
                .zip(wanted.chunks(chunk))
                .flat_map(|(h, part)| h.join().unwrap_or_else(|_| vec![None; part.len()]))
                .collect()
        })
    };
    partial |= Instant::now() > deadline;
    for ((facts, k), detail) in found.into_iter().zip(details) {
        if k == Kind::Password {
            scan.restricted = true;
        }
        let Some((name, raw, text)) = detail else {
            partial = true;
            continue;
        };
        let rect = raw
            .map(|raw| Rect {
                x: raw.x + dx,
                y: raw.y + dy,
                ..raw
            })
            .unwrap_or_default();
        let inside = rect.valid() && win.bounds.contains(rect.center());
        let usable = facts.states.has(state::ENABLED) || facts.states.has(state::SENSITIVE);
        match k {
            Kind::Password => {}
            Kind::Field if inside && usable => {
                scan.field_values.push(text.clone());
                scan.fields.push(Field {
                    rect,
                    node: facts.node,
                });
                scan.targets.push(Target {
                    role: "textbox".into(),
                    label: if name.trim().is_empty() {
                        "Text field".into()
                    } else {
                        short(&name, 420)
                    },
                    rect,
                    editable: true,
                    ..Default::default()
                });
            }
            Kind::Link | Kind::Button if inside && usable => scan.targets.push(Target {
                role: if k == Kind::Link { "link" } else { "button" }.into(),
                label: short(&name, 420),
                rect,
                ..Default::default()
            }),
            Kind::Document => {
                if scan.document.is_none() && inside {
                    scan.document = Some(rect);
                }
            }
            _ => {
                let words = if name.trim().is_empty() { text } else { name };
                if !words.trim().is_empty() && rect.valid() {
                    scan.spans.push(Span {
                        text: short(&words, 1600),
                        rect,
                    });
                }
            }
        }
    }
    scan.partial = partial;
    fill_labels(&mut scan.targets, &scan.spans);
    scan
}

impl Atspi {
    pub fn connect() -> Result<Self> {
        let reply = session()?.call_method(
            Some("org.a11y.Bus"),
            "/org/a11y/bus",
            Some("org.a11y.Bus"),
            "GetAddress",
            &(),
        )?;
        let address: String = reply.body().deserialize()?;
        let conn = connection::Builder::address(address.as_str())?
            .method_timeout(Duration::from_millis(600))
            .build()
            .context("The accessibility bus is unavailable")?;
        Ok(Self {
            conn,
            apps: Mutex::new(HashMap::new()),
        })
    }
    fn call<B, R>(&self, node: &Node, iface: &str, method: &str, body: &B) -> Result<R>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
        R: for<'d> zbus::zvariant::DynamicDeserialize<'d>,
    {
        let reply = self.conn.call_method(
            Some(node.bus.as_str()),
            node.path.as_str(),
            Some(iface),
            method,
            body,
        )?;
        Ok(reply.body().deserialize()?)
    }
    fn property(&self, node: &Node, iface: &str, name: &str) -> Result<OwnedValue> {
        self.call(
            node,
            "org.freedesktop.DBus.Properties",
            "Get",
            &(iface, name),
        )
    }
    fn pid(&self, bus: &str) -> Option<u32> {
        let reply = self
            .conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetConnectionUnixProcessID",
                &(bus,),
            )
            .ok()?;
        reply.body().deserialize().ok()
    }
    /// The application object for a process, if it publishes one.
    fn app(&self, pid: u32) -> Option<Node> {
        if let Some(node) = self.apps.lock().ok()?.get(&pid).cloned() {
            if self.pid(&node.bus) == Some(pid) {
                return Some(node);
            }
        }
        let root = Node {
            bus: "org.a11y.atspi.Registry".into(),
            path: OwnedObjectPath::try_from("/org/a11y/atspi/accessible/root").ok()?,
        };
        let apps: Vec<Node> = self.children(&root).ok()?.into_iter().flatten().collect();
        let found = std::thread::scope(|s| {
            let handles: Vec<_> = apps
                .iter()
                .map(|app| s.spawn(move || (self.pid(&app.bus), app)))
                .collect();
            handles
                .into_iter()
                .filter_map(|h| h.join().ok())
                .find(|(p, _)| *p == Some(pid))
                .map(|(_, a)| a.clone())
        })?;
        self.apps.lock().ok()?.insert(pid, found.clone());
        Some(found)
    }
    /// The top-level accessible for the compositor's window. Any read that
    /// fails while choosing it refuses, because a frame that could not be
    /// read might be the right one.
    fn frame(&self, win: &WindowInfo) -> Result<Node> {
        let app = self
            .app(win.pid)
            .context("This application does not publish its controls")?;
        let mut frames = Vec::new();
        let (windows, complete) = listed(self, &app);
        ensure!(complete, "Incomplete application window list");
        for n in windows {
            let role = self.role(&n)?;
            let states = self.states(&n)?;
            if matches!(role, role::FRAME | role::WINDOW | role::DIALOG)
                && states.has(state::SHOWING)
            {
                frames.push((n, states));
            }
        }
        let mut seen = Vec::new();
        for (n, s) in &frames {
            seen.push((
                self.name(n)?,
                self.extents(n)?.unwrap_or_default(),
                s.has(state::ACTIVE),
            ));
        }
        let pick = pick_frame(&seen, win).context("No matching accessible window")?;
        Ok(frames[pick].0.clone())
    }
    /// The shown controls and text of the window, in layout coordinates.
    pub fn scan(&self, win: &WindowInfo) -> Result<Scan> {
        let frame = self.frame(win)?;
        let extents = self.extents(&frame)?.context("Missing window extents")?;
        Ok(walk(self, &frame, win, offset(win.bounds, extents)))
    }
    /// The field is focused, still editable, and not a password box.
    pub fn typing_into(&self, field: &Node) -> bool {
        let (Ok(states), Ok(role)) = (self.states(field), self.role(field)) else {
            return false;
        };
        states.has(state::FOCUSED)
            && states.has(state::SHOWING)
            && kind(role, states) == Kind::Field
    }
    /// The address of the page in a browser window, read from its document.
    pub fn document_url(&self, win: &WindowInfo) -> Option<String> {
        let frame = self.frame(win).ok()?;
        let mut level: Vec<Node> = self.children(&frame).ok()?.into_iter().flatten().collect();
        for _ in 0..12 {
            let mut next = Vec::new();
            for node in level {
                if !self.states(&node).ok()?.has(state::SHOWING) {
                    continue;
                }
                if self.role(&node).ok()? == role::DOCUMENT_WEB {
                    let url: String = self
                        .call(
                            &node,
                            "org.a11y.atspi.Document",
                            "GetAttributeValue",
                            &("DocURL",),
                        )
                        .ok()?;
                    return (url.starts_with("https://") || url.starts_with("http://"))
                        .then_some(url);
                }
                next.extend(self.children(&node).ok()?.into_iter().flatten());
            }
            if next.is_empty() {
                break;
            }
            level = next;
        }
        None
    }
}

/// An accessibility tree in memory whose reads can be made to fail.
#[cfg(test)]
pub(super) mod fake {
    use super::*;
    use anyhow::bail;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum Read {
        States,
        Role,
        ChildCount,
        Children,
        Name,
        Extents,
        Text,
    }

    #[derive(Clone, Default)]
    pub struct Item {
        pub role: u32,
        pub states: Vec<u32>,
        /// `None` is a child the application lists but does not expose.
        pub children: Vec<Option<&'static str>>,
        /// What `ChildCount` says, when it differs from the list.
        pub count: Option<i32>,
        pub name: &'static str,
        pub rect: Option<Rect>,
        pub text: &'static str,
        pub fails: Vec<Read>,
    }

    #[derive(Default)]
    pub struct Tree(pub HashMap<&'static str, Item>);

    pub fn node(path: &str) -> Node {
        Node {
            bus: ":1.1".into(),
            path: OwnedObjectPath::try_from(path).unwrap(),
        }
    }

    impl Tree {
        fn item(&self, node: &Node, read: Read) -> Result<&Item> {
            let Some(item) = self.0.get(node.path.as_str()) else {
                bail!("org.a11y.atspi.Error.Failed: no such object")
            };
            if item.fails.contains(&read) {
                bail!("org.freedesktop.DBus.Error.NoReply: {read:?}")
            }
            Ok(item)
        }
    }

    impl super::Tree for Tree {
        fn states(&self, node: &Node) -> Result<States> {
            Ok(States::of(&self.item(node, Read::States)?.states))
        }
        fn role(&self, node: &Node) -> Result<u32> {
            Ok(self.item(node, Read::Role)?.role)
        }
        fn child_count(&self, node: &Node) -> Result<i32> {
            let item = self.item(node, Read::ChildCount)?;
            Ok(item.count.unwrap_or(item.children.len() as i32))
        }
        fn children(&self, node: &Node) -> Result<Vec<Option<Node>>> {
            Ok(self
                .item(node, Read::Children)?
                .children
                .iter()
                .map(|c| c.map(self::node))
                .collect())
        }
        fn name(&self, node: &Node) -> Result<String> {
            Ok(self.item(node, Read::Name)?.name.to_owned())
        }
        fn extents(&self, node: &Node) -> Result<Option<Rect>> {
            Ok(self.item(node, Read::Extents)?.rect)
        }
        fn text(&self, node: &Node, _: i32) -> Result<Option<String>> {
            Ok(Some(self.item(node, Read::Text)?.text.to_owned()))
        }
    }

    /// A small window: a button, a text field and a label under one panel.
    pub fn window() -> Tree {
        let shown = vec![state::SHOWING, state::ENABLED, state::SENSITIVE];
        let rect = |x: f64, y: f64| {
            Some(Rect {
                x,
                y,
                w: 80.,
                h: 24.,
            })
        };
        Tree(HashMap::from([
            (
                "/frame",
                Item {
                    role: role::FRAME,
                    states: shown.clone(),
                    children: vec![Some("/panel")],
                    ..Default::default()
                },
            ),
            (
                "/panel",
                Item {
                    role: 39,
                    states: shown.clone(),
                    children: vec![Some("/send"), Some("/note"), Some("/label")],
                    ..Default::default()
                },
            ),
            (
                "/send",
                Item {
                    role: role::PUSH_BUTTON,
                    states: shown.clone(),
                    name: "Send",
                    rect: rect(10., 10.),
                    ..Default::default()
                },
            ),
            (
                "/note",
                Item {
                    role: role::ENTRY,
                    states: [shown.clone(), vec![state::EDITABLE]].concat(),
                    name: "Note",
                    rect: rect(10., 50.),
                    text: "draft",
                    ..Default::default()
                },
            ),
            (
                "/label",
                Item {
                    role: role::LABEL,
                    states: shown,
                    name: "Status",
                    rect: rect(10., 90.),
                    ..Default::default()
                },
            ),
        ]))
    }

    pub fn win() -> WindowInfo {
        WindowInfo {
            title: "Fixture".into(),
            bounds: Rect {
                x: 0.,
                y: 0.,
                w: 400.,
                h: 300.,
            },
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use role::*;

    #[test]
    fn roles_map_to_the_targets_hover_understands() {
        let editable = States::of(&[state::EDITABLE, state::SHOWING]);
        let plain = States::of(&[state::SHOWING]);
        assert_eq!(kind(PASSWORD_TEXT, editable), Kind::Password);
        assert_eq!(kind(ENTRY, editable), Kind::Field);
        assert_eq!(kind(TEXT, plain), Kind::Text);
        assert_eq!(kind(TERMINAL, plain), Kind::Text);
        assert_eq!(kind(TERMINAL, editable), Kind::Field);
        assert_eq!(kind(COMBO_BOX, editable), Kind::Field);
        assert_eq!(kind(COMBO_BOX, plain), Kind::Button);
        assert_eq!(kind(PUSH_BUTTON, plain), Kind::Button);
        assert_eq!(kind(LIST_ITEM, plain), Kind::Button);
        assert_eq!(kind(LINK, plain), Kind::Link);
        assert_eq!(kind(DOCUMENT_WEB, plain), Kind::Document);
        assert_eq!(kind(DOCUMENT_WEB, editable), Kind::Field);
        assert_eq!(kind(HEADING, plain), Kind::Text);
        assert_eq!(kind(FRAME, plain), Kind::Other);
    }

    #[test]
    fn state_sets_span_both_words() {
        let s = States::from_words(&[1 << state::SHOWING | 1 << state::FOCUSED, 1 << 1]);
        assert!(s.has(state::SHOWING) && s.has(state::FOCUSED) && s.has(33));
        assert!(!s.has(state::EDITABLE) && !s.has(64));
        assert_eq!(States::from_words(&[]), States::default());
    }

    #[test]
    fn window_relative_rectangles_move_to_the_compositor_position() {
        let window = Rect {
            x: 3446.,
            y: 898.,
            w: 1428.,
            h: 1656.,
        };
        // Wayland: positions start at the window's own corner.
        assert_eq!(
            offset(
                window,
                Rect {
                    x: 0.,
                    y: 0.,
                    w: 1428.,
                    h: 1656.
                }
            ),
            (3446., 898.)
        );
        // Client-drawn shadows: a larger frame, centered on the window.
        assert_eq!(
            offset(
                window,
                Rect {
                    x: 0.,
                    y: 0.,
                    w: 1480.,
                    h: 1708.
                }
            ),
            (3420., 872.)
        );
        // X11 clients already report screen positions.
        assert_eq!(offset(window, window), (0., 0.));
        assert_eq!(offset(window, Rect::default()), (3446., 898.));
    }

    #[test]
    fn only_a_window_of_the_right_size_and_title_is_read() {
        let win = WindowInfo {
            title: "Inbox".into(),
            bounds: Rect {
                x: 50.,
                y: 40.,
                w: 800.,
                h: 600.,
            },
            ..Default::default()
        };
        let r = |w: f64, h: f64| Rect { x: 0., y: 0., w, h };
        let f = |name: &str, rect: Rect, active: bool| (name.to_owned(), rect, active);
        assert_eq!(
            pick_frame(
                &[
                    f("Settings", r(400., 300.), true),
                    f("Inbox", r(800., 600.), false)
                ],
                &win
            ),
            Some(1)
        );
        // Client-drawn shadows make the frame a little larger.
        assert_eq!(
            pick_frame(&[f("Inbox", r(852., 652.), false)], &win),
            Some(0)
        );
        // A single right-sized window with a different title is accepted.
        assert_eq!(
            pick_frame(&[f("Inbox - Mail", r(800., 600.), false)], &win),
            Some(0)
        );
        // Two identical windows: the active one, or none.
        let twins = [
            f("Inbox", r(800., 600.), false),
            f("Inbox", r(800., 600.), true),
        ];
        assert_eq!(pick_frame(&twins, &win), Some(1));
        let lost = [
            f("Inbox", r(800., 600.), false),
            f("Inbox", r(800., 600.), false),
        ];
        assert_eq!(pick_frame(&lost, &win), None);
        // The wrong size is never guessed at.
        assert_eq!(pick_frame(&[f("Inbox", r(1200., 900.), true)], &win), None);
        assert_eq!(pick_frame(&[], &win), None);
    }

    #[test]
    fn unnamed_rows_take_the_text_drawn_inside_them() {
        let row = Rect {
            x: 0.,
            y: 0.,
            w: 300.,
            h: 24.,
        };
        let mut targets = vec![
            Target {
                role: "button".into(),
                rect: row,
                ..Default::default()
            },
            Target {
                role: "button".into(),
                label: "Send".into(),
                rect: row,
                ..Default::default()
            },
        ];
        let spans = vec![
            Span {
                text: "Item 1".into(),
                rect: Rect {
                    x: 2.,
                    y: 2.,
                    w: 60.,
                    h: 18.,
                },
            },
            Span {
                text: "Elsewhere".into(),
                rect: Rect {
                    x: 2.,
                    y: 40.,
                    w: 60.,
                    h: 18.,
                },
            },
        ];
        fill_labels(&mut targets, &spans);
        assert_eq!(targets[0].label, "Item 1");
        assert_eq!(targets[1].label, "Send");
    }

    #[test]
    fn a_complete_walk_reads_every_control() {
        let tree = fake::window();
        let scan = walk(&tree, &fake::node("/frame"), &fake::win(), (0., 0.));
        assert!(!scan.partial && !scan.restricted);
        assert_eq!(scan.targets.len(), 2);
        assert_eq!(scan.fields.len(), 1);
        assert_eq!(scan.field_values, ["draft"]);
        assert_eq!(scan.spans.len(), 1);
    }

    #[test]
    fn every_failed_or_missing_read_makes_the_walk_partial() {
        use fake::Read::*;
        let walk_with = |change: &dyn Fn(&mut fake::Tree)| {
            let mut tree = fake::window();
            change(&mut tree);
            walk(&tree, &fake::node("/frame"), &fake::win(), (0., 0.))
        };
        // Reads that fail on the panel or on a control.
        for (path, read) in [
            ("/panel", States),
            ("/panel", Role),
            ("/panel", ChildCount),
            ("/panel", Children),
            ("/frame", Children),
            ("/frame", ChildCount),
            ("/send", Name),
            ("/send", Extents),
            ("/note", Text),
        ] {
            let scan = walk_with(&|t| t.0.get_mut(path).unwrap().fails.push(read));
            assert!(scan.partial, "{read:?} failing on {path} looked complete");
        }
        // A child the application lists but does not expose.
        let scan = walk_with(&|t| t.0.get_mut("/panel").unwrap().children.push(None));
        assert!(scan.partial, "an inaccessible child looked complete");
        // A child that is listed but answers nothing.
        let scan = walk_with(&|t| t.0.get_mut("/panel").unwrap().children.push(Some("/gone")));
        assert!(scan.partial, "an unreadable child looked complete");
        // A child list shorter than the node's own count.
        let scan = walk_with(&|t| t.0.get_mut("/panel").unwrap().count = Some(9));
        assert!(scan.partial, "a truncated child list looked complete");
        let scan = walk_with(&|t| t.0.get_mut("/panel").unwrap().count = Some(1));
        assert!(scan.partial, "an inconsistent child count looked complete");
        // A subtree that is not shown is a complete answer.
        let scan = walk_with(&|t| t.0.get_mut("/panel").unwrap().states = vec![]);
        assert!(!scan.partial);
    }

    #[test]
    fn a_password_field_protects_even_when_its_details_fail() {
        let mut tree = fake::window();
        let note = tree.0.get_mut("/note").unwrap();
        note.role = PASSWORD_TEXT;
        note.fails.push(fake::Read::Name);
        let scan = walk(&tree, &fake::node("/frame"), &fake::win(), (0., 0.));
        assert!(scan.restricted && scan.partial);
    }

    #[test]
    fn the_node_cap_marks_the_walk_partial() {
        let mut tree = fake::window();
        let wide: Vec<Option<&'static str>> = (0..MAX_NODES + 5)
            .map(|i| Some(&*Box::leak(format!("/n{i}").into_boxed_str())))
            .collect();
        for child in wide.iter().flatten() {
            tree.0.insert(
                child,
                fake::Item {
                    role: LABEL,
                    ..Default::default()
                },
            );
        }
        tree.0.get_mut("/panel").unwrap().children = wide;
        let scan = walk(&tree, &fake::node("/frame"), &fake::win(), (0., 0.));
        assert!(
            scan.partial,
            "a child list cut at the node cap looked complete"
        );
    }
}
