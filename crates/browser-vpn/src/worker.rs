//! Detached `sing-box` worker entry point.
//!
//! SSC's instance backend spawns `current_exe __tunnel-worker …` for every
//! Local Proxy instance. The browser binary therefore has to understand that
//! hidden command. Keeping it here avoids leaking SSC types into `browser-app`.

use ssc::runtime::{run_instance_worker, InstanceMode};
use std::path::PathBuf;
use std::time::Duration;

/// Parse `__tunnel-worker` arguments and run until sing-box exits.
pub fn run_tunnel_worker(args: &[String]) -> Result<(), String> {
    let mut config: Option<PathBuf> = None;
    let mut singbox: Option<PathBuf> = None;
    let mut profile_id: Option<String> = None;
    let mut instance_id: Option<String> = None;
    let mut mode: Option<InstanceMode> = None;
    let mut proxy_port: Option<u16> = None;
    let mut clash_port: Option<u16> = None;

    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let value = || {
            args.get(i + 1)
                .cloned()
                .ok_or_else(|| format!("missing value for {flag}"))
        };
        match flag {
            "--config" => {
                config = Some(PathBuf::from(value()?));
                i += 2;
            }
            "--singbox" => {
                singbox = Some(PathBuf::from(value()?));
                i += 2;
            }
            "--profile-id" => {
                profile_id = Some(value()?);
                i += 2;
            }
            "--instance-id" => {
                instance_id = Some(value()?);
                i += 2;
            }
            "--mode" => {
                let raw = value()?;
                mode = Some(
                    InstanceMode::parse(&raw)
                        .ok_or_else(|| format!("invalid tunnel worker mode: {raw}"))?,
                );
                i += 2;
            }
            "--proxy-port" => {
                proxy_port = Some(
                    value()?
                        .parse()
                        .map_err(|e| format!("invalid --proxy-port: {e}"))?,
                );
                i += 2;
            }
            "--clash-port" => {
                clash_port = Some(
                    value()?
                        .parse()
                        .map_err(|e| format!("invalid --clash-port: {e}"))?,
                );
                i += 2;
            }
            other => return Err(format!("unknown tunnel worker argument: {other}")),
        }
    }

    let config = config.ok_or_else(|| "missing --config".to_string())?;
    let singbox = singbox.ok_or_else(|| "missing --singbox".to_string())?;
    // Never start a tunnel that is already detached from its browser (the
    // parent died between spawn and exec).
    #[cfg(unix)]
    if unsafe { libc::getppid() } <= 1 {
        return Ok(());
    }
    spawn_parent_watchdog(instance_id.clone());
    run_instance_worker(
        &config,
        &singbox,
        profile_id.as_deref(),
        instance_id.as_deref(),
        mode,
        proxy_port,
        clash_port,
    )
}

/// Stop this tunnel when the browser process that spawned us disappears.
///
/// SSC starts workers detached (their own process group) so they deliberately
/// survive terminal signals and a parent exit. That is also why a crashed or
/// force-quit browser leaves sing-box running and holding its loopback ports.
/// The worker is still a direct child of the browser, so when the parent dies
/// the kernel reparents it — use that as the shutdown signal.
#[cfg(unix)]
fn spawn_parent_watchdog(instance_id: Option<String>) {
    let parent = unsafe { libc::getppid() };
    if parent <= 1 {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("vpn-parent-watch".into())
        .spawn(move || loop {
            std::thread::sleep(Duration::from_secs(2));
            if unsafe { libc::getppid() } == parent {
                continue;
            }
            // The browser is gone. Tear down our sing-box child (SSC's
            // stop path verifies ownership before signalling anything).
            if let Some(id) = instance_id.as_deref() {
                if let Ok(paths) = ssc::runtime::InstancePaths::for_id(id) {
                    let _ = ssc::runtime::stop_instance(&paths);
                }
            }
            std::thread::sleep(Duration::from_millis(250));
            std::process::exit(0);
        });
}

#[cfg(not(unix))]
fn spawn_parent_watchdog(_instance_id: Option<String>) {}
