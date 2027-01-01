#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(code) = dsh_plus_plus_lib::cli::try_run(&args) {
        std::process::exit(code);
    }
    dsh_plus_plus_lib::run_gui();
}
