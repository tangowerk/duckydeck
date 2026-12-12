//! luneodeck-editor: the graphical profile editor. Works on the profile
//! files directly (through `luneodeck_core::edit`); the daemon, when it
//! runs, renders the key images and tells which actions can run here.

mod daemon;
mod state;

use std::cell::RefCell;
use std::rc::Rc;

use anyhow::Context as _;
use luneodeck_core::edit::{Kind, Location};
use luneodeck_core::ipc::{Command, Preview};
use slint::{ComponentHandle, Image, ModelRc, SharedString, VecModel};
use state::State;

/// The generated UI code; Slint's code generator, not ours, so the
/// workspace's lints do not apply to it.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::unwrap_used,
    clippy::expect_used
)]
mod ui {
    slint::include_modules!();
}
use ui::{Editor, IconData, LibraryData, NestedData, ParamData, Row, SlotData};

/// Preview images of one page, and what they show.
struct Shown {
    profile: String,
    at: Location,
    preview: Preview,
}

struct App {
    state: State,
    shown: Option<Shown>,
    /// Number of the latest preview request; older answers are dropped.
    preview_seq: u64,
    message: (String, bool),
    /// Success note for the next message line.
    pending_note: Option<String>,
    /// Icons the picker shows.
    icons: Vec<state::IconChoice>,
    /// Decoded icon images by source and name.
    icon_cache: std::collections::HashMap<String, slint::Image>,
    /// When the audio app list was last asked for.
    audio_asked: std::cell::Cell<Option<std::time::Instant>>,
    /// Icon library being downloaded.
    library_busy: Option<&'static str>,
}

type Shared = Rc<RefCell<App>>;

fn main() -> anyhow::Result<()> {
    let state = State::open()?;
    let ui = Editor::new()?;
    // Wayland app id, matching `StartupWMClass` of the .desktop file. Needs
    // Slint's context (made by `Editor::new`); the system window comes later.
    slint::set_xdg_app_id("luneodeck-editor")?;
    let app: Shared = Rc::new(RefCell::new(App {
        state,
        shown: None,
        preview_seq: 0,
        message: (String::new(), false),
        pending_note: None,
        icons: Vec::new(),
        icon_cache: std::collections::HashMap::new(),
        audio_asked: std::cell::Cell::new(None),
        library_busy: None,
    }));
    PENDING.with(|p| *p.borrow_mut() = Some(app.clone()));
    wire(&ui, &app);
    load_actions(&ui, &app);
    learn(&ui, &app);
    refresh(&ui, &app);
    ui.run()?;
    Ok(())
}

/// Runs `f` on the app and the UI after an edit; errors go to the message
/// line.
fn act(ui: &slint::Weak<Editor>, app: &Shared, f: impl FnOnce(&mut App) -> anyhow::Result<()>) {
    let Some(ui) = ui.upgrade() else { return };
    let res = f(&mut app.borrow_mut());
    let mut a = app.borrow_mut();
    let note = a.pending_note.take();
    a.message = match res {
        Ok(()) => (note.unwrap_or_default(), false),
        Err(e) => (format!("{e:#}"), true),
    };
    drop(a);
    refresh(&ui, app);
}

fn wire(ui: &Editor, app: &Shared) {
    let w = ui.as_weak();
    {
        let (w, app) = (w.clone(), app.clone());
        ui.on_search(move |q| {
            app.borrow_mut().state.query = q.to_string();
            if let Some(ui) = w.upgrade() {
                refresh_rows(&ui, &app.borrow());
            }
        });
    }
    {
        let w = w.clone();
        ui.on_pick(move |id| {
            if let Some(ui) = w.upgrade() {
                ui.set_picked(id);
            }
        });
    }
    {
        let (w, app) = (w.clone(), app.clone());
        ui.on_assign(move |id| act(&w, &app, |a| a.state.assign(&id)));
    }
    {
        let (w, app) = (w.clone(), app.clone());
        ui.on_select_slot(move |dial, index| {
            let kind = if dial { Kind::Dial } else { Kind::Key };
            let index = usize::try_from(index).unwrap_or(1);
            act(&w, &app, |a| {
                a.state.selected = Some((kind, index));
                Ok(())
            });
        });
    }
    {
        let (w, app) = (w.clone(), app.clone());
        ui.on_choose_profile(move |i| {
            act(&w, &app, |a| {
                let ids = a.state.profiles();
                if let Some((id, _)) = usize::try_from(i).ok().and_then(|i| ids.get(i)) {
                    a.state.set_profile(id);
                }
                Ok(())
            });
        });
    }
    {
        let (w, app) = (w.clone(), app.clone());
        ui.on_choose_page(move |n| {
            act(&w, &app, |a| {
                a.state.set_page(usize::try_from(n).unwrap_or(1));
                Ok(())
            });
        });
    }
    {
        let (w, app) = (w.clone(), app.clone());
        ui.on_add_page(move || act(&w, &app, |a| a.state.add_page()));
    }
    {
        let (w, app) = (w.clone(), app.clone());
        ui.on_clear_slot(move || act(&w, &app, |a| a.state.clear()));
    }
    {
        let w = w.clone();
        ui.on_set_param(move |i, v| {
            let Some(ui) = w.upgrade() else { return };
            let params = ui.get_params();
            if let Some(mut p) = usize::try_from(i).ok().and_then(|i| params.row_data(i)) {
                p.value = v;
                params.set_row_data(usize::try_from(i).unwrap_or(0), p);
            }
        });
    }
    // Plain actions on the state, one callback each.
    macro_rules! on {
        ($setter:ident, |$a:ident $(, $arg:ident)*| $body:expr) => {{
            let (w, app) = (w.clone(), app.clone());
            ui.$setter(move |$($arg),*| act(&w, &app, |$a| $body));
        }};
    }
    on!(on_undo, |a| a.state.undo());
    on!(on_redo, |a| a.state.redo());
    on!(on_remove_page, |a| a.state.remove_page());
    on!(on_move_page, |a, by| a.state.move_page(by as isize));
    on!(on_drop_page, |a, from, to| {
        let (Ok(from), Ok(to)) = (usize::try_from(from), usize::try_from(to)) else {
            return Ok(());
        };
        a.state.move_page_to(from, to)
    });
    on!(on_open_folder, |a| {
        let folder = a
            .state
            .selected_binding()
            .and_then(State::folder_of)
            .map(str::to_owned);
        match folder {
            Some(f) => a.state.open_folder(&f),
            None => Ok(()),
        }
    });
    on!(on_close_folder, |a| {
        a.state.close_folder();
        Ok(())
    });
    on!(on_rename_folder, |a, name| a.state.rename_folder(&name));
    on!(on_remove_folder, |a| a.state.remove_folder());
    on!(on_step, |a, dx, dy| {
        a.state.step(dx, dy);
        Ok(())
    });
    on!(on_escape, |a| {
        if a.state.selected.is_some() && !a.state.clip_pending() {
            a.state.selected = None;
        } else {
            a.state.clip = None;
            a.state.close_folder();
        }
        Ok(())
    });
    on!(on_open_slot, |a, dial, index| {
        let kind = if dial { Kind::Dial } else { Kind::Key };
        a.state.selected = Some((kind, usize::try_from(index).unwrap_or(1)));
        let folder = a
            .state
            .selected_binding()
            .and_then(State::folder_of)
            .map(str::to_owned);
        match folder {
            Some(f) => a.state.open_folder(&f),
            None => Ok(()),
        }
    });
    on!(on_drop_slot, |a, from, to| {
        let (kind, from, to) = (slot_kind(from), from.unsigned_abs() as usize, to);
        anyhow::ensure!(kind == slot_kind(to), "keys and dials do not mix");
        a.state.swap(kind, from, to.unsigned_abs() as usize)
    });
    on!(on_drop_action, |a, id, to| {
        let kind = slot_kind(to);
        let fits = a.state.item(&id).is_none_or(|i| state::fits(i, kind));
        anyhow::ensure!(fits, "that action does not fit here");
        a.state.assign_to(kind, to.unsigned_abs() as usize, &id)
    });
    on!(on_save_profile, |a, name, class, title| {
        a.state.rename_profile(&name)?;
        a.state.set_match(&class, &title)
    });
    on!(on_delete_profile, |a| a.state.delete_profile());
    {
        let (w, app) = (w.clone(), app.clone());
        ui.on_create_profile(move |name, copy| {
            act(&w, &app, |a| a.state.create_profile(&name, copy));
            if let Some(ui) = w.upgrade()
                && !app.borrow().message.1
            {
                ui.set_new_name(SharedString::new());
            }
        });
    }
    {
        let (w, app) = (w.clone(), app.clone());
        ui.on_library_toggle(move |id| library_toggle(&w, &app, &id));
    }
    {
        let (w, app) = (w.clone(), app.clone());
        ui.on_search_icons(move |query| {
            let Some(ui) = w.upgrade() else { return };
            show_icons(&ui, &mut app.borrow_mut(), &query);
        });
    }
    {
        let (w, app) = (w.clone(), app.clone());
        ui.on_pick_icon(move |i| {
            let Some(icon) = usize::try_from(i)
                .ok()
                .and_then(|i| app.borrow().icons.get(i).cloned())
            else {
                return;
            };
            let imported = matches!(icon.source, state::IconSource::Library { .. });
            act(&w, &app, |a| a.state.choose_icon(&icon));
            icon_done(&w, &app, imported);
        });
    }
    on!(on_default_icon, |a| a.state.set_icon(None));
    on!(on_nested_remove, |a, i| a.state.edit_nested(|l| {
        let i = usize::try_from(i)?;
        anyhow::ensure!(i < l.len(), "no such entry");
        l.remove(i);
        Ok(())
    }));
    on!(on_nested_move, |a, i, by| a.state.edit_nested(|l| {
        let i = usize::try_from(i)?;
        let j = i
            .checked_add_signed(by as isize)
            .filter(|j| *j < l.len())
            .context("cannot move further")?;
        l.swap(i, j);
        Ok(())
    }));
    {
        let (w, app) = (w.clone(), app.clone());
        ui.on_nested_add(move |kind| {
            let picked = w.upgrade().map(|ui| ui.get_picked()).unwrap_or_default();
            act(&w, &app, |a| {
                let entry = if kind == "wait" {
                    toml::Value::Table(toml::Table::from_iter([(
                        "delay_ms".to_owned(),
                        toml::Value::Integer(250),
                    )]))
                } else {
                    a.state.nested_action(&picked)?
                };
                a.state.edit_nested(|l| {
                    l.push(entry);
                    Ok(())
                })
            });
        });
    }
    on!(on_nested_set, |a, i, field, value| {
        let new_action = (field == "action")
            .then(|| a.state.nested_action(&value))
            .transpose()?;
        a.state.edit_nested(|l| {
            let entry = usize::try_from(i)
                .ok()
                .and_then(|i| l.get_mut(i))
                .context("no such entry")?;
            let text = value.trim();
            match field.as_str() {
                "ms" => {
                    let ms: i64 = text
                        .parse()
                        .context("the wait must be a whole number of milliseconds")?;
                    state::set_field(entry, "delay_ms", Some(toml::Value::Integer(ms)))
                }
                "args" => {
                    let args = state::parse_args(text)?;
                    let args = (!args.is_empty()).then_some(toml::Value::Table(args));
                    state::set_field(entry, "args", args)
                }
                "label" => {
                    let label = (!text.is_empty()).then(|| toml::Value::String(text.to_owned()));
                    state::set_field(entry, "label", label)
                }
                _ => {
                    // Another action; the label stays.
                    let label = entry.get("label").cloned();
                    *entry = new_action.context("pick an action in the library first")?;
                    state::set_field(entry, "label", label)
                }
            }
        })
    });
    {
        let w = w.clone();
        ui.on_import_icon(move || {
            let w = w.clone();
            // The portal dialog blocks; wait for it off the UI thread.
            std::thread::spawn(move || {
                let file = rfd::FileDialog::new()
                    .set_title("Import icon")
                    .add_filter("SVG or PNG", &["svg", "png"])
                    .pick_file();
                let Some(path) = file else { return };
                let _ = slint::invoke_from_event_loop(move || {
                    PENDING.with(|p| {
                        let Some(app) = p.borrow().clone() else {
                            return;
                        };
                        act(&w, &app, |a| {
                            let name = a.state.import_icon(&path)?;
                            a.note(&format!("Imported icon {name}"));
                            Ok(())
                        });
                        icon_done(&w, &app, true);
                    });
                });
            });
        });
    }
    {
        let (w, app) = (w.clone(), app.clone());
        ui.on_shortcut(move |text, shift| {
            let name = shortcut(&text, shift);
            let run: fn(&mut App) -> anyhow::Result<()> = match name {
                "undo" => |a| a.state.undo(),
                "redo" => |a| a.state.redo(),
                "copy" => |a| a.state.copy().map(|()| a.note("Copied")),
                "cut" => |a| {
                    a.state
                        .cut()
                        .map(|()| a.note("Cut – paste it on another slot"))
                },
                "paste" => |a| a.state.paste(),
                _ => return name.into(),
            };
            act(&w, &app, run);
            name.into()
        });
    }
    {
        let (w, app) = (w.clone(), app.clone());
        ui.on_enter(move || {
            let Some(ui) = w.upgrade() else { return };
            let picked = ui.get_picked().to_string();
            act(&w, &app, |a| {
                let folder = a
                    .state
                    .selected_binding()
                    .and_then(State::folder_of)
                    .map(str::to_owned);
                // A folder key opens; overwriting it takes a deliberate
                // double-click, drag or the button.
                match folder {
                    Some(f) => a.state.open_folder(&f),
                    None if !picked.is_empty() => a.state.assign(&picked),
                    None => Ok(()),
                }
            });
        });
    }
    {
        let (w, app) = (w.clone(), app.clone());
        ui.on_save(move |label, params| {
            let values: Vec<(String, String)> = params
                .iter()
                .map(|p| (p.name.to_string(), p.value.to_string()))
                .collect();
            act(&w, &app, |a| a.state.save(&label, &values));
        });
    }
}

use slint::Model as _;

/// Everything shown, from the state.
fn refresh(ui: &Editor, app: &Shared) {
    {
        let a = app.borrow();
        let s = &a.state;
        let profiles = s.profiles();
        let names: Vec<SharedString> = profiles.iter().map(|(_, n)| n.into()).collect();
        let index = profiles.iter().position(|(id, _)| *id == s.profile);
        ui.set_profile_names(ModelRc::new(VecModel::from(names)));
        ui.set_profile_index(index.map_or(-1, to_i32));
        let p = s.current();
        ui.set_pages(to_i32(p.map_or(0, |p| p.pages.len())));
        let (page, location) = match &s.at {
            Location::Page(n) => (to_i32(*n), format!("Page {n}")),
            Location::Folder(f) => (0, format!("Folder {f}")),
        };
        ui.set_page(page);
        ui.set_location(location.into());
        ui.set_in_folder(matches!(s.at, Location::Folder(_)));
        if let Location::Folder(f) = &s.at {
            ui.set_folder_name(f.as_str().into());
        }
        ui.set_can_undo(s.can_undo());
        ui.set_can_redo(s.can_redo());
        ui.set_profile_name(p.map(|p| p.name.clone()).unwrap_or_default().into());
        ui.set_profile_builtin(luneodeck_core::config::builtin(&s.profile).is_some());
        let (class, title) = s.window_match();
        ui.set_match_class(class.into());
        ui.set_match_title(title.into());

        let model = p.map(|p| p.device).unwrap_or_default();
        ui.set_columns(to_i32(model.columns()));
        ui.set_strip(model.has_strip());
        let images = a
            .shown
            .as_ref()
            .filter(|sh| sh.profile == s.profile && sh.at == s.at)
            .map(|sh| &sh.preview);
        let slots = |kind: Kind, count: usize| -> Vec<SlotData> {
            (1..=count)
                .map(|i| {
                    let b = s.binding(kind, i);
                    let path = images.and_then(|pv| {
                        let list = match kind {
                            Kind::Key => &pv.keys,
                            Kind::Dial => &pv.dials,
                        };
                        list.get(i - 1)
                    });
                    let image = path.and_then(|p| Image::load_from_path(p).ok());
                    SlotData {
                        index: to_i32(i),
                        dial: kind == Kind::Dial,
                        label: b.map(|b| slot_label(s, b)).unwrap_or_default().into(),
                        action: b.map(|b| b.action.clone()).unwrap_or_default().into(),
                        has_image: image.is_some(),
                        image: image.unwrap_or_default(),
                        empty: b.is_none(),
                    }
                })
                .collect()
        };
        if let Some(m) = update(ui.get_keys(), slots(Kind::Key, model.keys())) {
            ui.set_keys(m);
        }
        if let Some(m) = update(ui.get_dials(), slots(Kind::Dial, model.dials())) {
            ui.set_dials(m);
        }

        // Inspector.
        ui.set_has_selection(s.selected.is_some());
        if let Some((kind, index)) = s.selected {
            ui.set_selected_dial(kind == Kind::Dial);
            ui.set_selected_index(to_i32(index));
            let what = if kind == Kind::Dial { "Dial" } else { "Key" };
            ui.set_slot_title(format!("{what} {index}").into());
        }
        let b = s.selected_binding();
        let item = b.and_then(|b| s.item(&b.action));
        ui.set_action_id(b.map(|b| b.action.clone()).unwrap_or_default().into());
        ui.set_folder(b.and_then(State::folder_of).unwrap_or_default().into());
        ui.set_action_label(
            item.map(|i| i.label.clone())
                .or_else(|| b.map(|b| b.action.clone()))
                .unwrap_or_default()
                .into(),
        );
        ui.set_label_text(b.and_then(|b| b.label.clone()).unwrap_or_default().into());
        ui.set_label_hint(item.map(|i| i.label.clone()).unwrap_or_default().into());
        let params: Vec<ParamData> = match (b, item) {
            (Some(b), Some(item)) => item
                .params
                .iter()
                .filter(|p| p.kind != luneodeck_core::library::ParamKind::List)
                .map(|p| param_data(s, b, p))
                .collect(),
            _ => Vec::new(),
        };
        ui.set_params(ModelRc::new(VecModel::from(params)));
        let (kind, nested) = nested_data(s);
        ui.set_nested_kind(kind.into());
        ui.set_nested(ModelRc::new(VecModel::from(nested)));
        if s.wants_audio_apps() {
            ask_audio_apps(ui, &a);
        }
        let (name, own, data) = s.slot_icon().unwrap_or_default();
        ui.set_icon_image(icon_image(&data));
        ui.set_icon_name(name.into());
        ui.set_icon_own(own);
        ui.set_message(a.message.0.clone().into());
        ui.set_message_error(a.message.1);
        refresh_rows(ui, &a);
    }
    request_preview(ui, app);
}

/// A parameter row of the inspector: text field, or list of the values
/// it can take.
fn param_data(
    s: &State,
    b: &luneodeck_core::config::Binding,
    p: &luneodeck_core::library::Param,
) -> ParamData {
    let value = state::arg_text(b, &p.name);
    let hint = state::default_text(p.default.as_ref());
    let options = s.options(p);
    let opts = options.as_deref().unwrap_or_default();
    let shown = if value.is_empty() { &hint } else { &value };
    let index = opts.iter().position(|(v, _)| v == shown);
    let strings = |f: fn(&(String, String)) -> &String| {
        ModelRc::new(VecModel::from(
            opts.iter()
                .map(|o| SharedString::from(f(o).as_str()))
                .collect::<Vec<_>>(),
        ))
    };
    ParamData {
        name: p.name.clone().into(),
        labels: strings(|o| &o.1),
        values: strings(|o| &o.0),
        list: options.is_some(),
        index: index.map_or(-1, to_i32),
        value: value.into(),
        hint: hint.into(),
    }
}

fn refresh_rows(ui: &Editor, a: &App) {
    let rows: Vec<Row> = a
        .state
        .rows()
        .into_iter()
        .map(|r| Row {
            id: r.id.into(),
            label: r.label.into(),
            header: r.header,
            available: r.available,
        })
        .collect();
    if let Some(m) = update(ui.get_rows(), rows) {
        ui.set_rows(m);
    }
}

/// Changes the rows of a shown list in place, so its elements stay (a
/// double click keeps its target); a new model only when the length
/// changes.
fn update<T: Clone + PartialEq + 'static>(current: ModelRc<T>, rows: Vec<T>) -> Option<ModelRc<T>> {
    if current.row_count() != rows.len() {
        return Some(ModelRc::new(VecModel::from(rows)));
    }
    for (i, row) in rows.into_iter().enumerate() {
        if current.row_data(i).as_ref() != Some(&row) {
            current.set_row_data(i, row);
        }
    }
    None
}

/// Text for a key without preview image.
fn slot_label(s: &State, b: &luneodeck_core::config::Binding) -> String {
    b.label
        .clone()
        .or_else(|| s.item(&b.action).map(|i| i.label.clone()))
        .unwrap_or_else(|| b.action.clone())
}

/// Asks the daemon to render the shown page; the images replace the text
/// tiles when they arrive.
fn request_preview(ui: &Editor, app: &Shared) {
    let (seq, profile, at) = {
        let mut a = app.borrow_mut();
        a.preview_seq += 1;
        (a.preview_seq, a.state.profile.clone(), a.state.at.clone())
    };
    let (page, folder) = match &at {
        Location::Page(n) => (Some(*n), None),
        Location::Folder(f) => (None, Some(f.clone())),
    };
    let cmd = Command::Preview {
        profile: profile.clone(),
        page,
        folder,
    };
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let Ok(resp) = daemon::request(cmd) else {
            return;
        };
        let Some(preview) = resp.preview else { return };
        let _ = slint::invoke_from_event_loop(move || {
            PENDING.with(|p| {
                let Some(app) = p.borrow().clone() else {
                    return;
                };
                if app.borrow().preview_seq != seq {
                    return;
                }
                app.borrow_mut().shown = Some(Shown {
                    profile,
                    at,
                    preview,
                });
                if let Some(ui) = w.upgrade() {
                    show_images(&ui, &app.borrow());
                }
            });
        });
    });
    PENDING.with(|p| *p.borrow_mut() = Some(app.clone()));
}

thread_local! {
    /// The app, for answers that come back from helper threads.
    static PENDING: RefCell<Option<Shared>> = const { RefCell::new(None) };
}

/// Puts the preview images into the shown tiles.
fn show_images(ui: &Editor, a: &App) {
    let Some(sh) = a
        .shown
        .as_ref()
        .filter(|sh| sh.profile == a.state.profile && sh.at == a.state.at)
    else {
        return;
    };
    for (model, paths) in [
        (ui.get_keys(), &sh.preview.keys),
        (ui.get_dials(), &sh.preview.dials),
    ] {
        for i in 0..model.row_count() {
            let (Some(mut d), Some(path)) = (model.row_data(i), paths.get(i)) else {
                continue;
            };
            if let Ok(img) = Image::load_from_path(path) {
                d.image = img;
                d.has_image = true;
                model.set_row_data(i, d);
            }
        }
    }
}

/// Replaces the local action list with the daemon's, which knows what can
/// run here.
fn load_actions(ui: &Editor, app: &Shared) {
    let w = ui.as_weak();
    PENDING.with(|p| *p.borrow_mut() = Some(app.clone()));
    std::thread::spawn(move || {
        let Ok(resp) = daemon::request(Command::ListActions) else {
            return;
        };
        let Some(items) = resp.actions else { return };
        let _ = slint::invoke_from_event_loop(move || {
            PENDING.with(|p| {
                let Some(app) = p.borrow().clone() else {
                    return;
                };
                app.borrow_mut().state.items = items;
                if let Some(ui) = w.upgrade() {
                    refresh_rows(&ui, &app.borrow());
                }
            });
        });
    });
}

/// Learn mode for as long as the editor runs: a key or dial touched on the
/// deck is selected here (switching to its profile and page), and changes
/// to the files by others are loaded.
fn learn(ui: &Editor, app: &Shared) {
    use luneodeck_core::ipc::EventKind;
    use luneodeck_core::library::Slot;

    let w = ui.as_weak();
    PENDING.with(|p| *p.borrow_mut() = Some(app.clone()));
    std::thread::spawn(move || {
        let res = daemon::learn(
            |_| {},
            |ev| {
                let w = w.clone();
                slint::invoke_from_event_loop(move || {
                    PENDING.with(|p| {
                        let Some(app) = p.borrow().clone() else {
                            return;
                        };
                        {
                            let mut a = app.borrow_mut();
                            match (ev.event, ev.slot) {
                                (EventKind::SlotPressed, Some(slot)) => {
                                    let s = &mut a.state;
                                    if s.profile != ev.status.profile {
                                        s.set_profile(&ev.status.profile);
                                    }
                                    s.at = match &ev.status.folder {
                                        Some(f) => Location::Folder(f.clone()),
                                        None => Location::Page(ev.status.page),
                                    };
                                    let kind = match slot.kind {
                                        Slot::Key => Kind::Key,
                                        Slot::Dial => Kind::Dial,
                                    };
                                    s.selected = Some((kind, slot.index));
                                }
                                (EventKind::ConfigChanged, _) => {
                                    if let Err(e) = a.state.reload() {
                                        a.message = (format!("{e:#}"), true);
                                    }
                                }
                                _ => return,
                            }
                        }
                        if let Some(ui) = w.upgrade() {
                            refresh(&ui, &app);
                        }
                    });
                })
                .is_ok()
            },
        );
        if let Err(e) = res {
            eprintln!("luneodeck-editor: learn mode off: {e:#}");
        }
    });
}

/// Kind ("multi", "toggle" or "") and entries of the selected key's list.
fn nested_data(s: &State) -> (&'static str, Vec<NestedData>) {
    let Some((_, list)) = s.nested() else {
        return ("", Vec::new());
    };
    let kind = match s.selected_binding().map(|b| b.action.as_str()) {
        Some(luneodeck_core::compound::TOGGLE_ACTION) => "toggle",
        _ => "multi",
    };
    let items = list
        .iter()
        .map(|e| {
            let text = |k: &str| e.get(k).and_then(toml::Value::as_str).unwrap_or_default();
            if let Some(ms) = e.get("delay_ms").and_then(toml::Value::as_integer) {
                return NestedData {
                    title: format!("Wait {ms} ms").into(),
                    wait: true,
                    ms: ms.to_string().into(),
                    ..NestedData::default()
                };
            }
            let item = s.item(text("action"));
            NestedData {
                title: item.map_or(text("action"), |i| i.label.as_str()).into(),
                wait: false,
                ms: SharedString::new(),
                args: state::args_text(e).into(),
                label: text("label").into(),
                has_params: item.is_some_and(|i| !i.params.is_empty()),
            }
        })
        .collect();
    (kind, items)
}

/// Fetches the apps playing audio on a helper thread (at most every few
/// seconds) and shows the inspector again when they changed.
fn ask_audio_apps(ui: &Editor, a: &App) {
    const AGAIN: std::time::Duration = std::time::Duration::from_secs(3);
    if a.audio_asked.get().is_some_and(|t| t.elapsed() < AGAIN) {
        return;
    }
    a.audio_asked.set(Some(std::time::Instant::now()));
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let Some(apps) = audio_apps() else { return };
        let _ = slint::invoke_from_event_loop(move || {
            PENDING.with(|p| {
                let Some(app) = p.borrow().clone() else {
                    return;
                };
                if app.borrow().state.audio_apps == apps {
                    return;
                }
                app.borrow_mut().state.audio_apps = apps;
                if let Some(ui) = w.upgrade() {
                    refresh(&ui, &app);
                }
            });
        });
    });
}

/// Apps with audio streams, from the audio server; `None` without one.
fn audio_apps() -> Option<Vec<String>> {
    use luneodeck_core::pulse::{Pulse, client_name};
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    rt.block_on(async {
        let mut pulse = Pulse::connect(&client_name("luneodeck-editor"))
            .await
            .ok()?;
        let streams = pulse.streams().await.ok()?;
        Some(luneodeck_core::app_audio::apps(&streams))
    })
}

/// Fills the icon picker for `query`.
fn show_icons(ui: &Editor, a: &mut App, query: &str) {
    a.icons = a.state.icons(query);
    let App {
        icons, icon_cache, ..
    } = a;
    let list: Vec<IconData> = icons
        .iter()
        .map(|ic| {
            let from = match &ic.source {
                state::IconSource::Builtin => "",
                state::IconSource::User => "user",
                state::IconSource::Library { library, .. } => library,
            };
            let image = icon_cache
                .entry(format!("{from}:{}", ic.name))
                .or_insert_with(|| icon_image(&ic.data))
                .clone();
            IconData {
                name: ic.name.as_str().into(),
                image,
                from: from.into(),
            }
        })
        .collect();
    let n = list.len();
    let count = if n >= state::ICON_LIMIT {
        format!("First {n} icons – search to narrow them down")
    } else if query.trim().is_empty() {
        format!("{n} icons · search to include installed icon libraries")
    } else if State::has_icon_libraries() {
        format!("{n} icons")
    } else {
        format!("{n} icons · more with an icon library (below)")
    };
    ui.set_icon_count(count.into());
    ui.set_icon_list(ModelRc::new(VecModel::from(list)));
    show_libraries(ui, a);
}

/// The icon libraries with their state, for the picker.
fn show_libraries(ui: &Editor, a: &App) {
    use luneodeck_core::icon_libraries as libs;
    let base = libs::dir();
    let rows: Vec<LibraryData> = libs::LIBRARIES
        .iter()
        .map(|l| LibraryData {
            id: l.id.into(),
            name: format!("{} ({})", l.name, l.license).into(),
            installed: base.as_deref().is_some_and(|b| libs::installed(b, l)),
        })
        .collect();
    ui.set_libraries(ModelRc::new(VecModel::from(rows)));
    ui.set_library_busy(a.library_busy.unwrap_or_default().into());
}

/// Installs a library that is missing (download on a helper thread) or
/// removes an installed one; the picker shows the result.
fn library_toggle(w: &slint::Weak<Editor>, app: &Shared, id: &str) {
    use luneodeck_core::icon_libraries as libs;
    let Some(ui) = w.upgrade() else { return };
    let (Ok(lib), Some(base)) = (libs::get(id), libs::dir()) else {
        return;
    };
    if app.borrow().library_busy.is_some() {
        return;
    }
    if libs::installed(&base, lib) {
        let note = match libs::remove(&base, lib) {
            Ok(_) => format!("{} removed", lib.name),
            Err(e) => format!("{}: {e}", lib.name),
        };
        ui.set_library_note(note.into());
        let query = ui.get_icon_query();
        show_icons(&ui, &mut app.borrow_mut(), &query);
        return;
    }
    app.borrow_mut().library_busy = Some(lib.id);
    ui.set_library_note(SharedString::new());
    show_libraries(&ui, &app.borrow());
    let w = w.clone();
    std::thread::spawn(move || {
        let result = std::fs::create_dir_all(&base)
            .map_err(anyhow::Error::from)
            .and_then(|()| {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                Ok(rt.block_on(libs::install(&luneodeck_core::TokioRunner, &base, lib))?)
            });
        let note = match result {
            Ok(n) => format!("{} {}: {n} icons", lib.name, lib.version),
            Err(e) => format!("{}: {e:#}", lib.name),
        };
        let _ = slint::invoke_from_event_loop(move || {
            PENDING.with(|p| {
                let Some(app) = p.borrow().clone() else {
                    return;
                };
                app.borrow_mut().library_busy = None;
                let Some(ui) = w.upgrade() else { return };
                ui.set_library_note(note.into());
                let query = ui.get_icon_query();
                show_icons(&ui, &mut app.borrow_mut(), &query);
            });
        });
    });
}

/// After an icon was put on a slot: closes the picker unless that failed;
/// a new user icon file makes the daemon reload (it caches them).
fn icon_done(w: &slint::Weak<Editor>, app: &Shared, new_file: bool) {
    if app.borrow().message.1 {
        return;
    }
    if let Some(ui) = w.upgrade() {
        ui.set_icons_open(false);
    }
    if new_file {
        std::thread::spawn(|| {
            let _ = daemon::request(Command::Reload);
        });
    }
}

/// An SVG icon (tinted light grey) or PNG as a Slint image; empty when it
/// cannot be read.
fn icon_image(data: &[u8]) -> slint::Image {
    if data.starts_with(b"\x89PNG") {
        let Ok(pixmap) = resvg::tiny_skia::Pixmap::decode_png(data) else {
            return slint::Image::default();
        };
        let mut buf =
            slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(pixmap.width(), pixmap.height());
        for (out, px) in buf.make_mut_slice().iter_mut().zip(pixmap.pixels()) {
            let c = px.demultiply();
            *out = slint::Rgba8Pixel::new(c.red(), c.green(), c.blue(), c.alpha());
        }
        return slint::Image::from_rgba8(buf);
    }
    let svg = String::from_utf8_lossy(data).replace("currentColor", "#e6e6e6");
    slint::Image::load_from_svg_data(svg.as_bytes()).unwrap_or_default()
}

/// The editor shortcut for Ctrl + `text` (a letter, or the control
/// character xkb makes of it); "" when there is none.
fn shortcut(text: &str, shift: bool) -> &'static str {
    let Some(c) = text.chars().next() else {
        return "";
    };
    // Ctrl+A … Ctrl+Z may arrive as 0x01 … 0x1a.
    let c = match u8::try_from(c) {
        Ok(b @ 1..=26) => char::from(b'a' + b - 1),
        _ => c.to_ascii_lowercase(),
    };
    match (c, shift) {
        ('z', false) => "undo",
        ('z', true) | ('y', _) => "redo",
        ('c', _) => "copy",
        ('x', _) => "cut",
        ('v', _) => "paste",
        ('f', _) => "search",
        _ => "",
    }
}

/// Kind of a slot passed as int (key n, dial -n).
fn slot_kind(slot: i32) -> Kind {
    if slot < 0 { Kind::Dial } else { Kind::Key }
}

impl App {
    /// A short success note in the message line (kept by `act`).
    fn note(&mut self, text: &str) {
        self.pending_note = Some(text.to_owned());
    }
}

fn to_i32(n: usize) -> i32 {
    i32::try_from(n).unwrap_or(i32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcuts() {
        assert_eq!(shortcut("z", false), "undo");
        assert_eq!(shortcut("\u{1a}", false), "undo");
        assert_eq!(shortcut("Z", true), "redo");
        assert_eq!(shortcut("\u{19}", false), "redo");
        assert_eq!(shortcut("\u{3}", false), "copy");
        assert_eq!(shortcut("v", false), "paste");
        assert_eq!(shortcut("q", false), "");
        assert_eq!(shortcut("", false), "");
    }
}
