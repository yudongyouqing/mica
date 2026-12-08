//! Standalone cross-platform `mica-mux` daemon binary (Windows / Linux / macOS).

use std::time::Duration;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();

    // `mica-mux proxy --stdio [--socket PATH]`: bridge a byte-stream transport
    // (SSH / WSL stdio) to the local daemon's ctl & GUI endpoints (#198).
    if let Some(pos) = args.iter().position(|a| a == "proxy") {
        let mut ctl = mica_mux::endpoint::ctl_endpoint();
        let mut rest = args[pos + 1..].iter();
        while let Some(arg) = rest.next() {
            match arg.as_str() {
                "--stdio" => {} // stdio is the only transport; accepted for explicitness
                "--socket" => {
                    if let Some(v) = rest.next() {
                        ctl = v.clone();
                    }
                }
                _ => {}
            }
        }
        let gui = mica_mux::endpoint::gui_endpoint_for(&ctl);
        if let Err(e) = mica_mux::tunnel::run_stdio_proxy(&ctl, &gui) {
            eprintln!("mica-mux proxy: {e:#}");
            std::process::exit(1);
        }
        return;
    }

    let mut config = mica_mux::server::MuxConfig {
        gui_launcher: Some(mica_mux::server::default_gui_launcher()),
        ..mica_mux::server::MuxConfig::default()
    };
    let mut args = args.into_iter();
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
                println!(
                    "mica-mux [proxy --stdio] [--socket PATH] [--idle-grace-secs N] [--endpoint-json]"
                );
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
