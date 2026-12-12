//! Native calls to system services over the system bus: logind (lock,
//! suspend, reboot, power off, log out, backlight levels), BlueZ (adapter
//! power, connected devices) and power-profiles-daemon (active profile).
//! Replaces loginctl, systemctl, brightnessctl, bluetoothctl and
//! powerprofilesctl; no process is started.

use std::collections::{BTreeSet, HashMap};

use anyhow::{Context, Result, bail};
use luneodeck_core::backlight::{self, Device};
use luneodeck_core::catalog::{Native, NativeCall, POWER_PROFILES, POWER_PROFILES_OLD};
use zbus::Connection;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

const LOGIN1: &str = "org.freedesktop.login1";
const LOGIN1_PATH: &str = "/org/freedesktop/login1";
/// The caller's session, or the user's display session when the caller
/// (a systemd user service) has none.
const SESSION_AUTO: &str = "/org/freedesktop/login1/session/auto";
const BLUEZ: &str = "org.bluez";
const ADAPTER: &str = "org.bluez.Adapter1";
const DEVICE: &str = "org.bluez.Device1";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

type Interfaces = HashMap<String, HashMap<String, OwnedValue>>;

static BUS: tokio::sync::OnceCell<Connection> = tokio::sync::OnceCell::const_new();

/// The system bus, connected on first use; a failed attempt is retried on
/// the next call.
async fn bus() -> Result<&'static Connection> {
    BUS.get_or_try_init(Connection::system)
        .await
        .context("no system bus")
}

/// Runs a native call. The audio call goes to the audio worker instead.
pub async fn call(c: &NativeCall) -> Result<()> {
    let conn = bus().await?;
    match c.call {
        Native::Lock => session(conn, "Lock").await,
        Native::Logout => session(conn, "Terminate").await,
        // `true`: polkit may ask for a password.
        Native::Suspend => manager(conn, "Suspend").await,
        Native::Reboot => manager(conn, "Reboot").await,
        Native::PowerOff => manager(conn, "PowerOff").await,
        Native::BluetoothPower => {
            let (adapter, powered) = adapter(conn).await?;
            let value = Value::from(!powered);
            conn.call_method(
                Some(BLUEZ),
                adapter.as_str(),
                Some(PROPERTIES),
                "Set",
                &(ADAPTER, "Powered", &value),
            )
            .await?;
            Ok(())
        }
        Native::PowerProfile => {
            let profile = c.args.first().context("no profile given")?;
            let value = Value::from(profile.as_str());
            let mut last = None;
            for (name, path) in power_profiles() {
                let res = conn
                    .call_method(
                        Some(name),
                        path,
                        Some(PROPERTIES),
                        "Set",
                        &(name, "ActiveProfile", &value),
                    )
                    .await;
                match res {
                    Ok(_) => return Ok(()),
                    Err(e) => last = Some(e),
                }
            }
            Err(last.map_or_else(|| anyhow::anyhow!("no power profiles service"), Into::into))
        }
        Native::KeyboardBacklight => {
            let dev = backlight::keyboard(std::path::Path::new(backlight::LEDS_DIR))
                .context("no keyboard backlight")?;
            let (now, max) = dev.read().context("keyboard backlight unreadable")?;
            set_brightness(&dev, backlight::next_step(now, max)).await
        }
        Native::NextOutput => bail!("the audio output is switched by the audio worker"),
    }
}

/// Sets a backlight's raw level through logind (no root needed for the
/// session's own seat).
pub async fn set_brightness(dev: &Device, value: u32) -> Result<()> {
    let conn = bus().await?;
    conn.call_method(
        Some(LOGIN1),
        SESSION_AUTO,
        Some("org.freedesktop.login1.Session"),
        "SetBrightness",
        &(dev.subsystem, dev.name.as_str(), value),
    )
    .await?;
    Ok(())
}

/// Display backlight by `delta` percent.
pub async fn step_display(delta: i32) -> Result<()> {
    let dev = backlight::display(std::path::Path::new(backlight::BACKLIGHT_DIR))
        .context("no display backlight")?;
    let (now, max) = dev.read().context("backlight unreadable")?;
    let value = backlight::stepped(now, max, delta);
    if value == now {
        return Ok(());
    }
    set_brightness(&dev, value).await
}

async fn session(conn: &Connection, method: &str) -> Result<()> {
    conn.call_method(
        Some(LOGIN1),
        SESSION_AUTO,
        Some("org.freedesktop.login1.Session"),
        method,
        &(),
    )
    .await?;
    Ok(())
}

async fn manager(conn: &Connection, method: &str) -> Result<()> {
    conn.call_method(
        Some(LOGIN1),
        LOGIN1_PATH,
        Some("org.freedesktop.login1.Manager"),
        method,
        &true,
    )
    .await?;
    Ok(())
}

/// Bus names and object paths of power-profiles-daemon, newest first.
fn power_profiles() -> [(&'static str, &'static str); 2] {
    [
        (POWER_PROFILES, "/org/freedesktop/UPower/PowerProfiles"),
        (POWER_PROFILES_OLD, "/net/hadess/PowerProfiles"),
    ]
}

/// All BlueZ objects with their interfaces and properties.
async fn bluez_objects(conn: &Connection) -> Result<HashMap<OwnedObjectPath, Interfaces>> {
    let reply = conn
        .call_method(
            Some(BLUEZ),
            "/",
            Some("org.freedesktop.DBus.ObjectManager"),
            "GetManagedObjects",
            &(),
        )
        .await?;
    Ok(reply.body().deserialize()?)
}

/// The first adapter (by path) and whether it is powered.
async fn adapter(conn: &Connection) -> Result<(OwnedObjectPath, bool)> {
    let objects = bluez_objects(conn).await?;
    let mut adapters: Vec<_> = objects
        .iter()
        .filter_map(|(path, ifaces)| Some((path, ifaces.get(ADAPTER)?)))
        .collect();
    adapters.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
    let (path, props) = adapters.first().context("no Bluetooth adapter")?;
    let powered = props.get("Powered").and_then(as_bool).unwrap_or(false);
    Ok(((*path).clone(), powered))
}

/// Whether the Bluetooth adapter is powered; `None` without BlueZ or adapter.
pub async fn bluetooth_powered() -> Option<bool> {
    let conn = bus().await.ok()?;
    match adapter(conn).await {
        Ok((_, on)) => Some(on),
        Err(e) => {
            tracing::debug!(error = %e, "Bluetooth state unknown");
            None
        }
    }
}

/// "Name" or "Name +N" for the connected Bluetooth devices.
pub async fn bluetooth_devices() -> Option<String> {
    let conn = bus().await.ok()?;
    let objects = bluez_objects(conn)
        .await
        .map_err(|e| tracing::debug!(error = %e, "Bluetooth devices unknown"))
        .ok()?;
    let mut devices: Vec<(&str, String)> = objects
        .iter()
        .filter_map(|(path, ifaces)| {
            let d = ifaces.get(DEVICE)?;
            if !d.get("Connected").and_then(as_bool)? {
                return None;
            }
            let name = d
                .get("Alias")
                .or_else(|| d.get("Name"))
                .and_then(as_string)?;
            Some((path.as_str(), name))
        })
        .collect();
    devices.sort();
    let names: Vec<String> = devices.into_iter().map(|(_, n)| n).collect();
    luneodeck_core::status::connected_devices(&names)
}

/// The active power profile; `None` without power-profiles-daemon.
pub async fn power_profile() -> Option<String> {
    let conn = bus().await.ok()?;
    for (name, path) in power_profiles() {
        let res = conn
            .call_method(
                Some(name),
                path,
                Some(PROPERTIES),
                "Get",
                &(name, "ActiveProfile"),
            )
            .await;
        if let Ok(v) = res.and_then(|m| m.body().deserialize::<OwnedValue>()) {
            return as_string(&v);
        }
    }
    None
}

/// Names on the system bus, running or startable on demand.
pub async fn services() -> Result<BTreeSet<String>> {
    let conn = bus().await?;
    let mut names = BTreeSet::new();
    for method in ["ListNames", "ListActivatableNames"] {
        let reply = conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                method,
                &(),
            )
            .await?;
        names.extend(reply.body().deserialize::<Vec<String>>()?);
    }
    Ok(names)
}

fn as_bool(v: &OwnedValue) -> Option<bool> {
    bool::try_from(v.clone()).ok()
}

fn as_string(v: &OwnedValue) -> Option<String> {
    String::try_from(v.clone()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads from the real system bus; changes nothing.
    /// `cargo test -p luneodeckd live_system -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "needs the system bus"]
    async fn live_system() {
        let names = services().await.unwrap();
        assert!(names.contains(LOGIN1), "logind is always there");
        println!(
            "bluez: {}, power profiles: {}",
            names.contains(BLUEZ),
            names.contains(POWER_PROFILES)
        );
        println!("bluetooth powered: {:?}", bluetooth_powered().await);
        println!("bluetooth devices: {:?}", bluetooth_devices().await);
        println!("power profile: {:?}", power_profile().await);
    }

    /// Moves the display backlight 5 % (down when at the top) and restores
    /// the exact level.
    /// `cargo test -p luneodeckd live_backlight -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "changes the screen brightness for a moment"]
    async fn live_backlight() {
        let dev = backlight::display(std::path::Path::new(backlight::BACKLIGHT_DIR)).unwrap();
        let (before, max) = dev.read().unwrap();
        let delta = if before == max { -5 } else { 5 };
        step_display(delta).await.unwrap();
        let (after, _) = dev.read().unwrap();
        set_brightness(&dev, before).await.unwrap();
        println!(
            "{}: {before} -> {after} (max {max}), restored {:?}",
            dev.name,
            dev.read()
        );
        assert_eq!(after, backlight::stepped(before, max, delta));
        assert_ne!(after, before);
        assert_eq!(dev.read().unwrap().0, before);
    }
}
