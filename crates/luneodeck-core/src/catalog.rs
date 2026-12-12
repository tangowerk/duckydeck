//! Declarative command actions from `actions/catalog.toml`.
//!
//! Each entry is "run a command (a Hyprland dispatch, or a native call to a
//! system service) + show an icon" and is executed through [`Entry::exec`].
//! Actions with real logic are Rust code elsewhere.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

use crate::command::CommandSpec;
use crate::status::TextSource;
use crate::toggle::StateSource;

/// The built-in catalog, embedded at build time.
pub const CATALOG: &str = include_str!("../../../actions/catalog.toml");

#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error("invalid catalog: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("action `{0}` needs exactly one of `run`, `dispatch` and `native`")]
    EmptyRun(String),
    #[error("action `{action}`: unknown native call `{call}` or wrong number of arguments")]
    BadNative { action: String, call: String },
    #[error("action `{action}` needs argument `{arg}`")]
    MissingArg { action: String, arg: String },
    #[error("action `{action}`: argument `{arg}` must be a string, number or bool")]
    BadArg { action: String, arg: String },
    #[error("action `{action}`: argument `{arg}` may only contain letters, digits and `_+-:`")]
    UnsafeArg { action: String, arg: String },
    #[error("action `{action}`: argument `{arg}` must be one of: {allowed}")]
    NotAChoice {
        action: String,
        arg: String,
        allowed: String,
    },
    #[error(
        "action `{0}`: `state` needs exactly one of `file`, `command` and `builtin`; `elapsed` needs `file`"
    )]
    BadState(String),
    #[error(
        "action `{0}`: `text` needs exactly one of `command` and `builtin`; `json` needs `command`"
    )]
    BadText(String),
    #[error("action `{0}`: `state` needs an `{{ on, off }}` icon")]
    StateIcon(String),
}

/// One icon, or one per toggle state.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum Icon {
    Single(String),
    Toggle { on: String, off: String },
}

impl Icon {
    /// Icon for a toggle state; `off` while the state is unknown.
    pub fn name(&self, on: Option<bool>) -> &str {
        match self {
            Self::Single(n) => n,
            Self::Toggle { on: n, .. } if on == Some(true) => n,
            Self::Toggle { off, .. } => off,
        }
    }

    pub fn names(&self) -> Vec<&str> {
        match self {
            Self::Single(n) => vec![n],
            Self::Toggle { on, off } => vec![on, off],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Confirm {
    /// Runs only on a long press; a tap does nothing.
    LongPress,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub label: String,
    pub icon: Icon,
    #[serde(default)]
    pub run: Vec<String>,
    /// Hyprland dispatcher in Lua (`hl.dsp.…`), sent over the IPC socket.
    pub dispatch: Option<String>,
    /// Native call (`[name, args…]`) the daemon makes itself, over D-Bus
    /// or the audio server, instead of starting a program.
    #[serde(default)]
    pub native: Vec<String>,
    /// Placeholders that take a whole dispatcher expression (`hl.dsp.…`)
    /// from the profile instead of a value inside a Lua string.
    #[serde(default)]
    pub raw: Vec<String>,
    /// Programs that must be on `PATH`; default: the program of `run`.
    /// Needed when `run` goes through a shell (`sh -c …`).
    #[serde(default)]
    pub requires: Vec<String>,
    pub confirm: Option<Confirm>,
    /// Placeholder values used when the binding does not set them.
    #[serde(default)]
    pub defaults: toml::Table,
    /// Allowed values per placeholder (offered as a choice in the editor).
    #[serde(default)]
    pub choices: BTreeMap<String, Vec<String>>,
    /// Where the toggle state comes from; needs an `{ on, off }` icon.
    pub state: Option<StateSource>,
    /// Status text shown instead of the label.
    pub text: Option<TextSource>,
    /// Icon per placeholder value, e.g. one per shell panel; beats `icon`.
    #[serde(default)]
    pub choice_icons: BTreeMap<String, BTreeMap<String, String>>,
}

impl Entry {
    /// Icon for a binding: by placeholder value (from `args`, then
    /// `defaults`), else by toggle state.
    pub fn icon_name(&self, args: &toml::Table, on: Option<bool>) -> &str {
        self.choice_icons
            .iter()
            .find_map(|(name, icons)| {
                let v = args.get(name).or_else(|| self.defaults.get(name))?;
                icons.get(v.as_str()?)
            })
            .map_or_else(|| self.icon.name(on), String::as_str)
    }

    /// What the action does, filling `{name}` placeholders from `args`, then
    /// `defaults`. Dispatch values are restricted so they stay inside their
    /// Lua string.
    pub fn exec(&self, id: &str, args: &toml::Table) -> Result<Exec, CatalogError> {
        if let Some(d) = &self.dispatch {
            return Ok(Exec::Dispatch(self.fill(id, d, args, true)?));
        }
        if let Some((name, rest)) = self.native.split_first() {
            let call = Native::parse(name).ok_or_else(|| CatalogError::BadNative {
                action: id.to_owned(),
                call: name.clone(),
            })?;
            let args = rest
                .iter()
                .map(|a| self.fill(id, a, args, false))
                .collect::<Result<_, _>>()?;
            return Ok(Exec::Native(NativeCall { call, args }));
        }
        let mut parts = self.run.iter().map(|a| self.fill(id, a, args, false));
        let program = parts
            .next()
            .ok_or_else(|| CatalogError::EmptyRun(id.to_owned()))??;
        Ok(Exec::Command(
            CommandSpec::new(program).args(parts.collect::<Result<Vec<_>, _>>()?),
        ))
    }

    /// Placeholder names in `run`/`dispatch`, in order of first use.
    pub fn placeholders(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for arg in self.run.iter().chain(&self.dispatch).chain(&self.native) {
            let mut rest = arg.as_str();
            while let Some(start) = rest.find('{') {
                let Some(len) = rest[start..].find('}') else {
                    break;
                };
                let name = &rest[start + 1..start + len];
                if is_placeholder(name) && !out.iter().any(|n| n == name) {
                    out.push(name.to_owned());
                }
                rest = &rest[start + 1..];
            }
        }
        out
    }

    fn fill(
        &self,
        id: &str,
        arg: &str,
        args: &toml::Table,
        lua: bool,
    ) -> Result<String, CatalogError> {
        let mut out = String::new();
        let mut rest = arg;
        while let Some(start) = rest.find('{') {
            let Some(len) = rest[start..].find('}') else {
                break;
            };
            let name = &rest[start + 1..start + len];
            // Lua tables (`{ mode = "x" }`) are not placeholders.
            if !is_placeholder(name) {
                out.push_str(&rest[..=start]);
                rest = &rest[start + 1..];
                continue;
            }
            let value = args
                .get(name)
                .or_else(|| self.defaults.get(name))
                .ok_or_else(|| CatalogError::MissingArg {
                    action: id.to_owned(),
                    arg: name.to_owned(),
                })?;
            let value = scalar(value).ok_or_else(|| CatalogError::BadArg {
                action: id.to_owned(),
                arg: name.to_owned(),
            })?;
            let unsafe_value = if self.raw.iter().any(|r| r == name) {
                !value.starts_with("hl.dsp.") || value.contains(['\n', '\r'])
            } else {
                lua && !value
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_+-:".contains(c))
            };
            if unsafe_value {
                return Err(CatalogError::UnsafeArg {
                    action: id.to_owned(),
                    arg: name.to_owned(),
                });
            }
            if let Some(allowed) = self.choices.get(name)
                && !allowed.contains(&value)
            {
                return Err(CatalogError::NotAChoice {
                    action: id.to_owned(),
                    arg: name.to_owned(),
                    allowed: allowed.join(", "),
                });
            }
            out.push_str(&rest[..start]);
            out.push_str(&value);
            rest = &rest[start + len + 1..];
        }
        out.push_str(rest);
        Ok(out)
    }

    /// The native call, if the entry is one.
    pub fn native_call(&self) -> Option<Native> {
        Native::parse(self.native.first()?)
    }

    /// Programs this entry needs on `PATH`; empty for Hyprland dispatches
    /// and native calls.
    pub fn programs(&self) -> Vec<&str> {
        if !self.requires.is_empty() {
            return self.requires.iter().map(String::as_str).collect();
        }
        self.run.first().map(String::as_str).into_iter().collect()
    }
}

/// How an entry is executed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Exec {
    Command(CommandSpec),
    /// Lua dispatcher expression for Hyprland.
    Dispatch(String),
    Native(NativeCall),
}

/// What the daemon can do itself (`native` in the catalog).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Native {
    /// Locks the session (logind).
    Lock,
    Suspend,
    Reboot,
    PowerOff,
    /// Ends the session (logind).
    Logout,
    /// Switches the Bluetooth adapter on or off (BlueZ).
    BluetoothPower,
    /// Sets the power profile given as argument (power-profiles-daemon).
    PowerProfile,
    /// Makes the next audio output the default one (audio server).
    NextOutput,
    /// Keyboard light one step up, after the highest off (logind).
    KeyboardBacklight,
}

impl Native {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "lock" => Self::Lock,
            "suspend" => Self::Suspend,
            "reboot" => Self::Reboot,
            "power-off" => Self::PowerOff,
            "logout" => Self::Logout,
            "bluetooth-power" => Self::BluetoothPower,
            "power-profile" => Self::PowerProfile,
            "next-output" => Self::NextOutput,
            "keyboard-backlight" => Self::KeyboardBacklight,
            _ => return None,
        })
    }

    /// Number of arguments the call takes.
    pub fn arity(self) -> usize {
        match self {
            Self::PowerProfile => 1,
            _ => 0,
        }
    }

    /// System-bus services that provide the call (one is enough); empty
    /// when it needs none.
    pub fn services(self) -> &'static [&'static str] {
        match self {
            Self::Lock
            | Self::Suspend
            | Self::Reboot
            | Self::PowerOff
            | Self::Logout
            | Self::KeyboardBacklight => &["org.freedesktop.login1"],
            Self::BluetoothPower => &["org.bluez"],
            Self::PowerProfile => &[POWER_PROFILES, POWER_PROFILES_OLD],
            Self::NextOutput => &[],
        }
    }
}

/// power-profiles-daemon's bus name since 0.20.
pub const POWER_PROFILES: &str = "org.freedesktop.UPower.PowerProfiles";
/// Its older bus name, still offered alongside.
pub const POWER_PROFILES_OLD: &str = "net.hadess.PowerProfiles";

/// A native call with its filled-in arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeCall {
    pub call: Native,
    pub args: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Catalog {
    entries: BTreeMap<String, Entry>,
}

impl Catalog {
    pub fn parse(src: &str) -> Result<Self, CatalogError> {
        let groups: BTreeMap<String, BTreeMap<String, Entry>> = toml::from_str(src)?;
        let entries: BTreeMap<String, Entry> = groups
            .into_iter()
            .flat_map(|(g, es)| es.into_iter().map(move |(n, e)| (format!("{g}.{n}"), e)))
            .collect();
        if let Some((id, _)) = entries.iter().find(|(_, e)| {
            [
                !e.run.is_empty(),
                e.dispatch.is_some(),
                !e.native.is_empty(),
            ]
            .iter()
            .filter(|&&set| set)
            .count()
                != 1
        }) {
            return Err(CatalogError::EmptyRun(id.clone()));
        }
        for (id, e) in &entries {
            let Some((name, args)) = e.native.split_first() else {
                continue;
            };
            if Native::parse(name).is_none_or(|n| n.arity() != args.len()) {
                return Err(CatalogError::BadNative {
                    action: id.clone(),
                    call: name.clone(),
                });
            }
        }
        if let Some((id, _)) = entries
            .iter()
            .find(|(_, e)| e.text.as_ref().is_some_and(|t| !t.is_valid()))
        {
            return Err(CatalogError::BadText(id.clone()));
        }
        for (id, e) in &entries {
            let Some(st) = &e.state else { continue };
            if !st.is_valid() {
                return Err(CatalogError::BadState(id.clone()));
            }
            if !matches!(e.icon, Icon::Toggle { .. }) {
                return Err(CatalogError::StateIcon(id.clone()));
            }
        }
        Ok(Self { entries })
    }

    pub fn builtin() -> Result<Self, CatalogError> {
        Self::parse(CATALOG)
    }

    pub fn get(&self, id: &str) -> Option<&Entry> {
        self.entries.get(id)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &Entry)> {
        self.entries.iter()
    }

    /// Ids of entries that cannot run here: a program is missing
    /// (`found` says whether a program is on `PATH`), the entry is a
    /// Hyprland dispatch and Hyprland is not running, or no system-bus
    /// service provides its native call (`service` says whether one is
    /// there).
    pub fn unavailable(
        &self,
        found: impl Fn(&str) -> bool,
        service: impl Fn(&str) -> bool,
        hyprland: bool,
    ) -> BTreeSet<String> {
        self.entries
            .iter()
            .filter(|(_, e)| {
                let services = e.native_call().map_or(&[][..], Native::services);
                (e.dispatch.is_some() && !hyprland)
                    || e.programs().into_iter().any(|p| !found(p))
                    || (!services.is_empty() && !services.iter().any(|s| service(s)))
            })
            .map(|(id, _)| id.clone())
            .collect()
    }
}

fn is_placeholder(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Whether `program` is an executable file on `PATH` (or a path to one).
pub fn on_path(program: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let executable = |p: &std::path::Path| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if program.contains('/') {
        return executable(std::path::Path::new(program));
    }
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| executable(&dir.join(program))))
}

fn scalar(v: &toml::Value) -> Option<String> {
    match v {
        toml::Value::String(s) => Some(s.clone()),
        toml::Value::Integer(i) => Some(i.to_string()),
        toml::Value::Float(f) => Some(f.to_string()),
        toml::Value::Boolean(b) => Some(b.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{CommandRunner, RecordingRunner};
    use crate::icons;

    fn command(e: &Entry, id: &str, args: &toml::Table) -> Result<CommandSpec, CatalogError> {
        match e.exec(id, args)? {
            Exec::Command(spec) => Ok(spec),
            other => panic!("{id} is no command: {other:?}"),
        }
    }

    #[tokio::test]
    async fn builtin_catalog_is_valid() {
        let catalog = Catalog::builtin().unwrap();
        for (id, e) in catalog.iter() {
            for name in e.icon.names().into_iter().chain(
                e.choice_icons
                    .values()
                    .flat_map(|m| m.values().map(String::as_str)),
            ) {
                assert!(icons::get(name).is_some(), "{id}: unknown icon `{name}`");
            }
            assert!(
                (e.dispatch.is_some() || !e.native.is_empty()) != !e.programs().is_empty(),
                "{id}: needs programs unless it is a dispatch or native"
            );
            // Raw dispatches have no sensible default; see their own test.
            if !e.raw.is_empty() {
                continue;
            }
            // Defaults complete every placeholder; the call goes out verbatim.
            // `launcher.app` has no sensible default app, so it gets one here.
            let args = match id.as_str() {
                "launcher.app" => toml::toml! { app = "org.gnome.Nautilus" },
                _ => toml::Table::new(),
            };
            let spec = match e.exec(id, &args).unwrap() {
                Exec::Command(spec) => spec,
                Exec::Dispatch(d) => {
                    assert!(d.starts_with("hl.dsp."), "{id}: {d}");
                    continue;
                }
                Exec::Native(n) => {
                    assert!(n.args.iter().all(|a| !a.contains('{')), "{id}: {n:?}");
                    continue;
                }
            };
            // No placeholder is left unfilled (awk blocks are no placeholders).
            let probe = Entry {
                run: spec.args.clone(),
                ..e.clone()
            };
            assert!(probe.placeholders().is_empty(), "{id}: {:?}", spec.args);
            let runner = RecordingRunner::new();
            runner.spawn(&spec).unwrap();
            let line = runner.command_lines().remove(0);
            assert!(line.starts_with(&e.run[0]), "{id}: {line}");
        }
        assert!(catalog.unavailable(|_| true, |_| true, true).is_empty());
        let profile = catalog.get("system.power_profile").unwrap();
        assert_eq!(
            profile.icon_name(&toml::Table::new(), None),
            "power-profile"
        );
        let fast = toml::toml! { profile = "performance" };
        assert_eq!(profile.icon_name(&fast, None), "power-performance");
        let app = catalog.get("launcher.app").unwrap();
        assert!(app.exec("launcher.app", &toml::Table::new()).is_err());
    }

    #[test]
    fn placeholders_stay_single_arguments() {
        let c = Catalog::builtin().unwrap();
        let e = c.get("launcher.app").unwrap();
        let mut args = toml::Table::new();
        args.insert("app".into(), "x; rm -rf ~".into());
        let spec = command(e, "launcher.app", &args).unwrap();
        assert_eq!(spec.program, "gtk-launch");
        assert_eq!(spec.args, ["x; rm -rf ~.desktop"]);
        // Shell snippets get the value as a positional parameter.
        let e = c.get("capture.screenshot").unwrap();
        let spec = command(e, "capture.screenshot", &toml::Table::new()).unwrap();
        assert_eq!(spec.program, "sh");
        assert_eq!(&spec.args[2..], ["luneodeck", "region"]);
        assert!(!spec.args[1].contains("region\""));
    }

    #[test]
    fn choices_are_enforced() {
        let c = Catalog::builtin().unwrap();
        for (id, e) in c.iter() {
            for (name, allowed) in &e.choices {
                assert!(
                    e.placeholders().contains(name),
                    "{id}: no placeholder `{name}`"
                );
                if let Some(d) = e.defaults.get(name) {
                    assert!(
                        allowed.contains(&scalar(d).unwrap()),
                        "{id}: default not a choice"
                    );
                }
            }
        }
        let e = c.get("capture.screenshot").unwrap();
        let mut args = toml::Table::new();
        args.insert("mode".into(), "region; rm -rf ~".into());
        let err = e.exec("capture.screenshot", &args).unwrap_err();
        assert!(matches!(err, CatalogError::NotAChoice { .. }), "{err}");
        args.insert("mode".into(), "region".into());
        assert!(e.exec("capture.screenshot", &args).is_ok());
    }

    #[test]
    fn missing_and_bad_args() {
        let c = Catalog::parse("[x.y]\nlabel = \"Y\"\nicon = \"lock\"\nrun = [\"a\", \"--n={n}\"]")
            .unwrap();
        let e = c.get("x.y").unwrap();
        assert!(matches!(
            command(e, "x.y", &toml::Table::new()),
            Err(CatalogError::MissingArg { .. })
        ));
        let mut args = toml::Table::new();
        args.insert("n".into(), 3.into());
        assert_eq!(command(e, "x.y", &args).unwrap().args, ["--n=3"]);
        args.insert("n".into(), toml::Value::Array(vec![]));
        assert!(matches!(
            command(e, "x.y", &args),
            Err(CatalogError::BadArg { .. })
        ));
    }

    #[test]
    fn rejects_unknown_fields_and_empty_run() {
        assert!(
            Catalog::parse("[x.y]\nlabel = \"Y\"\nicon = \"a\"\nrun = [\"a\"]\nfoo = 1").is_err()
        );
        assert!(Catalog::parse("[x.y]\nlabel = \"Y\"\nicon = \"a\"\nrun = []").is_err());
        assert!(Catalog::parse("[x.y]\nlabel = \"Y\"\nicon = \"a\"").is_err());
        assert!(
            Catalog::parse("[x.y]\nlabel = \"Y\"\nicon = \"a\"\nrun = [\"a\"]\ndispatch = \"b\"")
                .is_err()
        );
    }

    #[test]
    fn state_needs_one_source_and_toggle_icon() {
        let entry = |extra: &str| format!("[x.y]\nlabel = \"Y\"\nrun = [\"a\"]\n{extra}");
        let toggle = "icon = { on = \"a\", off = \"b\" }";
        assert!(Catalog::parse(&entry(&format!("{toggle}\nstate = {{ file = \"/x\" }}"))).is_ok());
        assert!(matches!(
            Catalog::parse(&entry(&format!("{toggle}\nstate = {{ json = \"k\" }}"))),
            Err(CatalogError::BadState(_))
        ));
        assert!(matches!(
            Catalog::parse(&entry("icon = \"a\"\nstate = { file = \"/x\" }")),
            Err(CatalogError::StateIcon(_))
        ));
    }

    #[test]
    fn dispatch_args_stay_inside_lua_strings() {
        let c = Catalog::builtin().unwrap();
        let e = c.get("window.workspace").unwrap();
        let mut args = toml::Table::new();
        args.insert("n".into(), 3.into());
        assert_eq!(
            e.exec("window.workspace", &args).unwrap(),
            Exec::Dispatch(r#"hl.dsp.focus({ workspace = "3" })"#.into())
        );
        args.insert("n".into(), r#"1" }) os.exit() --"#.into());
        assert!(matches!(
            e.exec("window.workspace", &args),
            Err(CatalogError::UnsafeArg { .. })
        ));
    }

    #[test]
    fn raw_dispatch_takes_whole_expression() {
        let c = Catalog::builtin().unwrap();
        let e = c.get("window.dispatch").unwrap();
        let mut args = toml::Table::new();
        let expr = r#"hl.dsp.window.move({ monitor = "+1" })"#;
        args.insert("expr".into(), expr.into());
        assert_eq!(
            e.exec("window.dispatch", &args).unwrap(),
            Exec::Dispatch(expr.into())
        );
        for bad in ["os.exit()", "hl.dsp.window.close()\nos.exit()"] {
            args.insert("expr".into(), bad.into());
            assert!(matches!(
                e.exec("window.dispatch", &args),
                Err(CatalogError::UnsafeArg { .. })
            ));
        }
    }

    #[test]
    fn native_calls() {
        let parse = |native: &str| {
            Catalog::parse(&format!(
                "[a.b]\nlabel = \"B\"\nicon = \"x\"\nnative = {native}"
            ))
        };
        let c = parse(r#"["power-profile", "{profile}"]"#).unwrap();
        let e = c.get("a.b").unwrap();
        assert_eq!(e.placeholders(), ["profile"]);
        let args = toml::toml! { profile = "performance" };
        assert_eq!(
            e.exec("a.b", &args).unwrap(),
            Exec::Native(NativeCall {
                call: Native::PowerProfile,
                args: vec!["performance".into()],
            })
        );
        for bad in [r#"["nope"]"#, r#"["power-profile"]"#, r#"["lock", "x"]"#] {
            assert!(
                matches!(parse(bad), Err(CatalogError::BadNative { .. })),
                "{bad}"
            );
        }
        let both = "[a.b]\nlabel = \"B\"\nicon = \"x\"\nnative = [\"lock\"]\nrun = [\"x\"]";
        assert!(matches!(
            Catalog::parse(both),
            Err(CatalogError::EmptyRun(_))
        ));
    }

    #[test]
    fn availability() {
        let c = Catalog::parse(
            "[a.b]\nlabel = \"B\"\nicon = \"x\"\nrun = [\"gone\", \"away\"]\n\
             [a.c]\nlabel = \"C\"\nicon = \"x\"\nrun = [\"systemctl\", \"suspend\"]\n\
             [a.d]\nlabel = \"D\"\nicon = \"x\"\nrun = [\"sh\", \"-c\", \"x\"]\nrequires = [\"systemctl\", \"gone\"]\n\
             [a.e]\nlabel = \"E\"\nicon = \"x\"\ndispatch = \"hl.dsp.window.close()\"\n\
             [a.f]\nlabel = \"F\"\nicon = \"x\"\nnative = [\"bluetooth-power\"]\n\
             [a.g]\nlabel = \"G\"\nicon = \"x\"\nnative = [\"power-profile\", \"balanced\"]\n\
             [a.h]\nlabel = \"H\"\nicon = \"x\"\nnative = [\"next-output\"]",
        )
        .unwrap();
        let found = |p: &str| p != "gone";
        // Only the old power-profiles name is there; no BlueZ.
        let service = |s: &str| s == POWER_PROFILES_OLD;
        let missing = |hypr| {
            c.unavailable(found, service, hypr)
                .into_iter()
                .collect::<Vec<_>>()
        };
        assert_eq!(missing(true), ["a.b", "a.d", "a.f"]);
        assert_eq!(missing(false), ["a.b", "a.d", "a.e", "a.f"]);
        assert!(on_path("sh"));
        assert!(!on_path("luneodeck-does-not-exist"));
    }
}
