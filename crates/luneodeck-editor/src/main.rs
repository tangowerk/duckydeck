//! luneodeck-editor: the graphical profile editor. Works on the profile
//! files directly (through `luneodeck_core::edit`); the daemon, when it
//! runs, renders the key images and tells which actions can run here.

mod daemon;
mod state;

use std::cell::RefCell;
use std::rc::Rc;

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
use ui::{Editor, ParamData, Row, SlotData};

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
}

type Shared = Rc<RefCell<App>>;

fn main() -> anyhow::Result<()> {
    let state = State::open()?;
    let ui = Editor::new()?;
    let app: Shared = Rc::new(RefCell::new(App {
        state,
        shown: None,
        preview_seq: 0,
        message: (String::new(), false),
    }));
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
    app.borrow_mut().message = match res {
        Ok(()) => (String::new(), false),
        Err(e) => (format!("{e:#}"), true),
    };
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
        ui.set_keys(ModelRc::new(VecModel::from(slots(Kind::Key, model.keys()))));
        ui.set_dials(ModelRc::new(VecModel::from(slots(
            Kind::Dial,
            model.dials(),
        ))));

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
                .map(|p| ParamData {
                    name: p.name.clone().into(),
                    value: state::arg_text(b, &p.name).into(),
                    hint: state::default_text(p.default.as_ref()).into(),
                    choices: ModelRc::new(VecModel::from(
                        p.choices.iter().map(SharedString::from).collect::<Vec<_>>(),
                    )),
                })
                .collect(),
            _ => Vec::new(),
        };
        ui.set_params(ModelRc::new(VecModel::from(params)));
        ui.set_message(a.message.0.clone().into());
        ui.set_message_error(a.message.1);
        refresh_rows(ui, &a);
    }
    request_preview(ui, app);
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
    ui.set_rows(ModelRc::new(VecModel::from(rows)));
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

fn to_i32(n: usize) -> i32 {
    i32::try_from(n).unwrap_or(i32::MAX)
}
