use super::*;

const HELP: &str = "Commands:
  /menu                  Open the session menu
  /provider [name]        Choose OpenRouter or Ollama
  /models [workflow]     Browse and choose a verified model
  /model MODEL           Set an exact model ID (or auto)
  /hf [search terms]     Search Hugging Face GGUFs and optionally download
  /pull [model]          Download through Ollama, then choose it
  /workflow [mode]       chat, image-prompt, video-prompt, speech-script
  /style [name]          Prompt style: soleflow, anime-plus, unreal-plus
  /image <prompt>        Generate an image (paid; confirms cost first)
  /image-model [MODEL]   Show or set the image generation model
  /review                Review the latest generation (approve, revise, regenerate)
  /revise <feedback>     Update the latest generation from your feedback
  /approve               Approve the latest generation as final
  /paste                 Enter multiple lines, finish with /end
  /save [path]           Save the most recent assistant response
  /status                Show provider, model, mode, and workspace
  /retry                 Resend the last failed message
  Ctrl+C                 Cancel generation and return to the prompt
  /clear                 Start a fresh conversation
  /exit                  Leave the session

Type a message to begin. /help shows these commands again.";

fn line(prompt: &str) -> Result<Option<String>> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut text = String::new();
    if io::stdin().lock().read_line(&mut text)? == 0 {
        return Ok(None);
    }
    Ok(Some(text.trim().to_owned()))
}

fn system(mode: &str, style: prompt_styles::PromptStyle) -> String {
    match mode {
        "image-prompt" => style.system_prompt().to_owned(),
        "video-prompt" => format!(
            "{CHAT_SYSTEM}\nWrite one finished video-generation prompt. Describe composition, motion, camera movement, and lighting. All people are adults. Return the prompt only."
        ),
        "speech-script" => format!(
            "{CHAT_SYSTEM}\nWrite a natural voiceover script ready for text-to-speech. Return spoken words only."
        ),
        _ => CHAT_SYSTEM.to_owned(),
    }
}

fn set_provider(settings: &mut Settings, provider: Provider) {
    settings.provider = provider;
    settings.base_url = provider.default_base_url().to_owned();
    settings.model = if provider == Provider::Openrouter {
        Some("openrouter/free".into())
    } else {
        None
    };
    settings.api_key = if provider == Provider::Openrouter {
        std::env::var("OPENROUTER_API_KEY")
            .ok()
            .filter(|k| !k.is_empty())
    } else {
        None
    };
}

fn choose(count: usize) -> Result<Option<usize>> {
    let Some(answer) = line("Choose a number (Enter to return)> ")? else {
        return Ok(None);
    };
    if answer.is_empty() {
        return Ok(None);
    }
    let n = answer
        .parse::<usize>()
        .context("enter a number from the list")?;
    if n == 0 || n > count {
        bail!("number is outside the list");
    }
    Ok(Some(n - 1))
}

fn model_args(workflow: Option<catalog::Workflow>, hf: Option<String>) -> ModelsArgs {
    ModelsArgs {
        all: false,
        workflow,
        select: false,
        out: None,
        hf_search: hf,
        limit: 10,
    }
}

async fn browse(client: &Client, settings: &mut Settings, workflow: &str) -> Result<()> {
    let workflow = if workflow.is_empty() {
        catalog::Workflow::Agent
    } else {
        catalog::Workflow::from_str(workflow, true).map_err(anyhow::Error::msg)?
    };
    println!("Fetching model capabilities...");
    let args = model_args(Some(workflow), None);
    let report = if settings.provider == Provider::Ollama {
        ollama::discover(client, settings, &args).await?
    } else {
        catalog::discover(client, settings, &args).await?
    };
    println!(
        "Discovery: {}",
        report["status"].as_str().unwrap_or("unknown")
    );
    if let Some(errors) = report["failures"].as_array() {
        for error in errors {
            println!("Warning: {error}");
        }
    }
    let models = report["models"].as_array().context("missing model list")?;
    if models.is_empty() {
        println!("No matching models. Use /hf to find downloadable GGUFs, or /provider to switch.");
        return Ok(());
    }
    for (i, m) in models.iter().enumerate() {
        println!(
            "  {}. {}  [{}]",
            i + 1,
            m["id"].as_str().unwrap_or("?"),
            if m["free_verified"] == true || m["local_inference_verified"] == true {
                "verified"
            } else {
                "unverified"
            }
        );
    }
    let Some(index) = choose(models.len())? else {
        return Ok(());
    };
    let m = &models[index];
    if m["free_verified"] != true && m["local_inference_verified"] != true {
        bail!("that model has not been verified for free/local execution");
    }
    if !m["workflows"]
        .as_array()
        .is_some_and(|ws| ws.contains(&json!("text")))
    {
        bail!(
            "this model produces media; the interactive session currently runs text workflows and prepares media prompts"
        );
    }
    settings.model = Some(m["id"].as_str().context("missing model ID")?.into());
    println!("Model selected: {}", settings.model.as_deref().unwrap());
    Ok(())
}

async fn pull(client: &Client, settings: &mut Settings, model: &str) -> Result<()> {
    let mut local = settings.clone();
    if local.provider != Provider::Ollama {
        set_provider(&mut local, Provider::Ollama);
    }
    if !confirm(&format!(
        "Download {model} through Ollama? Model weights may be large. [y/N] "
    )) {
        return Ok(());
    }
    println!("Downloading {model}...");
    ollama::pull(client, &local, model, false).await?;
    local.model = Some(model.to_owned());
    *settings = local;
    Ok(())
}

async fn hf(client: &Client, settings: &mut Settings, query: &str) -> Result<()> {
    let mut local = settings.clone();
    if local.provider != Provider::Ollama {
        set_provider(&mut local, Provider::Ollama);
    }
    println!("Searching Hugging Face GGUF repositories...");
    let report =
        ollama::discover(client, &local, &model_args(None, Some(query.to_owned()))).await?;
    if let Some(errors) = report["failures"].as_array() {
        for error in errors {
            println!("Warning: {error}");
        }
    }
    let models: Vec<&Value> = report["models"]
        .as_array()
        .context("missing model list")?
        .iter()
        .filter(|m| m["installed"] == false)
        .collect();
    for (i, m) in models.iter().enumerate() {
        println!(
            "  {}. {} (download required; capabilities unverified)",
            i + 1,
            m["id"].as_str().unwrap_or("?")
        );
    }
    if models.is_empty() {
        println!("No GGUF repositories found.");
        return Ok(());
    }
    let Some(index) = choose(models.len())? else {
        return Ok(());
    };
    let model = models[index]["id"].as_str().context("missing ID")?;
    let quant = line("Quantization tag (Enter for repository default)> ")?.unwrap_or_default();
    let model = if quant.is_empty() {
        model.to_owned()
    } else {
        format!("{model}:{quant}")
    };
    pull(client, settings, &model).await
}

/// What to do with a freshly generated prompt before any money is spent.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PromptOutcome {
    /// Render this prompt as an image now.
    Render(String),
    /// Keep the prompt text only; do not render.
    KeepOnly(String),
}

fn parse_prompt_decision(input: &str) -> &'static str {
    match input.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" | "g" | "render" | "generate" | "image" => "render",
        "e" | "r" | "revise" | "revision" | "edit" | "update" | "change" | "v" => "revise",
        // Enter (and EOF, handled by the caller) keeps the prompt only:
        // reviewing a prompt must never spend credits by default.
        "" | "a" | "accept" | "keep" | "n" | "no" | "q" | "quit" | "exit" | "/exit" | "/quit"
        | "text" | "skip" => "keep",
        _ => "unknown",
    }
}

/// Rewrite `current` from the user's feedback with the session's text
/// model. Used for both prompt review and image revision, so an update
/// request always reshapes the prompt before another paid render.
async fn revise_prompt_text(
    client: &Client,
    settings: &Settings,
    style: prompt_styles::PromptStyle,
    current: &str,
    feedback: &str,
) -> Result<String> {
    let model = resolved_model(client, settings).await?;
    let messages = vec![
        json!({"role":"system","content":format!(
            "{}\nYou are revising an existing image prompt. Apply only the requested change, keep everything else intact, and return only the full revised prompt.",
            style.system_prompt()
        )}),
        json!({"role":"user","content":format!(
            "Existing prompt:\n{current}\n\nRequested revision:\n{feedback}\nReturn only the full revised prompt."
        )}),
    ];
    let response = complete(client, settings, &model, &messages, None).await?;
    let revised = response_text(&response)?.trim().to_owned();
    if revised.is_empty() {
        bail!("the model returned no revised prompt; the current prompt was kept");
    }
    Ok(revised)
}

fn image_request(image_model: &str, prompt: &str, workspace: &Path) -> image::ImageRequest {
    image::ImageRequest {
        model: Some(image_model.to_owned()),
        prompt: prompt.to_owned(),
        n: 1,
        aspect_ratio: None,
        resolution: None,
        quality: None,
        output_format: None,
        out: Some(workspace.to_path_buf()),
        yes: true,
        quiet: false,
    }
}

fn print_estimate(prepared: &image::PreparedImage) {
    println!(
        "\nGenerate this prompt as an image with {}? (estimated ${:.4}{})",
        prepared.model,
        prepared.estimate_usd,
        if prepared.upper_bound {
            ", upper bound"
        } else {
            ""
        }
    );
    match prepared.credits_before {
        Some(remaining) => println!(
            "Credits remaining: ${:.4} ({})",
            remaining,
            prepared.credits_source.as_deref().unwrap_or("OpenRouter")
        ),
        None => println!(
            "Credits remaining: unknown ({})",
            prepared
                .credits_note
                .as_deref()
                .unwrap_or("credit balance unavailable")
        ),
    }
}

/// The prompt review loop: render it, ask for a revision first (free —
/// only the text model runs), or keep the prompt text only. Every
/// revision loops back to this same choice with the new prompt. The
/// verified cost is shown before the choice, so choosing `y` here is
/// the single confirmation for the render — no second prompt follows.
async fn prompt_review_loop(
    client: &Client,
    settings: &Settings,
    style: prompt_styles::PromptStyle,
    image_model: &str,
    workspace: &Path,
    mut prompt: String,
    messages: &mut Vec<Value>,
) -> PromptOutcome {
    loop {
        println!("\nPrompt review:\n{prompt}");
        let req = image_request(image_model, &prompt, workspace);
        match image::prepare_image(client, settings, &req).await {
            Ok(prepared) => print_estimate(&prepared),
            Err(error) => {
                eprintln!("\nsoleflow: image generation unavailable: {error:#}");
                return PromptOutcome::KeepOnly(prompt);
            }
        }
        println!("Render as an image, revise it, or keep it text-only?");
        let answer = match line("Render [y], revise [e], or keep prompt only [Enter]> ") {
            Ok(Some(answer)) => answer,
            Ok(None) => return PromptOutcome::KeepOnly(prompt),
            Err(error) => {
                eprintln!("\nsoleflow: {error:#}");
                return PromptOutcome::KeepOnly(prompt);
            }
        };
        match parse_prompt_decision(&answer) {
            "render" => return PromptOutcome::Render(prompt),
            "keep" => return PromptOutcome::KeepOnly(prompt),
            "revise" => {
                let feedback = match line("What should change? (Enter to stop revising)> ") {
                    Ok(Some(feedback)) => feedback,
                    _ => continue,
                };
                if feedback.is_empty() {
                    continue;
                }
                messages.push(json!({"role":"user","content":feedback.clone()}));
                match revise_prompt_text(client, settings, style, &prompt, &feedback).await {
                    Ok(revised) => {
                        prompt = revised.clone();
                        messages.push(json!({"role":"assistant","content":revised}));
                        println!("\nRevised prompt ready for review again.");
                    }
                    Err(error) => {
                        eprintln!("\nsoleflow: revision failed: {error:#}");
                    }
                }
            }
            _ => println!("Choose y to render, e to revise, or Enter to keep the prompt only."),
        }
    }
}

/// Prepare (pricing + credits) and render. With `ask`, the verified
/// cost is shown and confirmed here first; without it, the caller has
/// already shown the estimate and taken the confirmation (the prompt
/// review loop). Returns the report, or `None` when generation was
/// declined or could not be prepared — callers treat that as "keep the
/// current revision". Credits are re-checked either way.
async fn render_paid_image(
    client: &Client,
    settings: &Settings,
    image_model: &str,
    prompt: &str,
    workspace: &Path,
    ask: bool,
) -> Option<image::ImageReport> {
    if settings.provider != Provider::Openrouter {
        return None;
    }
    let req = image_request(image_model, prompt, workspace);
    let prepared = match image::prepare_image(client, settings, &req).await {
        Ok(prepared) => prepared,
        Err(error) => {
            eprintln!("\nsoleflow: image generation unavailable: {error:#}");
            return None;
        }
    };
    if ask {
        print_estimate(&prepared);
        if !confirm("Generate? [y/N] ") {
            println!("No generation requested — nothing was charged.");
            return None;
        }
    }
    match image::execute_prepared(client, settings, &req, &prepared).await {
        Ok(report) => {
            if let Some(cost) = report.usage_cost_usd {
                println!("Actual cost: ${cost:.4}");
            }
            Some(report)
        }
        Err(error) => {
            eprintln!("\nsoleflow: image generation failed: {error:#}");
            None
        }
    }
}

fn persist_chain(chain: &review::ReviewChain) {
    match chain.write_sidecar() {
        Ok(path) => println!("Review chain saved to {}", path.display()),
        Err(error) => eprintln!("\nsoleflow: could not save the review chain: {error:#}"),
    }
}

fn note_generated(messages: &mut Vec<Value>, chain: &review::ReviewChain) {
    let current = chain.current();
    messages.push(json!({
        "role":"assistant",
        "content":format!(
            "[Generated image revision {} with {} saved to {}]",
            current.revision,
            current.model,
            current.files.join(", ")
        )
    }));
}

/// One revision step: reshape the current prompt from feedback, confirm
/// and render it (paid), then append it to the chain. Declining the
/// render or a failed rewrite leaves the chain untouched.
#[allow(clippy::too_many_arguments)]
async fn apply_revision(
    client: &Client,
    settings: &Settings,
    image_model: &str,
    style: prompt_styles::PromptStyle,
    workspace: &Path,
    chain: &mut review::ReviewChain,
    feedback: &str,
    messages: &mut Vec<Value>,
) -> Result<()> {
    let revised =
        revise_prompt_text(client, settings, style, chain.current_prompt(), feedback).await?;
    println!("\nRevised prompt:\n{revised}");
    let Some(report) =
        render_paid_image(client, settings, image_model, &revised, workspace, true).await
    else {
        bail!(
            "no new image was generated; revision {} was kept",
            chain.revision()
        );
    };
    messages.push(json!({"role":"user","content":feedback}));
    chain.record_revision(&report, Some(feedback.to_owned()));
    note_generated(messages, chain);
    persist_chain(chain);
    Ok(())
}

/// One regeneration step: render the current prompt again as a new
/// revision (still paid, still confirmed) without changing the prompt.
#[allow(clippy::too_many_arguments)]
async fn apply_regeneration(
    client: &Client,
    settings: &Settings,
    image_model: &str,
    workspace: &Path,
    chain: &mut review::ReviewChain,
    messages: &mut Vec<Value>,
) -> Result<()> {
    let prompt = chain.current_prompt().to_owned();
    let Some(report) =
        render_paid_image(client, settings, image_model, &prompt, workspace, true).await
    else {
        bail!(
            "no new image was generated; revision {} was kept",
            chain.revision()
        );
    };
    chain.record_revision(&report, Some("regenerated the same prompt".into()));
    note_generated(messages, chain);
    persist_chain(chain);
    Ok(())
}

/// The image review loop, entered right after every paid generation and
/// again via `/review`. Approving the latest revision ends the chain;
/// revise/regenerate append a new revision and review that instead, so
/// the user iterates until the image is right. Each new render repeats
/// the pricing/credits check and its own confirmation — nothing is
/// charged for a revision the user declines at that prompt.
#[allow(clippy::too_many_arguments)]
async fn image_review_loop(
    client: &Client,
    settings: &Settings,
    image_model: &str,
    style: prompt_styles::PromptStyle,
    workspace: &Path,
    chain: &mut review::ReviewChain,
    messages: &mut Vec<Value>,
) {
    loop {
        println!("\n{}", chain.summary());
        if chain.status == review::ReviewStatus::Approved {
            println!("This revision is approved. Revise or regenerate to start a new one.");
        } else if chain.status == review::ReviewStatus::Discarded {
            println!("This revision was discarded. Revise or regenerate to start a new one.");
        }
        let answer = match line(
            "Review [Enter]=approve, [e]=revise, [g]=regenerate, [d]=discard, [q]=finish> ",
        ) {
            Ok(Some(answer)) => answer,
            Ok(None) => {
                chain.finish();
                persist_chain(chain);
                return;
            }
            Err(error) => {
                eprintln!("\nsoleflow: {error:#}");
                chain.finish();
                return;
            }
        };
        match review::parse_decision(&answer) {
            review::ReviewDecision::Approve => {
                chain.approve();
                persist_chain(chain);
                messages.push(json!({
                    "role":"assistant",
                    "content":format!(
                        "[User approved generation revision {}: {}]",
                        chain.revision(),
                        chain.current().files.join(", ")
                    )
                }));
                println!(
                    "Approved revision {} — {} saved. Use /review anytime to revisit it.",
                    chain.revision(),
                    chain.current().files.join(", ")
                );
                return;
            }
            review::ReviewDecision::Finish => {
                chain.finish();
                persist_chain(chain);
                println!(
                    "Left unreviewed. Use /review or /revise <feedback> anytime to continue the chain."
                );
                return;
            }
            review::ReviewDecision::Discard => {
                if !confirm(&format!(
                    "Delete the revision {} file(s)? [y/N] ",
                    chain.revision()
                )) {
                    continue;
                }
                let deleted = chain.discard_current();
                for file in &deleted {
                    if let Err(error) = fs::remove_file(file) {
                        eprintln!("soleflow: could not delete {}: {error}", file.display());
                    } else {
                        println!("Deleted {}", file.display());
                    }
                }
                persist_chain(chain);
                messages.push(json!({
                    "role":"assistant",
                    "content":format!("[User discarded generation revision {}]", chain.revision())
                }));
                return;
            }
            review::ReviewDecision::Regenerate => {
                if let Err(error) =
                    apply_regeneration(client, settings, image_model, workspace, chain, messages)
                        .await
                {
                    eprintln!("\nsoleflow: {error:#}");
                }
            }
            review::ReviewDecision::Revise => {
                let feedback =
                    match line("What should change in this generation? (Enter to go back)> ") {
                        Ok(Some(feedback)) => feedback,
                        Ok(None) => continue,
                        Err(error) => {
                            eprintln!("\nsoleflow: {error:#}");
                            continue;
                        }
                    };
                if feedback.is_empty() {
                    continue;
                }
                if let Err(error) = apply_revision(
                    client,
                    settings,
                    image_model,
                    style,
                    workspace,
                    chain,
                    &feedback,
                    messages,
                )
                .await
                {
                    eprintln!("\nsoleflow: {error:#}");
                }
            }
            review::ReviewDecision::Unknown => {
                println!(
                    "Choose Enter to approve, e to revise, g to regenerate, d to discard, or q to finish."
                );
            }
        }
    }
}

pub async fn run(client: &Client, mut settings: Settings, args: ChatArgs) -> Result<()> {
    let workspace = args
        .workspace
        .canonicalize()
        .context("workspace does not exist")?;
    if !workspace.is_dir() {
        bail!("workspace must be a directory");
    }
    let mut mode = "chat".to_owned();
    let mut prompt_style = prompt_styles::PromptStyle::Soleflow;
    let mut image_model = image::DEFAULT_IMAGE_MODEL.to_owned();
    let mut messages = vec![json!({"role":"system","content":system(&mode, prompt_style)})];
    let terminal = terminal_ui::Terminal::detect();
    print!("{}", terminal.welcome(&settings, &workspace));
    let mut failed_input: Option<String> = None;
    let mut last_chain: Option<review::ReviewChain> = None;
    loop {
        let Some(mut input) = line(&terminal_ui::Terminal::detect().prompt(&settings, &mode))?
        else {
            break;
        };
        if input.is_empty() {
            continue;
        }
        if input == "/retry" {
            if let Some(previous) = &failed_input {
                input = previous.clone();
            } else {
                println!();
                println!("No failed message to retry.");
                continue;
            }
        }
        if input == "/exit" || input == "/quit" {
            break;
        }
        // Blank line separating the echoed user line from CLI output.
        println!();
        if input == "/menu" {
            println!("{}", terminal_ui::Terminal::detect().menu());
            let Some(index) = choose(6)? else {
                continue;
            };
            input = [
                "/provider",
                "/models",
                "/workflow",
                "/hf",
                "/status",
                "/help",
            ][index]
                .into();
        }
        let (command, arg) = input.split_once(' ').unwrap_or((&input, ""));
        let arg = arg.trim();
        if input.starts_with('/') && command != "/paste" {
            let result: Result<()> = async {
                match command {
                    "/help" => println!("{HELP}"),
                    "/provider" => {
                        let name=if arg.is_empty() {println!("1. OpenRouter (free models)\n2. Ollama (local models)"); match choose(2)? {Some(0)=>"openrouter".into(),Some(_)=>"ollama".into(),None=>return Ok(())}} else {arg.to_owned()};
                        set_provider(&mut settings,Provider::from_str(&name,true).map_err(anyhow::Error::msg)?);
                        println!("Using {}",settings.provider.as_str());
                    }
                    "/models" => browse(client,&mut settings,arg).await?,
                    "/model" => {if arg.is_empty() {bail!("use /models to browse or /model MODEL-ID");} settings.model=if arg=="auto" {None} else {Some(arg.to_owned())}; println!("Model: {}",settings.model.as_deref().unwrap_or("auto"));}
                    "/workflow" => {
                        let modes=["chat","image-prompt","video-prompt","speech-script"];
                        let next=if arg.is_empty() {for (i,m) in modes.iter().enumerate() {println!("{}. {m}",i+1);} let Some(i)=choose(modes.len())? else {return Ok(());}; modes[i]} else {arg};
                        if !modes.contains(&next) {bail!("choose chat, image-prompt, video-prompt, or speech-script");}
                        mode=next.into(); messages=vec![json!({"role":"system","content":system(&mode, prompt_style)})]; last_chain=None;
                        println!("Workflow: {mode}. Started a fresh conversation.");
                    }
                    "/style" => {
                        let styles=[prompt_styles::PromptStyle::Soleflow,prompt_styles::PromptStyle::AnimePlus,prompt_styles::PromptStyle::UnrealPlus];
                        let next=if arg.is_empty() {for (i,s) in styles.iter().enumerate() {println!("{}. {} - {}",i+1,s.as_str(),s.description());} let Some(i)=choose(styles.len())? else {return Ok(());}; styles[i]} else {prompt_styles::PromptStyle::from_str(arg,true).map_err(anyhow::Error::msg)?};
                        prompt_style=next;
                        if mode=="image-prompt" {messages=vec![json!({"role":"system","content":system(&mode,prompt_style)})]; println!("Prompt style: {}. Started a fresh conversation.",next.as_str());}
                        else {println!("Prompt style: {}. Applies to the image-prompt workflow.",next.as_str());}
                    }
                    "/hf" | "/pull" => {let value=if arg.is_empty() {line(if command=="/hf" {"Search terms> "} else {"Model ID> "})?.unwrap_or_default()} else {arg.into()}; if !value.is_empty() {if command=="/hf" {hf(client,&mut settings,&value).await?;} else {pull(client,&mut settings,&value).await?;}}}
                    "/status" => println!("Provider: {}\nModel: {}\nEndpoint: {}\nWorkflow: {}\nWorkspace: {}\nShell: {}\nReview: {}",settings.provider.as_str(),settings.model.as_deref().unwrap_or("auto"),settings.base_url,mode,workspace.display(),args.allow_shell,last_chain.as_ref().map(|c| format!("revision {} ({})",c.revision(),c.status.as_str())).unwrap_or_else(|| "no generation yet".into())),
                    "/image" => {
                        let prompt_text=if arg.is_empty() {line("Image prompt> ")?.unwrap_or_default()} else {arg.to_owned()};
                        if prompt_text.trim().is_empty() {bail!("usage: /image <prompt>");}
                        let report=image::generate(client,&settings,&image::ImageRequest{model:Some(image_model.clone()),prompt:prompt_text,n:1,aspect_ratio:None,resolution:None,quality:None,output_format:None,out:Some(workspace.clone()),yes:false,quiet:false}).await?;
                        if report.status=="success" {
                            let mut chain=review::ReviewChain::new(&report);
                            note_generated(&mut messages,&chain);
                            persist_chain(&chain);
                            image_review_loop(client,&settings,&image_model,prompt_style,&workspace,&mut chain,&mut messages).await;
                            last_chain=Some(chain);
                        }
                    }
                    "/review" => {
                        let Some(chain)=&mut last_chain else {bail!("no generation to review yet; generate an image with /image or the image-prompt workflow first");};
                        image_review_loop(client,&settings,&image_model,prompt_style,&workspace,chain,&mut messages).await;
                    }
                    "/revise" => {
                        if last_chain.is_none() {bail!("no generation to revise yet; generate an image first");}
                        let feedback=if arg.is_empty() {line("What should change in the latest generation?> ")?.unwrap_or_default()} else {arg.to_owned()};
                        if feedback.trim().is_empty() {bail!("usage: /revise <feedback describing the change>");}
                        let chain=last_chain.as_mut().expect("checked above");
                        apply_revision(client,&settings,&image_model,prompt_style,&workspace,chain,&feedback,&mut messages).await?;
                        image_review_loop(client,&settings,&image_model,prompt_style,&workspace,chain,&mut messages).await;
                    }
                    "/approve" => {
                        let Some(chain)=&mut last_chain else {bail!("no generation to approve yet");};
                        chain.approve(); persist_chain(chain);
                        println!("Approved revision {} — {}.",chain.revision(),chain.current().files.join(", "));
                    }
                    "/image-model" => {if arg.is_empty() {println!("Image model: {image_model}");} else {image_model=arg.to_owned(); println!("Image model: {image_model}");}}
                    "/clear" => {messages=vec![json!({"role":"system","content":system(&mode, prompt_style)})]; last_chain=None; println!("Conversation cleared.");}
                    "/save" => {
                        let text=messages.iter().rev().find(|m| m["role"]=="assistant" && m["content"].is_string()).and_then(|m| m["content"].as_str()).context("no assistant response to save")?;
                        let path=if arg.is_empty() {line("Output filename inside workspace> ")?.unwrap_or_default()} else {arg.into()};
                        let target=safe_write_path(&workspace,&path)?;
                        if !target.exists() || confirm(&format!("Overwrite {}? [y/N] ",target.display())) {fs::write(&target,text)?;println!("Saved {}",target.display());}
                    }
                    _ => bail!("unknown command; use /help"),
                }
                Ok(())
            }.await;
            if let Err(e) = result {
                eprintln!("soleflow: {e:#}");
            }
            continue;
        }
        if command == "/paste" {
            println!("Paste your message. Type /end on its own line to send.");
            input.clear();
            while let Some(part) = line("... ")? {
                if part == "/end" {
                    break;
                }
                input.push_str(&part);
                input.push('\n');
            }
            if input.trim().is_empty() {
                continue;
            }
            // Blank line separating the pasted user message from the reply.
            println!();
        }
        let checkpoint = messages.len();
        messages.push(json!({"role":"user","content":input}));
        println!("Working...");
        let mut completed_prompt: Option<String> = None;
        let generation = async {
            let model = resolved_model(client, &settings).await?;
            if mode == "chat" {
                agent_turn(
                    client,
                    &settings,
                    &model,
                    &workspace,
                    args.allow_shell,
                    &mut messages,
                )
                .await?;
            } else {
                let response =
                    complete_live(client, &settings, &model, &messages, None, true).await?;
                let text = response_text(&response)?;
                if text.trim().is_empty() {
                    bail!("model returned no text; use /models to select another");
                }
                messages.push(json!({"role":"assistant","content":text}));
                completed_prompt = Some(text.clone());
                if response["_soleflow_streamed"] != true {
                    println!("\nSoleflow> {}", text.trim());
                }
            }
            Ok(())
        };
        let result: Result<()> = tokio::select! {
            result = generation => result,
            signal = tokio::signal::ctrl_c() => {
                match signal { Ok(()) => Err(anyhow::anyhow!("Generation cancelled; connection closed")), Err(e) => Err(e.into()) }
            }
        };
        if let Err(error) = result {
            messages.truncate(checkpoint);
            failed_input = Some(input);
            eprintln!(
                "soleflow: {error:#}\nUse /retry to resend, /models to change models, or /provider to switch."
            );
            println!("\nReady. The failed turn was not saved. Type /retry or enter a new message.");
        } else if mode == "image-prompt"
            && let Some(prompt_text) = completed_prompt
            && settings.provider == Provider::Openrouter
        {
            // Review the prompt before spending anything: revise it
            // for free, render it, or keep it text-only. A render
            // then enters the image review chain.
            match prompt_review_loop(
                client,
                &settings,
                prompt_style,
                &image_model,
                &workspace,
                prompt_text,
                &mut messages,
            )
            .await
            {
                PromptOutcome::KeepOnly(_) => {}
                PromptOutcome::Render(final_prompt) => {
                    if let Some(report) = render_paid_image(
                        client,
                        &settings,
                        &image_model,
                        &final_prompt,
                        &workspace,
                        false,
                    )
                    .await
                    {
                        let mut chain = review::ReviewChain::new(&report);
                        note_generated(&mut messages, &chain);
                        persist_chain(&chain);
                        image_review_loop(
                            client,
                            &settings,
                            &image_model,
                            prompt_style,
                            &workspace,
                            &mut chain,
                            &mut messages,
                        )
                        .await;
                        last_chain = Some(chain);
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn provider_switch_resets_credentials_endpoint_and_model() {
        let mut s = Settings {
            provider: Provider::Openrouter,
            model: Some("old".into()),
            base_url: "https://old".into(),
            api_key: Some("old-key".into()),
            config_file: PathBuf::new(),
        };
        set_provider(&mut s, Provider::Ollama);
        assert_eq!(s.base_url, OLLAMA_URL);
        assert!(s.model.is_none());
        assert!(s.api_key.is_none());
    }
    #[test]
    fn image_prompt_workflow_uses_the_selected_style() {
        assert!(system("image-prompt", prompt_styles::PromptStyle::Soleflow).contains("foot"));
        assert!(
            system("image-prompt", prompt_styles::PromptStyle::AnimePlus)
                .contains("Semi-realistic photorealistic anime")
        );
        assert!(
            system("image-prompt", prompt_styles::PromptStyle::UnrealPlus)
                .contains("Unreal Engine 5")
        );
        assert!(system("chat", prompt_styles::PromptStyle::UnrealPlus).contains("Soleflow"));
    }
    #[test]
    fn prompt_review_defaults_to_keeping_text_only() {
        // Enter must never spend credits: it keeps the prompt text only.
        assert_eq!(parse_prompt_decision(""), "keep");
        assert_eq!(parse_prompt_decision("n"), "keep");
        assert_eq!(parse_prompt_decision("/exit"), "keep");
        assert_eq!(parse_prompt_decision("y"), "render");
        assert_eq!(parse_prompt_decision("render"), "render");
        assert_eq!(parse_prompt_decision("e"), "revise");
        assert_eq!(parse_prompt_decision("revise"), "revise");
        assert_eq!(parse_prompt_decision("maybe later"), "unknown");
    }
    #[test]
    fn default_launch_enters_interactive_mode() {
        assert!(Cli::try_parse_from(["soleflow"]).unwrap().command.is_none());
        assert!(matches!(
            Cli::try_parse_from(["soleflow", "chat"]).unwrap().command,
            Some(CliCommand::Chat(_))
        ));
    }
}
