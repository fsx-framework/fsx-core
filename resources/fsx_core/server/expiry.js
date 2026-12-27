// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * Tells the owner in the FXServer console that the credentials between
 * fsx_core and the core run out. Loads before server/adapter.js.
 *
 * All certificates of a profile are made together, so the adapter's own
 * ones tell how long the core's last. Only their dates are read.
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
    const effect = at <= now ? 'The core does not start again until you renew them' : 'After that the core does not start';
    return `^${at <= now || days < 4 ? 1 : 3}[fsx_core] The credentials of the core ${when}. ${effect}: stop the core, `
      + 'run "fsx-server credentials rotate --config <your fsx.toml>", start the core and restart FXServer.^7';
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
