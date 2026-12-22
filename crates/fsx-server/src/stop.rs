// SPDX-License-Identifier: GPL-3.0-only
//! Local stop requests where signals are unavailable (Windows).
//!
//! At startup the core claims a named pipe that rejects remote clients and
//! must be the first instance of its name, then writes a random token into
//! its config directory, which already holds the private key.
//! `fsx-server stop` presents the token. The first matching request starts
//! the same drain as SIGTERM on Linux; a second one forces an exit, like a
//! second signal. Other platforms use signals.
//!
//! `stop` then waits until the core has released the world, at most
//! `limits.drain_ms` plus STOP_MARGIN, so an offline command run right
//! after it finds the world lock free. It reports how the run ended from
//! the run record the core writes before it releases the lock.

use crate::Failure;
use crate::config::Config;
use fsx_storage::WorldLock;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long `stop` waits beyond the drain budget: the core's exit slack
/// (2 s), answering queued work, recording the run and releasing the world.
pub const STOP_MARGIN: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(100);

/// How long `stop` waits for the core of `cfg` to exit.
#[cfg_attr(not(windows), allow(dead_code))] // used by the Windows stop command
pub fn budget(cfg: &Config) -> Duration {
    Duration::from_millis(cfg.limits.drain_ms) + STOP_MARGIN
}

/// After an accepted stop request: wait until no process holds the world
/// lock of `db`, at most `budget`, then report how the run ended. A clean
/// drain is `{"ok": true, "stopped": "clean"}`; an unclean one, an exit
/// without a recorded stop and a core still running at the deadline are
/// runtime failures (exit 1) that say what to do next.
#[cfg_attr(not(windows), allow(dead_code))] // used by the Windows stop command
pub fn wait(db: &Path, budget: Duration) -> Result<Value, Failure> {
    let start = Instant::now();
    while WorldLock::is_held(db)? {
        if start.elapsed() >= budget {
            return Err(Failure::Runtime(format!(
                "the core still holds the world {} ms after the stop request; its drain may \
                 still be running: check with status, or run stop again to end the drain at once",
                budget.as_millis()
            )));
        }
        std::thread::sleep(POLL);
    }
    let waited = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    let record = std::fs::read_to_string(crate::status::run_record(db))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .unwrap_or(Value::Null);
    match (record["state"].as_str(), record["clean"].as_bool()) {
        (Some("stopped"), Some(true)) => {
            Ok(json!({"ok": true, "stopped": "clean", "waitedMs": waited}))
        }
        (Some("stopped"), _) => Err(Failure::Runtime(format!(
            "the core stopped without completing its drain ({}); run check and reconcile \
             before the next start",
            record["reason"].as_str().unwrap_or("no reason recorded")
        ))),
        _ => Err(Failure::Runtime(
            "the core exited without recording a stop; run check and reconcile before the \
             next start"
                .into(),
        )),
    }
}

#[cfg_attr(not(windows), allow(dead_code))] // used by the Windows stop pipe
pub const TOKEN_FILE: &str = "stop.token";
#[cfg_attr(not(windows), allow(dead_code))] // used by the Windows stop pipe
const MAX_REQUEST: usize = 128;

#[cfg_attr(not(windows), allow(dead_code))] // used by the Windows stop pipe
pub fn token_path(cfg: &Config) -> PathBuf {
    cfg.dir.join(TOKEN_FILE)
}

#[cfg_attr(not(windows), allow(dead_code))] // used by the Windows stop pipe
pub fn pipe_name(cfg: &Config) -> String {
    format!(r"\\.\pipe\fsx-server-{}", cfg.adapter.listen.port())
}

/// Accept exactly the token followed by "\n" or "\r\n".
#[cfg_attr(not(windows), allow(dead_code))] // used by the Windows stop pipe
pub fn matches(line: &[u8], token: &str) -> bool {
    let Some(line) = line.strip_suffix(b"\n") else {
        return false;
    };
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    line.len() == token.len()
        && line
            .iter()
            .zip(token.as_bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

#[cfg(windows)]
pub mod windows {
    use super::{MAX_REQUEST, matches, pipe_name, token_path};
    use crate::config::Config;
    use crate::log;
    use serde_json::json;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
    use tokio::sync::mpsc;
    use tokio::time::timeout;

    const ERROR_PIPE_BUSY: i32 = 231;
    const READ_WITHIN: Duration = Duration::from_secs(2);

    fn instance(name: &str, first: bool) -> std::io::Result<NamedPipeServer> {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create(name)
    }

    /// Removes the token when the core exits by any path.
    pub struct TokenFile(PathBuf);

    impl Drop for TokenFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    pub struct Prepared {
        pub token: String,
        pub server: NamedPipeServer,
        pub file: TokenFile,
    }

    /// Claim the pipe name first, so a second core or a squatter fails here
    /// without touching the running core's token, then write the token
    /// atomically through a temporary file.
    pub fn prepare(cfg: &Config) -> Result<Prepared, String> {
        let name = pipe_name(cfg);
        let server = instance(&name, true).map_err(|e| format!("stop pipe {name}: {e}"))?;
        let token = crate::ids::random_hex128()
            .map_err(|_| "stop token: random source unavailable".to_string())?;
        let path = token_path(cfg);
        let staging = path.with_extension("tmp");
        std::fs::write(&staging, &token).map_err(|e| format!("stop token: {e}"))?;
        std::fs::rename(&staging, &path).map_err(|e| format!("stop token: {e}"))?;
        Ok(Prepared {
            token,
            server,
            file: TokenFile(path),
        })
    }

    /// Read one line of at most MAX_REQUEST bytes.
    async fn read_line(pipe: &mut NamedPipeServer) -> Vec<u8> {
        let mut line = Vec::new();
        let mut buf = [0u8; MAX_REQUEST];
        while line.len() < MAX_REQUEST && !line.ends_with(b"\n") {
            match pipe.read(&mut buf[..MAX_REQUEST - line.len()]).await {
                Ok(0) | Err(_) => break,
                Ok(n) => line.extend_from_slice(&buf[..n]),
            }
        }
        line
    }

    async fn handle(mut pipe: NamedPipeServer, token: Arc<str>, stop: mpsc::Sender<()>) {
        let line = timeout(READ_WITHIN, read_line(&mut pipe))
            .await
            .unwrap_or_default();
        let accepted = matches(&line, &token);
        let _ = pipe
            .write_all(if accepted { b"ok\n" } else { b"denied\n" })
            .await;
        // Wait for the client to read the reply and close its end, so the
        // reply is not lost when this handle closes.
        let mut sink = [0u8; 16];
        let _ = timeout(READ_WITHIN, pipe.read(&mut sink)).await;
        if accepted {
            log::event("stop.requested", json!({"via": "pipe"}));
            let _ = stop.try_send(());
        } else {
            log::limited("stop.denied", json!({"via": "pipe"}));
        }
    }

    /// Serve stop requests for the life of the process. Each client gets its
    /// own task, so a silent client cannot hold up a real stop request.
    pub async fn serve(
        name: String,
        token: String,
        mut server: NamedPipeServer,
        stop: mpsc::Sender<()>,
    ) {
        let token: Arc<str> = token.into();
        loop {
            if let Err(e) = server.connect().await {
                log::event(
                    "stop.pipe_failed",
                    json!({"stage": "connect", "error": e.kind().to_string()}),
                );
                return;
            }
            let next = match instance(&name, false) {
                Ok(next) => next,
                Err(e) => {
                    log::event(
                        "stop.pipe_failed",
                        json!({"stage": "instance", "error": e.kind().to_string()}),
                    );
                    return;
                }
            };
            let current = std::mem::replace(&mut server, next);
            tokio::spawn(handle(current, token.clone(), stop.clone()));
        }
    }

    /// Client side of `fsx-server stop`.
    pub fn request(cfg: &Config) -> Result<String, String> {
        let token = std::fs::read_to_string(token_path(cfg)).map_err(|e| {
            format!(
                "stop token {}: {e}; is the core running?",
                token_path(cfg).display()
            )
        })?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("runtime: {e}"))?;
        runtime.block_on(async {
            let name = pipe_name(cfg);
            let mut attempts = 0;
            let mut client = loop {
                match ClientOptions::new().open(&name) {
                    Ok(c) => break c,
                    Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && attempts < 50 => {
                        attempts += 1;
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    Err(e) => return Err(format!("stop pipe {name}: {e}")),
                }
            };
            client
                .write_all(format!("{}\n", token.trim()).as_bytes())
                .await
                .map_err(|e| format!("stop pipe: {e}"))?;
            // Read one reply line, then drop the client so the server can close.
            let mut reply = Vec::new();
            let mut buf = [0u8; 16];
            let read = async {
                while !reply.ends_with(b"\n") && reply.len() < 64 {
                    match client.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => reply.extend_from_slice(&buf[..n]),
                    }
                }
            };
            timeout(Duration::from_secs(5), read)
                .await
                .map_err(|_| "stop pipe: no reply".to_string())?;
            Ok(String::from_utf8_lossy(&reply).trim().to_owned())
        })
    }
}
