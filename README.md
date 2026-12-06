# Soleflow

Start the interactive harness from the repository:

```powershell
cargo run --release
```

Type `/menu` for numbered provider, model, and workflow choices. Type naturally
to chat with the agent. Configure the session without leaving the terminal:

Chat responses stream as they arrive. Generation has a 60-second response-header
deadline, a 45-second idle deadline between received chunks, and a 300-second
overall deadline including the one permitted automatic retry. Keepalive comments
reset the idle deadline but do not extend the overall deadline. Catalog discovery
retains its separate short timeout. Press Ctrl+C during generation to close the
connection and return to the session prompt; the upstream provider may continue
processing if it does not support cancellation.

A timeout before generation begins or HTTP 502/503/504 is retried once. Content,
reasoning, or tool deltas prevent automatic replay. Malformed JSON and explicit
upstream stream errors are reported separately from transport timeouts. Failed
or cancelled turns are removed from conversation history. `/retry` resends the
last failed message, including after changing models with `/models` or switching
providers. A manual retry can repeat tools from an earlier completed tool round;
file writes and shell commands still require approval. Free models remain subject
to upstream availability and rate limits; the CLI never switches to paid models.

```text
/provider ollama
/models
/workflow image-prompt
A clearly adult woman in a cozy room with glossy blue toenails
/save blue-prompt.txt
```

`/models` opens a model picker for agent-capable models; `/models text` lists text
models and `/models image-understanding` lists vision models. Choose a number
to use a verified model. `/hf Qwen GGUF` opens Hugging Face search, followed by
model and quantization selection and confirmation before downloading. `/pull`
accepts an exact Ollama or `hf.co/...` model ID.

Use `/workflow` to select chat, image prompt, video prompt, or speech script mode.
These modes generate text and prepare media prompts. `/paste` accepts multiple
lines until `/end`; `/save` saves the last assistant response within the workspace.
`/status`, `/clear`, `/help`, and `/exit` manage the session. Provider/model changes
apply to this session. A provider switch resets the model and endpoint to that
provider's defaults; existing conversation context is retained. Workflow changes
start a fresh conversation. Errors leave the session open for correction.

The `chat` subcommand supports an explicit workspace and shell permissions:

```powershell
cargo run --release -- chat --workspace . --allow-shell
```

Soleflow is a terminal AI harness for creating adult, foot-focused image prompts and related channel assets. It uses OpenRouter's free-model router by default and can connect to a local Ollama server. It returns text prompts; image generation and posting are separate steps.

All depicted people must be clearly adults. `prompt` uses the provided reference image (if any) and concept to return exactly one ready-to-use image prompt.

## Requirements

- Rust toolchain (Cargo and rustc)
- OpenRouter: an API key in `OPENROUTER_API_KEY`
- Ollama: a running server and an installed chat model

OpenRouter's default model is `openrouter/free`, which chooses an available free chat model. Free model availability and rate limits can change. Use `soleflow models` to see current options. For Ollama, choose an installed model with `--model` or set it in the config file.

## Install and configure

Run locally from this repository (no PATH installation needed):

```powershell
cargo run --release -- models --out free-models.json
cargo run --release -- models --workflow image-understanding --select
cargo run --release -- models --workflow text-to-image --select
cargo run --release -- models --workflow image-to-video --select
cargo run --release -- models --workflow text-to-speech --select
cargo run --release -- prompt "A clearly adult woman relaxing in warm window light" --focus nails
```

`models` fetches general, image, video, and speech catalogs. `--json` emits a
report containing retrieval time (Unix seconds), source URLs, raw catalog evidence,
capabilities, pricing, and discovery failures. `--out` saves the same report.
Use `--all` to include paid and unknown-price entries; selection always requires
verified zero pricing. Free suffix entries with missing evidence are shown as
unverified and cannot be selected. A failed catalog produces `partial` status.

Workflow values are `text`, `agent`, `image-understanding`, `prompt-preparation`,
`text-to-image`, `image-to-video`, and `text-to-speech`. Selection uses stable ID
order among verified candidates, not a quality ranking. Inspect the evidence for
model-specific parameters and restrictions before invoking media endpoints.
If no verified free generator matches, selection returns none. Text models can
still prepare media prompts. This discovery command does not execute media jobs.
Catalog evidence establishes advertised capabilities and pricing, not successful
generation or artifact quality. Text generation enforces zero token prices;
explicit paid or unverified text models are rejected.

```powershell
cargo build --release
cargo install --path .
soleflow init
$env:OPENROUTER_API_KEY = "your-key"
soleflow doctor
```

On macOS/Linux, export the key with `export OPENROUTER_API_KEY=...`. The key is read from the environment and never printed by the CLI. `soleflow init` writes defaults to the OS config directory (on Windows, `%APPDATA%\soleflow\config.toml`).

Settings precedence is command-line flag, environment variable, config file, then built-in default. Supported variables are `SOLEFLOW_PROVIDER`, `SOLEFLOW_MODEL`, `SOLEFLOW_BASE_URL`, and `OPENROUTER_API_KEY`.

## Commands

```text
soleflow chat [--workspace PATH] [--allow-shell]
soleflow prompt <concept> [--image PATH] [--focus FOCUS] [--out PATH]
soleflow models [--all]
soleflow doctor
soleflow init
```

Use `soleflow --help` and `soleflow <command> --help` for flags and examples.

### Generate one prompt

```powershell
soleflow prompt "A relaxed evening scene with glossy blue toenails" --focus nails
soleflow prompt "Use this composition, with a warm studio mood" --image .\reference.jpg --out .\drafts\blue-nails.txt
```

`--focus` accepts `auto`, `soles`, `nails`, `arches`, `tops`, or `side`. `auto` lets the model select the emphasis from the concept and image. Supported reference formats are JPEG, PNG, WebP, and GIF.

Reference images are sent to the configured model endpoint. OpenRouter requests leave the local machine; Ollama requests stay local when using the default localhost endpoint.

### Interactive agent

```powershell
soleflow chat
soleflow chat --provider ollama --model qwen3.5:latest
soleflow chat --workspace .\campaign --allow-shell
```

The chat agent can list and read files within its workspace. It asks before writing a file. Shell access is disabled by default; `--allow-shell` adds a command tool, and the CLI asks before every command. Tool paths are restricted to the selected workspace. The agent does not post or publish to X.

### Provider selection

```powershell
soleflow models
soleflow models --provider ollama
soleflow prompt "A cozy window-seat portrait" --provider ollama --model llama3.2-vision
```

OpenRouter uses `https://openrouter.ai/api/v1` and requires `OPENROUTER_API_KEY`. Ollama uses `http://localhost:11434/v1` by default and does not require a key. Set `--base-url` or `SOLEFLOW_BASE_URL` for a different compatible endpoint.

## JSON output

### Ollama and Hugging Face GGUF models

```powershell
cargo run --release -- models --provider ollama --workflow text --select
cargo run --release -- models --provider ollama --workflow image-understanding --out ollama-models.json
cargo run --release -- models --provider ollama --hf-search "Qwen GGUF" --limit 5
```

Installed models are inspected using Ollama's native `/api/tags` and `/api/show`
endpoints. Workflow selection uses reported capabilities. Embedding models do
not qualify for text generation, and cloud-backed models do not qualify as
verified local inference. Default text generation chooses an installed local
completion model when no Ollama model is configured.

Hugging Face search is bounded to public GGUF repositories. Results are download
candidates, not verified Ollama-compatible models. Their workflow list remains
unknown until Ollama can inspect them. Search and model listing never download
weights. GGUF availability alone does not prove support for the architecture,
vision projector, hardware requirements, or the intended license use.

To download a chosen search result, explicitly run:

```powershell
cargo run --release -- pull --provider ollama "hf.co/OWNER/REPOSITORY:Q4_K_M"
cargo run --release -- prompt --provider ollama --model "hf.co/OWNER/REPOSITORY:Q4_K_M" "Your concept"
```

Replace the repository and quantization with values from your chosen model.
Ollama manages Hugging Face authentication for gated/private repositories.
Local models incur hardware and electricity costs; local verification describes
execution location and absence of a hosted inference token fee. A remote Ollama
endpoint is not automatically treated as free. Media output capability discovery
does not add image/video/speech execution commands.

`--json` is supported by `prompt`, `models`, and `doctor`. Success output is a JSON object with a `status` and command-specific fields. Errors go to stderr and return a nonzero exit code; credentials are never included.

Examples:

```powershell
soleflow --json doctor
soleflow --json models
soleflow --json prompt "Three-quarter view emphasizing the arch and polish" --focus side
```

