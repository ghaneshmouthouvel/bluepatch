# bluepatch

A terminal UI that turns a Linux PC into a Bluetooth audio hub. Phones stream
music to the PC over Bluetooth (A2DP), and bluepatch lets you choose which
output each phone plays on: HDMI, built-in speakers, or a Bluetooth speaker
connected to the same PC.

![bluepatch screenshot](docs/screenshot.svg)

## Features

- Pair a phone with this PC, with a confirm prompt for the pairing code
- Scan for nearby devices (stops by itself after 30 seconds) and pair from the PC
- Connect several devices at once
- Route each phone's audio to a chosen output; routes are saved and applied
  again whenever that phone starts streaming
- Party mode: play one phone on several outputs at once, with automatic
  latency compensation and an optional extra delay per output
- Volume per phone, saved and restored on reconnect
- Keeps the PC from going to sleep by itself while a phone is playing; the
  screen still blanks and locks on its normal timeout
- Device details: battery level, Bluetooth codec (SBC, AAC, LDAC...), signal
  strength of nearby devices
- Command line for scripts: `bluepatch route`, `connect`, `volume`, `delay`, `list`
- Help screen (`?`), mouse support, and a layout that adapts to small terminals
- Show what's playing on the phone and control play/pause, next and previous
- Change the default output and its volume
- Background service: routes keep working when the UI is closed, and a
  Bluetooth speaker that is a route target gets connected automatically
- Works with Easy Effects: can exclude a phone from Easy Effects so its route
  is not overridden
- Event-driven: reacts to BlueZ and PipeWire change notifications instead of
  polling, so it uses almost no CPU while idle

## Requirements

- Linux with BlueZ 5 and PipeWire + WirePlumber
- Python 3 with `dbus-python` and PyGObject (on Ubuntu/Debian:
  `sudo apt install python3-dbus python3-gi`)
- Command-line tools `pw-dump`, `pw-metadata` and `wpctl` (shipped with
  PipeWire and WirePlumber)

## Install

```sh
git clone https://github.com/ghaneshmouthouvel/bluepatch.git
ln -s "$PWD/bluepatch/bluepatch" ~/.local/bin/bluepatch
bluepatch
```

## Background service

Routes are applied by whichever bluepatch is running. To keep them working
when the UI is closed, run the daemon as a systemd user service:

```sh
bluepatch --install-service   # install, enable and start
bluepatch --remove-service    # stop and remove
journalctl --user -u bluepatch -f   # logs
```

While the service runs, the UI shows `Service: running` and leaves routing to
the service. The service does not handle pairing; open the UI to pair.

## Command line

```sh
bluepatch list                                  # devices, outputs, routes
bluepatch connect "Phone"                       # a unique part of the name is enough
bluepatch route "Phone" hdmi                    # one output
bluepatch route "Phone" hdmi "Speaker"          # party mode: several outputs
bluepatch delay "Phone" hdmi 80                 # extra delay for one party output (ms)
bluepatch volume "Phone" 60%                    # or +5% / -5%
bluepatch route "Phone" default                 # follow the default output again
```

Settings are saved to `~/.config/bluepatch/routes.json`. The service applies
them immediately. Without the service the command applies them once. Party
mode only runs while the service or the UI is running.

## Party mode

Choosing several outputs for a phone creates a virtual output that copies the
audio to each of them. It runs as a small PipeWire client process (PipeWire's
`combine-stream` module), started by the service or the UI. PipeWire
compensates for the different latencies of the outputs, for example HDMI
against a Bluetooth speaker. If one speaker still plays early, add a delay to
it with `l` in the UI or `bluepatch delay`. A Bluetooth speaker in a route is
connected automatically when the phone starts playing.

## Sleep while playing

While a phone is playing, bluepatch (service or UI) asks GNOME not to suspend
the PC automatically. It uses the "suspend" inhibitor only, the same one video
players use, so:

- the screen still blanks and locks after the usual idle time
- closing the lid or choosing Suspend by hand still works
- the inhibitor is released 30 seconds after playback stops, so short pauses
  between songs don't let the PC sleep

Without GNOME it falls back to a systemd-logind sleep inhibitor.

## Keys

Press `?` in the UI for this list. The mouse also works: click a device to
select it, double-click to connect it, and scroll to move.

| Key | Action |
|---|---|
| ↑ ↓ | select device |
| d | receive mode: let phones find and pair with this PC (3 minutes) |
| s | scan for nearby devices (30 seconds) |
| c | connect or disconnect; pairs new devices first |
| a | connect all trusted devices |
| t | trust or untrust (trusted devices reconnect automatically) |
| x | forget device |
| r | choose which output(s) the selected device's audio plays on |
| l | party mode: extra delay per output |
| [ ] | volume of the selected device's audio |
| e | exclude the selected device from Easy Effects, or include it again |
| o | choose the default output |
| space / n / b | play-pause / next / previous on the phone |
| + / - | volume of the default output |
| ? | help |
| P | Bluetooth power on or off |
| q | quit (receive mode and scanning are turned off) |

Routes are stored in `~/.config/bluepatch/routes.json`.

## Easy Effects

[Easy Effects](https://github.com/wwmm/easyeffects) moves all app audio into
its own sink by default ("Process all output streams"), which would override
bluepatch routes. When you route a device to anything other than Easy Effects,
bluepatch offers to exclude that device:

- it adds the device's exact PipeWire stream name to `[StreamOutputs]
  blocklist` in `~/.config/easyeffects/db/easyeffectsrc`
- Easy Effects only reads that list at startup, so bluepatch restarts it
  (about one second of silence)
- the device then plays without effects

The stream name can change between connections. If the device was excluded
before, the service adds the new name automatically. Press `e` to include the
device in Easy Effects again. Tested with Easy Effects 8.1.

## License

MIT
