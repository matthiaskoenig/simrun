//! `simrun-serve`, the service of a cluster: the settings of `SIMRUN_CONFIG`, the
//! backend of its setting `backend`, the API with the tokens of its file.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Serve(Child);

impl Drop for Serve {
    fn drop(&mut self) {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(self.0.id() as i32),
            nix::sys::signal::Signal::SIGTERM,
        );
        let _ = self.0.wait();
    }
}

fn get(port: u16, path: &str, token: Option<&str>) -> Option<(u16, String)> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    let auth = token.map_or_else(String::new, |t| format!("Authorization: Bearer {t}\r\n"));
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\n{auth}Connection: close\r\n\r\n"
    )
    .ok()?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer).ok()?;
    let status = answer.split_whitespace().nth(1)?.parse().ok()?;
    let body = answer.split_once("\r\n\r\n").map(|(_, b)| b.to_owned())?;
    Some((status, body))
}

#[test]
fn the_service_of_the_settings_answers_with_its_backend() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("tokens.yaml"), "t-mk: {name: mk, kind: person}\n").unwrap();
    std::fs::write(
        root.join("settings.yaml"),
        format!(
            "store: {0}/store\ndb: {0}/simrun.sqlite\ntokens: {0}/tokens.yaml\nowner: mk\n\
             backend: simrun.testing:FakeBackend\ncluster: {{registry: 'localhost:5000'}}\n",
            root.display()
        ),
    )
    .unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let _serve = Serve(
        Command::new(env!("CARGO_BIN_EXE_simrun-serve"))
            .args(["--host", "127.0.0.1", "--port", &port.to_string()])
            .env("SIMRUN_CONFIG", root.join("settings.yaml"))
            .env_remove("SIMRUN_PYTHON")
            .current_dir(root)
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    let answer = loop {
        if let Some(answer) = get(port, "/backends", Some("t-mk")) {
            break answer;
        }
        assert!(Instant::now() < deadline, "the service did not answer");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(answer.0, 200, "{answer:?}");
    assert!(answer.1.contains(r#""kind":"cluster""#), "{answer:?}");
    assert_eq!(get(port, "/runs", None).unwrap().0, 401);
    assert_eq!(get(port, "/me", Some("t-mk")).unwrap().0, 200);
}

#[test]
fn a_backend_only_python_has_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let settings = dir.path().join("settings.yaml");
    std::fs::write(
        &settings,
        "store: /s\ndb: /d\ntokens: /t\nowner: mk\nbackend: my.module:backend\n\
         cluster: {registry: 'r:5000'}\n",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_simrun-serve"))
        .env("SIMRUN_CONFIG", &settings)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("my.module:backend"));
}
