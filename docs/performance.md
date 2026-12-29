# Performance

![The resource monitor of FiveM with FSX and its packages running](images/resource-monitor.jpg)

With the FSX packages running, all scripts together take about 0.1 ms per frame on a player's PC. On the server, a payment is on disk after about 4 ms, and you choose whether scripts wait for that.

| Mode | Setting | A script gets its answer | If FXServer crashes |
|---|---|---|---|
| **Quick mode** (default) | `quick_calls = true` | At once, after about 0.2 ms; the change is on disk about 4 ms later | Changes of the last moments can be lost |
| **Saving mode** | `quick_calls = false` | Once the change is on disk, after about 4 ms | Every change a script was told about is saved |

Set it in [`[adapter]`](configuration.md#adapter) and restart the core. Scripts need no change.

## Measured

How long a script waits for its answer:

| Call | 1.0.4 | Saving mode | Quick mode |
|---|---|---|---|
| Pay a player | 50 ms | 4 ms | 0.2 ms |
| Give or take an item | 50 ms | 4 ms | 0.3 ms |
| Count an item | 100 ms | 0.1 ms | 0.1 ms |
| 100 payments at once | 350 ms | 80 ms | 50 ms |
| Read a player's money | under 0.01 ms | under 0.01 ms | under 0.01 ms |

These are medians with one player online, on a Ryzen 9 9900X with an NVMe SSD and Windows 11. Your numbers depend mostly on your disk: saving mode waits for it on every change. At start, the core warns you if the disk is slow.

## Is 4 ms slow?

No. Players do not notice it, and the server does not stop for it. This is for saving mode, and for the calls that also wait in quick mode:

- A game running at 60 FPS draws a new picture every 17 ms. The answer is there before the next one.
- FXServer runs its scripts about every 50 ms. 4 ms is a small part of that.
- Only the script that asked waits. All other scripts and players go on.

It adds up only when one script makes many changes one after the other: in saving mode, paying 100 players in a loop takes about 0.4 seconds. Start each payment in its own `CreateThread` and they are saved together.

## Why not keep everything in memory?

A framework can answer fast by changing only its memory and saving players every few minutes. If the server crashes in between, the money and items of those minutes are gone, or exist twice.

FSX writes each change as it happens, in both modes. A crash costs nothing in saving mode, and at most the last moments in quick mode. The core still checks every change, and each one runs exactly once.

## Which mode should I use?

- **Stay with quick mode** if you are not sure. Scripts get their answer without waiting, and only a crash of FXServer or a power loss can cost the last moments.
- **Use saving mode** if no confirmed change may ever be lost.

Only simple changes are quick. Transfers between players, shops and vehicles always wait for the disk. [Quick calls](scripting.md#quick-calls) has the full list.
