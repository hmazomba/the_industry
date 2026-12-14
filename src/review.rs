//! The generation review chain.
//!
//! Every paid image generation becomes a chain: revision 1 is the first
//! render, and each user-requested update (a revised prompt or a fresh
//! regeneration) appends the next revision instead of overwriting the
//! record. The chain tracks the current prompt and files, the feedback
//! that produced each revision, and what each render actually cost, so
//! the user can approve the result, ask for another update, or discard
//! it — and the whole history survives on disk next to the latest image
//! as `<image>.review.json`.
//!
//! This module is pure state and parsing: no network, no stdin. The
//! interactive loop in `interactive.rs` drives it.
use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Where a chain currently stands. `Pending` means the latest revision
/// has not been reviewed yet; asking for a revision or regeneration
/// moves a decided chain back to `Pending` for the new revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ReviewStatus {
    Pending,
    Approved,
    Discarded,
    Finished,
}

impl ReviewStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending review",
            Self::Approved => "approved",
            Self::Discarded => "discarded",
            Self::Finished => "left unreviewed",
        }
    }
}

/// One render in the chain.
#[derive(Debug, Clone, Serialize)]
pub struct Revision {
    /// 1-based position in the chain.
    pub revision: u32,
    pub prompt: String,
    pub files: Vec<String>,
    pub media_types: Vec<String>,
    pub model: String,
    /// The user's feedback that produced this revision (`None` for the
    /// first generation, or for a same-prompt regeneration note).
    pub feedback: Option<String>,
    pub usage_cost_usd: Option<f64>,
    pub estimate_usd: f64,
    pub created_unix: u64,
}

impl Revision {
    fn from_report(report: &image::ImageReport, feedback: Option<String>, revision: u32) -> Self {
        Self {
            revision,
            prompt: report.prompt.clone(),
            files: report.files.clone(),
            media_types: report.media_types.clone(),
            model: report.model.clone(),
            feedback,
            usage_cost_usd: report.usage_cost_usd,
            estimate_usd: report.cost_estimate_usd,
            created_unix: now_unix(),
        }
    }

    /// What this revision cost: the provider's actual charge when it
    /// reported one, otherwise the pre-generation estimate.
    fn cost_usd(&self) -> f64 {
        self.usage_cost_usd.unwrap_or(self.estimate_usd)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ReviewChain {
    pub status: ReviewStatus,
    pub created_unix: u64,
    pub updated_unix: u64,
    pub revisions: Vec<Revision>,
}

impl ReviewChain {
    /// Start a chain from the first successful generation.
    pub fn new(report: &image::ImageReport) -> Self {
        Self {
            status: ReviewStatus::Pending,
            created_unix: now_unix(),
            updated_unix: now_unix(),
            revisions: vec![Revision::from_report(report, None, 1)],
        }
    }

    pub fn current(&self) -> &Revision {
        self.revisions
            .last()
            .expect("a review chain always holds at least one revision")
    }

    pub fn current_prompt(&self) -> &str {
        &self.current().prompt
    }

    pub fn revision(&self) -> u32 {
        self.current().revision
    }

    /// Append the next revision (a revised-prompt render or a same-prompt
    /// regeneration) and reopen the chain for review of the new result.
    pub fn record_revision(&mut self, report: &image::ImageReport, feedback: Option<String>) {
        let next = self.revisions.len() as u32 + 1;
        self.revisions
            .push(Revision::from_report(report, feedback, next));
        self.status = ReviewStatus::Pending;
        self.updated_unix = now_unix();
    }

    pub fn total_cost_usd(&self) -> f64 {
        self.revisions.iter().map(Revision::cost_usd).sum()
    }

    pub fn approve(&mut self) {
        self.status = ReviewStatus::Approved;
        self.updated_unix = now_unix();
    }

    /// Leave the chain without a verdict (files stay on disk; `/review`
    /// can reopen it later in the session).
    pub fn finish(&mut self) {
        if self.status == ReviewStatus::Pending {
            self.status = ReviewStatus::Finished;
        }
        self.updated_unix = now_unix();
    }

    /// Mark the chain discarded and return the current revision's files
    /// so the caller can delete them. Earlier revisions are untouched.
    pub fn discard_current(&mut self) -> Vec<PathBuf> {
        self.status = ReviewStatus::Discarded;
        self.updated_unix = now_unix();
        self.current().files.iter().map(PathBuf::from).collect()
    }

    /// Human-readable summary for the review prompt: current revision,
    /// its prompt/files/cost, and one line per earlier revision.
    pub fn summary(&self) -> String {
        let current = self.current();
        let mut out = format!(
            "Review — {} (revision {}, ${:.4} total across {} revision{})\n  Prompt: {}\n  Files: {}",
            self.status.as_str(),
            current.revision,
            self.total_cost_usd(),
            self.revisions.len(),
            if self.revisions.len() == 1 { "" } else { "s" },
            current.prompt,
            if current.files.is_empty() {
                "(deleted)".to_owned()
            } else {
                current.files.join(", ")
            },
        );
        if let Some(feedback) = &current.feedback {
            out.push_str(&format!("\n  From feedback: {feedback}"));
        }
        for revision in &self.revisions[..self.revisions.len().saturating_sub(1)] {
            out.push_str(&format!(
                "\n  v{}: {} [${:.4}{}]",
                revision.revision,
                revision.files.join(", "),
                revision.cost_usd(),
                match &revision.feedback {
                    Some(feedback) => format!("; from feedback: {feedback}"),
                    None => String::new(),
                }
            ));
        }
        out
    }

    /// Sidecar path: `<latest image file>.review.json`, next to the image.
    pub fn sidecar_path(&self) -> Option<PathBuf> {
        self.current()
            .files
            .first()
            .map(|file| sidecar_path(Path::new(file)))
    }

    /// Persist the chain as JSON beside the latest image. Best-effort by
    /// design: callers report failures but never lose the generation.
    pub fn write_sidecar(&self) -> Result<PathBuf> {
        let path = self
            .sidecar_path()
            .context("generation has no file to keep the review chain beside")?;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
        }
        let text =
            serde_json::to_string_pretty(self).context("could not serialize review chain")?;
        fs::write(&path, text)
            .with_context(|| format!("could not write review chain {}", path.display()))?;
        Ok(path)
    }
}

pub fn sidecar_path(file: &Path) -> PathBuf {
    let mut name = file
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".review.json");
    file.with_file_name(name)
}

/// What the user asked for at the image review prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewDecision {
    /// Keep this revision as the final one.
    Approve,
    /// Describe a change; the prompt is rewritten and re-rendered.
    Revise,
    /// Re-render the same prompt for a fresh variation.
    Regenerate,
    /// Delete the current revision's files.
    Discard,
    /// Stop reviewing without a verdict.
    Finish,
    Unknown,
}

/// Parse one review answer. An empty line (just Enter) approves, matching
/// the "looks good" default everywhere else in the harness; `n`/`q`/`done`
/// finish without discarding anything.
pub fn parse_decision(input: &str) -> ReviewDecision {
    match input.trim().to_ascii_lowercase().as_str() {
        "" | "y" | "yes" | "a" | "approve" | "approved" | "accept" | "keep" | "ok" => {
            ReviewDecision::Approve
        }
        "e" | "r" | "revise" | "revision" | "edit" | "update" | "change" | "v" => {
            ReviewDecision::Revise
        }
        "g" | "regen" | "regenerate" | "reroll" | "again" | "new" => ReviewDecision::Regenerate,
        "d" | "discard" | "reject" | "delete" | "remove" => ReviewDecision::Discard,
        "n" | "no" | "q" | "quit" | "exit" | "/exit" | "/quit" | "finish" | "done" | "skip" => {
            ReviewDecision::Finish
        }
        _ => ReviewDecision::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(prompt: &str, files: &[&str], cost: f64) -> image::ImageReport {
        image::ImageReport {
            status: "success".into(),
            model: "fixture/model".into(),
            prompt: prompt.into(),
            n: files.len() as u32,
            cost_estimate_usd: cost,
            cost_estimate_upper_bound: false,
            usage_cost_usd: Some(cost),
            credits_remaining_before_usd: None,
            credits_source: None,
            files: files.iter().map(|f| f.to_string()).collect(),
            media_types: files.iter().map(|_| "image/png".into()).collect(),
        }
    }

    #[test]
    fn decisions_accept_the_documented_aliases() {
        for input in ["", "y", "YES", " approve ", "a", "keep"] {
            assert_eq!(parse_decision(input), ReviewDecision::Approve, "{input:?}");
        }
        for input in ["e", "r", "revise", "edit", "update", "change"] {
            assert_eq!(parse_decision(input), ReviewDecision::Revise, "{input:?}");
        }
        for input in ["g", "regen", "regenerate", "reroll"] {
            assert_eq!(
                parse_decision(input),
                ReviewDecision::Regenerate,
                "{input:?}"
            );
        }
        for input in ["d", "discard", "reject", "delete"] {
            assert_eq!(parse_decision(input), ReviewDecision::Discard, "{input:?}");
        }
        for input in ["q", "exit", "/exit", "done", "n"] {
            assert_eq!(parse_decision(input), ReviewDecision::Finish, "{input:?}");
        }
        assert_eq!(parse_decision("looks fine-ish"), ReviewDecision::Unknown);
    }

    #[test]
    fn chain_appends_revisions_and_totals_costs() {
        let mut chain = ReviewChain::new(&report("first prompt", &["v1.png"], 0.01));
        assert_eq!(chain.revision(), 1);
        assert_eq!(chain.current_prompt(), "first prompt");
        assert_eq!(chain.status, ReviewStatus::Pending);

        chain.approve();
        assert_eq!(chain.status, ReviewStatus::Approved);

        // A revision requested after approval reopens the chain.
        chain.record_revision(
            &report("second prompt", &["v2.png"], 0.02),
            Some("warmer light".into()),
        );
        assert_eq!(chain.revision(), 2);
        assert_eq!(chain.current_prompt(), "second prompt");
        assert_eq!(chain.status, ReviewStatus::Pending);
        assert!((chain.total_cost_usd() - 0.03).abs() < f64::EPSILON);
        assert_eq!(chain.revisions[1].feedback.as_deref(), Some("warmer light"));

        let summary = chain.summary();
        assert!(summary.contains("revision 2"), "{summary}");
        assert!(summary.contains("v1: v1.png"), "{summary}");
        assert!(summary.contains("warmer light"), "{summary}");
    }

    #[test]
    fn discard_returns_only_the_current_files_and_finish_keeps_a_verdict() {
        let mut chain = ReviewChain::new(&report("p1", &["v1.png"], 0.01));
        chain.record_revision(&report("p2", &["v2.png"], 0.01), None);
        let deleted = chain.discard_current();
        assert_eq!(deleted, vec![PathBuf::from("v2.png")]);
        assert_eq!(chain.status, ReviewStatus::Discarded);
        // Finishing after a verdict does not overwrite it.
        chain.finish();
        assert_eq!(chain.status, ReviewStatus::Discarded);

        let mut undecided = ReviewChain::new(&report("p1", &["v1.png"], 0.01));
        undecided.finish();
        assert_eq!(undecided.status, ReviewStatus::Finished);
    }

    #[test]
    fn sidecar_sits_beside_the_latest_image_and_records_the_chain() {
        let dir = std::env::temp_dir().join(format!("soleflow-review-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let v1 = dir.join("one.png");
        let v2 = dir.join("two.png");
        let mut chain = ReviewChain::new(&report("p1", &[v1.to_str().unwrap()], 0.01));
        chain.record_revision(
            &report("p2", &[v2.to_str().unwrap()], 0.01),
            Some("more blue".into()),
        );
        chain.approve();
        let path = chain.write_sidecar().unwrap();
        assert_eq!(path, dir.join("two.png.review.json"));
        let saved: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["status"], "approved");
        assert_eq!(saved["revisions"].as_array().unwrap().len(), 2);
        assert_eq!(saved["revisions"][1]["prompt"], "p2");
        assert_eq!(saved["revisions"][1]["feedback"], "more blue");
        let _ = fs::remove_dir_all(&dir);
    }
}
