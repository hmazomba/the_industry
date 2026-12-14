//! Paid OpenRouter image generation.
//!
//! Safety flow, in order: discover the model's live endpoint pricing, check
//! the account's remaining credits, show the estimated cost, and ask the
//! user to confirm. Generation only runs after confirmation (or `--yes`)
//! and only when the estimate fits the verified balance. Nothing is
//! requested when pricing or credits cannot be verified and the user has
//! not explicitly opted in with `--yes`.
use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_IMAGE_MODEL: &str = "recraft/recraft-v4.1-flash-v2";
/// Curated starting set of paid image models (any catalog image model with
/// discoverable pricing may also be used).
#[allow(dead_code)]
pub const IMAGE_MODELS: [&str; 4] = [
    "recraft/recraft-v4.1-flash-v2",
    "black-forest-labs/flux-3-1-image",
    "meta/muse-image",
    "krea/krea-2-medium-turbo",
];

#[derive(Debug, Clone)]
pub struct ImageRequest {
    pub model: Option<String>,
    pub prompt: String,
    pub n: u32,
    pub aspect_ratio: Option<String>,
    pub resolution: Option<String>,
    pub quality: Option<String>,
    pub output_format: Option<String>,
    pub out: Option<PathBuf>,
    pub yes: bool,
    /// Suppress human-readable progress lines (used for `--json` output).
    pub quiet: bool,
}

#[derive(Debug, Serialize)]
pub struct ImageReport {
    pub status: String,
    pub model: String,
    pub prompt: String,
    pub n: u32,
    pub cost_estimate_usd: f64,
    pub cost_estimate_upper_bound: bool,
    pub usage_cost_usd: Option<f64>,
    pub credits_remaining_before_usd: Option<f64>,
    pub credits_source: Option<String>,
    pub files: Vec<String>,
    pub media_types: Vec<String>,
}

#[derive(Debug, Default)]
struct Supported {
    has_n: bool,
    n_max: Option<u32>,
    aspect_ratio: Option<Vec<String>>,
    resolution: Option<Vec<String>>,
    quality: Option<Vec<String>>,
    output_format: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
enum OutPlan {
    File(PathBuf),
    Dir(PathBuf),
}

fn money_value(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
}

fn money(value: f64) -> String {
    format!("${value:.4}")
}

fn slug(model: &str) -> String {
    let mut out = String::new();
    for c in model.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_owned()
}

fn is_image_extension(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref(),
        Some("png" | "jpg" | "jpeg" | "webp" | "gif" | "svg")
    )
}

fn extension_for(media_type: &str, fallback: Option<&str>) -> &'static str {
    match media_type {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        "image/gif" => "gif",
        _ => match fallback {
            Some("jpeg" | "jpg") => "jpg",
            Some("png") => "png",
            Some("webp") => "webp",
            Some("svg") => "svg",
            Some("gif") => "gif",
            _ => "png",
        },
    }
}

async fn get_json(client: &Client, settings: &Settings, path: &str) -> Result<Value> {
    let request = authorized_request(
        settings,
        client.get(format!("{}/{path}", settings.base_url)),
    )?
    .timeout(Duration::from_secs(30));
    checked_response(request.send().await?, settings.api_key.as_deref()).await
}

/// Merge `supported_parameters` across every endpoint for a model.
fn supported_from(endpoints: &[Value]) -> Supported {
    let mut supported = Supported::default();
    let mut merge = |params: &Value| {
        let Some(obj) = params.as_object() else {
            return;
        };
        for (key, target) in [
            ("aspect_ratio", &mut supported.aspect_ratio),
            ("resolution", &mut supported.resolution),
            ("quality", &mut supported.quality),
            ("output_format", &mut supported.output_format),
        ] {
            if let Some(values) = obj
                .get(key)
                .and_then(|v| v.get("values"))
                .and_then(Value::as_array)
            {
                let values: Vec<String> = values
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect();
                match target {
                    None => *target = Some(values),
                    Some(existing) => {
                        for v in values {
                            if !existing.contains(&v) {
                                existing.push(v);
                            }
                        }
                    }
                }
            }
        }
        if let Some(n) = obj.get("n") {
            supported.has_n = true;
            if let Some(max) = n.get("max").and_then(money_value) {
                let max = max as u32;
                supported.n_max = Some(supported.n_max.map_or(max, |cur| cur.max(max)));
            }
        }
    };
    for endpoint in endpoints {
        if let Some(params) = endpoint.get("supported_parameters") {
            merge(params);
        }
        if let Some(modalities) = endpoint.get("output_modalities").and_then(Value::as_array) {
            for modality in modalities {
                if let Some(params) = modality.get("supported_parameters") {
                    merge(params);
                }
            }
        }
    }
    supported
}

/// (per-image estimate, is_upper_bound) from endpoint pricing lines.
///
/// An exact `"{quality}_{resolution}"` variant wins when both are given;
/// otherwise a variant-less base line; otherwise the most expensive line,
/// reported as an upper bound so the credit check never under-estimates.
fn estimate_cost(
    lines: &[Value],
    quality: Option<&str>,
    resolution: Option<&str>,
    n: u32,
) -> Option<(f64, bool)> {
    let mut priced: Vec<(Option<String>, f64)> = lines
        .iter()
        .filter(|line| {
            line.get("billable")
                .is_none_or(|b| b.as_str() == Some("output_image"))
        })
        .filter_map(|line| {
            let cost = line.get("cost_usd").and_then(money_value)?;
            let variant = line
                .get("variant")
                .and_then(Value::as_str)
                .map(str::to_owned);
            Some((variant, cost))
        })
        .collect();
    if priced.is_empty() {
        return None;
    }
    if let (Some(quality), Some(resolution)) = (quality, resolution) {
        let key = format!("{}_{}", quality, resolution.to_lowercase());
        let matches: Vec<f64> = priced
            .iter()
            .filter(|(v, _)| v.as_deref() == Some(key.as_str()))
            .map(|(_, c)| *c)
            .collect();
        if let Some(max) = matches.into_iter().reduce(f64::max) {
            return Some((max * f64::from(n), false));
        }
    }
    let base: Vec<f64> = priced
        .iter()
        .filter(|(v, _)| v.is_none())
        .map(|(_, c)| *c)
        .collect();
    if let Some(max) = base.into_iter().reduce(f64::max) {
        return Some((max * f64::from(n), false));
    }
    let max = priced.drain(..).map(|(_, c)| c).reduce(f64::max)?;
    Some((max * f64::from(n), true))
}

async fn fetch_pricing(
    client: &Client,
    settings: &Settings,
    model: &str,
) -> Result<(Vec<Value>, Supported)> {
    let value = get_json(
        client,
        settings,
        &format!("images/models/{model}/endpoints"),
    )
    .await
    .with_context(|| format!("could not fetch image pricing for model {model}"))?;
    let endpoints = value
        .get("endpoints")
        .or_else(|| value.pointer("/data/endpoints"))
        .and_then(Value::as_array)
        .with_context(|| format!("image model {model} has no endpoints in the catalog"))?;
    let mut lines = Vec::new();
    for endpoint in endpoints {
        if let Some(pricing) = endpoint.get("pricing").and_then(Value::as_array) {
            lines.extend(pricing.iter().cloned());
        }
    }
    Ok((lines, supported_from(endpoints)))
}

/// Remaining spendable credits. Tries the account credits endpoint first
/// (works with the configured inference key), then the per-key limit from
/// `/auth/key`. Returns (amount, source label, failure note).
async fn fetch_credits(
    client: &Client,
    settings: &Settings,
) -> (Option<f64>, Option<String>, Option<String>) {
    let mut note = String::new();
    match get_json(client, settings, "credits").await {
        Ok(value) => {
            let data = value.get("data").unwrap_or(&value);
            if let (Some(total), Some(used)) = (
                data.get("total_credits").and_then(money_value),
                data.get("total_usage").and_then(money_value),
            ) {
                return (Some(total - used), Some("OpenRouter credits".into()), None);
            }
            note.push_str("credits endpoint returned no totals; ");
        }
        Err(error) => {
            note.push_str(&format!("credits endpoint: {error:#}; "));
        }
    }
    match get_json(client, settings, "auth/key").await {
        Ok(value) => {
            let data = value.get("data").unwrap_or(&value);
            if let Some(remaining) = data.get("limit_remaining").and_then(money_value) {
                return (Some(remaining), Some("API key limit".into()), None);
            }
            note.push_str("API key has no spend limit set; ");
        }
        Err(error) => {
            note.push_str(&format!("auth/key endpoint: {error:#}; "));
        }
    }
    let note = note.trim().to_owned();
    (
        None,
        None,
        Some(if note.is_empty() {
            "credit balance unavailable".into()
        } else {
            note.chars().take(300).collect()
        }),
    )
}

fn check_supported(
    model: &str,
    name: &str,
    value: &Option<String>,
    supported: &Option<Vec<String>>,
) -> Result<()> {
    let Some(value) = value else { return Ok(()) };
    match supported {
        None => bail!("image model {model} does not support {name}; omit --{name}"),
        Some(values) if !values.iter().any(|v| v == value) => bail!(
            "image model {model} does not support {name}={value}; supported values: {}",
            values.join(", ")
        ),
        Some(_) => Ok(()),
    }
}

fn resolve_model(settings: &Settings, arg: Option<String>) -> String {
    if let Some(model) = arg {
        return model;
    }
    if let Some(model) = &settings.model
        && model != "openrouter/free"
    {
        return model.clone();
    }
    DEFAULT_IMAGE_MODEL.to_owned()
}

fn out_plan(out: &Option<PathBuf>, n: u32) -> Result<OutPlan> {
    let Some(out) = out else {
        return Ok(OutPlan::Dir(PathBuf::from(".")));
    };
    let is_dir_hint = out.is_dir()
        || out
            .as_os_str()
            .to_str()
            .is_some_and(|s| s.ends_with(['/', '\\']));
    if n > 1 {
        if is_image_extension(out) && !is_dir_hint {
            bail!("--out must be a directory when generating more than one image");
        }
        Ok(OutPlan::Dir(out.clone()))
    } else if is_dir_hint {
        Ok(OutPlan::Dir(out.clone()))
    } else {
        Ok(OutPlan::File(out.clone()))
    }
}

fn output_path(plan: &OutPlan, model: &str, index: usize, total: usize, ext: &str) -> PathBuf {
    match plan {
        OutPlan::Dir(dir) => {
            // Nanosecond stamp: revisions rendered back-to-back in a
            // review chain must never reuse the previous revision's path.
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let suffix = if total > 1 {
                format!("-{}", index + 1)
            } else {
                String::new()
            };
            dir.join(format!("soleflow-{}-{stamp}{suffix}.{ext}", slug(model)))
        }
        OutPlan::File(path) => {
            if index == 0 {
                path.clone()
            } else {
                let stem = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "image".into());
                path.with_file_name(format!("{stem}-{}.{ext}", index + 1))
            }
        }
    }
}

/// A generation whose pricing, supported parameters, and credit balance
/// have been verified, ready to execute after the user confirms the cost.
pub struct PreparedImage {
    pub model: String,
    pub prompt: String,
    pub estimate_usd: f64,
    pub upper_bound: bool,
    pub credits_before: Option<f64>,
    pub credits_source: Option<String>,
    pub credits_note: Option<String>,
    plan: OutPlan,
    supported: Supported,
}

pub async fn prepare_image(
    client: &Client,
    settings: &Settings,
    req: &ImageRequest,
) -> Result<PreparedImage> {
    if settings.provider != Provider::Openrouter {
        bail!("image generation requires the OpenRouter provider; use --provider openrouter");
    }
    require_api_key(settings)?;
    let model = resolve_model(settings, req.model.clone());
    let prompt = req.prompt.trim();
    if prompt.is_empty() {
        bail!("image prompt must not be empty");
    }
    if req.n == 0 {
        bail!("--n must be at least 1");
    }
    let plan = out_plan(&req.out, req.n)?;

    let (pricing, supported) = fetch_pricing(client, settings, &model).await?;
    if req.n > 1 {
        if !supported.has_n {
            bail!("image model {model} does not support generating multiple images at once");
        }
        if let Some(max) = supported.n_max
            && req.n > max
        {
            bail!("image model {model} supports at most {max} images per request");
        }
    }
    check_supported(
        &model,
        "aspect-ratio",
        &req.aspect_ratio,
        &supported.aspect_ratio,
    )?;
    check_supported(&model, "resolution", &req.resolution, &supported.resolution)?;
    check_supported(&model, "quality", &req.quality, &supported.quality)?;
    check_supported(
        &model,
        "output-format",
        &req.output_format,
        &supported.output_format,
    )?;
    let Some((total_estimate, upper_bound)) = estimate_cost(
        &pricing,
        req.quality.as_deref(),
        req.resolution.as_deref(),
        req.n,
    ) else {
        bail!("could not determine pricing for image model {model}; refusing paid generation");
    };

    let (credits_before, credits_source, credits_note) = fetch_credits(client, settings).await;
    if let Some(remaining) = credits_before
        && remaining < total_estimate
    {
        bail!(
            "insufficient credits: {} remaining ({}) but this generation is estimated at {}{}. \
             Top up at https://openrouter.ai/credits — nothing was generated or charged.",
            money(remaining),
            credits_source.as_deref().unwrap_or("OpenRouter"),
            money(total_estimate),
            if upper_bound { " (upper bound)" } else { "" }
        );
    }
    Ok(PreparedImage {
        model,
        prompt: prompt.to_owned(),
        estimate_usd: total_estimate,
        upper_bound,
        credits_before,
        credits_source,
        credits_note,
        plan,
        supported,
    })
}

pub async fn generate(
    client: &Client,
    settings: &Settings,
    req: &ImageRequest,
) -> Result<ImageReport> {
    let prepared = prepare_image(client, settings, req).await?;
    let model = &prepared.model;
    let prompt = prepared.prompt.as_str();
    let total_estimate = prepared.estimate_usd;
    let upper_bound = prepared.upper_bound;
    let credits_before = prepared.credits_before;
    let credits_source = &prepared.credits_source;
    let credits_note = &prepared.credits_note;

    if !req.quiet {
        println!("\nImage generation (paid):");
        println!("Model: {model}");
        println!("Prompt: {prompt}");
        println!(
            "Images: {} × {} = estimated {}{}",
            req.n,
            money(total_estimate / f64::from(req.n.max(1))),
            money(total_estimate),
            if upper_bound { " (upper bound)" } else { "" }
        );
        match (credits_before, &credits_source) {
            (Some(remaining), Some(source)) => {
                println!("Credits remaining: {} ({source})", money(remaining));
            }
            _ => println!(
                "Credits remaining: unknown ({})",
                credits_note
                    .as_deref()
                    .unwrap_or("credit balance unavailable")
            ),
        }
    }
    if !req.yes && !confirm("Generate this image(s) at this cost? [y/N] ") {
        if !req.quiet {
            println!("Cancelled — no generation requested and no charge.");
        }
        return Ok(ImageReport {
            status: "cancelled".into(),
            model: model.clone(),
            prompt: prompt.to_owned(),
            n: req.n,
            cost_estimate_usd: total_estimate,
            cost_estimate_upper_bound: upper_bound,
            usage_cost_usd: None,
            credits_remaining_before_usd: credits_before,
            credits_source: prepared.credits_source.clone(),
            files: Vec::new(),
            media_types: Vec::new(),
        });
    }
    execute_prepared(client, settings, req, &prepared).await
}

pub async fn execute_prepared(
    client: &Client,
    settings: &Settings,
    req: &ImageRequest,
    prepared: &PreparedImage,
) -> Result<ImageReport> {
    let model = &prepared.model;
    let prompt = prepared.prompt.as_str();
    let supported = &prepared.supported;
    let plan = &prepared.plan;

    let mut body = json!({"model": model, "prompt": prompt, "response_format": "b64_json"});
    if supported.has_n {
        body["n"] = json!(req.n);
    }
    if let Some(v) = &req.aspect_ratio {
        body["aspect_ratio"] = json!(v);
    }
    if let Some(v) = &req.resolution {
        body["resolution"] = json!(v);
    }
    if let Some(v) = &req.quality {
        body["quality"] = json!(v);
    }
    if let Some(v) = &req.output_format {
        body["output_format"] = json!(v);
    }
    let request = authorized_request(
        settings,
        client
            .post(format!("{}/images", settings.base_url))
            .json(&body),
    )?
    .timeout(Duration::from_secs(300));
    let response = checked_response(request.send().await?, settings.api_key.as_deref()).await?;
    let usage_cost = response
        .get("usage")
        .and_then(|u| u.get("cost"))
        .and_then(money_value);
    let data = response
        .get("data")
        .and_then(Value::as_array)
        .context("image provider response contained no image data")?;
    if data.is_empty() {
        bail!("image provider returned no images");
    }
    let total = data.len();
    let mut files = Vec::new();
    let mut media_types = Vec::new();
    for (index, item) in data.iter().enumerate() {
        let bytes = if let Some(encoded) = item.get("b64_json").and_then(Value::as_str) {
            STANDARD
                .decode(encoded)
                .context("provider returned invalid base64 image data")?
        } else if let Some(url) = item.get("url").and_then(Value::as_str) {
            let downloaded = client
                .get(url)
                .timeout(Duration::from_secs(120))
                .send()
                .await
                .context("could not download generated image")?;
            if !downloaded.status().is_success() {
                bail!(
                    "generated image download returned HTTP {}",
                    downloaded.status()
                );
            }
            downloaded
                .bytes()
                .await
                .context("could not read generated image download")?
                .to_vec()
        } else {
            bail!("image provider returned an item with neither image data nor a URL");
        };
        let media_type = item
            .get("media_type")
            .and_then(Value::as_str)
            .unwrap_or("image/png")
            .to_owned();
        let ext = extension_for(&media_type, req.output_format.as_deref());
        let path = output_path(&plan, &model, index, total, ext);
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
        }
        fs::write(&path, &bytes).with_context(|| format!("could not write {}", path.display()))?;
        if !req.quiet {
            println!("Saved {}", path.display());
        }
        media_types.push(media_type);
        files.push(path);
    }
    Ok(ImageReport {
        status: "success".into(),
        model: model.clone(),
        prompt: prompt.to_owned(),
        n: req.n,
        cost_estimate_usd: prepared.estimate_usd,
        cost_estimate_upper_bound: prepared.upper_bound,
        usage_cost_usd: usage_cost,
        credits_remaining_before_usd: prepared.credits_before,
        credits_source: prepared.credits_source.clone(),
        files: files.iter().map(|p| p.display().to_string()).collect(),
        media_types,
    })
}

pub async fn run(
    client: &Client,
    settings: &Settings,
    args: ImageArgs,
    as_json: bool,
) -> Result<()> {
    if as_json && !args.yes {
        bail!("--json requires --yes to confirm this paid generation");
    }
    let req = ImageRequest {
        model: args.model,
        prompt: args.prompt.clone(),
        n: args.n,
        aspect_ratio: args.aspect_ratio,
        resolution: args.resolution,
        quality: args.quality,
        output_format: args.output_format,
        out: args.out,
        yes: args.yes,
        quiet: as_json,
    };
    let report = generate(client, settings, &req).await?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    if report.status == "cancelled" {
        return Ok(());
    }
    match report.usage_cost_usd {
        Some(cost) => println!("Actual cost: {}", money(cost)),
        None => println!(
            "Estimated cost: {}{}",
            money(report.cost_estimate_usd),
            if report.cost_estimate_upper_bound {
                " (upper bound)"
            } else {
                ""
            }
        ),
    }
    if let (Some(before), Some(cost)) = (report.credits_remaining_before_usd, report.usage_cost_usd)
    {
        println!("Credits remaining after: ~{}", money(before - cost));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    fn spawn_fixture(
        total_credits: f64,
        total_usage: f64,
    ) -> (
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
                    json!({"id":"recraft/recraft-v4.1-flash-v2","endpoints":[{"pricing":[{"billable":"output_image","unit":"image","cost_usd":0.007}],"supported_parameters":{"n":{"type":"range","min":1,"max":6}}}]}).to_string()
                } else if path == "/credits" {
                    json!({"data":{"total_credits":total_credits,"total_usage":total_usage}})
                        .to_string()
                } else if path == "/images" {
                    json!({"created":1,"data":[{"media_type":"image/png","b64_json":"aGVsbG8td29ybGQ="}],"usage":{"cost":0.007}}).to_string()
                } else {
                    "{}".to_owned()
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

    fn fixture_settings(base_url: String) -> Settings {
        Settings {
            provider: Provider::Openrouter,
            model: None,
            base_url,
            api_key: Some("fixture".into()),
            config_file: PathBuf::new(),
        }
    }

    fn test_request(out: PathBuf) -> ImageRequest {
        ImageRequest {
            model: Some(DEFAULT_IMAGE_MODEL.into()),
            prompt: "a test image".into(),
            n: 1,
            aspect_ratio: None,
            resolution: None,
            quality: None,
            output_format: None,
            out: Some(out),
            yes: true,
            quiet: true,
        }
    }

    #[tokio::test]
    async fn generation_checks_credits_and_writes_the_image() {
        let (base, paths, shutdown, handle) = spawn_fixture(20.0, 19.5);
        let settings = fixture_settings(base);
        let out =
            std::env::temp_dir().join(format!("soleflow-image-test-{}.png", std::process::id()));
        let report = generate(&Client::new(), &settings, &test_request(out.clone()))
            .await
            .unwrap();
        shutdown.store(true, Ordering::SeqCst);
        let _ = handle.join();
        assert_eq!(report.status, "success");
        assert_eq!(report.usage_cost_usd, Some(0.007));
        assert_eq!(report.credits_remaining_before_usd, Some(0.5));
        assert_eq!(fs::read(&out).unwrap(), b"hello-world");
        let _ = fs::remove_file(&out);
        let paths = paths.lock().unwrap();
        assert!(paths.iter().any(|p| p == "/images"), "{paths:?}");
        assert!(paths.iter().any(|p| p == "/credits"), "{paths:?}");
    }

    #[tokio::test]
    async fn prepared_generation_executes_without_second_confirmation() {
        let (base, _paths, shutdown, handle) = spawn_fixture(20.0, 19.5);
        let settings = fixture_settings(base);
        let out = std::env::temp_dir().join(format!(
            "soleflow-image-prepared-{}.png",
            std::process::id()
        ));
        let req = test_request(out.clone());
        let prepared = prepare_image(&Client::new(), &settings, &req)
            .await
            .unwrap();
        assert_eq!(prepared.estimate_usd, 0.007);
        assert_eq!(prepared.credits_before, Some(0.5));
        let report = execute_prepared(&Client::new(), &settings, &req, &prepared)
            .await
            .unwrap();
        shutdown.store(true, Ordering::SeqCst);
        let _ = handle.join();
        assert_eq!(report.status, "success");
        assert_eq!(fs::read(&out).unwrap(), b"hello-world");
        let _ = fs::remove_file(&out);
    }

    #[tokio::test]
    async fn insufficient_credits_blocks_generation_before_any_charge() {
        let (base, paths, shutdown, handle) = spawn_fixture(20.0, 19.999);
        let settings = fixture_settings(base);
        let out =
            std::env::temp_dir().join(format!("soleflow-image-poor-{}.png", std::process::id()));
        let error = generate(&Client::new(), &settings, &test_request(out.clone()))
            .await
            .unwrap_err()
            .to_string();
        shutdown.store(true, Ordering::SeqCst);
        let _ = handle.join();
        assert!(error.contains("insufficient credits"), "{error}");
        assert!(!out.exists());
        let paths = paths.lock().unwrap();
        assert!(!paths.iter().any(|p| p == "/images"), "{paths:?}");
    }

    #[test]
    fn estimate_matches_flux_variants_and_falls_back_to_upper_bound() {
        let lines = vec![
            json!({"billable":"output_image","cost_usd":0.0075,"variant":"low_1k"}),
            json!({"billable":"output_image","cost_usd":0.14,"variant":"high_4k"}),
        ];
        assert_eq!(
            estimate_cost(&lines, Some("low"), Some("1K"), 2),
            Some((0.015, false))
        );
        assert_eq!(estimate_cost(&lines, None, None, 1), Some((0.14, true)));
        let base = vec![json!({"billable":"output_image","cost_usd":0.007})];
        assert_eq!(estimate_cost(&base, None, None, 3), Some((0.021, false)));
        assert_eq!(estimate_cost(&[], None, None, 1), None);
    }

    #[test]
    fn starting_models_are_the_expected_four() {
        assert_eq!(
            IMAGE_MODELS,
            [
                "recraft/recraft-v4.1-flash-v2",
                "black-forest-labs/flux-3-1-image",
                "meta/muse-image",
                "krea/krea-2-medium-turbo",
            ]
        );
        assert!(IMAGE_MODELS.contains(&DEFAULT_IMAGE_MODEL));
    }

    #[test]
    fn cli_image_command_parses_model_flag() {
        match Cli::try_parse_from([
            "soleflow",
            "image",
            "a cozy room",
            "--image-model",
            "meta/muse-image",
            "--n",
            "2",
            "--yes",
        ])
        .unwrap()
        .command
        {
            Some(CliCommand::Image(args)) => {
                assert_eq!(args.model.as_deref(), Some("meta/muse-image"));
                assert_eq!(args.n, 2);
                assert!(args.yes);
            }
            _ => panic!("expected image subcommand"),
        }
        match Cli::try_parse_from([
            "soleflow",
            "prompt",
            "a cozy room",
            "--generate-image",
            "--image-model",
            "krea/krea-2-medium-turbo",
        ])
        .unwrap()
        .command
        {
            Some(CliCommand::Prompt(args)) => {
                assert!(args.generate_image);
                assert_eq!(
                    args.image_model.as_deref(),
                    Some("krea/krea-2-medium-turbo")
                );
            }
            _ => panic!("expected prompt subcommand"),
        }
    }
}
