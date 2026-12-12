//! Requests to the daemon over its socket (`docs/ipc.md`), blocking; the
//! editor makes them on a helper thread.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use luneodeck_core::ipc::{self, Command, Event, Request, Response};

const TIMEOUT: Duration = Duration::from_secs(5);

fn connect() -> Result<UnixStream> {
    let path = ipc::socket_path().context("XDG_RUNTIME_DIR is not set")?;
    let stream = UnixStream::connect(&path).context("the luneodeck daemon is not running")?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    Ok(stream)
}

fn send(stream: &mut UnixStream, cmd: Command) -> Result<()> {
    let mut line = serde_json::to_string(&Request::new(cmd))?;
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    Ok(())
}

/// One request, one answer.
pub fn request(cmd: Command) -> Result<Response> {
    let mut stream = connect()?;
    send(&mut stream, cmd)?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    let resp: Response = serde_json::from_str(&line).context("unreadable daemon answer")?;
    if !resp.ok {
        bail!("{}", resp.error.unwrap_or_else(|| "daemon error".into()));
    }
    Ok(resp)
}

/// Learn mode: calls `on_status` with the first answer, then `on_event`
/// for every event until the daemon goes away or `on_event` says stop.
/// While it runs, the deck runs no actions and reports touched slots.
pub fn learn(
    on_status: impl FnOnce(Response),
    mut on_event: impl FnMut(Event) -> bool,
) -> Result<()> {
    let mut stream = connect()?;
    send(&mut stream, Command::Learn)?;
    stream.set_read_timeout(None)?;
    let mut lines = BufReader::new(stream).lines();
    let first = lines.next().context("daemon closed the connection")??;
    on_status(serde_json::from_str(&first).context("unreadable daemon answer")?);
    for line in lines {
        let Ok(ev) = serde_json::from_str::<Event>(&line?) else {
            continue;
        };
        if !on_event(ev) {
            break;
        }
    }
    Ok(())
}
