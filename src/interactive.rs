use super::*;

const HELP: &str = "Commands:
  /menu                  Open the session menu
  /provider [name]        Choose OpenRouter or Ollama
  /models [workflow]     Browse and choose a verified model
  /model MODEL           Set an exact model ID (or auto)
  /hf [search terms]     Search Hugging Face GGUFs and optionally download
  /pull [model]          Download through Ollama, then choose it
  /workflow [mode]       chat, image-prompt, video-prompt, speech-script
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

fn system(mode: &str) -> String {
    match mode {
        "image-prompt" => PROMPT_ARCHITECT.to_owned(),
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

pub async fn run(client: &Client, mut settings: Settings, args: ChatArgs) -> Result<()> {
    let workspace = args
        .workspace
        .canonicalize()
        .context("workspace does not exist")?;
    if !workspace.is_dir() {
        bail!("workspace must be a directory");
    }
    let mut mode = "chat".to_owned();
    let mut messages = vec![json!({"role":"system","content":system(&mode)})];
    println!(
        "\nSoleflow {}\nWorkspace: {}\nProvider: {} | Model: {}\n",
        env!("CARGO_PKG_VERSION"),
        workspace.display(),
        settings.provider.as_str(),
        settings
            .model
            .as_deref()
            .unwrap_or("auto (local text model)")
    );
    println!("Type /menu to choose a provider, model, or workflow. /help lists commands.");
    let mut failed_input: Option<String> = None;
    loop {
        let Some(mut input) = line(&format!("\n{} / {} > ", settings.provider.as_str(), mode))?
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
                println!("No failed message to retry.");
                continue;
            }
        }
        if input == "/exit" || input == "/quit" {
            break;
        }
        if input == "/menu" {
            println!(
                "1. Provider\n2. Browse models\n3. Workflow\n4. Hugging Face search\n5. Status\n6. Help"
            );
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
                        mode=next.into(); messages=vec![json!({"role":"system","content":system(&mode)})];
                        println!("Workflow: {mode}. Started a fresh conversation.");
                    }
                    "/hf" | "/pull" => {let value=if arg.is_empty() {line(if command=="/hf" {"Search terms> "} else {"Model ID> "})?.unwrap_or_default()} else {arg.into()}; if !value.is_empty() {if command=="/hf" {hf(client,&mut settings,&value).await?;} else {pull(client,&mut settings,&value).await?;}}}
                    "/status" => println!("Provider: {}\nModel: {}\nEndpoint: {}\nWorkflow: {}\nWorkspace: {}\nShell: {}",settings.provider.as_str(),settings.model.as_deref().unwrap_or("auto"),settings.base_url,mode,workspace.display(),args.allow_shell),
                    "/clear" => {messages=vec![json!({"role":"system","content":system(&mode)})]; println!("Conversation cleared.");}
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
        }
        let checkpoint = messages.len();
        messages.push(json!({"role":"user","content":input}));
        println!("Working...");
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
    fn default_launch_enters_interactive_mode() {
        assert!(Cli::try_parse_from(["soleflow"]).unwrap().command.is_none());
        assert!(matches!(
            Cli::try_parse_from(["soleflow", "chat"]).unwrap().command,
            Some(CliCommand::Chat(_))
        ));
    }
}
