//! The C# name facts the shared extractors do not record (#681): where each `using` directive
//! stands, whether it is `global` or under `#if`, the type names a file writes, the names that
//! may stand in for a type, the friends an assembly attribute names, and what syntax errors may
//! hide. See [`CSharpFileFacts`].
//!
//! Each node is read as the main walk enters it, so a fact carries the scope the walk has open
//! there: a directive the scope of its block, a type name the scope it is looked up from.

use crate::csharp::FILE_SCOPED_NAMESPACE;
use open_kioku_core::csharp::{
    CSharpFileFacts, CSharpNameContext, CSharpNameUse, CSharpUsing, CSharpUsingKind,
    CSharpWrittenArity,
};
use open_kioku_core::{ScopeId, SymbolId};
use std::collections::HashSet;
use tree_sitter::Node;

/// Declarations that introduce a type.
fn is_type_declaration(kind: &str) -> bool {
    matches!(
        kind,
        "class_declaration"
            | "struct_declaration"
            | "record_declaration"
            | "interface_declaration"
            | "enum_declaration"
            | "delegate_declaration"
    )
}

/// What the walk knows where it enters a node.
pub(crate) struct At<'a> {
    /// The open scopes, outermost first.
    pub(crate) scopes: &'a [ScopeId],
    /// The dotted namespace of the innermost namespace block open, empty outside every one.
    pub(crate) namespace: String,
    /// The symbol the walk recorded for this node, when it declares one.
    pub(crate) declared: Option<&'a SymbolId>,
}

/// Reads what `node` adds to the file's name facts.
pub(crate) fn read_node(node: Node<'_>, source: &[u8], at: At<'_>, facts: &mut CSharpFileFacts) {
    let kind = node.kind();
    if kind == "using_directive" {
        let Some(scope_id) = at.scopes.last().cloned() else {
            return;
        };
        if let Some(directive) = using_directive(node, source) {
            facts.usings.push(CSharpUsing {
                scope_id,
                namespace: at.namespace,
                kind: directive.kind,
                target: directive.target,
                arity: directive.arity,
                alias: directive.alias,
                global: directive.global,
                rooted: directive.rooted,
                extern_alias: directive.extern_alias,
                line: line_of(node),
                conditional: in_preprocessor_region(node),
            });
        }
        return;
    }
    if is_type_declaration(kind) {
        if let Some(declared) = at.declared {
            if in_preprocessor_region(node) {
                facts.conditional_types.push(declared.clone());
            }
        }
    }
    match kind {
        // A file-scoped namespace holds the rest of its file, which the grammar cannot read
        // past the region around it; a block namespace holds its own braces and is read whole.
        "file_scoped_namespace_declaration" if in_preprocessor_region(node) => {
            facts.conditional_namespace = true;
        }
        "type_parameter" => {
            if let Some(name) = node
                .child_by_field_name("name")
                .and_then(|name| name.utf8_text(source).ok())
            {
                facts.type_parameters.push(squeeze(name));
            }
        }
        "implicit_parameter" => {
            if let Ok(name) = node.utf8_text(source) {
                facts.variables.push(squeeze(name));
            }
        }
        "attribute"
            if node
                .parent()
                .is_some_and(|parent| parent.kind() == "global_attribute") =>
        {
            if let Some(assembly) = internals_visible_to(node, source) {
                // One under `#if` is a friend only in some build configurations.
                if in_preprocessor_region(node) {
                    facts.conditional_internals_visible_to.push(assembly);
                } else {
                    facts.internals_visible_to.push(assembly);
                }
            }
        }
        _ => {}
    }
    if !matches!(
        kind,
        "identifier" | "generic_name" | "qualified_name" | "alias_qualified_name"
    ) {
        return;
    }
    let Some(parent) = node.parent() else {
        return;
    };
    let place = Place {
        parent: parent.kind(),
        field: field_of(parent, node),
    };
    if kind == "identifier" && declares_variable(place) {
        if let Ok(name) = node.utf8_text(source) {
            facts.variables.push(squeeze(name));
        }
    }
    let Some(context) = use_context(kind, place) else {
        return;
    };
    // A base list is read where its type is declared, outside the type's own scope.
    let scope = if in_base_list(node) {
        at.scopes
            .len()
            .checked_sub(2)
            .and_then(|i| at.scopes.get(i))
    } else {
        at.scopes.last()
    };
    let Some(scope_id) = scope.cloned() else {
        return;
    };
    let Some(name) = dotted_name(node, source) else {
        return;
    };
    // The resolver looks a written type up by its last segment: how many type arguments that
    // segment is written with decides which types of the name it may be.
    if let (Some(last), Some(&arity)) = (name.segments.last(), name.arities.last()) {
        facts.arities.push(CSharpWrittenArity {
            name: last.clone(),
            arity,
        });
    }
    // `global::Acme.Entry` and `Legacy::Acme.Entry` are read from where they start, never
    // through a `using` of the file.
    if name.rooted || name.extern_alias.is_some() {
        return;
    }
    let arity = name.arities.first().copied().unwrap_or_default();
    let mut segments = name.segments.into_iter();
    let Some(first) = segments.next() else {
        return;
    };
    facts.uses.push(CSharpNameUse {
        scope_id,
        name: first,
        next: segments.next(),
        arity,
        context,
        line: line_of(node),
        conditional: in_preprocessor_region(node),
    });
}

/// Settles the facts once the whole file is read: each use once, by its scope, spelling and
/// context, at its first line; names that may stand in for a type once each; and whether a
/// syntax error may hide a directive. What a syntax error may declare is read by
/// `csharp::unread` (#712).
pub(crate) fn finish(unit: Node<'_>, syntax_errors: bool, facts: &mut CSharpFileFacts) {
    let mut seen = HashSet::new();
    facts.uses.retain(|use_| {
        seen.insert((
            use_.scope_id.clone(),
            use_.name.clone(),
            use_.next.clone(),
            use_.arity,
            use_.context,
            use_.conditional,
        ))
    });
    facts.type_parameters.sort();
    facts.type_parameters.dedup();
    facts.variables.sort();
    facts.variables.dedup();
    facts.internals_visible_to.sort();
    facts.internals_visible_to.dedup();
    facts.conditional_internals_visible_to.sort();
    facts.conditional_internals_visible_to.dedup();
    facts.arities.sort();
    facts.arities.dedup();
    facts.hidden_directives = syntax_errors && directive_zone_has_error(unit);
}

fn line_of(node: Node<'_>) -> u32 {
    node.start_position().row as u32 + 1
}

/// Whether an `#if`, `#elif` or `#else` region encloses `node`.
fn in_preprocessor_region(node: Node<'_>) -> bool {
    let mut current = node.parent();
    while let Some(ancestor) = current {
        if matches!(
            ancestor.kind(),
            "preproc_if" | "preproc_elif" | "preproc_else" | "preproc_if_in_attribute_list"
        ) {
            return true;
        }
        current = ancestor.parent();
    }
    false
}

/// Whether `node` is written in the base list of the type declaration around it.
fn in_base_list(node: Node<'_>) -> bool {
    let mut current = node.parent();
    while let Some(ancestor) = current {
        match ancestor.kind() {
            "base_list" => return true,
            kind if is_type_declaration(kind) => return false,
            _ => current = ancestor.parent(),
        }
    }
    false
}

/// The field `child` is in within `parent`.
fn field_of<'p>(parent: Node<'p>, child: Node<'_>) -> Option<&'static str> {
    let mut cursor = parent.walk();
    let index = parent
        .children(&mut cursor)
        .position(|candidate| candidate.id() == child.id())?;
    parent.field_name_for_child(u32::try_from(index).ok()?)
}

/// A `using` directive as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UsingDirective {
    pub(crate) kind: CSharpUsingKind,
    /// The dotted name, without `global::`, an extern alias or generic arguments.
    pub(crate) target: String,
    /// The number of type arguments the target's last segment is written with.
    pub(crate) arity: u32,
    pub(crate) alias: Option<String>,
    pub(crate) global: bool,
    pub(crate) rooted: bool,
    pub(crate) extern_alias: Option<String>,
}

/// Reads a `using_directive` node: `[global] using [static] Name;` or `[global] using Alias =
/// Name;`. The name is the directive's one named child outside its `name` field.
pub(crate) fn using_directive(node: Node<'_>, source: &[u8]) -> Option<UsingDirective> {
    if node.kind() != "using_directive" {
        return None;
    }
    let (mut global, mut is_static, mut target) = (false, false, None);
    let mut cursor = node.walk();
    for (index, child) in node.children(&mut cursor).enumerate() {
        let field = u32::try_from(index)
            .ok()
            .and_then(|index| node.field_name_for_child(index));
        match child.kind() {
            "global" => global = true,
            "static" => is_static = true,
            "comment" => {}
            _ if child.is_named() && field != Some("name") && target.is_none() => {
                target = Some(child);
            }
            _ => {}
        }
    }
    let name = dotted_name(target?, source)?;
    let alias = node
        .child_by_field_name("name")
        .and_then(|alias| alias.utf8_text(source).ok())
        .map(squeeze)
        .filter(|alias| !alias.is_empty());
    let kind = if alias.is_some() {
        CSharpUsingKind::Alias
    } else if is_static {
        CSharpUsingKind::Static
    } else {
        CSharpUsingKind::Namespace
    };
    Some(UsingDirective {
        kind,
        target: name.segments.join("."),
        arity: name.arities.last().copied().unwrap_or_default(),
        alias,
        global,
        rooted: name.rooted,
        extern_alias: name.extern_alias,
    })
}

/// A namespace or type name as written, one identifier per segment, generic arguments left out.
struct DottedName {
    segments: Vec<String>,
    /// The number of type arguments each segment is written with.
    arities: Vec<u32>,
    /// Starts at `global::`: a fully qualified name, which no `using` takes part in.
    rooted: bool,
    /// Starts at an extern alias (`Legacy::`): a name in an assembly the project references
    /// under that alias.
    extern_alias: Option<String>,
}

fn dotted_name(node: Node<'_>, source: &[u8]) -> Option<DottedName> {
    let text = |node: Node<'_>| node.utf8_text(source).ok().map(squeeze);
    match node.kind() {
        "identifier" => Some(DottedName {
            segments: vec![text(node)?],
            arities: vec![0],
            rooted: false,
            extern_alias: None,
        }),
        "generic_name" => {
            let mut cursor = node.walk();
            let identifier = node
                .named_children(&mut cursor)
                .find(|child| child.kind() == "identifier")?;
            let arguments = node
                .named_children(&mut node.walk())
                .find(|child| child.kind() == "type_argument_list")
                .map_or(0, |list| {
                    // `Entry<,>` writes no argument but declares two.
                    let named = list.named_child_count();
                    let commas = (0..list.child_count())
                        .filter_map(|index| list.child(index))
                        .filter(|child| child.kind() == ",")
                        .count();
                    u32::try_from(named.max(commas + 1)).unwrap_or(u32::MAX)
                });
            Some(DottedName {
                segments: vec![text(identifier)?],
                arities: vec![arguments],
                rooted: false,
                extern_alias: None,
            })
        }
        "qualified_name" => {
            let mut name = dotted_name(node.child_by_field_name("qualifier")?, source)?;
            let last = dotted_name(node.child_by_field_name("name")?, source)?;
            name.segments.extend(last.segments);
            name.arities.extend(last.arities);
            Some(name)
        }
        "alias_qualified_name" => {
            let alias = text(node.child_by_field_name("alias")?)?;
            let mut name = dotted_name(node.child_by_field_name("name")?, source)?;
            if alias == "global" {
                name.rooted = true;
            } else {
                name.extern_alias = Some(alias);
            }
            Some(name)
        }
        _ => None,
    }
}

/// Drops all whitespace, so `Acme . Ledger` and `Acme.Ledger` are one dotted name, and reads
/// each identifier as the compiler does: `@Entry` and `\u0045ntry` are `Entry`
/// ([`open_kioku_core::csharp_name`]).
fn squeeze(text: &str) -> String {
    open_kioku_core::csharp_name(&text.split_whitespace().collect::<String>())
}

/// The assembly an `[assembly: InternalsVisibleTo("Name, PublicKey=..")]` attribute names.
fn internals_visible_to(attribute: Node<'_>, source: &[u8]) -> Option<String> {
    let name = dotted_name(attribute.child_by_field_name("name")?, source)?;
    let last = name.segments.last()?;
    if !matches!(
        last.as_str(),
        "InternalsVisibleTo" | "InternalsVisibleToAttribute"
    ) {
        return None;
    }
    let mut cursor = attribute.walk();
    let arguments = attribute
        .named_children(&mut cursor)
        .find(|child| child.kind() == "attribute_argument_list")?;
    let mut cursor = arguments.walk();
    let first = arguments.named_children(&mut cursor).next()?;
    let mut cursor = first.walk();
    let mut literal = first.named_children(&mut cursor).next()?;
    // `"Name, PublicKey=" + "0024.."`: the name is in the leftmost string.
    while literal.kind() == "binary_expression" {
        literal = literal.child_by_field_name("left")?;
    }
    if literal.kind() != "string_literal" {
        return None;
    }
    let mut cursor = literal.walk();
    let content = literal
        .named_children(&mut cursor)
        .find(|child| child.kind() == "string_literal_content")?
        .utf8_text(source)
        .ok()?;
    let assembly = content.split(',').next()?.trim();
    (!assembly.is_empty()).then(|| assembly.to_string())
}

/// Where a parent holds a child: its kind and the field the child is in.
#[derive(Clone, Copy)]
struct Place<'p> {
    parent: &'p str,
    field: Option<&'p str>,
}

/// The context a name node of `kind` is written in at `place`, when it is a type name the lookup
/// reads: see [`CSharpNameContext`]. A name inside a qualified name, a generic name or a
/// directive is read with the name holding it.
fn use_context(kind: &str, place: Place<'_>) -> Option<CSharpNameContext> {
    match (place.parent, place.field) {
        ("using_directive" | "qualified_name" | "generic_name" | "alias_qualified_name", _) => None,
        (_, Some("type" | "returns")) => Some(CSharpNameContext::Type),
        ("as_expression" | "is_expression", Some("right")) => Some(CSharpNameContext::Type),
        ("base_list" | "type_argument_list" | "explicit_interface_specifier", None) => {
            Some(CSharpNameContext::Type)
        }
        ("attribute", Some("name")) => Some(CSharpNameContext::Attribute),
        ("member_access_expression", Some("expression"))
            if matches!(kind, "identifier" | "generic_name") =>
        {
            Some(CSharpNameContext::Receiver)
        }
        _ => None,
    }
}

/// Whether an identifier at `place` declares a local, parameter, pattern, range or loop
/// variable (or a field, which shadows a receiver the same way). Query clauses spell their
/// variable without a field, so every identifier directly in one counts: a name read as a
/// variable that is not one only keeps a receiver out of the lookup.
fn declares_variable(place: Place<'_>) -> bool {
    matches!(
        (place.parent, place.field),
        (
            "variable_declarator"
                | "parameter"
                | "catch_declaration"
                | "declaration_expression"
                | "declaration_pattern"
                | "from_clause"
                | "tuple_element"
                | "var_pattern"
                | "recursive_pattern"
                | "list_pattern"
                | "tuple_pattern"
                | "parenthesized_variable_designation"
                | "bracketed_parameter_list"
                | "parameter_list",
            Some("name"),
        ) | ("foreach_statement", Some("left"))
            | ("join_clause" | "let_clause" | "query_continuation", None)
    )
}

/// Whether a syntax error stands where a `using` directive may: in the compilation unit or a
/// namespace body, before its first type or namespace declaration. C# allows a directive only
/// there, and recovery can misread one there into something else (a `using` swallowed into a
/// top-level statement spells no `using` in any error node), so an error anywhere in that zone
/// may hide one; an error after it, inside a declaration, cannot.
fn directive_zone_has_error(list: Node<'_>) -> bool {
    let mut in_zone = true;
    let mut cursor = list.walk();
    for child in list.named_children(&mut cursor) {
        let kind = child.kind();
        if kind == "namespace_declaration" {
            // Each namespace body has a zone of its own.
            in_zone = false;
            if child
                .child_by_field_name("body")
                .is_some_and(directive_zone_has_error)
            {
                return true;
            }
        } else if kind == FILE_SCOPED_NAMESPACE {
            // Directives may follow a file-scoped namespace: the zone goes on.
        } else if is_type_declaration(kind) {
            in_zone = false;
        } else if in_zone && child.has_error() {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use crate::parse_file;
    use open_kioku_core::csharp::{
        CSharpFileFacts, CSharpNameContext, CSharpUsing, CSharpUsingKind,
    };
    use open_kioku_core::{File, FileId, Language, RepositoryId, ScopeId, SyntaxFacts};

    fn file(path: &str) -> File {
        File {
            id: FileId::new(path),
            repository_id: RepositoryId::new("repo"),
            path: path.into(),
            language: Language::CSharp,
            size_bytes: 0,
            content_hash: "hash".into(),
            is_generated: false,
            is_vendor: false,
            generated_by: None,
        }
    }

    fn parse(path: &str, source: &str) -> SyntaxFacts {
        parse_file(&file(path), source).expect("C# source parses")
    }

    fn names(facts: &SyntaxFacts) -> &CSharpFileFacts {
        facts.csharp.as_ref().expect("a C# file records its names")
    }

    /// The scopes enclosing `scope`, innermost first, by kind and the name of what owns them.
    fn chain(facts: &SyntaxFacts, scope: &ScopeId) -> Vec<String> {
        let mut chain = Vec::new();
        let mut current = facts.scopes.iter().find(|candidate| candidate.id == *scope);
        while let Some(scope) = current {
            let owner = scope
                .owner_symbol_id
                .as_ref()
                .and_then(|owner| facts.symbols.iter().find(|symbol| symbol.id == *owner))
                .map(|symbol| symbol.qualified_name.clone())
                .unwrap_or_default();
            chain.push(format!("{:?} {owner}", scope.kind));
            current = scope.parent_id.as_ref().and_then(|parent| {
                facts
                    .scopes
                    .iter()
                    .find(|candidate| candidate.id == *parent)
            });
        }
        chain
    }

    /// `(namespace, kind, target, alias, global, rooted, extern alias, line)` of a directive.
    type Directive = (
        String,
        CSharpUsingKind,
        String,
        Option<String>,
        bool,
        bool,
        Option<String>,
        u32,
    );

    /// Each directive of the file, as a [`Directive`].
    fn directives(facts: &SyntaxFacts) -> Vec<Directive> {
        names(facts)
            .usings
            .iter()
            .map(|using: &CSharpUsing| {
                (
                    using.namespace.clone(),
                    using.kind,
                    using.target.clone(),
                    using.alias.clone(),
                    using.global,
                    using.rooted,
                    using.extern_alias.clone(),
                    using.line,
                )
            })
            .collect()
    }

    #[test]
    fn using_directives_are_read_with_their_kind_block_and_spelling() {
        use CSharpUsingKind::{Alias, Namespace, Static};
        let facts = parse(
            "Page.cs",
            "extern alias Legacy;\n\
             global using System;\n\
             global using static System.Math;\n\
             global using Json = Vendor.Serialization;\n\
             using global::Acme.Ledger;\n\
             using Legacy::Acme.Old;\n\
             using Numbers = System.Collections.Generic.List<int>;\n\
             namespace Acme.Web;\n\
             using Acme.Billing;\n\
             class Page { }\n",
        );
        let none = None::<String>;
        assert_eq!(
            directives(&facts),
            vec![
                (
                    String::new(),
                    Namespace,
                    "System".into(),
                    none.clone(),
                    true,
                    false,
                    None,
                    2
                ),
                (
                    String::new(),
                    Static,
                    "System.Math".into(),
                    None,
                    true,
                    false,
                    None,
                    3
                ),
                (
                    String::new(),
                    Alias,
                    "Vendor.Serialization".into(),
                    Some("Json".into()),
                    true,
                    false,
                    None,
                    4
                ),
                (
                    String::new(),
                    Namespace,
                    "Acme.Ledger".into(),
                    None,
                    false,
                    true,
                    None,
                    5
                ),
                (
                    String::new(),
                    Namespace,
                    "Acme.Old".into(),
                    None,
                    false,
                    false,
                    Some("Legacy".into()),
                    6
                ),
                // An alias of a constructed type names the generic type.
                (
                    String::new(),
                    Alias,
                    "System.Collections.Generic.List".into(),
                    Some("Numbers".into()),
                    false,
                    false,
                    None,
                    7
                ),
                // After a file-scoped namespace a directive is that namespace's.
                (
                    "Acme.Web".into(),
                    Namespace,
                    "Acme.Billing".into(),
                    None,
                    false,
                    false,
                    None,
                    9
                ),
            ]
        );
        let usings = &names(&facts).usings;
        assert_eq!(chain(&facts, &usings[0].scope_id), vec!["File "]);
        assert_eq!(
            chain(&facts, &usings[6].scope_id),
            vec!["Namespace Acme::Web", "File "]
        );
        // A directive names no type: nothing in one is a use.
        assert!(
            names(&facts).uses.iter().all(|use_| !matches!(
                use_.name.as_str(),
                "System" | "Vendor" | "Acme" | "List" | "Numbers" | "Json"
            )),
            "{:?}",
            names(&facts).uses
        );
    }

    #[test]
    fn a_directive_and_a_name_carry_the_namespace_block_they_stand_in() {
        let facts = parse(
            "Core.cs",
            "using Acme.Shared;\nnamespace Acme\n{\n    using Acme.Util;\n    namespace Ledger.Core\n    {\n        using Rules = Acme.Rules;\n        class A { Entry e; }\n    }\n}\nnamespace Other\n{\n    class B { Entry e; }\n}\n",
        );
        let read = names(&facts);
        let placed = read
            .usings
            .iter()
            .map(|using| (using.namespace.as_str(), using.target.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            placed,
            vec![
                ("", "Acme.Shared"),
                ("Acme", "Acme.Util"),
                ("Acme.Ledger.Core", "Acme.Rules")
            ]
        );
        assert_eq!(
            chain(&facts, &read.usings[2].scope_id),
            vec!["Namespace Acme::Ledger::Core", "Namespace Acme", "File "]
        );
        let entries = read
            .uses
            .iter()
            .filter(|use_| use_.name == "Entry")
            .map(|use_| chain(&facts, &use_.scope_id))
            .collect::<Vec<_>>();
        // Each `Entry` is looked up from inside its own type, and only the first is inside the
        // blocks holding `Acme.Util` and the alias.
        assert_eq!(
            entries,
            vec![
                vec![
                    "Class Acme::Ledger::Core::A",
                    "Namespace Acme::Ledger::Core",
                    "Namespace Acme",
                    "File "
                ],
                vec!["Class Other::B", "Namespace Other", "File "],
            ]
        );
    }

    #[test]
    fn type_names_are_read_where_only_a_type_can_stand() {
        use CSharpNameContext::{Attribute, Receiver, Type};
        let facts = parse(
            "Page.cs",
            r#"namespace Acme.Web;
[Serializable, Acme.Marker]
public class Page<TModel> : Base<TModel>, IPage where TModel : Model
{
    private Entry? entry = new Entry();
    public Outer.Inner Nested { get; }
    public IList<Statement> Items(Line[] lines, out Ledger ledger) => Rules.Run<Rule>(Status.Active);
    void M(object o)
    {
        var x = (Cast)o;
        if (o is Pattern p) { }
        var t = typeof(Generic<,>);
        foreach (Item item in items) { }
        var y = o as AsType;
        var z = default(DefaultType);
        try { } catch (LedgerException ex) { }
        global::Acme.Full.Thing.Create();
        Legacy::Acme.Old.Thing.Create();
        nameof(NotAUse);
        Run(Plain);
    }
}
"#,
        );
        let mut uses = names(&facts)
            .uses
            .iter()
            .map(|use_| {
                (
                    use_.name.clone(),
                    use_.next.clone(),
                    use_.context,
                    use_.line,
                )
            })
            .collect::<Vec<_>>();
        uses.sort_by_key(|(name, _, _, line)| (*line, name.clone()));
        let at = |name: &str, context, line| (name.to_string(), None, context, line);
        let mut expected = vec![
            at("Serializable", Attribute, 2),
            ("Acme".into(), Some("Marker".into()), Attribute, 2),
            at("Base", Type, 3),
            at("TModel", Type, 3),
            at("IPage", Type, 3),
            at("Model", Type, 3),
            at("Entry", Type, 5),
            ("Outer".into(), Some("Inner".into()), Type, 6),
            at("IList", Type, 7),
            at("Statement", Type, 7),
            at("Line", Type, 7),
            at("Ledger", Type, 7),
            at("Rules", Receiver, 7),
            at("Rule", Type, 7),
            at("Status", Receiver, 7),
            at("Cast", Type, 10),
            at("Pattern", Type, 11),
            at("Generic", Type, 12),
            at("Item", Type, 13),
            at("AsType", Type, 14),
            at("DefaultType", Type, 15),
            at("LedgerException", Type, 16),
        ];
        expected.sort_by_key(|(name, _, _, line)| (*line, name.clone()));
        assert_eq!(uses, expected);
        let read = names(&facts);
        assert_eq!(read.type_parameters, vec!["TModel".to_string()]);
        for variable in [
            "entry", "lines", "ledger", "o", "x", "p", "t", "item", "y", "z", "ex",
        ] {
            assert!(
                read.variables.contains(&variable.to_string()),
                "{variable} in {:?}",
                read.variables
            );
        }
    }

    #[test]
    fn a_base_list_is_read_from_outside_the_type_it_belongs_to() {
        let facts = parse(
            "Entry.cs",
            "namespace Acme;\npublic class Entry : Base\n{\n    class Nested : Entry { Inner i; }\n}\n",
        );
        let scope_of = |name: &str| {
            let use_ = names(&facts)
                .uses
                .iter()
                .find(|use_| use_.name == name)
                .unwrap_or_else(|| panic!("{name} is a use"));
            chain(&facts, &use_.scope_id)
        };
        assert_eq!(scope_of("Base"), vec!["Namespace Acme", "File "]);
        // A nested type's base list is read in the type around it.
        assert_eq!(
            scope_of("Entry"),
            vec!["Class Acme::Entry", "Namespace Acme", "File "]
        );
        assert_eq!(
            scope_of("Inner"),
            vec![
                "Class Acme::Entry::Nested",
                "Class Acme::Entry",
                "Namespace Acme",
                "File "
            ]
        );
    }

    #[test]
    fn a_use_is_kept_once_per_place_at_its_first_line() {
        let facts = parse(
            "Twice.cs",
            "class Twice\n{\n    Entry a;\n    Entry b;\n    void M() { Entry.Make(); Entry.Make(); }\n}\n",
        );
        let written = names(&facts)
            .uses
            .iter()
            .map(|use_| (use_.name.as_str(), use_.context, use_.line))
            .collect::<Vec<_>>();
        assert_eq!(
            written,
            vec![
                ("Entry", CSharpNameContext::Type, 3),
                ("Entry", CSharpNameContext::Receiver, 5),
            ]
        );
    }

    #[test]
    fn nothing_inside_an_error_node_is_read_for_names() {
        let facts = parse(
            "Broken.cs",
            "using Acme.Ledger;\nnamespace Acme;\npublic class Broken\n{\n    public void Lost() { if (x { Entry e; }\n",
        );
        let read = names(&facts);
        assert_eq!(read.usings.len(), 1);
        assert!(
            read.uses.iter().all(|use_| use_.name != "Entry"),
            "{:?}",
            read.uses
        );
    }

    #[test]
    fn friend_assemblies_are_read_without_their_key() {
        let facts = parse(
            "AssemblyInfo.cs",
            "using System.Runtime.CompilerServices;\n[assembly: InternalsVisibleTo(\"Acme.Tests\")]\n[assembly: System.Runtime.CompilerServices.InternalsVisibleToAttribute(\"Acme.Bench, PublicKey=0024\")]\n[assembly: InternalsVisibleTo(\"Acme.Signed, PublicKey=\" +\n    \"0024\" + \"0480\")]\n[assembly: Other(\"Acme.Nope\")]\n",
        );
        assert_eq!(
            names(&facts).internals_visible_to,
            vec![
                "Acme.Bench".to_string(),
                "Acme.Signed".to_string(),
                "Acme.Tests".to_string()
            ]
        );
    }

    #[test]
    fn an_error_records_the_types_it_may_hide_and_whether_a_directive_may_be_missing() {
        // What the error may declare, by simple name: one whose place the text settles, or
        // that may be anywhere.
        let lost = |facts: &SyntaxFacts| {
            let unread = facts.csharp_unread.clone().unwrap_or_default();
            let mut names = unread.types.clone();
            names.extend(unread.placed_types.iter().map(|lost| {
                lost.qualified_name
                    .rsplit("::")
                    .next()
                    .unwrap_or_default()
                    .to_string()
            }));
            names
        };
        // An error in a method body stands after the directives, and may still hide a type
        // written after it: recovery can read a declaration after it as a statement.
        let body = parse(
            "Body.cs",
            "using Acme.Ledger;\nnamespace Acme.Web;\npublic class Page\n{\n    void M() { if (x { }\n    public class Entry { }\n}\n",
        );
        assert!(body.syntax_errors);
        assert!(!names(&body).hidden_directives);
        for name in ["Page", "Entry"] {
            assert!(
                lost(&body).iter().any(|lost| lost == name),
                "{name}: {:?}",
                body.csharp_unread
            );
        }
        // A file without errors hides nothing.
        let clean = parse("Clean.cs", "namespace Acme.Web;\npublic class Page { }\n");
        assert!(clean.csharp_unread.is_none());
        // Recovery swallowed the namespace declarations themselves: `Page` may be lost.
        let declarations = parse(
            "Broken.cs",
            "namespace Acme\n{\n    namespace Web\n    {\n        public class Page { public void Lost() { if (x { }\n    }\n}\n",
        );
        assert!(
            lost(&declarations).iter().any(|name| name == "Page"),
            "{:?}",
            declarations.csharp_unread
        );
        // A `using` recovery misreads into a top-level statement spells no `using` in any error
        // node, but the error stands where directives do.
        let directive = parse(
            "Directive.cs",
            "using Acme.Ledger;\nusing using Acme.Billing;\nnamespace Acme.Web;\npublic class Page { }\n",
        );
        assert!(names(&directive).hidden_directives);
        // So does one in a namespace body, before its first type.
        let nested = parse(
            "Nested.cs",
            "namespace Acme\n{\n    using using Acme.Billing;\n    class Page { }\n}\n",
        );
        assert!(names(&nested).hidden_directives);
    }

    #[test]
    fn a_namespace_declared_in_an_if_region_is_recorded() {
        let wrapped = parse(
            "Page.cs",
            "#if NET8_0\nnamespace Acme.Web;\npublic class Page { }\n#endif\n",
        );
        assert!(names(&wrapped).conditional_namespace);
        let block = parse(
            "Page.cs",
            "#if NET8_0\nnamespace Acme.Web\n{\n    public class Page { }\n}\n#endif\n",
        );
        assert!(!names(&block).conditional_namespace);
        let plain = parse(
            "Page.cs",
            "namespace Acme.Web;\n#if NET8_0\npublic class Page { }\n#endif\n",
        );
        assert!(!names(&plain).conditional_namespace);
    }

    #[test]
    fn what_an_if_region_holds_is_conditional() {
        let facts = parse(
            "Page.cs",
            "using System;\n#if NET6\nusing Acme.Modern;\n#else\nusing Acme.Legacy;\n#endif\nnamespace Acme.Web\n{\n#if !NET7\n    internal sealed class Polyfill { }\n#endif\n    public class Page\n    {\n#if DEBUG\n        private Entry entry;\n#elif TRACE\n        private Line line;\n#endif\n        private Kept kept;\n    }\n}\n",
        );
        let read = names(&facts);
        let usings = read
            .usings
            .iter()
            .map(|using| (using.target.as_str(), using.conditional))
            .collect::<Vec<_>>();
        assert_eq!(
            usings,
            vec![
                ("System", false),
                ("Acme.Modern", true),
                ("Acme.Legacy", true)
            ]
        );
        let uses = read
            .uses
            .iter()
            .map(|use_| (use_.name.as_str(), use_.conditional))
            .collect::<Vec<_>>();
        assert_eq!(uses, vec![("Entry", true), ("Line", true), ("Kept", false)]);
        let conditional = read
            .conditional_types
            .iter()
            .filter_map(|id| facts.symbols.iter().find(|symbol| symbol.id == *id))
            .map(|symbol| symbol.qualified_name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(conditional, vec!["Acme::Web::Polyfill"]);
    }

    #[test]
    fn other_languages_record_no_csharp_names() {
        let java = File {
            language: Language::Java,
            ..file("Entry.java")
        };
        let facts = parse_file(&java, "class Entry {}\n").expect("parses");
        assert!(facts.csharp.is_none());
    }
}
