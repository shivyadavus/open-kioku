use open_kioku_core::{
    sort_graph_edges_for_window, AnalysisFact, ChurnSummary, CodeChunk, DocumentSection,
    EvidenceSourceType, File, FileId, FileProvenance, GitCochangeEdge, GitCommitRecord, GraphEdge,
    GraphEdgeType, GraphNode, GraphNodeType, HistorySignalQuery, HistorySignalSummary,
    HistorySnapshot, HistorySummary, ImpactReport, Import, IndexCoverage, IndexManifest,
    RouteSearch, ScoreComponent, SearchResult, SimilarChangeQuery, SimilarChangeReport, Symbol,
    SymbolId, SymbolOccurrence, SymbolProvenance, TestTarget,
};
use open_kioku_errors::{OkError, Result};

pub mod generations;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub trait MetadataStore: Send + Sync {
    fn initialize(&self) -> Result<()>;
    fn put_manifest(&self, manifest: &IndexManifest) -> Result<()>;
    fn manifest(&self) -> Result<Option<IndexManifest>>;

    /// The index coverage record alone, without decoding the rest of the manifest.
    ///
    /// Context packs read this on every build to price coverage gaps, and a full manifest
    /// decode is dominated by `quality.quality_notes` and `quality.skipped_paths`. Decoding one
    /// index of this repository (381 files, 9,866 quality notes, 4,370 skipped paths) measured
    /// tens of milliseconds per call on a local workstation - 60 ms median in one run and 98 ms
    /// in another - against roughly 5 ms for the subtree read. Treat the ratio as the point
    /// rather than either figure.
    /// The default decodes the whole manifest; a backing store that can read the subtree
    /// directly should override this. `None` means the index published no coverage record,
    /// which callers report rather than treating as full coverage.
    fn index_coverage(&self) -> Result<Option<IndexCoverage>> {
        Ok(self
            .manifest()?
            .and_then(|manifest| manifest.quality.coverage))
    }

    /// The provenance of an index published by `ok snapshot import`, without decoding the
    /// rest of the manifest; `None` for an index `ok index` built. Read on every context pack
    /// and plan for the same reason as [`index_coverage`](Self::index_coverage).
    fn snapshot_provenance(&self) -> Result<Option<open_kioku_core::SnapshotProvenance>> {
        Ok(self.manifest()?.and_then(|manifest| manifest.snapshot))
    }
    fn replace_index(&self, data: IndexData<'_>) -> Result<()>;
    fn replace_index_with_documents(
        &self,
        data: IndexData<'_>,
        document_sections: &[DocumentSection],
    ) -> Result<()> {
        if !document_sections.is_empty() {
            return Err(OkError::Unsupported(
                "atomic document corpus replacement is not implemented by this metadata store"
                    .into(),
            ));
        }
        self.replace_index(data)
    }
    fn replace_files_index(&self, _update: PartialIndexUpdate<'_>) -> Result<()> {
        Err(OkError::Unsupported(
            "partial index replacement is not implemented by this metadata store".into(),
        ))
    }
    fn list_files(&self, limit: usize, offset: usize) -> Result<Vec<File>>;
    fn get_file_by_path(&self, path: &Path) -> Result<Option<File>>;
    /// Resolves the file a `FileId` refers to. Backends without an indexed
    /// lookup scan the file list, so every caller that only needs a path can
    /// stop reimplementing that scan.
    fn file_by_id(&self, id: &FileId) -> Result<Option<File>> {
        Ok(self
            .list_files(usize::MAX, 0)?
            .into_iter()
            .find(|file| file.id == *id))
    }
    fn list_symbols(&self, query: Option<&str>, limit: usize, offset: usize)
        -> Result<Vec<Symbol>>;
    /// Indexed exact-name lookup: symbols whose short name (case-insensitive) or qualified name
    /// equals `name`. Backends without a faster path fall back to the substring search, so this
    /// is always at least as complete as `list_symbols` for equality queries.
    fn symbols_named(&self, name: &str, limit: usize) -> Result<Vec<Symbol>> {
        Ok(self
            .list_symbols(Some(name), limit.saturating_mul(4), 0)?
            .into_iter()
            .filter(|symbol| {
                symbol.name.eq_ignore_ascii_case(name) || symbol.qualified_name == name
            })
            .take(limit)
            .collect())
    }
    fn symbol_by_id(&self, id: &SymbolId) -> Result<Option<Symbol>>;
    fn chunks_for_file(&self, file_id: &FileId) -> Result<Vec<CodeChunk>>;
    fn all_chunks(&self) -> Result<Vec<CodeChunk>>;
    fn document_sections(&self) -> Result<Vec<DocumentSection>> {
        Ok(Vec::new())
    }
    fn replace_document_corpus(&self, _sections: &[DocumentSection]) -> Result<()> {
        Err(OkError::Unsupported(
            "document corpus replacement is not implemented by this metadata store".into(),
        ))
    }
    fn replace_document_sections_for_paths(
        &self,
        _paths: &[PathBuf],
        _sections: &[DocumentSection],
    ) -> Result<()> {
        Err(OkError::Unsupported(
            "incremental document corpus replacement is not implemented by this metadata store"
                .into(),
        ))
    }
    fn tests(&self) -> Result<Vec<TestTarget>>;
    fn imports(&self) -> Result<Vec<Import>>;
    /// The imports one file declares. Stores with an index on `file_id` should override this:
    /// the default reads every import of the repository.
    fn imports_for_file(&self, file_id: &FileId) -> Result<Vec<Import>> {
        Ok(self
            .imports()?
            .into_iter()
            .filter(|import| &import.file_id == file_id)
            .collect())
    }
    fn analysis_facts(
        &self,
        _source_type: Option<EvidenceSourceType>,
        _limit: usize,
    ) -> Result<Vec<AnalysisFact>> {
        Ok(Vec::new())
    }
    /// Facts attached to one file. Stores with an index on `file_id` should override this: the
    /// default scans every fact of the source type, which on a large repository is a sort of
    /// hundreds of thousands of rows per call.
    fn analysis_facts_for_file(
        &self,
        file_id: &FileId,
        source_type: Option<EvidenceSourceType>,
        limit: usize,
    ) -> Result<Vec<AnalysisFact>> {
        Ok(self
            .analysis_facts(source_type, usize::MAX)?
            .into_iter()
            .filter(|fact| &fact.file_id == file_id)
            .take(limit)
            .collect())
    }
    /// Facts whose `target` is exactly `target`, such as the import resolutions that name one
    /// file. Stores with an index on `target` should override this: the default scans every fact
    /// of the source type.
    fn analysis_facts_targeting(
        &self,
        target: &str,
        source_type: Option<EvidenceSourceType>,
        limit: usize,
    ) -> Result<Vec<AnalysisFact>> {
        Ok(self
            .analysis_facts(source_type, usize::MAX)?
            .into_iter()
            .filter(|fact| fact.target == target)
            .take(limit)
            .collect())
    }
    fn implementation_facts_for_target(
        &self,
        target: &str,
        limit: usize,
    ) -> Result<Vec<AnalysisFact>> {
        let target = target.trim();
        if target.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self
            .analysis_facts(None, usize::MAX)?
            .into_iter()
            .filter(|fact| {
                fact.edge_type == GraphEdgeType::Implements
                    && (fact.target == target
                        || fact
                            .target
                            .rsplit(['.', ':'])
                            .next()
                            .is_some_and(|suffix| suffix == target))
            })
            .take(limit)
            .collect())
    }
    fn references_for_symbol(&self, id: &SymbolId, limit: usize) -> Result<Vec<SymbolOccurrence>>;
    fn occurrences_for_file(&self, file_id: &FileId) -> Result<Vec<SymbolOccurrence>>;
    fn symbols_for_file(&self, _file_id: &FileId) -> Result<Vec<Symbol>> {
        Ok(Vec::new())
    }
    fn find_chunks_containing(&self, query: &str, limit: usize) -> Result<Vec<CodeChunk>> {
        let chunks = self.all_chunks()?;
        let mut results = Vec::new();
        for chunk in chunks {
            if chunk.text.contains(query) {
                results.push(chunk);
                if results.len() >= limit {
                    break;
                }
            }
        }
        Ok(results)
    }
    fn find_files_by_path_pattern(&self, pattern: &str) -> Result<Vec<File>> {
        let files = self.list_files(usize::MAX, 0)?;
        let lower_pattern = pattern.to_ascii_lowercase();
        Ok(files
            .into_iter()
            .filter(|f| {
                f.path
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .contains(&lower_pattern)
            })
            .collect())
    }
    fn tests_for_files(&self, file_ids: &[FileId]) -> Result<Vec<TestTarget>> {
        let tests = self.tests()?;
        let set = file_ids.iter().collect::<std::collections::HashSet<_>>();
        Ok(tests
            .into_iter()
            .filter(|t| set.contains(&t.file_id))
            .collect())
    }
}

pub struct IndexData<'a> {
    pub manifest: &'a IndexManifest,
    pub files: &'a [File],
    pub symbols: &'a [Symbol],
    pub chunks: &'a [CodeChunk],
    pub tests: &'a [TestTarget],
    pub imports: &'a [Import],
    pub occurrences: &'a [SymbolOccurrence],
    pub analysis_facts: &'a [AnalysisFact],
    pub scopes: &'a [open_kioku_core::Scope],
    pub bindings: &'a [open_kioku_core::Binding],
    pub call_sites: &'a [open_kioku_core::CallSite],
}

pub struct PartialIndexUpdate<'a> {
    pub manifest: &'a IndexManifest,
    pub changed_files: &'a [File],
    pub deleted_file_ids: &'a [FileId],
    pub symbols: &'a [Symbol],
    pub chunks: &'a [CodeChunk],
    pub tests: &'a [TestTarget],
    pub imports: &'a [Import],
    pub occurrences: &'a [SymbolOccurrence],
    pub analysis_facts: &'a [AnalysisFact],
    pub graph_nodes: &'a [GraphNode],
    pub graph_edges: &'a [GraphEdge],
    pub scopes: &'a [open_kioku_core::Scope],
    pub bindings: &'a [open_kioku_core::Binding],
    pub call_sites: &'a [open_kioku_core::CallSite],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexChangeKind {
    Unchanged,
    Modified,
    Added,
    Deleted,
    Renamed,
    ModeSkipped,
    ParserVersionStale,
    AnalysisSemanticsStale,
    SchemaVersionStale,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexChange {
    pub old_path: Option<std::path::PathBuf>,
    pub new_path: Option<std::path::PathBuf>,
    pub file_id: Option<FileId>,
    pub kind: IndexChangeKind,
}

pub fn classify_file_changes(
    previous_manifest: Option<&IndexManifest>,
    next_manifest: &IndexManifest,
    previous_files: &[File],
    next_files: &[File],
) -> Vec<IndexChange> {
    classify_file_changes_with_parser_version(
        previous_manifest,
        next_manifest,
        previous_files,
        next_files,
        None,
        None,
    )
}

pub fn classify_file_changes_with_parser_version(
    previous_manifest: Option<&IndexManifest>,
    next_manifest: &IndexManifest,
    previous_files: &[File],
    next_files: &[File],
    previous_parser_version: Option<&str>,
    next_parser_version: Option<&str>,
) -> Vec<IndexChange> {
    if previous_manifest
        .is_some_and(|manifest| manifest.schema_version != next_manifest.schema_version)
    {
        return next_files
            .iter()
            .map(|file| IndexChange {
                old_path: Some(file.path.clone()),
                new_path: Some(file.path.clone()),
                file_id: Some(file.id.clone()),
                kind: IndexChangeKind::SchemaVersionStale,
            })
            .collect();
    }
    if previous_parser_version
        .zip(next_parser_version)
        .is_some_and(|(previous, next)| previous != next)
    {
        return next_files
            .iter()
            .map(|file| IndexChange {
                old_path: Some(file.path.clone()),
                new_path: Some(file.path.clone()),
                file_id: Some(file.id.clone()),
                kind: IndexChangeKind::ParserVersionStale,
            })
            .collect();
    }
    if previous_manifest.is_some_and(|manifest| {
        analysis_semantics_compatibility(Some(manifest), next_manifest).status
            != open_kioku_core::AnalysisSemanticsCompatibilityStatus::Compatible
    }) {
        return next_files
            .iter()
            .map(|file| IndexChange {
                old_path: Some(file.path.clone()),
                new_path: Some(file.path.clone()),
                file_id: Some(file.id.clone()),
                kind: IndexChangeKind::AnalysisSemanticsStale,
            })
            .collect();
    }
    if previous_manifest.is_some_and(|manifest| manifest.index_mode != next_manifest.index_mode) {
        return next_files
            .iter()
            .map(|file| IndexChange {
                old_path: Some(file.path.clone()),
                new_path: Some(file.path.clone()),
                file_id: Some(file.id.clone()),
                kind: IndexChangeKind::ModeSkipped,
            })
            .collect();
    }

    let previous_by_id = previous_files
        .iter()
        .map(|file| (&file.id, file))
        .collect::<std::collections::BTreeMap<_, _>>();
    let next_by_id = next_files
        .iter()
        .map(|file| (&file.id, file))
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut changes = Vec::new();
    for file in next_files {
        let kind = match previous_by_id.get(&file.id) {
            None => IndexChangeKind::Added,
            Some(previous) if previous.path != file.path => IndexChangeKind::Renamed,
            Some(previous) if previous.content_hash != file.content_hash => {
                IndexChangeKind::Modified
            }
            Some(_) => IndexChangeKind::Unchanged,
        };
        let old_path = previous_by_id.get(&file.id).map(|file| file.path.clone());
        changes.push(IndexChange {
            old_path,
            new_path: Some(file.path.clone()),
            file_id: Some(file.id.clone()),
            kind,
        });
    }
    for file in previous_files {
        if !next_by_id.contains_key(&file.id) {
            changes.push(IndexChange {
                old_path: Some(file.path.clone()),
                new_path: None,
                file_id: Some(file.id.clone()),
                kind: IndexChangeKind::Deleted,
            });
        }
    }
    changes.sort_by(|left, right| {
        left.new_path
            .as_ref()
            .or(left.old_path.as_ref())
            .cmp(&right.new_path.as_ref().or(right.old_path.as_ref()))
    });
    changes
}

pub fn analysis_semantics_compatibility(
    previous: Option<&IndexManifest>,
    next: &IndexManifest,
) -> open_kioku_core::AnalysisSemanticsCompatibility {
    let current = next
        .analysis_semantics
        .clone()
        .unwrap_or_else(open_kioku_core::AnalysisSemanticsState::current);
    open_kioku_core::classify_analysis_semantics(
        previous.and_then(|manifest| manifest.analysis_semantics.as_ref()),
        &current,
    )
}

pub fn partial_index_supported(previous: Option<&IndexManifest>, next: &IndexManifest) -> bool {
    previous.is_some_and(|previous| {
        // An index written before secret-value redaction holds data and config files as read;
        // updating only the changed files would keep the rest unredacted under a manifest that
        // counts redactions. One that still owes the clearing of those bytes is refused too:
        // only a full rebuild runs that clearing, so a partial update would leave it owed for
        // as long as the repository keeps changing.
        !previous.needs_pre_redaction_compaction()
            && previous.schema_version == next.schema_version
            && previous.index_mode == next.index_mode
            && analysis_semantics_compatibility(Some(previous), next)
                .status
                .allows_partial_index_update()
    })
}

pub fn partial_index_supported_for_versions(
    previous: Option<&IndexManifest>,
    next: &IndexManifest,
    previous_parser_version: Option<&str>,
    next_parser_version: Option<&str>,
) -> bool {
    partial_index_supported(previous, next)
        && previous_parser_version
            .zip(next_parser_version)
            .map(|(previous, next)| previous == next)
            .unwrap_or(true)
}

pub fn changed_document_paths(
    previous: &[DocumentSection],
    next: &[DocumentSection],
) -> BTreeSet<PathBuf> {
    fn fingerprints(
        sections: &[DocumentSection],
    ) -> std::collections::BTreeMap<PathBuf, Vec<(u32, u32, String)>> {
        let mut grouped = std::collections::BTreeMap::<PathBuf, Vec<(u32, u32, String)>>::new();
        for section in sections {
            grouped.entry(section.path.clone()).or_default().push((
                section.line_range.start,
                section.line_range.end,
                section.content_hash.clone(),
            ));
        }
        for values in grouped.values_mut() {
            values.sort();
        }
        grouped
    }

    let previous = fingerprints(previous);
    let next = fingerprints(next);
    previous
        .keys()
        .chain(next.keys())
        .filter(|path| previous.get(*path) != next.get(*path))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        analysis_semantics_compatibility, classify_file_changes,
        classify_file_changes_with_parser_version, partial_index_supported, IndexChangeKind,
    };
    use chrono::Utc;
    use open_kioku_core::{
        File, FileId, IndexManifest, IndexQuality, Language, Repository, RepositoryId,
    };
    use std::path::PathBuf;

    #[test]
    fn classifies_added_modified_deleted_and_renamed_files() {
        let previous = vec![
            file("stable", "src/stable.rs", "a"),
            file("modified", "src/modified.rs", "a"),
            file("renamed", "src/old.rs", "a"),
            file("deleted", "src/deleted.rs", "a"),
        ];
        let next = vec![
            file("stable", "src/stable.rs", "a"),
            file("modified", "src/modified.rs", "b"),
            file("renamed", "src/new.rs", "a"),
            file("added", "src/added.rs", "a"),
        ];

        let changes = classify_file_changes(Some(&manifest(1)), &manifest(1), &previous, &next);

        assert!(changes
            .iter()
            .any(|change| change.kind == IndexChangeKind::Unchanged
                && change.new_path.as_deref() == Some(std::path::Path::new("src/stable.rs"))));
        assert!(changes
            .iter()
            .any(|change| change.kind == IndexChangeKind::Modified
                && change.new_path.as_deref() == Some(std::path::Path::new("src/modified.rs"))));
        assert!(changes
            .iter()
            .any(|change| change.kind == IndexChangeKind::Renamed
                && change.old_path.as_deref() == Some(std::path::Path::new("src/old.rs"))
                && change.new_path.as_deref() == Some(std::path::Path::new("src/new.rs"))));
        assert!(changes
            .iter()
            .any(|change| change.kind == IndexChangeKind::Added
                && change.new_path.as_deref() == Some(std::path::Path::new("src/added.rs"))));
        assert!(changes
            .iter()
            .any(|change| change.kind == IndexChangeKind::Deleted
                && change.old_path.as_deref() == Some(std::path::Path::new("src/deleted.rs"))));
    }

    #[test]
    fn schema_and_parser_version_changes_force_stale_classification() {
        let previous = vec![file("f1", "src/lib.rs", "a")];
        let next = vec![file("f1", "src/lib.rs", "b")];

        let schema_changes =
            classify_file_changes(Some(&manifest(1)), &manifest(2), &previous, &next);
        assert_eq!(schema_changes[0].kind, IndexChangeKind::SchemaVersionStale);

        let parser_changes = classify_file_changes_with_parser_version(
            Some(&manifest(1)),
            &manifest(1),
            &previous,
            &next,
            Some("parser-a"),
            Some("parser-b"),
        );
        assert_eq!(parser_changes[0].kind, IndexChangeKind::ParserVersionStale);
    }

    #[test]
    fn analysis_semantics_change_disables_partial_updates_without_schema_change() {
        let next = manifest(1);
        let mut previous = manifest(1);
        let mut state = previous.analysis_semantics.clone().unwrap();
        state.descriptor.proof_policy_version = "old-proof-policy".into();
        previous.analysis_semantics = Some(open_kioku_core::AnalysisSemanticsState::new(
            state.descriptor,
        ));

        let compatibility = analysis_semantics_compatibility(Some(&previous), &next);
        assert_eq!(
            compatibility.status,
            open_kioku_core::AnalysisSemanticsCompatibilityStatus::RebuildRequired
        );
        assert!(!partial_index_supported(Some(&previous), &next));

        let files = vec![file("f1", "src/lib.rs", "a")];
        let changes = classify_file_changes(Some(&previous), &next, &files, &files);
        assert_eq!(changes[0].kind, IndexChangeKind::AnalysisSemanticsStale);
    }

    #[test]
    fn partial_updates_are_refused_over_an_index_written_before_redaction() {
        let next = manifest(1);
        assert!(partial_index_supported(Some(&manifest(1)), &next));

        let mut predates = manifest(1);
        predates.quality.redacted_files = None;
        assert!(predates.predates_secret_redaction());
        assert!(!partial_index_supported(Some(&predates), &next));

        // Redacted, but the clearing of what an earlier index stored as read is still owed:
        // only a full rebuild runs it, so a partial update would leave it owed indefinitely.
        let mut pending = manifest(1);
        pending.quality.pending_pre_redaction_compaction = true;
        assert!(!pending.predates_secret_redaction());
        assert!(pending.needs_pre_redaction_compaction());
        assert!(!partial_index_supported(Some(&pending), &next));
    }

    #[test]
    fn schema_version_is_independent_from_analysis_semantics() {
        let first = manifest(1);
        let second = manifest(2);
        assert_eq!(
            first.analysis_semantics.as_ref().unwrap().fingerprint,
            second.analysis_semantics.as_ref().unwrap().fingerprint
        );
        assert_eq!(
            analysis_semantics_compatibility(Some(&first), &second).status,
            open_kioku_core::AnalysisSemanticsCompatibilityStatus::Compatible
        );
        assert!(!partial_index_supported(Some(&first), &second));
    }

    #[test]
    fn legacy_manifest_requires_rebuild() {
        let next = manifest(1);
        let mut legacy = manifest(1);
        legacy.analysis_semantics = None;
        let compatibility = analysis_semantics_compatibility(Some(&legacy), &next);
        assert_eq!(
            compatibility.status,
            open_kioku_core::AnalysisSemanticsCompatibilityStatus::RebuildRequired
        );
        assert!(!partial_index_supported(Some(&legacy), &next));
    }

    fn manifest(schema_version: u32) -> IndexManifest {
        IndexManifest {
            analysis_semantics: Some(open_kioku_core::AnalysisSemanticsState::current()),
            repository: Repository {
                id: RepositoryId::new("repo"),
                name: "repo".into(),
                root: PathBuf::from("."),
                branch: None,
                commit: None,
                indexed_at: Some(Utc::now()),
            },
            file_count: 0,
            symbol_count: 0,
            chunk_count: 0,
            indexed_at: Utc::now(),
            schema_version,
            index_mode: Default::default(),
            phase_reports: Vec::new(),
            // Written by a release that redacts, so partial updates are judged on the other
            // rules; `partial_updates_are_refused_over_an_index_written_before_redaction`
            // covers the absent count.
            quality: IndexQuality {
                redacted_files: Some(0),
                ..IndexQuality::default()
            },
            snapshot: None,
        }
    }

    fn file(id: &str, path: &str, hash: &str) -> File {
        File {
            id: FileId::new(id),
            repository_id: RepositoryId::new("repo"),
            path: PathBuf::from(path),
            language: Language::Rust,
            size_bytes: 10,
            content_hash: hash.into(),
            is_generated: false,
            is_vendor: false,
            generated_by: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GraphCounts {
    pub nodes: usize,
    pub edges: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GraphSchemaCounts {
    pub node_types: std::collections::BTreeMap<String, usize>,
    pub edge_types: std::collections::BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Default)]
pub struct TypeStats {
    pub count: usize,
    pub evidence_available: bool,
    pub freshness: Option<u64>,
}

/// One bounded read of a node's neighbourhood: see [`GraphStore::neighbor_window`].
#[derive(Debug, Clone, Default)]
pub struct NeighborWindow {
    /// The nodes at the ends of `edges`, ordered by id.
    pub nodes: Vec<GraphNode>,
    /// The edges kept, in [`sort_graph_edges_for_window`] order.
    pub edges: Vec<GraphEdge>,
    /// Every edge the window was taken from, including the ones the limit cut.
    pub total_edges: usize,
}

impl NeighborWindow {
    /// Keeps only the nodes an edge in `edges` reaches, so a caller never sees a node whose
    /// connecting edge the window cut.
    pub fn new(nodes: Vec<GraphNode>, edges: Vec<GraphEdge>, total_edges: usize) -> Self {
        let reached = edges
            .iter()
            .flat_map(|edge| [edge.from.0.as_str(), edge.to.0.as_str()])
            .collect::<BTreeSet<_>>();
        let mut nodes = nodes
            .into_iter()
            .filter(|node| reached.contains(node.id.0.as_str()))
            .collect::<Vec<_>>();
        nodes.sort_by(|left, right| left.id.0.cmp(&right.id.0));
        nodes.dedup_by(|left, right| left.id == right.id);
        Self {
            nodes,
            edges,
            total_edges,
        }
    }

    /// Incident edges the limit left out.
    pub fn omitted_edges(&self) -> usize {
        self.total_edges.saturating_sub(self.edges.len())
    }
}

/// How many edges of one type join one node, counted without reading them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EdgeCount {
    pub total: usize,
    /// Of those, the relationships proven by their typed proofs (effective authority
    /// `authoritative`). `None` when the store cannot tell without decoding them.
    pub proven: Option<usize>,
}

/// Edge counts by node id, then edge type; see [`GraphStore::edge_counts_for_nodes`].
pub type EdgeCountsByNode =
    std::collections::HashMap<String, std::collections::BTreeMap<GraphEdgeType, EdgeCount>>;

pub trait GraphStore: Send + Sync {
    fn replace_graph(&self, nodes: &[GraphNode], edges: &[GraphEdge]) -> Result<()>;
    fn node_by_id(&self, _id: &str) -> Result<Option<GraphNode>> {
        Err(OkError::Unsupported(
            "node_by_id is not implemented by this graph store".into(),
        ))
    }
    /// The first `limit` edges touching `node`, and the nodes at their ends. `DERIVED_FROM` is
    /// excluded: it is a sibling relation, not a dependency, and is read by type instead.
    ///
    /// The window keeps edges in [`sort_graph_edges_for_window`] order — authority, then
    /// confidence, then edge id — so a limit cuts the weakest edges, never a proven edge in
    /// favour of a heuristic one. Use [`GraphStore::neighbor_window`] to learn how many it cut.
    fn neighbors(&self, node: &str, limit: usize) -> Result<(Vec<GraphNode>, Vec<GraphEdge>)>;

    /// [`GraphStore::neighbors`] together with how many edges touch `node` in all, so a caller
    /// that reports a cap can say what the limit cut.
    ///
    /// The default reads the whole neighbourhood through `neighbors` and orders it itself; a
    /// store that can count without returning every edge should override it.
    fn neighbor_window(&self, node: &str, limit: usize) -> Result<NeighborWindow> {
        let (nodes, mut edges) = self.neighbors(node, usize::MAX)?;
        sort_graph_edges_for_window(&mut edges);
        let total_edges = edges.len();
        edges.truncate(limit);
        Ok(NeighborWindow::new(nodes, edges, total_edges))
    }

    /// The shortest forward route from `from` to `to`, of at most `max_depth` hops, or no edges.
    /// Among equally short routes, the one whose weakest hop contributes most to the route
    /// ([`open_kioku_core::strongest_shortest_route`]), so the route authority a surface reports
    /// is the strongest any shortest route supports. With no route, whether the walk stopped at
    /// `max_depth` with nodes left to expand ([`RouteSearch::stopped_at_hop_limit`]) rather than
    /// running out of nodes, so a caller can tell "too far to see" from "not connected".
    fn shortest_path(&self, from: &str, to: &str, max_depth: usize) -> Result<RouteSearch>;

    fn node_type_stats(&self) -> Result<std::collections::HashMap<String, TypeStats>> {
        Ok(std::collections::HashMap::new())
    }

    fn edge_type_stats(&self) -> Result<std::collections::HashMap<String, TypeStats>> {
        Ok(std::collections::HashMap::new())
    }

    fn nodes_by_type(
        &self,
        _node_type: GraphNodeType,
        _limit: usize,
        _offset: usize,
    ) -> Result<Vec<GraphNode>> {
        Err(OkError::Unsupported(
            "nodes_by_type is not implemented by this graph store".into(),
        ))
    }

    fn nodes_by_label(
        &self,
        _label: &str,
        _node_type: Option<GraphNodeType>,
        _limit: usize,
        _offset: usize,
    ) -> Result<Vec<GraphNode>> {
        Err(OkError::Unsupported(
            "nodes_by_label is not implemented by this graph store".into(),
        ))
    }

    fn all_graph_nodes(&self) -> Result<Vec<GraphNode>> {
        Err(OkError::Unsupported(
            "all_graph_nodes is not implemented by this graph store".into(),
        ))
    }

    /// Every edge of `edge_type` across the graph, paged by edge id. This is a scan primitive:
    /// its pages are not authority-ordered, so a caller that stops before the last page must
    /// report the scan as truncated rather than treat the edges it saw as the strongest.
    fn edges_by_type(
        &self,
        _edge_type: GraphEdgeType,
        _limit: usize,
        _offset: usize,
    ) -> Result<Vec<GraphEdge>> {
        Err(OkError::Unsupported(
            "edges_by_type is not implemented by this graph store".into(),
        ))
    }

    /// The `edge_type` edges ending at (or, with `outgoing`, starting from) `node_id`, paged by
    /// `limit` and `offset` over [`sort_graph_edges_for_window`] order, so the first page holds
    /// the node's strongest edges of that type.
    fn edges_by_type_for_node(
        &self,
        _edge_type: GraphEdgeType,
        _node_id: &str,
        _outgoing: bool,
        _limit: usize,
        _offset: usize,
    ) -> Result<Vec<GraphEdge>> {
        Err(OkError::Unsupported(
            "edges_by_type_for_node is not implemented by this graph store".into(),
        ))
    }

    /// Every edge of `edge_type` ending at (or, with `outgoing`, starting from) any of `node_ids`,
    /// in one read and without paging, so the caller bounds `node_ids`. A store that returns
    /// `Unsupported` leaves callers to page `edges_by_type_for_node` per node.
    ///
    /// In [`sort_graph_edges_for_window`] order, so a caller that truncates the result keeps the
    /// strongest edges, and the same ones across runs.
    fn edges_by_type_for_nodes(
        &self,
        _edge_type: GraphEdgeType,
        _node_ids: &[&str],
        _outgoing: bool,
    ) -> Result<Vec<GraphEdge>> {
        Err(OkError::Unsupported(
            "edges_by_type_for_nodes is not implemented by this graph store".into(),
        ))
    }

    /// How many edges of each of `edge_types` end at (or, with `outgoing`, start from) each of
    /// `node_ids`, counted without reading them: keyed by node id, then edge type, with a node or
    /// type that has no such edge left out. A caller that orders or bounds its reads by these
    /// counts can say exactly what it left unread. A store that returns `Unsupported` leaves a
    /// caller without counts, which must then treat every unread node as possibly connected.
    fn edge_counts_for_nodes(
        &self,
        _edge_types: &[GraphEdgeType],
        _node_ids: &[&str],
        _outgoing: bool,
    ) -> Result<EdgeCountsByNode> {
        Err(OkError::Unsupported(
            "edge_counts_for_nodes is not implemented by this graph store".into(),
        ))
    }

    fn graph_counts(&self) -> Result<GraphCounts> {
        Err(OkError::Unsupported(
            "graph_counts is not implemented by this graph store".into(),
        ))
    }

    fn graph_schema_counts(&self) -> Result<GraphSchemaCounts> {
        Err(OkError::Unsupported(
            "graph_schema_counts is not implemented by this graph store".into(),
        ))
    }

    /// Up to `limit` edges from `from` to `to`, in [`sort_graph_edges_for_window`] order.
    fn graph_edges_between(&self, _from: &str, _to: &str, _limit: usize) -> Result<Vec<GraphEdge>> {
        Err(OkError::Unsupported(
            "graph_edges_between is not implemented by this graph store".into(),
        ))
    }
}

pub trait HistoryStore: Send + Sync {
    fn put_history_snapshot(&self, snapshot: &HistorySnapshot) -> Result<()>;
    fn history_for_file(&self, path: &Path, limit: usize) -> Result<HistorySummary>;
    fn churn_for_file(&self, _path: &Path) -> Result<ChurnSummary> {
        Err(OkError::Unsupported(
            "file churn lookup is not implemented by this history store".into(),
        ))
    }
    fn churn_for_module(&self, _module: &Path) -> Result<ChurnSummary> {
        Err(OkError::Unsupported(
            "module churn lookup is not implemented by this history store".into(),
        ))
    }
    fn churn_for_symbol(&self, _symbol_id: &SymbolId) -> Result<ChurnSummary> {
        Err(OkError::Unsupported(
            "symbol churn lookup is not implemented by this history store".into(),
        ))
    }
    fn provenance_for_path(&self, _path: &Path, _limit: usize) -> Result<FileProvenance> {
        Err(OkError::Unsupported(
            "file provenance lookup is not implemented by this history store".into(),
        ))
    }
    fn provenance_for_symbol(
        &self,
        _symbol_id: &SymbolId,
        _limit: usize,
    ) -> Result<SymbolProvenance> {
        Err(OkError::Unsupported(
            "symbol provenance lookup is not implemented by this history store".into(),
        ))
    }
    fn similar_changes(
        &self,
        _query: &SimilarChangeQuery,
        _limit: usize,
    ) -> Result<SimilarChangeReport> {
        Err(OkError::Unsupported(
            "similar historical change lookup is not implemented by this history store".into(),
        ))
    }
    fn history_score_components(
        &self,
        query: &HistorySignalQuery,
        limit: usize,
    ) -> Result<HistorySignalSummary> {
        Ok(history_signal_summary(self, query, limit))
    }
    fn cochange_neighbors(&self, path: &Path, limit: usize) -> Result<Vec<GitCochangeEdge>>;
    fn recent_commits(&self, limit: usize) -> Result<Vec<GitCommitRecord>>;
}

fn history_signal_summary<T: HistoryStore + ?Sized>(
    store: &T,
    query: &HistorySignalQuery,
    limit: usize,
) -> HistorySignalSummary {
    let limit = limit.clamp(1, 25);
    let mut summary = HistorySignalSummary::empty(query.path.clone());
    summary.uncertainty.clear();

    match store.churn_for_file(&query.path) {
        Ok(churn) => add_churn_signal(&mut summary, &churn),
        Err(err) => summary
            .uncertainty
            .push(format!("history_churn unavailable: {err}")),
    }

    match store.history_for_file(&query.path, limit) {
        Ok(history) => add_history_summary_signals(&mut summary, &history),
        Err(err) => summary
            .uncertainty
            .push(format!("history summary unavailable: {err}")),
    }

    let similar_query = SimilarChangeQuery {
        task: query.task.clone(),
        paths: vec![query.path.clone()],
        symbols: query.symbols.clone(),
    };
    match store.similar_changes(&similar_query, 5.min(limit)) {
        Ok(report) => add_similar_change_signal(&mut summary, &report),
        Err(err) => summary
            .uncertainty
            .push(format!("similar_change_overlap unavailable: {err}")),
    }

    summary.evidence_refs.sort();
    summary.evidence_refs.dedup();
    sort_reasons_with_components(&mut summary);
    summary.uncertainty.sort();
    summary.uncertainty.dedup();
    if summary.components.is_empty() && summary.uncertainty.is_empty() {
        summary
            .uncertainty
            .push("no bounded history signals were available for this path".into());
    }
    summary
}

/// Each producer pushes one reason with each component, and consumers pair them by index, so
/// a component moves with its reason. Sorting the reasons alone gave the similar-change line
/// the co-change component's facts whenever the two counts sorted the other way round.
fn sort_reasons_with_components(summary: &mut HistorySignalSummary) {
    if summary.reasons.len() != summary.components.len() {
        summary.reasons.sort();
        summary.reasons.dedup();
        return;
    }
    let mut pairs = std::mem::take(&mut summary.reasons)
        .into_iter()
        .zip(std::mem::take(&mut summary.components))
        .collect::<Vec<_>>();
    pairs.sort_by(|left, right| left.0.cmp(&right.0));
    (summary.reasons, summary.components) = pairs.into_iter().unzip();
}

fn add_churn_signal(summary: &mut HistorySignalSummary, churn: &ChurnSummary) {
    if churn.stats.touch_count == 0 {
        summary.uncertainty.extend(churn.uncertainty.clone());
        return;
    }
    let contribution = if churn.stats.hotspot_score >= 3.0 {
        0.12
    } else if churn.stats.hotspot_score >= 1.5 {
        0.07
    } else {
        0.03
    };
    let evidence_id = format!("history-churn:{}", churn.key);
    summary.evidence_refs.push(evidence_id.clone());
    summary.reasons.push(format!(
        "history churn: hotspot {:.2} from {} touch(es)",
        churn.stats.hotspot_score, churn.stats.touch_count
    ));
    summary.components.push(ScoreComponent::adjustment(
        "history_churn",
        contribution,
        vec![evidence_id],
        "bounded churn/hotspot signal from persisted local git history",
    ));
    summary.uncertainty.extend(churn.uncertainty.clone());
}

fn add_history_summary_signals(summary: &mut HistorySignalSummary, history: &HistorySummary) {
    let author_count = history
        .recent_commits
        .iter()
        .map(|commit| owner_identity(&commit.author))
        .filter(|identity| !identity.is_empty())
        .collect::<BTreeSet<_>>()
        .len();
    let reviewer_count = history
        .reviewer_evidence
        .iter()
        .map(|reviewer| owner_identity(&reviewer.reviewer))
        .filter(|identity| !identity.is_empty())
        .collect::<BTreeSet<_>>()
        .len();
    summary.distinct_author_count = author_count;
    summary.reviewer_count = reviewer_count;

    if author_count > 0 {
        let contribution = if author_count >= 4 {
            0.12
        } else if author_count >= 2 {
            0.07
        } else if reviewer_count == 0 && !history.file_touches.is_empty() {
            0.04
        } else {
            0.0
        };
        if contribution > 0.0 {
            let evidence_ids = history
                .recent_commits
                .iter()
                .take(5)
                .map(|commit| format!("history-author:{}", commit.id.0))
                .collect::<Vec<_>>();
            summary.evidence_refs.extend(evidence_ids.clone());
            summary.reasons.push(format!(
                "ownership risk: {} distinct historical author(s), {} reviewer(s)",
                author_count, reviewer_count
            ));
            summary.components.push(ScoreComponent::adjustment(
                "ownership_risk",
                contribution,
                evidence_ids,
                "bounded ownership risk from dispersed local author history",
            ));
        }
    }

    if reviewer_count > 0 {
        let contribution = (0.04 + reviewer_count.min(3) as f32 * 0.02).min(0.10);
        let evidence_ids = history
            .reviewer_evidence
            .iter()
            .take(5)
            .map(|review| format!("history-reviewer:{}", review.id.0))
            .collect::<Vec<_>>();
        summary.evidence_refs.extend(evidence_ids.clone());
        summary.reasons.push(format!(
            "reviewer affinity: {} historical reviewer signal(s)",
            reviewer_count
        ));
        summary.components.push(ScoreComponent::adjustment(
            "reviewer_affinity",
            contribution,
            evidence_ids,
            "bounded reviewer affinity from local review and owner history",
        ));
    }

    if !history.cochange_neighbors.is_empty() {
        let contribution =
            (history.cochange_neighbors.iter().take(3).count() as f32 * 0.04).min(0.12);
        let evidence_ids = history
            .cochange_neighbors
            .iter()
            .take(5)
            .map(|edge| format!("history-cochange:{}", edge.id.0))
            .collect::<Vec<_>>();
        summary.evidence_refs.extend(evidence_ids.clone());
        summary.reasons.push(format!(
            "similar change overlap: {} persisted co-change neighbor(s)",
            history.cochange_neighbors.len()
        ));
        summary.components.push(ScoreComponent::adjustment(
            "similar_change_overlap",
            contribution,
            evidence_ids,
            "bounded co-change overlap from persisted local history",
        ));
    }

    summary.uncertainty.extend(history.uncertainty.clone());
    if history.truncated {
        summary
            .uncertainty
            .push("history signal inputs were truncated".into());
    }
}

fn add_similar_change_signal(summary: &mut HistorySignalSummary, report: &SimilarChangeReport) {
    summary.similar_change_count = report.hits.len();
    if let Some(top_hit) = report.hits.first() {
        let contribution = (top_hit.score.clamp(0.0, 1.0) * 0.18).max(0.05);
        let evidence_ids = report
            .hits
            .iter()
            .take(5)
            .map(|hit| format!("history-similar:{}", hit.change.commit.id.0))
            .collect::<Vec<_>>();
        summary.evidence_refs.extend(evidence_ids.clone());
        summary.reasons.push(format!(
            "similar change overlap: {} similar historical change(s), top `{}`",
            report.hits.len(),
            top_hit.change.commit.summary
        ));
        summary.components.push(ScoreComponent::adjustment(
            "similar_change_overlap",
            contribution.min(0.18),
            evidence_ids,
            "bounded similar-change overlap from persisted local history",
        ));
    }
    summary.uncertainty.extend(report.uncertainty.clone());
    if report.truncated {
        summary
            .uncertainty
            .push("similar change signal inputs were truncated".into());
    }
}

fn owner_identity(owner: &open_kioku_core::Owner) -> String {
    owner
        .email
        .as_deref()
        .filter(|email| !email.trim().is_empty())
        .unwrap_or(&owner.name)
        .trim()
        .to_ascii_lowercase()
}

/// The refusal every search surface (`ok search`, MCP `search_code`) gives a blank query.
pub const BLANK_SEARCH_QUERY_MESSAGE: &str = "search requires a non-empty query";

/// The query a search surface answers, trimmed. A blank query is refused as the caller's
/// input: an empty result for it would read as "nothing in the repository matches".
pub fn require_search_query(query: &str) -> Result<&str> {
    let query = query.trim();
    if query.is_empty() {
        return Err(OkError::InvalidInput(BLANK_SEARCH_QUERY_MESSAGE.into()));
    }
    Ok(query)
}

pub trait SearchIndex: Send + Sync {
    fn rebuild(&mut self, chunks: &[CodeChunk], files: &[File], symbols: &[Symbol]) -> Result<()>;
    fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchResult>>;
}

pub trait ImpactStore: Send + Sync {
    fn impact_for_file(&self, path: &Path) -> Result<ImpactReport>;
}

/// Combined store trait for types that implement both metadata and graph storage.
pub trait OkStore: MetadataStore + GraphStore {}
impl<T: MetadataStore + GraphStore> OkStore for T {}

#[cfg(test)]
mod document_change_tests {
    use super::changed_document_paths;
    use open_kioku_core::{DocumentSection, DocumentType, LineRange};
    use std::path::PathBuf;

    fn section(path: &str, hash: &str) -> DocumentSection {
        DocumentSection {
            path: PathBuf::from(path),
            heading_path: vec!["Guide".into()],
            line_range: LineRange { start: 1, end: 3 },
            content_hash: hash.into(),
            content: format!("content-{hash}"),
            document_type: DocumentType::Markdown,
        }
    }

    #[test]
    fn document_delta_reports_only_changed_added_and_deleted_paths() {
        let previous = vec![
            section("docs/stable.md", "same"),
            section("docs/changed.md", "old"),
            section("docs/deleted.md", "gone"),
        ];
        let next = vec![
            section("docs/stable.md", "same"),
            section("docs/changed.md", "new"),
            section("docs/added.md", "fresh"),
        ];
        let changed = changed_document_paths(&previous, &next);
        assert_eq!(
            changed,
            [
                PathBuf::from("docs/added.md"),
                PathBuf::from("docs/changed.md"),
                PathBuf::from("docs/deleted.md"),
            ]
            .into_iter()
            .collect()
        );
    }
}
