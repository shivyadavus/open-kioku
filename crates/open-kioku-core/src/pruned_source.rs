//! Pruned directories holding git-tracked source, linked to the task a pack or plan answers.
//!
//! Discovery prunes some directories that Git says hold committed source: a `build` or `dist`
//! nothing declares (`undeclared_build_dir`), a directory behind a stray `.git` (`submodule`
//! with tracked files), and committed output beside its build manifest (`build_output`). The
//! index never reads those files, so a name defined there is absent from the index without
//! being absent from the repository. MSBuild output (`msbuild_output`) counts the same way:
//! MSBuild commits nothing, so a tracked file under its `bin` or `obj` is a script or source
//! sharing it. [`IndexCoverage::pruned_source_links`] decides, without reading any of those
//! files, which of the directories a task may be about, and
//! [`PrunedSourceLinks`] words and prices the result for context packs and plans alike.
//!
//! The link is deliberately narrow, so a repository with a pruned directory does not caveat
//! every task:
//!
//! - **Named by the task**: a path-like task token (one holding a `/`) is the directory or a
//!   path below it (`tools/build/plan.py`, `build/`, an absolute path under the repository
//!   root). A bare word never counts: "fix the build" names no directory, and neither does a
//!   URL. Any prune reason qualifies, because the task asked about those files.
//! - **A name tied to the directory**: a task name that no indexed symbol defines, and that
//!   positive evidence ties to a directory whose tracked source counts as missing (the weak
//!   rule, a stray `.git`, MSBuild output): a selected file imports it from a module under the
//!   directory, or, for a name of two or more words, Git tracks a program source file there
//!   named after it word for word (`settle_queue.py` for `SettleQueue`; a single word such as
//!   `Config` is too common a file name to count). Absence from the symbol table alone
//!   is never evidence: a library type, a field, a local or a name the task asks to create is
//!   absent too. The caller gathers the evidence without reading the pruned files. Directories
//!   pruned on strong evidence (a cache tag, a build manifest beside them) never qualify this
//!   way: their committed files are output, and a name missing from source is not explained by
//!   a bundle.
//!
//! A directory the task names by path, whose tracked source counts as missing, caps confidence
//! at 0.50 with a blocker. A tied name holds it below `High` (0.74): its definition is in files
//! the index never read, but the task did not point at them.

use std::path::Path;

use crate::{
    group_thousands, is_secret_like_path, negative_evidence_scope, CoverageInput, IndexCoverage,
    NegativeEvidence, PruneReason, PrunedDir, SearchResult,
};

/// Score-component signal emitted when a task reaches a pruned directory holding git-tracked
/// source. Zero weight like `index_coverage`: the caps price it, and the component carries the
/// `coverage:pruned:<path>` evidence ids a reader traces them to. `ok preflight` reads it to
/// withhold `safe_to_start`, so it is a stable name rather than prose to match on.
pub const PRUNED_SOURCE_SIGNAL: &str = "index_coverage_pruned_source";

/// At most this many directories are named in one caveat, blocker or probe; the rest are
/// counted.
const PRUNED_SOURCE_DIRS_NAMED: usize = 3;

/// The pruned directories holding git-tracked source that a task reaches, and how. Built by
/// [`IndexCoverage::pruned_source_links`]; empty when the task reaches none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrunedSourceLinks {
    /// Task names that no indexed symbol defines and that evidence ties to a pruned
    /// directory, in the order the caller found them. Empty when `unresolved_dirs` is.
    pub undefined_identifiers: Vec<String>,
    /// Directories whose tracked source counts as missing (the weak rule, a stray `.git`,
    /// MSBuild output) that evidence ties `undefined_identifiers` to.
    pub unresolved_dirs: Vec<PrunedDir>,
    /// Directories holding tracked source whose path the task names, whatever their reason.
    pub named_dirs: Vec<PrunedDir>,
}

impl IndexCoverage {
    /// Pruned directories that hold git-tracked source and may be named in a pack: never a
    /// secret-like path, whatever an older or imported manifest recorded.
    fn linkable_pruned_dirs(&self) -> impl Iterator<Item = &PrunedDir> {
        self.pruned.iter().filter(|dir| {
            dir.tracked_source_files.is_some_and(|count| count > 0)
                && !is_secret_like_path(Path::new(&dir.path))
        })
    }

    /// The linkable directories whose tracked source counts as missing: pruned on the weak
    /// rule, behind a stray `.git`, or as MSBuild output. Only these can hold the definition of
    /// a name the index lacks, so callers gather evidence about names only for them.
    pub fn hidden_source_dirs(&self) -> Vec<&PrunedDir> {
        self.linkable_pruned_dirs()
            .filter(|dir| dir.reason.counts_tracked_source())
            .collect()
    }

    /// Whether any [`hidden_source_dirs`](Self::hidden_source_dirs) is listed. Callers look
    /// for evidence about task names only when this holds, so a repository without such a
    /// directory pays nothing.
    pub fn may_hide_tracked_source(&self) -> bool {
        !self.hidden_source_dirs().is_empty()
    }

    /// The pruned directories holding tracked source that `task` reaches: those whose path it
    /// names (under `root`, the repository root, when the task spells an absolute path), and
    /// those that `undefined` ties a task name to. Each `undefined` pair is a task name no
    /// indexed symbol defines and the path of a directory that positive evidence ties it to,
    /// such as an import that resolves under it; the caller gathers that evidence. A pair whose
    /// directory is not a hidden-source directory is ignored.
    pub fn pruned_source_links(
        &self,
        task: &str,
        root: Option<&str>,
        undefined: &[(String, String)],
    ) -> PrunedSourceLinks {
        let named_dirs = self
            .linkable_pruned_dirs()
            .filter(|dir| task_names_directory_in(task, &dir.path, root))
            .cloned()
            .collect::<Vec<_>>();
        let hidden = self.hidden_source_dirs();
        let mut undefined_identifiers = Vec::new();
        let mut unresolved_dirs: Vec<PrunedDir> = Vec::new();
        for (name, path) in undefined {
            let Some(dir) = hidden.iter().find(|dir| dir.path == *path) else {
                continue;
            };
            if !undefined_identifiers.contains(name) {
                undefined_identifiers.push(name.clone());
            }
            if !unresolved_dirs.iter().any(|seen| seen.path == dir.path) {
                unresolved_dirs.push((*dir).clone());
            }
        }
        PrunedSourceLinks {
            undefined_identifiers,
            unresolved_dirs,
            named_dirs,
        }
    }
}

/// Whether a path-like token of `task` is `dir` or a path below it, read without a repository
/// root; see [`task_names_directory_in`].
pub fn task_names_directory(task: &str, dir: &str) -> bool {
    task_names_directory_in(task, dir, None)
}

/// Whether a path-like token of `task` is `dir` or a path below it. Only whitespace-delimited
/// tokens holding a `/` (or a Windows `\`) count, so a prose word that happens to be a
/// directory's name (`build`, `dist`) never does; `build/`, `./tools/build/plan.py`,
/// `tools\build\plan.py` and `src/../tools/build/plan.py` do. Paths compare case-insensitively,
/// as on macOS and Windows checkouts.
///
/// A token holding `://` is a URL and names no path, wherever the path sits in it. An absolute
/// path names the directory only when it lies under `root`; a `/tools/build/x` that does not is
/// read as repository-relative, and a Windows drive path that does not, or a `~` path, names
/// nothing in this repository. `..` segments are resolved, so `tools/build/../app/x` names
/// `tools/app/`, and a path that climbs above where it started names nothing.
pub fn task_names_directory_in(task: &str, dir: &str, root: Option<&str>) -> bool {
    let dir = dir.trim_end_matches('/').to_lowercase();
    if dir.is_empty() {
        return false;
    }
    let root = root
        .map(|root| root.replace('\\', "/").trim_end_matches('/').to_owned())
        .filter(|root| !root.is_empty());
    task.split_whitespace()
        .filter_map(|token| task_path(token, root.as_deref()))
        .any(|path| {
            let path = path.to_lowercase();
            path == dir
                || path
                    .strip_prefix(dir.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        })
}

/// The repository-relative path a whitespace-delimited task token spells, if it spells one.
fn task_path(token: &str, root: Option<&str>) -> Option<String> {
    if token.contains("://") {
        return None;
    }
    let token = token.trim_matches(|ch: char| {
        matches!(
            ch,
            '`' | '"'
                | '\''
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '<'
                | '>'
                | ','
                | ';'
                | '!'
                | '?'
        )
    });
    let token = token.replace('\\', "/");
    let drive = token.len() >= 3
        && token.as_bytes()[0].is_ascii_alphabetic()
        && token.as_bytes()[1] == b':'
        && token.as_bytes()[2] == b'/';
    // `tools/build/plan.py:12:5` names the file; a sentence may end on the path.
    let body_start = if drive { 2 } else { 0 };
    let token = match token[body_start..].find(':') {
        Some(colon) => &token[..body_start + colon],
        None => token.as_str(),
    };
    let token = token.trim_end_matches(['.', ':']);
    if !token.contains('/') || token.starts_with('~') || token.starts_with("//") {
        return None;
    }
    let relative = if drive || token.starts_with('/') {
        match root.and_then(|root| strip_root(token, root)) {
            Some(rest) => rest,
            None if drive => return None,
            None => token.trim_start_matches('/'),
        }
    } else {
        token
    };
    let mut segments: Vec<&str> = Vec::new();
    let mut anchored = false;
    for segment in relative.split('/') {
        match segment {
            "" | "." => {}
            // `../tools/build/x` names the directory from somewhere below the root.
            ".." if !anchored => {}
            ".." => {
                segments.pop()?;
            }
            segment => {
                anchored = true;
                segments.push(segment);
            }
        }
    }
    (!segments.is_empty()).then(|| segments.join("/"))
}

/// `path` relative to `root` when it lies under it, comparing ASCII case-insensitively.
fn strip_root<'a>(path: &'a str, root: &str) -> Option<&'a str> {
    let (path_bytes, root_bytes) = (path.as_bytes(), root.as_bytes());
    (path_bytes.len() > root_bytes.len()
        && path_bytes[..root_bytes.len()].eq_ignore_ascii_case(root_bytes)
        && path_bytes[root_bytes.len()] == b'/')
        .then(|| &path[root_bytes.len() + 1..])
}

/// How a caveat names a prune reason.
fn reason_phrase(reason: PruneReason) -> &'static str {
    match reason {
        PruneReason::UndeclaredBuildDir => "undeclared build directory",
        // A tracked file under a nested work tree means its `.git` is stray: Git tracks no file
        // under a real submodule, and only directories holding tracked source are linked.
        PruneReason::Submodule => "nested repository",
        PruneReason::MsbuildOutput => "MSBuild output",
        PruneReason::BuildOutput => "build output",
        PruneReason::Dependencies => "installed dependencies",
        PruneReason::VirtualEnv => "virtual environment",
    }
}

/// `tools/build/: undeclared build directory, 3 tracked source files`
fn dir_detail(dir: &PrunedDir) -> String {
    let count = dir.tracked_source_files.unwrap_or(0);
    format!(
        "{}/: {}, {} tracked source {}",
        dir.path,
        reason_phrase(dir.reason),
        group_thousands(count),
        if count == 1 { "file" } else { "files" }
    )
}

/// `tools/build/`, `tools/build/ or web/dist/`, or the first few and how many more.
fn dir_list(dirs: &[&PrunedDir]) -> String {
    let shown = dirs
        .iter()
        .take(PRUNED_SOURCE_DIRS_NAMED)
        .map(|dir| format!("{}/", dir.path))
        .collect::<Vec<_>>();
    let rest = dirs.len().saturating_sub(shown.len());
    let mut list = match shown.split_last() {
        None => String::new(),
        Some((last, [])) => last.clone(),
        Some((last, others)) if rest == 0 => format!("{} or {last}", others.join(", ")),
        Some(_) => shown.join(", "),
    };
    if rest > 0 {
        list.push_str(&format!(
            " or {} more pruned director{}",
            group_thousands(rest),
            if rest == 1 { "y" } else { "ies" }
        ));
    }
    list
}

/// `(tools/build/: undeclared build directory, 3 tracked source files; ...)` for the named
/// directories.
fn dir_details(dirs: &[&PrunedDir]) -> String {
    dirs.iter()
        .take(PRUNED_SOURCE_DIRS_NAMED)
        .map(|dir| dir_detail(dir))
        .collect::<Vec<_>>()
        .join("; ")
}

/// `tools/build/ (3 tracked source files), out/dist/ (1 tracked source file)`, the first few
/// and how many more.
fn dir_labels(dirs: &[&PrunedDir]) -> String {
    let mut labels = dirs
        .iter()
        .take(PRUNED_SOURCE_DIRS_NAMED)
        .map(|dir| dir.label())
        .collect::<Vec<_>>()
        .join(", ");
    let rest = dirs.len().saturating_sub(PRUNED_SOURCE_DIRS_NAMED);
    if rest > 0 {
        labels.push_str(&format!(" and {} more", group_thousands(rest)));
    }
    labels
}

/// [`PrunedSourceLinks`] a context pack computed, with a fingerprint of the selection they were
/// computed from. A plan reuses them only while the pack's selection still has that
/// fingerprint, so a caller that filters the pack's files before planning gets links for what
/// it kept.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrunedSourceMemo {
    pub selection: u64,
    pub links: PrunedSourceLinks,
}

impl PrunedSourceMemo {
    pub fn new(
        primary: &[SearchResult],
        supporting: &[SearchResult],
        links: PrunedSourceLinks,
    ) -> Self {
        Self {
            selection: Self::fingerprint(primary, supporting),
            links,
        }
    }

    /// The links, if `primary` and `supporting` are the selection they were computed from.
    pub fn links_for(
        &self,
        primary: &[SearchResult],
        supporting: &[SearchResult],
    ) -> Option<&PrunedSourceLinks> {
        (self.selection == Self::fingerprint(primary, supporting)).then_some(&self.links)
    }

    /// A hash of each selected file's path and snippet, the inputs the evidence reads.
    fn fingerprint(primary: &[SearchResult], supporting: &[SearchResult]) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        primary.len().hash(&mut hasher);
        for result in primary.iter().chain(supporting) {
            result.path.hash(&mut hasher);
            result.snippet.hash(&mut hasher);
        }
        hasher.finish()
    }
}

impl PrunedSourceLinks {
    pub fn is_empty(&self) -> bool {
        self.unresolved_dirs.is_empty() && self.named_dirs.is_empty()
    }

    /// Every linked directory once, unresolved first.
    fn dirs(&self) -> Vec<&PrunedDir> {
        let mut dirs: Vec<&PrunedDir> = Vec::new();
        for dir in self.unresolved_dirs.iter().chain(&self.named_dirs) {
            if !dirs.iter().any(|seen| seen.path == dir.path) {
                dirs.push(dir);
            }
        }
        dirs
    }

    /// Linked directories whose tracked source counts as missing (the weak rule's guess, or a
    /// stray `.git`), however the task reached them.
    fn missing_source_dirs(&self) -> Vec<&PrunedDir> {
        self.dirs()
            .into_iter()
            .filter(|dir| dir.reason.counts_tracked_source())
            .collect()
    }

    /// Directories the task names by path whose tracked source counts as missing: the links
    /// that cap at 0.50. The task points at files the index never read. A tied name holds the
    /// score below `High` instead ([`Self::ties_names`]). A directory pruned on strong evidence
    /// caps nothing, as its committed files never lower coverage.
    fn capping_dirs(&self) -> Vec<&PrunedDir> {
        self.named_dirs
            .iter()
            .filter(|dir| dir.reason.counts_tracked_source())
            .collect()
    }

    /// Whether the 0.50 cap applies: the task names the path of a directory whose tracked
    /// source the index counts as missing.
    pub fn caps(&self) -> bool {
        !self.capping_dirs().is_empty()
    }

    /// Whether evidence ties a task name to a directory whose tracked source counts as
    /// missing. The name is defined in files the index never read, so confidence stops below
    /// `High` (0.74), with no blocker.
    pub fn ties_names(&self) -> bool {
        !self.unresolved_dirs.is_empty()
    }

    /// `coverage:pruned:<path>` for every linked directory: the evidence ref plans already
    /// cite for a pruned directory, naming its `coverage.pruned` entry in `repo_status`.
    pub fn evidence_ids(&self) -> Vec<String> {
        self.dirs()
            .iter()
            .map(|dir| format!("coverage:pruned:{}", dir.path))
            .collect()
    }

    /// Coverage caveats, exempt from the any-caveat cap like a coverage gap's.
    pub fn caveats(&self) -> Vec<String> {
        let mut caveats = Vec::new();
        if !self.unresolved_dirs.is_empty() {
            let dirs = self.unresolved_dirs.iter().collect::<Vec<_>>();
            caveats.push(format!(
                "index coverage: {} {} no indexed definition and may be in {}, which the index pruned ({}); an absence there is not evidence",
                self.undefined_identifiers.join(", "),
                if self.undefined_identifiers.len() == 1 { "has" } else { "have" },
                dir_list(&dirs),
                dir_details(&dirs)
            ));
        }
        if !self.named_dirs.is_empty() {
            let dirs = self.named_dirs.iter().collect::<Vec<_>>();
            caveats.push(format!(
                "index coverage: the task names {}, which the index pruned ({}); the index never read those files",
                dir_list(&dirs),
                dir_details(&dirs)
            ));
        }
        caveats
    }

    /// The blocker beside the 0.50 cap, or `None` when nothing caps.
    pub fn blocker(&self) -> Option<String> {
        let dirs = self.capping_dirs();
        (!dirs.is_empty()).then(|| {
            format!(
                "the task names a directory the index pruned: {}",
                dir_labels(&dirs)
            )
        })
    }

    /// The `anchor` item's next probe: replaces "does not exist in this repository or needs
    /// `ok index`", which a pruned directory holding tracked source makes untrue. Only
    /// directories whose tracked source counts as missing are named: a missing name is not
    /// explained by build output. With `excluded_source` (a majority coverage gap) the probe
    /// says that too, so it never names a narrower cause than the evidence supports.
    pub fn anchor_probe(&self, excluded_source: bool) -> Option<String> {
        let dirs = self.missing_source_dirs();
        (!dirs.is_empty()).then(|| {
            let gap = if excluded_source {
                " The index also excluded most of a language's source, so the name may be defined in those files."
            } else {
                ""
            };
            format!(
                "Run `ok search <identifier>` for each name; a name the index does not hold may be in {}, which the index pruned (see the `coverage` negative evidence), so its absence from the index is not evidence it is absent from the repository.{gap}",
                dir_list(&dirs)
            )
        })
    }

    /// A plan's risk reason: `low confidence: …` beside the cap, and otherwise a disclosure
    /// naming the undefined anchors and where they may be.
    pub fn risk_reason(&self) -> Option<String> {
        if self.caps() {
            return Some(format!(
                "low confidence: the task names a directory the index pruned: {}",
                dir_labels(&self.capping_dirs())
            ));
        }
        (!self.unresolved_dirs.is_empty()).then(|| {
            format!(
                "named task anchor(s) {} have no indexed definition and may be defined in a directory the index pruned: {}",
                self.undefined_identifiers.join(", "),
                dir_labels(&self.unresolved_dirs.iter().collect::<Vec<_>>())
            )
        })
    }

    /// What to do before reading an absence as evidence, for the first linked directory.
    fn next_probe(&self) -> Option<String> {
        let dir = self.dirs().into_iter().next()?;
        let path = &dir.path;
        Some(match dir.reason {
            PruneReason::UndeclaredBuildDir => format!(
                "Search the files under `{path}/` directly (`git ls-files {path}`) before concluding a name is absent; if they are source an agent should see, list `{path}` under `[index] keep_dirs` in `ok.toml`, then run `ok index .`."
            ),
            PruneReason::Submodule => format!(
                "Search the files under `{path}/` directly (`git ls-files {path}`) before concluding a name is absent; this repository tracks them, so the `{path}/.git` that pruned them looks stray. If the directory is this repository's source, move that `.git` out of the tree rather than deleting it (it may hold another repository's unpushed history), then run `ok index .`."
            ),
            PruneReason::MsbuildOutput => format!(
                "Search the files under `{path}/` directly (`git ls-files {path}`) before concluding a name is absent; MSBuild commits nothing, so they are scripts or source sharing the build's output directory. Move them out of it (or point the project's output elsewhere), then run `ok index .`."
            ),
            PruneReason::BuildOutput | PruneReason::Dependencies | PruneReason::VirtualEnv => {
                format!(
                    "Search the files under `{path}/` directly (`git ls-files {path}`); the index pruned the directory on evidence that it is {}, so change its files through their source, generator or manifest.",
                    reason_phrase(dir.reason)
                )
            }
        })
    }
}

impl NegativeEvidence {
    /// The one `coverage` item a pack or plan publishes: [`Self::for_coverage_input`], with the
    /// pruned directories the task reaches added to it, or an item of their own when the
    /// coverage record holds no gap. Context and plan both build it here.
    pub fn for_coverage(
        query: &str,
        coverage: &CoverageInput,
        pruned: &PrunedSourceLinks,
    ) -> Option<Self> {
        let base = Self::for_coverage_input(query, coverage);
        if pruned.is_empty() {
            return base;
        }
        let reason = pruned.caveats().join("; ");
        let probe = pruned.next_probe();
        let pruned_sources = std::iter::once("index_manifest.quality.coverage.pruned".to_owned())
            .chain(pruned.evidence_ids());
        Some(match base {
            Some(mut item) => {
                item.inspected_sources.extend(pruned_sources);
                item.reason = format!("{}; {reason}", item.reason);
                item.suggested_next_probe = match (item.suggested_next_probe.take(), probe) {
                    (Some(first), Some(second)) => Some(format!("{first} {second}")),
                    (first, second) => first.or(second),
                };
                item
            }
            None => Self {
                query: query.into(),
                scope: negative_evidence_scope::COVERAGE.into(),
                inspected_sources: pruned_sources.collect(),
                reason,
                confidence: 0.90,
                suggested_next_probe: probe,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(path: &str, reason: PruneReason, tracked: Option<usize>) -> PrunedDir {
        PrunedDir {
            path: path.into(),
            reason,
            tracked_source_files: tracked,
        }
    }

    fn pair(name: &str, dir: &str) -> (String, String) {
        (name.to_owned(), dir.to_owned())
    }

    fn coverage(pruned: Vec<PrunedDir>) -> IndexCoverage {
        IndexCoverage {
            pruned_dirs: pruned.len(),
            pruned,
            ..IndexCoverage::default()
        }
    }

    #[test]
    fn a_directory_is_named_only_by_a_path_like_token() {
        assert!(task_names_directory(
            "edit tools/build/plan.py",
            "tools/build"
        ));
        assert!(task_names_directory(
            "what is in `tools/build`?",
            "tools/build"
        ));
        assert!(task_names_directory("clean up build/.", "build"));
        assert!(task_names_directory("read ./build/gen.rs", "build"));
        assert!(task_names_directory(
            "read tools\\build\\gen.rs",
            "tools/build"
        ));
        assert!(task_names_directory(
            "compare ../tools/build/plan.py",
            "tools/build"
        ));
        assert!(task_names_directory(
            "open /tools/build/plan.py",
            "tools/build"
        ));
        assert!(task_names_directory("open ../../build/x.py", "build"));
        // An absolute path elsewhere does not end up naming a root directory, and a URL's host
        // and path are not repository paths.
        assert!(!task_names_directory("read /usr/lib/build/x.py", "build"));
        assert!(!task_names_directory(
            "fetch https://tools/build/rates.json",
            "tools/build"
        ));
        assert!(!task_names_directory(
            "fetch http://example.com/tools/build/rates",
            "tools/build"
        ));
        // Prose, and a sibling sharing a prefix, name nothing.
        assert!(!task_names_directory("fix the build", "build"));
        assert!(!task_names_directory("fix the build step in dist", "dist"));
        assert!(!task_names_directory(
            "edit tools/builder/x.rs",
            "tools/build"
        ));
        assert!(!task_names_directory("edit src/build/x.rs", "build"));
        assert!(!task_names_directory("edit tools/build", ""));
    }

    #[test]
    fn a_path_names_a_directory_after_resolving_its_root_and_dots() {
        let root = Some("/work/ledger");
        let names = |task: &str, dir: &str| task_names_directory_in(task, dir, root);
        // An absolute path under the repository root, and a line suffix.
        assert!(names(
            "what does /work/ledger/tools/build/plan.py return",
            "tools/build"
        ));
        assert!(names("see tools/build/plan.py:12:5", "tools/build"));
        // `..` resolves before comparing.
        assert!(names("edit src/../tools/build/plan.py", "tools/build"));
        assert!(!names("edit tools/build/../app/main.py", "tools/build"));
        assert!(!names("edit tools/../../build/x.py", "build"));
        // Case differs on a case-insensitive checkout.
        assert!(names("edit Tools/Build/plan.py", "tools/build"));
        // A URL names nothing, wherever the path sits in it.
        assert!(!names(
            "the CI page https://ci.example.com/logs?path=tools/build/plan.py shows run_release failing",
            "tools/build"
        ));
        // A home path is outside the repository.
        assert!(!names("check ~/build/notes.txt", "build"));
        // A Windows path, relative or under a Windows root; a drive path elsewhere names
        // nothing.
        assert!(names("edit tools\\build\\plan.py", "tools/build"));
        assert!(task_names_directory_in(
            "edit C:\\src\\ledger\\tools\\build\\plan.py",
            "tools/build",
            Some("C:\\src\\ledger")
        ));
        assert!(!task_names_directory_in(
            "edit D:\\other\\tools\\build\\plan.py",
            "tools/build",
            Some("C:\\src\\ledger")
        ));
        assert!(!names(
            "edit C:\\src\\ledger\\tools\\build\\plan.py",
            "tools/build"
        ));
    }

    #[test]
    fn a_name_links_only_the_hidden_source_directories_its_evidence_names() {
        let coverage = coverage(vec![
            dir("tools/build", PruneReason::UndeclaredBuildDir, Some(3)),
            dir("vendor/ledger", PruneReason::Submodule, Some(2)),
            dir("dist", PruneReason::BuildOutput, Some(60)),
            dir("node_modules", PruneReason::Dependencies, Some(0)),
            dir("ext/real", PruneReason::Submodule, Some(0)),
            dir("out/build", PruneReason::UndeclaredBuildDir, None),
        ]);
        assert!(coverage.may_hide_tracked_source());
        let links = coverage.pruned_source_links(
            "fix compile_plan",
            None,
            &[
                pair("compile_plan", "tools/build"),
                pair("compile_plan", "vendor/ledger"),
                // Strong evidence, no tracked source, and no tracked count never link.
                pair("compile_plan", "dist"),
                pair("compile_plan", "ext/real"),
                pair("compile_plan", "out/build"),
            ],
        );
        let paths = links
            .unresolved_dirs
            .iter()
            .map(|dir| dir.path.as_str())
            .collect::<Vec<_>>();
        assert_eq!(paths, ["tools/build", "vendor/ledger"]);
        assert!(links.named_dirs.is_empty());
        // Reported without the 0.50 cap or a blocker: only a named path caps that low.
        assert!(!links.caps());
        assert!(links.ties_names());
        assert_eq!(links.blocker(), None);
        assert_eq!(
            links.risk_reason().as_deref(),
            Some("named task anchor(s) compile_plan have no indexed definition and may be defined in a directory the index pruned: tools/build/ (3 tracked source files), vendor/ledger/ (2 tracked source files)")
        );
        assert_eq!(
            links.caveats(),
            ["index coverage: compile_plan has no indexed definition and may be in tools/build/ or vendor/ledger/, which the index pruned (tools/build/: undeclared build directory, 3 tracked source files; vendor/ledger/: nested repository, 2 tracked source files); an absence there is not evidence"]
        );
        assert_eq!(
            links.evidence_ids(),
            [
                "coverage:pruned:tools/build",
                "coverage:pruned:vendor/ledger"
            ]
        );
        assert!(links
            .anchor_probe(false)
            .unwrap()
            .contains("may be in tools/build/ or vendor/ledger/, which the index pruned"));
        assert!(links
            .anchor_probe(true)
            .unwrap()
            .ends_with("The index also excluded most of a language's source, so the name may be defined in those files."));

        // Without evidence nothing links, and evidence names only its own directory.
        assert!(coverage
            .pruned_source_links("fix compile_plan", None, &[])
            .is_empty());
        let one = coverage.pruned_source_links(
            "fix compile_plan",
            None,
            &[pair("compile_plan", "vendor/ledger")],
        );
        assert_eq!(one.unresolved_dirs.len(), 1);
        assert_eq!(one.unresolved_dirs[0].path, "vendor/ledger");
    }

    #[test]
    fn msbuild_output_holding_tracked_source_links_like_an_undeclared_build_dir() {
        let coverage = coverage(vec![dir(
            "src/Ledger/bin",
            PruneReason::MsbuildOutput,
            Some(1),
        )]);
        assert!(coverage.may_hide_tracked_source());
        let links = coverage.pruned_source_links(
            "fix ReleaseTool",
            None,
            &[pair("ReleaseTool", "src/Ledger/bin")],
        );
        assert_eq!(links.unresolved_dirs.len(), 1);
        assert!(
            links.caveats()[0].contains("src/Ledger/bin/: MSBuild output, 1 tracked source file")
        );
        let named = coverage.pruned_source_links("edit src/Ledger/bin/release_tool.py", None, &[]);
        assert!(named.caps());
        assert!(
            NegativeEvidence::for_coverage("task", &CoverageInput::default(), &named)
                .and_then(|item| item.suggested_next_probe)
                .is_some_and(|probe| probe.contains("Move them out of it"))
        );
    }

    #[test]
    fn strong_evidence_directories_link_only_when_the_task_names_them_and_never_cap() {
        let coverage = coverage(vec![dir("dist", PruneReason::BuildOutput, Some(60))]);
        assert!(!coverage.may_hide_tracked_source());
        assert!(coverage
            .pruned_source_links("fix renderBundle", None, &[pair("renderBundle", "dist")])
            .is_empty());
        let named = coverage.pruned_source_links("why does dist/index.js differ", None, &[]);
        assert_eq!(named.named_dirs.len(), 1);
        assert!(!named.caps());
        assert_eq!(named.blocker(), None);
        assert_eq!(named.risk_reason(), None);
        assert_eq!(
            named.caveats(),
            ["index coverage: the task names dist/, which the index pruned (dist/: build output, 60 tracked source files); the index never read those files"]
        );
    }

    #[test]
    fn a_weak_or_stray_git_link_caps_at_low_and_a_strong_one_only_reports() {
        use crate::{Confidence, ConfidenceBreakdown, ConfidenceSignalInput};
        let input = |pruned_source: PrunedSourceLinks| ConfidenceSignalInput {
            primary_file_count: 3,
            evidence_count: 12,
            exact_reference_count: 2,
            validation_count: 3,
            validation_with_command_count: 3,
            allowed_file_count: 3,
            runtime_signal_count: 1,
            task_relevance: 0.8,
            pruned_source,
            ..ConfidenceSignalInput::default()
        };
        let baseline = ConfidenceBreakdown::from_signals(input(PrunedSourceLinks::default()));
        assert!(baseline.overall_score > 0.74, "{baseline:?}");

        let coverage = coverage(vec![
            dir("vendor/ledger", PruneReason::Submodule, Some(2)),
            dir("dist", PruneReason::BuildOutput, Some(60)),
        ]);
        let weak = ConfidenceBreakdown::from_signals(input(coverage.pruned_source_links(
            "edit vendor/ledger/lib.rs",
            None,
            &[],
        )));
        assert!(weak.overall_score <= 0.50, "{weak:?}");
        assert_eq!(weak.overall_enum, Confidence::Low);
        assert!(weak.blockers.contains(
            &"the task names a directory the index pruned: vendor/ledger/ (2 tracked source files)"
                .to_owned()
        ));
        let component = weak
            .components
            .iter()
            .find(|component| component.signal == PRUNED_SOURCE_SIGNAL)
            .expect("the signal");
        assert_eq!(component.weight, 0.0);
        assert_eq!(component.evidence_ids, ["coverage:pruned:vendor/ledger"]);

        // A tied name is reported with the signal and holds the score below `High`, with no
        // blocker: its definition is in files the index never read.
        let named_only = ConfidenceBreakdown::from_signals(input(coverage.pruned_source_links(
            "fix ledger_total",
            None,
            &[pair("ledger_total", "vendor/ledger")],
        )));
        assert_eq!(named_only.overall_score, baseline.overall_score.min(0.74));
        assert_ne!(named_only.overall_enum, Confidence::High);
        assert!(named_only
            .components
            .iter()
            .any(|component| component.signal == PRUNED_SOURCE_SIGNAL));
        assert!(named_only
            .caveats
            .iter()
            .any(|caveat| caveat.starts_with("index coverage: ledger_total has no indexed")));
        assert!(named_only
            .blockers
            .iter()
            .all(|blocker| !blocker.contains("pruned")));

        // A strong-evidence directory the task names is reported with its signal, but its
        // caveat, like a coverage gap's, does not trigger the any-caveat cap: the score is the
        // baseline's.
        let strong = ConfidenceBreakdown::from_signals(input(coverage.pruned_source_links(
            "why does dist/app.js differ",
            None,
            &[],
        )));
        assert_eq!(strong.overall_score, baseline.overall_score, "{strong:?}");
        assert!(strong
            .caveats
            .iter()
            .any(|caveat| caveat.starts_with("index coverage: the task names dist/")));
        assert!(strong
            .components
            .iter()
            .any(|component| component.signal == PRUNED_SOURCE_SIGNAL));
        assert!(strong
            .blockers
            .iter()
            .all(|blocker| !blocker.contains("pruned")));
    }

    #[test]
    fn a_secret_like_pruned_directory_is_never_named() {
        let coverage = coverage(vec![
            dir("ops/.ssh/build", PruneReason::UndeclaredBuildDir, Some(4)),
            dir(
                "deploy/.env.d/dist",
                PruneReason::UndeclaredBuildDir,
                Some(1),
            ),
        ]);
        assert!(!coverage.may_hide_tracked_source());
        let links = coverage.pruned_source_links(
            "read ops/.ssh/build/key.rs and deploy/.env.d/dist/x.rs for load_key",
            None,
            &[
                pair("load_key", "ops/.ssh/build"),
                pair("load_key", "deploy/.env.d/dist"),
            ],
        );
        assert!(links.is_empty(), "{links:?}");
        assert!(
            NegativeEvidence::for_coverage("task", &CoverageInput::default(), &links).is_none()
        );
    }

    #[test]
    fn the_coverage_item_joins_a_gap_item_or_stands_alone() {
        let coverage = coverage(vec![dir(
            "tools/build",
            PruneReason::UndeclaredBuildDir,
            Some(1),
        )]);
        let links = coverage.pruned_source_links("edit tools/build/plan.py", None, &[]);
        assert!(links.caps());
        let item = NegativeEvidence::for_coverage("task", &CoverageInput::default(), &links)
            .expect("a coverage item");
        assert_eq!(item.scope, negative_evidence_scope::COVERAGE);
        assert!(!item.lowers_confidence());
        assert_eq!(
            item.inspected_sources,
            [
                "index_manifest.quality.coverage.pruned",
                "coverage:pruned:tools/build"
            ]
        );
        assert!(item
            .suggested_next_probe
            .as_deref()
            .unwrap()
            .contains("`[index] keep_dirs`"));
        let unavailable =
            NegativeEvidence::for_coverage("task", &CoverageInput::Unavailable, &links).unwrap();
        assert!(unavailable.reason.contains("index coverage is unrecorded"));
        assert!(unavailable.reason.contains("the task names tools/build/"));
    }
}
