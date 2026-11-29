#![cfg_attr(all(not(debug_assertions), target_os = "windows"), windows_subsystem = "windows")]

fn main() {
    if let Err(e) = anilot::app::run() {
        eprintln!("AniLot: {e}");
        std::process::exit(1);
    }
}
