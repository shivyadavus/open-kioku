fn is_live_relationship_observation_path(path: &Path) -> bool {
    path == Path::new("@live")
}

fn produce_live_relationship_observations(
    corpus: &RelationshipBenchCorpus,
) -> anyhow::Result<RelationshipBenchObservationSet> {
    validate_live_relationship_scenario_coverage(corpus)?;
    let mut cases = corpus.cases.iter().collect::<Vec<_>>();
    cases.sort_by(|left, right| left.id.cmp(&right.id));
    let mut observations = Vec::with_capacity(cases.len());
    for case in cases {
        observations.push(produce_live_relationship_case(case)?);
    }
    Ok(RelationshipBenchObservationSet {
        metadata: live_relationship_run_metadata(corpus)?,
        observations,
    })
}

fn validate_live_relationship_scenario_coverage(
    corpus: &RelationshipBenchCorpus,
) -> anyhow::Result<()> {
    if corpus.status != RelationshipBenchCorpusStatus::Frozen {
        return Ok(());
    }
    const REQUIRED: [&str; 16] = [
        "same_simple_name",
        "unrelated_receiver",
        "alias_import",
        "nested_shadowing",
        "test_prod_collision",
        "constructor_function_collision",
        "static_instance_collision",
        "unknown_receiver",
        "dynamic_dispatch",
        "overload_ambiguity",
        "inheritance_collision",
        "local_import_shadowing",
        "multiple_exact_sites",
        "unresolved_external",
        "skipped_path",
        "malformed_partial",
    ];
    let scenarios = corpus
        .cases
        .iter()
        .map(|case| case.scenario.as_str())
        .collect::<BTreeSet<_>>();
    let missing = REQUIRED
        .iter()
        .copied()
        .filter(|scenario| !scenarios.contains(scenario))
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        anyhow::bail!(
            "frozen relationship corpus is missing required adversarial scenario families: {}",
            missing.join(", ")
        );
    }
    Ok(())
}

fn live_relationship_run_metadata(
    _corpus: &RelationshipBenchCorpus,
) -> anyhow::Result<RelationshipBenchRunMetadata> {
    let git_commit = ProcessCommand::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var("GITHUB_SHA").ok());
    let semantics_fingerprint = open_kioku_core::AnalysisSemanticsState::current().fingerprint;
    let adapter_versions = ["rust", "typescript", "javascript", "python", "java", "go", "csharp"]
        .into_iter()
        .map(|language| {
            (
                language.to_string(),
                format!("open-kioku-tree-sitter@{}", env!("CARGO_PKG_VERSION")),
            )
        })
        .collect();
    Ok(RelationshipBenchRunMetadata {
        generated_at: None,
        git_commit,
        analysis_semantics_fingerprint: Some(semantics_fingerprint),
        adapter_versions,
        proof_policy_version: Some("ri3-proof-policy-v1".into()),
        index_mode: Some("full".into()),
        index_config: BTreeMap::from([
            ("resolution_mode".into(), serde_json::json!("shadow")),
            ("semantic".into(), serde_json::json!(false)),
            ("history".into(), serde_json::json!(false)),
            (
                "reference_exact_occurrence_source".into(),
                serde_json::json!("deterministic SCIP-equivalent fixture injection after parser symbolization"),
            ),
        ]),
    })
}

fn produce_live_relationship_case(
    case: &RelationshipBenchCase,
) -> anyhow::Result<RelationshipBenchObservation> {
    let root = live_case_root(&case.id);
    if root.exists() {
        fs::remove_dir_all(&root)?;
    }
    fs::create_dir_all(&root)?;
    let result = (|| -> anyhow::Result<RelationshipBenchObservation> {
        write_live_relationship_fixture(case, &root)?;
        OkConfig::write_default(root.join("ok.toml"))?;
        let mut config = OkConfig::load_from_repo(&root)?;
        config.index.resolution_mode = open_kioku_config::ResolutionMode::Shadow;
        config.scip.enabled = false;
        config.history.enabled = false;
        config.semantic.enabled = false;
        let mut snapshot = Indexer::default().index_repo_with_mode(&root, &config, IndexMode::Full)?;
        if case.relationship == GraphEdgeType::Calls {
            if let Some((_, (fixture, _))) = scoped_import_call_fixture(&case.scenario) {
                require_fixture_source_files_indexed(case, &fixture, &snapshot)?;
            }
        }
        if case.relationship == GraphEdgeType::Imports {
            let fixture = if case.language == RelationshipBenchLanguage::CSharp {
                csharp_import_edge_fixture(&case.scenario)
            } else {
                rust_import_edge_fixture(&case.scenario)
            };
            if let Some(fixture) = fixture {
                require_fixture_source_files_indexed(case, &fixture, &snapshot)?;
            }
        }
        inject_reference_fixture_occurrence(case, &mut snapshot)?;
        if case.scenario == "metamorphic_b" {
            // Exercise order independence after parsing/indexing: graph construction and proof
            // normalization must not depend on discovery/insertion order of persisted evidence.
            snapshot.files.reverse();
            snapshot.symbols.reverse();
            snapshot.chunks.reverse();
            snapshot.occurrences.reverse();
            snapshot.imports.reverse();
            snapshot.analysis_facts.reverse();
            snapshot.resolved_relationships.reverse();
        }
        let graph = InMemoryGraph::from_index_with_resolved_relationships(
            &snapshot.files,
            &snapshot.symbols,
            &snapshot.chunks,
            &snapshot.occurrences,
            &snapshot.imports,
            &snapshot.analysis_facts,
            &snapshot.resolved_relationships,
        );
        let source_node = resolve_live_endpoint(case, &case.source, &snapshot, &graph)?;
        let expected_target_node = case
            .expected_target
            .as_ref()
            .map(|target| resolve_live_endpoint(case, target, &snapshot, &graph))
            .transpose()?;
        let mut relationships = graph
            .edges
            .iter()
            .filter(|edge| edge.edge_type == case.relationship && edge.from == source_node)
            .map(|edge| {
                observed_relationship_from_graph_edge(case, edge, expected_target_node.as_ref(), &graph)
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        normalize_observed_relationships(&mut relationships);
        if case.scenario == "multiple_exact_sites"
            && case.expected_outcome == RelationshipBenchExpectedOutcome::MustEmit
        {
            let distinct_sites = relationships
                .iter()
                .filter(|relationship| {
                    relationship.authority
                        == open_kioku_core::RelationshipAuthority::Authoritative
                })
                .flat_map(|relationship| relationship.source_ranges.iter())
                .map(|range| {
                    (
                        range.start_line,
                        range.start_column,
                        range.end_line,
                        range.end_column,
                    )
                })
                .collect::<BTreeSet<_>>();
            if distinct_sites.len() < 2 {
                anyhow::bail!(
                    "case {} expected at least two exact reference sites, observed {}",
                    case.id,
                    distinct_sites.len()
                );
            }
        }
        let authoritative = relationships
            .iter()
            .filter(|relationship| {
                relationship.authority == open_kioku_core::RelationshipAuthority::Authoritative
            })
            .collect::<Vec<_>>();
        let outcome = if authoritative.is_empty() {
            if case.expected_outcome
                == RelationshipBenchExpectedOutcome::AmbiguousNoAuthoritativeEdge
            {
                RelationshipBenchObservedOutcome::Ambiguous
            } else {
                RelationshipBenchObservedOutcome::Unresolved
            }
        } else {
            RelationshipBenchObservedOutcome::Proven
        };
        let candidate_count = relationships
            .iter()
            .flat_map(|relationship| relationship_candidate_counts(relationship, &graph, &source_node))
            .max();
        Ok(RelationshipBenchObservation {
            case_id: case.id.clone(),
            outcome,
            candidate_count,
            relationships,
        })
    })();
    let _ = fs::remove_dir_all(&root);
    result
}

fn live_case_root(case_id: &str) -> PathBuf {
    let digest = format!("{:x}", Sha256::digest(case_id.as_bytes()));
    std::env::temp_dir().join(format!(
        "open-kioku-ri3-{}-{}",
        std::process::id(),
        &digest[..12]
    ))
}

fn resolve_live_endpoint(
    case: &RelationshipBenchCase,
    endpoint: &RelationshipBenchEndpoint,
    snapshot: &open_kioku_ingest::IndexSnapshot,
    graph: &InMemoryGraph,
) -> anyhow::Result<open_kioku_core::NodeId> {
    use open_kioku_core::GraphNodeType;
    match endpoint.kind {
        RelationshipBenchEndpointKind::Symbol => {
            let matches = snapshot
                .symbols
                .iter()
                .filter(|symbol| {
                    symbol.name == endpoint.selector || symbol.qualified_name == endpoint.selector
                })
                .collect::<Vec<_>>();
            if matches.len() != 1 {
                anyhow::bail!(
                    "case {} expected one symbol matching `{}`, found {}",
                    case.id,
                    endpoint.selector,
                    matches.len()
                );
            }
            Ok(open_kioku_core::identity::symbol_node_id(matches[0]))
        }
        RelationshipBenchEndpointKind::File => {
            let normalized = endpoint.selector.replace('\\', "/");
            let matches = snapshot
                .files
                .iter()
                .filter(|file| file.path.to_string_lossy().replace('\\', "/") == normalized)
                .collect::<Vec<_>>();
            if matches.len() != 1 {
                anyhow::bail!(
                    "case {} expected one file matching `{}`, found {}",
                    case.id,
                    endpoint.selector,
                    matches.len()
                );
            }
            Ok(open_kioku_core::identity::file_node_id(&matches[0].path))
        }
        RelationshipBenchEndpointKind::Module | RelationshipBenchEndpointKind::Package => {
            let expected_type = if endpoint.kind == RelationshipBenchEndpointKind::Module {
                GraphNodeType::Module
            } else {
                GraphNodeType::Package
            };
            let matches = graph
                .nodes
                .values()
                .filter(|node| node.node_type == expected_type && node.label == endpoint.selector)
                .collect::<Vec<_>>();
            if matches.len() != 1 {
                anyhow::bail!(
                    "case {} expected one {:?} node matching `{}`, found {}",
                    case.id,
                    endpoint.kind,
                    endpoint.selector,
                    matches.len()
                );
            }
            Ok(matches[0].id.clone())
        }
    }
}

fn observed_relationship_from_graph_edge(
    case: &RelationshipBenchCase,
    edge: &GraphEdge,
    expected_target_node: Option<&open_kioku_core::NodeId>,
    graph: &InMemoryGraph,
) -> anyhow::Result<RelationshipBenchObservedRelationship> {
    let proofs = edge.relationship_proofs();
    let target_identity = if expected_target_node.is_some_and(|target| target == &edge.to) {
        case.expected_target
            .as_ref()
            .expect("expected target node exists only for MustEmit case")
            .identity
            .clone()
    } else {
        graph
            .nodes
            .get(&edge.to.0)
            .map(canonical_live_node_identity)
            .unwrap_or_else(|| format!("node:{}", edge.to.0))
    };
    let proof_kinds = proofs.iter().map(|proof| proof.kind).collect();
    let resolver_strategies = proofs
        .iter()
        .filter(|proof| !proof.resolver_strategy.is_empty())
        .map(|proof| proof.resolver_strategy.clone())
        .collect();
    Ok(RelationshipBenchObservedRelationship {
        source_identity: case.source.identity.clone(),
        target_identity,
        relationship: edge.edge_type.clone(),
        authority: edge.relationship_authority(),
        proof_kinds,
        source_ranges: exact_ranges_from_graph_edge(edge),
        resolver_strategies,
    })
}

fn relationship_candidate_counts(
    relationship: &RelationshipBenchObservedRelationship,
    graph: &InMemoryGraph,
    source_node: &open_kioku_core::NodeId,
) -> Vec<usize> {
    graph
        .edges
        .iter()
        .filter(|edge| {
            edge.from == *source_node
                && edge.edge_type == relationship.relationship
                && edge.relationship_authority() == relationship.authority
        })
        .flat_map(|edge| edge.relationship_proofs())
        .map(|proof| proof.candidate_count)
        .filter(|count| *count > 0)
        .collect()
}

fn canonical_live_node_identity(node: &GraphNode) -> String {
    use open_kioku_core::GraphNodeType;
    match node.node_type {
        GraphNodeType::File => format!("file:{}", node.label.replace('\\', "/")),
        GraphNodeType::Module => format!("module:{}", node.label),
        GraphNodeType::Package => format!("package:{}", node.label),
        _ if node.symbol_id.is_some() => format!("symbol:{}", node.label),
        _ => format!("{:?}:{}", node.node_type, node.label),
    }
}

fn exact_ranges_from_graph_edge(edge: &GraphEdge) -> Vec<open_kioku_core::SourceRange> {
    let mut ranges = Vec::new();
    for key in ["call_sites", "reference_sites"] {
        let Some(sites) = edge.properties.get(key).and_then(|value| value.as_array()) else {
            continue;
        };
        for site in sites {
            let get = |name: &str| {
                site.get(name)
                    .and_then(|value| value.as_u64())
                    .and_then(|value| u32::try_from(value).ok())
            };
            let (Some(start_line), Some(start_column), Some(end_line), Some(end_column)) = (
                get("start_line"),
                get("start_column"),
                get("end_line"),
                get("end_column"),
            ) else {
                continue;
            };
            ranges.push(open_kioku_core::SourceRange {
                start_line,
                start_column,
                end_line,
                end_column,
            });
        }
    }
    ranges.sort_by_key(|range| {
        (
            range.start_line,
            range.start_column,
            range.end_line,
            range.end_column,
        )
    });
    ranges.dedup();
    ranges
}

fn inject_reference_fixture_occurrence(
    case: &RelationshipBenchCase,
    snapshot: &mut open_kioku_ingest::IndexSnapshot,
) -> anyhow::Result<()> {
    if case.relationship != GraphEdgeType::References {
        return Ok(());
    }
    let should_inject_exact = case.expected_outcome == RelationshipBenchExpectedOutcome::MustEmit;
    let should_inject_heuristic = case.scenario == "heuristic_reference";
    if !should_inject_exact && !should_inject_heuristic {
        return Ok(());
    }
    let target_selector = case
        .expected_target
        .as_ref()
        .map(|target| target.selector.as_str())
        .unwrap_or("target_fn");
    let target = snapshot
        .symbols
        .iter()
        .find(|symbol| symbol.name == target_selector || symbol.qualified_name == target_selector)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "case {} reference fixture target `{}` was not parsed",
                case.id,
                target_selector
            )
        })?
        .clone();
    let source_file = snapshot
        .files
        .iter()
        .find(|file| {
            file.path.to_string_lossy().replace('\\', "/") == case.source.selector.replace('\\', "/")
        })
        .ok_or_else(|| anyhow::anyhow!("case {} reference source file was not parsed", case.id))?
        .clone();
    let range = case.expected_source_range.clone().unwrap_or(open_kioku_core::SourceRange {
        start_line: 2,
        start_column: 1,
        end_line: 2,
        end_column: 10,
    });
    snapshot.occurrences.push(open_kioku_core::SymbolOccurrence {
        symbol_id: target.id.clone(),
        file_id: source_file.id.clone(),
        range: Some(open_kioku_core::LineRange {
            start: range.start_line,
            end: range.end_line,
        }),
        source_range: Some(range.clone()),
        is_definition: false,
        confidence: if should_inject_exact {
            Confidence::Exact
        } else {
            Confidence::High
        },
        provenance: if should_inject_exact {
            EvidenceSourceType::Scip
        } else {
            EvidenceSourceType::TreeSitter
        },
    });
    if should_inject_exact && case.scenario == "multiple_exact_sites" {
        let second = open_kioku_core::SourceRange {
            start_line: range.end_line.saturating_add(1),
            start_column: 1,
            end_line: range.end_line.saturating_add(1),
            end_column: 10,
        };
        snapshot.occurrences.push(open_kioku_core::SymbolOccurrence {
            symbol_id: target.id,
            file_id: source_file.id,
            range: Some(open_kioku_core::LineRange {
                start: second.start_line,
                end: second.end_line,
            }),
            source_range: Some(second),
            is_definition: false,
            confidence: Confidence::Exact,
            provenance: EvidenceSourceType::Scip,
        });
    }
    Ok(())
}

fn write_live_relationship_fixture(case: &RelationshipBenchCase, root: &Path) -> anyhow::Result<()> {
    let files = live_fixture_files(case)?;
    for (path, content) in files {
        let absolute = root.join(path);
        if let Some(parent) = absolute.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(absolute, content)?;
    }
    if case.scenario == "metamorphic_b" || case.scenario == "unrelated_file" {
        let (path, content) = unrelated_live_fixture_file(case.language);
        let absolute = root.join(path);
        if let Some(parent) = absolute.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(absolute, content)?;
    }
    if case.scenario == "skipped_path" {
        // Put real relationship-shaped source in a vendor/generated path. If secure ingest ever
        // leaks skipped source, endpoint identity or structural precision will change.
        let relative = PathBuf::from("vendor/generated").join(main_path(case.language));
        let skipped = root.join(relative);
        fs::create_dir_all(skipped.parent().expect("skipped fixture has parent"))?;
        fs::write(skipped, positive_call_source(case.language))?;
    }
    if case.scenario == "malformed_partial" {
        let (path, content) = malformed_live_fixture_file(case.language);
        let absolute = root.join(path);
        if let Some(parent) = absolute.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(absolute, content)?;
    }
    Ok(())
}

fn malformed_live_fixture_file(language: RelationshipBenchLanguage) -> (PathBuf, &'static str) {
    match language {
        RelationshipBenchLanguage::Rust => (PathBuf::from("src/broken.rs"), "pub fn broken( {"),
        RelationshipBenchLanguage::TypeScript => (PathBuf::from("src/broken.ts"), "export function broken( {"),
        RelationshipBenchLanguage::JavaScript => (PathBuf::from("src/broken.js"), "export function broken( {"),
        RelationshipBenchLanguage::Python => (PathBuf::from("src/broken.py"), "def broken(:\n    pass\n"),
        RelationshipBenchLanguage::Java => (PathBuf::from("src/Broken.java"), "class Broken { void broken( { }"),
        RelationshipBenchLanguage::Go => (PathBuf::from("broken.go"), "package bench\nfunc Broken( {\n"),
        RelationshipBenchLanguage::CSharp => (PathBuf::from("src/Broken.cs"), "class Broken { void Broken( { }"),
    }
}

fn live_fixture_files(case: &RelationshipBenchCase) -> anyhow::Result<Vec<(PathBuf, String)>> {
    let positive_syntax = case.expected_outcome == RelationshipBenchExpectedOutcome::MustEmit
        || (case.capability_state != RelationshipBenchCapabilityState::Authoritative
            && matches!(case.scenario.as_str(), "metamorphic_a" | "metamorphic_b" | "unsupported_feature"));
    let adversarial = !positive_syntax;
    if case.language == RelationshipBenchLanguage::CSharp {
        if let Some(files) = csharp_relationship_fixture(&case.scenario) {
            return Ok(files);
        }
    }
    let files = match &case.relationship {
        GraphEdgeType::Calls => live_call_fixture(case.language, adversarial, &case.scenario)?,
        GraphEdgeType::References => live_reference_fixture(case.language),
        GraphEdgeType::UsesType | GraphEdgeType::Implements
            if rust_type_relation_fixture(&case.scenario).is_some() =>
        {
            if case.language != RelationshipBenchLanguage::Rust {
                anyhow::bail!(
                    "{} is defined only for a Rust case, got {:?}",
                    case.scenario,
                    case.language
                );
            }
            rust_type_relation_fixture(&case.scenario).unwrap_or_default()
        }
        GraphEdgeType::UsesType => live_type_fixture(case.language, positive_syntax),
        GraphEdgeType::Implements => live_implements_fixture(case.language, positive_syntax),
        GraphEdgeType::Extends => live_extends_fixture(case.language, positive_syntax),
        GraphEdgeType::Imports if case.language == RelationshipBenchLanguage::CSharp => {
            csharp_import_edge_fixture(&case.scenario).ok_or_else(|| {
                anyhow::anyhow!("no C# IMPORTS fixture for scenario {}", case.scenario)
            })?
        }
        GraphEdgeType::Imports => match rust_import_edge_fixture(&case.scenario) {
            Some(fixture) => {
                if case.language != RelationshipBenchLanguage::Rust {
                    anyhow::bail!(
                        "{} is defined only for a Rust IMPORTS case, got {:?}",
                        case.scenario,
                        case.language
                    );
                }
                fixture
            }
            None => live_import_fixture(case.language, positive_syntax, false),
        },
        GraphEdgeType::DependsOn => live_import_fixture(case.language, positive_syntax, true),
        other => anyhow::bail!("unsupported live relationship fixture family: {other:?}"),
    };
    Ok(files)
}

fn main_path(language: RelationshipBenchLanguage) -> &'static str {
    match language {
        RelationshipBenchLanguage::Rust => "src/main.rs",
        RelationshipBenchLanguage::TypeScript => "src/main.ts",
        RelationshipBenchLanguage::JavaScript => "src/main.js",
        RelationshipBenchLanguage::Python => "src/main.py",
        RelationshipBenchLanguage::Java => "src/Bench.java",
        RelationshipBenchLanguage::Go => "main.go",
        RelationshipBenchLanguage::CSharp => "src/Bench.cs",
    }
}

fn live_call_fixture(
    language: RelationshipBenchLanguage,
    adversarial: bool,
    scenario: &str,
) -> anyhow::Result<Vec<(PathBuf, String)>> {
    if let Some((fixture_language, (files, must_emit))) = scoped_import_call_fixture(scenario) {
        // Falling back to the single-file fixture would let a mislabeled case pass or fail on a
        // same-scope call that says nothing about imports.
        if language != fixture_language || adversarial == must_emit {
            anyhow::bail!(
                "{scenario} is defined only for a {fixture_language:?} {} case, got {language:?}",
                if must_emit { "must_emit" } else { "non-emission" }
            );
        }
        return Ok(files);
    }
    let content = if adversarial {
        adversarial_call_source(language, scenario)
    } else {
        positive_call_source(language)
    };
    Ok(vec![(PathBuf::from(main_path(language)), content)])
}

/// A multi-file fixture's files, and whether its call must be authoritative.
type ImportCallFixture = (Vec<(PathBuf, String)>, bool);

/// The multi-file fixture for a call through an import, with its language.
fn scoped_import_call_fixture(
    scenario: &str,
) -> Option<(RelationshipBenchLanguage, ImportCallFixture)> {
    rust_item_import_call_fixture(scenario)
        .map(|fixture| (RelationshipBenchLanguage::Rust, fixture))
        .or_else(|| {
            python_block_import_call_fixture(scenario)
                .map(|fixture| (RelationshipBenchLanguage::Python, fixture))
        })
}

/// Multi-file Python fixtures for calls through imports made inside a `try:` body, with whether
/// the call must be authoritative. An `if` or `try` body is not a namespace in Python.
fn python_block_import_call_fixture(scenario: &str) -> Option<ImportCallFixture> {
    const TARGET: &str = "def target_fn(value):\n    return value\n";
    let (files, must_emit): (Vec<(&str, &str)>, bool) = match scenario {
        "try_block_import" => (
            vec![
                ("src/codec.py", TARGET),
                (
                    "src/main.py",
                    "try:\n    from codec import target_fn\nexcept ImportError:\n    pass\n\n\ndef caller_fn():\n    target_fn(1)\n",
                ),
            ],
            true,
        ),
        // Either import may bind `target_fn` at run time, so both stay candidates.
        "try_except_alternative_imports" => (
            vec![
                ("src/fast_codec.py", TARGET),
                ("src/slow_codec.py", TARGET),
                (
                    "src/main.py",
                    "try:\n    from fast_codec import target_fn\nexcept ImportError:\n    from slow_codec import target_fn\n\n\ndef caller_fn():\n    target_fn(1)\n",
                ),
            ],
            false,
        ),
        _ => return None,
    };
    Some((
        files
            .into_iter()
            .map(|(path, content)| (PathBuf::from(path), content.to_string()))
            .collect(),
        must_emit,
    ))
}

/// Multi-file Rust fixtures for calls through `use` imports, with whether the call must be
/// authoritative. Each lists its manifests, since the crate root is read from the nearest
/// `Cargo.toml`.
fn rust_item_import_call_fixture(scenario: &str) -> Option<ImportCallFixture> {
    const PACKAGE: &str = "[package]\nname = \"bench\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    const CALLER: &str = "use crate::target::target_fn;\n\npub fn caller_fn() {\n    target_fn();\n}\n";
    const WORKSPACE: &str = "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\nresolver = \"2\"\n";
    const PACKAGE_A: &str = "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    const PACKAGE_B: &str = "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    const ROOT_WORKSPACE_PACKAGE: &str = "[package]\nname = \"bench\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\nmembers = [\"crates/a\"]\n";
    const SESSION_B: &str = "use crate::auth::issue_token;\n\npub fn caller_fn() {\n    issue_token();\n}\n";
    const DEPENDENCY_WORKSPACE: &str = "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n\n[workspace.dependencies]\nengine = { path = \"crates/engine\" }\n";
    const ENGINE: &str = "[package]\nname = \"engine\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    const APP_INHERITS_ENGINE: &str = "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nengine.workspace = true\n";
    const APP_RENAMES_ENGINE: &str = "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ncore_alias = { package = \"engine\", path = \"../engine\" }\n";
    const THING_CLOSURE_CALLER: &str = "pub struct Thing;\n\nimpl Thing {\n    pub fn target_fn(&self) {}\n}\n\npub fn caller_fn(things: &[Thing]) {\n    things.iter().for_each(|engine| engine.target_fn());\n}\n";
    const ENGINE_CALLER: &str =
        "use engine::target_fn;\n\npub fn caller_fn() {\n    target_fn();\n}\n";
    const GENERIC_PLAN_ENGINE_CALLER: &str = "pub struct PlanEngine<'a> {\n    store: &'a str,\n}\n\nimpl<'a> PlanEngine<'a> {\n    pub fn target_fn(store: &'a str) -> Self {\n        PlanEngine { store }\n    }\n}\n\npub fn caller_fn() {\n    PlanEngine::target_fn(\"index\");\n}\n";
    const LIB_AND_BIN_BESIDE: &str = "[package]\nname = \"bench\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\npath = \"lib.rs\"\n\n[[bin]]\nname = \"app\"\npath = \"main.rs\"\n";
    const CFG_ATTR_MOUNTED_PAIR: &str = "#[cfg_attr(unix, path = \"unix/mod.rs\")]\n#[cfg_attr(not(unix), path = \"other/mod.rs\")]\npub mod imp;\n";
    const CFG_ATTR_BACKEND: &str = "pub mod util;\n\npub fn target_fn() {}\n";
    const CFG_ATTR_UTIL_CALLER: &str =
        "pub fn caller_fn() {\n    crate::sys::imp::target_fn();\n}\n";
    const MODULE_IN_SCOPE_CALLER: &str =
        "mod sys;\n\npub fn caller_fn() {\n    sys::imp::target_fn();\n}\n";
    const EDITION_CALLER: &str =
        "mod sys;\nuse sys::target_fn;\n\npub fn caller_fn() {\n    target_fn();\n}\n";
    const MODULE_IN_SCOPE_USE: &str =
        "mod sys;\nuse sys::imp::target_fn;\n\npub fn caller_fn() {\n    target_fn();\n}\n";
    const CFG_ATTR_ENGINE: &str =
        "pub struct Engine;\n\nimpl Engine {\n    pub fn target_fn(&self) {}\n}\n";
    const ROOT_REEXPORT: &str = "pub mod api;\npub mod tokens;\n\npub use tokens::target_fn;\n";
    // A crate root holding the `Engine` of `src/engine.rs` in a field of type `$ty`, after
    // `$imports`, and calling `target_fn` through it (#639).
    macro_rules! holder {
        ($imports:literal, $ty:literal) => {
            concat!(
                "mod engine;\n",
                $imports,
                "use crate::engine::Engine;\n\npub struct Holder {\n    engine: ",
                $ty,
                ",\n}\n\nimpl Holder {\n    pub fn caller_fn(&self) {\n        self.engine.target_fn();\n    }\n}\n"
            )
        };
    }
    /// `Engine` with `target_fn`, and aliases of it and of an `Arc` of it (#639).
    const ALIASED_ENGINE: &str = "use std::sync::Arc;\n\npub struct Engine;\n\nimpl Engine {\n    pub fn target_fn(&self) {}\n}\n\npub type Store = Engine;\npub type Shared = Arc<Engine>;\n";
    /// `Engine` with `target_fn` and methods named as `Rc`'s, `Arc`'s and `Mutex`'s (#639).
    const POINTER_NAMED_ENGINE: &str = "pub struct Engine;\n\nimpl Engine {\n    pub fn target_fn(&self) {}\n    pub fn clone(&self) -> u8 {\n        0\n    }\n    pub fn strong_count(&self) -> u8 {\n        0\n    }\n    pub fn lock(&self) -> u8 {\n        0\n    }\n}\n";
    /// `src/c.rs` of the glob namespace cases (#654).
    const GLOBS_OF_A_AND_B: &str = "pub use crate::a::*;\npub use crate::b::*;\n";
    const STRUCT_FIELD_HOLDER: &str = "mod engine;\nuse crate::engine::Engine;\n\npub struct Holder {\n    engine: Engine,\n}\n\nimpl Holder {\n    pub fn caller_fn(&self) {\n        self.engine.target_fn();\n    }\n}\n";
    let (files, must_emit): (Vec<(&str, &str)>, bool) = match scenario {
        "cross_module_item_import" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod caller;\npub mod target;\n"),
                ("src/target.rs", "pub fn target_fn() {}\n"),
                ("src/caller.rs", CALLER),
            ],
            true,
        ),
        // The same call range and target as `cross_module_item_import`, through a grouped, aliased
        // import; the alias has the item's length so the call site is identical.
        "cross_module_item_import_alias" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod caller;\npub mod target;\n"),
                ("src/target.rs", "pub fn target_fn() {}\npub struct Other;\n"),
                (
                    "src/caller.rs",
                    "use crate::target::{target_fn as mint_call, Other};\n\npub fn caller_fn() {\n    mint_call();\n}\n",
                ),
            ],
            true,
        ),
        // A `mod` block does not see the file's imports: `target_fn` in `tests` comes from the
        // glob, not from `crate::auth`.
        "module_scope_glob_import" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod auth;\npub mod caller;\npub mod fakes;\n"),
                ("src/auth.rs", "pub fn target_fn() {}\n"),
                ("src/fakes.rs", "pub fn target_fn() {}\n"),
                (
                    "src/caller.rs",
                    "use crate::auth::target_fn;\n\npub fn production() {\n    target_fn();\n}\n\n#[cfg(test)]\nmod tests {\n    use crate::fakes::*;\n\n    fn caller_fn() {\n        target_fn();\n    }\n}\n",
                ),
            ],
            false,
        ),
        // The typed-call form: `Token` in `tests` is the glob's, not the file's `crate::auth::Token`.
        "module_scope_type_import" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod auth;\npub mod caller;\npub mod fakes;\n"),
                ("src/auth.rs", "pub struct Token;\n\nimpl Token {\n    pub fn target_fn(&self) {}\n}\n"),
                ("src/fakes.rs", "pub struct Token;\n\nimpl Token {\n    pub fn target_fn(&self) {}\n}\n"),
                (
                    "src/caller.rs",
                    "use crate::auth::Token;\n\npub fn production(value: Token) {\n    value.target_fn();\n}\n\n#[cfg(test)]\nmod tests {\n    use crate::fakes::*;\n\n    fn caller_fn(value: Token) {\n        value.target_fn();\n    }\n}\n",
                ),
            ],
            false,
        ),
        // Crate `a`'s `auth/issue_token.rs` has the module-key text crate `b` imports, and crate
        // `b` re-exports its own `issue_token`, which the import reaches through `b`'s `auth`.
        "workspace_cross_crate_import" => (
            vec![
                ("Cargo.toml", WORKSPACE),
                ("crates/a/Cargo.toml", PACKAGE_A),
                ("crates/a/src/lib.rs", "pub mod auth;\n"),
                ("crates/a/src/auth/mod.rs", "pub mod issue_token;\n"),
                ("crates/a/src/auth/issue_token.rs", "pub fn issue_token() {}\n"),
                ("crates/b/Cargo.toml", PACKAGE_B),
                ("crates/b/src/lib.rs", "pub mod auth;\npub mod helpers;\npub mod session;\n"),
                ("crates/b/src/auth.rs", "pub use crate::helpers::issue_token;\n"),
                ("crates/b/src/helpers.rs", "pub fn issue_token() {}\n"),
                ("crates/b/src/session.rs", SESSION_B),
            ],
            true,
        ),
        // The same import resolves inside crate `b` when `b` defines the item.
        "workspace_same_crate_import" => (
            vec![
                ("Cargo.toml", WORKSPACE),
                ("crates/a/Cargo.toml", PACKAGE_A),
                ("crates/a/src/lib.rs", "pub mod auth;\n"),
                ("crates/a/src/auth/mod.rs", "pub mod issue_token;\n"),
                ("crates/a/src/auth/issue_token.rs", "pub fn issue_token() {}\n"),
                ("crates/b/Cargo.toml", PACKAGE_B),
                ("crates/b/src/lib.rs", "pub mod auth;\npub mod session;\n"),
                ("crates/b/src/auth.rs", "pub fn issue_token() {}\n"),
                ("crates/b/src/session.rs", SESSION_B),
            ],
            true,
        ),
        // `auth::target_fn` names both a declared submodule and a function.
        "submodule_named_like_item" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod auth;\npub mod caller;\n"),
                ("src/auth/mod.rs", "pub mod target_fn;\n\npub fn target_fn() {}\n"),
                ("src/auth/target_fn.rs", "pub fn helper() {}\n"),
                (
                    "src/caller.rs",
                    "use crate::auth::target_fn;\n\npub fn caller_fn() {\n    target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // `Server::spawn` returns a `ServerHandle`, so `handle` must not be typed as `Server`. The
        // two `#[cfg]` variants keep the `spawn` call itself unproven.
        "inferred_constructor_receiver" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod caller;\npub mod server;\n"),
                (
                    "src/server.rs",
                    "pub struct Server;\npub struct ServerHandle;\n\nimpl Server {\n    #[cfg(unix)]\n    pub fn spawn() -> ServerHandle {\n        ServerHandle\n    }\n\n    #[cfg(not(unix))]\n    pub fn spawn() -> ServerHandle {\n        ServerHandle\n    }\n\n    pub fn shutdown(&self) {}\n}\n\nimpl ServerHandle {\n    pub fn shutdown(&self) {}\n}\n",
                ),
                (
                    "src/caller.rs",
                    "use crate::server::Server;\n\npub fn caller_fn() {\n    let handle = Server::spawn();\n    handle.shutdown();\n}\n",
                ),
            ],
            false,
        ),
        // The block's `use crate::b::target_fn;` resolves through `b`'s `pub use` and shadows the
        // file's `use crate::a::target_fn;` (#476).
        "block_import_shadowing_reexport" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod a;\npub mod b;\npub mod c;\npub mod caller;\n"),
                ("src/a.rs", "pub fn target_fn() {}\n"),
                ("src/b.rs", "pub use crate::c::target_fn;\n"),
                ("src/c.rs", "pub fn target_fn() {}\n"),
                (
                    "src/caller.rs",
                    "use crate::a::target_fn;\n\npub fn production() {\n    target_fn();\n}\n\npub fn caller_fn() {\n    use crate::b::target_fn;\n    target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // The block's `use crate::b::target_fn;` shadows the file's `use crate::a::target_fn;` and
        // stays unresolved: two globs of `b` each bring in a `target_fn`.
        "block_import_shadowing" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "pub mod a;\npub mod b;\npub mod c;\npub mod caller;\npub mod d;\n",
                ),
                ("src/a.rs", "pub fn target_fn() {}\n"),
                ("src/b.rs", "pub use crate::c::*;\npub use crate::d::*;\n"),
                ("src/c.rs", "pub fn target_fn() {}\n"),
                ("src/d.rs", "pub fn target_fn() {}\n"),
                (
                    "src/caller.rs",
                    "use crate::a::target_fn;\n\npub fn production() {\n    target_fn();\n}\n\npub fn caller_fn() {\n    use crate::b::target_fn;\n    target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // `#[path = "auth_v2.rs"] mod auth;` leaves `auth.rs` stale.
        "path_attribute_stale_module" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "#[path = \"auth_v2.rs\"]\npub mod auth;\npub mod caller;\n"),
                ("src/auth_v2.rs", "pub fn target_fn() {}\n"),
                ("src/auth.rs", "pub fn target_fn() {}\n"),
                (
                    "src/caller.rs",
                    "use crate::auth::target_fn;\n\npub fn caller_fn() {\n    target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // `legacy/session.rs` is mounted as `crate::session`, so its `super` is the crate root,
        // not the `legacy` module whose `mod.rs` also defines `target_fn`.
        "path_attribute_importer" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "pub mod legacy;\n#[path = \"legacy/session.rs\"]\npub mod session;\n\npub fn target_fn() {}\n",
                ),
                ("src/legacy/mod.rs", "pub fn target_fn() {}\n"),
                (
                    "src/legacy/session.rs",
                    "use super::target_fn;\n\npub fn caller_fn() {\n    target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // `#[path = "elsewhere.rs"] mod pathed;` in `w.rs` is `elsewhere.rs`, not the
        // `w/pathed.rs` at the default location (#535).
        "path_attribute_default_location_self_path" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod w;\n"),
                (
                    "src/w.rs",
                    "#[path = \"elsewhere.rs\"]\nmod pathed;\n\npub fn caller_fn() {\n    self::pathed::target_fn();\n}\n",
                ),
                ("src/elsewhere.rs", "pub fn target_fn() {}\n"),
                ("src/w/pathed.rs", "pub fn target_fn() {}\n"),
            ],
            false,
        ),
        // The same decoy reached through `crate::` from the crate root (#535).
        "path_attribute_default_location_crate_path" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "pub mod w;\n\npub fn caller_fn() {\n    crate::w::pathed::target_fn();\n}\n",
                ),
                ("src/w.rs", "#[path = \"elsewhere.rs\"]\npub mod pathed;\n"),
                ("src/elsewhere.rs", "pub fn target_fn() {}\n"),
                ("src/w/pathed.rs", "pub fn target_fn() {}\n"),
            ],
            false,
        ),
        // `legacy/session.rs` is mounted as `crate::session`, so `super::target_fn()` there names
        // the crate root's `target_fn`, not the `legacy` module's that its file path suggests.
        "path_attribute_mounted_super_path" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "pub mod legacy;\n#[path = \"legacy/session.rs\"]\npub mod session;\n\npub fn target_fn() {}\n",
                ),
                ("src/legacy/mod.rs", "pub fn target_fn() {}\n"),
                (
                    "src/legacy/session.rs",
                    "pub fn caller_fn() {\n    super::target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // A root package that is also a workspace: `crate::` in member `crates/a` names `a`'s
        // own modules, and only the root package declares `only_root` (#542).
        "workspace_root_package_crate_path" => (
            vec![
                ("Cargo.toml", ROOT_WORKSPACE_PACKAGE),
                ("src/lib.rs", "pub mod only_root;\n"),
                ("src/only_root.rs", "pub fn target_fn() {}\n"),
                ("crates/a/Cargo.toml", PACKAGE_A),
                (
                    "crates/a/src/lib.rs",
                    "pub fn caller_fn() {\n    crate::only_root::target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // The member's `crate::util` is its own `util.rs`, beside the root package's (#542).
        "workspace_member_crate_path" => (
            vec![
                ("Cargo.toml", ROOT_WORKSPACE_PACKAGE),
                ("src/lib.rs", "pub mod util;\n"),
                ("src/util.rs", "pub fn target_fn() {}\n"),
                ("crates/a/Cargo.toml", PACKAGE_A),
                (
                    "crates/a/src/lib.rs",
                    "pub mod util;\n\npub fn caller_fn() {\n    crate::util::target_fn();\n}\n",
                ),
                ("crates/a/src/util.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // `src/bin/tool.rs` is a crate root of its own: its `crate::x` is not the library's
        // `x`, although `lib.rs` declares one.
        "bin_crate_path_into_library" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod x;\n"),
                ("src/x.rs", "pub fn target_fn() {}\n"),
                (
                    "src/bin/tool.rs",
                    "mod x;\n\npub fn caller_fn() {\n    crate::x::target_fn();\n}\n\nfn main() {}\n",
                ),
            ],
            false,
        ),
        // `src/bin/multi/main.rs` keeps the modules it declares in `src/bin/multi/`.
        "binary_directory_module_path" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub fn l() {}\n"),
                (
                    "src/bin/multi/main.rs",
                    "mod inner;\n\npub fn caller_fn() {\n    self::inner::target_fn();\n}\n\nfn main() {}\n",
                ),
                ("src/bin/multi/inner.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // A crate root is a `mod.rs`-style file: `mod sub;` in `src/bin/tool.rs` is
        // `src/bin/sub/mod.rs`, never the `src/bin/tool/sub.rs` a module file would use.
        "binary_file_module_path" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub fn l() {}\n"),
                (
                    "src/bin/tool.rs",
                    "mod sub;\n\npub fn caller_fn() {\n    crate::sub::target_fn();\n}\n\nfn main() {}\n",
                ),
                ("src/bin/sub/mod.rs", "pub fn target_fn() {}\n"),
                ("src/bin/tool/sub.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // An integration test's `mod common;` is `tests/common/mod.rs`.
        "integration_test_module_path" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub fn l() {}\n"),
                (
                    "tests/it.rs",
                    "mod common;\n\n#[test]\nfn caller_fn() {\n    crate::common::target_fn();\n}\n",
                ),
                ("tests/common/mod.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // `tests/a.rs` mounts `tests/support/util.rs` with `#[path]`, so its `crate::target_fn`
        // is `a`'s, which imports the library's; the other test crate `tests/c.rs` is unrelated.
        "integration_test_path_module_other_test_crate" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub fn target_fn() {}\n"),
                (
                    "tests/a.rs",
                    "#[path = \"support/util.rs\"]\nmod util;\nuse bench::target_fn;\n\n#[test]\nfn ta() {\n    util::caller_fn();\n    target_fn();\n}\n",
                ),
                (
                    "tests/c.rs",
                    "fn target_fn() {}\n\n#[test]\nfn tc() {\n    target_fn();\n}\n",
                ),
                (
                    "tests/support/util.rs",
                    "pub fn caller_fn() {\n    crate::target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // A path through a crate the caller's package declares, by a `workspace = true` entry,
        // reaches that crate's item; another workspace's package of the same name defines one too.
        "workspace_dependency_item_import" => (
            vec![
                ("Cargo.toml", DEPENDENCY_WORKSPACE),
                ("crates/engine/Cargo.toml", ENGINE),
                ("crates/engine/src/lib.rs", "pub fn target_fn() {}\n"),
                ("crates/app/Cargo.toml", APP_INHERITS_ENGINE),
                ("crates/app/src/lib.rs", ENGINE_CALLER),
                ("other/Cargo.toml", "[workspace]\nmembers = [\"engine\"]\n"),
                ("other/engine/Cargo.toml", ENGINE),
                ("other/engine/src/lib.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // The dependency's `api` module re-exports an item of a private module.
        "workspace_dependency_nested_reexport" => (
            vec![
                ("Cargo.toml", DEPENDENCY_WORKSPACE),
                ("crates/engine/Cargo.toml", ENGINE),
                ("crates/engine/src/lib.rs", "mod inner;\npub mod api;\n"),
                ("crates/engine/src/inner.rs", "pub fn target_fn() {}\n"),
                ("crates/engine/src/api.rs", "pub use crate::inner::target_fn;\n"),
                ("crates/app/Cargo.toml", APP_INHERITS_ENGINE),
                (
                    "crates/app/src/lib.rs",
                    "use engine::api::target_fn;\n\npub fn caller_fn() {\n    target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // The dependency's crate root re-exports a private module's items by a glob.
        "workspace_dependency_glob_reexport" => (
            vec![
                ("Cargo.toml", DEPENDENCY_WORKSPACE),
                ("crates/engine/Cargo.toml", ENGINE),
                ("crates/engine/src/lib.rs", "mod inner;\npub use inner::*;\n"),
                ("crates/engine/src/inner.rs", "pub fn target_fn() {}\n"),
                ("crates/app/Cargo.toml", APP_INHERITS_ENGINE),
                ("crates/app/src/lib.rs", ENGINE_CALLER),
            ],
            true,
        ),
        // A call path through the declared crate's module, with no `use`.
        "workspace_dependency_path_call" => (
            vec![
                ("Cargo.toml", DEPENDENCY_WORKSPACE),
                ("crates/engine/Cargo.toml", ENGINE),
                ("crates/engine/src/lib.rs", "pub mod inner;\n"),
                ("crates/engine/src/inner.rs", "pub fn target_fn() {}\n"),
                ("crates/app/Cargo.toml", APP_INHERITS_ENGINE),
                (
                    "crates/app/src/lib.rs",
                    "pub fn caller_fn() {\n    engine::inner::target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // The caller's package declares no dependency on `engine`, so `engine` names no crate
        // of the repository, whatever its workspace holds.
        "workspace_undeclared_dependency" => (
            vec![
                ("Cargo.toml", DEPENDENCY_WORKSPACE),
                ("crates/engine/Cargo.toml", ENGINE),
                ("crates/engine/src/lib.rs", "pub fn target_fn() {}\n"),
                (
                    "crates/app/Cargo.toml",
                    "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                ),
                ("crates/app/src/lib.rs", ENGINE_CALLER),
            ],
            false,
        ),
        // `engine = "1"` is a registry dependency: the repository's own package named `engine`,
        // outside the caller's workspace, is not it.
        "workspace_registry_dependency_same_name" => (
            vec![
                ("Cargo.toml", "[workspace]\nmembers = [\"crates/app\"]\n"),
                (
                    "crates/app/Cargo.toml",
                    "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nengine = \"1\"\n",
                ),
                ("crates/app/src/lib.rs", ENGINE_CALLER),
                ("third_party/engine/Cargo.toml", ENGINE),
                ("third_party/engine/src/lib.rs", "pub fn target_fn() {}\n"),
            ],
            false,
        ),
        // A renamed dependency is written under its new name, never its package's.
        "workspace_renamed_dependency_package_name" => (
            vec![
                ("Cargo.toml", DEPENDENCY_WORKSPACE),
                ("crates/engine/Cargo.toml", ENGINE),
                ("crates/engine/src/lib.rs", "pub fn target_fn() {}\n"),
                ("crates/app/Cargo.toml", APP_RENAMES_ENGINE),
                ("crates/app/src/lib.rs", ENGINE_CALLER),
            ],
            false,
        ),
        "workspace_renamed_dependency" => (
            vec![
                ("Cargo.toml", DEPENDENCY_WORKSPACE),
                ("crates/engine/Cargo.toml", ENGINE),
                ("crates/engine/src/lib.rs", "pub fn target_fn() {}\n"),
                ("crates/app/Cargo.toml", APP_RENAMES_ENGINE),
                (
                    "crates/app/src/lib.rs",
                    "use core_alias::target_fn;\n\npub fn caller_fn() {\n    target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // A single-segment call path through the declared crate, with no `use`.
        "workspace_dependency_root_path_call" => (
            vec![
                ("Cargo.toml", DEPENDENCY_WORKSPACE),
                ("crates/engine/Cargo.toml", ENGINE),
                ("crates/engine/src/lib.rs", "pub fn target_fn() {}\n"),
                ("crates/app/Cargo.toml", APP_INHERITS_ENGINE),
                (
                    "crates/app/src/lib.rs",
                    "pub fn caller_fn() {\n    engine::target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // `engine.target_fn()` on a closure parameter named like the declared crate is a method
        // of the value, which has the receiver text of `engine::target_fn()`.
        "closure_value_named_like_dependency" => (
            vec![
                ("Cargo.toml", DEPENDENCY_WORKSPACE),
                ("crates/engine/Cargo.toml", ENGINE),
                ("crates/engine/src/lib.rs", "pub fn target_fn() {}\n"),
                ("crates/app/Cargo.toml", APP_INHERITS_ENGINE),
                ("crates/app/src/lib.rs", THING_CLOSURE_CALLER),
            ],
            false,
        ),
        // The same through an `if let` binding, which records no binding either.
        "pattern_value_named_like_dependency" => (
            vec![
                ("Cargo.toml", DEPENDENCY_WORKSPACE),
                ("crates/engine/Cargo.toml", ENGINE),
                ("crates/engine/src/lib.rs", "pub fn target_fn() {}\n"),
                ("crates/app/Cargo.toml", APP_INHERITS_ENGINE),
                (
                    "crates/app/src/lib.rs",
                    "pub struct Thing;\n\nimpl Thing {\n    pub fn target_fn(&self) {}\n}\n\npub fn caller_fn(first: Option<Thing>) {\n    if let Some(engine) = first {\n        engine.target_fn();\n    }\n}\n",
                ),
            ],
            false,
        ),
        // Inside package `engine`'s own library, a closure parameter named `engine`: library
        // code cannot name its own crate, and a value is no path in any case.
        "closure_value_named_like_own_crate" => (
            vec![
                ("Cargo.toml", ENGINE),
                ("src/lib.rs", "pub mod util;\n\npub fn target_fn() {}\n"),
                ("src/util.rs", THING_CLOSURE_CALLER),
            ],
            false,
        ),
        // The members of `impl<'a> PlanEngine<'a>` belong to `PlanEngine` (#593).
        "generic_lifetime_impl_constructor" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod engine;\n"),
                ("src/engine.rs", GENERIC_PLAN_ENGINE_CALLER),
            ],
            true,
        ),
        // The members of `impl<T> Wrapper<T>` belong to `Wrapper`, so `self` there is a `Wrapper`
        // and `target_fn` a member of it.
        "generic_type_impl_method" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod wrapper;\n"),
                (
                    "src/wrapper.rs",
                    "pub struct Wrapper<T>(T);\n\nimpl<T> Wrapper<T> {\n    pub fn target_fn(&self) {}\n\n    pub fn caller_fn(&self) {\n        self.target_fn();\n    }\n}\n",
                ),
            ],
            true,
        ),
        // `PlanEngine::target_fn()` through `use engine::PlanEngine;` reaches the member of the
        // dependency's generic `impl`.
        "workspace_dependency_generic_impl_constructor" => (
            vec![
                ("Cargo.toml", DEPENDENCY_WORKSPACE),
                ("crates/engine/Cargo.toml", ENGINE),
                (
                    "crates/engine/src/lib.rs",
                    "pub struct PlanEngine<'a> {\n    store: &'a str,\n}\n\nimpl<'a> PlanEngine<'a> {\n    pub fn target_fn(store: &'a str) -> Self {\n        PlanEngine { store }\n    }\n}\n",
                ),
                ("crates/app/Cargo.toml", APP_INHERITS_ENGINE),
                (
                    "crates/app/src/lib.rs",
                    "use engine::PlanEngine;\n\npub fn caller_fn() {\n    PlanEngine::target_fn(\"index\");\n}\n",
                ),
            ],
            true,
        ),
        // `impl Wrapper<u8>` and `impl Wrapper<u16>` each declare `target_fn`; the index does not
        // match type arguments, so the call keeps both candidates and no authoritative edge.
        "generic_impl_instantiations_same_method" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod wrapper;\n"),
                (
                    "src/wrapper.rs",
                    "pub struct Wrapper<T>(T);\n\nimpl Wrapper<u8> {\n    pub fn target_fn(&self) {}\n\n    pub fn caller_fn(&self) {\n        self.target_fn();\n    }\n}\n\nimpl Wrapper<u16> {\n    pub fn target_fn(&self) {}\n}\n",
                ),
            ],
            false,
        ),
        // A receiver annotated with a generic type, by reference or by value, is a `Wrapper`
        // (#599).
        "generic_annotated_parameter_receiver" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod wrapper;\n"),
                (
                    "src/wrapper.rs",
                    "pub struct Wrapper<T>(T);\n\nimpl<T> Wrapper<T> {\n    pub fn target_fn(&self) {}\n}\n\npub fn caller_fn(w: &Wrapper<u8>) {\n    w.target_fn();\n}\n",
                ),
            ],
            true,
        ),
        "generic_annotated_let_receiver" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod wrapper;\n"),
                (
                    "src/wrapper.rs",
                    "pub struct Wrapper<T>(T);\n\nimpl<T> Wrapper<T> {\n    pub fn target_fn(&mut self) {}\n}\n\npub fn caller_fn(seed: u8) {\n    let mut w: Wrapper<u8> = Wrapper(seed);\n    w.target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // `Vec<Thing>` is a `Vec`: its `target_fn` is the extension trait's, never `Thing`'s.
        "generic_annotation_container_receiver" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod thing;\n"),
                (
                    "src/thing.rs",
                    "pub struct Thing;\n\nimpl Thing {\n    pub fn target_fn(&self) {}\n}\n\npub trait Ext {\n    fn target_fn(&self);\n}\n\nimpl<T> Ext for Vec<T> {\n    fn target_fn(&self) {}\n}\n\npub fn caller_fn(things: Vec<Thing>) {\n    things.target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // `impl Wrapper<u8>` and `impl Wrapper<u16>` each declare `target_fn`, and the index does
        // not match type arguments, so `w: &Wrapper<u8>` keeps both candidates.
        "generic_annotation_instantiations_same_method" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod wrapper;\n"),
                (
                    "src/wrapper.rs",
                    "pub struct Wrapper<T>(T);\n\nimpl Wrapper<u8> {\n    pub fn target_fn(&self) {}\n}\n\nimpl Wrapper<u16> {\n    pub fn target_fn(&self) {}\n}\n\npub fn caller_fn(w: &Wrapper<u8>) {\n    w.target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // A closure's typed parameter binds in the closure alone: after it, `w` is the function's
        // `Vec<Thing>` parameter again, never the closure's `&Wrapper<u8>`.
        "closure_parameter_after_the_closure" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod wrapper;\n"),
                (
                    "src/wrapper.rs",
                    "pub struct Wrapper<T>(T);\n\nimpl<T> Wrapper<T> {\n    pub fn target_fn(&self) {}\n}\n\npub struct Thing;\n\npub trait Ext {\n    fn target_fn(&self);\n}\n\nimpl<T> Ext for Vec<T> {\n    fn target_fn(&self) {}\n}\n\npub fn caller_fn(w: Vec<Thing>) {\n    let check = |w: &Wrapper<u8>| w.0 > 0;\n    let _ = check;\n    w.target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // A path through a type reaches its associated function, in this crate and in a declared
        // dependency (#599).
        "crate_path_type_associated_fn" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod engine;\npub mod caller;\n"),
                (
                    "src/engine.rs",
                    "pub struct PlanEngine;\n\nimpl PlanEngine {\n    pub fn target_fn() -> Self {\n        PlanEngine\n    }\n}\n",
                ),
                (
                    "src/caller.rs",
                    "pub fn caller_fn() {\n    crate::engine::PlanEngine::target_fn();\n}\n",
                ),
            ],
            true,
        ),
        "dependency_crate_type_associated_fn" => (
            vec![
                ("Cargo.toml", DEPENDENCY_WORKSPACE),
                ("crates/engine/Cargo.toml", ENGINE),
                (
                    "crates/engine/src/lib.rs",
                    "pub struct PlanEngine;\n\nimpl PlanEngine {\n    pub fn target_fn() -> Self {\n        PlanEngine\n    }\n}\n",
                ),
                ("crates/app/Cargo.toml", APP_INHERITS_ENGINE),
                (
                    "crates/app/src/lib.rs",
                    "pub fn caller_fn() {\n    engine::PlanEngine::target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // The path names `PlanEngine`, which declares no `target_fn`; another type of the module
        // does.
        "crate_path_type_without_the_member" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod engine;\npub mod caller;\n"),
                (
                    "src/engine.rs",
                    "pub struct PlanEngine;\n\npub struct Other;\n\nimpl Other {\n    pub fn target_fn() {}\n}\n",
                ),
                (
                    "src/caller.rs",
                    "pub fn caller_fn() {\n    crate::engine::PlanEngine::target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // `pub mod r#type;` is the file `type.rs` (#543).
        "raw_identifier_module_crate_path" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "pub mod r#type;\n\npub fn caller_fn() {\n    crate::r#type::target_fn();\n}\n",
                ),
                ("src/type.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // `[lib] path = "src/app_lib.rs"` is the crate root whose `mod a;` places `src/a.rs` (#543).
        "library_path_crate_path" => (
            vec![
                (
                    "Cargo.toml",
                    "[package]\nname = \"bench\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\npath = \"src/app_lib.rs\"\n",
                ),
                (
                    "src/app_lib.rs",
                    "pub mod a;\n\npub fn caller_fn() {\n    crate::a::target_fn();\n}\n",
                ),
                ("src/a.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // `main.rs` is skipped (`.okignore`), so nothing indexed says `cli.rs` is its module
        // alone; `crate::target_fn` there is the binary's, never the library's (#554).
        "skipped_binary_root_crate_path" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (".okignore", "src/main.rs\n"),
                ("src/lib.rs", "pub fn target_fn() {}\n"),
                (
                    "src/main.rs",
                    "mod cli;\n\nfn target_fn() {}\n\nfn main() {\n    cli::caller_fn();\n}\n",
                ),
                (
                    "src/cli.rs",
                    "pub fn caller_fn() {\n    crate::target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // No crate root declares `src/bin/tool/sub.rs`: `tool.rs`'s `mod sub;` would be
        // `src/bin/sub.rs`, so its `crate::` is no binary's (#554).
        "undeclared_binary_module_crate_import" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub fn l() {}\n"),
                ("src/bin/tool.rs", "pub fn target_fn() {}\n\nfn main() {}\n"),
                (
                    "src/bin/tool/sub.rs",
                    "use crate::target_fn;\n\npub fn caller_fn() {\n    target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // `[[bin]] path = "src/cli.rs"` is a crate root whose `mod util;` places `src/util.rs`
        // (#544).
        "bin_path_target_module_path" => (
            vec![
                (
                    "Cargo.toml",
                    "[package]\nname = \"bench\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[[bin]]\nname = \"cli\"\npath = \"src/cli.rs\"\n",
                ),
                ("src/lib.rs", "pub fn l() {}\n"),
                (
                    "src/cli.rs",
                    "mod util;\n\npub fn caller_fn() {\n    crate::util::target_fn();\n}\n\nfn main() {}\n",
                ),
                ("src/util.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // `[lib] path = "lib.rs"` beside `[[bin]] path = "main.rs"`: both declare `mod util;`, so
        // `crate::target_fn` in `util.rs` is a different function in each crate (#561).
        "lib_path_beside_bin_path_shared_module" => (
            vec![
                ("Cargo.toml", LIB_AND_BIN_BESIDE),
                ("lib.rs", "mod util;\n\npub fn target_fn() {}\n"),
                (
                    "main.rs",
                    "mod util;\n\nfn target_fn() {}\n\nfn main() {\n    util::caller_fn();\n}\n",
                ),
                (
                    "util.rs",
                    "pub fn caller_fn() {\n    crate::target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // The same layout, with `util.rs` declared by the library alone: it is the library's
        // module, so `crate::target_fn` there is the library's (#561).
        "lib_path_beside_bin_path_library_module" => (
            vec![
                ("Cargo.toml", LIB_AND_BIN_BESIDE),
                ("lib.rs", "mod util;\n\npub fn target_fn() {}\n"),
                ("main.rs", "fn main() {}\n"),
                (
                    "util.rs",
                    "pub fn caller_fn() {\n    crate::target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // `[lib] path = "src/../lib.rs"` is the `lib.rs` beside `[[bin]] path = "main.rs"`, so
        // the layout of `lib_path_beside_bin_path_shared_module` holds (#572).
        "normalised_lib_path_beside_bin_path_shared_module" => (
            vec![
                (
                    "Cargo.toml",
                    "[package]\nname = \"bench\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\npath = \"src/../lib.rs\"\n\n[[bin]]\nname = \"app\"\npath = \"main.rs\"\n",
                ),
                ("lib.rs", "mod util;\n\npub fn target_fn() {}\n"),
                (
                    "main.rs",
                    "mod util;\n\nfn target_fn() {}\n\nfn main() {\n    util::caller_fn();\n}\n",
                ),
                (
                    "util.rs",
                    "pub fn caller_fn() {\n    crate::target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // `lib.rs` is skipped (`.okignore`) and declares `mod util;` as `main.rs` does, so
        // `crate::target_fn` in `util.rs` is the library's in one crate (#572).
        "skipped_library_root_shared_module" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (".okignore", "src/lib.rs\n"),
                ("src/lib.rs", "mod util;\n\npub fn target_fn() {}\n"),
                (
                    "src/main.rs",
                    "mod util;\n\nfn target_fn() {}\n\nfn main() {\n    util::caller_fn();\n}\n",
                ),
                (
                    "src/util.rs",
                    "pub fn caller_fn() {\n    crate::target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // `main.rs` mounts the library's `util.rs` with `#[path]`, so it is compiled into both
        // crates (#572).
        "path_mount_shared_with_library_module" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "mod util;\n\npub fn target_fn() {}\n"),
                (
                    "src/main.rs",
                    "#[path = \"util.rs\"]\nmod u2;\n\nfn target_fn() {}\n\nfn main() {\n    u2::caller_fn();\n}\n",
                ),
                (
                    "src/util.rs",
                    "pub fn caller_fn() {\n    crate::target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // `main.rs` is skipped (`.okignore`) and may declare `mod a;` too, but `a/inner.rs` is
        // the same file in every crate that declares `a`, so `self::inner::target_fn()` in `a.rs`
        // names one function (#576).
        "skipped_binary_root_self_path_below_shared_module" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (".okignore", "src/main.rs\n"),
                ("src/lib.rs", "mod a;\n\npub fn helper() {}\n"),
                ("src/main.rs", "mod a;\n\nfn main() {}\n"),
                (
                    "src/a.rs",
                    "mod inner;\n\npub fn caller_fn() {\n    self::inner::target_fn();\n}\n",
                ),
                ("src/a/inner.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // The same layout, from `mod tests` in `a.rs`: `super` leaves the block for `a`, and the
        // path ends below it (#576).
        "skipped_binary_root_super_path_below_shared_module" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (".okignore", "src/main.rs\n"),
                ("src/lib.rs", "mod a;\n\npub fn helper() {}\n"),
                ("src/main.rs", "mod a;\n\nfn main() {}\n"),
                (
                    "src/a.rs",
                    "mod inner;\n\n#[cfg(test)]\nmod tests {\n    fn caller_fn() {\n        super::inner::target_fn();\n    }\n}\n",
                ),
                ("src/a/inner.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // An integration test mounts the library's `sub/mod.rs` with `#[path]`, so rustc compiles
        // the `sub/child.rs` it declares into the test crate too (#576).
        "path_mounted_mod_rs_child_shared_with_test_crate" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "mod sub;\n\npub fn target_fn() {}\n"),
                ("src/sub/mod.rs", "mod child;\n"),
                (
                    "src/sub/child.rs",
                    "pub fn caller_fn() {\n    crate::target_fn();\n}\n",
                ),
                (
                    "tests/it.rs",
                    "#[path = \"../src/sub/mod.rs\"]\nmod sub;\n\nfn target_fn() {}\n\n#[test]\nfn t() {}\n",
                ),
            ],
            false,
        ),
        // The mounted `sys/mod.rs` picks its `imp` with `cfg_attr(.., path = ..)`, so the test
        // crate compiles `sys/unix.rs` too, whichever configuration it is built for (#604).
        "cfg_attr_path_module_below_mounted_mod_rs_shared_with_test_crate" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "mod sys;\n\npub fn target_fn() {}\n"),
                (
                    "src/sys/mod.rs",
                    "#[cfg_attr(unix, path = \"unix.rs\")]\n#[cfg_attr(windows, path = \"windows.rs\")]\nmod imp;\n",
                ),
                (
                    "src/sys/unix.rs",
                    "pub fn caller_fn() {\n    crate::target_fn();\n}\n",
                ),
                ("src/sys/windows.rs", "pub fn other_fn() {}\n"),
                (
                    "tests/it.rs",
                    "#[path = \"../src/sys/mod.rs\"]\nmod sys;\n\nfn target_fn() {}\n\n#[test]\nfn t() {}\n",
                ),
            ],
            false,
        ),
        // The mounted `sys/mod.rs` sets its `imp`'s path only on Windows, so elsewhere the test
        // crate compiles `imp` from its default location, `sys/imp.rs` (#608).
        "cfg_attr_default_location_below_mounted_mod_rs_shared_with_test_crate" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod sys;\nmod common;\n\npub fn target_fn() {}\n",
                ),
                (
                    "src/sys/mod.rs",
                    "#[cfg_attr(windows, path = \"../common.rs\")]\nmod imp;\n",
                ),
                (
                    "src/sys/imp.rs",
                    "pub fn caller_fn() {\n    crate::target_fn();\n}\n",
                ),
                ("src/common.rs", "pub fn other_fn() {}\n"),
                (
                    "tests/it.rs",
                    "#[path = \"../src/sys/mod.rs\"]\nmod sys;\n\nfn target_fn() {}\n\n#[test]\nfn t() {}\n",
                ),
            ],
            false,
        ),
        // Unless its `cfg_attr` condition holds, `imp` is `sys/imp.rs`, whose `super` is `sys`
        // (#608).
        "cfg_attr_default_location_super_path" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "mod sys;\n"),
                (
                    "src/sys/mod.rs",
                    "#[cfg_attr(windows, path = \"win.rs\")]\nmod imp;\n\npub fn target_fn() {}\n",
                ),
                (
                    "src/sys/imp.rs",
                    "pub fn caller_fn() {\n    super::target_fn();\n}\n",
                ),
                ("src/sys/win.rs", "pub fn other_fn() {}\n"),
            ],
            true,
        ),
        // `cfg_attr(all(), ..)` holds on every build, so `imp` is always `sys/x.rs` and the
        // leftover `sys/imp.rs` is never compiled (#613).
        "cfg_attr_all_path_leaves_no_default_location" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod sys;\n\npub fn caller_fn() {\n    crate::sys::imp::target_fn();\n}\n",
                ),
                (
                    "src/sys/mod.rs",
                    "#[cfg_attr(all(), path = \"x.rs\")]\npub mod imp;\n",
                ),
                ("src/sys/imp.rs", "pub fn target_fn() {}\n"),
                ("src/sys/x.rs", "pub fn other_fn() {}\n"),
            ],
            false,
        ),
        // `unix` beside `not(unix)` covers every build, so `imp` is `sys/u.rs` or `sys/o.rs` and
        // never the leftover `sys/imp.rs`; the call reaches each alternative, and proves
        // neither (#613).
        "cfg_attr_complementary_paths_leave_no_default_location" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod sys;\n\npub fn caller_fn() {\n    crate::sys::imp::target_fn();\n}\n",
                ),
                (
                    "src/sys/mod.rs",
                    "#[cfg_attr(unix, path = \"u.rs\")]\n#[cfg_attr(not(unix), path = \"o.rs\")]\npub mod imp;\n",
                ),
                ("src/sys/imp.rs", "pub fn target_fn() {}\n"),
                ("src/sys/u.rs", "pub fn target_fn() {}\n"),
                ("src/sys/o.rs", "pub fn target_fn() {}\n"),
            ],
            false,
        ),
        // `imp` is `sys/imp.rs` unless the condition holds, and `sys/win.rs` when it does: a
        // path into it proves neither file's `target_fn` (#613).
        "cfg_attr_path_beside_default_location_alternatives" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod sys;\n\npub fn caller_fn() {\n    crate::sys::imp::target_fn();\n}\n",
                ),
                (
                    "src/sys/mod.rs",
                    "#[cfg_attr(windows, path = \"win.rs\")]\npub mod imp;\n",
                ),
                ("src/sys/imp.rs", "pub fn target_fn() {}\n"),
                ("src/sys/win.rs", "pub fn target_fn() {}\n"),
            ],
            false,
        ),
        // The `#[cfg]` spelling of the same choice: two `mod imp;` items, one at the default
        // location and one moved by `#[path]` (#613).
        "cfg_gated_mod_items_alternatives" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod sys;\n\npub fn caller_fn() {\n    crate::sys::imp::target_fn();\n}\n",
                ),
                (
                    "src/sys/mod.rs",
                    "#[cfg(not(windows))]\npub mod imp;\n#[cfg(windows)]\n#[path = \"win.rs\"]\npub mod imp;\n",
                ),
                ("src/sys/imp.rs", "pub fn target_fn() {}\n"),
                ("src/sys/win.rs", "pub fn target_fn() {}\n"),
            ],
            false,
        ),
        // A file compiled only with one alternative fixes the choice for paths that stay below
        // it: `self::inner` in `sys/imp.rs` is `sys/imp/inner.rs`, though `sys/win.rs` has an
        // `inner` of its own (#613).
        "cfg_attr_alternative_own_subtree_path" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "mod sys;\n"),
                (
                    "src/sys/mod.rs",
                    "#[cfg_attr(windows, path = \"win.rs\")]\npub mod imp;\n",
                ),
                (
                    "src/sys/imp.rs",
                    "mod inner;\n\npub fn caller_fn() {\n    self::inner::target_fn();\n}\n",
                ),
                ("src/sys/imp/inner.rs", "pub fn target_fn() {}\n"),
                ("src/sys/win.rs", "mod inner;\n"),
                ("src/sys/inner.rs", "pub fn other_fn() {}\n"),
            ],
            true,
        ),
        // An import through a module whose file configuration selects reads as its path does:
        // `use crate::sys::imp::target_fn;` names `target_fn` of `sys/imp.rs` or `sys/win.rs`
        // and proves neither (#615).
        "cfg_attr_item_import_alternatives" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod sys;\nuse crate::sys::imp::target_fn;\n\npub fn caller_fn() {\n    target_fn();\n}\n",
                ),
                (
                    "src/sys/mod.rs",
                    "#[cfg_attr(windows, path = \"win.rs\")]\npub mod imp;\n",
                ),
                ("src/sys/imp.rs", "pub fn target_fn() {}\n"),
                ("src/sys/win.rs", "pub fn target_fn() {}\n"),
            ],
            false,
        ),
        // `use crate::sys::imp;` names either file, so `imp::target_fn()` proves neither (#615).
        "cfg_attr_module_import_alternatives" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod sys;\nuse crate::sys::imp;\n\npub fn caller_fn() {\n    imp::target_fn();\n}\n",
                ),
                (
                    "src/sys/mod.rs",
                    "#[cfg_attr(windows, path = \"win.rs\")]\npub mod imp;\n",
                ),
                ("src/sys/imp.rs", "pub fn target_fn() {}\n"),
                ("src/sys/win.rs", "pub fn target_fn() {}\n"),
            ],
            false,
        ),
        // The `#[cfg]` spelling of the same choice, through an item import (#615).
        "cfg_gated_item_import_alternatives" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod sys;\nuse crate::sys::imp::target_fn;\n\npub fn caller_fn() {\n    target_fn();\n}\n",
                ),
                (
                    "src/sys/mod.rs",
                    "#[cfg(not(windows))]\npub mod imp;\n#[cfg(windows)]\n#[path = \"win.rs\"]\npub mod imp;\n",
                ),
                ("src/sys/imp.rs", "pub fn target_fn() {}\n"),
                ("src/sys/win.rs", "pub fn target_fn() {}\n"),
            ],
            false,
        ),
        // A glob into such a module binds no call: nothing reaches the default file alone
        // (#615).
        "cfg_attr_glob_import_no_default_location" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod sys;\nuse crate::sys::imp::*;\n\npub fn caller_fn() {\n    target_fn();\n}\n",
                ),
                (
                    "src/sys/mod.rs",
                    "#[cfg_attr(windows, path = \"win.rs\")]\npub mod imp;\n",
                ),
                ("src/sys/imp.rs", "pub fn target_fn() {}\n"),
                ("src/sys/win.rs", "pub fn target_fn() {}\n"),
            ],
            false,
        ),
        // A binary's crate-name import reaches `target_fn` through `sys`'s `pub use
        // imp::target_fn;`, which makes no choice of `imp`'s file (#615).
        "cfg_attr_crate_name_reexport_import_alternatives" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod sys;\n"),
                (
                    "src/sys/mod.rs",
                    "#[cfg_attr(windows, path = \"win.rs\")]\npub mod imp;\npub use imp::target_fn;\n",
                ),
                ("src/sys/imp.rs", "pub fn target_fn() {}\n"),
                ("src/sys/win.rs", "pub fn target_fn() {}\n"),
                (
                    "src/bin/tool.rs",
                    "use bench::sys::target_fn;\n\npub fn caller_fn() {\n    target_fn();\n}\n\nfn main() {\n    caller_fn();\n}\n",
                ),
            ],
            false,
        ),
        // `imp` is `src/other.rs`, which `mod other;` also declares, or `src/sys/imp.rs`: the
        // import keeps both candidates (#616).
        "cfg_attr_import_alternative_declared_elsewhere" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod other;\nmod sys;\nuse crate::sys::imp::target_fn;\n\npub fn caller_fn() {\n    target_fn();\n}\n",
                ),
                (
                    "src/sys/mod.rs",
                    "#[cfg_attr(unix, path = \"../other.rs\")]\npub mod imp;\n",
                ),
                ("src/sys/imp.rs", "pub fn target_fn() {}\n"),
                ("src/other.rs", "pub fn target_fn() {}\n"),
            ],
            false,
        ),
        // An import written in `sys/imp.rs` that stays below `imp` is proven: that file is
        // compiled only when `imp` is (#615).
        "cfg_attr_alternative_own_subtree_import" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "mod sys;\n"),
                (
                    "src/sys/mod.rs",
                    "#[cfg_attr(windows, path = \"win.rs\")]\npub mod imp;\n",
                ),
                (
                    "src/sys/imp.rs",
                    "mod inner;\nuse self::inner::target_fn;\n\npub fn caller_fn() {\n    target_fn();\n}\n",
                ),
                ("src/sys/imp/inner.rs", "pub fn target_fn() {}\n"),
                ("src/sys/win.rs", "mod inner;\n"),
                ("src/sys/inner.rs", "pub fn other_fn() {}\n"),
            ],
            true,
        ),
        // `sys/unix/mod.rs`, which a `path` attribute mounts, is compiled only when `imp` is that
        // file, so its path into `imp` names its own `util`, proven (#624).
        "cfg_attr_mounted_alternative_own_path" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "mod sys;\n"),
                ("src/sys/mod.rs", CFG_ATTR_MOUNTED_PAIR),
                (
                    "src/sys/unix/mod.rs",
                    "pub mod util;\n\npub fn caller_fn() {\n    crate::sys::imp::util::target_fn();\n}\n",
                ),
                ("src/sys/unix/util.rs", "pub fn target_fn() {}\n"),
                ("src/sys/other/mod.rs", "pub mod util;\n"),
                ("src/sys/other/util.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // The same call through an import written in the mounted file (#624).
        "cfg_attr_mounted_alternative_own_import" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "mod sys;\n"),
                ("src/sys/mod.rs", CFG_ATTR_MOUNTED_PAIR),
                (
                    "src/sys/unix/mod.rs",
                    "pub mod util;\nuse crate::sys::imp::util::target_fn;\n\npub fn caller_fn() {\n    target_fn();\n}\n",
                ),
                ("src/sys/unix/util.rs", "pub fn target_fn() {}\n"),
                ("src/sys/other/mod.rs", "pub mod util;\n"),
                ("src/sys/other/util.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // `sys/common.rs` is mounted by both alternatives, so it is compiled with either and its
        // call keeps a candidate in each (#624).
        "cfg_attr_file_both_alternatives_mount" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "mod sys;\n"),
                ("src/sys/mod.rs", CFG_ATTR_MOUNTED_PAIR),
                (
                    "src/sys/common.rs",
                    "pub fn caller_fn() {\n    crate::sys::imp::util::target_fn();\n}\n",
                ),
                (
                    "src/sys/unix/mod.rs",
                    "#[path = \"../common.rs\"]\npub mod common;\npub mod util;\n",
                ),
                ("src/sys/unix/util.rs", "pub fn target_fn() {}\n"),
                (
                    "src/sys/other/mod.rs",
                    "#[path = \"../common.rs\"]\npub mod common;\npub mod util;\n",
                ),
                ("src/sys/other/util.rs", "pub fn target_fn() {}\n"),
            ],
            false,
        ),
        // A choice nested in the mounted alternative leaves that alternative's two files, and
        // none of the placed default's (#624).
        "cfg_attr_nested_choice_in_mounted_alternative" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "mod sys;\n"),
                (
                    "src/sys/mod.rs",
                    "#[cfg_attr(windows, path = \"win/mod.rs\")]\npub mod imp;\n",
                ),
                ("src/sys/imp/mod.rs", "pub mod util;\n"),
                ("src/sys/imp/util.rs", "pub fn target_fn() {}\n"),
                (
                    "src/sys/win/mod.rs",
                    "#[cfg_attr(target_arch = \"x86\", path = \"util32.rs\")]\npub mod util;\n\npub fn caller_fn() {\n    crate::sys::imp::util::target_fn();\n}\n",
                ),
                ("src/sys/win/util.rs", "pub fn target_fn() {}\n"),
                ("src/sys/win/util32.rs", "pub fn target_fn() {}\n"),
            ],
            false,
        ),
        // The crate root mounts the mounted alternative's `util.rs` a second time, so it is
        // compiled whichever file `imp` is, and its `crate::sys::imp::target_fn()` keeps a
        // candidate in each alternative (#624).
        "cfg_attr_mounted_alternative_file_mounted_again" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod sys;\n#[path = \"sys/unix/util.rs\"]\nmod uu;\n",
                ),
                ("src/sys/mod.rs", CFG_ATTR_MOUNTED_PAIR),
                ("src/sys/unix/mod.rs", CFG_ATTR_BACKEND),
                ("src/sys/unix/util.rs", CFG_ATTR_UTIL_CALLER),
                ("src/sys/other/mod.rs", CFG_ATTR_BACKEND),
                ("src/sys/other/util.rs", "pub fn other_fn() {}\n"),
            ],
            false,
        ),
        // The same for a file below the placed default alternative, which the placed tree alone
        // would prove (#624).
        "cfg_attr_default_alternative_file_mounted_again" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod sys;\n#[path = \"sys/imp/util.rs\"]\nmod uu;\n",
                ),
                (
                    "src/sys/mod.rs",
                    "#[cfg_attr(windows, path = \"win/mod.rs\")]\npub mod imp;\n",
                ),
                ("src/sys/imp/mod.rs", CFG_ATTR_BACKEND),
                ("src/sys/imp/util.rs", CFG_ATTR_UTIL_CALLER),
                ("src/sys/win/mod.rs", CFG_ATTR_BACKEND),
                ("src/sys/win/util.rs", "pub fn other_fn() {}\n"),
            ],
            false,
        ),
        // A path whose first segment is a module the calling file declares starts from the
        // caller's module, as `self::` does (#626).
        "module_in_scope_path" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", MODULE_IN_SCOPE_CALLER),
                ("src/sys/mod.rs", "pub mod imp;\n"),
                ("src/sys/imp.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // From `a::b`, `sys` is `a::b::sys`, not the crate root's `sys` (#626).
        "module_in_scope_nested_module" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "mod a;\nmod sys;\n"),
                ("src/sys.rs", "pub fn target_fn() {}\n"),
                ("src/a/mod.rs", "pub mod b;\n"),
                (
                    "src/a/b.rs",
                    "mod sys;\n\npub fn caller_fn() {\n    sys::target_fn();\n}\n",
                ),
                ("src/a/b/sys.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // `mod tests { use super::*; }` sees the modules its parent declares (#626).
        "module_in_scope_super_glob" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod sys;\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    fn caller_fn() {\n        sys::target_fn();\n    }\n}\n",
                ),
                ("src/sys.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // A path through a type of such a module reaches its associated function (#626).
        "module_in_scope_type_path" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod sys;\n\npub fn caller_fn() {\n    sys::Engine::target_fn();\n}\n",
                ),
                (
                    "src/sys.rs",
                    "pub struct Engine;\n\nimpl Engine {\n    pub fn target_fn() {}\n}\n",
                ),
            ],
            true,
        ),
        // A block import of the name shadows the module the file declares (#626).
        "module_in_scope_shadowed_by_block_import" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod alt;\nmod sys;\n\npub fn caller_fn() {\n    use crate::alt as sys;\n    sys::target_fn();\n}\n",
                ),
                ("src/alt.rs", "pub fn target_fn() {}\n"),
                ("src/sys.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // Inside the placed default alternative of a choice, a path into a module that file
        // declares names that file's module alone (#626, #624).
        "module_in_scope_inside_default_alternative" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "mod sys;\n"),
                (
                    "src/sys/mod.rs",
                    "#[cfg_attr(windows, path = \"win/mod.rs\")]\npub mod imp;\n",
                ),
                (
                    "src/sys/imp/mod.rs",
                    "pub mod util;\n\npub fn caller_fn() {\n    util::target_fn();\n}\n",
                ),
                ("src/sys/imp/util.rs", "pub fn target_fn() {}\n"),
                ("src/sys/win/mod.rs", "pub mod util;\n"),
                ("src/sys/win/util.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // A path whose first segment an import binds reads through the import (#626).
        "module_imported_path" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "mod other;\nmod sys;\n"),
                (
                    "src/other.rs",
                    "use crate::sys;\n\npub fn caller_fn() {\n    sys::imp::target_fn();\n}\n",
                ),
                ("src/sys/mod.rs", "pub mod imp;\n"),
                ("src/sys/imp.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // `sys` is declared by the crate root, not by `caller.rs`, so it is not in scope there.
        "module_not_in_scope_in_child_file" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "mod caller;\nmod sys;\n"),
                (
                    "src/caller.rs",
                    "pub fn caller_fn() {\n    sys::target_fn();\n}\n",
                ),
                ("src/sys.rs", "pub fn target_fn() {}\n"),
            ],
            false,
        ),
        // The package also depends on a crate named `sys`, so the path may start from either
        // and proves nothing (#626).
        "module_in_scope_shadows_extern_crate" => (
            vec![
                (
                    "Cargo.toml",
                    "[package]\nname = \"bench\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nsys = \"1\"\n",
                ),
                ("src/lib.rs", MODULE_IN_SCOPE_CALLER),
                ("src/sys/mod.rs", "pub mod imp;\n"),
                ("src/sys/imp.rs", "pub fn target_fn() {}\n"),
            ],
            false,
        ),
        // A path through a module in scope into a choice keeps a candidate in each file (#626,
        // #613).
        "module_in_scope_cfg_attr_choice" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", MODULE_IN_SCOPE_CALLER),
                (
                    "src/sys/mod.rs",
                    "#[cfg_attr(windows, path = \"win.rs\")]\npub mod imp;\n",
                ),
                ("src/sys/imp.rs", "pub fn target_fn() {}\n"),
                ("src/sys/win.rs", "pub fn target_fn() {}\n"),
            ],
            false,
        ),
        // A `use` path whose first segment is a module the file declares is that `self::` path
        // (#632).
        "use_through_module_in_scope" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", MODULE_IN_SCOPE_USE),
                ("src/sys/mod.rs", "pub mod imp;\n"),
                ("src/sys/imp.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // So it is in a function body, which sees the module's items (#632).
        "use_through_module_in_scope_in_function_body" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod sys;\n\npub fn caller_fn() {\n    use sys::imp::target_fn;\n    target_fn();\n}\n",
                ),
                ("src/sys/mod.rs", "pub mod imp;\n"),
                ("src/sys/imp.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // The package also depends on a crate named `sys`: the path may start from either (#632).
        "use_through_module_in_scope_shadows_extern_crate" => (
            vec![
                (
                    "Cargo.toml",
                    "[package]\nname = \"bench\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nsys = \"1\"\n",
                ),
                ("src/lib.rs", MODULE_IN_SCOPE_USE),
                ("src/sys/mod.rs", "pub mod imp;\n"),
                ("src/sys/imp.rs", "pub fn target_fn() {}\n"),
            ],
            false,
        ),
        // `sys` is declared by the crate root, not by `caller.rs`, so its `use` cannot start there.
        "use_through_module_not_in_scope_in_child_file" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "mod caller;\nmod sys;\n"),
                (
                    "src/caller.rs",
                    "use sys::target_fn;\n\npub fn caller_fn() {\n    target_fn();\n}\n",
                ),
                ("src/sys.rs", "pub fn target_fn() {}\n"),
            ],
            false,
        ),
        // Such a `use` into a choice keeps a candidate in each file (#632, #615).
        "use_through_module_in_scope_cfg_attr_choice" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", MODULE_IN_SCOPE_USE),
                (
                    "src/sys/mod.rs",
                    "#[cfg_attr(windows, path = \"win.rs\")]\npub mod imp;\n",
                ),
                ("src/sys/imp.rs", "pub fn target_fn() {}\n"),
                ("src/sys/win.rs", "pub fn target_fn() {}\n"),
            ],
            false,
        ),
        // A relative path written in a `path`-mounted alternative reads that alternative (#633).
        "relative_path_inside_mounted_alternative" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "mod sys;\n"),
                (
                    "src/sys/mod.rs",
                    "#[cfg_attr(unix, path = \"unix/mod.rs\")]\n#[cfg_attr(not(unix), path = \"other/mod.rs\")]\npub mod imp;\n",
                ),
                (
                    "src/sys/unix/mod.rs",
                    "pub mod util;\n\npub fn caller_fn() {\n    util::target_fn();\n}\n",
                ),
                ("src/sys/unix/util.rs", "pub fn target_fn() {}\n"),
                ("src/sys/other/mod.rs", "pub mod util;\n"),
                ("src/sys/other/util.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // `super` from that alternative is the module declaring the choice (#633).
        "super_path_inside_mounted_alternative" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "mod sys;\n"),
                (
                    "src/sys/mod.rs",
                    "#[cfg_attr(windows, path = \"win/mod.rs\")]\npub mod imp;\n\npub fn target_fn() {}\n",
                ),
                ("src/sys/imp/mod.rs", "pub fn local() {}\n"),
                (
                    "src/sys/win/mod.rs",
                    "pub fn caller_fn() {\n    super::target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // A file both alternatives mount is compiled with either, so its relative path reaches a
        // file of each and proves neither (#633).
        "relative_path_in_file_both_alternatives_mount" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "mod sys;\n"),
                (
                    "src/sys/mod.rs",
                    "#[cfg_attr(unix, path = \"unix/mod.rs\")]\n#[cfg_attr(not(unix), path = \"other/mod.rs\")]\npub mod imp;\n",
                ),
                (
                    "src/sys/unix/mod.rs",
                    "#[path = \"../common.rs\"]\nmod common;\npub mod util;\n",
                ),
                (
                    "src/sys/other/mod.rs",
                    "#[path = \"../common.rs\"]\nmod common;\npub mod util;\n",
                ),
                ("src/sys/unix/util.rs", "pub fn target_fn() {}\n"),
                ("src/sys/other/util.rs", "pub fn target_fn() {}\n"),
                (
                    "src/sys/common.rs",
                    "pub fn caller_fn() {\n    super::util::target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // `mod sys;` inside an inline `mod b` is `src/b/sys.rs`, reached from the block (#633).
        "module_file_inside_inline_module" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "pub mod b {\n    mod sys;\n\n    pub fn caller_fn() {\n        sys::target_fn();\n    }\n}\n",
                ),
                ("src/b/sys.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // A `path` on the block moves the files below it, so `src/b/sys.rs` is not the module.
        "module_file_inside_inline_module_with_path" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "#[path = \"elsewhere\"]\npub mod b {\n    mod sys;\n\n    pub fn caller_fn() {\n        sys::target_fn();\n    }\n}\n",
                ),
                ("src/b/sys.rs", "pub fn target_fn() {}\n"),
                ("src/elsewhere/sys.rs", "pub fn target_fn() {}\n"),
            ],
            false,
        ),
        // In the 2015 edition a `use` path starts at the crate root, so `use sys::target_fn;` in
        // `src/a.rs` is the crate root's `sys`, not the `sys` `a.rs` declares (#632).
        "use_in_2015_edition_starts_at_crate_root" => (
            vec![
                (
                    "Cargo.toml",
                    "[package]\nname = \"bench\"\nversion = \"0.1.0\"\nedition = \"2015\"\n",
                ),
                ("src/lib.rs", "mod a;\nmod sys;\n"),
                ("src/sys.rs", "pub fn target_fn() {}\n"),
                ("src/a.rs", EDITION_CALLER),
                ("src/a/sys.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // A package that sets no edition is 2015 (#632).
        "use_without_edition_starts_at_crate_root" => (
            vec![
                (
                    "Cargo.toml",
                    "[package]\nname = \"bench\"\nversion = \"0.1.0\"\n",
                ),
                ("src/lib.rs", "mod a;\nmod sys;\n"),
                ("src/sys.rs", "pub fn target_fn() {}\n"),
                ("src/a.rs", EDITION_CALLER),
                ("src/a/sys.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // An edition inherited from `[workspace.package]` is read: 2021 looks `sys` up in scope
        // (#632).
        "use_with_inherited_edition_starts_in_scope" => (
            vec![
                (
                    "Cargo.toml",
                    "[workspace]\n\n[workspace.package]\nedition = \"2021\"\n\n[package]\nname = \"bench\"\nversion = \"0.1.0\"\nedition.workspace = true\n",
                ),
                ("src/lib.rs", "mod a;\nmod sys;\n"),
                ("src/sys.rs", "pub fn target_fn() {}\n"),
                ("src/a.rs", EDITION_CALLER),
                ("src/a/sys.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // A method call on a type imported through a configuration-selected module reaches the
        // method in each file (#625).
        "cfg_attr_imported_type_method_alternatives" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod sys;\nuse crate::sys::imp::Engine;\n\npub fn caller_fn(engine: &Engine) {\n    engine.target_fn();\n}\n",
                ),
                (
                    "src/sys/mod.rs",
                    "#[cfg_attr(windows, path = \"win.rs\")]\npub mod imp;\n",
                ),
                ("src/sys/imp.rs", CFG_ATTR_ENGINE),
                ("src/sys/win.rs", CFG_ATTR_ENGINE),
            ],
            false,
        ),
        // The same method call written below the mounted alternative reaches that file's method,
        // proven (#624, #625).
        "cfg_attr_mounted_alternative_imported_type_method" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "mod sys;\n"),
                (
                    "src/sys/mod.rs",
                    "#[cfg_attr(windows, path = \"win/mod.rs\")]\npub mod imp;\n",
                ),
                ("src/sys/imp/mod.rs", CFG_ATTR_ENGINE),
                (
                    "src/sys/win/mod.rs",
                    "pub mod user;\npub struct Engine;\n\nimpl Engine {\n    pub fn target_fn(&self) {}\n}\n",
                ),
                (
                    "src/sys/win/user.rs",
                    "use crate::sys::imp::Engine;\n\npub fn caller_fn(engine: &Engine) {\n    engine.target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // A receiver typed by a `crate::` path reads the type through the path (#637).
        "crate_path_type_receiver" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "pub mod model;\n\npub fn caller_fn(value: crate::model::Engine) {\n    value.target_fn();\n}\n",
                ),
                ("src/model.rs", CFG_ATTR_ENGINE),
            ],
            true,
        ),
        // So does one typed by a `super::` path from a child module's file (#637).
        "super_path_type_receiver" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod model;\n"),
                (
                    "src/model.rs",
                    "pub mod user;\n\npub struct Engine;\n\nimpl Engine {\n    pub fn target_fn(&self) {}\n}\n",
                ),
                (
                    "src/model/user.rs",
                    "pub fn caller_fn(value: &super::Engine) {\n    value.target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // A `crate::` path through a module whose file configuration selects keeps a candidate
        // in each file (#637, #625).
        "crate_path_type_receiver_cfg_attr_choice" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod sys;\n\npub fn caller_fn(value: &crate::sys::imp::Engine) {\n    value.target_fn();\n}\n",
                ),
                (
                    "src/sys/mod.rs",
                    "#[cfg_attr(windows, path = \"win.rs\")]\npub mod imp;\n",
                ),
                ("src/sys/imp.rs", CFG_ATTR_ENGINE),
                ("src/sys/win.rs", CFG_ATTR_ENGINE),
            ],
            false,
        ),
        // The same path written below the mounted alternative names that file's type (#637,
        // #624).
        "crate_path_type_receiver_inside_mounted_alternative" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "mod sys;\n"),
                (
                    "src/sys/mod.rs",
                    "#[cfg_attr(windows, path = \"win/mod.rs\")]\npub mod imp;\n",
                ),
                ("src/sys/imp/mod.rs", CFG_ATTR_ENGINE),
                (
                    "src/sys/win/mod.rs",
                    "pub mod user;\npub struct Engine;\n\nimpl Engine {\n    pub fn target_fn(&self) {}\n}\n",
                ),
                (
                    "src/sys/win/user.rs",
                    "pub fn caller_fn(engine: &crate::sys::imp::Engine) {\n    engine.target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // A `crate::` path to a module that does not exist names no type, though a type of the
        // name exists elsewhere (#637).
        "crate_path_type_receiver_missing_module" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "pub mod model;\n\npub fn caller_fn(value: crate::missing::Engine) {\n    value.target_fn();\n}\n",
                ),
                ("src/model.rs", CFG_ATTR_ENGINE),
            ],
            false,
        ),
        // A method call through a struct field of an imported type reads the field's declared
        // type (#630).
        "struct_field_of_imported_type" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", STRUCT_FIELD_HOLDER),
                ("src/engine.rs", CFG_ATTR_ENGINE),
            ],
            true,
        ),
        // So does one through a field of a parameter whose type is known (#630).
        "struct_field_through_parameter" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "mod engine;\nmod holder;\nmod user;\n"),
                ("src/engine.rs", CFG_ATTR_ENGINE),
                (
                    "src/holder.rs",
                    "use crate::engine::Engine;\n\npub struct Holder {\n    pub engine: Engine,\n}\n",
                ),
                (
                    "src/user.rs",
                    "use crate::holder::Holder;\n\npub fn caller_fn(holder: &Holder) {\n    holder.engine.target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // The field's type is named where the struct is declared, not where the call is: the
        // caller's own `Engine` is not the field's (#630).
        "struct_field_type_read_in_declaring_file" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "mod engine;\nmod holder;\nmod user;\n"),
                ("src/engine.rs", CFG_ATTR_ENGINE),
                (
                    "src/holder.rs",
                    "use crate::engine::Engine;\n\npub struct Holder {\n    pub engine: Engine,\n}\n",
                ),
                (
                    "src/user.rs",
                    "use crate::holder::Holder;\n\npub struct Engine;\n\nimpl Engine {\n    pub fn target_fn(&self) {}\n}\n\npub fn caller_fn(holder: &Holder) {\n    holder.engine.target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // A field declared twice under `#[cfg]`, with a different type each time, is not one
        // receiver type (#630).
        "struct_field_declared_per_configuration" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod engine;\nmod other;\n\npub struct Holder {\n    #[cfg(unix)]\n    engine: engine::Engine,\n    #[cfg(not(unix))]\n    engine: other::Engine,\n}\n\nimpl Holder {\n    pub fn caller_fn(&self) {\n        self.engine.target_fn();\n    }\n}\n",
                ),
                ("src/engine.rs", CFG_ATTR_ENGINE),
                ("src/other.rs", CFG_ATTR_ENGINE),
            ],
            false,
        ),
        // A field whose type the index cannot resolve reaches no method of the name (#630).
        "struct_field_of_unresolved_type" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod engine;\n\npub struct Holder {\n    engine: Missing,\n}\n\nimpl Holder {\n    pub fn caller_fn(&self) {\n        self.engine.target_fn();\n    }\n}\n",
                ),
                ("src/engine.rs", CFG_ATTR_ENGINE),
            ],
            false,
        ),
        // A field typed by a type parameter of the struct has no declared type to read (#630).
        "struct_field_of_generic_type" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod engine;\nuse crate::engine::Engine;\n\npub struct Holder<T> {\n    engine: T,\n}\n\nimpl Holder<Engine> {\n    pub fn caller_fn(&self) {\n        self.engine.target_fn();\n    }\n}\n",
                ),
                ("src/engine.rs", CFG_ATTR_ENGINE),
            ],
            false,
        ),
        // A method call sees through `Box<Engine>` to the `Engine` it holds (#639).
        "struct_field_of_boxed_type" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", holder!("", "Box<Engine>")),
                ("src/engine.rs", CFG_ATTR_ENGINE),
            ],
            true,
        ),
        // A field typed by an alias of `Engine` (#639).
        "struct_field_of_aliased_type" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod engine;\nuse crate::engine::Store;\n\npub struct Holder {\n    engine: Store,\n}\n\nimpl Holder {\n    pub fn caller_fn(&self) {\n        self.engine.target_fn();\n    }\n}\n",
                ),
                ("src/engine.rs", ALIASED_ENGINE),
            ],
            true,
        ),
        // A field typed by an alias of `Arc<Engine>`, read where the alias is declared (#639).
        "struct_field_of_alias_to_arc" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod engine;\nuse crate::engine::Shared;\n\npub struct Holder {\n    engine: Shared,\n}\n\nimpl Holder {\n    pub fn caller_fn(&self) {\n        self.engine.target_fn();\n    }\n}\n",
                ),
                ("src/engine.rs", ALIASED_ENGINE),
            ],
            true,
        ),
        // `Rc<Engine>` and `Arc<Engine>` fields (#639).
        "struct_field_of_rc_type" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", holder!("use std::rc::Rc;\n", "Rc<Engine>")),
                ("src/engine.rs", CFG_ATTR_ENGINE),
            ],
            true,
        ),
        "struct_field_of_arc_type" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", holder!("use std::sync::Arc;\n", "Arc<Engine>")),
                ("src/engine.rs", CFG_ATTR_ENGINE),
            ],
            true,
        ),
        // `clone` is `Rc`'s, by method call and by path, though `Engine` declares one (#639).
        "struct_field_rc_clone_is_the_pointers" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod engine;\nuse crate::engine::Engine;\nuse std::rc::Rc;\n\npub struct Holder {\n    engine: Rc<Engine>,\n}\n\nimpl Holder {\n    pub fn caller_fn(&self) {\n        let _ = Rc::clone(&self.engine);\n        let _ = self.engine.clone();\n    }\n}\n",
                ),
                ("src/engine.rs", POINTER_NAMED_ENGINE),
            ],
            false,
        ),
        // So is `strong_count`, which is `Arc`'s associated function (#639).
        "struct_field_arc_strong_count_is_the_pointers" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod engine;\nuse crate::engine::Engine;\nuse std::sync::Arc;\n\npub struct Holder {\n    engine: Arc<Engine>,\n}\n\nimpl Holder {\n    pub fn caller_fn(&self) {\n        let _ = Arc::strong_count(&self.engine);\n        let _ = self.engine.strong_count();\n    }\n}\n",
                ),
                ("src/engine.rs", POINTER_NAMED_ENGINE),
            ],
            false,
        ),
        // A `Mutex` is not seen through: `lock` is the mutex's, and the guard it returns is
        // nothing the index reads (#639).
        "struct_field_mutex_lock_is_not_unwrapped" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod engine;\nuse crate::engine::Engine;\nuse std::sync::Mutex;\n\npub struct Holder {\n    engine: Mutex<Engine>,\n}\n\nimpl Holder {\n    pub fn caller_fn(&self) {\n        let _ = self.engine.lock();\n        self.engine.lock().unwrap().target_fn();\n    }\n}\n",
                ),
                ("src/engine.rs", POINTER_NAMED_ENGINE),
            ],
            false,
        ),
        // A trait the index does not know may be in scope, and implemented for `Arc` (#639).
        "struct_field_arc_with_unknown_trait_in_scope" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    holder!("use outside::EngineExt;\nuse std::sync::Arc;\n", "Arc<Engine>"),
                ),
                ("src/engine.rs", CFG_ATTR_ENGINE),
            ],
            false,
        ),
        // A blanket `impl` of a trait in scope gives `Arc<Engine>` a `target_fn` before
        // `Engine`'s (#639).
        "struct_field_arc_blanket_trait_method" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    holder!(
                        "mod ext;\nuse crate::ext::Ext;\nuse std::sync::Arc;\n",
                        "Arc<Engine>"
                    ),
                ),
                ("src/engine.rs", CFG_ATTR_ENGINE),
                (
                    "src/ext.rs",
                    "pub trait Ext {\n    fn target_fn(&self);\n}\n\nimpl<T> Ext for T {\n    fn target_fn(&self) {}\n}\n",
                ),
            ],
            false,
        ),
        // `Run::target_fn` takes `self` by value, which rustc tries before the inherent method
        // taking `&self`, and `Run` is in scope (#639).
        "struct_field_by_value_trait_method_first" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod engine;\nuse crate::engine::{Engine, Run};\n\npub struct Holder {\n    engine: Engine,\n}\n\nimpl Holder {\n    pub fn caller_fn(&self) {\n        self.engine.target_fn();\n    }\n}\n",
                ),
                (
                    "src/engine.rs",
                    "#[derive(Clone, Copy)]\npub struct Engine;\n\nimpl Engine {\n    pub fn target_fn(&self) {}\n}\n\npub trait Run {\n    fn target_fn(self);\n}\n\nimpl Run for Engine {\n    fn target_fn(self) {}\n}\n",
                ),
            ],
            false,
        ),
        // A local built by a tuple struct's constructor, and one bound to a unit struct (#654).
        "tuple_struct_constructor_local" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod engine;\nuse crate::engine::Engine;\n\npub fn caller_fn() {\n    let engine = Engine(1);\n    engine.target_fn();\n}\n",
                ),
                (
                    "src/engine.rs",
                    "pub struct Engine(pub u8);\n\nimpl Engine {\n    pub fn target_fn(&self) {}\n}\n",
                ),
            ],
            true,
        ),
        "unit_struct_value_local" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod engine;\nuse crate::engine::Engine;\n\npub fn caller_fn() {\n    let engine = Engine;\n    engine.target_fn();\n}\n",
                ),
                ("src/engine.rs", CFG_ATTR_ENGINE),
            ],
            true,
        ),
        // A tuple struct's name, as a value, is its constructor, not an instance (#654).
        "tuple_struct_constructor_value_is_not_an_instance" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod engine;\nuse crate::engine::Engine;\n\npub fn caller_fn() {\n    let engine = Engine;\n    engine.target_fn();\n}\n",
                ),
                (
                    "src/engine.rs",
                    "pub struct Engine(pub u8);\n\nimpl Engine {\n    pub fn target_fn(&self) {}\n}\n",
                ),
            ],
            false,
        ),
        // An associated function through an alias of an enum (#654).
        "enum_alias_associated_function_path" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod shapes;\nuse crate::shapes::Alias;\n\npub fn caller_fn() {\n    Alias::target_fn();\n}\n",
                ),
                (
                    "src/shapes.rs",
                    "pub enum Shape {\n    Circle(u8),\n}\n\nimpl Shape {\n    pub fn target_fn() {}\n}\n\npub type Alias = Shape;\n",
                ),
            ],
            true,
        ),
        // Two globs bring in `target_fn`, a module through `a` and a function through `b`: the
        // call names the value (#654).
        "glob_namespaces_value_call" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod a;\nmod b;\nmod c;\n\npub fn caller_fn() {\n    crate::c::target_fn();\n}\n",
                ),
                ("src/a.rs", "pub mod target_fn {\n    pub fn inner() {}\n}\n"),
                ("src/b.rs", "pub fn target_fn() {}\n"),
                ("src/c.rs", GLOBS_OF_A_AND_B),
            ],
            true,
        ),
        // The same globs bring in `f`, a module through `a` and a function through `b`: a path
        // through `f` names the module (#654).
        "glob_namespaces_module_path" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod a;\nmod b;\nmod c;\n\npub fn caller_fn() {\n    crate::c::f::target_fn();\n}\n",
                ),
                ("src/a.rs", "pub mod f {\n    pub fn target_fn() {}\n}\n"),
                ("src/b.rs", "pub fn f() {}\n"),
                ("src/c.rs", GLOBS_OF_A_AND_B),
            ],
            true,
        ),
        // Both globs bring in a module `f`: the path names neither (#654).
        "glob_namespaces_module_clash" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "mod a;\nmod b;\nmod c;\n\npub fn caller_fn() {\n    crate::c::f::target_fn();\n}\n",
                ),
                ("src/a.rs", "pub mod f {\n    pub fn target_fn() {}\n}\n"),
                ("src/b.rs", "pub mod f {\n    pub fn target_fn() {}\n}\n"),
                ("src/c.rs", GLOBS_OF_A_AND_B),
            ],
            false,
        ),
        // `mod tests { use super::*; }` sees the file's `use crate::target::target_fn;`.
        "super_glob_module_import" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod caller;\npub mod target;\n"),
                ("src/target.rs", "pub fn target_fn() {}\n"),
                (
                    "src/caller.rs",
                    "use crate::target::target_fn;\n\npub fn production() {\n    target_fn();\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    fn caller_fn() {\n        target_fn();\n    }\n}\n",
                ),
            ],
            true,
        ),
        // Both globs could supply `target_fn`. rustc rejects the call as ambiguous; the index must
        // not pick the parent's import.
        "super_glob_second_glob" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod caller;\npub mod fakes;\npub mod target;\n"),
                ("src/target.rs", "pub fn target_fn() {}\n"),
                ("src/fakes.rs", "pub fn target_fn() {}\n"),
                (
                    "src/caller.rs",
                    "use crate::target::target_fn;\n\npub fn production() {\n    target_fn();\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n    use crate::fakes::*;\n\n    fn caller_fn() {\n        target_fn();\n    }\n}\n",
                ),
            ],
            false,
        ),
        // The production `spawn` is the unresolved `tokio::spawn`; the tests module's import is
        // not in scope there.
        "sibling_scope_import" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod testing;\npub mod worker;\n"),
                ("src/testing.rs", "pub fn spawn<F>(_task: F) {}\n"),
                (
                    "src/worker.rs",
                    "use tokio::spawn;\n\npub fn caller_fn() {\n    spawn(async {});\n}\n\n#[cfg(test)]\nmod tests {\n    use crate::testing::spawn;\n\n    #[test]\n    fn spawns_in_tests() {\n        spawn(async {});\n    }\n}\n",
                ),
            ],
            false,
        ),
        // `super` inside `mod tests` is `outer::inner`, not `outer`, although `outer.rs` defines
        // `target_fn`.
        "inline_module_super_import" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod outer;\n"),
                ("src/outer.rs", "pub mod inner;\n\npub fn target_fn() {}\n"),
                (
                    "src/outer/inner.rs",
                    "pub fn helper() {}\n\n#[cfg(test)]\nmod tests {\n    use super::target_fn;\n\n    fn caller_fn() {\n        target_fn();\n    }\n}\n",
                ),
            ],
            false,
        ),
        // The file's own `target_fn` is not in scope inside `mod tests`, which imports the name
        // from a crate the index does not hold.
        "mod_block_parent_item" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod worker;\n"),
                (
                    "src/worker.rs",
                    "pub fn target_fn() {}\n\n#[cfg(test)]\nmod tests {\n    use mock_clock::target_fn;\n\n    fn caller_fn() {\n        target_fn();\n    }\n}\n",
                ),
            ],
            false,
        ),
        // The shape of `mod_block_parent_item` with `forbid_heuristic_edges`: the symbol-registry
        // pass must not offer the file's `target_fn` either, not even as a heuristic edge (#526).
        "mod_block_parent_item_heuristic" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod worker;\n"),
                (
                    "src/worker.rs",
                    "pub fn target_fn() {}\n\n#[cfg(test)]\nmod tests {\n    use mock_clock::target_fn;\n\n    #[test]\n    fn caller_fn() {\n        target_fn();\n    }\n}\n",
                ),
            ],
            false,
        ),
        // A call inside a macro's token tree is not parsed as a call, so only the
        // symbol-registry pass links it to the imported `target_fn`. That edge ends at the
        // function's node, and reaching the real symbol must not make it any stronger (#475).
        "macro_token_tree_call_heuristic" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod clock;\npub mod worker;\n"),
                ("src/clock.rs", "pub fn target_fn() -> u8 {\n    1\n}\n"),
                (
                    "src/worker.rs",
                    "use crate::clock::target_fn;\n\npub fn caller_fn() -> String {\n    format!(\"{}\", target_fn())\n}\n",
                ),
            ],
            false,
        ),
        // An item of a sibling `mod` block is not in scope by its bare name, so neither the
        // resolver nor the symbol-registry pass may link the call to it (#526).
        "sibling_mod_item_heuristic" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod worker;\n"),
                (
                    "src/worker.rs",
                    "mod clock {\n    pub fn target_fn() {}\n}\n\nmod tests {\n    fn caller_fn() {\n        target_fn();\n    }\n}\n",
                ),
            ],
            false,
        ),
        // `Client` in `caller_fn` is the imported `reqwest::Client`, not `fakes::Client`.
        "sibling_mod_same_file_type" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod worker;\n"),
                (
                    "src/worker.rs",
                    "mod fakes {\n    pub struct Client;\n\n    impl Client {\n        pub fn new() -> Self {\n            Client\n        }\n\n        pub fn target_fn(&self) {}\n    }\n}\n\nuse reqwest::Client;\n\npub fn caller_fn() {\n    let client = Client::new();\n    client.target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // `use super::*;` brings the file's own `target_fn` into `mod tests`.
        "mod_block_super_glob_item" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod worker;\n"),
                (
                    "src/worker.rs",
                    "pub fn target_fn() {}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    fn caller_fn() {\n        target_fn();\n    }\n}\n",
                ),
            ],
            true,
        ),
        // `use super::target_fn;` names the file's own `target_fn` from inside `mod tests`.
        "mod_block_super_item_import" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod worker;\n"),
                (
                    "src/worker.rs",
                    "pub fn target_fn() {}\n\n#[cfg(test)]\nmod tests {\n    use super::target_fn;\n\n    fn caller_fn() {\n        target_fn();\n    }\n}\n",
                ),
            ],
            true,
        ),
        // A second glob beside `use super::*;` cannot take the file's own `target_fn` away:
        // were it to supply the name too, the call would not compile.
        "mod_block_super_glob_beside_other_glob" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod worker;\n"),
                (
                    "src/worker.rs",
                    "pub fn target_fn() {}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n    use proptest::prelude::*;\n\n    #[test]\n    fn caller_fn() {\n        target_fn();\n    }\n}\n",
                ),
            ],
            true,
        ),
        // A bare call inside a method never names an associated function of the `impl`; here
        // it names the unresolved import.
        "impl_associated_fn_not_in_scope" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod worker;\n"),
                (
                    "src/worker.rs",
                    "use helpers::target_fn;\n\npub struct Session;\n\nimpl Session {\n    pub fn target_fn(&self) {}\n\n    pub fn caller_fn(&self) {\n        target_fn();\n    }\n}\n",
                ),
            ],
            false,
        ),
        // The same call binds through its import to the free function, not to the method of the
        // same name. The free function lives in another file so the target selector is unique.
        "impl_associated_fn_beside_free_fn" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod clock;\npub mod worker;\n"),
                ("src/clock.rs", "pub fn target_fn() {}\n"),
                (
                    "src/worker.rs",
                    "use crate::clock::target_fn;\n\npub struct Session;\n\nimpl Session {\n    pub fn target_fn(&self) {}\n\n    pub fn caller_fn(&self) {\n        target_fn();\n    }\n}\n",
                ),
            ],
            true,
        ),
        // An item of the `mod` block itself needs no import.
        "mod_block_own_item" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod worker;\n"),
                (
                    "src/worker.rs",
                    "pub fn production() {}\n\n#[cfg(test)]\nmod tests {\n    fn target_fn() {}\n\n    fn caller_fn() {\n        target_fn();\n    }\n}\n",
                ),
            ],
            true,
        ),
        // The module's `use crate::clock::target_fn;` names the call's target, not the file's
        // own `target_fn`.
        "mod_block_import_over_parent_item" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod clock;\npub mod worker;\n"),
                ("src/clock.rs", "pub fn target_fn() {}\n"),
                (
                    "src/worker.rs",
                    "pub fn target_fn() {}\n\n#[cfg(test)]\nmod tests {\n    use crate::clock::target_fn;\n\n    fn caller_fn() {\n        target_fn();\n    }\n}\n",
                ),
            ],
            true,
        ),
        // `use super::*;` brings the file's own `Token` into `mod tests`.
        "mod_block_super_glob_type" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod worker;\n"),
                (
                    "src/worker.rs",
                    "pub struct Token;\n\nimpl Token {\n    pub fn target_fn(&self) {}\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    fn caller_fn(value: Token) {\n        value.target_fn();\n    }\n}\n",
                ),
            ],
            true,
        ),
        // `super::target_fn()` in `mod tests` names the file's own `target_fn`, not the crate root's.
        "mod_block_super_path_file_item" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod worker;\n\npub fn target_fn() {}\n"),
                (
                    "src/worker.rs",
                    "pub fn target_fn() {}\n\n#[cfg(test)]\nmod tests {\n    fn caller_fn() {\n        super::target_fn();\n    }\n}\n",
                ),
            ],
            true,
        ),
        // The file's `target_fn` is an import from a crate the index does not hold, so
        // `super::target_fn()` in `mod tests` names that, never the crate root's `target_fn`.
        "mod_block_super_path_parent_import" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod worker;\n\npub fn target_fn() {}\n"),
                (
                    "src/worker.rs",
                    "use mock_clock::target_fn;\n\n#[cfg(test)]\nmod tests {\n    fn caller_fn() {\n        super::target_fn();\n    }\n}\n",
                ),
            ],
            false,
        ),
        // `self::target_fn()` in `mod tests` names the block's own item.
        "mod_block_self_path_block_item" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod worker;\n"),
                (
                    "src/worker.rs",
                    "pub fn production() {}\n\n#[cfg(test)]\nmod tests {\n    fn target_fn() {}\n\n    fn caller_fn() {\n        self::target_fn();\n    }\n}\n",
                ),
            ],
            true,
        ),
        // `self::target_fn()` in `mod tests` names the block's import, not the file's `target_fn`.
        "mod_block_self_path_file_item" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod worker;\n"),
                (
                    "src/worker.rs",
                    "pub fn target_fn() {}\n\n#[cfg(test)]\nmod tests {\n    use mock_clock::target_fn;\n\n    fn caller_fn() {\n        self::target_fn();\n    }\n}\n",
                ),
            ],
            false,
        ),
        // `super::target_fn()` in `mod inner` names `outer`'s item.
        "nested_mod_block_super_path" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod worker;\n"),
                (
                    "src/worker.rs",
                    "pub fn production() {}\n\nmod outer {\n    pub fn target_fn() {}\n\n    mod inner {\n        fn caller_fn() {\n            super::target_fn();\n        }\n    }\n}\n",
                ),
            ],
            true,
        ),
        // `super::super::target_fn()` in `mod tests` leaves the block and then the file, landing
        // on the crate root.
        "mod_block_super_super_path_crate_item" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod worker;\n\npub fn target_fn() {}\n"),
                (
                    "src/worker.rs",
                    "#[cfg(test)]\nmod tests {\n    fn caller_fn() {\n        super::super::target_fn();\n    }\n}\n",
                ),
            ],
            true,
        ),
        // `self::child::target_fn()` in the crate root continues into the file of `mod child;`.
        "self_path_out_of_line_child" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "pub mod child;\n\npub fn caller_fn() {\n    self::child::target_fn();\n}\n",
                ),
                ("src/child.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // `super::child::target_fn()` in `mod tests` leaves the block for the crate root, then
        // continues into the file of `mod child;`.
        "mod_block_super_path_out_of_line_child" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "pub mod child;\n\n#[cfg(test)]\nmod tests {\n    fn caller_fn() {\n        super::child::target_fn();\n    }\n}\n",
                ),
                ("src/child.rs", "pub fn target_fn() {}\n"),
            ],
            true,
        ),
        // `self::target_fn()` in `mod tests` reaches the file's `target_fn` through `use super::*;`.
        "mod_block_self_path_super_glob" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod worker;\n"),
                (
                    "src/worker.rs",
                    "pub fn target_fn() {}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    fn caller_fn() {\n        self::target_fn();\n    }\n}\n",
                ),
            ],
            true,
        ),
        // `use crate::target_fn;` reaches `tokens::target_fn` through the crate root's
        // `pub use` (#476).
        "crate_root_reexport_bare_call" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", ROOT_REEXPORT),
                ("src/tokens.rs", "pub fn target_fn() {}\n"),
                (
                    "src/api.rs",
                    "use crate::target_fn;\n\npub fn caller_fn() {\n    target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // The same item through the call path `crate::target_fn()` (#476).
        "crate_root_reexport_path_call" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", ROOT_REEXPORT),
                ("src/tokens.rs", "pub fn target_fn() {}\n"),
                ("src/api.rs", "pub fn caller_fn() {\n    crate::target_fn();\n}\n"),
            ],
            true,
        ),
        // `facade` renames the root's re-export, so the call takes two re-exports (#476).
        "reexport_chain_alias_call" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "pub mod api;\npub mod facade;\npub mod tokens;\n\npub use tokens::target_fn;\n",
                ),
                ("src/tokens.rs", "pub fn target_fn() {}\n"),
                ("src/facade.rs", "pub use crate::target_fn as mint;\n"),
                ("src/api.rs", "pub fn caller_fn() {\n    crate::facade::mint();\n}\n"),
            ],
            true,
        ),
        // A private `use` of the crate root is visible to the modules below it (#476).
        "private_root_use_from_child_call" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "pub mod api;\nmod tokens;\n\nuse tokens::target_fn;\n",
                ),
                ("src/tokens.rs", "pub fn target_fn() {}\n"),
                (
                    "src/api.rs",
                    "use crate::target_fn;\n\npub fn caller_fn() {\n    target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // A prelude module re-exports everything of `tokens` by a glob (#476).
        "prelude_glob_reexport_call" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "pub mod api;\npub mod prelude;\npub mod tokens;\n",
                ),
                ("src/tokens.rs", "pub fn target_fn() {}\npub struct Token;\n"),
                ("src/prelude.rs", "pub use crate::tokens::*;\n"),
                (
                    "src/api.rs",
                    "pub fn caller_fn() {\n    crate::prelude::target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // Two globs of `facade` each bring in a `target_fn` (#476).
        "ambiguous_glob_reexport_call" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "pub mod api;\npub mod facade;\npub mod ledger;\npub mod tokens;\n",
                ),
                ("src/tokens.rs", "pub fn target_fn() {}\n"),
                ("src/ledger.rs", "pub fn target_fn() {}\n"),
                (
                    "src/facade.rs",
                    "pub use crate::ledger::*;\npub use crate::tokens::*;\n",
                ),
                (
                    "src/api.rs",
                    "pub fn caller_fn() {\n    crate::facade::target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // `tokens` defines `target_fn`, which shadows the one its glob brings in from `ledger`
        // (#476).
        "glob_reexport_beside_local_item_call" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod api;\npub mod ledger;\npub mod tokens;\n"),
                (
                    "src/tokens.rs",
                    "pub use crate::ledger::*;\n\npub fn target_fn() {}\n",
                ),
                ("src/ledger.rs", "pub fn target_fn() {}\n"),
                (
                    "src/api.rs",
                    "pub fn caller_fn() {\n    crate::tokens::target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // Two `cfg`-gated re-exports of one name (#476).
        "duplicate_named_reexport_call" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "pub mod api;\npub mod ledger;\npub mod tokens;\n\n#[cfg(unix)]\npub use ledger::target_fn;\n#[cfg(not(unix))]\npub use tokens::target_fn;\n",
                ),
                ("src/tokens.rs", "pub fn target_fn() {}\n"),
                ("src/ledger.rs", "pub fn target_fn() {}\n"),
                ("src/api.rs", "pub fn caller_fn() {\n    crate::target_fn();\n}\n"),
            ],
            false,
        ),
        // `ring` and `spoke` re-export `target_fn` from each other; `tokens` defines one that
        // neither reaches (#476).
        "reexport_cycle_call" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "pub mod api;\npub mod ring;\npub mod spoke;\npub mod tokens;\n",
                ),
                ("src/tokens.rs", "pub fn target_fn() {}\n"),
                ("src/ring.rs", "pub use crate::spoke::target_fn;\n"),
                ("src/spoke.rs", "pub use crate::ring::target_fn;\n"),
                (
                    "src/api.rs",
                    "pub fn caller_fn() {\n    crate::ring::target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // A macro at the top of `facade` defines a `target_fn` that shadows the glob's (#476).
        "macro_module_glob_reexport_call" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "#[macro_export]\nmacro_rules! local_fn {\n    () => {\n        pub fn target_fn() {}\n    };\n}\n\npub mod api;\npub mod facade;\npub mod tokens;\n",
                ),
                ("src/tokens.rs", "pub fn target_fn() {}\n"),
                (
                    "src/facade.rs",
                    "pub use crate::tokens::*;\n\ncrate::local_fn!();\n",
                ),
                (
                    "src/api.rs",
                    "pub fn caller_fn() {\n    crate::facade::target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // `sys`'s `pub use imp::target_fn;` makes no choice of `imp`'s file, so the call path
        // through it keeps a candidate in each (#476, #615).
        "cfg_attr_reexport_path_call_alternatives" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod api;\npub mod sys;\n"),
                (
                    "src/sys/mod.rs",
                    "#[cfg_attr(windows, path = \"win.rs\")]\npub mod imp;\npub use imp::target_fn;\n",
                ),
                ("src/sys/imp.rs", "pub fn target_fn() {}\n"),
                ("src/sys/win.rs", "pub fn target_fn() {}\n"),
                (
                    "src/api.rs",
                    "pub fn caller_fn() {\n    crate::sys::target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // In the 2015 edition `pub use auth::target_fn;` in `api` names the crate root's
        // `auth`, not the `auth` that `api` declares (#476, #632).
        "edition_2015_reexport_path_call" => (
            vec![
                (
                    "Cargo.toml",
                    "[package]\nname = \"bench\"\nversion = \"0.1.0\"\nedition = \"2015\"\n",
                ),
                ("src/lib.rs", "pub mod api;\npub mod auth;\npub mod session;\n"),
                ("src/auth.rs", "pub fn target_fn() {}\n"),
                ("src/api/mod.rs", "mod auth;\npub use auth::target_fn;\n"),
                ("src/api/auth.rs", "pub fn target_fn() {}\n"),
                (
                    "src/session.rs",
                    "pub fn caller_fn() {\n    crate::api::target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // A call path through a dependency's crate root reaches the item its glob re-exports
        // (#476).
        "workspace_dependency_reexport_path_call" => (
            vec![
                ("Cargo.toml", DEPENDENCY_WORKSPACE),
                ("crates/engine/Cargo.toml", ENGINE),
                ("crates/engine/src/lib.rs", "mod inner;\npub use inner::*;\n"),
                ("crates/engine/src/inner.rs", "pub fn target_fn() {}\n"),
                ("crates/app/Cargo.toml", APP_INHERITS_ENGINE),
                (
                    "crates/app/src/lib.rs",
                    "pub fn caller_fn() {\n    engine::target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // A `pub(crate) use` brings nothing in for another crate (#476).
        "workspace_dependency_crate_visible_reexport" => (
            vec![
                ("Cargo.toml", DEPENDENCY_WORKSPACE),
                ("crates/engine/Cargo.toml", ENGINE),
                (
                    "crates/engine/src/lib.rs",
                    "mod inner;\npub(crate) use inner::target_fn;\n",
                ),
                ("crates/engine/src/inner.rs", "pub fn target_fn() {}\n"),
                ("crates/app/Cargo.toml", APP_INHERITS_ENGINE),
                (
                    "crates/app/src/lib.rs",
                    "pub fn caller_fn() {\n    engine::target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // `callee.rs` beside `callee/mod.rs` leaves the module file ambiguous. The module is not
        // named `target`: discovery skips any `target/` directory as build output, which would
        // index only one of the two files.
        "ambiguous_module_file" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod caller;\npub mod callee;\n"),
                ("src/callee.rs", "pub fn target_fn() {}\n"),
                ("src/callee/mod.rs", "pub fn target_fn() {}\n"),
                (
                    "src/caller.rs",
                    "use crate::callee::target_fn;\n\npub fn caller_fn() {\n    target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // `tokens` defines a braced struct `target_fn`, a type alone, and its glob brings in
        // `ledger`'s function, the value the call names (#643).
        "braced_struct_beside_glob_function_call" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod api;\npub mod ledger;\npub mod tokens;\n"),
                ("src/ledger.rs", "pub fn target_fn() {}\n"),
                ("src/tokens.rs", NAMESPACE_BRACED_TOKENS),
                (
                    "src/api.rs",
                    "pub fn caller_fn() {\n    crate::tokens::target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // `tokens` defines a tuple struct `target_fn`, a value too, which shadows the
        // function `ledger`'s glob brings in (#643).
        "tuple_struct_beside_glob_function_call" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod api;\npub mod ledger;\npub mod tokens;\n"),
                ("src/ledger.rs", "pub fn target_fn() {}\n"),
                (
                    "src/tokens.rs",
                    "pub use crate::ledger::*;\n\n#[allow(non_camel_case_types)]\npub struct target_fn(pub u8);\n",
                ),
                (
                    "src/api.rs",
                    "pub fn caller_fn() {\n    let _ = crate::tokens::target_fn(1);\n}\n",
                ),
            ],
            true,
        ),
        // `tokens` defines a function `Engine`, a value alone, and its glob brings in
        // `ledger`'s struct, the type the path names (#643).
        "glob_struct_beside_local_function_type_path_call" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod api;\npub mod ledger;\npub mod tokens;\n"),
                (
                    "src/ledger.rs",
                    "pub struct Engine;\n\nimpl Engine {\n    pub fn target_fn() {}\n}\n",
                ),
                (
                    "src/tokens.rs",
                    "pub use crate::ledger::*;\n\n#[allow(non_snake_case)]\npub fn Engine() {}\n",
                ),
                (
                    "src/api.rs",
                    "pub fn caller_fn() {\n    crate::tokens::Engine::target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // A glob of a crate the index does not hold may bring in the value `target_fn()` names;
        // the braced struct beside it is a type alone (#643).
        "braced_struct_beside_unread_glob_call" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", "pub mod api;\npub mod tokens;\n"),
                (
                    "src/tokens.rs",
                    "pub use outside::*;\n\n#[allow(non_camel_case_types)]\npub struct target_fn {\n    pub x: u8,\n}\n",
                ),
                (
                    "src/api.rs",
                    "pub fn caller_fn() {\n    crate::tokens::target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // A glob of `shapes`' own enum brings in its variants alone, so `tokens`' glob settles
        // `target_fn` (#641).
        "enum_variant_glob_beside_glob_reexport_call" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "pub mod api;\npub mod shapes;\npub mod tokens;\n",
                ),
                ("src/shapes.rs", SHAPES_WITH_VARIANT_GLOB),
                ("src/tokens.rs", "pub fn target_fn() {}\n"),
                (
                    "src/api.rs",
                    "pub fn caller_fn() {\n    crate::shapes::target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // `target_fn` is a variant the enum glob brings in, no item the index records (#641).
        "enum_variant_glob_variant_call" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "pub mod api;\npub mod shapes;\npub mod tokens;\n",
                ),
                (
                    "src/shapes.rs",
                    "#[allow(non_camel_case_types)]\npub enum Shape {\n    target_fn(u8),\n}\npub use Shape::*;\n",
                ),
                ("src/tokens.rs", "pub fn target_fn() {}\n"),
                (
                    "src/api.rs",
                    "pub fn caller_fn() {\n    let _ = crate::shapes::target_fn(1);\n}\n",
                ),
            ],
            false,
        ),
        // `pub use tokens as facade;` renames a module: a path through it continues in
        // `tokens` (#641).
        "renamed_module_reexport_path_call" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", RENAMED_TOKENS_ROOT),
                ("src/tokens.rs", "pub fn target_fn() {}\n"),
                (
                    "src/api.rs",
                    "pub fn caller_fn() {\n    crate::facade::target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // The same item through an import of the renamed module's path (#641).
        "renamed_module_reexport_bare_call" => (
            vec![
                ("Cargo.toml", PACKAGE),
                ("src/lib.rs", RENAMED_TOKENS_ROOT),
                ("src/tokens.rs", "pub fn target_fn() {}\n"),
                (
                    "src/api.rs",
                    "use crate::facade::target_fn;\n\npub fn caller_fn() {\n    target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // `facade` renames a crate the index does not hold, not `tokens` (#641).
        "renamed_outside_crate_path_call" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "pub mod api;\npub mod tokens;\n\npub use outside as facade;\n",
                ),
                ("src/tokens.rs", "pub fn target_fn() {}\n"),
                (
                    "src/api.rs",
                    "pub fn caller_fn() {\n    crate::facade::target_fn();\n}\n",
                ),
            ],
            false,
        ),
        // A `pub use` written inside the inline `pub mod facade { .. }` (#641).
        "inline_module_reexport_path_call" => (
            vec![
                ("Cargo.toml", PACKAGE),
                (
                    "src/lib.rs",
                    "pub mod api;\nmod tokens;\n\npub mod facade {\n    pub use super::tokens::target_fn;\n}\n",
                ),
                ("src/tokens.rs", "pub fn target_fn() {}\n"),
                (
                    "src/api.rs",
                    "pub fn caller_fn() {\n    crate::facade::target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // The dependency's inline `pub mod n` re-exports its item for other crates (#641).
        "workspace_dependency_inline_reexport_path_call" => (
            vec![
                ("Cargo.toml", DEPENDENCY_WORKSPACE),
                ("crates/engine/Cargo.toml", ENGINE),
                (
                    "crates/engine/src/lib.rs",
                    "mod inner;\n\npub mod n {\n    pub use super::inner::target_fn;\n}\n",
                ),
                ("crates/engine/src/inner.rs", "pub fn target_fn() {}\n"),
                ("crates/app/Cargo.toml", APP_INHERITS_ENGINE),
                (
                    "crates/app/src/lib.rs",
                    "pub fn caller_fn() {\n    engine::n::target_fn();\n}\n",
                ),
            ],
            true,
        ),
        // A private `use` in the dependency's inline block is not the other crate's (#641).
        "workspace_dependency_inline_private_use_path_call" => (
            vec![
                ("Cargo.toml", DEPENDENCY_WORKSPACE),
                ("crates/engine/Cargo.toml", ENGINE),
                (
                    "crates/engine/src/lib.rs",
                    "mod inner;\n\npub mod n {\n    #[allow(unused_imports)]\n    use super::inner::target_fn;\n}\n",
                ),
                ("crates/engine/src/inner.rs", "pub fn target_fn() {}\n"),
                ("crates/app/Cargo.toml", APP_INHERITS_ENGINE),
                (
                    "crates/app/src/lib.rs",
                    "pub fn caller_fn() {\n    engine::n::target_fn();\n}\n",
                ),
            ],
            false,
        ),
        _ => return None,
    };
    let fixture = files
        .into_iter()
        .map(|(path, content)| (PathBuf::from(path), content.to_string()))
        .collect();
    Some((fixture, must_emit))
}

/// `tokens` of the namespace cases (#643): a braced struct `target_fn` beside a glob of `ledger`.
const NAMESPACE_BRACED_TOKENS: &str = "pub use crate::ledger::*;\n\n#[allow(non_camel_case_types)]\npub struct target_fn {\n    pub x: u8,\n}\n";
/// `shapes` of the enum-variant cases (#641): a glob of its own enum and of `tokens`.
const SHAPES_WITH_VARIANT_GLOB: &str =
    "pub enum Shape {\n    Circle(u8),\n}\npub use Shape::*;\npub use crate::tokens::*;\n";
/// A crate root renaming `tokens` to `facade` (#641).
const RENAMED_TOKENS_ROOT: &str = "pub mod api;\npub mod tokens;\n\npub use tokens as facade;\n";

/// A Rust source file discovery skipped would let a negative case pass for the wrong reason, as a
/// module named `target/` once did.
fn require_fixture_source_files_indexed(
    case: &RelationshipBenchCase,
    fixture: &[(PathBuf, String)],
    snapshot: &open_kioku_ingest::IndexSnapshot,
) -> anyhow::Result<()> {
    // A fixture that lists a source file in `.okignore` needs discovery to skip exactly that
    // file, and to index every other one.
    let ignored = fixture
        .iter()
        .filter(|(path, _)| path == Path::new(".okignore"))
        .flat_map(|(_, content)| content.lines().map(PathBuf::from))
        .collect::<Vec<_>>();
    let indexed = |path: &Path| snapshot.files.iter().any(|file| file.path == path);
    let mut missing = Vec::new();
    for (path, _) in fixture {
        if !path
            .extension()
            .is_some_and(|extension| extension == "rs" || extension == "py" || extension == "cs")
        {
            continue;
        }
        let skipped = ignored.contains(path);
        if skipped == indexed(path)
            || (skipped && !snapshot.skipped_paths.iter().any(|entry| entry.path == *path))
        {
            missing.push(path.display().to_string());
        }
    }
    if !missing.is_empty() {
        anyhow::bail!(
            "case {} did not index, or did not skip as its `.okignore` says, fixture file(s): {}",
            case.id,
            missing.join(", ")
        );
    }
    Ok(())
}

fn positive_call_source(language: RelationshipBenchLanguage) -> String {
    match language {
        RelationshipBenchLanguage::Rust => {
            "pub fn target_fn() {}\npub fn caller_fn() { target_fn(); }\n".into()
        }
        RelationshipBenchLanguage::TypeScript => {
            "export function targetFn() {}\nexport function callerFn() { targetFn(); }\n".into()
        }
        RelationshipBenchLanguage::JavaScript => {
            "export function targetFn() {}\nexport function callerFn() { targetFn(); }\n".into()
        }
        RelationshipBenchLanguage::Python => {
            "def target_fn():\n    pass\n\ndef caller_fn():\n    target_fn()\n".into()
        }
        RelationshipBenchLanguage::Java => {
            "class Bench {\n  static void targetFn() {}\n  static void callerFn() { targetFn(); }\n}\n".into()
        }
        RelationshipBenchLanguage::Go => {
            "package bench\nfunc TargetFn() {}\nfunc CallerFn() { TargetFn() }\n".into()
        }
        RelationshipBenchLanguage::CSharp => {
            "class Bench\n{\n    static void TargetFn() { }\n    static void CallerFn() { TargetFn(); }\n}\n".into()
        }
    }
}

fn adversarial_call_source(language: RelationshipBenchLanguage, scenario: &str) -> String {
    match (language, scenario) {
        (RelationshipBenchLanguage::Rust, "same_simple_name") => "mod a { pub fn target_fn() {} }\nmod b { pub fn target_fn() {} }\npub fn caller_fn() { target_fn(); }\n".into(),
        (RelationshipBenchLanguage::TypeScript | RelationshipBenchLanguage::JavaScript, "same_simple_name") => "const a = { targetFn() {} };\nconst b = { targetFn() {} };\nexport function callerFn(value) { value.targetFn(); }\n".into(),
        (RelationshipBenchLanguage::Python, "same_simple_name") => "class A:\n    def target_fn(self): pass\nclass B:\n    def target_fn(self): pass\ndef caller_fn(value):\n    value.target_fn()\n".into(),
        (RelationshipBenchLanguage::Java, "same_simple_name") => "class A { void targetFn() {} }\nclass B { void targetFn() {} }\nclass Bench { void callerFn(Object value) {} }\n".into(),
        (RelationshipBenchLanguage::Go, "same_simple_name") => "package bench\ntype A struct{}\ntype B struct{}\nfunc (A) TargetFn() {}\nfunc (B) TargetFn() {}\nfunc CallerFn(value interface{}) {}\n".into(),
        (RelationshipBenchLanguage::Rust, "nested_shadowing" | "local_import_shadowing") => "pub fn target_fn() {}\npub fn caller_fn() { let target_fn = || {}; target_fn(); }\n".into(),
        (RelationshipBenchLanguage::TypeScript | RelationshipBenchLanguage::JavaScript, "nested_shadowing" | "local_import_shadowing") => "export function targetFn() {}\nexport function callerFn() { const targetFn = () => {}; targetFn(); }\n".into(),
        (RelationshipBenchLanguage::Python, "nested_shadowing" | "local_import_shadowing") => "def target_fn(): pass\ndef caller_fn():\n    target_fn = lambda: None\n    target_fn()\n".into(),
        (RelationshipBenchLanguage::Java, "static_instance_collision" | "overload_ambiguity") => "class Bench {\n  static void targetFn() {}\n  void targetFn(int value) {}\n  void callerFn(Object unknown) {}\n}\n".into(),
        (RelationshipBenchLanguage::Go, "static_instance_collision" | "overload_ambiguity") => "package bench\ntype TargetType struct{}\nfunc (TargetType) TargetFn() {}\nfunc CallerFn(value interface{}) {}\n".into(),
        (RelationshipBenchLanguage::Rust, "unknown_receiver" | "dynamic_dispatch" | "unrelated_receiver") => "pub trait Dyn { fn target_fn(&self); }\npub fn caller_fn<T: Dyn>(value: T) { value.target_fn(); }\n".into(),
        (RelationshipBenchLanguage::TypeScript | RelationshipBenchLanguage::JavaScript, "unknown_receiver" | "dynamic_dispatch" | "unrelated_receiver") => "export function callerFn(value) { value.targetFn(); }\n".into(),
        (RelationshipBenchLanguage::Python, "unknown_receiver" | "dynamic_dispatch" | "unrelated_receiver") => "def caller_fn(value):\n    value.target_fn()\n".into(),
        (RelationshipBenchLanguage::Java, "unknown_receiver" | "dynamic_dispatch" | "unrelated_receiver") => "class Bench { void callerFn(Object value) {} }\n".into(),
        (RelationshipBenchLanguage::Go, "unknown_receiver" | "dynamic_dispatch" | "unrelated_receiver") => "package bench\nfunc CallerFn(value interface{}) {}\n".into(),
        _ => missing_call_source(language),
    }
}

fn missing_call_source(language: RelationshipBenchLanguage) -> String {
    match language {
        RelationshipBenchLanguage::Rust => "pub fn caller_fn() { missing_target(); }\n".into(),
        RelationshipBenchLanguage::TypeScript => "export function callerFn() { missingTarget(); }\n".into(),
        RelationshipBenchLanguage::JavaScript => "export function callerFn() { missingTarget(); }\n".into(),
        RelationshipBenchLanguage::Python => "def caller_fn():\n    missing_target()\n".into(),
        RelationshipBenchLanguage::Java => "class Bench { void callerFn() {} }\n".into(),
        RelationshipBenchLanguage::Go => "package bench\nfunc CallerFn() {}\n".into(),
        RelationshipBenchLanguage::CSharp => "class Bench { void CallerFn() { MissingTarget(); } }\n".into(),
    }
}

fn live_reference_fixture(language: RelationshipBenchLanguage) -> Vec<(PathBuf, String)> {
    vec![(PathBuf::from(main_path(language)), reference_source(language))]
}

fn reference_source(language: RelationshipBenchLanguage) -> String {
    match language {
        RelationshipBenchLanguage::Rust => "pub fn target_fn() {}\npub fn caller_fn() {}\n".into(),
        RelationshipBenchLanguage::TypeScript => "export function targetFn() {}\nexport function callerFn() {}\n".into(),
        RelationshipBenchLanguage::JavaScript => "export function targetFn() {}\nexport function callerFn() {}\n".into(),
        RelationshipBenchLanguage::Python => "def target_fn(): pass\ndef caller_fn(): pass\n".into(),
        RelationshipBenchLanguage::Java => "class Bench { static void targetFn() {} static void callerFn() {} }\n".into(),
        RelationshipBenchLanguage::Go => "package bench\nfunc TargetFn() {}\nfunc CallerFn() {}\n".into(),
        RelationshipBenchLanguage::CSharp => "class Bench { static void TargetFn() { } static void CallerFn() { } }\n".into(),
    }
}

fn live_type_fixture(
    language: RelationshipBenchLanguage,
    positive_syntax: bool,
) -> Vec<(PathBuf, String)> {
    let content = if positive_syntax {
        match language {
            RelationshipBenchLanguage::Rust => "pub struct TargetType;\npub fn caller_fn(value: TargetType) { let _ = value; }\n".into(),
            RelationshipBenchLanguage::TypeScript => "export class TargetType {}\nexport function callerFn(value: TargetType) { void value; }\n".into(),
            RelationshipBenchLanguage::JavaScript => "/** @typedef {{value:number}} TargetType */\nexport function callerFn(value) { void value; }\n".into(),
            RelationshipBenchLanguage::Python => "class TargetType: pass\ndef caller_fn(value: TargetType): pass\n".into(),
            RelationshipBenchLanguage::Java => "class TargetType {}\nclass Bench { void callerFn(TargetType value) {} }\n".into(),
            RelationshipBenchLanguage::Go => "package bench\ntype TargetType struct{}\nfunc CallerFn(value TargetType) {}\n".into(),
            RelationshipBenchLanguage::CSharp => "class TargetType { }\nclass Bench { void CallerFn(TargetType value) { } }\n".into(),
        }
    } else {
        match language {
            RelationshipBenchLanguage::Rust => "pub fn caller_fn<T>(value: T) { let _ = value; }\n".into(),
            RelationshipBenchLanguage::TypeScript => "export function callerFn(value: unknown) { void value; }\n".into(),
            RelationshipBenchLanguage::JavaScript => "export function callerFn(value) { void value; }\n".into(),
            RelationshipBenchLanguage::Python => "def caller_fn(value): pass\n".into(),
            RelationshipBenchLanguage::Java => "class Bench { void callerFn(Object value) {} }\n".into(),
            RelationshipBenchLanguage::Go => "package bench\nfunc CallerFn(value interface{}) {}\n".into(),
            RelationshipBenchLanguage::CSharp => "class Bench { void CallerFn(object value) { } }\n".into(),
        }
    };
    vec![(PathBuf::from(main_path(language)), content)]
}

fn live_implements_fixture(
    language: RelationshipBenchLanguage,
    positive_syntax: bool,
) -> Vec<(PathBuf, String)> {
    let content = if positive_syntax {
        match language {
            RelationshipBenchLanguage::Rust => "pub trait TargetType {}\npub struct SourceType;\nimpl TargetType for SourceType {}\n".into(),
            RelationshipBenchLanguage::TypeScript => "interface TargetType {}\nclass SourceType implements TargetType {}\n".into(),
            RelationshipBenchLanguage::JavaScript => "class SourceType {}\n".into(),
            RelationshipBenchLanguage::Python => "class SourceType: pass\n".into(),
            RelationshipBenchLanguage::Java => "interface TargetType {}\nclass SourceType implements TargetType {}\n".into(),
            RelationshipBenchLanguage::Go => "package bench\ntype TargetType interface{ Target() }\ntype SourceType struct{}\nfunc (SourceType) Target() {}\n".into(),
            RelationshipBenchLanguage::CSharp => "interface TargetType { }\nclass SourceType : TargetType { }\n".into(),
        }
    } else {
        source_type_only(language)
    };
    vec![(PathBuf::from(main_path(language)), content)]
}

fn live_extends_fixture(
    language: RelationshipBenchLanguage,
    positive_syntax: bool,
) -> Vec<(PathBuf, String)> {
    let content = if positive_syntax {
        match language {
            RelationshipBenchLanguage::Rust => "pub struct TargetType;\npub struct SourceType;\n".into(),
            RelationshipBenchLanguage::TypeScript => "class TargetType {}\nclass SourceType extends TargetType {}\n".into(),
            RelationshipBenchLanguage::JavaScript => "class TargetType {}\nclass SourceType extends TargetType {}\n".into(),
            RelationshipBenchLanguage::Python => "class TargetType: pass\nclass SourceType(TargetType): pass\n".into(),
            RelationshipBenchLanguage::Java => "class TargetType {}\nclass SourceType extends TargetType {}\n".into(),
            RelationshipBenchLanguage::Go => "package bench\ntype TargetType struct{}\ntype SourceType struct{}\n".into(),
            RelationshipBenchLanguage::CSharp => "class TargetType { }\nclass SourceType : TargetType { }\n".into(),
        }
    } else {
        source_type_only(language)
    };
    vec![(PathBuf::from(main_path(language)), content)]
}

fn source_type_only(language: RelationshipBenchLanguage) -> String {
    match language {
        RelationshipBenchLanguage::Rust => "pub struct SourceType;\n".into(),
        RelationshipBenchLanguage::TypeScript => "class SourceType {}\n".into(),
        RelationshipBenchLanguage::JavaScript => "class SourceType {}\n".into(),
        RelationshipBenchLanguage::Python => "class SourceType: pass\n".into(),
        RelationshipBenchLanguage::Java => "class SourceType {}\n".into(),
        RelationshipBenchLanguage::Go => "package bench\ntype SourceType struct{}\n".into(),
        RelationshipBenchLanguage::CSharp => "class SourceType { }\n".into(),
    }
}

fn live_import_fixture(
    language: RelationshipBenchLanguage,
    positive_syntax: bool,
    dependency: bool,
) -> Vec<(PathBuf, String)> {
    let content = if positive_syntax {
        import_source(language, dependency)
    } else {
        no_import_source(language)
    };
    vec![(PathBuf::from(main_path(language)), content)]
}

/// Multi-file Rust packages for the file-level `IMPORTS` edge of a `use` path inside the importing
/// crate. The crate's declared module tree, not the path text, decides which file the edge names.
/// Multi-file Rust fixtures for a `USES_TYPE` or `IMPLEMENTS` relation through an import.
fn rust_type_relation_fixture(scenario: &str) -> Option<Vec<(PathBuf, String)>> {
    const PACKAGE: &str = "[package]\nname = \"bench\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    const DECLARING: &str = "#[cfg_attr(windows, path = \"win.rs\")]\npub mod imp;\n";
    const TYPES: &str = "pub struct TargetType;\n\npub trait TargetTrait {}\n";
    let files: Vec<(&str, &str)> = match scenario {
        // The declared type names the type of each file configuration may select (#625).
        "cfg_attr_imported_type_alternatives" => vec![
            ("Cargo.toml", PACKAGE),
            (
                "src/lib.rs",
                "mod sys;\nuse crate::sys::imp::TargetType;\n\npub fn caller_fn(value: TargetType) {\n    let _ = value;\n}\n",
            ),
            ("src/sys/mod.rs", DECLARING),
            ("src/sys/imp.rs", TYPES),
            ("src/sys/win.rs", TYPES),
        ],
        // So does the trait an `impl` names (#625).
        "cfg_attr_imported_trait_alternatives" => vec![
            ("Cargo.toml", PACKAGE),
            (
                "src/lib.rs",
                "mod sys;\nuse crate::sys::imp::TargetTrait;\n\npub struct SourceType;\n\nimpl TargetTrait for SourceType {}\n",
            ),
            ("src/sys/mod.rs", DECLARING),
            ("src/sys/imp.rs", TYPES),
            ("src/sys/win.rs", TYPES),
        ],
        // A type written as a path through a module the file declares (#632).
        "module_in_scope_type_path" => vec![
            ("Cargo.toml", PACKAGE),
            (
                "src/lib.rs",
                "mod sys;\n\npub fn caller_fn(value: &sys::imp::TargetType) {\n    let _ = value;\n}\n",
            ),
            ("src/sys/mod.rs", "pub mod imp;\n"),
            ("src/sys/imp.rs", TYPES),
        ],
        // The same path where the package also depends on a crate named `sys` (#632).
        "module_in_scope_type_path_shadows_extern_crate" => vec![
            (
                "Cargo.toml",
                "[package]\nname = \"bench\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nsys = \"1\"\n",
            ),
            (
                "src/lib.rs",
                "mod sys;\n\npub fn caller_fn(value: &sys::imp::TargetType) {\n    let _ = value;\n}\n",
            ),
            ("src/sys/mod.rs", "pub mod imp;\n"),
            ("src/sys/imp.rs", TYPES),
        ],
        // A type written as a `crate::` path (#637).
        "crate_path_type" => vec![
            ("Cargo.toml", PACKAGE),
            (
                "src/lib.rs",
                "mod sys;\n\npub fn caller_fn(value: crate::sys::imp::TargetType) {\n    let _ = value;\n}\n",
            ),
            ("src/sys/mod.rs", "pub mod imp;\n"),
            ("src/sys/imp.rs", TYPES),
        ],
        // A type written as a `self::` path in a module file (#637).
        "self_path_type" => vec![
            ("Cargo.toml", PACKAGE),
            ("src/lib.rs", "mod sys;\n"),
            (
                "src/sys/mod.rs",
                "pub mod imp;\n\npub fn caller_fn(value: &self::imp::TargetType) {\n    let _ = value;\n}\n",
            ),
            ("src/sys/imp.rs", TYPES),
        ],
        // A `crate::` path through a module whose file configuration selects names the type of
        // each file (#637, #625).
        "crate_path_type_cfg_attr_choice" => vec![
            ("Cargo.toml", PACKAGE),
            (
                "src/lib.rs",
                "mod sys;\n\npub fn caller_fn(value: crate::sys::imp::TargetType) {\n    let _ = value;\n}\n",
            ),
            ("src/sys/mod.rs", DECLARING),
            ("src/sys/imp.rs", TYPES),
            ("src/sys/win.rs", TYPES),
        ],
        // `super::` from `src/sys/imp.rs` is `sys`, which declares no `TargetType`; the crate
        // root's is not reached (#637).
        "super_path_type_names_the_parent_alone" => vec![
            ("Cargo.toml", PACKAGE),
            ("src/lib.rs", "mod sys;\n\npub struct TargetType;\n"),
            ("src/sys/mod.rs", "pub mod imp;\n"),
            (
                "src/sys/imp.rs",
                "pub fn caller_fn(value: super::TargetType) {\n    let _ = value;\n}\n",
            ),
        ],
        // In the 2015 edition a `use` path starts at the crate root (#632).
        "type_through_use_in_2015_edition" => vec![
            (
                "Cargo.toml",
                "[package]\nname = \"bench\"\nversion = \"0.1.0\"\nedition = \"2015\"\n",
            ),
            ("src/lib.rs", "mod a;\nmod sys;\n"),
            ("src/sys.rs", TYPES),
            (
                "src/a.rs",
                "mod sys;\nuse sys::TargetType;\n\npub fn caller_fn(value: TargetType) {\n    let _ = value;\n}\n",
            ),
            ("src/a/sys.rs", TYPES),
        ],
        // A type and a trait imported by a `use` path that starts at such a module (#632).
        "type_through_use_of_module_in_scope" => vec![
            ("Cargo.toml", PACKAGE),
            (
                "src/lib.rs",
                "mod sys;\nuse sys::imp::TargetType;\n\npub fn caller_fn(value: TargetType) {\n    let _ = value;\n}\n",
            ),
            ("src/sys/mod.rs", "pub mod imp;\n"),
            ("src/sys/imp.rs", TYPES),
        ],
        "trait_through_use_of_module_in_scope" => vec![
            ("Cargo.toml", PACKAGE),
            (
                "src/lib.rs",
                "mod sys;\nuse sys::imp::TargetTrait;\n\npub struct SourceType;\n\nimpl TargetTrait for SourceType {}\n",
            ),
            ("src/sys/mod.rs", "pub mod imp;\n"),
            ("src/sys/imp.rs", TYPES),
        ],
        _ => return None,
    };
    Some(
        files
            .into_iter()
            .map(|(path, content)| (PathBuf::from(path), content.to_string()))
            .collect(),
    )
}

fn rust_import_edge_fixture(scenario: &str) -> Option<Vec<(PathBuf, String)>> {
    const PACKAGE: &str = "[package]\nname = \"fx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    const AUTH: &str = "pub struct Token;\n\npub fn issue_token() -> Token {\n    Token\n}\n";
    let files: Vec<(&str, &str)> = match scenario {
        // The crate root declares the modules and declares none of the imported names.
        "cross_module_item_import" => vec![
            ("Cargo.toml", PACKAGE),
            ("src/lib.rs", "pub mod auth;\npub mod session;\n"),
            ("src/auth.rs", AUTH),
            (
                "src/session.rs",
                "use crate::auth::issue_token;\n\npub fn open_session() {\n    issue_token();\n}\n",
            ),
        ],
        "glob_module_import" => vec![
            ("Cargo.toml", PACKAGE),
            ("src/lib.rs", "pub mod auth;\npub mod session;\n"),
            ("src/auth.rs", AUTH),
            (
                "src/session.rs",
                "use crate::auth::*;\n\npub fn open_session() {\n    issue_token();\n}\n",
            ),
        ],
        // A crate the importer's package declares re-exports the item from its root: the edge
        // names the file declaring it, in that crate.
        "workspace_dependency_reexport" => vec![
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"crates/*\"]\n",
            ),
            (
                "crates/engine/Cargo.toml",
                "[package]\nname = \"engine\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("crates/engine/src/lib.rs", "pub mod auth;\n\npub use auth::issue_token;\n"),
            ("crates/engine/src/auth.rs", AUTH),
            (
                "crates/app/Cargo.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nengine = { path = \"../engine\" }\n",
            ),
            (
                "crates/app/src/session.rs",
                "use engine::issue_token;\n\npub fn open_session() {\n    issue_token();\n}\n",
            ),
            ("crates/app/src/lib.rs", "pub mod session;\n"),
        ],
        // A path to an enum's variant names the file declaring the enum (#641).
        "enum_variant_path_import" => vec![
            ("Cargo.toml", PACKAGE),
            ("src/lib.rs", "pub mod session;\npub mod shapes;\n"),
            ("src/shapes.rs", "pub enum Shape {\n    Circle(u8),\n}\n"),
            (
                "src/session.rs",
                "use crate::shapes::Shape::Circle;\n\npub fn open_session() -> crate::shapes::Shape {\n    Circle(1)\n}\n",
            ),
        ],
        // The same variant through `shapes`' glob of its own enum (#641).
        "enum_variant_glob_reexport_import" => vec![
            ("Cargo.toml", PACKAGE),
            ("src/lib.rs", "pub mod session;\npub mod shapes;\n"),
            (
                "src/shapes.rs",
                "pub enum Shape {\n    Circle(u8),\n}\npub use Shape::*;\n",
            ),
            (
                "src/session.rs",
                "use crate::shapes::Circle;\n\npub fn open_session() -> crate::shapes::Shape {\n    Circle(1)\n}\n",
            ),
        ],
        // A crate root's `pub use` whose path starts at a module it declares names that
        // module's file (#632).
        "crate_root_reexport_through_module_in_scope" => vec![
            ("Cargo.toml", PACKAGE),
            ("src/lib.rs", "pub mod auth;\n\npub use auth::issue_token;\n"),
            ("src/auth.rs", AUTH),
        ],
        // In the 2015 edition `use auth::issue_token;` in `src/session.rs` is the crate root's
        // `auth`, though `session.rs` declares one of its own (#632).
        "use_in_2015_edition_imports_from_crate_root" => vec![
            (
                "Cargo.toml",
                "[package]\nname = \"fx\"\nversion = \"0.1.0\"\nedition = \"2015\"\n",
            ),
            ("src/lib.rs", "pub mod auth;\npub mod session;\n"),
            ("src/auth.rs", AUTH),
            (
                "src/session.rs",
                "mod auth;\nuse auth::issue_token;\n\npub fn open_session() {\n    issue_token();\n}\n",
            ),
            ("src/session/auth.rs", AUTH),
        ],
        // The package also depends on a crate named `auth`: the path may start from either.
        "reexport_through_module_in_scope_shadows_extern_crate" => vec![
            (
                "Cargo.toml",
                "[package]\nname = \"fx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nauth = \"1\"\n",
            ),
            ("src/lib.rs", "pub mod auth;\n\npub use auth::issue_token;\n"),
            ("src/auth.rs", AUTH),
        ],
        // `crate::issue_token` reaches the item only through the crate root's re-export, which no
        // module declaration proves; the crate root must not absorb the edge.
        "crate_root_reexport_fallback" => vec![
            ("Cargo.toml", PACKAGE),
            (
                "src/lib.rs",
                "pub mod api;\npub mod auth;\n\npub use auth::issue_token;\n",
            ),
            ("src/auth.rs", AUTH),
            (
                "src/api.rs",
                "use crate::issue_token;\n\npub fn login() {\n    issue_token();\n}\n",
            ),
        ],
        _ => return None,
    };
    Some(
        files
            .into_iter()
            .map(|(path, content)| (PathBuf::from(path), content.to_string()))
            .collect(),
    )
}

/// Multi-project C# fixtures for the file-level `IMPORTS` edge of a `using` directive (#681). A
/// namespace import leads to the files declaring the types the importing file names through it,
/// in the projects its project file references.
fn csharp_import_edge_fixture(scenario: &str) -> Option<Vec<(PathBuf, String)>> {
    const SDK: &str = "<Project Sdk=\"Microsoft.NET.Sdk\">\n</Project>\n";
    const WEB: &str = "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <ProjectReference Include=\"..\\Ledger\\Ledger.csproj\" />\n  </ItemGroup>\n</Project>\n";
    const ENTRY: &str = "namespace Acme.Ledger;\n\npublic class Entry { }\n";
    const RULES: &str = "namespace Acme.Ledger;\n\npublic static class Rules\n{\n    public static int Apply() => 1;\n}\n";
    const USES_ENTRY: &str = "using Acme.Ledger;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    private Entry entry;\n}\n";
    let files: Vec<(&str, &str)> = match scenario {
        // `Entry` is declared in a project the importing project references.
        "csharp_namespace_import" => vec![
            ("src/Ledger/Ledger.csproj", SDK),
            ("src/Ledger/Entry.cs", ENTRY),
            ("src/Web/Web.csproj", WEB),
            ("src/Web/Page.cs", USES_ENTRY),
        ],
        // A `global using` in another file of the project imports the namespace.
        "csharp_global_using_import" => vec![
            ("src/Ledger/Ledger.csproj", SDK),
            ("src/Ledger/Entry.cs", ENTRY),
            ("src/Web/Web.csproj", WEB),
            ("src/Web/GlobalUsings.cs", "global using Acme.Ledger;\n"),
            (
                "src/Web/Page.cs",
                "namespace Acme.Web;\n\npublic class Page\n{\n    private Entry entry;\n}\n",
            ),
        ],
        // An alias names the type itself.
        "csharp_alias_type_import" => vec![
            ("src/Ledger/Ledger.csproj", SDK),
            ("src/Ledger/Entry.cs", ENTRY),
            ("src/Web/Web.csproj", WEB),
            (
                "src/Web/Page.cs",
                "using Item = Acme.Ledger.Entry;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    private Item item;\n}\n",
            ),
        ],
        // `using static` names the type whose static members it imports.
        "csharp_static_type_import" => vec![
            ("src/Ledger/Ledger.csproj", SDK),
            ("src/Ledger/Rules.cs", RULES),
            ("src/Web/Web.csproj", WEB),
            (
                "src/Web/Page.cs",
                "using static Acme.Ledger.Rules;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    private int value = Apply();\n}\n",
            ),
        ],
        // A standard-library namespace is a module edge; the repository's own `File`, in a
        // namespace the file does not import, is not the `File` it names.
        "csharp_external_namespace_import" => vec![
            ("App.csproj", SDK),
            (
                "src/Storage/File.cs",
                "namespace Acme.Storage;\n\npublic static class File\n{\n    public static string ReadAllText(string path) => path;\n}\n",
            ),
            (
                "src/Web/Page.cs",
                "using System.IO;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    private FileInfo info;\n    public string Read() => File.ReadAllText(\"a\");\n}\n",
            ),
        ],
        // The declaring project is not referenced, so its types are not visible.
        "csharp_namespace_not_referenced" => vec![
            ("src/Ledger/Ledger.csproj", SDK),
            ("src/Ledger/Entry.cs", ENTRY),
            ("src/Web/Web.csproj", SDK),
            ("src/Web/Page.cs", USES_ENTRY),
        ],
        // Two imported namespaces declare `Entry`; C# picks neither.
        "csharp_ambiguous_namespace_import" => vec![
            ("App.csproj", SDK),
            ("src/Ledger/Entry.cs", ENTRY),
            (
                "src/Billing/Entry.cs",
                "namespace Acme.Billing;\n\npublic class Entry { }\n",
            ),
            (
                "src/Web/Page.cs",
                "using Acme.Billing;\nusing Acme.Ledger;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    private Entry entry;\n}\n",
            ),
        ],
        // The file's own namespace declares `Entry`, which C# finds before any directive.
        "csharp_enclosing_namespace_takes_name" => vec![
            ("App.csproj", SDK),
            ("src/Ledger/Entry.cs", ENTRY),
            (
                "src/Web/Entry.cs",
                "namespace Acme.Web;\n\npublic class Entry { }\n",
            ),
            ("src/Web/Page.cs", USES_ENTRY),
        ],
        // An `internal` type of a referenced project is not visible to the importer.
        "csharp_internal_type_not_visible" => vec![
            ("src/Ledger/Ledger.csproj", SDK),
            (
                "src/Ledger/Entry.cs",
                "namespace Acme.Ledger;\n\ninternal class Entry { }\n",
            ),
            ("src/Web/Web.csproj", WEB),
            ("src/Web/Page.cs", USES_ENTRY),
        ],
        // A member-access receiver may be an inherited member; it proves no edge.
        "csharp_receiver_only_import" => vec![
            ("src/Ledger/Ledger.csproj", SDK),
            ("src/Ledger/Rules.cs", RULES),
            ("src/Web/Web.csproj", WEB),
            (
                "src/Web/Page.cs",
                "using Acme.Ledger;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    public int Value() => Rules.Apply();\n}\n",
            ),
        ],
        _ => return None,
    };
    Some(
        files
            .into_iter()
            .map(|(path, content)| (PathBuf::from(path), content.to_string()))
            .collect(),
    )
}

/// C# fixtures for the declarations C# itself binds a name to, each named by the scenario of the
/// cases that read it. The identifiers are invented.
fn csharp_relationship_fixture(scenario: &str) -> Option<Vec<(PathBuf, String)>> {
    const DIAGNOSTICS: &str = "namespace Acme.Diagnostics\n{\n    public interface ILogger\n    {\n        void Log(string message);\n    }\n}\n";
    const FORM: &str = "namespace Acme;\n\npublic class Rules\n{\n    public bool Validate() => true;\n}\n\npublic class Form\n{\n    public static bool Validate() => false;\n\n    public class Field : Rules\n    {\n        public bool Check() => Validate();\n    }\n\n    public class Plain\n    {\n        public bool Check() => Validate();\n    }\n}\n";
    const BASES: &str = "namespace Acme;\n\npublic class IOBuffer { }\n\npublic interface Ledger { }\n\npublic class Reader : IOBuffer { }\n\npublic class Book : Ledger { }\n";
    let files: Vec<(&str, &str)> = match scenario {
        // `Vendor.Logging.ILogger` is no `ILogger` of a namespace the file opens.
        "csharp_qualified_type_outside_repository" => vec![
            ("src/Diagnostics.cs", DIAGNOSTICS),
            (
                "src/Worker.cs",
                "using Acme.Diagnostics;\n\nnamespace Acme.Jobs;\n\npublic class Worker\n{\n    public void Run(Vendor.Logging.ILogger other) { other.Log(\"a\"); }\n}\n",
            ),
        ],
        // `Diagnostics` is found in the enclosing namespace `Acme`.
        "csharp_qualified_type_through_enclosing_namespace" => vec![
            ("src/Diagnostics.cs", DIAGNOSTICS),
            (
                "src/Worker.cs",
                "namespace Acme.Jobs;\n\npublic class Worker\n{\n    public void Run(Diagnostics.ILogger near) { }\n}\n",
            ),
        ],
        // `Entry` inside `Ledger` is the nested type `Ledger` inherits from `Book`.
        "csharp_nested_type_of_base_type" => vec![(
            "src/Book.cs",
            "namespace Acme;\n\npublic class Entry { }\n\npublic class Book\n{\n    public class Entry { }\n}\n\npublic class Ledger : Book\n{\n    public void Run(Entry entry) { }\n}\n",
        )],
        // The `foreach` variable `item`, whose type is not read, hides the field `item`.
        "csharp_untyped_local_hides_field" => vec![(
            "src/Desk.cs",
            "using System.Collections.Generic;\n\nnamespace Acme;\n\npublic class Store\n{\n    public void Save() { }\n}\n\npublic class Draft\n{\n    public void Save() { }\n}\n\npublic class Desk\n{\n    private Store item = new Store();\n\n    public void Loop(List<Draft> drafts)\n    {\n        foreach (var item in drafts) { item.Save(); }\n    }\n}\n",
        )],
        // A class named like an interface is extended; an interface named like a class is
        // implemented.
        "csharp_class_named_like_interface" | "csharp_interface_named_like_class" => {
            vec![("src/Types.cs", BASES)]
        }
        // An override of `Write(char)` leaves the base's `Write(string)` beside it.
        "csharp_override_keeps_base_overload" => vec![(
            "src/Sinks.cs",
            "namespace Acme;\n\npublic class Sink\n{\n    public virtual void Write(char c) { }\n    public virtual void Write(string s) { }\n}\n\npublic class Echo : Sink\n{\n    public override void Write(char c) { }\n    public void Run() { Write(\"abc\"); }\n}\n",
        )],
        // A base class outside the repository may declare a `Write` C# prefers.
        "csharp_member_below_outside_base" => vec![(
            "src/Journal.cs",
            "namespace Acme;\n\npublic class Journal : Vendor.IO.Writer\n{\n    public void Write(char value) { }\n    public void Run() => Write(\"abc\");\n}\n",
        )],
        // `store.Save("a", 2)` binds the extension block's `Save(string, int)`.
        "csharp_extension_block_overload" => vec![(
            "src/Store.cs",
            "namespace Acme;\n\npublic interface IStore\n{\n    void Save(string key);\n}\n\npublic static class StoreExtensions\n{\n    extension(IStore store)\n    {\n        public void Save(string key, int copies) { }\n    }\n}\n\npublic class Desk\n{\n    public void Run(IStore store) { store.Save(\"a\", 2); }\n}\n",
        )],
        // A nested type's bare call reaches what it inherits before the outer type's static.
        "csharp_nested_type_inherits_before_outer" | "csharp_nested_type_reaches_outer_static" => {
            vec![("src/Form.cs", FORM)]
        }
        // After `using Acme.Deep;`, `Log.ISink` is no `Acme.Deep.Log.ISink`: a namespace opens
        // its types, not its namespaces.
        "csharp_using_opens_no_child_namespace" => vec![
            (
                "src/Sinks.cs",
                "namespace Acme.Deep.Log\n{\n    public interface ISink\n    {\n        void Emit();\n    }\n}\n",
            ),
            (
                "src/App.cs",
                "using Acme.Deep;\n\nnamespace Acme.App\n{\n    public class User\n    {\n        public void F(Log.ISink sink) { sink.Emit(); }\n    }\n}\n",
            ),
        ],
        // A file read by pattern only declares `Send(this IPort, string, int)`, in scope through
        // `using static`; it never writes `Ping` before `(`.
        "csharp_pattern_read_extension_using_static" | "csharp_pattern_read_extension_name_scoped" => {
            vec![
                (
                    "src/Port.cs",
                    if scenario == "csharp_pattern_read_extension_using_static" {
                        "using static Acme.Ext.PortExtensions;\n\nnamespace Other\n{\n    public interface IPort\n    {\n        void Send(string key);\n        void Ping(string key);\n    }\n\n    public class Caller\n    {\n        public void Run(IPort port) { port.Send(\"a\", 2); }\n    }\n}\n"
                    } else {
                        "using static Acme.Ext.PortExtensions;\n\nnamespace Other\n{\n    public interface IPort\n    {\n        void Send(string key);\n        void Ping(string key);\n    }\n\n    public class Caller\n    {\n        public void Run(IPort port) { port.Ping(\"a\"); }\n    }\n}\n"
                    },
                ),
                (
                    "src/PortExtensions.cs",
                    "namespace Acme.Ext\n{\n    public static class PortExtensions\n    {\n        public static void Send(this Other.IPort port, string key, int copies)\n        {\n#if NET\n            if (copies > 0) {\n#else\n            if (copies < 0) {\n#endif\n            }\n        }\n    }\n}\n",
                ),
            ]
        }
        // A derived `Get(string)` hides no base `Get<T>(string)`.
        "csharp_generic_arity_not_hidden" => vec![(
            "src/Store.cs",
            "namespace Acme;\n\npublic class Base\n{\n    public T Get<T>(string key) => default;\n}\n\npublic class Derived : Base\n{\n    public object Get(string key) => null;\n}\n\npublic class Caller\n{\n    public void Run(Derived d) { d.Get<int>(\"k\"); }\n}\n",
        )],
        // An extension method returning a tuple, or taking `ref this`, is an extension method.
        "csharp_extension_tuple_return" | "csharp_extension_ref_this" => vec![(
            "src/Port.cs",
            if scenario == "csharp_extension_tuple_return" {
                "namespace Acme;\n\npublic interface IPort\n{\n    void Ping(string key);\n}\n\npublic static class PortExtensions\n{\n    public static (int A, int B) Ping(this IPort port, string key, int copies) => (0, 0);\n}\n\npublic class Caller\n{\n    public void Run(IPort port) { port.Ping(\"a\", 2); }\n}\n"
            } else {
                "namespace Acme;\n\npublic struct Counter\n{\n    public void Bump(string label) { }\n}\n\npublic static class CounterExtensions\n{\n    public static void Bump(ref this Counter counter, int n) { }\n}\n\npublic class Caller\n{\n    public void Run(Counter counter) { counter.Bump(2); }\n}\n"
            },
        )],
        // `Entry` in `L` and in `R` are two types: `R.Derived.Take(Entry)` hides no
        // `L.Base.Take(Entry)`.
        "csharp_same_text_other_parameter_type" => vec![(
            "src/Types.cs",
            "namespace L\n{\n    public class Entry { }\n\n    public class Base\n    {\n        public void Take(Entry e) { }\n    }\n}\n\nnamespace R\n{\n    public class Entry { }\n\n    public class Derived : L.Base\n    {\n        public void Take(Entry e) { }\n    }\n\n    public class Caller\n    {\n        public void Run(Derived d) { d.Take(null); }\n    }\n}\n",
        )],
        // `new Point()` binds a struct's parameterless constructor, `new Service(1)` a primary one.
        "csharp_struct_parameterless_constructor" | "csharp_primary_constructor" => vec![(
            "src/Make.cs",
            if scenario == "csharp_struct_parameterless_constructor" {
                "namespace Acme;\n\npublic struct Point\n{\n    public Point(int x) { }\n}\n\npublic class Maker\n{\n    public void Run() { var point = new Point(); }\n}\n"
            } else {
                "namespace Acme;\n\npublic class Service(int size)\n{\n    public Service(string name) : this(0) { }\n}\n\npublic class Maker\n{\n    public void Run() { var service = new Service(1); }\n}\n"
            },
        )],
        // `Entry` inside `Box<Entry>` is the type parameter.
        "csharp_type_parameter_named_like_type" => vec![(
            "src/Box.cs",
            "namespace Acme;\n\npublic class Entry { }\n\npublic class Box<Entry>\n{\n    public void Run(Entry e) { }\n}\n",
        )],
        // Recovery reads a part of `Store` as one error node, so its `Save(string, int)` is lost.
        "csharp_syntax_error_hides_overload" => vec![
            (
                "src/Store.cs",
                "namespace F1;\n\npublic partial class Store\n{\n    public void Save(string key) { }\n}\n\npublic class Caller\n{\n    public void Run(Store store) { store.Save(\"a\", 2); }\n}\n",
            ),
            (
                "src/StoreSave.cs",
                "namespace F1;\n\npublic delegate void Saved(Store store);\n\npublic partial class Store\n{\n    public void Save(string key, int copies) { }\n\n    internal static void Configure(Handler handler, Options options)\n    {\n#if NET\n        if (!Platform.IsBrowser()) {\n#endif\n        handler.UseCookies = false;\n        if (options.Credentials != null) handler.Credentials = options.Credentials;\n        if (options.Callback != null)\n            handler.Validate =\n                (request, cert) => options.Callback(request, cert);\n\n        if (options.Certificates != null) {\n            handler.Certificates.AddRange(options.Certificates);\n        }\n#if NET\n        }\n#endif\n        handler.AllowAutoRedirect = false;\n\n#if NET\n        if (!Platform.IsBrowser() && !Platform.IsMobile()) {\n#endif\n        if (handler.SupportsProxy) handler.Proxy = options.Proxy;\n#if NET\n        }\n#endif\n    }\n}\n",
            ),
        ],
        _ => return None,
    };
    Some(
        files
            .into_iter()
            .map(|(path, content)| (PathBuf::from(path), content.to_string()))
            .collect(),
    )
}

fn import_source(language: RelationshipBenchLanguage, _dependency: bool) -> String {
    match language {
        RelationshipBenchLanguage::Rust => "use std::fmt;\npub fn caller_fn() { let _ = fmt::Error; }\n".into(),
        RelationshipBenchLanguage::TypeScript => "import * as fs from \"node:fs\";\nexport function callerFn() { void fs; }\n".into(),
        RelationshipBenchLanguage::JavaScript => "import * as fs from \"node:fs\";\nexport function callerFn() { void fs; }\n".into(),
        RelationshipBenchLanguage::Python => "import os\ndef caller_fn():\n    return os.name\n".into(),
        RelationshipBenchLanguage::Java => "import java.util.List;\nclass Bench { List<String> value; }\n".into(),
        RelationshipBenchLanguage::Go => "package bench\nimport \"fmt\"\nfunc CallerFn() { fmt.Println(\"ok\") }\n".into(),
        RelationshipBenchLanguage::CSharp => "using System.IO;\nclass Bench { string CallerFn() => Path.GetTempPath(); }\n".into(),
    }
}

fn no_import_source(language: RelationshipBenchLanguage) -> String {
    match language {
        RelationshipBenchLanguage::Rust => "pub fn caller_fn() {}\n".into(),
        RelationshipBenchLanguage::TypeScript => "export function callerFn() {}\n".into(),
        RelationshipBenchLanguage::JavaScript => "export function callerFn() {}\n".into(),
        RelationshipBenchLanguage::Python => "def caller_fn(): pass\n".into(),
        RelationshipBenchLanguage::Java => "class Bench {}\n".into(),
        RelationshipBenchLanguage::Go => "package bench\nfunc CallerFn() {}\n".into(),
        RelationshipBenchLanguage::CSharp => "class Bench { void CallerFn() { } }\n".into(),
    }
}

fn unrelated_live_fixture_file(language: RelationshipBenchLanguage) -> (PathBuf, String) {
    let path = match language {
        RelationshipBenchLanguage::Rust => "src/unrelated.rs",
        RelationshipBenchLanguage::TypeScript => "src/unrelated.ts",
        RelationshipBenchLanguage::JavaScript => "src/unrelated.js",
        RelationshipBenchLanguage::Python => "src/unrelated.py",
        RelationshipBenchLanguage::Java => "src/Unrelated.java",
        RelationshipBenchLanguage::Go => "unrelated.go",
        RelationshipBenchLanguage::CSharp => "src/Unrelated.cs",
    };
    let content = match language {
        RelationshipBenchLanguage::Rust => "pub fn unrelated_noise() {}\n",
        RelationshipBenchLanguage::TypeScript => "export function unrelatedNoise() {}\n",
        RelationshipBenchLanguage::JavaScript => "export function unrelatedNoise() {}\n",
        RelationshipBenchLanguage::Python => "def unrelated_noise(): pass\n",
        RelationshipBenchLanguage::Java => "class Unrelated {}\n",
        RelationshipBenchLanguage::Go => "package bench\nfunc UnrelatedNoise() {}\n",
        RelationshipBenchLanguage::CSharp => "class Unrelated { }\n",
    };
    (PathBuf::from(path), content.into())
}

#[cfg(test)]
mod relationship_live_tests {
    use super::*;

    #[test]
    fn live_marker_is_explicit_and_not_a_real_path() {
        assert!(is_live_relationship_observation_path(Path::new("@live")));
        assert!(!is_live_relationship_observation_path(Path::new("observations.json")));
    }

    #[test]
    fn frozen_corpus_requires_all_adversarial_families() {
        let endpoint = RelationshipBenchEndpoint {
            kind: RelationshipBenchEndpointKind::Symbol,
            selector: "caller_fn".into(),
            identity: "symbol:caller".into(),
        };
        let corpus = RelationshipBenchCorpus {
            schema_version: RELATIONSHIP_BENCH_SCHEMA_VERSION.into(),
            corpus_version: "test".into(),
            status: RelationshipBenchCorpusStatus::Frozen,
            cases: vec![RelationshipBenchCase {
                id: "only-one".into(),
                fixture_id: "fixture".into(),
                split: RelationshipBenchSplit::Holdout,
                language: RelationshipBenchLanguage::Rust,
                relationship: GraphEdgeType::Calls,
                capability_state: RelationshipBenchCapabilityState::Authoritative,
                source: endpoint,
                expected_outcome: RelationshipBenchExpectedOutcome::MustNotEmit,
                expected_target: None,
                expected_source_range: None,
                expected_proof_kinds: BTreeSet::new(),
                forbidden_proof_kinds: BTreeSet::new(),
                candidate_count_expected: None,
                metamorphic_group: None,
                forbid_heuristic_edges: false,
                scenario: "same_simple_name".into(),
                notes: None,
            }],
        };
        assert!(validate_live_relationship_scenario_coverage(&corpus).is_err());
    }
}
