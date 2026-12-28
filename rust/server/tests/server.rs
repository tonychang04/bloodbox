#![allow(clippy::unwrap_used)] // A failed unwrap is a failed test.

use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

const KEY: &str = "test-key-0123456789-0123456789-abc";

fn server(database: &Path, port: u16) -> Child {
    Command::new(env!("CARGO_BIN_EXE_bloodbox"))
        .env("BLOODBOX_API_KEY", KEY)
        .env("BLOODBOX_DB", database)
        .env("BLOODBOX_PORT", port.to_string())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn wait_for(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < deadline, "the server did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_second_server_with_the_same_database_refuses_to_start() {
    let folder = tempfile::tempdir().unwrap();
    let port = free_port();
    let database = folder.path().join("test.db");
    let mut first = server(&database, port);
    wait_for(port);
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

/// Like `bloodbox exec ID 'cat big' | head -1`.
#[test]
fn a_closed_pipe_is_an_error_and_no_crash() {
    let folder = tempfile::tempdir().unwrap();
    let port = free_port();
    let mut server = Command::new(env!("CARGO_BIN_EXE_bloodbox"))
        .env("BLOODBOX_API_KEY", KEY)
        .env("BLOODBOX_BACKEND", "fake")
        .env("BLOODBOX_DB", folder.path().join("test.db"))
        .env("BLOODBOX_PORT", port.to_string())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for(port);
    let client = |arguments: &[&str]| {
        let mut client = Command::new(env!("CARGO_BIN_EXE_bloodbox"));
        client
            .args(arguments)
            .env("BLOODBOX_API_KEY", KEY)
            .env("BLOODBOX_URL", format!("http://127.0.0.1:{port}"));
        client
    };
    let made = client(&["create"]).output().unwrap();
    let id = String::from_utf8(made.stdout).unwrap();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let mut exec = client(&["exec", id.trim(), "echo hello"]);
    let ran = exec.stdout(writer).output().unwrap();
    server.kill().unwrap();
    server.wait().unwrap();
    let message = String::from_utf8(ran.stderr).unwrap();
    assert_eq!(ran.status.code(), Some(1), "{message}");
    assert!(message.starts_with("bloodbox: "), "{message}");
}
