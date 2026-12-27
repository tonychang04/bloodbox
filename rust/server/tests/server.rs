#![allow(clippy::unwrap_used)] // A failed unwrap is a failed test.

use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn server(database: &Path, port: u16) -> Child {
    Command::new(env!("CARGO_BIN_EXE_bloodbox"))
        .env("BLOODBOX_API_KEY", "test-key-0123456789-0123456789-abc")
        .env("BLOODBOX_DB", database)
        .env("BLOODBOX_PORT", port.to_string())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

#[test]
fn a_second_server_with_the_same_database_refuses_to_start() {
    let folder = tempfile::tempdir().unwrap();
    let port = free_port();
    let database = folder.path().join("test.db");
    let mut first = server(&database, port);
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < deadline, "the first server did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    // The port opens just before the lock is taken.
    std::thread::sleep(Duration::from_millis(500));

    let link = folder.path().join("link.db");
    std::os::unix::fs::symlink(&database, &link).unwrap();
    let second = server(&link, free_port()).wait_with_output().unwrap();
    first.kill().unwrap();
    first.wait().unwrap();
    assert!(!second.status.success());
    let message = String::from_utf8(second.stderr).unwrap();
    assert!(
        message.contains("in use by another bloodbox server"),
        "{message}"
    );
}
