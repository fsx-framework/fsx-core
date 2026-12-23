// SPDX-License-Identifier: GPL-3.0-only
'use strict';

/*
 * txAdmin integration. Loads before server/extensions.js, which wires it to
 * txAdmin's server events (local events of its monitor resource; a client
 * cannot send them):
 *
 * - `txAdmin:events:announcement` `{ author, message }`: a toast to every
 *   player through the presentation resource (`fsx_presentation`), when it
 *   has a `toast` export.
 * - `txAdmin:events:scheduledRestart` `{ secondsRemaining,
 *   translatedMessage? }`: a warning toast to every player and a `staff`
 *   log entry.
 * - `txAdmin:events:serverShuttingDown` `{ delay, author, message }`:
 *   lockdown and a graceful save. New connections are refused ("The
 *   server is restarting."), every ready player's session (position,
 *   heading, health, armour and bucket from the server ped) is saved with
 *   `session.save` as fsx_core (which needs `session.write`), the event
 *   `server.shutdown` reaches every resource through FSX.on so packages
 *   save their own state, and a toast tells players. Saving once is
 *   enough: a second shutdown event saves nothing again.
 * - `txAdmin:events:healedPlayer` is not handled here: it is for a medical resource.
 *
 * Scripts of one resource share a global scope, so everything here stays
 * inside one function scope.
 */
(function (root) {
  const MAX_TEXT = 300;
  const TEXT = Object.freeze({
    announcement: 'Announcement',
    restartTitle: 'Server restart',
    restart: (s) => (s >= 120 ? `The server restarts in ${Math.round(s / 60)} minutes.` : `The server restarts in ${Math.max(1, Math.round(s))} seconds.`),
    shutdown: 'The server is shutting down. Your progress has been saved.',
    lockdown: 'The server is restarting. Try again in a moment.',
  });

  function line(v, max = MAX_TEXT) {
    return [...String(v === undefined || v === null ? '' : v).replace(/[\u0000-\u001f\u007f-\u009f\u2028\u2029]/g, ' ')]
      .slice(0, max).join('').trim();
  }

  /**
   * deps: `toast(src, { text, title, kind, duration })` (returns false
   * when none can be shown), `players()` joined sources, `close(text)`
   * refuses new connections, `save(cb(saved, failed))` saves every ready session,
   * `emit(event, payload)` to FSX.on handlers, `log(category, title,
   * fields)`, `mark(event, fields)`.
   */
  function create(d) {
    let shuttingDown = false;

    function toastAll(t) {
      let sent = 0;
      for (const src of d.players()) if (d.toast(src, t)) sent++;
      return sent;
    }

    function announcement(data) {
      const text = line(data && data.message);
      if (text === '') return 0;
      const author = line(data && data.author, 64);
      const sent = toastAll({ text, title: author ? `${TEXT.announcement} (${author})` : TEXT.announcement, kind: 'info', duration: 15000 });
      d.mark('txadmin.announcement', { players: sent });
      return sent;
    }

    function scheduledRestart(data) {
      const seconds = Number(data && data.secondsRemaining);
      if (!Number.isFinite(seconds) || seconds < 0) return 0;
      const text = line(data.translatedMessage) || TEXT.restart(seconds);
      const sent = toastAll({ text, title: TEXT.restartTitle, kind: 'warning', duration: 15000 });
      d.mark('txadmin.restart_warning', { secondsRemaining: Math.round(seconds), players: sent });
      d.log('staff', 'Scheduled restart', [['In', `${Math.round(seconds)} s`, true]]);
      return sent;
    }

    function serverShuttingDown(data) {
      if (shuttingDown) return false;
      shuttingDown = true;
      const delayMs = Number.isFinite(Number(data && data.delay)) ? Math.max(0, Math.round(Number(data.delay))) : 0;
      const reason = line(data && data.message, 200);
      d.close(TEXT.lockdown);
      d.emit('server.shutdown', { delayMs, reason: reason || null });
      d.save((saved, failed) => {
        d.mark('txadmin.shutdown', { delayMs, saved, failed });
        d.log('staff', 'Server shutting down', [['By', line(data && data.author, 64) || 'txAdmin', true], ['Sessions saved', String(saved), true]]);
        toastAll({ text: TEXT.shutdown, title: TEXT.restartTitle, kind: 'warning', duration: 10000 });
      });
      return true;
    }

    return Object.freeze({ announcement, scheduledRestart, serverShuttingDown, shuttingDown: () => shuttingDown });
  }

  const api = Object.freeze({ TEXT, create });
  if (typeof module === 'object' && module && module.exports) module.exports = api;
  root.FSXTxAdmin = api;
})(globalThis);
