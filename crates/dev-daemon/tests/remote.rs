//! Integration tests for Slice 1 of Remote Control:
//! - Live `dev remote enable` / `disable` TCP bind & QR status
//! - Bearer token & `HttpOnly; SameSite=Strict` cookie auth + `Origin` CSWSH/CSRF rejection
//! - Embedded PWA static asset serving
//! - Full remote agent turn, streaming `Outgoing::Frame` updates, permission approval, and `dev --remote` CLI
//! - Live token rotation disconnecting active WebSocket clients
//! - Outbound webhook notifications on `test`, unattended `permission`, and `turn_ended`

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use common::*;
use dev_socket::ws::{RemoteUrl, SyncWsClient, accept_key, base64_encode};
use serde_json::{Value, json};

fn run_dev(fixture: &Fixture, args: &[&str]) -> (bool, String, String) {
    let out = Command::new(dev_cli())
        .args(args)
        .env("DEV_SOCKET", &fixture.socket)
        .env("DEV_CONFIG", fixture.socket.with_file_name("config.toml"))
        .env_remove("DEV_REMOTE")
        .env_remove("DEV_REMOTE_TOKEN")
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn raw_http(addr: &str, request: &str) -> String {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    stream.flush().unwrap();
    let mut resp = String::new();
    let _ = stream.read_to_string(&mut resp);
    resp
}

#[test]
fn remote_auth_csrf_pwa_and_full_turn_over_websocket() {
    let fixture = Fixture::new("remote-e2e");
    let mut local = Client::connect(&fixture.socket);

    // Initially disabled.
    let st0 = local.call("dev/remote/status", json!({}));
    assert_eq!(st0["enabled"], false);
    assert!(st0["listening"].is_null());

    // Enable live on an ephemeral port via `dev remote enable`.
    let (ok, stdout, stderr) = run_dev(&fixture, &["remote", "enable", "127.0.0.1:0"]);
    assert!(ok, "dev remote enable failed: {stderr}");
    assert!(
        stdout.contains("listening on 127.0.0.1:"),
        "stdout: {stdout}"
    );
    assert!(
        stdout.contains("█"),
        "expected Unicode QR code in output:\n{stdout}"
    );

    // Token file must be 0600.
    let token_path = fixture.socket.with_file_name("remote.token");
    let mode = std::fs::metadata(&token_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "remote.token permissions must be 0600");

    let st = local.call("dev/remote/status", json!({}));
    let addr = st["listening"].as_str().unwrap().to_owned();
    let token = st["token"].as_str().unwrap().to_owned();
    let pairing_url = st["pairing_url"].as_str().unwrap().to_owned();

    // 1. PWA static assets are served without auth so the login/QR hash boot screen loads.
    let index_resp = raw_http(&addr, &format!("GET / HTTP/1.1\r\nHost: {addr}\r\n\r\n"));
    assert!(index_resp.starts_with("HTTP/1.1 200 OK"));
    assert!(index_resp.contains("<!DOCTYPE html>"));
    let js_resp = raw_http(
        &addr,
        &format!("GET /app.js HTTP/1.1\r\nHost: {addr}\r\n\r\n"),
    );
    assert!(js_resp.starts_with("HTTP/1.1 200 OK"));
    assert!(js_resp.contains("WebSocket"));
    for (path, mime) in [
        ("terminal.mjs", "application/javascript"),
        ("xterm/xterm.mjs", "application/javascript"),
        ("xterm/addon-fit.mjs", "application/javascript"),
        ("xterm/xterm.css", "text/css"),
    ] {
        let response = raw_http(
            &addr,
            &format!("GET /{path} HTTP/1.1\r\nHost: {addr}\r\n\r\n"),
        );
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{path}");
        assert!(response.contains(mime), "{path}");
    }

    // 2. Unauthenticated and bad-token WebSocket upgrades are rejected.
    let unauth_url = RemoteUrl::parse(&format!("ws://{addr}")).unwrap();
    assert!(SyncWsClient::connect(&unauth_url, None).is_err());
    assert!(SyncWsClient::connect(&unauth_url, Some("wrong-token")).is_err());

    // 3. Cross-origin POST /api/auth and Cross-Site WebSocket Hijacking (Cookie + foreign Origin) are refused.
    let body = json!({ "token": token }).to_string();
    let csrf_resp = raw_http(
        &addr,
        &format!(
            "POST /api/auth HTTP/1.1\r\n\
             Host: {addr}\r\n\
             Origin: http://evil.example\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    );
    assert!(
        csrf_resp.starts_with("HTTP/1.1 403"),
        "expected 403: {csrf_resp}"
    );

    let auth_resp = raw_http(
        &addr,
        &format!(
            "POST /api/auth HTTP/1.1\r\n\
             Host: {addr}\r\n\
             Origin: http://{addr}\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    );
    assert!(
        auth_resp.starts_with("HTTP/1.1 200 OK"),
        "auth failed: {auth_resp}"
    );
    assert!(auth_resp.contains("HttpOnly; SameSite=Strict"));

    let ws_key = base64_encode(b"0123456789abcdef");
    let cswsh = raw_http(
        &addr,
        &format!(
            "GET /ws HTTP/1.1\r\n\
             Host: {addr}\r\n\
             Origin: http://evil.example\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {ws_key}\r\n\
             Cookie: dev_token={token}\r\n\r\n"
        ),
    );
    assert!(
        cswsh.starts_with("HTTP/1.1 401"),
        "CSWSH must fail 401: {cswsh}"
    );

    // Same-origin Cookie WS upgrade succeeds!
    let mut same_origin_stream = TcpStream::connect(&addr).unwrap();
    same_origin_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        same_origin_stream,
        "GET /ws HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Origin: http://{addr}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: {ws_key}\r\n\
         Cookie: dev_token={token}\r\n\r\n"
    )
    .unwrap();
    let mut line = String::new();
    BufReader::new(&same_origin_stream)
        .read_line(&mut line)
        .unwrap();
    assert!(line.starts_with("HTTP/1.1 101"), "expected 101: {line}");
    let _ = accept_key(&ws_key);
    drop(same_origin_stream);

    // 4. Full agent turn, permission approval, and streamed updates over WebSocket!
    let parsed_pair = RemoteUrl::parse(&pairing_url).unwrap();
    let mut ws = SyncWsClient::connect(&parsed_pair, None).unwrap();

    // Remote clients must NOT receive the raw secret token from dev/remote/status
    // and must NOT be permitted to rotate tokens.
    ws.send_text(
        &json!({"jsonrpc":"2.0","id":1,"method":"dev/remote/status","params":{}}).to_string(),
    )
    .unwrap();
    let st_remote: Value = serde_json::from_str(&ws.read_text().unwrap().unwrap()).unwrap();
    assert!(st_remote["result"]["token"].is_null());
    assert!(st_remote["result"]["pairing_url"].is_null());

    ws.send_text(
        &json!({"jsonrpc":"2.0","id":2,"method":"dev/remote/rotateToken","params":{}}).to_string(),
    )
    .unwrap();
    let rot_err: Value = serde_json::from_str(&ws.read_text().unwrap().unwrap()).unwrap();
    assert!(rot_err.get("error").is_some());

    // Subscribe & run a real turn with permission approval over WS.
    ws.send_text(
        &json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "dev/subscribe",
            "params": { "root": fixture.repo }
        })
        .to_string(),
    )
    .unwrap();
    let sub_resp: Value = serde_json::from_str(&ws.read_text().unwrap().unwrap()).unwrap();
    assert_eq!(sub_resp["id"], 10);

    ws.send_text(
        &json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "dev/send",
            "params": { "root": fixture.repo, "raw": true, "note": "hello from remote" }
        })
        .to_string(),
    )
    .unwrap();

    let mut saw_message_chunk = false;
    let mut saw_permission = false;
    loop {
        let frame_txt = ws.read_text().unwrap().expect("ws closed mid-turn");
        let msg: Value = serde_json::from_str(&frame_txt).unwrap();
        if msg["id"] == 11 {
            assert!(msg.get("error").is_none(), "dev/send failed: {msg}");
            break;
        }
        if msg["method"] == "dev/permission" {
            saw_permission = true;
            let p = &msg["params"];
            let opt_id = p["options"][0]["id"].as_str().unwrap();
            ws.send_text(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 12,
                    "method": "dev/permissionReply",
                    "params": {
                        "root": p["root"],
                        "session": p["session"],
                        "id": p["id"],
                        "option_id": opt_id,
                    }
                })
                .to_string(),
            )
            .unwrap();
        } else if msg["method"] == "dev/update" && msg["params"]["update"]["kind"] == "message" {
            saw_message_chunk = true;
        }
    }
    assert!(saw_permission, "expected permission request over WS");
    assert!(saw_message_chunk, "expected streamed message chunk over WS");

    // 5. Verify `dev --remote <pairing_url> ps` and `logs` work from the CLI!
    let cli_ps = Command::new(dev_cli())
        .args(["--remote", &pairing_url, "ps"])
        .env("DEV_SOCKET", "/nonexistent/daemon.sock")
        .output()
        .unwrap();
    assert!(
        cli_ps.status.success(),
        "remote ps failed: {}",
        String::from_utf8_lossy(&cli_ps.stderr)
    );
    let ps_out = String::from_utf8_lossy(&cli_ps.stdout);
    assert!(ps_out.contains("main"), "ps output: {ps_out}");

    let cli_logs = Command::new(dev_cli())
        .args([
            "--remote",
            &pairing_url,
            "logs",
            "-p",
            fixture.repo.to_str().unwrap(),
        ])
        .env("DEV_SOCKET", "/nonexistent/daemon.sock")
        .output()
        .unwrap();
    assert!(
        cli_logs.status.success(),
        "remote logs failed: {}",
        String::from_utf8_lossy(&cli_logs.stderr)
    );
    let logs_out = String::from_utf8_lossy(&cli_logs.stdout);
    assert!(
        logs_out.contains("hello from remote"),
        "logs output: {logs_out}"
    );

    // 6. Measure hot-path WS RPC roundtrip latency (100 sequential dev/agents calls).
    let start = Instant::now();
    for i in 0..100 {
        let req_id = 1000 + i;
        ws.send_text(
            &json!({"jsonrpc":"2.0","id":req_id,"method":"dev/agents","params":{}}).to_string(),
        )
        .unwrap();
        loop {
            let txt = ws.read_text().unwrap().unwrap();
            let v: Value = serde_json::from_str(&txt).unwrap();
            if v["id"] == req_id {
                break;
            }
        }
    }
    let avg_us = start.elapsed().as_micros() / 100;
    eprintln!("benchmark: loopback WS JSON-RPC round-trip avg = {avg_us} µs");
    assert!(
        avg_us < 10_000,
        "WS RPC round-trip unexpectedly slow: {avg_us} µs"
    );

    // 7. Token rotation immediately disconnects existing WS clients and invalidates old token.
    let rotated = local.call("dev/remote/rotateToken", json!({}));
    let new_token = rotated["token"].as_str().unwrap().to_owned();
    assert_ne!(new_token, token);
    assert!(
        ws.read_text().unwrap().is_none(),
        "existing WS client must receive Close on token rotation"
    );
    assert!(SyncWsClient::connect(&unauth_url, Some(&token)).is_err());
    assert!(SyncWsClient::connect(&unauth_url, Some(&new_token)).is_ok());

    // 8. Disable closes the TCP listener live.
    let (ok, _, _) = run_dev(&fixture, &["remote", "disable"]);
    assert!(ok);
    assert!(TcpStream::connect(&addr).is_err());
}

#[test]
fn webhook_notifications_fire_on_test_permission_and_unattended_turn() {
    let hook_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let hook_addr = hook_listener.local_addr().unwrap();
    let (tx, rx) = mpsc::channel::<Value>();

    std::thread::spawn(move || {
        while let Ok((mut stream, _)) = hook_listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let trimmed = line.trim_end();
                if trimmed.is_empty() {
                    break;
                }
                if let Some((k, v)) = trimmed.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; content_len];
            if content_len > 0
                && reader.read_exact(&mut body).is_ok()
                && let Ok(val) = serde_json::from_slice::<Value>(&body)
            {
                let _ = tx.send(val);
            }
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        }
    });

    let fixture = Fixture::new("remote-notify");
    let hook_url = format!("http://{hook_addr}/hook");

    // Wait for dev-daemon to finish binding daemon.sock before running CLI commands.
    let mut ready = Client::connect(&fixture.socket);

    let (ok, _, stderr) = run_dev(
        &fixture,
        &[
            "remote",
            "enable",
            "127.0.0.1:0",
            "--url",
            "http://10.8.0.1:7420",
            "--no-qr",
        ],
    );
    assert!(ok, "{stderr}");

    let addr_before = ready.call("dev/remote/status", json!({}))["listening"]
        .as_str()
        .unwrap()
        .to_owned();

    let (ok, out, stderr) = run_dev(
        &fixture,
        &[
            "remote",
            "notify",
            "--webhook",
            &hook_url,
            "--min-turn-secs",
            "0",
            "--test",
        ],
    );
    assert!(ok, "notify --test failed: {stderr}");
    assert!(out.contains("delivered"));

    // Updating [remote.notify] must NOT spuriously rebind the ephemeral port.
    let addr_after = ready.call("dev/remote/status", json!({}))["listening"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(addr_before, addr_after);
    drop(ready);

    let test_alert = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(test_alert["event"], "test");

    // Trigger a turn strictly from a remote WS client (no local Unix-socket subscriber!)
    // so both `permission` and `turn_ended` alerts fire immediately.
    let mut local = Client::connect(&fixture.socket);
    let st = local.call("dev/remote/status", json!({}));
    let listening = st["listening"].as_str().unwrap().to_owned();
    let token = st["token"].as_str().unwrap().to_owned();
    drop(local); // No local subscriber!

    let parsed = RemoteUrl::parse(&format!("ws://{listening}/#t={token}")).unwrap();
    let mut ws = SyncWsClient::connect(&parsed, None).unwrap();
    ws.send_text(
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "dev/send",
            "params": { "root": fixture.repo, "raw": true, "note": "trigger alerts" }
        })
        .to_string(),
    )
    .unwrap();

    let perm_alert = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(perm_alert["event"], "permission");
    assert!(
        perm_alert["url"]
            .as_str()
            .unwrap()
            .starts_with("http://10.8.0.1:7420/#root=")
    );

    // Answer the permission over WS so the turn finishes and fires `turn_ended`.
    loop {
        let txt = ws.read_text().unwrap().unwrap();
        let msg: Value = serde_json::from_str(&txt).unwrap();
        if msg["method"] == "dev/permission" {
            let p = &msg["params"];
            let opt = p["options"][0]["id"].as_str().unwrap();
            ws.send_text(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "dev/permissionReply",
                    "params": {
                        "root": p["root"],
                        "session": p["session"],
                        "id": p["id"],
                        "option_id": opt,
                    }
                })
                .to_string(),
            )
            .unwrap();
        } else if msg["id"] == 1 {
            break;
        }
    }

    let ended_alert = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(ended_alert["event"], "turn_ended");
}

#[test]
fn service_print_and_install_no_start_generate_valid_unit() {
    let fixture = Fixture::new("remote-service");
    let fake_home = fixture.dir.join("home");
    std::fs::create_dir_all(&fake_home).unwrap();

    // Place a stub `dev-daemon` on PATH so `find_daemon_binary` resolves cleanly.
    let bin_dir = fixture.dir.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let daemon_exe = env!("CARGO_BIN_EXE_dev-daemon");
    let out = Command::new(dev_cli())
        .args(["remote", "service", "install", "--no-start"])
        .env("HOME", &fake_home)
        .env(
            "PATH",
            format!(
                "{}:{}",
                std::path::Path::new(daemon_exe).parent().unwrap().display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "service install failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("wrote "));

    let printed = Command::new(dev_cli())
        .args(["remote", "service", "print"])
        .env("HOME", &fake_home)
        .env(
            "PATH",
            format!(
                "{}:{}",
                std::path::Path::new(daemon_exe).parent().unwrap().display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .output()
        .unwrap();
    assert!(printed.status.success());
    let unit_text = String::from_utf8_lossy(&printed.stdout);
    assert!(unit_text.contains("DEV_IDLE_STOP_SECS"));
    assert!(unit_text.contains("--foreground"));
}
