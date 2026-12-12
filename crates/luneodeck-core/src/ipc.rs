//! Daemon ↔ client protocol: one JSON object per line over a Unix socket.
//! Schema and examples: `docs/ipc.md`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::{Binding, Loaded, Page, Slot};

/// Protocol version of every message the daemon sends.
pub const VERSION: u32 = 2;
/// Oldest request version the daemon still answers (v2 only adds commands).
pub const MIN_VERSION: u32 = 1;

/// `$XDG_RUNTIME_DIR/luneodeck/luneodeck.sock`.
pub fn socket_path() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").filter(|s| !s.is_empty())?;
    Some(PathBuf::from(dir).join("luneodeck").join("luneodeck.sock"))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub v: u32,
    #[serde(flatten)]
    pub cmd: Command,
}

impl Request {
    pub fn new(cmd: Command) -> Self {
        Self { v: VERSION, cmd }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    Status,
    /// Runtime switch; `config.toml` is not changed.
    SetProfile {
        profile: String,
    },
    /// 1-based page of the active profile; closes an open folder.
    SetPage {
        page: usize,
    },
    /// Runtime override in percent until the next config change.
    SetBrightness {
        brightness: u8,
    },
    /// Re-reads system font, theme and config, then redraws.
    Reload,
    /// Answered with the status, then events until the client disconnects.
    Subscribe,
    /// Editor learn mode while the connection stays open: answered like
    /// `subscribe`, plus `slot_pressed` events; the deck runs no actions
    /// and does not switch profiles by window.
    Learn,
    /// Status plus every action the editor offers (`Response::actions`).
    ListActions,
    /// Renders a page (1-based) or folder of any profile to PNG files
    /// (`Response::preview`); the deck itself does not change.
    Preview {
        profile: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        page: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        folder: Option<String>,
    },
    /// v2: status plus settings, profiles with their slots and problems
    /// (`Response::config`); one profile with `profile`.
    GetConfig {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<String>,
    },
    /// v2: sets one key or dial of a profile file (`binding` as in the
    /// profile, `null` empties it). The file is written like the editor
    /// does (comments stay) and reloaded at once; a change that adds a
    /// problem is refused.
    SetSlot {
        profile: String,
        /// 1-based, default 1; ignored with `folder`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        page: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        folder: Option<String>,
        kind: crate::library::Slot,
        /// 1-based, keys left to right, top row first.
        index: usize,
        #[serde(default)]
        binding: Option<serde_json::Value>,
    },
}

/// The configuration as `get_config` sends it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigView {
    /// Config directory (`~/.config/luneodeck`).
    pub dir: PathBuf,
    pub settings: Settings,
    /// By id; built-in profiles included.
    pub profiles: BTreeMap<String, ProfileView>,
    /// What `luneodeck check` reports (unknown actions, missing programs …).
    pub problems: Vec<String>,
    /// Set while a file does not load; the daemon keeps the last valid
    /// configuration, which is what this view shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    pub brightness: u8,
    pub screensaver_minutes: u32,
    pub profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileView {
    pub name: String,
    pub device: crate::model::Model,
    /// No file of its own yet: the built-in default (the first edit
    /// creates the file).
    pub builtin: bool,
    #[serde(default, rename = "match", skip_serializing_if = "Option::is_none")]
    pub matcher: Option<MatchView>,
    pub pages: Vec<PageView>,
    pub folders: BTreeMap<String, PageView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// Slots as in the file: trailing empty slots are left out, `null` is an
/// empty slot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PageView {
    pub keys: Vec<Option<BindingView>>,
    pub dials: Vec<Option<BindingView>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BindingView {
    pub action: String,
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub args: serde_json::Map<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
}

impl ConfigView {
    /// The view of `loaded` (config dir `dir`), all profiles or only
    /// `only`.
    pub fn new(
        dir: &Path,
        loaded: &Loaded,
        only: Option<&str>,
        problems: Vec<String>,
        error: Option<String>,
    ) -> Result<Self, String> {
        if let Some(id) = only
            && !loaded.profiles.contains_key(id)
        {
            return Err(format!("unknown profile {id:?}"));
        }
        let c = &loaded.config;
        let profiles = loaded
            .profiles
            .iter()
            .filter(|(id, _)| only.is_none_or(|o| o == id.as_str()))
            .map(|(id, p)| {
                let file = dir.join("profiles").join(format!("{id}.toml"));
                let view = ProfileView {
                    name: p.name.clone(),
                    device: p.device,
                    builtin: !file.exists(),
                    matcher: p.matcher.as_ref().map(|m| MatchView {
                        class: m.class.clone(),
                        title: m.title.clone(),
                    }),
                    pages: p.pages.iter().map(page_view).collect(),
                    folders: p
                        .folders
                        .iter()
                        .map(|(n, f)| (n.clone(), page_view(f)))
                        .collect(),
                };
                (id.clone(), view)
            })
            .collect();
        Ok(Self {
            dir: dir.to_owned(),
            settings: Settings {
                brightness: c.brightness,
                screensaver_minutes: c.screensaver_minutes,
                profile: c.profile.clone(),
                font: c.font.clone(),
            },
            profiles,
            problems,
            error,
        })
    }
}

fn page_view(p: &Page) -> PageView {
    let slots = |s: &[Slot]| s.iter().map(|s| s.0.as_ref().map(binding_view)).collect();
    PageView {
        keys: slots(&p.keys),
        dials: slots(&p.dials),
    }
}

fn binding_view(b: &Binding) -> BindingView {
    let args = match serde_json::to_value(&b.args) {
        Ok(serde_json::Value::Object(m)) => m,
        _ => serde_json::Map::new(),
    };
    BindingView {
        action: b.action.clone(),
        args,
        label: b.label.clone(),
        icon: b.icon.clone(),
    }
}

/// Images of one page: 8 keys and 4 strip segments, left to right.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preview {
    /// Grows with every render; part of the file names so viewers never
    /// show a cached old image.
    pub rev: u64,
    pub keys: Vec<PathBuf>,
    pub dials: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub v: u32,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actions: Option<Vec<crate::library::Item>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<Preview>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<ConfigView>,
}

impl Response {
    pub fn ok(status: Status) -> Self {
        Self {
            v: VERSION,
            ok: true,
            status: Some(status),
            error: None,
            actions: None,
            preview: None,
            config: None,
        }
    }

    pub fn error(msg: impl Into<String>) -> Self {
        Self {
            v: VERSION,
            ok: false,
            status: None,
            error: Some(msg.into()),
            actions: None,
            preview: None,
            config: None,
        }
    }
}

/// What the deck shows right now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub connected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    /// Model of the (last) connected deck; `profiles` are the ones for it.
    #[serde(default)]
    pub device: crate::model::Model,
    pub profile: String,
    /// Profile ids for `device`, sorted.
    pub profiles: Vec<String>,
    /// 1-based.
    pub page: usize,
    pub pages: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    pub brightness: u8,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub v: u32,
    pub event: EventKind,
    pub status: Status,
    /// Only for `slot_pressed`; the page or folder is in `status`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<SlotPress>,
}

/// A key or dial touched on the deck in learn mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotPress {
    pub kind: crate::library::Slot,
    /// 1-based, keys left to right, top row first.
    pub index: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    DeviceConnected,
    DeviceDisconnected,
    /// Profile, page, folder or brightness changed.
    ProfileChanged,
    /// Learn mode only.
    SlotPressed,
    /// The config files changed and were reloaded.
    ConfigChanged,
}

impl Event {
    /// The event that turns `old` into `new`, if anything changed.
    pub fn between(old: &Status, new: &Status) -> Option<Self> {
        let event = match (old.connected, new.connected) {
            _ if old == new => return None,
            (false, true) => EventKind::DeviceConnected,
            (true, false) => EventKind::DeviceDisconnected,
            _ => EventKind::ProfileChanged,
        };
        Some(Self {
            v: VERSION,
            event,
            status: new.clone(),
            slot: None,
        })
    }

    pub fn config_changed(status: Status) -> Self {
        Self {
            v: VERSION,
            event: EventKind::ConfigChanged,
            status,
            slot: None,
        }
    }

    pub fn slot_pressed(status: Status, slot: SlotPress) -> Self {
        Self {
            v: VERSION,
            event: EventKind::SlotPressed,
            status,
            slot: Some(slot),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status() -> Status {
        Status {
            connected: true,
            serial: Some("A1".into()),
            device: crate::model::Model::PlusXl,
            profile: "default".into(),
            profiles: vec!["default".into()],
            page: 1,
            pages: 2,
            folder: None,
            brightness: 60,
        }
    }

    #[test]
    fn request_wire_format() -> serde_json::Result<()> {
        let r: Request = serde_json::from_str(r#"{"v":1,"cmd":"set_page","page":2}"#)?;
        assert_eq!(r.cmd, Command::SetPage { page: 2 });
        assert_eq!(r.v, 1);
        assert_eq!(
            serde_json::to_string(&Request::new(Command::Status))?,
            r#"{"v":2,"cmd":"status"}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::new(Command::Reload))?,
            r#"{"v":2,"cmd":"reload"}"#
        );
        assert!(serde_json::from_str::<Request>(r#"{"v":1,"cmd":"reboot"}"#).is_err());
        Ok(())
    }

    #[test]
    fn v2_requests() -> serde_json::Result<()> {
        let r: Request = serde_json::from_str(
            r#"{"v":2,"cmd":"set_slot","profile":"default","folder":"power","kind":"key","index":3,"binding":{"action":"system.lock"}}"#,
        )?;
        assert_eq!(
            r.cmd,
            Command::SetSlot {
                profile: "default".into(),
                page: None,
                folder: Some("power".into()),
                kind: crate::library::Slot::Key,
                index: 3,
                binding: Some(serde_json::json!({ "action": "system.lock" })),
            }
        );
        let clear: Request = serde_json::from_str(
            r#"{"v":2,"cmd":"set_slot","profile":"p","kind":"dial","index":1,"binding":null}"#,
        )?;
        assert!(matches!(clear.cmd, Command::SetSlot { binding: None, .. }));
        assert_eq!(
            serde_json::to_string(&Request::new(Command::GetConfig { profile: None }))?,
            r#"{"v":2,"cmd":"get_config"}"#
        );
        Ok(())
    }

    #[test]
    fn config_view_of_profiles() {
        let dir = std::env::temp_dir().join(format!("ld-ipc-cv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("profiles")).unwrap();
        std::fs::write(
            dir.join("profiles/mine.toml"),
            r#"name = "Mine"
match = { class = "^kitty$" }
[[pages]]
keys = [{}, { action = "window.workspace", args = { n = 2 }, label = "Two" }]
[folders.f]
keys = [{ action = "system.lock" }]
"#,
        )
        .unwrap();
        let loaded = Loaded::load(&dir).unwrap();
        let all = ConfigView::new(&dir, &loaded, None, vec![], None).unwrap();
        assert!(all.profiles["default"].builtin);
        let v = ConfigView::new(&dir, &loaded, Some("mine"), vec!["x".into()], None).unwrap();
        assert_eq!(v.profiles.len(), 1);
        let json = serde_json::to_value(&v.profiles["mine"]).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "name": "Mine", "device": "plus", "builtin": false,
                "match": { "class": "^kitty$" },
                "pages": [{ "keys": [null, { "action": "window.workspace", "args": { "n": 2 }, "label": "Two" }], "dials": [] }],
                "folders": { "f": { "keys": [{ "action": "system.lock" }], "dials": [] } },
            })
        );
        assert!(ConfigView::new(&dir, &loaded, Some("nope"), vec![], None).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn response_omits_empty_fields() -> serde_json::Result<()> {
        assert_eq!(
            serde_json::to_string(&Response::error("nope"))?,
            r#"{"v":2,"ok":false,"error":"nope"}"#
        );
        Ok(())
    }

    #[test]
    fn event_kind_from_status_change() {
        let a = status();
        assert_eq!(Event::between(&a, &a), None);
        let mut b = a.clone();
        b.page = 2;
        assert_eq!(
            Event::between(&a, &b).map(|e| e.event),
            Some(EventKind::ProfileChanged)
        );
        b.connected = false;
        assert_eq!(
            Event::between(&a, &b).map(|e| e.event),
            Some(EventKind::DeviceDisconnected)
        );
        assert_eq!(
            Event::between(&b, &a).map(|e| e.event),
            Some(EventKind::DeviceConnected)
        );
    }
}
