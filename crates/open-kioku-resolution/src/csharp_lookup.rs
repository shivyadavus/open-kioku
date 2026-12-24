//! What C# member lookup reads through a type's bases (C# spec, "Member lookup"): the nested
//! types a derived type inherits, and the methods of a name a base declares beside the derived
//! type's own. A lookup that would need a base the repository does not hold is reported as open,
//! never answered from the types that are left.

use crate::index::SymbolIndex;
use crate::inheritance::InheritanceIndex;
use open_kioku_core::{EvidenceSourceType, Language, Symbol, SymbolId, SymbolKind, Visibility};
use open_kioku_semantic_model::{SemanticRepository, GLOB_IMPORT_LOCAL_NAME};
use std::collections::BTreeSet;

/// The C# types declared under one qualified name: the parts of a partial type, or types the
/// qualified name cannot tell apart (`Entry` and `Entry<T>`).
pub(crate) fn csharp_types_at(symbols: &SymbolIndex, qualified: &str) -> Vec<SymbolId> {
    symbols
        .by_qualified
        .get(qualified)
        .into_iter()
        .flatten()
        .filter(|id| {
            symbols.get(id).is_some_and(|symbol| {
                symbol.language == Language::CSharp
                    && matches!(
                        symbol.kind,
                        SymbolKind::Class | SymbolKind::Interface | SymbolKind::Trait
                    )
            })
        })
        .cloned()
        .collect()
}

/// Whether the types under one qualified name are one type: a single declaration, or parts that
/// each say `partial`. `Entry` beside `Entry<T>` is two types the qualified name does not tell
/// apart.
fn one_type(symbols: &SymbolIndex, ids: &[SymbolId]) -> bool {
    ids.len() == 1
        || (!ids.is_empty()
            && ids.iter().all(|id| {
                symbols
                    .get(id)
                    .is_some_and(|symbol| header_words(symbol).any(|word| word == "partial"))
            }))
}

/// The words of a type's header before its name: its modifiers and its kind.
fn header_words(symbol: &Symbol) -> impl Iterator<Item = &str> {
    let name = symbol.name.as_str();
    symbol
        .signature
        .as_deref()
        .unwrap_or_default()
        .split(|c: char| c.is_whitespace() || c == '<' || c == '(' || c == ':')
        .take_while(move |word| *word != name)
}

/// Whether `method` is a member of a C# 14 extension block (`extension(Entry e) { .. }`), which
/// the parser records as a member of the static class declaring the block. A static class holds
/// only static members besides those, so a method of one that does not say `static` is such a
/// member. Any part of the class saying `static` makes it static.
pub(crate) fn is_extension_block_member(symbols: &SymbolIndex, method: &Symbol) -> bool {
    if method.language != Language::CSharp
        || !matches!(method.kind, SymbolKind::Method | SymbolKind::Function)
        || header_words(method).any(|word| word == "static")
    {
        return false;
    }
    let Some(owner) = method
        .parent_symbol_id
        .as_ref()
        .and_then(|id| symbols.get(id))
    else {
        return false;
    };
    owner.kind == SymbolKind::Class
        && csharp_types_at(symbols, &owner.qualified_name)
            .iter()
            .filter_map(|id| symbols.get(id))
            .any(|part| header_words(part).any(|word| word == "static"))
}

/// Why a C# call through a receiver, inside `within`, may bind an extension method the index
/// never read: a type of a file the parser read by pattern only may be a static class
/// declaring one of any name, and it is in scope when its namespace encloses the call or a
/// file opens it (a `global using` opens it for every file).
pub(crate) fn unread_extension_doubt(
    repository: &SemanticRepository,
    symbols: &SymbolIndex,
    within: &str,
    name: &str,
) -> Option<String> {
    let opened = |namespace: &str| {
        repository
            .imports
            .by_file_local_name
            .iter()
            .any(|((_, local), bindings)| {
                local == GLOB_IMPORT_LOCAL_NAME
                    && bindings
                        .iter()
                        .any(|binding| binding.source_module.replace('.', "::") == namespace)
            })
    };
    let visible = |namespace: &str| {
        namespace.is_empty()
            || within == namespace
            || within.starts_with(&format!("{namespace}::"))
            || opened(namespace)
    };
    symbols
        .csharp_unread_types
        .iter()
        .find(|(_, namespace)| visible(namespace))
        .and_then(|(id, _)| symbols.get(id))
        .map(|unread| {
            format!(
                "`{}` was read by pattern only, and may declare an extension `{name}`",
                unread.qualified_name
            )
        })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    Class,
    Struct,
    Interface,
}

fn shape(symbol: &Symbol) -> Shape {
    if symbol.kind == SymbolKind::Interface {
        Shape::Interface
    } else if header_words(symbol).any(|word| word == "struct") {
        Shape::Struct
    } else {
        Shape::Class
    }
}

/// Interfaces of the .NET base class library, by simple name. A class whose first base list
/// entry is one of these, and not a type of the repository, has no base class outside the
/// repository: an interface adds no member to a class's lookup.
const BASE_LIBRARY_INTERFACES: &[&str] = &[
    "IAsyncDisposable",
    "IAsyncEnumerable",
    "IAsyncEnumerator",
    "ICloneable",
    "ICollection",
    "IComparable",
    "IComparer",
    "IConvertible",
    "ICustomFormatter",
    "IDictionary",
    "IDisposable",
    "IEnumerable",
    "IEnumerator",
    "IEqualityComparer",
    "IEquatable",
    "IFormatProvider",
    "IFormattable",
    "IList",
    "INotifyCollectionChanged",
    "INotifyPropertyChanged",
    "INotifyPropertyChanging",
    "IObservable",
    "IObserver",
    "IParsable",
    "IProgress",
    "IReadOnlyCollection",
    "IReadOnlyDictionary",
    "IReadOnlyList",
    "IReadOnlySet",
    "ISerializable",
    "IServiceProvider",
    "ISet",
    "ISpanFormattable",
    "ISpanParsable",
    "IStructuralComparable",
    "IStructuralEquatable",
    "IUtf8SpanFormattable",
];

/// Whether a base list entry no repository type answers to names a base library interface:
/// written bare or under a `System` namespace.
fn names_base_library_interface(written: &str) -> bool {
    let (qualifier, name) = match written.trim_start_matches("global::").rsplit_once('.') {
        Some((qualifier, name)) => (Some(qualifier), name),
        None => (None, written),
    };
    qualifier.is_none_or(|qualifier| qualifier == "System" || qualifier.starts_with("System."))
        && BASE_LIBRARY_INTERFACES.contains(&name)
}

/// The base types C# member lookup in a type reads after the type itself.
pub(crate) struct BaseChain {
    /// Nearest first; each depth holds every part of each type at it. A class reads its base
    /// class chain, an interface its base interfaces, a struct neither.
    pub(crate) depths: Vec<Vec<SymbolId>>,
    /// A base the lookup reads is not one type of the repository: outside it, or a name the
    /// repository has several types of. What it declares is unknown.
    pub(crate) open: bool,
}

/// The [`BaseChain`] of `type_id`, with each of its parts. A class's base class is its first base
/// list entry when that names a class: C# requires the base class first. An entry no repository
/// type answers to may be a class, unless it names a base library interface.
pub(crate) fn base_chain(
    repository: &SemanticRepository,
    symbols: &SymbolIndex,
    inheritance: &InheritanceIndex,
    type_id: &SymbolId,
) -> BaseChain {
    let mut chain = BaseChain {
        depths: Vec::new(),
        open: false,
    };
    let Some(start) = symbols.get(type_id) else {
        return chain;
    };
    let mut seen = BTreeSet::from([start.qualified_name.clone()]);
    let mut frontier = vec![start.qualified_name.clone()];
    while !frontier.is_empty() && chain.depths.len() < 64 {
        let mut next = Vec::new();
        for qualified in &frontier {
            for part_id in csharp_types_at(symbols, qualified) {
                let Some(part) = symbols.get(&part_id) else {
                    continue;
                };
                // A base read by pattern only has members and bases nobody read.
                if part.provenance == EvidenceSourceType::Heuristic && part_id != *type_id {
                    chain.open = true;
                }
                let part_shape = shape(part);
                if part_shape == Shape::Struct {
                    continue;
                }
                for edge in inheritance
                    .edges_by_child
                    .get(&part_id)
                    .into_iter()
                    .flatten()
                {
                    if part_shape == Shape::Class && edge.order != 0 {
                        continue;
                    }
                    let target = match &edge.parent_id {
                        Some(parent) => symbols
                            .get(parent)
                            .map(|symbol| symbol.qualified_name.clone()),
                        None => settled_base(repository, symbols, part, &edge.parent_name),
                    };
                    let Some(target) = target.filter(|target| target != qualified) else {
                        if !(part_shape == Shape::Class
                            && names_base_library_interface(&edge.parent_name))
                        {
                            chain.open = true;
                        }
                        continue;
                    };
                    let target_is_interface = csharp_types_at(symbols, &target).iter().any(|id| {
                        symbols
                            .get(id)
                            .is_some_and(|symbol| symbol.kind == SymbolKind::Interface)
                    });
                    // A class whose first entry is an interface derives from `object` alone.
                    if part_shape == Shape::Class && target_is_interface {
                        continue;
                    }
                    if seen.insert(target.clone()) {
                        next.push(target);
                    }
                }
            }
        }
        if !next.is_empty() {
            chain.depths.push(
                next.iter()
                    .flat_map(|qualified| csharp_types_at(symbols, qualified))
                    .collect(),
            );
        }
        frontier = next;
    }
    chain
}

/// The qualified name of the one type a base list entry the index left unbound names: the parts
/// of a partial type, which share a qualified name. `None` when it names no repository type, or
/// several.
fn settled_base(
    repository: &SemanticRepository,
    symbols: &SymbolIndex,
    child: &Symbol,
    written: &str,
) -> Option<String> {
    let container = child
        .qualified_name
        .rsplit_once("::")
        .map(|(container, _)| container)
        .unwrap_or_default();
    let found = crate::context::csharp_types_named(
        repository,
        symbols,
        None,
        &child.file_id,
        container,
        written,
    )
    .into_iter()
    .map(|(id, _)| id)
    .filter(|id| id != &child.id)
    .collect::<Vec<_>>();
    let qualified = symbols.get(found.first()?)?.qualified_name.clone();
    let all = csharp_types_at(symbols, &qualified);
    (found.iter().all(|id| all.contains(id)) && one_type(symbols, &all)).then_some(qualified)
}

/// What a type's bases contribute to looking `name` up as a type inside it.
pub(crate) enum InheritedTypes {
    /// The nested types of the name the nearest base that has one declares.
    Found(Vec<SymbolId>),
    /// No repository base has one, and a base outside the repository may.
    Open,
    /// No base has one.
    Absent,
}

/// The nested types called `name` the type `owner` (a qualified name) inherits: C# reads them
/// right after the type's own nested types, before anything around the type (C# spec,
/// "Namespace and type names"). A `private` nested type of a base is not inherited.
pub(crate) fn inherited_nested_types(
    repository: &SemanticRepository,
    symbols: &SymbolIndex,
    inheritance: &InheritanceIndex,
    owner: &str,
    name: &str,
) -> InheritedTypes {
    let owners = csharp_types_at(symbols, owner);
    let Some(first) = owners.first() else {
        return InheritedTypes::Absent;
    };
    let chain = base_chain(repository, symbols, inheritance, first);
    for depth in &chain.depths {
        let bases = depth
            .iter()
            .filter_map(|id| symbols.get(id))
            .map(|symbol| symbol.qualified_name.clone())
            .collect::<BTreeSet<_>>();
        let found = bases
            .iter()
            .flat_map(|base| csharp_types_at(symbols, &format!("{base}::{name}")))
            .filter(|id| {
                symbols
                    .get(id)
                    .is_some_and(|symbol| symbol.visibility != Visibility::Private)
            })
            .collect::<Vec<_>>();
        if !found.is_empty() {
            return InheritedTypes::Found(found);
        }
    }
    if chain.open {
        InheritedTypes::Open
    } else {
        InheritedTypes::Absent
    }
}

/// The members of `System.Object`, which every class, struct and interface type has.
const OBJECT_MEMBERS: &[&str] = &[
    "Equals",
    "Finalize",
    "GetHashCode",
    "GetType",
    "MemberwiseClone",
    "ReferenceEquals",
    "ToString",
];

/// Why a call of `name` that member lookup in `type_id` finds as `members`, the type's own
/// methods of the name, may bind another method, with the methods it may bind instead; `None`
/// when no other can be chosen.
///
/// No argument is read, so overload resolution is not run: every method of the name the lookup
/// can reach beside the type's own is a candidate. A method hides a base method only when it has
/// the same parameter types (C# spec, "Hiding through inheritance"), so a base's `M(string)`
/// stays beside a derived `override M(char)`; another part of a partial type adds its own; a base
/// outside the repository may declare one; and `System.Object` declares `Equals`, `ToString`,
/// `GetHashCode` and `GetType`, which only an `override` takes the place of. A constructor, and a
/// field, property or event of the name, are read as before.
pub(crate) fn member_doubt(
    repository: &SemanticRepository,
    symbols: &SymbolIndex,
    inheritance: &InheritanceIndex,
    type_id: &SymbolId,
    name: &str,
    members: &[SymbolId],
) -> Option<(Vec<SymbolId>, String)> {
    let owner = symbols.get(type_id)?;
    if owner.language != Language::CSharp || owner.name == name {
        return None;
    }
    let methods = members
        .iter()
        .filter_map(|id| symbols.get(id))
        .filter(|symbol| matches!(symbol.kind, SymbolKind::Method | SymbolKind::Function))
        .collect::<Vec<_>>();
    if methods.is_empty() {
        return None;
    }

    // Another `partial` part's methods are the type's own. A declaration of the qualified name
    // that is not `partial` is another type (another project's, or another `#if` arm's).
    let partial = |symbol: &Symbol| header_words(symbol).any(|word| word == "partial");
    let mut others = Vec::new();
    if partial(owner) {
        for part in csharp_types_at(symbols, &owner.qualified_name) {
            if !symbols.get(&part).is_some_and(partial) {
                continue;
            }
            for method in methods_named(symbols, &part, name) {
                if !members.contains(&method.id) {
                    others.push(method.id.clone());
                }
            }
        }
    }
    let mut hidden = methods
        .iter()
        .filter_map(|method| parameter_types(method))
        .collect::<BTreeSet<_>>();
    let chain = base_chain(repository, symbols, inheritance, type_id);
    for depth in &chain.depths {
        let mut declared = Vec::new();
        for base in depth {
            for method in methods_named(symbols, base, name) {
                if method.visibility == Visibility::Private {
                    continue;
                }
                let parameters = parameter_types(method);
                if !parameters
                    .as_ref()
                    .is_some_and(|parameters| hidden.contains(parameters))
                {
                    others.push(method.id.clone());
                }
                declared.extend(parameters);
            }
        }
        hidden.extend(declared);
    }
    others.sort_by(|left, right| left.0.cmp(&right.0));
    others.dedup();
    if !others.is_empty() {
        return Some((
            others,
            format!("another `{name}` the lookup reaches may be the overload C# chooses"),
        ));
    }
    if chain.open {
        return Some((
            Vec::new(),
            format!("a base type outside the repository may declare a `{name}` overload resolution prefers"),
        ));
    }
    if OBJECT_MEMBERS.contains(&name)
        && methods
            .iter()
            .any(|method| !header_words(method).any(|word| word == "override"))
    {
        return Some((
            Vec::new(),
            format!("`System.Object` declares `{name}` too, which overload resolution may prefer"),
        ));
    }
    None
}

fn methods_named<'s>(symbols: &'s SymbolIndex, type_id: &SymbolId, name: &str) -> Vec<&'s Symbol> {
    symbols
        .by_parent
        .get(type_id)
        .into_iter()
        .flatten()
        .filter_map(|id| symbols.get(id))
        .filter(|symbol| {
            symbol.name == name && matches!(symbol.kind, SymbolKind::Method | SymbolKind::Function)
        })
        .collect()
}

/// The parameter types a method's signature writes, with `ref`, `out` and `in`, which are part of
/// the signature, and without names, defaults, attributes, `this`, `params` and `scoped`.
/// `None` when the signature cannot be read.
fn parameter_types(method: &Symbol) -> Option<Vec<String>> {
    let signature = method.signature.as_deref()?;
    let name = method.name.as_str();
    let mut start = None;
    for (index, _) in signature.match_indices(name) {
        let before = signature[..index].chars().next_back();
        let after = signature[index + name.len()..].chars().next();
        if before.is_none_or(|c| c.is_whitespace() || c == '.') && matches!(after, Some('(' | '<'))
        {
            start = Some(index + name.len());
        }
    }
    let mut rest = &signature[start?..];
    if rest.starts_with('<') {
        rest = &rest[closing(rest, '<', '>')? + 1..];
    }
    let rest = rest.trim_start();
    if !rest.starts_with('(') {
        return None;
    }
    let list = &rest[1..closing(rest, '(', ')')?];
    let mut parameters = Vec::new();
    for parameter in split_top_level(list) {
        let parameter = parameter.trim();
        if parameter.is_empty() {
            continue;
        }
        let parameter = split_top_level_at(parameter, '=')
            .next()
            .unwrap_or(parameter);
        let mut words = parameter
            .split_whitespace()
            .filter(|word| !matches!(*word, "this" | "params" | "scoped"))
            .collect::<Vec<_>>();
        while words.first().is_some_and(|word| word.starts_with('[')) {
            words.remove(0);
        }
        words.pop();
        if words.is_empty() {
            return None;
        }
        parameters.push(words.concat());
    }
    Some(parameters)
}

/// The index of the bracket closing the one `text` starts with.
fn closing(text: &str, open: char, close: char) -> Option<usize> {
    let mut depth = 0usize;
    for (index, c) in text.char_indices() {
        if c == open {
            depth += 1;
        } else if c == close {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                return Some(index);
            }
        }
    }
    None
}

fn split_top_level(text: &str) -> impl Iterator<Item = &str> {
    split_top_level_at(text, ',')
}

/// `text` split at each `separator` outside brackets.
fn split_top_level_at(text: &str, separator: char) -> impl Iterator<Item = &str> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut from = 0;
    for (index, c) in text.char_indices() {
        match c {
            '<' | '(' | '[' | '{' => depth += 1,
            '>' | ')' | ']' | '}' => depth -= 1,
            _ if c == separator && depth == 0 => {
                parts.push(&text[from..index]);
                from = index + c.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&text[from..]);
    parts.into_iter()
}

#[cfg(test)]
mod tests {
    use super::*;
    use open_kioku_core::{Confidence, EvidenceSourceType, FileId};

    fn method(name: &str, signature: &str) -> Symbol {
        Symbol {
            id: SymbolId::new(name),
            name: name.into(),
            qualified_name: format!("Acme::Sink::{name}"),
            kind: SymbolKind::Method,
            file_id: FileId::new("src/Sink.cs"),
            range: None,
            language: Language::CSharp,
            confidence: Confidence::High,
            provenance: EvidenceSourceType::TreeSitter,
            module_id: None,
            parent_symbol_id: None,
            scope_id: None,
            signature: Some(signature.into()),
            visibility: Visibility::Public,
            alias_of: None,
        }
    }

    #[test]
    fn parameter_types_keep_what_the_signature_is_made_of() {
        let read = |name: &str, signature: &str| parameter_types(&method(name, signature));
        assert_eq!(read("Run", "public void Run()"), Some(vec![]));
        assert_eq!(
            read("Write", "public override void Write(char c)"),
            Some(vec!["char".to_string()])
        );
        assert_eq!(
            read(
                "Put",
                "public static (int a, int b) Put<T>(this Sink sink, Dictionary<string, T> map, ref int n, [Flag] int depth = 1, params string[] rest) where T : class"
            ),
            Some(vec![
                "Sink".to_string(),
                "Dictionary<string,T>".to_string(),
                "refint".to_string(),
                "int".to_string(),
                "string[]".to_string(),
            ])
        );
        assert_eq!(read("Flush", "void Flush"), None);
    }

    #[test]
    fn a_base_library_interface_is_named_bare_or_under_system() {
        assert!(names_base_library_interface("IDisposable"));
        assert!(names_base_library_interface("System.IDisposable"));
        assert!(names_base_library_interface(
            "global::System.Collections.Generic.IEnumerable"
        ));
        assert!(!names_base_library_interface("Vendor.IDisposable"));
        assert!(!names_base_library_interface("IHandler"));
    }
}
