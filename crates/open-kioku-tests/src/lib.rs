use open_kioku_core::{
    AnalysisFact, Confidence, EvidenceSourceType, File, FileId, ScoreComponent,
    TestExclusionReason, TestSelectionTier, TestTarget,
};
use open_kioku_errors::Result;
use open_kioku_storage::{GraphStore, MetadataStore};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

mod proven_links;

use proven_links::{proven_links, ProvenLinks};

/// Most excluded targets a [`TestSelection`] names; the rest are counted, not listed.
pub const EXCLUDED_TEST_SAMPLE_LIMIT: usize = 5;

/// Validation targets selected for one changed file, and what was withheld from them.
///
/// `tests` holds only targets that can stand as validation evidence. Indexed targets matched
/// to the change that cannot are counted in `excluded` by reason and sampled in
/// `excluded_sample`, never mixed into `tests` where an agent could run them.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TestSelection {
    pub tests: Vec<TestTarget>,
    /// Matched targets withheld because they cannot stand as validation evidence, by reason.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub excluded: BTreeMap<TestExclusionReason, usize>,
    /// Up to [`EXCLUDED_TEST_SAMPLE_LIMIT`] of the withheld targets, ordered by path and line.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_sample: Vec<ExcludedTestTarget>,
    /// Set whenever `tests` is empty, saying why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub caveats: Vec<String>,
}

/// One indexed test target a selection withheld, with the reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcludedTestTarget {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    pub reason: TestExclusionReason,
}

impl TestSelection {
    /// Total targets withheld, across every reason.
    pub fn excluded_count(&self) -> usize {
        self.excluded.values().sum()
    }

    fn from_ranked(store: &dyn MetadataStore, path: &Path, ranked: RankedTests) -> Result<Self> {
        let mut excluded = BTreeMap::new();
        let mut sample = Vec::new();
        for test in ranked.excluded {
            let Some(reason) = test.validation_exclusion() else {
                continue;
            };
            *excluded.entry(reason).or_default() += 1;
            sample.push((test, reason));
        }
        sample.sort_by(|(left, _), (right, _)| {
            left.file_id
                .0
                .cmp(&right.file_id.0)
                .then_with(|| range_start(left).cmp(&range_start(right)))
                .then_with(|| left.name.cmp(&right.name))
                .then_with(|| left.id.cmp(&right.id))
        });
        let excluded_sample = sample
            .into_iter()
            .take(EXCLUDED_TEST_SAMPLE_LIMIT)
            .map(|(test, reason)| {
                Ok(ExcludedTestTarget {
                    path: store.file_by_id(&test.file_id)?.map(|file| file.path),
                    line: test.range.as_ref().map(|range| range.start),
                    id: test.id,
                    name: test.name,
                    reason,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let mut selection = Self {
            tests: ranked.tests,
            excluded,
            excluded_sample,
            caveats: Vec::new(),
        };
        if selection.tests.is_empty() {
            selection
                .caveats
                .push(selection.empty_caveat(path, ranked.runnable_count));
        }
        Ok(selection)
    }

    /// Why `tests` is empty. "No tests", "tests none of which run" and "tests the limit left
    /// out" call for different work, so no two share a sentence. Decided from what matched
    /// before `limit`, never from the page.
    fn empty_caveat(&self, path: &Path, runnable_count: usize) -> String {
        if runnable_count > 0 {
            return format!(
                "{runnable_count} runnable test target(s) matched `{}`, but `limit` is 0, so \
                 none was returned",
                path.display()
            );
        }
        if path.as_os_str().is_empty() {
            return "no changed path was given, so no test target was selected; pass the \
                    repository-relative path of the file being changed"
                .into();
        }
        let excluded = self.excluded_count();
        if excluded == 0 {
            return format!("no indexed test target was found for `{}`", path.display());
        }
        let reasons = self
            .excluded
            .iter()
            .map(|(reason, count)| format!("{count} {}", reason.describe()))
            .collect::<Vec<_>>()
            .join(", ");
        let remedies = self
            .excluded
            .keys()
            .map(|reason| reason.remedy())
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            "{excluded} indexed test target(s) found for `{}`, all excluded as validation \
             evidence ({reasons}). {remedies}",
            path.display()
        )
    }
}

/// Ranked order of scored test targets: score, then name, then repository position (the test
/// file's path, then the target's line range), then file and target id. Score and name alone
/// tie for two equally scored targets of one name in different files (`it_works`, `TestNew`),
/// and those then kept the order the store returned them in, which decided which of them a
/// `limit` kept. `path_of` may know no path (the fast selector skips loading files without a
/// manifest); the ids still make the order total.
fn compare_scored_tests<'p>(
    left: &(f32, TestTarget),
    right: &(f32, TestTarget),
    path_of: impl Fn(&FileId) -> Option<&'p Path>,
) -> std::cmp::Ordering {
    let position = |test: &TestTarget| {
        (
            path_of(&test.file_id),
            test.range.as_ref().map(|range| (range.start, range.end)),
        )
    };
    right
        .0
        .total_cmp(&left.0)
        .then_with(|| left.1.name.cmp(&right.1.name))
        .then_with(|| position(&left.1).cmp(&position(&right.1)))
        .then_with(|| left.1.file_id.0.cmp(&right.1.file_id.0))
        .then_with(|| left.1.id.cmp(&right.1.id))
}

fn range_start(test: &TestTarget) -> u32 {
    test.range.as_ref().map_or(0, |range| range.start)
}

/// Matched targets split by whether they can stand as validation evidence.
struct CandidateTests {
    runnable: Vec<TestTarget>,
    excluded: Vec<TestTarget>,
}

/// Ranked, capped validation targets and the matched targets withheld from ranking.
struct RankedTests {
    tests: Vec<TestTarget>,
    /// Runnable targets matched before `limit` was applied, so an empty page is not read as
    /// an empty match.
    runnable_count: usize,
    excluded: Vec<TestTarget>,
}

pub struct TestSelector<'a> {
    store: &'a dyn MetadataStore,
    graph: Option<&'a dyn GraphStore>,
}

impl<'a> TestSelector<'a> {
    pub fn new(store: &'a dyn MetadataStore) -> Self {
        Self { store, graph: None }
    }

    /// Read proven relationships from `graph` as well: a C# test with a proven call or type use
    /// of the changed file is linked to it as strong evidence (see `proven_links`). Without a
    /// graph store, no test is linked that way.
    pub fn with_graph(mut self, graph: &'a dyn GraphStore) -> Self {
        self.graph = Some(graph);
        self
    }

    fn proven_links(&self, path: &Path) -> Result<ProvenLinks> {
        match self.store.get_file_by_path(path)? {
            Some(file) => proven_links(self.store, self.graph, &file),
            None => Ok(ProvenLinks::default()),
        }
    }

    fn get_tests_for_path(
        &self,
        path: &Path,
        test_files_with_overlap: &std::collections::HashSet<open_kioku_core::FileId>,
    ) -> Result<CandidateTests> {
        let mut file_ids = test_files_with_overlap.clone();

        let changed_stem = path
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or_default();
        if changed_stem.len() > 3 {
            if let Ok(files) = self.store.find_files_by_path_pattern(changed_stem) {
                for f in files {
                    file_ids.insert(f.id);
                }
            }
        }

        if let Some(parent) = path.parent() {
            let parent_str = parent.to_string_lossy();
            if parent.components().count() >= 3 && parent_str.len() > 10 {
                if let Ok(files) = self.store.find_files_by_path_pattern(&parent_str) {
                    for f in files {
                        file_ids.insert(f.id);
                    }
                }
            }
        }
        if let Some(changed_file) = self.store.get_file_by_path(path)? {
            for fact in self
                .store
                .analysis_facts(Some(EvidenceSourceType::GitHistory), 10_000)?
                .into_iter()
                .filter(|fact| {
                    fact.file_id == changed_file.id
                        && fact.target_kind == open_kioku_core::GraphNodeType::Test
                })
                .take(128)
            {
                if let Some(test_file) = self.store.get_file_by_path(Path::new(&fact.target))? {
                    file_ids.insert(test_file.id);
                }
            }
            for fact in self
                .store
                .analysis_facts(Some(EvidenceSourceType::ExternalIntegration), 10_000)?
                .into_iter()
                .filter(|fact| {
                    fact.file_id == changed_file.id
                        && fact.target_kind == open_kioku_core::GraphNodeType::Test
                        && matches!(
                            fact.edge_type,
                            open_kioku_core::GraphEdgeType::Tests
                                | open_kioku_core::GraphEdgeType::TestCovers
                                | open_kioku_core::GraphEdgeType::Validates
                        )
                })
                .take(128)
            {
                if let Some(test_file) = self.store.get_file_by_path(Path::new(&fact.target))? {
                    file_ids.insert(test_file.id);
                }
            }
        }

        let file_ids_vec = file_ids.into_iter().collect::<Vec<_>>();
        // The one funnel both selection paths use: a test the runner skips is not validation
        // evidence, so no caller can recommend, rank, or require it. It is set aside rather
        // than dropped, so a surface can say the change has tests none of which run.
        let (runnable, excluded) = self
            .store
            .tests_for_files(&file_ids_vec)?
            .into_iter()
            .partition(|test| test.counts_as_validation_evidence());
        Ok(CandidateTests { runnable, excluded })
    }

    pub fn for_changed_path(&self, path: &Path, limit: usize) -> Result<Vec<TestTarget>> {
        let files = self.store.list_files(usize::MAX, 0)?;
        let files_by_id = files
            .iter()
            .map(|file| (&file.id, file))
            .collect::<HashMap<_, _>>();
        let repo_root = self.repo_root()?;
        let tests = self
            .get_tests_for_path(path, &std::collections::HashSet::new())?
            .runnable;
        let changed_stem = path
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let mut scored = Vec::new();
        let runtime_facts = self.runtime_facts_for_path(path)?;
        let git_facts = self.git_history_facts_for_path(path)?;
        let validation_facts = self.validation_facts()?;
        let changed_file_id = self.store.get_file_by_path(path)?.map(|file| file.id);
        for test in tests {
            let test_file = files_by_id.get(&test.file_id);
            let mut candidate = test;
            let test_path = test_file.map(|file| file.path.as_path());
            enhance_test_command(&repo_root, path, &mut candidate, test_path);
            let mut score = candidate.confidence.score();
            if let Some(file) = test_file {
                let test_path = file.path.to_string_lossy().to_ascii_lowercase();
                if test_path.contains(&changed_stem) {
                    score += 0.35;
                    candidate.reason =
                        format!("{}; test path matches changed file stem", candidate.reason);
                }
                if same_parent(path, &file.path) {
                    score += 0.2;
                    candidate.reason = format!("{}; same directory or package", candidate.reason);
                }
            }
            let mut strong_evidence = Vec::new();
            let runtime_bump = apply_runtime_test_signal(&mut candidate, &runtime_facts, test_path);
            if runtime_bump > 0.0 {
                strong_evidence.push("runtime evidence under policy".to_string());
            }
            score += runtime_bump;
            let git_bump = apply_git_history_test_signal(&mut candidate, &git_facts, test_path);
            if git_bump > 0.0 {
                strong_evidence.push("bounded git history co-change".to_string());
            }
            score += git_bump;
            let (validation_bump, validation_facts_matched) = apply_validation_test_signal(
                &mut candidate,
                &validation_facts,
                test_path,
                changed_file_id.as_ref(),
            );
            if validation_facts_matched {
                strong_evidence.push("coverage/validation evidence".to_string());
            }
            score += validation_bump;
            candidate.confidence = if score > 0.85 {
                Confidence::High
            } else if score > 0.55 {
                Confidence::Medium
            } else {
                Confidence::Low
            };
            assign_selection_tier(&mut candidate, score, strong_evidence);
            set_test_score_breakdown(&mut candidate, score);
            scored.push((score, candidate));
        }
        scored.sort_by(|a, b| {
            compare_scored_tests(a, b, |id| {
                files_by_id.get(id).map(|file| file.path.as_path())
            })
        });
        Ok(scored
            .into_iter()
            .map(|(_, test)| test)
            .take(limit)
            .collect())
    }

    pub fn for_changed_path_fast(&self, path: &Path, limit: usize) -> Result<Vec<TestTarget>> {
        Ok(self.ranked_fast(path, limit)?.tests)
    }

    fn ranked_fast(&self, path: &Path, limit: usize) -> Result<RankedTests> {
        let repo_root = self.repo_root()?;
        let files_by_id = if repo_root.is_some() {
            self.files_by_id().unwrap_or_default()
        } else {
            HashMap::new()
        };
        let changed_stem = path
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let changed_path = path.to_string_lossy().to_ascii_lowercase();
        let path_tokens = path_tokens(&changed_path);
        let runtime_facts = self.runtime_facts_for_path(path)?;
        let git_facts = self.git_history_facts_for_path(path)?;
        let validation_facts = self.validation_facts()?;
        let changed_file_id = self.store.get_file_by_path(path)?.map(|file| file.id);
        let links = self.proven_links(path)?;
        let mut scored = Vec::new();
        let candidates = self.get_tests_for_path(path, &links.files.iter().cloned().collect())?;
        for mut test in candidates.runnable {
            let test_path = files_by_id
                .get(&test.file_id)
                .map(|file| file.path.as_path());
            enhance_test_command(&repo_root, path, &mut test, test_path);
            let searchable = format!(
                "{} {} {} {}",
                test.id,
                test.name,
                test.command.as_deref().unwrap_or_default(),
                test.reason
            )
            .to_ascii_lowercase();
            let mut score = test.confidence.score();
            if !changed_stem.is_empty() && searchable.contains(&changed_stem) {
                score += 0.35;
                test.reason = format!("{}; test metadata matches changed file stem", test.reason);
            }
            if path_tokens.iter().any(|token| searchable.contains(token)) {
                score += 0.15;
                test.reason = format!("{}; test metadata shares path token", test.reason);
            }
            let mut strong_evidence = Vec::new();
            score += apply_proven_link_signal(&mut test, &links, &mut strong_evidence);
            let runtime_bump = apply_runtime_test_signal_with_searchable(
                &mut test,
                &runtime_facts,
                &searchable,
                test_path,
            );
            if runtime_bump > 0.0 {
                strong_evidence.push("runtime evidence under policy".to_string());
            }
            score += runtime_bump;
            let git_bump = apply_git_history_test_signal_with_searchable(
                &mut test,
                &git_facts,
                &searchable,
                test_path,
            );
            if git_bump > 0.0 {
                strong_evidence.push("bounded git history co-change".to_string());
            }
            score += git_bump;
            let (validation_bump, validation_facts_matched) =
                apply_validation_test_signal_with_searchable(
                    &mut test,
                    &validation_facts,
                    &searchable,
                    test_path,
                    changed_file_id.as_ref(),
                );
            if validation_facts_matched {
                strong_evidence.push("coverage/validation evidence".to_string());
            }
            score += validation_bump;
            test.confidence = if score > 0.85 {
                Confidence::High
            } else if score > 0.55 {
                Confidence::Medium
            } else {
                Confidence::Low
            };
            assign_selection_tier(&mut test, score, strong_evidence);
            set_test_score_breakdown(&mut test, score);
            scored.push((score, test));
        }
        scored.sort_by(|a, b| {
            compare_scored_tests(a, b, |id| {
                files_by_id.get(id).map(|file| file.path.as_path())
            })
        });
        Ok(RankedTests {
            runnable_count: scored.len(),
            tests: scored
                .into_iter()
                .map(|(_, test)| test)
                .take(limit)
                .collect(),
            excluded: candidates.excluded,
        })
    }

    pub fn for_changed_path_with_evidence(
        &self,
        path: &Path,
        limit: usize,
    ) -> Result<Vec<TestTarget>> {
        Ok(self.ranked_with_evidence(path, limit)?.tests)
    }

    /// [`Self::for_changed_path_with_evidence`], and the indexed targets matched to the change
    /// that it withheld because they cannot stand as validation evidence. Plans and context
    /// packs count these so a withheld target never reads as an absent one.
    pub fn for_changed_path_with_withheld(
        &self,
        path: &Path,
        limit: usize,
    ) -> Result<(Vec<TestTarget>, Vec<TestTarget>)> {
        let ranked = self.ranked_with_evidence(path, limit)?;
        Ok((ranked.tests, ranked.excluded))
    }

    /// The selection `ok tests` and `find_tests_for_change` report: the ranked targets of
    /// [`Self::for_changed_path_with_evidence`], plus an account of the indexed targets it
    /// withheld and a caveat whenever the list is empty, saying whether the change has no
    /// tests or has tests none of which can validate it.
    pub fn select_for_changed_path(&self, path: &Path, limit: usize) -> Result<TestSelection> {
        let ranked = self.ranked_with_evidence(path, limit)?;
        TestSelection::from_ranked(self.store, path, ranked)
    }

    fn ranked_with_evidence(&self, path: &Path, limit: usize) -> Result<RankedTests> {
        let changed_file = self.store.get_file_by_path(path)?;
        let repo_root = self.repo_root()?;
        let files_by_id = self.files_by_id().unwrap_or_default();
        let changed_symbols = if let Some(file) = &changed_file {
            self.store
                .occurrences_for_file(&file.id)?
                .into_iter()
                .map(|occurrence| occurrence.symbol_id)
                .collect::<std::collections::HashSet<_>>()
        } else {
            std::collections::HashSet::new()
        };
        if changed_symbols.is_empty() {
            return self.ranked_fast(path, limit);
        }

        let changed_stem = path
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let changed_path = path.to_string_lossy().to_ascii_lowercase();
        let path_tokens = path_tokens(&changed_path);
        let runtime_facts = self.runtime_facts_for_path(path)?;
        let git_facts = self.git_history_facts_for_path(path)?;
        let validation_facts = self.validation_facts()?;
        let mut test_files_with_overlap = std::collections::HashSet::new();
        for symbol_id in &changed_symbols {
            if let Ok(occurrences) = self.store.references_for_symbol(symbol_id, 100) {
                for occ in occurrences {
                    if !occ.is_definition {
                        test_files_with_overlap.insert(occ.file_id.clone());
                    }
                }
            }
        }

        let mut test_symbols_by_file = std::collections::HashMap::new();
        for file_id in &test_files_with_overlap {
            let test_symbols = self
                .store
                .occurrences_for_file(file_id)?
                .into_iter()
                .map(|occurrence| occurrence.symbol_id)
                .collect::<std::collections::HashSet<_>>();
            test_symbols_by_file.insert(file_id.clone(), test_symbols);
        }

        let links = self.proven_links(path)?;
        let mut scored = Vec::new();
        let candidates = self.get_tests_for_path(
            path,
            &test_files_with_overlap
                .iter()
                .chain(links.files.iter())
                .cloned()
                .collect(),
        )?;
        for mut test in candidates.runnable {
            let test_path = files_by_id
                .get(&test.file_id)
                .map(|file| file.path.as_path());
            enhance_test_command(&repo_root, path, &mut test, test_path);
            let overlap = if let Some(test_symbols) = test_symbols_by_file.get(&test.file_id) {
                test_symbols
                    .iter()
                    .filter(|symbol| changed_symbols.contains(*symbol))
                    .count()
            } else {
                0
            };
            let searchable = format!(
                "{} {} {} {}",
                test.id,
                test.name,
                test.command.as_deref().unwrap_or_default(),
                test.reason
            )
            .to_ascii_lowercase();
            let mut strong_evidence = Vec::new();
            let mut score = test.confidence.score();
            if overlap > 0 {
                score += 0.5 + (overlap.min(5) as f32 * 0.05);
                test.reason = format!(
                    "{}; exact symbol-reference overlap with changed file ({overlap})",
                    test.reason
                );
                strong_evidence.push(format!(
                    "exact symbol-reference overlap with changed file ({overlap})"
                ));
            }
            score += apply_proven_link_signal(&mut test, &links, &mut strong_evidence);
            if !changed_stem.is_empty() && searchable.contains(&changed_stem) {
                score += 0.2;
                test.reason = format!("{}; test metadata matches changed file stem", test.reason);
            }
            if path_tokens.iter().any(|token| searchable.contains(token)) {
                score += 0.1;
                test.reason = format!("{}; test metadata shares path token", test.reason);
            }
            let runtime_bump = apply_runtime_test_signal_with_searchable(
                &mut test,
                &runtime_facts,
                &searchable,
                test_path,
            );
            if runtime_bump > 0.0 {
                strong_evidence.push("runtime evidence under policy".to_string());
            }
            score += runtime_bump;
            let git_bump = apply_git_history_test_signal_with_searchable(
                &mut test,
                &git_facts,
                &searchable,
                test_path,
            );
            if git_bump > 0.0 {
                strong_evidence.push("bounded git history co-change".to_string());
            }
            score += git_bump;
            let (validation_bump, validation_facts_matched) =
                apply_validation_test_signal_with_searchable(
                    &mut test,
                    &validation_facts,
                    &searchable,
                    test_path,
                    changed_file.as_ref().map(|file| &file.id),
                );
            if validation_facts_matched {
                strong_evidence.push("coverage/validation evidence".to_string());
            }
            score += validation_bump;
            test.confidence = if score > 0.85 {
                Confidence::High
            } else if score > 0.55 {
                Confidence::Medium
            } else {
                Confidence::Low
            };
            assign_selection_tier(&mut test, score, strong_evidence);
            set_test_score_breakdown(&mut test, score);
            scored.push((score, test));
        }
        scored.sort_by(|a, b| {
            compare_scored_tests(a, b, |id| {
                files_by_id.get(id).map(|file| file.path.as_path())
            })
        });
        Ok(RankedTests {
            runnable_count: scored.len(),
            tests: scored
                .into_iter()
                .map(|(_, test)| test)
                .take(limit)
                .collect(),
            excluded: candidates.excluded,
        })
    }

    fn repo_root(&self) -> Result<Option<PathBuf>> {
        Ok(self
            .store
            .manifest()?
            .map(|manifest| manifest.repository.root))
    }

    fn files_by_id(&self) -> Result<HashMap<FileId, File>> {
        Ok(self
            .store
            .list_files(usize::MAX, 0)?
            .into_iter()
            .map(|file| (file.id.clone(), file))
            .collect())
    }

    fn runtime_facts_for_path(&self, path: &Path) -> Result<Vec<AnalysisFact>> {
        let Some(file) = self.store.get_file_by_path(path)? else {
            return Ok(Vec::new());
        };
        Ok(self
            .store
            .analysis_facts(Some(EvidenceSourceType::Runtime), 500)?
            .into_iter()
            .filter(|fact| fact.file_id == file.id)
            .take(8)
            .collect())
    }

    fn git_history_facts_for_path(&self, path: &Path) -> Result<Vec<AnalysisFact>> {
        let Some(file) = self.store.get_file_by_path(path)? else {
            return Ok(Vec::new());
        };
        Ok(self
            .store
            .analysis_facts(Some(EvidenceSourceType::GitHistory), 10_000)?
            .into_iter()
            .filter(|fact| fact.file_id == file.id)
            .take(128)
            .collect())
    }

    fn validation_facts(&self) -> Result<Vec<AnalysisFact>> {
        self.store
            .analysis_facts(Some(EvidenceSourceType::ExternalIntegration), 2_000)
    }
}

/// Most proven relationships a linked test's reason names; the rest are counted.
const PROVEN_LINK_EVIDENCE_LIMIT: usize = 3;

/// A C# test linked to the changed file through proven relationships (see `proven_links`) is
/// raised as an exact symbol-reference overlap is, and the link is strong evidence: it is a
/// structural fact, not a name match. Returns the score it adds.
fn apply_proven_link_signal(
    test: &mut TestTarget,
    links: &ProvenLinks,
    strong_evidence: &mut Vec<String>,
) -> f32 {
    if links.is_empty() {
        return 0.0;
    }
    let Some(evidence) = links.evidence_for(test) else {
        return 0.0;
    };
    let mut named = evidence
        .iter()
        .take(PROVEN_LINK_EVIDENCE_LIMIT)
        .cloned()
        .collect::<Vec<_>>()
        .join("; ");
    if evidence.len() > PROVEN_LINK_EVIDENCE_LIMIT {
        named = format!(
            "{named}; and {} more",
            evidence.len() - PROVEN_LINK_EVIDENCE_LIMIT
        );
    }
    let summary = format!("proven relationship into the changed file: {named}");
    test.reason = format!("{}; {summary}", test.reason);
    strong_evidence.push(summary);
    0.5 + evidence.len().min(5) as f32 * 0.05
}

/// Apply the RI3.7 test-selection rule: only authority-grade or policy-accepted corroborating
/// evidence (collected in `strong_evidence`) can lift a test above Optional. Heuristic
/// name/path similarity contributes to ranking but never to requiredness.
fn assign_selection_tier(test: &mut TestTarget, score: f32, strong_evidence: Vec<String>) {
    // Evidence that a disabled test or a helper overlaps the change says where it would run,
    // not that it runs. Recommending it would read as "run this" for code the runner skips or
    // never discovers, so it stays Optional and says why.
    if let Some(reason) = test.validation_exclusion() {
        test.selection_tier = TestSelectionTier::Optional;
        test.tier_justification = vec![reason.tier_justification().into()];
        return;
    }
    if strong_evidence.is_empty() {
        test.selection_tier = TestSelectionTier::Optional;
        test.tier_justification.clear();
    } else {
        test.selection_tier = if score > 0.85 {
            TestSelectionTier::Required
        } else {
            TestSelectionTier::Recommended
        };
        test.tier_justification = strong_evidence;
    }
}

fn set_test_score_breakdown(test: &mut TestTarget, raw_score: f32) {
    let mut existing = std::mem::take(&mut test.score_breakdown);
    test.score_breakdown = vec![ScoreComponent::new(
        "test_selection_score",
        raw_score,
        test.confidence.score(),
        1.0,
        test.confidence.score(),
        vec![test.id.clone()],
        test.reason.clone(),
    )];
    test.score_breakdown.append(&mut existing);
}

fn apply_runtime_test_signal(
    test: &mut TestTarget,
    runtime_facts: &[AnalysisFact],
    test_path: Option<&Path>,
) -> f32 {
    let searchable = format!(
        "{} {} {} {}",
        test.id,
        test.name,
        test.command.as_deref().unwrap_or_default(),
        test.reason
    )
    .to_ascii_lowercase();
    apply_runtime_test_signal_with_searchable(test, runtime_facts, &searchable, test_path)
}

fn apply_runtime_test_signal_with_searchable(
    test: &mut TestTarget,
    runtime_facts: &[AnalysisFact],
    searchable: &str,
    test_path: Option<&Path>,
) -> f32 {
    if runtime_facts.is_empty() {
        return 0.0;
    }
    let test_path = test_path
        .map(|path| path.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let matched = runtime_facts
        .iter()
        .filter(|fact| {
            let mut tokens = runtime_tokens(&fact.target);
            tokens.extend(runtime_tokens(&fact.message));
            tokens
                .iter()
                .any(|token| searchable.contains(token) || test_path.contains(token))
        })
        .take(3)
        .collect::<Vec<_>>();
    let selected = if matched.is_empty() {
        runtime_facts.iter().take(1).collect::<Vec<_>>()
    } else {
        matched
    };
    let strong_match = selected.len() > 1
        || selected.iter().any(|fact| {
            runtime_tokens(&fact.target)
                .iter()
                .any(|token| searchable.contains(token) || test_path.contains(token))
        });
    let contribution = if strong_match { 0.20 } else { 0.08 };
    let evidence_ids = selected
        .iter()
        .map(|fact| fact.id.clone())
        .collect::<Vec<_>>();
    for id in &evidence_ids {
        if !test.evidence_refs.contains(id) {
            test.evidence_refs.push(id.clone());
        }
    }
    let labels = selected
        .iter()
        .map(|fact| fact.target.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    test.reason = format!(
        "{}; runtime evidence from local artifacts ({})",
        test.reason, labels
    );
    test.score_breakdown.push(ScoreComponent::adjustment(
        "runtime_corroboration",
        contribution,
        evidence_ids,
        "test selected or boosted by local runtime trace/log/incident evidence",
    ));
    contribution
}

fn runtime_tokens(value: &str) -> Vec<String> {
    value
        .split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '/' || ch == '.'))
        .map(|token| token.trim_matches('/').to_ascii_lowercase())
        .filter(|token| token.len() >= 4)
        .take(8)
        .collect()
}

fn apply_git_history_test_signal(
    test: &mut TestTarget,
    git_facts: &[AnalysisFact],
    test_path: Option<&Path>,
) -> f32 {
    let searchable = format!(
        "{} {} {} {}",
        test.id,
        test.name,
        test.command.as_deref().unwrap_or_default(),
        test.reason
    )
    .to_ascii_lowercase();
    apply_git_history_test_signal_with_searchable(test, git_facts, &searchable, test_path)
}

fn apply_validation_test_signal(
    test: &mut TestTarget,
    validation_facts: &[AnalysisFact],
    test_path: Option<&Path>,
    changed_file_id: Option<&FileId>,
) -> (f32, bool) {
    let searchable = format!(
        "{} {} {} {}",
        test.id,
        test.name,
        test.command.as_deref().unwrap_or_default(),
        test.reason
    )
    .to_ascii_lowercase();
    apply_validation_test_signal_with_searchable(
        test,
        validation_facts,
        &searchable,
        test_path,
        changed_file_id,
    )
}

fn apply_validation_test_signal_with_searchable(
    test: &mut TestTarget,
    validation_facts: &[AnalysisFact],
    searchable: &str,
    test_path: Option<&Path>,
    changed_file_id: Option<&FileId>,
) -> (f32, bool) {
    let test_path = test_path
        .map(|path| {
            path.to_string_lossy()
                .replace('\\', "/")
                .to_ascii_lowercase()
        })
        .unwrap_or_default();
    let mut contribution: f32 = 0.0;
    let mut evidence_ids = Vec::new();

    for fact in validation_facts.iter().filter(|fact| {
        changed_file_id.is_some_and(|file_id| &fact.file_id == file_id)
            && fact.edge_type == open_kioku_core::GraphEdgeType::TestCovers
            && validation_fact_matches_test(fact, searchable, &test_path)
    }) {
        let amount = if fact.symbol_id.is_some() { 0.30 } else { 0.18 };
        contribution = contribution.max(amount);
        if !evidence_ids.contains(&fact.id) {
            evidence_ids.push(fact.id.clone());
        }
        let signal = if fact.symbol_id.is_some() {
            "direct_symbol_coverage"
        } else {
            "file_coverage"
        };
        test.score_breakdown.push(ScoreComponent::adjustment(
            signal,
            amount,
            vec![fact.id.clone()],
            "test selected or boosted by coverage mapped to the changed file",
        ));
    }

    for fact in validation_facts
        .iter()
        .filter(|fact| {
            fact.file_id == test.file_id
                && fact.edge_type == open_kioku_core::GraphEdgeType::Validates
        })
        .take(4)
    {
        let failed =
            fact.message.contains("status failed") || fact.message.contains("status error");
        let amount = if failed { 0.22 } else { 0.08 };
        contribution += amount;
        if !evidence_ids.contains(&fact.id) {
            evidence_ids.push(fact.id.clone());
        }
        test.score_breakdown.push(ScoreComponent::adjustment(
            if failed {
                "previous_failure_signal"
            } else {
                "junit_validation_history"
            },
            amount,
            vec![fact.id.clone()],
            "test selected or boosted by JUnit validation history",
        ));
    }

    if test.command.is_some() {
        contribution += 0.05;
        test.score_breakdown.push(ScoreComponent::adjustment(
            "command_availability",
            0.05,
            test.evidence_refs.clone(),
            "test has a runnable validation command",
        ));
    }

    for id in &evidence_ids {
        if !test.evidence_refs.contains(id) {
            test.evidence_refs.push(id.clone());
        }
    }
    if !evidence_ids.is_empty() {
        test.reason = format!("{}; coverage/JUnit validation evidence", test.reason);
    } else if contribution > 0.0 {
        test.reason = format!("{}; runnable validation command available", test.reason);
    }
    // The command-availability bump is a convenience score, not coverage evidence; only
    // matched TestCovers/Validates facts count as strong justification (RI3.7).
    (contribution, !evidence_ids.is_empty())
}

fn validation_fact_matches_test(fact: &AnalysisFact, searchable: &str, test_path: &str) -> bool {
    let target = fact.target.to_ascii_lowercase();
    if !test_path.is_empty() && (test_path == target || test_path.ends_with(&target)) {
        return true;
    }
    let stem = Path::new(&target)
        .file_stem()
        .and_then(|value| value.to_str())
        .map(|value| value.to_ascii_lowercase())
        .unwrap_or_default();
    !stem.is_empty() && searchable.contains(&stem)
}

fn apply_git_history_test_signal_with_searchable(
    test: &mut TestTarget,
    git_facts: &[AnalysisFact],
    searchable: &str,
    test_path: Option<&Path>,
) -> f32 {
    if git_facts.is_empty() {
        return 0.0;
    }
    let test_path = test_path
        .map(|path| path.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let matched = git_facts
        .iter()
        .filter(|fact| {
            let target = fact.target.to_ascii_lowercase();
            let target_name = Path::new(&fact.target)
                .file_stem()
                .and_then(|value| value.to_str())
                .map(|value| value.to_ascii_lowercase())
                .unwrap_or_default();
            test_path == target
                || test_path.ends_with(&target)
                || (!target_name.is_empty() && searchable.contains(&target_name))
                || searchable.contains(&target)
        })
        .take(3)
        .collect::<Vec<_>>();
    if matched.is_empty() {
        return 0.0;
    }
    let contribution = 0.18;
    let evidence_ids = matched
        .iter()
        .map(|fact| fact.id.clone())
        .collect::<Vec<_>>();
    for id in &evidence_ids {
        if !test.evidence_refs.contains(id) {
            test.evidence_refs.push(id.clone());
        }
    }
    let labels = matched
        .iter()
        .map(|fact| fact.target.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    test.reason = format!(
        "{}; history similar-change/test co-run ({})",
        test.reason, labels
    );
    test.score_breakdown.push(ScoreComponent::adjustment(
        "similar_change_overlap",
        contribution,
        evidence_ids,
        "test selected or boosted by bounded historical similar-change or test co-run evidence",
    ));
    contribution
}

fn same_parent(left: &Path, right: &Path) -> bool {
    left.parent().is_some() && left.parent() == right.parent()
}

fn path_tokens(path: &str) -> Vec<String> {
    path.split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
        .filter(|token| token.len() >= 4)
        .take(8)
        .map(ToOwned::to_owned)
        .collect()
}

fn enhance_test_command(
    repo_root: &Option<PathBuf>,
    changed_path: &Path,
    test: &mut TestTarget,
    test_path: Option<&Path>,
) {
    let Some(root) = repo_root else {
        return;
    };
    let candidate_path = test_path.unwrap_or(changed_path);
    if let Some(command) = gradle_test_command(root, candidate_path, &test.name) {
        if test.command.as_deref() != Some(command.as_str()) {
            test.command = Some(command);
            if !test.reason.contains("Gradle-scoped") {
                test.reason = format!("{}; Gradle-scoped test command", test.reason);
            }
        }
    }
}

fn gradle_test_command(root: &Path, test_path: &Path, test_name: &str) -> Option<String> {
    if !(root.join("settings.gradle").exists()
        || root.join("settings.gradle.kts").exists()
        || root.join("build.gradle").exists()
        || root.join("build.gradle.kts").exists())
    {
        return None;
    }
    let path = test_path.to_string_lossy().replace('\\', "/");
    if !path.ends_with(".java") {
        return None;
    }
    let project_dir = nearest_gradle_project(root, test_path)?;
    let task = gradle_task_for_path(&path);
    let project = gradle_project_path(&project_dir);
    let class_filter = java_class_filter(&path).unwrap_or_else(|| test_name.to_string());
    let task_path = if project == ":" {
        format!(":{task}")
    } else {
        format!("{project}:{task}")
    };
    Some(format!("./gradlew {task_path} --tests {class_filter}"))
}

fn nearest_gradle_project(root: &Path, test_path: &Path) -> Option<PathBuf> {
    let absolute_path = if test_path.is_absolute() {
        test_path.to_path_buf()
    } else {
        root.join(test_path)
    };
    let mut current = absolute_path.parent()?.to_path_buf();
    while current.starts_with(root) {
        if current.join("build.gradle").exists() || current.join("build.gradle.kts").exists() {
            return current.strip_prefix(root).ok().map(Path::to_path_buf);
        }
        current = current.parent()?.to_path_buf();
    }
    None
}

fn gradle_project_path(project_dir: &Path) -> String {
    let mut project = String::new();
    for component in project_dir.components() {
        let value = component.as_os_str().to_string_lossy();
        if !value.is_empty() {
            project.push(':');
            project.push_str(&value);
        }
    }
    if project.is_empty() {
        ":".into()
    } else {
        project
    }
}

fn gradle_task_for_path(path: &str) -> &'static str {
    if path.contains("/src/internalClusterTest/") {
        "internalClusterTest"
    } else if path.contains("/src/javaRestTest/") {
        "javaRestTest"
    } else if path.contains("/src/yamlRestTest/") {
        "yamlRestTest"
    } else if path.contains("/src/qa/") || path.ends_with("IT.java") {
        "internalClusterTest"
    } else {
        "test"
    }
}

fn java_class_filter(path: &str) -> Option<String> {
    let marker = "/java/";
    let start = path.find(marker)? + marker.len();
    let rel = path[start..]
        .strip_suffix(".java")
        .unwrap_or(&path[start..]);
    Some(rel.replace('/', "."))
}

#[cfg(test)]
mod tests {
    use super::TestSelector;
    use open_kioku_core::Confidence;
    use open_kioku_core::{
        AnalysisFact, CodeChunk, EvidenceSourceType, File, FileId, GraphEdgeType, GraphNodeType,
        Import, IndexManifest, Language, LineRange, RepositoryId, ScoreComponent, Symbol, SymbolId,
        SymbolOccurrence, TestExclusionReason, TestTarget,
    };
    use open_kioku_errors::Result;
    use open_kioku_storage::{IndexData, MetadataStore};
    use std::path::Path;

    struct FastStore {
        tests: Vec<TestTarget>,
    }

    struct EvidenceStore {
        files: Vec<File>,
        tests: Vec<TestTarget>,
        occurrences: Vec<SymbolOccurrence>,
        analysis_facts: Vec<AnalysisFact>,
    }

    impl MetadataStore for FastStore {
        fn initialize(&self) -> Result<()> {
            Ok(())
        }

        fn put_manifest(&self, _manifest: &IndexManifest) -> Result<()> {
            Ok(())
        }

        fn manifest(&self) -> Result<Option<IndexManifest>> {
            Ok(None)
        }

        fn replace_index(&self, _data: IndexData<'_>) -> Result<()> {
            Ok(())
        }

        fn list_files(&self, _limit: usize, _offset: usize) -> Result<Vec<File>> {
            panic!("fast selector must not load the full file table")
        }

        fn get_file_by_path(&self, _path: &Path) -> Result<Option<File>> {
            Ok(None)
        }

        fn list_symbols(
            &self,
            _query: Option<&str>,
            _limit: usize,
            _offset: usize,
        ) -> Result<Vec<Symbol>> {
            Ok(Vec::new())
        }

        fn symbol_by_id(&self, _id: &SymbolId) -> Result<Option<Symbol>> {
            Ok(None)
        }

        fn chunks_for_file(&self, _file_id: &FileId) -> Result<Vec<CodeChunk>> {
            Ok(Vec::new())
        }

        fn all_chunks(&self) -> Result<Vec<CodeChunk>> {
            Ok(Vec::new())
        }

        fn tests(&self) -> Result<Vec<TestTarget>> {
            Ok(self.tests.clone())
        }

        fn imports(&self) -> Result<Vec<Import>> {
            Ok(Vec::new())
        }

        fn find_files_by_path_pattern(&self, _pattern: &str) -> Result<Vec<File>> {
            Ok(Vec::new())
        }

        fn tests_for_files(&self, file_ids: &[FileId]) -> Result<Vec<TestTarget>> {
            if file_ids.is_empty() {
                Ok(self.tests.clone())
            } else {
                let set = file_ids.iter().collect::<std::collections::HashSet<_>>();
                Ok(self
                    .tests
                    .iter()
                    .filter(|t| set.contains(&t.file_id))
                    .cloned()
                    .collect())
            }
        }

        fn references_for_symbol(
            &self,
            _id: &SymbolId,
            _limit: usize,
        ) -> Result<Vec<SymbolOccurrence>> {
            Ok(Vec::new())
        }

        fn occurrences_for_file(&self, _file_id: &FileId) -> Result<Vec<SymbolOccurrence>> {
            Ok(Vec::new())
        }
    }

    impl MetadataStore for EvidenceStore {
        fn initialize(&self) -> Result<()> {
            Ok(())
        }

        fn put_manifest(&self, _manifest: &IndexManifest) -> Result<()> {
            Ok(())
        }

        fn manifest(&self) -> Result<Option<IndexManifest>> {
            Ok(None)
        }

        fn replace_index(&self, _data: IndexData<'_>) -> Result<()> {
            Ok(())
        }

        fn list_files(&self, _limit: usize, _offset: usize) -> Result<Vec<File>> {
            Ok(self.files.clone())
        }

        fn get_file_by_path(&self, path: &Path) -> Result<Option<File>> {
            Ok(self.files.iter().find(|file| file.path == path).cloned())
        }

        fn list_symbols(
            &self,
            _query: Option<&str>,
            _limit: usize,
            _offset: usize,
        ) -> Result<Vec<Symbol>> {
            Ok(Vec::new())
        }

        fn symbol_by_id(&self, _id: &SymbolId) -> Result<Option<Symbol>> {
            Ok(None)
        }

        fn chunks_for_file(&self, _file_id: &FileId) -> Result<Vec<CodeChunk>> {
            Ok(Vec::new())
        }

        fn all_chunks(&self) -> Result<Vec<CodeChunk>> {
            Ok(Vec::new())
        }

        fn tests(&self) -> Result<Vec<TestTarget>> {
            Ok(self.tests.clone())
        }

        fn imports(&self) -> Result<Vec<Import>> {
            Ok(Vec::new())
        }

        fn analysis_facts(
            &self,
            source_type: Option<EvidenceSourceType>,
            _limit: usize,
        ) -> Result<Vec<AnalysisFact>> {
            Ok(self
                .analysis_facts
                .iter()
                .filter(|fact| {
                    source_type
                        .as_ref()
                        .is_none_or(|source_type| &fact.source_type == source_type)
                })
                .cloned()
                .collect())
        }

        fn find_files_by_path_pattern(&self, pattern: &str) -> Result<Vec<File>> {
            let lower_pattern = pattern.to_ascii_lowercase();
            Ok(self
                .files
                .iter()
                .filter(|f| {
                    f.path
                        .to_string_lossy()
                        .to_ascii_lowercase()
                        .contains(&lower_pattern)
                })
                .cloned()
                .collect())
        }

        fn tests_for_files(&self, file_ids: &[FileId]) -> Result<Vec<TestTarget>> {
            if file_ids.is_empty() {
                Ok(self.tests.clone())
            } else {
                let set = file_ids.iter().collect::<std::collections::HashSet<_>>();
                Ok(self
                    .tests
                    .iter()
                    .filter(|t| set.contains(&t.file_id))
                    .cloned()
                    .collect())
            }
        }

        fn references_for_symbol(
            &self,
            id: &SymbolId,
            _limit: usize,
        ) -> Result<Vec<SymbolOccurrence>> {
            Ok(self
                .occurrences
                .iter()
                .filter(|occurrence| &occurrence.symbol_id == id)
                .cloned()
                .collect())
        }

        fn occurrences_for_file(&self, file_id: &FileId) -> Result<Vec<SymbolOccurrence>> {
            Ok(self
                .occurrences
                .iter()
                .filter(|occurrence| &occurrence.file_id == file_id)
                .cloned()
                .collect())
        }
    }

    #[test]
    fn fast_selector_does_not_load_all_files() {
        let store = FastStore {
            tests: vec![TestTarget {
                selection_tier: open_kioku_core::TestSelectionTier::default(),
                tier_justification: Vec::new(),
                id: "ledger-service-test".into(),
                name: "LedgerServiceTests".into(),
                file_id: FileId::new("test-file"),
                range: None,
                command: Some("gradle :core:test".into()),
                confidence: Confidence::Medium,
                reason: "test-like path".into(),
                evidence_refs: vec!["ledger-service-test".into()],
                score_breakdown: vec![ScoreComponent::single(
                    "test_fixture_confidence",
                    Confidence::Medium.score(),
                    vec!["ledger-service-test".into()],
                    "test-like path",
                )],
                origin: Default::default(),
            }],
        };

        let selected = TestSelector::new(&store)
            .for_changed_path_fast(
                Path::new("core/src/main/java/org/foo/ledger/LedgerService.java"),
                5,
            )
            .unwrap();

        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].name, "LedgerServiceTests");
        assert_eq!(selected[0].confidence, Confidence::High);
    }

    fn origin_target(name: &str, origin: open_kioku_core::TestTargetOrigin) -> TestTarget {
        TestTarget {
            selection_tier: open_kioku_core::TestSelectionTier::default(),
            tier_justification: Vec::new(),
            id: format!("target:{name}"),
            name: name.into(),
            file_id: FileId::new("test-file"),
            range: None,
            command: Some("npm test".into()),
            confidence: Confidence::High,
            reason: "test registration call in a test-path file".into(),
            evidence_refs: Vec::new(),
            score_breakdown: Vec::new(),
            origin,
        }
    }

    /// The filter lives in the selector's own funnel, so `find_tests_for_change`, `ok tests`,
    /// plan and verify inherit it instead of each remembering to apply it.
    #[test]
    fn the_selector_never_returns_a_disabled_target() {
        let store = FastStore {
            tests: vec![
                origin_target(
                    "rounds half up",
                    open_kioku_core::TestTargetOrigin::RegistrationCall,
                ),
                origin_target(
                    "skips stale rows",
                    open_kioku_core::TestTargetOrigin::DisabledRegistrationCall,
                ),
            ],
        };

        let selected = TestSelector::new(&store)
            .for_changed_path_fast(Path::new("src/rates.ts"), 5)
            .unwrap();
        let names = selected
            .iter()
            .map(|test| test.name.as_str())
            .collect::<Vec<_>>();
        assert!(names.contains(&"rounds half up"), "{names:?}");
        assert!(!names.contains(&"skips stale rows"), "{names:?}");
    }

    /// A store holding one test file, `src/rates.test.ts`, which a change to `src/rates.ts`
    /// matches by stem, carrying `tests`.
    fn selection_store(tests: Vec<TestTarget>) -> EvidenceStore {
        EvidenceStore {
            files: vec![
                file("source", "src/rates.ts"),
                file("test-file", "src/rates.test.ts"),
            ],
            tests,
            occurrences: Vec::new(),
            analysis_facts: Vec::new(),
        }
    }

    /// Two targets named alike in two test files score the same for `src/rates.ts`; which one
    /// a limit of 1 keeps must not depend on the order the store lists them in.
    fn tied_targets_in(file_ids: [&str; 2]) -> Vec<TestTarget> {
        file_ids
            .iter()
            .map(|file_id| TestTarget {
                id: format!("target:{file_id}"),
                file_id: FileId::new(*file_id),
                ..origin_target(
                    "rounds half up",
                    open_kioku_core::TestTargetOrigin::RegistrationCall,
                )
            })
            .collect()
    }

    #[test]
    fn tied_targets_are_kept_by_path_whatever_order_the_store_lists_them_in() {
        // File ids sort opposite to paths, so only a path tiebreak keeps the `a/` target.
        let files = vec![
            file("source", "src/rates.ts"),
            file("test-z", "src/a/rates.test.ts"),
            file("test-a", "src/b/rates.test.ts"),
        ];
        for listed in [["test-z", "test-a"], ["test-a", "test-z"]] {
            let store = EvidenceStore {
                files: files.clone(),
                tests: tied_targets_in(listed),
                occurrences: Vec::new(),
                analysis_facts: Vec::new(),
            };
            let kept = TestSelector::new(&store)
                .for_changed_path(Path::new("src/rates.ts"), 1)
                .unwrap();
            assert_eq!(
                kept.iter().map(|test| test.id.as_str()).collect::<Vec<_>>(),
                ["target:test-z"],
                "listed as {listed:?}"
            );
        }
    }

    #[test]
    fn tied_targets_without_known_paths_are_kept_by_file_id_whatever_the_listing_order() {
        // No manifest, so the fast selector does not load files and only ids can break the tie.
        for listed in [["test-b", "test-a"], ["test-a", "test-b"]] {
            let store = FastStore {
                tests: tied_targets_in(listed),
            };
            let kept = TestSelector::new(&store)
                .for_changed_path_fast(Path::new("src/rates.ts"), 1)
                .unwrap();
            assert_eq!(
                kept.iter().map(|test| test.id.as_str()).collect::<Vec<_>>(),
                ["target:test-a"],
                "listed as {listed:?}"
            );
        }
    }

    /// A change whose only tests are skipped must not read as a change with no tests: the
    /// recommendation list stays empty, and the account says what was withheld and why.
    #[test]
    fn a_selection_of_only_disabled_targets_reports_them_as_excluded() {
        let store = selection_store(vec![
            origin_target(
                "skips stale rows",
                open_kioku_core::TestTargetOrigin::DisabledRegistrationCall,
            ),
            origin_target(
                "handles negative rates",
                open_kioku_core::TestTargetOrigin::DisabledRegistrationCall,
            ),
        ]);

        let selection = TestSelector::new(&store)
            .select_for_changed_path(Path::new("src/rates.ts"), 5)
            .unwrap();

        assert!(selection.tests.is_empty(), "{:?}", selection.tests);
        assert_eq!(
            selection.excluded.get(&TestExclusionReason::Disabled),
            Some(&2)
        );
        let sampled = selection
            .excluded_sample
            .iter()
            .map(|target| (target.name.as_str(), target.reason))
            .collect::<Vec<_>>();
        assert_eq!(
            sampled,
            vec![
                ("handles negative rates", TestExclusionReason::Disabled),
                ("skips stale rows", TestExclusionReason::Disabled),
            ]
        );
        assert_eq!(
            selection.excluded_sample[0].path.as_deref(),
            Some(Path::new("src/rates.test.ts"))
        );
        assert_eq!(selection.caveats.len(), 1, "{:?}", selection.caveats);
        let caveat = &selection.caveats[0];
        assert!(
            caveat.starts_with("2 indexed test target(s) found for `src/rates.ts`, all excluded"),
            "{caveat}"
        );
        assert!(
            caveat.contains(open_kioku_core::DISABLED_TEST_TARGET),
            "{caveat}"
        );
        assert!(!caveat.contains("no indexed test target"), "{caveat}");
    }

    #[test]
    fn a_selection_with_no_targets_says_none_were_found() {
        let store = selection_store(Vec::new());

        let selection = TestSelector::new(&store)
            .select_for_changed_path(Path::new("src/rates.ts"), 5)
            .unwrap();

        assert!(selection.tests.is_empty());
        assert!(selection.excluded.is_empty());
        assert!(selection.excluded_sample.is_empty());
        assert_eq!(
            selection.caveats,
            vec!["no indexed test target was found for `src/rates.ts`".to_string()]
        );
        let json = serde_json::to_value(&selection).unwrap();
        assert!(json.get("excluded").is_none(), "{json}");
    }

    /// A runnable target is recommended and a skipped one beside it is counted, never listed
    /// with the recommendations. A non-empty list needs no caveat.
    #[test]
    fn a_mixed_selection_recommends_the_runnable_target_and_counts_the_disabled_one() {
        let store = selection_store(vec![
            origin_target(
                "rounds half up",
                open_kioku_core::TestTargetOrigin::RegistrationCall,
            ),
            origin_target(
                "skips stale rows",
                open_kioku_core::TestTargetOrigin::DisabledRegistrationCall,
            ),
        ]);

        let selection = TestSelector::new(&store)
            .select_for_changed_path(Path::new("src/rates.ts"), 5)
            .unwrap();

        let names = selection
            .tests
            .iter()
            .map(|test| test.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["rounds half up"]);
        assert_eq!(
            selection.excluded.get(&TestExclusionReason::Disabled),
            Some(&1)
        );
        assert_eq!(selection.excluded_sample.len(), 1);
        assert_eq!(selection.excluded_sample[0].name, "skips stale rows");
        assert!(selection.caveats.is_empty(), "{:?}", selection.caveats);
        let json = serde_json::to_value(&selection).unwrap();
        assert_eq!(json["excluded"]["disabled"], 1, "{json}");
    }

    /// An empty page is not an empty match: with `limit` 0 the runnable target still exists,
    /// so neither the "none found" nor the "all excluded" caveat may be given.
    #[test]
    fn a_zero_limit_does_not_claim_the_change_has_no_runnable_tests() {
        let store = selection_store(vec![
            origin_target(
                "rounds half up",
                open_kioku_core::TestTargetOrigin::RegistrationCall,
            ),
            origin_target(
                "skips stale rows",
                open_kioku_core::TestTargetOrigin::DisabledRegistrationCall,
            ),
        ]);

        let selection = TestSelector::new(&store)
            .select_for_changed_path(Path::new("src/rates.ts"), 0)
            .unwrap();

        assert!(selection.tests.is_empty());
        assert_eq!(
            selection.caveats,
            vec![
                "1 runnable test target(s) matched `src/rates.ts`, but `limit` is 0, so none \
                 was returned"
                    .to_string()
            ]
        );
        assert_eq!(
            selection.excluded.get(&TestExclusionReason::Disabled),
            Some(&1)
        );
    }

    /// The sample is bounded; the count is not.
    #[test]
    fn the_excluded_sample_is_capped_while_the_count_is_exact() {
        let store = selection_store(
            (0..super::EXCLUDED_TEST_SAMPLE_LIMIT + 3)
                .map(|index| {
                    origin_target(
                        &format!("todo {index}"),
                        open_kioku_core::TestTargetOrigin::DisabledRegistrationCall,
                    )
                })
                .collect(),
        );

        let selection = TestSelector::new(&store)
            .select_for_changed_path(Path::new("src/rates.ts"), 5)
            .unwrap();

        assert_eq!(
            selection.excluded_sample.len(),
            super::EXCLUDED_TEST_SAMPLE_LIMIT
        );
        assert_eq!(
            selection.excluded_count(),
            super::EXCLUDED_TEST_SAMPLE_LIMIT + 3
        );
    }

    /// Evidence that a disabled test overlaps the change says where it would run, not that it
    /// runs. Requiring it would report validation that never happens, however strong the overlap.
    #[test]
    fn a_disabled_target_is_never_required_however_strong_the_evidence() {
        let mut disabled = TestTarget {
            selection_tier: open_kioku_core::TestSelectionTier::default(),
            tier_justification: Vec::new(),
            id: "skipped".into(),
            name: "skips stale rows".into(),
            file_id: FileId::new("test-file"),
            range: None,
            command: Some("npm test".into()),
            confidence: Confidence::Low,
            reason: "disabled test registration call in a test-path file".into(),
            evidence_refs: Vec::new(),
            score_breakdown: Vec::new(),
            origin: open_kioku_core::TestTargetOrigin::DisabledRegistrationCall,
        };
        super::assign_selection_tier(
            &mut disabled,
            0.99,
            vec!["exact symbol reference overlap".into()],
        );
        assert_eq!(
            disabled.selection_tier,
            open_kioku_core::TestSelectionTier::Optional
        );
        assert!(
            disabled
                .tier_justification
                .iter()
                .any(|reason| reason.contains("skips this test")),
            "{:?}",
            disabled.tier_justification
        );

        let mut enabled = disabled.clone();
        enabled.origin = open_kioku_core::TestTargetOrigin::RegistrationCall;
        super::assign_selection_tier(
            &mut enabled,
            0.99,
            vec!["exact symbol reference overlap".into()],
        );
        assert_eq!(
            enabled.selection_tier,
            open_kioku_core::TestSelectionTier::Required
        );
    }

    #[test]
    fn path_tokenization_keeps_searchable_segments() {
        let tokens = super::path_tokens("core/src/main/java/ledger/ledgerservice.java");
        assert!(tokens.contains(&"core".to_string()));
        assert!(tokens.contains(&"ledgerservice".to_string()));
        assert!(!tokens.contains(&"src".to_string()));
    }

    #[test]
    fn exact_symbol_overlap_promotes_relevant_tests() {
        let source_file = file("source", "src/auth.rs");
        let matching_test = file("matching-test", "tests/login_flow.rs");
        let unrelated_test = file("unrelated-test", "tests/billing_flow.rs");
        let store = EvidenceStore {
            files: vec![
                source_file.clone(),
                matching_test.clone(),
                unrelated_test.clone(),
            ],
            tests: vec![
                test("billing_flow", &unrelated_test.id),
                test("login_flow", &matching_test.id),
            ],
            analysis_facts: Vec::new(),
            occurrences: vec![
                occurrence("issue_token", &source_file.id),
                occurrence("issue_token", &matching_test.id),
                occurrence("charge_card", &unrelated_test.id),
            ],
        };

        let selected = TestSelector::new(&store)
            .for_changed_path_with_evidence(Path::new("src/auth.rs"), 2)
            .unwrap();

        assert_eq!(selected[0].name, "login_flow");
        assert!(selected[0]
            .reason
            .contains("exact symbol-reference overlap"));
        assert_ne!(
            selected[0].selection_tier,
            open_kioku_core::TestSelectionTier::Optional
        );
        assert!(selected[0]
            .tier_justification
            .iter()
            .any(|entry| entry.contains("exact symbol-reference overlap")));
    }

    #[test]
    fn heuristic_only_matches_stay_optional_suggestions() {
        // The test shares the changed file's stem and directory tokens but has no exact
        // reference overlap, coverage, runtime, or history evidence. RI3.7: that similarity
        // may rank it, but can never present it as required.
        let source_file = file("source", "src/auth.rs");
        let lookalike_test = file("lookalike-test", "tests/auth_lookalike.rs");
        let store = EvidenceStore {
            files: vec![source_file.clone(), lookalike_test.clone()],
            tests: vec![test("auth_lookalike", &lookalike_test.id)],
            analysis_facts: Vec::new(),
            occurrences: vec![occurrence("issue_token", &source_file.id)],
        };

        let selected = TestSelector::new(&store)
            .for_changed_path_with_evidence(Path::new("src/auth.rs"), 2)
            .unwrap();

        assert_eq!(selected[0].name, "auth_lookalike");
        assert!(
            selected[0].reason.contains("matches changed file stem")
                || selected[0].reason.contains("shares path token"),
            "expected a heuristic match reason, got: {}",
            selected[0].reason
        );
        assert_eq!(
            selected[0].selection_tier,
            open_kioku_core::TestSelectionTier::Optional,
            "heuristic-only similarity must never lift a test above Optional"
        );
        assert!(selected[0].tier_justification.is_empty());
    }

    #[test]
    fn coverage_and_junit_evidence_boost_validation_selection() {
        let source_file = file("source", "src/auth.rs");
        let matching_test = file("matching-test", "tests/auth_test.rs");
        let unrelated_test = file("unrelated-test", "tests/billing_flow.rs");
        let coverage_fact = AnalysisFact {
            id: "coverage-auth".into(),
            file_id: source_file.id.clone(),
            symbol_id: Some(SymbolId::new("issue_token")),
            target: "tests/auth_test.rs".into(),
            target_kind: GraphNodeType::Test,
            target_symbol_id: None,
            ambiguity: Vec::new(),
            edge_type: GraphEdgeType::TestCovers,
            range: Some(LineRange::single(3)),
            confidence: Confidence::High,
            source: "open-kioku-validation:coverage/lcov.info".into(),
            source_type: EvidenceSourceType::ExternalIntegration,
            message: "lcov coverage maps 1 covered line(s) to validation target `tests/auth_test.rs` for symbol `issue_token`".into(),
        };
        let junit_fact = AnalysisFact {
            id: "junit-auth".into(),
            file_id: matching_test.id.clone(),
            symbol_id: None,
            target: "auth_rejects_expired".into(),
            target_kind: GraphNodeType::Test,
            target_symbol_id: None,
            ambiguity: Vec::new(),
            edge_type: GraphEdgeType::Validates,
            range: None,
            confidence: Confidence::High,
            source: "open-kioku-validation:.ok/analysis/TEST-auth.xml".into(),
            source_type: EvidenceSourceType::ExternalIntegration,
            message: "JUnit observed test `auth_rejects_expired` status failed".into(),
        };
        let store = EvidenceStore {
            files: vec![
                source_file.clone(),
                matching_test.clone(),
                unrelated_test.clone(),
            ],
            tests: vec![
                test("billing_flow", &unrelated_test.id),
                test("auth_rejects_expired", &matching_test.id),
            ],
            occurrences: Vec::new(),
            analysis_facts: vec![coverage_fact, junit_fact],
        };

        let selected = TestSelector::new(&store)
            .for_changed_path(Path::new("src/auth.rs"), 2)
            .unwrap();

        assert_eq!(selected[0].name, "auth_rejects_expired");
        assert!(selected[0].evidence_refs.contains(&"coverage-auth".into()));
        assert!(selected[0].evidence_refs.contains(&"junit-auth".into()));
        assert!(selected[0]
            .score_breakdown
            .iter()
            .any(|component| component.signal == "direct_symbol_coverage"));
        assert!(selected[0]
            .score_breakdown
            .iter()
            .any(|component| component.signal == "previous_failure_signal"));
        assert!(selected[0]
            .score_breakdown
            .iter()
            .any(|component| component.signal == "command_availability"));
        assert_ne!(
            selected[0].selection_tier,
            open_kioku_core::TestSelectionTier::Optional
        );
        assert!(selected[0]
            .tier_justification
            .iter()
            .any(|entry| entry.contains("coverage/validation evidence")));
    }

    #[test]
    fn runtime_failure_evidence_boosts_matching_tests() {
        let source_file = file("source", "src/auth.rs");
        let matching_test = file("matching-test", "tests/auth_failure_test.rs");
        let unrelated_test = file("unrelated-test", "tests/billing_flow.rs");
        let runtime_fact = AnalysisFact {
            id: "runtime-auth-failure".into(),
            file_id: source_file.id.clone(),
            symbol_id: None,
            target: "auth failure".into(),
            target_kind: GraphNodeType::RuntimeError,
            target_symbol_id: None,
            ambiguity: Vec::new(),
            edge_type: GraphEdgeType::FailedIn,
            range: None,
            confidence: Confidence::High,
            source: "open-kioku-runtime:.ok/runtime/errors.jsonl".into(),
            source_type: EvidenceSourceType::Runtime,
            message: "runtime incident observed in local log or failure artifact".into(),
        };
        let store = EvidenceStore {
            files: vec![
                source_file.clone(),
                matching_test.clone(),
                unrelated_test.clone(),
            ],
            tests: vec![
                test("billing_flow", &unrelated_test.id),
                test("auth_failure_flow", &matching_test.id),
            ],
            occurrences: Vec::new(),
            analysis_facts: vec![runtime_fact],
        };

        let selected = TestSelector::new(&store)
            .for_changed_path(Path::new("src/auth.rs"), 2)
            .unwrap();

        assert_eq!(selected[0].name, "auth_failure_flow");
        assert!(selected[0]
            .score_breakdown
            .iter()
            .any(|component| component.signal == "runtime_corroboration"));
    }

    #[test]
    fn git_cochange_evidence_selects_and_boosts_tests() {
        let source_file = file("source", "src/auth.rs");
        let matching_test = file("matching-test", "tests/auth_history_test.rs");
        let git_fact = AnalysisFact {
            id: "git-auth-test".into(),
            file_id: source_file.id.clone(),
            symbol_id: None,
            target: "tests/auth_history_test.rs".into(),
            target_kind: GraphNodeType::Test,
            target_symbol_id: None,
            ambiguity: Vec::new(),
            edge_type: GraphEdgeType::ChangedBy,
            range: None,
            confidence: Confidence::High,
            source: "open-kioku-git-history".into(),
            source_type: EvidenceSourceType::GitHistory,
            message: "git co-change observed in 3 commit(s), recency weight 0.90".into(),
        };
        let store = EvidenceStore {
            files: vec![source_file.clone(), matching_test.clone()],
            tests: vec![test("auth_history_flow", &matching_test.id)],
            occurrences: Vec::new(),
            analysis_facts: vec![git_fact],
        };

        let selected = TestSelector::new(&store)
            .for_changed_path(Path::new("src/auth.rs"), 1)
            .unwrap();

        assert_eq!(selected[0].name, "auth_history_flow");
        assert!(selected[0]
            .score_breakdown
            .iter()
            .any(|component| component.signal == "similar_change_overlap"));
    }

    #[test]
    fn gradle_command_scopes_java_tests_to_their_subproject() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(root.join("settings.gradle"), "").unwrap();
        std::fs::create_dir_all(root.join("plugins/mesh")).unwrap();
        std::fs::write(root.join("plugins/mesh/build.gradle"), "").unwrap();

        let command = super::gradle_test_command(
            root,
            Path::new("plugins/mesh/src/test/java/com/acme/mesh/routing/capacity/allocation/CapacityAllocatorTests.java"),
            "CapacityAllocatorTests",
        )
        .unwrap();

        assert_eq!(
            command,
            "./gradlew :plugins:mesh:test --tests com.acme.mesh.routing.capacity.allocation.CapacityAllocatorTests"
        );
    }

    fn file(id: &str, path: &str) -> File {
        File {
            id: FileId::new(id),
            repository_id: RepositoryId::new("repo"),
            path: path.into(),
            language: Language::Rust,
            size_bytes: 10,
            content_hash: format!("hash-{id}"),
            is_generated: false,
            is_vendor: false,
            generated_by: None,
        }
    }

    fn test(name: &str, file_id: &FileId) -> TestTarget {
        TestTarget {
            selection_tier: open_kioku_core::TestSelectionTier::default(),
            tier_justification: Vec::new(),
            id: name.into(),
            name: name.into(),
            file_id: file_id.clone(),
            range: None,
            command: Some("cargo test".into()),
            confidence: Confidence::Low,
            reason: "test target".into(),
            evidence_refs: vec![name.into()],
            score_breakdown: vec![ScoreComponent::single(
                "test_fixture_confidence",
                Confidence::Low.score(),
                vec![name.into()],
                "test target",
            )],
            origin: Default::default(),
        }
    }

    fn occurrence(symbol: &str, file_id: &FileId) -> SymbolOccurrence {
        SymbolOccurrence {
            symbol_id: SymbolId::new(symbol),
            file_id: file_id.clone(),
            range: Some(LineRange::single(1)),
            source_range: None,
            is_definition: false,
            confidence: Confidence::Exact,
            provenance: EvidenceSourceType::Scip,
        }
    }
}
