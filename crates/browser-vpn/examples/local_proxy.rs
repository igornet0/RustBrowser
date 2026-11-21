//! Development helper: start one or more SSC Local Proxy instances and hold
//! them open. The first session uses Full VPN; additional sessions use
//! Selective with `example.com` blocked, to demonstrate policy isolation.
//!
//! ```bash
//! cargo run -p browser-vpn --example local_proxy -- \
//!     /tmp/rb-vpn 'vless://uuid@127.0.0.1:18443?security=none&type=tcp#Local'
//! ```
//!
//! The same binary answers SSC's hidden `__tunnel-worker` command, so the
//! detached sing-box worker can be spawned from this example.

use browser_vpn::{
    policy_with_mode, Action, BrowserVpnService, MatchKind, PolicyMode, PolicyRule,
};
use std::io::Read;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(idx) = args.iter().position(|a| a == "__tunnel-worker") {
        if let Err(err) = browser_vpn::run_tunnel_worker(&args[idx + 1..]) {
            eprintln!("worker error: {err}");
            std::process::exit(1);
        }
        return;
    }

    let root = args
        .get(1)
        .cloned()
        .unwrap_or_else(|| std::env::temp_dir().join("rb-vpn-example").display().to_string());
    let uris: Vec<String> = args.iter().skip(2).cloned().collect();
    if uris.is_empty() {
        eprintln!("usage: local_proxy <root> <share-uri> [<share-uri> ...]");
        std::process::exit(2);
    }

    let service = BrowserVpnService::open_at(root).expect("open vpn service");
    for (index, uri) in uris.iter().enumerate() {
        let key = service.keys().add_uri(uri).expect("add key");
        let policy = if index == 0 {
            policy_with_mode(PolicyMode::Full)
        } else {
            let mut p = policy_with_mode(PolicyMode::Selective);
            p.rules.push(PolicyRule::new(
                MatchKind::Domain,
                "example.com",
                Action::Block,
            ));
            p
        };
        let session = format!("local-example-{index}");
        let status = service
            .connect(&session, &key.id, &policy, false, None)
            .expect("connect");
        println!(
            "{session}: state={:?} endpoint={:?} instance={}",
            status.state, status.endpoint, status.instance_id
        );
    }
    println!("press Enter to stop");
    let _ = std::io::stdin().read(&mut [0u8; 1]);
}
