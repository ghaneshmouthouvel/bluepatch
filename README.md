# bluepatch

A terminal UI that turns a Linux PC into a Bluetooth audio hub. Phones stream
music to the PC over Bluetooth (A2DP), and bluepatch lets you choose which
output each phone plays on: HDMI, built-in speakers, or a Bluetooth speaker
connected to the same PC.

```
bluepatch  adapter my-pc
Bluetooth: ON   Receive mode: OFF (press d to pair a new phone)
Output:    Built-in Audio Digital Stereo (HDMI)  vol 78%
Playing:   ▶ Artist - Song title
──────────────────────────────────────────────────────────────
Devices   (s to scan nearby)
> ● My Phone      phone   AA:BB:CC:11:22:33  trusted connected ♪ streaming
  ○ BT Speaker    headset AA:BB:CC:44:55:66  trusted
──────────────────────────────────────────────────────────────
Audio routing  (select a device, press r to choose its output)
   ♪ My Phone     → Built-in Audio Digital Stereo (HDMI)
```

## Features

- Pair a phone with this PC, with a confirm prompt for the pairing code
- Scan for nearby devices (stops by itself after 30 seconds) and pair from the PC
- Connect several devices at once
- Route each phone's audio to a chosen output; routes are saved and applied
  again whenever that phone starts streaming
- Show what's playing on the phone and control play/pause, next and previous
- Change the default output and its volume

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

## Keys

| Key | Action |
|---|---|
| ↑ ↓ | select device |
| d | receive mode: let phones find and pair with this PC (3 minutes) |
| s | scan for nearby devices (30 seconds) |
| c | connect or disconnect; pairs new devices first |
| a | connect all trusted devices |
| t | trust or untrust (trusted devices reconnect automatically) |
| x | forget device |
| r | choose which output the selected device's audio plays on |
| o | choose the default output |
| space / n / b | play-pause / next / previous on the phone |
| + / - | volume of the default output |
| P | Bluetooth power on or off |
| q | quit (receive mode and scanning are turned off) |

Routes are stored in `~/.config/bluepatch/routes.json`.

## Easy Effects

If [Easy Effects](https://github.com/wwmm/easyeffects) is set to process all
output streams, it captures phone audio and overrides bluepatch routes.
bluepatch shows a warning when this happens. To fix it, exclude the phone in
Easy Effects (Output tab, then Exclude), or turn off "Process all output
streams" in its preferences.

## License

MIT
