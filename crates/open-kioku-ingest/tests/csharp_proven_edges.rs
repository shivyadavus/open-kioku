//! A proven C# edge is one C# itself would bind. Each test writes a small repository whose code
//! compiles, and checks that no edge is proven to a declaration C# would not choose; where the
//! repository cannot show which declaration C# chooses, the edge is left unproven.

use open_kioku_config::OkConfig;
use open_kioku_core::{relationship_authority, GraphEdgeType, RelationshipAuthority};
use open_kioku_ingest::Indexer;
use std::collections::HashMap;

/// Every resolved relationship of the repository the files make, as `from -> to EDGE proven` or
/// `.. unproven`, by qualified name, sorted and without duplicates.
fn edges(files: &[(&str, &str)]) -> Vec<String> {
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
    let snapshot = Indexer::default().index_repo(dir.path(), &config).unwrap();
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

/// The proven edges among `edges` whose source starts with `from`.
fn proven_from(edges: &[String], from: &str) -> Vec<String> {
    edges
        .iter()
        .filter(|edge| edge.starts_with(from) && edge.ends_with(" proven"))
        .cloned()
        .collect()
}

/// A qualified type name names the type its qualifier leads to, not whichever type of its last
/// name is nearest. C# resolves `N.I` by resolving `N` first, then `I` as a member of what `N`
/// names (C# spec, "Namespace and type names"); `global::` starts at the global namespace. A
/// qualifier that names nothing in the repository leads outside it, and proves nothing.
#[test]
fn a_qualified_type_name_is_not_read_as_its_last_name() {
    let all = edges(&[
        (
            "src/Diagnostics.cs",
            "namespace Acme.Diagnostics\n{\n    public interface ILogger\n    {\n        void Log(string message);\n    }\n\n    public class Logger : ILogger\n    {\n        public Logger() { }\n        public void Log(string message) { }\n    }\n\n    public class Sink\n    {\n        public void Flush() { }\n    }\n}\n",
        ),
        (
            "src/Worker.cs",
            "using Acme.Diagnostics;\n\nnamespace Acme.Jobs;\n\npublic class Worker\n{\n    private readonly Vendor.Logging.ILogger log;\n\n    public void Run(Vendor.Logging.ILogger other, Diagnostics.ILogger near, global::Acme.Diagnostics.ILogger full)\n    {\n        other.Log(\"a\");\n        near.Log(\"b\");\n        full.Log(\"c\");\n        var made = new Vendor.Logging.Logger();\n        made.Log(\"d\");\n    }\n}\n\npublic class Job : Vendor.Logging.Sink\n{\n}\n",
        ),
        (
            "src/Aliases.cs",
            "using Log = Vendor.Logging;\nusing Diag = Acme.Diagnostics;\n\nnamespace Acme.Tasks;\n\npublic class Chore\n{\n    public void Run(Log.ILogger outside, Diag.ILogger inside)\n    {\n        outside.Log(\"a\");\n        inside.Log(\"b\");\n    }\n}\n",
        ),
    ]);
    assert_eq!(
        proven_from(&all, "Acme::Jobs"),
        vec![
            // `Diagnostics` is `Acme.Diagnostics`, found from `Acme.Jobs` in the enclosing
            // namespace `Acme`; `global::Acme.Diagnostics` names it outright.
            "Acme::Jobs::Worker::Run -> Acme::Diagnostics::ILogger UsesType proven",
            "Acme::Jobs::Worker::Run -> Acme::Diagnostics::ILogger::Log Calls proven",
        ],
        "{all:#?}"
    );
    // A `using` alias qualifies a name with the namespace it stands for.
    assert_eq!(
        proven_from(&all, "Acme::Tasks"),
        vec![
            "Acme::Tasks::Chore::Run -> Acme::Diagnostics::ILogger UsesType proven",
            "Acme::Tasks::Chore::Run -> Acme::Diagnostics::ILogger::Log Calls proven",
        ],
        "{all:#?}"
    );
}

/// A type's nested types are members it passes to the types deriving from it, so a simple name
/// inside a derived type reaches a nested type of its base before any type of an enclosing
/// namespace (C# spec, "Namespace and type names": member lookup of the name in each enclosing
/// type, which includes inherited members). A base outside the repository may declare a nested
/// type of the name, so a name looked up inside a type deriving from one proves nothing.
#[test]
fn a_nested_type_of_a_base_type_comes_before_the_namespace() {
    let all = edges(&[(
        "src/Book.cs",
        "namespace Acme;\n\npublic class Entry\n{\n    public void Post() { }\n}\n\npublic class Book\n{\n    public class Entry\n    {\n        public void Post() { }\n    }\n}\n\npublic class Ledger : Book\n{\n    public void Run(Entry entry) { entry.Post(); }\n}\n\npublic class Page : Vendor.Web.Controller\n{\n    public void Run(Entry entry) { entry.Post(); }\n}\n\npublic class Shelf\n{\n    private class Entry\n    {\n        public void Post() { }\n    }\n}\n\npublic class Rack : Shelf\n{\n    public void Run(Entry entry) { entry.Post(); }\n}\n",
    )]);
    assert_eq!(
        proven_from(&all, "Acme::Ledger::Run"),
        vec![
            "Acme::Ledger::Run -> Acme::Book::Entry UsesType proven",
            "Acme::Ledger::Run -> Acme::Book::Entry::Post Calls proven",
        ],
        "{all:#?}"
    );
    assert_eq!(
        proven_from(&all, "Acme::Page::Run"),
        Vec::<String>::new(),
        "{all:#?}"
    );
    // A `private` nested type is not inherited: `Entry` in `Rack` is the namespace's.
    assert_eq!(
        proven_from(&all, "Acme::Rack::Run"),
        vec![
            "Acme::Rack::Run -> Acme::Entry UsesType proven",
            "Acme::Rack::Run -> Acme::Entry::Post Calls proven",
        ],
        "{all:#?}"
    );
}

/// A variable whose type the parser does not read still hides a field of its name: `item` in
/// `foreach (var item in ..)`, `o is Draft item`, `catch (.. item)`, `out var item`, a lambda's
/// `item =>`, a `case Draft item:` and a parameter of a predefined type are all locals, and a call
/// through one is never a call through the field (C# spec, "Simple names": the nearest local
/// variable, parameter or member of the name decides).
#[test]
fn a_variable_without_a_read_type_hides_the_field_of_its_name() {
    let all = edges(&[(
        "src/Desk.cs",
        "using System;\nusing System.Collections.Generic;\nusing System.Linq;\n\nnamespace Acme;\n\npublic class Store\n{\n    public void Save() { }\n    public bool Ready() => true;\n    public void Trim() { }\n}\n\npublic class Draft\n{\n    public void Save() { }\n    public bool Ready() => true;\n}\n\npublic class DraftError : Exception\n{\n}\n\npublic class Maker\n{\n    public void Make(out Draft draft) { draft = new Draft(); }\n}\n\npublic class Desk\n{\n    private Store item = new Store();\n\n    public void Own() { item.Save(); }\n\n    public void Loop(List<Draft> drafts)\n    {\n        foreach (var item in drafts) { item.Save(); }\n    }\n\n    public void Pattern(object o)\n    {\n        if (o is Draft item) { item.Save(); }\n    }\n\n    public void Catch()\n    {\n        try { } catch (DraftError item) { item.Ready(); }\n    }\n\n    public void Out(Maker maker)\n    {\n        maker.Make(out var item);\n        item.Save();\n    }\n\n    public void Lambda(List<Draft> drafts)\n    {\n        drafts.ForEach(item => item.Save());\n    }\n\n    public void Switch(object o)\n    {\n        switch (o)\n        {\n            case Draft item:\n                item.Save();\n                break;\n        }\n    }\n\n    public bool Query(List<Draft> drafts) => (from item in drafts where item.Ready() select item).Any();\n\n    public void Text(string item) { item.Trim(); }\n}\n",
    )]);
    let into_store = all
        .iter()
        .filter(|edge| edge.contains("-> Acme::Store::") && edge.ends_with(" proven"))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        into_store,
        vec!["Acme::Desk::Own -> Acme::Store::Save Calls proven"],
        "{all:#?}"
    );
}

/// The syntax of a base list does not say which entry is a class; the declaration it names does.
/// A class extends the class it names and implements the interfaces; an interface extends its
/// base interfaces; a struct implements them (C# spec, "Base classes" and "Interface
/// implementations"). A name's spelling, `IOBuffer` or `Ledger`, says nothing.
#[test]
fn a_base_list_entry_extends_or_implements_by_what_it_names() {
    let all = edges(&[(
        "src/Types.cs",
        "namespace Acme;\n\npublic class IOBuffer { }\n\npublic interface Ledger { }\n\npublic interface IAudited : Ledger { }\n\npublic class Reader : IOBuffer, Ledger { }\n\npublic struct Point : Ledger { }\n",
    )]);
    let bases = all
        .iter()
        .filter(|edge| edge.contains(" Extends ") || edge.contains(" Implements "))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        bases,
        vec![
            "Acme::IAudited -> Acme::Ledger Extends proven",
            "Acme::Point -> Acme::Ledger Implements proven",
            "Acme::Reader -> Acme::IOBuffer Extends proven",
            "Acme::Reader -> Acme::Ledger Implements proven",
        ],
        "{all:#?}"
    );
}

/// A method hides a base method of its name only when it has the same signature (C# spec,
/// "Hiding through inheritance"; an override replaces only the method it overrides), and
/// overload resolution picks among every applicable method of the name the most derived type
/// declares (C# spec, "Method invocations"). With no argument read, a call to a name a base
/// declares with another signature may bind the base's: it is not proven to the derived one.
#[test]
fn a_method_hides_only_the_base_method_of_its_own_signature() {
    let all = edges(&[(
        "src/Sinks.cs",
        "namespace Acme;\n\npublic class Sink\n{\n    public virtual void Write(char c) { }\n    public virtual void Write(string s) { }\n    public void Put(string s) { }\n    public virtual void Flush(int level) { }\n}\n\npublic class Echo : Sink\n{\n    public override void Write(char c) { }\n    public override void Flush(int level) { }\n    public new void Put(int n) { }\n\n    public void Run()\n    {\n        Write(\"abc\");\n        this.Put(\"abc\");\n        Flush(1);\n    }\n}\n\npublic class Caller\n{\n    public void Go(Echo echo)\n    {\n        echo.Write(\"abc\");\n        echo.Flush(2);\n    }\n}\n",
    )]);
    let calls = all
        .iter()
        .filter(|edge| edge.contains(" Calls proven"))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        calls,
        vec![
            "Acme::Caller::Go -> Acme::Echo::Flush Calls proven",
            "Acme::Echo::Run -> Acme::Echo::Flush Calls proven",
        ],
        "{all:#?}"
    );
}

/// The parts of a partial type are one type: a method another part declares is an overload
/// beside the part's own (C# spec, "Partial types"), so a call to the name is not proven to the
/// caller's part. A type deriving from a partial type keeps its proven calls: its base is one
/// type of the repository. Declarations of one qualified name that are not `partial` are not
/// parts of one type, so they cost the call nothing.
#[test]
fn a_method_another_part_of_a_partial_type_overloads_is_unproven() {
    let all = edges(&[
        (
            "src/Parts.cs",
        "namespace Acme;\n\npublic partial class Tally\n{\n    public void Add(int n) { }\n    public void Run() => Add(\"x\");\n}\n\npublic partial class Tally\n{\n    public void Add(string label) { }\n}\n\npublic partial class Frame\n{\n}\n\npublic partial class Frame\n{\n    public void Draw() { }\n}\n\npublic class Panel : Frame\n{\n    public void Paint() { }\n    public void Run() => Paint();\n}\n",
        ),
        // Two test projects each declare their own `Acme.Support.Some`. Neither says `partial`,
        // so each is another type, and a call inside one binds its own `Make`.
        (
            "tests/One/Some.cs",
            "namespace Acme.Support;\n\nstatic class Some\n{\n    public static int Make(int n) => n;\n    public static int Twice() => Make(2);\n}\n",
        ),
        (
            "tests/Two/Some.cs",
            "namespace Acme.Support;\n\nstatic class Some\n{\n    public static int Make(string s) => 0;\n}\n",
        ),
    ]);
    let calls = all
        .iter()
        .filter(|edge| edge.contains(" Calls proven"))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        calls,
        vec![
            "Acme::Panel::Run -> Acme::Panel::Paint Calls proven",
            "Acme::Support::Some::Twice -> Acme::Support::Some::Make Calls proven",
        ],
        "{all:#?}"
    );
}

/// A base class outside the repository may declare an overload of a member's name that C#
/// prefers, and `System.Object` declares `Equals`, `GetHashCode`, `ToString` and `GetType` for
/// every class: a member of such a name is not proven. An interface adds nothing to a class's
/// member lookup (C# spec, "Member lookup"), so implementing one outside the repository costs no
/// proof.
#[test]
fn a_member_a_base_class_outside_the_repository_may_overload_is_unproven() {
    let all = edges(&[(
        "src/Writers.cs",
        "namespace Acme;\n\npublic class Journal : Vendor.IO.Writer\n{\n    public void Write(char value) { }\n    public void Run() => Write(\"abc\");\n}\n\npublic class Handle : System.IDisposable\n{\n    public void Dispose() { }\n    public void Close() => Dispose();\n}\n\npublic class Money\n{\n    public bool Equals(Money other) => true;\n    public bool Same(Money other) => Equals(other);\n}\n\npublic class Reader\n{\n    public void Go(Journal journal, Handle handle)\n    {\n        journal.Write('a');\n        handle.Dispose();\n    }\n}\n",
    )]);
    let calls = all
        .iter()
        .filter(|edge| edge.contains(" Calls proven"))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        calls,
        vec![
            "Acme::Handle::Close -> Acme::Handle::Dispose Calls proven",
            "Acme::Reader::Go -> Acme::Handle::Dispose Calls proven",
        ],
        "{all:#?}"
    );
}

/// A simple name inside a nested type is looked up in the nested type, with what it inherits,
/// before the type it is nested in (C# spec, "Simple names": member lookup in each enclosing type,
/// innermost first). `Validate()` in a nested class deriving from `Rules` calls
/// `Rules.Validate`, not the outer type's; one deriving from a class outside the repository may
/// inherit a `Validate` of its own.
#[test]
fn a_nested_types_bare_call_reaches_what_it_inherits_before_the_outer_type() {
    let all = edges(&[(
        "src/Form.cs",
        "namespace Acme;\n\npublic class Rules\n{\n    public bool Validate() => true;\n}\n\npublic class Form\n{\n    public static bool Validate() => false;\n\n    public class Field : Rules\n    {\n        public bool Check() => Validate();\n    }\n\n    public class Remote : Vendor.Rules\n    {\n        public bool Check() => Validate();\n    }\n\n    public class Plain\n    {\n        public bool Check() => Validate();\n    }\n}\n",
    )]);
    let calls = all
        .iter()
        .filter(|edge| edge.contains(" Calls proven"))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        calls,
        vec!["Acme::Form::Plain::Check -> Acme::Form::Validate Calls proven"],
        "{all:#?}"
    );
}

/// A method of a C# 14 extension block is an extension method: `store.Save("a", 2)` binds the
/// block's `Save(string, int)`, which instance lookup never finds, so the call is no proof of
/// `IStore.Save(string)` (C# spec, "Extension members"; no argument is read to choose). An
/// extension method written with `this` was already a candidate.
#[test]
fn a_method_of_an_extension_block_is_a_candidate_beside_the_instance_method() {
    let all = edges(&[(
        "src/Store.cs",
        "namespace Acme;\n\npublic interface IStore\n{\n    void Save(string key);\n    void Load(string key);\n}\n\npublic static class StoreExtensions\n{\n    extension(IStore store)\n    {\n        public void Save(string key, int copies) { }\n    }\n\n    public static void Tidy(this IStore store) { }\n}\n\npublic class Desk\n{\n    public void Run(IStore store) { store.Save(\"a\", 2); }\n\n    public void Read(IStore store) { store.Load(\"a\"); }\n}\n",
    )]);
    let calls = all
        .iter()
        .filter(|edge| edge.contains(" Calls proven"))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        calls,
        vec!["Acme::Desk::Read -> Acme::IStore::Load Calls proven"],
        "{all:#?}"
    );
}

/// A file the parser could read by pattern only keeps its types but not their members, so a
/// static class there may declare extension methods of any name: a call through a receiver in a
/// namespace that sees it is not proven, nor is a member of a base declared there. A class there
/// that is not static, or one in a namespace the call does not see, costs the call nothing, and
/// a constructor is never an extension method. Here an `#if`
/// whose branches each open a brace leaves the extension file to the pattern reader.
#[test]
fn an_extension_the_parser_could_not_read_leaves_a_call_unproven() {
    let unread = "namespace Acme;\n\npublic static class StoreExtensions\n{\n    extension(IStore store)\n    {\n        public void Save(string key, int copies)\n        {\n#if MODERN\n            while (copies > 0) {\n#else\n            while (copies-- > 0) {\n#endif\n                store.Save(key);\n            }\n        }\n    }\n}\n\npublic class Shelf\n{\n    public void Put(string key) { }\n}\n";
    let all = edges(&[
        (
            "src/Store.cs",
            "namespace Acme;\n\npublic interface IStore\n{\n    void Save(string key);\n}\n\npublic class Box\n{\n    public Box() { }\n}\n\npublic class Desk : IStore\n{\n    public void Save(string key) { }\n    public void Run(IStore store) { store.Save(\"a\", 2); }\n    public void Again() { this.Save(\"a\", 2); }\n    public Box Make() => new Box();\n}\n\npublic class Rack : Shelf\n{\n    public void Put(int slot) { }\n    public void Fill() => Put(\"a\");\n}\n",
        ),
        ("src/StoreExtensions.cs", unread),
        // A class read by pattern only that is not static declares no extension method.
        (
            "other/Gauge.cs",
            "namespace Vendor.Tools;\n\npublic class Gauge\n{\n    public void Read(int n)\n    {\n#if MODERN\n        while (n > 0) {\n#else\n        while (n-- > 0) {\n#endif\n        }\n    }\n}\n",
        ),
        (
            "other/Elsewhere.cs",
            "namespace Vendor.Tools;\n\npublic interface ICounter\n{\n    void Add(int n);\n}\n\npublic class Tally\n{\n    public void Run(ICounter counter) { counter.Add(1); }\n}\n",
        ),
    ]);
    let calls = all
        .iter()
        .filter(|edge| edge.contains(" Calls proven"))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        calls,
        vec![
            "Acme::Desk::Make -> Acme::Box::Box Calls proven",
            "Vendor::Tools::Tally::Run -> Vendor::Tools::ICounter::Add Calls proven",
        ],
        "{all:#?}"
    );
}

/// `this.Save("a", 2)` binds an extension method as `store.Save("a", 2)` does (C# spec,
/// "Extension method invocations": `this` is a receiver like any other).
#[test]
fn a_this_call_beside_an_extension_method_is_unproven() {
    let all = edges(&[(
        "src/Desk.cs",
        "namespace Acme;\n\npublic static class DeskExtensions\n{\n    public static void Save(this Desk desk, string key, int copies) { }\n}\n\npublic class Desk\n{\n    public void Save(string key) { }\n    public void Load(string key) { }\n    public void Run() { this.Save(\"a\", 2); this.Load(\"b\"); }\n}\n",
    )]);
    let calls = all
        .iter()
        .filter(|edge| edge.contains(" Calls proven"))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        calls,
        vec!["Acme::Desk::Run -> Acme::Desk::Load Calls proven"],
        "{all:#?}"
    );
}
