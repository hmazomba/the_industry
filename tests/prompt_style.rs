use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[test]
fn prompt_command_sends_the_selected_style_without_foot_focus() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let captured: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let seen = captured.clone();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        let header_end = loop {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break None,
                Ok(n) => {
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break Some(pos + 4);
                    }
                }
            }
        };
        if let Some(header_end) = header_end {
            let headers = String::from_utf8_lossy(&raw[..header_end]).to_lowercase();
            let length: usize = headers
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            while raw.len() < header_end + length {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => raw.extend_from_slice(&buf[..n]),
                }
            }
            *seen.lock().unwrap() =
                String::from_utf8_lossy(&raw[header_end..header_end + length]).into_owned();
        }
        let body =
            r#"{"choices":[{"message":{"role":"assistant","content":"UNREAL PROMPT OUTPUT"}}]}"#;
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    });

    let output = Command::new(env!("CARGO_BIN_EXE_soleflow"))
        .env("OPENROUTER_API_KEY", "test-key")
        .args([
            "--provider",
            "openrouter",
            "--model",
            "openrouter/free",
            "--base-url",
            &format!("http://{address}/v1"),
            "prompt",
            "a cozy cabin",
            "--style",
            "unreal-plus",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    server.join().unwrap();

    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        "UNREAL PROMPT OUTPUT"
    );
    let body: serde_json::Value = serde_json::from_str(&captured.lock().unwrap()).unwrap();
    let system = body["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("Unreal Engine 5 cinematic"), "{system}");
    assert!(!system.contains("foot focus"), "{system}");
    let user = body["messages"][1]["content"].as_str().unwrap();
    assert_eq!(user, "Concept: a cozy cabin");
}
