//! Windows named-pipe transport tests.
//!
//! These mirror the platform-neutral round-trip tests in
//! `src/transport/mod.rs`, but exercise the Windows-specific paths directly:
//! pipe creation/connect, idle read timeouts, client disconnect and shutdown.
//!
//! ```text
//! cargo test -p browser-ipc --test named_pipe -- --nocapture   # on Windows
//! ```

#![cfg(windows)]

use browser_ipc::{connect, listen, ContentToBrowser, Envelope, IpcWriter, PROTOCOL_VERSION};
use std::time::{Duration, Instant};

fn temp_socket(tag: &str) -> std::path::PathBuf {
    let id = format!(
        "{}-{tag}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    std::env::temp_dir().join(format!("rb-pipe-{id}"))
}

#[test]
fn named_pipe_roundtrip() {
    let path = temp_socket("roundtrip");
    let listener = listen(&path).unwrap();
    let client = std::thread::spawn({
        let path = path.clone();
        move || {
            let stream = connect(&path).unwrap();
            let mut writer = IpcWriter::new(stream.try_clone().unwrap());
            writer.generation = 1;
            writer
                .send(&Envelope::with_generation(
                    1,
                    1,
                    ContentToBrowser::HelloAck {
                        pid: 7,
                        protocol_version: PROTOCOL_VERSION,
                    },
                ))
                .unwrap();
        }
    });

    let mut reader = browser_ipc::IpcReader::new(listener.accept().unwrap());
    let env = reader.recv::<ContentToBrowser>().unwrap();
    assert!(matches!(
        env.payload,
        ContentToBrowser::HelloAck { pid: 7, .. }
    ));
    client.join().unwrap();
}

#[test]
fn named_pipe_idle_read_times_out() {
    let path = temp_socket("idle");
    let listener = listen(&path).unwrap();
    let client = std::thread::spawn({
        let path = path.clone();
        move || {
            let _stream = connect(&path).unwrap();
            std::thread::sleep(Duration::from_millis(600));
        }
    });

    let mut reader = browser_ipc::IpcReader::new(listener.accept().unwrap());
    reader.set_read_timeout(Some(Duration::from_millis(100)));
    let started = Instant::now();
    let msg = reader
        .try_recv::<ContentToBrowser>()
        .expect("idle read must not fail");
    assert!(msg.is_none());
    assert!(started.elapsed() < Duration::from_secs(2));
    client.join().unwrap();
}

#[test]
fn named_pipe_client_disconnect_is_eof() {
    let path = temp_socket("disconnect");
    let listener = listen(&path).unwrap();
    let client = std::thread::spawn({
        let path = path.clone();
        move || {
            let stream = connect(&path).unwrap();
            drop(stream);
        }
    });

    let mut reader = browser_ipc::IpcReader::new(listener.accept().unwrap());
    reader.set_read_timeout(Some(Duration::from_secs(2)));
    let result = reader.try_recv::<ContentToBrowser>();
    assert!(
        matches!(result, Err(browser_ipc::IpcError::Disconnected)),
        "expected disconnect, got {result:?}"
    );
    client.join().unwrap();
}

#[test]
fn named_pipe_shutdown_unblocks_reader() {
    let path = temp_socket("shutdown");
    let listener = listen(&path).unwrap();
    let client = std::thread::spawn({
        let path = path.clone();
        move || {
            let _stream = connect(&path).unwrap();
            std::thread::sleep(Duration::from_millis(500));
        }
    });

    let stream = listener.accept().unwrap();
    let kick = stream.try_clone().unwrap();
    let mut reader = browser_ipc::IpcReader::new(stream);
    reader.set_read_timeout(None);
    let started = Instant::now();
    let reader_thread = std::thread::spawn(move || reader.try_recv::<ContentToBrowser>());
    std::thread::sleep(Duration::from_millis(100));
    kick.shutdown_read().unwrap();
    let result = reader_thread.join().unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(
        matches!(result, Err(browser_ipc::IpcError::Disconnected) | Ok(None)),
        "unexpected shutdown result: {result:?}"
    );
    client.join().unwrap();
}

#[test]
fn named_pipe_paths_are_distinct() {
    let a = temp_socket("a");
    let b = temp_socket("b");
    let la = listen(&a).unwrap();
    let lb = listen(&b).unwrap();
    let ca = std::thread::spawn({
        let a = a.clone();
        move || connect(&a).map(|s| IpcWriter::new(s))
    });
    let cb = std::thread::spawn({
        let b = b.clone();
        move || connect(&b).map(|s| IpcWriter::new(s))
    });
    let sa = la.accept().unwrap();
    let sb = lb.accept().unwrap();
    assert!(ca.join().unwrap().is_ok());
    assert!(cb.join().unwrap().is_ok());
    drop((sa, sb));
}
