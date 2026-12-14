//! End-to-end review chain: in the image-prompt workflow the user can
//! revise the generated prompt before paying, render it, then review
//! the image and request an update — which rewrites the prompt, renders
//! again (with its own cost confirmation), and chains revision 2. The
//! final revision is approved with a plain Enter. A second test proves
//! keeping the prompt text-only never reaches the image endpoint.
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
                    Ok(n) => {
                        raw.extend_from_slice(&buf[..n]);
                    }
                }
            }
            let request = String::from_utf8_lossy(&raw[..header_end]).into_owned();
            let path = request.split_whitespace().nth(1).unwrap_or("").to_owned();
            let body_text = String::from_utf8_lossy(&raw).into_owned();
            seen.lock().unwrap().push(path.clone());
            let body = if path.contains("/images/models/") {
                r#"{"endpoints":[{"pricing":[{"billable":"output_image","unit":"image","cost_usd":0.007}],"supported_parameters":{"n":{"type":"range","min":1,"max":6}}}]}"#
            } else if path.ends_with("/credits") {
                r#"{"data":{"total_credits":20,"total_usage":19.5}}"#
            } else if path.ends_with("/images") {
                r#"{"created":1,"data":[{"media_type":"image/png","b64_json":"aGVsbG8td29ybGQ="}],"usage":{"cost":0.007}}"#
            } else if path.contains("/chat/completions") {
                if body_text.contains("Requested revision") {
                    r#"{"choices":[{"message":{"role":"assistant","content":"the revised warmer prompt"}}]}"#
                } else {
                    r#"{"choices":[{"message":{"role":"assistant","content":"the original prompt"}}]}"#
                }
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

fn run_session(base: &str, workspace: &std::path::Path, stdin: &[u8]) -> std::process::Output {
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
        .current_dir(workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    child.wait_with_output().unwrap()
}

fn temp_workspace(tag: &str) -> std::path::PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let workspace = std::env::temp_dir().join(format!(
        "soleflow-{tag}-test-{}-{stamp}",
        std::process::id()
    ));
    std::fs::create_dir_all(&workspace).unwrap();
    workspace
}

#[test]
fn user_can_revise_the_prompt_then_the_image_and_approve_the_new_revision() {
    let (base, paths, shutdown, server) = spawn_mock();
    let workspace = temp_workspace("review");
    // workflow, concept, revise prompt, feedback, render (the `y` at
    // prompt review is the single cost confirmation), revise image,
    // feedback, confirm the new render, approve (Enter), exit.
    let output = run_session(
        &base,
        &workspace,
        b"/workflow image-prompt\na cozy cabin reading nook\ne\nwarmer light and blue nails\ny\ne\neven warmer, sunset light\ny\n\n/exit\n",
    );
    shutdown.store(true, Ordering::SeqCst);
    let _ = server.join();

    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("the original prompt"), "{stdout}");
    assert!(stdout.contains("Prompt review:"), "{stdout}");
    assert!(stdout.contains("the revised warmer prompt"), "{stdout}");
    assert!(stdout.contains("revision 1"), "{stdout}");
    assert!(stdout.contains("revision 2"), "{stdout}");
    assert!(stdout.contains("Approved revision 2"), "{stdout}");

    let pngs: Vec<_> = std::fs::read_dir(&workspace)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "png"))
        .collect();
    assert_eq!(pngs.len(), 2, "both revisions stay on disk: {pngs:?}");

    // Every revision leaves a sidecar snapshot beside its image; the
    // latest revision's sidecar is the current chain.
    let saved: serde_json::Value = pngs
        .iter()
        .filter_map(|p| std::fs::read_to_string(format!("{}.review.json", p.display())).ok())
        .filter_map(|text| serde_json::from_str(&text).ok())
        .max_by_key(|chain: &serde_json::Value| {
            chain["revisions"].as_array().map(|r| r.len()).unwrap_or(0)
        })
        .expect("a review-chain sidecar beside the latest image");
    assert_eq!(saved["status"], "approved");
    let revisions = saved["revisions"].as_array().unwrap();
    assert_eq!(revisions.len(), 2);
    assert_eq!(revisions[0]["prompt"], "the revised warmer prompt");
    assert_eq!(revisions[1]["feedback"], "even warmer, sunset light");

    let paths = paths.lock().unwrap();
    assert_eq!(
        paths.iter().filter(|p| p.ends_with("/images")).count(),
        2,
        "one paid render per revision: {paths:?}"
    );
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn keeping_the_prompt_text_only_spends_nothing() {
    let (base, paths, shutdown, server) = spawn_mock();
    let workspace = temp_workspace("review-keep");
    let output = run_session(
        &base,
        &workspace,
        b"/workflow image-prompt\na cozy cabin reading nook\n\n/exit\n",
    );
    shutdown.store(true, Ordering::SeqCst);
    let _ = server.join();

    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("Prompt review:"), "{stdout}");
    let paths = paths.lock().unwrap();
    assert!(
        !paths.iter().any(|p| p.ends_with("/images")),
        "no image may be generated for a text-only prompt: {paths:?}"
    );
    assert!(
        std::fs::read_dir(&workspace)
            .unwrap()
            .flatten()
            .all(|e| !e.path().extension().is_some_and(|x| x == "png")),
        "workspace must hold no images"
    );
    let _ = std::fs::remove_dir_all(&workspace);
}
