fn require_current_analysis_semantics(
    store: &SqliteStore,
) -> anyhow::Result<()> {
    let manifest = open_kioku_storage::MetadataStore::manifest(store)?;
    let compatibility = open_kioku_core::classify_analysis_semantics(
        manifest
            .as_ref()
            .and_then(|manifest| manifest.analysis_semantics.as_ref()),
        &open_kioku_core::AnalysisSemanticsState::current(),
    );
    if compatibility.status.allows_authoritative_relationships() {
        return Ok(());
    }
    anyhow::bail!(
        "authoritative relationship evidence unavailable: analysis semantics {:?}: {}; stored={}, current={}; affected components [{}], languages [{}]; {}",
        compatibility.status,
        compatibility.reasons.join("; "),
        compatibility.stored_fingerprint.as_deref().unwrap_or("missing"),
        compatibility.current_fingerprint,
        compatibility.affected_components.join(", "),
        compatibility.affected_languages.join(", "),
        compatibility.recommended_action
    )
}

fn relationship_resolution_summary_lines(
    report: &open_kioku_core::ResolutionQualityReport,
) -> Vec<String> {
    if report.by_relationship.is_empty() {
        return Vec::new();
    }
    let mut lines = vec!["Relationship resolution:".to_string()];
    for (relationship, metrics) in &report.by_relationship {
        lines.push(format!(
            "  {relationship}: {} proven / {} candidates, {} ambiguous, {} unresolved, {} external, {} heuristic candidates retained",
            metrics.proven,
            metrics.candidates_considered,
            metrics.ambiguous,
            metrics.unresolved,
            metrics.external,
            metrics.heuristic_candidates_retained,
        ));
    }
    lines
}

pub async fn run_cli() -> anyhow::Result<()> {
    tracing_subscriber::fmt().with_env_filter("warn").init();
    let cli = Cli::parse();
    let repo = cli.repo.clone();
    match cli.command {
        Command::Init { repo: command_repo } => {
            let repo = resolve_repo(&repo, command_repo);
            std::fs::create_dir_all(repo.join(".ok"))?;
            OkConfig::write_default(repo.join("ok.toml"))?;
            print_text_or_json(
                cli.json,
                "Open Kioku is ready.\n\nNext:\n  ok index\n  ok doctor\n  ok mcp install cursor\n\nIf this is useful, star the repo:\nhttps://github.com/shivyadavus/open-kioku",
                &serde_json::json!({"status":"initialized"}),
            )?;
        }
        Command::Index {
            repo: command_repo,
            with_scip,
            mode,
            workspace,
            from_snapshot,
        } => {
            let repo = resolve_repo(&repo, command_repo);
            let mode = parse_index_mode(&mode)?;
            if mode == IndexMode::CrossProject {
                let workspace = workspace.ok_or_else(|| {
                    anyhow::anyhow!("--workspace is required for cross-project indexing")
                })?;
                let report = build_cross_project_workspace(&workspace)?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    print_workspace_link_report(&report);
                }
                return Ok(());
            }
            if from_snapshot.as_deref() == Some("auto") {
                // The same checks as `ok snapshot import`, without `--allow-foreign`: an
                // artifact whose revision cannot be verified here is refused, and the
                // repository is indexed from source instead.
                match snapshot_import(&repo, false) {
                    Ok(report) => {
                        if cli.json {
                            println!("{}", serde_json::to_string_pretty(&report)?);
                        } else {
                            println!(
                                "Imported snapshot from {} and rebuilt search index",
                                report.artifact_path.display()
                            );
                            print_snapshot_import_outcome(&report);
                        }
                        return Ok(());
                    }
                    Err(err) => {
                        eprintln!("snapshot import unavailable; falling back to full index: {err}");
                    }
                }
            }
            let snapshot = index_repo_with_scip_mode(&repo, with_scip.as_deref(), mode)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&snapshot.manifest)?);
            } else {
                println!(
                    "Indexed {} files, {} symbols, {} chunks in {} mode",
                    snapshot.manifest.file_count,
                    snapshot.manifest.symbol_count,
                    snapshot.manifest.chunk_count,
                    snapshot.manifest.index_mode
                );
                // The one line that makes a silent omission visible: what discovery saw
                // versus what the index holds, with every gap attributed to a skip rule.
                if let Some(coverage) = snapshot.manifest.quality.coverage.as_ref() {
                    println!("coverage: {}", coverage.summary_line());
                    // The ratio is computed over considered files, so it reads near-100% on the
                    // very repositories a gap describes. The verdict has to be printed beside it.
                    for gap in coverage.gaps() {
                        println!("coverage gap: {}", gap.caveat());
                    }
                }
                println!(
                    "redaction: {}",
                    redaction_summary(&snapshot.manifest.quality)
                );
                if let Some(caveat) = deleted_content_caveat(&snapshot.manifest.quality) {
                    println!("deleted content: {caveat}");
                }
                if let Some(caveat) = derived_store_caveat(&snapshot.manifest.quality) {
                    println!("derived stores: {caveat}");
                }
                if let Some(scip) = &snapshot.scip {
                    println!(
                        "SCIP: mode {:?}, imported {} index(es), {} exact references",
                        scip.mode,
                        scip.imported_paths.len(),
                        scip.exact_references
                    );
                    for attempt in &scip.generator_attempts {
                        println!(
                            "SCIP {}: {:?} - {}",
                            attempt.language, attempt.status, attempt.message
                        );
                    }
                }
                if let Some(report) = snapshot.manifest.quality.resolution_quality.as_ref() {
                    for line in relationship_resolution_summary_lines(report) {
                        println!("{line}");
                    }
                }
            }
        }
        Command::Snapshot { command } => match command {
            SnapshotCommand::Export { quality } => {
                let report = snapshot_export(&repo, quality)?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    println!(
                        "Exported {} snapshot to {}",
                        report.quality,
                        report.artifact_path.display()
                    );
                    println!(
                        "Metadata: {} ({} -> {} bytes)",
                        report.metadata_path.display(),
                        report.metadata.original_size_bytes,
                        report.metadata.compressed_size_bytes
                    );
                }
            }
            SnapshotCommand::Import { allow_foreign } => {
                let report = snapshot_import(&repo, allow_foreign)?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    println!("Imported snapshot from {}", report.artifact_path.display());
                    if report.rebuilt_search {
                        println!("Rebuilt Tantivy search index from imported SQLite index");
                    }
                    print_snapshot_import_outcome(&report);
                }
            }
            SnapshotCommand::Doctor => {
                let report = snapshot_doctor(&repo);
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    print_snapshot_doctor_report(&report);
                }
            }
        },
        Command::Watch { repo: command_repo } => {
            let repo = resolve_repo(&repo, command_repo);
            open_kioku_watch::watch_repo(&repo)?;
        }
        Command::Status {
            repo: command_repo,
            markdown,
            write,
            exit_code,
            full,
        } => {
            let repo = resolve_repo(&repo, command_repo);
            let manifest = load_index_manifest(&repo)?;
            let detail = if full {
                StatusDetail::Full
            } else {
                StatusDetail::Summary
            };
            let doctor = if markdown || write.is_some() || exit_code {
                Some(doctor_report(&repo))
            } else {
                None
            };
            if markdown || write.is_some() {
                let doctor_ref = doctor
                    .as_ref()
                    .expect("doctor report should be available for status snapshot");
                let rendered =
                    render_status_markdown(&repo, manifest.as_ref(), doctor_ref, detail);
                if let Some(path) = write {
                    fs::write(&path, rendered)?;
                    if cli.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "ok": doctor_ref.ok,
                                "path": path,
                            }))?
                        );
                    } else {
                        println!("Wrote Open Kioku status snapshot to {}", path.display());
                    }
                } else {
                    println!("{rendered}");
                }
            } else if cli.json {
                // The same object MCP `repo_status` returns: `indexed: false` with the next
                // step for a repository nobody has indexed, never a bare `null`.
                let Some(manifest) = manifest else {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(
                            &SqliteStore::repo_not_indexed_status(&repo)?
                        )?
                    );
                    return Ok(());
                };
                let compatibility = analysis_semantics_compatibility_for_manifest(Some(&manifest));
                // Summarized lists unless `--full`; the same builder MCP `repo_status` uses.
                let mut status = manifest.status_value(detail)?;
                if let Some(object) = status.as_object_mut() {
                    object.insert("indexed".into(), serde_json::Value::Bool(true));
                    object.insert("analysis_semantics_status".into(), serde_json::to_value(compatibility)?);
                    // Mirrors the MCP `repo_status` tool: null when the manifest predates
                    // coverage recording, so a reader cannot mistake absence for 100%.
                    let coverage = manifest.quality.coverage.as_ref();
                    object.insert(
                        "coverage".into(),
                        match detail {
                            StatusDetail::Full => serde_json::to_value(coverage)?,
                            StatusDetail::Summary => serde_json::to_value(
                                coverage.map(open_kioku_core::IndexCoverage::status_view),
                            )?,
                        },
                    );
                    // The coverage verdict context packs and plans price, mirrored by MCP
                    // `repo_status`. Absent with `coverage`, so a missing record never reads
                    // as a repository without gaps.
                    if let Some(coverage) = manifest.quality.coverage.as_ref() {
                        object.insert(
                            "coverage_gaps".into(),
                            serde_json::to_value(coverage.gaps())?,
                        );
                    }
                    // Also mirrored: the fingerprint above passes on a pre-4.0 index whose
                    // edges were discarded on open, so the marker is reported beside it.
                    object.insert(
                        "graph_rebuild_required".into(),
                        serde_json::Value::Bool(index_graph_rebuild_required(&repo)?),
                    );
                }
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else if let Some(manifest) = manifest {
                println!(
                    "Healthy index: {} files, {} symbols, {} skipped, mode {}, indexed at {}",
                    manifest.file_count,
                    manifest.symbol_count,
                    manifest.quality.skipped_paths.len(),
                    manifest.index_mode,
                    manifest.indexed_at
                );
                match manifest.quality.coverage.as_ref() {
                    Some(coverage) => {
                        println!("Coverage: {}", coverage.summary_line());
                        for gap in coverage.gaps() {
                            println!("Coverage gap: {}", gap.caveat());
                        }
                    }
                    None => println!("Coverage: not recorded by this index; run `ok index .`"),
                }
                println!(
                    "Redaction: {}",
                    redaction_summary(&manifest.quality)
                );
                if let Some(caveat) = deleted_content_caveat(&manifest.quality) {
                    println!("Deleted content: {caveat}");
                }
                if let Some(caveat) = derived_store_caveat(&manifest.quality) {
                    println!("Derived stores: {caveat}");
                }
                if let Some(snapshot) = &manifest.snapshot {
                    println!("Snapshot: {}", snapshot_provenance_summary(snapshot));
                }
                let semantics = analysis_semantics_compatibility_for_manifest(Some(&manifest));
                println!(
                    "Analysis semantics: {:?}; stored={}, current={}",
                    semantics.status,
                    semantics.stored_fingerprint.as_deref().unwrap_or("missing"),
                    semantics.current_fingerprint
                );
                if !semantics.status.allows_authoritative_relationships() {
                    println!("Relationship authority unavailable: {}", semantics.reasons.join("; "));
                    println!("Recommended action: {}", semantics.recommended_action);
                }
                if index_graph_rebuild_required(&repo)? {
                    println!("Relationship authority unavailable: {GRAPH_REBUILD_REQUIRED_MESSAGE}");
                }
                if let Some(report) = manifest.quality.resolution_quality.as_ref() {
                    for line in relationship_resolution_summary_lines(report) {
                        println!("{line}");
                    }
                }
                if full {
                    let quality = &manifest.quality;
                    println!("Quality notes ({}):", quality.quality_notes.len());
                    for note in &quality.quality_notes {
                        println!("- [{}] {}", note_kind_label(note), note.message);
                    }
                    println!("Skipped paths ({}):", quality.skipped_paths.len());
                    for skipped in &quality.skipped_paths {
                        println!(
                            "- {} ({}, {})",
                            skipped.path.display(),
                            skipped.reason.label(),
                            skipped.source.label()
                        );
                    }
                }
            } else {
                // The sentence MCP `repo_status` returns, and why the manifest was withdrawn
                // when it was: the rows are still there and the next run rebuilds them.
                let status = SqliteStore::repo_not_indexed_status(&repo)?;
                println!("{}", status.message);
                if let Some(reason) = status.reason {
                    println!("{reason}");
                }
            }
            if exit_code && !doctor.as_ref().map(|report| report.ok).unwrap_or(true) {
                anyhow::bail!("Open Kioku status has failing readiness checks");
            }
        }
        Command::Doctor {
            repo: command_repo,
            format,
        } => {
            let repo = resolve_repo(&repo, command_repo);
            let report = doctor_report(&repo);
            let ok = report.ok;
            if cli.json || format == DoctorFormat::Json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("Open Kioku doctor for {}", report.repo.display());
                for check in &report.checks {
                    let marker = match check.status {
                        CheckStatus::Pass => "[ok]",
                        CheckStatus::Warn => "[warn]",
                        CheckStatus::Fail => "[fail]",
                    };
                    println!("{marker:<6} {:<16} {}", check.name, check.message);
                }
                if let Some(coverage) = report.coverage.as_ref() {
                    println!("\nCoverage by language:");
                    for line in coverage_table_lines(coverage) {
                        println!("  {line}");
                    }
                    for line in coverage_policy_lines(coverage) {
                        println!("{line}");
                    }
                }
                let passes = report
                    .checks
                    .iter()
                    .filter(|c| matches!(c.status, CheckStatus::Pass))
                    .count();
                let warns = report
                    .checks
                    .iter()
                    .filter(|c| matches!(c.status, CheckStatus::Warn))
                    .count();
                let fails = report
                    .checks
                    .iter()
                    .filter(|c| matches!(c.status, CheckStatus::Fail))
                    .count();
                println!(
                    "\n{} checks passed, {} warnings, {} failures",
                    passes, warns, fails
                );

                if !report.next_steps.is_empty() {
                    println!("\nNext steps:");
                    for step in &report.next_steps {
                        println!("- {step}");
                    }
                }
            }
            if !ok {
                std::process::exit(1);
            }
        }
        Command::Setup { command } => match command {
            SetupCommand::Audit {
                repo: command_repo,
                markdown,
                write,
                exit_code,
            } => {
                let repo = resolve_repo(&repo, command_repo);
                let report = setup_audit_report(&repo);
                if markdown || write.is_some() {
                    let rendered = render_setup_audit_markdown(&report);
                    if let Some(path) = write {
                        fs::write(&path, rendered)?;
                        if cli.json {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&serde_json::json!({
                                    "ok": report.ok,
                                    "path": path,
                                }))?
                            );
                        } else {
                            println!("Wrote Open Kioku setup audit to {}", path.display());
                        }
                    } else {
                        println!("{rendered}");
                    }
                } else if cli.json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    print_setup_audit_report(&report);
                }
                if exit_code && !report.ok {
                    anyhow::bail!("Open Kioku setup audit has failing checks");
                }
            }
            SetupCommand::Agent { args } => {
                setup_agent(args, cli.json, &repo)?;
            }
        },
        Command::Graph { command } => match command {
            GraphCommand::Query {
                dsl,
                limit,
                max_depth,
                timeout_ms,
                format,
            } => {
                let store = open_store(&repo)?;
                require_current_analysis_semantics(&store)?;
                let ast = open_kioku_graph::query::parse_graph_query(&dsl)?;
                let options = open_kioku_graph::query::GraphQueryOptions {
                    limit,
                    max_depth,
                    deadline_ms: timeout_ms,
                    ..Default::default()
                };
                let result = open_kioku_graph::query::execute_graph_query(
                    &store as &dyn open_kioku_storage::GraphStore,
                    &ast,
                    options,
                )?;
                if format.to_lowercase() == "json" {
                    println!("{}", serde_json::to_string_pretty(&result)?);
                } else {
                    println!("{:?}", result);
                }
            }
            GraphCommand::Schema { format } => {
                let store = open_store(&repo).ok();
                let manifest = store
                    .as_ref()
                    .and_then(|store| open_kioku_storage::MetadataStore::manifest(store).ok())
                    .flatten();
                let schema = open_kioku_graph::schema::current_schema_with_manifest(
                    store
                        .as_ref()
                        .map(|s| s as &dyn open_kioku_storage::GraphStore),
                    manifest.as_ref(),
                );
                if format.to_lowercase() == "markdown" {
                    let mut lines = vec![
                        format!("# Open Kioku Evidence Graph Schema v{}", schema.version),
                        "".to_string(),
                    ];

                    if !schema.feature_flags.is_empty() {
                        lines.push("## Supported Features".to_string());
                        for feature in &schema.feature_flags {
                            lines.push(format!("- `{}`", feature));
                        }
                        lines.push("".to_string());
                    }

                    if !schema.query_features.is_empty() {
                        lines.push("## Query Features".to_string());
                        for feature in &schema.query_features {
                            lines.push(format!("- `{}`", feature));
                        }
                        lines.push("".to_string());
                    }

                    if !schema.syntax.is_empty() {
                        lines.push("## Query Syntax".to_string());
                        for sentence in &schema.syntax {
                            lines.push(format!("- {}", escape_markdown(sentence)));
                        }
                        lines.push("".to_string());
                    }

                    if !schema.examples.is_empty() {
                        lines.push("## Query Examples".to_string());
                        for example in &schema.examples {
                            lines.push(format!(
                                "- `{}`: {}",
                                example.query,
                                escape_markdown(&example.description)
                            ));
                        }
                        lines.push("".to_string());
                    }

                    if !schema.unsupported.is_empty() {
                        lines.push("## Unsupported Query Forms".to_string());
                        for form in &schema.unsupported {
                            lines.push(format!(
                                "- `{}` (`{}`): {}",
                                form.form,
                                form.example,
                                escape_markdown(&form.alternative)
                            ));
                        }
                        lines.push("".to_string());
                    }

                    if !schema.evidence_source_types.is_empty() {
                        lines.push("## Evidence Source Types".to_string());
                        for source_type in &schema.evidence_source_types {
                            lines.push(format!("- `{}`", source_type));
                        }
                        lines.push("".to_string());
                    }

                    if !schema.optional_evidence.is_empty() {
                        lines.push("## Optional Evidence Availability".to_string());
                        for evidence in &schema.optional_evidence {
                            lines.push(format!(
                                "- `{}`: {} (count: {})",
                                evidence.name, evidence.status, evidence.evidence_count
                            ));
                            for caveat in &evidence.caveats {
                                lines.push(format!("  - caveat: {}", caveat));
                            }
                        }
                        lines.push("".to_string());
                    }

                    lines.push("## Node Types".to_string());
                    for node in &schema.node_types {
                        let status = if node.stable {
                            "Stable"
                        } else {
                            "Experimental"
                        };
                        lines.push(format!("### {} ({})", node.name, status));
                        lines.push(node.description.clone());
                        if !node.required_fields.is_empty() {
                            lines.push(
                                "- **Required**: ".to_string() + &node.required_fields.join(", "),
                            );
                        }
                        if !node.optional_fields.is_empty() {
                            lines.push(
                                "- **Optional**: ".to_string() + &node.optional_fields.join(", "),
                            );
                        }
                        lines.push("".to_string());
                    }

                    lines.push("## Edge Types".to_string());
                    for edge in &schema.edge_types {
                        let status = if edge.stable {
                            "Stable"
                        } else {
                            "Experimental"
                        };
                        lines.push(format!("### {} ({})", edge.name, status));
                        lines.push(edge.description.clone());
                        lines.push(format!("- **Sources**: {}", edge.source_types.join(", ")));
                        lines.push(format!("- **Targets**: {}", edge.target_types.join(", ")));
                        if !edge.required_evidence.is_empty() {
                            lines.push(format!(
                                "- **Evidence**: {}",
                                edge.required_evidence.join(", ")
                            ));
                        }
                        lines.push("".to_string());
                    }

                    println!("{}", lines.join("\n"));
                } else {
                    println!("{}", serde_json::to_string_pretty(&schema)?);
                }
            }
        },
        Command::Demo { path, force } => {
            let repo = demo_repo_path(path.clone())?;
            let report = build_demo_repo(&repo, force)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                let rel_path = if let Some(ref p) = path {
                    p.display().to_string()
                } else {
                    "./open-kioku-demo".to_string()
                };
                println!("Open Kioku is ready.\n");
                println!("Next:");
                println!("  ok demo --force");
                println!("  ok --repo {} plan token --format markdown\n", rel_path);
                println!("If this is useful, star the repo:");
                println!("https://github.com/shivyadavus/open-kioku");
            }
        }
        Command::Search {
            query,
            limit,
            kind,
            explain_ranking,
            regex,
            semantic,
            hybrid,
        } => {
            // A blank query answered `[]`, which read as "nothing matches"; MCP `search_code`
            // refuses it through the same check, with the same message.
            open_kioku_storage::require_search_query(&query)?;
            let store = open_store(&repo)?;
            // Exact matching answers in its own shape: the corpus caveat has to
            // survive `--json`, where stdout is the whole answer and an empty
            // array would otherwise read as "absent from the repository".
            if regex {
                let report = regex_search(&store, &query, limit)?;
                output(cli.json, &report, || {
                    for result in &report.results {
                        println!(
                            "{}:{}  {:.2}  {}",
                            result.path.display(),
                            result.line_range.as_ref().map(|r| r.start).unwrap_or(0),
                            result.score,
                            result.snippet
                        );
                    }
                    for warning in &report.warnings {
                        println!("warning: {warning}");
                    }
                    for caveat in &report.caveats {
                        println!("caveat: {caveat}");
                    }
                })?;
                return Ok(());
            }
            let mode = if matches!(kind, SearchKind::Graph) {
                require_current_analysis_semantics(&store)?;
                SearchMode::Graph
            } else if semantic {
                SearchMode::Semantic
            } else if hybrid {
                SearchMode::Hybrid
            } else {
                SearchMode::Code
            };
            let report = ranked_search_report(&repo, &store, &query, mode, limit)?;
            output(cli.json, &report, || {
                for result in &report.results {
                    println!(
                        "{}:{}  {:.2}  {}",
                        result.path.display(),
                        result.line_range.as_ref().map(|r| r.start).unwrap_or(0),
                        result.score,
                        result.snippet
                    );
                    if explain_ranking {
                        let signals = top_score_signals(result, 3);
                        if signals.is_empty() {
                            println!("  ranking: no dominant signals");
                        } else {
                            println!("  ranking: {}", signals.join(", "));
                        }
                    }
                }
                // The same sentence `search_code` returns when its candidate window filled.
                for warning in &report.warnings {
                    println!("warning: {warning}");
                }
                // And the same caveats, so the human surface is no less honest than `--json`
                // and the MCP tools: a redacted value cannot be found by searching for it.
                for caveat in &report.caveats {
                    println!("caveat: {caveat}");
                }
            })?;
        }
        Command::Semantic { command } => match command {
            SemanticCommand::Status { repo: command_repo } => {
                let repo = absolutize(&resolve_repo(&repo, command_repo))?;
                let store = open_store(&repo)?;
                let config = OkConfig::load_from_repo(&repo)?;
                let manager = SemanticIndexManager::new(&repo, &store, &config.semantic);
                let status = manager.status();
                output(cli.json, &status, || print_semantic_status(&status))?;
            }
            SemanticCommand::Index {
                repo: command_repo,
                allow_model_download,
            } => {
                let repo = absolutize(&resolve_repo(&repo, command_repo))?;
                let store = open_store(&repo)?;
                let mut config = OkConfig::load_from_repo(&repo)?;
                config.semantic.enabled = true;
                if allow_model_download && config.security.deny_network {
                    anyhow::bail!(
                        "model download is blocked by security.deny_network; set security.deny_network = false and rerun with --allow-model-download"
                    );
                }
                // `ok index` discards a vector store built before redaction while holding this
                // lock. Without it a semantic run can rebuild `vectors/` from the old index
                // after that discard and before the manifest records the clearing done, leaving
                // unredacted text on disk under a manifest that claims completion (#379).
                let _lock = IndexWriteLock::acquire(&repo, IndexWriteLock::DEFAULT_WAIT)?;
                let manager = SemanticIndexManager::new(&repo, &store, &config.semantic);
                let mut progress = SemanticProgressReporter::new("index");
                let report = manager.index_with_progress(allow_model_download, &mut |update| {
                    progress.observe(update)
                })?;
                output(cli.json, &report, || {
                    println!(
                        "Semantic index ready: {} vectors, {} reused, {} embedded",
                        report.status.vector_count, report.reused_embeddings, report.embedded_count
                    );
                })?;
            }
            SemanticCommand::Rebuild {
                repo: command_repo,
                allow_model_download,
            } => {
                let repo = absolutize(&resolve_repo(&repo, command_repo))?;
                let store = open_store(&repo)?;
                let mut config = OkConfig::load_from_repo(&repo)?;
                config.semantic.enabled = true;
                if allow_model_download && config.security.deny_network {
                    anyhow::bail!(
                        "model download is blocked by security.deny_network; set security.deny_network = false and rerun with --allow-model-download"
                    );
                }
                // Held for the same reason as `semantic index`: a rebuild must not race the
                // clearing of a vector store built before redaction (#379).
                let _lock = IndexWriteLock::acquire(&repo, IndexWriteLock::DEFAULT_WAIT)?;
                let manager = SemanticIndexManager::new(&repo, &store, &config.semantic);
                let mut progress = SemanticProgressReporter::new("rebuild");
                let report = manager
                    .rebuild_with_progress(allow_model_download, &mut |update| {
                        progress.observe(update)
                    })?;
                output(cli.json, &report, || {
                    println!(
                        "Semantic index rebuilt: {} vectors, {} embedded",
                        report.status.vector_count, report.embedded_count
                    );
                })?;
            }
            SemanticCommand::Clean {
                repo: command_repo,
                include_cache,
            } => {
                let repo = absolutize(&resolve_repo(&repo, command_repo))?;
                let store = open_store(&repo)?;
                let config = OkConfig::load_from_repo(&repo)?;
                let manager = SemanticIndexManager::new(&repo, &store, &config.semantic);
                manager.clean(include_cache)?;
                println!("Semantic artifacts removed.");
            }
        },
        Command::Symbol { command } => {
            let store = open_store(&repo)?;
            let engine = SymbolEngine::new(&store);
            match command {
                SymbolCommand::Find { name } => output(cli.json, &engine.find(&name, 50)?, || {})?,
                SymbolCommand::Definition { name } => {
                    output(cli.json, &engine.definition_report(&name)?, || {})?
                }
                SymbolCommand::Context { name } => output(
                    cli.json,
                    &engine.context(&name, SYMBOL_CONTEXT_SURROUNDING_LINES)?,
                    || {},
                )?,
                SymbolCommand::Refs { name } => {
                    output(cli.json, &engine.references(&name, 50)?, || {})?
                }
            }
        }
        Command::Explain { command } => {
            let store = open_store(&repo)?;
            match command {
                ExplainCommand::File { path } => {
                    let file = store.get_file_by_path(&path)?;
                    let chunks = if let Some(file) = &file {
                        store.chunks_for_file(&file.id)?
                    } else {
                        Vec::new()
                    };
                    let symbols = if let Some(file) = &file {
                        store.symbols_for_file(&file.id)?
                    } else {
                        Vec::new()
                    };
                    output(
                        cli.json,
                        &serde_json::json!({"file": file, "chunks": chunks, "symbols": symbols}),
                        || {
                            if let Some(f) = &file {
                                println!(
                                    "{} ({:?}, {} bytes)",
                                    path.display(),
                                    f.language,
                                    f.size_bytes
                                );
                            }
                            println!("{} chunks, {} symbols indexed", chunks.len(), symbols.len());
                            for symbol in &symbols {
                                let range = symbol
                                    .range
                                    .as_ref()
                                    .map(|r| format!(":{}–{}", r.start, r.end))
                                    .unwrap_or_default();
                                println!("  {:?} {}{}", symbol.kind, symbol.name, range);
                            }
                        },
                    )?;
                }
                ExplainCommand::Symbol { name } => {
                    let symbol = SymbolEngine::new(&store).definition(&name)?;
                    output(cli.json, &symbol, || {})?;
                }
            }
        }
        Command::Impact(args) => {
            let store = open_store(&repo)?;
            require_authoritative_relationships(&store)?;
            let index_dir = default_index_dir(&repo);
            let search_index = if TantivySearchIndex::exists(&index_dir) {
                Some(TantivySearchIndex::open_or_create(&index_dir)?)
            } else {
                None
            };
            let engine = ImpactEngine::new(&store)
                .with_search_index(search_index.as_ref().map(|idx| idx as &dyn SearchIndex))
                .with_history_store(Some(&store))
                .with_graph_store(Some(&store));
            let architecture_policy = configured_architecture_policy_report(&repo, &store)?;

            // The request MCP `impact_analysis` answers too, through the same
            // `ImpactEngine::answer`: a file (or the file of a symbol), focused on the symbol and
            // on the lines `--since` changed in it, or every file `--since` changed.
            let changed = args
                .since
                .as_deref()
                .map(|since| ImpactEngine::changes_since(&repo, since))
                .transpose()?;
            let definition = args
                .symbol
                .as_deref()
                .map(|symbol| SymbolEngine::new(&store).definition(symbol))
                .transpose()?;
            let file = args
                .file
                .as_deref()
                .map(|path| normalize_to_repo_relative(&repo, path));
            if file.is_none() && definition.is_none() && changed.is_none() {
                anyhow::bail!("provide --file, --symbol or --since");
            }
            let answer = engine.answer(
                &repo,
                ImpactRequest {
                    path: file.as_deref(),
                    symbol: definition.as_ref(),
                    diff: changed.as_deref(),
                    // A terminal waits; MCP's deadline is its transport's, not a cap on the answer.
                    deadline: None,
                },
            )?;
            let mut report = match answer {
                ImpactAnswer::File(report) => *report,
                ImpactAnswer::Diff(mut answer) => {
                    let since = args.since.as_deref().unwrap_or_default();
                    let changed = changed.unwrap_or_default();
                    for report in &mut answer.reports {
                        report.architecture_policy = architecture_policy.clone();
                    }
                    if cli.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&answer.to_json(since, &changed))?
                        );
                    } else {
                        println!("Changed files since {since}:");
                        let (shown, _) = open_kioku_impact::withhold_secret_like_paths(&changed);
                        for change in &shown {
                            println!("  {}", render_changed_range(change));
                        }
                        for caveat in &answer.caveats {
                            println!("caveat: {caveat}");
                        }
                        if !answer.removed_paths_not_indexed.is_empty() {
                            println!("Removed paths not in the index (no report):");
                            for path in &answer.removed_paths_not_indexed {
                                println!("  {}", path.display());
                            }
                        }
                        for report in &answer.reports {
                            println!("\nImpact target: {}", report.target);
                            println!(
                                "Risk: {} ({:.2})",
                                report.risk_report.level, report.risk_report.score
                            );
                            print_relationship_impact_summary(report);
                        }
                    }
                    return Ok(());
                }
            };
            report.architecture_policy = architecture_policy;
            output(cli.json, &report, || {
                println!("Impact target: {}", report.target);
                println!(
                    "Risk: {} ({:.2})",
                    report.risk_report.level, report.risk_report.score
                );
                println!("\nDirect impacts ({}):", report.direct_impacts.len());
                for result in &report.direct_impacts {
                    println!(
                        "  {}:{} ({:.2})",
                        result.path.display(),
                        result.line_range.as_ref().map(|r| r.start).unwrap_or(0),
                        result.score
                    );
                }
                if report.direct_impacts_omitted > 0 {
                    println!(
                        "  ... {} more omitted by the list cap",
                        report.direct_impacts_omitted
                    );
                }
                if !report.indirect_impacts.is_empty() {
                    println!("\nIndirect impacts ({}):", report.indirect_impacts.len());
                    for result in report.indirect_impacts.iter().take(5) {
                        println!(
                            "  {}:{} ({:.2})",
                            result.path.display(),
                            result.line_range.as_ref().map(|r| r.start).unwrap_or(0),
                            result.score
                        );
                    }
                    let unshown = report.indirect_impacts.len().saturating_sub(5)
                        + report.indirect_impacts_omitted;
                    if unshown > 0 {
                        println!("  ... {unshown} more not shown");
                    }
                }
                print_relationship_impact_summary(&report);
            })?;
        }
        Command::Path { from, to } => {
            let store = open_store(&repo)?;
            // The resolver MCP `dependency_path` calls, so both surfaces mean the same nodes.
            let from = open_kioku_graph::resolve_graph_node(&store, &from)?;
            let to = open_kioku_graph::resolve_graph_node(&store, &to)?;
            // The report MCP `dependency_path` returns, so `--json` carries the same authority.
            let route = open_kioku_graph::dependency_route(&store, from, to)?;
            // Without `--json` the hops print with their authority whatever the route's size:
            // the shared `output` helper prints short values as JSON, which for a route would
            // drop the authority this view exists to show.
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&route)?);
            } else if route.edges.is_empty() {
                // A search cut short by the hop limit is not a proven absence; the caveat says so.
                match route.stopped_at_hop_limit {
                    Some(limit) => println!("No dependency path found within {limit} hops."),
                    None => println!("No dependency path found."),
                }
                for caveat in &route.caveats {
                    println!("caveat: {caveat}");
                }
            } else {
                // Each hop's authority: a route through a name match the symbol registry made
                // is a possible route, not a traced one. A hop whose contribution to the route
                // is below what the edge establishes on its own (containment after a
                // relationship hop) prints both.
                for edge in &route.edges {
                    let authority = route.edge_authority[&edge.id.0];
                    match route.hop_route_authority.get(&edge.id.0) {
                        None => println!(
                            "{} -> {} {:?} [{:?}]",
                            edge.from, edge.to, edge.edge_type, authority
                        ),
                        Some(contribution) => println!(
                            "{} -> {} {:?} [{:?}; in this route {:?}]",
                            edge.from, edge.to, edge.edge_type, authority, contribution
                        ),
                    }
                }
                if let Some(weakest) = route.route_authority {
                    println!("route authority: {weakest:?}");
                }
                for caveat in &route.caveats {
                    println!("caveat: {caveat}");
                }
            }
        }
        Command::Tests { changed } => {
            let store = open_store(&repo)?;
            let selection = TestSelector::new(&store).select_for_changed_path(&changed, 20)?;
            output(cli.json, &selection, || print_test_selection(&selection))?;
        }
        Command::Context {
            task,
            format,
            compressed,
        } => {
            let store = open_store(&repo)?;
            let pack = build_context_pack(&repo, &store, &task, 20)?;
            if compressed {
                let compressed = ContextHandleStore::open_repo(&repo)?.compress_pack(&pack)?;
                if cli.json || format == ContextPackFormat::Json {
                    println!("{}", serde_json::to_string_pretty(&compressed)?);
                } else if format == ContextPackFormat::Toon {
                    println!(
                        "{}",
                        open_kioku_format::render_compressed_context_toon(&compressed)
                    );
                } else {
                    println!("{}", serde_json::to_string_pretty(&compressed)?);
                }
            } else {
                let rendered = format.render(&pack)?;
                println!("{}", rendered);
            }
        }
        Command::RetrieveContext { handle } => {
            // An unknown handle is an error, as it is for MCP `retrieve_context`: `null`
            // under `--json` read as an empty snippet. A handle quoting a file the published
            // index no longer holds is refused, whether or not a prune has deleted it yet.
            // The index is opened only for a handle that exists; without one nothing is held.
            let retrieved = ContextHandleStore::open_repo_existing(&repo)?
                .map(|store| {
                    store.retrieve_indexed(&ContextHandleId::new(&handle), |path| {
                        match SqliteStore::open_repo_index(&repo)? {
                            Some(index) => index.indexes_path(path),
                            None => Ok(false),
                        }
                    })
                })
                .transpose()?
                .flatten()
                .ok_or_else(|| {
                    open_kioku_errors::OkError::InvalidInput(format!(
                        "no context handle `{handle}` is stored for this repository; handles come from `ok context --compressed`"
                    ))
                })?;
            output(cli.json, &retrieved, || {
                println!("{}", retrieved.original);
            })?;
        }
        Command::Plan {
            task,
            format,
            limit,
            since,
            verify_evidence,
        } => {
            let store = open_store(&repo)?;
            require_authoritative_relationships(&store)?;
            let task = if let Some(since) = since.as_deref() {
                task_with_changed_ranges(&repo, &task, since)?
            } else {
                task
            };
            let context = build_context_pack(&repo, &store, &task, limit)?;
            let index_dir = default_index_dir(&repo);
            let search_index = if TantivySearchIndex::exists(&index_dir) {
                Some(TantivySearchIndex::open_or_create(&index_dir)?)
            } else {
                None
            };
            let report = PlanEngine::new(&store as &dyn OkStore)
                .with_search_index(search_index.as_ref().map(|idx| idx as &dyn SearchIndex))
                .with_history_store(Some(&store))
                .with_repository_root(Some(&repo))
                .with_memory_facts(RepoMemoryStore::search_repo(&repo, &task, 8)?)
                .with_memory_enabled(OkConfig::load_from_repo(&repo)?.memory.enabled)
                .plan_from_context(&task, limit, context)?;
            let format = if cli.json { PlanFormat::Json } else { format };
            let governed_adrs = governing_adrs_for_plan(&report, &load_adrs(&repo)?);
            println!(
                "{}",
                render_plan_report_with_adrs(format, &report, &governed_adrs)?
            );
            verify_plan_evidence(&report, verify_evidence)?;
        }
        Command::Preflight {
            task,
            format,
            limit,
            since,
        } => {
            let store = open_store(&repo)?;
            require_authoritative_relationships(&store)?;
            let task = if let Some(since) = since.as_deref() {
                task_with_changed_ranges(&repo, &task, since)?
            } else {
                task
            };
            let context = build_context_pack(&repo, &store, &task, limit)?;
            let index_dir = default_index_dir(&repo);
            let search_index = if TantivySearchIndex::exists(&index_dir) {
                Some(TantivySearchIndex::open_or_create(&index_dir)?)
            } else {
                None
            };
            let plan = PlanEngine::new(&store as &dyn OkStore)
                .with_search_index(search_index.as_ref().map(|idx| idx as &dyn SearchIndex))
                .with_history_store(Some(&store))
                .with_repository_root(Some(&repo))
                .with_memory_facts(RepoMemoryStore::search_repo(&repo, &task, 8)?)
                .with_memory_enabled(OkConfig::load_from_repo(&repo)?.memory.enabled)
                .plan_from_context(&task, limit, context)?;
            let report = PreflightReport::from_plan(&plan);
            let format = if cli.json { PreflightFormat::Json } else { format };
            println!("{}", format.render(&report)?);
        }
        Command::VerifyBoundary {
            plan,
            changed,
            evidence_refs,
        } => {
            let report = load_saved_plan(&plan)?;
            let outcome = verify_saved_plan_boundary(&report, &changed, &evidence_refs)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&outcome)?);
            } else {
                println!(
                    "Boundary verification passed for {} changed file(s)",
                    outcome.changed_files.len()
                );
                for warning in &outcome.warnings {
                    eprintln!("{warning}");
                }
            }
        }
        Command::Verify {
            plan,
            format,
            diff,
            git,
            since_plan,
            changed,
            evidence_refs,
            traceability_strict,
            check_api_surface,
            check_deps,
            run_commands,
            write_attestation,
        } => {
            let store = open_store(&repo)?;
            let report = load_saved_plan(&plan)?;
            let mut changed = changed;
            let unified_diff = if let Some(since) = since_plan.as_deref() {
                for change in changed_ranges_since(&repo, since)? {
                    changed.extend(change.changed_paths());
                }
                verify_diff_since(&repo, diff.as_deref(), since)?
            } else {
                verify_diff_input(&repo, diff.as_deref(), git)?
            };
            let index_dir = default_index_dir(&repo);
            let search_index = if TantivySearchIndex::exists(&index_dir) {
                Some(TantivySearchIndex::open_or_create(&index_dir)?)
            } else {
                None
            };
            let architecture_policy = load_architecture_policy(&repo)?;
            let check_dependency_delta = check_deps || architecture_policy.is_some();
            let contract_store =
                write_attestation.then(|| FsContractStore::new(repo.join(".ok/contracts")));
            let verification = ChangeVerifier::new(&store as &dyn OkStore)
                .with_search_index(search_index.as_ref().map(|idx| idx as &dyn SearchIndex))
                .with_contract_store(
                    contract_store
                        .as_ref()
                        .map(|store| store as &dyn ContractStore),
                )
                .verify(
                    &repo,
                    &report,
                    VerifyChangeInput {
                        changed_files: changed,
                        unified_diff,
                        evidence_refs,
                        run_commands,
                        write_attestation,
                        validation_attestations: Vec::new(),
                        traceability_strict,
                        check_api_surface,
                        check_dependency_delta,
                        architecture_policy,
                        suppress_plan_validation_pending: false,
                        changed_ranges: Default::default(),
                    },
                )?;
            let governed_adrs =
                governing_adrs_for_changed_files(&verification.changed_files, &load_adrs(&repo)?);
            let format = if cli.json {
                VerifyReportFormat::Json
            } else {
                format
            };
            if matches!(format, VerifyReportFormat::Json) {
                println!("{}", serde_json::to_string_pretty(&verification)?);
            } else if matches!(format, VerifyReportFormat::Html) {
                println!("{}", render_verify_html(&verification, &governed_adrs));
            } else {
                print_verify_report_with_adrs(&verification, &governed_adrs);
            }
            if matches!(
                verification.verdict,
                open_kioku_patch::VerificationVerdict::Fail
            ) {
                anyhow::bail!("change verification failed");
            }
        }
        Command::Contract { command } => {
            handle_contract_command(cli.json, &repo, command)?;
        }
        Command::Ripple(args) => {
            handle_ripple_command(cli.json, &repo, args)?;
        }
        Command::Gate { command } => {
            handle_gate_command(cli.json, &repo, command)?;
        }
        Command::Bench(mut args) => match args.command.take() {
            Some(BenchCommand::SelfHistory(self_args)) => {
                let self_repo = resolve_repo(&repo, self_args.path.clone());
                let report = run_bench_self_until_interrupted(self_repo, self_args).await?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    print_bench_self_report(&report);
                }
                if let Some(reason) = report.gate.metrics_suppressed.as_deref() {
                    anyhow::bail!("bench self published no metrics: {reason}");
                }
            }
            None => {
                let min_precision = args.quality_min_precision_at_1;
                let report = run_bench(args)?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    print_bench_report(&report);
                }
                if let Some(quality) = &report.quality {
                    if quality.precision_at_1 < min_precision {
                        anyhow::bail!(
                            "quality precision@1 {:.3} is below required {:.3}",
                            quality.precision_at_1,
                            min_precision
                        );
                    }
                }
            }
        },
        Command::WorkflowBench(args) => {
            let min_context_recall = args.min_context_recall;
            let min_verification_accuracy = args.min_verification_accuracy;
            let min_cases = args.min_cases;
            let report = run_workflow_bench(args)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_workflow_bench_report(&report);
            }
            if report.case_count < min_cases {
                anyhow::bail!(
                    "workflow benchmark loaded {} cases, below required {}",
                    report.case_count,
                    min_cases
                );
            }
            if report.workflow.context_recall_at_k < min_context_recall {
                anyhow::bail!(
                    "workflow context recall@{} {:.3} is below required {:.3}",
                    report.limit,
                    report.workflow.context_recall_at_k,
                    min_context_recall
                );
            }
            if report.workflow.verification_verdict_accuracy < min_verification_accuracy {
                anyhow::bail!(
                    "workflow verification accuracy {:.3} is below required {:.3}",
                    report.workflow.verification_verdict_accuracy,
                    min_verification_accuracy
                );
            }
        }
        Command::RetrievalBench(args) => {
            let min_cases = args.min_cases;
            let min_fusion_recall_at_10 = args.min_fusion_recall_at_10;
            let min_fusion_mrr = args.min_fusion_mrr;
            let max_no_gold_false_positive_rate = args.max_no_gold_false_positive_rate;
            let write_abstention_activation = args.write_abstention_activation.clone();
            let report = run_retrieval_bench(args)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_retrieval_bench_report(&report);
            }
            if report.case_count < min_cases {
                anyhow::bail!(
                    "retrieval benchmark loaded {} cases, below required {}",
                    report.case_count,
                    min_cases
                );
            }
            let gate = retrieval_gate_quality(&report)?;
            if gate.recall_at_10 < min_fusion_recall_at_10 {
                anyhow::bail!(
                    "retrieval Fusion holdout recall@10 {:.3} is below required {:.3}",
                    gate.recall_at_10,
                    min_fusion_recall_at_10
                );
            }
            if gate.mean_reciprocal_rank < min_fusion_mrr {
                anyhow::bail!(
                    "retrieval Fusion holdout MRR {:.3} is below required {:.3}",
                    gate.mean_reciprocal_rank,
                    min_fusion_mrr
                );
            }
            if gate.no_gold_false_positive_rate > max_no_gold_false_positive_rate {
                anyhow::bail!(
                    "retrieval Fusion holdout no-gold false-positive rate {:.3} exceeds required {:.3}",
                    gate.no_gold_false_positive_rate,
                    max_no_gold_false_positive_rate
                );
            }
            if let Some(path) = write_abstention_activation {
                write_abstention_activation_artifact(&report, &path)?;
            }
        }
        Command::RelationshipBench(args) => {
            run_relationship_bench_command(args, cli.json)?;
        }
        Command::ContractBench(args) => {
            let min_cases = args.min_cases;
            let min_verdict_accuracy = args.min_verdict_accuracy;
            let min_verification_precision = args.min_verification_precision;
            let min_boundary_precision = args.min_boundary_precision;
            let min_boundary_recall = args.min_boundary_recall;
            let min_toon_reduction = args.min_toon_reduction;
            let report = run_contract_bench(args)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_contract_bench_report(&report);
            }
            if report.case_count < min_cases {
                anyhow::bail!(
                    "contract benchmark loaded {} cases, below required {}",
                    report.case_count,
                    min_cases
                );
            }
            if !report.failures.is_empty() {
                anyhow::bail!(
                    "contract benchmark failed {} case expectation(s): {}",
                    report.failures.len(),
                    report.failures.join(", ")
                );
            }
            if report.summary.verdict_accuracy < min_verdict_accuracy {
                anyhow::bail!(
                    "contract verdict accuracy {:.3} is below required {:.3}",
                    report.summary.verdict_accuracy,
                    min_verdict_accuracy
                );
            }
            if report.summary.verification_precision < min_verification_precision {
                anyhow::bail!(
                    "contract verification precision {:.3} is below required {:.3}",
                    report.summary.verification_precision,
                    min_verification_precision
                );
            }
            if report.summary.boundary_precision < min_boundary_precision {
                anyhow::bail!(
                    "contract boundary precision {:.3} is below required {:.3}",
                    report.summary.boundary_precision,
                    min_boundary_precision
                );
            }
            if report.summary.boundary_recall < min_boundary_recall {
                anyhow::bail!(
                    "contract boundary recall {:.3} is below required {:.3}",
                    report.summary.boundary_recall,
                    min_boundary_recall
                );
            }
            if report.summary.min_toon_reduction < min_toon_reduction {
                anyhow::bail!(
                    "contract TOON reduction {:.3} is below required {:.3}",
                    report.summary.min_toon_reduction,
                    min_toon_reduction
                );
            }
        }
        Command::Eval(args) => {
            let min_recall = args.min_recall_at_k;
            let min_mrr = args.min_mrr;
            let report = run_eval(args)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_eval_report(&report);
            }
            if report.summary.search_recall_at_k < min_recall {
                anyhow::bail!(
                    "eval search recall@{} {:.3} is below required {:.3}",
                    report.limit,
                    report.summary.search_recall_at_k,
                    min_recall
                );
            }
            if report.summary.search_mrr < min_mrr {
                anyhow::bail!(
                    "eval MRR {:.3} is below required {:.3}",
                    report.summary.search_mrr,
                    min_mrr
                );
            }
        }
        Command::Prove(args) => {
            let format = if cli.json {
                ProveFormat::Json
            } else if args.html {
                ProveFormat::Html
            } else {
                args.format
            };
            let report = run_proof(args)?;
            if matches!(format, ProveFormat::Json) {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else if matches!(format, ProveFormat::Html) {
                println!("{}", render_proof_html(&report));
            } else {
                println!("{}", render_proof_markdown(&report));
                println!("\nShareable proof generated.");
                println!("Repo: https://github.com/shivyadavus/open-kioku");
            }
        }
        Command::Adr { command } => {
            handle_adr_command(cli.json, &repo, command)?;
        }
        Command::Ui(args) => {
            handle_ui_command(cli.json, &repo, args)?;
        }
        Command::Architecture { command } => match command {
            ArchitectureCommand::Overview => {
                handle_architecture_trust_command(cli.json, &repo, "overview")?;
            }
            ArchitectureCommand::Clusters => {
                handle_architecture_trust_command(cli.json, &repo, "clusters")?;
            }
            ArchitectureCommand::Hotspots => {
                handle_architecture_trust_command(cli.json, &repo, "hotspots")?;
            }
            ArchitectureCommand::Drift => {
                handle_architecture_trust_command(cli.json, &repo, "drift")?;
            }
            ArchitectureCommand::Policy { command } => {
                handle_architecture_policy_command(cli.json, &repo, command)?;
            }
            ArchitectureCommand::Detect => {
                let store = open_store(&repo)?;
                let summary = ArchitectureDetector::new(&store, None).detect()?;
                output(cli.json, &summary, || {})?;
            }
            ArchitectureCommand::Boundaries => {
                handle_architecture_trust_command(cli.json, &repo, "boundaries")?;
            }
            ArchitectureCommand::Summary => {
                let store = open_store(&repo)?;
                let report = architecture_summary_report(&repo, &store)?;
                output(cli.json, &report, || {})?;
            }
            ArchitectureCommand::Violations => {
                // Violations come from the evaluated policy, not from heuristic
                // detection: without a configured policy there is nothing to
                // violate. A bare list would print `[]` for that case, which
                // reads as "no violations" when it means "nothing was
                // evaluated", so the report's own configured flag, uncertainty
                // and caveats travel with it.
                let store = open_store(&repo)?;
                let report = architecture_summary_report(&repo, &store)?;
                output(cli.json, &architecture_violations_output(&report), || {})?;
            }
            ArchitectureCommand::Bench(args) => {
                let min_precision = args.min_precision;
                let min_recall = args.min_recall;
                let max_p95_ms = args.max_p95_ms;
                let report = run_architecture_policy_bench(args)?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    print_architecture_policy_bench_report(&report);
                }
                if report.summary.precision < min_precision {
                    anyhow::bail!(
                        "architecture policy benchmark precision {:.3} is below required {:.3}",
                        report.summary.precision,
                        min_precision
                    );
                }
                if report.summary.recall < min_recall {
                    anyhow::bail!(
                        "architecture policy benchmark recall {:.3} is below required {:.3}",
                        report.summary.recall,
                        min_recall
                    );
                }
                if let Some(max_p95_ms) = max_p95_ms {
                    if report.p95_policy_check_ms > max_p95_ms {
                        anyhow::bail!(
                            "architecture policy p95 {:.2}ms exceeds required {:.2}ms",
                            report.p95_policy_check_ms,
                            max_p95_ms
                        );
                    }
                }
            }
            ArchitectureCommand::Fleet { workspace } => {
                let report = load_fleet_architecture_report(&workspace)?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    print_fleet_architecture_report(&report);
                }
            }
        },
        Command::History { command } => {
            // The benches below build their own in-memory stores from checked-in cases, so
            // only the subcommands that read this repository's history open its index.
            match command {
                HistoryCommand::Similar {
                    task,
                    paths,
                    symbols,
                    limit,
                } => {
                    let store = open_store(&repo)?;
                    let query = SimilarChangeQuery {
                        task,
                        paths,
                        symbols,
                    };
                    let report = store.similar_changes(&query, limit)?;
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&report)?);
                    } else {
                        print_similar_change_report(&report);
                    }
                }
                HistoryCommand::Churn {
                    path,
                    module,
                    symbol,
                } => {
                    let store = open_store(&repo)?;
                    let provided = usize::from(path.is_some())
                        + usize::from(module.is_some())
                        + usize::from(symbol.is_some());
                    if provided != 1 {
                        anyhow::bail!("provide exactly one of --path, --module, or --symbol");
                    }
                    let summary = if let Some(path) = path {
                        store.churn_for_file(&path)?
                    } else if let Some(module) = module {
                        store.churn_for_module(&module)?
                    } else if let Some(query) = symbol {
                        let symbol = resolve_provenance_symbol(&store, &query)?;
                        store.churn_for_symbol(&symbol.id)?
                    } else {
                        unreachable!("exactly one churn target was checked above");
                    };
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&summary)?);
                    } else {
                        print_churn_summary(&summary);
                    }
                }
                HistoryCommand::Ownership { path } => {
                    let store = open_store(&repo)?;
                    let components = ownership_components(&repo, &store, &path)?;
                    let memory_facts = ownership_memory_facts(&repo, &path, &components)?;
                    let report =
                        open_kioku_git::ownership_for_path(open_kioku_git::OwnershipInput {
                            repo: &repo,
                            path: &path,
                            history: &store,
                            memory_facts: &memory_facts,
                            components,
                        })?;
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&report)?);
                    } else {
                        print_ownership_report(&report);
                    }
                }
                HistoryCommand::Reviewers { path } => {
                    let store = open_store(&repo)?;
                    let components = ownership_components(&repo, &store, &path)?;
                    let memory_facts = ownership_memory_facts(&repo, &path, &components)?;
                    let ownership =
                        open_kioku_git::ownership_for_path(open_kioku_git::OwnershipInput {
                            repo: &repo,
                            path: &path,
                            history: &store,
                            memory_facts: &memory_facts,
                            components,
                        })?;
                    let report = open_kioku_git::suggest_reviewers(
                        open_kioku_git::ReviewerSuggestionInput {
                            path: &path,
                            history: &store,
                            ownership: Some(&ownership),
                        },
                    )?;
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&report)?);
                    } else {
                        print_reviewer_suggestion_report(&report);
                    }
                }
                HistoryCommand::ReviewersBench(args) => {
                    let min_accuracy = args.min_accuracy;
                    let report = run_reviewer_bench(&repo, args)?;
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&report)?);
                    } else {
                        print_reviewer_bench_report(&report);
                    }
                    if report.accuracy < min_accuracy {
                        anyhow::bail!(
                            "reviewer benchmark accuracy {:.3} is below required {:.3}",
                            report.accuracy,
                            min_accuracy
                        );
                    }
                }
                HistoryCommand::SimilarBench(args) => {
                    let min_recall_at_5 = args.min_recall_at_5;
                    let report = run_similar_history_bench(&repo, args)?;
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&report)?);
                    } else {
                        print_similar_history_bench_report(&report);
                    }
                    if report.recall_at_5 < min_recall_at_5 {
                        anyhow::bail!(
                            "similar-history benchmark Top-5 recall {:.3} is below required {:.3}",
                            report.recall_at_5,
                            min_recall_at_5
                        );
                    }
                }
                HistoryCommand::Bench(args) => {
                    let min_reviewer_accuracy = args.min_reviewer_accuracy;
                    let min_similar_recall_at_5 = args.min_similar_recall_at_5;
                    let max_similar_p95_ms = args.max_similar_p95_ms;
                    let max_lookup_p95_ms = args.max_lookup_p95_ms;
                    let report = run_history_bench(&repo, args)?;
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&report)?);
                    } else {
                        print_history_bench_report(&report);
                    }
                    if report.reviewer_accuracy < min_reviewer_accuracy {
                        anyhow::bail!(
                            "history benchmark reviewer accuracy {:.3} is below required {:.3}",
                            report.reviewer_accuracy,
                            min_reviewer_accuracy
                        );
                    }
                    if report.similar_recall_at_5 < min_similar_recall_at_5 {
                        anyhow::bail!(
                            "history benchmark similar-change Top-5 recall {:.3} is below required {:.3}",
                            report.similar_recall_at_5,
                            min_similar_recall_at_5
                        );
                    }
                    if report.similar_p95_ms > max_similar_p95_ms {
                        anyhow::bail!(
                            "history benchmark similar-change p95 latency {:.3} ms exceeds {:.3} ms",
                            report.similar_p95_ms,
                            max_similar_p95_ms
                        );
                    }
                    if report.ownership_churn_p95_ms > max_lookup_p95_ms {
                        anyhow::bail!(
                            "history benchmark ownership/churn p95 latency {:.3} ms exceeds {:.3} ms",
                            report.ownership_churn_p95_ms,
                            max_lookup_p95_ms
                        );
                    }
                    if !report.failures.is_empty() {
                        anyhow::bail!(
                            "history benchmark had {} failing public API case(s)",
                            report.failures.len()
                        );
                    }
                }
                HistoryCommand::Provenance {
                    path,
                    symbol,
                    limit,
                } => {
                    let store = open_store(&repo)?;
                    if let Some(path) = path {
                        let provenance = store.provenance_for_path(&path, limit)?;
                        if cli.json {
                            println!("{}", serde_json::to_string_pretty(&provenance)?);
                        } else {
                            print_file_provenance(&provenance);
                        }
                    } else if let Some(query) = symbol {
                        let symbol = resolve_provenance_symbol(&store, &query)?;
                        let provenance = store.provenance_for_symbol(&symbol.id, limit)?;
                        if cli.json {
                            println!("{}", serde_json::to_string_pretty(&provenance)?);
                        } else {
                            print_symbol_provenance(&provenance);
                        }
                    }
                }
            }
        }
        Command::Patch { command } => {
            let config = OkConfig::load_from_repo(&repo)?;
            let store = open_store(&repo)?;
            let planner = PatchPlanner::new(&config, &store as &dyn OkStore);
            match command {
                PatchCommand::Plan { task } => output(cli.json, &planner.plan(&task)?, || {})?,
            }
        }
        Command::Memory { command } => {
            // Only `remember` creates the store; a search or listing on a repository with no
            // remembered facts answers from nothing and writes nothing under `.ok`.
            match command {
                MemoryCommand::Remember {
                    text,
                    source,
                    confidence,
                } => {
                    let fact = RepoMemoryStore::open_repo(&repo)?.remember(
                        &text,
                        &source,
                        confidence.into(),
                    )?;
                    output(cli.json, &fact, || {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&fact).unwrap_or_default()
                        );
                    })?;
                }
                MemoryCommand::Search { query, limit } => {
                    let results = RepoMemoryStore::search_repo(&repo, &query, limit)?;
                    output(cli.json, &results, || {
                        if results.is_empty() {
                            println!("No repo memory matched.");
                        } else {
                            for result in &results {
                                println!(
                                    "{:.2} {} [{}]",
                                    result.score, result.fact.text, result.fact.source
                                );
                            }
                        }
                    })?;
                }
                MemoryCommand::Recent { limit } => {
                    let facts = match RepoMemoryStore::open_repo_existing(&repo)? {
                        Some(memory) => memory.recent(limit)?,
                        None => Vec::new(),
                    };
                    output(cli.json, &facts, || {
                        if facts.is_empty() {
                            println!("No repo memory is stored for this repository.");
                        }
                        for fact in &facts {
                            println!("{} [{}]", fact.text, fact.source);
                        }
                    })?;
                }
            }
        }
        Command::Mcp { command } => match command {
            McpCommand::Install { client, repo } => {
                let repo = absolutize(&repo)?;
                let snippet = mcp_install_snippet(client, &repo);
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&snippet)?);
                } else {
                    println!("{}", snippet["instructions"].as_str().unwrap_or_default());
                    if let Some(config_text) = snippet["config_text"].as_str() {
                        println!("{config_text}");
                    } else if let Ok(config) = serde_json::to_string_pretty(&snippet["config"]) {
                        println!("{config}");
                    }
                }
            }
            McpCommand::Serve {
                repo,
                read_only: _,
                approval_required,
                allow_command,
                deny_network,
                hide_experimental,
            } => {
                let mut config = OkConfig::load_from_repo(&repo)?;
                config.mcp.mode = "read-only".into();
                config.security.allow_write = false;
                config.security.approval_required = approval_required;
                config.security.deny_network = deny_network;
                config.mcp.hide_experimental = hide_experimental;
                if !allow_command.is_empty() {
                    config.commands.allow = allow_command;
                }
                open_kioku_mcp::serve_stdio(repo, config).await?;
            }
        },
        Command::Scip { command } => match command {
            ScipCommand::Doctor { repo: command_repo } => {
                let repo = resolve_repo(&repo, command_repo);
                let config = OkConfig::load_from_repo(&repo)?;
                let snapshot = scip_setup_report(&repo, &config);
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&snapshot)?);
                } else {
                    print_scip_setup_report(&snapshot);
                }
            }
            ScipCommand::Setup { repo: command_repo } => {
                let repo = resolve_repo(&repo, command_repo);
                let config = OkConfig::load_from_repo(&repo)?;
                let snapshot = scip_setup_report(&repo, &config);
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&snapshot)?);
                } else {
                    print_scip_setup_report(&snapshot);
                    println!("\nTo generate where installed:");
                    println!(
                        "  ok index {} --with-scip auto",
                        shell_quote(&repo.display().to_string())
                    );
                    println!("\nOpen Kioku will never install SCIP indexers unless a future explicit install flag enables it.");
                }
            }
        },
    }
    Ok(())
}

/// Schema prose quotes the query grammar, whose `<path>`, `[...]` and `*` a Markdown renderer
/// would otherwise read as HTML tags, links and emphasis and drop from the output.
fn escape_markdown(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        if matches!(character, '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

/// Rendered when the selection is too large to print as JSON. The withheld count and the
/// caveats are printed as well: a list without them reads as every test that exists.
fn print_test_selection(selection: &open_kioku_tests::TestSelection) {
    for test in &selection.tests {
        let tier = serde_json::to_value(test.selection_tier)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default();
        match &test.command {
            Some(command) => println!("{tier}\t{}\t{command}", test.name),
            None => println!("{tier}\t{}", test.name),
        }
    }
    for (reason, count) in &selection.excluded {
        println!("excluded: {count} {}", reason.describe());
    }
    for caveat in &selection.caveats {
        println!("caveat: {caveat}");
    }
}

/// The relationship evidence of an impact report, for text output: how many proven and possible
/// dependents it lists, how many entries and whole files each cap left out, and what the bounded
/// reads behind them did not read.
fn print_relationship_impact_summary(report: &open_kioku_core::ImpactReport) {
    let omitted = |entries: usize, files: usize| {
        if entries == 0 {
            String::new()
        } else {
            format!(", {entries} more omitted by the list cap ({files} file(s) not listed at all)")
        }
    };
    println!(
        "\nRelationship impact: {} proven{}; {} possible{}",
        report.proven_impact.len(),
        omitted(
            report.proven_impact_omitted,
            report.proven_impact_omitted_files
        ),
        report.possible_impact.len(),
        omitted(
            report.possible_impact_omitted,
            report.possible_impact_omitted_files
        ),
    );
    for impact in report.proven_impact.iter().take(5) {
        println!(
            "  proven: {}{} ({:?})",
            impact.path.display(),
            impact
                .symbol
                .as_deref()
                .map(|symbol| format!(" `{symbol}`"))
                .unwrap_or_default(),
            impact.edge_type
        );
    }
    if report.proven_impact.len() > 5 {
        println!("  ... {} more proven listed", report.proven_impact.len() - 5);
    }
    if let Some(reads) = &report.relationship_impact_reads {
        // Only symbols with an inbound edge are read, so the read count is of those.
        println!(
            "  symbols: {} in the file, {} touched by the change, {} with dependents read{}",
            reads.symbols_total,
            reads.symbols_touched,
            reads.symbols_read,
            match reads.symbols_unread_with_dependents {
                Some(0) => String::new(),
                Some(unread) => format!(", {unread} with dependents not read"),
                None => ", others not counted".to_string(),
            }
        );
    }
    for caveat in &report.relationship_impact_caveats {
        println!("  caveat: {caveat}");
    }
}
