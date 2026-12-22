// SPDX-License-Identifier: GPL-3.0-only
//! FXServer security advisories for `check --server-cfg PATH`. They read
//! `server.cfg` and the files it `exec`s and warn, never fail, about
//! settings that weaken a roleplay server:
//! ScriptHook allowed, no enforced game build, OneSync off, endpoint
//! privacy off, RCON with an empty password, and (on Unix) an adapter
//! credential cfg that group or others can read.
//!
//! The parser follows FXServer's cfg rules closely enough for these
//! settings: `#` and `//` comments, quoted values, `set`/`setr`/`sets`/
//! `seta` or the bare `name value` form, case-insensitive names, the last
//! setting wins and `exec` paths resolve against the directory of the
//! file holding them (at most 8 levels, each file once). Nothing read is
//! echoed back but setting names, files and line numbers: a cfg holds
//! secrets (RCON passwords, webhook URLs, the adapter credential).

use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The adapter's credential ConVar (credentials.rs, adapter.js).
const CREDENTIAL_CONVAR: &str = "fsx_link";
const MAX_DEPTH: usize = 8;

/// Where a setting was last made.
#[derive(Clone, Debug)]
struct Setting {
    value: String,
    file: PathBuf,
    line: usize,
}

#[derive(Default)]
struct Scan {
    settings: BTreeMap<String, Setting>,
    visited: BTreeSet<PathBuf>,
    advisories: Vec<Value>,
}

fn advisory(code: &str, level: &str, message: &str, at: Option<(&Path, usize)>) -> Value {
    let mut v = json!({"code": code, "level": level, "message": message});
    if let Some((file, line)) = at {
        v["file"] = file.display().to_string().into();
        v["line"] = line.into();
    }
    v
}

/// The advisories for `server_cfg`, or an error when it cannot be read.
/// `credential_cfg` is the core's own `adapter/adapter.cfg`, checked too.
pub fn check(server_cfg: &Path, credential_cfg: &Path) -> Result<Vec<Value>, String> {
    let text = std::fs::read_to_string(server_cfg)
        .map_err(|e| format!("--server-cfg {}: {e}", server_cfg.display()))?;
    let mut scan = Scan::default();
    scan.visited.insert(canonical(server_cfg));
    scan.file(server_cfg, &text, 0);
    scan.settings_advice();
    if credential_cfg.exists() {
        scan.credential_mode(credential_cfg);
    }
    Ok(scan.advisories)
}

/// The tokens of one cfg line: whitespace-separated words, a quoted word
/// kept whole (even when empty), a comment ending the line.
fn tokens(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = line.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
        } else if c == '#' || (c == '/' && line_rest_starts(&chars, "//")) {
            break;
        } else if c == '"' {
            chars.next();
            out.push(chars.by_ref().take_while(|&c| c != '"').collect());
        } else {
            let mut word = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() || c == '"' {
                    break;
                }
                word.push(c);
                chars.next();
            }
            out.push(word);
        }
    }
    out
}

/// The resolved path when it exists, so a file reached twice is read once.
fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn line_rest_starts(chars: &std::iter::Peekable<std::str::Chars<'_>>, prefix: &str) -> bool {
    chars.clone().take(prefix.len()).eq(prefix.chars())
}

impl Scan {
    fn file(&mut self, path: &Path, text: &str, depth: usize) {
        let mut holds_credential = false;
        for (n, raw) in text.lines().enumerate() {
            let line = n + 1;
            let t = tokens(raw);
            let Some(command) = t.first().map(|c| c.to_ascii_lowercase()) else {
                continue;
            };
            let (name, value) = match command.as_str() {
                "set" | "setr" | "sets" | "seta" if t.len() >= 3 => {
                    (t[1].to_ascii_lowercase(), t[2].clone())
                }
                "exec" if t.len() >= 2 => {
                    self.exec(path, &t[1], line, depth);
                    continue;
                }
                _ if t.len() >= 2 => (command, t[1].clone()),
                _ => continue,
            };
            holds_credential |= name == CREDENTIAL_CONVAR;
            let setting = Setting {
                value,
                file: path.to_path_buf(),
                line,
            };
            self.settings.insert(name, setting);
        }
        if holds_credential {
            self.credential_mode(path);
        }
    }

    fn exec(&mut self, from: &Path, target: &str, line: usize, depth: usize) {
        if target.starts_with('@') {
            return; // A resource's cfg: not on this host's file system here.
        }
        let base = from.parent().unwrap_or(Path::new("."));
        let path = base.join(target);
        if depth + 1 > MAX_DEPTH || !self.visited.insert(canonical(&path)) {
            return;
        }
        match std::fs::read_to_string(&path) {
            Ok(text) => self.file(&path, &text, depth + 1),
            Err(_) => {
                // Unreadable here is often right (an adapter.cfg only the
                // FXServer account reads); its mode can still be checked.
                let named = path
                    .file_name()
                    .is_some_and(|n| n.eq_ignore_ascii_case("adapter.cfg"));
                if named && path.exists() {
                    self.credential_mode(&path);
                }
                self.advisories.push(advisory(
                    "exec_not_followed",
                    "info",
                    "this exec target could not be read here, so its settings were not checked",
                    Some((from, line)),
                ));
            }
        }
    }

    fn get(&self, name: &str) -> Option<&Setting> {
        self.settings.get(name)
    }

    fn warn(&mut self, code: &str, message: &str, at: Option<&Setting>) {
        let at = at.map(|s| (s.file.clone(), s.line));
        self.advisories.push(advisory(
            code,
            "warn",
            message,
            at.as_ref().map(|(f, l)| (f.as_path(), *l)),
        ));
    }

    fn settings_advice(&mut self) {
        let truthy = |s: &Setting| matches!(s.value.to_ascii_lowercase().as_str(), "1" | "true");
        if let Some(s) = self
            .get("sv_scripthookallowed")
            .filter(|s| truthy(s))
            .cloned()
        {
            self.warn(
                "script_hook_allowed",
                "sv_scriptHookAllowed 1 lets clients load ScriptHook mods (mod menus); set it to 0",
                Some(&s),
            );
        }
        if self.get("sv_enforcegamebuild").is_none() {
            self.warn(
                "game_build_not_enforced",
                "sv_enforceGameBuild is not set: clients may join on any game build; pin the build your resources need",
                None,
            );
        }
        match self.get("onesync").cloned() {
            Some(s) if matches!(s.value.to_ascii_lowercase().as_str(), "off" | "false" | "0") => {
                self.warn(
                    "onesync_off",
                    "onesync is off: FSX needs OneSync (server-side entities and positions); set onesync on",
                    Some(&s),
                );
            }
            Some(_) => {}
            None => self.advisories.push(advisory(
                "onesync_not_in_cfg",
                "info",
                "onesync is not set in the cfg: keep +set onesync on on the FXServer command line",
                None,
            )),
        }
        match self.get("sv_endpointprivacy").cloned() {
            Some(s) if truthy(&s) => {}
            s => self.warn(
                "endpoint_privacy_off",
                "sv_endpointprivacy is not true: player IP addresses are visible to other clients and the server list; set it to true",
                s.as_ref(),
            ),
        }
        if let Some(s) = self
            .get("rcon_password")
            .filter(|s| s.value.is_empty())
            .cloned()
        {
            self.warn(
                "rcon_empty_password",
                "rcon_password is empty: remove the line to disable RCON, or set a long random password",
                Some(&s),
            );
        }
    }

    /// Warn when group or others can read a file holding the credential.
    #[cfg(unix)]
    fn credential_mode(&mut self, path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let Ok(meta) = std::fs::metadata(path) else {
            return;
        };
        if meta.permissions().mode() & 0o077 != 0 && !self.credential_warned(path) {
            self.advisories.push(advisory(
                "adapter_credentials_readable",
                "warn",
                "this adapter credential cfg is readable by group or others; chmod 600 it and keep it outside resources",
                Some((path, 0)),
            ));
        }
    }

    #[cfg(not(unix))]
    fn credential_mode(&mut self, _path: &Path) {}

    #[cfg(unix)]
    fn credential_warned(&self, path: &Path) -> bool {
        let file = path.display().to_string();
        self.advisories
            .iter()
            .any(|a| a["code"] == "adapter_credentials_readable" && a["file"] == file.as_str())
    }
}
