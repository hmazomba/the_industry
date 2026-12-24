# Soleflow

Start the interactive harness from the repository:

```powershell
cargo run --release
```

Type `/menu` for numbered provider, model, and workflow choices. Type naturally
to chat with the agent. Configure the session without leaving the terminal:

In a real terminal the session opens with the rich splash — block SOLEFLOW
logo and session/command panel — modelled on the OpenCode and
Claude Code CLIs, and adapts to narrow terminals. Set `SOLEFLOW_UI=plain`
for the plain text banner and prompt (also used automatically when output is
piped), or `SOLEFLOW_UI=rich` to force the rich rendering.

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

### Generate an image (paid)

`soleflow image` spends OpenRouter credits, so it first reads the model's
live per-image pricing and your remaining credits (`/credits`, falling back
to the `/auth/key` limit), shows the estimated cost, and asks for
confirmation. Nothing is generated when the estimate exceeds your balance
or you decline. `--yes` skips the prompt but never the credits check;
`--json` requires `--yes`.

```powershell
soleflow image "A red panda astronaut in a cozy cabin" --out .\artifacts\panda.png
soleflow --model meta/muse-image image "Warm window light, cozy reading nook" --n 2 --out .\artifacts
soleflow image "A quiet studio still life" --image-model black-forest-labs/flux-3-1-image --quality low --resolution 1K
```

In chat, `/image <prompt>` does the same against the workspace; `/image-model`
shows or sets the model. In the `image-prompt` workflow, after a prompt is
generated it enters prompt review (below) instead of rendering blindly.

### Review generations

Every generation in the interactive session is reviewable before you
move on. In the `image-prompt` workflow the finished prompt is shown
with its verified render cost and credits first, then you choose:

```text
Render [y]     render it now (that y is the one cost confirmation)
Revise [e]     describe a change; the text model rewrites the prompt
               for free and you review the new prompt again
Enter          keep the prompt text only — nothing is charged
```

After a render (from prompt review or `/image`), the image enters the
review chain. Revision 1 is the first render; each update appends a new
revision instead of replacing the record:

```text
Review [Enter]=approve, [e]=revise, [g]=regenerate, [d]=discard, [q]=finish
```

- **Approve** (Enter) keeps the revision as final.
- **Revise** asks what should change, rewrites the prompt with the text
  model, then renders again — with a fresh pricing/credits check and
  its own confirmation, so a declined revision charges nothing and
  keeps the current image.
- **Regenerate** renders the same prompt again as a new variation
  (paid, confirmed the same way).
- **Discard** confirms, then deletes the current revision's files;
  earlier revisions stay on disk.
- **Finish** (`q`) leaves it unreviewed; `/review` reopens it anytime.

The same chain is reachable outside the loop with `/review`, `/revise
<feedback>`, and `/approve`; `/status` shows the current revision and
verdict. Each revision appends a sidecar beside its image
(`<image>.review.json`) recording the prompt, model, feedback, files,
and actual cost, so the chain's history — and its running total — is
inspectable after the session ends. Declining or a failed image step
leaves the prompt and conversation intact.
The one-shot command can do the same in a single run:

```powershell
soleflow prompt "A cozy window-seat portrait" --generate-image --image-out .\artifacts
``` The starting models are
`recraft/recraft-v4.1-flash-v2` (default), `black-forest-labs/flux-3-1-image`,
`meta/muse-image`, and `krea/krea-2-medium-turbo`; any OpenRouter image model
with discoverable pricing may be used. Parameters such as `--aspect-ratio`,
`--quality`, and `--resolution` are validated against the model's supported
values before any charge. The response's actual `usage.cost` is reported
after generation.

### Generate one prompt

```powershell
soleflow prompt "A relaxed evening scene with glossy blue toenails" --focus nails
soleflow prompt "Use this composition, with a warm studio mood" --image .\reference.jpg --out .\drafts\blue-nails.txt
```

`--focus` accepts `auto`, `soles`, `nails`, `arches`, `tops`, or `side`. `auto` lets the model select the emphasis from the concept and image. Supported reference formats are JPEG, PNG, WebP, and GIF.

`--style` selects the prompt architect: `soleflow` (default, foot-focused),
`anime-plus` (semi-realistic photorealistic anime), or `unreal-plus`
(photorealistic Unreal Engine 5). The plus styles produce strictly SFW,
fully-clothed, exaggerated plus-size hourglass prompts for an adult comic
app, and reject `--focus`. In chat, `/style [name]` chooses the style for
the `image-prompt` workflow (starting a fresh conversation when switched
mid-workflow).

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

