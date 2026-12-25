//! C# tests linked to a changed file through proven relationships.
//!
//! A C# test is linked to the file it validates only by an edge the relationship resolver proved
//! (effective authority `authoritative`, recomputed from the edge's typed proofs): a call from the
//! test into a member of the changed file, or a type use of one of its types (a parameter, local or
//! constructed value). A test whose body reaches the changed file only through a helper of test
//! code (a builder, an assertion helper, a fixture method) is linked through that helper, one hop,
//! when both edges are proven. Nothing else links: a class-level field, a heuristic name match or
//! a call through production code is not evidence that the test exercises the change, so such a
//! test keeps the name and path signals it had and is never raised above `Optional` by them.

use open_kioku_core::{
    identity, is_test_code_path, File, FileId, GraphEdge, GraphEdgeType, Language, LineRange,
    Symbol, TestTarget,
};
use open_kioku_errors::{OkError, Result};
use open_kioku_storage::{GraphStore, MetadataStore};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// Edge types from a test into the code it exercises.
const LINK_EDGE_TYPES: [GraphEdgeType; 2] = [GraphEdgeType::Calls, GraphEdgeType::UsesType];

/// Most inbound edges read per edge type for a store that cannot read many nodes at once.
const PER_NODE_EDGE_LIMIT: usize = 500;

/// Most proven edges whose source is resolved per hop, so a hub type cannot make one selection
/// read the whole graph. A link past it is left out, never guessed.
const SOURCE_LIMIT: usize = 2_000;

/// Runnable tests linked to one changed file, keyed by where the test is declared.
#[derive(Debug, Default)]
pub(crate) struct ProvenLinks {
    by_test: HashMap<TestKey, Vec<String>>,
    /// Files holding a linked test, so the selector reads their targets as candidates.
    pub(crate) files: BTreeSet<FileId>,
}

/// A test target is the symbol it was extracted from: same file, same range, same name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TestKey {
    file_id: FileId,
    range: Option<(u32, u32)>,
    name: String,
}

impl TestKey {
    fn of_test(test: &TestTarget) -> Self {
        Self {
            file_id: test.file_id.clone(),
            range: test.range.as_ref().map(range_key),
            name: test.name.clone(),
        }
    }

    fn of_symbol(symbol: &Symbol) -> Self {
        Self {
            file_id: symbol.file_id.clone(),
            range: symbol.range.as_ref().map(range_key),
            name: symbol.name.clone(),
        }
    }
}

fn range_key(range: &LineRange) -> (u32, u32) {
    (range.start, range.end)
}

impl ProvenLinks {
    /// The proven relationships that link `test` to the changed file, each as a sentence.
    pub(crate) fn evidence_for(&self, test: &TestTarget) -> Option<&[String]> {
        self.by_test.get(&TestKey::of_test(test)).map(Vec::as_slice)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.by_test.is_empty()
    }

    fn add(&mut self, key: TestKey, evidence: String) {
        self.files.insert(key.file_id.clone());
        let entry = self.by_test.entry(key).or_default();
        if !entry.contains(&evidence) {
            entry.push(evidence);
        }
    }
}

/// One proven edge into a node of interest, from a symbol the index holds.
struct ProvenSource {
    symbol: Symbol,
    edge_type: GraphEdgeType,
    /// The qualified name of the symbol the edge ends at.
    target: String,
}

/// The runnable C# tests linked to `changed` through proven calls and type uses.
///
/// Fails closed: with no graph store, a changed file that is not C#, or a graph the store
/// refuses to read (one awaiting `ok index`, or built under other analysis semantics), no test
/// is linked and selection keeps the signals it had before.
pub(crate) fn proven_links(
    store: &dyn MetadataStore,
    graph: Option<&dyn GraphStore>,
    changed: &File,
) -> Result<ProvenLinks> {
    let mut links = ProvenLinks::default();
    let Some(graph) = graph else {
        return Ok(links);
    };
    if changed.language != Language::CSharp {
        return Ok(links);
    }
    let targets = store
        .symbols_for_file(&changed.id)?
        .into_iter()
        .map(|symbol| {
            (
                identity::symbol_node_id(&symbol).0,
                symbol.qualified_name.clone(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    if targets.is_empty() {
        return Ok(links);
    }
    let Some(sources) = proven_sources(store, graph, &targets, &LINK_EDGE_TYPES)? else {
        return Ok(links);
    };

    let tests = tests_of(store, sources.iter().map(|source| &source.symbol.file_id))?;
    let mut files = HashMap::<FileId, Option<File>>::new();
    let mut file_of = |file_id: &FileId| -> Result<Option<File>> {
        if let Some(file) = files.get(file_id) {
            return Ok(file.clone());
        }
        let file = store.file_by_id(file_id)?;
        files.insert(file_id.clone(), file.clone());
        Ok(file)
    };

    // Helpers of test code the change is reached through, by node id, with what they reach.
    let mut helpers = BTreeMap::<String, (String, Vec<String>)>::new();
    for source in sources {
        if source.symbol.file_id == changed.id || source.symbol.language != Language::CSharp {
            continue;
        }
        let key = TestKey::of_symbol(&source.symbol);
        match tests.get(&key) {
            Some(test) if test.counts_as_validation_evidence() => {
                links.add(key, direct_evidence(&source));
            }
            // A skipped test or a never-run method validates nothing, and a test helper's own
            // target is withheld; a helper is followed one hop to the tests calling it.
            Some(test) if test.validation_exclusion().is_some() && !is_helper(test) => {}
            _ => {
                let in_test_code = file_of(&source.symbol.file_id)?
                    .is_some_and(|file| is_test_code_path(&file.path.to_string_lossy()));
                if !in_test_code {
                    continue;
                }
                let entry = helpers
                    .entry(identity::symbol_node_id(&source.symbol).0)
                    .or_insert_with(|| (source.symbol.qualified_name.clone(), Vec::new()));
                if !entry.1.contains(&source.target) {
                    entry.1.push(source.target.clone());
                }
            }
        }
    }
    if helpers.is_empty() {
        return Ok(links);
    }
    let helper_names = helpers
        .iter()
        .map(|(node, (name, _))| (node.clone(), name.clone()))
        .collect::<BTreeMap<_, _>>();
    let Some(callers) = proven_sources(store, graph, &helper_names, &[GraphEdgeType::Calls])?
    else {
        return Ok(links);
    };
    // Overloads share a qualified name, so what each reaches is merged under it.
    let mut reached_by_helper = BTreeMap::<String, Vec<String>>::new();
    for (name, reached) in helpers.into_values() {
        let entry = reached_by_helper.entry(name).or_default();
        for target in reached {
            if !entry.contains(&target) {
                entry.push(target);
            }
        }
    }
    let caller_tests = tests_of(store, callers.iter().map(|caller| &caller.symbol.file_id))?;
    for caller in callers {
        if caller.symbol.language != Language::CSharp {
            continue;
        }
        let key = TestKey::of_symbol(&caller.symbol);
        let Some(test) = caller_tests.get(&key) else {
            continue;
        };
        if !test.counts_as_validation_evidence() {
            continue;
        }
        let reached = reached_by_helper
            .get(&caller.target)
            .map(|targets| {
                targets
                    .iter()
                    .map(|target| short_name(target))
                    .collect::<Vec<_>>()
                    .join("`, `")
            })
            .unwrap_or_default();
        links.add(
            key,
            format!(
                "proven call into test helper `{}`, which has a proven call or type use of `{reached}`",
                short_name(&caller.target)
            ),
        );
    }
    Ok(links)
}

/// The test targets of `files`, read once, by the symbol each was extracted from.
fn tests_of<'f>(
    store: &dyn MetadataStore,
    files: impl Iterator<Item = &'f FileId>,
) -> Result<HashMap<TestKey, TestTarget>> {
    let files = files.cloned().collect::<BTreeSet<_>>();
    if files.is_empty() {
        return Ok(HashMap::new());
    }
    Ok(store
        .tests_for_files(&files.into_iter().collect::<Vec<_>>())?
        .into_iter()
        .map(|test| (TestKey::of_test(&test), test))
        .collect())
}

fn is_helper(test: &TestTarget) -> bool {
    test.origin == open_kioku_core::TestTargetOrigin::TestFileHelper
}

fn direct_evidence(source: &ProvenSource) -> String {
    let relation = match source.edge_type {
        GraphEdgeType::UsesType => "type use of",
        _ => "call into",
    };
    format!("proven {relation} `{}`", short_name(&source.target))
}

/// `Acme::Ledger::Entry::Post` as `Entry::Post`: enough to find it in the changed file.
fn short_name(qualified: &str) -> String {
    let parts = qualified.split("::").collect::<Vec<_>>();
    parts[parts.len().saturating_sub(2)..].join("::")
}

/// The symbols with a proven edge of one of `edge_types` into one of `targets` (node id to
/// qualified name), or `None` when the store refuses the read. Each source carries the qualified
/// name of the target it reaches.
fn proven_sources(
    store: &dyn MetadataStore,
    graph: &dyn GraphStore,
    targets: &BTreeMap<String, String>,
    edge_types: &[GraphEdgeType],
) -> Result<Option<Vec<ProvenSource>>> {
    let node_ids = targets.keys().map(String::as_str).collect::<Vec<_>>();
    let mut edges = Vec::<GraphEdge>::new();
    for edge_type in edge_types {
        match inbound_edges(graph, edge_type.clone(), &node_ids) {
            Ok(batch) => edges.extend(batch),
            // Selection never guesses from a graph it cannot read: it links nothing.
            Err(_) => return Ok(None),
        }
    }
    let mut proven = edges
        .into_iter()
        .filter(|edge| targets.contains_key(&edge.to.0) && edge.is_authoritative_relationship())
        .collect::<Vec<_>>();
    proven.sort_by(|left, right| {
        (&left.from.0, &left.to.0, &left.id.0).cmp(&(&right.from.0, &right.to.0, &right.id.0))
    });
    proven.truncate(SOURCE_LIMIT);

    let mut symbols = HashMap::<String, Option<Symbol>>::new();
    let mut sources = Vec::new();
    for edge in proven {
        let symbol = match symbols.get(&edge.from.0) {
            Some(symbol) => symbol.clone(),
            None => {
                let symbol = source_symbol(store, graph, &edge.from.0)?;
                symbols.insert(edge.from.0.clone(), symbol.clone());
                symbol
            }
        };
        let Some(symbol) = symbol else {
            continue;
        };
        sources.push(ProvenSource {
            symbol,
            edge_type: edge.edge_type.clone(),
            target: targets[&edge.to.0].clone(),
        });
    }
    Ok(Some(sources))
}

fn inbound_edges(
    graph: &dyn GraphStore,
    edge_type: GraphEdgeType,
    node_ids: &[&str],
) -> Result<Vec<GraphEdge>> {
    match graph.edges_by_type_for_nodes(edge_type.clone(), node_ids, false) {
        Err(OkError::Unsupported(_)) => {
            let mut edges = Vec::new();
            for node_id in node_ids {
                edges.extend(graph.edges_by_type_for_node(
                    edge_type.clone(),
                    node_id,
                    false,
                    PER_NODE_EDGE_LIMIT,
                    0,
                )?);
            }
            Ok(edges)
        }
        other => other,
    }
}

/// The symbol a graph node stands for, when it is a symbol the index holds.
fn source_symbol(
    store: &dyn MetadataStore,
    graph: &dyn GraphStore,
    node_id: &str,
) -> Result<Option<Symbol>> {
    if !node_id.starts_with("symbol:") {
        return Ok(None);
    }
    let symbol_id = match graph.node_by_id(node_id) {
        Ok(Some(node)) => node.symbol_id,
        Ok(None) | Err(OkError::Unsupported(_)) => None,
        Err(err) => return Err(err),
    };
    match symbol_id {
        Some(symbol_id) => store.symbol_by_id(&symbol_id),
        None => Ok(None),
    }
}
