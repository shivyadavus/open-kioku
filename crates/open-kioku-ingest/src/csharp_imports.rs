//! C# `using` directives, placed through the C# name lookup over the .NET project model (#681).
//!
//! A `using` directive names a namespace, and a namespace is no file: `Acme.Ledger` may be
//! declared by any file of any project. The files a directive leads to are therefore those that
//! declare the types the importing file names through it, which only C#'s own name lookup can
//! tell ([`open_kioku_resolution::csharp_names`]). For each type name the parser read, this asks
//! that lookup where the name leads, and records:
//!
//! - an `IMPORTS` fact from the importing file to each file declaring a type it names through a
//!   directive, every part of a `partial` type included, at the directive's line (or, for a
//!   directive written elsewhere, a project file's or another file's `global using`, where the
//!   name is first written). It is high confidence, which the graph proves as an import binding,
//!   only where some name reaching it stands where only a type can and the lookup records no
//!   doubt for it. A name written only as a member-access receiver (`Rules.Apply()`) may be a
//!   member inherited from a base type outside the repository, so it proves no edge.
//! - an ambiguous `IMPORTS` fact per candidate namespace, and no edge, when the namespaces a
//!   level imports declare the name twice;
//! - the type an alias or `using static` directive names, as an edge of the directive itself;
//! - for a directive naming a namespace no project of the repository declares, a `DEPENDS_ON`
//!   fact (`System.*` as the standard library, anything else as a package). One only projects
//!   the importer cannot name declare is a possible package dependency where the importer's
//!   project references a package, and unresolved where it references none. A directive opening
//!   a namespace the repository declares is no package dependency: its edge is the namespace's.
//!
//! The import resolutions this adds name no target, so the symbol registry never matches a name
//! through them: a `using` makes types nameable, which the lookup alone places.

use crate::resolver::{analysis_fact_for_import_resolution, ResolverReport};
use open_kioku_core::csharp::{CSharpFileFacts, CSharpNameContext, CSharpUsingKind};
use open_kioku_core::{
    identity, AnalysisFact, Confidence, EvidenceSourceType, File, FileId, GraphEdgeType,
    GraphNodeType, Import, ImportResolution, Language, LineRange, QualityNote, QualityNoteKind,
    ResolutionStatus,
};
use open_kioku_resolution::csharp_names::{
    csharp_directive_place, csharp_use_answer, parts_of_one_type, CSharpDirectivePlace,
    CSharpTypeAnswer, CSharpVia, CSharpViaPlace,
};
use open_kioku_resolution::{InheritanceIndex, ScopeIndex, SymbolIndex};
use open_kioku_semantic_model::SemanticRepository;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Prefix of every fact this pass writes, shared with the generic import resolver: the graph
/// proves a high-confidence file `IMPORTS` fact of either as an import binding.
const SOURCE_PREFIX: &str = "open-kioku-import-resolver/";

const RECEIVER: &str = "every name reaching it is a member-access receiver, which a member inherited from a base type outside the repository would take";

/// Places the `using` directives and type names of every C# file of `files`. `facts` holds each
/// C# file's parsed name facts; `imports` the stored import rows, which the resolutions name.
pub(crate) fn resolve_csharp_imports(
    files: &[File],
    imports: &[Import],
    facts: &HashMap<FileId, CSharpFileFacts>,
    repository: &SemanticRepository,
    symbols: &SymbolIndex,
    scopes: &ScopeIndex,
    inheritance: &InheritanceIndex,
) -> ResolverReport {
    let mut report = ResolverReport::default();
    let files_by_id = files
        .iter()
        .map(|file| (&file.id, file))
        .collect::<HashMap<_, _>>();
    let rows = imports
        .iter()
        .filter_map(|import| Some(((&import.file_id, import.range.as_ref()?.start), import)))
        .collect::<HashMap<_, _>>();
    for file in files
        .iter()
        .filter(|file| file.language == Language::CSharp)
    {
        let Some(file_facts) = facts.get(&file.id) else {
            continue;
        };
        let mut run = FileRun::default();
        run.read_uses(file, file_facts, repository, symbols, scopes, inheritance);
        run.read_directives(file, file_facts, repository, symbols);
        run.write(file, file_facts, &files_by_id, &rows, &mut report);
    }
    report.analysis_facts.sort_by(|a, b| a.id.cmp(&b.id));
    report.analysis_facts.dedup_by(|a, b| a.id == b.id);
    report.quality_notes.sort();
    report.quality_notes.dedup();
    report
}

/// What one file's lookups add up to.
#[derive(Debug, Default)]
struct FileRun {
    /// Each file reached through a directive, with the best evidence for it.
    edges: BTreeMap<FileId, Edge>,
    ambiguous: BTreeMap<(String, u32), Vec<(String, u32)>>,
    /// The file's own directives, placed, by line.
    directives: BTreeMap<u32, CSharpDirectivePlace>,
}

#[derive(Debug, Clone)]
struct Edge {
    line: u32,
    strategy: &'static str,
    /// Some use reaching it stands where only a type can and no doubt holds for it.
    proven: bool,
    /// Every use reaching it is a member-access receiver.
    receivers_only: bool,
    /// Why the uses in type positions reaching it prove nothing, when none does.
    doubts: BTreeSet<String>,
    names: BTreeSet<String>,
    via: String,
}

/// One way a name or directive reaches a file.
struct Reach<'r> {
    line: u32,
    strategy: &'static str,
    typed: bool,
    doubt: Option<String>,
    name: &'r str,
    via: String,
}

impl FileRun {
    fn read_uses(
        &mut self,
        file: &File,
        facts: &CSharpFileFacts,
        repository: &SemanticRepository,
        symbols: &SymbolIndex,
        scopes: &ScopeIndex,
        inheritance: &InheritanceIndex,
    ) {
        let type_parameters = facts
            .type_parameters
            .iter()
            .map(String::as_str)
            .collect::<HashSet<_>>();
        let variables = facts
            .variables
            .iter()
            .map(String::as_str)
            .collect::<HashSet<_>>();
        for use_ in &facts.uses {
            let name = use_.name.as_str();
            // A name spelled like a type parameter may be that parameter, and a receiver spelled
            // like a variable that variable: neither names a type for certain.
            if type_parameters.contains(name)
                || (use_.context == CSharpNameContext::Receiver && variables.contains(name))
            {
                continue;
            }
            let answer = |name: &str| {
                csharp_use_answer(
                    repository,
                    symbols,
                    scopes,
                    inheritance,
                    &file.id,
                    &use_.scope_id,
                    name,
                    use_.arity,
                )
            };
            let mut found = answer(name);
            if use_.context == CSharpNameContext::Attribute && !name.ends_with("Attribute") {
                // `[Audited]` names `Audited` or `AuditedAttribute`; both is ambiguous.
                let suffixed = answer(&format!("{name}Attribute"));
                found = match (found.targets.is_empty(), suffixed.targets.is_empty()) {
                    (true, _) => suffixed,
                    (false, true) => {
                        if suffixed.open {
                            let doubt = format!(
                                "a namespace from outside the repository may declare `{name}Attribute`, which an attribute `[{name}]` names as well"
                            );
                            found.doubt = Some(match found.doubt {
                                Some(known) => format!("{known}; {doubt}"),
                                None => doubt,
                            });
                        }
                        found
                    }
                    (false, false) => {
                        let mut both = found;
                        both.targets.extend(suffixed.targets);
                        both.via.extend(suffixed.via);
                        both.doubt = Some(format!(
                            "both `{name}` and `{name}Attribute` answer the attribute `[{name}]`"
                        ));
                        both
                    }
                };
            }
            self.add_answer(
                use_.line,
                use_.context,
                use_.conditional,
                name,
                &found,
                symbols,
            );
        }
    }

    fn add_answer(
        &mut self,
        use_line: u32,
        context: CSharpNameContext,
        conditional: bool,
        name: &str,
        answer: &CSharpTypeAnswer,
        symbols: &SymbolIndex,
    ) {
        if answer.via.is_empty() {
            return;
        }
        let targets = answer
            .targets
            .iter()
            .map(|(target, _)| target.clone())
            .collect::<Vec<_>>();
        if !parts_of_one_type(symbols, &targets) {
            for (target, via) in &answer.via {
                let Some(symbol) = symbols.get(target) else {
                    continue;
                };
                let namespace = symbol
                    .qualified_name
                    .rsplit_once("::")
                    .map(|(namespace, _)| namespace.replace("::", "."))
                    .unwrap_or_default();
                let line = via_line(via, use_line);
                let entry = self
                    .ambiguous
                    .entry((name.to_string(), use_line))
                    .or_default();
                if !entry.contains(&(namespace.clone(), line)) {
                    entry.push((namespace, line));
                }
            }
            return;
        }
        let mut doubt = answer.doubt.clone();
        if conditional {
            let reason = "the name is written under `#if`".to_string();
            doubt = Some(match doubt {
                Some(known) => format!("{known}; {reason}"),
                None => reason,
            });
        }
        for (target, via) in &answer.via {
            let Some(symbol) = symbols.get(target) else {
                continue;
            };
            self.add_edge(
                &symbol.file_id,
                Reach {
                    line: via_line(via, use_line),
                    strategy: via_strategy(via),
                    typed: context != CSharpNameContext::Receiver,
                    doubt: doubt.clone(),
                    name,
                    via: via.describe(),
                },
            );
        }
    }

    /// Places the file's own directives, and records the type an alias or `using static` names
    /// as an edge of the directive.
    fn read_directives(
        &mut self,
        file: &File,
        facts: &CSharpFileFacts,
        repository: &SemanticRepository,
        symbols: &SymbolIndex,
    ) {
        for using in &facts.usings {
            let place = csharp_directive_place(repository, symbols, &file.id, using);
            if let CSharpDirectivePlace::Repository { types, doubt } = &place {
                if using.kind != CSharpUsingKind::Namespace
                    && !types.is_empty()
                    && parts_of_one_type(symbols, types)
                {
                    let via = CSharpVia::of(using, None, &file.id);
                    let name = using.alias.as_deref().unwrap_or(&using.target);
                    for symbol in types.iter().filter_map(|id| symbols.get(id)) {
                        self.add_edge(
                            &symbol.file_id,
                            Reach {
                                line: using.line,
                                strategy: via_strategy(&via),
                                typed: true,
                                doubt: doubt.clone(),
                                name,
                                via: via.describe(),
                            },
                        );
                    }
                }
            }
            self.directives.entry(using.line).or_insert(place);
        }
    }

    fn add_edge(&mut self, target: &FileId, reach: Reach<'_>) {
        let edge = self.edges.entry(target.clone()).or_insert_with(|| Edge {
            line: reach.line,
            strategy: reach.strategy,
            proven: false,
            receivers_only: true,
            doubts: BTreeSet::new(),
            names: BTreeSet::new(),
            via: reach.via.clone(),
        });
        // The earliest line is where the edge is recorded; a proving use anywhere proves it.
        if reach.line < edge.line {
            edge.line = reach.line;
            edge.strategy = reach.strategy;
            edge.via = reach.via;
        }
        edge.receivers_only &= !reach.typed;
        if reach.typed {
            match reach.doubt {
                None => edge.proven = true,
                Some(doubt) => {
                    edge.doubts.insert(doubt);
                }
            }
        }
        edge.names.insert(reach.name.to_string());
    }

    fn write(
        self,
        file: &File,
        facts: &CSharpFileFacts,
        files: &HashMap<&FileId, &File>,
        rows: &HashMap<(&FileId, u32), &Import>,
        report: &mut ResolverReport,
    ) {
        let path = file.path.display().to_string();
        for (target, edge) in &self.edges {
            if target == &file.id {
                continue;
            }
            let Some(target_file) = files.get(target) else {
                continue;
            };
            let Ok(target_path) = identity::normalize_repo_path(&target_file.path) else {
                continue;
            };
            let mut reasons = Vec::new();
            if edge.receivers_only {
                reasons.push(RECEIVER.to_string());
            } else if !edge.proven {
                reasons.extend(edge.doubts.iter().cloned());
            }
            let proven = reasons.is_empty();
            let names = edge.names.iter().cloned().collect::<Vec<_>>().join(", ");
            let mut message = format!(
                "{path} names {names} through {}, declared in {}",
                edge.via,
                target_file.path.display()
            );
            if !proven {
                message.push_str("; unproven: ");
                message.push_str(&reasons.join("; "));
            }
            report.analysis_facts.push(AnalysisFact {
                id: identity::stable_hash(&format!(
                    "csharp-import:{path}:{}:{target_path}",
                    edge.strategy
                )),
                file_id: file.id.clone(),
                symbol_id: None,
                target: target_path,
                target_kind: GraphNodeType::File,
                target_symbol_id: None,
                ambiguity: Vec::new(),
                edge_type: GraphEdgeType::Imports,
                range: Some(LineRange::single(edge.line)),
                confidence: if proven {
                    Confidence::High
                } else {
                    Confidence::Medium
                },
                source: format!("{SOURCE_PREFIX}{}", edge.strategy).into(),
                source_type: EvidenceSourceType::StaticAnalysis,
                message: message.into(),
            });
        }
        for ((name, use_line), candidates) in &self.ambiguous {
            let described = candidates
                .iter()
                .map(|(namespace, _)| match namespace.as_str() {
                    "" => name.clone(),
                    namespace => format!("{namespace}.{name}"),
                })
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>();
            for (namespace, line) in candidates {
                report.analysis_facts.push(AnalysisFact {
                    id: identity::stable_hash(&format!(
                        "csharp-import-ambiguous:{path}:{line}:{namespace}:{name}"
                    )),
                    file_id: file.id.clone(),
                    symbol_id: None,
                    target: namespace.clone(),
                    target_kind: GraphNodeType::Module,
                    target_symbol_id: None,
                    ambiguity: described.clone(),
                    edge_type: GraphEdgeType::Imports,
                    range: Some(LineRange::single(*line)),
                    confidence: Confidence::Low,
                    source: format!("{SOURCE_PREFIX}csharp-ambiguous").into(),
                    source_type: EvidenceSourceType::StaticAnalysis,
                    message: format!(
                        "{path} names `{name}` on line {use_line}, which more than one type it can name declares; no edge emitted: {}",
                        described.join(" and ")
                    )
                    .into(),
                });
            }
        }
        for using in &facts.usings {
            let Some(place) = self.directives.get(&using.line) else {
                continue;
            };
            let written = match &using.extern_alias {
                Some(alias) => format!("{alias}::{}", using.target),
                None => using.target.clone(),
            };
            let (status, confidence, strategy, caveats) = match place {
                // Its edges are those above, one per file declaring a type the file names
                // through it, and the syntactic edge to the namespace.
                CSharpDirectivePlace::Repository { .. } => (
                    ResolutionStatus::Resolved,
                    Confidence::High,
                    "csharp-namespace",
                    Vec::new(),
                ),
                CSharpDirectivePlace::Outside
                    if written.split('.').next() == Some("System") =>
                {
                    (
                        ResolutionStatus::Builtin,
                        Confidence::High,
                        "csharp-standard-library",
                        Vec::new(),
                    )
                }
                CSharpDirectivePlace::Outside => (
                    ResolutionStatus::ExternalPackage,
                    Confidence::Medium,
                    "csharp-external-namespace",
                    Vec::new(),
                ),
                // A package the project references may declare the namespace as well.
                CSharpDirectivePlace::Hidden { package: true } => (
                    ResolutionStatus::ExternalPackage,
                    Confidence::Medium,
                    "csharp-external-namespace",
                    vec![format!(
                        "`{}` is declared in the repository only where the file's project cannot name it; a package the project references may declare it",
                        using.target
                    )],
                ),
                CSharpDirectivePlace::Hidden { package: false } => (
                    ResolutionStatus::Unresolved,
                    Confidence::Low,
                    "csharp-namespace-not-referenced",
                    vec![format!(
                        "`{}` is declared in the repository only where the file's project cannot name it",
                        using.target
                    )],
                ),
            };
            let import = rows
                .get(&(&file.id, using.line))
                .map(|import| (*import).clone())
                .unwrap_or_else(|| Import {
                    file_id: file.id.clone(),
                    imported: written.clone(),
                    range: Some(LineRange::single(using.line)),
                    confidence: Confidence::High,
                });
            let resolution = ImportResolution {
                import,
                status,
                target_file: None,
                target_symbol: None,
                confidence,
                strategy: strategy.into(),
                caveats,
            };
            if !matches!(place, CSharpDirectivePlace::Repository { .. }) {
                if let Some(fact) = analysis_fact_for_import_resolution(file, &resolution) {
                    report.analysis_facts.push(fact);
                }
                if !resolution.caveats.is_empty() {
                    report.quality_notes.push(QualityNote::new(
                        QualityNoteKind::ImportResolverCaveat,
                        format!(
                            "import resolver caveat in {path} for `{written}`: {}",
                            resolution.caveats.join("; ")
                        ),
                    ));
                }
            }
            report.resolutions.push(resolution);
        }
    }
}

/// The line of the importing file an edge through `via` is recorded on: the directive's, or
/// where the name is written when the directive is another file's or a project file's.
fn via_line(via: &CSharpVia, use_line: u32) -> u32 {
    match via.place {
        CSharpViaPlace::Line(line) => line,
        CSharpViaPlace::GlobalIn(..) | CSharpViaPlace::ProjectFile => use_line,
    }
}

fn via_strategy(via: &CSharpVia) -> &'static str {
    match (&via.place, via.kind) {
        (CSharpViaPlace::Line(_), CSharpUsingKind::Namespace) => "csharp-namespace-using",
        (CSharpViaPlace::Line(_), CSharpUsingKind::Static) => "csharp-static-using",
        (CSharpViaPlace::Line(_), CSharpUsingKind::Alias) => "csharp-alias-using",
        (CSharpViaPlace::GlobalIn(..), _) => "csharp-global-using",
        (CSharpViaPlace::ProjectFile, _) => "csharp-project-using",
    }
}
