# bluepatch

Use your Linux PC as a Bluetooth speaker for your phone, and choose where the
music plays: monitor speakers, laptop speakers, a Bluetooth speaker, or
several at once.

![bluepatch screenshot](docs/screenshot.svg)

## What it does

- Pair and connect phones and speakers
- Send each phone's music to the output you pick (it remembers)
- Party mode: play one phone on several speakers at once
- Volume per phone
- Shows battery, codec and the song that's playing; play/pause/next from the PC
- Keeps the PC awake while music plays (the screen still locks)
- Runs in the background, so you don't need to keep it open

## Install

Needs Linux (x86_64) with PipeWire and BlueZ.

**Ubuntu, Debian, Fedora and others**

```sh
mkdir -p ~/.local/bin
curl -Lo ~/.local/bin/bluepatch https://github.com/ghaneshmouthouvel/bluepatch/releases/latest/download/bluepatch-x86_64-linux
chmod +x ~/.local/bin/bluepatch
bluepatch --install-service   # optional: keep routes working when the UI is closed
```

**Arch Linux**

```sh
git clone https://github.com/ghaneshmouthouvel/bluepatch.git
cd bluepatch/packaging/arch/bluepatch-bin && makepkg -si
systemctl --user enable --now bluepatch   # optional background service
```

Use `packaging/arch/bluepatch` instead to build from source. Bluetooth is off
by default on Arch: `sudo systemctl enable --now bluetooth`.

## Use

Run `bluepatch` and press `?` for help.

1. Press `d`, then pick this PC in your phone's Bluetooth list.
2. Play music on the phone.
3. Press `r` to choose where it plays.

Main keys: `↑ ↓` select · `c` connect · `r` route · `[ ]` phone volume ·
`s` scan · `space` play/pause · `q` quit

Or from the command line:

```sh
bluepatch list
bluepatch route "Phone" hdmi              # one output
bluepatch route "Phone" hdmi "Speaker"    # party mode
bluepatch volume "Phone" 60%
```

## Good to know

- **Easy Effects:** it grabs all audio by default. bluepatch offers to exclude
  your phone from it so your choice sticks (this restarts Easy Effects once).
- **Monitor speakers:** while music plays through the monitor, bluepatch keeps
  the monitor on so the sound doesn't jump to the laptop. The screen still
  locks as usual.
- **Party mode sync:** delays are matched automatically. If a speaker still
  plays early, press `l` to add a delay.

Settings are saved in `~/.config/bluepatch/routes.json`.

## License

MIT
