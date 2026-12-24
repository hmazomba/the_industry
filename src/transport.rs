//! Chat transport: bounded SSE reads, typed failure classification, and no replay
//! after any generation delta. Catalog calls retain their short JSON deadlines.
use super::*;
use std::collections::BTreeMap;
use tokio::time::{Instant, timeout, timeout_at};

#[derive(Clone, Copy)]
pub struct Policy {
    pub headers: Duration,
    pub idle: Duration,
    pub total: Duration,
    pub retry_delay: Duration,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            headers: Duration::from_secs(60),
            idle: Duration::from_secs(45),
            total: Duration::from_secs(300),
            retry_delay: Duration::from_secs(1),
        }
    }
}

#[derive(Debug)]
struct Failure {
    message: String,
    retryable: bool,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for Failure {}

fn failure(message: impl Into<String>, retryable: bool) -> anyhow::Error {
    Failure {
        message: message.into(),
        retryable,
    }
    .into()
}

#[derive(Default)]
struct Stream {
    pending: Vec<u8>,
    data: Vec<String>,
    content: String,
    calls: BTreeMap<u64, Value>,
    model: Option<String>,
    finish: Value,
    usage: Value,
    refusal: String,
    started: bool,
    displayed: bool,
    done: bool,
    bytes: usize,
}

impl Stream {
    fn feed(&mut self, chunk: &[u8], display: bool) -> Result<()> {
        self.bytes += chunk.len();
        if self.bytes > 8 * 1024 * 1024 {
            return Err(failure("provider response exceeds 8 MiB", false));
        }
        self.pending.extend_from_slice(chunk);
        while let Some(end) = self.pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=end).collect();
            let line = std::str::from_utf8(&line)
                .context("invalid UTF-8 in provider stream")?
                .trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                self.event(display)?;
            } else if let Some(data) = line.strip_prefix("data:") {
                self.data
                    .push(data.strip_prefix(' ').unwrap_or(data).to_owned());
            }
            // Comments (including keepalives), event names, and IDs are SSE metadata.
            if self.done {
                break;
            }
        }
        Ok(())
    }

    fn event(&mut self, display: bool) -> Result<()> {
        if self.data.is_empty() {
            return Ok(());
        }
        let data = std::mem::take(&mut self.data).join("\n");
        if data.trim() == "[DONE]" {
            self.done = true;
            return Ok(());
        }
        let event: Value =
            serde_json::from_str(&data).context("invalid JSON in provider SSE event")?;
        if let Some(error) = event.get("error") {
            // Once the stream has been accepted, an upstream error is surfaced,
            // never replayed. Tool calls and hidden reasoning count as generation.
            return Err(failure(
                format!(
                    "provider stream failed: {}",
                    error.get("message").unwrap_or(error)
                ),
                false,
            ));
        }
        if let Some(model) = event.get("model").and_then(Value::as_str) {
            self.model = Some(model.into());
        }
        if let Some(usage) = event.get("usage") {
            self.usage = usage.clone();
        }
        if let Some(choices) = event.get("choices").and_then(Value::as_array) {
            for choice in choices {
                if choice.get("index").and_then(Value::as_u64).unwrap_or(0) != 0 {
                    continue;
                }
                if let Some(finish) = choice.get("finish_reason").filter(|v| !v.is_null()) {
                    if finish == "error" {
                        return Err(failure("provider reported a failed stream", false));
                    }
                    self.finish = finish.clone();
                }
                let Some(delta) = choice.get("delta") else {
                    continue;
                };
                if delta.as_object().is_some_and(|d| {
                    d.iter()
                        .any(|(key, value)| key != "role" && !value.is_null())
                }) {
                    self.started = true;
                }
                if let Some(text) = delta.get("content").and_then(Value::as_str) {
                    self.content.push_str(text);
                    if display && !text.is_empty() {
                        if !self.displayed {
                            print!("\nSoleflow> ");
                            self.displayed = true;
                        }
                        print!("{text}");
                        io::stdout().flush()?;
                    }
                }
                if let Some(text) = delta.get("refusal").and_then(Value::as_str) {
                    self.refusal.push_str(text);
                }
                if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                    for call in calls {
                        let index = call
                            .get("index")
                            .and_then(Value::as_u64)
                            .context("stream tool call missing index")?;
                        let target=self.calls.entry(index).or_insert_with(||json!({"id":"","type":"function","function":{"name":"","arguments":""}}));
                        for (source, pointer) in [
                            (call.get("id"), "/id"),
                            (call.pointer("/function/name"), "/function/name"),
                            (call.pointer("/function/arguments"), "/function/arguments"),
                        ] {
                            if let Some(part) = source.and_then(Value::as_str) {
                                let slot = target
                                    .pointer_mut(pointer)
                                    .context("missing tool accumulator field")?;
                                let mut value = slot.as_str().unwrap_or("").to_owned();
                                value.push_str(part);
                                *slot = json!(value);
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn response(&self) -> Value {
        let mut message = json!({"role":"assistant","content":self.content});
        if !self.calls.is_empty() {
            message["tool_calls"] = json!(self.calls.values().collect::<Vec<_>>());
        }
        if !self.refusal.is_empty() {
            message["refusal"] = json!(self.refusal);
        }
        json!({"model":self.model,"choices":[{"index":0,"message":message,"finish_reason":self.finish}],"usage":self.usage,"_soleflow_streamed":self.displayed})
    }
}

async fn attempt(
    client: &Client,
    settings: &Settings,
    body: &Value,
    display: bool,
    policy: Policy,
    stream: &mut Stream,
) -> Result<Value> {
    let request = authorized_request(
        settings,
        client
            .post(format!("{}/chat/completions", settings.base_url))
            .json(body),
    )?
    // Overrides the client's old 120s total deadline; idle timeout below still
    // catches a provider that sends headers but stalls its response body.
    .timeout(policy.total);
    let mut response = timeout(policy.headers, request.send())
        .await
        .map_err(|_| {
            failure(
                "provider did not send response headers before the deadline",
                true,
            )
        })?
        .map_err(|e| {
            failure(
                if e.is_timeout() {
                    "provider connection timed out"
                } else {
                    "provider connection failed"
                },
                e.is_timeout() || e.is_connect(),
            )
        })?;
    if !response.status().is_success() {
        let status = response.status();
        let detail = timeout(policy.idle, response.text())
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default();
        let detail = settings
            .api_key
            .as_deref()
            .map(|k| detail.replace(k, "[redacted]"))
            .unwrap_or(detail);
        return Err(failure(
            format!(
                "provider returned HTTP {status}: {}",
                detail.chars().take(1200).collect::<String>()
            ),
            matches!(status.as_u16(), 502..=504),
        ));
    }
    let sse = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/event-stream"));
    if !sse {
        let body = timeout(policy.idle, response.text())
            .await
            .map_err(|_| {
                failure(
                    "provider response body stalled before JSON was complete",
                    true,
                )
            })?
            .map_err(|e| {
                failure(
                    if e.is_timeout() {
                        "provider response body timed out before JSON was complete"
                    } else {
                        "provider response body connection failed"
                    },
                    e.is_timeout(),
                )
            })?;
        return serde_json::from_str(&body)
            .context("provider returned invalid JSON (not a transport timeout)");
    }
    loop {
        let chunk = timeout(policy.idle, response.chunk())
            .await
            .map_err(|_| {
                failure(
                    "provider stream stalled: no bytes received before the idle deadline",
                    !stream.started,
                )
            })?
            .map_err(|e| {
                failure(
                    if e.is_timeout() {
                        "provider stream exceeded its total request deadline"
                    } else {
                        "provider stream connection interrupted"
                    },
                    !stream.started,
                )
            })?;
        match chunk {
            Some(bytes) => stream.feed(&bytes, display)?,
            None => {
                // Accept a final SSE event without a trailing newline, but never
                // commit a truncated completion without the terminal marker.
                if !stream.pending.is_empty() {
                    stream.feed(b"\n\n", display)?;
                }
                if !stream.done {
                    return Err(failure(
                        "provider closed the stream before [DONE]; response is incomplete",
                        !stream.started,
                    ));
                }
            }
        }
        if stream.done {
            return Ok(stream.response());
        }
    }
}

pub async fn chat(
    client: &Client,
    settings: &Settings,
    body: &Value,
    display: bool,
    policy: Policy,
) -> Result<Value> {
    let mut body = body.clone();
    body["stream"] = json!(true);
    let deadline = Instant::now() + policy.total;
    for number in 0..2 {
        let mut stream = Stream::default();
        let result = timeout_at(
            deadline,
            attempt(client, settings, &body, display, policy, &mut stream),
        )
        .await
        .unwrap_or_else(|_| {
            Err(failure(
                "provider exceeded the total generation deadline",
                false,
            ))
        });
        if stream.displayed {
            println!();
        }
        match result {
            Ok(response) => return Ok(response),
            Err(error) => {
                let retry = number == 0
                    && !stream.started
                    && error.downcast_ref::<Failure>().is_some_and(|f| f.retryable);
                if retry {
                    eprintln!(
                        "{} model {}: {error}; retrying once before generation began...",
                        settings.provider.as_str(),
                        body["model"].as_str().unwrap_or("unknown")
                    );
                    if timeout_at(deadline, tokio::time::sleep(policy.retry_delay))
                        .await
                        .is_ok()
                    {
                        continue;
                    }
                }
                let detail = format!("{error:#}");
                let safe = settings
                    .api_key
                    .as_deref()
                    .map(|k| detail.replace(k, "[redacted]"))
                    .unwrap_or(detail);
                bail!(
                    "{} model {}: {}{}. Use /retry to resend, /models to choose another model, or /provider ollama for local inference",
                    settings.provider.as_str(),
                    body["model"].as_str().unwrap_or("unknown"),
                    safe,
                    if stream.started {
                        "; partial generation was not committed or automatically replayed"
                    } else {
                        ""
                    }
                );
            }
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    fn settings(base: String) -> Settings {
        Settings {
            provider: Provider::Ollama,
            model: Some("fixture".into()),
            base_url: base,
            api_key: None,
            config_file: PathBuf::new(),
        }
    }
    fn policy() -> Policy {
        Policy {
            headers: Duration::from_secs(1),
            idle: Duration::from_millis(40),
            total: Duration::from_secs(2),
            retry_delay: Duration::ZERO,
        }
    }
    fn event(text: &str) -> String {
        format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"model":"served-model","choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}]})
        )
    }

    #[tokio::test]
    async fn total_deadline_bounds_keepalives() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut b = [0; 4096];
            let _ = socket.read(&mut b);
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            for _ in 0..30 {
                if socket.write_all(b": keepalive\n\n").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let policy = Policy {
            idle: Duration::from_secs(1),
            total: Duration::from_millis(100),
            ..policy()
        };
        let result = chat(
            &Client::new(),
            &settings(base),
            &json!({"model":"fixture"}),
            false,
            policy,
        )
        .await
        .unwrap_err();
        assert!(result.to_string().contains("deadline"));
        server.join().unwrap();
    }

    #[tokio::test]
    async fn dropping_pending_generation_closes_connection_without_retry() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut bytes = Vec::new();
            let mut b = [0; 4096];
            loop {
                let n = socket.read(&mut b).unwrap();
                assert!(n > 0);
                bytes.extend_from_slice(&b[..n]);
                if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&bytes[..end]).to_lowercase();
                    let length = headers
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length: "))
                        .unwrap()
                        .parse::<usize>()
                        .unwrap();
                    if bytes.len() >= end + 4 + length {
                        break;
                    }
                }
            }
            write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n: waiting\n\n").unwrap();
            match socket.read(&mut b) {
                Ok(n) => assert_eq!(n, 0),
                Err(e) => assert!(matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                )),
            }
        });
        let client = Client::new();
        let settings = settings(base);
        let body = json!({"model":"fixture"});
        let policy = Policy {
            idle: Duration::from_secs(2),
            ..policy()
        };
        // Same future-drop cancellation used by the interactive Ctrl+C select.
        assert!(
            timeout(
                Duration::from_millis(100),
                chat(&client, &settings, &body, false, policy)
            )
            .await
            .is_err()
        );
        tokio::task::spawn_blocking(move || server.join().unwrap())
            .await
            .unwrap();
    }

    #[test]
    fn fragmented_utf8_keepalives_and_tool_calls_are_preserved() {
        let wire = format!(
            ": OPENROUTER PROCESSING\r\n\r\ndata: {}\r\n\r\ndata: {}\r\n\r\ndata: [DONE]\r\n\r\n",
            json!({"model":"actual-free-model","choices":[{"delta":{"content":"café","tool_calls":[{"index":0,"id":"call","function":{"name":"read_file","arguments":"{\"pa"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"a\"}"}}]},"finish_reason":"tool_calls"}],"usage":{"cost":0}})
        );
        let mut stream = Stream::default();
        for byte in wire.as_bytes() {
            stream.feed(&[*byte], false).unwrap();
        }
        assert!(stream.done);
        let result = stream.response();
        assert_eq!(result["model"], "actual-free-model");
        assert_eq!(result["choices"][0]["message"]["content"], "café");
        assert_eq!(
            result["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"],
            "{\"path\":\"a\"}"
        );
        assert_eq!(result["usage"]["cost"], 0);
    }

    #[test]
    fn midstream_error_and_malformed_json_are_distinct() {
        let mut s = Stream::default();
        assert!(
            s.feed(
                b"data: {\"error\":{\"message\":\"upstream failed\"}}\n\n",
                false
            )
            .unwrap_err()
            .to_string()
            .contains("provider stream failed")
        );
        assert!(
            s.feed(b"data: nope\n\n", false)
                .unwrap_err()
                .to_string()
                .contains("invalid JSON")
        );
    }

    #[tokio::test]
    async fn stalled_body_retries_once_before_output_and_preserves_stream_request() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for index in 0..2 {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 4096];
                loop {
                    let n = socket.read(&mut buffer).unwrap();
                    request.extend_from_slice(&buffer[..n]);
                    if n == 0 || request.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let mut request = String::from_utf8(request).unwrap();
                if !request.contains("\"stream\":true") {
                    let n = socket.read(&mut buffer).unwrap();
                    request.push_str(std::str::from_utf8(&buffer[..n]).unwrap());
                }
                assert!(request.contains("\"stream\":true"));
                if index == 0 {
                    write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n: keepalive\n\n").unwrap();
                    std::thread::sleep(Duration::from_millis(90));
                } else {
                    let body = event("recovered");
                    write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{body}",body.len()).unwrap();
                }
            }
        });
        let result = chat(
            &Client::new(),
            &settings(base),
            &json!({"model":"fixture"}),
            false,
            policy(),
        )
        .await
        .unwrap();
        assert_eq!(response_text(&result).unwrap(), "recovered");
        server.join().unwrap();
    }

    #[tokio::test]
    async fn partial_generation_is_never_automatically_replayed() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut b = [0; 4096];
            let _ = socket.read(&mut b);
            let body = format!(
                "data: {}\n\n",
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call","function":{"name":"write_file","arguments":"{"}}]}}]})
            );
            write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}").unwrap();
            std::thread::sleep(Duration::from_millis(90));
        });
        let error = chat(
            &Client::new(),
            &settings(base),
            &json!({"model":"fixture"}),
            false,
            policy(),
        )
        .await
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("partial generation was not committed or automatically replayed")
        );
        server.join().unwrap();
    }
}
