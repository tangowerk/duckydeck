//! What the editor shows and changes, without the GUI: the loaded profiles,
//! where on which profile it is, the selected slot, and the action library.
//! Every change goes through [`luneodeck_core::edit::apply`]; the daemon
//! picks up the written file by itself.

use std::collections::BTreeSet;
use std::path::PathBuf;

use anyhow::{Context, Result};
use luneodeck_core::catalog::Catalog;
use luneodeck_core::config::{self, Binding, Loaded, Page, Profile};
use luneodeck_core::edit::{self, EditError, Kind, Location, SlotRef};
use luneodeck_core::library::{self, Item, ParamKind, Slot};
use luneodeck_core::script;

pub struct State {
    pub dir: PathBuf,
    pub catalog: Catalog,
    pub loaded: Loaded,
    /// All actions; from the daemon when it runs (with availability).
    pub items: Vec<Item>,
    pub profile: String,
    pub at: Location,
    /// Selected slot: kind and 1-based index.
    pub selected: Option<(Kind, usize)>,
    /// Library search text.
    pub query: String,
}

/// One line of the action library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub id: String,
    pub label: String,
    /// A group heading instead of an action.
    pub header: bool,
    pub available: bool,
}

impl State {
    pub fn open() -> Result<Self> {
        let dir = config::dir().context("neither XDG_CONFIG_HOME nor HOME is set")?;
        let loaded = Loaded::load(&dir)?;
        let catalog = Catalog::builtin()?;
        let scripts = script::dir()
            .map(|d| script::discover(&d))
            .unwrap_or_default();
        let items = library::items(&catalog, &BTreeSet::new(), &scripts);
        let profile = loaded.config.profile.clone();
        Ok(Self {
            dir,
            catalog,
            loaded,
            items,
            profile,
            at: Location::Page(1),
            selected: None,
            query: String::new(),
        })
    }

    pub fn current(&self) -> Option<&Profile> {
        self.loaded.profiles.get(&self.profile)
    }

    /// The shown page or folder.
    pub fn page(&self) -> Option<&Page> {
        let p = self.current()?;
        match &self.at {
            Location::Page(n) => p.pages.get(n.checked_sub(1)?),
            Location::Folder(f) => p.folders.get(f),
        }
    }

    pub fn binding(&self, kind: Kind, index: usize) -> Option<&Binding> {
        let page = self.page()?;
        let slots = match kind {
            Kind::Key => &page.keys,
            Kind::Dial => &page.dials,
        };
        slots.get(index.checked_sub(1)?)?.0.as_ref()
    }

    pub fn selected_binding(&self) -> Option<&Binding> {
        let (k, i) = self.selected?;
        self.binding(k, i)
    }

    pub fn item(&self, id: &str) -> Option<&Item> {
        self.items.iter().find(|i| i.id == id)
    }

    /// Profiles for the same deck model as the shown one, by name.
    pub fn profiles(&self) -> Vec<(String, String)> {
        let model = self.current().map(|p| p.device).unwrap_or_default();
        let mut out: Vec<(String, String)> = self
            .loaded
            .profiles
            .iter()
            .filter(|(_, p)| p.device == model)
            .map(|(id, p)| (id.clone(), p.name.clone()))
            .collect();
        out.sort_by_key(|(_, name)| name.to_lowercase());
        out
    }

    pub fn set_profile(&mut self, id: &str) {
        if self.loaded.profiles.contains_key(id) {
            id.clone_into(&mut self.profile);
            self.at = Location::Page(1);
            self.selected = None;
        }
    }

    pub fn set_page(&mut self, n: usize) {
        let pages = self.current().map_or(0, |p| p.pages.len());
        if (1..=pages).contains(&n) {
            self.at = Location::Page(n);
            self.selected = None;
        }
    }

    /// Library lines for the search text, grouped; only actions that fit
    /// the selected slot (keys or dials).
    pub fn rows(&self) -> Vec<Row> {
        let want = match self.selected {
            Some((Kind::Dial, _)) => Slot::Dial,
            _ => Slot::Key,
        };
        let q = self.query.trim().to_lowercase();
        let mut items: Vec<&Item> = self
            .items
            .iter()
            .filter(|i| i.slot == want)
            .filter(|i| {
                q.is_empty()
                    || i.label.to_lowercase().contains(&q)
                    || i.id.to_lowercase().contains(&q)
            })
            .collect();
        items.sort_by(|a, b| {
            (group_rank(&a.group), &a.group, a.label.to_lowercase()).cmp(&(
                group_rank(&b.group),
                &b.group,
                b.label.to_lowercase(),
            ))
        });
        let mut rows = Vec::new();
        let mut group = None;
        for i in items {
            if group != Some(&i.group) {
                group = Some(&i.group);
                rows.push(Row {
                    id: String::new(),
                    label: group_title(&i.group),
                    header: true,
                    available: true,
                });
            }
            rows.push(Row {
                id: i.id.clone(),
                label: i.label.clone(),
                header: false,
                available: i.available,
            });
        }
        rows
    }

    fn slot_ref(&self) -> Option<SlotRef> {
        let (kind, index) = self.selected?;
        Some(SlotRef {
            at: self.at.clone(),
            kind,
            index,
        })
    }

    /// Writes a change to the shown profile and reloads.
    fn change(&mut self, f: impl FnOnce(&str) -> Result<String, EditError>) -> Result<()> {
        edit::apply(&self.dir, &self.profile, &self.catalog, f)?;
        self.reload()
    }

    pub fn reload(&mut self) -> Result<()> {
        self.loaded = Loaded::load(&self.dir)?;
        if !self.loaded.profiles.contains_key(&self.profile) {
            self.profile = self.loaded.config.profile.clone();
            self.at = Location::Page(1);
        }
        Ok(())
    }

    /// Puts action `id` with its defaults on the selected slot.
    pub fn assign(&mut self, id: &str) -> Result<()> {
        let slot = self.slot_ref().context("select a key or dial first")?;
        let binding = serde_json::json!({ "action": id });
        self.change(|src| edit::set(src, &slot, Some(&binding)))
    }

    pub fn clear(&mut self) -> Result<()> {
        let slot = self.slot_ref().context("select a key or dial first")?;
        self.change(|src| edit::set(src, &slot, None))
    }

    /// Saves label and parameter fields of the selected slot.
    pub fn save(&mut self, label: &str, values: &[(String, String)]) -> Result<()> {
        let slot = self.slot_ref().context("select a key or dial first")?;
        let b = self.selected_binding().context("the slot is empty")?;
        let item = self.item(&b.action);
        let json = binding_json(b, item, label, values)?;
        self.change(|src| edit::set(src, &slot, Some(&json)))
    }

    pub fn add_page(&mut self) -> Result<()> {
        self.change(edit::page_add)?;
        let pages = self.current().map_or(1, |p| p.pages.len());
        self.set_page(pages);
        Ok(())
    }
}

/// The binding with new label and parameter values. Empty fields are left
/// out (the default applies); integer parameters must be numbers. Other
/// keys of `args` (lists of compound actions) stay as they are.
pub fn binding_json(
    b: &Binding,
    item: Option<&Item>,
    label: &str,
    values: &[(String, String)],
) -> Result<serde_json::Value> {
    let mut args = serde_json::to_value(&b.args)?;
    let map = args.as_object_mut().context("arguments are not a table")?;
    for (name, value) in values {
        let kind = item
            .and_then(|i| i.params.iter().find(|p| &p.name == name))
            .map(|p| p.kind);
        let value = value.trim();
        if value.is_empty() {
            map.remove(name);
            continue;
        }
        let v = match kind {
            Some(ParamKind::Integer) => serde_json::Value::from(
                value
                    .parse::<i64>()
                    .with_context(|| format!("{name} must be a whole number"))?,
            ),
            _ => serde_json::Value::from(value),
        };
        map.insert(name.clone(), v);
    }
    let mut out = serde_json::json!({ "action": b.action, "args": args });
    let label = label.trim();
    if !label.is_empty() {
        out["label"] = label.into();
    }
    if let Some(icon) = &b.icon {
        out["icon"] = icon.as_str().into();
    }
    Ok(out)
}

/// A parameter's current value as text (empty when unset).
pub fn arg_text(b: &Binding, name: &str) -> String {
    match b.args.get(name) {
        Some(toml::Value::String(s)) => s.clone(),
        Some(toml::Value::Integer(i)) => i.to_string(),
        Some(toml::Value::Float(f)) => f.to_string(),
        Some(toml::Value::Boolean(v)) => v.to_string(),
        _ => String::new(),
    }
}

/// A parameter default as hint text.
pub fn default_text(v: Option<&toml::Value>) -> String {
    match v {
        Some(toml::Value::String(s)) => s.clone(),
        Some(toml::Value::Integer(i)) => i.to_string(),
        Some(toml::Value::Float(f)) => f.to_string(),
        Some(toml::Value::Boolean(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn group_rank(group: &str) -> usize {
    const ORDER: [&str; 8] = [
        "system",
        "media",
        "display",
        "window",
        "launcher",
        "capture",
        "structure",
        "script",
    ];
    ORDER
        .iter()
        .position(|g| *g == group)
        .unwrap_or(ORDER.len())
}

fn group_title(group: &str) -> String {
    let mut c = group.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use luneodeck_core::library::Param;

    fn binding(args: toml::Table) -> Binding {
        Binding {
            action: "system.power_profile".into(),
            args,
            label: None,
            icon: Some("x".into()),
        }
    }

    fn item(kind: ParamKind) -> Item {
        Item {
            id: "system.power_profile".into(),
            group: "system".into(),
            label: "Power profile".into(),
            icon: "power-profile".into(),
            slot: Slot::Key,
            params: vec![Param {
                name: "n".into(),
                kind,
                choices: Vec::new(),
                default: None,
                optional: false,
            }],
            long_press: false,
            available: true,
        }
    }

    #[test]
    fn builds_binding() {
        let b = binding(toml::toml! { n = 1
        steps = ["a"] });
        let it = item(ParamKind::Integer);
        let json = binding_json(&b, Some(&it), " Fast ", &[("n".into(), "3".into())]).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "action": "system.power_profile",
                "args": { "n": 3, "steps": ["a"] },
                "label": "Fast",
                "icon": "x",
            })
        );
        let cleared = binding_json(&b, Some(&it), "", &[("n".into(), " ".into())]).unwrap();
        assert_eq!(cleared["args"], serde_json::json!({ "steps": ["a"] }));
        assert!(cleared.get("label").is_none());
        assert!(binding_json(&b, Some(&it), "", &[("n".into(), "x".into())]).is_err());
        let text = binding_json(&b, None, "", &[("n".into(), "3".into())]).unwrap();
        assert_eq!(text["args"]["n"], "3");
    }

    #[test]
    fn texts() {
        let b = binding(toml::toml! { n = 2
        s = "a" });
        assert_eq!(arg_text(&b, "n"), "2");
        assert_eq!(arg_text(&b, "s"), "a");
        assert_eq!(arg_text(&b, "gone"), "");
        assert_eq!(default_text(Some(&toml::Value::Integer(5))), "5");
        assert_eq!(group_title("system"), "System");
        assert!(group_rank("system") < group_rank("capture"));
    }
}
