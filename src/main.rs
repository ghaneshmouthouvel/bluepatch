//! bluepatch: turn this PC into a Bluetooth audio hub.

mod bluez;
mod cli;
mod config;
mod daemon;
mod ee;
mod party;
mod pw;
mod router;
mod sleep;
mod ui;
mod util;

pub const USAGE: &str = "\
bluepatch: use this PC as a Bluetooth speaker and route each phone's audio.

Usage:
  bluepatch                         open the terminal UI
  bluepatch list                    show devices, outputs and routes
  bluepatch connect <device>        connect a paired device (name or MAC)
  bluepatch disconnect <device>
  bluepatch route <device> <output> [<output> ...]
                                    play device audio on one output, or on
                                    several at once (party mode)
  bluepatch route <device> default  follow the default output again
  bluepatch volume <device> <N%|+N%|-N%>
  bluepatch delay <device> <output> <ms>
                                    extra delay for one party-mode output
  bluepatch --daemon                run in the background (see --install-service)
  bluepatch --install-service       install + start the background service
  bluepatch --remove-service        stop + remove that service

Names are matched case-insensitively; a unique part of the name is enough.
Press ? in the UI for keys.";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        None => ui::run(),
        Some("-h" | "--help" | "help") => {
            println!("{USAGE}");
            0
        }
        Some("--daemon") => daemon::run_daemon(),
        Some("--debug-state") => {
            // hidden: dump what bluepatch sees (for troubleshooting)
            let pw = pw::PipeWire::start(|| {});
            pw.wait_ready(std::time::Duration::from_secs(3));
            println!("{:#?}", pw.snapshot());
            println!("{:#?}", config::load());
            0
        }
        Some("--install-service") => daemon::install_service(),
        Some("--remove-service") => daemon::remove_service(),
        Some("list" | "connect" | "disconnect" | "route" | "volume" | "delay") => cli::run(&args),
        Some(other) => {
            eprintln!("unknown command {other:?}; see bluepatch --help");
            2
        }
    };
    std::process::exit(code);
}
