# Command-line reference

Run `blackshark-ctl` from the same user session as `blacksharkd`. The CLI uses the session D-Bus service `net.blackshark1`. [Installation and daemon startup](installation.md#run-the-daemon-on-demand)

## Read status in scripts

`blackshark-ctl status` and `blackshark-ctl status --json` print the same JSON object to stdout. Exit code `0` means the daemon answered. Check `connected` before using the other fields as live readings. When the headset is asleep or disconnected, those fields contain cached values or startup defaults.

| Field | JSON type | Meaning |
| --- | --- | --- |
| `connected` | boolean | Whether the daemon can reach the headset. |
| `battery_percentage` | integer | Most recent battery sample, from `0` to `100`. |
| `eq_preset` | integer | Cached preset index, from `0` to `8`. |
| `sidetone` | integer | Microphone monitoring level, from `0` to `15`. |
| `anc_enabled` | boolean | Whether active noise cancellation is enabled. |
| `anc_level` | integer | ANC strength setting, from `1` to `4`. |
| `power_savings_minutes` | integer | Auto-shutoff timeout in minutes. `0` disables it. |
| `firmware_version` | string | Reported firmware, such as `1.4.4`. Empty before a successful read or when the daemon lacks this property, as in the upstream `v0.1.7` release. |

With `jq` installed, this shell snippet reads the percentage and handles an unreachable daemon separately from a disconnected headset.

```bash
status=$(blackshark-ctl status --json) || exit 1
printf '%s\n' "$status" | jq -r 'if .connected then "\(.battery_percentage)%" else "disconnected" end'
```

If the daemon is unreachable, `status` writes an error to stderr, emits no JSON, and exits nonzero. Invalid arguments exit with code `2`.

## Query and control the headset

These commands require a connected headset. They print a text result on success and exit nonzero on failure.

| Command example | Behavior |
| --- | --- |
| `blackshark-ctl battery` | Takes a fresh battery sample. Prints a line such as `battery: 83% (charging)` and includes the suffix when charging. |
| `blackshark-ctl sidetone 5` | Sets how much of your microphone you hear. `0` is silent and `15` is highest. |
| `blackshark-ctl eq 3` | Selects EQ slot `3` (Music). See the slot numbers below. |
| `blackshark-ctl anc on 3` | Enables ANC at level `3`. Use `anc off` to disable it. The level defaults to `4`. `true` and `1` also enable ANC. `false` and `0` disable it. |
| `blackshark-ctl power-savings 30` | Sets the auto-shutoff timeout. Allowed values are `0`, `15`, `30`, `45`, and `60` minutes. |

EQ slots `0`–`4` are Flat (shown as Default in the desktop controls), Game, Movie, Music, and Counter-Strike 2. Slots `5`–`8` use the Flat curve under their own indices. If you select slot `0`, the daemon restores it on reconnect during that run. A saved `eq_preset = 0` leaves the headset's EQ as it is when the daemon starts.

## Watch connection and battery changes

Run `blackshark-ctl monitor` for a line-oriented text stream. It prints an initial `connected` summary or `disconnected`, then reports `connected_changed`, `battery_changed`, and `sidetone_changed` events. It waits through daemon restarts on the same session bus, reads the new daemon's state when it appears, and exits with an error if the session bus connection is lost. Press `Ctrl+C` to stop it.

```text
connected  battery=83% charging=false sidetone=3
battery_changed  percentage=83  charging=true
sidetone_changed  sidetone=5
connected_changed  connected=false
```

Use `battery` for a fresh charging reading or `monitor` for observed charging changes, including changes at the same percentage. The daemon normally samples battery state every five minutes while connected and refreshes it on reconnect and on `battery` requests.
