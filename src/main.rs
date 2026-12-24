use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use clap::{Args, Parser, Subcommand, ValueEnum};
use reqwest::{Client, RequestBuilder, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};
use std::time::Duration;
mod catalog;
mod image;
mod interactive;
mod ollama;
mod prompt_styles;
mod review;
mod terminal_ui;
mod transport;

const OPENROUTER_URL: &str = "https://openrouter.ai/api/v1";
const OLLAMA_URL: &str = "http://localhost:11434/v1";
const TOOL_MAX_ROUNDS: usize = 8;
const TOOL_OUTPUT_LIMIT: usize = 20_000;
const FILE_READ_LIMIT: u64 = 64 * 1024;
const FILE_WRITE_LIMIT: usize = 1024 * 1024;

const PROMPT_ARCHITECT: &str = r#"You are a master-level prompt architect specializing in image prompts for Google Gemini / Nano Banana. Convert the user's description, concept, and optional reference image into exactly one polished image-generation prompt. Analyze the input internally and choose the foot details and camera angle that best fit it. Output only the final prompt, with no preface, analysis, headings, or alternatives.

All depicted people must be clearly adult women, age 25 or older. Keep the image sensual and feet-focused, with no ambiguity about adulthood. Adapt the main emphasis to the input: soles, painted nails, arches, tops of the feet, toe shape, or a side/three-quarter view showing more than one feature. Keep the rest of the figure attractive but secondary. Clothing frames or contrasts with the bare feet without competing with them. The scene is intimate or cozy, with natural or warm cinematic light. Do not introduce details that conflict with the user's concept or reference.

Use flowing narrative paragraphs and this structure:

Semi-realistic photorealistic anime illustration, soft realistic skin texture with subtle subsurface scattering, natural detailed lighting and shadows, finely detailed hair strands, realistic fabric texture and folds, combined with classic anime facial features, high-detail polished rendering.

A clearly adult woman whose bare feet are the clear focal point of the composition. Describe the specific pose and camera angle that best highlights the intended foot focus. Render the feet with high tactile detail, emphasizing the most relevant features such as glossy painted toenails catching the light, soft plump soles and natural wrinkles, elegant toe shape, smooth tops of the feet, high arches, or thick pads.

Briefly describe the rest of the adult woman's body, outfit, expression, and hair, keeping them supportive rather than dominant. Use a soft, intimate, or gently teasing expression, large sparkling anime eyes, and long flowing detailed hair when these fit the concept.

Describe a simple, intimate, or cozy setting that matches the mood. Use soft natural or warm cinematic lighting to enhance the chosen foot details, with realistic shadows, gentle highlights, and a high-detail photorealistic anime atmosphere.

End with a concise quality reinforcement in the hybrid style, naming the selected foot focus. Do not include an extra title or any text outside the prompt."#;

const CHAT_SYSTEM: &str = r#"You are Soleflow, a focused creative assistant for adult foot-focused image prompts and content workflow assets. All depicted people must be clearly adults age 25 or older. Help create polished, sensual adult visual concepts centered on feet. When asked for an image prompt, return one finished prompt using the semi-realistic photorealistic anime style and keep the feet as the visual focus. Use workspace tools to inspect local reference notes or save an artifact when the user asks. Do not publish or post externally. Ask before every file write and shell command; the CLI enforces those approvals."#;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
enum Provider {
    Openrouter,
    Ollama,
}

impl Provider {
    fn as_str(self) -> &'static str {
        match self {
            Self::Openrouter => "openrouter",
            Self::Ollama => "ollama",
        }
    }

    fn default_base_url(self) -> &'static str {
        match self {
            Self::Openrouter => OPENROUTER_URL,
            Self::Ollama => OLLAMA_URL,
        }
    }
}

#[derive(Parser)]
#[command(
    name = "soleflow",
    version,
    about = "An AI harness for adult foot-focused image prompt workflows"
)]
struct Cli {
    /// Model provider (defaults to OpenRouter)
    #[arg(long, global = true, env = "SOLEFLOW_PROVIDER", value_enum)]
    provider: Option<Provider>,

    /// Model ID; defaults to OpenRouter's free-model router
    #[arg(long, global = true, env = "SOLEFLOW_MODEL")]
    model: Option<String>,

    /// OpenAI-compatible API base URL
    #[arg(long, global = true, env = "SOLEFLOW_BASE_URL")]
    base_url: Option<String>,

    /// Emit JSON for prompt, models, doctor, and image commands
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Option<CliCommand>,
}

#[derive(Subcommand)]
enum CliCommand {
    /// Start an interactive agent session
    Chat(ChatArgs),
    /// Turn a concept or reference image into exactly one image prompt
    Prompt(PromptArgs),
    /// Generate an image with a paid OpenRouter image model (checks credits and asks to confirm)
    Image(ImageArgs),
    /// List available models (free models only by default)
    Models(ModelsArgs),
    /// Download an Ollama library model or Hugging Face GGUF via Ollama
    Pull { model: String },
    /// Check provider configuration and connectivity
    Doctor,
    /// Create the default user config file
    Init,
}

#[derive(Args)]
struct ChatArgs {
    /// Workspace visible to file tools (defaults to the current directory)
    #[arg(long, default_value = ".")]
    workspace: PathBuf,

    /// Enable the shell tool; every command still requires confirmation
    #[arg(long)]
    allow_shell: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Focus {
    Auto,
    Soles,
    Nails,
    Arches,
    Tops,
    Side,
}

impl Focus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Soles => "soles",
            Self::Nails => "painted nails",
            Self::Arches => "arches",
            Self::Tops => "tops of the feet",
            Self::Side => "side or three-quarter view showing both the arch and the nails",
        }
    }
}

#[derive(Args)]
struct PromptArgs {
    /// User concept or scene description
    concept: String,

    /// Optional reference image (JPEG, PNG, WebP, or GIF)
    #[arg(long)]
    image: Option<PathBuf>,

    /// Override the foot detail to emphasize
    #[arg(long, value_enum, default_value = "auto")]
    focus: Focus,

    /// Save the generated prompt to a file
    #[arg(long)]
    out: Option<PathBuf>,

    /// Prompt style: soleflow (foot-focused), anime-plus, or unreal-plus
    #[arg(long, value_enum, default_value = "soleflow")]
    style: prompt_styles::PromptStyle,

    /// Also generate an image from the finished prompt (paid; asks to confirm)
    #[arg(long)]
    generate_image: bool,

    /// Image model for --generate-image
    #[arg(long = "image-model")]
    image_model: Option<String>,

    /// Output file or directory for the --generate-image result
    #[arg(long = "image-out")]
    image_out: Option<PathBuf>,

    /// Skip the confirmation for --generate-image (--json requires this)
    #[arg(long)]
    yes: bool,
}

#[derive(Args)]
struct ImageArgs {
    /// Image prompt text
    prompt: String,

    /// OpenRouter image model ID (defaults to recraft/recraft-v4.1-flash-v2, or --model)
    #[arg(long = "image-model")]
    model: Option<String>,

    /// Number of images (subject to the model's per-request maximum)
    #[arg(long = "n", default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=10))]
    n: u32,

    /// Aspect ratio, e.g. 1:1, 3:2, 16:9 (validated against the model)
    #[arg(long)]
    aspect_ratio: Option<String>,

    /// Resolution tier, e.g. 1K or 2K (validated against the model)
    #[arg(long)]
    resolution: Option<String>,

    /// Rendering quality, e.g. low or high (validated against the model)
    #[arg(long)]
    quality: Option<String>,

    /// Output format: png, jpeg, or webp (validated against the model)
    #[arg(long)]
    output_format: Option<String>,

    /// Output file (single image) or directory; defaults to the current directory
    #[arg(long)]
    out: Option<PathBuf>,

    /// Skip the cost confirmation prompt (credits are still checked first)
    #[arg(long)]
    yes: bool,
}

#[derive(Args)]
struct ModelsArgs {
    /// Include paid OpenRouter models as well
    #[arg(long)]
    all: bool,
    /// Filter by the model's verified workflow capabilities
    #[arg(long, value_enum)]
    workflow: Option<catalog::Workflow>,
    /// Select one verified free candidate for the requested workflow
    #[arg(long, requires = "workflow")]
    select: bool,
    /// Save discovery evidence and the inventory as JSON
    #[arg(long)]
    out: Option<PathBuf>,
    /// Search public Hugging Face GGUF repositories (Ollama provider only)
    #[arg(long)]
    hf_search: Option<String>,
    /// Maximum Hugging Face search results
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..=100))]
    limit: u32,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Config {
    provider: Option<Provider>,
    model: Option<String>,
    base_url: Option<String>,
}

#[derive(Clone)]
struct Settings {
    provider: Provider,
    model: Option<String>,
    base_url: String,
    api_key: Option<String>,
    config_file: PathBuf,
}

#[derive(Serialize)]
struct ModelInfo {
    id: String,
    name: String,
    free: bool,
}

#[derive(Serialize)]
struct DoctorReport {
    status: &'static str,
    provider: String,
    model: Option<String>,
    endpoint: String,
    config_file: String,
    api_key_available: Option<bool>,
    reachable: bool,
    available_models: Option<usize>,
    summary: String,
    next_actions: Vec<String>,
}

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("soleflow: {error:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let Cli {
        provider,
        model,
        base_url,
        json: as_json,
        command,
    } = Cli::parse();
    match command.unwrap_or(CliCommand::Chat(ChatArgs {
        workspace: PathBuf::from("."),
        allow_shell: false,
    })) {
        CliCommand::Init => init_config(),
        command => {
            let settings = load_settings(provider, model, base_url)?;
            let client = Client::builder()
                .user_agent(concat!("soleflow/", env!("CARGO_PKG_VERSION")))
                .connect_timeout(Duration::from_secs(15))
                .timeout(Duration::from_secs(120))
                .build()
                .context("could not initialize HTTP client")?;
            match command {
                CliCommand::Prompt(args) => prompt_command(&client, &settings, args, as_json).await,
                CliCommand::Image(args) => image::run(&client, &settings, args, as_json).await,
                CliCommand::Models(args) => models_command(&client, &settings, args, as_json).await,
                CliCommand::Doctor => doctor_command(&client, &settings, as_json).await,
                CliCommand::Chat(args) => chat_command(&client, &settings, args).await,
                CliCommand::Pull { model } => {
                    ollama::pull(&client, &settings, &model, as_json).await
                }
                CliCommand::Init => unreachable!(),
            }
        }
    }
}

fn config_path() -> Result<PathBuf> {
    let root = dirs::config_dir().context("could not find the OS config directory")?;
    Ok(root.join("soleflow").join("config.toml"))
}

fn init_config() -> Result<()> {
    let path = config_path()?;
    if path.exists() {
        println!("Config already exists: {}", path.display());
        return Ok(());
    }
    let parent = path.parent().context("config path has no parent")?;
    fs::create_dir_all(parent).with_context(|| format!("could not create {}", parent.display()))?;
    let contents = "provider = \"openrouter\"\nmodel = \"openrouter/free\"\n";
    fs::write(&path, contents).with_context(|| format!("could not write {}", path.display()))?;
    println!("Created {}", path.display());
    println!("Set OPENROUTER_API_KEY before using OpenRouter, or edit provider/model for Ollama.");
    Ok(())
}

fn load_settings(
    provider_override: Option<Provider>,
    model_override: Option<String>,
    base_url_override: Option<String>,
) -> Result<Settings> {
    let path = config_path()?;
    let config = if path.exists() {
        let text = fs::read_to_string(&path)
            .with_context(|| format!("could not read {}", path.display()))?;
        toml::from_str::<Config>(&text)
            .with_context(|| format!("invalid config file {}", path.display()))?
    } else {
        Config::default()
    };
    let provider = provider_override
        .or(config.provider)
        .unwrap_or(Provider::Openrouter);
    let same_provider = config
        .provider
        .is_none_or(|configured| configured == provider);
    let model = model_override
        .or(if same_provider { config.model } else { None })
        .or_else(|| {
            if provider == Provider::Openrouter {
                Some("openrouter/free".to_owned())
            } else {
                None
            }
        });
    let base_url = base_url_override
        .or(if same_provider { config.base_url } else { None })
        .unwrap_or_else(|| provider.default_base_url().to_owned());
    let base_url = base_url.trim_end_matches('/').to_owned();
    let api_key = if provider == Provider::Openrouter {
        std::env::var("OPENROUTER_API_KEY")
            .ok()
            .filter(|s| !s.trim().is_empty())
    } else {
        None
    };
    Ok(Settings {
        provider,
        model,
        base_url,
        api_key,
        config_file: path,
    })
}

fn require_api_key(settings: &Settings) -> Result<&str> {
    settings
        .api_key
        .as_deref()
        .context("OPENROUTER_API_KEY is not set; add it to the environment and retry")
}

fn authorized_request(settings: &Settings, request: RequestBuilder) -> Result<RequestBuilder> {
    Ok(match settings.provider {
        Provider::Openrouter => request
            .bearer_auth(require_api_key(settings)?)
            .header("X-Title", "Soleflow"),
        Provider::Ollama => request,
    })
}

async fn checked_response(response: Response, key: Option<&str>) -> Result<Value> {
    let status = response.status();
    let body = response
        .text()
        .await
        .context("could not read provider response")?;
    if !status.is_success() {
        let safe_body = key
            .map(|secret| body.replace(secret, "[redacted]"))
            .unwrap_or(body.clone());
        let detail: String = safe_body.chars().take(1200).collect();
        bail!("provider returned HTTP {status}: {detail}");
    }
    serde_json::from_str(&body).context("provider returned invalid JSON")
}

async fn get_models(client: &Client, settings: &Settings) -> Result<Vec<ModelInfo>> {
    let url = format!("{}/models", settings.base_url);
    let request = authorized_request(settings, client.get(url))?;
    let response = request
        .send()
        .await
        .context("could not reach model provider")?;
    let value = checked_response(response, settings.api_key.as_deref()).await?;
    let data = value
        .get("data")
        .and_then(Value::as_array)
        .context("provider model response did not contain a data array")?;
    let mut models: Vec<ModelInfo> = data
        .iter()
        .filter_map(|item| {
            let id = item.get("id")?.as_str()?.to_owned();
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(&id)
                .to_owned();
            let free = if settings.provider == Provider::Ollama {
                true
            } else {
                is_free_model(item, &id)
            };
            Some(ModelInfo { id, name, free })
        })
        .collect();
    if settings.provider == Provider::Openrouter {
        models.push(ModelInfo {
            id: "openrouter/free".to_owned(),
            name: "OpenRouter free-model router".to_owned(),
            free: true,
        });
    }
    models.sort_by(|a, b| a.id.cmp(&b.id));
    models.dedup_by(|a, b| a.id == b.id);
    Ok(models)
}

fn is_free_model(item: &Value, id: &str) -> bool {
    if id.ends_with(":free") {
        return true;
    }
    let price = |field: &str| {
        item.get("pricing")
            .and_then(|p| p.get(field))
            .and_then(|v| {
                v.as_str()
                    .and_then(|s| s.parse::<f64>().ok())
                    .or_else(|| v.as_f64())
            })
    };
    matches!((price("prompt"), price("completion")), (Some(input), Some(output)) if input == 0.0 && output == 0.0)
}

async fn resolved_model(client: &Client, settings: &Settings) -> Result<String> {
    if let Some(model) = &settings.model {
        return Ok(model.clone());
    }
    if settings.provider == Provider::Ollama {
        return ollama::default_text_model(client, settings).await;
    }
    Ok("openrouter/free".to_owned())
}

async fn models_command(
    client: &Client,
    settings: &Settings,
    args: ModelsArgs,
    as_json: bool,
) -> Result<()> {
    if settings.provider == Provider::Openrouter {
        if args.hf_search.is_some() {
            bail!("--hf-search requires --provider ollama");
        }
        return catalog::run(client, settings, args, as_json).await;
    }
    ollama::run(client, settings, args, as_json).await
}

async fn doctor_command(client: &Client, settings: &Settings, as_json: bool) -> Result<()> {
    let mut report = DoctorReport {
        status: "warning",
        provider: settings.provider.as_str().to_owned(),
        model: settings.model.clone(),
        endpoint: settings.base_url.clone(),
        config_file: settings.config_file.display().to_string(),
        api_key_available: (settings.provider == Provider::Openrouter)
            .then_some(settings.api_key.is_some()),
        reachable: false,
        available_models: None,
        summary: String::new(),
        next_actions: Vec::new(),
    };
    if settings.provider == Provider::Openrouter && settings.api_key.is_none() {
        report.summary = "OpenRouter API key is missing".to_owned();
        report
            .next_actions
            .push("Set OPENROUTER_API_KEY in your shell environment".to_owned());
    } else {
        match get_models(client, settings).await {
            Ok(models) => {
                report.status = "success";
                report.reachable = true;
                report.available_models = Some(models.len());
                report.summary = format!(
                    "Connected to {}; {} model entries available",
                    settings.provider.as_str(),
                    models.len()
                );
                if settings.provider == Provider::Ollama && models.is_empty() {
                    report.status = "warning";
                    report.summary = "Connected to Ollama, but no models are installed".to_owned();
                    report
                        .next_actions
                        .push("Install a model with `ollama pull <model>`".to_owned());
                }
            }
            Err(error) => {
                report.summary = format!("Provider check failed: {error:#}");
                report.next_actions.push(
                    "Check the endpoint, network connection, API key, and provider status"
                        .to_owned(),
                );
            }
        }
    }
    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("{}: {}", report.status, report.summary);
        println!("provider: {}", report.provider);
        println!(
            "model: {}",
            report
                .model
                .as_deref()
                .unwrap_or("first installed Ollama model")
        );
        println!("endpoint: {}", report.endpoint);
        match report.api_key_available {
            Some(available) => println!("OpenRouter key available: {available}"),
            None => println!("authentication: not required for this provider"),
        }
        println!("config: {}", report.config_file);
        for action in report.next_actions {
            println!("next: {action}");
        }
    }
    Ok(())
}

async fn prompt_command(
    client: &Client,
    settings: &Settings,
    args: PromptArgs,
    as_json: bool,
) -> Result<()> {
    if !args.style.applies_foot_focus() && !matches!(args.focus, Focus::Auto) {
        bail!(
            "--focus applies only to the default soleflow style; omit it for --style {}",
            args.style.as_str()
        );
    }
    if args.generate_image {
        if settings.provider != Provider::Openrouter {
            bail!("--generate-image requires the OpenRouter provider; use --provider openrouter");
        }
        if as_json && !args.yes {
            bail!("--json with --generate-image requires --yes to confirm the paid generation");
        }
    }
    let model = resolved_model(client, settings).await?;
    let content = make_prompt_input(&args)?;
    let messages = vec![
        json!({"role":"system", "content": args.style.system_prompt()}),
        json!({"role":"user", "content": content}),
    ];
    let response = complete(client, settings, &model, &messages, None).await?;
    let prompt = response_text(&response)?;
    let prompt = prompt.trim();
    if prompt.is_empty() {
        let served_model = response
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(&model);
        if let Some(refusal) = response
            .pointer("/choices/0/message/refusal")
            .and_then(Value::as_str)
        {
            bail!("model {served_model} declined the request: {refusal}");
        }
        let finish_reason = response
            .pointer("/choices/0/finish_reason")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        bail!(
            "model {served_model} returned no prompt text (finish reason: {finish_reason}); retry or select another model with --model"
        );
    }
    let served_model = response
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or(&model);
    // JSON mode generates quietly first so the single JSON object below
    // can embed the image report; text mode generates after the prompt
    // has been shown, further down.
    let image_report = if args.generate_image && as_json {
        Some(
            image::generate(
                client,
                settings,
                &image::ImageRequest {
                    model: args.image_model.clone(),
                    prompt: prompt.to_owned(),
                    n: 1,
                    aspect_ratio: None,
                    resolution: None,
                    quality: None,
                    output_format: None,
                    out: args.image_out.clone(),
                    yes: args.yes,
                    quiet: true,
                },
            )
            .await?,
        )
    } else {
        None
    };
    if let Some(path) = args.out {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
        }
        fs::write(&path, prompt).with_context(|| format!("could not write {}", path.display()))?;
        if as_json {
            let mut output = json!({
                "status": "success",
                "provider": settings.provider.as_str(),
                "model": served_model,
                "prompt": prompt,
                "out": path,
            });
            if let Some(report) = &image_report {
                output["image"] = serde_json::to_value(report)?;
            }
            println!("{}", serde_json::to_string_pretty(&output)?);
        } else {
            println!("{}", path.display());
        }
    } else if as_json {
        let mut output = json!({
            "status": "success",
            "provider": settings.provider.as_str(),
            "model": served_model,
            "prompt": prompt,
        });
        if let Some(report) = &image_report {
            output["image"] = serde_json::to_value(report)?;
        }
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!("{prompt}");
    }
    if args.generate_image && !as_json {
        image::generate(
            client,
            settings,
            &image::ImageRequest {
                model: args.image_model.clone(),
                prompt: prompt.to_owned(),
                n: 1,
                aspect_ratio: None,
                resolution: None,
                quality: None,
                output_format: None,
                out: args.image_out.clone(),
                yes: args.yes,
                quiet: false,
            },
        )
        .await?;
    }
    Ok(())
}

fn make_prompt_input(args: &PromptArgs) -> Result<Value> {
    let mut instruction = format!("Concept: {}", args.concept);
    if args.style.applies_foot_focus() {
        if !matches!(args.focus, Focus::Auto) {
            instruction.push_str(&format!(
                "\nRequired strongest foot focus: {}.",
                args.focus.as_str()
            ));
        } else {
            instruction.push_str(
                "\nSelect the strongest foot focus from the concept and reference image.",
            );
        }
    }
    if let Some(path) = &args.image {
        let bytes = fs::read(path)
            .with_context(|| format!("could not read reference image {}", path.display()))?;
        if bytes.len() > 20 * 1024 * 1024 {
            bail!("reference image exceeds the 20 MiB inline-image limit");
        }
        let mime = image_mime(path)?;
        let data_url = format!("data:{mime};base64,{}", STANDARD.encode(bytes));
        Ok(json!([
            {"type":"text", "text":instruction},
            {"type":"image_url", "image_url":{"url":data_url, "detail":"auto"}}
        ]))
    } else {
        Ok(Value::String(instruction))
    }
}

fn image_mime(path: &Path) -> Result<&'static str> {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "jpg" | "jpeg" => Ok("image/jpeg"),
        "png" => Ok("image/png"),
        "webp" => Ok("image/webp"),
        "gif" => Ok("image/gif"),
        _ => bail!("unsupported image format; use JPEG, PNG, WebP, or GIF"),
    }
}

async fn complete(
    client: &Client,
    settings: &Settings,
    model: &str,
    messages: &[Value],
    with_tools: Option<bool>,
) -> Result<Value> {
    complete_live(client, settings, model, messages, with_tools, false).await
}

async fn complete_live(
    client: &Client,
    settings: &Settings,
    model: &str,
    messages: &[Value],
    with_tools: Option<bool>,
    display: bool,
) -> Result<Value> {
    let mut body = json!({"model": model, "messages": messages});
    if settings.provider == Provider::Openrouter {
        catalog::verify_text_model(client, settings, model).await?;
        body["provider"] = json!({"max_price":{"prompt":0,"completion":0}});
    }
    if let Some(allow_shell) = with_tools {
        body["tools"] = tool_definitions(allow_shell);
        body["tool_choice"] = json!("auto");
    }
    transport::chat(
        client,
        settings,
        &body,
        display,
        transport::Policy::default(),
    )
    .await
}

fn response_message(response: &Value) -> Result<Value> {
    response
        .pointer("/choices/0/message")
        .cloned()
        .context("provider response did not contain choices[0].message")
}

fn response_text(response: &Value) -> Result<String> {
    let message = response_message(response)?;
    let content = message
        .get("content")
        .context("model response has no content")?;
    match content {
        Value::String(text) => Ok(text.clone()),
        Value::Array(parts) => {
            let joined = parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("");
            Ok(joined)
        }
        Value::Null => Ok(String::new()),
        _ => bail!("model response content has an unsupported shape"),
    }
}

async fn chat_command(client: &Client, settings: &Settings, args: ChatArgs) -> Result<()> {
    interactive::run(client, settings.clone(), args).await
}

async fn agent_turn(
    client: &Client,
    settings: &Settings,
    model: &str,
    workspace: &Path,
    allow_shell: bool,
    messages: &mut Vec<Value>,
) -> Result<()> {
    for _ in 0..TOOL_MAX_ROUNDS {
        let response =
            complete_live(client, settings, model, messages, Some(allow_shell), true).await?;
        let message = response_message(&response)?;
        let tool_calls = message
            .get("tool_calls")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        messages.push(message.clone());
        if tool_calls.is_empty() {
            let text = response_text(&response)?;
            if !text.trim().is_empty() && response["_soleflow_streamed"] != true {
                println!("\nSoleflow> {}", text.trim());
            }
            return Ok(());
        }
        for call in tool_calls {
            let call_id = call
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("missing-call-id");
            let function = call.get("function").context("tool call missing function")?;
            let name = function.get("name").and_then(Value::as_str).unwrap_or("");
            let arguments = parse_tool_arguments(function.get("arguments"))?;
            let result = execute_tool(name, &arguments, workspace, allow_shell)?;
            let result_text = serde_json::to_string(&result)?;
            messages.push(json!({
                "role":"tool",
                "tool_call_id":call_id,
                "content":result_text,
            }));
        }
    }
    println!(
        "\nSoleflow> Stopped after {TOOL_MAX_ROUNDS} tool rounds. Ask a follow-up to continue."
    );
    Ok(())
}

fn parse_tool_arguments(value: Option<&Value>) -> Result<Value> {
    match value {
        Some(Value::String(text)) => {
            serde_json::from_str(text).context("model returned invalid tool arguments")
        }
        Some(Value::Object(_)) => Ok(value.cloned().unwrap_or(Value::Null)),
        Some(Value::Null) | None => Ok(json!({})),
        _ => bail!("model returned tool arguments in an unsupported shape"),
    }
}

fn tool_definitions(allow_shell: bool) -> Value {
    let mut tools = vec![
        json!({
            "type":"function",
            "function":{
                "name":"list_files",
                "description":"List entries in one workspace directory. Does not recurse.",
                "parameters":{"type":"object","properties":{"path":{"type":"string","description":"Workspace-relative directory; use . for the workspace root"}},"required":["path"],"additionalProperties":false}
            }
        }),
        json!({
            "type":"function",
            "function":{
                "name":"read_file",
                "description":"Read a UTF-8 text file within the workspace, up to 64 KiB.",
                "parameters":{"type":"object","properties":{"path":{"type":"string","description":"Workspace-relative file path"}},"required":["path"],"additionalProperties":false}
            }
        }),
        json!({
            "type":"function",
            "function":{
                "name":"write_file",
                "description":"Write a UTF-8 text file within the workspace. The user must approve each write.",
                "parameters":{"type":"object","properties":{"path":{"type":"string","description":"Workspace-relative output file path; parent directory must exist"},"content":{"type":"string","description":"Full file contents"}},"required":["path","content"],"additionalProperties":false}
            }
        }),
    ];
    if allow_shell {
        tools.push(json!({
            "type":"function",
            "function":{
                "name":"run_command",
                "description":"Run a shell command in the workspace. Each command requires explicit user approval.",
                "parameters":{"type":"object","properties":{"command":{"type":"string","description":"Command to execute"}},"required":["command"],"additionalProperties":false}
            }
        }));
    }
    Value::Array(tools)
}

#[derive(Serialize)]
struct ToolResult {
    status: &'static str,
    summary: String,
    next_actions: Vec<String>,
    artifacts: Vec<String>,
}

impl ToolResult {
    fn success(summary: impl Into<String>, artifacts: Vec<String>) -> Self {
        Self {
            status: "success",
            summary: summary.into(),
            next_actions: Vec::new(),
            artifacts,
        }
    }

    fn warning(summary: impl Into<String>, next_actions: Vec<String>) -> Self {
        Self {
            status: "warning",
            summary: summary.into(),
            next_actions,
            artifacts: Vec::new(),
        }
    }

    fn error(summary: impl Into<String>, next_actions: Vec<String>) -> Self {
        Self {
            status: "error",
            summary: summary.into(),
            next_actions,
            artifacts: Vec::new(),
        }
    }
}

fn execute_tool(name: &str, args: &Value, workspace: &Path, allow_shell: bool) -> Result<Value> {
    let result = match name {
        "list_files" => list_files(args, workspace),
        "read_file" => read_file(args, workspace),
        "write_file" => write_file(args, workspace),
        "run_command" if allow_shell => run_command(args, workspace),
        "run_command" => ToolResult::warning(
            "shell tool is disabled for this session",
            vec!["Restart chat with --allow-shell if shell access is needed".to_owned()],
        ),
        _ => ToolResult::error(
            format!("unknown tool: {name}"),
            vec!["Use one of the declared tools".to_owned()],
        ),
    };
    Ok(serde_json::to_value(result)?)
}

fn list_files(args: &Value, workspace: &Path) -> ToolResult {
    let relative = args.get("path").and_then(Value::as_str).unwrap_or(".");
    match safe_existing_path(workspace, relative) {
        Ok(path) if path.is_dir() => {
            let entries = match fs::read_dir(&path) {
                Ok(entries) => entries,
                Err(error) => {
                    return ToolResult::error(
                        format!("could not list directory: {error}"),
                        vec!["Check directory permissions and retry".to_owned()],
                    );
                }
            };
            let mut items = Vec::new();
            for entry in entries.flatten().take(100) {
                let kind = if entry.path().is_dir() { "dir" } else { "file" };
                let label = entry.file_name().to_string_lossy().into_owned();
                items.push(format!("[{kind}] {label}"));
            }
            items.sort();
            ToolResult::success(
                format!("Directory entries:\n{}", items.join("\n")),
                Vec::new(),
            )
        }
        Ok(_) => ToolResult::error(
            "requested path is not a directory",
            vec!["Pass a workspace-relative directory path".to_owned()],
        ),
        Err(error) => ToolResult::error(
            format!("could not access path: {error:#}"),
            vec!["Use a path inside the selected workspace".to_owned()],
        ),
    }
}

fn read_file(args: &Value, workspace: &Path) -> ToolResult {
    let Some(relative) = args.get("path").and_then(Value::as_str) else {
        return ToolResult::error(
            "missing path",
            vec!["Pass a workspace-relative file path".to_owned()],
        );
    };
    match safe_existing_path(workspace, relative) {
        Ok(path) => {
            let metadata = match fs::metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) => {
                    return ToolResult::error(
                        format!("could not inspect file: {error}"),
                        vec!["Check the file path and retry".to_owned()],
                    );
                }
            };
            if metadata.len() > FILE_READ_LIMIT {
                return ToolResult::warning(
                    "file is larger than the 64 KiB read limit",
                    vec!["Use a smaller text file or split it into sections".to_owned()],
                );
            }
            match fs::read_to_string(&path) {
                Ok(text) => ToolResult::success(
                    format!("File contents:\n{text}"),
                    vec![relative.to_owned()],
                ),
                Err(error) => ToolResult::error(
                    format!("could not read UTF-8 text: {error}"),
                    vec!["Use a text file encoded as UTF-8".to_owned()],
                ),
            }
        }
        Err(error) => ToolResult::error(
            format!("could not access file: {error:#}"),
            vec!["Use an existing file inside the selected workspace".to_owned()],
        ),
    }
}

fn write_file(args: &Value, workspace: &Path) -> ToolResult {
    let Some(relative) = args.get("path").and_then(Value::as_str) else {
        return ToolResult::error(
            "missing path",
            vec!["Pass a workspace-relative file path".to_owned()],
        );
    };
    let Some(content) = args.get("content").and_then(Value::as_str) else {
        return ToolResult::error(
            "missing content",
            vec!["Pass the complete text content to write".to_owned()],
        );
    };
    if content.len() > FILE_WRITE_LIMIT {
        return ToolResult::warning(
            "file content exceeds the 1 MiB write limit",
            vec!["Split the output into smaller files".to_owned()],
        );
    }
    let target = match safe_write_path(workspace, relative) {
        Ok(path) => path,
        Err(error) => {
            return ToolResult::error(
                format!("unsafe output path: {error:#}"),
                vec!["Use a workspace-relative path whose parent directory exists".to_owned()],
            );
        }
    };
    let verb = if target.exists() {
        "overwrite"
    } else {
        "write"
    };
    if !confirm(&format!(
        "Allow the agent to {verb} {} ({} bytes)? [y/N] ",
        target.display(),
        content.len()
    )) {
        return ToolResult::warning(
            "user declined the file write",
            vec!["Ask the user for another output path or return the content in chat".to_owned()],
        );
    }
    match fs::write(&target, content) {
        Ok(()) => ToolResult::success(
            format!("Wrote {} bytes to {}", content.len(), target.display()),
            vec![relative.to_owned()],
        ),
        Err(error) => ToolResult::error(
            format!("write failed: {error}"),
            vec!["Check filesystem permissions and retry".to_owned()],
        ),
    }
}

fn run_command(args: &Value, workspace: &Path) -> ToolResult {
    let Some(command_text) = args.get("command").and_then(Value::as_str) else {
        return ToolResult::error("missing command", vec!["Pass a command string".to_owned()]);
    };
    if !confirm(&format!(
        "Allow the agent to run this command in {}?\n{}\n[y/N] ",
        workspace.display(),
        command_text
    )) {
        return ToolResult::warning(
            "user declined the shell command",
            vec!["Continue with file tools or ask the user how to proceed".to_owned()],
        );
    }
    let mut process = if cfg!(windows) {
        let mut command = ProcessCommand::new("powershell.exe");
        command.args(["-NoProfile", "-NonInteractive", "-Command", command_text]);
        command
    } else {
        let mut command = ProcessCommand::new("sh");
        command.args(["-lc", command_text]);
        command
    };
    let output = match process.current_dir(workspace).stdin(Stdio::null()).output() {
        Ok(output) => output,
        Err(error) => {
            return ToolResult::error(
                format!("could not start shell: {error}"),
                vec!["Check that the shell is installed".to_owned()],
            );
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!(
        "{}{}",
        stdout,
        if stderr.is_empty() {
            String::new()
        } else {
            format!("\n[stderr]\n{stderr}")
        }
    );
    let truncated = truncate(&combined, TOOL_OUTPUT_LIMIT);
    let code = output.status.code().unwrap_or(-1);
    let status = if output.status.success() {
        "success"
    } else {
        "warning"
    };
    let summary = format!("Command exited with code {code}. Output:\n{truncated}");
    ToolResult {
        status,
        summary,
        next_actions: Vec::new(),
        artifacts: Vec::new(),
    }
}

fn safe_relative(path: &str) -> Result<PathBuf> {
    let candidate = Path::new(path);
    if candidate.is_absolute()
        || candidate.components().any(|part| {
            matches!(
                part,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        bail!("absolute paths and parent-directory segments are not allowed");
    }
    Ok(candidate.to_path_buf())
}

fn safe_existing_path(workspace: &Path, relative: &str) -> Result<PathBuf> {
    let relative = safe_relative(relative)?;
    let path = workspace
        .join(relative)
        .canonicalize()
        .context("path does not exist")?;
    if !path.starts_with(workspace) {
        bail!("path resolves outside the workspace");
    }
    Ok(path)
}

fn safe_write_path(workspace: &Path, relative: &str) -> Result<PathBuf> {
    let relative = safe_relative(relative)?;
    let file_name = relative
        .file_name()
        .context("output path must include a filename")?;
    let parent_relative = relative.parent().unwrap_or_else(|| Path::new("."));
    let parent = workspace
        .join(parent_relative)
        .canonicalize()
        .context("parent directory must already exist")?;
    if !parent.starts_with(workspace) {
        bail!("parent directory resolves outside the workspace");
    }
    let target = parent.join(file_name);
    if target.exists() {
        let canonical = target
            .canonicalize()
            .context("could not resolve existing output")?;
        if !canonical.starts_with(workspace) {
            bail!("existing output resolves outside the workspace");
        }
    }
    Ok(target)
}

fn confirm(question: &str) -> bool {
    print!("{question}");
    let _ = io::stdout().flush();
    let mut answer = String::new();
    if io::stdin().lock().read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn truncate(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let output: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{output}\n[output truncated]")
    } else {
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_workspace() -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before Unix epoch")
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("soleflow-test-{}-{stamp}", std::process::id()));
        fs::create_dir_all(&path).expect("create temporary workspace");
        path.canonicalize()
            .expect("canonicalize temporary workspace")
    }

    #[test]
    fn prompt_input_includes_explicit_focus() {
        let args = PromptArgs {
            concept: "Blue polish in warm window light".to_owned(),
            image: None,
            focus: Focus::Nails,
            out: None,
            style: prompt_styles::PromptStyle::Soleflow,
            generate_image: false,
            image_model: None,
            image_out: None,
            yes: false,
        };
        let input = make_prompt_input(&args).expect("build prompt input");
        let input = input.as_str().expect("text-only prompt input");
        assert!(input.contains("Blue polish in warm window light"));
        assert!(input.contains("Required strongest foot focus: painted nails"));
    }

    #[test]
    fn free_model_detection_accepts_free_ids_and_zero_pricing() {
        assert!(is_free_model(&Value::Null, "provider/model:free"));
        assert!(is_free_model(
            &json!({"pricing":{"prompt":"0", "completion":"0"}}),
            "provider/model"
        ));
        assert!(!is_free_model(
            &json!({"pricing":{"prompt":"0.01", "completion":"0.02"}}),
            "provider/model"
        ));
    }

    #[test]
    fn workspace_paths_allow_local_files_and_reject_parent_escape() {
        let workspace = temp_workspace();
        fs::write(workspace.join("notes.txt"), "reference notes").expect("write fixture");

        assert!(safe_existing_path(&workspace, "notes.txt").is_ok());
        assert!(safe_write_path(&workspace, "draft.txt").is_ok());
        assert!(safe_existing_path(&workspace, "../outside.txt").is_err());
        assert!(safe_write_path(&workspace, "../outside.txt").is_err());

        fs::remove_dir_all(workspace).expect("remove temporary workspace");
    }

    #[test]
    fn plus_styles_skip_foot_focus_instruction() {
        let args = PromptArgs {
            concept: "A cozy cabin".to_owned(),
            image: None,
            focus: Focus::Auto,
            out: None,
            style: prompt_styles::PromptStyle::UnrealPlus,
            generate_image: false,
            image_model: None,
            image_out: None,
            yes: false,
        };
        let input = make_prompt_input(&args).expect("build prompt input");
        let input = input.as_str().expect("text-only prompt input");
        assert_eq!(input, "Concept: A cozy cabin");
    }

    #[tokio::test]
    async fn foot_focus_is_rejected_for_plus_styles_before_any_request() {
        let args = PromptArgs {
            concept: "A cozy cabin".to_owned(),
            image: None,
            focus: Focus::Nails,
            out: None,
            style: prompt_styles::PromptStyle::AnimePlus,
            generate_image: false,
            image_model: None,
            image_out: None,
            yes: false,
        };
        let settings = Settings {
            provider: Provider::Openrouter,
            model: Some("openrouter/free".into()),
            base_url: OPENROUTER_URL.into(),
            api_key: Some("fixture".into()),
            config_file: PathBuf::new(),
        };
        let error = prompt_command(&Client::new(), &settings, args, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("--focus applies only"), "{error}");
    }

    #[test]
    fn image_mime_is_selected_from_supported_extension() {
        assert_eq!(image_mime(Path::new("reference.PNG")).unwrap(), "image/png");
        assert_eq!(
            image_mime(Path::new("reference.jpeg")).unwrap(),
            "image/jpeg"
        );
        assert!(image_mime(Path::new("reference.svg")).is_err());
    }
}
