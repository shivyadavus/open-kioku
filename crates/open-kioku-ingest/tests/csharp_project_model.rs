//! A C# name is looked up among the types the file's project can name (#681): its own project's
//! and those of the projects it references, `internal` ones only within the project and the
//! assemblies it names friends, through the directives of the blocks around the name and the
//! project's `global using`s. Each test writes a small repository with its project files, and
//! checks which relationships are proven, which are left unproven, and why.

use open_kioku_config::OkConfig;
use open_kioku_core::{
    relationship_authority, Confidence, GraphEdgeType, GraphNodeType, RelationshipAuthority,
};
use open_kioku_ingest::{IndexSnapshot, Indexer};
use std::collections::HashMap;

const SDK: &str = "<Project Sdk=\"Microsoft.NET.Sdk\">\n</Project>\n";
const ENTRY: &str = "namespace Acme.Ledger;\n\npublic class Entry { }\n";

/// A project file referencing each of `references` (paths relative to it).
fn project(references: &[&str]) -> String {
    let items = references
        .iter()
        .map(|reference| format!("    <ProjectReference Include=\"{reference}\" />\n"))
        .collect::<String>();
    format!(
        "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n{items}  </ItemGroup>\n</Project>\n"
    )
}

fn index(files: &[(&str, &str)]) -> IndexSnapshot {
    let dir = tempfile::tempdir().unwrap();
    for (path, content) in files {
        let absolute = dir.path().join(path);
        std::fs::create_dir_all(absolute.parent().unwrap()).unwrap();
        std::fs::write(absolute, content).unwrap();
    }
    let mut config = OkConfig::default();
    config.scip.enabled = false;
    config.history.enabled = false;
    config.semantic.enabled = false;
    config.documents.enabled = false;
    Indexer::default().index_repo(dir.path(), &config).unwrap()
}

/// Every type and call relationship, as `from -> to EDGE proven` or `.. unproven`, by qualified
/// name, sorted and without duplicates.
fn edges(snapshot: &IndexSnapshot) -> Vec<String> {
    let names = snapshot
        .symbols
        .iter()
        .map(|symbol| (symbol.id.clone(), symbol.qualified_name.clone()))
        .collect::<HashMap<_, _>>();
    let mut edges = snapshot
        .resolved_relationships
        .iter()
        .filter(|edge| {
            matches!(
                edge.edge_type,
                GraphEdgeType::Calls
                    | GraphEdgeType::UsesType
                    | GraphEdgeType::Extends
                    | GraphEdgeType::Implements
            )
        })
        .map(|edge| {
            let authority = relationship_authority(&edge.edge_type, &edge.proofs);
            format!(
                "{} -> {} {:?} {}",
                names.get(&edge.from).map_or("?", String::as_str),
                names.get(&edge.to).map_or("?", String::as_str),
                edge.edge_type,
                if authority == RelationshipAuthority::Authoritative {
                    "proven"
                } else {
                    "unproven"
                }
            )
        })
        .collect::<Vec<_>>();
    edges.sort();
    edges.dedup();
    edges
}

/// The doubts recorded on the relationships from `from` to `to` of `edge_type`.
fn doubts(snapshot: &IndexSnapshot, from: &str, to: &str, edge_type: GraphEdgeType) -> String {
    let names = snapshot
        .symbols
        .iter()
        .map(|symbol| (symbol.id.clone(), symbol.qualified_name.as_str()))
        .collect::<HashMap<_, _>>();
    snapshot
        .resolved_relationships
        .iter()
        .filter(|edge| {
            edge.edge_type == edge_type
                && names.get(&edge.from) == Some(&from)
                && names.get(&edge.to) == Some(&to)
        })
        .flat_map(|edge| edge.proofs.iter().flat_map(|proof| proof.ambiguity.clone()))
        .collect::<Vec<_>>()
        .join("; ")
}

/// The repository path of a file id.
fn path_of(snapshot: &IndexSnapshot, file: &open_kioku_core::FileId) -> String {
    snapshot
        .files
        .iter()
        .find(|known| known.id == *file)
        .map(|known| known.path.display().to_string())
        .unwrap_or_default()
}

/// The file `IMPORTS` facts of `from`, as `target proven` or `target unproven: message`.
fn imports(snapshot: &IndexSnapshot, from: &str) -> Vec<String> {
    let mut found = snapshot
        .analysis_facts
        .iter()
        .filter(|fact| {
            fact.edge_type == GraphEdgeType::Imports
                && fact.target_kind == GraphNodeType::File
                && path_of(snapshot, &fact.file_id) == from
        })
        .map(|fact| match fact.confidence {
            Confidence::High | Confidence::Exact => format!("{} proven", fact.target),
            _ => format!("{} unproven: {}", fact.target, fact.message),
        })
        .collect::<Vec<_>>();
    found.sort();
    found
}

/// The package `DEPENDS_ON` facts of `from`, by target.
fn packages(snapshot: &IndexSnapshot, from: &str) -> Vec<String> {
    let mut found = snapshot
        .analysis_facts
        .iter()
        .filter(|fact| {
            fact.edge_type == GraphEdgeType::DependsOn
                && fact.target_kind == GraphNodeType::Package
                && path_of(snapshot, &fact.file_id) == from
        })
        .map(|fact| fact.target.clone())
        .collect::<Vec<_>>();
    found.sort();
    found
}

fn has(edges: &[String], edge: &str) -> bool {
    edges.iter().any(|known| known == edge)
}

/// A type is a candidate only in a project the file's project references, directly or through
/// a referenced project; a `PrivateAssets="all"` reference serves only the project that writes
/// it, and `ReferenceOutputAssembly="false"` builds a project without naming its types.
#[test]
fn a_type_is_reached_only_through_the_projects_the_file_can_name() {
    let page = "using Acme.Ledger;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    public void Show(Entry entry) { }\n}\n";
    let referenced = index(&[
        ("src/Ledger/Ledger.csproj", SDK),
        ("src/Ledger/Entry.cs", ENTRY),
        (
            "src/Core/Core.csproj",
            &project(&["../Ledger/Ledger.csproj"]),
        ),
        ("src/Web/Web.csproj", &project(&["../Core/Core.csproj"])),
        ("src/Web/Page.cs", page),
    ]);
    assert!(
        has(
            &edges(&referenced),
            "Acme::Web::Page::Show -> Acme::Ledger::Entry UsesType proven"
        ),
        "{:#?}",
        edges(&referenced)
    );
    assert_eq!(
        imports(&referenced, "src/Web/Page.cs"),
        vec!["src/Ledger/Entry.cs proven"]
    );
    for core in [
        "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <ProjectReference Include=\"../Ledger/Ledger.csproj\" PrivateAssets=\"all\" />\n  </ItemGroup>\n</Project>\n",
        "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <ProjectReference Include=\"../Ledger/Ledger.csproj\" ReferenceOutputAssembly=\"false\" />\n  </ItemGroup>\n</Project>\n",
        SDK,
    ] {
        let unreferenced = index(&[
            ("src/Ledger/Ledger.csproj", SDK),
            ("src/Ledger/Entry.cs", ENTRY),
            ("src/Core/Core.csproj", core),
            ("src/Web/Web.csproj", &project(&["../Core/Core.csproj"])),
            ("src/Web/Page.cs", page),
        ]);
        let all = edges(&unreferenced);
        assert!(
            all.iter().all(|edge| !edge.contains("Acme::Ledger::Entry")),
            "{core}: {all:#?}"
        );
        assert!(imports(&unreferenced, "src/Web/Page.cs").is_empty(), "{core}");
    }
}

/// An `internal` type is a candidate only within its project and the assemblies an
/// `InternalsVisibleTo` (an item of the project file or an assembly attribute) names. A part of a
/// `partial` type that omits its accessibility takes another part's.
#[test]
fn an_internal_type_is_reached_only_by_its_project_and_friends() {
    let page = "using Acme.Ledger;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    public void Show(Entry entry) { }\n}\n";
    let internal = "namespace Acme.Ledger;\n\ninternal class Entry { }\n";
    let web = project(&["../Ledger/Ledger.csproj"]);
    let hidden = index(&[
        ("src/Ledger/Ledger.csproj", SDK),
        ("src/Ledger/Entry.cs", internal),
        ("src/Web/Web.csproj", &web),
        ("src/Web/Page.cs", page),
    ]);
    // C# skips the type it cannot access, but where no level has another, the build may grant
    // the friend through a declaration the index does not read (a build target's): the type is
    // the answer, unproven, with that doubt, so a change to it still reaches its users.
    assert_eq!(
        edges(&hidden)
            .into_iter()
            .filter(|edge| edge.contains("Acme::Ledger::Entry"))
            .collect::<Vec<_>>(),
        vec!["Acme::Web::Page::Show -> Acme::Ledger::Entry UsesType unproven"]
    );
    assert!(doubts(
        &hidden,
        "Acme::Web::Page::Show",
        "Acme::Ledger::Entry",
        GraphEdgeType::UsesType
    )
    .contains("`Entry` is `internal` to a project the file's project is no friend of"));
    assert!(imports(&hidden, "src/Web/Page.cs").is_empty());
    let friend_item = "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <InternalsVisibleTo Include=\"Web\" />\n  </ItemGroup>\n</Project>\n";
    let by_item = index(&[
        ("src/Ledger/Ledger.csproj", friend_item),
        ("src/Ledger/Entry.cs", internal),
        ("src/Web/Web.csproj", &web),
        ("src/Web/Page.cs", page),
    ]);
    assert!(
        has(
            &edges(&by_item),
            "Acme::Web::Page::Show -> Acme::Ledger::Entry UsesType proven"
        ),
        "{:#?}",
        edges(&by_item)
    );
    let by_attribute = index(&[
        ("src/Ledger/Ledger.csproj", SDK),
        ("src/Ledger/Entry.cs", internal),
        (
            "src/Ledger/AssemblyInfo.cs",
            "using System.Runtime.CompilerServices;\n[assembly: InternalsVisibleTo(\"Web, PublicKey=0024\")]\n",
        ),
        ("src/Web/Web.csproj", &web),
        ("src/Web/Page.cs", page),
    ]);
    assert!(
        has(
            &edges(&by_attribute),
            "Acme::Web::Page::Show -> Acme::Ledger::Entry UsesType proven"
        ),
        "{:#?}",
        edges(&by_attribute)
    );
    // `partial class Entry` with no modifier is the public type its other part declares. A
    // use of a partial type is ambiguous between its parts, so the directive's edges show it.
    let partial = index(&[
        ("src/Ledger/Ledger.csproj", SDK),
        (
            "src/Ledger/Entry.cs",
            "namespace Acme.Ledger;\n\npublic partial class Entry { }\n",
        ),
        (
            "src/Ledger/Entry.More.cs",
            "namespace Acme.Ledger;\n\npartial class Entry { }\n",
        ),
        ("src/Web/Web.csproj", &web),
        ("src/Web/Page.cs", page),
    ]);
    assert_eq!(
        imports(&partial, "src/Web/Page.cs"),
        vec![
            "src/Ledger/Entry.More.cs proven".to_string(),
            "src/Ledger/Entry.cs proven".to_string()
        ]
    );
    // An `internal` type of the name nearer than the answer is skipped as C# skips it, but a
    // friend declaration the index does not read may make it the one C# finds.
    let nearer_internal = index(&[
        ("src/Core/Core.csproj", SDK),
        (
            "src/Core/Entry.cs",
            "namespace Acme.Web;\n\ninternal class Entry { }\n",
        ),
        ("src/Ledger/Ledger.csproj", SDK),
        ("src/Ledger/Entry.cs", ENTRY),
        (
            "src/Web/Web.csproj",
            &project(&["../Ledger/Ledger.csproj", "../Core/Core.csproj"]),
        ),
        ("src/Web/Page.cs", page),
    ]);
    assert!(
        has(
            &edges(&nearer_internal),
            "Acme::Web::Page::Show -> Acme::Ledger::Entry UsesType unproven"
        ),
        "{:#?}",
        edges(&nearer_internal)
    );
    assert!(doubts(
        &nearer_internal,
        "Acme::Web::Page::Show",
        "Acme::Ledger::Entry",
        GraphEdgeType::UsesType
    )
    .contains("is skipped as inaccessible"));
}

/// A project's `global using`s hold in every file of it: another file's `global using`, a
/// `<Using>` item of the project file or of a `Directory.Build.props` above it.
#[test]
fn a_projects_global_usings_hold_in_each_of_its_files() {
    let page =
        "namespace Acme.Web;\n\npublic class Page\n{\n    public void Show(Entry entry) { }\n}\n";
    let shown = "Acme::Web::Page::Show -> Acme::Ledger::Entry UsesType proven";
    let web = project(&["../Ledger/Ledger.csproj"]);
    let by_file = index(&[
        ("src/Ledger/Ledger.csproj", SDK),
        ("src/Ledger/Entry.cs", ENTRY),
        ("src/Web/Web.csproj", &web),
        ("src/Web/GlobalUsings.cs", "global using Acme.Ledger;\n"),
        ("src/Web/Page.cs", page),
    ]);
    assert!(has(&edges(&by_file), shown), "{:#?}", edges(&by_file));
    assert_eq!(
        imports(&by_file, "src/Web/Page.cs"),
        vec!["src/Ledger/Entry.cs proven"]
    );
    let by_item = index(&[
        ("src/Ledger/Ledger.csproj", SDK),
        ("src/Ledger/Entry.cs", ENTRY),
        (
            "src/Web/Web.csproj",
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <ProjectReference Include=\"../Ledger/Ledger.csproj\" />\n    <Using Include=\"Acme.Ledger\" />\n  </ItemGroup>\n</Project>\n",
        ),
        ("src/Web/Page.cs", page),
    ]);
    assert!(has(&edges(&by_item), shown), "{:#?}", edges(&by_item));
    let by_props = index(&[
        (
            "Directory.Build.props",
            "<Project>\n  <ItemGroup>\n    <Using Include=\"Acme.Ledger\" />\n  </ItemGroup>\n</Project>\n",
        ),
        ("src/Ledger/Ledger.csproj", SDK),
        ("src/Ledger/Entry.cs", ENTRY),
        ("src/Web/Web.csproj", &web),
        ("src/Web/Page.cs", page),
    ]);
    assert!(has(&edges(&by_props), shown), "{:#?}", edges(&by_props));
    // Another project's `global using` is not this one's.
    let other = index(&[
        ("src/Ledger/Ledger.csproj", SDK),
        ("src/Ledger/Entry.cs", ENTRY),
        ("src/Ledger/GlobalUsings.cs", "global using Acme.Ledger;\n"),
        ("src/Web/Web.csproj", &web),
        ("src/Web/Page.cs", page),
    ]);
    assert!(
        edges(&other)
            .iter()
            .all(|edge| !edge.contains("Acme::Ledger::Entry")),
        "{:#?}",
        edges(&other)
    );
}

/// A `using` inside a namespace block holds in that block only (C# spec, "Using directives").
#[test]
fn a_using_in_a_namespace_block_holds_in_that_block_only() {
    let all = edges(&index(&[
        ("App.csproj", SDK),
        ("src/Entry.cs", ENTRY),
        (
            "src/Page.cs",
            "namespace Acme.Web\n{\n    using Acme.Ledger;\n\n    public class Page\n    {\n        public void Show(Entry entry) { }\n    }\n}\n\nnamespace Acme.Web\n{\n    public class Job\n    {\n        public void Run(Entry entry) { }\n    }\n}\n\nnamespace Acme.Jobs\n{\n    public class Task\n    {\n        public void Run(Entry entry) { }\n    }\n}\n",
        ),
    ]));
    assert!(
        has(
            &all,
            "Acme::Web::Page::Show -> Acme::Ledger::Entry UsesType proven"
        ),
        "{all:#?}"
    );
    // Another block of the same namespace does not hold the directive.
    assert!(
        all.iter()
            .all(|edge| !edge.starts_with("Acme::Jobs") && !edge.starts_with("Acme::Web::Job")),
        "{all:#?}"
    );
}

/// At each enclosing namespace, the namespace's own types come before the aliases and opened
/// namespaces of the file's directives: the alias of the compilation unit is not the `Entry` of
/// the namespace the name is written in.
#[test]
fn an_enclosing_namespaces_type_comes_before_an_alias_of_the_compilation_unit() {
    let snapshot = index(&[
        ("App.csproj", SDK),
        ("src/Ledger/Entry.cs", ENTRY),
        ("src/Web/Entry.cs", "namespace Acme.Web;\n\npublic class Entry { }\n"),
        (
            "src/Web/Page.cs",
            "using Entry = Acme.Ledger.Entry;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    public void Show(Entry entry) { }\n}\n",
        ),
    ]);
    let all = edges(&snapshot);
    assert!(
        has(
            &all,
            "Acme::Web::Page::Show -> Acme::Web::Entry UsesType proven"
        ),
        "{all:#?}"
    );
    assert!(
        !all.iter().any(|edge| edge.contains("Acme::Ledger::Entry")),
        "{all:#?}"
    );
}

/// A namespace the repository declares is no package: `using Acme.Ledger;` is an import of the
/// repository's namespace, `using System.IO;` a dependency on the standard library and
/// `using Vendor.Json;` one on a package.
#[test]
fn a_using_of_a_namespace_the_repository_declares_is_no_package_dependency() {
    let snapshot = index(&[
        ("App.csproj", SDK),
        ("src/Ledger/Entry.cs", ENTRY),
        (
            "src/Web/Page.cs",
            "using Acme.Ledger;\nusing System.IO;\nusing Vendor.Json;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    public void Show(Entry entry) { }\n}\n",
        ),
    ]);
    assert_eq!(
        packages(&snapshot, "src/Web/Page.cs"),
        vec!["System.IO".to_string(), "Vendor.Json".to_string()]
    );
}

/// A file no project file the index read compiles may be compiled against anything: its names
/// prove nothing.
#[test]
fn a_file_no_project_compiles_proves_nothing() {
    let snapshot = index(&[
        ("src/Ledger/Ledger.csproj", SDK),
        ("src/Ledger/Entry.cs", ENTRY),
        (
            "tools/Page.cs",
            "using Acme.Ledger;\n\nnamespace Acme.Tools;\n\npublic class Page\n{\n    public void Show(Entry entry) { }\n}\n",
        ),
    ]);
    assert!(
        has(
            &edges(&snapshot),
            "Acme::Tools::Page::Show -> Acme::Ledger::Entry UsesType unproven"
        ),
        "{:#?}",
        edges(&snapshot)
    );
    assert!(doubts(
        &snapshot,
        "Acme::Tools::Page::Show",
        "Acme::Ledger::Entry",
        GraphEdgeType::UsesType
    )
    .contains("belongs to no project file"),);
}

/// A repository with no project file is read as one compilation, as before the project model:
/// its names are proven as they were.
#[test]
fn a_repository_with_no_project_file_is_one_compilation() {
    let all = edges(&index(&[
        ("src/Ledger/Entry.cs", ENTRY),
        ("src/Web/GlobalUsings.cs", "global using Acme.Ledger;\n"),
        (
            "src/Web/Page.cs",
            "namespace Acme.Web;\n\npublic class Page\n{\n    public void Show(Entry entry) { }\n}\n",
        ),
    ]));
    assert!(
        has(
            &all,
            "Acme::Web::Page::Show -> Acme::Ledger::Entry UsesType proven"
        ),
        "{all:#?}"
    );
}

/// What a `Condition` decides is not settled: a `Compile` item it guards, and a reference it
/// guards to the project declaring the type.
#[test]
fn what_an_msbuild_condition_decides_proves_nothing() {
    let page = "using Acme.Ledger;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    public void Show(Entry entry) { }\n}\n";
    let shown = "Acme::Web::Page::Show -> Acme::Ledger::Entry UsesType unproven";
    let conditional_reference = index(&[
        ("src/Ledger/Ledger.csproj", SDK),
        ("src/Ledger/Entry.cs", ENTRY),
        (
            "src/Web/Web.csproj",
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup Condition=\"'$(TargetFramework)' == 'net8.0'\">\n    <ProjectReference Include=\"../Ledger/Ledger.csproj\" />\n  </ItemGroup>\n</Project>\n",
        ),
        ("src/Web/Page.cs", page),
    ]);
    assert!(
        has(&edges(&conditional_reference), shown),
        "{:#?}",
        edges(&conditional_reference)
    );
    assert!(doubts(
        &conditional_reference,
        "Acme::Web::Page::Show",
        "Acme::Ledger::Entry",
        GraphEdgeType::UsesType
    )
    .contains("a `Condition` decides whether the file's project references"));
    let conditional_file = index(&[
        (
            "src/Ledger/Ledger.csproj",
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup Condition=\"'$(Legacy)' == 'true'\">\n    <Compile Remove=\"Entry.cs\" />\n  </ItemGroup>\n</Project>\n",
        ),
        ("src/Ledger/Entry.cs", ENTRY),
        ("src/Web/Web.csproj", &project(&["../Ledger/Ledger.csproj"])),
        ("src/Web/Page.cs", page),
    ]);
    assert!(
        has(&edges(&conditional_file), shown),
        "{:#?}",
        edges(&conditional_file)
    );
    // A file only a `Compile` item a `Condition` guards brings in belongs to that project when
    // the condition holds: the doubt says so, not that no project compiles it.
    let conditionally_linked = index(&[
        ("src/Ledger/Ledger.csproj", SDK),
        ("src/Ledger/Entry.cs", ENTRY),
        (
            "src/Web/Web.csproj",
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <ProjectReference Include=\"../Ledger/Ledger.csproj\" />\n  </ItemGroup>\n  <ItemGroup Condition=\"'$(Legacy)' == 'true'\">\n    <Compile Include=\"../../shared/Page.cs\" />\n  </ItemGroup>\n</Project>\n",
        ),
        ("shared/Page.cs", page),
    ]);
    assert!(
        has(&edges(&conditionally_linked), shown),
        "{:#?}",
        edges(&conditionally_linked)
    );
    let linked = doubts(
        &conditionally_linked,
        "Acme::Web::Page::Show",
        "Acme::Ledger::Entry",
        GraphEdgeType::UsesType,
    );
    assert!(
        linked.contains(
            "a `Compile` item a `Condition` guards decides whether a project compiles the file"
        ),
        "{linked}"
    );
    assert!(!linked.contains("belongs to no project file"), "{linked}");
    // A `<Using>` item a `Condition` guards: the answer through it alone is unproven, and one
    // a directive nothing guards also brings in is not.
    let guarded_using = "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup Condition=\"'$(Shared)' == 'true'\">\n    <Using Include=\"Acme.Ledger\" />\n  </ItemGroup>\n</Project>\n";
    let bare =
        "namespace Acme.Web;\n\npublic class Page\n{\n    public void Show(Entry entry) { }\n}\n";
    let through_item = index(&[
        ("App.csproj", guarded_using),
        ("src/Ledger/Entry.cs", ENTRY),
        ("src/Web/Page.cs", bare),
    ]);
    assert!(
        has(&edges(&through_item), shown),
        "{:#?}",
        edges(&through_item)
    );
    assert!(doubts(
        &through_item,
        "Acme::Web::Page::Show",
        "Acme::Ledger::Entry",
        GraphEdgeType::UsesType
    )
    .contains("a `Condition` decides whether the `<Using>` item bringing `Entry` in applies"));
    let also_written = index(&[
        ("App.csproj", guarded_using),
        ("src/Ledger/Entry.cs", ENTRY),
        ("src/Web/Page.cs", page),
    ]);
    assert!(
        has(
            &edges(&also_written),
            "Acme::Web::Page::Show -> Acme::Ledger::Entry UsesType proven"
        ),
        "{:#?}",
        edges(&also_written)
    );
}

/// What `#if` decides is not settled: a directive under it, and a type declared under it.
#[test]
fn what_if_decides_proves_nothing() {
    let shown = "Acme::Web::Page::Show -> Acme::Ledger::Entry UsesType unproven";
    let directive = index(&[
        ("App.csproj", SDK),
        ("src/Ledger/Entry.cs", ENTRY),
        (
            "src/Web/Page.cs",
            "#if NET8_0\nusing Acme.Ledger;\n#endif\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    public void Show(Entry entry) { }\n}\n",
        ),
    ]);
    assert!(has(&edges(&directive), shown), "{:#?}", edges(&directive));
    let declared = index(&[
        ("App.csproj", SDK),
        (
            "src/Ledger/Entry.cs",
            "namespace Acme.Ledger\n{\n#if NET8_0\n    public class Entry { }\n#endif\n}\n",
        ),
        (
            "src/Web/Page.cs",
            "using Acme.Ledger;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    public void Show(Entry entry) { }\n}\n",
        ),
    ]);
    assert!(has(&edges(&declared), shown), "{:#?}", edges(&declared));
    // A `using static` under `#if` leads to the type it names, unproven, whether or not a name
    // of the file is written through it.
    let static_directive = index(&[
        ("App.csproj", SDK),
        (
            "src/Ledger/Rules.cs",
            "namespace Acme.Ledger;\n\npublic static class Rules\n{\n    public static int Apply() => 1;\n}\n",
        ),
        (
            "src/Web/Page.cs",
            "#if NET8_0\nusing static Acme.Ledger.Rules;\n#endif\n\nnamespace Acme.Web;\n\npublic class Page { }\n",
        ),
    ]);
    let found = imports(&static_directive, "src/Web/Page.cs");
    assert!(
        found.len() == 1
            && found[0].starts_with("src/Ledger/Rules.cs unproven: ")
            && found[0].contains("`#if` decides whether the directive is compiled"),
        "{found:#?}"
    );
}

/// A namespace declaration in an `#if` region may be read out of place, with what follows it
/// outside the namespace: neither where a name is written nor where a type is declared is sure.
#[test]
fn a_namespace_declared_in_an_if_region_proves_nothing() {
    let writer = edges(&index(&[
        ("App.csproj", SDK),
        ("src/Ledger/Entry.cs", ENTRY),
        (
            "src/Web/Page.cs",
            "using Acme.Ledger;\n#if NET8_0\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    public void Show(Entry entry) { }\n}\n#endif\n",
        ),
    ]));
    let to_entry = writer
        .iter()
        .filter(|edge| edge.contains("Show -> Acme::Ledger::Entry UsesType"))
        .collect::<Vec<_>>();
    assert!(
        !to_entry.is_empty() && to_entry.iter().all(|edge| edge.ends_with("unproven")),
        "{writer:#?}"
    );
    let declarer = edges(&index(&[
        ("App.csproj", SDK),
        (
            "src/Ledger/Entry.cs",
            "#if NET8_0\nnamespace Acme.Ledger;\n#else\nnamespace Acme.Legacy;\n#endif\n\npublic class Entry { }\n",
        ),
        (
            "src/Web/Page.cs",
            "using Acme.Ledger;\nusing Acme.Legacy;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    public void Show(Entry entry) { }\n}\n",
        ),
    ]));
    let to_entry = declarer
        .iter()
        .filter(|edge| edge.starts_with("Acme::Web::Page::Show -> ") && edge.contains("Entry"))
        .collect::<Vec<_>>();
    assert!(
        !to_entry.is_empty() && to_entry.iter().all(|edge| edge.ends_with("unproven")),
        "{declarer:#?}"
    );
}

/// A nearer namespace from outside the repository may declare the name: an answer found
/// further out proves nothing. One opened beside the answer would make the name ambiguous,
/// which C# rejects, so it leaves the answer proven.
#[test]
fn a_nearer_namespace_from_outside_the_repository_leaves_the_answer_unproven() {
    let nearer = edges(&index(&[
        ("App.csproj", SDK),
        ("src/Ledger/Entry.cs", ENTRY),
        (
            "src/Web/Page.cs",
            "using Acme.Ledger;\n\nnamespace Acme.Web\n{\n    using Vendor.Logging;\n\n    public class Page\n    {\n        public void Show(Entry entry) { }\n    }\n}\n",
        ),
    ]));
    assert!(
        has(
            &nearer,
            "Acme::Web::Page::Show -> Acme::Ledger::Entry UsesType unproven"
        ),
        "{nearer:#?}"
    );
    let beside = edges(&index(&[
        ("App.csproj", SDK),
        ("src/Ledger/Entry.cs", ENTRY),
        (
            "src/Web/Page.cs",
            "using Vendor.Logging;\nusing Acme.Ledger;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    public void Show(Entry entry) { }\n}\n",
        ),
    ]));
    assert!(
        has(
            &beside,
            "Acme::Web::Page::Show -> Acme::Ledger::Entry UsesType proven"
        ),
        "{beside:#?}"
    );
}

/// A package may add types to a namespace the repository writes code in (`System.*`,
/// `Microsoft.*`, or one a referenced package is named after): a name written there and found
/// further out proves nothing.
#[test]
fn a_namespace_a_package_shares_leaves_a_name_found_further_out_unproven() {
    let all = edges(&index(&[
        (
            "App.csproj",
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <PackageReference Include=\"Vendor.Logging\" Version=\"1.0.0\" />\n  </ItemGroup>\n</Project>\n",
        ),
        ("src/Ledger/Entry.cs", ENTRY),
        (
            "src/Extensions.cs",
            "using Acme.Ledger;\n\nnamespace Vendor.Logging\n{\n    public static class LedgerLogging\n    {\n        public static void Log(Entry entry) { }\n    }\n}\n",
        ),
    ]));
    assert!(
        has(
            &all,
            "Vendor::Logging::LedgerLogging::Log -> Acme::Ledger::Entry UsesType unproven"
        ),
        "{all:#?}"
    );
}

/// `[Audited]` names `Audited` or `AuditedAttribute`: where a namespace from outside the
/// repository may declare the suffixed one, the unsuffixed one proves nothing.
#[test]
fn an_attribute_name_found_unsuffixed_while_the_suffixed_one_may_be_outside_is_unproven() {
    let snapshot = index(&[
        ("App.csproj", SDK),
        (
            "src/Ledger/Audited.cs",
            "namespace Acme.Ledger;\n\npublic class Audited : System.Attribute { }\n",
        ),
        (
            "src/Web/Page.cs",
            "using Acme.Ledger;\nusing Vendor.Auditing;\n\nnamespace Acme.Web;\n\n[Audited]\npublic class Page { }\n",
        ),
    ]);
    let found = imports(&snapshot, "src/Web/Page.cs");
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(
        found[0].starts_with("src/Ledger/Audited.cs unproven")
            && found[0].contains("`AuditedAttribute`"),
        "{found:#?}"
    );
}

/// A type of the name the project model cannot place, at a level searched before the answer,
/// may be the one C# finds: in a file no project compiles, and in a project the file's may
/// reference through a reference the index could not resolve.
#[test]
fn a_type_the_project_model_cannot_place_leaves_the_answer_unproven() {
    let page = "using Acme.Ledger;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    public void Show(Entry entry) { }\n}\n";
    let shown = "Acme::Web::Page::Show -> Acme::Ledger::Entry UsesType";
    let unplaced = index(&[
        ("src/Ledger/Ledger.csproj", SDK),
        ("src/Ledger/Entry.cs", ENTRY),
        ("src/Web/Web.csproj", &project(&["../Ledger/Ledger.csproj"])),
        ("src/Web/Page.cs", page),
        (
            "shared/Entry.cs",
            "namespace Acme.Web;\n\npublic class Entry { }\n",
        ),
    ]);
    assert!(
        has(&edges(&unplaced), &format!("{shown} unproven")),
        "{:#?}",
        edges(&unplaced)
    );
    let blind = index(&[
        ("src/Ledger/Ledger.csproj", SDK),
        ("src/Ledger/Entry.cs", ENTRY),
        (
            "src/Web/Web.csproj",
            &project(&["../Ledger/Ledger.csproj", "../../external/Missing.csproj"]),
        ),
        ("src/Web/Page.cs", page),
        ("src/Other/Other.csproj", SDK),
        (
            "src/Other/Entry.cs",
            "namespace Acme.Web;\n\npublic class Entry { }\n",
        ),
    ]);
    assert!(
        has(&edges(&blind), &format!("{shown} unproven")),
        "{:#?}",
        edges(&blind)
    );
    // Found only in a project the file's may reach through that reference: kept, unproven.
    let only_blind = index(&[
        (
            "src/Web/Web.csproj",
            &project(&["../../external/Missing.csproj"]),
        ),
        ("src/Web/Page.cs", page),
        ("src/Ledger/Ledger.csproj", SDK),
        ("src/Ledger/Entry.cs", ENTRY),
    ]);
    assert!(
        has(&edges(&only_blind), &format!("{shown} unproven")),
        "{:#?}",
        edges(&only_blind)
    );
    assert!(doubts(
        &only_blind,
        "Acme::Web::Page::Show",
        "Acme::Ledger::Entry",
        GraphEdgeType::UsesType
    )
    .contains("only a `ProjectReference` the index could not resolve may reach"));
    // A namespace from outside opened further out than the blind candidate is no doubt about
    // it: C# would find the candidate first. One opened nearer is.
    let blind_at = |page: &str| {
        let snapshot = index(&[
            (
                "src/Web/Web.csproj",
                &project(&["../../external/Missing.csproj"]),
            ),
            ("src/Web/Page.cs", page),
            ("src/Ledger/Ledger.csproj", SDK),
            (
                "src/Ledger/Entry.cs",
                "namespace Acme;\n\npublic class Entry { }\n",
            ),
        ]);
        doubts(
            &snapshot,
            "Acme::Web::Page::Show",
            "Acme::Entry",
            GraphEdgeType::UsesType,
        )
    };
    let farther = blind_at("using Outside.Toolkit;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    public void Show(Entry entry) { }\n}\n");
    assert!(farther.contains("only a `ProjectReference`"), "{farther}");
    assert!(!farther.contains("Outside.Toolkit"), "{farther}");
    let nearer = blind_at("namespace Acme.Web;\n\nusing Outside.Toolkit;\n\npublic class Page\n{\n    public void Show(Entry entry) { }\n}\n");
    assert!(nearer.contains("only a `ProjectReference`"), "{nearer}");
    assert!(
        nearer.contains("a nearer `using Outside.Toolkit` opens a namespace from outside"),
        "{nearer}"
    );
    // Seen through every reference, the other project's `Acme.Web.Entry` is no candidate.
    let sighted = index(&[
        ("src/Ledger/Ledger.csproj", SDK),
        ("src/Ledger/Entry.cs", ENTRY),
        ("src/Web/Web.csproj", &project(&["../Ledger/Ledger.csproj"])),
        ("src/Web/Page.cs", page),
        ("src/Other/Other.csproj", SDK),
        (
            "src/Other/Entry.cs",
            "namespace Acme.Web;\n\npublic class Entry { }\n",
        ),
    ]);
    assert!(
        has(&edges(&sighted), &format!("{shown} proven")),
        "{:#?}",
        edges(&sighted)
    );
}

/// A syntax error may hide what decides a name: a directive of the file, or a declaration of the
/// name nearer than the answer.
#[test]
fn what_a_syntax_error_may_hide_leaves_the_answer_unproven() {
    let shown = "Acme::Web::Page::Show -> Acme::Ledger::Entry UsesType unproven";
    let directive = index(&[
        ("App.csproj", SDK),
        ("src/Ledger/Entry.cs", ENTRY),
        (
            "src/Web/Page.cs",
            "using Acme.Ledger;\nusing using Acme.Billing;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    public void Show(Entry entry) { }\n}\n",
        ),
    ]);
    assert!(has(&edges(&directive), shown), "{:#?}", edges(&directive));
    let declaration = index(&[
        ("App.csproj", SDK),
        ("src/Ledger/Entry.cs", ENTRY),
        (
            "src/Web/Broken.cs",
            "namespace Acme.Web\n{\n    public class Other\n    {\n        void Lost() { if (x { }\n        public class Entry { }\n    }\n}\n",
        ),
        (
            "src/Web/Page.cs",
            "using Acme.Ledger;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    public void Show(Entry entry) { }\n}\n",
        ),
    ]);
    // Recovery keeps no declaration of the broken file: its `Entry` is only spelled.
    assert!(
        declaration
            .symbols
            .iter()
            .all(|symbol| symbol.qualified_name != "Acme::Web::Entry"),
        "{:#?}",
        declaration
            .symbols
            .iter()
            .map(|symbol| (&symbol.qualified_name, symbol.confidence))
            .collect::<Vec<_>>()
    );
    assert!(
        has(&edges(&declaration), shown),
        "{:#?}",
        edges(&declaration)
    );
    assert!(doubts(
        &declaration,
        "Acme::Web::Page::Show",
        "Acme::Ledger::Entry",
        GraphEdgeType::UsesType
    )
    .contains("a syntax error may hide or misplace a declaration of a type `Entry`"));
}

/// A file two projects compile is looked up in each; where they disagree, nothing is proven.
#[test]
fn projects_compiling_one_file_that_disagree_prove_nothing() {
    let page = "using Acme.Ledger;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    public void Show(Entry entry) { }\n}\n";
    // The mobile project compiles the web project's page without referencing the ledger.
    let snapshot = index(&[
        ("src/Ledger/Ledger.csproj", SDK),
        ("src/Ledger/Entry.cs", ENTRY),
        ("src/Web/Web.csproj", &project(&["../Ledger/Ledger.csproj"])),
        (
            "src/Mobile/Mobile.csproj",
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <Compile Include=\"../Web/Page.cs\" />\n  </ItemGroup>\n</Project>\n",
        ),
        ("src/Web/Page.cs", page),
    ]);
    let all = edges(&snapshot);
    assert!(
        has(
            &all,
            "Acme::Web::Page::Show -> Acme::Ledger::Entry UsesType unproven"
        ),
        "{all:#?}"
    );
    assert!(doubts(
        &snapshot,
        "Acme::Web::Page::Show",
        "Acme::Ledger::Entry",
        GraphEdgeType::UsesType
    )
    .contains("do not agree"));
    // So do they about where an alias leads: its edge is unproven.
    let aliased = index(&[
        ("src/Ledger/Ledger.csproj", SDK),
        ("src/Ledger/Entry.cs", ENTRY),
        ("src/Web/Web.csproj", &project(&["../Ledger/Ledger.csproj"])),
        (
            "src/Mobile/Mobile.csproj",
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <Compile Include=\"../Web/Page.cs\" />\n  </ItemGroup>\n</Project>\n",
        ),
        (
            "src/Web/Page.cs",
            "using Row = Acme.Ledger.Entry;\n\nnamespace Acme.Web;\n\npublic class Page { }\n",
        ),
    ]);
    let found = imports(&aliased, "src/Web/Page.cs");
    assert!(
        found.len() == 1
            && found[0].starts_with("src/Ledger/Entry.cs unproven: ")
            && found[0].contains("do not agree"),
        "{found:#?}"
    );
}

/// A type only a pattern named, inside an error node the parser could not read, may not be the
/// type it reads: a name reaching it proves nothing. One recovery kept whole and in place does.
#[test]
fn a_type_only_a_pattern_named_proves_nothing() {
    // The grammar cannot read `async` as a name: recovery keeps `Entry` whole and in place.
    let kept = edges(&index(&[
        ("App.csproj", SDK),
        (
            "src/Ledger/Entry.cs",
            "namespace Acme.Ledger;\n\npublic class Entry\n{\n    public bool Load(bool async) { return async; }\n}\n",
        ),
        (
            "src/Web/Page.cs",
            "using Acme.Ledger;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    public void Show(Entry entry) { }\n}\n",
        ),
    ]));
    assert!(
        has(
            &kept,
            "Acme::Web::Page::Show -> Acme::Ledger::Entry UsesType proven"
        ),
        "{kept:#?}"
    );
    // In another project: a pattern reads no accessibility, so the type is kept as one the
    // file may name.
    let snapshot = index(&[
        ("src/Ledger/Ledger.csproj", SDK),
        (
            "src/Ledger/Entry.cs",
            "namespace Acme.Ledger;\n\npublic sealed class Entry\n{\n    public void Lost() { if (x { }\n",
        ),
        ("src/Web/Web.csproj", &project(&["../Ledger/Ledger.csproj"])),
        (
            "src/Web/Page.cs",
            "using Acme.Ledger;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    public void Show(Entry entry) { }\n}\n",
        ),
    ]);
    let all = edges(&snapshot);
    assert!(
        has(
            &all,
            "Acme::Web::Page::Show -> Acme::Ledger::Entry UsesType unproven"
        ),
        "{all:#?}"
    );
    assert!(doubts(
        &snapshot,
        "Acme::Web::Page::Show",
        "Acme::Ledger::Entry",
        GraphEdgeType::UsesType
    )
    .contains("`Entry` is named by a pattern in a file the parser could not read"));
    assert!(
        !has(
            &all,
            "Acme::Web::Page::Show -> Acme::Ledger::Entry UsesType proven"
        ),
        "{all:#?}"
    );
}

/// The `IMPORTS` edges of a directive: to each file declaring a type the file names through it,
/// every part of a `partial` type; to the type an alias or `using static` names; none where two
/// opened namespaces declare the name, or where the file's own namespace takes it; unproven where
/// only a member-access receiver names it.
#[test]
fn a_directive_imports_the_files_declaring_what_the_file_names_through_it() {
    let partial = index(&[
        ("App.csproj", SDK),
        (
            "src/Ledger/Book.cs",
            "namespace Acme.Ledger;\n\npublic partial class Book { }\n",
        ),
        (
            "src/Ledger/Book.Audit.cs",
            "namespace Acme.Ledger;\n\npublic partial class Book { }\n",
        ),
        (
            "src/Web/Page.cs",
            "using Acme.Ledger;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    private Book book;\n}\n",
        ),
    ]);
    assert_eq!(
        imports(&partial, "src/Web/Page.cs"),
        vec![
            "src/Ledger/Book.Audit.cs proven".to_string(),
            "src/Ledger/Book.cs proven".to_string()
        ]
    );
    let static_using = index(&[
        ("App.csproj", SDK),
        (
            "src/Ledger/Rules.cs",
            "namespace Acme.Ledger;\n\npublic static class Rules\n{\n    public static int Apply() => 1;\n}\n",
        ),
        (
            "src/Web/Page.cs",
            "using static Acme.Ledger.Rules;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    private int value = Apply();\n}\n",
        ),
    ]);
    assert_eq!(
        imports(&static_using, "src/Web/Page.cs"),
        vec!["src/Ledger/Rules.cs proven".to_string()]
    );
    let ambiguous = index(&[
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
    ]);
    assert!(imports(&ambiguous, "src/Web/Page.cs").is_empty());
    let receiver = index(&[
        ("App.csproj", SDK),
        (
            "src/Ledger/Rules.cs",
            "namespace Acme.Ledger;\n\npublic static class Rules\n{\n    public static int Apply() => 1;\n}\n",
        ),
        (
            "src/Web/Page.cs",
            "using Acme.Ledger;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    public int Value() => Rules.Apply();\n}\n",
        ),
    ]);
    let found = imports(&receiver, "src/Web/Page.cs");
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(
        found[0].starts_with("src/Ledger/Rules.cs unproven"),
        "{found:#?}"
    );
}

/// A `partial` type's parts are one type within one project: the parts the project model places
/// in one project share their accessibility wherever their files sit, and parts in two projects
/// are two types.
#[test]
fn a_partial_types_parts_are_grouped_by_the_project_compiling_them() {
    let page = "using Acme.Ledger;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    public void Show(Book book) { }\n}\n";
    // The second part sits in another project's directory, which leaves it out, and is linked
    // into the ledger by a `Compile` item; it declares the accessibility the first omits.
    let linked = index(&[
        (
            "src/Ledger/Ledger.csproj",
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <Compile Include=\"../Other/Book.Public.cs\" />\n  </ItemGroup>\n</Project>\n",
        ),
        (
            "src/Ledger/Book.cs",
            "namespace Acme.Ledger;\n\npartial class Book { }\n",
        ),
        (
            "src/Other/Other.csproj",
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <Compile Remove=\"Book.Public.cs\" />\n  </ItemGroup>\n</Project>\n",
        ),
        (
            "src/Other/Book.Public.cs",
            "namespace Acme.Ledger;\n\npublic partial class Book { }\n",
        ),
        ("src/Web/Web.csproj", &project(&["../Ledger/Ledger.csproj"])),
        ("src/Web/Page.cs", page),
    ]);
    let book = linked
        .symbols
        .iter()
        .filter(|symbol| symbol.qualified_name == "Acme::Ledger::Book")
        .map(|symbol| symbol.visibility)
        .collect::<Vec<_>>();
    assert_eq!(
        book,
        vec![open_kioku_core::Visibility::Public; 2],
        "{:#?}",
        linked.symbols
    );
}

/// A doubt holds for every relationship through the answer: a call through a variable of the
/// type and a base list naming it, as well as the type use.
#[test]
fn a_doubt_leaves_calls_and_base_lists_through_the_answer_unproven() {
    let ledger = "namespace Acme.Ledger;\n\npublic class Entry\n{\n    public void Post() { }\n}\n";
    let tool = "using Acme.Ledger;\n\nnamespace Acme.Tools;\n\npublic class Draft : Entry { }\n\npublic class Page\n{\n    public void Show(Entry entry) { entry.Post(); }\n}\n";
    let owned = edges(&index(&[
        ("App.csproj", SDK),
        ("src/Ledger/Entry.cs", ledger),
        ("src/Tools/Page.cs", tool),
    ]));
    for edge in [
        "Acme::Tools::Draft -> Acme::Ledger::Entry Extends proven",
        "Acme::Tools::Page::Show -> Acme::Ledger::Entry::Post Calls proven",
    ] {
        assert!(has(&owned, edge), "{edge}: {owned:#?}");
    }
    // The same files where no project file compiles the tool.
    let unowned = edges(&index(&[
        ("src/Ledger/Ledger.csproj", SDK),
        ("src/Ledger/Entry.cs", ledger),
        ("tools/Page.cs", tool),
    ]));
    for edge in [
        "Acme::Tools::Draft -> Acme::Ledger::Entry Extends unproven",
        "Acme::Tools::Page::Show -> Acme::Ledger::Entry::Post Calls unproven",
    ] {
        assert!(has(&unowned, edge), "{edge}: {unowned:#?}");
    }
}

/// An alias of a nested type names that type: the name proves the edge to it, and the
/// directive leads to the file declaring it.
#[test]
fn an_alias_of_a_nested_type_leads_to_the_file_declaring_it() {
    let snapshot = index(&[
        ("src/Ledger/Ledger.csproj", SDK),
        (
            "src/Ledger/Book.cs",
            "namespace Acme.Ledger;\n\npublic class Book\n{\n    public class Row { }\n}\n",
        ),
        ("src/Ledger/Row.cs", "namespace Acme.Ledger;\n\npublic class Row { }\n"),
        ("src/Web/Web.csproj", &project(&["../Ledger/Ledger.csproj"])),
        (
            "src/Web/Page.cs",
            "using Row = Acme.Ledger.Book.Row;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    public void Show(Row row) { }\n}\n",
        ),
    ]);
    let found = edges(&snapshot);
    assert!(
        has(
            &found,
            "Acme::Web::Page::Show -> Acme::Ledger::Book::Row UsesType proven"
        ),
        "{found:#?}"
    );
    assert!(
        !found
            .iter()
            .any(|edge| edge.starts_with("Acme::Web::Page::Show -> Acme::Ledger::Row ")),
        "{found:#?}"
    );
    assert_eq!(
        imports(&snapshot, "src/Web/Page.cs"),
        vec!["src/Ledger/Book.cs proven".to_string()]
    );
}

/// A C# `using` names a namespace or a type, never a file: no C# directive binds a name to the
/// file a module key spelled like its target finds, so a call through an alias reaches no
/// member of that file.
#[test]
fn the_symbol_registry_takes_no_csharp_directive() {
    // `Program.cs` holds top-level statements, whose local function no other file can call.
    let snapshot = index(&[
        ("App.csproj", SDK),
        (
            "Program.cs",
            "static int Make() => 1;\n\nSystem.Console.WriteLine(Make());\n",
        ),
        (
            "src/Web/Page.cs",
            "using Tool = Program;\n\nnamespace Acme.Web;\n\npublic class Page\n{\n    public int Show() => Tool.Make();\n}\n",
        ),
    ]);
    let found = edges(&snapshot);
    assert!(
        !found
            .iter()
            .any(|edge| edge.starts_with("Acme::Web::Page::Show -> ")),
        "{found:#?}"
    );
}

/// A `User` written in `Acme.App`, with `top` before its namespace and `block` inside it, using
/// the type `name` as a field, a parameter and a call receiver's type.
fn user(top: &str, block: &str, name: &str) -> String {
    format!(
        "{top}\nnamespace Acme.App\n{{\n{block}\n    public class User\n    {{\n        private {name} held;\n\n        public void Go({name} entry)\n        {{\n            entry.Run();\n        }}\n    }}\n}}\n"
    )
}

/// A public type `name` with a `Run` method, in `namespace`.
fn runnable(namespace: &str, name: &str) -> String {
    format!(
        "namespace {namespace}\n{{\n    public class {name}\n    {{\n        public void Run() {{ }}\n    }}\n}}\n"
    )
}

/// The relationships of `edges` whose target's qualified name starts with `to`.
fn to(edges: &[String], target: &str) -> Vec<String> {
    edges
        .iter()
        .filter(|edge| {
            edge.split(" -> ")
                .nth(1)
                .is_some_and(|rest| rest.starts_with(target))
        })
        .cloned()
        .collect()
}

/// The three relationships `user` writes to `target` (a qualified type name), each `proven` or
/// `unproven`.
fn user_edges(target: &str, authority: &str) -> Vec<String> {
    vec![
        format!("Acme::App::User -> {target} UsesType {authority}"),
        format!("Acme::App::User::Go -> {target} UsesType {authority}"),
        format!("Acme::App::User::Go -> {target}::Run Calls {authority}"),
    ]
}

fn sorted(mut edges: Vec<String>) -> Vec<String> {
    edges.sort();
    edges
}

/// A `using static` brings in the nested types of the type it names at the level of the block
/// that holds it, with the types of the namespaces that level's `using`s open: before what the
/// compilation unit's `using`s bring in.
#[test]
fn a_using_static_in_a_namespace_block_brings_in_the_nested_types_at_that_level() {
    let rules = "namespace Acme.Lib\n{\n    public static class Rules\n    {\n        public class Entry\n        {\n            public void Run() { }\n        }\n\n        private class Hidden { }\n    }\n}\n";
    let snapshot = index(&[
        ("Lib/Lib.csproj", SDK),
        ("Lib/Rules.cs", rules),
        ("Lib/Other.cs", &runnable("Acme.Other", "Entry")),
        ("App/App.csproj", &project(&["../Lib/Lib.csproj"])),
        (
            "App/User.cs",
            &user(
                "using Acme.Other;\n",
                "    using static Acme.Lib.Rules;\n",
                "Entry",
            ),
        ),
    ]);
    let all = edges(&snapshot);
    assert_eq!(
        sorted(to(&all, "Acme::")),
        sorted(user_edges("Acme::Lib::Rules::Entry", "proven")),
        "{all:#?}"
    );
    assert_eq!(
        imports(&snapshot, "App/User.cs"),
        vec!["Lib/Rules.cs proven"]
    );
    // A nested type code outside its type cannot name is no candidate: the lookup goes on out.
    let private = index(&[
        ("Lib/Lib.csproj", SDK),
        ("Lib/Rules.cs", rules),
        ("Lib/Other.cs", &runnable("Acme.Other", "Hidden")),
        ("App/App.csproj", &project(&["../Lib/Lib.csproj"])),
        (
            "App/User.cs",
            &user(
                "using Acme.Other;\n",
                "    using static Acme.Lib.Rules;\n",
                "Hidden",
            ),
        ),
    ]);
    let all = edges(&private);
    assert_eq!(
        sorted(to(&all, "Acme::")),
        sorted(user_edges("Acme::Other::Hidden", "proven")),
        "{all:#?}"
    );
}

/// A property a `Condition` sets may hold another value: what it decides (the project a
/// `ProjectReference` names, whether references are transitive, the assembly name a friend
/// declaration must match) is decided by the build configuration, so nothing through it is
/// proven. Unconditional writes keep MSBuild's order.
#[test]
fn what_a_conditional_property_decides_proves_nothing() {
    let core = |dir: &str| {
        (
            format!("{dir}/Core.csproj"),
            SDK.to_string(),
            format!("{dir}/Entry.cs"),
            runnable("Acme.Core", "Entry"),
        )
    };
    let (old_project, old_sdk, old_file, old_entry) = core("OldCore");
    let (new_project, new_sdk, new_file, new_entry) = core("NewCore");
    let page = user("using Acme.Core;\n", "", "Entry");
    let reference = |groups: &str| {
        format!(
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n{groups}  <ItemGroup>\n    <ProjectReference Include=\"$(CoreDir)Core.csproj\" />\n  </ItemGroup>\n</Project>\n"
        )
    };
    let conditional = reference(
        "  <PropertyGroup Condition=\"'$(UseNewCore)' != 'true'\">\n    <CoreDir>..\\OldCore\\</CoreDir>\n  </PropertyGroup>\n  <PropertyGroup Condition=\"'$(UseNewCore)' == 'true'\">\n    <CoreDir>..\\NewCore\\</CoreDir>\n  </PropertyGroup>\n",
    );
    let snapshot = index(&[
        (&old_project, &old_sdk),
        (&old_file, &old_entry),
        (&new_project, &new_sdk),
        (&new_file, &new_entry),
        ("App/App.csproj", &conditional),
        ("App/User.cs", &page),
    ]);
    let all = edges(&snapshot);
    assert!(
        to(&all, "Acme::Core::Entry")
            .iter()
            .all(|edge| edge.ends_with("unproven")),
        "{all:#?}"
    );
    assert!(
        imports(&snapshot, "App/User.cs")
            .iter()
            .all(|import| !import.ends_with("proven") || import.contains("unproven")),
        "{:#?}",
        imports(&snapshot, "App/User.cs")
    );
    // The same property written twice without a `Condition`: the last write holds.
    let unconditional = reference(
        "  <PropertyGroup>\n    <CoreDir>..\\OldCore\\</CoreDir>\n  </PropertyGroup>\n  <PropertyGroup>\n    <CoreDir>..\\NewCore\\</CoreDir>\n  </PropertyGroup>\n",
    );
    let snapshot = index(&[
        (&old_project, &old_sdk),
        (&old_file, &old_entry),
        (&new_project, &new_sdk),
        (&new_file, &new_entry),
        ("App/App.csproj", &unconditional),
        ("App/User.cs", &page),
    ]);
    assert_eq!(
        imports(&snapshot, "App/User.cs"),
        vec!["NewCore/Entry.cs proven"]
    );

    // `DisableTransitiveProjectReferences` under a `Condition`: by default App reaches Core
    // through Mid, and Core's `Acme.App.Entry` comes before the `using`'s type.
    let transitive = |property: &str| {
        index(&[
            ("Core/Core.csproj", SDK),
            ("Core/Entry.cs", &runnable("Acme.App", "Entry")),
            ("Mid/Mid.csproj", &project(&["../Core/Core.csproj"])),
            (
                "App/App.csproj",
                &format!(
                    "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup>\n    {property}\n  </PropertyGroup>\n  <ItemGroup>\n    <ProjectReference Include=\"../Mid/Mid.csproj\" />\n  </ItemGroup>\n</Project>\n"
                ),
            ),
            ("App/Other.cs", &runnable("Acme.Other", "Entry")),
            ("App/User.cs", &user("using Acme.Other;\n", "", "Entry")),
        ])
    };
    let guarded = transitive(
        "<DisableTransitiveProjectReferences Condition=\"'$(Strict)' == 'true'\">true</DisableTransitiveProjectReferences>",
    );
    let all = edges(&guarded);
    assert_eq!(
        sorted(to(&all, "Acme::")),
        sorted(user_edges("Acme::App::Entry", "unproven")),
        "{all:#?}"
    );
    assert!(doubts(
        &guarded,
        "Acme::App::User::Go",
        "Acme::App::Entry",
        GraphEdgeType::UsesType
    )
    .contains("a `Condition` decides whether the file's project references the one declaring"));
    let disabled =
        transitive("<DisableTransitiveProjectReferences>true</DisableTransitiveProjectReferences>");
    let all = edges(&disabled);
    assert_eq!(
        sorted(to(&all, "Acme::")),
        sorted(user_edges("Acme::Other::Entry", "proven")),
        "{all:#?}"
    );

    // A friend declaration names `App`, which a `Condition` may rename.
    let friends = |assembly: &str| {
        index(&[
            (
                "Core/Core.csproj",
                "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <InternalsVisibleTo Include=\"App\" />\n  </ItemGroup>\n</Project>\n",
            ),
            (
                "Core/Entry.cs",
                "namespace Acme.App\n{\n    internal class Entry\n    {\n        public void Run() { }\n    }\n}\n",
            ),
            (
                "App/App.csproj",
                &format!(
                    "<Project Sdk=\"Microsoft.NET.Sdk\">\n{assembly}  <ItemGroup>\n    <ProjectReference Include=\"../Core/Core.csproj\" />\n  </ItemGroup>\n</Project>\n"
                ),
            ),
            ("App/Other.cs", &runnable("Acme.Other", "Entry")),
            ("App/User.cs", &user("using Acme.Other;\n", "", "Entry")),
        ])
    };
    let renamed = friends(
        "  <PropertyGroup Condition=\"'$(Configuration)' == 'Release'\">\n    <AssemblyName>Acme.App.Shipped</AssemblyName>\n  </PropertyGroup>\n",
    );
    let all = edges(&renamed);
    assert_eq!(
        sorted(to(&all, "Acme::")),
        sorted(user_edges("Acme::App::Entry", "unproven")),
        "{all:#?}"
    );
    assert!(doubts(
        &renamed,
        "Acme::App::User",
        "Acme::App::Entry",
        GraphEdgeType::UsesType
    )
    .contains("decides whether the file's project is a friend of the one declaring the `internal` `Entry`"));
    let named = friends("");
    assert_eq!(
        sorted(to(&edges(&named), "Acme::")),
        sorted(user_edges("Acme::App::Entry", "proven"))
    );
}

/// `using Legacy::Acme.Old;` opens `Acme.Old` of the projects the file's project references
/// under the extern alias `Legacy`, at the level of the block holding it, as any `using` does;
/// those projects' types are named through the alias only. An alias the index cannot place
/// leaves what is found further out unproven.
#[test]
fn an_extern_alias_using_binds_at_its_level() {
    let app = "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <ProjectReference Include=\"../New/New.csproj\" />\n    <ProjectReference Include=\"../Old/Old.csproj\" Aliases=\"Legacy\" />\n  </ItemGroup>\n</Project>\n";
    let files = |page: &str| {
        index(&[
            ("New/New.csproj", SDK),
            ("New/Entry.cs", &runnable("Acme.New", "Entry")),
            ("Old/Old.csproj", SDK),
            ("Old/Entry.cs", &runnable("Acme.Old", "Entry")),
            ("App/App.csproj", app),
            ("App/User.cs", page),
        ])
    };
    let aliased = files(&user(
        "extern alias Legacy;\nusing Acme.New;\n",
        "    using Legacy::Acme.Old;\n",
        "Entry",
    ));
    let all = edges(&aliased);
    assert_eq!(
        sorted(to(&all, "Acme::")),
        sorted(user_edges("Acme::Old::Entry", "proven")),
        "{all:#?}"
    );
    assert_eq!(
        imports(&aliased, "App/User.cs"),
        vec!["Old/Entry.cs proven"]
    );
    // Without the alias, the aliased project's namespace is not opened into the global one.
    let global = files(&user("using Acme.New;\n", "    using Acme.Old;\n", "Entry"));
    let all = edges(&global);
    assert_eq!(
        sorted(to(&all, "Acme::")),
        sorted(user_edges("Acme::New::Entry", "unproven")),
        "{all:#?}"
    );
    // An alias no reference of the project declares: an assembly the index does not hold.
    let unknown = files(&user(
        "extern alias Vendor;\nusing Acme.New;\n",
        "    using Vendor::Acme.Old;\n",
        "Entry",
    ));
    let all = edges(&unknown);
    assert_eq!(
        sorted(to(&all, "Acme::")),
        sorted(user_edges("Acme::New::Entry", "unproven")),
        "{all:#?}"
    );
    assert!(doubts(
        &unknown,
        "Acme::App::User",
        "Acme::New::Entry",
        GraphEdgeType::UsesType
    )
    .contains("reads an assembly the index does not know under the extern alias `Vendor`"));
    // An alias directive through the extern alias names the aliased project's type.
    let alias = files(&user(
        "extern alias Legacy;\nusing Acme.New;\n",
        "    using Entry = Legacy::Acme.Old.Entry;\n",
        "Entry",
    ));
    let all = edges(&alias);
    assert_eq!(
        sorted(to(&all, "Acme::")),
        sorted(user_edges("Acme::Old::Entry", "proven")),
        "{all:#?}"
    );
    // The project in the global namespace declares `Acme.Old.Entry` as well: through the alias,
    // only the aliased project's is named.
    for block in [
        "    using Legacy::Acme.Old;\n",
        "    using Entry = Legacy::Acme.Old.Entry;\n",
    ] {
        let shadowed = index(&[
            ("New/New.csproj", SDK),
            ("New/Entry.cs", &runnable("Acme.New", "Entry")),
            ("New/Shadow.cs", &runnable("Acme.Old", "Entry")),
            ("Old/Old.csproj", SDK),
            ("Old/Entry.cs", &runnable("Acme.Old", "Entry")),
            ("App/App.csproj", app),
            (
                "App/User.cs",
                &user("extern alias Legacy;\nusing Acme.New;\n", block, "Entry"),
            ),
        ]);
        let all = edges(&shadowed);
        assert_eq!(
            sorted(to(&all, "Acme::")),
            sorted(user_edges("Acme::Old::Entry", "proven")),
            "{block}: {all:#?}"
        );
        assert_eq!(
            imports(&shadowed, "App/User.cs"),
            vec!["Old/Entry.cs proven"],
            "{block}"
        );
    }
}

/// C# matches a name only to a type with as many type parameters as the name is written with
/// type arguments, at every level: `Entry` is not `Entry<T>`, and `Box<int>` is not `Box`. A
/// generic name the repository declares only without type parameters is a type from outside.
#[test]
fn a_name_reaches_only_types_with_its_number_of_type_parameters() {
    let generic = |namespace: &str, name: &str| {
        format!(
            "namespace {namespace}\n{{\n    public class {name}<T>\n    {{\n        public void Run() {{ }}\n    }}\n}}\n"
        )
    };
    let snapshot = index(&[
        ("Lib/Lib.csproj", SDK),
        ("Lib/Entry.cs", &runnable("Acme.Lib", "Entry")),
        ("App/App.csproj", &project(&["../Lib/Lib.csproj"])),
        ("App/Generic.cs", &generic("Acme.App", "Entry")),
        ("App/User.cs", &user("using Acme.Lib;\n", "", "Entry")),
    ]);
    let all = edges(&snapshot);
    assert_eq!(
        sorted(to(&all, "Acme::")),
        sorted(user_edges("Acme::Lib::Entry", "proven")),
        "{all:#?}"
    );
    let snapshot = index(&[
        ("Lib/Lib.csproj", SDK),
        ("Lib/Box.cs", &generic("Acme.Lib", "Box")),
        ("App/App.csproj", &project(&["../Lib/Lib.csproj"])),
        ("App/Box.cs", &runnable("Acme.App", "Box")),
        ("App/User.cs", &user("using Acme.Lib;\n", "", "Box<int>")),
    ]);
    let all = edges(&snapshot);
    assert_eq!(
        sorted(to(&all, "Acme::")),
        sorted(user_edges("Acme::Lib::Box", "proven")),
        "{all:#?}"
    );
    assert_eq!(imports(&snapshot, "App/User.cs"), vec!["Lib/Box.cs proven"]);
    // The repository's `IJournal` is no `IJournal<T>`, which a package's namespace declares.
    let snapshot = index(&[
        ("Lib/Lib.csproj", SDK),
        (
            "Lib/IJournal.cs",
            "namespace Acme.Journal\n{\n    public interface IJournal\n    {\n        void Run();\n    }\n}\n",
        ),
        (
            "App/App.csproj",
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <ProjectReference Include=\"../Lib/Lib.csproj\" />\n    <PackageReference Include=\"Vendor.Journal\" Version=\"1.0.0\" />\n  </ItemGroup>\n</Project>\n",
        ),
        (
            "App/User.cs",
            &user("using Acme.Journal;\nusing Vendor.Journal;\n", "", "IJournal<User>"),
        ),
    ]);
    let all = edges(&snapshot);
    assert!(to(&all, "Acme::Journal").is_empty(), "{all:#?}");
    assert!(imports(&snapshot, "App/User.cs").is_empty());
    // An alias names a name written without type arguments only.
    let snapshot = index(&[
        ("Lib/Lib.csproj", SDK),
        ("Lib/Entry.cs", &runnable("Acme.Lib", "Entry")),
        ("Lib/Generic.cs", &generic("Acme.Lib", "Entry")),
        ("App/App.csproj", &project(&["../Lib/Lib.csproj"])),
        (
            "App/User.cs",
            &user(
                "using Acme.Lib;\n",
                "    using Entry = Acme.Lib.Entry;\n",
                "Entry<int>",
            ),
        ),
    ]);
    let all = edges(&snapshot);
    assert_eq!(
        sorted(to(&all, "Acme::")),
        vec![
            "Acme::App::User -> Acme::Lib::Entry UsesType proven".to_string(),
            "Acme::App::User::Go -> Acme::Lib::Entry UsesType proven".to_string(),
            "Acme::App::User::Go -> Acme::Lib::Entry::Run Calls proven".to_string(),
        ],
        "{all:#?}"
    );
    // The alias directive itself names the non-generic `Entry`; the use, the generic one.
    assert_eq!(
        imports(&snapshot, "App/User.cs"),
        vec!["Lib/Entry.cs proven", "Lib/Generic.cs proven"]
    );
}

/// `Compile` items apply in MSBuild's order: an `Exclude` leaves its files out of its own
/// `Include`, a `Remove` takes out what any item before it added, and `DefaultItemExcludes`
/// leaves files out of the SDK's default item. A `Remove` the index cannot expand may take
/// any file out, which is doubted rather than taken as compiled.
#[test]
fn compile_items_apply_their_exclude_and_remove_in_order() {
    let clock = |namespace: &str| runnable(namespace, "Clock");
    let page = user("using Acme.Lib;\n", "", "Clock");
    let with = |app: &str, extra: &[(&str, &str)]| {
        let mut files = vec![
            ("Lib/Lib.csproj", SDK.to_string()),
            ("Lib/Clock.cs", clock("Acme.Lib")),
            ("App/User.cs", page.clone()),
            ("App/App.csproj", app.to_string()),
        ];
        files.extend(
            extra
                .iter()
                .map(|(path, content)| (*path, content.to_string())),
        );
        let files = files
            .iter()
            .map(|(path, content)| (*path, content.as_str()))
            .collect::<Vec<_>>();
        index(&files)
    };
    let app = |items: &str| {
        format!(
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <ProjectReference Include=\"../Lib/Lib.csproj\" />\n{items}  </ItemGroup>\n</Project>\n"
        )
    };
    // The left-out `Acme.App.Clock` is compiled by a project App does not reference.
    let shared = [
        ("Shared/Shared.csproj", SDK),
        ("Shared/Skip/Clock.cs", "namespace Acme.App\n{\n    public class Clock\n    {\n        public void Run() { }\n    }\n}\n"),
        ("Shared/Keep.cs", "namespace Acme.Shared\n{\n    public class Keep { }\n}\n"),
    ];
    for items in [
        "    <Compile Include=\"..\\Shared\\**\\*.cs\" Exclude=\"..\\Shared\\Skip\\**\" />\n",
        "    <Compile Include=\"..\\Shared\\**\\*.cs\" />\n    <Compile Remove=\"..\\Shared\\Skip\\Clock.cs\" />\n",
    ] {
        let snapshot = with(&app(items), &shared);
        let all = edges(&snapshot);
        assert_eq!(
            sorted(to(&all, "Acme::")),
            sorted(user_edges("Acme::Lib::Clock", "proven")),
            "{items}: {all:#?}"
        );
    }
    // A `Remove` before the `Include` takes nothing out of it.
    let snapshot = with(
        &app("    <Compile Remove=\"..\\Shared\\Skip\\Clock.cs\" />\n    <Compile Include=\"..\\Shared\\**\\*.cs\" />\n"),
        &shared,
    );
    let all = edges(&snapshot);
    assert_eq!(
        sorted(to(&all, "Acme::")),
        sorted(user_edges("Acme::App::Clock", "proven")),
        "{all:#?}"
    );
    // `DefaultItemExcludes` leaves the generated file to no project.
    let snapshot = with(
        "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup>\n    <DefaultItemExcludes>$(DefaultItemExcludes);Generated/**</DefaultItemExcludes>\n  </PropertyGroup>\n  <ItemGroup>\n    <ProjectReference Include=\"../Lib/Lib.csproj\" />\n  </ItemGroup>\n</Project>\n",
        &[("App/Generated/Clock.cs", &clock("Acme.App"))],
    );
    let all = edges(&snapshot);
    assert_eq!(
        sorted(to(&all, "Acme::")),
        sorted(user_edges("Acme::Lib::Clock", "unproven")),
        "{all:#?}"
    );
    assert!(doubts(
        &snapshot,
        "Acme::App::User",
        "Acme::Lib::Clock",
        GraphEdgeType::UsesType
    )
    .contains("a type `Clock` in `Acme.App` is one the project model cannot place"));
    // A `Remove` spelling a property the index cannot expand may take the project's own
    // `Acme.App.Clock` out.
    let snapshot = with(
        &app("    <Compile Remove=\"$(GeneratedDir)**\" />\n"),
        &[("App/Generated/Clock.cs", &clock("Acme.App"))],
    );
    let all = edges(&snapshot);
    assert!(
        all.iter()
            .filter(|edge| edge.starts_with("Acme::App::User"))
            .all(|edge| edge.ends_with("unproven")),
        "{all:#?}"
    );
    assert!(doubts(
        &snapshot,
        "Acme::App::User",
        "Acme::App::Clock",
        GraphEdgeType::UsesType
    )
    .contains("a `Compile` item spelling a property the index could not expand"));
}

/// An `[assembly: InternalsVisibleTo]` under `#if` makes a friend in some build configurations
/// only, and the SDK writes an `<InternalsVisibleTo>` item as that attribute only while it
/// generates the assembly info: neither grants for certain.
#[test]
fn a_friend_a_build_configuration_decides_proves_nothing() {
    let internal = "namespace Acme.App\n{\n    internal class Entry\n    {\n        public void Run() { }\n    }\n}\n";
    let with = |core: &str, extra: &[(&str, &str)]| {
        let mut files = vec![
            ("Core/Core.csproj", core),
            ("Core/Entry.cs", internal),
            ("App/App.csproj", "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <ProjectReference Include=\"../Core/Core.csproj\" />\n  </ItemGroup>\n</Project>\n"),
        ];
        files.extend_from_slice(extra);
        let other = runnable("Acme.Other", "Entry");
        let page = user("using Acme.Other;\n", "", "Entry");
        files.push(("App/Other.cs", &other));
        files.push(("App/User.cs", &page));
        let snapshot = index(&files);
        sorted(to(&edges(&snapshot), "Acme::"))
    };
    let under_if = with(
        SDK,
        &[(
            "Core/Friends.cs",
            "#if DEBUG\n[assembly: System.Runtime.CompilerServices.InternalsVisibleTo(\"App\")]\n#endif\n",
        )],
    );
    assert_eq!(under_if, sorted(user_edges("Acme::App::Entry", "unproven")));
    let no_assembly_info = with(
        "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup>\n    <GenerateAssemblyInfo>false</GenerateAssemblyInfo>\n  </PropertyGroup>\n  <ItemGroup>\n    <InternalsVisibleTo Include=\"App\" />\n  </ItemGroup>\n</Project>\n",
        &[],
    );
    assert_eq!(
        no_assembly_info,
        sorted(user_edges("Acme::Other::Entry", "unproven"))
    );
    let no_attributes = with(
        "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup>\n    <GenerateInternalsVisibleToAttributes>false</GenerateInternalsVisibleToAttributes>\n  </PropertyGroup>\n  <ItemGroup>\n    <InternalsVisibleTo Include=\"App\" />\n  </ItemGroup>\n</Project>\n",
        &[],
    );
    assert_eq!(
        no_attributes,
        sorted(user_edges("Acme::Other::Entry", "unproven"))
    );
    let granted = with(
        "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <InternalsVisibleTo Include=\"App\" />\n  </ItemGroup>\n</Project>\n",
        &[],
    );
    assert_eq!(granted, sorted(user_edges("Acme::App::Entry", "proven")));
}

/// A `using` of a namespace the repository declares only in projects the file's project does
/// not reference opens what a package or assembly it references declares there: the name may
/// be one of those, before the enclosing namespace's members, and the directive is a possible
/// package dependency, not an unresolved one. A package may also declare types in a namespace
/// a project of the repository is named after.
#[test]
fn a_namespace_a_package_may_declare_leaves_the_answer_unproven() {
    let demo = "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <PackageReference Include=\"Acme.Json\" Version=\"2.0.0\" />\n  </ItemGroup>\n</Project>\n";
    let page = "namespace Acme.Samples\n{\n    using Acme.Json;\n\n    public class User\n    {\n        private Entry held;\n\n        public void Go(Entry entry)\n        {\n            entry.Run();\n        }\n    }\n}\n";
    let snapshot = index(&[
        ("src/Acme.Json/Acme.Json.csproj", SDK),
        ("src/Acme.Json/Writer.cs", &runnable("Acme.Json", "Writer")),
        ("samples/Demo/Demo.csproj", demo),
        ("samples/Demo/Entry.cs", &runnable("Acme", "Entry")),
        ("samples/Demo/User.cs", page),
    ]);
    let all = edges(&snapshot);
    assert_eq!(
        sorted(to(&all, "Acme::Entry")),
        vec![
            "Acme::Samples::User -> Acme::Entry UsesType unproven".to_string(),
            "Acme::Samples::User::Go -> Acme::Entry UsesType unproven".to_string(),
            "Acme::Samples::User::Go -> Acme::Entry::Run Calls unproven".to_string(),
        ],
        "{all:#?}"
    );
    assert!(doubts(
        &snapshot,
        "Acme::Samples::User",
        "Acme::Entry",
        GraphEdgeType::UsesType
    )
    .contains("opens a namespace the repository declares only in projects the file's project does not reference"));
    assert_eq!(
        packages(&snapshot, "samples/Demo/User.cs"),
        vec!["Acme.Json"]
    );
    // With no package, it is still declared only where the project cannot see it.
    let unpackaged = index(&[
        ("src/Acme.Json/Acme.Json.csproj", SDK),
        ("src/Acme.Json/Writer.cs", &runnable("Acme.Json", "Writer")),
        ("samples/Demo/Demo.csproj", SDK),
        ("samples/Demo/Entry.cs", &runnable("Acme", "Entry")),
        ("samples/Demo/User.cs", page),
    ]);
    assert!(packages(&unpackaged, "samples/Demo/User.cs").is_empty());

    let app = "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <ProjectReference Include=\"../Core/Acme.Core.csproj\" />\n    <ProjectReference Include=\"../Lib/Lib.csproj\" />\n    <PackageReference Include=\"Acme.Core.Extras\" Version=\"1.0.0\" />\n  </ItemGroup>\n</Project>\n";
    let page = "using Acme.Lib;\n\nnamespace Acme.Core.Web\n{\n    public class User\n    {\n        private Entry held;\n    }\n}\n";
    let snapshot = index(&[
        ("Core/Acme.Core.csproj", SDK),
        ("Core/Thing.cs", &runnable("Acme.Core", "Thing")),
        ("Lib/Lib.csproj", SDK),
        ("Lib/Entry.cs", &runnable("Acme.Lib", "Entry")),
        ("App/App.csproj", app),
        ("App/User.cs", page),
    ]);
    let all = edges(&snapshot);
    assert!(
        has(
            &all,
            "Acme::Core::Web::User -> Acme::Lib::Entry UsesType unproven"
        ),
        "{all:#?}"
    );
    assert!(doubts(
        &snapshot,
        "Acme::Core::Web::User",
        "Acme::Lib::Entry",
        GraphEdgeType::UsesType
    )
    .contains("a package may declare `Entry` in the enclosing namespace `Acme.Core`"));
}

/// A `Condition` on a `<Using>` item, an alias one or a `Remove`, decides whether it applies:
/// the doubt says so, and a guarded `Remove` takes nothing out for certain.
#[test]
fn a_using_item_a_condition_guards_is_doubted_as_such() {
    let with = |items: &str| {
        index(&[
            ("Lib/Lib.csproj", SDK),
            ("Lib/Entry.cs", &runnable("Acme.Lib", "Entry")),
            (
                "App/App.csproj",
                &format!(
                    "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <ProjectReference Include=\"../Lib/Lib.csproj\" />\n{items}  </ItemGroup>\n</Project>\n"
                ),
            ),
            ("App/User.cs", &user("", "", "Entry")),
        ])
    };
    let alias = with("    <Using Include=\"Acme.Lib.Entry\" Alias=\"Entry\" Condition=\"'$(Lean)' != 'true'\" />\n");
    assert_eq!(
        sorted(to(&edges(&alias), "Acme::")),
        sorted(user_edges("Acme::Lib::Entry", "unproven"))
    );
    let doubt = doubts(
        &alias,
        "Acme::App::User",
        "Acme::Lib::Entry",
        GraphEdgeType::UsesType,
    );
    assert!(
        doubt.contains("a `Condition` decides whether the `<Using>` item aliasing `Entry` applies"),
        "{doubt}"
    );
    assert!(!doubt.contains("#if"), "{doubt}");
    let removed = with("    <Using Include=\"Acme.Lib\" />\n    <Using Remove=\"Acme.Lib\" Condition=\"'$(Lean)' == 'true'\" />\n");
    assert_eq!(
        sorted(to(&edges(&removed), "Acme::")),
        sorted(user_edges("Acme::Lib::Entry", "unproven"))
    );
    let kept = with("    <Using Include=\"Acme.Lib\" />\n");
    assert_eq!(
        sorted(to(&edges(&kept), "Acme::")),
        sorted(user_edges("Acme::Lib::Entry", "proven"))
    );
    // The edge's message names the directive as written: alias and `global` included.
    let global = index(&[
        ("Lib/Lib.csproj", SDK),
        ("Lib/Entry.cs", &runnable("Acme.Lib", "Entry")),
        ("App/App.csproj", &project(&["../Lib/Lib.csproj"])),
        (
            "App/User.cs",
            &user("global using Entry = Acme.Lib.Entry;\n", "", "Entry"),
        ),
    ]);
    let message = global
        .analysis_facts
        .iter()
        .find(|fact| fact.edge_type == GraphEdgeType::Imports && fact.target == "Lib/Entry.cs")
        .map(|fact| fact.message.to_string())
        .unwrap_or_default();
    assert!(
        message.contains("through `global using Entry = Acme.Lib.Entry`"),
        "{message}"
    );
}

/// NuGet's restore graph holds the projects an aliased reference references, which the SDK
/// adds as plain references: their types are in the global namespace. A reference with
/// `ReferenceOutputAssembly="false"` is left out of that graph, so nothing flows through it.
#[test]
fn the_projects_an_aliased_reference_references_are_in_the_global_namespace() {
    let with = |metadata: &str| {
        index(&[
            ("Core/Core.csproj", SDK),
            ("Core/Entry.cs", &runnable("Acme.App", "Entry")),
            ("Old/Old.csproj", &project(&["../Core/Core.csproj"])),
            ("Old/Thing.cs", &runnable("Acme.Old", "Thing")),
            (
                "App/App.csproj",
                &format!(
                    "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <ProjectReference Include=\"../Old/Old.csproj\" {metadata} />\n  </ItemGroup>\n</Project>\n"
                ),
            ),
            ("App/Other.cs", &runnable("Acme.Other", "Entry")),
            ("App/User.cs", &user("using Acme.Other;\n", "", "Entry")),
        ])
    };
    assert_eq!(
        sorted(to(&edges(&with("Aliases=\"Legacy\"")), "Acme::")),
        sorted(user_edges("Acme::App::Entry", "proven"))
    );
    assert_eq!(
        sorted(to(
            &edges(&with("ReferenceOutputAssembly=\"false\"")),
            "Acme::"
        )),
        sorted(user_edges("Acme::Other::Entry", "proven"))
    );
}

/// `ImplicitUsings` a `Condition` sets decides whether the SDK's namespaces are opened.
#[test]
fn implicit_usings_a_condition_sets_prove_nothing() {
    let with = |property: &str| {
        index(&[
            ("Lib/Lib.csproj", SDK),
            (
                "Lib/Poly.cs",
                "namespace System.Threading.Tasks\n{\n    public class TaskPoly\n    {\n        public void Run() { }\n    }\n}\n",
            ),
            (
                "App/App.csproj",
                &format!(
                    "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup>\n    {property}\n  </PropertyGroup>\n  <ItemGroup>\n    <ProjectReference Include=\"../Lib/Lib.csproj\" />\n  </ItemGroup>\n</Project>\n"
                ),
            ),
            ("App/User.cs", &user("", "", "TaskPoly")),
        ])
    };
    let guarded =
        with("<ImplicitUsings Condition=\"'$(Modern)' == 'true'\">enable</ImplicitUsings>");
    let all = edges(&guarded);
    assert!(
        !to(&all, "System::Threading::Tasks::TaskPoly").is_empty()
            && to(&all, "System::Threading::Tasks::TaskPoly")
                .iter()
                .all(|edge| edge.ends_with("unproven")),
        "{all:#?}"
    );
    assert!(doubts(
        &guarded,
        "Acme::App::User",
        "System::Threading::Tasks::TaskPoly",
        GraphEdgeType::UsesType
    )
    .contains("a `Condition` decides whether the implicit usings bringing `TaskPoly` in apply"));
}

/// `class Bag : Bag<int>` has the members of the name its generic base declares besides its own:
/// a call site records no argument, so a call on a `Bag` proves neither (they are overloads).
#[test]
fn a_member_a_same_named_base_also_declares_proves_nothing() {
    let bags = "namespace Acme.Lib\n{\n    public abstract class Bag<T>\n    {\n        public T[] Items<TItem>() => null;\n\n        public void Run() { }\n    }\n\n    public abstract class Bag : Bag<int>\n    {\n        public int Items(int kind) => kind;\n\n        public void Close() { }\n    }\n}\n";
    let page = "using Acme.Lib;\n\nnamespace Acme.App\n{\n    public class User\n    {\n        public void Go(Bag bag)\n        {\n            bag.Items<int>();\n            bag.Close();\n        }\n    }\n}\n";
    let snapshot = index(&[
        ("Lib/Lib.csproj", SDK),
        ("Lib/Bag.cs", bags),
        ("App/App.csproj", &project(&["../Lib/Lib.csproj"])),
        ("App/User.cs", page),
    ]);
    let all = edges(&snapshot);
    assert!(
        !all.iter().any(
            |edge| edge.starts_with("Acme::App::User::Go -> Acme::Lib::Bag::Items ")
                && edge.ends_with(" proven")
        ),
        "{all:#?}"
    );
    // A member only the type itself declares is still its own.
    assert!(
        has(
            &all,
            "Acme::App::User::Go -> Acme::Lib::Bag::Close Calls proven"
        ),
        "{all:#?}"
    );
}

/// A constructor is not inherited: `new Sack()` calls the non-generic `Sack`'s own, whatever
/// the `Sack<T>` its base list names declares.
#[test]
fn a_constructor_a_same_named_base_also_declares_is_the_types_own() {
    let sacks = "namespace Acme.Lib\n{\n    public class Sack<T>\n    {\n        public Sack() { }\n    }\n\n    public class Sack : Sack<int>\n    {\n        public Sack() { }\n    }\n}\n";
    let page = "using Acme.Lib;\n\nnamespace Acme.App\n{\n    public class User\n    {\n        public void Go()\n        {\n            var sack = new Sack();\n        }\n    }\n}\n";
    let snapshot = index(&[
        ("Lib/Lib.csproj", SDK),
        ("Lib/Sack.cs", sacks),
        ("App/App.csproj", &project(&["../Lib/Lib.csproj"])),
        ("App/User.cs", page),
    ]);
    let all = edges(&snapshot);
    assert!(
        has(
            &all,
            "Acme::App::User::Go -> Acme::Lib::Sack::Sack Calls proven"
        ),
        "{all:#?}"
    );
}

/// The type a `using static` through an extern alias names is looked up only in the projects
/// referenced under that alias: one only a project in the global namespace declares is, for
/// the alias, a type from outside the repository.
#[test]
fn a_using_static_through_an_extern_alias_names_only_the_aliased_projects_types() {
    let app = "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <ProjectReference Include=\"../New/New.csproj\" />\n    <ProjectReference Include=\"../Old/Old.csproj\" Aliases=\"Legacy\" />\n  </ItemGroup>\n</Project>\n";
    let holder = "namespace Acme.Old\n{\n    public static class Holder\n    {\n        public class Entry\n        {\n            public void Run() { }\n        }\n    }\n}\n";
    let snapshot = index(&[
        ("New/New.csproj", SDK),
        ("New/Entry.cs", &runnable("Acme.New", "Entry")),
        ("New/Holder.cs", holder),
        ("Old/Old.csproj", SDK),
        ("Old/Other.cs", &runnable("Acme.Old", "Other")),
        ("App/App.csproj", app),
        (
            "App/User.cs",
            &user(
                "extern alias Legacy;\nusing Acme.New;\n",
                "    using static Legacy::Acme.Old.Holder;\n",
                "Entry",
            ),
        ),
    ]);
    let all = edges(&snapshot);
    assert_eq!(
        sorted(to(&all, "Acme::")),
        sorted(user_edges("Acme::New::Entry", "unproven")),
        "{all:#?}"
    );
    let doubt = doubts(
        &snapshot,
        "Acme::App::User",
        "Acme::New::Entry",
        GraphEdgeType::UsesType,
    );
    assert!(doubt.contains("from outside the repository"), "{doubt}");
}

/// A base list writes each base's type arguments in the type's header: in a file that names
/// `Row` and `Row<T>` both, each base is the type with its own number of type parameters.
#[test]
fn a_base_is_the_type_with_as_many_type_parameters_as_the_header_writes() {
    let rows = "namespace Acme.Lib\n{\n    public class Row\n    {\n    }\n\n    public class Row<T> : Row\n    {\n    }\n}\n";
    let page = "using Acme.Lib;\n\nnamespace Acme.App\n{\n    public class Plain : Row\n    {\n    }\n\n    public class Typed<T> : Row<T>\n    {\n    }\n}\n";
    let snapshot = index(&[
        ("Lib/Lib.csproj", SDK),
        ("Lib/Row.cs", rows),
        ("App/App.csproj", &project(&["../Lib/Lib.csproj"])),
        ("App/Shapes.cs", page),
    ]);
    let all = edges(&snapshot);
    for edge in [
        "Acme::App::Plain -> Acme::Lib::Row Extends proven",
        "Acme::App::Typed -> Acme::Lib::Row Extends proven",
        "Acme::Lib::Row -> Acme::Lib::Row Extends proven",
    ] {
        assert!(has(&all, edge), "{edge}: {all:#?}");
    }
    // Each to the type with its own number of type parameters, by the declaration's header.
    let headers = snapshot
        .symbols
        .iter()
        .map(|symbol| {
            (
                symbol.id.clone(),
                (
                    symbol.qualified_name.clone(),
                    symbol.signature.clone().unwrap_or_default(),
                ),
            )
        })
        .collect::<HashMap<_, _>>();
    let mut bases = snapshot
        .resolved_relationships
        .iter()
        .filter(|edge| edge.edge_type == GraphEdgeType::Extends)
        .filter_map(|edge| {
            let (from, _) = headers.get(&edge.from)?;
            let (_, header) = headers.get(&edge.to)?;
            Some(format!("{from} -> {header}"))
        })
        .collect::<Vec<_>>();
    bases.sort();
    assert_eq!(
        bases,
        vec![
            "Acme::App::Plain -> public class Row",
            "Acme::App::Typed -> public class Row<T> : Row",
            "Acme::Lib::Row -> public class Row",
        ],
        "{all:#?}"
    );
}

/// A `<Choose>` branch applies in some build configurations only: `<Otherwise>` carries no
/// `Condition`, yet applies only where no `<When>` does. What a property it sets decides, and an
/// item it holds, are conditional.
#[test]
fn what_a_choose_branch_sets_proves_nothing() {
    let choose = |when: &str, otherwise: &str, reference: &str| {
        format!(
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup>\n    <LibDir>Old</LibDir>\n  </PropertyGroup>\n  <Choose>\n    <When Condition=\"'$(Modern)' == 'true'\">\n{when}    </When>\n    <Otherwise>\n{otherwise}    </Otherwise>\n  </Choose>\n  <ItemGroup>\n{reference}  </ItemGroup>\n</Project>\n"
        )
    };
    let files = |app: &str| {
        index(&[
            ("Old/Old.csproj", SDK),
            ("Old/Entry.cs", &runnable("Acme.Lib", "Entry")),
            ("New/New.csproj", SDK),
            ("New/Entry.cs", &runnable("Acme.Lib", "Entry")),
            ("App/App.csproj", app),
            ("App/User.cs", &user("using Acme.Lib;\n", "", "Entry")),
        ])
    };
    // Nothing is proven; with one candidate, it is kept unproven. Two candidates the build
    // configuration chooses between give no edge.
    let unproven = |snapshot: &IndexSnapshot, what: &str, kept: bool| {
        let all = edges(snapshot);
        let found = to(&all, "Acme::Lib::Entry");
        assert_eq!(!found.is_empty(), kept, "{what}: {all:#?}");
        assert!(
            found.iter().all(|edge| edge.ends_with(" unproven")),
            "{what}: {all:#?}"
        );
        assert!(
            imports(snapshot, "App/User.cs")
                .iter()
                .all(|import| !import.contains(" proven")),
            "{what}: {:#?}",
            imports(snapshot, "App/User.cs")
        );
    };
    // A property `<Otherwise>` sets decides the referenced project.
    let property = files(&choose(
        "      <PropertyGroup>\n        <Unrelated>1</Unrelated>\n      </PropertyGroup>\n",
        "      <PropertyGroup>\n        <LibDir>New</LibDir>\n      </PropertyGroup>\n",
        "    <ProjectReference Include=\"../$(LibDir)/$(LibDir).csproj\" />\n",
    ));
    unproven(&property, "a property `<Otherwise>` sets", false);
    // A reference only `<Otherwise>` holds.
    let item = files(&choose(
        "",
        "      <ItemGroup>\n        <ProjectReference Include=\"../New/New.csproj\" />\n      </ItemGroup>\n",
        "",
    ));
    unproven(&item, "a reference only `<Otherwise>` holds", true);
    // And the same under `<When>`.
    let when = files(&choose(
        "      <ItemGroup>\n        <ProjectReference Include=\"../New/New.csproj\" />\n      </ItemGroup>\n",
        "",
        "",
    ));
    unproven(&when, "a reference only `<When>` holds", true);
}

/// C# skips an `internal` type a nearer `using` brings in when the file's project is no friend
/// of the one declaring it, and binds one further out. A friend declaration the index does not
/// read would make the nearer one the answer: the one further out is unproven, as it is for a
/// skip at namespace level. Beside another directive of the same level that answers, a friend
/// would only make the name ambiguous, and that answer stays proven.
#[test]
fn an_internal_type_a_nearer_directive_skips_leaves_an_answer_further_out_unproven() {
    let internal = "namespace Acme.Lib\n{\n    internal class Entry\n    {\n        public void Run() { }\n    }\n}\n";
    let nearer = index(&[
        ("Lib/Lib.csproj", SDK),
        ("Lib/Entry.cs", internal),
        ("App/App.csproj", &project(&["../Lib/Lib.csproj"])),
        ("App/Outer.cs", &runnable("Acme", "Entry")),
        ("App/User.cs", &user("", "    using Acme.Lib;\n", "Entry")),
    ]);
    let all = edges(&nearer);
    assert_eq!(
        sorted(to(&all, "Acme::Entry")),
        sorted(user_edges("Acme::Entry", "unproven")),
        "{all:#?}"
    );
    let doubt = doubts(
        &nearer,
        "Acme::App::User",
        "Acme::Entry",
        GraphEdgeType::UsesType,
    );
    assert!(
        doubt.contains("an `internal` `Entry` in `Acme.Lib` is skipped as inaccessible"),
        "{doubt}"
    );
    // A `using static` that brings in an `internal` nested type is the same.
    let holder = "namespace Acme.Lib\n{\n    public static class Holder\n    {\n        internal class Entry\n        {\n            public void Run() { }\n        }\n    }\n}\n";
    let nested = index(&[
        ("Lib/Lib.csproj", SDK),
        ("Lib/Holder.cs", holder),
        ("App/App.csproj", &project(&["../Lib/Lib.csproj"])),
        ("App/Outer.cs", &runnable("Acme", "Entry")),
        (
            "App/User.cs",
            &user("", "    using static Acme.Lib.Holder;\n", "Entry"),
        ),
    ]);
    let all = edges(&nested);
    assert_eq!(
        sorted(to(&all, "Acme::Entry")),
        sorted(user_edges("Acme::Entry", "unproven")),
        "{all:#?}"
    );
    // Beside another directive of the level that answers.
    let level = index(&[
        ("Lib/Lib.csproj", SDK),
        ("Lib/Entry.cs", internal),
        ("Other/Other.csproj", SDK),
        ("Other/Entry.cs", &runnable("Acme.Other", "Entry")),
        (
            "App/App.csproj",
            &project(&["../Lib/Lib.csproj", "../Other/Other.csproj"]),
        ),
        (
            "App/User.cs",
            &user("using Acme.Lib;\nusing Acme.Other;\n", "", "Entry"),
        ),
    ]);
    let all = edges(&level);
    assert_eq!(
        sorted(to(&all, "Acme::")),
        sorted(user_edges("Acme::Other::Entry", "proven")),
        "{all:#?}"
    );
}

/// A file that writes `Entry` and `Entry<int>`, which name different types, records only that
/// it writes both: each use is one of the two, and neither is proven.
#[test]
fn a_name_written_with_two_numbers_of_type_arguments_keeps_both_types_unproven() {
    let generic = "namespace Acme.Gen\n{\n    public class Entry<T>\n    {\n        public void Run() { }\n    }\n}\n";
    let page = "using Acme.Lib;\nusing Acme.Gen;\n\nnamespace Acme.App\n{\n    public class User\n    {\n        public void Go(Entry a, Entry<int> b)\n        {\n            a.Run();\n            b.Run();\n        }\n    }\n}\n";
    let snapshot = index(&[
        ("Lib/Lib.csproj", SDK),
        ("Lib/Entry.cs", &runnable("Acme.Lib", "Entry")),
        ("Gen/Gen.csproj", SDK),
        ("Gen/Entry.cs", generic),
        (
            "App/App.csproj",
            &project(&["../Lib/Lib.csproj", "../Gen/Gen.csproj"]),
        ),
        ("App/User.cs", page),
    ]);
    let all = edges(&snapshot);
    for edge in [
        "Acme::App::User::Go -> Acme::Lib::Entry UsesType unproven",
        "Acme::App::User::Go -> Acme::Gen::Entry UsesType unproven",
        "Acme::App::User::Go -> Acme::Lib::Entry::Run Calls unproven",
        "Acme::App::User::Go -> Acme::Gen::Entry::Run Calls unproven",
    ] {
        assert!(has(&all, edge), "{edge}: {all:#?}");
    }
    assert!(
        !all.iter()
            .any(|edge| edge.contains("::Entry") && edge.ends_with(" proven")),
        "{all:#?}"
    );
    let doubt = doubts(
        &snapshot,
        "Acme::App::User::Go",
        "Acme::Gen::Entry",
        GraphEdgeType::UsesType,
    );
    assert!(
        doubt.contains("the file writes `Entry` with different numbers of type arguments"),
        "{doubt}"
    );
}

/// A dotted name's first name is looked up as a simple one is, with the project model: a
/// `global using` alias of another file of the project names it, a `using` in a namespace block
/// only inside that block, and a namespace only a project the file's does not reference
/// declares reaches nothing.
#[test]
fn a_dotted_name_is_looked_up_with_the_project_model() {
    let snapshot = index(&[
        ("Lib/Lib.csproj", SDK),
        ("Lib/Entry.cs", &runnable("Acme.Lib", "Entry")),
        ("Hidden/Hidden.csproj", SDK),
        ("Hidden/Entry.cs", &runnable("Vendor.Store", "Entry")),
        ("App/App.csproj", &project(&["../Lib/Lib.csproj"])),
        ("App/Usings.cs", "global using Store = Acme.Lib;\n"),
        ("App/User.cs", &user("", "", "Store.Entry")),
        (
            "App/Other.cs",
            "namespace Acme.App\n{\n    namespace Inner\n    {\n        using Kept = Acme.Lib;\n\n        public class Inside\n        {\n            public void Go(Kept.Entry entry) { entry.Run(); }\n        }\n    }\n\n    public class Outside\n    {\n        public void Go(Kept.Entry entry) { entry.Run(); }\n    }\n\n    public class Far\n    {\n        public void Go(Vendor.Store.Entry entry) { entry.Run(); }\n    }\n}\n",
        ),
    ]);
    let all = edges(&snapshot);
    for edge in user_edges("Acme::Lib::Entry", "proven") {
        assert!(has(&all, &edge), "{edge}: {all:#?}");
    }
    assert!(
        has(
            &all,
            "Acme::App::Inner::Inside::Go -> Acme::Lib::Entry::Run Calls proven"
        ),
        "{all:#?}"
    );
    for from in ["Acme::App::Outside::Go", "Acme::App::Far::Go"] {
        assert!(
            !all.iter()
                .any(|edge| edge.starts_with(&format!("{from} -> "))),
            "{from}: {all:#?}"
        );
    }
}

/// A nested type of the name a base declares comes before the enclosing namespaces; where a
/// base outside the repository may declare one, a type found further out is unproven, and a
/// type parameter of the name is no type at all.
#[test]
fn what_a_base_or_a_type_parameter_may_name_comes_before_the_namespaces() {
    let base = "namespace Acme.Model\n{\n    public class Base\n    {\n        public class Entry\n        {\n            public void Run() { }\n        }\n    }\n}\n";
    let users = "using Acme.Model;\n\nnamespace Acme.App\n{\n    public class Inherits : Base\n    {\n        public void Go(Entry entry) { entry.Run(); }\n    }\n\n    public class Outer : Vendor.Remote\n    {\n        public void Go(Entry entry) { entry.Run(); }\n    }\n\n    public class Holder<Entry>\n    {\n        public void Go(Entry entry) { }\n    }\n}\n";
    let snapshot = index(&[
        ("App/App.csproj", SDK),
        ("App/Base.cs", base),
        ("App/Entry.cs", &runnable("Acme.App", "Entry")),
        ("App/Users.cs", users),
    ]);
    let all = edges(&snapshot);
    assert!(
        has(
            &all,
            "Acme::App::Inherits::Go -> Acme::Model::Base::Entry::Run Calls proven"
        ),
        "{all:#?}"
    );
    assert!(
        has(
            &all,
            "Acme::App::Outer::Go -> Acme::App::Entry::Run Calls unproven"
        ),
        "{all:#?}"
    );
    assert!(doubts(
        &snapshot,
        "Acme::App::Outer::Go",
        "Acme::App::Entry",
        GraphEdgeType::UsesType
    )
    .contains("a base of `Outer` outside the repository, or one the lookup cannot settle, may declare a nested `Entry`"));
    assert!(
        !all.iter()
            .any(|edge| edge.starts_with("Acme::App::Holder::Go -> ")),
        "{all:#?}"
    );
}

/// The nested types a type inherits are those of the one type its base list names, walked by
/// symbol (#681): not those of a type of another arity (`Base` for `Base<int>`), nor those of
/// a same-named type of a project the file's project does not reference.
#[test]
fn a_nested_type_is_inherited_only_from_the_type_the_base_list_names() {
    let user = |base: &str| {
        format!(
            "using Acme.Core;\nusing Acme.Lib;\n\nnamespace Acme.App\n{{\n    public class User : {base}\n    {{\n        public void Go(Entry e) {{ e.Run(); }}\n    }}\n}}\n"
        )
    };
    let nesting = "namespace Acme.Core\n{\n    public class Base\n    {\n        public class Entry\n        {\n            public void Run() { }\n        }\n    }\n}\n";
    let app = project(&["../Lib/Lib.csproj", "../Core/Core.csproj"]);
    let lib = runnable("Acme.Lib", "Entry");
    let generic_user = user("Base<int>");
    let arity = index(&[
        ("App/App.csproj", &app),
        ("App/User.cs", &generic_user),
        ("Core/Core.csproj", SDK),
        (
            "Core/Base.cs",
            &format!("{nesting}\nnamespace Acme.Core\n{{\n    public class Base<T>\n    {{\n    }}\n}}\n"),
        ),
        ("Lib/Lib.csproj", SDK),
        ("Lib/Entry.cs", &lib),
    ]);
    let all = edges(&arity);
    assert!(
        has(
            &all,
            "Acme::App::User::Go -> Acme::Lib::Entry::Run Calls proven"
        ),
        "{all:#?}"
    );
    assert!(to(&all, "Acme::Core::Base::Entry").is_empty(), "{all:#?}");

    let plain_user = user("Base");
    let unreferenced = index(&[
        ("App/App.csproj", &app),
        ("App/User.cs", &plain_user),
        ("Core/Core.csproj", SDK),
        (
            "Core/Base.cs",
            "namespace Acme.Core\n{\n    public class Base\n    {\n    }\n}\n",
        ),
        ("Other/Other.csproj", SDK),
        ("Other/Base.cs", nesting),
        ("Lib/Lib.csproj", SDK),
        ("Lib/Entry.cs", &lib),
    ]);
    let all = edges(&unreferenced);
    assert!(
        has(
            &all,
            "Acme::App::User::Go -> Acme::Lib::Entry::Run Calls proven"
        ),
        "{all:#?}"
    );
    assert!(to(&all, "Acme::Core::Base::Entry").is_empty(), "{all:#?}");
}

/// A name is looked up in the type declaration it is written in, not every type of its
/// qualified name: inside `Holder<T>`, neither what `Holder` inherits nor what it nests is in
/// scope, whichever of the two the file declares first (#681).
#[test]
fn a_name_is_looked_up_in_the_declaration_it_is_written_in() {
    let base = "namespace Acme.Core\n{\n    public class Base\n    {\n        public class Entry\n        {\n            public void Run() { }\n        }\n    }\n}\n";
    let derived = "    public class Holder : Base\n    {\n    }\n";
    let nesting = "    public class Holder\n    {\n        public class Entry\n        {\n            public void Run() { }\n        }\n    }\n";
    let generic =
        "    public class Holder<T>\n    {\n        public void Go(Entry e) { e.Run(); }\n    }\n";
    let app = project(&["../Lib/Lib.csproj", "../Core/Core.csproj"]);
    let lib = runnable("Acme.Lib", "Entry");
    for (first, second) in [
        (derived, generic),
        (generic, derived),
        (nesting, generic),
        (generic, nesting),
    ] {
        let holder = format!(
            "using Acme.Core;\nusing Acme.Lib;\n\nnamespace Acme.App\n{{\n{first}\n{second}}}\n"
        );
        let snapshot = index(&[
            ("App/App.csproj", &app),
            ("App/Holder.cs", &holder),
            ("Core/Core.csproj", SDK),
            ("Core/Base.cs", base),
            ("Lib/Lib.csproj", SDK),
            ("Lib/Entry.cs", &lib),
        ]);
        let all = edges(&snapshot);
        assert!(
            has(
                &all,
                "Acme::App::Holder::Go -> Acme::Lib::Entry::Run Calls proven"
            ),
            "{holder}\n{all:#?}"
        );
        assert!(
            to(&all, "Acme::Core::Base::Entry").is_empty()
                && to(&all, "Acme::App::Holder::Entry").is_empty(),
            "{holder}\n{all:#?}"
        );
    }
}

/// A nested type a base declares with another number of type parameters is not the one a
/// name without type arguments names: the answer found further out stays unproven, as a base
/// further up may declare one it would name.
#[test]
fn a_nested_type_of_another_arity_in_a_base_is_not_taken() {
    let base = "namespace Acme.Core\n{\n    public class Base\n    {\n        public class Entry<T>\n        {\n            public void Run() { }\n        }\n    }\n}\n";
    let user = "using Acme.Core;\nusing Acme.Lib;\n\nnamespace Acme.App\n{\n    public class User : Base\n    {\n        public void Go(Entry e) { e.Run(); }\n    }\n}\n";
    let app = project(&["../Lib/Lib.csproj", "../Core/Core.csproj"]);
    let lib = runnable("Acme.Lib", "Entry");
    let snapshot = index(&[
        ("App/App.csproj", &app),
        ("App/User.cs", user),
        ("Core/Core.csproj", SDK),
        ("Core/Base.cs", base),
        ("Lib/Lib.csproj", SDK),
        ("Lib/Entry.cs", &lib),
    ]);
    let all = edges(&snapshot);
    assert!(to(&all, "Acme::Core::Base::Entry").is_empty(), "{all:#?}");
    assert!(
        has(
            &all,
            "Acme::App::User::Go -> Acme::Lib::Entry::Run Calls unproven"
        ),
        "{all:#?}"
    );
    assert!(doubts(
        &snapshot,
        "Acme::App::User::Go",
        "Acme::Lib::Entry",
        GraphEdgeType::UsesType
    )
    .contains("a base of `User` declares a nested `Entry` the lookup does not take"));
}

/// A base the lookup cannot settle (here an `internal` one a friend attribute under `#if` may
/// let the file's project name) is not read through for the nested types it declares: what is
/// found further out stays unproven, and nothing the base nests is proven.
#[test]
fn a_base_the_lookup_cannot_settle_is_not_read_through() {
    let base = "namespace Acme.Core\n{\n    internal class Base\n    {\n        public class Entry\n        {\n            public void Run() { }\n        }\n    }\n}\n";
    let user = "using Acme.Core;\nusing Acme.Lib;\n\nnamespace Acme.App\n{\n    internal class User : Base\n    {\n        public void Go(Entry e) { e.Run(); }\n    }\n}\n";
    let app = project(&["../Lib/Lib.csproj", "../Core/Core.csproj"]);
    let lib = runnable("Acme.Lib", "Entry");
    let snapshot = index(&[
        ("App/App.csproj", &app),
        ("App/User.cs", user),
        ("Core/Core.csproj", SDK),
        ("Core/Base.cs", base),
        (
            "Core/Friends.cs",
            "#if DEBUG\n[assembly: System.Runtime.CompilerServices.InternalsVisibleTo(\"App\")]\n#endif\n",
        ),
        ("Lib/Lib.csproj", SDK),
        ("Lib/Entry.cs", &lib),
    ]);
    let all = edges(&snapshot);
    assert!(
        !all.iter()
            .any(|edge| edge.contains("-> Acme::Core::Base::Entry") && edge.ends_with(" proven")),
        "{all:#?}"
    );
    assert!(
        has(
            &all,
            "Acme::App::User::Go -> Acme::Lib::Entry::Run Calls unproven"
        ),
        "{all:#?}"
    );
    assert!(doubts(
        &snapshot,
        "Acme::App::User::Go",
        "Acme::Lib::Entry",
        GraphEdgeType::UsesType
    )
    .contains("or one the lookup cannot settle, may declare a nested `Entry`"));
}

/// Where a base the lookup cannot read sits as near as the base that nests the name (two
/// bases of an interface), the nested type found may not be the one C# finds: it is unproven.
#[test]
fn a_nested_type_beside_a_base_the_lookup_cannot_read_is_unproven() {
    let types = "namespace Acme.App\n{\n    public interface IBase\n    {\n        public class Entry\n        {\n            public void Run() { }\n        }\n    }\n\n    public interface IUser : IBase, Vendor.IRemote\n    {\n        void Go(Entry e);\n    }\n}\n";
    let snapshot = index(&[("App/App.csproj", SDK), ("App/Types.cs", types)]);
    let all = edges(&snapshot);
    assert!(
        has(
            &all,
            "Acme::App::IUser::Go -> Acme::App::IBase::Entry UsesType unproven"
        ),
        "{all:#?}"
    );
    assert!(doubts(
        &snapshot,
        "Acme::App::IUser::Go",
        "Acme::App::IBase::Entry",
        GraphEdgeType::UsesType
    )
    .contains("a base of `IUser` the lookup cannot read may declare a nearer nested `Entry`"));
}

/// A base written inside a type with a base list may be a nested type that base declares,
/// which C# reads before the enclosing namespaces' directives: `Inner : Entry` inside
/// `Outer : Base` extends `Base.Entry`, not the `Entry` a `using` brings in.
#[test]
fn a_base_written_inside_a_type_with_bases_may_be_a_nested_type_of_its_base() {
    let base = "namespace Acme.Core\n{\n    public class Base\n    {\n        public class Entry\n        {\n        }\n    }\n}\n";
    let outer = "using Acme.Core;\nusing Acme.Lib;\n\nnamespace Acme.App\n{\n    public class Outer : Base\n    {\n        public class Inner : Entry\n        {\n        }\n    }\n}\n";
    let app = project(&["../Lib/Lib.csproj", "../Core/Core.csproj"]);
    let snapshot = index(&[
        ("App/App.csproj", &app),
        ("App/Outer.cs", outer),
        ("Core/Core.csproj", SDK),
        ("Core/Base.cs", base),
        ("Lib/Lib.csproj", SDK),
        ("Lib/Entry.cs", &runnable("Acme.Lib", "Entry")),
    ]);
    let all = edges(&snapshot);
    assert!(
        has(
            &all,
            "Acme::App::Outer::Inner -> Acme::Core::Base::Entry Extends proven"
        ),
        "{all:#?}"
    );
    assert!(to(&all, "Acme::Lib::Entry").is_empty(), "{all:#?}");
}

/// A qualified name reaches a nested type with the access the nested type declares: an
/// `internal` one a friend under `#if` may open is unproven.
#[test]
fn a_qualified_name_reaches_a_nested_type_only_with_its_access() {
    let outer = "namespace Acme.Core\n{\n    public class Outer\n    {\n        internal class Inner\n        {\n            public void Run() { }\n        }\n    }\n}\n";
    let user = "namespace Acme.App\n{\n    public class User\n    {\n        public void Go(Acme.Core.Outer.Inner e) { e.Run(); }\n    }\n}\n";
    let snapshot = index(&[
        ("App/App.csproj", &project(&["../Core/Core.csproj"])),
        ("App/User.cs", user),
        ("Core/Core.csproj", SDK),
        ("Core/Outer.cs", outer),
        (
            "Core/Friends.cs",
            "#if DEBUG\n[assembly: System.Runtime.CompilerServices.InternalsVisibleTo(\"App\")]\n#endif\n",
        ),
    ]);
    let all = edges(&snapshot);
    assert!(
        has(
            &all,
            "Acme::App::User::Go -> Acme::Core::Outer::Inner UsesType unproven"
        ),
        "{all:#?}"
    );
    assert!(
        !all.iter()
            .any(|edge| edge.contains("-> Acme::Core::Outer::Inner") && edge.ends_with(" proven")),
        "{all:#?}"
    );
}

/// `Legacy::Entry` names a type of the assemblies referenced under the extern alias `Legacy`,
/// never a type of a namespace `Legacy` the repository declares.
#[test]
fn an_extern_alias_qualified_name_is_not_a_namespace_of_the_repository() {
    let app = "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <ProjectReference Include=\"../New/New.csproj\" />\n    <ProjectReference Include=\"../Old/Old.csproj\" Aliases=\"Legacy\" />\n  </ItemGroup>\n</Project>\n";
    let user = "extern alias Legacy;\n\nnamespace Acme.App\n{\n    public class User\n    {\n        public void Go(Legacy::Entry e) { e.Run(); }\n    }\n}\n";
    let snapshot = index(&[
        ("App/App.csproj", app),
        ("App/User.cs", user),
        ("New/New.csproj", SDK),
        ("New/Entry.cs", &runnable("Legacy", "Entry")),
        ("Old/Old.csproj", SDK),
        (
            "Old/Entry.cs",
            "public class Entry\n{\n    public void Run() { }\n}\n",
        ),
    ]);
    let all = edges(&snapshot);
    assert!(to(&all, "Legacy::Entry").is_empty(), "{all:#?}");
}
