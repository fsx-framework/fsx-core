#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Runs the FSX core and FXServer in one container, for panels such as
# Pterodactyl and Pelican. Put it in front of the server's start command:
#
#   exec bash fsx/supervisor/linux/fsx-container.sh COMMAND [ARGUMENT]...
#
# Without a command it runs the core alone, for a container of its own that
# shares the network of the FXServer container.
#
# The release is found from the place of this file. The configuration, the
# credentials, the world and its backups live in FSX_WORLD.
#
#   FSX_WORLD           folder of the world (fsx-world in the current folder)
#   FSX_BACKUP_MINUTES  time between two backups, 0 for none (10)
#   FSX_BACKUP_KEEP     number of backups that stay (72)
#
# The first start creates what is missing. Every start updates the world to
# the release. The core renews its credentials by itself; the ones that run out
# within 14 days all the same, or did already, are renewed before the start.
# When the server ends, the core finishes its work and stops too.
#
# A console line that starts with "fsx" is a command of the core, such as
#   fsx resources sync --resources resources --apply
#
# Exit status: that of the server; 2 when the core cannot start.

set -u

RELEASE=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd) || exit 2
FSX=$RELEASE/bin/fsx-server
WORLD=${FSX_WORLD:-$PWD/fsx-world}
CONFIG=$WORLD/fsx.toml
BACKUPS=$WORLD/backups
HOLD=$WORLD/.hold # the core stays off while this file exists
BACKUP_MINUTES=${FSX_BACKUP_MINUTES:-10}
BACKUP_KEEP=${FSX_BACKUP_KEEP:-72}
RENEW_DAYS=14
RESTARTS=5 # of the core within RESTART_WINDOW seconds
RESTART_WINDOW=300
QUIT_WAIT=5

say() { printf '[fsx] %s\n' "$*"; }
fail() {
    say "$*"
    exit 2
}

# Runs one command of the core and shows its output only when it fails.
quietly() {
    local out
    out=$("$FSX" "$@" --config "$CONFIG" 2>&1) && return
    printf '%s\n' "$out"
    return 1
}

setup() {
    [[ $BACKUP_MINUTES =~ ^[0-9]+$ ]] || fail "FSX_BACKUP_MINUTES must be a whole number"
    [[ $BACKUP_KEEP =~ ^[1-9][0-9]*$ ]] || fail "FSX_BACKUP_KEEP must be a whole number from 1"
    # An unpacked archive may have lost this bit in a file manager.
    [ -x "$FSX" ] || chmod u+x "$FSX" || fail "$FSX cannot be run"
    [ -d "$WORLD" ] || mkdir -m 700 "$WORLD"
    mkdir -p "$WORLD/data" "$BACKUPS" || fail "$WORLD cannot be written"
    rm -f -- "$HOLD"
    if [ ! -f "$CONFIG" ]; then
        say "first start: writing $CONFIG"
        # With resource_policy on, "fsx resources sync" can approve packages.
        sed 's/^# \(resource_policy = \)/\1/' "$RELEASE/config/fsx.example.toml" >"$CONFIG" || fail "$CONFIG cannot be written"
    fi
    approvals
    if [ ! -d "$WORLD/credentials" ]; then
        say "first start: creating the credentials and the world"
        quietly provision || fail "the credentials were not created"
        quietly init || fail "the world was not created"
    fi
}

# The core does not start while the file of resource_policy is missing.
approvals() {
    local file empty
    file=$(sed -nE 's/^resource_policy *= *"([^"]+)".*/\1/p' "$CONFIG")
    [[ $file == /* ]] || file=$WORLD/$file
    [ -e "$file" ] && return
    empty=$(mktemp -d) || fail "no temporary folder"
    quietly resources sync --resources "$empty" --apply || fail "$file was not created"
    rmdir -- "$empty"
}

migrate() {
    local plan
    plan=$("$FSX" migrate --plan --config "$CONFIG" 2>&1) || {
        printf '%s\n' "$plan"
        fail "the world cannot be read"
    }
    [[ $plan == *'"pending":[]'* ]] && return
    say "updating the world to this release"
    backup || fail "no backup, so the world was not updated"
    quietly migrate --apply || fail "the world was not updated"
}

renew() {
    local report
    report=$("$FSX" check --config "$CONFIG" 2>&1)
    if [[ $report =~ \"daysLeft\":(-?[0-9]+) ]]; then
        [ "${BASH_REMATCH[1]}" -gt "$RENEW_DAYS" ] && return
    elif [[ $report == *'"renewal":true'* ]]; then
        return # a change that stopped midway: the core finishes it
    elif [[ $report != *expired* ]]; then
        printf '%s\n' "$report"
        fail "the core cannot start, see the lines above"
    fi
    say "renewing the credentials"
    quietly credentials rotate || fail "the credentials were not renewed"
    quietly check || fail "the core cannot start, see the lines above"
}

backup() {
    local all old
    quietly backup --to "$BACKUPS" --verify || return 1
    all=("$BACKUPS"/*.fsxbak) # the time is in the name: oldest first
    for old in "${all[@]:0:$((${#all[@]} > BACKUP_KEEP ? ${#all[@]} - BACKUP_KEEP : 0))}"; do
        rm -f -- "$old" "$old.json" "$old.verified"
    done
}

backups() {
    [ "$BACKUP_MINUTES" -gt 0 ] || return
    while sleep $((BACKUP_MINUTES * 60)); do
        backup || say "this backup failed"
    done
}

# Keeps the core running until SIGUSR1. A stopped container sends SIGTERM to
# every process at once; the core has a session of its own and this function
# waits for SIGUSR1, so that the server can finish first.
core() {
    local pid=0 stop=0 code starts=()
    trap 'stop=1; [ "$pid" -gt 0 ] && kill -TERM "$pid" 2>/dev/null' USR1
    trap '[ "$pid" -gt 0 ] && kill -TERM "$pid" 2>/dev/null' USR2
    trap : TERM INT
    while [ "$stop" -eq 0 ]; do
        starts+=("$SECONDS")
        setsid "$FSX" serve --config "$CONFIG" </dev/null &
        pid=$!
        [ "$stop" -eq 1 ] && kill -TERM "$pid" 2>/dev/null
        while kill -0 "$pid" 2>/dev/null; do wait "$pid"; done
        wait "$pid"
        code=$?
        [ "$stop" -eq 1 ] && return
        if [ -e "$HOLD" ]; then
            while [ -e "$HOLD" ] && [ "$stop" -eq 0 ]; do sleep 0.2; done
            starts=()
            continue
        fi
        if [ "$code" -eq 2 ]; then
            say "the core stopped, see the lines above"
            return 2
        fi
        if [ "${#starts[@]}" -ge "$RESTARTS" ] && [ $((SECONDS - starts[-RESTARTS])) -lt "$RESTART_WINDOW" ]; then
            say "the core stopped $RESTARTS times in a short time and stays off"
            return 1
        fi
        say "the core stopped (status $code) and starts again"
        sleep 5 &
        wait $!
    done
}

# Runs a console line that starts with "fsx" as a command of the core. The core
# pauses for the commands that need it stopped.
core_command() {
    local words args out tries
    words=$(xargs -n 1 printf '%s\n' <<<"${1#fsx}" 2>/dev/null) || {
        say "a quote is missing in this command"
        return
    }
    mapfile -t args <<<"$words"
    case ${args[0]} in
        '') args=(help) ;;
        help | version) ;;
        serve | stop)
            say "use the buttons of the panel to start and stop"
            return
            ;;
        *) args+=(--config "$CONFIG") ;;
    esac
    for ((tries = 0; tries < 50; tries++)); do
        out=$("$FSX" "${args[@]}" 2>&1)
        [[ $out == *"is held by another process"* ]] || break
        if [ ! -e "$HOLD" ]; then
            say "the core pauses for this command"
            : >"$HOLD"
            kill -USR2 "$CORE"
        fi
        sleep 0.2
    done
    rm -f -- "$HOLD"
    printf '%s\n' "$out"
}

# Hands the console to the server line by line. Panels stop a server with the
# line "quit"; txAdmin does not act on it, so SIGTERM follows after a while.
console() {
    local line
    while IFS= read -r line; do
        if [[ $line =~ ^fsx([[:space:]]|$) ]]; then
            core_command "$line" >&3
            continue
        fi
        printf '%s\n' "$line"
        if [ "$line" = quit ]; then
            sleep "$QUIT_WAIT"
            kill -TERM $$
        fi
    done
    exec sleep infinity # FXServer would take the end of its input for ^C
}

setup
migrate
renew

core &
CORE=$!
backups &
BACKUPS_JOB=$!
if [ "$#" -gt 0 ]; then
    # A background command ignores SIGINT, and some images stop with it.
    env --default-signal=INT true 2>/dev/null && set -- env --default-signal=INT "$@"
    exec 3>&1 # the console, for the answers of core commands
    "$@" < <(console <&0) 3>&- &
    CHILD=$!
    trap 'kill -TERM "$CHILD" 2>/dev/null' TERM
    trap 'kill -INT "$CHILD" 2>/dev/null' INT
else
    CHILD=$CORE
    trap 'kill -USR1 "$CORE" 2>/dev/null' TERM INT
fi

while kill -0 "$CHILD" 2>/dev/null; do wait "$CHILD"; done
wait "$CHILD"
CODE=$?

kill "$BACKUPS_JOB" 2>/dev/null
kill -USR1 "$CORE" 2>/dev/null
while kill -0 "$CORE" 2>/dev/null; do wait "$CORE"; done
exit "$CODE"
