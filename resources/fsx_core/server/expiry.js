// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * Tells the owner in the FXServer console that the credentials fsx_core
 * holds run out. Loads before server/adapter.js.
 *
 * The core renews them in the middle of their life, and FXServer reads the
 * new adapter.cfg when it starts. So this line is for a server that ran for
 * weeks, runs a copy of the file or has the renewal turned off. Only the
 * dates of the certificates are read.
 *
 * Scripts of one resource share a global scope, so everything here stays
 * inside one function scope.
 */
(function (root) {
  const DAY_MS = 24 * 60 * 60 * 1000;
  // `fsx-server status` warns from the same day on.
  const WARN_DAYS = 14;

  /** When the first of the PEM certificates runs out, in ms, or null. */
  function expiresAt(pems, crypto) {
    try {
      const ends = pems.map((pem) => Date.parse(new crypto.X509Certificate(pem).validTo));
      return ends.length > 0 && ends.every(Number.isFinite) ? Math.min(...ends) : null;
    } catch {
      return null; // the link refuses a certificate nobody can read, with its reason
    }
  }

  /** What the console shows `now`, or null while there is time. */
  function message(at, now) {
    const days = Math.floor((at - now) / DAY_MS);
    if (days >= WARN_DAYS) return null;
    const date = new Date(at).toISOString().slice(0, 10);
    const when = at <= now ? `ran out on ${date}` : `run out ${days === 0 ? 'within a day' : days === 1 ? 'in 1 day' : `in ${days} days`} (${date})`;
    return `^${at <= now || days < 4 ? 1 : 3}[fsx_core] The credentials for the core ${when}. Restart FXServer to load the renewed ones. `
      + 'If this line stays, run "fsx-server status --config <your fsx.toml>": the core could not renew them, or your '
      + 'server.cfg runs an old copy of credentials/<profile>/adapter/adapter.cfg.^7';
  }

  /**
   * Look now and once a day.
   * deps: `pems` (certificates), `print(line)`, `now()`, `setInterval`, `crypto`.
   */
  function watch({ pems, print, now, setInterval, crypto }) {
    const at = expiresAt(pems, crypto);
    if (at === null) return;
    const look = () => {
      const line = message(at, now());
      if (line !== null) print(line);
    };
    look();
    setInterval(look, DAY_MS);
  }

  const api = Object.freeze({ DAY_MS, WARN_DAYS, expiresAt, message, watch });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXExpiry = api;
})(globalThis);
