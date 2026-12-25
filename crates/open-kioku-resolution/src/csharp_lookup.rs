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
        .take_while(move |word| {
            *word != name
                && !(word.contains(['@', '\\']) && open_kioku_core::csharp_name(word) == name)
        })
}

/// The constructors `new T(..)` may bind among `members`, the members of `type_id` named
/// `name`: a static constructor runs when the type is first used and no object creation calls
/// it, so a type whose only written constructor is static has `new T()` bind the parameterless
/// one its source does not write (C# spec, "Static constructors", "Default constructors").
/// Other members are kept as they are.
pub(crate) fn object_creation_candidates(
    symbols: &SymbolIndex,
    type_id: &SymbolId,
    name: &str,
    members: Vec<SymbolId>,
) -> Vec<SymbolId> {
    if symbols
        .get(type_id)
        .is_none_or(|owner| owner.language != Language::CSharp || owner.name != name)
    {
        return members;
    }
    members
        .into_iter()
        .filter(|id| {
            symbols.get(id).is_none_or(|member| {
                !(matches!(member.kind, SymbolKind::Method)
                    && header_words(member).any(|word| word == "static"))
            })
        })
        .collect()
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

/// Why a C# call of `name` through a receiver, inside `within`, may bind an extension method
/// the index never read: a file the parser read by pattern only writes the name where a method
/// declaration writes its name, and an extension method's `this` or an `extension` block, and
/// may declare its types where the call sees them.
///
/// The doubt is scoped by name and stays sound: every method declaration, a classic extension
/// method and a C# 14 extension block's member included, writes its name directly before its
/// parameter list or its type parameter list, and the pattern reader records every such name of
/// the file, in every `#if` branch (`CSharpUnread::methods`). Whatever type of the file holds the
/// method, its header read or not, nested by the reader or not, the name is there. C# finds an
/// extension method in a namespace that encloses the call or that a `using` opens, and a `using
/// static` opens one class of it; the file's namespaces are those it writes as file-scoped, and
/// any namespace where it writes a block, which may sit beside the global namespace.
pub(crate) fn unread_extension_doubt(
    repository: &SemanticRepository,
    symbols: &SymbolIndex,
    within: &str,
    name: &str,
) -> Option<String> {
    let opened = |namespace: &str| {
        let inside = format!("{namespace}::");
        repository
            .imports
            .by_file_local_name
            .iter()
            .any(|((_, local), bindings)| {
                local == GLOB_IMPORT_LOCAL_NAME
                    && bindings.iter().any(|binding| {
                        let target = binding
                            .source_module
                            .trim_start_matches("global::")
                            .replace('.', "::");
                        target == namespace || target.starts_with(&inside)
                    })
            })
    };
    let visible = |namespace: &str| {
        within == namespace || within.starts_with(&format!("{namespace}::")) || opened(namespace)
    };
    symbols
        .csharp_unread
        .by_pattern
        .iter()
        .find(|file| {
            file.extensions
                && file.methods.contains(name)
                && file
                    .namespaces
                    .as_ref()
                    .is_none_or(|namespaces| namespaces.iter().any(|namespace| visible(namespace)))
        })
        .map(|file| {
            format!(
                "`{}` was read by pattern only, and may declare an extension `{name}`",
                file.file_id.0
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
    /// The nearest depth (an index into `depths`) a base the chain cannot read may hold, or
    /// whose type may declare more than the index read: what is found there or further up may
    /// not be what C# finds first.
    pub(crate) open_at: Option<usize>,
}

/// The parts of the one type `id` is (#681): the declarations of its qualified name with as
/// many type parameters, compiled into a project its file is compiled into. `Base` and
/// `Base<T>`, or two projects' `Acme.Core.Base`, share a qualified name and are other types.
/// A declaration whose header the index did not read is taken as a part.
pub(crate) fn parts_of(
    repository: &SemanticRepository,
    symbols: &SymbolIndex,
    id: &SymbolId,
) -> Vec<SymbolId> {
    let Some(symbol) = symbols.get(id) else {
        return Vec::new();
    };
    let arity = crate::csharp_names::type_arity(symbol);
    let view = &repository.csharp;
    let projects = view.owners(&symbol.file_id);
    csharp_types_at(symbols, &symbol.qualified_name)
        .into_iter()
        .filter(|other| {
            other == id
                || symbols.get(other).is_some_and(|part| {
                    let same_arity = match (arity, crate::csharp_names::type_arity(part)) {
                        (Some(own), Some(theirs)) => own == theirs,
                        _ => true,
                    };
                    let theirs = view.owners(&part.file_id);
                    let same_project = !view.modelled
                        || (projects.is_empty() && theirs.is_empty())
                        || projects.iter().any(|project| theirs.contains(project));
                    same_arity && same_project
                })
        })
        .collect()
}

/// The type declaration `symbol`, a nested type, is written in: the owner of the scope it is
/// declared in, else the declaration of its container's qualified name in its file whose lines
/// hold it. `None` when neither says.
pub(crate) fn container_of(
    symbols: &SymbolIndex,
    scopes: Option<&crate::index::ScopeIndex>,
    symbol: &Symbol,
) -> Option<SymbolId> {
    let (qualified, _) = symbol.qualified_name.rsplit_once("::")?;
    let declared_in = scopes
        .zip(symbol.scope_id.as_ref())
        .and_then(|(scopes, scope)| scopes.get(scope))
        .and_then(|scope| scope.owner_symbol_id.as_ref())
        .filter(|owner| {
            symbols
                .get(owner)
                .is_some_and(|owner| owner.qualified_name == qualified)
        });
    if let Some(owner) = declared_in {
        return Some(owner.clone());
    }
    let lines = symbol.range.as_ref()?;
    csharp_types_at(symbols, qualified)
        .into_iter()
        .filter_map(|id| symbols.get(&id))
        .filter(|candidate| candidate.file_id == symbol.file_id)
        .filter_map(|candidate| {
            let range = candidate.range.as_ref()?;
            (range.start <= lines.start && lines.end <= range.end)
                .then(|| (range.end - range.start, candidate.id.clone()))
        })
        .min()
        .map(|(_, id)| id)
}

/// The [`BaseChain`] of `type_id`, with each of its parts. A class's base class is its first base
/// list entry when that names a class: C# requires the base class first. An entry no repository
/// type answers to may be a class, unless it names a base library interface.
///
/// The chain follows each base as the symbol the base list was bound to and the parts of that
/// one type ([`parts_of`]), never every type of its qualified name (#681).
pub(crate) fn base_chain(
    repository: &SemanticRepository,
    symbols: &SymbolIndex,
    inheritance: &InheritanceIndex,
    type_id: &SymbolId,
) -> BaseChain {
    let mut chain = BaseChain {
        depths: Vec::new(),
        open: false,
        open_at: None,
    };
    if symbols.get(type_id).is_none() {
        return chain;
    }
    let open_at = |chain: &mut BaseChain, depth: usize| {
        chain.open = true;
        chain.open_at = Some(chain.open_at.map_or(depth, |known| known.min(depth)));
    };
    let start = parts_of(repository, symbols, type_id);
    let mut seen = start.iter().cloned().collect::<BTreeSet<_>>();
    let mut frontier = vec![start];
    while !frontier.is_empty() && chain.depths.len() < 64 {
        // Where the bases of this frontier go, and where the frontier itself is (the type
        // itself before the first depth).
        let below = chain.depths.len();
        let here = below.saturating_sub(1);
        let mut next = Vec::<Vec<SymbolId>>::new();
        for current in &frontier {
            for part_id in current {
                let Some(part) = symbols.get(part_id) else {
                    continue;
                };
                // A base read by pattern only has members and bases nobody read.
                if part.provenance == EvidenceSourceType::Heuristic && part_id != type_id {
                    open_at(&mut chain, here);
                }
                let part_shape = shape(part);
                if part_shape == Shape::Struct {
                    continue;
                }
                for edge in inheritance
                    .edges_by_child
                    .get(part_id)
                    .into_iter()
                    .flatten()
                {
                    if part_shape == Shape::Class && edge.order != 0 {
                        continue;
                    }
                    let target = match &edge.parent_id {
                        Some(parent) => symbols.get(parent).map(|symbol| symbol.id.clone()),
                        None => settled_base(repository, symbols, part, &edge.parent_name),
                    };
                    let target = target
                        .map(|target| parts_of(repository, symbols, &target))
                        .filter(|target| {
                            !target.is_empty() && !target.iter().any(|id| current.contains(id))
                        });
                    let Some(target) = target else {
                        if !(part_shape == Shape::Class
                            && names_base_library_interface(&edge.parent_name))
                        {
                            open_at(&mut chain, below);
                        }
                        continue;
                    };
                    let target_is_interface = target.iter().any(|id| {
                        symbols
                            .get(id)
                            .is_some_and(|symbol| symbol.kind == SymbolKind::Interface)
                    });
                    // A class whose first entry is an interface derives from `object` alone.
                    if part_shape == Shape::Class && target_is_interface {
                        continue;
                    }
                    if !target.iter().any(|id| seen.contains(id)) {
                        seen.extend(target.iter().cloned());
                        next.push(target);
                    }
                }
            }
        }
        if !next.is_empty() {
            chain.depths.push(next.iter().flatten().cloned().collect());
        }
        frontier = next;
    }
    chain
}

/// The one type a base list entry the index left unbound names, as one of its parts. `None`
/// when it names no repository type, several, or one the lookup cannot settle.
fn settled_base(
    repository: &SemanticRepository,
    symbols: &SymbolIndex,
    child: &Symbol,
    written: &str,
) -> Option<SymbolId> {
    let container = child
        .qualified_name
        .rsplit_once("::")
        .map(|(container, _)| container)
        .unwrap_or_default();
    let answer = crate::context::csharp_types_named(
        repository,
        symbols,
        None,
        None,
        &child.file_id,
        child.scope_id.as_ref(),
        container,
        written,
    );
    // A base the lookup cannot settle is none the chain can read through (#681).
    if answer.doubt.is_some() {
        return None;
    }
    let found = answer
        .targets
        .into_iter()
        .map(|(id, _)| id)
        .filter(|id| id != &child.id)
        .collect::<Vec<_>>();
    let first = found.first()?;
    let parts = parts_of(repository, symbols, first);
    (found.iter().all(|id| parts.contains(id)) && one_type(symbols, &parts)).then(|| first.clone())
}

/// What a type's bases contribute to looking `name` up as a type inside it.
pub(crate) enum InheritedTypes {
    /// The nested types of the name the nearest base that has one declares, and whether a base
    /// the chain cannot read may declare one nearer, or the index could not tell which
    /// declaration holds one of them.
    Found(Vec<SymbolId>, bool),
    /// No repository base has one, and a base outside the repository may.
    Open,
    /// No base has one.
    Absent,
}

/// The nested types called `name` the type `owner` (one of its parts) inherits: C# reads them
/// right after the type's own nested types, before anything around the type (C# spec,
/// "Namespace and type names"). A `private` nested type of a base is not inherited.
///
/// The chain is walked by symbol from `owner`, and a nested type counts only when it is
/// declared in a part of a base the chain reached (#681): `Base<T>` inherits nothing `Base`
/// declares, nor one project's `Acme.Core.Base` what another project's does.
pub(crate) fn inherited_nested_types(
    repository: &SemanticRepository,
    symbols: &SymbolIndex,
    scopes: Option<&crate::index::ScopeIndex>,
    inheritance: &InheritanceIndex,
    owner: &SymbolId,
    name: &str,
) -> InheritedTypes {
    let chain = base_chain(repository, symbols, inheritance, owner);
    for (depth_index, depth) in chain.depths.iter().enumerate() {
        let parts = depth.iter().collect::<BTreeSet<_>>();
        let bases = depth
            .iter()
            .filter_map(|id| symbols.get(id))
            .map(|symbol| symbol.qualified_name.clone())
            .collect::<BTreeSet<_>>();
        let mut unplaced = false;
        let found = bases
            .iter()
            .flat_map(|base| csharp_types_at(symbols, &format!("{base}::{name}")))
            .filter(|id| {
                let Some(symbol) = symbols.get(id) else {
                    return false;
                };
                if symbol.visibility == Visibility::Private {
                    return false;
                }
                match container_of(symbols, scopes, symbol) {
                    Some(container) => parts.contains(&container),
                    None => {
                        unplaced = true;
                        true
                    }
                }
            })
            .collect::<Vec<_>>();
        if !found.is_empty() {
            let doubted = unplaced || chain.open_at.is_some_and(|open| open <= depth_index);
            return InheritedTypes::Found(found, doubted);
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
/// the same signature (C# spec, "Hiding through inheritance"): the same number of type
/// parameters and parameter types that are the same types, which `Reading::same_signature` proves or
/// leaves open. So a base's `M(string)` stays beside a derived `override M(char)`, and a base's
/// `Get<T>(string)` beside a derived `Get(string)`. Another part of a partial type adds its own;
/// a base outside the repository may declare one; `System.Object` declares `Equals`,
/// `ToString`, `GetHashCode` and `GetType`, which only an `override` takes the place of; and a
/// file read through syntax errors may have lost one ([`CSharpUnread`]). A constructor call
/// may bind a constructor the source does not write: a struct's parameterless one, a primary
/// constructor, or, from `caller` inside a record's own text, its copy constructor. A static
/// constructor is never one ([`object_creation_candidates`]). A field, property or event of the name is read
/// as before.
///
/// [`CSharpUnread`]: open_kioku_core::CSharpUnread
pub(crate) fn member_doubt(
    repository: &SemanticRepository,
    symbols: &SymbolIndex,
    inheritance: &InheritanceIndex,
    type_id: &SymbolId,
    name: &str,
    members: &[SymbolId],
    caller: Option<&SymbolId>,
) -> Option<(Vec<SymbolId>, String)> {
    let owner = symbols.get(type_id)?;
    if owner.language != Language::CSharp {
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
    if let Some(file) = symbols.csharp_unread.methods.get(name) {
        return Some((
            Vec::new(),
            format!(
                "`{}` was read through a syntax error, which may hide a declaration of `{name}`",
                file.0
            ),
        ));
    }
    let parts = csharp_types_at(symbols, &owner.qualified_name)
        .iter()
        .filter_map(|id| symbols.get(id))
        .collect::<Vec<_>>();
    if owner.name == name {
        // A record's copy constructor is `protected`, or `private` in a sealed record, and an
        // object creation reaches a `protected` constructor only inside its own type's text.
        let inside = caller.and_then(|id| symbols.get(id)).is_none_or(|caller| {
            caller
                .qualified_name
                .starts_with(&format!("{}::", owner.qualified_name))
        });
        return constructor_doubt(&parts, inside).map(|reason| (Vec::new(), reason));
    }

    // Another `partial` part's methods are the type's own. A declaration of the qualified name
    // that is not `partial` is another type (another project's, or another `#if` arm's).
    let partial = |symbol: &Symbol| header_words(symbol).any(|word| word == "partial");
    let mut others = Vec::new();
    if partial(owner) {
        for part in parts.iter().filter(|part| partial(part)) {
            for method in methods_named(symbols, &part.id, name) {
                if !members.contains(&method.id) {
                    others.push(method.id.clone());
                }
            }
        }
    }
    let chain = base_chain(repository, symbols, inheritance, type_id);
    // A part of a partial type in a file read by pattern only may declare the name unseen.
    let any_partial = partial(owner)
        || chain
            .depths
            .iter()
            .flatten()
            .filter_map(|id| symbols.get(id))
            .any(partial);
    if any_partial {
        if let Some(file) = symbols
            .csharp_unread
            .by_pattern
            .iter()
            .find(|file| file.partial && file.methods.contains(name))
        {
            return Some((
                Vec::new(),
                format!(
                    "`{}` was read by pattern only, and may hold a part declaring `{name}`",
                    file.file_id.0
                ),
            ));
        }
    }

    let reading = Reading {
        repository,
        symbols,
        inheritance,
    };
    // Each method that hides what the deeper bases declare, with the depth it is declared at:
    // the type's own methods at 0.
    let mut hiding = methods
        .iter()
        .filter_map(|method| Some((*method, signature(method)?, 0usize)))
        .collect::<Vec<_>>();
    let declared_below = chain
        .depths
        .iter()
        .map(|depth| {
            depth
                .iter()
                .flat_map(|base| methods_named(symbols, base, name))
                .filter(|method| method.visibility != Visibility::Private)
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    for (index, depth) in declared_below.iter().enumerate() {
        let level = index + 1;
        let mut declared = Vec::new();
        for method in depth {
            let found = signature(method);
            let hidden = found.as_ref().is_some_and(|found| {
                hiding.iter().any(|(hider, hider_signature, hider_level)| {
                    reading.same_signature(hider, hider_signature, method, found)
                        || overrides_only(
                            hider,
                            hider_signature,
                            *hider_level,
                            found,
                            &declared_below,
                        )
                })
            });
            if !hidden {
                others.push(method.id.clone());
            }
            if let Some(found) = found {
                declared.push((*method, found, level));
            }
        }
        hiding.extend(declared);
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

/// Why `new T(..)` may bind a constructor of `T` the source does not write, `parts` being the
/// parts of `T` (C# spec, "Default constructors", "Records", "Primary constructors").
fn constructor_doubt(parts: &[&Symbol], inside: bool) -> Option<String> {
    let says = |word: &str| {
        parts
            .iter()
            .any(|part| header_words(part).any(|written| written == word))
    };
    let type_name = parts.first()?.name.as_str();
    if says("struct") {
        return Some(format!(
            "the struct `{type_name}` has a parameterless constructor its source need not write"
        ));
    }
    if says("record") && inside {
        return Some(format!(
            "the record `{type_name}` has a copy constructor its source does not write"
        ));
    }
    parts
        .iter()
        .any(|part| {
            header(part).is_some_and(|signature| parameter_list(&signature, &part.name).is_some())
        })
        .then(|| format!("`{type_name}` has a primary constructor its source writes in its header"))
}

/// Whether `hider`, at `level` of the lookup, is an `override` of the method `found` describes:
/// an `override` has the signature of the base method it overrides, so when one base method
/// below it alone has its number of type parameters and of parameters, it is that one.
fn overrides_only(
    hider: &Symbol,
    hider_signature: &Signature,
    level: usize,
    found: &Signature,
    declared_below: &[Vec<&Symbol>],
) -> bool {
    let shape = |signature: &Signature| (signature.arity(), signature.parameters.len());
    header_words(hider).any(|word| word == "override")
        && shape(found) == shape(hider_signature)
        && declared_below
            .iter()
            .skip(level)
            .flatten()
            .filter(|method| signature(method).is_some_and(|other| shape(&other) == shape(found)))
            .count()
            == 1
}

/// A method's signature as C# compares two: its type parameters, whose number counts, and its
/// parameter types as written, `ref`, `out` and `in` included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Signature {
    pub(crate) type_parameters: Vec<String>,
    pub(crate) parameters: Vec<String>,
}

impl Signature {
    fn arity(&self) -> usize {
        self.type_parameters.len()
    }
}

/// The C# types predefined by keyword, which name the same type wherever they are written.
const PREDEFINED_TYPES: &[&str] = &[
    "bool", "byte", "char", "decimal", "double", "dynamic", "float", "int", "long", "nint",
    "nuint", "object", "sbyte", "short", "string", "uint", "ulong", "ushort", "void",
];

/// The predefined types C# names by a contextual keyword, not a reserved one: a type the source
/// declares of the name comes first (C# spec, "The dynamic type", "Native sized integers").
const CONTEXTUAL_TYPES: &[&str] = &["dynamic", "nint", "nuint"];

/// What deciding whether two type names name one type reads.
struct Reading<'a> {
    repository: &'a SemanticRepository,
    symbols: &'a SymbolIndex,
    inheritance: &'a InheritanceIndex,
}

impl Reading<'_> {
    /// Whether `hider` and `method` have the same signature: the same number of type parameters
    /// and parameter types that are provably the same types. Each type name a parameter writes
    /// must be predefined, a type parameter of both methods at the same place, the one
    /// repository type both are declared in reach of, or a name neither reaches a repository
    /// type with, written in the same type or namespace under the same `using` directives. A
    /// type parameter of a type is never proven the same: `Base<string>.Keep(T)` is
    /// `Keep(string)`.
    fn same_signature(
        &self,
        hider: &Symbol,
        hider_signature: &Signature,
        method: &Symbol,
        found: &Signature,
    ) -> bool {
        hider_signature.arity() == found.arity()
            && hider_signature.parameters == found.parameters
            && hider_signature.parameters.iter().all(|parameter| {
                type_names(parameter)
                    .all(|written| self.same_type(hider, hider_signature, method, found, written))
            })
    }

    fn same_type(
        &self,
        hider: &Symbol,
        hider_signature: &Signature,
        method: &Symbol,
        found: &Signature,
        written: &str,
    ) -> bool {
        if PREDEFINED_TYPES.contains(&written) {
            // `dynamic`, `nint` and `nuint` are contextual keywords: where lookup finds a type
            // of the name, the name is that type, which another place may not reach.
            return !(CONTEXTUAL_TYPES.contains(&written)
                && self.symbols.by_name.get(written).is_some_and(|ids| {
                    ids.iter()
                        .filter_map(|id| self.symbols.get(id))
                        .any(|symbol| {
                            matches!(symbol.kind, SymbolKind::Class | SymbolKind::Interface)
                        })
                }));
        }
        let first = written.split(['.', ':']).next().unwrap_or(written);
        let of_method = |signature: &Signature| {
            signature
                .type_parameters
                .iter()
                .any(|parameter| parameter == first)
        };
        if of_method(hider_signature) || of_method(found) {
            return hider_signature.type_parameters == found.type_parameters && written == first;
        }
        if self.type_parameter_of_a_type(hider, first)
            || self.type_parameter_of_a_type(method, first)
        {
            return false;
        }
        // `None` where the lookup cannot settle what the name is (#681).
        let reached = |symbol: &Symbol| {
            let answer = crate::context::csharp_types_named(
                self.repository,
                self.symbols,
                None,
                Some(self.inheritance),
                &symbol.file_id,
                None,
                container(&symbol.qualified_name),
                written,
            );
            if answer.doubt.is_some() {
                return None;
            }
            Some(
                answer
                    .targets
                    .into_iter()
                    .filter_map(|(id, _)| self.symbols.get(&id))
                    .map(|symbol| symbol.qualified_name.clone())
                    .collect::<BTreeSet<_>>(),
            )
        };
        let (Some(left), Some(right)) = (reached(hider), reached(method)) else {
            return false;
        };
        if !left.is_empty() || !right.is_empty() {
            return left == right && left.len() == 1;
        }
        let owner = |symbol: &Symbol| container(&symbol.qualified_name).to_string();
        let same_imports = |local: &str| {
            let left = self.imports_at(hider, local);
            left.is_some() && left == self.imports_at(method, local)
        };
        container(&owner(hider)) == container(&owner(method))
            && same_imports(GLOB_IMPORT_LOCAL_NAME)
            && same_imports(first)
    }

    /// Whether `name` is a type parameter of a type `member` is declared in, at any depth.
    fn type_parameter_of_a_type(&self, member: &Symbol, name: &str) -> bool {
        let mut current = member
            .parent_symbol_id
            .as_ref()
            .and_then(|id| self.symbols.get(id));
        let mut depth = 0;
        while let Some(owner) = current.filter(|_| depth < 64) {
            if matches!(
                owner.kind,
                SymbolKind::Class | SymbolKind::Interface | SymbolKind::Trait
            ) && type_parameters_of(owner)
                .iter()
                .any(|parameter| parameter == name)
            {
                return true;
            }
            current = owner
                .parent_symbol_id
                .as_ref()
                .and_then(|id| self.symbols.get(id));
            depth += 1;
        }
        false
    }

    /// The targets the `using` directives in scope at `symbol`'s declaration give `local`, as a
    /// set: those of its file written outside every namespace block, or in a namespace block
    /// around it. One in another block of the file is not (`namespace S { using V1; .. }` /
    /// `namespace S { using V2; .. }`). `None` when the declarations around `symbol` are not all
    /// known, so the scopes it is in are not either.
    fn imports_at(&self, symbol: &Symbol, local: &str) -> Option<BTreeSet<String>> {
        let mut scopes = BTreeSet::new();
        let mut current = Some(symbol);
        let mut depth = 0;
        while let Some(declaration) = current {
            scopes.insert(declaration.scope_id.as_ref()?);
            current = match &declaration.parent_symbol_id {
                Some(parent) => Some(self.symbols.get(parent)?),
                None => None,
            };
            depth += 1;
            if depth > 64 {
                return None;
            }
        }
        Some(
            crate::context::file_imports(self.repository, &symbol.file_id, local)
                .iter()
                .filter(|binding| binding.is_glob == (local == GLOB_IMPORT_LOCAL_NAME))
                .filter(|binding| {
                    scopes.contains(&binding.scope_id)
                        || binding.scope_id.0 == crate::context::UNSCOPED_IMPORT
                })
                .map(|binding| binding.source_module.clone())
                .collect(),
        )
    }
}

/// The qualified name `qualified` is declared in: `Acme::Ledger` of `Acme::Ledger::Entry`.
fn container(qualified: &str) -> &str {
    qualified
        .rsplit_once("::")
        .map_or("", |(container, _)| container)
}

/// The type names a parameter type writes, each a dotted path: `Dictionary` and `Acme.Entry`
/// of `Dictionary<string,Acme.Entry[]>`, without `ref`, `out` or `in`.
fn type_names(parameter: &str) -> impl Iterator<Item = &str> {
    parameter
        .split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '@' | '.' | ':')))
        .map(|name| name.trim_matches(['.', ':']))
        .filter(|name| !name.is_empty() && !matches!(*name, "ref" | "out" | "in"))
}

/// The type parameters a declaration's signature writes after its name.
pub(crate) fn type_parameters_of(symbol: &Symbol) -> Vec<String> {
    let Some(signature) = header(symbol) else {
        return Vec::new();
    };
    let found = after_names(&signature, &symbol.name).find_map(|rest| {
        if !rest.starts_with('<') {
            return None;
        }
        Some(type_parameter_names(&rest[1..closing(rest, '<', '>')?]))
    });
    found.unwrap_or_default()
}

/// Whether a type declaration a syntax error hid may be the one a C# name `name` reaches. One
/// whose place the text settles is another part of the type recorded there with its number of
/// type parameters, when there is one; any other may be anywhere.
pub(crate) fn a_lost_type_may_be_named(symbols: &SymbolIndex, name: &str) -> bool {
    symbols.csharp_unread.types.contains_key(name)
        || symbols
            .csharp_unread
            .placed_types
            .get(name)
            .into_iter()
            .flatten()
            .any(|(lost, _)| {
                !csharp_types_at(symbols, &lost.qualified_name)
                    .iter()
                    .filter_map(|id| symbols.get(id))
                    .any(|part| type_parameters_of(part).len() == lost.type_parameters)
            })
}

/// Whether a C# type or method declared under `qualified` declares a type parameter `name`.
pub(crate) fn declares_type_parameter(symbols: &SymbolIndex, qualified: &str, name: &str) -> bool {
    symbols
        .by_qualified
        .get(qualified)
        .into_iter()
        .flatten()
        .filter_map(|id| symbols.get(id))
        .any(|symbol| {
            symbol.language == Language::CSharp
                && matches!(
                    symbol.kind,
                    SymbolKind::Class
                        | SymbolKind::Interface
                        | SymbolKind::Trait
                        | SymbolKind::Method
                        | SymbolKind::Function
                )
                && type_parameters_of(symbol)
                    .iter()
                    .any(|parameter| parameter == name)
        })
}

/// The names of a type parameter list's parameters: `T` and `U` of `in T, [Tag] out U`.
fn type_parameter_names(list: &str) -> Vec<String> {
    split_top_level(list)
        .filter_map(|parameter| {
            strip_attributes(parameter.trim())
                .split_whitespace()
                .last()
                .map(str::to_string)
        })
        .collect()
}

/// A declaration's header with its names read as the compiler reads them
/// ([`open_kioku_core::csharp_name`]), as its symbol's name is: `@Save(string @key)` is
/// `Save(string key)`, and `Fl` + zero-width joiner + `ushC(..)` is `FlushC(..)`.
fn header(symbol: &Symbol) -> Option<std::borrow::Cow<'_, str>> {
    let signature = symbol.signature.as_deref()?;
    Some(
        if signature.contains(['@', '\\'])
            || signature.chars().any(open_kioku_core::is_format_character)
        {
            std::borrow::Cow::Owned(open_kioku_core::csharp_name(signature))
        } else {
            std::borrow::Cow::Borrowed(signature)
        },
    )
}

/// The text after each place `signature` writes `name` as a declaration's name: after
/// whitespace, `.` or nothing, and before `<`, `(` or whitespace.
fn after_names<'s>(signature: &'s str, name: &'s str) -> impl Iterator<Item = &'s str> {
    signature.match_indices(name).filter_map(move |(index, _)| {
        let before = signature[..index].chars().next_back();
        let rest = &signature[index + name.len()..];
        (before.is_none_or(|c| c.is_whitespace() || c == '.')
            && rest
                .chars()
                .next()
                .is_none_or(|c| matches!(c, '<' | '(') || c.is_whitespace()))
        .then_some(rest)
    })
}

/// The type parameter list and the parameter list of the declaration `signature` names `name`:
/// the first place the name is followed by `(`, or by a type parameter list and `(`. A tuple or
/// generic return type before the name is not taken for either.
fn parameter_list<'s>(signature: &'s str, name: &'s str) -> Option<(&'s str, &'s str)> {
    after_names(signature, name).find_map(|rest| {
        let mut type_parameters = "";
        let mut rest = rest;
        if rest.starts_with('<') {
            let close = closing(rest, '<', '>')?;
            type_parameters = &rest[1..close];
            rest = &rest[close + 1..];
        }
        let rest = rest.trim_start();
        if !rest.starts_with('(') {
            return None;
        }
        Some((type_parameters, &rest[1..closing(rest, '(', ')')?]))
    })
}

/// `text` without the attribute lists it starts with: `[NotNull] this Entry e` is `this Entry e`.
fn strip_attributes(text: &str) -> &str {
    let mut rest = text.trim_start();
    while rest.starts_with('[') {
        match closing(rest, '[', ']') {
            Some(close) => rest = rest[close + 1..].trim_start(),
            None => return rest,
        }
    }
    rest
}

/// Whether a method's first parameter says `this`: an extension method, however its return type
/// is written and whatever stands beside `this` (`ref this`, `in this`, `[NotNull] this`).
pub(crate) fn is_classic_extension(method: &Symbol) -> bool {
    header(method).is_some_and(|signature| {
        parameter_list(&signature, &method.name)
            .and_then(|(_, list)| split_top_level(list).next())
            .is_some_and(|first| {
                strip_attributes(first)
                    .split_whitespace()
                    .any(|word| word == "this")
            })
    })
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

/// The signature of a method: its type parameters and the parameter types it writes, with
/// `ref`, `out` and `in`, which are part of the signature, and without names, defaults,
/// attributes, `this`, `params` and `scoped`, whitespace kept only between two names. `None`
/// when the signature cannot be read.
pub(crate) fn signature(method: &Symbol) -> Option<Signature> {
    let header = header(method)?;
    let (type_parameters, list) = parameter_list(&header, &method.name)?;
    let mut parameters = Vec::new();
    for parameter in split_top_level(list) {
        let parameter = parameter.trim();
        if parameter.is_empty() {
            continue;
        }
        let parameter = split_top_level_at(parameter, '=')
            .next()
            .unwrap_or(parameter);
        let mut words = strip_attributes(parameter)
            .split_whitespace()
            .filter(|word| !matches!(*word, "this" | "params" | "scoped"))
            .collect::<Vec<_>>();
        words.pop();
        if words.is_empty() {
            return None;
        }
        parameters.push(tight(&words.join(" ")));
    }
    Some(Signature {
        type_parameters: type_parameter_names(type_parameters),
        parameters,
    })
}

/// `text` with a space kept only between two name characters: `Dictionary<string,T>` of
/// `Dictionary<string, T>`, `ref int` of `ref  int`.
fn tight(text: &str) -> String {
    let name = |c: char| c.is_alphanumeric() || c == '_' || c == '@';
    let chars = text.chars().collect::<Vec<_>>();
    let mut out = String::new();
    for (index, c) in chars.iter().enumerate() {
        if c.is_whitespace() {
            let before = out.chars().next_back();
            let after = chars[index + 1..].iter().find(|c| !c.is_whitespace());
            if before.is_some_and(name) && after.is_some_and(|c| name(*c)) && !out.ends_with(' ') {
                out.push(' ');
            }
        } else {
            out.push(*c);
        }
    }
    out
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
    fn a_signature_keeps_what_it_is_made_of() {
        let read = |name: &str, signature: &str| {
            super::signature(&method(name, signature))
                .map(|found| (found.type_parameters, found.parameters))
        };
        let strings = |items: &[&str]| {
            items
                .iter()
                .map(|item| item.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(read("Run", "public void Run()"), Some((vec![], vec![])));
        assert_eq!(
            read("Write", "public override void Write(char c)"),
            Some((vec![], strings(&["char"])))
        );
        assert_eq!(
            read(
                "Put",
                "public static (int a, int b) Put<T>(this Sink sink, Dictionary<string, T> map, ref int n, [Flag(1, 2)] int depth = 1, params string[] rest) where T : class"
            ),
            Some((
                strings(&["T"]),
                strings(&["Sink", "Dictionary<string,T>", "ref int", "int", "string[]"])
            ))
        );
        // The number of type parameters is part of the signature.
        assert_eq!(
            read("Get", "public T Get<T>(string key)"),
            Some((strings(&["T"]), strings(&["string"])))
        );
        // A return type written with the method's name, or with parentheses, is not its
        // parameter list.
        assert_eq!(
            read("Entry", "public Entry<int> Entry(Entry<int> e)"),
            Some((vec![], strings(&["Entry<int>"])))
        );
        assert_eq!(
            read(
                "Find",
                "public static Func<(int, int)> Find(this IStore s, string key)"
            ),
            Some((vec![], strings(&["IStore", "string"])))
        );
        assert_eq!(read("Flush", "void Flush"), None);
    }

    #[test]
    fn an_extension_method_says_this_on_its_first_parameter_however_it_is_written() {
        let extension =
            |name: &str, signature: &str| is_classic_extension(&method(name, signature));
        assert!(extension(
            "Save",
            "public static void Save(this IStore store, string key)"
        ));
        assert!(extension(
            "Find",
            "public static (int A, int B) Find(this IStore store, string key)"
        ));
        assert!(extension(
            "Load",
            "public static Func<(int, int)> Load(this IStore store, string key)"
        ));
        assert!(extension(
            "Bump",
            "public static void Bump(ref this Counter c, int n)"
        ));
        assert!(extension(
            "Peek",
            "public static int Peek(in this Counter c, int n)"
        ));
        assert!(extension(
            "Send",
            "public static void Send([NotNull] this IPort port, string key)"
        ));
        assert!(extension(
            "Wrap",
            "public static Box<T> Wrap<T>(this T value) where T : class"
        ));
        assert!(!extension(
            "Save",
            "public void Save(string key, int copies)"
        ));
        assert!(!extension(
            "Pair",
            "public static (Entry a, Entry b) Pair(Entry left, Entry right)"
        ));
    }

    #[test]
    fn a_type_parameter_list_is_read_after_the_declared_name() {
        let mut symbol = method(
            "Box",
            "public class Box<in Entry, [Tag] out TKey> : IBox<Box> where Entry : ITouch",
        );
        symbol.kind = SymbolKind::Class;
        assert_eq!(type_parameters_of(&symbol), vec!["Entry", "TKey"]);
        let plain = method("Box", "public class Box : IBox<int>");
        assert!(type_parameters_of(&plain).is_empty());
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
