//! luneodeck daemon: owns the Stream Deck, renders keys and runs actions.

mod configwatch;
mod dbuswatch;
mod device;
mod gesture;
mod hyprland;
mod input;
mod ipc;
mod levels;
mod mpris;
mod notify;
mod screen;
mod scripts;
mod surface;
mod system;
mod texts;
mod toggles;

use std::time::{Duration, Instant};

use anyhow::Result;
use device::{Deck, DeckEvent};
use gesture::Recognizer;
use luneodeck_core::font;
use tokio::sync::{broadcast, mpsc};
use tracing_subscriber::EnvFilter;

const BOOT_TIME: Duration = Duration::from_secs(2);

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let debug = std::env::args().any(|a| a == "--debug");
    // cosmic-text logs every missing fallback family per text layout.
    let default = if debug {
        "debug,cosmic_text=warn"
    } else {
        "info"
    };
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default)),
        )
        .init();
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "luneodeckd starting");
    notify::install();

    let (tx, mut rx) = mpsc::unbounded_channel();
    if !device::fake_enabled() {
        spawn_hotplug(tx.clone())?;
    }

    luneodeck_core::migrate::legacy_dirs();
    let runner = luneodeck_core::TokioRunner;
    // After a fresh install the plug-in itself started the daemon: greet then too.
    let installed = first_start_setup();
    let config_dir = luneodeck_core::config::dir()
        .ok_or_else(|| anyhow::anyhow!("neither XDG_CONFIG_HOME nor HOME is set"))?;
    let store = luneodeck_core::config::Store::open(config_dir.clone(), &runner)?;
    log_config(&store);
    {
        let tx = tx.clone();
        tokio::spawn(async move {
            if let Err(e) = configwatch::watch(config_dir, tx).await {
                tracing::warn!(error = %e, "config watcher stopped");
            }
        });
    }

    let font = font::load(&runner, store.current.config.font.as_deref()).await;
    let catalog = luneodeck_core::catalog::Catalog::builtin()?;
    let unavailable = unavailable_actions(&catalog).await;
    let (jobs_tx, jobs_rx) = mpsc::unbounded_channel();
    let (text_tx, text_rx) = mpsc::unbounded_channel();
    tokio::spawn(levels::worker(jobs_rx, tx.clone(), text_tx.clone()));
    tokio::spawn(texts::run(catalog.clone(), text_rx, tx.clone()));
    let (media_tx, media_rx) = mpsc::unbounded_channel();
    tokio::spawn(mpris::run(media_rx, tx.clone()));
    let (hypr_tx, hypr_rx) = mpsc::unbounded_channel();
    tokio::spawn(hyprland::run(hypr_rx, tx.clone()));
    let (toggle_tx, toggle_rx) = mpsc::unbounded_channel();
    {
        let (catalog, tx) = (catalog.clone(), tx.clone());
        tokio::spawn(async move {
            if let Err(e) = toggles::run(catalog, toggle_rx, tx).await {
                tracing::warn!(error = %e, "toggle watcher stopped");
            }
        });
    }
    tokio::spawn(dbuswatch::run(
        catalog.clone(),
        text_tx.clone(),
        toggle_tx.clone(),
    ));
    luneodeck_core::check::notify_problems(&store.all, &catalog, &runner);
    let (script_tx, script_rx) = mpsc::unbounded_channel();
    tokio::spawn(scripts::run(script_rx, tx.clone()));
    let mut painter = screen::Screen::new(
        font,
        store,
        catalog,
        unavailable,
        screen::Tasks {
            jobs: jobs_tx,
            media: media_tx,
            hypr: hypr_tx,
            toggles: toggle_tx,
            texts: text_tx,
            scripts: script_tx,
            events: tx.clone(),
        },
    )?;
    let (events, _) = broadcast::channel(32);
    match luneodeck_core::ipc::socket_path() {
        Some(path) => {
            let listener = ipc::bind(&path).await?;
            tokio::spawn(ipc::serve(listener, path, tx.clone(), events.clone()));
        }
        None => tracing::warn!("XDG_RUNTIME_DIR not set: IPC disabled"),
    }
    let mut deck = try_connect(&mut painter, &tx);
    if installed && let Some(d) = &deck {
        notify_connected(&runner, d);
    }
    let mut gestures = Recognizer::default();
    let mut last = painter.status(deck.as_ref());
    loop {
        // Every change of what the deck shows becomes an event.
        let now = painter.status(deck.as_ref());
        if let Some(ev) = luneodeck_core::ipc::Event::between(&last, &now) {
            let _ = events.send(ev);
            last = now;
        }
        let deadline = gestures.deadline();
        let strip_deadline = deck.as_ref().and_then(|_| painter.strip_deadline());
        let key_deadline = deck.as_ref().and_then(|_| painter.key_deadline());
        let ev = tokio::select! {
            ev = rx.recv() => match ev {
                Some(ev) => ev,
                None => break,
            },
            () = sleep_until(deadline) => {
                for g in gestures.tick(Instant::now()) {
                    on_gesture(&mut painter, &mut deck, g, &events);
                }
                continue;
            }
            () = sleep_until(strip_deadline) => {
                if let Some(d) = &mut deck
                    && let Err(e) = painter.draw_strip(d)
                {
                    tracing::warn!(error = %e, "strip redraw failed");
                }
                continue;
            }
            () = sleep_until(key_deadline) => {
                if let Some(d) = &mut deck
                    && let Err(e) = painter.draw_keys(d)
                {
                    tracing::warn!(error = %e, "key redraw failed");
                }
                continue;
            }
        };
        match ev {
            DeckEvent::Added if deck.is_none() => {
                deck = try_connect(&mut painter, &tx);
                if let Some(d) = &deck {
                    notify_connected(&runner, d);
                }
                // The booting firmware clears the strip once, 1.0–1.5 s after
                // plug-in (measured on fw 2.0.3.7); keys are not affected.
                let tx = tx.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(BOOT_TIME).await;
                    let _ = tx.send(DeckEvent::BootDone);
                });
            }
            DeckEvent::Added => {}
            DeckEvent::BootDone => {
                if let Some(d) = &mut deck
                    && let Err(e) = painter.draw_strip(d)
                {
                    tracing::warn!(error = %e, "strip redraw failed");
                }
            }
            DeckEvent::ConfigChanged => {
                let family = painter.font_family();
                let config = painter.reload_config(&runner);
                let mut redraw = painter.reload_theme() || config;
                if painter.font_family() != family {
                    painter.set_font(font::load(&runner, painter.font_family().as_deref()).await);
                    redraw = true;
                }
                if redraw
                    && let Some(d) = &mut deck
                    && let Err(e) = painter.draw(d)
                {
                    tracing::warn!(error = %e, "redraw after config change failed");
                }
                if config {
                    config_changed(&painter, deck.as_ref(), &events);
                }
            }
            DeckEvent::Levels(l) => {
                if painter.set_levels(l)
                    && let Some(d) = &mut deck
                    && let Err(e) = painter.draw_strip(d)
                {
                    tracing::warn!(error = %e, "strip redraw failed");
                }
            }
            DeckEvent::Media(p) => {
                if painter.set_media(p)
                    && let Some(d) = &mut deck
                    && let Err(e) = painter.draw_keys(d).and_then(|()| painter.draw_strip(d))
                {
                    tracing::warn!(error = %e, "redraw after media change failed");
                }
            }
            DeckEvent::Workspaces(w) => {
                if painter.set_workspaces(w)
                    && let Some(d) = &mut deck
                    && let Err(e) = painter.draw_keys(d).and_then(|()| painter.draw_strip(d))
                {
                    tracing::warn!(error = %e, "redraw after workspace change failed");
                }
            }
            DeckEvent::Window(class, title) => {
                if painter.focus(&class, &title)
                    && let Some(d) = &mut deck
                    && let Err(e) = painter.draw(d)
                {
                    tracing::warn!(error = %e, "redraw after profile switch failed");
                }
            }
            DeckEvent::RunStep(b, long) => {
                if let Some(d) = &mut deck {
                    painter.run_step(d, b, long);
                    if let Err(e) = d.out.flush() {
                        tracing::warn!(error = %e, "deck update failed");
                    }
                }
            }
            DeckEvent::Toggles(t) => {
                if painter.set_toggles(t)
                    && let Some(d) = &mut deck
                    && let Err(e) = painter.draw_keys(d)
                {
                    tracing::warn!(error = %e, "redraw after toggle change failed");
                }
            }
            DeckEvent::Texts(t) => {
                if painter.set_texts(t)
                    && let Some(d) = &mut deck
                    && let Err(e) = painter.draw_keys(d)
                {
                    tracing::warn!(error = %e, "redraw after status text change failed");
                }
            }
            DeckEvent::Scripts(s) => {
                if painter.set_scripts(s)
                    && let Some(d) = &mut deck
                    && let Err(e) = painter.draw_keys(d).and_then(|()| painter.draw_strip(d))
                {
                    tracing::warn!(error = %e, "redraw after script update failed");
                }
            }
            DeckEvent::Disconnected => {
                tracing::info!("deck disconnected");
                deck = None;
                gestures = Recognizer::default();
            }
            DeckEvent::LearnEnded => painter.learn_ended(),
            DeckEvent::Ipc(luneodeck_core::ipc::Command::Reload, reply) => {
                tracing::info!("reload requested");
                let changed = painter.reload_config(&runner);
                painter.reload_theme();
                painter.set_font(font::load(&runner, painter.font_family().as_deref()).await);
                let resp = match deck.as_mut().map(|d| painter.draw(d)) {
                    Some(Err(e)) => luneodeck_core::ipc::Response::error(format!("redraw: {e}")),
                    _ => luneodeck_core::ipc::Response::ok(painter.status(deck.as_ref())),
                };
                let _ = reply.send(resp);
                if changed {
                    config_changed(&painter, deck.as_ref(), &events);
                }
            }
            DeckEvent::Ipc(
                luneodeck_core::ipc::Command::SetSlot {
                    profile,
                    page,
                    folder,
                    kind,
                    index,
                    binding,
                },
                reply,
            ) => {
                let at = match folder {
                    Some(f) => luneodeck_core::edit::Location::Folder(f),
                    None => luneodeck_core::edit::Location::Page(page.unwrap_or(1)),
                };
                let resp = match painter.set_slot(&profile, at, kind, index, binding.as_ref()) {
                    Ok(()) => {
                        // Now, not when the watcher sees the file: the answer
                        // and the next `get_config` show the new slot.
                        let changed = painter.reload_config(&runner);
                        if changed
                            && let Some(d) = deck.as_mut()
                            && let Err(e) = painter.draw(d)
                        {
                            tracing::warn!(error = %e, "redraw after set_slot failed");
                        }
                        if changed {
                            config_changed(&painter, deck.as_ref(), &events);
                        }
                        luneodeck_core::ipc::Response::ok(painter.status(deck.as_ref()))
                    }
                    Err(e) => luneodeck_core::ipc::Response::error(e),
                };
                let _ = reply.send(resp);
            }
            DeckEvent::Ipc(cmd, reply) => {
                let resp = match painter.command(deck.as_mut(), &cmd) {
                    Ok(()) => {
                        let mut r =
                            luneodeck_core::ipc::Response::ok(painter.status(deck.as_ref()));
                        match cmd {
                            luneodeck_core::ipc::Command::ListActions => {
                                r.actions = Some(painter.actions());
                            }
                            luneodeck_core::ipc::Command::Preview {
                                profile,
                                page,
                                folder,
                            } => match preview_dir()
                                .and_then(|dir| painter.preview(&dir, &profile, page, folder))
                            {
                                Ok(p) => r.preview = Some(p),
                                Err(e) => {
                                    r = luneodeck_core::ipc::Response::error(format!("{e:#}"))
                                }
                            },
                            luneodeck_core::ipc::Command::GetConfig { profile } => {
                                match painter.config_view(profile.as_deref()) {
                                    Ok(c) => r.config = Some(c),
                                    Err(e) => r = luneodeck_core::ipc::Response::error(e),
                                }
                            }
                            _ => {}
                        }
                        r
                    }
                    Err(e) => luneodeck_core::ipc::Response::error(e),
                };
                let _ = reply.send(resp);
            }
            DeckEvent::Input(i) => {
                tracing::debug!(input = ?i, "input");
                for g in gestures.input(i, Instant::now()) {
                    on_gesture(&mut painter, &mut deck, g, &events);
                }
            }
        }
    }
    Ok(())
}

/// `$XDG_RUNTIME_DIR/luneodeck/preview`, next to the socket.
fn preview_dir() -> Result<std::path::PathBuf> {
    luneodeck_core::ipc::socket_path()
        .and_then(|p| Some(p.parent()?.join("preview")))
        .ok_or_else(|| anyhow::anyhow!("XDG_RUNTIME_DIR is not set"))
}

fn log_config(store: &luneodeck_core::config::Store) {
    let c = &store.current;
    tracing::info!(
        dir = %store.dir().display(),
        profile = %c.config.profile,
        profiles = c.profiles.len(),
        "config loaded"
    );
}

/// Catalog actions that cannot run here (program missing, a Hyprland
/// dispatch without Hyprland, or a native call without its system service).
async fn unavailable_actions(
    catalog: &luneodeck_core::catalog::Catalog,
) -> std::collections::BTreeSet<String> {
    let hyprland = luneodeck_core::hypr::socket_path(".socket2.sock").is_some_and(|p| p.exists());
    // Without the bus list, native calls are tried and fail with a notice.
    let services = system::services()
        .await
        .map_err(|e| tracing::warn!(error = %e, "system bus services unknown"))
        .ok();
    let missing = catalog.unavailable(
        luneodeck_core::catalog::on_path,
        |s| services.as_ref().is_none_or(|all| all.contains(s)),
        hyprland,
    );
    if !missing.is_empty() {
        tracing::info!(actions = ?missing, "actions not available here");
    }
    missing
}

/// Tells subscribers (the editor) to re-read the profiles.
fn config_changed(
    p: &screen::Screen,
    deck: Option<&Deck>,
    events: &broadcast::Sender<luneodeck_core::ipc::Event>,
) {
    let _ = events.send(luneodeck_core::ipc::Event::config_changed(p.status(deck)));
}

fn on_gesture(
    p: &mut screen::Screen,
    deck: &mut Option<Deck>,
    g: gesture::Gesture,
    events: &broadcast::Sender<luneodeck_core::ipc::Event>,
) {
    tracing::info!(gesture = ?g, "gesture");
    if let Some(d) = deck {
        p.on_gesture(d, g);
        if let Some(slot) = p.take_learned() {
            let ev = luneodeck_core::ipc::Event::slot_pressed(p.status(Some(d)), slot);
            let _ = events.send(ev);
        }
    }
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(t) => tokio::time::sleep_until(t.into()).await,
        None => std::future::pending().await,
    }
}

fn spawn_hotplug(hotplug_tx: mpsc::UnboundedSender<DeckEvent>) -> Result<()> {
    // The udev monitor is not `Sync`, so it gets its own single-threaded runtime.
    std::thread::Builder::new()
        .name("hotplug".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .build();
            let res = rt
                .map_err(anyhow::Error::from)
                .and_then(|rt| rt.block_on(device::watch_hotplug(hotplug_tx)));
            if let Err(e) = res {
                tracing::error!(error = %e, "hotplug watcher stopped");
            }
        })?;
    Ok(())
}

fn try_connect(p: &mut screen::Screen, tx: &mpsc::UnboundedSender<DeckEvent>) -> Option<Deck> {
    match device::connect() {
        Ok(mut d) => {
            tracing::info!(serial = %d.serial, model = d.model.display_name(), "deck connected");
            p.set_model(d.model);
            if let Err(e) = p.draw(&mut d) {
                tracing::warn!(error = %e, "initial draw failed");
            }
            if let Err(e) = d.start_input(tx.clone()) {
                tracing::error!(error = %e, "starting input failed");
                return None;
            }
            Some(d)
        }
        Err(e) => {
            tracing::info!(reason = %e, "waiting for a Stream Deck");
            None
        }
    }
}

/// Shell notification on plug-in; not at login with the deck already there.
fn notify_connected(runner: &dyn luneodeck_core::CommandRunner, deck: &Deck) {
    runner.notify(&luneodeck_core::Notification::new(
        format!("{} connected", deck.model.display_name()),
        "",
        false,
    ));
}

/// Returns whether setup ran (first start after installing this version).
fn first_start_setup() -> bool {
    use luneodeck_core::setup;
    let paths = match setup::Paths::detect() {
        Ok(p) if setup::needed(&p) => p,
        Ok(_) => return false,
        Err(e) => {
            tracing::warn!(error = %e, "setup skipped");
            return false;
        }
    };
    match setup::install(&paths) {
        Ok(done) => tracing::info!(?done, "setup done"),
        Err(e) => tracing::warn!(error = %e, "setup failed"),
    }
    true
}
