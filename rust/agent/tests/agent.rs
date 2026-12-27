#![allow(clippy::unwrap_used)] // A failed unwrap is a failed test.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use bloodbox_agent::protocol::{
    Command, ErrorKind, MAX_FILE_BYTES, MAX_OUTPUT_BYTES, Request, Response, read_message,
    write_message,
};
use tokio::io::AsyncWriteExt;

async fn ask(request: Request, body: &[u8]) -> (Response, Vec<u8>) {
    let (mut here, there) = tokio::io::duplex(64 * 1024);
    let agent = tokio::spawn(bloodbox_agent::serve(there));
    write_message(&mut here, &request, body).await.unwrap();
    let answer = read_message(&mut here).await.unwrap();
    agent.await.unwrap().unwrap();
    answer
}

fn command(command: &str) -> Command {
    Command {
        command: command.into(),
        env: BTreeMap::new(),
        cwd: None,
        timeout_seconds: 10,
    }
}

async fn run(command: Command) -> (Option<i32>, bool, bool, String, String) {
    let (response, body) = ask(Request::Exec(command), b"").await;
    let Response::Exec {
        exit_code,
        timed_out,
        truncated,
        stdout_bytes,
    } = response
    else {
        panic!("{response:?}")
    };
    let (stdout, stderr) = body.split_at(stdout_bytes);
    let text = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).unwrap();
    (exit_code, timed_out, truncated, text(stdout), text(stderr))
}

#[tokio::test]
async fn a_command_returns_its_output_and_exit_code() {
    let answer = run(command("echo out; echo err >&2; exit 3")).await;
    assert_eq!(
        answer,
        (Some(3), false, false, "out\n".into(), "err\n".into())
    );
}

#[tokio::test]
async fn a_command_gets_its_environment_and_folder() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("here"), "").unwrap();
    let answer = run(Command {
        env: BTreeMap::from([("NAME".into(), "a b".into())]),
        cwd: Some(folder.path().to_str().unwrap().into()),
        ..command("echo \"$NAME\"; ls")
    });
    assert_eq!(answer.await.3, "a b\nhere\n");
}

#[tokio::test]
async fn a_slow_command_and_its_children_are_killed() {
    let folder = tempfile::tempdir().unwrap();
    let late = folder.path().join("late");
    let started = Instant::now();
    let answer = run(Command {
        timeout_seconds: 1,
        ..command(&format!(
            "echo before; (sleep 2; touch {}) & sleep 30",
            late.display()
        ))
    })
    .await;
    assert_eq!(
        (answer.0, answer.1, answer.3.as_str()),
        (None, true, "before\n")
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!late.exists(), "the child kept running");
}

#[tokio::test]
async fn a_background_process_does_not_hold_up_the_answer() {
    let started = Instant::now();
    let answer = run(command("sleep 5 & echo done")).await;
    assert_eq!((answer.0, answer.3.as_str()), (Some(0), "done\n"));
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[tokio::test]
async fn too_much_output_is_cut_off() {
    let answer = run(command(
        "head -c 3000000 /dev/zero | tr '\\0' x; echo end >&2",
    ))
    .await;
    assert_eq!((answer.0, answer.2), (Some(0), true));
    assert_eq!(answer.3.len(), MAX_OUTPUT_BYTES);
    assert_eq!(answer.4, "end\n");
}

#[tokio::test]
async fn files_can_be_written_read_and_listed() {
    let folder = tempfile::tempdir().unwrap();
    let path = |name: &str| folder.path().join(name).to_str().unwrap().to_owned();
    let body = [0, 159, 146, 150];
    let written = ask(
        Request::WriteFile {
            path: path("a/b.bin"),
        },
        &body,
    )
    .await;
    assert_eq!(written.0, Response::Written);
    let read = ask(
        Request::ReadFile {
            path: path("a/b.bin"),
        },
        b"",
    )
    .await;
    assert_eq!(read, (Response::File, body.to_vec()));

    let (Response::Files { entries }, _) = ask(Request::ListFiles { path: path("a") }, b"").await
    else {
        panic!()
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(
        (
            entries[0].name.as_str(),
            entries[0].is_dir,
            entries[0].bytes
        ),
        ("b.bin", false, 4)
    );
}

#[tokio::test]
async fn file_problems_are_reported() {
    let folder = tempfile::tempdir().unwrap();
    let path = |name: &str| folder.path().join(name).to_str().unwrap().to_owned();
    let big = std::fs::File::create(path("big")).unwrap();
    big.set_len(MAX_FILE_BYTES as u64 + 1).unwrap();
    for (request, wanted) in [
        (
            Request::ReadFile {
                path: path("missing"),
            },
            ErrorKind::NotFound,
        ),
        (
            Request::ListFiles {
                path: path("missing"),
            },
            ErrorKind::NotFound,
        ),
        (Request::ReadFile { path: path("") }, ErrorKind::Invalid),
        (Request::ReadFile { path: path("big") }, ErrorKind::Invalid),
        (
            Request::ReadFile {
                path: "/dev/zero".into(),
            },
            ErrorKind::Invalid,
        ),
        (
            Request::WriteFile {
                path: "/dev/null".into(),
            },
            ErrorKind::Invalid,
        ),
        (Request::ListFiles { path: path("big") }, ErrorKind::Invalid),
    ] {
        let (response, _) = ask(request.clone(), b"").await;
        let Response::Error { kind, .. } = response else {
            panic!("{request:?}: {response:?}")
        };
        assert_eq!(kind, wanted, "{request:?}");
    }
}

#[tokio::test]
async fn a_huge_or_cut_off_message_is_refused() {
    let (mut here, there) = tokio::io::duplex(64);
    let agent = tokio::spawn(bloodbox_agent::serve(there));
    here.write_u32(u32::MAX).await.unwrap();
    assert!(agent.await.unwrap().is_err());

    let (mut here, there) = tokio::io::duplex(64);
    let agent = tokio::spawn(bloodbox_agent::serve(there));
    here.write_u32(10).await.unwrap();
    here.write_all(b"abc").await.unwrap();
    drop(here);
    assert!(agent.await.unwrap().is_err());
}
