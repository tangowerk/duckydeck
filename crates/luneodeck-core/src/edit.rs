//! Editor writes: changes single slots of a profile file with `toml_edit`,
//! so comments and formatting survive. Every result is parsed before it is
//! written; the daemon picks the file up through its live reload.

use std::path::{Path, PathBuf};

use toml_edit::{Array, ArrayOfTables, DocumentMut, InlineTable, Item, Table, Value};

use crate::catalog::Catalog;
use crate::check;
use crate::config::{self, Loaded, Profile};
use crate::model::Model;

#[derive(Debug, thiserror::Error)]
pub enum EditError {
    #[error("{0}")]
    Invalid(String),
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error(transparent)]
    Config(#[from] config::ConfigError),
}

fn invalid(msg: impl Into<String>) -> EditError {
    EditError::Invalid(msg.into())
}

/// A page (1-based) or folder of a profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    Page(usize),
    Folder(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Key,
    Dial,
}

/// One key or dial (1-based `index`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotRef {
    pub at: Location,
    pub kind: Kind,
    pub index: usize,
}

/// Sets a slot to `binding` (`{action, args?, label?, icon?}` as JSON), or
/// empties it with `None`.
pub fn set(
    src: &str,
    slot: &SlotRef,
    binding: Option<&serde_json::Value>,
) -> Result<String, EditError> {
    let mut doc = parse(src)?;
    let value = match binding {
        Some(b) => Value::InlineTable(binding_table(b)?),
        None => Value::InlineTable(InlineTable::new()),
    };
    put(&mut doc, slot, value)?;
    trim(&mut doc, slot)?;
    finish(doc)
}

/// Exchanges two slots, also across pages and folders (drag and drop).
pub fn swap(src: &str, a: &SlotRef, b: &SlotRef) -> Result<String, EditError> {
    if a.kind != b.kind {
        return Err(invalid("keys and dials cannot be swapped"));
    }
    let mut doc = parse(src)?;
    let va = take(&mut doc, a)?;
    let vb = take(&mut doc, b)?;
    // Trim only after both: the later slot may be the last one, and must
    // keep its place (and line) while empty in between.
    put(&mut doc, a, vb)?;
    put(&mut doc, b, va)?;
    trim(&mut doc, a)?;
    trim(&mut doc, b)?;
    finish(doc)
}

/// Appends an empty page.
pub fn page_add(src: &str) -> Result<String, EditError> {
    let mut doc = parse(src)?;
    let pages = pages(&mut doc)?;
    // Right after the last page, not after the folders.
    let mut page = Table::new();
    page.set_position(pages.iter().filter_map(Table::position).max());
    pages.push(page);
    finish(doc)
}

/// Adds an empty folder `name` (letters, digits, `-` and `_`); its keys
/// are set like those of a page.
pub fn folder_add(src: &str, name: &str) -> Result<String, EditError> {
    check_folder_name(name)?;
    let mut doc = parse(src)?;
    let folders = doc.entry("folders").or_insert_with(|| {
        let mut t = Table::new();
        t.set_implicit(true);
        Item::Table(t)
    });
    let Some(folders) = folders.as_table_mut() else {
        return Err(invalid("`folders` must be a table"));
    };
    if folders.contains_key(name) {
        return Err(invalid(format!("folder {name:?} already exists")));
    }
    let mut folder = Table::new();
    folder.insert("keys", toml_edit::value(Array::new()));
    folders.insert(name, Item::Table(folder));
    finish(doc)
}

/// Renames folder `from` to `to`; keys that open it follow, also inside
/// compound actions.
pub fn folder_rename(src: &str, from: &str, to: &str) -> Result<String, EditError> {
    check_folder_name(to)?;
    let mut doc = parse(src)?;
    let folders = folders(&mut doc)?;
    if from == to {
        return finish(doc);
    }
    if folders.contains_key(to) {
        return Err(invalid(format!("folder {to:?} already exists")));
    }
    // The table keeps its position, so the file order stays.
    let item = folders
        .remove(from)
        .ok_or_else(|| invalid(format!("unknown folder {from:?}")))?;
    folders.insert(to, item);
    for_each_slot(&mut doc, &mut |v| {
        relink(v, from, Some(to));
        false
    });
    finish(doc)
}

/// Removes folder `name`; keys that open it are emptied.
pub fn folder_remove(src: &str, name: &str) -> Result<String, EditError> {
    let mut doc = parse(src)?;
    let folders = folders(&mut doc)?;
    if folders.remove(name).is_none() {
        return Err(invalid(format!("unknown folder {name:?}")));
    }
    if folders.is_empty() {
        doc.remove("folders");
    }
    for_each_slot(&mut doc, &mut |v| relink(v, name, None));
    trim_all(&mut doc);
    finish(doc)
}

fn check_folder_name(name: &str) -> Result<(), EditError> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if valid {
        Ok(())
    } else {
        Err(invalid(format!(
            "invalid folder name {name:?} (use letters, digits, - and _)"
        )))
    }
}

fn folders(doc: &mut DocumentMut) -> Result<&mut Table, EditError> {
    doc.get_mut("folders")
        .and_then(Item::as_table_mut)
        .ok_or_else(|| invalid("profile has no folders"))
}

/// Calls `f` on every top-level slot value of all pages and folders; a slot
/// for which it returns true is emptied.
fn for_each_slot(doc: &mut DocumentMut, f: &mut dyn FnMut(&mut Value) -> bool) {
    let mut visit = |t: &mut Table| {
        for name in ["keys", "dials"] {
            if let Some(arr) = t.get_mut(name).and_then(Item::as_array_mut) {
                for v in arr.iter_mut() {
                    if f(v) {
                        let decor = v.decor().clone();
                        *v = Value::InlineTable(InlineTable::new());
                        *v.decor_mut() = decor;
                    }
                }
            }
        }
    };
    if let Some(pages) = doc.get_mut("pages").and_then(Item::as_array_of_tables_mut) {
        pages.iter_mut().for_each(&mut visit);
    }
    if let Some(folders) = doc.get_mut("folders").and_then(Item::as_table_mut) {
        for (_, item) in folders.iter_mut() {
            if let Some(t) = item.as_table_mut() {
                visit(t);
            }
        }
    }
}

/// Points folder actions on `from` inside `v` to `to`. Without `to`,
/// returns whether `v` itself opens `from` (nested ones are left alone:
/// the parse in `finish` refuses what stays broken).
fn relink(v: &mut Value, from: &str, to: Option<&str>) -> bool {
    match v {
        Value::InlineTable(t) => {
            let opens = t.get("action").and_then(Value::as_str) == Some(config::FOLDER_ACTION)
                && t.get("args")
                    .and_then(Value::as_inline_table)
                    .and_then(|a| a.get("folder"))
                    .and_then(Value::as_str)
                    == Some(from);
            if opens {
                let Some(to) = to else { return true };
                if let Some(Value::InlineTable(args)) = t.get_mut("args") {
                    let decor = args.get("folder").map(|f| f.decor().clone());
                    let mut name = Value::from(to);
                    if let Some(d) = decor {
                        *name.decor_mut() = d;
                    }
                    args.insert("folder", name);
                }
            }
            for (_, x) in t.iter_mut() {
                relink(x, from, to);
            }
            false
        }
        Value::Array(a) => {
            for x in a.iter_mut() {
                relink(x, from, to);
            }
            false
        }
        _ => false,
    }
}

/// Drops trailing empty slots everywhere.
fn trim_all(doc: &mut DocumentMut) {
    let trim = |t: &mut Table| {
        for name in ["keys", "dials"] {
            if let Some(arr) = t.get_mut(name).and_then(Item::as_array_mut) {
                while !arr.is_empty() && arr.get(arr.len() - 1).is_some_and(is_empty) {
                    arr.remove(arr.len() - 1);
                }
            }
        }
    };
    if let Some(pages) = doc.get_mut("pages").and_then(Item::as_array_of_tables_mut) {
        pages.iter_mut().for_each(trim);
    }
    if let Some(folders) = doc.get_mut("folders").and_then(Item::as_table_mut) {
        for (_, item) in folders.iter_mut() {
            if let Some(t) = item.as_table_mut() {
                trim(t);
            }
        }
    }
}

/// Removes page `n` (1-based); the last remaining page stays.
pub fn page_remove(src: &str, n: usize) -> Result<String, EditError> {
    let mut doc = parse(src)?;
    let pages = pages(&mut doc)?;
    let i = page_index(pages, n)?;
    if pages.len() == 1 {
        return Err(invalid("a profile needs at least one page"));
    }
    pages.remove(i);
    finish(doc)
}

/// Moves page `from` to position `to` (both 1-based).
pub fn page_move(src: &str, from: usize, to: usize) -> Result<String, EditError> {
    let mut doc = parse(src)?;
    let pages = pages(&mut doc)?;
    let (a, b) = (page_index(pages, from)?, page_index(pages, to)?);
    // The file order follows the tables' positions, so they move along.
    let mut positions: Vec<_> = pages.iter().map(Table::position).collect();
    positions.sort();
    let page = pages.remove(a);
    pages.insert(b, page);
    for (t, pos) in pages.iter_mut().zip(positions) {
        t.set_position(pos);
    }
    finish(doc)
}

/// Sets the display name.
pub fn set_name(src: &str, name: &str) -> Result<String, EditError> {
    if name.trim().is_empty() {
        return Err(invalid("name must not be empty"));
    }
    let mut doc = parse(src)?;
    match doc.get_mut("name").and_then(Item::as_value_mut) {
        Some(v) => {
            let decor = v.decor().clone();
            *v = Value::from(name);
            *v.decor_mut() = decor;
        }
        None => {
            doc.insert("name", toml_edit::value(name));
        }
    }
    finish(doc)
}

/// Which window property a `match` regex tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchField {
    Class,
    Title,
}

/// Sets the class or title regex for the automatic switch; empty removes it
/// (the other one is kept).
pub fn set_match(src: &str, field: MatchField, regex: &str) -> Result<String, EditError> {
    let key = match field {
        MatchField::Class => "class",
        MatchField::Title => "title",
    };
    if !regex.is_empty() {
        regex_lite::Regex::new(regex).map_err(|e| invalid(format!("invalid regex: {e}")))?;
    }
    let mut doc = parse(src)?;
    let table = doc
        .entry("match")
        .or_insert_with(|| Item::Value(Value::InlineTable(InlineTable::new())));
    let Some(t) = table.as_table_like_mut() else {
        return Err(invalid("`match` must be a table"));
    };
    if regex.is_empty() {
        t.remove(key);
    } else {
        t.insert(key, toml_edit::value(regex));
    }
    if t.is_empty() {
        doc.remove("match");
    }
    finish(doc)
}

/// Creates profile `id` named `name`, empty for `device` or as a copy of
/// profile `from` (keeping its device).
pub fn create(
    dir: &Path,
    id: &str,
    name: &str,
    from: Option<&str>,
    device: Model,
) -> Result<PathBuf, EditError> {
    check_id(id)?;
    if name.trim().is_empty() {
        return Err(invalid("name must not be empty"));
    }
    let path = profile_path(dir, id);
    if config::builtin(id).is_some() || path.exists() {
        return Err(invalid(format!("profile {id:?} already exists")));
    }
    let src = match from {
        Some(f) => {
            let doc = parse(&read(dir, f)?)?;
            let mut doc = parse(&set_name(&doc.to_string(), name)?)?;
            // Two profiles for the same windows would only shadow each other.
            doc.remove("match");
            doc.to_string()
        }
        None if device == Model::default() => set_name("[[pages]]\n", name)?,
        None => set_name(
            &format!("device = \"{}\"\n\n[[pages]]\n", device.id()),
            name,
        )?,
    };
    Profile::parse(&src, &path)?;
    write(&path, &src)?;
    Ok(path)
}

/// Writes `src` as the whole file of profile `id`, creating it if needed:
/// the editor's undo for removing a page or deleting a profile.
pub fn restore(dir: &Path, id: &str, src: &str) -> Result<PathBuf, EditError> {
    check_id(id)?;
    let path = profile_path(dir, id);
    Profile::parse(src, &path)?;
    write(&path, src)?;
    Ok(path)
}

/// Deletes profile `id`. The default profile cannot go away: deleting it
/// resets it to the built-in one. Profiles still in use are refused.
pub fn delete(dir: &Path, id: &str) -> Result<(), EditError> {
    let loaded = Loaded::load(dir)?;
    if !loaded.profiles.contains_key(id) {
        return Err(invalid(format!("unknown profile {id:?}")));
    }
    if config::builtin(id).is_none() {
        if loaded.config.profile == id {
            return Err(invalid(format!(
                "profile {id:?} is the fallback profile in config.toml"
            )));
        }
        let users: Vec<_> = loaded
            .profiles
            .iter()
            .filter(|(other, p)| *other != id && links_to(p, id))
            .map(|(_, p)| p.name.clone())
            .collect();
        if !users.is_empty() {
            return Err(invalid(format!(
                "profile {id:?} is used by: {}",
                users.join(", ")
            )));
        }
    }
    let path = profile_path(dir, id);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(EditError::Io { path, source }),
    }
}

/// Whether a `structure.profile` slot of `p` switches to `id`.
fn links_to(p: &Profile, id: &str) -> bool {
    p.pages
        .iter()
        .chain(p.folders.values())
        .flat_map(|pg| pg.keys.iter().chain(&pg.dials))
        .filter_map(|s| s.0.as_ref())
        .any(|b| {
            b.action == "structure.profile"
                && b.args.get("profile").and_then(|v| v.as_str()) == Some(id)
        })
}

/// Profile ids are file stems: lowercase letters, digits, `-` and `_`.
fn check_id(id: &str) -> Result<(), EditError> {
    let ok = !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if ok {
        Ok(())
    } else {
        Err(invalid("profile id may only contain a-z, 0-9, - and _"))
    }
}

fn profile_path(dir: &Path, id: &str) -> PathBuf {
    dir.join("profiles").join(format!("{id}.toml"))
}

/// The profile file, or the built-in default profile without one.
fn read(dir: &Path, id: &str) -> Result<String, EditError> {
    let path = profile_path(dir, id);
    match std::fs::read_to_string(&path) {
        Ok(s) => Ok(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => config::builtin(id)
            .map(str::to_owned)
            .ok_or_else(|| invalid(format!("unknown profile {id:?}"))),
        Err(source) => Err(EditError::Io { path, source }),
    }
}

fn write(path: &Path, content: &str) -> Result<(), EditError> {
    let io = |path: &Path| {
        let path = path.to_owned();
        move |source| EditError::Io { path, source }
    };
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(io(dir))?;
    // Same directory, so the rename is atomic and the watcher sees one change.
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("profile");
    let tmp = dir.join(format!(".{name}.tmp"));
    std::fs::write(&tmp, content).map_err(io(&tmp))?;
    std::fs::rename(&tmp, path).map_err(io(path))
}

/// Applies `change` to the file of profile `id` in config dir `dir`. The
/// built-in default profile gets its own file on the first edit. A change
/// that adds problems (unknown action, missing argument, …) is refused;
/// problems the file already had do not block it.
pub fn apply(
    dir: &Path,
    id: &str,
    catalog: &Catalog,
    change: impl FnOnce(&str) -> Result<String, EditError>,
) -> Result<PathBuf, EditError> {
    let path = profile_path(dir, id);
    let src = read(dir, id)?;
    let out = change(&src)?;
    let after = Profile::parse(&out, &path)?;
    let added = added_problems(dir, id, Profile::parse(&src, &path).ok(), after, catalog);
    if !added.is_empty() {
        return Err(invalid(added.join("\n")));
    }
    write(&path, &out)?;
    Ok(path)
}

/// Problems with `after` in place of `before` that were not there before.
fn added_problems(
    dir: &Path,
    id: &str,
    before: Option<Profile>,
    after: Profile,
    catalog: &Catalog,
) -> Vec<String> {
    // Other profiles matter for `structure.profile`; a broken config only
    // loses that part of the check.
    let mut loaded = Loaded::load(dir).unwrap_or_else(|_| Loaded {
        config: Default::default(),
        profiles: Default::default(),
    });
    let old = match before {
        Some(p) => {
            loaded.profiles.insert(id.to_owned(), p);
            check::problems(&loaded, catalog)
        }
        None => Vec::new(),
    };
    loaded.profiles.insert(id.to_owned(), after);
    check::problems(&loaded, catalog)
        .into_iter()
        .filter(|p| !old.contains(p))
        .collect()
}

fn parse(src: &str) -> Result<DocumentMut, EditError> {
    src.parse::<DocumentMut>()
        .map_err(|e| invalid(format!("profile is not valid TOML: {e}")))
}

fn pages(doc: &mut DocumentMut) -> Result<&mut ArrayOfTables, EditError> {
    doc.get_mut("pages")
        .and_then(Item::as_array_of_tables_mut)
        .ok_or_else(|| invalid("profile has no [[pages]]"))
}

fn page_index(pages: &ArrayOfTables, n: usize) -> Result<usize, EditError> {
    n.checked_sub(1)
        .filter(|i| *i < pages.len())
        .ok_or_else(|| invalid(format!("page must be 1-{}", pages.len())))
}

fn finish(doc: DocumentMut) -> Result<String, EditError> {
    let out = doc.to_string();
    Profile::parse(&out, Path::new("profile"))?;
    Ok(out)
}

/// The `keys`/`dials` array of a page or folder, created when missing.
fn slots<'a>(doc: &'a mut DocumentMut, slot: &SlotRef) -> Result<&'a mut Array, EditError> {
    let model = doc
        .get("device")
        .and_then(Item::as_str)
        .and_then(Model::from_id)
        .unwrap_or_default();
    let max = match slot.kind {
        Kind::Key => model.keys(),
        Kind::Dial => model.dials(),
    };
    if slot.index == 0 || slot.index > max {
        return Err(invalid(format!("slot must be 1-{max}")));
    }
    let table: &mut Table = match &slot.at {
        Location::Page(n) => {
            let pages = doc
                .get_mut("pages")
                .and_then(Item::as_array_of_tables_mut)
                .ok_or_else(|| invalid("profile has no [[pages]]"))?;
            let count = pages.len();
            n.checked_sub(1)
                .and_then(|i| pages.get_mut(i))
                .ok_or_else(|| invalid(format!("page must be 1-{count}")))?
        }
        Location::Folder(f) => doc
            .get_mut("folders")
            .and_then(|t| t.get_mut(f))
            .and_then(Item::as_table_mut)
            .ok_or_else(|| invalid(format!("unknown folder {f:?}")))?,
    };
    let name = match slot.kind {
        Kind::Key => "keys",
        Kind::Dial => "dials",
    };
    let item = table
        .entry(name)
        .or_insert_with(|| Item::Value(Value::Array(Array::new())));
    item.as_array_mut()
        .ok_or_else(|| invalid(format!("`{name}` must be an inline array")))
}

/// Removes a slot's value, leaving `{}` in its place.
fn take(doc: &mut DocumentMut, slot: &SlotRef) -> Result<Value, EditError> {
    let arr = slots(doc, slot)?;
    let i = slot.index - 1;
    if i >= arr.len() {
        return Ok(Value::InlineTable(InlineTable::new()));
    }
    let empty = Value::InlineTable(InlineTable::new());
    Ok(arr.replace(i, empty))
}

fn put(doc: &mut DocumentMut, slot: &SlotRef, mut value: Value) -> Result<(), EditError> {
    let arr = slots(doc, slot)?;
    let i = slot.index - 1;
    // New slots of a list written one per line go on their own lines too.
    let line = arr.iter().last().map(|v| v.decor().clone()).filter(|d| {
        d.prefix()
            .and_then(|p| p.as_str())
            .is_some_and(|p| p.contains('\n'))
    });
    while arr.len() <= i {
        arr.push(InlineTable::new());
        if let (Some(d), Some(v)) = (&line, arr.iter_mut().last()) {
            *v.decor_mut() = d.clone();
        }
    }
    // Keep the position's whitespace (one slot per line stays that way).
    let decor = arr.get(i).map(|v| v.decor().clone());
    if let Some(d) = decor {
        *value.decor_mut() = d;
    }
    arr.replace(i, value);
    Ok(())
}

/// Drops trailing empty slots of the slot's list; they carry no
/// information.
fn trim(doc: &mut DocumentMut, slot: &SlotRef) -> Result<(), EditError> {
    let arr = slots(doc, slot)?;
    while !arr.is_empty() && arr.get(arr.len() - 1).is_some_and(is_empty) {
        arr.remove(arr.len() - 1);
    }
    Ok(())
}

fn is_empty(v: &Value) -> bool {
    v.as_inline_table().is_some_and(InlineTable::is_empty)
}

fn binding_table(b: &serde_json::Value) -> Result<InlineTable, EditError> {
    let obj = b
        .as_object()
        .ok_or_else(|| invalid("binding must be a JSON object"))?;
    let mut t = InlineTable::new();
    for key in ["action", "args", "label", "icon"] {
        match obj.get(key) {
            None | Some(serde_json::Value::Null) => {}
            Some(serde_json::Value::Object(o)) if key == "args" && o.is_empty() => {}
            Some(serde_json::Value::String(s))
                if key != "action" && key != "args" && s.is_empty() => {}
            Some(v) => {
                t.insert(key, json_value(v)?);
            }
        }
    }
    if let Some(k) = obj
        .keys()
        .find(|k| !["action", "args", "label", "icon"].contains(&k.as_str()))
    {
        return Err(invalid(format!("unknown binding field {k:?}")));
    }
    if !t.contains_key("action") {
        return Err(invalid("binding needs an action"));
    }
    Ok(t)
}

fn json_value(v: &serde_json::Value) -> Result<Value, EditError> {
    Ok(match v {
        serde_json::Value::Bool(b) => Value::from(*b),
        serde_json::Value::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => Value::from(i),
            (None, Some(f)) => Value::from(f),
            _ => return Err(invalid(format!("number out of range: {n}"))),
        },
        serde_json::Value::String(s) => Value::from(s.as_str()),
        serde_json::Value::Array(a) => {
            let mut arr = Array::new();
            for x in a {
                arr.push(json_value(x)?);
            }
            Value::Array(arr)
        }
        serde_json::Value::Object(o) => {
            let mut t = InlineTable::new();
            for (k, x) in o {
                t.insert(k, json_value(x)?);
            }
            Value::InlineTable(t)
        }
        serde_json::Value::Null => return Err(invalid("null is not a TOML value")),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const SRC: &str = r#"# My profile
name = "Dev"

[[pages]]
# Top row
keys = [
  { action = "system.lock" },   # lock it
  {},
  { action = "launcher.terminal" },
]
dials = [{ action = "media.volume" }]

[[pages]]
keys = [{ action = "system.suspend" }]

[folders.tools]
keys = [{ action = "capture.qr" }]
"#;

    fn key(at: Location, index: usize) -> SlotRef {
        SlotRef {
            at,
            kind: Kind::Key,
            index,
        }
    }

    #[test]
    fn set_keeps_comments_and_layout() {
        let out = set(
            SRC,
            &key(Location::Page(1), 2),
            Some(&json!({ "action": "capture.screenshot", "args": { "mode": "region" }, "label": "" })),
        )
        .unwrap();
        insta::assert_snapshot!(out);
    }

    #[test]
    fn set_pads_and_clear_trims() {
        let out = set(
            SRC,
            &key(Location::Page(2), 4),
            Some(&json!({ "action": "system.lock" })),
        )
        .unwrap();
        assert!(
            out.contains(
                r#"keys = [{ action = "system.suspend" }, {}, {}, { action = "system.lock" }]"#
            ),
            "{out}"
        );
        let back = set(&out, &key(Location::Page(2), 4), None).unwrap();
        assert!(
            back.contains(r#"keys = [{ action = "system.suspend" }]"#),
            "{back}"
        );
    }

    #[test]
    fn folders_are_added_empty_at_the_end() {
        let src = "name = \"T\"\n\n[[pages]]\nkeys = [{ action = \"system.lock\" }]\n";
        let out = folder_add(src, "tools").unwrap();
        let p = Profile::parse(&out, Path::new("p")).unwrap();
        assert!(p.folders["tools"].keys.is_empty());
        assert!(out.find("[[pages]]") < out.find("[folders.tools]"), "{out}");
        let out = folder_add(&out, "media_2").unwrap();
        assert!(
            out.find("[folders.tools]") < out.find("[folders.media_2]"),
            "{out}"
        );
        assert!(folder_add(&out, "tools").is_err());
        assert!(folder_add(src, "two words").is_err());
        assert!(folder_add(src, "").is_err());
    }

    #[test]
    fn folder_rename_follows_links_and_keeps_order() {
        let src = r#"name = "T"

[[pages]]
keys = [
  { action = "structure.folder", args = { folder = "media" }, label = "M" },
  { action = "system.lock" },
]

[folders.media]
keys = [{ action = "structure.folder", args = { folder = "media" } }]

[folders.tools]
keys = [{ action = "capture.qr" }]
"#;
        let out = folder_rename(src, "media", "music").unwrap();
        let p = Profile::parse(&out, Path::new("p")).unwrap();
        assert!(p.folders.contains_key("music") && !p.folders.contains_key("media"));
        assert!(
            out.contains(
                r#"{ action = "structure.folder", args = { folder = "music" }, label = "M" },"#
            ),
            "{out}"
        );
        assert!(
            out.find("[folders.music]") < out.find("[folders.tools]"),
            "{out}"
        );
        assert!(folder_rename(src, "media", "tools").is_err());
        assert!(folder_rename(src, "nope", "x").is_err());
        assert!(folder_rename(src, "media", "bad name").is_err());
        assert_eq!(folder_rename(src, "media", "media").unwrap(), src);
    }

    #[test]
    fn folder_remove_empties_links() {
        let src = r#"name = "T"

[[pages]]
keys = [{ action = "system.lock" }, { action = "structure.folder", args = { folder = "tools" } }]

[folders.tools]
keys = [{ action = "capture.qr" }]
"#;
        let out = folder_remove(src, "tools").unwrap();
        let p = Profile::parse(&out, Path::new("p")).unwrap();
        assert!(p.folders.is_empty());
        assert!(
            out.contains(r#"keys = [{ action = "system.lock" }]"#),
            "{out}"
        );
        assert!(!out.contains("folders"), "{out}");
        assert!(folder_remove(src, "nope").is_err());
    }

    #[test]
    fn swap_across_folder_and_page() {
        let out = swap(
            SRC,
            &key(Location::Page(1), 1),
            &key(Location::Folder("tools".into()), 1),
        )
        .unwrap();
        let p = Profile::parse(&out, Path::new("t")).unwrap();
        assert_eq!(p.pages[0].keys[0].0.as_ref().unwrap().action, "capture.qr");
        assert_eq!(
            p.folders["tools"].keys[0].0.as_ref().unwrap().action,
            "system.lock"
        );
        assert!(out.contains("# lock it"), "{out}");
    }

    #[test]
    fn padding_a_list_one_per_line_keeps_lines() {
        let out = set(
            SRC,
            &key(Location::Page(1), 5),
            Some(&json!({ "action": "system.suspend" })),
        )
        .unwrap();
        assert!(
            out.contains(
                "  { action = \"launcher.terminal\" },\n  {},\n  { action = \"system.suspend\" },\n]"
            ),
            "{out}"
        );
    }

    #[test]
    fn swap_with_the_last_slot_keeps_lines() {
        let out = swap(SRC, &key(Location::Page(1), 1), &key(Location::Page(1), 3)).unwrap();
        assert!(
            out.contains(
                "keys = [\n  { action = \"launcher.terminal\" },   # lock it\n  {},\n  { action = \"system.lock\" },\n]"
            ),
            "{out}"
        );
    }

    #[test]
    fn creates_dials_and_rejects_bad_input() {
        let dial = SlotRef {
            at: Location::Page(2),
            kind: Kind::Dial,
            index: 1,
        };
        let out = set(SRC, &dial, Some(&json!({ "action": "media.mic" }))).unwrap();
        assert!(
            out.contains(r#"dials = [{ action = "media.mic" }]"#),
            "{out}"
        );
        assert!(set(SRC, &key(Location::Page(3), 1), None).is_err());
        assert!(set(SRC, &key(Location::Page(1), 9), None).is_err());
        let xl = format!("device = \"plus_xl\"\n{SRC}");
        let qr = json!({ "action": "capture.qr" });
        assert!(set(&xl, &key(Location::Page(1), 36), Some(&qr)).is_ok());
        assert!(set(&xl, &key(Location::Page(1), 37), Some(&qr)).is_err());
        assert!(set(SRC, &key(Location::Folder("x".into()), 1), None).is_err());
        assert!(
            set(
                SRC,
                &key(Location::Page(1), 1),
                Some(&json!({ "label": "x" }))
            )
            .is_err()
        );
        assert!(
            set(
                SRC,
                &key(Location::Page(1), 1),
                Some(&json!({ "action": "a", "nope": 1 }))
            )
            .is_err()
        );
        assert!(swap(SRC, &key(Location::Page(1), 1), &dial).is_err());
    }

    #[test]
    fn apply_copies_the_default_profile_and_writes_atomically() {
        let dir = std::env::temp_dir().join(format!("luneodeck-edit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let catalog = Catalog::builtin().unwrap();
        let path = apply(&dir, config::DEFAULT_PROFILE_ID, &catalog, |src| {
            set(
                src,
                &key(Location::Page(1), 1),
                Some(&json!({ "action": "system.lock" })),
            )
        })
        .unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("system.lock"));
        assert_eq!(std::fs::read_dir(dir.join("profiles")).unwrap().count(), 1);
        assert!(apply(&dir, "missing", &catalog, |s| Ok(s.to_owned())).is_err());
        let unknown = apply(&dir, config::DEFAULT_PROFILE_ID, &catalog, |src| {
            set(
                src,
                &key(Location::Page(1), 2),
                Some(&json!({ "action": "nope" })),
            )
        });
        assert!(unknown.unwrap_err().to_string().contains("unknown action"));
        // A change that breaks the profile is not written.
        let err = apply(&dir, config::DEFAULT_PROFILE_ID, &catalog, |_| {
            Ok("name = 1".into())
        });
        assert!(err.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), written);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pages_add_move_remove() {
        let out = page_add(SRC).unwrap();
        let p = Profile::parse(&out, Path::new("t")).unwrap();
        assert_eq!(p.pages.len(), 3);
        assert!(out.rfind("[[pages]]") < out.find("[folders"), "{out}");
        let moved = page_move(SRC, 2, 1).unwrap();
        let p = Profile::parse(&moved, Path::new("t")).unwrap();
        assert_eq!(
            p.pages[0].keys[0].0.as_ref().unwrap().action,
            "system.suspend"
        );
        assert!(
            moved.find("system.suspend") < moved.find("# Top row"),
            "{moved}"
        );
        assert!(moved.rfind("[[pages]]") < moved.find("[folders"), "{moved}");
        let removed = page_remove(SRC, 1).unwrap();
        let p = Profile::parse(&removed, Path::new("t")).unwrap();
        assert_eq!(p.pages.len(), 1);
        assert!(page_remove(&removed, 1).is_err());
        assert!(page_move(SRC, 1, 3).is_err());
    }

    #[test]
    fn name_and_match() {
        let out = set_name(SRC, "Code").unwrap();
        assert!(out.starts_with("# My profile\nname = \"Code\"\n"), "{out}");
        assert!(set_name(SRC, " ").is_err());
        let out = set_match(SRC, MatchField::Class, "^code$").unwrap();
        let out = set_match(&out, MatchField::Title, "Claude").unwrap();
        let p = Profile::parse(&out, Path::new("t")).unwrap();
        assert_eq!(p.matcher.unwrap().title.as_deref(), Some("Claude"));
        let out = set_match(&out, MatchField::Title, "").unwrap();
        let p = Profile::parse(&out, Path::new("t")).unwrap();
        assert_eq!(p.matcher.unwrap().class.as_deref(), Some("^code$"));
        let back = set_match(&out, MatchField::Class, "").unwrap();
        assert!(!back.contains("match"), "{back}");
        assert!(set_match(SRC, MatchField::Title, "(").is_err());
    }

    #[test]
    fn create_and_delete_profiles() {
        let dir = std::env::temp_dir().join(format!("luneodeck-profiles-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let plus = Model::Plus;
        create(&dir, "dev", "Dev", None, plus).unwrap();
        create(&dir, "dev2", "Dev 2", Some("default"), plus).unwrap();
        create(&dir, "big", "Big", None, Model::PlusXl).unwrap();
        create(&dir, "big2", "Big 2", Some("default-plus-xl"), plus).unwrap();
        assert!(create(&dir, "dev", "x", None, plus).is_err());
        assert!(create(&dir, "default", "x", None, plus).is_err());
        assert!(create(&dir, "default-plus-xl", "x", None, plus).is_err());
        assert!(create(&dir, "Bad Id", "x", None, plus).is_err());
        assert!(create(&dir, "dev3", " ", None, plus).is_err());
        let loaded = Loaded::load(&dir).unwrap();
        assert_eq!(loaded.profiles["big"].device, Model::PlusXl);
        assert_eq!(loaded.profiles["big2"].device, Model::PlusXl);
        assert_eq!(loaded.profiles["dev"].name, "Dev");
        assert_eq!(loaded.profiles["dev2"].name, "Dev 2");
        assert_eq!(
            loaded.profiles["dev2"].pages,
            loaded.profiles["default"].pages
        );
        let catalog = Catalog::builtin().unwrap();
        apply(&dir, "dev2", &catalog, |src| {
            set(
                src,
                &key(Location::Page(1), 1),
                Some(&json!({ "action": "structure.profile", "args": { "profile": "dev" } })),
            )
        })
        .unwrap();
        assert!(
            delete(&dir, "dev")
                .unwrap_err()
                .to_string()
                .contains("used by")
        );
        let saved = std::fs::read_to_string(profile_path(&dir, "dev2")).unwrap();
        delete(&dir, "dev2").unwrap();
        restore(&dir, "dev2", &saved).unwrap();
        assert_eq!(Loaded::load(&dir).unwrap().profiles["dev2"].name, "Dev 2");
        assert!(restore(&dir, "dev2", "pages = 3").is_err());
        delete(&dir, "dev2").unwrap();
        delete(&dir, "dev").unwrap();
        assert!(delete(&dir, "dev").is_err());
        // The default profile is only reset.
        delete(&dir, config::DEFAULT_PROFILE_ID).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
