use open_kioku_context::ContextPackBuilder;
use open_kioku_core::{
    BoundaryExpansionRequirement, BoundaryFileRule, BoundaryForbiddenRule, BoundarySignalHooks,
    ChangeBoundary, Confidence, ConfidenceBreakdown, ConfidenceSignalInput, ContextPack,
    CoverageGap, CoverageInput, EvidenceQuality, EvidenceSourceType, FileId, ImpactReport,
    MemorySearchResult, NegativeEvidence, PlanReport, PolicyCheckReport, PrunedSourceLinks,
    RiskReport, RuntimeSignal, ScoreComponent, SearchResult, Symbol, TestTarget,
    ToolCallRecommendation,
};
use open_kioku_errors::Result;
use open_kioku_impact::ImpactEngine;
use open_kioku_storage::{HistoryStore, MetadataStore, OkStore, SearchIndex};
use open_kioku_tests::TestSelector;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub mod contract_builder;
pub use contract_builder::{ContractBuilder, PlanOrigin};

const DEFAULT_CONTEXT_LIMIT: usize = 12;
const MAX_PRIMARY_CONTEXT: usize = 8;
const MAX_SYMBOLS: usize = 8;
const MAX_VALIDATION: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum PlanFormat {
    Text,
    Markdown,
    Json,
    Toon,
    Html,
}

impl PlanFormat {
    pub fn render(&self, report: &PlanReport) -> Result<String> {
        match self {
            Self::Json => Ok(serde_json::to_string_pretty(report)?),
            Self::Toon => Ok(open_kioku_format::render_plan_toon(report)),
            Self::Html => Ok(render_html(report)),
            Self::Markdown => Ok(render_markdown(report)),
            Self::Text => Ok(render_text(report)),
        }
    }
}

/// A short, agent-facing decision derived from the complete evidence-backed plan.
///
/// The detailed [`PlanReport`] remains the source of truth. This report deliberately
/// exposes only the facts an agent needs before beginning an edit: scope, risk,
/// validation, and the limitations of the available evidence.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct PreflightReport {
    pub task: String,
    pub verdict: PreflightVerdict,
    pub confidence: Confidence,
    pub confidence_score: f32,
    pub summary: String,
    pub edit_files: Vec<PreflightFile>,
    pub likely_affected_files: Vec<PreflightFile>,
    pub validation: Vec<PreflightValidation>,
    pub risks: Vec<String>,
    pub caveats: Vec<String>,
    pub evidence_refs: Vec<String>,
    pub evidence_quality: EvidenceQuality,
    pub next_steps: Vec<String>,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum PreflightVerdict {
    SafeToStart,
    StartWithCaution,
    InsufficientEvidence,
}

impl PreflightVerdict {
    pub fn label(self) -> &'static str {
        match self {
            Self::SafeToStart => "SAFE TO START",
            Self::StartWithCaution => "START WITH CAUTION",
            Self::InsufficientEvidence => "INSUFFICIENT EVIDENCE",
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct PreflightFile {
    pub path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line_range: Option<open_kioku_core::LineRange>,
    pub reason: String,
    #[serde(default)]
    pub evidence_refs: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct PreflightValidation {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    pub reason: String,
    pub confidence: Confidence,
    #[serde(default)]
    pub evidence_refs: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum PreflightFormat {
    Text,
    Markdown,
    Json,
    Html,
    /// The decision in a kilobyte or two: the verdict, the files, the commands and the top
    /// risks, each list capped and counted. What an agent reads before it starts; the other
    /// formats carry every risk, caveat and evidence reference.
    Brief,
}

impl PreflightReport {
    pub fn from_plan(plan: &PlanReport) -> Self {
        let confidence = plan.confidence_breakdown.overall_enum;
        let insufficient = plan.primary_context.is_empty() || confidence == Confidence::Low;
        // A majority coverage gap in the language being edited is an evidence-completeness
        // fact of the same class as an unresolved import or an ambiguous edge, and a stronger
        // one: the index never read most of that language, so it cannot say what those files
        // hold. Withholding `SafeToStart` here fixes the field an agent branches on, not only
        // the label it displays. The general `Medium` -> `SafeToStart` rule is untouched.
        let coverage_gap_in_selected_language =
            plan.confidence_breakdown
                .components
                .iter()
                .any(|component| {
                    component.signal == open_kioku_core::COVERAGE_SELECTED_LANGUAGE_SIGNAL
                });
        // The task names, or names code that may be in, a pruned directory holding tracked
        // source: the index read none of it, so it cannot say what an edit there touches.
        let task_reaches_pruned_source = plan
            .confidence_breakdown
            .components
            .iter()
            .any(|component| component.signal == open_kioku_core::PRUNED_SOURCE_SIGNAL);
        let caution = !insufficient
            && (plan.risk.level.eq_ignore_ascii_case("high")
                || plan.risk.level.eq_ignore_ascii_case("critical")
                || plan.evidence_quality.unresolved_import_count > 0
                || plan.evidence_quality.ambiguous_edge_count > 0
                || coverage_gap_in_selected_language
                || task_reaches_pruned_source);
        let verdict = if insufficient {
            PreflightVerdict::InsufficientEvidence
        } else if caution {
            PreflightVerdict::StartWithCaution
        } else {
            PreflightVerdict::SafeToStart
        };

        let edit_files = preflight_files(&plan.primary_context);
        let edit_paths = edit_files
            .iter()
            .map(|file| file.path.clone())
            .collect::<BTreeSet<_>>();
        let likely_affected_files = preflight_files(&plan.impact.direct_impacts)
            .into_iter()
            .filter(|file| !edit_paths.contains(&file.path))
            .collect();
        let mut caveats = plan.confidence_breakdown.caveats.clone();
        caveats.extend(plan.confidence_breakdown.blockers.clone());
        caveats.extend(plan.evidence_quality.caveats.clone());
        caveats.sort();
        caveats.dedup();

        Self {
            task: plan.task.clone(),
            verdict,
            confidence,
            confidence_score: plan.confidence_breakdown.overall_score,
            summary: plan.summary.clone(),
            edit_files,
            likely_affected_files,
            validation: plan
                .validation
                .iter()
                .map(|test| PreflightValidation {
                    name: test.name.clone(),
                    command: test.command.clone(),
                    reason: test.reason.clone(),
                    confidence: test.confidence,
                    evidence_refs: test.evidence_refs.clone(),
                })
                .collect(),
            risks: plan.risk.reasons.clone(),
            caveats,
            evidence_refs: plan
                .evidence
                .iter()
                .map(|evidence| evidence.id.0.clone())
                .collect(),
            evidence_quality: plan.evidence_quality.clone(),
            next_steps: plan.recommended_next_steps.clone(),
        }
    }
}

fn preflight_files(results: &[SearchResult]) -> Vec<PreflightFile> {
    let mut seen = BTreeSet::new();
    results
        .iter()
        .filter(|result| seen.insert(result.path.clone()))
        .map(|result| PreflightFile {
            path: result.path.clone(),
            line_range: result.line_range.clone(),
            reason: result.match_reason.clone(),
            evidence_refs: result.derived_evidence_ids(),
        })
        .collect()
}

impl PreflightFormat {
    pub fn render(&self, report: &PreflightReport) -> Result<String> {
        match self {
            Self::Json => Ok(serde_json::to_string_pretty(report)?),
            Self::Markdown => Ok(render_preflight_markdown(report)),
            Self::Html => Ok(render_preflight_html(report)),
            Self::Text => Ok(render_preflight_text(report)),
            Self::Brief => Ok(render_preflight_brief(report)),
        }
    }
}

/// The validation commands of a preflight, each once, in the order they were selected, with
/// the tests it stands for. Several selected tests usually share one command (`cargo test`);
/// printing it once per test says nothing eight times.
fn preflight_commands(report: &PreflightReport) -> Vec<(String, Vec<&PreflightValidation>)> {
    let mut commands: Vec<(String, Vec<&PreflightValidation>)> = Vec::new();
    for validation in &report.validation {
        let command = validation
            .command
            .clone()
            .unwrap_or_else(|| validation.name.clone());
        match commands.iter_mut().find(|(known, _)| *known == command) {
            Some((_, tests)) => tests.push(validation),
            None => commands.push((command, vec![validation])),
        }
    }
    commands
}

const BRIEF_EDIT_FILES: usize = 8;
const BRIEF_AFFECTED_FILES: usize = 8;
const BRIEF_COMMANDS: usize = 4;
const BRIEF_TEST_NAMES: usize = 3;
const BRIEF_RISKS: usize = 3;
const BRIEF_LINE_CHARS: usize = 200;
const BRIEF_PATH_CHARS: usize = 96;
const BRIEF_COMMAND_CHARS: usize = 96;
const BRIEF_NAME_CHARS: usize = 48;

/// `text` cut to its last `max` characters, with an ellipsis in front when cut: the end of a
/// path is the part that names the file.
fn brief_clip_start(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    let mut clipped = String::from("…");
    clipped.extend(text.chars().skip(count - max.saturating_sub(1)));
    clipped
}

/// `text` cut to `max` characters on a character boundary, with an ellipsis when cut.
fn brief_clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut clipped: String = text.chars().take(max.saturating_sub(1)).collect();
    clipped.push('…');
    clipped
}

fn write_brief_files(out: &mut String, heading: &str, files: &[PreflightFile], max: usize) {
    if files.is_empty() {
        out.push_str(&format!("{heading}: none confirmed\n"));
        return;
    }
    let shown = files.len().min(max);
    if shown < files.len() {
        out.push_str(&format!("{heading} ({} of {}):\n", shown, files.len()));
    } else {
        out.push_str(&format!("{heading} ({}):\n", files.len()));
    }
    for file in &files[..shown] {
        let range = file
            .line_range
            .as_ref()
            .map(|range| format!(":{}-{}", range.start, range.end))
            .unwrap_or_default();
        out.push_str(&format!(
            "  {}{}\n",
            brief_clip_start(&file.path.display().to_string(), BRIEF_PATH_CHARS),
            range
        ));
    }
}

fn render_preflight_brief(report: &PreflightReport) -> String {
    let mut out = format!(
        "{} — {} confidence ({:.2})\n{}\n",
        report.verdict.label(),
        confidence_label(report.confidence),
        report.confidence_score,
        brief_clip(&report.summary, BRIEF_LINE_CHARS)
    );
    write_brief_files(&mut out, "Edit", &report.edit_files, BRIEF_EDIT_FILES);
    write_brief_files(
        &mut out,
        "Likely affected",
        &report.likely_affected_files,
        BRIEF_AFFECTED_FILES,
    );
    let commands = preflight_commands(report);
    if commands.is_empty() {
        out.push_str("Run: no test target was identified; validate manually.\n");
    } else {
        out.push_str("Run:\n");
        for (command, tests) in commands.iter().take(BRIEF_COMMANDS) {
            let names = tests
                .iter()
                .filter(|test| test.name != *command)
                .take(BRIEF_TEST_NAMES)
                .map(|test| brief_clip(&test.name, BRIEF_NAME_CHARS))
                .collect::<Vec<_>>();
            let command = brief_clip(command, BRIEF_COMMAND_CHARS);
            let named = tests.iter().filter(|test| test.name != *command).count();
            if names.is_empty() {
                out.push_str(&format!("  {command}\n"));
            } else {
                let more = named.saturating_sub(names.len());
                out.push_str(&format!(
                    "  {command}  (selected: {}{})\n",
                    names.join(", "),
                    if more > 0 {
                        format!(", and {more} more")
                    } else {
                        String::new()
                    }
                ));
            }
        }
        if commands.len() > BRIEF_COMMANDS {
            out.push_str(&format!(
                "  and {} more command(s)\n",
                commands.len() - BRIEF_COMMANDS
            ));
        }
    }
    if !report.risks.is_empty() {
        let shown = report.risks.len().min(BRIEF_RISKS);
        if shown < report.risks.len() {
            out.push_str(&format!("Risks ({} of {}):\n", shown, report.risks.len()));
        } else {
            out.push_str("Risks:\n");
        }
        for risk in &report.risks[..shown] {
            out.push_str(&format!("  - {}\n", brief_clip(risk, BRIEF_LINE_CHARS)));
        }
    }
    if !report.caveats.is_empty() {
        out.push_str(&format!(
            "Caveats: {} about how complete this evidence is.\n",
            report.caveats.len()
        ));
    }
    out.push_str(
        "This is the short form. The text and markdown forms list every risk and caveat; the \
         full plan adds the evidence behind each file.\n",
    );
    out
}

fn render_preflight_text(report: &PreflightReport) -> String {
    let mut out = format!(
        "{} — {} confidence ({:.2})\n{}\n",
        report.verdict.label(),
        confidence_label(report.confidence),
        report.confidence_score,
        report.summary
    );
    write_preflight_files_text(&mut out, "Edit", &report.edit_files);
    write_preflight_files_text(&mut out, "Likely affected", &report.likely_affected_files);
    out.push_str("Run:\n");
    if report.validation.is_empty() {
        out.push_str("  - No test target was identified; validate manually before merging.\n");
    } else {
        for (command, tests) in preflight_commands(report) {
            if tests.len() > 1 {
                out.push_str(&format!(
                    "  - {command}  ({} selected tests)\n",
                    tests.len()
                ));
            } else {
                out.push_str(&format!("  - {command}\n"));
            }
        }
    }
    if !report.risks.is_empty() {
        out.push_str("Risks:\n");
        for risk in &report.risks {
            out.push_str(&format!("  - {risk}\n"));
        }
    }
    if !report.caveats.is_empty() {
        out.push_str("Caveats:\n");
        for caveat in &report.caveats {
            out.push_str(&format!("  - {caveat}\n"));
        }
    }
    out
}

fn write_preflight_files_text(out: &mut String, heading: &str, files: &[PreflightFile]) {
    out.push_str(&format!("{heading}:\n"));
    if files.is_empty() {
        out.push_str("  - none confirmed\n");
        return;
    }
    for file in files {
        let range = file
            .line_range
            .as_ref()
            .map(|range| format!(":{}-{}", range.start, range.end))
            .unwrap_or_default();
        out.push_str(&format!("  - {}{}\n", file.path.display(), range));
    }
}

fn render_preflight_markdown(report: &PreflightReport) -> String {
    let mut out = format!(
        "# Preflight: {}\n\n## {} — {} confidence ({:.2})\n\n{}\n\n",
        report.task,
        report.verdict.label(),
        confidence_label(report.confidence),
        report.confidence_score,
        report.summary
    );
    write_preflight_files_markdown(&mut out, "Edit", &report.edit_files);
    write_preflight_files_markdown(&mut out, "Likely affected", &report.likely_affected_files);
    out.push_str("## Run\n\n");
    for (command, tests) in preflight_commands(report) {
        // One line per command. The reason is the first selected test's; the tests a shared
        // command stands for are named under it.
        out.push_str(&format!("- `{command}` — {}\n", tests[0].reason));
        if tests.len() > 1 {
            for test in &tests {
                out.push_str(&format!("  - `{}`\n", test.name));
            }
        }
    }
    write_markdown_section(&mut out, "Risks", &report.risks);
    write_markdown_section(&mut out, "Caveats", &report.caveats);
    if !report.evidence_refs.is_empty() {
        out.push_str("## Evidence\n\n");
        for evidence in &report.evidence_refs {
            out.push_str(&format!("- `{evidence}`\n"));
        }
    }
    out
}

fn confidence_label(confidence: Confidence) -> &'static str {
    match confidence {
        Confidence::Low => "low",
        Confidence::Medium => "medium",
        Confidence::High => "high",
        Confidence::Exact => "exact",
    }
}

fn write_preflight_files_markdown(out: &mut String, heading: &str, files: &[PreflightFile]) {
    out.push_str(&format!("## {heading}\n\n"));
    if files.is_empty() {
        out.push_str("- None confirmed.\n\n");
        return;
    }
    for file in files {
        let range = file
            .line_range
            .as_ref()
            .map(|range| format!(":{}-{}", range.start, range.end))
            .unwrap_or_default();
        out.push_str(&format!(
            "- `{}`{} — {}\n",
            file.path.display(),
            range,
            file.reason
        ));
    }
    out.push('\n');
}

fn write_markdown_section(out: &mut String, heading: &str, items: &[String]) {
    if items.is_empty() {
        return;
    }
    out.push_str(&format!("## {heading}\n\n"));
    for item in items {
        out.push_str(&format!("- {item}\n"));
    }
    out.push('\n');
}

fn render_preflight_html(report: &PreflightReport) -> String {
    let markdown = render_preflight_markdown(report);
    format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>Open Kioku Preflight</title><style>body{{font-family:ui-sans-serif,system-ui,sans-serif;max-width:800px;margin:3rem auto;padding:0 1.25rem;line-height:1.5;color:#17202a}}code{{background:#eef2f7;padding:.1rem .25rem;border-radius:.25rem}}pre{{white-space:pre-wrap}}</style><pre>{}</pre></html>",
        html_escape(&markdown)
    )
}

pub struct PlanEngine<'a> {
    store: &'a dyn OkStore,
    search_index: Option<&'a dyn SearchIndex>,
    history_store: Option<&'a dyn HistoryStore>,
    memory_facts: Vec<MemorySearchResult>,
    memory_enabled: bool,
    repository_root: Option<&'a std::path::Path>,
}

impl<'a> PlanEngine<'a> {
    pub fn new(store: &'a dyn OkStore) -> Self {
        Self {
            store,
            search_index: None,
            history_store: None,
            memory_facts: Vec::new(),
            memory_enabled: false,
            repository_root: None,
        }
    }

    /// The root of the repository the plan is for, where pruned-directory evidence is read;
    /// see [`ContextPackBuilder::with_repository_root`].
    pub fn with_repository_root(mut self, root: Option<&'a std::path::Path>) -> Self {
        self.repository_root = root;
        self
    }

    pub fn with_search_index(mut self, search_index: Option<&'a dyn SearchIndex>) -> Self {
        self.search_index = search_index;
        self
    }

    pub fn with_history_store(mut self, history_store: Option<&'a dyn HistoryStore>) -> Self {
        self.history_store = history_store;
        self
    }

    pub fn with_memory_facts(mut self, memory_facts: Vec<MemorySearchResult>) -> Self {
        self.memory_facts = memory_facts;
        self
    }

    /// Whether the repository has enabled memory (`[memory] enabled`). A plan
    /// only recommends a tool call the caller can actually see in its tool
    /// inventory: memory facts stay readable either way, but a recommendation
    /// naming a tool absent from `tools/list` gives an agent no way to tell a
    /// gated name from a stale one.
    pub fn with_memory_enabled(mut self, memory_enabled: bool) -> Self {
        self.memory_enabled = memory_enabled;
        self
    }

    pub fn plan(&self, task: &str, limit: usize) -> Result<PlanReport> {
        let context_limit = limit.clamp(1, 100);
        let context = ContextPackBuilder::new(self.store)
            .with_history_store(self.history_store)
            .with_repository_root(self.repository_root)
            .build(task, context_limit)?;
        self.plan_from_context(task, context_limit, context)
    }

    pub fn plan_from_context(
        &self,
        task: &str,
        limit: usize,
        context: ContextPack,
    ) -> Result<PlanReport> {
        let context_limit = limit.clamp(1, 100);
        let mut primary_context = context
            .primary_files
            .iter()
            .take(MAX_PRIMARY_CONTEXT.min(context_limit))
            .cloned()
            .collect::<Vec<_>>();
        for result in &mut primary_context {
            result.reconcile_score_breakdown();
        }
        let impact_target = impact_target(&primary_context);
        let mut impact = self.impact_for_primary_context(task, impact_target, &context)?;
        if impact.architecture_policy.is_none() {
            impact.architecture_policy = context.architecture_policy.clone();
        }
        impact.reconcile_score_breakdown();
        let (
            ValidationSelection {
                selected: mut validation,
                omitted_by_cap,
            },
            withheld_helpers,
        ) = self.validation_for_context(task, &primary_context, &context)?;
        let validation_omitted_ids = omitted_by_cap
            .into_iter()
            .map(|test| test.id)
            .collect::<Vec<_>>();
        for test in &mut validation {
            test.reconcile_score_breakdown();
        }
        let unmatched_anchors = open_kioku_core::unmatched_named_anchors(task, &primary_context);
        let mut risk = merge_risk(
            &context.risk_report,
            &impact.risk_report,
            primary_context.is_empty(),
            &unmatched_anchors,
            &open_kioku_core::weak_named_anchors(task),
        );
        // The context pack already carries its own impact evidence; the plan's impact report
        // re-derives the same `impact:<path>` and bounded-search records.
        let evidence = open_kioku_core::dedupe_evidence_by_id(
            context
                .evidence
                .iter()
                .chain(impact.evidence.iter())
                .cloned(),
        );
        let exact_reference_count = exact_reference_count(
            &context.retrieval_diagnostics,
            &primary_context,
            &impact,
            &evidence,
        );
        // One manifest read serves evidence quality and the coverage verdict `repo_status`
        // reports: an absence among files the index never read is not evidence.
        let manifest = self.store.manifest()?;
        // A manifest with no coverage record is reported as unavailable, never as full coverage.
        let coverage = manifest
            .as_ref()
            .and_then(|manifest| manifest.quality.coverage.as_ref())
            .map_or(CoverageInput::Unavailable, |coverage| {
                CoverageInput::Recorded(coverage.gaps())
            });
        let primary_languages = open_kioku_context::primary_language_keys(
            self.store,
            coverage.gaps(),
            &primary_context,
        )?;
        // The pack's own links when it still holds the selection they came from: the evidence
        // is gathered once per plan, not again here.
        let pruned_source = match context
            .pruned_source
            .as_ref()
            .and_then(|memo| memo.links_for(&context.primary_files, &context.supporting_files))
        {
            Some(links) => links.clone(),
            None => match manifest
                .as_ref()
                .and_then(|manifest| manifest.quality.coverage.as_ref())
            {
                Some(record) => open_kioku_context::pruned_source_links(
                    self.store,
                    record,
                    task,
                    &context.primary_files,
                    &context.supporting_files,
                    self.repository_root,
                ),
                None => PrunedSourceLinks::default(),
            },
        };
        let mut evidence_quality = evidence_quality_for_store(
            self.store,
            manifest.as_ref(),
            context.architecture_policy.as_ref(),
        )?;
        // The manifest flag is SCIP-only; the plan may have found exact references through
        // an exact-authority anchor or an indexed occurrence, and must not report both
        // `exact_references 1.00` and "exact evidence is unavailable".
        evidence_quality.record_exact_references(exact_reference_count);
        apply_evidence_quality_caveats(&mut risk, &evidence_quality);
        if let Some(reason) = coverage_gap_risk_reason(
            coverage.gaps(),
            &unmatched_anchors,
            &open_kioku_core::weak_named_anchors(task),
        ) {
            if !risk.reasons.contains(&reason) {
                risk.reasons.push(reason);
            }
        }
        if let Some(reason) = pruned_source.risk_reason() {
            if !risk.reasons.contains(&reason) {
                risk.reasons.push(reason);
            }
        }
        // A disclosure, not a confidence input: the cap drops targets because the change has
        // many tests, and nothing about the planned ones is less certain for it.
        if let Some(reason) = validation_cap_reason(validation_omitted_ids.len()) {
            risk.reasons.push(reason);
        }
        // A disclosure too: a test-file callable that matched no discovery rule may still be a
        // test a configured runner collects, so it reads as withheld, never as absent.
        let withheld_disclosure = withheld_validation_disclosure(
            withheld_helpers,
            validation.is_empty(),
            manifest.as_ref(),
        );
        if let Some(reason) = &withheld_disclosure {
            risk.reasons.push(reason.clone());
        }
        if let Some(caveat) = manifest
            .as_ref()
            .and_then(|manifest| manifest.snapshot.as_ref())
            .and_then(open_kioku_core::SnapshotProvenance::caveat)
        {
            if !risk.reasons.contains(&caveat) {
                risk.reasons.push(caveat);
            }
        }
        let relevant_symbols = context
            .primary_symbols
            .iter()
            .take(MAX_SYMBOLS)
            .cloned()
            .collect::<Vec<_>>();
        // A symbol names its file by id, a path hash; the boundary names files by path. A symbol
        // whose file the store does not know cannot be placed in the boundary and is left out.
        let symbol_paths = file_paths_by_id(
            self.store,
            relevant_symbols.iter().map(|symbol| &symbol.file_id),
        )?;
        let located_symbols = relevant_symbols
            .iter()
            .filter_map(|symbol| {
                symbol_paths
                    .get(&symbol.file_id)
                    .map(|path| (path.as_path(), symbol))
            })
            .collect::<Vec<_>>();
        let recommended_change_boundary = change_boundary(
            &primary_context,
            &located_symbols,
            &impact,
            &context.recommended_change_boundary,
            manifest
                .as_ref()
                .and_then(|manifest| manifest.quality.coverage.as_ref()),
        );
        let recommended_next_steps = next_steps(
            &primary_context,
            &impact,
            &validation,
            validation_omitted_ids.len(),
            withheld_disclosure.as_deref(),
            &self.memory_facts,
        );
        let tool_calls = tool_calls(
            task,
            impact_target,
            !self.memory_facts.is_empty(),
            self.memory_enabled,
        );
        // Negative evidence is built first: the confidence breakdown counts the items it
        // lists, so the blocker it reports is traceable to the list the plan publishes.
        let negative_evidence = negative_evidence_for_plan(PlanNegativeEvidenceInputs {
            task,
            context: &context,
            primary_context: &primary_context,
            impact: &impact,
            validation: &validation,
            exact_reference_count,
            unmatched_anchors: &unmatched_anchors,
            coverage: &coverage,
            pruned_source: &pruned_source,
        });
        let history_components =
            history_score_components_for_plan(&primary_context, &impact, &validation);
        let summary = summary(
            task,
            &primary_context,
            &impact,
            &validation,
            &risk,
            &self.memory_facts,
            history_components.len(),
        );
        let score_breakdown = plan_score_breakdown(&risk, &history_components);
        let mut confidence_breakdown = confidence_for_plan(PlanConfidenceInputs {
            task,
            primary_context: &primary_context,
            impact: &impact,
            validation: &validation,
            negative_evidence: &negative_evidence,
            exact_reference_count,
            unmatched_anchors: &unmatched_anchors,
            boundary: &recommended_change_boundary,
            evidence: &evidence,
            context_runtime_signal_count: context.runtime_signals.len(),
            coverage: &coverage,
            primary_language_keys: &primary_languages,
            pruned_source: &pruned_source,
        });
        apply_evidence_quality_to_confidence(
            &mut confidence_breakdown,
            &evidence_quality,
            exact_reference_count,
        );
        let mut confidence_summary = confidence_summary(&confidence_breakdown);
        // RI3.7: the plan states its relationship claims with their authority split rather
        // than presenting heuristic dependents as certainty.
        if let Some(relationships) = relationship_evidence_summary(&impact) {
            confidence_summary = format!("{confidence_summary} {relationships}");
        }
        let evidence_by_section = evidence_by_section(
            &primary_context,
            &impact,
            &validation,
            &recommended_change_boundary,
            &negative_evidence,
            &history_components,
        );

        let mut report = PlanReport {
            task: task.into(),
            summary,
            primary_context,
            relevant_symbols,
            impact,
            validation,
            risk,
            recommended_change_boundary,
            recommended_next_steps,
            tool_calls,
            memory_facts: self.memory_facts.clone(),
            runtime_signals: context.runtime_signals.clone(),
            architecture_policy: context.architecture_policy.clone(),
            evidence,
            evidence_by_section,
            negative_evidence,
            confidence_summary,
            confidence_breakdown,
            score_breakdown,
            evidence_quality,
            validation_omitted: validation_omitted_ids.len(),
            validation_omitted_ids,
        };
        report.reconcile_score_breakdown();
        Ok(report)
    }

    fn impact_for_primary_context(
        &self,
        task: &str,
        impact_target: Option<&SearchResult>,
        context: &ContextPack,
    ) -> Result<ImpactReport> {
        if context_has_bounded_impact(context) {
            let evidence = context
                .evidence
                .iter()
                .filter(|evidence| evidence.id.0 == "context:bounded-search")
                .cloned()
                .collect::<Vec<_>>();
            return Ok(ImpactReport {
                direct_impacts_omitted: 0,
                indirect_impacts_omitted: 0,
                proven_impact: Vec::new(),
                proven_impact_omitted: 0,
                proven_impact_omitted_files: 0,
                possible_impact: Vec::new(),
                possible_impact_omitted: 0,
                possible_impact_omitted_files: 0,
                relationship_impact_caveats: Vec::new(),
                relationship_impact_reads: None,
                target: impact_target
                    .map(|target| target.path.display().to_string())
                    .unwrap_or_else(|| task.into()),
                direct_impacts: context.supporting_files.clone(),
                indirect_impacts: Vec::new(),
                risk_report: context.risk_report.clone(),
                evidence,
                architecture_policy: context.architecture_policy.clone(),
                score_breakdown: vec![ScoreComponent::single(
                    "bounded_context_impact",
                    context.risk_report.score,
                    vec!["context:bounded-search".into()],
                    "bounded context reused persisted supporting files",
                )],
            });
        }
        if let Some(target) = impact_target {
            ImpactEngine::new(self.store as &dyn MetadataStore)
                .with_search_index(self.search_index)
                .with_history_store(self.history_store)
                .with_graph_store(Some(self.store as &dyn open_kioku_storage::GraphStore))
                .for_file(&target.path)
        } else {
            Ok(ImpactReport {
                direct_impacts_omitted: 0,
                indirect_impacts_omitted: 0,
                proven_impact: Vec::new(),
                proven_impact_omitted: 0,
                proven_impact_omitted_files: 0,
                possible_impact: Vec::new(),
                possible_impact_omitted: 0,
                possible_impact_omitted_files: 0,
                relationship_impact_caveats: Vec::new(),
                relationship_impact_reads: None,
                target: task.into(),
                direct_impacts: Vec::new(),
                indirect_impacts: Vec::new(),
                risk_report: context.risk_report.clone(),
                evidence: context.evidence.clone(),
                architecture_policy: context.architecture_policy.clone(),
                score_breakdown: vec![ScoreComponent::single(
                    "context_risk_fallback",
                    context.risk_report.score,
                    context
                        .evidence
                        .iter()
                        .map(|evidence| evidence.id.0.clone())
                        .collect(),
                    "no primary impact target; using context risk",
                )],
            })
        }
    }

    fn validation_for_context(
        &self,
        task: &str,
        primary_context: &[SearchResult],
        context: &ContextPack,
    ) -> Result<(ValidationSelection, usize)> {
        let mut candidates = context.validation_plan.tests.clone();
        let selector = TestSelector::new(self.store as &dyn MetadataStore);
        // Test-file callables near the change that match no runner discovery rule are withheld,
        // and counted so the plan says so instead of reporting that no tests exist.
        let mut withheld_helper_ids = std::collections::BTreeSet::new();
        for result in validation_source_results(primary_context)
            .into_iter()
            .take(5)
        {
            let (selected, withheld) =
                selector.for_changed_path_with_withheld(&result.path, MAX_VALIDATION)?;
            candidates.extend(selected);
            withheld_helper_ids.extend(
                withheld
                    .into_iter()
                    .filter(|test| {
                        test.validation_exclusion()
                            == Some(open_kioku_core::TestExclusionReason::Helper)
                    })
                    .map(|test| test.id),
            );
        }
        // So is one whose name shares a word with the task, wherever its file is.
        withheld_helper_ids.extend(open_kioku_context::withheld_helper_ids_for_task(
            self.store as &dyn MetadataStore,
            task,
        )?);
        let paths = validation_target_paths(self.store, &candidates)?;
        Ok((
            select_validation_targets(candidates, &paths),
            withheld_helper_ids.len(),
        ))
    }
}

/// Every target a surface may legitimately recommend: the shared predicate, deduplicated by id,
/// and nothing else. `ok plan` and `ok verify` agree on what counts as a test through this, so a
/// planned repository cannot collect `missing_test` findings for targets the predicate rejects.
pub fn plausible_validation_targets(tests: Vec<TestTarget>) -> Vec<TestTarget> {
    let mut seen = std::collections::BTreeSet::new();
    tests
        .into_iter()
        .filter(is_plausible_test)
        .filter(|test| seen.insert(test.id.clone()))
        .collect()
}

/// A class-like name is usually a suite (`LedgerServiceTests`) worth preferring over the methods
/// beside it.
fn is_class_like_test(test: &TestTarget) -> bool {
    test.name.len() > 8
        && test
            .name
            .chars()
            .next()
            .map(|character| character.is_uppercase())
            .unwrap_or(false)
        && test.name.chars().any(|character| character.is_lowercase())
}

fn tier_rank(test: &TestTarget) -> u8 {
    match test.selection_tier {
        open_kioku_core::TestSelectionTier::Required => 0,
        open_kioku_core::TestSelectionTier::Recommended => 1,
        open_kioku_core::TestSelectionTier::Optional => 2,
    }
}

/// The plan's validation after its bound, and the targets that bound alone dropped.
#[derive(Debug, Clone, Default)]
pub struct ValidationSelection {
    pub selected: Vec<TestTarget>,
    /// Targets that passed the predicate and the per-file suite preference but fell past
    /// `MAX_VALIDATION`. Targets those earlier steps removed are different decisions and are not
    /// here: a reader matching the plan's disclosed count against `ok verify` findings must see
    /// only what the cap cut.
    pub omitted_by_cap: Vec<TestTarget>,
}

/// The paths of the files `tests` live in, keyed for [`select_validation_targets`]. A file the
/// store does not know is left out, and its targets then tie on ids alone. `ok verify` reads
/// the paths its test findings report from the same map, so a left-out file reports none.
pub fn validation_target_paths(
    store: &dyn MetadataStore,
    tests: &[TestTarget],
) -> Result<BTreeMap<FileId, PathBuf>> {
    file_paths_by_id(store, tests.iter().map(|test| &test.file_id))
}

/// The store's path for each distinct file id in `file_ids`; an id the store does not know is
/// left out.
fn file_paths_by_id<'f>(
    store: &dyn MetadataStore,
    file_ids: impl IntoIterator<Item = &'f FileId>,
) -> Result<BTreeMap<FileId, PathBuf>> {
    let mut paths = BTreeMap::new();
    for file_id in file_ids {
        if paths.contains_key(file_id) {
            continue;
        }
        if let Some(file) = store.file_by_id(file_id)? {
            paths.insert(file_id.clone(), file.path);
        }
    }
    Ok(paths)
}

/// The validation a plan records: plausible targets, the per-file preference for a suite name,
/// ordered by selection tier before confidence so the cap keeps the best-evidenced targets, and
/// the plan's bound. This narrowing is the plan's alone. `ok verify` shares the predicate through
/// [`plausible_validation_targets`] but never these bounds: a capped recommendation would let
/// exit 0 mean "the first few recommendations were planned". What the bound drops is returned,
/// not discarded, so the plan can disclose it.
///
/// Targets that tie on tier, confidence and name are ordered the way the test selector orders
/// them: by the test file's path (from `paths`), then the target's line range, then file and
/// target id. Grouping by file id left such ties in file-id order, a path hash, so which of them
/// the cap kept could not be read off the source tree.
pub fn select_validation_targets(
    tests: Vec<TestTarget>,
    paths: &BTreeMap<FileId, PathBuf>,
) -> ValidationSelection {
    let mut by_file: BTreeMap<FileId, Vec<TestTarget>> = BTreeMap::new();
    for test in plausible_validation_targets(tests) {
        by_file.entry(test.file_id.clone()).or_default().push(test);
    }

    let mut selected = Vec::new();
    for (_, mut file_tests) in by_file {
        // In a file that registers its tests by call, the class-like name is a helper
        // (`TestWrapper`), not a suite, and preferring it would drop the tests themselves.
        let registers_by_call = file_tests.iter().any(|test| test.is_registration_call());
        if !registers_by_call && file_tests.iter().any(is_class_like_test) {
            file_tests.retain(is_class_like_test);
        }
        selected.extend(file_tests);
    }

    let position = |test: &TestTarget| {
        (
            paths.get(&test.file_id),
            test.range.as_ref().map(|range| (range.start, range.end)),
        )
    };
    selected.sort_by(|left, right| {
        tier_rank(left)
            .cmp(&tier_rank(right))
            .then_with(|| right.confidence.score().total_cmp(&left.confidence.score()))
            .then_with(|| left.name.cmp(&right.name))
            .then_with(|| position(left).cmp(&position(right)))
            .then_with(|| left.file_id.0.cmp(&right.file_id.0))
            .then_with(|| left.id.cmp(&right.id))
    });
    let omitted_by_cap = if selected.len() > MAX_VALIDATION {
        selected.split_off(MAX_VALIDATION)
    } else {
        Vec::new()
    };
    ValidationSelection {
        selected,
        omitted_by_cap,
    }
}

/// The risk reason a plan carries when its validation bound dropped plausible targets. Absent
/// under the cap, so its presence is itself the signal.
fn validation_cap_reason(omitted: usize) -> Option<String> {
    match omitted {
        0 => None,
        1 => Some(format!(
            "validation selection capped at {MAX_VALIDATION} targets; 1 further plausible target was not planned"
        )),
        _ => Some(format!(
            "validation selection capped at {MAX_VALIDATION} targets; {omitted} further plausible targets were not planned"
        )),
    }
}

pub fn is_plausible_test(test: &TestTarget) -> bool {
    // Provenance decides whenever the index knows where the target came from: a JUnit `@Test`
    // method (`shouldRoundHalfUp`) and a registered test ("rounds half up") are both tests no
    // name heuristic recognises, while a disabled registration and a test-file helper the
    // runner never discovers (`setUp`, `withTempRepo`) are not evidence. The heuristics below
    // judge only targets matched outside a test file, by annotation or naming convention.
    if test.has_test_provenance() {
        return test.counts_as_validation_evidence();
    }
    let name = &test.name;
    // Filter out screaming snake case constants like AD_DOMAIN
    let is_screaming_snake = name
        .chars()
        .all(|c| c.is_uppercase() || c == '_' || c.is_numeric())
        && name.chars().any(|c| c.is_alphabetic());
    if is_screaming_snake {
        return false;
    }
    if is_generic_validation_test(name) {
        return false;
    }

    // Always keep explicit/confident test names
    let is_test_named = name.ends_with("Tests")
        || name.ends_with("Test")
        || name.ends_with("IT")
        || name.ends_with("Spec")
        || name.starts_with("test")
        || name.starts_with("test_")
        || name.contains("Test")
        || name.contains("test");

    // Keep class-like names (PascalCase with >8 chars)
    let is_class_like = name.len() > 8
        && name
            .chars()
            .next()
            .map(|c| c.is_uppercase())
            .unwrap_or(false)
        && name.chars().any(|c| c.is_lowercase());

    // Keep snake_case names (like login_returns_valid_token, typical in Rust/Python/Go tests)
    let is_snake_case_func = name
        .chars()
        .next()
        .map(|c| c.is_lowercase())
        .unwrap_or(false)
        && name.contains('_');

    is_test_named || is_class_like || is_snake_case_func
}

fn is_generic_validation_test(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "validationtest" | "validationtests" | "validatortest" | "validatortests"
    )
}

fn context_has_bounded_impact(context: &ContextPack) -> bool {
    context
        .evidence
        .iter()
        .any(|evidence| evidence.id.0 == "context:bounded-search")
}

/// `unmatched` anchors split into (hyphenated task words, identifiers), each in task order.
/// Context publishes the same split, so the two surfaces word an anchor miss identically.
fn split_unmatched_anchors<'a>(
    unmatched: &'a [String],
    weak_anchors: &[String],
) -> (Vec<&'a str>, Vec<&'a str>) {
    unmatched
        .iter()
        .map(String::as_str)
        .partition(|anchor| weak_anchors.iter().any(|weak| weak == anchor))
}

/// A hyphenated word the index does not hold may be prose, so the reason never calls it an
/// identifier.
fn anchor_miss_reason(identifiers: &[&str], words: &[&str]) -> String {
    let mut parts = Vec::new();
    if !identifiers.is_empty() {
        parts.push(format!(
            "task identifier(s) spelled by no selected context: {}",
            identifiers.join(", ")
        ));
    }
    if !words.is_empty() {
        parts.push(format!(
            "hyphenated task word(s) spelled by no selected context: {}",
            words.join(", ")
        ));
    }
    parts.join("; ")
}

/// With a majority coverage gap the index never read most of a language, so a name it does
/// not hold is not thereby absent from the repository; beside a pruned directory holding
/// tracked source that the task reaches, the probe names that directory instead. Worded as the
/// context pack words it.
fn anchor_miss_probe(
    identifiers: &[&str],
    excluded_source: bool,
    pruned_source: &PrunedSourceLinks,
) -> String {
    if identifiers.is_empty() {
        "Run `ok search <word>` for each hyphenated word; a word the index does not hold may be ordinary prose rather than a name in this repository.".into()
    } else if let Some(probe) = pruned_source.anchor_probe(excluded_source) {
        probe
    } else if excluded_source {
        "Run `ok search <identifier>` for each name; the index excluded most of a language's source (see the `coverage` negative evidence), so a name it does not hold may be defined in those files.".into()
    } else {
        "Run `ok search <identifier>` for each name; a name the index does not hold either does not exist in this repository or needs `ok index`.".into()
    }
}

/// A named task identifier the top context does not spell, beside a language the index
/// mostly never read: the risk names the exclusion as a likely cause, so "did not match" is
/// not read as absence.
fn coverage_gap_risk_reason(
    gaps: &[CoverageGap],
    unmatched_anchors: &[String],
    weak_anchors: &[String],
) -> Option<String> {
    let (_, identifiers) = split_unmatched_anchors(unmatched_anchors, weak_anchors);
    let majority = gaps
        .iter()
        .filter(|gap| gap.is_source_majority())
        .map(CoverageGap::summary)
        .collect::<Vec<_>>();
    if identifiers.is_empty() || majority.is_empty() {
        return None;
    }
    Some(format!(
        "low confidence: named task anchor(s) {} may be defined in source the index excluded: {}",
        identifiers.join(", "),
        majority.join(", ")
    ))
}

fn merge_risk(
    context: &RiskReport,
    impact: &RiskReport,
    no_matches: bool,
    unmatched_anchors: &[String],
    weak_anchors: &[String],
) -> RiskReport {
    if no_matches {
        return RiskReport {
            level: "unknown".into(),
            score: 0.0,
            reasons: vec!["no matching indexed context found for the task".into()],
        };
    }

    let mut reasons = impact.reasons.clone();
    for reason in &context.reasons {
        if !reasons.contains(reason) {
            reasons.push(reason.clone());
        }
    }
    if !unmatched_anchors.is_empty() {
        let (words, identifiers) = split_unmatched_anchors(unmatched_anchors, weak_anchors);
        let mut parts = Vec::new();
        if !identifiers.is_empty() {
            parts.push(format!(
                "top context did not match named task anchor(s): {}",
                identifiers.join(", ")
            ));
        }
        if !words.is_empty() {
            parts.push(format!(
                "top context did not spell hyphenated task word(s): {}",
                words.join(", ")
            ));
        }
        reasons.push(format!("low confidence: {}", parts.join("; ")));
    }

    let score = if unmatched_anchors.is_empty() {
        impact.score.max(context.score)
    } else {
        impact.score.max(context.score).max(0.45)
    };
    let level = if score > 0.6 {
        "high"
    } else if score > 0.25 {
        "medium"
    } else {
        "low"
    };

    RiskReport {
        level: level.into(),
        score,
        reasons,
    }
}

fn plan_score_breakdown(
    risk: &RiskReport,
    history_components: &[ScoreComponent],
) -> Vec<ScoreComponent> {
    let mut components = Vec::new();
    let reason_ids = risk
        .reasons
        .iter()
        .enumerate()
        .map(|(index, _)| format!("risk:reason:{index}"))
        .collect::<Vec<_>>();
    let history_total = history_components
        .iter()
        .map(|component| component.contribution.max(0.0))
        .sum::<f32>()
        .min(risk.score);
    components.push(ScoreComponent::single(
        "plan_risk_score",
        (risk.score - history_total).max(0.0),
        reason_ids,
        format!(
            "plan risk is `{}` from merged context and impact risk",
            risk.level
        ),
    ));
    components.extend(history_components.iter().cloned());
    components
}

/// Inputs to the plan confidence calculation, grouped rather than passed
/// positionally - adding `task` took the list past the point where argument
/// order is memorable, and these are all facets of one plan.
struct PlanConfidenceInputs<'a> {
    task: &'a str,
    primary_context: &'a [SearchResult],
    impact: &'a ImpactReport,
    validation: &'a [TestTarget],
    negative_evidence: &'a [NegativeEvidence],
    exact_reference_count: usize,
    unmatched_anchors: &'a [String],
    boundary: &'a ChangeBoundary,
    evidence: &'a [open_kioku_core::Evidence],
    context_runtime_signal_count: usize,
    coverage: &'a CoverageInput,
    primary_language_keys: &'a [String],
    pruned_source: &'a PrunedSourceLinks,
}

fn confidence_for_plan(inputs: PlanConfidenceInputs<'_>) -> ConfidenceBreakdown {
    let PlanConfidenceInputs {
        task,
        primary_context,
        impact,
        validation,
        negative_evidence,
        exact_reference_count,
        unmatched_anchors,
        boundary,
        evidence,
        context_runtime_signal_count,
        coverage,
        primary_language_keys,
        pruned_source,
    } = inputs;
    ConfidenceBreakdown::from_signals(ConfidenceSignalInput {
        task_relevance: open_kioku_core::task_relevance_score(task, primary_context),
        primary_file_count: primary_context.len(),
        evidence_count: open_kioku_core::distinct_evidence_count(evidence),
        exact_reference_count,
        validation_count: validation.len(),
        validation_with_command_count: validation
            .iter()
            .filter(|test| test.command.is_some())
            .count(),
        negative_evidence_count: open_kioku_core::negative_evidence_signal_count(negative_evidence),
        allowed_file_count: boundary.allowed_files.len(),
        runtime_signal_count: context_runtime_signal_count
            + runtime_signal_count(primary_context)
            + runtime_signal_count(&impact.direct_impacts)
            + runtime_signal_count(&impact.indirect_impacts)
            + evidence
                .iter()
                .filter(|item| item.source_type == open_kioku_core::EvidenceSourceType::Runtime)
                .count(),
        named_anchor_count: open_kioku_core::named_anchors(task).len(),
        unmatched_anchors: unmatched_anchors.to_vec(),
        weak_anchors: open_kioku_core::weak_named_anchors(task),
        coverage: coverage.clone(),
        primary_language_keys: primary_language_keys.to_vec(),
        pruned_source: pruned_source.clone(),
    })
}

/// Inputs to the plan's negative-evidence list, grouped rather than passed positionally:
/// the coverage verdict took the argument list past the point where order is memorable, and
/// these are all facets of one plan. The context pack groups its own the same way.
struct PlanNegativeEvidenceInputs<'a> {
    task: &'a str,
    context: &'a ContextPack,
    primary_context: &'a [SearchResult],
    impact: &'a ImpactReport,
    validation: &'a [TestTarget],
    exact_reference_count: usize,
    unmatched_anchors: &'a [String],
    coverage: &'a CoverageInput,
    pruned_source: &'a PrunedSourceLinks,
}

fn negative_evidence_for_plan(inputs: PlanNegativeEvidenceInputs<'_>) -> Vec<NegativeEvidence> {
    let PlanNegativeEvidenceInputs {
        task,
        context,
        primary_context,
        impact,
        validation,
        exact_reference_count,
        unmatched_anchors,
        coverage,
        pruned_source,
    } = inputs;
    let mut items = context.negative_evidence.clone();
    // The plan links the task to pruned directories from its own selection. When it links any,
    // its own anchor and coverage items replace the pack's, so the probe and the coverage
    // reason name the directories its confidence was capped for.
    if !pruned_source.is_empty() {
        items.retain(|item| {
            item.scope != open_kioku_core::negative_evidence_scope::ANCHOR
                && item.scope != open_kioku_core::negative_evidence_scope::COVERAGE
        });
    }
    // A context pack does not count proven cross-file dependents, so its "no exact evidence"
    // item contradicts a plan that found exact references of its own.
    if exact_reference_count > 0 {
        items.retain(|item| {
            item.scope != open_kioku_core::negative_evidence_scope::EXACT_REFERENCES
        });
    }
    if history_signal_count(primary_context)
        + history_signal_count(&impact.direct_impacts)
        + history_signal_count(&impact.indirect_impacts)
        + validation
            .iter()
            .filter(|test| {
                test.score_breakdown
                    .iter()
                    .any(|component| is_history_signal(&component.signal))
                    || test.reason.to_ascii_lowercase().contains("git co-change")
                    || test.reason.to_ascii_lowercase().contains("similar-change")
            })
            .count()
        + impact
            .evidence
            .iter()
            .filter(|item| item.source_type == open_kioku_core::EvidenceSourceType::GitHistory)
            .count()
        == 0
    {
        push_unique_negative_evidence(
            &mut items,
            NegativeEvidence {
                query: task.into(),
                scope: "history".into(),
                inspected_sources: vec!["plan.evidence".into(), "search_result.evidence".into()],
                reason: "no churn, ownership, similar-change, reviewer, or historical validation evidence was available".into(),
                confidence: 0.70,
                suggested_next_probe: primary_context.first().map(|result| {
                    format!(
                        "Run `ok history similar --path {}` or `git log --name-only -- {}` to inspect history manually.",
                        result.path.display(),
                        result.path.display()
                    )
                }),
            },
        );
    }
    if exact_reference_count == 0 {
        push_unique_negative_evidence(
            &mut items,
            NegativeEvidence {
                query: task.into(),
                scope: "exact_references".into(),
                inspected_sources: vec![
                    "retrieval_trace.authority".into(),
                    "impact.exact_reference_provenance".into(),
                    "evidence.source_type".into(),
                ],
                reason: "plan has no explicit exact symbol reference or SCIP evidence".into(),
                confidence: 0.85,
                suggested_next_probe: Some(
                    "Run `ok scip setup .` and re-index with `ok index . --with-scip auto`.".into(),
                ),
            },
        );
    }
    if validation.is_empty() {
        push_unique_negative_evidence(
            &mut items,
            NegativeEvidence {
                query: task.into(),
                scope: "validation".into(),
                inspected_sources: vec!["validation".into(), "indexed_tests".into()],
                reason: "plan has no selected validation target".into(),
                confidence: 0.80,
                suggested_next_probe: primary_context.first().map(|result| {
                    format!(
                        "Run `ok tests {}` to inspect test proximity.",
                        result.path.display()
                    )
                }),
            },
        );
    }
    let ranked_runtime_signal_count = runtime_signal_count(primary_context)
        + runtime_signal_count(&impact.direct_impacts)
        + runtime_signal_count(&impact.indirect_impacts);
    if context.runtime_signals.is_empty() && ranked_runtime_signal_count == 0 {
        push_unique_negative_evidence(
            &mut items,
            NegativeEvidence {
                query: task.into(),
                scope: "runtime".into(),
                inspected_sources: vec![
                    "runtime_signals".into(),
                    "primary_context.evidence".into(),
                    "impact.evidence".into(),
                ],
                reason: "plan has no runtime trace, incident, or error corroboration".into(),
                confidence: 0.75,
                suggested_next_probe: Some(
                    "Attach a runtime trace, Sentry issue, or failure artifact and rerun `ok plan`."
                        .into(),
                ),
            },
        );
    }
    if docs_or_tests_only(primary_context) {
        push_unique_negative_evidence(
            &mut items,
            NegativeEvidence {
                query: task.into(),
                scope: "boundary".into(),
                inspected_sources: vec!["primary_context.paths".into()],
                reason: "all selected primary context paths are docs or tests".into(),
                confidence: 0.90,
                suggested_next_probe: Some(
                    "Search for the production source symbol before editing.".into(),
                ),
            },
        );
    }
    if !unmatched_anchors.is_empty() {
        let weak_anchors = open_kioku_core::weak_named_anchors(task);
        let (words, identifiers) = split_unmatched_anchors(unmatched_anchors, &weak_anchors);
        push_unique_negative_evidence(
            &mut items,
            NegativeEvidence {
                query: task.into(),
                scope: open_kioku_core::negative_evidence_scope::ANCHOR.into(),
                inspected_sources: vec![
                    "primary_context.paths".into(),
                    "primary_context.snippets".into(),
                    "primary_context.symbols".into(),
                ],
                reason: anchor_miss_reason(&identifiers, &words),
                confidence: 0.85,
                suggested_next_probe: Some(anchor_miss_probe(
                    &identifiers,
                    coverage.gaps().iter().any(CoverageGap::is_majority),
                    pruned_source,
                )),
            },
        );
    }
    // A context pack from the same index already lists it; one built elsewhere may not.
    if let Some(item) = NegativeEvidence::for_coverage(task, coverage, pruned_source) {
        push_unique_negative_evidence(&mut items, item);
    }
    items.sort_by(|a, b| {
        a.scope
            .cmp(&b.scope)
            .then_with(|| a.reason.cmp(&b.reason))
            .then_with(|| a.query.cmp(&b.query))
    });
    items
}

fn push_unique_negative_evidence(items: &mut Vec<NegativeEvidence>, item: NegativeEvidence) {
    if !items.iter().any(|existing| existing.scope == item.scope) {
        items.push(item);
    }
}

/// RI3.7: the plan states its relationship claims with their authority split rather than
/// presenting heuristic dependents as certainty. Both lists are capped, and a count of the shown
/// entries alone read as all of them; proven dependents the reads left out are named on the
/// proven count, not folded into the hedge on the possible one.
fn relationship_evidence_summary(impact: &ImpactReport) -> Option<String> {
    if impact.proven_impact.is_empty() && impact.possible_impact.is_empty() {
        return None;
    }
    let proven_unread = impact
        .relationship_impact_reads
        .as_ref()
        .is_some_and(|reads| match reads.proven_edges_unread {
            Some(unread) => unread > 0,
            None => {
                reads.windows_cutting_proven > 0
                    || reads
                        .symbols_unread_with_dependents
                        .map_or(reads.symbols_read < reads.symbols_total, |n| n > 0)
            }
        });
    let proven_unlisted = if impact.proven_impact_omitted > 0 {
        format!(
            " (at least {} more not listed)",
            impact.proven_impact_omitted
        )
    } else if proven_unread {
        " (possibly more: some proven edges were not read)".to_string()
    } else {
        String::new()
    };
    let possible_unlisted = if impact.possible_impact_omitted > 0 {
        format!(
            " (at least {} more not listed)",
            impact.possible_impact_omitted
        )
    } else if !impact.relationship_impact_caveats.is_empty() {
        // Reads stopped at their limits: what they left unread was never counted.
        " (possibly more: the relationship reads were truncated)".to_string()
    } else {
        String::new()
    };
    Some(format!(
        "Relationship evidence: {} structurally proven dependent(s){proven_unlisted}, {} possible (heuristic) dependent(s){possible_unlisted} retained without certainty.",
        impact.proven_impact.len(),
        impact.possible_impact.len()
    ))
}

fn confidence_summary(breakdown: &ConfidenceBreakdown) -> String {
    let mut parts = vec![format!(
        "overall {:?} ({:.2}) from task relevance, evidence density, references, validation, boundaries, runtime, test coverage, and negative evidence",
        breakdown.overall_enum, breakdown.overall_score
    )];
    if let Some(blocker) = breakdown.blockers.first() {
        parts.push(format!("blocker: {blocker}"));
    }
    if let Some(caveat) = breakdown.caveats.first() {
        parts.push(format!("caveat: {caveat}"));
    }
    parts.join("; ")
}

/// Exact references a plan can point at: exact-authority selections in the pack, impacts
/// carrying `exact_reference_provenance`, evidence from an exact reference source (SCIP,
/// tree-sitter, LSP), and proven dependents in another file. Result prose is never consulted;
/// a substring test for "scip" used to fire on a lexical impact hit whose query variant named
/// the target file's `scip_setup_report`. A proven edge counts only when it is cross-file,
/// authoritative, unambiguous, and of a kind that references a symbol (see
/// [`references_a_symbol`]): a same-file edge, such as `USES_TYPE` between two of the target's
/// own symbols, is the target referring to itself and says nothing the selection does not, and
/// an ambiguous edge is not proof.
fn exact_reference_count(
    diagnostics: &open_kioku_core::RetrievalDiagnostics,
    primary_context: &[SearchResult],
    impact: &ImpactReport,
    evidence: &[open_kioku_core::Evidence],
) -> usize {
    let target = Path::new(&impact.target);
    open_kioku_context::exact_authority_selection_count(diagnostics, primary_context)
        + impact
            .proven_impact
            .iter()
            .filter(|relationship| {
                relationship.path.as_path() != target
                    && references_a_symbol(&relationship.edge_type)
                    && relationship.authority
                        == open_kioku_core::RelationshipAuthority::Authoritative
                    && !relationship.ambiguous
            })
            .count()
        + impact
            .direct_impacts
            .iter()
            .chain(impact.indirect_impacts.iter())
            .filter(|result| result.is_exact_reference())
            .count()
        + evidence
            .iter()
            .filter(|item| item.source_type.is_exact_reference_source())
            .count()
}

/// Relationship kinds whose edge points at a symbol in the target file. An `IMPORTS` edge
/// proves only that a dependent imports the target module, which a glob import
/// (`use fx::*;`) establishes without referring to any symbol in it.
fn references_a_symbol(edge_type: &open_kioku_core::GraphEdgeType) -> bool {
    use open_kioku_core::GraphEdgeType;
    matches!(
        edge_type,
        GraphEdgeType::References
            | GraphEdgeType::UsesType
            | GraphEdgeType::Calls
            | GraphEdgeType::Implements
            | GraphEdgeType::Extends
    )
}

fn runtime_signal_count(results: &[SearchResult]) -> usize {
    results
        .iter()
        .filter(|result| {
            // The typed score component only; the evidence line runtime annotation also
            // writes is prose that a lexical hit for a task mentioning "runtime" shares.
            result.score_breakdown.iter().any(|component| {
                component.signal == "runtime_corroboration" && component.contribution > 0.0
            })
        })
        .count()
}

fn history_score_components_for_plan(
    primary_context: &[SearchResult],
    impact: &ImpactReport,
    validation: &[TestTarget],
) -> Vec<ScoreComponent> {
    let mut by_signal = BTreeMap::<String, (f32, BTreeSet<String>, BTreeSet<String>)>::new();
    for component in primary_context
        .iter()
        .chain(impact.direct_impacts.iter())
        .chain(impact.indirect_impacts.iter())
        .flat_map(|result| result.score_breakdown.iter())
        .chain(impact.score_breakdown.iter())
        .chain(
            validation
                .iter()
                .flat_map(|test| test.score_breakdown.iter()),
        )
        .filter(|component| is_history_signal(&component.signal))
    {
        let entry = by_signal.entry(component.signal.clone()).or_insert((
            0.0,
            BTreeSet::new(),
            BTreeSet::new(),
        ));
        entry.0 += component.contribution.max(0.0);
        entry.1.extend(component.evidence_ids.iter().cloned());
        entry.2.insert(component.rationale.clone());
    }

    by_signal
        .into_iter()
        .map(|(signal, (contribution, evidence_ids, rationales))| {
            let capped = contribution.min(history_signal_cap(&signal));
            ScoreComponent::adjustment(
                signal,
                capped,
                evidence_ids.into_iter().collect(),
                rationales
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| "bounded history signal from plan evidence".into()),
            )
        })
        .collect()
}

fn history_signal_count(results: &[SearchResult]) -> usize {
    results
        .iter()
        .filter(|result| {
            result.score_breakdown.iter().any(|component| {
                is_history_signal(&component.signal) && component.contribution > 0.0
            }) || result.evidence.iter().any(|evidence| {
                let evidence = evidence.to_ascii_lowercase();
                evidence.contains("git co-change")
                    || evidence.contains("history signal")
                    || evidence.contains("similar-change")
            })
        })
        .count()
}

fn is_history_signal(signal: &str) -> bool {
    matches!(
        signal,
        "history_churn" | "ownership_risk" | "similar_change_overlap" | "reviewer_affinity"
    )
}

fn history_signal_cap(signal: &str) -> f32 {
    match signal {
        "similar_change_overlap" => 0.18,
        "history_churn" | "ownership_risk" => 0.12,
        "reviewer_affinity" => 0.10,
        _ => 0.0,
    }
}

fn docs_or_tests_only(results: &[SearchResult]) -> bool {
    !results.is_empty()
        && results
            .iter()
            .all(|result| is_docs_or_test_path(&result.path.to_string_lossy()))
}

fn is_docs_or_test_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.starts_with("docs/")
        || lower.contains("/docs/")
        || lower.ends_with(".md")
        || lower.ends_with(".mdx")
        || open_kioku_core::is_test_path(path)
}

/// Distinct lexical impact paths, direct then indirect, a plan admits as caution files,
/// matching the eight caution files a context pack names.
const MAX_LEXICAL_CAUTION_FILES: usize = 8;

/// Refs one allowed or caution rule lists from its own path's evidence. A grouped impact entry
/// carries the evidence lines of up to five chunks of its path, and ten keeps such an entry
/// whole in the common two-lines-per-chunk case; `evidence_by_section` still lists every ref.
const MAX_RULE_EVIDENCE_REFS: usize = 10;

/// Refs a rule with no evidence of its own borrows from the plan's boundary list, matching the
/// fallback `ContractBuilder` uses.
const MAX_RULE_FALLBACK_EVIDENCE_REFS: usize = 3;

/// `relevant_symbols` pairs each of the plan's relevant symbols with the store path of the file
/// that declares it. `coverage` is the index's record, whose pruned directories become
/// forbidden rules (see [`pruned_dir_forbidden_rules`]).
fn change_boundary(
    primary_context: &[SearchResult],
    relevant_symbols: &[(&Path, &Symbol)],
    impact: &ImpactReport,
    context_boundary: &ChangeBoundary,
    coverage: Option<&open_kioku_core::IndexCoverage>,
) -> ChangeBoundary {
    let mut allowed = BTreeSet::new();
    for result in primary_context {
        allowed.insert(result.path.clone());
    }
    for path in &context_boundary.allowed_files {
        allowed.insert(path.clone());
    }

    // Verify exempts caution files from the out-of-boundary check, so every caution path
    // loosens the loop. Structural impacts are all admitted; lexical ones share one budget of
    // top paths, direct impacts first, because grouping lets the impact report list 25 distinct
    // lexical files and indirect impacts are weaker two-hop lexical hits. An edit to a lexical
    // impact past the budget still needs expansion evidence.
    let mut caution = BTreeSet::new();
    let mut lexical_paths = BTreeSet::new();
    for result in impact
        .direct_impacts
        .iter()
        .chain(impact.indirect_impacts.iter())
    {
        if allowed.contains(&result.path) {
            continue;
        }
        if open_kioku_impact::is_lexical_impact_result(result) {
            if lexical_paths.len() >= MAX_LEXICAL_CAUTION_FILES
                && !lexical_paths.contains(&result.path)
            {
                continue;
            }
            lexical_paths.insert(result.path.clone());
        }
        caution.insert(result.path.clone());
    }
    for path in &context_boundary.caution_files {
        if !allowed.contains(path) {
            caution.insert(path.clone());
        }
    }

    let mut forbidden_rules = context_boundary.forbidden_rules.clone();
    for path in &context_boundary.forbidden_files {
        forbidden_rules.push(BoundaryForbiddenRule {
            pattern: path.display().to_string(),
            reason: "forbidden by upstream context boundary".into(),
            evidence_refs: context_boundary.evidence_refs.clone(),
        });
    }
    forbidden_rules.extend(default_forbidden_boundary_rules());
    forbidden_rules.extend(pruned_dir_forbidden_rules(coverage));
    forbidden_rules.sort_by(|left, right| left.pattern.cmp(&right.pattern));
    forbidden_rules.dedup_by(|left, right| left.pattern == right.pattern);
    let forbidden_files = forbidden_rules
        .iter()
        .map(|rule| PathBuf::from(rule.pattern.clone()))
        .collect::<Vec<_>>();
    let allowed_files = allowed.into_iter().collect::<Vec<_>>();
    let caution_files = caution.into_iter().collect::<Vec<_>>();
    let allowed_symbols = allowed_symbols_for_boundary(relevant_symbols, &allowed_files);
    // A rule with no evidence of its own borrows from the plan's capped boundary list, not the
    // context boundary's uncapped one, so every borrowed ref is in `evidence_by_section.boundary`.
    let exact = exact_evidence_refs(
        primary_context
            .iter()
            .chain(impact.direct_impacts.iter())
            .chain(impact.indirect_impacts.iter()),
    );
    let evidence_refs = boundary_evidence_refs(primary_context, &impact.direct_impacts, &exact);
    let allowed_rules = boundary_file_rules(
        &allowed_files,
        primary_context,
        &context_boundary.allowed_rules,
        "primary context matched the requested edit intent",
        &evidence_refs,
        &exact,
    );
    let caution_rules = caution_file_rules(
        &caution_files,
        impact,
        &context_boundary.caution_rules,
        "downstream impact candidate should be reviewed before editing",
        &evidence_refs,
        &exact,
    );

    ChangeBoundary {
        allowed_files,
        caution_files,
        forbidden_files,
        evidence_refs: evidence_refs.clone(),
        allowed_symbols,
        allowed_rules,
        caution_rules,
        forbidden_rules,
        expansion_requirements: vec![BoundaryExpansionRequirement {
            reason: "Any edit outside allowed_files must cite concrete evidence from search, impact, references, tests, architecture, ownership, or history analysis.".into(),
            required_evidence_refs: evidence_refs,
        }],
        signal_hooks: BoundarySignalHooks {
            architecture_components: vec![
                "ok architecture summary".into(),
                "ok architecture violations".into(),
                "ok architecture policy check".into(),
            ],
            ownership_sources: vec!["CODEOWNERS".into(), "git_history".into()],
            cochange_sources: vec!["similar_change_overlap".into(), "historical_prs".into()],
        },
    }
}

/// The plan's relevant symbols declared in an allowed file: the symbols the plan expects the
/// edit to touch, not every symbol those files declare. Edits are bounded by file, so a symbol
/// missing here is not forbidden, and the list is no longer than `relevant_symbols`
/// (`MAX_SYMBOLS`), so a large allowed file cannot flood it.
fn allowed_symbols_for_boundary(
    symbols: &[(&Path, &Symbol)],
    allowed_files: &[PathBuf],
) -> Vec<String> {
    let allowed = allowed_files
        .iter()
        .map(|path| boundary_path_key(path))
        .collect::<BTreeSet<_>>();
    stable_refs(
        symbols
            .iter()
            .filter(|(path, _)| allowed.contains(&boundary_path_key(path)))
            .map(|(_, symbol)| symbol.qualified_name.clone()),
    )
}

/// A path compared by its components without `.` segments, so `./src/a.rs`, `src//a.rs` and
/// `src/a.rs` name the same file whichever source spelled it.
fn boundary_path_key(path: &Path) -> PathBuf {
    path.components()
        .filter(|component| !matches!(component, std::path::Component::CurDir))
        .collect()
}

fn boundary_file_rules(
    paths: &[PathBuf],
    evidence_results: &[SearchResult],
    upstream_rules: &[BoundaryFileRule],
    fallback_reason: &str,
    fallback_evidence_refs: &[String],
    exact: &BTreeSet<String>,
) -> Vec<BoundaryFileRule> {
    paths
        .iter()
        .map(|path| {
            if let Some(rule) = upstream_rules.iter().find(|rule| rule.path == *path) {
                return capped_upstream_rule(rule, exact);
            }
            let (evidence_refs, evidence_refs_omitted) = rule_evidence_refs(
                stable_refs(
                    evidence_results
                        .iter()
                        .filter(|result| result.path == *path)
                        .flat_map(|result| result.derived_evidence_ids()),
                ),
                fallback_evidence_refs,
                exact,
            );
            let symbols = evidence_results
                .iter()
                .filter(|result| result.path == *path)
                .filter_map(|result| result.symbol.as_ref())
                .map(|symbol| symbol.qualified_name.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>();
            BoundaryFileRule {
                path: path.clone(),
                reason: fallback_reason.into(),
                evidence_refs,
                evidence_refs_omitted,
                symbols,
            }
        })
        .collect()
}

fn caution_file_rules(
    paths: &[PathBuf],
    impact: &ImpactReport,
    upstream_rules: &[BoundaryFileRule],
    fallback_reason: &str,
    fallback_evidence_refs: &[String],
    exact: &BTreeSet<String>,
) -> Vec<BoundaryFileRule> {
    paths
        .iter()
        .map(|path| {
            if let Some(rule) = upstream_rules.iter().find(|rule| rule.path == *path) {
                return capped_upstream_rule(rule, exact);
            }
            let impact_results = impact
                .direct_impacts
                .iter()
                .chain(impact.indirect_impacts.iter())
                .filter(|result| result.path == *path)
                .collect::<Vec<_>>();
            let (evidence_refs, evidence_refs_omitted) = rule_evidence_refs(
                stable_refs(
                    impact_results
                        .iter()
                        .flat_map(|result| result.derived_evidence_ids()),
                ),
                fallback_evidence_refs,
                exact,
            );
            // RI3.7: caution wording distinguishes structurally proven dependents from
            // possible (heuristic) ones instead of presenting both with equal certainty.
            let proven = impact
                .proven_impact
                .iter()
                .find(|entry| entry.path == *path);
            let possible = impact
                .possible_impact
                .iter()
                .find(|entry| entry.path == *path);
            BoundaryFileRule {
                path: path.clone(),
                reason: if let Some(proven) = proven {
                    format!(
                        "structurally proven dependent of the primary edit candidates ({})",
                        proven.reason
                    )
                } else if let Some(possible) = possible {
                    format!(
                        "possible dependent (heuristic relationship, not presented as certainty: {})",
                        possible.reason
                    )
                } else if impact_results.is_empty() {
                    fallback_reason.into()
                } else {
                    "impact analysis linked this file to the primary edit candidates".into()
                },
                evidence_refs,
                evidence_refs_omitted,
                symbols: impact_results
                    .iter()
                    .filter_map(|result| result.symbol.as_ref())
                    .map(|symbol| symbol.qualified_name.clone())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
            }
        })
        .collect()
}

/// A rule's own refs under `MAX_RULE_EVIDENCE_REFS`, or, when its path has none, the first refs
/// of the plan's boundary list under `MAX_RULE_FALLBACK_EVIDENCE_REFS`; with the count the cap
/// left out, so a shortened list is never mistaken for the whole evidence.
fn rule_evidence_refs(
    own: Vec<String>,
    fallback: &[String],
    exact: &BTreeSet<String>,
) -> (Vec<String>, usize) {
    if own.is_empty() {
        capped_refs(fallback.to_vec(), MAX_RULE_FALLBACK_EVIDENCE_REFS, exact)
    } else {
        capped_refs(own, MAX_RULE_EVIDENCE_REFS, exact)
    }
}

/// Every ref of an exact-reference result (a source- or SCIP-derived occurrence).
fn exact_evidence_refs<'a>(
    results: impl IntoIterator<Item = &'a SearchResult>,
) -> BTreeSet<String> {
    results
        .into_iter()
        .filter(|result| result.is_exact_reference())
        .flat_map(|result| result.derived_evidence_ids())
        .collect()
}

/// Which refs a cap keeps first: an exact-reference result's refs, then exact `symbol:`
/// anchors, then direct graph edges (`edge:`, which the graph stream does not filter by
/// provenance), then everything else.
fn cap_tier(evidence_ref: &str, exact: &BTreeSet<String>) -> u8 {
    if exact.contains(evidence_ref) {
        0
    } else if evidence_ref.starts_with("symbol:") {
        1
    } else if evidence_ref.starts_with("edge:") {
        2
    } else {
        3
    }
}

fn capped_refs(refs: Vec<String>, limit: usize, exact: &BTreeSet<String>) -> (Vec<String>, usize) {
    let omitted = refs.len().saturating_sub(limit);
    (authority_capped_refs(refs, limit, exact), omitted)
}

/// The refs a cap keeps, listed in file order. Which refs are kept goes by [`cap_tier`]
/// first: in file order `edge:` sorts ahead of `search:` and `symbol:`, and a result's
/// lexical `search:` lines ahead of its `symbol:` anchor, so a plain cut kept heuristic refs
/// and dropped exact ones. Within a tier file order decides, so a capped list keeps the first
/// lines of each path; as text `:10-12` would sort before `:2-4`.
fn authority_capped_refs(refs: Vec<String>, limit: usize, exact: &BTreeSet<String>) -> Vec<String> {
    let mut refs = refs;
    refs.sort_by(|left, right| compare_evidence_refs(left, right));
    if refs.len() <= limit {
        return refs;
    }
    refs.sort_by(|left, right| {
        cap_tier(left, exact)
            .cmp(&cap_tier(right, exact))
            .then_with(|| compare_evidence_refs(left, right))
    });
    refs.truncate(limit);
    refs.sort_by(|left, right| compare_evidence_refs(left, right));
    refs
}

/// The path, start line, end line and evidence-line index of a `search:` ref.
type SearchRefParts<'a> = (&'a str, u32, u32, u32);

/// Sort key for an evidence ref: its scheme, the parsed `search:` shape when it has one, and
/// the raw text, so refs of any other shape stay in string order within their scheme.
type EvidenceRefKey<'a> = (&'a str, Option<SearchRefParts<'a>>, &'a str);

/// Orders refs by scheme, then `search:<path>:<start>-<end>:<index>` refs by path and numeric
/// start, end and index. A ref of any other shape keeps string order within its scheme.
fn compare_evidence_refs(left: &str, right: &str) -> std::cmp::Ordering {
    fn key(evidence_ref: &str) -> EvidenceRefKey<'_> {
        let scheme = evidence_ref
            .split_once(':')
            .map_or(evidence_ref, |(scheme, _)| scheme);
        (scheme, parsed_search_ref(evidence_ref), evidence_ref)
    }
    key(left).cmp(&key(right))
}

fn parsed_search_ref(evidence_ref: &str) -> Option<SearchRefParts<'_>> {
    let rest = evidence_ref.strip_prefix("search:")?;
    // The path may itself hold `:`, so the range and index are taken from the right.
    let (rest, index) = rest.rsplit_once(':')?;
    let (path, range) = rest.rsplit_once(':')?;
    let (start, end) = range.split_once('-')?;
    Some((
        path,
        start.parse().ok()?,
        end.parse().ok()?,
        index.parse().ok()?,
    ))
}

/// An upstream rule keeps its own refs under the same cap, adding what the cap drops to any
/// count it already carried.
fn capped_upstream_rule(rule: &BoundaryFileRule, exact: &BTreeSet<String>) -> BoundaryFileRule {
    let (evidence_refs, omitted) =
        capped_refs(rule.evidence_refs.clone(), MAX_RULE_EVIDENCE_REFS, exact);
    BoundaryFileRule {
        evidence_refs,
        evidence_refs_omitted: rule.evidence_refs_omitted + omitted,
        ..rule.clone()
    }
}

/// Rules that hold in every repository. Build output is not among them: a root `build/` or
/// `dist/` may be a declared package, and discovery decides which directories are output (see
/// [`pruned_dir_forbidden_rules`]). `node_modules` is pruned by discovery wherever it is.
fn default_forbidden_boundary_rules() -> Vec<BoundaryForbiddenRule> {
    [
        (".git/**", "git internals are never part of product edits"),
        (
            ".ok/**",
            "Open Kioku local index artifacts are generated state",
        ),
        (
            "node_modules/**",
            "vendored package dependencies are out of scope",
        ),
        (
            "vendor/**",
            "vendored dependencies require a separate explicit change",
        ),
        (
            "third_party/**",
            "third-party dependencies require a separate explicit change",
        ),
        (
            "generated/**",
            "generated sources should be changed through their source generator",
        ),
        (
            "**/generated/**",
            "generated sources should be changed through their source generator",
        ),
        (
            "**/*Generated*",
            "generated sources should be changed through their source generator",
        ),
        (
            "**/secrets/**",
            "security-sensitive secret paths are outside normal edit boundaries",
        ),
    ]
    .into_iter()
    .map(|(pattern, reason)| BoundaryForbiddenRule {
        pattern: pattern.into(),
        reason: reason.into(),
        evidence_refs: vec!["boundary:default-forbidden".into()],
    })
    .collect()
}

/// One forbidden rule per directory the index records as pruned, at any depth, citing that
/// record (`coverage:pruned:<path>`): build output is changed through its source or generator,
/// installed packages and environments through their manifests, and a submodule's files in its
/// own repository. The rule covers the files under the directory, not its own path: for a
/// submodule that path is the gitlink, which a bump edits, and `ok verify` judges it as any path
/// outside the boundary (`open_kioku_patch::forbidden_rule_matches`). This replaced root
/// `target/**`, `build/**` and `dist/**` rules that forbade a declared `build/` package and
/// missed a nested `web/dist/` bundle (#661).
///
/// An undeclared `build`/`dist` holding git-tracked source gets no rule: discovery only guessed
/// it was output, the coverage record already reports the files as missing, and forbidding them
/// would turn that guess into a boundary. Neither does a directory pruned as a submodule that
/// holds git-tracked source: Git tracks no file under a real submodule, so its `.git` is stray
/// and the files are this repository's. A directory the record does not name (past its cap of
/// 50, secret-like, or an index written before paths were recorded) gets no rule either; an
/// edit there is still outside `allowed_files` and needs expansion evidence.
fn pruned_dir_forbidden_rules(
    coverage: Option<&open_kioku_core::IndexCoverage>,
) -> Vec<BoundaryForbiddenRule> {
    use open_kioku_core::PruneReason;
    let Some(coverage) = coverage else {
        return Vec::new();
    };
    coverage
        .pruned
        .iter()
        .filter_map(|dir| {
            // Missing source, not output or another repository: no rule (see above).
            if dir.reason.counts_tracked_source()
                && dir.tracked_source_files.is_some_and(|count| count > 0)
            {
                return None;
            }
            let reason = match dir.reason {
                PruneReason::BuildOutput => {
                    "discovery pruned this directory as build output (a cache tag or a build manifest beside it); change its source or generator instead".to_owned()
                }
                PruneReason::UndeclaredBuildDir => {
                    "discovery pruned this build directory as output: no module, package or `[index] keep_dirs` entry declares it source".to_owned()
                }
                PruneReason::Dependencies => {
                    "discovery pruned installed packages; dependencies change through their manifest".to_owned()
                }
                PruneReason::VirtualEnv => {
                    "discovery pruned a Python environment; it is generated state".to_owned()
                }
                PruneReason::Submodule => format!(
                    "discovery pruned a submodule: the files under it belong to another repository and change there; moving the commit this repository records for it edits `{}` itself, which this rule does not cover, so evidence can admit it",
                    dir.path
                ),
                PruneReason::MsbuildOutput => {
                    "discovery pruned MSBuild output (build artifacts beside a project file, or a package restore's output); change the project instead".to_owned()
                }
            };
            Some(BoundaryForbiddenRule {
                pattern: format!("{}/**", dir.path),
                reason,
                evidence_refs: vec![format!("coverage:pruned:{}", dir.path)],
            })
        })
        .collect()
}

fn boundary_evidence_refs(
    primary: &[SearchResult],
    impacts: &[SearchResult],
    exact: &BTreeSet<String>,
) -> Vec<String> {
    let refs = primary
        .iter()
        .chain(impacts.iter())
        .flat_map(|result| result.derived_evidence_ids());
    authority_capped_refs(file_ordered_refs(refs), 50, exact)
}

fn evidence_by_section(
    primary_context: &[SearchResult],
    impact: &ImpactReport,
    validation: &[TestTarget],
    boundary: &ChangeBoundary,
    negative_evidence: &[NegativeEvidence],
    history_components: &[ScoreComponent],
) -> BTreeMap<String, Vec<String>> {
    let mut sections = BTreeMap::new();
    sections.insert(
        "primary_context".into(),
        file_ordered_refs(
            primary_context
                .iter()
                .flat_map(|result| result.derived_evidence_ids()),
        ),
    );
    sections.insert(
        "impact".into(),
        file_ordered_refs(
            impact
                .direct_impacts
                .iter()
                .chain(impact.indirect_impacts.iter())
                .flat_map(|result| result.derived_evidence_ids())
                .chain(impact.evidence.iter().map(|evidence| evidence.id.0.clone())),
        ),
    );
    sections.insert(
        "validation".into(),
        file_ordered_refs(validation.iter().flat_map(|test| {
            if test.evidence_refs.is_empty() {
                vec![format!("test:{}", test.id)]
            } else {
                test.evidence_refs.clone()
            }
        })),
    );
    sections.insert(
        "boundary".into(),
        file_ordered_refs(boundary.evidence_refs.clone()),
    );
    sections.insert(
        "negative_evidence".into(),
        file_ordered_refs(negative_evidence.iter().map(|item| {
            format!(
                "negative:{}:{}",
                item.scope,
                stable_slug(&format!("{}:{}", item.query, item.reason))
            )
        })),
    );
    sections.insert(
        "history".into(),
        file_ordered_refs(
            history_components
                .iter()
                .flat_map(|component| component.evidence_ids.clone()),
        ),
    );
    sections
}

/// Refs deduplicated in file order (`compare_evidence_refs`), so any cap taken from the list keeps
/// the first lines of each path.
fn file_ordered_refs(values: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut refs = values.into_iter().collect::<Vec<_>>();
    refs.sort_by(|left, right| compare_evidence_refs(left, right));
    // `compare_evidence_refs` orders distinct strings apart, so equal refs are adjacent.
    refs.dedup();
    refs
}

fn stable_refs(values: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut refs = values.into_iter().collect::<Vec<_>>();
    refs.sort();
    refs.dedup();
    refs
}

fn stable_slug(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .take(8)
        .collect::<Vec<_>>()
        .join("-")
}

/// What the plan says about indexed targets it withheld from validation, if anything. Callables
/// near the change come first. With nothing planned and none near, a repository whose index
/// withheld callables anywhere, or whose every target is excluded, says that instead: "No
/// indexed tests were found" would be false for a test the rules missed in a file no changed
/// path links to (a custom harness, a wrapper-registered suite).
fn withheld_validation_disclosure(
    withheld_near_change: usize,
    validation_is_empty: bool,
    manifest: Option<&open_kioku_core::IndexManifest>,
) -> Option<String> {
    if let Some(near) = open_kioku_core::withheld_test_file_callables(withheld_near_change) {
        return Some(near);
    }
    if !validation_is_empty {
        return None;
    }
    let quality = &manifest?.quality;
    let excluded = quality.excluded_test_targets.as_ref()?;
    let helpers = excluded
        .get(&open_kioku_core::TestExclusionReason::Helper)
        .copied()
        .unwrap_or(0);
    open_kioku_core::withheld_test_file_callables_in_index(helpers).or_else(|| {
        (quality.test_count == 0)
            .then(|| open_kioku_core::every_test_target_excluded(excluded))
            .flatten()
    })
}

fn next_steps(
    primary_context: &[SearchResult],
    impact: &ImpactReport,
    validation: &[TestTarget],
    validation_omitted: usize,
    withheld_disclosure: Option<&str>,
    memory_facts: &[MemorySearchResult],
) -> Vec<String> {
    let mut steps = Vec::new();
    if primary_context.is_empty() {
        steps.push("Refine the task query or run broader search before editing.".into());
        return steps;
    }

    steps.push("Inspect the primary context files and symbol ranges before editing.".into());
    if !impact.direct_impacts.is_empty() {
        steps.push("Review direct impact candidates before deciding the edit boundary.".into());
    }
    if !memory_facts.is_empty() {
        steps.push("Check matched repo memory facts, but verify them against indexed code before relying on them.".into());
    }
    if validation.is_empty() {
        match withheld_disclosure {
            Some(withheld) => steps.push(format!(
                "No runnable indexed test was found, but {withheld}. If any of those are tests your runner runs, run them; otherwise choose a manual validation command."
            )),
            None => steps
                .push("No indexed tests were found; choose a manual validation command.".into()),
        }
    } else {
        steps.push("Run the recommended validation commands after the change.".into());
    }
    if validation_omitted > 0 {
        steps.push(format!(
            "Decide whether to also run the {validation_omitted} plausible validation target(s) past the plan's cap (listed in `validation_omitted_ids`); `ok verify` reports any of them it recommends as a missing test."
        ));
    }
    steps.push(
        "Keep edits within allowed files unless new evidence justifies expanding scope.".into(),
    );
    steps
}

fn impact_target(primary_context: &[SearchResult]) -> Option<&SearchResult> {
    source_results(primary_context)
        .find(|result| !is_doc_path(&result.path))
        .or_else(|| source_results(primary_context).next())
        .or_else(|| primary_context.first())
}

fn source_results(primary_context: &[SearchResult]) -> impl Iterator<Item = &SearchResult> {
    primary_context
        .iter()
        .filter(|result| !is_test_path(&result.path))
}

fn validation_source_results(primary_context: &[SearchResult]) -> Vec<&SearchResult> {
    let mut runtime_corroborated = Vec::new();
    let mut remaining = Vec::new();
    for result in source_results(primary_context) {
        if result_has_runtime_corroboration(result) {
            runtime_corroborated.push(result);
        } else {
            remaining.push(result);
        }
    }
    runtime_corroborated.extend(remaining);
    runtime_corroborated
}

fn result_has_runtime_corroboration(result: &SearchResult) -> bool {
    result.score_breakdown.iter().any(|component| {
        component.signal == "runtime_corroboration" && component.contribution > 0.0
    }) || result.evidence.iter().any(|evidence| {
        evidence
            .to_ascii_lowercase()
            .contains("runtime corroboration")
    })
}

fn is_test_path(path: &Path) -> bool {
    open_kioku_core::is_test_path(&path.to_string_lossy())
}

fn is_doc_path(path: &Path) -> bool {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    lower.ends_with(".md")
        || lower.ends_with(".mdx")
        || lower.starts_with("docs/")
        || lower.contains("/docs/")
}

fn tool_calls(
    task: &str,
    impact_target: Option<&SearchResult>,
    has_memory_facts: bool,
    memory_enabled: bool,
) -> Vec<ToolCallRecommendation> {
    let mut calls = vec![
        ToolCallRecommendation {
            tool: "search_code".into(),
            purpose: "Find indexed evidence for the task.".into(),
            arguments: json!({"query": task, "limit": DEFAULT_CONTEXT_LIMIT}),
        },
        ToolCallRecommendation {
            tool: "build_context_pack".into(),
            purpose: "Assemble primary files, symbols, tests, and boundaries.".into(),
            arguments: json!({"task": task, "limit": DEFAULT_CONTEXT_LIMIT, "format": "markdown"}),
        },
    ];

    if let Some(target) = impact_target {
        calls.insert(
            1,
            ToolCallRecommendation {
                tool: "impact_analysis".into(),
                purpose: "Estimate likely downstream files for the primary source file.".into(),
                arguments: json!({"path": target.path}),
            },
        );
        calls.push(ToolCallRecommendation {
            tool: "find_tests_for_change".into(),
            purpose: "Find indexed validation candidates for the primary source file.".into(),
            arguments: json!({"path": target.path, "limit": MAX_VALIDATION}),
        });
    }

    // `search_memory` is advertised only where memory is enabled, so a plan
    // that recommends it elsewhere names a tool the client cannot see. The
    // facts themselves are already in the plan's memory section either way.
    if memory_enabled {
        calls.push(ToolCallRecommendation {
            tool: "search_memory".into(),
            purpose: if has_memory_facts {
                "Review matched repo memory facts and their provenance.".into()
            } else {
                "Check whether prior repo facts exist for this task.".into()
            },
            arguments: json!({"query": task, "limit": 8}),
        });
    }

    calls
}

fn summary(
    task: &str,
    primary_context: &[SearchResult],
    impact: &ImpactReport,
    validation: &[TestTarget],
    risk: &RiskReport,
    memory_facts: &[MemorySearchResult],
    history_signal_count: usize,
) -> String {
    if primary_context.is_empty() {
        return format!(
            "No indexed context matched `{task}`. Refine the task or re-index the repo."
        );
    }
    format!(
        "Found {} primary context item(s), {} direct impact candidate(s), {} validation candidate(s), {} history signal(s), {} repo memory fact(s); risk is {}.",
        primary_context.len(),
        impact.direct_impacts.len(),
        validation.len(),
        history_signal_count,
        memory_facts.len(),
        risk.level
    )
}

fn evidence_quality_for_store(
    store: &dyn OkStore,
    manifest: Option<&open_kioku_core::IndexManifest>,
    architecture_policy: Option<&PolicyCheckReport>,
) -> Result<EvidenceQuality> {
    let static_facts = store.analysis_facts(Some(EvidenceSourceType::StaticAnalysis), 10_000)?;
    let unresolved_import_count = static_facts
        .iter()
        .filter(|fact| fact.message.contains("unresolved import"))
        .count();
    let ambiguous_edge_count = static_facts
        .iter()
        .filter(|fact| {
            fact.message.contains("ambiguous import") || fact.message.contains("ambiguity:")
        })
        .count();
    let mut quality = EvidenceQuality::from_manifest_with_counts(
        manifest,
        unresolved_import_count,
        ambiguous_edge_count,
    );
    if let Some(policy) = architecture_policy {
        if policy.unknown_edge_count > 0 {
            quality.ambiguous_edge_count += policy.unknown_edge_count;
            push_quality_caveat(
                &mut quality,
                format!(
                    "architecture policy reported {} unknown dependency edge(s); cross-component confidence is reduced",
                    policy.unknown_edge_count
                ),
            );
        }
        if policy.unknown_edges_truncated {
            push_quality_caveat(
                &mut quality,
                "architecture policy unknown-edge samples were truncated".into(),
            );
        }
    }
    Ok(quality)
}

fn apply_evidence_quality_caveats(risk: &mut RiskReport, quality: &EvidenceQuality) {
    if quality.caveats.is_empty() {
        return;
    }
    for caveat in &quality.caveats {
        let reason = format!("Evidence quality caveat: {caveat}");
        if !risk.reasons.contains(&reason) {
            risk.reasons.push(reason);
        }
    }
    let quality_penalty = if quality.is_stale()
        || quality.index_mode == "fast"
        || quality.unresolved_import_count > 0
        || quality.ambiguous_edge_count > 0
    {
        0.10
    } else {
        0.05
    };
    risk.score = (risk.score + quality_penalty).min(1.0);
    if risk.level == "low" {
        risk.level = "medium".into();
    }
}

/// Quality caveats arrive after `from_signals` scored the plan, so they go through the same
/// caveat cap and label gate; appended raw they priced nothing, and `Exact` stayed reachable
/// above "index is stale".
fn apply_evidence_quality_to_confidence(
    confidence: &mut ConfidenceBreakdown,
    quality: &EvidenceQuality,
    exact_reference_count: usize,
) {
    confidence.add_caveats(quality.caveats.iter().cloned(), exact_reference_count);
}

fn push_quality_caveat(quality: &mut EvidenceQuality, caveat: String) {
    if !quality.caveats.contains(&caveat) {
        quality.caveats.push(caveat);
    }
}

fn render_text(report: &PlanReport) -> String {
    let mut out = String::new();
    out.push_str(&format!("Plan: {}\n", report.task));
    out.push_str(&format!("Summary: {}\n", report.summary));
    out.push_str(&format!(
        "Risk: {} ({:.2})\n",
        report.risk.level, report.risk.score
    ));
    out.push_str(&format!(
        "Confidence: {:?} ({:.2})\n",
        report.confidence_breakdown.overall_enum, report.confidence_breakdown.overall_score
    ));
    for reason in &report.risk.reasons {
        out.push_str(&format!("  - {reason}\n"));
    }
    write_confidence_text(&mut out, &report.confidence_breakdown);
    write_evidence_quality_text(&mut out, &report.evidence_quality);
    write_negative_evidence_text(&mut out, &report.negative_evidence);
    write_evidence_provenance_text(&mut out, report);

    out.push_str("\nPrimary context:\n");
    write_results(&mut out, &report.primary_context);

    out.push_str("\nRelevant symbols:\n");
    if report.relevant_symbols.is_empty() {
        out.push_str("  - none found\n");
    } else {
        for symbol in &report.relevant_symbols {
            out.push_str(&format!(
                "  - {} ({:?})\n",
                symbol.qualified_name, symbol.kind
            ));
        }
    }

    out.push_str("\nImpact candidates:\n");
    write_results(&mut out, &report.impact.direct_impacts);

    out.push_str("\nRuntime signals:\n");
    write_runtime_signals_text(&mut out, &report.runtime_signals);

    out.push_str("\nValidation candidates:\n");
    if report.validation.is_empty() {
        out.push_str("  - none found\n");
    } else {
        for test in &report.validation {
            let command = test.command.as_deref().unwrap_or("manual validation");
            out.push_str(&format!(
                "  - {} [{}] ({}; evidence {})\n",
                test.name,
                command,
                top_score_signals(&test.score_breakdown),
                evidence_refs_text(&test.evidence_refs)
            ));
        }
    }

    out.push_str("\nRepo memory:\n");
    if report.memory_facts.is_empty() {
        out.push_str("  - none matched\n");
    } else {
        for result in &report.memory_facts {
            out.push_str(&format!(
                "  - {} ({:.2}, {})\n",
                one_line(&result.fact.text),
                result.score,
                result.fact.source
            ));
        }
    }

    write_boundary_text(&mut out, &report.recommended_change_boundary);

    out.push_str("\nRecommended next steps:\n");
    for step in &report.recommended_next_steps {
        out.push_str(&format!("  - {step}\n"));
    }

    out
}

fn render_html(report: &PlanReport) -> String {
    let mut out = String::new();
    out.push_str("<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">");
    out.push_str("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">");
    out.push_str("<title>Open Kioku Plan</title>");
    out.push_str("<style>body{font-family:system-ui,-apple-system,BlinkMacSystemFont,'Segoe UI',sans-serif;line-height:1.45;margin:0;color:#17202a;background:#f8fafc}main{max-width:1040px;margin:0 auto;padding:32px 20px}.panel{background:#fff;border:1px solid #d8e0ea;border-radius:8px;padding:18px;margin:14px 0}h1,h2{line-height:1.2}code{background:#edf2f7;border-radius:4px;padding:2px 5px}table{border-collapse:collapse;width:100%;font-size:14px}th,td{border-bottom:1px solid #e5ebf2;padding:8px;text-align:left;vertical-align:top}.pill{display:inline-block;border:1px solid #b9c6d3;border-radius:999px;padding:2px 8px;margin:2px;background:#f8fafc}.warn{color:#8a4b00}</style>");
    out.push_str("</head><body><main>");
    out.push_str(&format!(
        "<h1>Plan</h1><p><strong>Task:</strong> {}</p>",
        html_escape(&report.task)
    ));
    out.push_str(&format!(
        "<section class=\"panel\"><h2>Summary</h2><p>{}</p><p><strong>Risk:</strong> {} {:.2} &nbsp; <strong>Confidence:</strong> {:?} {:.2}</p></section>",
        html_escape(&report.summary),
        html_escape(&report.risk.level),
        report.risk.score,
        report.confidence_breakdown.overall_enum,
        report.confidence_breakdown.overall_score
    ));

    out.push_str("<section class=\"panel\"><h2>Affected Files</h2>");
    write_html_results_table(&mut out, &report.primary_context);
    out.push_str("</section>");

    out.push_str("<section class=\"panel\"><h2>Affected Symbols</h2><ul>");
    if report.relevant_symbols.is_empty() {
        out.push_str("<li>None found.</li>");
    } else {
        for symbol in &report.relevant_symbols {
            out.push_str(&format!(
                "<li><code>{}</code> <span class=\"pill\">{:?}</span></li>",
                html_escape(&symbol.qualified_name),
                symbol.kind
            ));
        }
    }
    out.push_str("</ul></section>");

    out.push_str("<section class=\"panel\"><h2>Tests</h2><ul>");
    if report.validation.is_empty() {
        out.push_str("<li class=\"warn\">No validation candidates found.</li>");
    } else {
        for test in &report.validation {
            out.push_str(&format!(
                "<li><code>{}</code> via <code>{}</code><br><small>evidence: {}</small></li>",
                html_escape(&test.name),
                html_escape(test.command.as_deref().unwrap_or("manual validation")),
                html_escape(&evidence_refs_text(&test.evidence_refs))
            ));
        }
    }
    out.push_str("</ul></section>");

    out.push_str("<section class=\"panel\"><h2>Runtime Evidence</h2><ul>");
    if report.runtime_signals.is_empty() {
        out.push_str("<li>No runtime signals were attached to this plan.</li>");
    } else {
        for signal in &report.runtime_signals {
            out.push_str(&format!(
                "<li><code>{}</code> {} ({:?})</li>",
                html_escape(&signal.id),
                html_escape(&signal.message),
                signal.confidence
            ));
        }
    }
    out.push_str("</ul></section>");

    out.push_str("<section class=\"panel\"><h2>Boundary</h2>");
    out.push_str("<h3>Allowed</h3>");
    write_html_boundary_paths(&mut out, &report.recommended_change_boundary.allowed_files);
    write_html_boundary_files(&mut out, &report.recommended_change_boundary.allowed_rules);
    out.push_str("<h3>Caution</h3>");
    write_html_boundary_paths(&mut out, &report.recommended_change_boundary.caution_files);
    write_html_boundary_files(&mut out, &report.recommended_change_boundary.caution_rules);
    out.push_str("<h3>Forbidden</h3>");
    write_html_boundary_paths(
        &mut out,
        &report.recommended_change_boundary.forbidden_files,
    );
    write_html_forbidden_files(
        &mut out,
        &report.recommended_change_boundary.forbidden_rules,
    );
    out.push_str("</section>");

    out.push_str("<section class=\"panel\"><h2>Caveats</h2><ul>");
    for caveat in &report.evidence_quality.caveats {
        out.push_str(&format!("<li>{}</li>", html_escape(caveat)));
    }
    for negative in &report.negative_evidence {
        out.push_str(&format!(
            "<li>{}: {}</li>",
            html_escape(&negative.scope),
            html_escape(&negative.reason)
        ));
    }
    if report.evidence_quality.caveats.is_empty() && report.negative_evidence.is_empty() {
        out.push_str("<li>No caveats reported.</li>");
    }
    out.push_str("</ul></section>");

    out.push_str("<section class=\"panel\"><h2>Reproduce</h2>");
    out.push_str(&format!(
        "<p><code>ok plan --format html {}</code></p>",
        html_escape(&shell_quote(&report.task))
    ));
    out.push_str("<p>This report is source-safe by default: it lists paths, symbols, evidence handles, and validation guidance, not source snippets.</p>");
    out.push_str("</section></main></body></html>");
    out
}

fn write_html_results_table(out: &mut String, results: &[SearchResult]) {
    if results.is_empty() {
        out.push_str("<p>No files found.</p>");
        return;
    }
    out.push_str("<table><thead><tr><th>Path</th><th>Lines</th><th>Score</th><th>Evidence</th></tr></thead><tbody>");
    for result in results {
        let lines = result
            .line_range
            .as_ref()
            .map(|range| format!("{}-{}", range.start, range.end))
            .unwrap_or_else(|| "unknown".into());
        out.push_str(&format!(
            "<tr><td><code>{}</code></td><td>{}</td><td>{:.2}</td><td>{}</td></tr>",
            html_escape(&result.path.display().to_string()),
            html_escape(&lines),
            result.score,
            html_escape(&evidence_refs_text(&result.derived_evidence_ids()))
        ));
    }
    out.push_str("</tbody></table>");
}

fn write_html_boundary_paths(out: &mut String, files: &[PathBuf]) {
    if files.is_empty() {
        out.push_str("<p>None.</p>");
        return;
    }
    out.push_str("<ul>");
    for file in files {
        out.push_str(&format!(
            "<li><code>{}</code></li>",
            html_escape(&file.display().to_string())
        ));
    }
    out.push_str("</ul>");
}

fn write_html_boundary_files(out: &mut String, files: &[BoundaryFileRule]) {
    if files.is_empty() {
        out.push_str("<p>None.</p>");
        return;
    }
    out.push_str("<ul>");
    for file in files {
        out.push_str(&format!(
            "<li><code>{}</code>: {}<br><small>evidence: {}</small></li>",
            html_escape(&file.path.display().to_string()),
            html_escape(&file.reason),
            html_escape(&rule_evidence_text(file))
        ));
    }
    out.push_str("</ul>");
}

fn write_html_forbidden_files(out: &mut String, files: &[BoundaryForbiddenRule]) {
    if files.is_empty() {
        out.push_str("<p>None.</p>");
        return;
    }
    out.push_str("<ul>");
    for file in files {
        out.push_str(&format!(
            "<li><code>{}</code>: {}<br><small>evidence: {}</small></li>",
            html_escape(&file.pattern),
            html_escape(&file.reason),
            html_escape(&evidence_refs_text(&file.evidence_refs))
        ));
    }
    out.push_str("</ul>");
}

fn html_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn shell_quote(value: &str) -> String {
    if value
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '/' | ':'))
    {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

fn render_markdown(report: &PlanReport) -> String {
    let mut out = String::new();
    out.push_str(&format!("# Plan: {}\n\n", report.task));
    out.push_str(&format!("{}\n\n", report.summary));
    out.push_str(&format!(
        "## Risk\n\n- Level: `{}`\n- Score: `{:.2}`\n",
        report.risk.level, report.risk.score
    ));
    for reason in &report.risk.reasons {
        out.push_str(&format!("- {reason}\n"));
    }
    out.push_str("\n### Score Signals\n\n");
    write_markdown_score_components(&mut out, &report.score_breakdown);

    out.push_str("\n## Confidence\n\n");
    out.push_str(&format!(
        "- Overall: `{:?}` (`{:.2}`)\n",
        report.confidence_breakdown.overall_enum, report.confidence_breakdown.overall_score
    ));
    write_markdown_confidence_breakdown(&mut out, &report.confidence_breakdown);

    out.push_str("\n## Evidence Quality\n\n");
    write_markdown_evidence_quality(&mut out, &report.evidence_quality);

    out.push_str("\n## Negative Evidence\n\n");
    write_markdown_negative_evidence(&mut out, &report.negative_evidence);

    out.push_str("\n## Evidence Provenance\n\n");
    write_markdown_evidence_provenance(&mut out, report);

    out.push_str("\n## Primary Context\n\n");
    write_markdown_results(&mut out, &report.primary_context);

    out.push_str("\n## Relevant Symbols\n\n");
    if report.relevant_symbols.is_empty() {
        out.push_str("- None found\n");
    } else {
        for symbol in &report.relevant_symbols {
            out.push_str(&format!(
                "- `{}` ({:?})\n",
                symbol.qualified_name, symbol.kind
            ));
        }
    }

    out.push_str("\n## Impact Candidates\n\n");
    write_markdown_results(&mut out, &report.impact.direct_impacts);

    out.push_str("\n## Runtime Signals\n\n");
    write_markdown_runtime_signals(&mut out, &report.runtime_signals);

    out.push_str("\n## Validation Candidates\n\n");
    if report.validation.is_empty() {
        out.push_str("- None found\n");
    } else {
        for test in &report.validation {
            let command = test.command.as_deref().unwrap_or("manual validation");
            out.push_str(&format!(
                "- `{}` via `{}`; signals: {}; evidence: `{}`\n",
                test.name,
                command,
                top_score_signals(&test.score_breakdown),
                evidence_refs_text(&test.evidence_refs)
            ));
        }
    }

    out.push_str("\n## Repo Memory\n\n");
    if report.memory_facts.is_empty() {
        out.push_str("- None matched\n");
    } else {
        for result in &report.memory_facts {
            out.push_str(&format!(
                "- `{}` ({:.2}, source `{}`)\n",
                one_line(&result.fact.text),
                result.score,
                result.fact.source
            ));
        }
    }

    out.push_str("\n## Edit Boundary\n\n");
    write_markdown_boundary(&mut out, &report.recommended_change_boundary);

    out.push_str("\n## Recommended Next Steps\n\n");
    for step in &report.recommended_next_steps {
        out.push_str(&format!("- {step}\n"));
    }

    out.push_str("\n## Agent Tool Calls\n\n");
    for call in &report.tool_calls {
        out.push_str(&format!(
            "- `{}`: {} `{}`\n",
            call.tool, call.purpose, call.arguments
        ));
    }

    out
}

fn write_results(out: &mut String, results: &[SearchResult]) {
    if results.is_empty() {
        out.push_str("  - none found\n");
        return;
    }
    for result in results {
        let range = line_range(result);
        out.push_str(&format!(
            "  - {}{} [{:.3}; {}; evidence {}]: {}\n",
            result.path.display(),
            range,
            result.score,
            top_score_signals(&result.score_breakdown),
            evidence_refs_text(&result.derived_evidence_ids()),
            one_line(&result.snippet)
        ));
    }
}

fn write_markdown_results(out: &mut String, results: &[SearchResult]) {
    if results.is_empty() {
        out.push_str("- None found\n");
        return;
    }
    for result in results {
        out.push_str(&format!(
            "- `{}`{}: {}\n  - score: `{:.3}`; signals: {}\n",
            result.path.display(),
            line_range(result),
            one_line(&result.snippet),
            result.score,
            top_score_signals(&result.score_breakdown)
        ));
        out.push_str(&format!(
            "  - evidence: `{}`\n",
            result.derived_evidence_ids().join(", ")
        ));
    }
}

fn write_runtime_signals_text(out: &mut String, signals: &[RuntimeSignal]) {
    if signals.is_empty() {
        out.push_str("  - none found\n");
        return;
    }
    for signal in signals {
        let range = signal
            .file_range
            .as_ref()
            .map(|range| {
                let lines = range
                    .line_range
                    .as_ref()
                    .map(|line_range| format!(":{}-{}", line_range.start, line_range.end))
                    .unwrap_or_default();
                format!("{}{}", range.path.display(), lines)
            })
            .unwrap_or_else(|| "unknown location".into());
        out.push_str(&format!(
            "  - {} [{}; {:?}; evidence {}]\n",
            one_line(&signal.message),
            range,
            signal.confidence,
            signal.id
        ));
    }
}

fn write_markdown_runtime_signals(out: &mut String, signals: &[RuntimeSignal]) {
    if signals.is_empty() {
        out.push_str("- None found\n");
        return;
    }
    for signal in signals {
        let range = signal
            .file_range
            .as_ref()
            .map(|range| {
                let lines = range
                    .line_range
                    .as_ref()
                    .map(|line_range| format!(":{}-{}", line_range.start, line_range.end))
                    .unwrap_or_default();
                format!("{}{}", range.path.display(), lines)
            })
            .unwrap_or_else(|| "unknown location".into());
        out.push_str(&format!(
            "- `{}` at `{}` ({:?}); evidence `{}`\n",
            one_line(&signal.message),
            range,
            signal.confidence,
            signal.id
        ));
    }
}

fn write_markdown_score_components(out: &mut String, components: &[ScoreComponent]) {
    if components.is_empty() {
        out.push_str("- None\n");
        return;
    }
    for component in components.iter().take(3) {
        out.push_str(&format!(
            "- `{}` contribution `{:.3}`: {}\n",
            component.signal,
            component.contribution,
            one_line(&component.rationale)
        ));
    }
}

fn write_confidence_text(out: &mut String, breakdown: &ConfidenceBreakdown) {
    if !breakdown.blockers.is_empty() {
        out.push_str("Confidence blockers:\n");
        for blocker in &breakdown.blockers {
            out.push_str(&format!("  - {blocker}\n"));
        }
    }
    if !breakdown.caveats.is_empty() {
        out.push_str("Confidence caveats:\n");
        for caveat in &breakdown.caveats {
            out.push_str(&format!("  - {caveat}\n"));
        }
    }
    out.push_str("Confidence components:\n");
    for component in &breakdown.components {
        out.push_str(&format!(
            "  - {}: {:.2} × {:.2} = {:.2}\n",
            component.signal, component.normalized_value, component.weight, component.contribution
        ));
    }
}

fn write_markdown_confidence_breakdown(out: &mut String, breakdown: &ConfidenceBreakdown) {
    if !breakdown.blockers.is_empty() {
        out.push_str("- Blockers:\n");
        for blocker in &breakdown.blockers {
            out.push_str(&format!("  - {blocker}\n"));
        }
    }
    if !breakdown.caveats.is_empty() {
        out.push_str("- Caveats:\n");
        for caveat in &breakdown.caveats {
            out.push_str(&format!("  - {caveat}\n"));
        }
    }
    out.push_str("- Components:\n");
    for component in &breakdown.components {
        out.push_str(&format!(
            "  - `{}` score `{:.2}`, weight `{:.2}`, contribution `{:.2}`: {}\n",
            component.signal,
            component.normalized_value,
            component.weight,
            component.contribution,
            one_line(&component.rationale)
        ));
    }
}

fn write_evidence_quality_text(out: &mut String, quality: &EvidenceQuality) {
    out.push_str("Evidence quality:\n");
    out.push_str(&format!("  - mode: {}\n", quality.index_mode));
    out.push_str(&format!("  - freshness: {}\n", quality.freshness));
    out.push_str(&format!(
        "  - exact references: {}\n",
        quality.exact_reference_available
    ));
    out.push_str(&format!("  - runtime: {}\n", quality.runtime_available));
    out.push_str(&format!("  - history: {}\n", quality.history_available));
    out.push_str(&format!(
        "  - coverage/JUnit: {}\n",
        quality.test_coverage_available
    ));
    out.push_str(&format!(
        "  - skipped paths: {}, unresolved imports: {}, ambiguous edges: {}\n",
        quality.skipped_path_count, quality.unresolved_import_count, quality.ambiguous_edge_count
    ));
    if !quality.caveats.is_empty() {
        out.push_str("Evidence quality caveats:\n");
        for caveat in &quality.caveats {
            out.push_str(&format!("  - {caveat}\n"));
        }
    }
}

fn write_markdown_evidence_quality(out: &mut String, quality: &EvidenceQuality) {
    out.push_str(&format!("- Index mode: `{}`\n", quality.index_mode));
    out.push_str(&format!("- Freshness: `{}`\n", quality.freshness));
    out.push_str(&format!(
        "- Exact references: `{}`\n",
        quality.exact_reference_available
    ));
    out.push_str(&format!(
        "- Runtime evidence: `{}`\n",
        quality.runtime_available
    ));
    out.push_str(&format!(
        "- History evidence: `{}`\n",
        quality.history_available
    ));
    out.push_str(&format!(
        "- Coverage or JUnit evidence: `{}`\n",
        quality.test_coverage_available
    ));
    out.push_str(&format!(
        "- Counts: skipped paths `{}`, unresolved imports `{}`, ambiguous edges `{}`\n",
        quality.skipped_path_count, quality.unresolved_import_count, quality.ambiguous_edge_count
    ));
    if !quality.failed_optional_passes.is_empty() {
        out.push_str("- Failed optional passes:\n");
        for pass in &quality.failed_optional_passes {
            out.push_str(&format!("  - {pass}\n"));
        }
    }
    if !quality.caveats.is_empty() {
        out.push_str("- Caveats:\n");
        for caveat in &quality.caveats {
            out.push_str(&format!("  - {caveat}\n"));
        }
    }
}

fn write_negative_evidence_text(out: &mut String, items: &[NegativeEvidence]) {
    out.push_str("Negative evidence:\n");
    if items.is_empty() {
        out.push_str("  - none\n");
        return;
    }
    for item in items {
        out.push_str(&format!(
            "  - [{}] {} ({:.2})\n",
            item.scope, item.reason, item.confidence
        ));
        if let Some(probe) = &item.suggested_next_probe {
            out.push_str(&format!("    next probe: {probe}\n"));
        }
    }
}

fn write_markdown_negative_evidence(out: &mut String, items: &[NegativeEvidence]) {
    if items.is_empty() {
        out.push_str("- None\n");
        return;
    }
    for item in items {
        out.push_str(&format!(
            "- `{}`: {} (`{:.2}`)\n",
            item.scope,
            one_line(&item.reason),
            item.confidence
        ));
        out.push_str(&format!(
            "  - query: `{}`; inspected: `{}`\n",
            one_line(&item.query),
            item.inspected_sources.join(", ")
        ));
        if let Some(probe) = &item.suggested_next_probe {
            out.push_str(&format!("  - next probe: `{}`\n", one_line(probe)));
        }
    }
}

fn write_evidence_provenance_text(out: &mut String, report: &PlanReport) {
    out.push_str("Evidence provenance:\n");
    if report.evidence_by_section.is_empty() {
        out.push_str("  - none\n");
        return;
    }
    for (section, refs) in &report.evidence_by_section {
        out.push_str(&format!("  - {}: {}\n", section, evidence_refs_text(refs)));
    }
}

fn write_markdown_evidence_provenance(out: &mut String, report: &PlanReport) {
    if report.evidence_by_section.is_empty() {
        out.push_str("- None\n");
        return;
    }
    out.push_str("### Section References\n\n");
    for (section, refs) in &report.evidence_by_section {
        out.push_str(&format!(
            "- `{}`: `{}`\n",
            section,
            evidence_refs_text(refs)
        ));
    }
    out.push_str("\n### Evidence Items\n\n");
    if report.evidence.is_empty() {
        out.push_str("- None\n");
    } else {
        for item in &report.evidence {
            out.push_str(&format!(
                "- `{}` `{}` ({:?}): {}\n",
                item.id.0,
                item.source,
                item.source_type,
                one_line(&item.message)
            ));
        }
    }
}

fn evidence_refs_text(refs: &[String]) -> String {
    if refs.is_empty() {
        "none".into()
    } else {
        refs.join(", ")
    }
}

/// A rule's listed refs with the count its cap left out, so a short list does not read as the
/// whole evidence.
fn rule_evidence_text(rule: &BoundaryFileRule) -> String {
    let listed = evidence_refs_text(&rule.evidence_refs);
    if rule.evidence_refs_omitted == 0 {
        listed
    } else {
        format!("{listed} (+{} more not listed)", rule.evidence_refs_omitted)
    }
}

fn write_boundary_text(out: &mut String, boundary: &ChangeBoundary) {
    out.push_str("\nEdit boundary:\n");
    out.push_str("  allowed files:\n");
    if boundary.allowed_rules.is_empty() {
        write_paths(out, &boundary.allowed_files);
    } else {
        for rule in &boundary.allowed_rules {
            out.push_str(&format!(
                "  - {} [{}; evidence {}]\n",
                rule.path.display(),
                one_line(&rule.reason),
                rule_evidence_text(rule)
            ));
        }
    }
    out.push_str("  caution files:\n");
    if boundary.caution_rules.is_empty() {
        write_paths(out, &boundary.caution_files);
    } else {
        for rule in &boundary.caution_rules {
            out.push_str(&format!(
                "  - {} [{}; evidence {}]\n",
                rule.path.display(),
                one_line(&rule.reason),
                rule_evidence_text(rule)
            ));
        }
    }
    out.push_str("  forbidden patterns:\n");
    if boundary.forbidden_rules.is_empty() {
        write_paths(out, &boundary.forbidden_files);
    } else {
        for rule in &boundary.forbidden_rules {
            out.push_str(&format!(
                "  - {} [{}; evidence {}]\n",
                rule.pattern,
                one_line(&rule.reason),
                evidence_refs_text(&rule.evidence_refs)
            ));
        }
    }
    for requirement in &boundary.expansion_requirements {
        out.push_str(&format!(
            "  expansion requires evidence: {} [{}]\n",
            one_line(&requirement.reason),
            evidence_refs_text(&requirement.required_evidence_refs)
        ));
    }
    out.push_str(&format!(
        "  boundary evidence: {}\n",
        evidence_refs_text(&boundary.evidence_refs)
    ));
}

fn write_markdown_boundary(out: &mut String, boundary: &ChangeBoundary) {
    out.push_str("Allowed files:\n");
    if boundary.allowed_rules.is_empty() {
        write_paths(out, &boundary.allowed_files);
    } else {
        for rule in &boundary.allowed_rules {
            out.push_str(&format!(
                "- `{}`\n  - reason: {}\n  - evidence: `{}`\n",
                rule.path.display(),
                one_line(&rule.reason),
                rule_evidence_text(rule)
            ));
            if !rule.symbols.is_empty() {
                out.push_str(&format!(
                    "  - symbols: `{}`\n",
                    evidence_refs_text(&rule.symbols)
                ));
            }
        }
    }
    out.push_str("\nCaution files:\n");
    if boundary.caution_rules.is_empty() {
        write_paths(out, &boundary.caution_files);
    } else {
        for rule in &boundary.caution_rules {
            out.push_str(&format!(
                "- `{}`\n  - reason: {}\n  - evidence: `{}`\n",
                rule.path.display(),
                one_line(&rule.reason),
                rule_evidence_text(rule)
            ));
        }
    }
    out.push_str("\nForbidden patterns:\n");
    if boundary.forbidden_rules.is_empty() {
        write_paths(out, &boundary.forbidden_files);
    } else {
        for rule in &boundary.forbidden_rules {
            out.push_str(&format!(
                "- `{}`\n  - reason: {}\n  - evidence: `{}`\n",
                rule.pattern,
                one_line(&rule.reason),
                evidence_refs_text(&rule.evidence_refs)
            ));
        }
    }
    out.push_str("\nBoundary expansion:\n");
    if boundary.expansion_requirements.is_empty() {
        out.push_str("- Requires explicit evidence for any file outside `allowed_files`.\n");
    } else {
        for requirement in &boundary.expansion_requirements {
            out.push_str(&format!(
                "- {}\n  - required evidence refs: `{}`\n",
                one_line(&requirement.reason),
                evidence_refs_text(&requirement.required_evidence_refs)
            ));
        }
    }
    out.push_str("\nSignal hooks:\n");
    out.push_str(&format!(
        "- architecture: `{}`\n- ownership: `{}`\n- co-change: `{}`\n",
        evidence_refs_text(&boundary.signal_hooks.architecture_components),
        evidence_refs_text(&boundary.signal_hooks.ownership_sources),
        evidence_refs_text(&boundary.signal_hooks.cochange_sources)
    ));
    out.push_str(&format!(
        "\nBoundary evidence: `{}`\n",
        evidence_refs_text(&boundary.evidence_refs)
    ));
}

fn top_score_signals(components: &[ScoreComponent]) -> String {
    if components.is_empty() {
        return "no score signals".into();
    }
    components
        .iter()
        .filter(|component| component.contribution.abs() > 0.001)
        .take(3)
        .map(|component| format!("`{}` {:+.3}", component.signal, component.contribution))
        .collect::<Vec<_>>()
        .join(", ")
}

fn write_paths(out: &mut String, paths: &[PathBuf]) {
    if paths.is_empty() {
        out.push_str("- None\n");
        return;
    }
    for path in paths {
        out.push_str(&format!("- `{}`\n", path.display()));
    }
}

fn line_range(result: &SearchResult) -> String {
    result
        .line_range
        .as_ref()
        .map(|range| format!(":{}-{}", range.start, range.end))
        .unwrap_or_default()
}

fn one_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use open_kioku_core::{
        AnalysisFact, CodeChunk, Confidence, ConfidenceBreakdown, Evidence, EvidenceId,
        EvidenceSourceType, File, FileId, GraphEdgeType, GraphNodeType, IndexManifest, IndexMode,
        Language, LineRange, Repository, RepositoryId, SkipReason, SkipSource, SkippedPath, Symbol,
        SymbolId, SymbolKind, TestTarget, ValidationPlan,
    };
    use open_kioku_storage::IndexData;
    use open_kioku_storage_sqlite::SqliteStore;

    fn test_store() -> SqliteStore {
        test_store_with_analysis_facts(Vec::new())
    }

    fn test_store_with_analysis_facts(analysis_facts: Vec<AnalysisFact>) -> SqliteStore {
        test_store_with_analysis_facts_and_quality(
            analysis_facts,
            open_kioku_core::IndexQuality::default(),
        )
    }

    fn test_store_with_analysis_facts_and_quality(
        analysis_facts: Vec<AnalysisFact>,
        quality: open_kioku_core::IndexQuality,
    ) -> SqliteStore {
        test_store_with_analysis_facts_quality_and_indexed_at(analysis_facts, quality, Utc::now())
    }

    fn test_store_with_analysis_facts_quality_and_indexed_at(
        analysis_facts: Vec<AnalysisFact>,
        quality: open_kioku_core::IndexQuality,
        indexed_at: chrono::DateTime<Utc>,
    ) -> SqliteStore {
        let store = SqliteStore::open(":memory:").unwrap();
        let repo_id = RepositoryId::new("repo");
        let file_auth = File {
            id: FileId::new("auth"),
            repository_id: repo_id.clone(),
            path: PathBuf::from("src/auth.rs"),
            language: Language::Rust,
            size_bytes: 100,
            content_hash: "auth-hash".into(),
            is_generated: false,
            is_vendor: false,
            generated_by: None,
        };
        let file_lib = File {
            id: FileId::new("lib"),
            repository_id: repo_id.clone(),
            path: PathBuf::from("src/lib.rs"),
            language: Language::Rust,
            size_bytes: 100,
            content_hash: "lib-hash".into(),
            is_generated: false,
            is_vendor: false,
            generated_by: None,
        };
        let file_test = File {
            id: FileId::new("test"),
            repository_id: repo_id.clone(),
            path: PathBuf::from("tests/auth_flow.rs"),
            language: Language::Rust,
            size_bytes: 100,
            content_hash: "test-hash".into(),
            is_generated: false,
            is_vendor: false,
            generated_by: None,
        };
        let issue_token = Symbol {
            id: SymbolId::new("issue-token"),
            name: "issue_token".into(),
            qualified_name: "src::auth::issue_token".into(),
            kind: SymbolKind::Function,
            file_id: file_auth.id.clone(),
            range: Some(LineRange { start: 3, end: 5 }),
            language: Language::Rust,
            confidence: Confidence::High,
            provenance: open_kioku_core::EvidenceSourceType::TreeSitter,
            module_id: None,
            parent_symbol_id: None,
            scope_id: None,
            signature: None,
            visibility: open_kioku_core::Visibility::Unknown,
            alias_of: None,
        };
        let login_test = TestTarget {
            selection_tier: open_kioku_core::TestSelectionTier::default(),
            tier_justification: Vec::new(),
            id: "login-test".into(),
            name: "login_returns_valid_token".into(),
            file_id: file_test.id.clone(),
            range: Some(LineRange { start: 4, end: 7 }),
            command: Some("cargo test".into()),
            confidence: Confidence::High,
            reason: "test-like path".into(),
            evidence_refs: vec!["login-test".into()],
            score_breakdown: vec![ScoreComponent::single(
                "test_fixture_confidence",
                Confidence::High.score(),
                vec!["login-test".into()],
                "test-like path",
            )],
            origin: Default::default(),
        };
        let chunks = vec![
            CodeChunk {
                id: "auth-token".into(),
                file_id: file_auth.id.clone(),
                range: LineRange { start: 3, end: 5 },
                language: Language::Rust,
                text: "pub fn issue_token(context: &RequestContext, ttl_seconds: u64) -> String"
                    .into(),
                symbol_id: Some(issue_token.id.clone()),
            },
            CodeChunk {
                id: "lib-token".into(),
                file_id: file_lib.id.clone(),
                range: LineRange { start: 7, end: 10 },
                language: Language::Rust,
                text: "auth::issue_token(&context, 3600)".into(),
                symbol_id: None,
            },
            CodeChunk {
                id: "test-token".into(),
                file_id: file_test.id.clone(),
                range: LineRange { start: 4, end: 7 },
                language: Language::Rust,
                text: "fn login_returns_valid_token()".into(),
                symbol_id: None,
            },
        ];
        let manifest = IndexManifest {
            analysis_semantics: Some(open_kioku_core::AnalysisSemanticsState::current()),
            repository: Repository {
                id: repo_id,
                name: "repo".into(),
                root: PathBuf::from("."),
                branch: None,
                commit: None,
                indexed_at: None,
            },
            file_count: 3,
            symbol_count: 1,
            chunk_count: chunks.len(),
            indexed_at,
            schema_version: 1,
            index_mode: quality.index_mode,
            phase_reports: Vec::new(),
            quality,
            snapshot: None,
        };
        store
            .replace_index(IndexData {
                manifest: &manifest,
                files: &[file_auth, file_lib, file_test],
                symbols: &[issue_token],
                chunks: &chunks,
                tests: &[login_test],
                imports: &[],
                occurrences: &[],
                analysis_facts: &analysis_facts,
                scopes: &[],
                bindings: &[],
                call_sites: &[],
            })
            .unwrap();
        store
    }

    fn test_search_result(path: &str) -> SearchResult {
        SearchResult {
            path: PathBuf::from(path),
            line_range: Some(LineRange { start: 1, end: 3 }),
            snippet: "test fixture".into(),
            symbol: None,
            score: 1.0,
            match_reason: "lexical match".into(),
            evidence: vec!["lexical evidence".into()],
            evidence_refs: Vec::new(),
            confidence: 0.6,
            score_breakdown: vec![ScoreComponent::single(
                "test_score",
                1.0,
                vec!["test evidence".into()],
                "test fixture",
            )],
            exact_reference_provenance: None,
        }
    }

    #[test]
    fn negative_evidence_covers_missing_required_signals() {
        let primary_context = vec![test_search_result("tests/auth_flow.rs")];
        let risk = RiskReport {
            level: "medium".into(),
            score: 0.45,
            reasons: vec!["low confidence: top context did not match named task anchor".into()],
        };
        let context = ContextPack {
            task: "token".into(),
            intent: "code_change".into(),
            primary_files: primary_context.clone(),
            primary_symbols: Vec::new(),
            supporting_files: Vec::new(),
            dependency_edges: Vec::new(),
            runtime_signals: Vec::new(),
            test_candidates: Vec::new(),
            risk_report: risk.clone(),
            recommended_change_boundary: ChangeBoundary {
                allowed_files: vec![PathBuf::from("tests/auth_flow.rs")],
                caution_files: Vec::new(),
                forbidden_files: Vec::new(),
                evidence_refs: Vec::new(),
                ..Default::default()
            },
            validation_plan: ValidationPlan {
                commands: Vec::new(),
                tests: Vec::new(),
                requires_approval: true,
                evidence: Vec::new(),
            },
            evidence: Vec::new(),
            negative_evidence: Vec::new(),
            architecture_policy: None,
            confidence_summary: "fixture".into(),
            confidence_breakdown: ConfidenceBreakdown::default(),
            retrieval_diagnostics: Default::default(),
            pruned_source: None,
        };
        let impact = ImpactReport {
            direct_impacts_omitted: 0,
            indirect_impacts_omitted: 0,
            proven_impact: Vec::new(),
            proven_impact_omitted: 0,
            proven_impact_omitted_files: 0,
            possible_impact: Vec::new(),
            possible_impact_omitted: 0,
            possible_impact_omitted_files: 0,
            relationship_impact_caveats: Vec::new(),
            relationship_impact_reads: None,
            target: "tests/auth_flow.rs".into(),
            direct_impacts: Vec::new(),
            indirect_impacts: Vec::new(),
            risk_report: risk.clone(),
            evidence: Vec::new(),
            architecture_policy: None,
            score_breakdown: Vec::new(),
        };

        let items = negative_evidence_for_plan(PlanNegativeEvidenceInputs {
            task: "token",
            context: &context,
            primary_context: &primary_context,
            impact: &impact,
            validation: &[],
            exact_reference_count: 0,
            unmatched_anchors: &["TokenIssuer".to_string()],
            coverage: &CoverageInput::default(),
            pruned_source: &PrunedSourceLinks::default(),
        });
        let scopes = items
            .iter()
            .map(|item| item.scope.as_str())
            .collect::<std::collections::BTreeSet<_>>();

        for expected in [
            "anchor",
            "boundary",
            "exact_references",
            "history",
            "runtime",
            "validation",
        ] {
            assert!(scopes.contains(expected), "missing scope {expected}");
        }
        assert!(items.iter().all(|item| item.confidence >= 0.70));
        assert!(
            items
                .iter()
                .filter(|item| item.suggested_next_probe.is_some())
                .count()
                >= 5
        );
    }

    #[test]
    fn builds_evidence_backed_plan() {
        let store = test_store();
        let report = PlanEngine::new(&store).plan("token", 10).unwrap();
        let second = PlanEngine::new(&store).plan("token", 10).unwrap();

        assert_eq!(report.task, "token");
        assert!(!report.primary_context.is_empty());
        assert!(report
            .primary_context
            .iter()
            .any(|result| result.path == Path::new("src/auth.rs")));
        assert!(report
            .validation
            .iter()
            .any(|test| test.name == "login_returns_valid_token"));
        assert!(report
            .tool_calls
            .iter()
            .any(|call| call.tool == "impact_analysis"));
        assert_ne!(report.risk.level, "unknown");
        assert_eq!(report.evidence_by_section, second.evidence_by_section);
        assert!(report
            .primary_context
            .iter()
            .all(|result| !result.evidence_refs.is_empty()));
        assert!(report
            .validation
            .iter()
            .all(|test| !test.evidence_refs.is_empty()));
        assert!(!report.recommended_change_boundary.evidence_refs.is_empty());
        assert!(report
            .recommended_change_boundary
            .allowed_rules
            .iter()
            .any(|rule| rule.path == Path::new("src/auth.rs")
                && !rule.reason.is_empty()
                && !rule.evidence_refs.is_empty()));
        assert!(report
            .recommended_change_boundary
            .forbidden_rules
            .iter()
            .any(|rule| rule.pattern == "vendor/**" && !rule.reason.is_empty()));
        assert!(!report
            .recommended_change_boundary
            .expansion_requirements
            .is_empty());
    }

    #[test]
    fn plan_boundary_allows_relevant_symbols_declared_in_allowed_files() {
        // The store's file id for `src/auth.rs` is `auth`: a boundary that compared allowed
        // paths with symbol file ids never matched, and allowed no symbol at all.
        let store = test_store();
        let report = PlanEngine::new(&store).plan("token", 10).unwrap();

        assert!(report
            .recommended_change_boundary
            .allowed_files
            .contains(&PathBuf::from("src/auth.rs")));
        assert!(report
            .relevant_symbols
            .iter()
            .any(|symbol| symbol.qualified_name == "src::auth::issue_token"));
        assert_eq!(
            report.recommended_change_boundary.allowed_symbols,
            vec!["src::auth::issue_token".to_string()]
        );
    }

    #[test]
    fn boundary_symbols_match_allowed_files_by_normalised_path() {
        let symbol = |qualified_name: &str| Symbol {
            id: SymbolId::new(qualified_name),
            name: qualified_name.into(),
            qualified_name: qualified_name.into(),
            kind: SymbolKind::Function,
            file_id: FileId::new("unrelated-id"),
            range: None,
            language: Language::Rust,
            confidence: Confidence::High,
            provenance: open_kioku_core::EvidenceSourceType::TreeSitter,
            module_id: None,
            parent_symbol_id: None,
            scope_id: None,
            signature: None,
            visibility: open_kioku_core::Visibility::Unknown,
            alias_of: None,
        };
        let entry = symbol("ledger::Entry");
        let post = symbol("ledger::post");
        let audit = symbol("audit::record");
        let located = [
            (Path::new("./src/ledger.rs"), &post),
            (Path::new("src/audit.rs"), &audit),
            (Path::new("src//ledger.rs"), &entry),
        ];

        assert_eq!(
            allowed_symbols_for_boundary(&located, &[PathBuf::from("src/ledger.rs")]),
            vec!["ledger::Entry".to_string(), "ledger::post".to_string()]
        );
        assert!(allowed_symbols_for_boundary(&located, &[]).is_empty());
    }

    #[test]
    fn plan_surfaces_discovery_skip_caveat() {
        let quality = open_kioku_core::IndexQuality {
            skipped_paths: vec![SkippedPath {
                path: PathBuf::from("docs/guide.rs"),
                reason: SkipReason::FastMode,
                source: SkipSource::FastMode,
                safe_to_show: true,
            }],
            skip_counts: BTreeMap::from([(SkipReason::FastMode, 1)]),
            ..Default::default()
        };
        let store = test_store_with_analysis_facts_and_quality(Vec::new(), quality);

        let report = PlanEngine::new(&store).plan("token", 10).unwrap();
        assert!(report
            .risk
            .reasons
            .iter()
            .any(|reason| reason.contains("index skipped 1 path")));
        assert_eq!(report.evidence_quality.skipped_path_count, 1);
        assert!(report
            .evidence_quality
            .caveats
            .iter()
            .any(|caveat| caveat.contains("skipped 1 path")));
    }

    #[test]
    fn plan_surfaces_stale_index_warning() {
        let store = test_store_with_analysis_facts_quality_and_indexed_at(
            Vec::new(),
            open_kioku_core::IndexQuality::default(),
            Utc::now() - chrono::Duration::days(14),
        );

        let report = PlanEngine::new(&store).plan("token", 10).unwrap();

        assert_eq!(report.evidence_quality.freshness, "stale");
        assert!(report
            .risk
            .reasons
            .iter()
            .any(|reason| reason.contains("index is stale")));
    }

    #[test]
    fn plan_surfaces_fast_mode_caveat() {
        let quality = open_kioku_core::IndexQuality {
            index_mode: IndexMode::Fast,
            ..Default::default()
        };
        let store = test_store_with_analysis_facts_and_quality(Vec::new(), quality);

        let report = PlanEngine::new(&store).plan("token", 10).unwrap();

        assert_eq!(report.evidence_quality.index_mode, "fast");
        assert!(report
            .confidence_breakdown
            .caveats
            .iter()
            .any(|caveat| caveat.contains("fast index mode")));
    }

    #[test]
    fn plan_surfaces_ambiguous_edge_caveat() {
        let fact = AnalysisFact {
            id: "ambiguous-import".into(),
            file_id: FileId::new("auth"),
            symbol_id: None,
            target: "crate::payment".into(),
            target_kind: GraphNodeType::Module,
            target_symbol_id: None,
            ambiguity: Vec::new(),
            edge_type: GraphEdgeType::Imports,
            range: None,
            confidence: Confidence::Low,
            source: "open-kioku-import-resolver/ambiguous".into(),
            source_type: EvidenceSourceType::StaticAnalysis,
            message:
                "ambiguous import `crate::payment` matched 2 candidates; no high-confidence edge emitted"
                    .into(),
        };
        let store = test_store_with_analysis_facts(vec![fact]);

        let report = PlanEngine::new(&store).plan("token", 10).unwrap();

        assert_eq!(report.evidence_quality.ambiguous_edge_count, 1);
        assert!(report
            .evidence_quality
            .caveats
            .iter()
            .any(|caveat| caveat.contains("ambiguous edge")));
    }

    #[test]
    fn plan_surfaces_runtime_signals_and_attribution() {
        let runtime_fact = AnalysisFact {
            id: "runtime-auth-endpoint".into(),
            file_id: FileId::new("auth"),
            symbol_id: None,
            target: "POST /login".into(),
            target_kind: GraphNodeType::Endpoint,
            target_symbol_id: None,
            ambiguity: Vec::new(),
            edge_type: GraphEdgeType::ExposesEndpoint,
            range: Some(LineRange { start: 3, end: 5 }),
            confidence: Confidence::High,
            source: "open-kioku-runtime:.ok/runtime/spans.jsonl".into(),
            source_type: EvidenceSourceType::Runtime,
            message: "runtime endpoint observed in local trace artifact".into(),
        };
        let store = test_store_with_analysis_facts(vec![runtime_fact]);

        let report = PlanEngine::new(&store)
            .plan("change token login endpoint", 10)
            .unwrap();

        assert_eq!(report.runtime_signals.len(), 1);
        assert_eq!(report.runtime_signals[0].kind, "endpoint");
        assert!(report
            .evidence
            .iter()
            .any(|evidence| evidence.source_type == EvidenceSourceType::Runtime));
        // The runtime signal's id names the runtime record only, never a lexical line that
        // cites it.
        let runtime_id = report.runtime_signals[0].id.clone();
        let records = report
            .evidence
            .iter()
            .filter(|evidence| evidence.id.0 == runtime_id)
            .collect::<Vec<_>>();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].source_type, EvidenceSourceType::Runtime);
        assert!(report.primary_context.iter().any(|result| {
            result
                .score_breakdown
                .iter()
                .any(|component| component.signal == "runtime_corroboration")
        }));
        assert!(report.validation.iter().any(|test| {
            test.score_breakdown
                .iter()
                .any(|component| component.signal == "runtime_corroboration")
        }));
        let rendered = PlanFormat::Markdown.render(&report).unwrap();
        assert!(rendered.contains("## Runtime Signals"));
        assert!(rendered.contains("POST /login"));
    }

    #[test]
    fn renders_markdown_and_text() {
        let store = test_store();
        let report = PlanEngine::new(&store).plan("token", 10).unwrap();
        let markdown = PlanFormat::Markdown.render(&report).unwrap();
        let text = PlanFormat::Text.render(&report).unwrap();

        assert!(markdown.contains("# Plan: token"));
        assert!(markdown.contains("## Primary Context"));
        assert!(markdown.contains("Forbidden patterns:"));
        assert!(markdown.contains("Boundary expansion:"));
        assert!(text.contains("Plan: token"));
        assert!(text.contains("Validation candidates"));
        assert!(text.contains("Edit boundary:"));
    }

    #[test]
    fn preflight_is_concise_and_preserves_evidence_quality() {
        let store = test_store();
        let plan = PlanEngine::new(&store).plan("token", 10).unwrap();
        let preflight = PreflightReport::from_plan(&plan);

        assert!(!preflight.evidence_refs.is_empty());
        assert_eq!(
            preflight.evidence_quality.index_mode,
            plan.evidence_quality.index_mode
        );
        let rendered = PreflightFormat::Text.render(&preflight).unwrap();
        assert!(rendered.contains("Edit:"));
        assert!(rendered.contains("Run:"));
        let markdown = PreflightFormat::Markdown.render(&preflight).unwrap();
        assert!(markdown.contains("# Preflight: token"));
    }

    #[test]
    fn preflight_names_a_shared_command_once_and_the_brief_stays_small() {
        let store = test_store();
        let plan = PlanEngine::new(&store).plan("token", 10).unwrap();
        let mut preflight = PreflightReport::from_plan(&plan);
        // A large repository's answer: many files, eight selected tests behind one command,
        // one test with its own, and more risks and caveats than anyone reads first.
        let file = |index: usize| PreflightFile {
            path: PathBuf::from(format!("crates/sample/src/module_{index:02}.rs")),
            line_range: Some(LineRange { start: 10, end: 40 }),
            reason: "tantivy hybrid lexical match".into(),
            evidence_refs: vec!["a".repeat(64); 12],
        };
        preflight.edit_files = (0..12).map(file).collect();
        preflight.likely_affected_files = (20..45).map(file).collect();
        let test = |name: &str, command: &str| PreflightValidation {
            name: name.into(),
            command: Some(command.into()),
            reason: "test metadata matches changed file stem".into(),
            confidence: Confidence::High,
            evidence_refs: Vec::new(),
        };
        preflight.validation = (0..8)
            .map(|index| test(&format!("covers_case_{index}"), "cargo test"))
            .chain([test("auth_flow", "cargo test --test auth_flow")])
            .collect();
        preflight.risks = (0..33)
            .map(|index| format!("risk {index}: {}", "detail ".repeat(60)))
            .collect();
        preflight.caveats = (0..24).map(|index| format!("caveat {index}")).collect();

        let text = PreflightFormat::Text.render(&preflight).unwrap();
        assert_eq!(
            text.matches("  - cargo test  (8 selected tests)").count(),
            1
        );
        assert_eq!(text.matches("cargo test --test auth_flow").count(), 1);
        let markdown = PreflightFormat::Markdown.render(&preflight).unwrap();
        assert_eq!(markdown.matches("- `cargo test` — ").count(), 1);
        assert!(markdown.contains("  - `covers_case_7`"));

        let brief = PreflightFormat::Brief.render(&preflight).unwrap();
        assert!(brief.len() < 2_400, "{} bytes:\n{brief}", brief.len());
        assert!(brief.contains("Edit (8 of 12):"), "{brief}");
        assert!(brief.contains("  crates/sample/src/module_00.rs:10-40\n"));
        assert!(!brief.contains("module_08.rs"), "capped at eight");
        assert!(brief.contains("Likely affected (8 of 25):"));
        assert!(brief.contains(
            "  cargo test  (selected: covers_case_0, covers_case_1, covers_case_2, and 5 more)"
        ));
        assert!(brief.contains("  cargo test --test auth_flow  (selected: auth_flow)"));
        assert!(brief.contains("Risks (3 of 33):"));
        assert!(brief.contains("Caveats: 24 "));
        // No evidence reference reaches the short form.
        assert!(!brief.contains(&"a".repeat(64)));
        assert!(brief.ends_with("the evidence behind each file.\n"));

        // Long paths, names and commands are clipped, so the size stays bounded whatever the
        // repository's layout: a path keeps its end, which names the file.
        let deep = format!("{}/leaf_module.rs", "very_long_directory_name".repeat(9));
        preflight.edit_files = (0..12)
            .map(|_| PreflightFile {
                path: PathBuf::from(&deep),
                line_range: None,
                reason: String::new(),
                evidence_refs: Vec::new(),
            })
            .collect();
        preflight.likely_affected_files = preflight.edit_files.clone();
        preflight.validation = (0..6)
            .map(|index| {
                test(
                    &format!("test_{index}_{}", "a_very_long_test_name_".repeat(6)),
                    &format!("pytest {}", "tests/some/deep/path/".repeat(8)),
                )
            })
            .collect();
        let long = PreflightFormat::Brief.render(&preflight).unwrap();
        assert!(long.len() < 4_200, "{} bytes:\n{long}", long.len());
        assert!(long.contains("…"), "{long}");
        assert!(
            long.lines()
                .filter(|line| line.ends_with("leaf_module.rs"))
                .all(|line| line.chars().count() <= 2 + 96),
            "{long}"
        );
        assert_eq!(
            long.lines()
                .filter(|line| line.ends_with("leaf_module.rs"))
                .count(),
            16
        );

        // With nothing selected and nothing confirmed it still says so in a line each.
        preflight.edit_files.clear();
        preflight.likely_affected_files.clear();
        preflight.validation.clear();
        let empty = PreflightFormat::Brief.render(&preflight).unwrap();
        assert!(empty.contains("Edit: none confirmed"));
        assert!(empty.contains("Run: no test target was identified"));
    }

    #[test]
    fn caution_admits_structural_impacts_and_only_the_top_lexical_paths() {
        let primary = test_search_result("src/auth.rs");
        let mut direct_impacts = (0..12)
            .map(|rank| test_search_result(&format!("src/lexical_{rank}.rs")))
            .collect::<Vec<_>>();
        let mut exact = test_search_result("src/caller.rs");
        exact.match_reason = "exact symbol reference via SCIP".into();
        exact.exact_reference_provenance = Some(open_kioku_core::EvidenceSourceType::Scip);
        direct_impacts.push(exact);
        let impact_with = |direct_impacts: Vec<SearchResult>, indirect: &[&str]| ImpactReport {
            direct_impacts_omitted: 0,
            indirect_impacts_omitted: 0,
            proven_impact: Vec::new(),
            proven_impact_omitted: 0,
            proven_impact_omitted_files: 0,
            possible_impact: Vec::new(),
            possible_impact_omitted: 0,
            possible_impact_omitted_files: 0,
            relationship_impact_caveats: Vec::new(),
            relationship_impact_reads: None,
            target: "src/auth.rs".into(),
            direct_impacts,
            indirect_impacts: indirect
                .iter()
                .map(|path| test_search_result(path))
                .collect(),
            risk_report: RiskReport {
                level: "low".into(),
                score: 0.1,
                reasons: Vec::new(),
            },
            evidence: Vec::new(),
            architecture_policy: None,
            score_breakdown: Vec::new(),
        };
        let impact = impact_with(direct_impacts, &["src/indirect_0.rs"]);

        let boundary = change_boundary(
            std::slice::from_ref(&primary),
            &[],
            &impact,
            &ChangeBoundary::default(),
            None,
        );

        assert_eq!(boundary.caution_files.len(), MAX_LEXICAL_CAUTION_FILES + 1);
        assert!(!boundary
            .caution_files
            .contains(&PathBuf::from("src/indirect_0.rs")));
        assert!(boundary
            .caution_files
            .contains(&PathBuf::from("src/caller.rs")));
        assert!(boundary
            .caution_files
            .contains(&PathBuf::from("src/lexical_7.rs")));
        assert!(!boundary
            .caution_files
            .contains(&PathBuf::from("src/lexical_8.rs")));

        // Three direct lexical paths leave five of the eight for indirect lexical impacts.
        let direct_impacts = (0..3)
            .map(|rank| test_search_result(&format!("src/lexical_{rank}.rs")))
            .collect::<Vec<_>>();
        let indirect = (0..7)
            .map(|rank| format!("src/indirect_{rank}.rs"))
            .collect::<Vec<_>>();
        let indirect = indirect.iter().map(String::as_str).collect::<Vec<_>>();
        let boundary = change_boundary(
            &[primary],
            &[],
            &impact_with(direct_impacts, &indirect),
            &ChangeBoundary::default(),
            None,
        );
        assert_eq!(boundary.caution_files.len(), MAX_LEXICAL_CAUTION_FILES);
        assert!(boundary
            .caution_files
            .contains(&PathBuf::from("src/indirect_4.rs")));
        assert!(!boundary
            .caution_files
            .contains(&PathBuf::from("src/indirect_5.rs")));
    }

    #[test]
    fn boundary_rules_keep_primary_allowed_and_impact_caution() {
        let mut primary = test_search_result("src/auth.rs");
        primary.reconcile_score_breakdown();
        let mut impact_result = test_search_result("src/lib.rs");
        impact_result.reconcile_score_breakdown();
        let impact = ImpactReport {
            direct_impacts_omitted: 0,
            indirect_impacts_omitted: 0,
            proven_impact: Vec::new(),
            proven_impact_omitted: 0,
            proven_impact_omitted_files: 0,
            possible_impact: Vec::new(),
            possible_impact_omitted: 0,
            possible_impact_omitted_files: 0,
            relationship_impact_caveats: Vec::new(),
            relationship_impact_reads: None,
            target: "src/auth.rs".into(),
            direct_impacts: vec![impact_result],
            indirect_impacts: Vec::new(),
            risk_report: RiskReport {
                level: "low".into(),
                score: 0.1,
                reasons: Vec::new(),
            },
            evidence: Vec::new(),
            architecture_policy: None,
            score_breakdown: Vec::new(),
        };

        let boundary = change_boundary(&[primary], &[], &impact, &ChangeBoundary::default(), None);

        assert!(boundary
            .allowed_rules
            .iter()
            .any(|rule| rule.path == Path::new("src/auth.rs")
                && !rule.reason.is_empty()
                && !rule.evidence_refs.is_empty()));
        assert!(boundary
            .caution_rules
            .iter()
            .any(|rule| rule.path == Path::new("src/lib.rs")
                && !rule.reason.is_empty()
                && !rule.evidence_refs.is_empty()));
        assert!(boundary
            .forbidden_rules
            .iter()
            .any(|rule| rule.pattern == "vendor/**" && !rule.reason.is_empty()));
        assert!(!boundary.expansion_requirements.is_empty());
    }

    /// Build output is forbidden where discovery pruned it, by the coverage record and at any
    /// depth, not by a root name: a root `build/` package the index walked is editable, a nested
    /// `web/dist/` bundle is not, and an undeclared directory holding committed source (a guess
    /// the coverage record already reports) is left out (#661).
    #[test]
    fn forbidden_build_output_follows_the_pruned_directories_the_index_recorded() {
        use open_kioku_core::{IndexCoverage, PruneReason, PrunedDir};
        let impact = ImpactReport {
            direct_impacts_omitted: 0,
            indirect_impacts_omitted: 0,
            proven_impact: Vec::new(),
            proven_impact_omitted: 0,
            proven_impact_omitted_files: 0,
            possible_impact: Vec::new(),
            possible_impact_omitted: 0,
            possible_impact_omitted_files: 0,
            relationship_impact_caveats: Vec::new(),
            relationship_impact_reads: None,
            target: "src/auth.rs".into(),
            direct_impacts: Vec::new(),
            indirect_impacts: Vec::new(),
            risk_report: RiskReport {
                level: "low".into(),
                score: 0.1,
                reasons: Vec::new(),
            },
            evidence: Vec::new(),
            architecture_policy: None,
            score_breakdown: Vec::new(),
        };
        let patterns = |boundary: &ChangeBoundary| {
            boundary
                .forbidden_rules
                .iter()
                .map(|rule| rule.pattern.clone())
                .collect::<Vec<_>>()
        };

        // No coverage record, or one with nothing pruned: no build-output rule at all.
        let boundary = change_boundary(
            &[test_search_result("build/plan.go")],
            &[],
            &impact,
            &ChangeBoundary::default(),
            Some(&IndexCoverage::default()),
        );
        for name_rule in ["build/**", "dist/**", "target/**"] {
            assert!(!patterns(&boundary).contains(&name_rule.to_string()));
        }
        assert!(boundary
            .allowed_files
            .contains(&PathBuf::from("build/plan.go")));
        assert!(patterns(&boundary).contains(&"node_modules/**".to_string()));

        let mut coverage = IndexCoverage::default();
        let dir = |path: &str, reason, tracked| PrunedDir {
            path: path.into(),
            reason,
            tracked_source_files: tracked,
        };
        coverage.record_pruned_dirs(
            vec![
                dir("target", PruneReason::BuildOutput, Some(0)),
                dir("web/dist", PruneReason::BuildOutput, Some(60)),
                dir("gen/build", PruneReason::UndeclaredBuildDir, None),
                dir("tools/build", PruneReason::UndeclaredBuildDir, Some(3)),
                dir("svc/node_modules", PruneReason::Dependencies, Some(0)),
                dir("py/.venv", PruneReason::VirtualEnv, Some(0)),
                dir("vendor/ledger", PruneReason::Submodule, Some(0)),
                dir("tools/ledger", PruneReason::Submodule, Some(2)),
                dir("App/bin", PruneReason::MsbuildOutput, Some(0)),
                dir("Tool/bin", PruneReason::MsbuildOutput, Some(1)),
            ],
            0,
        );
        let boundary = change_boundary(
            &[test_search_result("src/auth.rs")],
            &[],
            &impact,
            &ChangeBoundary::default(),
            Some(&coverage),
        );
        let rules = &boundary.forbidden_rules;
        for (pattern, evidence) in [
            ("target/**", "coverage:pruned:target"),
            ("web/dist/**", "coverage:pruned:web/dist"),
            ("gen/build/**", "coverage:pruned:gen/build"),
            ("svc/node_modules/**", "coverage:pruned:svc/node_modules"),
            ("py/.venv/**", "coverage:pruned:py/.venv"),
            ("vendor/ledger/**", "coverage:pruned:vendor/ledger"),
            ("App/bin/**", "coverage:pruned:App/bin"),
        ] {
            let rule = rules
                .iter()
                .find(|rule| rule.pattern == pattern)
                .unwrap_or_else(|| panic!("{pattern} is forbidden: {rules:?}"));
            assert_eq!(rule.evidence_refs, vec![evidence.to_string()]);
            assert!(
                rule.reason.starts_with("discovery pruned"),
                "{}",
                rule.reason
            );
            assert!(boundary.forbidden_files.contains(&PathBuf::from(pattern)));
        }
        assert!(!patterns(&boundary).contains(&"tools/build/**".to_string()));
        // A `.git` over tracked source is stray: the files are this repository's.
        assert!(!patterns(&boundary).contains(&"tools/ledger/**".to_string()));
        // A committed script beside MSBuild's output is source, not output (#684).
        assert!(!patterns(&boundary).contains(&"Tool/bin/**".to_string()));
        assert!(!patterns(&boundary).contains(&"build/**".to_string()));
        // The patterns stay sorted and unique.
        let mut sorted = patterns(&boundary);
        sorted.sort();
        sorted.dedup();
        assert_eq!(patterns(&boundary), sorted);

        // A 60-package monorepo: every bundle is forbidden, not only the fifty a status
        // summary names.
        let mut monorepo = IndexCoverage::default();
        monorepo.record_pruned_dirs(
            (1..=60)
                .map(|index| {
                    dir(
                        &format!("packages/p{index}/dist"),
                        PruneReason::BuildOutput,
                        Some(0),
                    )
                })
                .collect(),
            0,
        );
        let boundary = change_boundary(
            &[test_search_result("src/auth.rs")],
            &[],
            &impact,
            &ChangeBoundary::default(),
            Some(&monorepo),
        );
        for index in 1..=60 {
            let pattern = format!("packages/p{index}/dist/**");
            assert!(patterns(&boundary).contains(&pattern), "{pattern}");
        }
    }

    #[test]
    fn boundary_rules_cite_only_their_own_capped_refs() {
        // Twenty primary results give the plan a boundary list well past the fallback cap.
        let primary = (0..20)
            .map(|rank| test_search_result(&format!("src/primary_{rank:02}.rs")))
            .collect::<Vec<_>>();
        // One impact path with more evidence lines than a rule lists, one with a single line.
        let mut wide = test_search_result("src/wide.rs");
        wide.evidence = (0..12).map(|line| format!("reference {line}")).collect();
        let narrow = test_search_result("src/narrow.rs");
        let impact = ImpactReport {
            direct_impacts_omitted: 0,
            indirect_impacts_omitted: 0,
            proven_impact: Vec::new(),
            proven_impact_omitted: 0,
            proven_impact_omitted_files: 0,
            possible_impact: Vec::new(),
            possible_impact_omitted: 0,
            possible_impact_omitted_files: 0,
            relationship_impact_caveats: Vec::new(),
            relationship_impact_reads: None,
            target: "src/primary_00.rs".into(),
            direct_impacts: vec![wide, narrow.clone()],
            indirect_impacts: Vec::new(),
            risk_report: RiskReport {
                level: "low".into(),
                score: 0.1,
                reasons: Vec::new(),
            },
            evidence: Vec::new(),
            architecture_policy: None,
            score_breakdown: Vec::new(),
        };
        // The context boundary names a caution path the impact report does not hold and carries
        // its own uncapped ref list, which no rule may copy.
        let context_boundary = ChangeBoundary {
            caution_files: vec![PathBuf::from("src/upstream_only.rs")],
            evidence_refs: (0..80)
                .map(|index| format!("context:unrelated:{index}"))
                .collect(),
            ..Default::default()
        };

        let boundary = change_boundary(&primary, &[], &impact, &context_boundary, None);
        let sections = evidence_by_section(&primary, &impact, &[], &boundary, &[], &[]);
        let boundary_section = sections["boundary"].iter().collect::<BTreeSet<_>>();

        for rule in boundary
            .allowed_rules
            .iter()
            .chain(boundary.caution_rules.iter())
        {
            assert!(
                rule.evidence_refs.len() <= MAX_RULE_EVIDENCE_REFS,
                "{rule:?}"
            );
            let own = primary
                .iter()
                .chain(impact.direct_impacts.iter())
                .filter(|result| result.path == rule.path)
                .flat_map(|result| result.derived_evidence_ids())
                .collect::<BTreeSet<_>>();
            for evidence_ref in &rule.evidence_refs {
                assert!(
                    own.contains(evidence_ref) || boundary_section.contains(evidence_ref),
                    "{} cites {evidence_ref}, which neither its path nor the plan boundary holds",
                    rule.path.display()
                );
            }
        }
        let caution_rule = |path: &str| {
            boundary
                .caution_rules
                .iter()
                .find(|rule| rule.path == Path::new(path))
                .unwrap_or_else(|| {
                    panic!("no caution rule for {path}: {:?}", boundary.caution_rules)
                })
        };

        // Past the cap: ten of its twelve refs, all its own, and the two left out counted.
        let wide_rule = caution_rule("src/wide.rs");
        assert_eq!(wide_rule.evidence_refs.len(), MAX_RULE_EVIDENCE_REFS);
        assert_eq!(wide_rule.evidence_refs_omitted, 2);
        assert!(wide_rule
            .evidence_refs
            .iter()
            .all(|evidence_ref| evidence_ref.starts_with("search:src/wide.rs:")));

        // Within the cap: exactly its own ref, nothing borrowed from other paths.
        let narrow_rule = caution_rule("src/narrow.rs");
        assert_eq!(narrow_rule.evidence_refs, narrow.derived_evidence_ids());
        assert_eq!(narrow_rule.evidence_refs_omitted, 0);

        // No evidence of its own: a few refs of the plan's capped boundary list, the rest
        // counted, and never the context boundary's unrelated list.
        let upstream_rule = caution_rule("src/upstream_only.rs");
        assert_eq!(
            upstream_rule.evidence_refs.len(),
            MAX_RULE_FALLBACK_EVIDENCE_REFS
        );
        assert!(upstream_rule
            .evidence_refs
            .iter()
            .all(|evidence_ref| boundary_section.contains(evidence_ref)));
        assert_eq!(
            upstream_rule.evidence_refs_omitted,
            boundary.evidence_refs.len() - MAX_RULE_FALLBACK_EVIDENCE_REFS
        );
        assert_ne!(upstream_rule.evidence_refs, boundary.evidence_refs);
        assert!(!upstream_rule
            .evidence_refs
            .iter()
            .any(|evidence_ref| evidence_ref.starts_with("context:unrelated:")));
    }

    #[test]
    fn exact_refs_survive_the_rule_and_boundary_caps_ahead_of_lexical_lines() {
        // A primary result with eleven lexical lines and one exact symbol-anchor line: the
        // `search:` refs sort ahead of `symbol:`, so a cap applied in file order cut the anchor.
        let mut anchored = test_search_result("src/limits.rs");
        anchored.evidence = (0..12).map(|line| format!("lexical line {line}")).collect();
        anchored.evidence_refs = (0..12)
            .map(|line| format!("search:src/limits.rs:1-3:{line}"))
            .collect();
        anchored.evidence_refs[5] = "symbol:limit-anchor".into();
        // Twenty more primary results fill the boundary list past its cap with lexical refs.
        let mut primary = vec![anchored];
        primary.extend((0..20).map(|rank| {
            let mut result = test_search_result(&format!("src/primary_{rank:02}.rs"));
            result.evidence = (0..3).map(|line| format!("lexical line {line}")).collect();
            result
        }));
        // An exact reference in a file that sorts last.
        let mut exact = test_search_result("src/zz_caller.rs");
        exact.exact_reference_provenance = Some(EvidenceSourceType::Scip);
        exact.evidence_refs = vec!["search:src/zz_caller.rs:1-3:0".into()];
        let impact = ImpactReport {
            direct_impacts_omitted: 0,
            indirect_impacts_omitted: 0,
            proven_impact: Vec::new(),
            proven_impact_omitted: 0,
            proven_impact_omitted_files: 0,
            possible_impact: Vec::new(),
            possible_impact_omitted: 0,
            possible_impact_omitted_files: 0,
            relationship_impact_caveats: Vec::new(),
            relationship_impact_reads: None,
            target: "src/limits.rs".into(),
            direct_impacts: vec![exact],
            indirect_impacts: Vec::new(),
            risk_report: RiskReport {
                level: "low".into(),
                score: 0.1,
                reasons: Vec::new(),
            },
            evidence: Vec::new(),
            architecture_policy: None,
            score_breakdown: Vec::new(),
        };

        let boundary = change_boundary(&primary, &[], &impact, &ChangeBoundary::default(), None);

        let rule = boundary
            .allowed_rules
            .iter()
            .find(|rule| rule.path == Path::new("src/limits.rs"))
            .expect("the anchored file is allowed");
        assert_eq!(rule.evidence_refs.len(), MAX_RULE_EVIDENCE_REFS);
        assert_eq!(rule.evidence_refs_omitted, 2);
        assert!(
            rule.evidence_refs
                .contains(&"symbol:limit-anchor".to_string()),
            "{:?}",
            rule.evidence_refs
        );
        // Survivors are still listed in file order.
        let mut ordered = rule.evidence_refs.clone();
        ordered.sort_by(|left, right| compare_evidence_refs(left, right));
        assert_eq!(rule.evidence_refs, ordered);

        assert_eq!(boundary.evidence_refs.len(), 50);
        for exact_ref in ["symbol:limit-anchor", "search:src/zz_caller.rs:1-3:0"] {
            assert!(
                boundary.evidence_refs.contains(&exact_ref.to_string()),
                "{exact_ref} was cut: {:?}",
                boundary.evidence_refs
            );
        }
    }

    #[test]
    fn graph_edges_alone_past_the_cap_never_displace_exact_references_or_symbol_anchors() {
        // Sixty graph-neighbour edges sort ahead of everything; an exact reference and a
        // symbol anchor must still survive the 50-ref boundary cap and a 10-ref rule cap.
        let mut neighbours = test_search_result("src/limits.rs");
        neighbours.evidence = (0..61).map(|line| format!("graph line {line}")).collect();
        neighbours.evidence_refs = (0..60).map(|edge| format!("edge:{edge:03}")).collect();
        neighbours.evidence_refs.push("symbol:limit-anchor".into());
        let mut exact = test_search_result("src/zz_caller.rs");
        exact.exact_reference_provenance = Some(EvidenceSourceType::Scip);
        exact.evidence_refs = vec!["search:src/zz_caller.rs:1-3:0".into()];
        let exact_refs = exact_evidence_refs([&neighbours, &exact]);

        let boundary = boundary_evidence_refs(
            std::slice::from_ref(&neighbours),
            std::slice::from_ref(&exact),
            &exact_refs,
        );
        assert_eq!(boundary.len(), 50);
        for kept in ["search:src/zz_caller.rs:1-3:0", "symbol:limit-anchor"] {
            assert!(boundary.contains(&kept.to_string()), "{kept} was cut");
        }

        let (rule_refs, omitted) = capped_refs(
            neighbours.evidence_refs.clone(),
            MAX_RULE_EVIDENCE_REFS,
            &exact_refs,
        );
        assert_eq!(omitted, 51);
        assert!(rule_refs.contains(&"symbol:limit-anchor".to_string()));
        let mut ordered = rule_refs.clone();
        ordered.sort_by(|left, right| compare_evidence_refs(left, right));
        assert_eq!(rule_refs, ordered);
    }

    #[test]
    fn capped_rule_refs_keep_the_first_lines_of_a_path() {
        let impact_at = |starts: &[u32]| ImpactReport {
            direct_impacts_omitted: 0,
            indirect_impacts_omitted: 0,
            proven_impact: Vec::new(),
            proven_impact_omitted: 0,
            proven_impact_omitted_files: 0,
            possible_impact: Vec::new(),
            possible_impact_omitted: 0,
            possible_impact_omitted_files: 0,
            relationship_impact_caveats: Vec::new(),
            relationship_impact_reads: None,
            target: "src/auth.rs".into(),
            direct_impacts: starts
                .iter()
                .map(|start| {
                    let mut result = test_search_result("src/lines.rs");
                    result.line_range = Some(LineRange {
                        start: *start,
                        end: start + 2,
                    });
                    result
                })
                .collect(),
            indirect_impacts: Vec::new(),
            risk_report: RiskReport {
                level: "low".into(),
                score: 0.1,
                reasons: Vec::new(),
            },
            evidence: Vec::new(),
            architecture_policy: None,
            score_breakdown: Vec::new(),
        };
        let lines_rule = |starts: &[u32]| {
            change_boundary(
                &[test_search_result("src/auth.rs")],
                &[],
                &impact_at(starts),
                &ChangeBoundary::default(),
                None,
            )
            .caution_rules
            .into_iter()
            .find(|rule| rule.path == Path::new("src/lines.rs"))
            .expect("src/lines.rs is a caution file")
        };

        // As text `:10-12` sorts before `:2-4`; in file order line 2 comes first.
        assert_eq!(
            lines_rule(&[10, 2]).evidence_refs,
            vec![
                "search:src/lines.rs:2-4:0".to_string(),
                "search:src/lines.rs:10-12:0".to_string()
            ]
        );

        // Past the cap, the refs kept are the path's first ten lines, not the first ten as text.
        let starts = (1..=12).map(|rank| rank * 2).collect::<Vec<u32>>();
        let rule = lines_rule(&starts);
        let expected = starts[..MAX_RULE_EVIDENCE_REFS]
            .iter()
            .map(|start| format!("search:src/lines.rs:{start}-{}:0", start + 2))
            .collect::<Vec<_>>();
        assert_eq!(rule.evidence_refs, expected);
        assert_eq!(rule.evidence_refs_omitted, 2);

        // Other shapes keep string order within their scheme; schemes stay in string order.
        let mut mixed = vec![
            "test:b".to_string(),
            "search:src/a.rs:10-12:0".to_string(),
            "region:adjacent-unit:3-6".to_string(),
            "search:src/a.rs:2-4:1".to_string(),
            "region:adjacent-unit:12-16".to_string(),
            "search:src/a.rs:2-4:0".to_string(),
        ];
        mixed.sort_by(|left, right| compare_evidence_refs(left, right));
        assert_eq!(
            mixed,
            vec![
                "region:adjacent-unit:12-16",
                "region:adjacent-unit:3-6",
                "search:src/a.rs:2-4:0",
                "search:src/a.rs:2-4:1",
                "search:src/a.rs:10-12:0",
                "test:b",
            ]
        );

        // The plan's 50-ref boundary list keeps a path's first fifty lines too, so the refs a rule
        // borrows are the first lines; as text `:60-60` would outrank `:7-7`, `:8-8` and `:9-9`.
        let primary = (1..=60)
            .map(|start| {
                let mut result = test_search_result("src/big.rs");
                result.line_range = Some(LineRange { start, end: start });
                result
            })
            .collect::<Vec<_>>();
        let context_boundary = ChangeBoundary {
            caution_files: vec![PathBuf::from("src/upstream_only.rs")],
            ..Default::default()
        };
        let no_impact = impact_at(&[]);
        let boundary = change_boundary(&primary, &[], &no_impact, &context_boundary, None);
        let first_lines = |count: u32| {
            (1..=count)
                .map(|line| format!("search:src/big.rs:{line}-{line}:0"))
                .collect::<Vec<_>>()
        };
        assert_eq!(boundary.evidence_refs, first_lines(50));
        let sections = evidence_by_section(&primary, &no_impact, &[], &boundary, &[], &[]);
        assert_eq!(sections["boundary"], first_lines(50));
        assert_eq!(sections["primary_context"], first_lines(60));
        let upstream_rule = boundary
            .caution_rules
            .iter()
            .find(|rule| rule.path == Path::new("src/upstream_only.rs"))
            .expect("src/upstream_only.rs is a caution file");
        assert_eq!(upstream_rule.evidence_refs, first_lines(3));
        assert_eq!(upstream_rule.evidence_refs_omitted, 47);
    }

    #[test]
    fn plan_from_bounded_context_reuses_context_impact() {
        let store = test_store();
        let evidence = Evidence {
            id: EvidenceId::new("context:bounded-search"),
            source: "open-kioku-context".into(),
            source_type: EvidenceSourceType::Lexical,
            file_range: None,
            symbol_id: None,
            confidence: Confidence::Medium,
            message:
                "context pack used persisted search results without full-table impact expansion"
                    .into(),
            indexed_at: Utc::now(),

            confidence_score: None,
            confidence_reason: None,
            freshness: None,
        };
        let primary = SearchResult {
            path: PathBuf::from("src/auth.rs"),
            line_range: Some(LineRange { start: 3, end: 5 }),
            snippet: "pub fn issue_token()".into(),
            symbol: None,
            score: 1.0,
            match_reason: "test".into(),
            evidence: vec!["test evidence".into()],
            evidence_refs: Vec::new(),
            confidence: 1.0,
            score_breakdown: vec![ScoreComponent::single(
                "test_score",
                1.0,
                vec!["test evidence".into()],
                "test fixture",
            )],
            exact_reference_provenance: None,
        };
        let context = ContextPack {
            task: "token".into(),
            intent: "understanding".into(),
            primary_files: vec![primary],
            primary_symbols: Vec::new(),
            supporting_files: Vec::new(),
            dependency_edges: Vec::new(),
            runtime_signals: Vec::new(),
            test_candidates: Vec::new(),
            risk_report: RiskReport {
                level: "low".into(),
                score: 0.1,
                reasons: vec!["bounded context built from persisted search results".into()],
            },
            recommended_change_boundary: ChangeBoundary {
                allowed_files: vec![PathBuf::from("src/auth.rs")],
                caution_files: Vec::new(),
                forbidden_files: Vec::new(),
                evidence_refs: Vec::new(),
                ..Default::default()
            },
            validation_plan: ValidationPlan {
                commands: Vec::new(),
                tests: Vec::new(),
                requires_approval: true,
                evidence: vec![evidence.clone()],
            },
            evidence: vec![evidence],
            negative_evidence: Vec::new(),
            architecture_policy: None,
            confidence_summary: "bounded".into(),
            confidence_breakdown: ConfidenceBreakdown::default(),
            retrieval_diagnostics: Default::default(),
            pruned_source: None,
        };

        let report = PlanEngine::new(&store)
            .plan_from_context("token", 5, context)
            .unwrap();

        assert_eq!(report.impact.target, "src/auth.rs");
        assert_eq!(report.impact.risk_report.level, "low");
        assert_eq!(report.impact.evidence.len(), 1);
        assert_eq!(report.impact.evidence[0].id.0, "context:bounded-search");
        assert!(!report.score_breakdown.is_empty());
        assert!(!report.confidence_breakdown.components.is_empty());
        assert!(report
            .confidence_breakdown
            .caveats
            .iter()
            .any(|caveat| caveat.contains("exact symbol/reference")));
        assert!(!report.primary_context[0].score_breakdown.is_empty());
        assert!(!report.impact.score_breakdown.is_empty());
        assert!(
            (open_kioku_core::score_component_total(&report.primary_context[0].score_breakdown)
                - report.primary_context[0].score)
                .abs()
                < 0.001
        );
    }

    #[test]
    fn primary_language_keys_are_read_only_beside_a_majority_gap() {
        let store = test_store();
        let selected = vec![test_search_result("src/auth.rs")];
        assert!(selected[0].symbol.is_none());
        let gap = |indexed: usize, git_ignored: usize| {
            let mut coverage = open_kioku_core::IndexCoverage::default();
            for index in 0..indexed + git_ignored {
                coverage.record_discovered(&Language::Rust);
                if index < indexed {
                    coverage.record_indexed(&Language::Rust, false);
                } else {
                    coverage.record_skipped(&Language::Rust, SkipReason::Ignored);
                    coverage.record_policy_exclusion(
                        &Language::Rust,
                        SkipSource::GitIgnore,
                        Some("src"),
                    );
                }
            }
            coverage.gaps()
        };
        // No gap, and a gap too small to be a majority: nothing is looked up.
        assert!(
            open_kioku_context::primary_language_keys(&store, &[], &selected)
                .unwrap()
                .is_empty()
        );
        let mut too_large = open_kioku_core::IndexCoverage::default();
        for index in 0..50 {
            too_large.record_discovered(&Language::Rust);
            if index < 48 {
                too_large.record_indexed(&Language::Rust, false);
            } else {
                too_large.record_skipped(&Language::Rust, SkipReason::TooLarge);
            }
        }
        let minority = too_large.gaps();
        assert_eq!(minority.len(), 1, "{minority:?}");
        assert!(!minority[0].is_majority());
        assert!(
            open_kioku_context::primary_language_keys(&store, &minority, &selected)
                .unwrap()
                .is_empty()
        );
        // A majority gap: the indexed file record of the selection names its language.
        let majority = gap(3, 25);
        assert!(majority[0].is_majority());
        assert_eq!(
            open_kioku_context::primary_language_keys(&store, &majority, &selected).unwrap(),
            vec!["rust".to_string()]
        );
        // A path the index does not hold contributes nothing.
        let unindexed = vec![test_search_result("src/missing.rs")];
        assert!(
            open_kioku_context::primary_language_keys(&store, &majority, &unindexed)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_git_ignored_language_reaches_plan_confidence_and_names_the_exclusion() {
        let rust_coverage = |indexed: usize, git_ignored: usize| {
            let mut coverage = open_kioku_core::IndexCoverage::default();
            for _ in 0..indexed {
                coverage.record_discovered(&Language::Rust);
                coverage.record_indexed(&Language::Rust, false);
            }
            for _ in 0..git_ignored {
                coverage.record_discovered(&Language::Rust);
                coverage.record_skipped(&Language::Rust, SkipReason::Ignored);
                coverage.record_policy_exclusion(
                    &Language::Rust,
                    SkipSource::GitIgnore,
                    Some("src"),
                );
            }
            open_kioku_core::IndexQuality {
                coverage: Some(coverage),
                ..Default::default()
            }
        };
        let coverage_scope = open_kioku_core::negative_evidence_scope::COVERAGE;
        let task = "fix FrobnicateRegistry lookup in issue_token";

        let store = test_store_with_analysis_facts_and_quality(Vec::new(), rust_coverage(3, 25));
        let gapped = PlanEngine::new(&store).plan(task, 10).unwrap();
        assert!(!gapped.primary_context.is_empty(), "{gapped:?}");
        let item = gapped
            .negative_evidence
            .iter()
            .find(|item| item.scope == coverage_scope)
            .expect("coverage negative evidence");
        assert!(
            item.reason
                .contains("25 of 28 rust source files (89.3%) are not indexed (git-ignore: src/ (25 unclassified))"),
            "{}",
            item.reason
        );
        assert!(item
            .inspected_sources
            .iter()
            .any(|source| source == "coverage:rust:git_ignore"));
        assert!(gapped
            .negative_evidence
            .iter()
            .filter_map(|item| item.suggested_next_probe.as_deref())
            .all(|probe| !probe.contains("does not exist")));
        assert!(gapped.evidence_by_section["negative_evidence"]
            .iter()
            .any(|id| id.starts_with("negative:coverage:")));
        let confidence = &gapped.confidence_breakdown;
        assert_eq!(confidence.overall_enum, Confidence::Low);
        assert!(confidence.overall_score <= 0.50, "{confidence:?}");
        assert!(confidence
            .caveats
            .iter()
            .any(|caveat| caveat.starts_with("index coverage: 25 of 28 rust source files")));
        assert!(confidence.components.iter().any(|component| {
            component.signal == "index_coverage"
                && component.evidence_ids == vec!["coverage:rust:git_ignore".to_string()]
        }));
        assert!(
            gapped.risk.reasons.iter().any(|reason| reason
                == "low confidence: named task anchor(s) FrobnicateRegistry may be defined in source the index excluded: rust (25 of 28 files, git-ignore: src/ (25 unclassified))"),
            "{:?}",
            gapped.risk.reasons
        );

        // Complete coverage of the same files: none of it.
        let store = test_store_with_analysis_facts_and_quality(Vec::new(), rust_coverage(3, 0));
        let complete = PlanEngine::new(&store).plan(task, 10).unwrap();
        assert!(complete
            .negative_evidence
            .iter()
            .all(|item| item.scope != coverage_scope));
        assert!(complete
            .confidence_breakdown
            .caveats
            .iter()
            .all(
                |caveat| caveat != open_kioku_core::UNRECORDED_COVERAGE_CAVEAT
                    && caveat != open_kioku_core::UNREADABLE_COVERAGE_CAVEAT
                    && !caveat.starts_with("index coverage: ")
            ));
        assert!(complete
            .confidence_breakdown
            .components
            .iter()
            .all(|component| component.signal != "index_coverage"));
        assert!(complete
            .risk
            .reasons
            .iter()
            .all(|reason| !reason.contains("index excluded")));
    }

    #[test]
    fn hyphenated_task_words_are_named_apart_from_identifiers_in_anchor_evidence_and_risk() {
        let task = "fix FrobnicateWidgetManager after a drive-by edit";
        let primary_context = vec![test_search_result("src/auth.rs")];
        let (context, impact) = lexical_impact(
            task,
            primary_context.clone(),
            test_search_result("src/session.rs"),
        );
        let anchor_item = |task: &str, unmatched: &[String]| {
            negative_evidence_for_plan(PlanNegativeEvidenceInputs {
                task,
                context: &context,
                primary_context: &primary_context,
                impact: &impact,
                validation: &[],
                exact_reference_count: 1,
                unmatched_anchors: unmatched,
                coverage: &CoverageInput::default(),
                pruned_source: &PrunedSourceLinks::default(),
            })
            .into_iter()
            .find(|item| item.scope == "anchor")
            .expect("anchor negative evidence")
        };

        let unmatched = vec![
            "FrobnicateWidgetManager".to_string(),
            "drive-by".to_string(),
        ];
        let weak = open_kioku_core::weak_named_anchors(task);
        assert_eq!(weak, vec!["drive-by"]);
        assert_eq!(
            anchor_item(task, &unmatched).reason,
            "task identifier(s) spelled by no selected context: FrobnicateWidgetManager; hyphenated task word(s) spelled by no selected context: drive-by"
        );
        let risk = merge_risk(
            &context.risk_report,
            &impact.risk_report,
            false,
            &unmatched,
            &weak,
        );
        assert!(
            risk.reasons.iter().any(|reason| reason
                == "low confidence: top context did not match named task anchor(s): FrobnicateWidgetManager; top context did not spell hyphenated task word(s): drive-by"),
            "{:?}",
            risk.reasons
        );

        // Words only: neither the evidence nor the risk reason calls them identifiers, and the
        // risk floor is unchanged.
        let task = "re-index after a drive-by edit";
        let unmatched = open_kioku_core::weak_named_anchors(task);
        let words = anchor_item(task, &unmatched);
        assert_eq!(
            words.reason,
            "hyphenated task word(s) spelled by no selected context: re-index, drive-by"
        );
        assert!(words
            .suggested_next_probe
            .as_deref()
            .is_some_and(|probe| !probe.contains("does not exist")));
        let risk = merge_risk(
            &context.risk_report,
            &impact.risk_report,
            false,
            &unmatched,
            &unmatched,
        );
        assert!(
            risk.reasons.iter().any(|reason| reason
                == "low confidence: top context did not spell hyphenated task word(s): re-index, drive-by"),
            "{:?}",
            risk.reasons
        );
        assert!(risk.score >= 0.45, "{risk:?}");
    }

    #[test]
    fn named_anchor_miss_raises_low_confidence_risk() {
        let store = test_store();
        let evidence = Evidence {
            id: EvidenceId::new("context:bounded-search"),
            source: "open-kioku-context".into(),
            source_type: EvidenceSourceType::Lexical,
            file_range: None,
            symbol_id: None,
            confidence: Confidence::Medium,
            message:
                "context pack used persisted search results without full-table impact expansion"
                    .into(),
            indexed_at: Utc::now(),

            confidence_score: None,
            confidence_reason: None,
            freshness: None,
        };
        let primary = SearchResult {
            path: PathBuf::from("src/EnterpriseRateValidator.java"),
            line_range: Some(LineRange { start: 1, end: 20 }),
            snippet: "class EnterpriseRateValidator { boolean validate() { return true; } }".into(),
            symbol: None,
            score: 1.0,
            match_reason: "test".into(),
            evidence: vec!["test evidence".into()],
            evidence_refs: Vec::new(),
            confidence: 1.0,
            score_breakdown: vec![ScoreComponent::single(
                "test_score",
                1.0,
                vec!["test evidence".into()],
                "test fixture",
            )],
            exact_reference_provenance: None,
        };
        let context = ContextPack {
            task:
                "add validation in PublishRestrictionsMutation similar to EnterpriseRateValidator"
                    .into(),
            intent: "code_change".into(),
            primary_files: vec![primary],
            primary_symbols: Vec::new(),
            supporting_files: Vec::new(),
            dependency_edges: Vec::new(),
            runtime_signals: Vec::new(),
            test_candidates: Vec::new(),
            risk_report: RiskReport {
                level: "low".into(),
                score: 0.1,
                reasons: vec!["bounded context built from persisted search results".into()],
            },
            recommended_change_boundary: ChangeBoundary {
                allowed_files: vec![PathBuf::from("src/EnterpriseRateValidator.java")],
                caution_files: Vec::new(),
                forbidden_files: Vec::new(),
                evidence_refs: Vec::new(),
                ..Default::default()
            },
            validation_plan: ValidationPlan {
                commands: Vec::new(),
                tests: Vec::new(),
                requires_approval: true,
                evidence: vec![evidence.clone()],
            },
            evidence: vec![evidence],
            negative_evidence: Vec::new(),
            architecture_policy: None,
            confidence_summary: "bounded".into(),
            confidence_breakdown: ConfidenceBreakdown::default(),
            retrieval_diagnostics: Default::default(),
            pruned_source: None,
        };

        let report = PlanEngine::new(&store)
            .plan_from_context(
                "add validation in PublishRestrictionsMutation similar to EnterpriseRateValidator",
                5,
                context,
            )
            .unwrap();

        assert_eq!(report.risk.level, "medium");
        assert!(report
            .risk
            .reasons
            .iter()
            .any(|reason| reason.contains("PublishRestrictionsMutation")));
        assert_eq!(
            report.confidence_breakdown.overall_enum,
            open_kioku_core::Confidence::Low
        );
        assert!(!report.confidence_breakdown.blockers.is_empty());
    }

    #[test]
    fn markdown_plan_renders_score_signals() {
        let store = test_store();
        let report = PlanEngine::new(&store)
            .plan("change issue_token validation", 5)
            .unwrap();
        let rendered = PlanFormat::Markdown.render(&report).unwrap();

        assert!(rendered.contains("### Score Signals"));
        assert!(rendered.contains("## Confidence"));
        assert!(rendered.contains("## Evidence Provenance"));
        assert!(rendered.contains("evidence:"));
        assert!(rendered.contains("exact_references"));
        assert!(rendered.contains("signals:"));
        assert!(rendered.contains("score:"));
    }

    fn lexical_impact(
        task: &str,
        primary_context: Vec<SearchResult>,
        impact_hit: SearchResult,
    ) -> (ContextPack, ImpactReport) {
        let context = ContextPack {
            task: task.into(),
            primary_files: primary_context,
            ..Default::default()
        };
        let impact = ImpactReport {
            direct_impacts_omitted: 0,
            indirect_impacts_omitted: 0,
            proven_impact: Vec::new(),
            proven_impact_omitted: 0,
            proven_impact_omitted_files: 0,
            possible_impact: Vec::new(),
            possible_impact_omitted: 0,
            possible_impact_omitted_files: 0,
            relationship_impact_caveats: Vec::new(),
            relationship_impact_reads: None,
            target: "src/status_setup_doctor.rs".into(),
            direct_impacts: vec![impact_hit],
            indirect_impacts: Vec::new(),
            risk_report: RiskReport {
                level: "low".into(),
                score: 0.1,
                reasons: Vec::new(),
            },
            evidence: Vec::new(),
            architecture_policy: None,
            score_breakdown: Vec::new(),
        };
        (context, impact)
    }

    /// Proven dependents the relationship reads left out are named on the proven count. They
    /// used to be folded into a hedge on the possible count, and only when that was not cut.
    #[test]
    fn relationship_summary_names_unread_proven_dependents_on_the_proven_count() {
        use open_kioku_core::{RelationshipAuthority, RelationshipImpact, RelationshipImpactReads};

        let entry = |authority| RelationshipImpact {
            path: PathBuf::from("src/session.rs"),
            symbol: None,
            source: "auth::issue_token".into(),
            edge_type: GraphEdgeType::Calls,
            authority,
            proof_kinds: Vec::new(),
            ambiguous: false,
            reason: "fixture".into(),
        };
        let mut impact = ImpactReport {
            direct_impacts_omitted: 0,
            indirect_impacts_omitted: 0,
            proven_impact: vec![entry(RelationshipAuthority::Authoritative)],
            proven_impact_omitted: 0,
            proven_impact_omitted_files: 0,
            possible_impact: vec![entry(RelationshipAuthority::Heuristic)],
            possible_impact_omitted: 30,
            possible_impact_omitted_files: 0,
            relationship_impact_caveats: Vec::new(),
            relationship_impact_reads: Some(RelationshipImpactReads {
                symbols_total: 3,
                symbols_read: 3,
                symbols_unread_with_dependents: Some(0),
                edges_unread: Some(0),
                proven_edges_unread: Some(0),
                ..Default::default()
            }),
            target: "src/auth.rs".into(),
            direct_impacts: Vec::new(),
            indirect_impacts: Vec::new(),
            risk_report: RiskReport {
                level: "low".into(),
                score: 0.1,
                reasons: Vec::new(),
            },
            evidence: Vec::new(),
            architecture_policy: None,
            score_breakdown: Vec::new(),
        };
        assert_eq!(
            relationship_evidence_summary(&impact).unwrap(),
            "Relationship evidence: 1 structurally proven dependent(s), 1 possible (heuristic) dependent(s) (at least 30 more not listed) retained without certainty."
        );

        let reads = impact.relationship_impact_reads.as_mut().unwrap();
        reads.windows_at_limit = 1;
        reads.windows_cutting_proven = 1;
        reads.edges_unread = Some(4);
        reads.proven_edges_unread = Some(2);
        assert!(relationship_evidence_summary(&impact).unwrap().contains(
            "1 structurally proven dependent(s) (possibly more: some proven edges were not read),"
        ));

        // A store that cannot count leaves an unread symbol possibly proven.
        let reads = impact.relationship_impact_reads.as_mut().unwrap();
        reads.windows_cutting_proven = 0;
        reads.proven_edges_unread = None;
        reads.symbols_read = 2;
        reads.symbols_unread_with_dependents = None;
        assert!(relationship_evidence_summary(&impact)
            .unwrap()
            .contains("(possibly more: some proven edges were not read)"));

        impact.proven_impact_omitted = 4;
        assert!(relationship_evidence_summary(&impact)
            .unwrap()
            .contains("1 structurally proven dependent(s) (at least 4 more not listed),"));
    }

    #[test]
    fn only_cross_file_authoritative_unambiguous_proven_impact_counts_as_exact_reference() {
        use open_kioku_core::{RelationshipAuthority, RelationshipImpact};

        let proven = |path: &str, edge_type: GraphEdgeType| RelationshipImpact {
            path: PathBuf::from(path),
            symbol: None,
            source: "auth::issue_token".into(),
            edge_type,
            authority: RelationshipAuthority::Authoritative,
            proof_kinds: Vec::new(),
            ambiguous: false,
            reason: "fixture".into(),
        };
        let mut impact = ImpactReport {
            direct_impacts_omitted: 0,
            indirect_impacts_omitted: 0,
            proven_impact: vec![
                proven("src/auth.rs", GraphEdgeType::UsesType),
                proven("src/session.rs", GraphEdgeType::Calls),
            ],
            proven_impact_omitted: 0,
            proven_impact_omitted_files: 0,
            possible_impact: Vec::new(),
            possible_impact_omitted: 0,
            possible_impact_omitted_files: 0,
            relationship_impact_caveats: Vec::new(),
            relationship_impact_reads: None,
            target: "src/auth.rs".into(),
            direct_impacts: Vec::new(),
            indirect_impacts: Vec::new(),
            risk_report: RiskReport {
                level: "low".into(),
                score: 0.1,
                reasons: Vec::new(),
            },
            evidence: Vec::new(),
            architecture_policy: None,
            score_breakdown: Vec::new(),
        };
        let diagnostics = open_kioku_core::RetrievalDiagnostics::default();
        assert_eq!(exact_reference_count(&diagnostics, &[], &impact, &[]), 1);

        // An ambiguous edge is not proof, even into another file.
        let mut ambiguous = proven("src/billing.rs", GraphEdgeType::Calls);
        ambiguous.ambiguous = true;
        impact.proven_impact.push(ambiguous);
        assert_eq!(exact_reference_count(&diagnostics, &[], &impact, &[]), 1);

        // Importing the target module refers to no symbol in it.
        impact
            .proven_impact
            .push(proven("tests/auth_flow.rs", GraphEdgeType::Imports));
        assert_eq!(exact_reference_count(&diagnostics, &[], &impact, &[]), 1);
    }

    #[test]
    fn import_only_proven_dependents_are_not_exact_references() {
        use open_kioku_core::{RelationshipAuthority, RelationshipImpact, RelationshipProofKind};

        // A glob import (`use fx::*;`) proves an `IMPORTS` edge from `import_binding` alone.
        let impact = ImpactReport {
            direct_impacts_omitted: 0,
            indirect_impacts_omitted: 0,
            proven_impact: vec![RelationshipImpact {
                path: PathBuf::from("tests/alpha_token.rs"),
                symbol: None,
                source: "src/lib.rs".into(),
                edge_type: GraphEdgeType::Imports,
                authority: RelationshipAuthority::Authoritative,
                proof_kinds: vec![RelationshipProofKind::ImportBinding],
                ambiguous: false,
                reason: "fixture".into(),
            }],
            proven_impact_omitted: 0,
            proven_impact_omitted_files: 0,
            possible_impact: Vec::new(),
            possible_impact_omitted: 0,
            possible_impact_omitted_files: 0,
            relationship_impact_caveats: Vec::new(),
            relationship_impact_reads: None,
            target: "src/lib.rs".into(),
            direct_impacts: Vec::new(),
            indirect_impacts: Vec::new(),
            risk_report: RiskReport {
                level: "low".into(),
                score: 0.1,
                reasons: Vec::new(),
            },
            evidence: Vec::new(),
            architecture_policy: None,
            score_breakdown: Vec::new(),
        };
        let diagnostics = open_kioku_core::RetrievalDiagnostics::default();
        assert_eq!(exact_reference_count(&diagnostics, &[], &impact, &[]), 0);
    }

    #[test]
    fn plan_drops_the_context_exact_references_item_only_when_it_counts_exact_references() {
        let task = "fix rounding in the invoice total";
        let primary_context = vec![test_search_result("src/billing.rs")];
        let (mut context, impact) = lexical_impact(
            task,
            primary_context.clone(),
            test_search_result("src/checkout.rs"),
        );
        // What a context pack publishes when it found no exact evidence of its own.
        context.negative_evidence.push(NegativeEvidence {
            query: task.into(),
            scope: open_kioku_core::negative_evidence_scope::EXACT_REFERENCES.into(),
            inspected_sources: Vec::new(),
            reason: "no explicit exact symbol reference or SCIP evidence was found".into(),
            confidence: 0.85,
            suggested_next_probe: None,
        });
        let exact_items = |exact_reference_count: usize| {
            negative_evidence_for_plan(PlanNegativeEvidenceInputs {
                task,
                context: &context,
                primary_context: &primary_context,
                impact: &impact,
                validation: &[],
                exact_reference_count,
                unmatched_anchors: &[],
                coverage: &CoverageInput::default(),
                pruned_source: &PrunedSourceLinks::default(),
            })
            .into_iter()
            .filter(|item| item.scope == open_kioku_core::negative_evidence_scope::EXACT_REFERENCES)
            .count()
        };
        assert_eq!(exact_items(1), 0);
        assert_eq!(exact_items(0), 1);
    }

    #[test]
    fn scip_in_an_impact_query_variant_does_not_grant_plan_exact_confidence() {
        // Impact queries are built from the target file's symbol names; a file defining
        // `scip_setup_report` stamps this line on every lexical dependent it finds.
        let task = "wire scip setup into doctor";
        let variant = "query variant `scip OR setup OR reports` matched local index";
        let mut impact_hit = test_search_result("src/onboarding.rs");
        impact_hit.match_reason = variant.into();
        impact_hit.evidence = vec![variant.into()];
        let primary_context = vec![test_search_result("src/status_setup_doctor.rs")];
        let (context, impact) = lexical_impact(task, primary_context.clone(), impact_hit);
        let diagnostics = open_kioku_core::RetrievalDiagnostics::default();

        let exact = exact_reference_count(&diagnostics, &primary_context, &impact, &[]);
        assert_eq!(exact, 0);
        let negative = negative_evidence_for_plan(PlanNegativeEvidenceInputs {
            task,
            context: &context,
            primary_context: &primary_context,
            impact: &impact,
            validation: &[],
            exact_reference_count: exact,
            unmatched_anchors: &[],
            coverage: &CoverageInput::default(),
            pruned_source: &PrunedSourceLinks::default(),
        });
        assert!(negative.iter().any(|item| item.scope == "exact_references"));
        let breakdown = confidence_for_plan(PlanConfidenceInputs {
            task,
            primary_context: &primary_context,
            impact: &impact,
            validation: &[],
            negative_evidence: &negative,
            exact_reference_count: exact,
            unmatched_anchors: &[],
            boundary: &ChangeBoundary::default(),
            evidence: &[],
            context_runtime_signal_count: 0,
            coverage: &CoverageInput::default(),
            primary_language_keys: &[],
            pruned_source: &PrunedSourceLinks::default(),
        });
        assert_ne!(breakdown.overall_enum, Confidence::Exact);
        assert!(breakdown.overall_score <= 0.74, "{breakdown:?}");
        assert!(breakdown
            .caveats
            .iter()
            .any(|caveat| caveat == "exact symbol/reference evidence is absent"));
        let component = breakdown
            .components
            .iter()
            .find(|component| component.signal == "exact_references")
            .expect("exact_references component");
        assert!((component.raw_value - 0.25).abs() < f32::EPSILON);
    }

    #[test]
    fn indexed_symbol_references_and_cross_file_proven_dependents_count_as_exact() {
        let mut reference_hit = test_search_result("src/publisher.rs");
        reference_hit.match_reason = "exact symbol reference via tree-sitter".into();
        reference_hit.exact_reference_provenance =
            Some(open_kioku_core::EvidenceSourceType::TreeSitter);
        let (_, mut impact) = lexical_impact("token", Vec::new(), reference_hit);
        let diagnostics = open_kioku_core::RetrievalDiagnostics::default();
        assert_eq!(exact_reference_count(&diagnostics, &[], &impact, &[]), 1);

        impact.direct_impacts.clear();
        impact
            .proven_impact
            .push(open_kioku_core::RelationshipImpact {
                path: PathBuf::from("src/publisher.rs"),
                symbol: Some("publish".into()),
                source: "issue_token".into(),
                edge_type: open_kioku_core::GraphEdgeType::Calls,
                authority: open_kioku_core::RelationshipAuthority::Authoritative,
                proof_kinds: Vec::new(),
                ambiguous: false,
                reason: "calls edge into `issue_token` (exact call site)".into(),
            });
        assert_eq!(exact_reference_count(&diagnostics, &[], &impact, &[]), 1);
    }

    fn registration_test_target(name: &str, file_id: &str, disabled: bool) -> TestTarget {
        TestTarget {
            selection_tier: open_kioku_core::TestSelectionTier::default(),
            tier_justification: Vec::new(),
            id: format!("registration:{name}"),
            name: name.into(),
            file_id: FileId::new(file_id),
            range: Some(LineRange { start: 2, end: 4 }),
            command: Some("npm test".into()),
            confidence: if disabled {
                Confidence::Low
            } else {
                Confidence::High
            },
            reason: "test registration call in a test-path file".into(),
            evidence_refs: Vec::new(),
            score_breakdown: Vec::new(),
            origin: if disabled {
                open_kioku_core::TestTargetOrigin::DisabledRegistrationCall
            } else {
                open_kioku_core::TestTargetOrigin::RegistrationCall
            },
        }
    }

    /// The per-file preference for a class-like name assumes it is a suite. In a file that
    /// registers its tests by call, the class-like name is a helper (`TestWrapper`), so
    /// preferring it would drop every test in the file.
    #[test]
    fn a_helper_beside_registration_calls_does_not_displace_them() {
        let helper = registration_test_target("TestWrapper", "src/Button.test.tsx", false);
        let helper = TestTarget {
            origin: open_kioku_core::TestTargetOrigin::TestFileSymbol,
            ..helper
        };
        let first = registration_test_target("renders the label", "src/Button.test.tsx", false);
        let second = registration_test_target("fires on click", "src/Button.test.tsx", false);

        let selected =
            select_validation_targets(vec![helper, first, second], &BTreeMap::new()).selected;
        let names = selected
            .iter()
            .map(|test| test.name.as_str())
            .collect::<Vec<_>>();
        assert!(names.contains(&"renders the label"), "{names:?}");
        assert!(names.contains(&"fires on click"), "{names:?}");
    }

    /// A file whose targets are declared symbols keeps the suite preference: the class-like name
    /// is the suite, and its methods are the cases beneath it.
    #[test]
    fn a_suite_name_still_wins_in_a_file_without_registration_calls() {
        let suite = TestTarget {
            origin: open_kioku_core::TestTargetOrigin::TestFileSymbol,
            ..registration_test_target("LedgerServiceTests", "src/test/java/LedgerTest.java", false)
        };
        let method = TestTarget {
            origin: open_kioku_core::TestTargetOrigin::TestFileSymbol,
            ..registration_test_target("rounds", "src/test/java/LedgerTest.java", false)
        };
        let selected = select_validation_targets(vec![suite, method], &BTreeMap::new()).selected;
        let names = selected
            .iter()
            .map(|test| test.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["LedgerServiceTests"], "{names:?}");
    }

    /// Only the cap's drops are disclosed. A target the predicate rejects and a method the
    /// per-file suite preference displaces were never eligible for the cap, so counting them
    /// would leave the plan's disclosed number unmatched by `ok verify`'s findings.
    #[test]
    fn the_cap_discloses_only_the_targets_it_dropped() {
        let eligible = (0..11)
            .map(|index| {
                registration_test_target(&format!("case {index:02}"), "test/cases_test.ts", false)
            })
            .collect::<Vec<_>>();
        let disabled = registration_test_target("skips stale rows", "test/cases_test.ts", true);
        let suite = TestTarget {
            origin: open_kioku_core::TestTargetOrigin::TestFileSymbol,
            ..registration_test_target("LedgerServiceTests", "src/test/java/LedgerTest.java", false)
        };
        let method = TestTarget {
            origin: open_kioku_core::TestTargetOrigin::TestFileSymbol,
            ..registration_test_target("rounds", "src/test/java/LedgerTest.java", false)
        };
        let mut candidates = eligible;
        candidates.extend([disabled, suite, method]);

        // Twelve survive the predicate and the suite preference: eleven cases and the suite.
        let selection = select_validation_targets(candidates, &BTreeMap::new());
        assert_eq!(selection.selected.len(), MAX_VALIDATION);
        assert_eq!(selection.omitted_by_cap.len(), 12 - MAX_VALIDATION);
        let omitted = selection
            .omitted_by_cap
            .iter()
            .map(|test| test.name.as_str())
            .collect::<Vec<_>>();
        assert!(!omitted.contains(&"skips stale rows"), "{omitted:?}");
        assert!(!omitted.contains(&"rounds"), "{omitted:?}");
        assert_eq!(
            validation_cap_reason(selection.omitted_by_cap.len()).as_deref(),
            Some("validation selection capped at 8 targets; 4 further plausible targets were not planned")
        );
    }

    #[test]
    fn a_selection_under_the_cap_omits_nothing_and_carries_no_caveat() {
        let candidates = (0..MAX_VALIDATION)
            .map(|index| {
                registration_test_target(&format!("case {index:02}"), "test/cases_test.ts", false)
            })
            .collect::<Vec<_>>();
        let selection = select_validation_targets(candidates, &BTreeMap::new());
        assert_eq!(selection.selected.len(), MAX_VALIDATION);
        assert!(selection.omitted_by_cap.is_empty());
        assert_eq!(validation_cap_reason(0), None);
        assert_eq!(
            validation_cap_reason(1).as_deref(),
            Some("validation selection capped at 8 targets; 1 further plausible target was not planned")
        );
    }

    /// Nine targets that tie on tier, confidence and name, one per test file, with file ids that
    /// sort opposite to their paths. The cap keeps eight, and which eight must follow the paths,
    /// as the test selector's tiebreak does, not the file ids.
    #[test]
    fn tied_targets_past_the_cap_are_cut_by_path_not_file_id() {
        let mut paths = BTreeMap::new();
        let candidates = (1..=9)
            .map(|index| {
                let file_id = format!("file-{}", 10 - index);
                paths.insert(
                    FileId::new(&file_id),
                    PathBuf::from(format!("tests/ledger_{index}.rs")),
                );
                TestTarget {
                    id: format!("target:{file_id}"),
                    ..registration_test_target("settles ledger", &file_id, false)
                }
            })
            .collect::<Vec<_>>();

        let selection = select_validation_targets(candidates, &paths);
        let path_of = |test: &TestTarget| paths[&test.file_id].to_string_lossy().into_owned();
        assert_eq!(
            selection.selected.iter().map(path_of).collect::<Vec<_>>(),
            (1..=8)
                .map(|index| format!("tests/ledger_{index}.rs"))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            selection
                .omitted_by_cap
                .iter()
                .map(path_of)
                .collect::<Vec<_>>(),
            ["tests/ledger_9.rs"]
        );
    }

    /// End to end: a repository with more plausible targets than the cap plans exactly the cap,
    /// and the plan's typed count, ids and caveat all name the same omission.
    #[test]
    fn a_plan_over_the_cap_discloses_its_omitted_targets() {
        let store = two_suite_store();
        let plan = PlanEngine::new(&store)
            .plan("fix rounding in convertCurrency and convertLedger", 10)
            .unwrap();
        assert_eq!(plan.validation.len(), MAX_VALIDATION);
        assert_eq!(plan.validation_omitted, 4);
        assert_eq!(plan.validation_omitted_ids.len(), plan.validation_omitted);
        // An omitted id is not also planned, so verify's two wordings cannot both apply.
        for id in &plan.validation_omitted_ids {
            assert!(!plan.validation.iter().any(|test| &test.id == id), "{id}");
        }
        assert!(
            plan.risk.reasons.iter().any(|reason| reason
                == "validation selection capped at 8 targets; 4 further plausible targets were not planned"),
            "{:?}",
            plan.risk.reasons
        );
        // Many tests is not missing evidence: the cap discloses, it never prices confidence.
        assert!(
            !plan
                .confidence_breakdown
                .caveats
                .iter()
                .any(|caveat| caveat.starts_with("validation selection capped")),
            "{:?}",
            plan.confidence_breakdown.caveats
        );
        assert!(
            plan.recommended_next_steps
                .iter()
                .any(|step| step.contains("4 plausible validation target(s) past the plan's cap")),
            "{:?}",
            plan.recommended_next_steps
        );
        let json = serde_json::to_value(&plan).unwrap();
        assert_eq!(json["validation_omitted"], 4);
        let restored: PlanReport = serde_json::from_value(json).unwrap();
        assert_eq!(restored.validation_omitted_ids, plan.validation_omitted_ids);
    }

    /// Two source files, each with its own test file of six declared-symbol targets: twelve
    /// plausible targets, more than the plan's cap, with no one file's selector bound hiding any.
    fn two_suite_store() -> SqliteStore {
        let store = SqliteStore::open(":memory:").unwrap();
        let repo_id = RepositoryId::new("repo");
        let file = |id: &str, path: &str| File {
            id: FileId::new(id),
            repository_id: repo_id.clone(),
            path: PathBuf::from(path),
            language: Language::Java,
            size_bytes: 120,
            content_hash: id.into(),
            is_generated: false,
            is_vendor: false,
            generated_by: None,
        };
        let files = [
            file("rates", "src/main/java/com/acme/Rates.java"),
            file("rates-test", "src/test/java/com/acme/RatesTest.java"),
            file("ledger", "src/main/java/com/acme/Ledger.java"),
            file("ledger-test", "src/test/java/com/acme/LedgerTest.java"),
        ];
        let symbol = |id: &str, name: &str, file_id: &str| Symbol {
            id: SymbolId::new(id),
            name: name.into(),
            qualified_name: name.into(),
            kind: SymbolKind::Function,
            file_id: FileId::new(file_id),
            range: Some(LineRange { start: 1, end: 3 }),
            language: Language::Java,
            confidence: Confidence::High,
            provenance: EvidenceSourceType::TreeSitter,
            module_id: None,
            parent_symbol_id: None,
            scope_id: None,
            signature: None,
            visibility: open_kioku_core::Visibility::Unknown,
            alias_of: None,
        };
        let symbols = [
            symbol("convert-currency", "convertCurrency", "rates"),
            symbol("convert-ledger", "convertLedger", "ledger"),
        ];
        let chunk = |id: &str, file_id: &str, symbol_id: &str, text: &str| CodeChunk {
            id: id.into(),
            file_id: FileId::new(file_id),
            range: LineRange { start: 1, end: 3 },
            language: Language::Java,
            text: text.into(),
            symbol_id: Some(SymbolId::new(symbol_id)),
        };
        let chunks = vec![
            chunk(
                "rates-chunk",
                "rates",
                "convert-currency",
                "public final class Rates { public static int convertCurrency(int amount, double rate) { return Math.round(amount * rate); } }",
            ),
            chunk(
                "ledger-chunk",
                "ledger",
                "convert-ledger",
                "public final class Ledger { public static int convertLedger(int amount, double rate) { return Math.round(amount * rate); } }",
            ),
        ];
        let tests = [("rates-test", "rates"), ("ledger-test", "ledger")]
            .into_iter()
            .flat_map(|(file_id, stem)| {
                (0..6).map(move |index| TestTarget {
                    selection_tier: open_kioku_core::TestSelectionTier::default(),
                    tier_justification: Vec::new(),
                    id: format!("test-file-symbol:{stem}:{index}"),
                    name: format!("{stem}RoundsCase{index}"),
                    file_id: FileId::new(file_id),
                    range: Some(LineRange {
                        start: 2 + index,
                        end: 4 + index,
                    }),
                    command: None,
                    confidence: Confidence::High,
                    reason: "test-like path, annotation, or naming convention".into(),
                    evidence_refs: Vec::new(),
                    score_breakdown: Vec::new(),
                    origin: open_kioku_core::TestTargetOrigin::TestFileSymbol,
                })
            })
            .collect::<Vec<_>>();
        let quality = open_kioku_core::IndexQuality::default();
        let manifest = IndexManifest {
            analysis_semantics: Some(open_kioku_core::AnalysisSemanticsState::current()),
            repository: Repository {
                id: repo_id.clone(),
                name: "repo".into(),
                root: PathBuf::from("."),
                branch: None,
                commit: None,
                indexed_at: None,
            },
            file_count: files.len(),
            symbol_count: symbols.len(),
            chunk_count: chunks.len(),
            indexed_at: Utc::now(),
            schema_version: 1,
            index_mode: quality.index_mode,
            phase_reports: Vec::new(),
            quality,
            snapshot: None,
        };
        store
            .replace_index(IndexData {
                manifest: &manifest,
                files: &files,
                symbols: &symbols,
                chunks: &chunks,
                tests: &tests,
                imports: &[],
                occurrences: &[],
                analysis_facts: &[],
                scopes: &[],
                bindings: &[],
                call_sites: &[],
            })
            .unwrap();
        store
    }

    /// A plan under the cap serializes no omission fields and no truncation reason, so their
    /// presence is itself the signal.
    #[test]
    fn a_plan_under_the_cap_serializes_no_omission() {
        let store = test_store();
        let plan = PlanEngine::new(&store).plan("token", 10).unwrap();
        assert!(plan.validation.len() <= MAX_VALIDATION);
        assert_eq!(plan.validation_omitted, 0);
        let json = serde_json::to_value(&plan).unwrap();
        assert!(json.get("validation_omitted").is_none(), "{json}");
        assert!(json.get("validation_omitted_ids").is_none(), "{json}");
        assert!(
            !plan
                .risk
                .reasons
                .iter()
                .any(|reason| reason.starts_with("validation selection capped")),
            "{:?}",
            plan.risk.reasons
        );
        assert!(
            !plan
                .recommended_next_steps
                .iter()
                .any(|step| step.contains("past the plan's cap")),
            "{:?}",
            plan.recommended_next_steps
        );
    }

    /// A registered test is named by a sentence, which every name heuristic here rejects. Its
    /// provenance is what makes it plannable, and `ok verify` applies this same predicate.
    #[test]
    fn a_registration_test_is_plannable_and_a_disabled_one_is_not() {
        let enabled = registration_test_target("rounds half up", "test/rates_test.ts", false);
        assert!(is_plausible_test(&enabled));
        let disabled = registration_test_target("skips stale rows", "test/rates_test.ts", true);
        assert!(!is_plausible_test(&disabled));
    }

    /// A helper's name passes every heuristic below the provenance check (`with_temp_repo` is
    /// snake case, `TestServerBuilder` class-like and test-named), so only its provenance keeps
    /// it out of the plan and out of `ok verify`'s expected tests.
    #[test]
    fn a_test_file_helper_is_never_plannable_whatever_its_name() {
        let helpers = [
            "withTempRepo",
            "with_temp_repo",
            "TestServerBuilder",
            "setUp",
        ]
        .map(|name| TestTarget {
            origin: open_kioku_core::TestTargetOrigin::TestFileHelper,
            ..registration_test_target(name, "test/support_test.go", false)
        });
        for helper in &helpers {
            assert!(!is_plausible_test(helper), "{}", helper.name);
        }
        let test = TestTarget {
            origin: open_kioku_core::TestTargetOrigin::TestFileSymbol,
            ..registration_test_target("TestPostsEntry", "test/support_test.go", false)
        };
        let mut candidates = helpers.to_vec();
        candidates.push(test);
        let selection = select_validation_targets(candidates, &BTreeMap::new());
        let names = selection
            .selected
            .iter()
            .map(|test| test.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["TestPostsEntry"]);
        assert!(selection.omitted_by_cap.is_empty());
    }

    /// The task shares vocabulary with the registered name, so the validation stream votes and
    /// the `code_to_test` gate is satisfied; the point under test is that the plan keeps a target
    /// whose name is a sentence, which its name heuristics would otherwise drop.
    #[test]
    fn a_typescript_repository_with_registration_tests_plans_validation() {
        let store = typescript_registration_store();
        let plan = PlanEngine::new(&store)
            .plan("add tests covering rounds half up in convertCurrency", 10)
            .unwrap();
        assert!(
            !plan.primary_context.is_empty(),
            "the pack must not be blocked for this task"
        );
        assert!(
            plan.validation
                .iter()
                .any(|test| test.name == "rounds half up"),
            "{:?}",
            plan.validation
                .iter()
                .map(|test| test.name.as_str())
                .collect::<Vec<_>>()
        );
    }

    /// A repository whose tests are declared symbols in a test file, as JUnit and
    /// `unittest.TestCase` write them. The names carry no "test" token, so only provenance keeps
    /// them plannable; before that, such repositories planned nothing and fell back to the
    /// manual-validation placeholder while the context pack still listed the same targets.
    #[test]
    fn a_junit_style_repository_plans_validation() {
        let store = test_file_symbol_store(
            "src/main/java/com/acme/Rates.java",
            Language::Java,
            "convertCurrency",
            "public final class Rates { public static int convertCurrency(int amount, double rate) { return Math.round(amount * rate); } }",
            "src/test/java/com/acme/RatesTest.java",
            &["shouldRoundHalfUp", "roundsTowardsEven"],
        );
        let plan = PlanEngine::new(&store)
            .plan(
                "add tests covering shouldRoundHalfUp in convertCurrency",
                10,
            )
            .unwrap();
        assert!(!plan.primary_context.is_empty(), "pack must not be blocked");
        assert!(
            plan.validation
                .iter()
                .any(|test| test.name == "shouldRoundHalfUp"),
            "{:?}",
            plan.validation
                .iter()
                .map(|test| test.name.as_str())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_python_unittest_repository_plans_validation() {
        let store = test_file_symbol_store(
            "app/service.py",
            Language::Python,
            "convert_currency",
            "def convert_currency(amount, rate):\n    return round(amount * rate)\n",
            "tests/test_service.py",
            &["test_rounds_half_up"],
        );
        let plan = PlanEngine::new(&store)
            .plan("add tests covering rounds half up in convert_currency", 10)
            .unwrap();
        assert!(!plan.primary_context.is_empty(), "pack must not be blocked");
        assert!(
            plan.validation
                .iter()
                .any(|test| test.name == "test_rounds_half_up"),
            "{:?}",
            plan.validation
                .iter()
                .map(|test| test.name.as_str())
                .collect::<Vec<_>>()
        );
    }

    /// A store whose test file holds declared-symbol targets, the shape JUnit and unittest
    /// repositories index to.
    fn test_file_symbol_store(
        source_path: &str,
        language: Language,
        source_symbol: &str,
        source_text: &str,
        test_path: &str,
        test_names: &[&str],
    ) -> SqliteStore {
        let store = SqliteStore::open(":memory:").unwrap();
        let repo_id = RepositoryId::new("repo");
        let source = File {
            id: FileId::new("source"),
            repository_id: repo_id.clone(),
            path: PathBuf::from(source_path),
            language: language.clone(),
            size_bytes: 120,
            content_hash: "source".into(),
            is_generated: false,
            is_vendor: false,
            generated_by: None,
        };
        let test_file = File {
            id: FileId::new("test-file"),
            repository_id: repo_id.clone(),
            path: PathBuf::from(test_path),
            language: language.clone(),
            size_bytes: 120,
            content_hash: "test-file".into(),
            is_generated: false,
            is_vendor: false,
            generated_by: None,
        };
        let symbol = Symbol {
            id: SymbolId::new("source-symbol"),
            name: source_symbol.into(),
            qualified_name: source_symbol.into(),
            kind: SymbolKind::Function,
            file_id: source.id.clone(),
            range: Some(LineRange { start: 1, end: 3 }),
            language: language.clone(),
            confidence: Confidence::High,
            provenance: EvidenceSourceType::TreeSitter,
            module_id: None,
            parent_symbol_id: None,
            scope_id: None,
            signature: None,
            visibility: open_kioku_core::Visibility::Unknown,
            alias_of: None,
        };
        let chunks = vec![CodeChunk {
            id: "source-chunk".into(),
            file_id: source.id.clone(),
            range: LineRange { start: 1, end: 3 },
            language: language.clone(),
            text: source_text.into(),
            symbol_id: Some(symbol.id.clone()),
        }];
        let tests = test_names
            .iter()
            .enumerate()
            .map(|(index, name)| TestTarget {
                selection_tier: open_kioku_core::TestSelectionTier::default(),
                tier_justification: Vec::new(),
                id: format!("test-file-symbol:{name}"),
                name: (*name).into(),
                file_id: test_file.id.clone(),
                range: Some(LineRange {
                    start: 2 + index as u32,
                    end: 4 + index as u32,
                }),
                command: None,
                confidence: Confidence::High,
                reason: "test-like path, annotation, or naming convention".into(),
                evidence_refs: Vec::new(),
                score_breakdown: Vec::new(),
                origin: open_kioku_core::TestTargetOrigin::TestFileSymbol,
            })
            .collect::<Vec<_>>();
        let quality = open_kioku_core::IndexQuality::default();
        let manifest = IndexManifest {
            analysis_semantics: Some(open_kioku_core::AnalysisSemanticsState::current()),
            repository: Repository {
                id: repo_id,
                name: "repo".into(),
                root: PathBuf::from("."),
                branch: None,
                commit: None,
                indexed_at: None,
            },
            file_count: 2,
            symbol_count: 1,
            chunk_count: chunks.len(),
            indexed_at: Utc::now(),
            schema_version: 1,
            index_mode: quality.index_mode,
            phase_reports: Vec::new(),
            quality,
            snapshot: None,
        };
        store
            .replace_index(IndexData {
                manifest: &manifest,
                files: &[source, test_file],
                symbols: &[symbol],
                chunks: &chunks,
                tests: &tests,
                imports: &[],
                occurrences: &[],
                analysis_facts: &[],
                scopes: &[],
                bindings: &[],
                call_sites: &[],
            })
            .unwrap();
        store
    }

    fn typescript_registration_store() -> SqliteStore {
        let store = SqliteStore::open(":memory:").unwrap();
        let repo_id = RepositoryId::new("repo");
        let source = File {
            id: FileId::new("rates"),
            repository_id: repo_id.clone(),
            path: PathBuf::from("src/rates.ts"),
            language: Language::TypeScript,
            size_bytes: 100,
            content_hash: "rates".into(),
            is_generated: false,
            is_vendor: false,
            generated_by: None,
        };
        let test_file = File {
            id: FileId::new("rates-test"),
            repository_id: repo_id.clone(),
            path: PathBuf::from("test/rates_test.ts"),
            language: Language::TypeScript,
            size_bytes: 100,
            content_hash: "rates-test".into(),
            is_generated: false,
            is_vendor: false,
            generated_by: None,
        };
        let convert = Symbol {
            id: SymbolId::new("convert-currency"),
            name: "convertCurrency".into(),
            qualified_name: "src::rates::convertCurrency".into(),
            kind: SymbolKind::Function,
            file_id: source.id.clone(),
            range: Some(LineRange { start: 1, end: 4 }),
            language: Language::TypeScript,
            confidence: Confidence::High,
            provenance: EvidenceSourceType::TreeSitter,
            module_id: None,
            parent_symbol_id: None,
            scope_id: None,
            signature: None,
            visibility: open_kioku_core::Visibility::Unknown,
            alias_of: None,
        };
        let chunks = vec![
            CodeChunk {
                id: "rates-convert".into(),
                file_id: source.id.clone(),
                range: LineRange { start: 1, end: 4 },
                language: Language::TypeScript,
                text: "export function convertCurrency(amount: number, rate: number): number { return Math.round(amount * rate); }".into(),
                symbol_id: Some(convert.id.clone()),
            },
            CodeChunk {
                id: "rates-test-chunk".into(),
                file_id: test_file.id.clone(),
                range: LineRange { start: 2, end: 4 },
                language: Language::TypeScript,
                text: "test(\"rounds half up\", () => { expect(convertCurrency(2, 1.5)).toBe(3); });".into(),
                symbol_id: None,
            },
        ];
        let quality = open_kioku_core::IndexQuality::default();
        let manifest = IndexManifest {
            analysis_semantics: Some(open_kioku_core::AnalysisSemanticsState::current()),
            repository: Repository {
                id: repo_id,
                name: "repo".into(),
                root: PathBuf::from("."),
                branch: None,
                commit: None,
                indexed_at: None,
            },
            file_count: 2,
            symbol_count: 1,
            chunk_count: chunks.len(),
            indexed_at: Utc::now(),
            schema_version: 1,
            index_mode: quality.index_mode,
            phase_reports: Vec::new(),
            quality,
            snapshot: None,
        };
        store
            .replace_index(IndexData {
                manifest: &manifest,
                files: &[source, test_file.clone()],
                symbols: &[convert],
                chunks: &chunks,
                tests: &[registration_test_target(
                    "rounds half up",
                    test_file.id.0.as_str(),
                    false,
                )],
                imports: &[],
                occurrences: &[],
                analysis_facts: &[],
                scopes: &[],
                bindings: &[],
                call_sites: &[],
            })
            .unwrap();
        store
    }

    #[test]
    fn plan_and_context_negative_evidence_counts_are_traceable_and_agree() {
        let store = test_store();
        let task = "token";
        let context = ContextPackBuilder::new(&store).build(task, 10).unwrap();
        let plan = PlanEngine::new(&store).plan(task, 10).unwrap();

        let context_count =
            open_kioku_core::negative_evidence_signal_count(&context.negative_evidence);
        let plan_count = open_kioku_core::negative_evidence_signal_count(&plan.negative_evidence);
        assert_eq!(context_count, plan_count);
        for (breakdown, count) in [
            (&context.confidence_breakdown, context_count),
            (&plan.confidence_breakdown, plan_count),
        ] {
            let blocker = breakdown
                .blockers
                .iter()
                .find(|blocker| blocker.contains("negative evidence signal"));
            match count {
                0 => assert!(blocker.is_none(), "{blocker:?}"),
                n => assert!(blocker
                    .map(|blocker| blocker.starts_with(&format!("{n} negative evidence signal")))
                    .unwrap_or(false)),
            }
        }
    }

    #[test]
    fn plan_with_an_exact_anchor_does_not_also_call_exact_evidence_unavailable() {
        let store = test_store();
        let mut context = ContextPackBuilder::new(&store).build("token", 10).unwrap();
        let first = context.primary_files[0].clone();
        let key = open_kioku_core::RetrievalUnitKey::from_result(&first);
        match context
            .retrieval_diagnostics
            .traces
            .iter_mut()
            .find(|trace| trace.unit_key.as_ref() == Some(&key))
        {
            Some(trace) => trace.authority = open_kioku_core::RetrievalAuthority::Exact,
            None => context
                .retrieval_diagnostics
                .traces
                .push(open_kioku_core::RetrievalTrace {
                    path: first.path.clone(),
                    unit_key: Some(key),
                    fused_score: 1.0,
                    authority: open_kioku_core::RetrievalAuthority::Exact,
                    contributions: Vec::new(),
                }),
        }

        let plan = PlanEngine::new(&store)
            .plan_from_context("token", 10, context)
            .unwrap();

        let component = plan
            .confidence_breakdown
            .components
            .iter()
            .find(|component| component.signal == "exact_references")
            .expect("exact_references component");
        assert!((component.raw_value - 1.0).abs() < f32::EPSILON, "{plan:?}");
        assert!(plan.evidence_quality.exact_reference_available);
        assert!(
            !plan
                .confidence_breakdown
                .caveats
                .iter()
                .chain(plan.evidence_quality.caveats.iter())
                .chain(plan.risk.reasons.iter())
                .any(|text| text.contains("exact") && text.contains("unavailable")),
            "{:?}",
            plan.confidence_breakdown.caveats
        );
    }

    #[test]
    fn evidence_quality_caveats_cap_confidence_below_exact() {
        let mut confidence = ConfidenceBreakdown {
            overall_enum: Confidence::Exact,
            overall_score: 1.0,
            ..Default::default()
        };
        let mut quality = EvidenceQuality::from_manifest(None);
        quality.freshness = "stale".into();
        push_quality_caveat(
            &mut quality,
            "index is stale; re-index before relying on exact impact or verification gates".into(),
        );
        apply_evidence_quality_to_confidence(&mut confidence, &quality, 2);
        assert!(confidence.overall_score <= 0.94);
        assert_eq!(confidence.overall_enum, Confidence::High);
        assert!(confidence
            .caveats
            .iter()
            .any(|caveat| caveat.contains("index is stale")));

        // End to end on a stale store the plan carries the caveat and never reads Exact.
        let store = test_store_with_analysis_facts_quality_and_indexed_at(
            Vec::new(),
            open_kioku_core::IndexQuality::default(),
            Utc::now() - chrono::Duration::days(14),
        );
        let plan = PlanEngine::new(&store).plan("token", 10).unwrap();
        assert!(plan.confidence_breakdown.overall_score <= 0.94);
        assert_ne!(plan.confidence_breakdown.overall_enum, Confidence::Exact);
        assert!(plan
            .confidence_breakdown
            .caveats
            .iter()
            .any(|caveat| caveat.contains("index is stale")));
    }

    #[test]
    fn plan_reports_unknown_task_identifiers_as_low_confidence_with_names() {
        let store = test_store();
        let plan = PlanEngine::new(&store)
            .plan(
                "fix the null check in token FrobnicateWidgetManager::reticulate_splines",
                10,
            )
            .unwrap();

        assert!(!plan.primary_context.is_empty());
        assert_eq!(plan.confidence_breakdown.overall_enum, Confidence::Low);
        assert!(plan.confidence_breakdown.overall_score <= 0.50);
        assert!(plan
            .confidence_breakdown
            .blockers
            .iter()
            .any(|blocker| blocker.contains("FrobnicateWidgetManager")
                && blocker.contains("reticulate_splines")));
        assert!(plan
            .negative_evidence
            .iter()
            .any(|item| item.scope == "anchor"));
    }
}
