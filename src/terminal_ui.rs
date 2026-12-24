//! Presentation only: no network requests, terminal clearing, or raw input mode.
//!
//! The rich splash mirrors the reference CLIs: a large solid block-letter
//! logo (OpenCode / Claude Code style), a dashed two-column welcome panel
//! (Claude Code style), a tip line and workspace/version footer
//! (OpenCode style), and a simple one-line prompt per turn.
use super::*;
use std::io::IsTerminal;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const ACCENT: &str = "38;2;235;153;119";
const TEXT: &str = "38;2;220;216;207";
const MUTED: &str = "38;2;142;142;139";
const BORDER: &str = "38;2;77;78;81";

/// Top-to-bottom peach-to-deep-orange gradient for the block logo rows,
/// matching the orange block lettering in the references.
const LOGO_STYLES: [&str; 7] = [
    "38;2;255;183;148",
    "38;2;246;159;110",
    ACCENT,
    "38;2;227;125;89",
    "38;2;216;103;66",
    "38;2;205;92;61",
    "38;2;194;83;57",
];

pub struct Terminal {
    pub rich: bool,
    color: bool,
    width: usize,
}

impl Terminal {
    pub fn detect() -> Self {
        let rich = match std::env::var("SOLEFLOW_UI").as_deref() {
            Ok("plain") => false,
            Ok("rich") => true,
            _ => {
                io::stdout().is_terminal()
                    && io::stdin().is_terminal()
                    && std::env::var("TERM").as_deref() != Ok("dumb")
            }
        };
        let width = terminal_size::terminal_size()
            .map(|(terminal_size::Width(w), _)| usize::from(w))
            .or_else(|| std::env::var("COLUMNS").ok()?.parse().ok())
            .unwrap_or(80);
        Self {
            rich,
            color: rich && std::env::var_os("NO_COLOR").is_none(),
            width: width.clamp(16, 120),
        }
    }

    fn paint(&self, text: &str, style: &str) -> String {
        if self.color {
            format!("\x1b[{style}m{text}\x1b[0m")
        } else {
            text.into()
        }
    }

    /// A line centred within `avail` columns, prefixed with the two-space
    /// margin every rich line carries.
    fn centered(&self, text: &str, avail: usize, style: &str) -> String {
        let text = clip(text, avail);
        let pad = avail.saturating_sub(text.width()) / 2;
        format!("  {}{}", " ".repeat(pad), self.paint(&text, style))
    }

    pub fn welcome(&self, settings: &Settings, workspace: &Path) -> String {
        if !self.rich {
            return format!(
                "\nSoleflow {}\nWorkspace: {}\nProvider: {} | Model: {}\n\nType /menu to choose a provider, model, or workflow. /help lists commands.\n",
                env!("CARGO_PKG_VERSION"),
                workspace.display(),
                settings.provider.as_str(),
                settings
                    .model
                    .as_deref()
                    .unwrap_or("auto (local text model)")
            );
        }
        let width = self.width.saturating_sub(4);
        let mut out = String::new();

        // Small centred title above the hero logo.
        out.push_str(&format!(
            "{}\n\n",
            self.centered(
                &format!("◆ soleflow · v{}", env!("CARGO_PKG_VERSION")),
                width,
                MUTED
            )
        ));

        // Hero logo: solid block letters, expanded to chunky `██` pixels
        // when the terminal can hold them, single-width blocks below that,
        // and bold text on very narrow terminals. Centred either way,
        // like the OpenCode splash.
        let (logo_lines, logo_styles): (Vec<String>, Vec<&str>) = {
            let double = logo_block(true);
            let double_width = double.iter().map(|l| l.width()).max().unwrap_or(0);
            if width >= double_width {
                (double, LOGO_STYLES.to_vec())
            } else {
                let single = logo_block(false);
                let single_width = single.iter().map(|l| l.width()).max().unwrap_or(0);
                if width >= single_width {
                    (single, LOGO_STYLES.to_vec())
                } else {
                    (vec!["SOLEFLOW".to_owned()], vec!["1;38;2;246;177;143"])
                }
            }
        };
        let logo_width = logo_lines.iter().map(|l| l.width()).max().unwrap_or(0);
        let logo_pad = width.saturating_sub(logo_width) / 2;
        for (line, style) in logo_lines.iter().zip(logo_styles.iter()) {
            out.push_str(&format!(
                "  {}{}\n",
                " ".repeat(logo_pad),
                self.paint(line, style)
            ));
        }

        out.push_str(&format!(
            "\n{}\n\n",
            self.centered("Your models. Your creative workspace.", width, MUTED)
        ));

        let provider = format!("Provider   {}", settings.provider.as_str());
        let model = format!(
            "Model      {}",
            settings
                .model
                .as_deref()
                .unwrap_or("auto · installed local model")
        );
        let path = workspace.display().to_string();
        let clean_path = path.strip_prefix(r"\\?\").unwrap_or(&path).to_owned();
        let workspace_line = format!("Workspace  {}", clean_path);
        let auth = match settings.provider {
            Provider::Openrouter if settings.api_key.is_some() => "Connection API key detected",
            Provider::Openrouter => "Connection Set OPENROUTER_API_KEY",
            Provider::Ollama => "Connection Local Ollama endpoint",
        };
        let left = [
            "SESSION".to_owned(),
            provider,
            model,
            workspace_line,
            auth.to_owned(),
        ];
        let right = [
            "START HERE",
            "/menu       Open the command menu",
            "/models     Find a model",
            "/workflow   Choose what to create",
            "/hf         Explore Hugging Face",
        ];
        // Dashed welcome panel, Claude Code style.
        let inner = width.saturating_sub(2);
        out.push_str(&format!(
            "  {}\n",
            self.paint(&format!("┌{}┐", "╌".repeat(inner)), BORDER)
        ));
        if inner >= 72 {
            let a = (inner - 3) / 2;
            let b = inner - a - 3;
            for (i, (l, r)) in left.iter().zip(right.iter()).enumerate() {
                let style = if i == 0 {
                    format!("1;{ACCENT}")
                } else {
                    TEXT.to_owned()
                };
                out.push_str(&format!(
                    "  {}{}{}{}{}\n",
                    self.paint("┆", BORDER),
                    self.paint(&pad(l, a), &style),
                    self.paint(" ┆ ", BORDER),
                    self.paint(&pad(r, b), &style),
                    self.paint("┆", BORDER)
                ));
            }
        } else {
            for (i, l) in left.iter().enumerate() {
                let style = if i == 0 {
                    format!("1;{ACCENT}")
                } else {
                    TEXT.to_owned()
                };
                out.push_str(&format!(
                    "  {}{}{}\n",
                    self.paint("┆", BORDER),
                    self.paint(&pad(l, inner), &style),
                    self.paint("┆", BORDER)
                ));
            }
        }
        out.push_str(&format!(
            "  {}\n",
            self.paint(&format!("└{}┘", "╌".repeat(inner)), BORDER)
        ));

        // Tip line, then the OpenCode-style footer: workspace on the left,
        // version on the right.
        out.push_str(&format!(
            "\n  {}\n",
            self.paint(
                &clip(
                    "◆ Tip: /menu opens provider, model, and workflow choices.",
                    width
                ),
                MUTED
            )
        ));
        let version = format!("v{}", env!("CARGO_PKG_VERSION"));
        if width > version.width() + 4 {
            let left_avail = width - version.width() - 1;
            let left = clip(&clean_path, left_avail);
            let gap = width - left.width() - version.width();
            out.push_str(&format!(
                "  {}{}{}\n",
                self.paint(&left, MUTED),
                " ".repeat(gap),
                self.paint(&version, ACCENT)
            ));
        } else {
            out.push_str(&format!(
                "  {}\n",
                self.paint(&clip(&clean_path, width), MUTED)
            ));
        }
        out
    }

    pub fn prompt(&self, settings: &Settings, mode: &str) -> String {
        if !self.rich {
            return format!("\n{} / {} > ", settings.provider.as_str(), mode);
        }
        // One prompt line per turn, like Claude Code's `>` prompt: the
        // muted context and the accent cursor share it, preceded by a
        // blank line separating this turn from the previous CLI output.
        // No box or separator bar repeats every turn in this line-based
        // UI; the bordered elements belong to the one-time splash.
        let context = clip(
            &format!(
                "{} · {} · {}",
                settings.provider.as_str(),
                mode,
                settings.model.as_deref().unwrap_or("auto")
            ),
            self.width.saturating_sub(6),
        );
        format!(
            "\n  {} {} ",
            self.paint(&context, MUTED),
            self.paint("❯", ACCENT)
        )
    }

    pub fn menu(&self) -> String {
        if !self.rich {
            return "1. Provider\n2. Browse models\n3. Workflow\n4. Hugging Face search\n5. Status\n6. Help".into();
        }
        let width = self.width.saturating_sub(4);
        let inner = width.saturating_sub(2);
        let mut out = format!(
            "\n  {}\n",
            self.paint(&clip("COMMAND CENTER", width), &format!("1;{ACCENT}"))
        );
        out.push_str(&format!(
            "  {}\n",
            self.paint(&format!("┌{}┐", "╌".repeat(inner)), BORDER)
        ));
        for text in [
            "1  Provider          OpenRouter or Ollama",
            "2  Browse models     Choose your engine",
            "3  Workflow          Chat, prompts, scripts",
            "4  Hugging Face      Explore GGUF models",
            "5  Session status    Connection and workspace",
            "6  Help              All slash commands",
        ] {
            out.push_str(&format!(
                "  {}{}{}\n",
                self.paint("┆", BORDER),
                self.paint(&pad(text, inner), TEXT),
                self.paint("┆", BORDER)
            ));
        }
        out.push_str(&format!(
            "  {}\n",
            self.paint(&format!("└{}┘", "╌".repeat(inner)), BORDER)
        ));
        out
    }
}

fn clip(text: &str, width: usize) -> String {
    let text: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if text.width() <= width {
        return text;
    }
    let mut result = String::new();
    let mut used = 0;
    for c in text.chars() {
        let size = c.width().unwrap_or(0);
        if used + size > width.saturating_sub(1) {
            break;
        }
        result.push(c);
        used += size;
    }
    if width > 0 {
        result.push('…');
    }
    result
}

fn pad(text: &str, width: usize) -> String {
    let text = clip(text, width.saturating_sub(2));
    if width < 2 {
        return clip(&text, width);
    }
    format!(" {text}{}", " ".repeat(width - 1 - text.width()))
}

/// Solid 7-row pixel font for `SOLEFLOW` (`#` is a filled pixel). Every
/// glyph is 4 pixels wide except `W` (5), giving 33 pixel columns plus
/// the 7 single-space joins between letters.
fn logo_block(double: bool) -> Vec<String> {
    const S: [&str; 7] = ["####", "#   ", "#   ", "####", "   #", "   #", "####"];
    const O: [&str; 7] = ["####", "#  #", "#  #", "#  #", "#  #", "#  #", "####"];
    const L: [&str; 7] = ["#   ", "#   ", "#   ", "#   ", "#   ", "#   ", "####"];
    const E: [&str; 7] = ["####", "#   ", "#   ", "####", "#   ", "#   ", "####"];
    const F: [&str; 7] = ["####", "#   ", "#   ", "####", "#   ", "#   ", "#   "];
    const W: [&str; 7] = [
        "#   #", "#   #", "#   #", "# # #", "# # #", "# # #", " # # ",
    ];
    let glyphs: [&[&str; 7]; 8] = [&S, &O, &L, &E, &F, &L, &O, &W];
    (0..7)
        .map(|row| {
            let mut line = String::new();
            for (i, glyph) in glyphs.iter().enumerate() {
                if i > 0 {
                    line.push(' ');
                }
                for c in glyph[row].chars() {
                    if c == '#' {
                        line.push_str(if double { "██" } else { "█" });
                    } else {
                        line.push_str(if double { "  " } else { " " });
                    }
                }
            }
            line.trim_end().to_owned()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn layouts_fit_narrow_and_wide_terminals_and_never_render_credentials() {
        let settings = Settings {
            provider: Provider::Openrouter,
            model: Some("very-long-model-identifier".repeat(8)),
            base_url: OPENROUTER_URL.into(),
            api_key: Some("never-render-this-secret".into()),
            config_file: PathBuf::new(),
        };
        for width in [16, 28, 50, 80, 100, 120] {
            let ui = Terminal {
                rich: true,
                color: false,
                width,
            };
            let header = ui.welcome(&settings, Path::new("C:/workspace/long/项目/path"));
            assert!(!header.contains("never-render-this-secret"));
            assert!(header.contains('╌'), "width {width}: dashed panel missing");
            for line in header
                .lines()
                .chain(ui.prompt(&settings, "image-prompt").lines())
                .chain(ui.menu().lines())
            {
                assert!(line.width() <= width, "width {width}: {line}");
            }
        }
    }

    #[test]
    fn wide_splash_has_solid_block_logo_tip_and_footer() {
        let settings = Settings {
            provider: Provider::Ollama,
            model: Some("fixture".into()),
            base_url: OLLAMA_URL.into(),
            api_key: None,
            config_file: PathBuf::new(),
        };
        let ui = Terminal {
            rich: true,
            color: false,
            width: 100,
        };
        let header = ui.welcome(&settings, Path::new("C:/workspace/app"));
        // Chunky expanded block logo, tip line, and workspace/version footer.
        assert!(header.contains("██"), "splash:\n{header}");
        assert!(header.contains("Tip: /menu"), "splash:\n{header}");
        assert!(
            header.contains(&format!("v{}", env!("CARGO_PKG_VERSION"))),
            "splash:\n{header}"
        );
        assert!(header.contains("START HERE"), "splash:\n{header}");
        // Every logo row is present at full double width on its first row.
        assert_eq!(logo_block(true).len(), 7);
        assert_eq!(
            logo_block(true).iter().map(|l| l.width()).max(),
            Some(73),
            "expanded logo should fit an 80-column terminal"
        );
        assert_eq!(
            logo_block(false).iter().map(|l| l.width()).max(),
            Some(40),
            "single-width logo width"
        );
        // One-line prompt (no repeating box) and dashed menu panel.
        let prompt = ui.prompt(&settings, "chat");
        assert!(prompt.contains('❯'), "{prompt}");
        assert!(!prompt.contains('╭') && !prompt.contains('│'), "{prompt}");
        assert!(prompt.contains("ollama"), "{prompt}");
        assert_eq!(prompt.lines().count(), 2, "prompt:\n{prompt}");
        assert!(ui.menu().contains('┌'), "menu panel missing");
    }

    #[test]
    fn narrow_splash_falls_back_to_bold_wordmark() {
        let settings = Settings {
            provider: Provider::Ollama,
            model: None,
            base_url: OLLAMA_URL.into(),
            api_key: None,
            config_file: PathBuf::new(),
        };
        let ui = Terminal {
            rich: true,
            color: false,
            width: 28,
        };
        let header = ui.welcome(&settings, Path::new("C:/w"));
        assert!(header.contains("SOLEFLOW"), "splash:\n{header}");
        assert!(!header.contains("██"), "narrow splash:\n{header}");
    }
}
