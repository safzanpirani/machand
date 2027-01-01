//! `machand`: a Mac computer-use daemon and its command line client.

#[cfg(any(target_os = "macos", test))]
mod ending;
mod front;
#[cfg(any(target_os = "macos", test))]
mod boxes;
#[cfg(any(target_os = "macos", test))]
mod hands;
mod keys;
#[cfg(any(target_os = "macos", test))]
mod reading;
mod roles;

#[cfg(target_os = "macos")]
mod daemon;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(any(target_os = "macos", test))]
mod multi;
#[cfg(any(target_os = "macos", test))]
mod turns;

use serde_json::{Value, json};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;
use winhand_proto::wire::{read_frame, write_frame};

const HELP: &str = "\
machand: read and drive Mac apps in the background, for agents

Usage:
  machand serve                  run the daemon (launchd starts it inside MacHand.app)
  machand call --op JSON|-       send one request; prints one JSON reply
      --out-body FILE            write the image of a capture here
      --deadline-ms N            give up after N ms (default 10000)
  machand permissions [--request]   show, or ask macOS for, the two permissions
  machand version [--json]

Requests use the winhand protocol, version 3: windows, observe, find, act, batch, wait_change,
capture. Four more: {\"method\":\"menu\",\"window\":{\"process\":\"TextEdit\"},\"path\":[\"File\",\"New\"]},
{\"method\":\"raise\",\"window\":{\"title\":\"Notes\"}}, which puts a window right behind the app in front,
{\"method\":\"permissions\"} and {\"method\":\"multi\",\"requests\":[...]}: up to 16 requests in one, in order, until one
fails. In a multi, {\"method\":\"settle\",\"hwnd\":N,\"first_ms\":800,\"quiet_ms\":120,\"timeout_ms\":1200} waits for the
first reaction to the requests before it and then for quiet; wake_reason is quiet, no_reaction, limit or
not_watched, when the app of that window gave no answer: look at the window instead.
Window numbers are macOS window numbers; all positions are in points.

Exit codes: 0 ok, 1 the request failed, 2 usage, 5 nothing was sent (the daemon is not running)
";

/// The owner-only socket of this user's daemon.
pub fn socket_path() -> PathBuf {
    if let Some(path) = std::env::var_os("MACHAND_SOCKET") {
        return path.into();
    }
    support().join("MacHand/daemon.sock")
}

/// Makes room for the daemon's socket. MACHAND_SOCKET can name any file, and only a socket that nobody answers any more
/// may go.
#[cfg(any(target_os = "macos", test))]
fn clear_socket(path: &std::path::Path) -> Result<(), String> {
    use std::os::unix::fs::FileTypeExt;
    let Ok(info) = std::fs::symlink_metadata(path) else { return Ok(()) };
    if !info.file_type().is_socket() {
        return Err(format!("{} is not a socket, so it was left alone; move it away, or name another path in MACHAND_SOCKET", path.display()));
    }
    match UnixStream::connect(path) {
        Ok(_) => Err(format!("another machand already answers on {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => std::fs::remove_file(path).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) => Err(format!("{} may still be in use: {e}", path.display())),
    }
}

fn support() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join("Library/Application Support")
}

/// Where somebody may listen who shows the acts.
#[cfg(target_os = "macos")]
fn hands_path() -> PathBuf {
    support().join("MacHand/show.sock")
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let usage = |why: &str| {
        eprintln!("machand: {why}\n\n{HELP}");
        ExitCode::from(2)
    };
    match args.first().map(String::as_str) {
        None | Some("help" | "--help" | "-h") => {
            print!("{HELP}");
            ExitCode::SUCCESS
        }
        Some("version" | "--version") => {
            let version = env!("CARGO_PKG_VERSION");
            if args.iter().any(|a| a == "--json") {
                println!("{}", json!({"version": version, "protocol_version": winhand_proto::protocol::PROTOCOL_VERSION}));
            } else {
                println!("machand {version}");
            }
            ExitCode::SUCCESS
        }
        Some("serve") => serve(),
        // The daemon starts itself this way to read the text in an image.
        #[cfg(target_os = "macos")]
        Some("read-image") => {
            mac::read::serve(args.get(1).map_or("rough", String::as_str));
            ExitCode::SUCCESS
        }
        Some("permissions") => call(json!({"method": "permissions", "request": args.iter().any(|a| a == "--request")}), None, 60_000),
        Some("call") => {
            let (mut op, mut out, mut deadline) = (None, None, 10_000u64);
            let mut rest = args[1..].iter();
            while let Some(flag) = rest.next() {
                let Some(value) = rest.next() else { return usage(&format!("{flag} needs a value")) };
                match flag.as_str() {
                    "--op" => op = Some(value.clone()),
                    "--out-body" => out = Some(PathBuf::from(value)),
                    "--deadline-ms" => match value.parse() {
                        Ok(ms) => deadline = ms,
                        Err(_) => return usage("--deadline-ms takes a number"),
                    },
                    _ => return usage(&format!("unknown option {flag}")),
                }
            }
            let Some(mut op) = op else { return usage("call needs --op") };
            if op == "-" {
                op.clear();
                if let Err(e) = std::io::stdin().read_to_string(&mut op) {
                    return usage(&format!("could not read the request: {e}"));
                }
            }
            match serde_json::from_str(&op) {
                Ok(op) => call(op, out, deadline),
                Err(e) => usage(&format!("--op is not JSON: {e}")),
            }
        }
        Some(other) => usage(&format!("unknown command {other}")),
    }
}

fn call(op: Value, out: Option<PathBuf>, deadline_ms: u64) -> ExitCode {
    let path = socket_path();
    let mut stream = match UnixStream::connect(&path) {
        Ok(stream) => stream,
        Err(e) => {
            eprintln!("machand: the daemon is not running ({}: {e}); nothing was sent", path.display());
            return ExitCode::from(5);
        }
    };
    let timeout = Some(Duration::from_millis(deadline_ms.clamp(1, 600_000)) + Duration::from_secs(2));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);
    let request = json!({"id": 1, "deadline_ms": deadline_ms, "op": op});
    let reply = write_frame(&mut stream, &request, &[]).and_then(|()| read_frame::<_, Value>(&mut stream));
    match reply {
        Ok(Some((reply, body))) => {
            if let Some(out) = out
                && !body.is_empty()
                && let Err(e) = std::fs::OpenOptions::new().write(true).truncate(true).create(true).mode(0o600)
                    .open(&out).and_then(|mut file| std::io::Write::write_all(&mut file, &body))
            {
                eprintln!("machand: could not write {}: {e}", out.display());
                return ExitCode::FAILURE;
            }
            println!("{reply}");
            if reply["ok"] == true { ExitCode::SUCCESS } else { ExitCode::FAILURE }
        }
        Ok(None) => {
            eprintln!("machand: outcome unknown: the daemon closed the connection; do not resend blindly");
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("machand: outcome unknown: {e}; do not resend blindly");
            ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "macos")]
fn serve() -> ExitCode {
    match daemon::serve() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("machand: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn serve() -> ExitCode {
    eprintln!("machand: the daemon runs on macOS only");
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_socket_that_nobody_answers_is_deleted() {
        let path = std::env::temp_dir().join(format!("mh-{}-serve.sock", std::process::id()));
        assert_eq!(clear_socket(&path), Ok(()));
        let daemon = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert!(clear_socket(&path).is_err());
        assert!(path.exists());
        drop(daemon);
        assert_eq!(clear_socket(&path), Ok(()));
        assert!(!path.exists());
        std::fs::write(&path, "a key").unwrap();
        assert!(clear_socket(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"a key");
        std::fs::remove_file(&path).unwrap();
    }
}
