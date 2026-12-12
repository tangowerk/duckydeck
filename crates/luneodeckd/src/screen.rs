//! Draws the active profile and turns gestures into navigation.
//!
//! Label and icon come from the binding, else the action catalog, else the
//! action id. Catalog actions run detached; dial actions go to the
//! [`levels`](crate::levels) worker.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use image::RgbImage;
use luneodeck_core::app_audio;
use luneodeck_core::catalog::{Catalog, Confirm, Exec, Native};
use luneodeck_core::compound::{self, MULTI_ACTION, PROFILE_ACTION, Step, TOGGLE_ACTION};
use luneodeck_core::config::{Binding, FOLDER_ACTION, Store};
use luneodeck_core::context::Context as WindowContext;
use luneodeck_core::dial::{APP_VOLUME_ACTION, AudioOp, Dial, Levels};
use luneodeck_core::hypr::{self, WorkspaceState, Workspaces};
use luneodeck_core::icons;
use luneodeck_core::ipc;
use luneodeck_core::media::{self, MediaKey, Players, Status};
use luneodeck_core::model::{Model, SEGMENT_W};
use luneodeck_core::nav::{BACK_ACTION, Nav, PAGE_ACTION, PAGE_SCROLL_ACTION, Press};
use luneodeck_core::render::{GlyphView, KeyView, MediaView, Renderer, SegmentView};
use luneodeck_core::script::{self, Script};
use luneodeck_core::status::Trigger;
use luneodeck_core::theme::{Role, Theme};
use luneodeck_core::toggle;
use luneodeck_core::{CommandRunner, TokioRunner};
use tokio::sync::mpsc::UnboundedSender;

use crate::device::{Deck, DeckEvent};
use crate::gesture::{Control, Gesture};
use crate::hyprland;
use crate::levels::Job;
use crate::mpris;
use crate::scripts;
use crate::surface::{KEY_SIZE, STRIP_H};
use crate::system;
use crate::texts::{self, Texts};
use crate::toggles::Toggles;

/// Minimum horizontal travel for a strip swipe to change the page. The
/// device reports only ~50-100 px for a quick swipe (measured).
const SWIPE_MIN: u16 = 40;
/// How long dial values replace the media view after touching a dial.
const OVERLAY: Duration = Duration::from_secs(2);
/// Media view refresh while playing (progress and time).
const MEDIA_TICK: Duration = Duration::from_secs(1);
/// The media view stays this long after playback stops: players report a
/// short pause while seeking.
const MEDIA_HOLD: Duration = Duration::from_millis(1500);

/// Channels to the background tasks.
/// Profile, page, folder and key of a toggle.
type ToggleSlot = (String, usize, Option<String>, u8);

pub struct Tasks {
    pub jobs: UnboundedSender<Job>,
    pub media: UnboundedSender<mpris::Press>,
    pub hypr: UnboundedSender<hyprland::Request>,
    pub toggles: UnboundedSender<String>,
    pub texts: UnboundedSender<texts::Msg>,
    pub scripts: UnboundedSender<scripts::Msg>,
    /// Delayed multi-action steps back into the main loop.
    pub events: UnboundedSender<DeckEvent>,
}

const APP_ACTION: &str = "launcher.app";

/// A built-in icon, or an app or user icon loaded from disk (SVG or PNG).
enum Icon {
    Builtin(&'static [u8]),
    App(Rc<[u8]>),
}

impl std::ops::Deref for Icon {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Icon::Builtin(b) => b,
            Icon::App(a) => a,
        }
    }
}

pub struct Screen {
    renderer: Renderer,
    theme: Theme,
    store: Store,
    nav: Nav,
    catalog: Catalog,
    /// Catalog ids that cannot run here; shown with a warning icon.
    unavailable: BTreeSet<String>,
    /// Icons of `launcher.app` apps by desktop-entry id, `None` if not found.
    app_icons: RefCell<HashMap<String, Option<Rc<[u8]>>>>,
    /// Names of `launcher.app` apps by desktop-entry id, `None` if not found.
    app_names: RefCell<HashMap<String, Option<String>>>,
    jobs: UnboundedSender<Job>,
    levels: Levels,
    /// App picked per app-volume dial (pressed turn); kept while the app
    /// is silent.
    app_picks: HashMap<ToggleSlot, String>,
    /// Encoder held while picking an app: its segment shows "‹ app ›".
    picking: Option<u8>,
    media_tx: UnboundedSender<mpris::Press>,
    players: Players,
    /// Dial values are shown instead of the media view until then.
    overlay_until: Option<Instant>,
    /// Next media view refresh; `Some` while the strip shows it.
    media_tick: Option<Instant>,
    /// Player last shown in the media view and until when it stays.
    media_hold: Option<(String, Instant)>,
    /// Lua dispatchers for the [`hyprland`](crate::hyprland) task.
    hypr_tx: UnboundedSender<hyprland::Request>,
    workspaces: Workspaces,
    toggles: Toggles,
    /// Pressed toggle actions for the [`toggles`](crate::toggles) task.
    toggle_tx: UnboundedSender<String>,
    texts: Texts,
    text_tx: UnboundedSender<texts::Msg>,
    /// Scripts found in the script directory, by action id.
    scripts: BTreeMap<String, Script>,
    /// What scripts want their keys to show.
    script_states: scripts::States,
    script_tx: UnboundedSender<scripts::Msg>,
    /// Automatic profile switching by active window.
    context: WindowContext,
    /// Next state index of toggle keys, until the config reloads.
    toggled: HashMap<ToggleSlot, usize>,
    events_tx: UnboundedSender<DeckEvent>,
    /// IPC `set_brightness` override until the next config change.
    brightness: Option<u8>,
    preview_rev: u64,
    /// Open `learn` connections; while > 0 the deck only selects slots.
    learners: usize,
    /// Slot touched in learn mode, picked up by the main loop.
    learned: Option<ipc::SlotPress>,
}

impl Screen {
    pub fn new(
        font: Option<Vec<u8>>,
        store: Store,
        catalog: Catalog,
        unavailable: BTreeSet<String>,
        tasks: Tasks,
    ) -> Result<Self> {
        let theme = load_theme().unwrap_or_else(Theme::builtin);
        let nav = Nav::new(&store.current);
        let context = WindowContext::new(&store.current);
        let mut screen = Self {
            renderer: Renderer::new(font.into_iter().collect()),
            theme,
            store,
            nav,
            catalog,
            app_icons: RefCell::default(),
            app_names: RefCell::default(),
            unavailable,
            jobs: tasks.jobs,
            levels: Levels::default(),
            app_picks: HashMap::new(),
            picking: None,
            media_tx: tasks.media,
            players: Players::default(),
            overlay_until: None,
            media_tick: None,
            media_hold: None,
            hypr_tx: tasks.hypr,
            workspaces: Workspaces::default(),
            toggles: Toggles::new(),
            toggle_tx: tasks.toggles,
            texts: Texts::new(),
            text_tx: tasks.texts,
            scripts: BTreeMap::new(),
            script_states: scripts::States::new(),
            script_tx: tasks.scripts,
            context,
            toggled: HashMap::new(),
            events_tx: tasks.events,
            brightness: None,
            preview_rev: 0,
            learners: 0,
            learned: None,
        };
        screen.sync_scripts(true);
        Ok(screen)
    }

    /// Re-reads the script directory and tells the script task which
    /// scripts the profiles use; only on changes unless `force`d.
    fn sync_scripts(&mut self, force: bool) {
        let found = script::dir()
            .map(|d| script::discover(&d))
            .unwrap_or_default();
        if !force && found == self.scripts {
            return;
        }
        self.scripts = found;
        let used = script::used(&self.store.current)
            .into_iter()
            .filter_map(|(id, args)| {
                Some((self.scripts.get(&id)?.clone(), script::args_json(&args)))
            })
            .collect();
        let _ = self.script_tx.send(scripts::Msg::Sync(used));
    }

    /// Swaps the label font; `None` keeps the current one.
    pub fn set_font(&mut self, font: Option<Vec<u8>>) {
        if let Some(f) = font {
            self.renderer = Renderer::new(vec![f]);
        }
    }

    /// Keeps the previous theme if the new one cannot be read; returns
    /// whether the theme changed.
    pub fn reload_theme(&mut self) -> bool {
        match load_theme() {
            Some(t) if t != self.theme => {
                self.theme = t;
                true
            }
            _ => false,
        }
    }

    /// Font family from `config.toml` (`None` = the system's sans-serif).
    pub fn font_family(&self) -> Option<String> {
        self.store.current.config.font.clone()
    }

    /// A deck connected: show the profiles made for its model.
    pub fn set_model(&mut self, model: Model) {
        if !self.store.set_model(model) {
            return;
        }
        tracing::info!(model = model.id(), "using profiles for model");
        self.toggled.clear();
        self.app_picks.clear();
        self.context.reload(&self.store.current, true);
        let wanted = self.context.wanted().to_owned();
        if self.nav.set_profile(&self.store.current, &wanted).is_err() {
            self.nav = Nav::new(&self.store.current);
        }
    }

    /// Returns whether the deck needs a redraw.
    pub fn reload_config(&mut self, runner: &dyn CommandRunner) -> bool {
        let configured = self.store.current.config.profile.clone();
        if !self.store.reload(runner) {
            self.sync_scripts(false);
            return false;
        }
        self.sync_scripts(true);
        luneodeck_core::check::notify_problems(&self.store.all, &self.catalog, runner);
        self.app_icons.borrow_mut().clear();
        self.app_names.borrow_mut().clear();
        self.brightness = None;
        self.toggled.clear();
        let reset = self.store.current.config.profile != configured;
        self.context.reload(&self.store.current, reset);
        let wanted = self.context.wanted().to_owned();
        if wanted != self.nav.profile {
            // `profile` in config.toml or a `match` changed: switch.
            if let Err(e) = self.nav.set_profile(&self.store.current, &wanted) {
                tracing::warn!(error = %e, "profile switch after reload failed");
            }
        } else {
            self.nav.reconcile(&self.store.current);
        }
        let c = &self.store.current;
        tracing::info!(
            profile = %self.nav.profile,
            profiles = c.profiles.len(),
            "config reloaded"
        );
        true
    }

    pub fn draw(&mut self, deck: &mut Deck) -> Result<()> {
        deck.out.set_brightness(self.brightness())?;
        self.draw_keys(deck)?;
        self.draw_strip(deck)
    }

    fn brightness(&self) -> u8 {
        self.brightness
            .unwrap_or(self.store.current.config.brightness)
    }

    pub fn status(&self, deck: Option<&Deck>) -> ipc::Status {
        let c = &self.store.current;
        ipc::Status {
            connected: deck.is_some(),
            serial: deck.map(|d| d.serial.clone()),
            device: self.store.model(),
            profile: self.nav.profile.clone(),
            profiles: c.profiles.keys().cloned().collect(),
            page: self.nav.page + 1,
            pages: c
                .profiles
                .get(&self.nav.profile)
                .map_or(0, |p| p.pages.len()),
            folder: self.nav.folder.clone(),
            brightness: self.brightness(),
        }
    }

    /// Every action the editor offers, with availability on this system.
    pub fn actions(&self) -> Vec<luneodeck_core::library::Item> {
        let scripts = script::dir()
            .map(|d| script::discover(&d))
            .unwrap_or_default();
        luneodeck_core::library::items(&self.catalog, &self.unavailable, &scripts)
    }

    /// The configuration for `get_config`: every profile or one.
    pub fn config_view(
        &self,
        profile: Option<&str>,
    ) -> std::result::Result<ipc::ConfigView, String> {
        let problems = luneodeck_core::check::problems(&self.store.all, &self.catalog);
        ipc::ConfigView::new(
            self.store.dir(),
            &self.store.all,
            profile,
            problems,
            self.store.error.clone(),
        )
    }

    /// Writes one slot of a profile file (`set_slot`); the caller reloads.
    pub fn set_slot(
        &self,
        profile: &str,
        at: luneodeck_core::edit::Location,
        kind: luneodeck_core::library::Slot,
        index: usize,
        binding: Option<&serde_json::Value>,
    ) -> std::result::Result<(), String> {
        use luneodeck_core::edit;
        let slot = edit::SlotRef {
            at,
            kind: match kind {
                luneodeck_core::library::Slot::Key => edit::Kind::Key,
                luneodeck_core::library::Slot::Dial => edit::Kind::Dial,
            },
            index,
        };
        edit::apply(self.store.dir(), profile, &self.catalog, |src| {
            edit::set(src, &slot, binding)
        })
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    /// Renders a page or folder of any profile into `dir`, replacing the
    /// previous preview.
    pub fn preview(
        &mut self,
        dir: &std::path::Path,
        profile: &str,
        page: Option<usize>,
        folder: Option<String>,
    ) -> Result<ipc::Preview> {
        let p = self
            .store
            .all
            .profiles
            .get(profile)
            .with_context(|| format!("unknown profile {profile:?}"))?;
        if let Some(f) = &folder
            && !p.folders.contains_key(f)
        {
            anyhow::bail!("unknown folder {f:?}");
        }
        let page = match page.unwrap_or(1).checked_sub(1) {
            Some(n) if n < p.pages.len() => n,
            _ => anyhow::bail!("profile {profile:?} has {} page(s)", p.pages.len()),
        };
        let nav = Nav {
            profile: profile.to_owned(),
            page,
            folder,
        };
        self.preview_rev += 1;
        let rev = self.preview_rev;
        std::fs::create_dir_all(dir).context("create preview dir")?;
        for e in std::fs::read_dir(dir)?.flatten() {
            let _ = std::fs::remove_file(e.path());
        }
        let write = |name: String, img: RgbImage| -> Result<std::path::PathBuf> {
            let path = dir.join(format!("{name}-{rev}.png"));
            img.save_with_format(&path, image::ImageFormat::Png)
                .with_context(|| format!("write {}", path.display()))?;
            Ok(path)
        };
        let model = p.device;
        let mut keys = Vec::new();
        for i in 0..model.keys() as u8 {
            let img = self.key_image(&nav, i, false)?;
            keys.push(write(format!("key{i}"), img)?);
        }
        let mut dials = Vec::new();
        for i in 0..model.dials() as u8 {
            let img = self.segment_image(&nav, i, false)?;
            dials.push(write(format!("dial{i}"), img)?);
        }
        Ok(ipc::Preview { rev, keys, dials })
    }

    /// Applies an IPC command; `Status` and `Subscribe` change nothing,
    /// `Reload` is handled by the main loop (it needs async font lookup).
    pub fn command(
        &mut self,
        deck: Option<&mut Deck>,
        cmd: &ipc::Command,
    ) -> std::result::Result<(), String> {
        let press = match cmd {
            ipc::Command::Status
            | ipc::Command::Subscribe
            | ipc::Command::Reload
            | ipc::Command::ListActions
            | ipc::Command::Preview { .. }
            | ipc::Command::GetConfig { .. }
            | ipc::Command::SetSlot { .. } => {
                return Ok(());
            }
            ipc::Command::Learn => {
                self.learners += 1;
                tracing::info!("learn mode on");
                return Ok(());
            }
            ipc::Command::SetProfile { profile } => {
                let press = self.nav.set_profile(&self.store.current, profile)?;
                self.context.set_manual(profile);
                press
            }
            ipc::Command::SetPage { page } => self.nav.set_page(
                &self.store.current,
                page.checked_sub(1).ok_or("pages start at 1")?,
            )?,
            ipc::Command::SetBrightness { brightness } => {
                if *brightness > 100 {
                    return Err("brightness must be 0-100".into());
                }
                self.brightness = Some(*brightness);
                if let Some(d) = deck {
                    d.out
                        .set_brightness(*brightness)
                        .map_err(|e| e.to_string())?;
                }
                return Ok(());
            }
        };
        if press == Press::Navigated
            && let Some(d) = deck
        {
            self.draw(d).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// A window got focus; returns whether the profile changed.
    pub fn focus(&mut self, class: &str, title: &str) -> bool {
        let wanted = self.context.focus(class, title);
        if self.learners > 0 {
            return false;
        }
        if wanted == self.nav.profile {
            return false;
        }
        tracing::info!(profile = wanted, class, "switching profile for window");
        let wanted = wanted.to_owned();
        self.nav
            .set_profile(&self.store.current, &wanted)
            .is_ok_and(|p| p == Press::Navigated)
    }

    pub fn draw_keys(&mut self, deck: &mut Deck) -> Result<()> {
        let keys = self.store.model().keys() as u8;
        (0..keys).try_for_each(|i| self.key(deck, i, false))?;
        deck.out.flush()
    }

    /// Returns whether a shown media key changed its icon.
    pub fn set_media(&mut self, players: Players) -> bool {
        let keys = self.nav.keys(&self.store.current);
        let icons = |ps: &Players| {
            keys.iter()
                .flatten()
                .filter_map(|b| Some((MediaKey::from_binding(b)?, b)))
                .map(|(k, b)| (k.icon(playing(ps, b)), enabled(ps, k, b)))
                .collect::<Vec<_>>()
        };
        let before = icons(&self.players);
        let after = icons(&players);
        let states = |ps: &Players| {
            ps.list
                .iter()
                .map(|p| (p.name.clone(), p.status))
                .collect::<Vec<_>>()
        };
        if states(&self.players) != states(&players) {
            let _ = self.text_tx.send(texts::Msg::Event(Trigger::Media));
        }
        let strip_before = self.playing_now().cloned();
        self.players = players;
        let strip_after = self.playing_now().cloned();
        before != after || strip_before != strip_after
    }

    pub fn draw_strip(&mut self, deck: &mut Deck) -> Result<()> {
        if !self.store.model().has_strip() {
            return Ok(());
        }
        let now = Instant::now();
        if self.overlay_until.is_some_and(|t| t <= now) {
            self.overlay_until = None;
        }
        if self.overlay_until.is_none()
            && let Some(p) = self.media_player(now)
        {
            if p.status == Status::Playing {
                self.media_hold = Some((p.name.clone(), now + MEDIA_HOLD));
            }
            let time = p.time_text(now);
            let view = MediaView {
                icon: icons::get("play"),
                title: p.title.as_deref().unwrap_or(p.short_name()),
                artist: p.artist.as_deref(),
                time: time.as_deref(),
                progress: p.progress(now),
            };
            let width = self.store.model().strip_width();
            let img = to_image(self.renderer.media(&self.theme, &view, width)?)?;
            self.media_tick = Some(now + MEDIA_TICK);
            deck.out.set_strip(0, &img)?;
        } else {
            self.media_tick = None;
            let dials = self.store.model().dials() as u8;
            (0..dials).try_for_each(|seg| self.segment(deck, seg, false))?;
        }
        deck.out.flush()
    }

    /// The player for the media view: the playing one, else the one shown
    /// last while its hold lasts.
    fn media_player(&self, now: Instant) -> Option<media::Player> {
        if let Some(p) = self.playing_now() {
            return Some(p.clone());
        }
        let (name, until) = self.media_hold.as_ref()?;
        if *until <= now {
            return None;
        }
        self.players.list.iter().find(|p| &p.name == name).cloned()
    }

    /// The player shown on the strip: the active one, if it is playing.
    fn playing_now(&self) -> Option<&media::Player> {
        self.players
            .active(None)
            .filter(|p| p.status == Status::Playing)
    }

    /// When the strip needs the next redraw without an event.
    pub fn strip_deadline(&self) -> Option<Instant> {
        if let Some(t) = self.overlay_until {
            return Some(t);
        }
        let hold = self.media_hold.as_ref().map(|(_, t)| *t);
        match (self.media_tick, hold) {
            (Some(a), Some(b)) if self.playing_now().is_none() => Some(a.min(b)),
            (a, _) => a,
        }
    }

    /// Dial values become visible (or stay visible) for [`OVERLAY`].
    fn touch_dials(&mut self, deck: &mut Deck) -> Result<()> {
        let was = self.overlay_until.is_some() || self.media_tick.is_none();
        let now = Instant::now();
        self.overlay_until = self.media_player(now).map(|_| now + OVERLAY);
        if was { Ok(()) } else { self.draw_strip(deck) }
    }

    /// Returns whether a shown workspace key or the scroll dial changed.
    pub fn set_workspaces(&mut self, ws: Workspaces) -> bool {
        let c = &self.store.current;
        let shown = |w: &Workspaces| {
            let keys = self.nav.keys(c);
            let dials = self.nav.dials(c);
            let keys: Vec<_> = keys
                .iter()
                .flatten()
                .filter_map(hypr::workspace_of)
                .map(|n| w.state(n))
                .collect();
            let scroll = dials
                .iter()
                .flatten()
                .any(|b| b.action == hypr::SCROLL_ACTION)
                .then_some(w.active);
            (keys, scroll)
        };
        let changed = shown(&self.workspaces) != shown(&ws);
        self.workspaces = ws;
        changed
    }

    /// Returns whether a shown key changed.
    pub fn set_toggles(&mut self, t: Toggles) -> bool {
        let keys = self.nav.keys(&self.store.current);
        let changed = keys
            .iter()
            .flatten()
            .any(|b| self.toggles.get(&b.action) != t.get(&b.action));
        self.toggles = t;
        changed
    }

    /// Returns whether a shown key changed.
    pub fn set_texts(&mut self, t: Texts) -> bool {
        let keys = self.nav.keys(&self.store.current);
        let changed = keys
            .iter()
            .flatten()
            .any(|b| self.texts.get(&b.action) != t.get(&b.action));
        self.texts = t;
        changed
    }

    /// Returns whether a shown key or dial changed.
    pub fn set_scripts(&mut self, s: scripts::States) -> bool {
        let c = &self.store.current;
        let changed = self
            .nav
            .keys(c)
            .iter()
            .chain(self.nav.dials(c).iter())
            .flatten()
            .any(|b| self.script_states.get(&b.action) != s.get(&b.action));
        self.script_states = s;
        changed
    }

    /// A script action shows its live label and icon, else the profile's,
    /// else its header's.
    fn scripted(&self, mut b: Binding) -> Binding {
        let Some(s) = self.scripts.get(&b.action) else {
            return b;
        };
        let state = self.script_states.get(&b.action);
        b.label = state
            .and_then(|st| st.label.clone())
            .or(b.label)
            .or_else(|| Some(s.label.clone()));
        b.icon = state
            .and_then(|st| st.icon.clone())
            .or(b.icon)
            .or_else(|| Some(s.icon.clone()));
        b
    }

    fn script_event(&self, b: &Binding, ev: impl FnOnce(serde_json::Value) -> script::Event) {
        let ev = ev(script::args_json(&b.args));
        let _ = self
            .script_tx
            .send(scripts::Msg::Event(b.action.clone(), ev));
    }

    /// The script binding on encoder `seg`, if it has one.
    fn dial_script(&self, seg: u8) -> Option<Binding> {
        self.nav
            .dial(&self.store.current, usize::from(seg))
            .filter(|b| b.action.starts_with(script::PREFIX))
    }

    /// Next full second of a shown recording time, if any.
    pub fn key_deadline(&self) -> Option<Instant> {
        let now = SystemTime::now();
        self.nav
            .keys(&self.store.current)
            .iter()
            .flatten()
            .filter_map(|b| self.toggles.get(&b.action)?.since)
            .map(|since| {
                let elapsed = now.duration_since(since).unwrap_or_default();
                Instant::now() + Duration::from_secs(1)
                    - Duration::from_nanos(elapsed.subsec_nanos().into())
            })
            .min()
    }

    /// Returns whether a shown dial changed.
    pub fn set_levels(&mut self, levels: Levels) -> bool {
        let old = std::mem::replace(&mut self.levels, levels);
        let dials = self.nav.dials(&self.store.current);
        let apps = dials
            .iter()
            .flatten()
            .any(|b| b.action == APP_VOLUME_ACTION);
        (apps && old.streams != self.levels.streams)
            || dials
                .iter()
                .flatten()
                .filter_map(Dial::from_binding)
                .any(|d| old.of(&d) != self.levels.of(&d))
    }

    pub fn learn_ended(&mut self) {
        self.learners = self.learners.saturating_sub(1);
        if self.learners == 0 {
            tracing::info!("learn mode off");
        }
    }

    /// The slot touched in learn mode since the last call.
    pub fn take_learned(&mut self) -> Option<ipc::SlotPress> {
        self.learned.take()
    }

    /// Segment (and dial) under strip position `x`.
    fn strip_segment(&self, x: u16) -> u8 {
        let last = self.store.model().dials().saturating_sub(1);
        u8::try_from((usize::from(x) / SEGMENT_W as usize).min(last)).unwrap_or(0)
    }

    /// Learn mode: presses select slots instead of running actions.
    fn learn(&mut self, g: &Gesture) -> bool {
        use luneodeck_core::library::Slot;
        let slot = match *g {
            Gesture::Tap(Control::Key(i)) | Gesture::LongPress(Control::Key(i)) => (Slot::Key, i),
            Gesture::Tap(Control::Encoder(i))
            | Gesture::LongPress(Control::Encoder(i))
            | Gesture::Twist { encoder: i, .. } => (Slot::Dial, i),
            Gesture::StripTap(x, _) | Gesture::StripLongPress(x, _) => {
                (Slot::Dial, self.strip_segment(x))
            }
            _ => return false,
        };
        self.learned = Some(ipc::SlotPress {
            kind: slot.0,
            index: usize::from(slot.1) + 1,
        });
        true
    }

    pub fn on_gesture(&mut self, deck: &mut Deck, g: Gesture) {
        if self.learners > 0 && self.learn(&g) {
            return;
        }
        let res = match g {
            Gesture::Down(Control::Key(i)) => self.key(deck, i, true),
            Gesture::Up(Control::Key(i)) => self.key(deck, i, false),
            Gesture::Down(Control::Encoder(i)) => self
                .touch_dials(deck)
                .and_then(|()| self.segment(deck, i, true)),
            Gesture::Up(Control::Encoder(i)) => {
                self.picking = None;
                self.touch_dials(deck)
                    .and_then(|()| self.segment(deck, i, false))
            }
            Gesture::Tap(Control::Encoder(i)) | Gesture::LongPress(Control::Encoder(i))
                if let Some(b) = self.dial_script(i) =>
            {
                let long = matches!(g, Gesture::LongPress(_));
                self.script_event(&b, |args| match long {
                    true => script::Event::LongPress { args },
                    false => script::Event::Press { args },
                });
                return;
            }
            Gesture::Twist { encoder, delta, .. } if let Some(b) = self.dial_script(encoder) => {
                self.script_event(&b, |args| script::Event::Twist {
                    delta: i32::from(delta),
                    args,
                });
                self.touch_dials(deck)
            }
            Gesture::Tap(Control::Key(i)) => self.press(deck, i, false),
            Gesture::LongPress(Control::Key(i)) => self.press(deck, i, true),
            Gesture::Tap(Control::Encoder(i)) if self.dial_is(i, PAGE_SCROLL_ACTION) => {
                let press = self.nav.first_page();
                self.handle(deck, press, false)
            }
            Gesture::Twist {
                encoder,
                delta,
                pressed: true,
            } if self.dial_is(encoder, APP_VOLUME_ACTION) => self.pick_app(deck, encoder, delta),
            Gesture::Twist { encoder, delta, .. } if self.dial_is(encoder, PAGE_SCROLL_ACTION) => {
                let press = self.nav.step_page(&self.store.current, isize::from(delta));
                self.handle(deck, press, false)
            }
            Gesture::Tap(Control::Encoder(i)) => {
                if self.is_scroll(i) {
                    self.dispatch(hypr::SCROLL_PRESS.to_owned());
                } else {
                    self.dial_job(i, Job::Press);
                }
                return;
            }
            Gesture::Twist { encoder, delta, .. } => {
                if self.is_scroll(encoder) {
                    if let Some(d) = hypr::scroll(i32::from(delta)) {
                        self.dispatch(d);
                    }
                } else {
                    self.dial_job(encoder, |d| Job::Twist(d, i32::from(delta)));
                }
                self.touch_dials(deck)
            }
            Gesture::PageStep(dir) => {
                let press = self.nav.step_page(&self.store.current, isize::from(dir));
                self.handle(deck, press, false)
            }
            Gesture::StripSwipe((x0, _), (x1, _)) if x0.abs_diff(x1) >= SWIPE_MIN => {
                let press = self
                    .nav
                    .step_page(&self.store.current, if x1 < x0 { 1 } else { -1 });
                self.handle(deck, press, false)
            }
            _ => return,
        };
        if let Err(e) = res.and_then(|()| deck.out.flush()) {
            tracing::warn!(error = %e, "deck update failed");
        }
    }

    /// Dial on encoder `seg`; an app-volume dial carries its picked app.
    fn dial(&self, seg: u8) -> Option<Dial> {
        let d = self
            .nav
            .dial(&self.store.current, usize::from(seg))
            .as_ref()
            .and_then(Dial::from_binding)?;
        Some(self.with_pick(seg, d))
    }

    /// App of an app-volume dial: picked on the deck, else from the
    /// profile, else the first playing app.
    fn with_pick(&self, seg: u8, d: Dial) -> Dial {
        match d {
            Dial::AppVolume { app, step } => Dial::AppVolume {
                app: self
                    .app_picks
                    .get(&toggle_slot(&self.nav, seg))
                    .cloned()
                    .or(app)
                    .or_else(|| app_audio::apps(&self.levels.streams).into_iter().next()),
                step,
            },
            d => d,
        }
    }

    /// Pressed turn on an app-volume dial: picks the next playing app.
    fn pick_app(&mut self, deck: &mut Deck, seg: u8, delta: i8) -> Result<()> {
        let Some(Dial::AppVolume { app, .. }) = self.dial(seg) else {
            return Ok(());
        };
        let apps = app_audio::apps(&self.levels.streams);
        if let Some(next) = app_audio::select(&apps, app.as_deref(), i32::from(delta)) {
            self.app_picks.insert(toggle_slot(&self.nav, seg), next);
        }
        self.picking = Some(seg);
        self.touch_dials(deck)
            .and_then(|()| self.segment(deck, seg, true))
    }

    fn is_scroll(&self, seg: u8) -> bool {
        self.dial_is(seg, hypr::SCROLL_ACTION)
    }

    fn dial_is(&self, seg: u8, action: &str) -> bool {
        self.nav
            .dial(&self.store.current, usize::from(seg))
            .as_ref()
            .is_some_and(|b| b.action == action)
    }

    fn dispatch(&self, lua: String) {
        let _ = self.hypr_tx.send(hyprland::Request::Dispatch(lua));
    }

    fn dial_job(&self, seg: u8, job: impl FnOnce(Dial) -> Job) {
        match self.dial(seg) {
            Some(d) => {
                let _ = self.jobs.send(job(d));
            }
            None => tracing::debug!(seg, "no dial action on this encoder"),
        }
    }

    fn press(&mut self, deck: &mut Deck, i: u8, long: bool) -> Result<()> {
        let mut press = self.nav.press_key(&self.store.current, usize::from(i));
        if let Press::Run(b) = &press
            && b.action == TOGGLE_ACTION
        {
            // Validated by the parser.
            let Ok(states) = compound::states(b) else {
                return Ok(());
            };
            let n = self.toggled.entry(self.toggle_slot(i)).or_default();
            press = Press::Run(states[*n].clone());
            *n = (*n + 1) % states.len();
            self.key(deck, i, false)?;
        }
        self.handle(deck, press, long)
    }

    fn toggle_slot(&self, i: u8) -> ToggleSlot {
        toggle_slot(&self.nav, i)
    }

    /// A toggle key shows the binding its next press runs.
    fn shown_in(&self, nav: &Nav, i: u8, b: Binding) -> Binding {
        if b.action != TOGGLE_ACTION {
            return b;
        }
        let n = self.toggled.get(&toggle_slot(nav, i)).copied().unwrap_or(0);
        match compound::states(&b) {
            Ok(states) => states[n].clone(),
            Err(_) => b,
        }
    }

    /// A delayed step of a multi action.
    pub fn run_step(&mut self, deck: &mut Deck, b: Binding, long: bool) {
        if let Err(e) = self.handle(deck, Press::Run(b), long) {
            tracing::warn!(error = %e, "multi action step failed");
        }
    }

    fn handle(&mut self, deck: &mut Deck, press: Press, long: bool) -> Result<()> {
        match press {
            Press::Run(b) if b.action == PROFILE_ACTION => {
                let Ok(profile) = compound::profile(&b) else {
                    return Ok(());
                };
                match self.nav.set_profile(&self.store.current, profile) {
                    Ok(_) => {
                        self.context.set_manual(profile);
                        self.draw(deck)
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "profile action failed");
                        Ok(())
                    }
                }
            }
            Press::Run(b) if b.action == MULTI_ACTION => {
                let Ok(steps) = compound::steps(&b) else {
                    return Ok(());
                };
                let tx = self.events_tx.clone();
                tokio::spawn(async move {
                    for s in steps {
                        match s {
                            Step::Delay(d) => tokio::time::sleep(d).await,
                            Step::Run(b) => {
                                if tx.send(DeckEvent::RunStep(b, long)).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                });
                Ok(())
            }
            Press::Navigated => {
                tracing::debug!(page = self.nav.page, folder = ?self.nav.folder, "navigated");
                self.draw(deck)
            }
            Press::Run(b) => {
                self.run(&b, long);
                Ok(())
            }
            Press::Nothing => Ok(()),
        }
    }

    /// Runs a catalog action detached. Failures are logged, never fatal.
    fn run(&self, b: &Binding, long: bool) {
        if b.action.starts_with(script::PREFIX) {
            self.script_event(b, |args| match long {
                true => script::Event::LongPress { args },
                false => script::Event::Press { args },
            });
            tracing::info!(action = %b.action, "script event sent");
            return;
        }
        if b.action == hypr::EQUALIZE_ACTION {
            let _ = self.hypr_tx.send(hyprland::Request::Equalize);
            return;
        }
        if let Some((dial, turn)) = Dial::from_key(b) {
            let job = match turn {
                Some(delta) => Job::Twist(dial, delta),
                None => Job::Press(dial),
            };
            let _ = self.jobs.send(job);
            return;
        }
        if let Some(key) = MediaKey::from_binding(b) {
            let wanted = media::wanted_player(b).map(str::to_owned);
            let _ = self.media_tx.send(mpris::Press { key, wanted });
            return;
        }
        let Some(entry) = self.catalog.get(&b.action) else {
            tracing::info!(action = %b.action, "action not implemented yet");
            return;
        };
        if self.unavailable.contains(&b.action) {
            tracing::warn!(action = %b.action, "action not available here");
            return;
        }
        if entry.confirm == Some(Confirm::LongPress) && !long {
            tracing::debug!(action = %b.action, "needs a long press");
            return;
        }
        let res = entry
            .exec(&b.action, &b.args)
            .map_err(anyhow::Error::from)
            .and_then(|exec| match exec {
                Exec::Command(spec) => {
                    let label = b.label.clone().unwrap_or_else(|| entry.label.clone());
                    let action = b.action.clone();
                    Ok(TokioRunner.spawn_watched(
                        &spec,
                        Box::new(move |reason| notify_failed(&action, &label, &reason)),
                    )?)
                }
                Exec::Dispatch(lua) => {
                    self.dispatch(lua);
                    Ok(())
                }
                Exec::Native(call) if call.call == Native::NextOutput => {
                    let _ = self.jobs.send(Job::Audio(AudioOp::NextSink));
                    Ok(())
                }
                Exec::Native(call) => {
                    let label = b.label.clone().unwrap_or_else(|| entry.label.clone());
                    let action = b.action.clone();
                    tokio::spawn(async move {
                        if let Err(e) = system::call(&call).await {
                            notify_failed(&action, &label, &format!("{e:#}"));
                        }
                    });
                    Ok(())
                }
            });
        if entry.state.is_some() {
            let _ = self.toggle_tx.send(b.action.clone());
        }
        if entry.text.is_some() {
            let _ = self.text_tx.send(texts::Msg::Press(b.action.clone()));
        }
        match res {
            Ok(()) => tracing::info!(action = %b.action, "action started"),
            Err(e) => tracing::warn!(action = %b.action, error = %e, "action failed"),
        }
    }

    fn key(&mut self, deck: &mut Deck, i: u8, pressed: bool) -> Result<()> {
        let nav = self.nav.clone();
        let img = self.key_image(&nav, i, pressed)?;
        deck.out.set_key(i, &img)
    }

    fn key_image(&mut self, nav: &Nav, i: u8, pressed: bool) -> Result<RgbImage> {
        let binding = nav
            .key(&self.store.all, usize::from(i))
            .map(|b| self.shown_in(nav, i, b))
            .map(|b| self.scripted(b));
        let bg = if pressed {
            Role::LighterBackground
        } else {
            Role::Background
        };
        if let Some(b) = binding.as_ref().filter(|b| b.icon.is_none())
            && let Some(n) = hypr::workspace_of(b)
        {
            let state = self.workspaces.state(n);
            let view = GlyphView {
                text: &n.to_string(),
                marked: state == WorkspaceState::Active,
                fg: match state {
                    WorkspaceState::Active => Role::Accent,
                    WorkspaceState::Occupied => Role::Foreground,
                    WorkspaceState::Empty => Role::Muted,
                },
                bg,
            };
            return to_image(self.renderer.glyph_key(&self.theme, &view)?);
        }
        let label = binding.as_ref().map(|b| self.label(b));
        let icon = binding.as_ref().and_then(|b| self.icon(b));
        let view = KeyView {
            icon: icon.as_deref(),
            label: label.as_deref(),
            fg: match binding
                .as_ref()
                .and_then(|b| Some((MediaKey::from_binding(b)?, b)))
            {
                Some((k, b)) if !enabled(&self.players, k, b) => Role::Muted,
                _ if binding.as_ref().is_some_and(|b| self.is_active(b)) => {
                    if binding.as_ref().is_some_and(|b| self.is_alert(b)) {
                        Role::Red
                    } else {
                        Role::Accent
                    }
                }
                _ => Role::Foreground,
            },
            bg: if pressed {
                Role::LighterBackground
            } else {
                Role::Background
            },
        };
        let img = to_image(self.renderer.key(&self.theme, &view)?)?;
        debug_assert_eq!(img.width(), KEY_SIZE);
        Ok(img)
    }

    /// Strip segment above encoder `seg`: icon and label of its dial, or
    /// its level once known.
    fn segment(&mut self, deck: &mut Deck, seg: u8, pressed: bool) -> Result<()> {
        if usize::from(seg) >= self.store.model().dials() {
            return Ok(());
        }
        let nav = self.nav.clone();
        let img = self.segment_image(&nav, seg, pressed)?;
        deck.out.set_strip(u16::from(seg) * SEGMENT_W as u16, &img)
    }

    fn segment_image(&mut self, nav: &Nav, seg: u8, pressed: bool) -> Result<RgbImage> {
        let binding = nav
            .dial(&self.store.all, usize::from(seg))
            .map(|b| self.scripted(b));
        let level = binding.as_ref().and_then(Dial::from_binding).map(|d| {
            let d = self.with_pick(seg, d);
            let l = self.levels.of(&d);
            (d, l)
        });
        // App volume: app name, dimmed with "–" while it plays nothing.
        let app = level.as_ref().and_then(|(d, (pct, muted))| match d {
            Dial::AppVolume { app: Some(app), .. } => {
                let streams = app_audio::matching(&self.levels.streams, app);
                let label = streams.first().and_then(|s| s.label()).unwrap_or(app);
                if self.picking == Some(seg) {
                    return Some((format!("‹ {label} ›"), !streams.is_empty()));
                }
                Some(match (pct, muted) {
                    (_, true) => (format!("{label} muted"), true),
                    (Some(p), false) => (format!("{label} {p}%"), true),
                    (None, false) => (format!("{label} –"), false),
                })
            }
            Dial::AppVolume { app: None, .. } => Some(("No audio".to_owned(), false)),
            _ => None,
        });
        let scroll = binding
            .as_ref()
            .filter(|b| b.action == hypr::SCROLL_ACTION)
            .and(self.workspaces.active);
        let pages = binding
            .as_ref()
            .filter(|b| b.action == PAGE_SCROLL_ACTION)
            .and_then(|_| self.store.all.profiles.get(&nav.profile))
            .map(|p| format!("{}/{}", nav.page + 1, p.pages.len()));
        let text = match &level {
            _ if app.is_some() => app.as_ref().map(|(t, _)| t.clone()),
            _ if scroll.is_some() => scroll.map(|n| n.to_string()),
            _ if pages.is_some() => pages,
            Some((_, (_, true))) => Some("Muted".to_owned()),
            Some((_, (Some(pct), false))) => Some(format!("{pct}%")),
            _ => binding.as_ref().map(|b| self.label(b)),
        };
        let icon = match (&binding, &level) {
            (Some(b), Some((d, (pct, muted)))) if b.icon.is_none() => {
                icons::get(dial_icon(d, *pct, *muted)).map(Icon::Builtin)
            }
            (b, _) => b.as_ref().and_then(|b| self.icon(b)),
        };
        let view = SegmentView {
            icon: icon.as_deref(),
            text: text.as_deref(),
            level: level
                .as_ref()
                .and_then(|(_, (pct, _))| *pct)
                .or_else(|| self.script_states.get(&binding.as_ref()?.action)?.value)
                .map(|p| f32::from(p) / 100.0),
            fg: if app.as_ref().is_some_and(|(_, playing)| !playing) {
                Role::Muted
            } else {
                Role::Accent
            },
            bg: if pressed {
                Role::LighterBackground
            } else {
                Role::Background
            },
        };
        let img = to_image(self.renderer.segment(&self.theme, &view)?)?;
        debug_assert_eq!(img.height(), STRIP_H);
        Ok(img)
    }

    /// Explicit label, else the app name for `launcher.app`, else the
    /// catalog label, else the folder name, else
    /// empty for other structure actions (the icon says it all), else the
    /// action name without its group.
    fn label(&self, b: &Binding) -> String {
        if let Some(since) = self.toggles.get(&b.action).and_then(|t| t.since) {
            let d = SystemTime::now().duration_since(since).unwrap_or_default();
            return toggle::elapsed_text(d);
        }
        if let Some(t) = self.texts.get(&b.action)
            && self
                .catalog
                .get(&b.action)
                .and_then(|e| e.text.as_ref()?.active.as_ref())
                .is_none()
        {
            return t.clone();
        }
        if let Some(l) = &b.label {
            return l.clone();
        }
        if b.action == APP_ACTION
            && let Some(app) = b.args.get("app").and_then(|v| v.as_str())
            && let Some(name) = self
                .app_names
                .borrow_mut()
                .entry(app.to_owned())
                .or_insert_with(|| luneodeck_core::apps::name(&luneodeck_core::apps::dirs(), app))
                .clone()
        {
            return name;
        }
        if let Some(e) = self.catalog.get(&b.action) {
            return e.label.clone();
        }
        if let Some((label, _)) = luneodeck_core::library::builtin(&b.action)
            && !b.action.starts_with("structure.")
        {
            return label.to_owned();
        }
        if b.action == FOLDER_ACTION {
            return b
                .args
                .get("folder")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_owned();
        }
        if b.action.starts_with("structure.") {
            return String::new();
        }
        let name = b.action.rsplit('.').next().unwrap_or(&b.action);
        let mut name = name.replace('_', " ");
        if let Some(n) = b.args.get("n").and_then(|v| v.as_integer()) {
            name = format!("{name} {n}");
        }
        name
    }

    /// Whether the status text equals the binding's value of the entry's
    /// `active` placeholder (e.g. the active power profile).
    /// Active state flagged `alert` in the catalog (e.g. recording).
    fn is_alert(&self, b: &Binding) -> bool {
        self.catalog
            .get(&b.action)
            .and_then(|e| e.state.as_ref())
            .is_some_and(|s| s.alert)
    }

    fn is_active(&self, b: &Binding) -> bool {
        if let Some(st) = self.script_states.get(&b.action) {
            return st.state;
        }
        if let Some(t) = self.toggles.get(&b.action) {
            return t.on;
        }
        let Some(e) = self.catalog.get(&b.action) else {
            return false;
        };
        let Some(name) = e.text.as_ref().and_then(|t| t.active.as_ref()) else {
            return false;
        };
        let value = b.args.get(name).or_else(|| e.defaults.get(name));
        value.and_then(|v| v.as_str()) == self.texts.get(&b.action).map(String::as_str)
    }

    /// A user icon for unknown explicit names, the app's own icon for
    /// `launcher.app`, else the built-in icon.
    fn icon(&self, b: &Binding) -> Option<Icon> {
        if let Some(name) = &b.icon
            && icons::get(name).is_none()
        {
            return self
                .app_icons
                .borrow_mut()
                .entry(format!("custom:{name}"))
                .or_insert_with(|| {
                    let dir = luneodeck_core::custom_icons::dir()?;
                    luneodeck_core::custom_icons::load(&dir, name).map(Rc::from)
                })
                .clone()
                .map(Icon::App);
        }
        if b.icon.is_none()
            && b.action == APP_ACTION
            && !self.unavailable.contains(&b.action)
            && let Some(app) = b.args.get("app").and_then(|v| v.as_str())
            && let Some(data) = self
                .app_icons
                .borrow_mut()
                .entry(app.to_owned())
                .or_insert_with(|| luneodeck_core::appicon::load(app).map(Rc::from))
                .clone()
        {
            return Some(Icon::App(data));
        }
        self.builtin_icon(b).map(Icon::Builtin)
    }

    /// Explicit icon, else a warning for disabled actions, else the catalog
    /// icon, else one derived from the action id.
    fn builtin_icon(&self, b: &Binding) -> Option<&'static [u8]> {
        if let Some(name) = &b.icon {
            return icons::get(name);
        }
        if self.unavailable.contains(&b.action) {
            return icons::get("warning");
        }
        if let Some(k) = MediaKey::from_binding(b) {
            return icons::get(k.icon(playing(&self.players, b)));
        }
        if let Some(e) = self.catalog.get(&b.action) {
            return icons::get(e.icon_name(&b.args, self.toggles.get(&b.action).map(|t| t.on)));
        }
        if let Some((_, icon)) = luneodeck_core::library::builtin(&b.action)
            && let Some(data) = icons::get(icon)
        {
            return Some(data);
        }
        let name = match b.action.as_str() {
            BACK_ACTION => "back".to_owned(),
            MULTI_ACTION => "multi-action".to_owned(),
            PAGE_ACTION => match b.args.get("to").and_then(|v| v.as_str()) {
                Some("prev") => "page-prev".to_owned(),
                _ => "page-next".to_owned(),
            },
            a => a.rsplit('.').next().unwrap_or(a).replace('_', "-"),
        };
        icons::get(&name)
    }
}

/// Whether the player a media key controls is playing.
fn playing(players: &Players, b: &Binding) -> bool {
    players
        .active(media::wanted_player(b))
        .is_some_and(|p| p.status == Status::Playing)
}

/// Whether the player a media key controls accepts it.
fn enabled(players: &Players, k: MediaKey, b: &Binding) -> bool {
    k.enabled(players.active(media::wanted_player(b)))
}

fn dial_icon(d: &Dial, pct: Option<u8>, muted: bool) -> &'static str {
    let low = pct.is_some_and(|p| p < 34);
    match d {
        Dial::Volume { .. } | Dial::AppVolume { .. } if muted => "volume-off",
        Dial::Volume { .. } | Dial::AppVolume { .. } if low => "volume-low",
        Dial::Volume { .. } | Dial::AppVolume { .. } => "volume",
        Dial::Mic if muted => "mic-off",
        Dial::Mic => "mic",
        Dial::Brightness { .. } if low => "brightness-low",
        Dial::Brightness { .. } => "brightness",
    }
}

fn toggle_slot(nav: &Nav, i: u8) -> ToggleSlot {
    (nav.profile.clone(), nav.page, nav.folder.clone(), i)
}

fn to_image(img: luneodeck_core::render::RgbImage) -> Result<RgbImage> {
    RgbImage::from_raw(img.width, img.height, img.data)
        .context("renderer returned a malformed image")
}

fn load_theme() -> Option<Theme> {
    match Theme::current() {
        Ok(t) => Some(t),
        Err(e) => {
            tracing::warn!(error = %e, "invalid theme.toml, keeping the last theme");
            None
        }
    }
}

/// Shell notification for a catalog command that failed right away.
fn notify_failed(action: &str, label: &str, reason: &str) {
    tracing::warn!(%action, %reason, "action failed");
    TokioRunner.notify(&luneodeck_core::Notification::new(
        format!("{label} failed"),
        reason,
        false,
    ));
}
