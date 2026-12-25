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

/// The proven calls among `edges`.
fn proven_calls(edges: &[String]) -> Vec<String> {
    edges
        .iter()
        .filter(|edge| edge.contains(" Calls proven"))
        .cloned()
        .collect()
}

/// A `using` directive opens the types of a namespace, not its namespaces (C# spec, "Using
/// namespace directives"): after `using Acme.Deep;`, `Log.ISink` does not name
/// `Acme.Deep.Log.ISink`, since `Log` is a namespace of `Acme.Deep`, not a type of it. A type of
/// the opened namespace qualifies a name as before.
#[test]
fn a_using_opens_no_namespace_inside_the_one_it_names() {
    let all = edges(&[
        (
            "src/Sinks.cs",
            r#"namespace Acme.Deep.Log
{
    public interface ISink
    {
        void Emit();
    }
}

namespace Acme.Deep
{
    public class Outer
    {
        public class Inner
        {
            public void Emit() { }
        }
    }
}
"#,
        ),
        (
            "src/App.cs",
            r#"using Acme.Deep;

namespace Acme.App
{
    public class User
    {
        public void F(Log.ISink sink) { sink.Emit(); }

        public void G(Outer.Inner inner) { inner.Emit(); }
    }
}
"#,
        ),
    ]);
    assert_eq!(
        proven_from(&all, "Acme::App::User"),
        vec![
            "Acme::App::User::G -> Acme::Deep::Outer::Inner UsesType proven",
            "Acme::App::User::G -> Acme::Deep::Outer::Inner::Emit Calls proven",
        ],
        "{all:#?}"
    );
}

/// A file the parser reads by pattern only may declare an extension method wherever its text
/// says so, whatever the pattern reader made of it: under a `using static` of its class, in a
/// static class whose header stands only in a later `#if` branch, or in one the reader nested
/// inside a type whose braces do not balance (C# spec, "Extension method invocations"). The
/// doubt is scoped by name: a call of a name the file never writes before `(` or `<` stays
/// proven.
#[test]
fn an_extension_a_file_read_by_pattern_may_declare_is_found_by_its_name() {
    let all = edges(&[
        // `using static` opens the class, from a namespace the file does not enclose.
        (
            "src/Port.cs",
            r#"using static Acme.Ext.PortExtensions;

namespace Other
{
    public interface IPort
    {
        void Send(string key);
        void Ping(string key);
        void Sync(string key);
    }

    public class Caller
    {
        public void Run(IPort port) { port.Send("a", 2); port.Ping("a"); }
    }
}
"#,
        ),
        (
            "src/Elsewhere.cs",
            r#"namespace Elsewhere
{
    public class Caller
    {
        public void Run(Other.IPort port) { port.Sync("a"); }
    }
}
"#,
        ),
        // No file opens `Hidden.Ext` and no call is inside it, so its extension is in no
        // call's scope.
        (
            "src/SyncExtensions.cs",
            r#"namespace Hidden.Ext;

public static class SyncExtensions
{
    public static void Sync(this Other.IPort port, string key, int copies)
    {
#if NET
        if (copies > 0) {
#else
        if (copies < 0) {
#endif
        }
    }
}
"#,
        ),
        (
            "src/PortExtensions.cs",
            r#"namespace Acme.Ext;

public static class PortExtensions
{
    public static void Send(this Other.IPort port, string key, int copies)
    {
#if NET
        if (copies > 0) {
#else
        if (copies < 0) {
#endif
        }
    }
}
"#,
        ),
        // The static class's header stands only in the `#else` branch.
        (
            "src/Sink.cs",
            r#"namespace E1
{
    public interface ISink
    {
        void Flush(string key);
        void Purge(string key);
    }

    public class Caller
    {
        public void Run(ISink sink) { sink.Flush("a", 2); sink.Purge("a"); }
    }
}
"#,
        ),
        (
            "src/SinkExtensions.cs",
            r#"namespace E1
{
#if LEGACY
    public class Holder
    {
        public void M(bool a)
        {
            if (a) {
#else
    public static class SinkExtensions
    {
        public static void Flush(this ISink sink, string key, int copies)
        {
            if (copies > 0) {
#endif
            }
        }
    }
}
"#,
        ),
        // A file read by pattern only that writes no `this` parameter declares no extension
        // method, whatever names it writes.
        (
            "src/Valve.cs",
            r#"namespace E2
{
    public class Valve
    {
        public void Vent(int n)
        {
#if NET
            while (n > 0) {
#else
            while (n-- > 0) {
#endif
            }
        }
    }
}
"#,
        ),
        // A part of a partial type whose header stands only in the `#else` branch.
        (
            "src/Shelf.cs",
            r#"namespace F2
{
    public partial class Shelf
    {
        public void Put(string key) { }
        public void Take(string key) { }
    }

    public class Caller
    {
        public void Run(Shelf shelf) { shelf.Put("a", 2); shelf.Take("a"); }
    }
}
"#,
        ),
        (
            "src/ShelfPut.cs",
            r#"namespace F2
{
#if LEGACY
    public class Spare
    {
        public void M(bool a)
        {
            if (a) {
#else
    public partial class Shelf
    {
        public void Put(string key, int copies)
        {
            if (copies > 0) {
#endif
            }
        }
    }
}
"#,
        ),
        // A class whose `#if` branches each open a brace makes the reader nest the static class
        // inside it.
        (
            "src/Gate.cs",
            r#"namespace E2
{
    public interface IGate
    {
        void Open(string key);
        void Shut(string key);
        void Vent(string key);
    }

    public class Caller
    {
        public void Run(IGate gate) { gate.Open("a", 2); gate.Shut("a"); gate.Vent("a"); }
    }
}
"#,
        ),
        (
            "src/GateExtensions.cs",
            r#"namespace E2
{
    public class Holder
    {
        public void M(bool a, bool b)
        {
#if NET
            if (a) {
#endif
#if !NET
            if (b) {
#endif
            }
        }
    }

    public static class GateExtensions
    {
        public static void Open(this IGate gate, string key, int copies) { }
    }
}
"#,
        ),
    ]);
    assert_eq!(
        proven_calls(&all),
        vec![
            "E1::Caller::Run -> E1::ISink::Purge Calls proven",
            "E2::Caller::Run -> E2::IGate::Shut Calls proven",
            "E2::Caller::Run -> E2::IGate::Vent Calls proven",
            "Elsewhere::Caller::Run -> Other::IPort::Sync Calls proven",
            "F2::Caller::Run -> F2::Shelf::Take Calls proven",
            "Other::Caller::Run -> Other::IPort::Ping Calls proven",
        ],
        "{all:#?}"
    );
}

/// The number of type parameters is part of a method's signature (C# spec, "Signatures and
/// overloading"), so a derived `Get(string)` hides no base `Get<T>(string)`: `d.Get<int>("k")`
/// binds the base's, and with no argument read the call is not proven to the derived one.
#[test]
fn a_method_hides_no_base_method_with_another_number_of_type_parameters() {
    let all = edges(&[(
        "src/Store.cs",
        r#"namespace Acme;

public class Base
{
    public T Get<T>(string key) => default;
    public object Find(string key) => null;
}

public class Derived : Base
{
    public object Get(string key) => null;
    public new object Find(string key) => null;
}

public class Caller
{
    public void Run(Derived d) { d.Get<int>("k"); d.Find("k"); }
}
"#,
    )]);
    assert_eq!(
        proven_calls(&all),
        vec!["Acme::Caller::Run -> Acme::Derived::Find Calls proven"],
        "{all:#?}"
    );
}

/// An extension method is one whose first parameter says `this`, whatever its return type
/// (a tuple, or a generic type of one) and whatever stands beside `this` (`ref`, `in`, an
/// attribute). Each is a candidate beside the instance method of its name.
#[test]
fn an_extension_method_is_read_whatever_its_return_type_or_receiver_modifiers() {
    let all = edges(&[(
        "src/Port.cs",
        r#"using System;
using System.Diagnostics.CodeAnalysis;

namespace E1;

public interface IPort
{
    void Send(string key);
    void Ping(string key);
    void Pull(string key);
    void Drop(string key);
}

public struct Counter
{
    public void Bump(string label) { }
    public int Peek(string label) => 0;
}

public static class PortExtensions
{
    public static void Send([NotNull] this IPort port, string key, int copies) { }
    public static (int A, int B) Ping(this IPort port, string key, int copies) => (0, 0);
    public static Func<(int, int)> Pull(this IPort port, string key, int copies) => null;
    public static void Bump(ref this Counter counter, int n) { }
    public static int Peek(in this Counter counter, int n) => n;
}

public class Caller
{
    public void Run(IPort port, Counter counter)
    {
        port.Send("a", 2);
        port.Ping("a", 2);
        port.Pull("a", 2);
        port.Drop("a");
        counter.Bump(2);
        counter.Peek(2);
    }
}
"#,
    )]);
    assert_eq!(
        proven_calls(&all),
        vec!["E1::Caller::Run -> E1::IPort::Drop Calls proven"],
        "{all:#?}"
    );
}

/// Recovery from a syntax error reads nothing inside an error node, and after a brace it had to
/// skip or invent, nothing stands where it is known to: a declaration of the file may be lost.
/// A call of a name such a file may declare is not proven, however the declaration would have
/// taken part: as an extension method, or as another part's overload of a partial type. A name
/// the file never writes before `(` costs nothing.
#[test]
fn a_declaration_a_syntax_error_may_hide_leaves_its_name_unproven() {
    let all = edges(&[
        (
            "src/Core.cs",
            r#"namespace E1
{
    public interface ISink
    {
        void Flush(string key);
        void Purge(string key);
    }

    public class Caller
    {
        public void Run(ISink sink) { sink.Flush("a", 2); sink.Purge("a"); }
    }
}
"#,
        ),
        // Recovery keeps `Kept` and loses the extension class to its errors.
        (
            "src/Recovered.cs",
            r#"namespace E0
{
    public class Kept
    {
        public void Fine() { }
    }
}

namespace E1
{
    public static class SinkExtensions
    {
        public static void Flush(this ISink sink, string key, int copies) { }

        public static int Odd(this ISink sink)
        {
#if NET
            if (sink != null) {
#else
            if (sink == null) {
#endif
                return 1;
            }
            return 0;
        }
    }
}
"#,
        ),
        (
            "src/Store.cs",
            r#"namespace F1
{
    public class Entry
    {
        public void Touch() { }
    }

    public partial class Store
    {
        public void Save(string key) { }
        public void Load(string key) { }
    }

    // `Entry` here is the nested `Store.Entry` the error node hides, not `F1.Entry`.
    public class Shop : Store
    {
        public void Run(Entry entry) { entry.Touch(); }
    }
}
"#,
        ),
        // Recovery reads this whole part as one error node, braces balanced: the part's
        // `Save(string, int)` is lost, and the type keeps its other part.
        (
            "src/StoreSave.cs",
            r#"namespace F1;

public delegate void Saved(Store store);

public partial class Store
{
    public void Save(string key, int copies) { }

    public class Entry
    {
        public void Touch() { }
    }

    internal static void Configure(Handler handler, Options options)
    {
#if NET
        if (!Platform.IsBrowser()) {
#endif
        handler.UseCookies = false;
        if (options.Credentials != null) handler.Credentials = options.Credentials;
        if (options.Callback != null)
            handler.Validate =
                (request, cert) => options.Callback(request, cert);

        if (options.Certificates != null) {
            handler.Certificates.AddRange(options.Certificates);
        }
#if NET
        }
#endif
        handler.AllowAutoRedirect = false;

#if NET
        if (!Platform.IsBrowser() && !Platform.IsMobile()) {
#endif
        if (handler.SupportsProxy) handler.Proxy = options.Proxy;
#if NET
        }
#endif
    }
}
"#,
        ),
        // Each configuration opens one brace, but the pattern reader reads the first branch
        // of both groups, so it reads `G1.Entry` inside `Book`. `Entry` in a type deriving
        // from `Book` is not proven to the nested type it seems to be: C# finds `G2.Entry`.
        (
            "src/Book.cs",
            r#"namespace G1
{
    public class Book
    {
        public void Post(int n)
        {
#if NET
            if (n > 0) {
#endif
#if !NET
            if (n < 0) {
#endif
            }
        }
    }

    public class Entry
    {
        public void Post() { }
    }
}
"#,
        ),
        // A stray brace closes `H1` early, so recovery reads `H1.Label` in the global
        // namespace, where `Printer` would find it before the `H2.Label` its `using` opens.
        (
            "src/Shelf.cs",
            r#"namespace H1
{
    public class Shelf
    {
        public void Post(int n)
        {
            if (n > 0) {
            }
        }
    }
    }

    public class Label
    {
        public void Print() { }
    }
}
"#,
        ),
        (
            "src/Label.cs",
            r#"namespace H2
{
    public class Label
    {
        public void Print() { }
    }
}
"#,
        ),
        (
            "src/Printer.cs",
            r#"using H2;

namespace H3
{
    public class Printer
    {
        public void Run(Label label) { label.Print(); }
    }
}
"#,
        ),
        // Each configuration closes one brace, but the pattern reader reads both, so it reads
        // `Tray.Item` as `J1.Item`, where `Desk` would find it before the `J2.Item` its
        // `using` opens.
        (
            "src/Tray.cs",
            r#"namespace J1
{
    public class Tray
    {
        public void Post(int n)
        {
            if (n > 0)
            {
#if NET
            }
#endif
#if !NET
            }
#endif
        }

        public class Item
        {
            public void Mark() { }
        }
    }
}
"#,
        ),
        (
            "src/Item.cs",
            r#"namespace J2
{
    public class Item
    {
        public void Mark() { }
    }
}
"#,
        ),
        (
            "src/Desk.cs",
            r#"using J2;

namespace J1
{
    public class Desk
    {
        public void Run(Item item) { item.Mark(); }
    }
}
"#,
        ),
        (
            "src/Ledger.cs",
            r#"using G1;

namespace G2
{
    public class Entry
    {
        public void Post() { }
    }

    public class Ledger : Book
    {
        public void Run(Entry entry) { entry.Post(); }
    }
}
"#,
        ),
        (
            "src/Caller.cs",
            r#"namespace F1
{
    public class Caller
    {
        public void Run(Store store) { store.Save("a", 2); store.Load("a"); }
    }
}
"#,
        ),
    ]);
    let calls = proven_calls(&all)
        .into_iter()
        .filter(|edge| edge.contains("::Caller::Run"))
        .collect::<Vec<_>>();
    assert_eq!(
        calls,
        vec![
            "E1::Caller::Run -> E1::ISink::Purge Calls proven",
            "F1::Caller::Run -> F1::Store::Load Calls proven",
        ],
        "{all:#?}"
    );
    assert_eq!(
        proven_from(&all, "G2::Ledger"),
        Vec::<String>::new(),
        "{all:#?}"
    );
    assert_eq!(
        proven_from(&all, "J1::Desk"),
        Vec::<String>::new(),
        "{all:#?}"
    );
    assert_eq!(
        proven_from(&all, "H3::Printer"),
        Vec::<String>::new(),
        "{all:#?}"
    );
    assert_eq!(
        proven_from(&all, "F1::Shop"),
        vec!["F1::Shop -> F1::Store Extends proven"],
        "{all:#?}"
    );
}

/// A method hides a base method only when their parameter types are the same types, which the
/// same text does not prove: `Entry` in two namespaces is two types, and a base's `Keep(T)`
/// in a type deriving from `Base<string>` is `Keep(string)` (C# spec, "Hiding through
/// inheritance"). A parameter type both reach as one repository type, or a predefined one,
/// hides as before.
#[test]
fn a_parameter_type_of_the_same_text_may_be_another_type() {
    let all = edges(&[
        (
            "src/Types.cs",
            r#"namespace L
{
    public class Entry { }

    public class Base
    {
        public void Take(Entry e) { }
    }
}

namespace R
{
    public class Entry { }

    public class Derived : L.Base
    {
        public void Take(Entry e) { }
    }

    public class Caller
    {
        public void Run(Derived d) { d.Take(new L.Entry()); }
    }
}

namespace G
{
    public class Base<T>
    {
        public void Keep(T item) { }
    }

    public class Derived<T> : Base<string>
    {
        public void Keep(T item) { }
    }

    public class Caller
    {
        public void Run(Derived<int> d) { d.Keep("s"); }
    }
}

namespace S
{
    public class Entry { }

    public class Base
    {
        public void Take(Entry e, int n) { }
        public void Copy(System.IO.Stream s) { }
    }

    public class Derived : Base
    {
        public new void Take(Entry e, int n) { }
        public new void Copy(System.IO.Stream s) { }
    }

    public class Caller
    {
        public void Run(Derived d) { d.Take(new Entry(), 1); d.Copy(null); }
    }
}

namespace O
{
    public class Base
    {
        public virtual void Take(L.Entry e) { }
    }

    public class Derived : Base
    {
        // An override has its base method's signature, however it spells the types.
        public override void Take(global::L.Entry e) { }
    }

    public class Caller
    {
        public void Run(Derived d) { d.Take(null); }
    }
}
"#,
        ),
        // `Packet` reaches no repository type in either file, and the files open different
        // namespaces: the two may be two outside types.
        (
            "src/Wire.cs",
            r#"using Vendor.A;

namespace W
{
    public class Base
    {
        public void Send(Packet p) { }
    }
}
"#,
        ),
        (
            "src/WireDerived.cs",
            r#"using Vendor.B;

namespace W.Inner
{
    public class Derived : W.Base
    {
        public void Send(Packet p) { }
    }

    public class Caller
    {
        public void Run(Derived d) { d.Send(null); }
    }
}
"#,
        ),
    ]);
    let calls = proven_calls(&all)
        .into_iter()
        .filter(|edge| edge.contains("::Caller::Run") && !edge.contains("::Entry::Entry"))
        .collect::<Vec<_>>();
    assert_eq!(
        calls,
        vec![
            "O::Caller::Run -> O::Derived::Take Calls proven",
            "S::Caller::Run -> S::Derived::Copy Calls proven",
            "S::Caller::Run -> S::Derived::Take Calls proven",
        ],
        "{all:#?}"
    );
}

/// `new T(..)` may bind a constructor the source does not write: a struct's parameterless
/// constructor, a record's copy constructor, and a primary constructor written in the type's
/// header (C# spec, "Default constructors", "Records", "Primary constructors"). With no argument
/// read, a call to a type that has one is not proven to the constructor the source writes.
#[test]
fn a_constructor_the_source_does_not_write_leaves_new_unproven() {
    let all = edges(&[(
        "src/Make.cs",
        r#"namespace Acme;

public struct Point
{
    public Point(int x) { }
}

public record Money(decimal Amount)
{
    public Money(string text) : this(0m) { }
}

public class Service(int size)
{
    public Service(string name) : this(0) { }
}

public class Plain
{
    public Plain(int n) { }
}

// The copy constructor is `protected`: only `Tag`'s own text can create a `Tag` through it.
public record Tag
{
    public Tag(string text) { }

    public Tag Again() => new Tag(this);
}

public class Maker
{
    public void Run()
    {
        var point = new Point();
        var money = new Money(1m);
        var service = new Service(1);
        var plain = new Plain(1);
        var tag = new Tag("a");
    }
}
"#,
    )]);
    assert_eq!(
        proven_calls(&all),
        vec![
            "Acme::Maker::Run -> Acme::Plain::Plain Calls proven",
            "Acme::Maker::Run -> Acme::Tag::Tag Calls proven",
        ],
        "{all:#?}"
    );
}

/// A type parameter comes before every type of its name in the types and namespaces around it
/// (C# spec, "Namespace and type names"): `Entry` inside `Box<Entry>`, or inside a method
/// `Use<Entry>`, names the type parameter, which no declaration of the repository is.
#[test]
fn a_type_parameter_comes_before_a_type_of_its_name() {
    let all = edges(&[(
        "src/Box.cs",
        r#"namespace Acme;

public interface ITouch
{
    void Touch();
}

public class Entry
{
    public void Touch() { }
}

public class Box<Entry> where Entry : ITouch
{
    private Entry held;

    public void Run(Entry e) { e.Touch(); held.Touch(); }
}

public class Bag
{
    public void Use<Entry>(Entry e) where Entry : ITouch { e.Touch(); }

    public void Plain(Entry e) { e.Touch(); }
}
"#,
    )]);
    let into_entry = all
        .iter()
        .filter(|edge| edge.contains("-> Acme::Entry") && edge.ends_with(" proven"))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        into_entry,
        vec![
            "Acme::Bag::Plain -> Acme::Entry UsesType proven",
            "Acme::Bag::Plain -> Acme::Entry::Touch Calls proven",
        ],
        "{all:#?}"
    );
}

/// C# reads a name the same however it is written: with Unicode letters, with a Unicode escape
/// for any of its characters (`\u0046lush` is `Flush`), after a verbatim `@`, or with a
/// directive between it and its parameter list (C# spec, "Identifiers", "Pre-processing
/// directives"). A file read by pattern only may declare an extension method of the name
/// spelled any of these ways, whatever an attribute before its `this` holds and however little
/// space stands after it (`this(int, int) pair`), so a call of the
/// name its namespace opens is unproven. A type it declares with an escaped name is recorded
/// under the name, where its use is found unproven, and a name it does not declare is proven as
/// before.
#[test]
fn an_extension_a_file_read_by_pattern_declares_is_found_however_its_name_is_written() {
    let all = edges(&[
        (
            "src/Core.cs",
            r#"namespace P1
{
    public interface ISink { void FlushOne(string key); void Close(); }
    public class Caller { public void Run(ISink s) { s.FlushOne("a", 2); s.Close(); } }
}
namespace P2
{
    public interface ISink { void Flüsh(string key); }
    public class Caller { public void Run(ISink s) { s.Flüsh("a", 2); } }
}
namespace P3
{
    public interface ISink { void FlushThree(string key); }
    public class Caller { public void Run(ISink s) { s.FlushThree("a", 2); } }
}
namespace P4
{
    public class TagAttribute : System.Attribute { public TagAttribute(int[] values) { } }
    public interface ISink { void FlushFour(string key); }
    public class Caller { public void Run(ISink s) { s.FlushFour("a", 2); } }
}
namespace P7
{
    // The index reads no parameter type of a file read by pattern only, so it cannot tell that
    // the extension `FlushSeven` takes a tuple, not an `ISink`: the call stays unproven.
    public interface ISink { void FlushSeven(string key); }
    public class Caller { public void Run(ISink s) { s.FlushSeven("a"); } }
}
namespace P6
{
    public interface ISink { void FlushSix(string key); }
    public class Caller { public void Run(ISink s) { s.FlushSix("a", 2); } }
}
namespace P5
{
    using Lib;
    // `Entry` is `P5.Entry`, which the file read by pattern declares: a type of the namespace
    // comes before one a `using` opens.
    public class Caller { public void Run(Entry e) { e.Go(); } }
}
namespace Lib
{
    public class Entry { public void Go() { } }
}
"#,
        ),
        ("src/Ext1.cs", EXT1),
        ("src/Ext2.cs", EXT2),
        ("src/Ext3.cs", EXT3),
        ("src/Ext4.cs", EXT4),
        ("src/Ext6.cs", EXT6),
        ("src/Ext7.cs", EXT7),
        ("src/Entry.cs", ENTRY),
    ]);
    assert_eq!(
        proven_calls(&all),
        vec!["P1::Caller::Run -> P1::ISink::Close Calls proven"],
        "{all:#?}"
    );
    // Found, but only a pattern named it, which may misread what it declares (#681).
    assert!(
        all.contains(&"P5::Caller::Run -> P5::Entry UsesType unproven".to_string()),
        "{all:#?}"
    );
    assert!(
        !all.iter().any(|edge| edge.contains("-> Lib::Entry")),
        "{all:#?}"
    );
}

/// A declaration a syntax error hid is found by its name however the name is written: after a
/// verbatim `@`, with a Unicode escape, or with a directive between it and its parameter list.
/// Recovery may keep such a name as an error token rather than a name; it counts all the same.
#[test]
fn a_declaration_a_syntax_error_may_hide_is_found_however_its_name_is_written() {
    let all = edges(&[
        (
            "src/Core.cs",
            r#"namespace T1
{
    public interface ISink { void FlushOne(string key); void Close(); }
    public class Caller { public void Run(ISink s) { s.FlushOne("a", 2); s.Close(); } }
}
namespace T2
{
    public interface ISink { void FlushTwo(string key); }
    public class Caller { public void Run(ISink s) { s.FlushTwo("a", 2); } }
}
namespace T3
{
    public interface ISink { void FlushThree(string key); }
    public class Caller { public void Run(ISink s) { s.FlushThree("a", 2); } }
}
"#,
        ),
        ("src/Lost1.cs", LOST1),
        ("src/Lost2.cs", LOST2),
        ("src/Lost3.cs", LOST3),
    ]);
    assert_eq!(
        proven_calls(&all),
        vec!["T1::Caller::Run -> T1::ISink::Close Calls proven"],
        "{all:#?}"
    );
    // A soft hyphen cuts `class Lo` + soft hyphen + `g` for the grammar, where C# reads `Log`:
    // inside `C1`, `Log` may be `C1.Log`, which comes before what `using C0;` opens. `Sink` is
    // `C0.Sink`. The soft hyphen is put in after, so this file holds no invisible character.
    let log_type = "namespace C1 { public class Lo{SOFT HYPHEN}g { public void Write() { } } }\n"
        .replace("{SOFT HYPHEN}", "\u{ad}");
    let cut = edges(&[
        ("src/LogType.cs", log_type.as_str()),
        (
            "src/Core.cs",
            r#"namespace C0
{
    public class Log { public void Write() { } }
    public class Sink { public void Write() { } }
}
"#,
        ),
        (
            "src/UseLog.cs",
            r#"using C0;

namespace C1
{
    public class User
    {
        public void Run(Log l) { l.Write(); }
        public void Keep(Sink k) { k.Write(); }
    }
}
"#,
        ),
    ]);
    assert!(proven_from(&cut, "C1::User::Run ").is_empty(), "{cut:#?}");
    assert_eq!(
        proven_from(&cut, "C1::User::Keep "),
        vec![
            "C1::User::Keep -> C0::Sink UsesType proven",
            "C1::User::Keep -> C0::Sink::Write Calls proven",
        ],
        "{cut:#?}"
    );
}

/// A static constructor runs when its type is first used; no object creation calls it (C#
/// spec, "Static constructors"). `new Reg()` of a class whose only written constructor is
/// static binds the parameterless constructor its source does not write, and `new Both(1)`
/// binds the one instance constructor written.
#[test]
fn a_static_constructor_is_never_what_new_calls() {
    let all = edges(&[(
        "src/Make.cs",
        r#"namespace Acme;

public class Reg
{
    static Reg() { }

    public void Go() { }
}

public class Both
{
    static Both() { }

    public Both(int n) { }
}

public class Maker
{
    public void Run()
    {
        var reg = new Reg();
        var both = new Both(1);
    }
}
"#,
    )]);
    assert_eq!(
        proven_calls(&all),
        vec!["Acme::Maker::Run -> Acme::Both::Both Calls proven"],
        "{all:#?}"
    );
}

/// A `using` directive inside a namespace block is in scope in that block only (C# spec, "Using
/// directives"). Two declarations of one file whose blocks open different namespaces may name
/// different types with one text, so a method in one hides no method of that text in the other.
/// In one block, or under the usings of the file, they name one type.
#[test]
fn a_using_in_a_namespace_block_is_in_scope_in_that_block_only() {
    let all = edges(&[
        (
            "src/Blocks.cs",
            r#"namespace S1
{
    using V1;

    public class Base { public void Take(Entry e) { } }
}

namespace S1
{
    using V2;

    // `Entry` is `V2.Entry` here: `Take(V1.Entry)` of `Base` is not hidden.
    public class Derived : Base { public void Take(Entry e) { } }

    public class Caller { public void Run(Derived d, V1.Entry x) { d.Take(x); } }
}
"#,
        ),
        (
            "src/OneBlock.cs",
            r#"namespace S2
{
    using V1;

    public class Base { public void Take(Entry e) { } }

    public class Derived : Base { public void Take(Entry e) { } }

    public class Caller { public void Run(Derived d, V1.Entry x) { d.Take(x); } }
}
"#,
        ),
        (
            "src/FileUsing.cs",
            r#"using V1;

namespace S3
{
    public class Base { public void Take(Entry e) { } }
}

namespace S3
{
    public class Derived : Base { public void Take(Entry e) { } }

    public class Caller { public void Run(Derived d, V1.Entry x) { d.Take(x); } }
}
"#,
        ),
    ]);
    assert_eq!(
        proven_calls(&all),
        vec![
            "S2::Caller::Run -> S2::Derived::Take Calls proven",
            "S3::Caller::Run -> S3::Derived::Take Calls proven",
        ],
        "{all:#?}"
    );
}

/// A declaration's name is the name C# reads (C# spec, "Identifiers"): `@Save` and `\u0053ave`
/// are `Save`, so an extension method, an overload or a primary constructor written either way
/// is found by every rule a plainly written one is, and its symbol has the plain name. A
/// keyword written as a name stays apart from the keyword: `@this` is a parameter, not `this`.
#[test]
fn a_name_written_with_a_verbatim_at_or_an_escape_is_the_name_it_reads_as() {
    let all = edges(&[(
        "src/Names.cs",
        r#"namespace E2
{
    public interface ISink { void Flush(string key); void Purge(string key); void Open(); }

    public static class SinkExtensions
    {
        public static void @Flush(this ISink sink, string key, int copies) { }

        public static void \u0050urge(this ISink sink, string key, int copies) { }

        public static void Reopen(this ISink @this) { @this.@Open(); }
    }

    public class Base
    {
        public void @Save(string key, int copies) { }

        public void \u004Coad(string key, int copies) { }
    }

    public class Derived : Base
    {
        public void Save(string key) { }

        public void Load(string key) { }
    }

    public class @Box(int size)
    {
        public Box(string name) : this(0) { }
    }

    public class Caller
    {
        public void Run(ISink s, Derived d)
        {
            s.Flush("a", 2);
            s.Purge("a", 2);
            d.Save("a", 2);
            d.Load("a", 2);
            var box = new Box(1);
        }
    }
}
"#,
    )]);
    assert_eq!(
        proven_calls(&all),
        vec!["E2::SinkExtensions::Reopen -> E2::ISink::Open Calls proven"],
        "{all:#?}"
    );
    // C# removes a formatting character from a name before comparing it: `Fl\u00ADushA`,
    // `Fl` + soft hyphen + `ushB` and `Fl` + zero-width joiner + `ushC` are `FlushA`, `FlushB`
    // and `FlushC`. The grammar cuts a name at the soft hyphen and keeps the joiner in it. The
    // characters are put in after, so this file holds no invisible character.
    let format_source = r#"namespace E3
{
    public interface ISink
    {
        void FlushA(string key);
        void FlushB(string key);
        void FlushC(string key);
        void Close();
    }

    public static class SinkExtensions
    {
        public static void Fl\u00ADushA(this ISink sink, string key, int copies) { }

        public static void Fl{SOFT HYPHEN}ushB(this ISink sink, string key, int copies) { }

        public static void Fl{ZERO WIDTH JOINER}ushC(this ISink sink, string key, int copies) { }
    }

    public class Caller
    {
        public void Run(ISink s) { s.FlushA("a", 2); s.FlushB("a", 2); s.FlushC("a", 2); s.Close(); }
    }
}
"#
    .replace("{SOFT HYPHEN}", "\u{ad}")
    .replace("{ZERO WIDTH JOINER}", "\u{200d}");
    let format = edges(&[("src/Format.cs", format_source.as_str())]);
    assert_eq!(
        proven_calls(&format),
        vec!["E3::Caller::Run -> E3::ISink::Close Calls proven"],
        "{format:#?}"
    );
    for name in ["Flush", "Purge"] {
        let uses = format!("E2::SinkExtensions::{name} -> E2::ISink UsesType proven");
        assert!(all.contains(&uses), "{uses}: {all:#?}");
    }
}

/// `dynamic`, `nint` and `nuint` are contextual keywords: where lookup finds a type of the name,
/// the name is that type (C# spec, "The dynamic type", "Native sized integers"). In a repository
/// that declares such a type, `Take(dynamic d)` in two namespaces may take two types, so the
/// derived `Take` hides no base `Take` of that text. Where none is declared, each is the built-in
/// type and the derived method hides the base one.
#[test]
fn a_contextual_type_keyword_may_name_a_type_the_source_declares() {
    let declared = edges(&[(
        "src/Dyn.cs",
        r#"namespace L
{
    public class dynamic { }
    public class nint { }
    public class Base { public void Take(dynamic d) { } public void Put(nint n) { } }
}

namespace R
{
    public class dynamic { }
    public class nint { }
    public class Derived : L.Base { public void Take(dynamic d) { } public void Put(nint n) { } }

    // Binds `L.Base.Take(L.dynamic)` and `L.Base.Put(L.nint)`.
    public class Caller
    {
        public void Run(Derived d) { d.Take(new L.dynamic()); d.Put(new L.nint()); }
    }
}
"#,
    )]);
    let into_take_or_put = |all: &[String]| {
        proven_calls(all)
            .into_iter()
            .filter(|edge| edge.contains("::Take ") || edge.contains("::Put "))
            .collect::<Vec<_>>()
    };
    assert!(into_take_or_put(&declared).is_empty(), "{declared:#?}");
    let built_in = edges(&[(
        "src/Dyn.cs",
        r#"namespace L
{
    public class Base { public void Take(dynamic d) { } public void Put(nint n) { } }
}

namespace R
{
    public class Derived : L.Base { public void Take(dynamic d) { } public void Put(nint n) { } }

    public class Caller { public void Run(Derived d) { d.Take(1); d.Put(1); } }
}
"#,
    )]);
    assert_eq!(
        into_take_or_put(&built_in),
        vec![
            "R::Caller::Run -> R::Derived::Put Calls proven",
            "R::Caller::Run -> R::Derived::Take Calls proven",
        ],
        "{built_in:#?}"
    );
}

const LOST1: &str = r#"namespace T1.Kept
{
    public class Kept { public void Fine() { } }
}

namespace T1
{
    public static class SinkExtensions
    {
        public static void @FlushOne(this ISink sink, string key, int copies)
        {
#if NET
            if (copies > 0) {
#else
            if (copies < 0) {
#endif
            }
        }
    }
}
"#;

const LOST2: &str = r#"namespace T2.Kept
{
    public class Kept { public void Fine() { } }
}

namespace T2
{
    public static class SinkExtensions
    {
        public static void \u0046lushTwo(this ISink sink, string key, int copies)
        {
#if NET
            if (copies > 0) {
#else
            if (copies < 0) {
#endif
            }
        }
    }
}
"#;

const LOST3: &str = r#"namespace T3.Kept
{
    public class Kept { public void Fine() { } }
}

namespace T3
{
    public static class SinkExtensions
    {
        public static void
#if NET
        FlushThree
#else
        FlushThreeLegacy
#endif
        (this ISink sink, string key, int copies)
        {
#if NET
            if (copies > 0) {
#else
            if (copies < 0) {
#endif
            }
        }
    }
}
"#;

const EXT1: &str = r#"namespace P1
{
    public static class SinkExtensions
    {
        public static void \u0046lushOne(this ISink sink, string key, int copies)
        {
#if NET
            if (copies > 0) {
#else
            if (copies < 0) {
#endif
            }
        }
    }
}
"#;

const EXT2: &str = r#"namespace P2
{
    public static class SinkExtensions
    {
        public static void Flüsh(this ISink sink, string key, int copies)
        {
#if NET
            if (copies > 0) {
#else
            if (copies < 0) {
#endif
            }
        }
    }
}
"#;

const EXT3: &str = r#"namespace P3
{
    public static class SinkExtensions
    {
        public static void
#if NET
        FlushThree
#else
        FlushThreeLegacy
#endif
        (this ISink sink, string key, int copies)
        {
#if NET
            if (copies > 0) {
#else
            if (copies < 0) {
#endif
            }
        }
    }
}
"#;

const EXT4: &str = r#"namespace P4
{
    public static class SinkExtensions
    {
        public static void FlushFour([Tag(new[] { 1 })] this ISink sink, string key, int copies)
        {
#if NET
            if (copies > 0) {
#else
            if (copies < 0) {
#endif
            }
        }
    }
}
"#;

const EXT6: &str = r#"namespace P6
{
    public static class SinkExtensions
    {
        public static void @FlushSix(this ISink sink, string key, int copies)
        {
#if NET
            if (copies > 0) {
#else
            if (copies < 0) {
#endif
            }
        }
    }
}
"#;

const EXT7: &str = r#"namespace P7
{
    public static class SinkExtensions
    {
        public static void FlushSeven(this(int, int) pair, string key)
        {
#if NET
            if (copies > 0) {
#else
            if (copies < 0) {
#endif
            }
        }
    }
}
"#;

const ENTRY: &str = r#"namespace P5
{
    public class \u0045ntry
    {
        public void Go(int copies)
        {
#if NET
            if (copies > 0) {
#else
            if (copies < 0) {
#endif
            }
        }
    }
}
"#;
