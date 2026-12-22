// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * Chat suggestions for SDK commands. Loads before server/extensions.js, which
 * wires it to the chat events.
 *
 * `FSX.command` reports each command it registers, with its usage line,
 * argument names and ACE object, and each it disposes. A player gets a
 * command's `chat:addSuggestion` only while it passes that ACE check (a
 * command without one suits everyone) and `chat:removeSuggestion` when it
 * no longer does, when the command is disposed or when its resource
 * stops. A player is refreshed when its chat starts (`chat:init`) and
 * whenever its principals move; every player is refreshed, once per
 * scheduler turn, after commands change. Suggestions are a convenience:
 * the SDK still checks the ACE when the command runs.
 *
 * Scripts of one resource share a global scope, so everything here stays
 * inside one function scope.
 */
(function (root) {
  const NAME = /^[a-z][a-z0-9_]{0,31}$/;
  const MAX_HELP = 240;
  const MAX_PARAMS = 16;
  const MAX_PARAM_NAME = 32;
  const MAX_PARAM_HELP = 64;
  const MAX_ACE = 64;
  /** Commands per resource. */
  const MAX_COMMANDS = 128;

  const err = (code, message, retry) => ({ code, message, retry });

  /** Plain text of at most `max` characters, control characters spaced. */
  function text(v, max) {
    return typeof v === 'string' ? [...v.replace(/[\u0000-\u001f\u007f-\u009f]/g, ' ')].slice(0, max).join('') : '';
  }

  /** A checked suggestion, or `{ error }`. */
  function spec(name, help, params, ace, aliasOf) {
    if (typeof name !== 'string' || !NAME.test(name)) return { error: err('INVALID_ARGUMENT', 'bad command name', 'fix') };
    if (aliasOf !== undefined && aliasOf !== null && (typeof aliasOf !== 'string' || !NAME.test(aliasOf) || aliasOf === name)) {
      return { error: err('INVALID_ARGUMENT', 'aliasOf must be another command name', 'fix') };
    }
    if (ace !== undefined && ace !== null && (typeof ace !== 'string' || ace === '' || ace.length > MAX_ACE)) {
      return { error: err('INVALID_ARGUMENT', 'ace must be an ACE object name', 'fix') };
    }
    const list = [];
    for (const p of Array.isArray(params) ? params.slice(0, MAX_PARAMS) : []) {
      if (!p || typeof p.name !== 'string' || p.name === '') continue;
      list.push({ name: text(p.name, MAX_PARAM_NAME), help: text(p.help, MAX_PARAM_HELP) });
    }
    return { value: { help: text(help, MAX_HELP), params: list, ace: ace || null, aliasOf: aliasOf || null } };
  }

  /**
   * deps: `send(src, event, ...args)`, `allowed(src, ace)`, `players()`
   * (final sources), `schedule(fn)` for the next scheduler turn.
   */
  function create(d) {
    // name -> { owner, help, params, ace, version }
    const commands = new Map();
    // src -> Map(name -> version sent)
    const sent = new Map();
    let version = 0;
    let everyone = false;

    function refresh(src) {
      if (!Number.isInteger(src) || src < 1) return;
      const had = sent.get(src) || new Map();
      for (const [name, c] of commands) {
        let ok = c.ace === null;
        if (!ok) {
          try {
            ok = Boolean(d.allowed(src, c.ace));
          } catch {
            ok = false;
          }
        }
        if (ok && had.get(name) !== c.version) {
          d.send(src, 'chat:addSuggestion', `/${name}`, c.help, c.params);
          had.set(name, c.version);
        } else if (!ok && had.has(name)) {
          d.send(src, 'chat:removeSuggestion', `/${name}`);
          had.delete(name);
        }
      }
      for (const name of [...had.keys()]) {
        if (!commands.has(name)) {
          d.send(src, 'chat:removeSuggestion', `/${name}`);
          had.delete(name);
        }
      }
      if (had.size > 0) sent.set(src, had);
      else sent.delete(src);
    }

    /** Refresh every player once, on the next scheduler turn. */
    function refreshAll() {
      if (everyone) return;
      everyone = true;
      d.schedule(() => {
        everyone = false;
        for (const src of d.players()) refresh(src);
      });
    }

    /**
     * `owner` registered command `name` (an alias of its command `aliasOf`
     * when given). Returns null or an error.
     */
    function add(owner, name, help, params, ace, aliasOf) {
      const s = spec(name, help, params, ace, aliasOf);
      if (s.error) return s.error;
      const held = commands.get(name);
      if (held && held.owner !== owner) {
        return err('INVALID_ARGUMENT', 'another resource suggests that command', 'fix');
      }
      if (!held) {
        let count = 0;
        for (const c of commands.values()) if (c.owner === owner) count++;
        if (count >= MAX_COMMANDS) return err('OVERLOADED', 'too many commands for this resource', 'backoff');
      }
      commands.set(name, { owner, ...s.value, version: ++version });
      refreshAll();
      return null;
    }

    /** `owner` disposed command `name`. Idempotent. */
    function remove(owner, name) {
      const held = commands.get(name);
      if (!held || held.owner !== owner) return false;
      commands.delete(name);
      refreshAll();
      return true;
    }

    /** A resource stopped: its suggestions go from every player. */
    function dropResource(owner) {
      let any = false;
      for (const [name, c] of commands) {
        if (c.owner === owner) {
          commands.delete(name);
          any = true;
        }
      }
      if (any) refreshAll();
    }

    /** The player left. */
    function forget(src) {
      sent.delete(src);
    }

    /**
     * Every command of every resource for help menus:
     * `{ name, resource, usage, ace, params, aliases }` by name, aliases
     * listed under their command rather than on their own.
     */
    function list() {
      const out = [];
      const byName = new Map();
      for (const [name, c] of [...commands].sort((a, b) => (a[0] < b[0] ? -1 : 1))) {
        if (c.aliasOf !== null) continue;
        const entry = { name, resource: c.owner, usage: c.help, ace: c.ace, params: c.params.map((p) => ({ ...p })), aliases: [] };
        byName.set(name, entry);
        out.push(entry);
      }
      for (const [name, c] of commands) {
        const main = c.aliasOf !== null ? byName.get(c.aliasOf) : null;
        if (main && main.resource === c.owner) main.aliases.push(name);
      }
      for (const e of out) e.aliases.sort();
      return out;
    }

    return Object.freeze({
      add,
      list,
      remove,
      dropResource,
      refresh,
      refreshAll,
      forget,
      sent: (src) => [...(sent.get(src) || new Map()).keys()].sort(),
    });
  }

  const api = Object.freeze({ spec, create });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXSuggest = api;
})(globalThis);
