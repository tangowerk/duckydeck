//! What the editor shows and changes, without the GUI: the loaded profiles,
//! where on which profile it is, the selected slot, and the action library.
//! Every change goes through [`luneodeck_core::edit::apply`]; the daemon
//! picks up the written file by itself.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use luneodeck_core::apps::{self, App};
use luneodeck_core::catalog::Catalog;
use luneodeck_core::compound::TOGGLE_ACTION;
use luneodeck_core::config::{self, Binding, Loaded, Page, Profile};
use luneodeck_core::edit::{self, EditError, Kind, Location, SlotRef};
use luneodeck_core::library::{self, Item, Param, ParamKind, Slot};
use luneodeck_core::script;
use luneodeck_core::{custom_icons, icon_libraries, icons};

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
    /// Done changes, oldest first; `undone` of them at the end are undone.
    history: Vec<Change>,
    undone: usize,
    /// Copied binding (Ctrl+C) or cut slot (Ctrl+X) for pasting.
    pub clip: Option<Clip>,
    /// Installed apps, for `app` parameters.
    pub apps: Vec<App>,
    /// Apps playing audio right now (from the audio server), for
    /// `audio app` parameters.
    pub audio_apps: Vec<String>,
}

/// Where an icon of the picker comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IconSource {
    Builtin,
    /// In `<config dir>/icons`.
    User,
    /// An installed icon library; imported as a user icon when picked.
    Library {
        library: &'static str,
        path: PathBuf,
    },
}

/// One icon of the picker.
#[derive(Debug, Clone)]
pub struct IconChoice {
    pub name: String,
    pub source: IconSource,
    /// SVG (with `currentColor`) or PNG.
    pub data: Vec<u8>,
}

/// Most icons the picker shows at once.
pub const ICON_LIMIT: usize = 400;
/// Most library hits among them.
const LIBRARY_LIMIT: usize = 150;

/// One change to a profile file: its content before and after (`None`:
/// no file; for a built-in profile its default applies, others are gone).
#[derive(Debug, Clone)]
struct Change {
    profile: String,
    before: Option<String>,
    after: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Clip {
    /// A copy of a binding, as `edit::set` takes it.
    Copy(serde_json::Value),
    /// A cut slot: pasting moves (swaps) it.
    Cut { profile: String, slot: SlotRef },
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
        Self::with_dir(dir)
    }

    pub fn with_dir(dir: PathBuf) -> Result<Self> {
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
            history: Vec::new(),
            undone: 0,
            clip: None,
            apps: apps::scan(&apps::dirs()),
            audio_apps: Vec::new(),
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

    fn file(&self, profile: &str) -> PathBuf {
        self.dir.join("profiles").join(format!("{profile}.toml"))
    }

    /// Writes a change to the shown profile, records it for undo and
    /// reloads.
    fn change(&mut self, f: impl FnOnce(&str) -> Result<String, EditError>) -> Result<()> {
        let path = self.file(&self.profile);
        let before = std::fs::read_to_string(&path).ok();
        edit::apply(&self.dir, &self.profile, &self.catalog, f)?;
        let after = std::fs::read_to_string(&path)?;
        self.record(self.profile.clone(), before, Some(after));
        self.reload()
    }

    /// Adds a change to the undo history (dropping undone steps).
    fn record(&mut self, profile: String, before: Option<String>, after: Option<String>) {
        if before == after {
            return;
        }
        let done = self.history.len() - self.undone;
        self.history.truncate(done);
        self.undone = 0;
        self.history.push(Change {
            profile,
            before,
            after,
        });
        let excess = self.history.len().saturating_sub(HISTORY);
        self.history.drain(..excess);
    }

    /// Writes or removes a profile file for undo and redo.
    fn put_file(&self, profile: &str, content: Option<&str>) -> Result<()> {
        match content {
            Some(src) => {
                edit::restore(&self.dir, profile, src)?;
            }
            None => match std::fs::remove_file(self.file(profile)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            },
        }
        Ok(())
    }

    /// A free profile id from a name: lowercase letters, digits and `-`.
    pub fn new_id(&self, name: &str) -> String {
        let mut base: String = name
            .trim()
            .to_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        while base.contains("--") {
            base = base.replace("--", "-");
        }
        let base = base.trim_matches('-');
        let base = if base.is_empty() { "profile" } else { base };
        let taken =
            |id: &str| self.loaded.profiles.contains_key(id) || config::builtin(id).is_some();
        if !taken(base) {
            return base.to_owned();
        }
        (2..)
            .map(|n| format!("{base}-{n}"))
            .find(|id| !taken(id))
            .unwrap_or_default()
    }

    /// Creates a profile named `name`, empty for the shown deck model or
    /// as a copy of the shown profile, and shows it.
    pub fn create_profile(&mut self, name: &str, copy: bool) -> Result<()> {
        let id = self.new_id(name);
        let device = self.current().map(|p| p.device).unwrap_or_default();
        let from = copy.then(|| self.profile.clone());
        let path = edit::create(&self.dir, &id, name.trim(), from.as_deref(), device)?;
        let after = std::fs::read_to_string(path)?;
        self.record(id.clone(), None, Some(after));
        self.reload()?;
        self.set_profile(&id);
        Ok(())
    }

    /// Deletes the shown profile (a built-in one goes back to its default)
    /// and shows the fallback profile.
    pub fn delete_profile(&mut self) -> Result<()> {
        let id = self.profile.clone();
        let before = std::fs::read_to_string(self.file(&id)).ok();
        edit::delete(&self.dir, &id)?;
        self.record(id.clone(), before, None);
        self.reload()?;
        if !self.loaded.profiles.contains_key(&id) {
            let fallback = self.loaded.config.profile.clone();
            self.set_profile(&fallback);
        }
        Ok(())
    }

    pub fn rename_profile(&mut self, name: &str) -> Result<()> {
        let name = name.trim().to_owned();
        if self.current().is_some_and(|p| p.name == name) {
            return Ok(());
        }
        self.change(|src| edit::set_name(src, &name))
    }

    /// Sets the window class and title regexes for the automatic switch;
    /// empty ones are removed.
    pub fn set_match(&mut self, class: &str, title: &str) -> Result<()> {
        let (class, title) = (class.trim().to_owned(), title.trim().to_owned());
        let (now_class, now_title) = self.window_match();
        if now_class == class && now_title == title {
            return Ok(());
        }
        self.change(|src| {
            let src = edit::set_match(src, edit::MatchField::Class, &class)?;
            edit::set_match(&src, edit::MatchField::Title, &title)
        })
    }

    /// Window class and title regexes of the shown profile ("" = none).
    pub fn window_match(&self) -> (String, String) {
        let m = self.current().and_then(|p| p.matcher.as_ref());
        (
            m.and_then(|m| m.class.clone()).unwrap_or_default(),
            m.and_then(|m| m.title.clone()).unwrap_or_default(),
        )
    }

    pub fn can_undo(&self) -> bool {
        self.undone < self.history.len()
    }

    pub fn can_redo(&self) -> bool {
        self.undone > 0
    }

    /// Puts the file of the last done change back; shows its profile.
    pub fn undo(&mut self) -> Result<()> {
        let i = self
            .history
            .len()
            .checked_sub(self.undone + 1)
            .context("nothing to undo")?;
        let c = self.history[i].clone();
        self.put_file(&c.profile, c.before.as_deref())?;
        self.undone += 1;
        self.after_history(&c.profile)
    }

    pub fn redo(&mut self) -> Result<()> {
        anyhow::ensure!(self.undone > 0, "nothing to redo");
        let c = self.history[self.history.len() - self.undone].clone();
        self.put_file(&c.profile, c.after.as_deref())?;
        self.undone -= 1;
        self.after_history(&c.profile)
    }

    fn after_history(&mut self, profile: &str) -> Result<()> {
        self.reload()?;
        if self.profile != profile && self.loaded.profiles.contains_key(profile) {
            let sel = self.selected;
            self.set_profile(profile);
            self.selected = sel;
        }
        // The shown page or folder may be gone.
        if self.page().is_none() {
            self.at = Location::Page(1);
        }
        Ok(())
    }

    /// Opens a folder of the shown profile.
    pub fn open_folder(&mut self, name: &str) -> Result<()> {
        let exists = self.current().is_some_and(|p| p.folders.contains_key(name));
        anyhow::ensure!(exists, "no folder {name:?} in this profile");
        self.at = Location::Folder(name.to_owned());
        self.selected = None;
        Ok(())
    }

    /// The folder a binding opens, if it is a folder key.
    pub fn folder_of(b: &Binding) -> Option<&str> {
        (b.action == config::FOLDER_ACTION)
            .then(|| b.args.get("folder")?.as_str())
            .flatten()
    }

    /// Renames the shown folder; keys that open it follow.
    pub fn rename_folder(&mut self, name: &str) -> Result<()> {
        let Location::Folder(from) = self.at.clone() else {
            anyhow::bail!("open a folder first");
        };
        let to = name.trim().to_owned();
        if to == from {
            return Ok(());
        }
        self.change(|src| edit::folder_rename(src, &from, &to))?;
        self.at = Location::Folder(to);
        Ok(())
    }

    /// Deletes the shown folder and empties the keys that open it; back to
    /// the first page.
    pub fn remove_folder(&mut self) -> Result<()> {
        let Location::Folder(name) = self.at.clone() else {
            anyhow::bail!("open a folder first");
        };
        self.change(|src| edit::folder_remove(src, &name))?;
        self.at = Location::Page(1);
        self.selected = None;
        Ok(())
    }

    /// Back from a folder to the first page.
    pub fn close_folder(&mut self) {
        if matches!(self.at, Location::Folder(_)) {
            self.at = Location::Page(1);
            self.selected = None;
        }
    }

    /// Exchanges two slots of the shown page (drag and drop).
    pub fn swap(&mut self, kind: Kind, a: usize, b: usize) -> Result<()> {
        if a == b {
            return Ok(());
        }
        let at = self.at.clone();
        let sa = SlotRef {
            at: at.clone(),
            kind,
            index: a,
        };
        let sb = SlotRef { at, kind, index: b };
        self.change(|src| edit::swap(src, &sa, &sb))?;
        self.selected = Some((kind, b));
        Ok(())
    }

    /// Puts action `id` on a slot of the shown page (drop from the library).
    pub fn assign_to(&mut self, kind: Kind, index: usize, id: &str) -> Result<()> {
        self.selected = Some((kind, index));
        self.assign(id)
    }

    pub fn copy(&mut self) -> Result<()> {
        let b = self.selected_binding().context("nothing to copy")?;
        let item = self.item(&b.action);
        let json = binding_json(b, item, b.label.as_deref().unwrap_or(""), &[])?;
        self.clip = Some(Clip::Copy(json));
        Ok(())
    }

    pub fn cut(&mut self) -> Result<()> {
        anyhow::ensure!(self.selected_binding().is_some(), "nothing to cut");
        let slot = self.slot_ref().context("nothing to cut")?;
        self.clip = Some(Clip::Cut {
            profile: self.profile.clone(),
            slot,
        });
        Ok(())
    }

    /// Pastes a copy onto the selected slot, or moves a cut slot there.
    pub fn paste(&mut self) -> Result<()> {
        let target = self.slot_ref().context("select a key or dial first")?;
        match self.clip.clone().context("nothing copied")? {
            Clip::Copy(json) => {
                let ok = self
                    .item(json["action"].as_str().unwrap_or(""))
                    .is_none_or(|i| slot_kind(i.slot) == target.kind);
                anyhow::ensure!(ok, "that action does not fit here");
                self.change(|src| edit::set(src, &target, Some(&json)))
            }
            Clip::Cut { profile, slot } => {
                anyhow::ensure!(
                    profile == self.profile,
                    "cut and paste works within one profile"
                );
                anyhow::ensure!(slot.kind == target.kind, "keys and dials do not mix");
                self.change(|src| edit::swap(src, &slot, &target))?;
                self.clip = None;
                Ok(())
            }
        }
    }

    /// The values a parameter can take, as (value, label), for a list in
    /// the inspector; `None` for free text.
    pub fn options(&self, p: &Param) -> Option<Vec<(String, String)>> {
        let same = |v: &String| (v.clone(), v.clone());
        Some(match p.kind {
            ParamKind::Choice => p.choices.iter().map(same).collect(),
            ParamKind::Folder => self.current()?.folders.keys().map(same).collect(),
            ParamKind::Profile => self.profiles(),
            ParamKind::App => self
                .apps
                .iter()
                .map(|a| (a.id.clone(), a.name.clone()))
                .collect(),
            ParamKind::AudioApp => {
                let mut list = vec![(String::new(), "Any (first playing)".to_owned())];
                list.extend(self.audio_apps.iter().map(same));
                // Keep the current value choosable while the app is quiet.
                if let Some(v) = self
                    .selected_binding()
                    .map(|b| arg_text(b, &p.name))
                    .filter(|v| !v.is_empty() && !self.audio_apps.contains(v))
                {
                    list.push(same(&v));
                }
                list
            }
            ParamKind::Text | ParamKind::Integer | ParamKind::List => {
                return None;
            }
        })
    }

    /// Icons for the picker whose name contains every word of `query`:
    /// built-in, then the user's own, then hits from installed libraries
    /// (only when searching).
    pub fn icons(&self, query: &str) -> Vec<IconChoice> {
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        let hit = |name: &str, extra: &str| {
            words
                .iter()
                .all(|w| name.contains(w.as_str()) || extra.contains(w.as_str()))
        };
        let mut out: Vec<IconChoice> = icons::all()
            .filter(|(name, category, _)| hit(name, category))
            .map(|(name, _, svg)| IconChoice {
                name: name.to_owned(),
                source: IconSource::Builtin,
                data: svg.to_vec(),
            })
            .collect();
        if let Some(dir) = custom_icons::dir() {
            out.extend(
                custom_icons::all(&dir)
                    .into_iter()
                    .filter(|(name, _)| hit(name, "user"))
                    .map(|(name, data)| IconChoice {
                        name,
                        source: IconSource::User,
                        data,
                    }),
            );
        }
        if !words.is_empty()
            && let Some(base) = icon_libraries::dir()
        {
            for h in icon_libraries::search(&base, query, LIBRARY_LIMIT) {
                let Ok(data) = std::fs::read(&h.path) else {
                    continue;
                };
                out.push(IconChoice {
                    name: h.name,
                    source: IconSource::Library {
                        library: h.library,
                        path: h.path,
                    },
                    data,
                });
            }
        }
        out.truncate(ICON_LIMIT);
        out
    }

    /// The nested list of the selected multi or toggle key: parameter
    /// name and entries.
    pub fn nested(&self) -> Option<(String, Vec<toml::Value>)> {
        let b = self.selected_binding()?;
        let p = self
            .item(&b.action)?
            .params
            .iter()
            .find(|p| p.kind == ParamKind::List)?;
        let list = b
            .args
            .get(&p.name)
            .and_then(toml::Value::as_array)
            .cloned()
            .unwrap_or_default();
        Some((p.name.clone(), list))
    }

    /// Changes the nested list of the selected multi or toggle key.
    pub fn edit_nested(
        &mut self,
        f: impl FnOnce(&mut Vec<toml::Value>) -> Result<()>,
    ) -> Result<()> {
        let (name, mut list) = self.nested().context("the slot has no list")?;
        f(&mut list)?;
        let slot = self.slot_ref().context("select a key first")?;
        let b = self.selected_binding().context("the slot is empty")?;
        let mut json = binding_json(
            b,
            self.item(&b.action),
            b.label.as_deref().unwrap_or(""),
            &[],
        )?;
        json["args"][name.as_str()] = serde_json::to_value(&list)?;
        self.change(|src| edit::set(src, &slot, Some(&json)))
    }

    /// A nested entry running action `id` (required parameters filled in
    /// like for a new key).
    pub fn nested_action(&self, id: &str) -> Result<toml::Value> {
        anyhow::ensure!(!id.is_empty(), "pick an action in the library first");
        let (json, folder) = self.new_binding(id)?;
        anyhow::ensure!(folder.is_none(), "a folder cannot be nested");
        Ok(serde_json::from_value(json)?)
    }

    /// Whether the selected slot has a parameter listing audio apps.
    pub fn wants_audio_apps(&self) -> bool {
        self.selected_binding()
            .and_then(|b| self.item(&b.action))
            .is_some_and(|i| i.params.iter().any(|p| p.kind == ParamKind::AudioApp))
    }

    /// Whether any icon library is installed (searched by `icons`).
    pub fn has_icon_libraries() -> bool {
        icon_libraries::dir().is_some_and(|base| {
            icon_libraries::LIBRARIES
                .iter()
                .any(|l| icon_libraries::installed(&base, l))
        })
    }

    /// Puts `icon` on the selected slot, importing a library icon first
    /// (as `<library>-<name>`).
    pub fn choose_icon(&mut self, icon: &IconChoice) -> Result<()> {
        let name = match &icon.source {
            IconSource::Builtin | IconSource::User => icon.name.clone(),
            IconSource::Library { library, path } => {
                let dir = custom_icons::dir().context("neither XDG_CONFIG_HOME nor HOME is set")?;
                let name: String = format!("{library}-{}", icon.name)
                    .chars()
                    .take(64)
                    .collect();
                custom_icons::add(&dir, path, Some(&name))?
            }
        };
        self.set_icon(Some(&name))
    }

    /// Imports an SVG or PNG file as a user icon and puts it on the
    /// selected slot; returns its name.
    pub fn import_icon(&mut self, path: &Path) -> Result<String> {
        anyhow::ensure!(
            self.selected_binding().is_some(),
            "select a key or dial with an action first"
        );
        let dir = custom_icons::dir().context("neither XDG_CONFIG_HOME nor HOME is set")?;
        let name = custom_icons::add(&dir, path, None)?;
        self.set_icon(Some(&name))?;
        Ok(name)
    }

    /// Sets (or with `None` removes) the icon of the selected slot.
    pub fn set_icon(&mut self, icon: Option<&str>) -> Result<()> {
        let slot = self.slot_ref().context("select a key or dial first")?;
        let b = self.selected_binding().context("the slot is empty")?;
        if b.icon.as_deref() == icon {
            return Ok(());
        }
        let item = self.item(&b.action);
        let mut json = binding_json(b, item, b.label.as_deref().unwrap_or(""), &[])?;
        match icon {
            Some(name) => json["icon"] = name.into(),
            None => {
                if let Some(m) = json.as_object_mut() {
                    m.remove("icon");
                }
            }
        }
        self.change(|src| edit::set(src, &slot, Some(&json)))
    }

    /// The icon the selected slot shows: its own, else its action's.
    /// (name, explicit, SVG or PNG data).
    pub fn slot_icon(&self) -> Option<(String, bool, Vec<u8>)> {
        let b = self.selected_binding()?;
        if let Some(name) = &b.icon {
            let data = icons::get(name)
                .map(<[u8]>::to_vec)
                .or_else(|| custom_icons::load(&custom_icons::dir()?, name));
            return Some((name.clone(), true, data.unwrap_or_default()));
        }
        let name = self.item(&b.action)?.icon.clone();
        let data = icons::get(&name)?.to_vec();
        Some((name, false, data))
    }

    /// Whether a cut slot waits to be pasted.
    pub fn clip_pending(&self) -> bool {
        matches!(self.clip, Some(Clip::Cut { .. }))
    }

    pub fn remove_page(&mut self) -> Result<()> {
        let Location::Page(n) = self.at else {
            anyhow::bail!("open a page first");
        };
        self.change(|src| edit::page_remove(src, n))?;
        let pages = self.current().map_or(1, |p| p.pages.len());
        self.at = Location::Page(n.min(pages).max(1));
        self.selected = None;
        Ok(())
    }

    /// Moves the shown page one place left (`-1`) or right (`1`).
    pub fn move_page(&mut self, by: isize) -> Result<()> {
        let Location::Page(n) = self.at else {
            anyhow::bail!("open a page first");
        };
        let to = n.saturating_add_signed(by);
        if to == 0 {
            return Ok(());
        }
        self.move_page_to(n, to)
    }

    /// Moves page `from` to place `to` (drag and drop) and shows it.
    pub fn move_page_to(&mut self, from: usize, to: usize) -> Result<()> {
        let pages = self.current().map_or(0, |p| p.pages.len());
        if from == 0 || from > pages || to == 0 || to > pages || to == from {
            return Ok(());
        }
        self.change(|src| edit::page_move(src, from, to))?;
        self.at = Location::Page(to);
        Ok(())
    }

    /// Moves the selection with the arrow keys over keys (row by row) and
    /// dials (below the last key row); nothing selected starts at key 1.
    pub fn step(&mut self, dx: i32, dy: i32) {
        let model = self.current().map(|p| p.device).unwrap_or_default();
        self.selected = Some(step(
            self.selected,
            dx,
            dy,
            model.columns(),
            model.keys(),
            model.dials(),
        ));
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
        let (binding, folder) = self.new_binding(id)?;
        self.change(|src| match &folder {
            Some(f) => edit::set(&edit::folder_add(src, f)?, &slot, Some(&binding)),
            None => edit::set(src, &slot, Some(&binding)),
        })
    }

    /// A folder name not used in the shown profile.
    fn free_folder(&self) -> String {
        let used = |n: &str| self.current().is_some_and(|p| p.folders.contains_key(n));
        std::iter::once("folder".to_owned())
            .chain((2..).map(|n| format!("folder-{n}")))
            .find(|n| !used(n))
            .unwrap_or_default()
    }

    /// A fresh binding of action `id`: required parameters without a
    /// default get the first value they can take, to be changed in the
    /// inspector; a folder key gets a new empty folder (returned as the
    /// second value, to be created with the binding).
    fn new_binding(&self, id: &str) -> Result<(serde_json::Value, Option<String>)> {
        let mut args = serde_json::Map::new();
        let mut folder = None;
        if let Some(item) = self.item(id) {
            for p in item
                .params
                .iter()
                .filter(|p| p.default.is_none() && !p.optional)
            {
                if p.kind == ParamKind::List {
                    // Valid placeholders, filled in with the list editor.
                    let list = if id == TOGGLE_ACTION {
                        serde_json::json!([
                            { "action": "media.play_pause" },
                            { "action": "media.play_pause" },
                        ])
                    } else {
                        serde_json::json!([{ "delay_ms": 0 }])
                    };
                    args.insert(p.name.clone(), list);
                    continue;
                }
                if p.kind == ParamKind::Folder {
                    let name = self.free_folder();
                    args.insert(p.name.clone(), serde_json::Value::String(name.clone()));
                    folder = Some(name);
                    continue;
                }
                let first = self
                    .options(p)
                    .and_then(|o| o.into_iter().next())
                    .map(|(v, _)| v);
                let Some(value) = first else {
                    anyhow::bail!(
                        "{} needs a value for `{}` that the editor cannot pick yet",
                        item.label,
                        p.name
                    );
                };
                args.insert(p.name.clone(), serde_json::Value::String(value));
            }
        }
        let mut b = serde_json::json!({ "action": id });
        if !args.is_empty() {
            b["args"] = serde_json::Value::Object(args);
        }
        Ok((b, folder))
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

/// Undo steps kept.
const HISTORY: usize = 100;

/// Whether an action can go on a slot of `kind`.
pub fn fits(item: &Item, kind: Kind) -> bool {
    slot_kind(item.slot) == kind
}

fn slot_kind(s: Slot) -> Kind {
    match s {
        Slot::Key => Kind::Key,
        Slot::Dial => Kind::Dial,
    }
}

/// Selection after an arrow key. Keys form a grid of `columns`; the dials
/// are a row below it, spread over the same width.
pub fn step(
    from: Option<(Kind, usize)>,
    dx: i32,
    dy: i32,
    columns: usize,
    keys: usize,
    dials: usize,
) -> (Kind, usize) {
    let Some((kind, i)) = from else {
        return if keys > 0 {
            (Kind::Key, 1)
        } else {
            (Kind::Dial, 1)
        };
    };
    let clamp = |v: i64, n: usize| v.clamp(1, n.max(1) as i64) as usize;
    let columns = columns.max(1);
    let rows = keys.div_ceil(columns);
    match kind {
        Kind::Key => {
            let (row, col) = ((i - 1) / columns, (i - 1) % columns);
            if dy > 0 && row + 1 >= rows && dials > 0 {
                // Into the dial row, under the same part of the width.
                return (Kind::Dial, col * dials / columns + 1);
            }
            let row = (row as i64 + i64::from(dy)).clamp(0, rows as i64 - 1);
            let col = (col as i64 + i64::from(dx)).clamp(0, columns as i64 - 1);
            (Kind::Key, clamp(row * columns as i64 + col + 1, keys))
        }
        Kind::Dial => {
            if dy < 0 && keys > 0 {
                let col = (i - 1) * columns / dials.max(1);
                return (
                    Kind::Key,
                    clamp(((rows - 1) * columns + col + 1) as i64, keys),
                );
            }
            (Kind::Dial, clamp(i as i64 + i64::from(dx), dials))
        }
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

/// Sets (or with `None` removes) a field of a nested entry.
pub fn set_field(entry: &mut toml::Value, key: &str, value: Option<toml::Value>) -> Result<()> {
    let t = entry.as_table_mut().context("entry is not a table")?;
    match value {
        Some(v) => {
            t.insert(key.to_owned(), v);
        }
        None => {
            t.remove(key);
        }
    }
    Ok(())
}

/// The arguments of a nested entry as inline TOML without braces
/// (`n = 3, to = "next"`); empty without arguments.
pub fn args_text(entry: &toml::Value) -> String {
    entry
        .get("args")
        .and_then(toml::Value::as_table)
        .map(pairs_text)
        .unwrap_or_default()
}

/// `a = 1, b = "x"`.
fn pairs_text(t: &toml::Table) -> String {
    t.iter()
        .map(|(k, v)| format!("{} = {}", key_text(k), value_text(v)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn key_text(k: &str) -> String {
    let bare = !k.is_empty()
        && k.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if bare { k.to_owned() } else { json_string(k) }
}

/// TOML basic strings take the same escapes as JSON strings.
fn json_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

/// A TOML value as written inline (`3`, `"next"`, `[1, 2]`, `{ a = 1 }`).
fn value_text(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) => json_string(s),
        toml::Value::Integer(i) => i.to_string(),
        toml::Value::Float(f) if f.fract() == 0.0 && f.is_finite() => format!("{f:.1}"),
        toml::Value::Float(f) => f.to_string(),
        toml::Value::Boolean(b) => b.to_string(),
        toml::Value::Datetime(d) => d.to_string(),
        toml::Value::Array(a) => {
            format!(
                "[{}]",
                a.iter().map(value_text).collect::<Vec<_>>().join(", ")
            )
        }
        toml::Value::Table(t) => format!("{{ {} }}", pairs_text(t)),
    }
}

/// Parses `n = 3, to = "next"` (inline TOML without braces).
pub fn parse_args(text: &str) -> Result<toml::Table> {
    // The parser's own message spans lines and quotes the wrapper.
    let doc: toml::Table = toml::from_str(&format!("args = {{ {} }}", text.trim()))
        .map_err(|_| anyhow::anyhow!("arguments must look like: n = 3, to = \"next\""))?;
    Ok(doc
        .get("args")
        .and_then(toml::Value::as_table)
        .cloned()
        .unwrap_or_default())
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
    fn undo_redo_and_moves() {
        let dir = std::env::temp_dir().join(format!("ld-editor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = State::with_dir(dir.clone()).unwrap();
        let file = dir.join("profiles").join(format!("{}.toml", s.profile));
        assert!(!file.exists());
        assert!(!s.can_undo());

        s.selected = Some((Kind::Key, 5));
        s.assign("system.lock").unwrap();
        assert_eq!(s.selected_binding().unwrap().action, "system.lock");
        let first = s.binding(Kind::Key, 1).unwrap().action.clone();

        // Drag key 5 onto key 1.
        s.swap(Kind::Key, 5, 1).unwrap();
        assert_eq!(s.binding(Kind::Key, 1).unwrap().action, "system.lock");
        assert_eq!(s.binding(Kind::Key, 5).unwrap().action, first);

        s.undo().unwrap();
        assert_eq!(s.binding(Kind::Key, 5).unwrap().action, "system.lock");
        s.undo().unwrap();
        // Back to the built-in profile: the file is gone.
        assert!(!file.exists());
        assert!(!s.can_undo() && s.can_redo());
        s.redo().unwrap();
        assert_eq!(s.binding(Kind::Key, 5).unwrap().action, "system.lock");

        // Copy key 5 to key 2, then cut key 2 and paste on key 3 (a swap).
        s.selected = Some((Kind::Key, 5));
        s.copy().unwrap();
        s.selected = Some((Kind::Key, 2));
        s.paste().unwrap();
        assert_eq!(s.binding(Kind::Key, 2).unwrap().action, "system.lock");
        s.cut().unwrap();
        s.selected = Some((Kind::Key, 3));
        let third = s.binding(Kind::Key, 3).map(|b| b.action.clone());
        s.paste().unwrap();
        assert_eq!(s.binding(Kind::Key, 3).unwrap().action, "system.lock");
        assert_eq!(s.binding(Kind::Key, 2).map(|b| b.action.clone()), third);
        // A key action does not fit on a dial.
        s.selected = Some((Kind::Dial, 1));
        s.clip = Some(Clip::Copy(serde_json::json!({ "action": "system.lock" })));
        assert!(s.paste().is_err());

        // A new change after undo drops the redo steps.
        s.undo().unwrap();
        s.selected = Some((Kind::Key, 8));
        s.clear().unwrap();
        assert!(!s.can_redo());

        // Pages: add, move left, remove.
        let pages = s.current().unwrap().pages.len();
        s.add_page().unwrap();
        assert_eq!(s.at, Location::Page(pages + 1));
        s.move_page(-1).unwrap();
        assert_eq!(s.at, Location::Page(pages));
        s.remove_page().unwrap();
        assert_eq!(s.current().unwrap().pages.len(), pages);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn profiles() {
        let dir = std::env::temp_dir().join(format!("ld-editor-p-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = State::with_dir(dir.clone()).unwrap();
        let start = s.profile.clone();
        assert_eq!(s.new_id("Default"), "default-2");
        assert_eq!(s.new_id("  Gaming / OBS "), "gaming-obs");
        assert_eq!(s.new_id("!!"), "profile");

        s.create_profile("Gaming", true).unwrap();
        assert_eq!(s.profile, "gaming");
        assert_eq!(s.current().unwrap().name, "Gaming");
        let pages = s.current().unwrap().pages.len();
        assert_eq!(pages, s.loaded.profiles[&start].pages.len());
        s.rename_profile("Games").unwrap();
        s.set_match("steam", "").unwrap();
        assert_eq!(s.window_match(), ("steam".into(), String::new()));
        assert!(s.set_match("(", "").is_err());

        s.delete_profile().unwrap();
        assert!(!s.loaded.profiles.contains_key("gaming"));
        assert_eq!(s.profile, start);
        // Undo the delete: the profile and its name are back.
        s.undo().unwrap();
        assert_eq!(s.profile, "gaming");
        assert_eq!(s.current().unwrap().name, "Games");
        // Undo match, rename and creation.
        s.undo().unwrap();
        s.undo().unwrap();
        s.undo().unwrap();
        assert!(!s.loaded.profiles.contains_key("gaming"));
        assert_eq!(s.profile, start);
        s.redo().unwrap();
        assert_eq!(s.current().unwrap().name, "Gaming");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn required_params_get_a_first_value() {
        let dir = std::env::temp_dir().join(format!("ld-editor-r-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = State::with_dir(dir.clone()).unwrap();
        s.apps = vec![App {
            id: "org.example.Editor".into(),
            name: "Editor".into(),
            wm_class: None,
        }];
        let (b, folder) = s.new_binding("launcher.app").unwrap();
        assert_eq!(b["args"]["app"], "org.example.Editor");
        assert_eq!(folder, None);
        s.apps.clear();
        assert!(s.new_binding("launcher.app").is_err());
        assert_eq!(
            s.new_binding("system.lock").unwrap().0,
            serde_json::json!({ "action": "system.lock" })
        );
        // Nothing was written, so there is no directory to remove.
        assert!(!dir.exists());
    }

    #[test]
    fn icons() {
        let base = std::env::temp_dir().join(format!("ld-editor-i-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir = base.join("luneodeck");
        // Only built-in icons are set; user icons and libraries are read
        // from the real directories and not changed.
        let mut s = State::with_dir(dir.clone()).unwrap();
        let all = s.icons("");
        assert!(
            all.iter()
                .any(|i| i.name == "lock" && i.source == IconSource::Builtin)
        );
        let locks = s.icons("lock");
        assert!(!locks.is_empty() && locks.iter().all(|i| i.name.contains("lock")));
        assert!(
            s.icons("system").iter().any(|i| i.name == "lock"),
            "category matches"
        );

        s.selected = Some((Kind::Key, 5));
        s.assign("system.lock").unwrap();
        let (name, explicit, data) = s.slot_icon().unwrap();
        assert!(!explicit && !data.is_empty(), "action icon {name}");
        s.set_icon(Some("power")).unwrap();
        assert_eq!(s.selected_binding().unwrap().icon.as_deref(), Some("power"));
        assert!(s.slot_icon().unwrap().1);
        s.set_icon(None).unwrap();
        assert_eq!(s.selected_binding().unwrap().icon, None);
        assert_eq!(s.selected_binding().unwrap().action, "system.lock");
        s.undo().unwrap();
        assert_eq!(s.selected_binding().unwrap().icon.as_deref(), Some("power"));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn folder_keys_get_a_new_folder() {
        let dir = std::env::temp_dir().join(format!("ld-editor-f-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = State::with_dir(dir.clone()).unwrap();
        let before = s.current().unwrap().folders.len();
        s.selected = Some((Kind::Key, 5));
        s.assign("structure.folder").unwrap();
        let p = s.current().unwrap();
        assert_eq!(p.folders.len(), before + 1);
        assert!(p.folders["folder"].keys.is_empty());
        let b = s.selected_binding().unwrap();
        assert_eq!(State::folder_of(b), Some("folder"));
        s.selected = Some((Kind::Key, 6));
        s.assign("structure.folder").unwrap();
        assert!(s.current().unwrap().folders.contains_key("folder-2"));
        // One undo removes key and folder together.
        s.undo().unwrap();
        assert!(!s.current().unwrap().folders.contains_key("folder-2"));
        assert!(s.current().unwrap().folders.contains_key("folder"));
        s.open_folder("folder").unwrap();
        s.rename_folder("tools").unwrap();
        assert_eq!(s.at, Location::Folder("tools".into()));
        s.close_folder();
        let b = s.binding(Kind::Key, 5).unwrap();
        assert_eq!(State::folder_of(b), Some("tools"));
        s.open_folder("tools").unwrap();
        s.remove_folder().unwrap();
        assert_eq!(s.at, Location::Page(1));
        assert!(s.binding(Kind::Key, 5).is_none());
        assert!(!s.current().unwrap().folders.contains_key("tools"));
        s.undo().unwrap();
        assert!(s.current().unwrap().folders.contains_key("tools"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn nested_lists() {
        use luneodeck_core::compound::MULTI_ACTION;
        let dir = std::env::temp_dir().join(format!("ld-editor-n-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = State::with_dir(dir.clone()).unwrap();
        s.selected = Some((Kind::Key, 5));
        s.assign(MULTI_ACTION).unwrap();
        let (name, list) = s.nested().unwrap();
        assert_eq!((name.as_str(), list.len()), ("steps", 1));
        let step = s.nested_action("window.workspace").unwrap();
        s.edit_nested(|l| {
            l.push(step);
            Ok(())
        })
        .unwrap();
        s.edit_nested(|l| {
            set_field(
                &mut l[1],
                "args",
                Some(toml::Value::Table(parse_args("n = 3")?)),
            )?;
            l.swap(0, 1);
            Ok(())
        })
        .unwrap();
        let (_, list) = s.nested().unwrap();
        assert_eq!(list[0]["action"].as_str(), Some("window.workspace"));
        assert_eq!(args_text(&list[0]), "n = 3");
        assert_eq!(list[1]["delay_ms"].as_integer(), Some(0));
        // Invalid lists are refused and change nothing.
        assert!(
            s.edit_nested(|l| {
                l[1] = toml::Value::Table(parse_args("delay_ms = 99999")?);
                Ok(())
            })
            .is_err()
        );
        assert!(s.nested_action("structure.folder").is_err());

        s.selected = Some((Kind::Key, 6));
        s.assign(TOGGLE_ACTION).unwrap();
        assert_eq!(s.nested().unwrap().1.len(), 2);
        assert!(
            s.edit_nested(|l| {
                l.pop();
                Ok(())
            })
            .is_err(),
            "a toggle needs two states"
        );
        assert!(parse_args("n = ").is_err());
        let round =
            parse_args(r#"to = "a \"b\"", n = 2, x = 1.5, l = [1, 2], t = { k = true }"#).unwrap();
        let text = args_text(&toml::Value::Table(toml::Table::from_iter([(
            "args".to_owned(),
            toml::Value::Table(round.clone()),
        )])));
        assert_eq!(parse_args(&text).unwrap(), round, "{text}");
        assert_eq!(parse_args("").unwrap().len(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn arrows() {
        // Stream Deck +: 4 × 2 keys, 4 dials.
        let s = |from, dx, dy| step(Some(from), dx, dy, 4, 8, 4);
        assert_eq!(step(None, 1, 0, 4, 8, 4), (Kind::Key, 1));
        assert_eq!(s((Kind::Key, 1), 1, 0), (Kind::Key, 2));
        assert_eq!(s((Kind::Key, 4), 1, 0), (Kind::Key, 4));
        assert_eq!(s((Kind::Key, 2), 0, 1), (Kind::Key, 6));
        assert_eq!(s((Kind::Key, 6), 0, 1), (Kind::Dial, 2));
        assert_eq!(s((Kind::Dial, 2), 0, -1), (Kind::Key, 6));
        assert_eq!(s((Kind::Dial, 4), 1, 0), (Kind::Dial, 4));
        assert_eq!(s((Kind::Dial, 1), 0, 1), (Kind::Dial, 1));
        // Mini: 3 × 2, no dials.
        assert_eq!(step(Some((Kind::Key, 5)), 0, 1, 3, 6, 0), (Kind::Key, 5));
        // + XL: 9 × 4 keys, 6 dials.
        assert_eq!(step(Some((Kind::Key, 36)), 0, 1, 9, 36, 6), (Kind::Dial, 6));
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
