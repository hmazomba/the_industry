use super::*;
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Workflow {
    Text,
    Agent,
    ImageUnderstanding,
    PromptPreparation,
    TextToImage,
    ImageToVideo,
    TextToSpeech,
}

#[derive(Debug, Serialize)]
struct Candidate {
    id: String,
    input: Vec<String>,
    output: Vec<String>,
    tools: bool,
    workflows: Vec<Workflow>,
    endpoint: String,
    free_verified: bool,
    pricing: Value,
    source: String,
}

fn modalities(item: &Value, key: &str) -> Vec<String> {
    item.get(key)
        .or_else(|| item.get("architecture")?.get(key))
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| {
                    v.as_str()
                        .or_else(|| v.get("type")?.as_str())
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn zero(v: &Value) -> bool {
    v.as_f64().or_else(|| v.as_str()?.parse::<f64>().ok()) == Some(0.0)
}

fn pricing_zero(pricing: &Value) -> bool {
    match pricing {
        Value::Object(fields) => !fields.is_empty() && fields.values().all(zero),
        Value::Array(lines) => {
            !lines.is_empty()
                && lines
                    .iter()
                    .all(|line| line.get("cost_usd").is_some_and(zero))
        }
        _ => false,
    }
}

fn classify(item: &Value, source: &str, kind: &str) -> Option<Candidate> {
    let id = item.get("id")?.as_str()?.to_owned();
    let input = modalities(item, "input_modalities");
    let output = modalities(item, "output_modalities");
    let has_in = |s: &str| input.iter().any(|v| v == s);
    let has_out = |s: &str| output.iter().any(|v| v == s);
    let tools = item
        .get("supported_parameters")
        .and_then(Value::as_array)
        .is_some_and(|a| a.iter().any(|v| v == "tools"));
    let mut workflows = Vec::new();
    if has_in("text") && has_out("text") {
        workflows.extend([Workflow::Text, Workflow::PromptPreparation]);
        if tools {
            workflows.push(Workflow::Agent);
        }
    }
    if has_in("image") && has_out("text") {
        workflows.push(Workflow::ImageUnderstanding);
    }
    if has_in("text") && has_out("image") {
        workflows.push(Workflow::TextToImage);
    }
    if has_in("image") && has_out("video") {
        workflows.push(Workflow::ImageToVideo);
    }
    if has_in("text") && has_out("speech") {
        workflows.push(Workflow::TextToSpeech);
    }
    let pricing = item
        .get("pricing")
        .or_else(|| item.get("pricing_skus"))
        .cloned()
        .unwrap_or(Value::Null);
    // General catalog token prices cannot verify media generation costs.
    let text_only = output == ["text"];
    let free_verified = pricing_zero(&pricing) && (!kind.starts_with("models") || text_only);
    let endpoint = match kind {
        "images/models" => "/images",
        "videos/models" => "/videos",
        "audio/speech/models" => "/audio/speech",
        _ if has_out("speech") => "/audio/speech",
        _ if has_out("image") => "/images",
        _ if has_out("video") => "/videos",
        _ => "/chat/completions",
    }
    .to_owned();
    Some(Candidate {
        id,
        input,
        output,
        tools,
        workflows,
        endpoint,
        free_verified,
        pricing,
        source: source.to_owned(),
    })
}

async fn fetch(client: &Client, settings: &Settings, path: &str) -> Result<Value> {
    let request = authorized_request(
        settings,
        client.get(format!("{}/{}", settings.base_url, path)),
    )?
    .timeout(Duration::from_secs(30));
    checked_response(request.send().await?, settings.api_key.as_deref()).await
}

pub async fn verify_text_model(client: &Client, settings: &Settings, model: &str) -> Result<()> {
    if model == "openrouter/free" {
        return Ok(());
    }
    let value = fetch(client, settings, "models").await?;
    let candidate = value
        .get("data")
        .and_then(Value::as_array)
        .and_then(|items| {
            items
                .iter()
                .find(|v| v.get("id").and_then(Value::as_str) == Some(model))
        })
        .and_then(|v| classify(v, "models", "models"))
        .context("model is absent from the live catalog")?;
    if !candidate.free_verified || !candidate.workflows.contains(&Workflow::Text) {
        bail!(
            "model {model} is not a verified free text model; use models --workflow text --select"
        );
    }
    Ok(())
}

pub async fn discover(client: &Client, settings: &Settings, args: &ModelsArgs) -> Result<Value> {
    let mut raw = BTreeMap::new();
    let mut failures = Vec::new();
    let mut candidates = Vec::new();
    for kind in [
        "models",
        "models?output_modalities=image",
        "models?output_modalities=video",
        "models?output_modalities=speech",
        "images/models",
        "videos/models",
        "audio/speech/models",
    ] {
        let source = format!("{}/{}", settings.base_url, kind);
        match fetch(client, settings, kind).await {
            Ok(value) => {
                if let Some(data) = value.get("data").and_then(Value::as_array) {
                    for item in data {
                        if let Some(mut candidate) = classify(item, &source, kind) {
                            // Image and speech catalogs supply endpoint pricing separately.
                            if kind == "images/models" || kind == "audio/speech/models" {
                                let path = if kind == "images/models" {
                                    format!("{kind}/{}/endpoints", candidate.id)
                                } else {
                                    format!("{kind}/{}", candidate.id)
                                };
                                // Only investigate advertised free variants or zero-price candidates.
                                if candidate.id.ends_with(":free") || candidate.free_verified {
                                    match fetch(client, settings, &path).await {
                                        Ok(details) => {
                                            let endpoints = details
                                                .get("endpoints")
                                                .or_else(|| details.pointer("/data/endpoints"));
                                            candidate.free_verified = endpoints
                                                .and_then(Value::as_array)
                                                .is_some_and(|es| {
                                                    !es.is_empty()
                                                        && es.iter().all(|e| {
                                                            e.get("pricing")
                                                                .is_some_and(pricing_zero)
                                                        })
                                                });
                                            candidate.pricing = details
                                                .get("pricing")
                                                .cloned()
                                                .or_else(|| endpoints.cloned())
                                                .unwrap_or(Value::Null);
                                            if pricing_zero(&candidate.pricing) {
                                                candidate.free_verified = true;
                                            }
                                            raw.insert(
                                                format!("{}/{}", settings.base_url, path),
                                                details,
                                            );
                                        }
                                        Err(e) => {
                                            candidate.free_verified = false;
                                            failures.push(format!("{path}: {e:#}"));
                                        }
                                    }
                                }
                            }
                            candidates.push(candidate);
                        } else {
                            failures.push(format!("{source}: malformed model record"));
                        }
                    }
                } else {
                    failures.push(format!("{source}: missing data array"));
                }
                raw.insert(source, value);
            }
            Err(e) => failures.push(format!("{source}: {e:#}")),
        }
    }
    candidates.sort_by(|a, b| a.id.cmp(&b.id).then(a.endpoint.cmp(&b.endpoint)));
    candidates.dedup_by(|a, b| {
        a.id == b.id && a.endpoint == b.endpoint && a.free_verified == b.free_verified
    });
    candidates.retain(|c| {
        (args.all || c.free_verified || c.id.ends_with(":free"))
            && args.workflow.is_none_or(|w| c.workflows.contains(&w))
    });
    let selected = if args.select {
        candidates
            .iter()
            .find(|c| c.free_verified)
            .map(|c| c.id.clone())
    } else {
        None
    };
    let status = if !failures.is_empty() {
        "partial"
    } else if args.workflow.is_some() && !candidates.iter().any(|c| c.free_verified) {
        "unavailable"
    } else {
        "success"
    };
    let report = json!({
        "status":status, "retrieved_at_unix":SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
        "workflow":args.workflow, "selected":selected, "models":candidates,
        "failures":failures, "evidence":raw,
        "selection_policy":"First model by stable ID with matching capabilities and verified zero pricing. Unknown or paid pricing is never selected. Catalog discovery does not establish successful generation."
    });
    Ok(report)
}

pub async fn run(
    client: &Client,
    settings: &Settings,
    args: ModelsArgs,
    as_json: bool,
) -> Result<()> {
    let report = discover(client, settings, &args).await?;
    if let Some(path) = &args.out {
        fs::write(path, serde_json::to_vec_pretty(&report)?)?;
    }
    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "Discovery: {}",
            report["status"].as_str().unwrap_or("unknown")
        );
        if let Some(models) = report["models"].as_array() {
            for m in models {
                println!(
                    "{} | {} | {}",
                    m["id"].as_str().unwrap_or("?"),
                    if m["free_verified"] == true {
                        "verified free"
                    } else if m["local_inference_verified"] == true {
                        "verified local"
                    } else {
                        "unverified"
                    },
                    m["workflows"]
                );
            }
        }
        if args.select {
            println!(
                "Selected: {}",
                report["selected"]
                    .as_str()
                    .unwrap_or("none: no verified candidate")
            );
        }
        if let Some(failures) = report["failures"].as_array() {
            for f in failures {
                eprintln!("Discovery warning: {}", f.as_str().unwrap_or("unknown"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn failed_catalog_is_partial_and_cannot_select_missing_generator() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..7 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = [0; 4096];
                let size = stream.read(&mut buffer).unwrap();
                let request = String::from_utf8_lossy(&buffer[..size]);
                let (status, body) = if request.contains("/audio/speech/models") {
                    ("503 Service Unavailable", "{}")
                } else {
                    ("200 OK", "{\"data\":[]}")
                };
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let path =
            std::env::temp_dir().join(format!("soleflow-catalog-{}.json", std::process::id()));
        let settings = Settings {
            provider: Provider::Openrouter,
            model: None,
            base_url: format!("http://{address}"),
            api_key: Some("fixture".into()),
            config_file: PathBuf::new(),
        };
        run(
            &Client::new(),
            &settings,
            ModelsArgs {
                all: false,
                workflow: Some(Workflow::TextToImage),
                select: true,
                out: Some(path.clone()),
                hf_search: None,
                limit: 10,
            },
            false,
        )
        .await
        .unwrap();
        server.join().unwrap();
        let report: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        fs::remove_file(path).unwrap();
        assert_eq!(report["status"], "partial");
        assert!(report["selected"].is_null());
        assert_eq!(report["failures"].as_array().unwrap().len(), 1);
    }
    #[test]
    fn vision_does_not_imply_media_generation() {
        let c = classify(&json!({"id":"vision:free","architecture":{"input_modalities":["text","image","video"],"output_modalities":["text"]},"pricing":{"prompt":"0","completion":"0"}}), "fixture", "models").unwrap();
        assert!(c.workflows.contains(&Workflow::ImageUnderstanding));
        assert!(!c.workflows.contains(&Workflow::TextToImage));
        assert!(!c.workflows.contains(&Workflow::ImageToVideo));
        assert!(c.free_verified);
    }
    #[test]
    fn missing_or_nonzero_prices_never_qualify() {
        assert!(!pricing_zero(&json!({})));
        assert!(!pricing_zero(&json!({"prompt":"0","image":"0.01"})));
        assert!(!pricing_zero(&json!([{"unit":"image"}])));
        assert!(pricing_zero(&json!([{"cost_usd":0,"unit":"image"}])));
    }
    #[test]
    fn zero_text_prices_do_not_verify_image_cost() {
        let c = classify(&json!({"id":"image:free","architecture":{"input_modalities":["text"],"output_modalities":["image"]},"pricing":{"prompt":"0","completion":"0"}}), "fixture", "models").unwrap();
        assert!(!c.free_verified);
        assert!(c.workflows.contains(&Workflow::TextToImage));
    }
}
