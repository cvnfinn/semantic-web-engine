#![cfg(unix)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn post_tab(port: u16, body: &str) -> std::io::Result<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    write!(
        stream,
        "POST /tabs HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply)?;
    Ok(reply)
}

fn is_running(pid: &str) -> bool {
    let out = Command::new("ps")
        .args(["-o", "stat=", "-p", pid])
        .output()
        .unwrap();
    let stat = String::from_utf8_lossy(&out.stdout).trim().to_string();
    !stat.is_empty() && !stat.starts_with('Z')
}

/// Opens a tab, SIGKILLs the daemon so it cannot clean up after itself, and reports whether Chrome
/// was still running 5s later.
fn chrome_outlives_killed_daemon(tab: &str, tmp: &Path) -> bool {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_swe"))
        .args(["daemon", "--backend", "chromium"])
        .args(["--port", &port.to_string()])
        .arg("--data-dir")
        .arg(tmp.join("data"))
        .env("TMPDIR", tmp)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let start = Instant::now();
    let reply = loop {
        match post_tab(port, tab) {
            Ok(reply) => break reply,
            Err(_) if start.elapsed() < Duration::from_secs(10) => {
                std::thread::sleep(Duration::from_millis(50))
            }
            Err(e) => {
                let _ = daemon.kill();
                panic!("daemon never became reachable: {e}");
            }
        }
    };

    let children = Command::new("pgrep")
        .args(["-P", &daemon.id().to_string()])
        .output()
        .unwrap();
    let chrome = String::from_utf8_lossy(&children.stdout).trim().to_string();

    daemon.kill().unwrap();
    daemon.wait().unwrap();
    assert!(
        chrome.parse::<u32>().is_ok(),
        "expected exactly one Chrome child, got {chrome:?}; reply: {reply}"
    );

    let killed_at = Instant::now();
    while is_running(&chrome) && killed_at.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(50));
    }
    let leaked = is_running(&chrome);
    if leaked {
        let _ = Command::new("kill").args(["-9", &chrome]).status();
    }
    leaked
}

#[test]
fn chrome_exits_when_daemon_is_killed() {
    let tmp = std::env::temp_dir().join(format!("swe-exit-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();

    let profile = chrome_outlives_killed_daemon(r#"{"html":"<p>a</p>","profile":"p"}"#, &tmp);
    // Repeated because tearing down the incognito context only sometimes cancelled Chrome's exit.
    let ephemeral = (0..6)
        .filter(|_| chrome_outlives_killed_daemon(r#"{"html":"<p>a</p>"}"#, &tmp))
        .count();

    let _ = std::fs::remove_dir_all(&tmp);
    assert!(!profile, "Chrome with a named profile outlived the daemon");
    assert_eq!(ephemeral, 0, "ephemeral Chromes that outlived the daemon");
}

#[test]
fn daemon_refuses_empty_auth_token_and_unauthenticated_non_loopback_bind() {
    let empty_tok = Command::new(env!("CARGO_BIN_EXE_swe"))
        .args(["daemon", "--auth-token", "   "])
        .env_remove("SWE_AUTH_TOKEN")
        .output()
        .unwrap();
    assert_eq!(
        empty_tok.status.code(),
        Some(2),
        "empty --auth-token must exit 2: {:?}",
        String::from_utf8_lossy(&empty_tok.stderr)
    );

    let non_loopback = Command::new(env!("CARGO_BIN_EXE_swe"))
        .args(["daemon", "--host", "0.0.0.0", "--port", "0"])
        .env_remove("SWE_AUTH_TOKEN")
        .output()
        .unwrap();
    assert_eq!(
        non_loopback.status.code(),
        Some(2),
        "non-loopback bind without auth token must exit 2: {:?}",
        String::from_utf8_lossy(&non_loopback.stderr)
    );
    assert!(
        String::from_utf8_lossy(&non_loopback.stderr).contains("refusing to bind non-loopback"),
        "expected clear refusal message: {}",
        String::from_utf8_lossy(&non_loopback.stderr)
    );
}
