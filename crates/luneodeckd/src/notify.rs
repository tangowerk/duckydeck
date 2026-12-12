//! Desktop notifications over `org.freedesktop.Notifications` on the session
//! bus, so no `notify-send` process is started. Without a notification
//! server (or bus) it falls back to `notify-send`.

use std::collections::HashMap;

use luneodeck_core::{CommandRunner, Notification, TokioRunner};
use tokio::sync::mpsc::{self, UnboundedReceiver};
use zbus::Connection;
use zbus::zvariant::Value;

/// Routes every [`TokioRunner`] notification through the session bus.
pub fn install() {
    let (tx, rx) = mpsc::unbounded_channel();
    luneodeck_core::command::set_notifier(move |n| {
        let _ = tx.send(n);
    });
    tokio::spawn(run(rx));
}

async fn run(mut rx: UnboundedReceiver<Notification>) {
    let mut conn: Option<Connection> = None;
    while let Some(n) = rx.recv().await {
        if conn.is_none() {
            conn = Connection::session()
                .await
                .map_err(|e| tracing::debug!(error = %e, "no session bus for notifications"))
                .ok();
        }
        let sent = match &conn {
            Some(c) => send(c, &n).await,
            None => Err(zbus::Error::Failure("no session bus".into())),
        };
        if let Err(e) = sent {
            tracing::debug!(error = %e, "notification over D-Bus failed, trying notify-send");
            if let Err(e) = TokioRunner.spawn(&n.command()) {
                tracing::warn!(summary = %n.summary, error = %e, "notification failed");
            }
        }
    }
}

async fn send(conn: &Connection, n: &Notification) -> zbus::Result<()> {
    // Urgency: 1 normal, 2 critical (stays until dismissed).
    let urgency: u8 = if n.critical { 2 } else { 1 };
    let hints = HashMap::from([("urgency", Value::from(urgency))]);
    let actions: Vec<&str> = Vec::new();
    conn.call_method(
        Some("org.freedesktop.Notifications"),
        "/org/freedesktop/Notifications",
        Some("org.freedesktop.Notifications"),
        "Notify",
        &(
            "luneodeck",
            0u32,
            "",
            n.summary.as_str(),
            n.body.as_str(),
            actions,
            hints,
            -1i32,
        ),
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shows a real notification.
    /// `cargo test -p luneodeckd live_notify -- --ignored`
    #[tokio::test]
    #[ignore = "needs a notification server"]
    async fn live_notify() {
        let conn = Connection::session().await.unwrap();
        send(
            &conn,
            &Notification::new("luneodeck test", "over D-Bus", false),
        )
        .await
        .unwrap();
    }
}
