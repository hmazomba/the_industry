use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn spawn_mock() -> (
    String,
    Arc<Mutex<Vec<String>>>,
    Arc<AtomicBool>,
    std::thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let shutdown = Arc::new(AtomicBool::new(false));
    let seen = paths.clone();
    let stop = shutdown.clone();
    let handle = std::thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            let mut stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(_) => break,
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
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
            let Some(header_end) = header_end else {
                continue;
            };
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
            let request = String::from_utf8_lossy(&raw[..header_end]);
            let path = request.split_whitespace().nth(1).unwrap_or("").to_owned();
            seen.lock().unwrap().push(path.clone());
            let body = if path.contains("/images/models/") {
                r#"{"endpoints":[{"pricing":[{"billable":"output_image","unit":"image","cost_usd":0.007}],"supported_parameters":{"n":{"type":"range","min":1,"max":6}}}]}"#
            } else if path.ends_with("/credits") {
                r#"{"data":{"total_credits":20,"total_usage":19.5}}"#
            } else if path.ends_with("/images") {
                r#"{"created":1,"data":[{"media_type":"image/png","b64_json":"aGVsbG8td29ybGQ="}],"usage":{"cost":0.007}}"#
            } else if path.contains("/chat/completions") {
                r#"{"choices":[{"message":{"role":"assistant","content":"A cozy cabin prompt for testing"}}]}"#
            } else {
                "{}"
            };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (format!("http://{address}"), paths, shutdown, handle)
}

#[test]
fn image_prompt_offer_accepts_and_saves_generated_image() {
    let (base, paths, shutdown, server) = spawn_mock();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let workspace = std::env::temp_dir().join(format!(
        "soleflow-offer-test-{}-{stamp}",
        std::process::id()
    ));
    std::fs::create_dir_all(&workspace).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_soleflow"))
        .env("OPENROUTER_API_KEY", "test-key")
        .args([
            "--provider",
            "openrouter",
            "--model",
            "openrouter/free",
            "--base-url",
            &format!("{base}/v1"),
        ])
        .current_dir(&workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Accept the post-prompt image offer with the third line.
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/workflow image-prompt\na cozy cabin reading nook\ny\n/exit\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    shutdown.store(true, Ordering::SeqCst);
    let _ = server.join();

    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("A cozy cabin prompt for testing"),
        "{stdout}"
    );
    assert!(
        stdout.contains("Generate this prompt as an image with recraft/recraft-v4.1-flash-v2?"),
        "{stdout}"
    );
    assert!(stdout.contains("Actual cost: $0.0070"), "{stdout}");
    let saved: Vec<_> = std::fs::read_dir(&workspace)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "png"))
        .collect();
    assert_eq!(saved.len(), 1, "workspace files: {saved:?}");
    assert_eq!(std::fs::read(&saved[0]).unwrap(), b"hello-world");
    let paths = paths.lock().unwrap();
    assert!(
        paths.iter().any(|p| p.ends_with("/images")),
        "image endpoint not called: {paths:?}"
    );
    let _ = std::fs::remove_dir_all(&workspace);
}
