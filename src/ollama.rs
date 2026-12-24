use super::*;
use catalog::Workflow;

fn native_base(settings: &Settings) -> String {
    settings
        .base_url
        .trim_end_matches('/')
        .trim_end_matches("/v1")
        .to_owned()
}

fn local_endpoint(settings: &Settings) -> bool {
    reqwest::Url::parse(&settings.base_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .is_some_and(|h| {
            h == "localhost"
                || h.parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        })
}

async fn inspect(client: &Client, settings: &Settings, model: &str) -> Result<Value> {
    let response = client
        .post(format!("{}/api/show", native_base(settings)))
        .json(&json!({"model":model}))
        .timeout(Duration::from_secs(30))
        .send()
        .await?;
    checked_response(response, None).await
}

fn classify(id: &str, details: &Value, local: bool) -> Value {
    let caps = details.get("capabilities").and_then(Value::as_array);
    let has = |s: &str| caps.is_some_and(|a| a.iter().any(|v| v == s));
    let remote = details.get("remote_model").is_some_and(|v| !v.is_null())
        || details.get("remote_host").is_some_and(|v| !v.is_null())
        || id.ends_with(":cloud");
    let mut workflows = Vec::new();
    if has("completion") {
        workflows.extend([Workflow::Text, Workflow::PromptPreparation]);
        if has("tools") {
            workflows.push(Workflow::Agent);
        }
        if has("vision") {
            workflows.push(Workflow::ImageUnderstanding);
        }
    }
    if has("speech") {
        workflows.push(Workflow::TextToSpeech);
    }
    let hf = id.starts_with("hf.co/") || id.starts_with("huggingface.co/");
    json!({"id":id,"installed":true,"origin":if hf {"huggingface"} else {"ollama"},
        "capabilities":details.get("capabilities"),"workflows":workflows,
        "local_inference_verified":local && !remote && caps.is_some(),
        "cloud":remote,"endpoint":if has("speech") {"/api/chat (native speech capability; inspect model output format)"} else {"/v1/chat/completions"},
        "cost_basis":"Local execution has no hosted inference token fee; hardware, electricity, and license terms are separate.",
        "details":details.get("details")})
}

async fn installed(
    client: &Client,
    settings: &Settings,
) -> Result<(Vec<Value>, Value, Vec<String>)> {
    let base = native_base(settings);
    let tags = checked_response(
        client
            .get(format!("{base}/api/tags"))
            .timeout(Duration::from_secs(30))
            .send()
            .await?,
        None,
    )
    .await?;
    let models = tags
        .get("models")
        .and_then(Value::as_array)
        .context("Ollama tags missing models array")?;
    let mut evidence = json!({"tags":tags});
    let mut entries = Vec::new();
    let mut failures = Vec::new();
    for model in models {
        let Some(id) = model.get("name").and_then(Value::as_str) else {
            failures.push("model missing name".into());
            continue;
        };
        match inspect(client, settings, id).await {
            Ok(details) => {
                entries.push(classify(id, &details, local_endpoint(settings)));
                evidence[id] = details;
            }
            Err(e) => failures.push(format!("{id}: {e:#}")),
        }
    }
    entries.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    Ok((entries, evidence, failures))
}

pub async fn default_text_model(client: &Client, settings: &Settings) -> Result<String> {
    let (entries, _, _) = installed(client, settings).await?;
    entries.iter().find(|e| e["local_inference_verified"] == true && e["workflows"].as_array().is_some_and(|ws| ws.contains(&json!("text"))))
        .and_then(|e| e["id"].as_str()).map(str::to_owned)
        .context("no verified local text model is installed; use models --provider ollama or pull a model")
}

pub async fn discover(client: &Client, settings: &Settings, args: &ModelsArgs) -> Result<Value> {
    let (mut models, mut evidence, mut failures) = installed(client, settings).await?;
    let mut search_source = None;
    if let Some(query) = &args.hf_search {
        let request = client
            .get("https://huggingface.co/api/models")
            .query(&[
                ("search", query.clone()),
                ("filter", "gguf".to_owned()),
                ("limit", args.limit.to_string()),
                ("full", "true".into()),
            ])
            .timeout(Duration::from_secs(30));
        search_source = Some(
            request
                .try_clone()
                .context("could not clone search request")?
                .build()?
                .url()
                .to_string(),
        );
        match request.send().await {
            Ok(response) => match checked_response(response, None).await {
                Ok(raw) => {
                    if let Some(entries) = raw.as_array() {
                        for entry in entries {
                            if let Some(id) = entry.get("id").and_then(Value::as_str) {
                                let files: Vec<&str> = entry
                                    .get("siblings")
                                    .and_then(Value::as_array)
                                    .map(|a| {
                                        a.iter()
                                            .filter_map(|f| {
                                                f.get("rfilename").and_then(Value::as_str)
                                            })
                                            .filter(|n| n.to_ascii_lowercase().ends_with(".gguf"))
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                models.push(json!({"id":format!("hf.co/{id}"),"origin":"huggingface","installed":false,"local_inference_verified":false,"workflows":[],"capabilities":null,
                                    "gguf_files":files,"gated":entry.get("gated"),"license":entry.pointer("/cardData/license"),"pull_model":format!("hf.co/{id}"),
                                    "uncertainty":"GGUF search candidate only. Ollama architecture support, hardware fit, license, and capabilities require inspection after an explicit pull."}));
                            }
                        }
                    } else {
                        failures.push("Hugging Face response missing model array".into());
                    }
                    evidence["huggingface"] = raw;
                }
                Err(e) => failures.push(format!("Hugging Face: {e:#}")),
            },
            Err(e) => failures.push(format!("Hugging Face: {e}")),
        }
    }
    if let Some(w) = args.workflow {
        models.retain(|m| {
            m["workflows"]
                .as_array()
                .is_some_and(|ws| ws.contains(&json!(w)))
        });
    }
    let selected = if args.select {
        models
            .iter()
            .find(|m| m["local_inference_verified"] == true)
            .and_then(|m| m["id"].as_str())
    } else {
        None
    };
    let status = if !failures.is_empty() {
        "partial"
    } else if args.workflow.is_some()
        && !models.iter().any(|m| m["local_inference_verified"] == true)
    {
        "unavailable"
    } else {
        "success"
    };
    let report = json!({"status":status,"provider":"ollama","retrieved_at_unix":std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs(),"source":native_base(settings),"hf_search_source":search_source,"search_limit":args.limit,"workflow":args.workflow,"selected":selected,"models":models,"failures":failures,"evidence":evidence});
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

pub async fn pull(client: &Client, settings: &Settings, model: &str, as_json: bool) -> Result<()> {
    if settings.provider != Provider::Ollama {
        bail!("pull requires --provider ollama");
    }
    if model.trim().is_empty() {
        bail!("model name cannot be empty");
    }
    let response = client
        .post(format!("{}/api/pull", native_base(settings)))
        .timeout(Duration::from_secs(3600))
        .json(&json!({"model":model,"stream":false}))
        .send()
        .await?;
    let result = checked_response(response, None).await?;
    if let Some(error) = result.get("error") {
        bail!("Ollama pull failed: {error}");
    }
    if result["status"] != "success" {
        bail!("Ollama did not confirm pull completion: {result}");
    }
    let details = inspect(client, settings, model).await?;
    let report = classify(model, &details, local_endpoint(settings));
    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "Downloaded and inspected {model}. Run models --provider ollama to see supported workflows."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn embedding_and_cloud_models_are_not_default_text_candidates() {
        let e = classify("embed", &json!({"capabilities":["embedding"]}), true);
        assert_eq!(e["workflows"], json!([]));
        let c = classify(
            "remote:cloud",
            &json!({"capabilities":["completion"],"remote_model":"remote"}),
            true,
        );
        assert_eq!(c["local_inference_verified"], false);
    }
    #[test]
    fn hf_vision_is_inspected_without_claiming_image_generation() {
        let c = classify(
            "hf.co/owner/repo:Q4_K_M",
            &json!({"capabilities":["completion","vision","tools"]}),
            true,
        );
        assert_eq!(c["origin"], "huggingface");
        assert!(
            c["workflows"]
                .as_array()
                .unwrap()
                .contains(&json!("image-understanding"))
        );
        assert!(
            !c["workflows"]
                .as_array()
                .unwrap()
                .contains(&json!("text-to-image"))
        );
        assert_eq!(c["local_inference_verified"], true);
    }
}
