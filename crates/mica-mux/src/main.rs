//! Standalone cross-platform `mica-mux` daemon binary (Windows / Linux / macOS).

use std::time::Duration;

fn main() {
    let mut config = mica_mux::server::MuxConfig {
        gui_launcher: Some(mica_mux::server::default_gui_launcher()),
        ..mica_mux::server::MuxConfig::default()
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => {
                if let Some(v) = args.next() {
                    config.endpoint = v;
                }
            }
            "--idle-grace-secs" => {
                if let Some(v) = args.next()
                    && let Ok(secs) = v.parse::<u64>()
                {
                    config.idle_grace = Duration::from_secs(secs);
                }
            }
            "--endpoint-json" => {
                let info = mica_mux::endpoint::inspect_endpoint();
                println!(
                    "{}",
                    serde_json::to_string(&info).expect("serialize endpoint")
                );
                return;
            }
            "--help" | "-h" => {
                println!("mica-mux [--socket PATH] [--idle-grace-secs N] [--endpoint-json]");
                return;
            }
            _ => {}
        }
    }

    match mica_mux::server::start(config) {
        Ok(srv) => srv.wait(),
        Err(e) => {
            eprintln!("mica-mux: failed to start: {e}");
            std::process::exit(1);
        }
    }
}
