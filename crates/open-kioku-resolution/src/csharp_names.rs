//! C# name lookup over the .NET project model (#681).
//!
//! C# looks a simple type name up outward from where it is written (C# spec, "Namespace and type
//! names"): the enclosing types, whose nested types it may be, then each enclosing namespace,
//! innermost first. At each namespace the namespace's own types come first, from every file of
//! every assembly the code can name; then, only where the code is inside a declaration of that
//! namespace, that declaration's `using` alias directives, then the types of the namespaces its
//! `using` directives open and the nested types of the types its `using static` directives name.
//! The compilation unit is the declaration of the global namespace, and its directives include
//! the project's `global using`s: every file's, the project file's `<Using>` items and the SDK's
//! implicit usings. The first level that has the name decides; two types at one level make the
//! name ambiguous, which C# rejects. Only a type declaring as many type parameters as the name
//! is written with type arguments counts (`Entry` and `Entry<T>` are two names), and an alias
//! only for a name written without any.
//!
//! A type is a candidate only when a project the importing file is compiled into can name it:
//! its own project or one it references, and `internal` only within its project and the
//! assemblies `InternalsVisibleTo` names. A project referenced under an extern alias is named
//! only through a `using` from that alias. Where the repository holds no project file, every C#
//! file is read as one compilation, as before the project model was read.
//!
//! What the lookup cannot rule out is recorded as a doubt on its answer, never resolved by a
//! guess: a type of the name the project model cannot place (in a file no project compiles, one a
//! `Condition` decides, or a project the file's may reference through a reference the index could
//! not resolve) at a level searched first; an enclosing namespace a package may add types to; a
//! nearer directive opening a namespace from outside the repository, or one the repository
//! declares only where the file's project cannot see it; what a build configuration decides
//! (`#if`, MSBuild `Condition`s, on items or on the properties that decide references,
//! transitivity, friends and implicit usings); how many type arguments a name is written with,
//! where the index did not read it; a declaration a syntax error may hide; and projects
//! compiling one file that disagree. A doubt leaves every relationship through the answer
//! unproven. An `internal` type C# would skip as inaccessible is the doubted answer where no
//! level has another: a friend declaration the index cannot read may make it accessible.

use crate::index::{ScopeIndex, SymbolIndex};
use crate::inheritance::InheritanceIndex;
use open_kioku_core::csharp::{CSharpUsing, CSharpUsingKind};
use open_kioku_core::{
    Confidence, EvidenceSourceType, FileId, Language, ScopeId, ScopeKind, Symbol, SymbolId,
    SymbolKind, Visibility,
};
use open_kioku_semantic_model::{
    CSharpCompilation, CSharpCompilations, CSharpGlobalOrigin, CSharpSight, SemanticRepository,
};
use std::collections::{BTreeSet, HashSet};

/// What a type name reaches.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CSharpTypeAnswer {
    /// Each type, with whether a `using` directive reached it. More than one when a level has
    /// several of the name (the parts of a `partial` type) or when two opened namespaces each
    /// have one.
    pub targets: Vec<(SymbolId, bool)>,
    /// Why the answer is not settled, when it is not: every relationship through it is left
    /// unproven with this reason.
    pub doubt: Option<String>,
    /// The directive each target came through, by target, when one did.
    pub via: Vec<(SymbolId, CSharpVia)>,
    /// A namespace from outside the repository, or one a package may add types to, was searched:
    /// it may hold a type of the name the index cannot see. At the level that answers, C# would
    /// reject the name as ambiguous; before it, it is a doubt already.
    pub open: bool,
    /// The targets are alternatives, not one ambiguous answer: the file writes the name with
    /// different numbers of type arguments, and each use is one of them (#681).
    pub alternatives: bool,
}

/// The `using` directive a name came through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CSharpVia {
    pub kind: CSharpUsingKind,
    /// The dotted name the directive names.
    pub target: String,
    /// The name an alias directive declares.
    pub alias: Option<String>,
    /// A `global using` (of the importing file, when its place is a line of it).
    pub global: bool,
    /// Where it is written: a line of the importing file, another file's `global using`, or a
    /// project file.
    pub place: CSharpViaPlace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CSharpViaPlace {
    /// A line of the importing file.
    Line(u32),
    /// A `global using` line of another file of the project.
    GlobalIn(FileId, u32),
    /// A `<Using>` item of the project file, or the SDK's implicit usings.
    ProjectFile,
}

impl CSharpVia {
    pub fn of(using: &CSharpUsing, origin: Option<&CSharpGlobalOrigin>, file: &FileId) -> Self {
        let place = match origin {
            Some(CSharpGlobalOrigin::File(declaring)) if declaring != file => {
                CSharpViaPlace::GlobalIn(declaring.clone(), using.line)
            }
            Some(CSharpGlobalOrigin::ProjectFile | CSharpGlobalOrigin::Implicit) => {
                CSharpViaPlace::ProjectFile
            }
            _ => CSharpViaPlace::Line(using.line),
        };
        Self {
            kind: using.kind,
            target: match &using.extern_alias {
                Some(alias) => format!("{alias}::{}", using.target),
                None => using.target.clone(),
            },
            alias: using.alias.clone(),
            global: using.global,
            place,
        }
    }

    /// The directive as C# spells it: `using Acme.Ledger`, `global using static Acme.Rules`,
    /// `global using Entry = Acme.Ledger.Entry`.
    pub fn describe(&self) -> String {
        let global = match self.place {
            CSharpViaPlace::Line(_) if !self.global => "",
            _ => "global ",
        };
        match (self.kind, &self.alias) {
            (CSharpUsingKind::Alias, Some(alias)) => {
                format!("`{global}using {alias} = {}`", self.target)
            }
            (CSharpUsingKind::Static, _) => format!("`{global}using static {}`", self.target),
            _ => format!("`{global}using {}`", self.target),
        }
    }
}

const UNOWNED: &str = "the file belongs to no project file the index read";
const CONDITIONALLY_OWNED: &str =
    "a `Compile` item a `Condition` guards decides whether a project compiles the file";
const UNREAD_ITEM: &str =
    "a `Compile` item spelling a property the index could not expand may take the file out of its project";
const HIDDEN_DIRECTIVES: &str = "a syntax error of the file stands where a `using` directive may";
const CONDITIONAL_NAMESPACE: &str =
    "an `#if` region holds the file's file-scoped namespace declaration, which the index may misplace";
const DISAGREE: &str = "the projects compiling the file do not agree on what the name is";

/// The C# types `name` reaches when written in `scope_id` of `file_id`, inside the declaration
/// `within` (a qualified name, `Acme::Ledger::Reconciler::Reconcile`). How many type arguments
/// the name is written with is read from what the parser recorded of the file.
///
/// Without a scope, a directive is read as holding in every block of its namespace.
pub fn csharp_type_answer(
    repository: &SemanticRepository,
    symbols: &SymbolIndex,
    scopes: Option<&ScopeIndex>,
    file_id: &FileId,
    scope_id: Option<&ScopeId>,
    within: &str,
    name: &str,
) -> CSharpTypeAnswer {
    csharp_written_type_answer(
        repository, symbols, scopes, None, file_id, scope_id, within, name, None,
    )
}

/// [`csharp_type_answer`] for a name written with `arity` type arguments, when the caller read
/// how many. With `inheritance`, an enclosing type's level also holds the nested types it
/// inherits; without it, a type with a base list leaves what is found further out unproven.
#[allow(clippy::too_many_arguments)]
pub fn csharp_written_type_answer(
    repository: &SemanticRepository,
    symbols: &SymbolIndex,
    scopes: Option<&ScopeIndex>,
    inheritance: Option<&InheritanceIndex>,
    file_id: &FileId,
    scope_id: Option<&ScopeId>,
    within: &str,
    name: &str,
    arity: Option<u32>,
) -> CSharpTypeAnswer {
    let view = &repository.csharp;
    // How many type arguments the name may be written with: each count the file writes the
    // name with, read one lookup each. `None` where the parser read none of the file's names
    // (a repository read before name facts were), which looks it up whatever the count.
    let mut unread = false;
    // A dotted name's type arguments are those of its last segment.
    let last = name.rsplit(['.', ':']).next().unwrap_or(name);
    let arities = match arity {
        Some(arity) => vec![Some(arity)],
        None => match view.files.get(file_id) {
            Some(placement) => match placement.arities.get(last) {
                Some(known) if !known.is_empty() => known.iter().copied().map(Some).collect(),
                _ => {
                    unread = true;
                    vec![None]
                }
            },
            None => vec![None],
        },
    };
    let several = arities.len() > 1;
    let answers = arities
        .into_iter()
        .map(|arity| {
            answer_written(
                repository,
                symbols,
                scopes,
                inheritance,
                file_id,
                scope_id,
                within,
                name,
                arity,
            )
        })
        .collect::<Vec<_>>();
    // A count that reaches no type, here or outside the repository, is not the one this use is
    // written with: only those that may reach one are read.
    let open = answers.iter().any(|answer| answer.open);
    let (mut found, empty): (Vec<_>, Vec<_>) = answers
        .into_iter()
        .partition(|answer| !answer.targets.is_empty());
    if found.is_empty() {
        return CSharpTypeAnswer {
            open,
            ..CSharpTypeAnswer::default()
        };
    }
    let mut answer = found.remove(0);
    let mut doubts = answer
        .doubt
        .take()
        .map(|doubt| vec![doubt])
        .unwrap_or_default();
    if several && empty.iter().any(|other| other.open) {
        doubts.push(format!(
            "the file writes `{name}` with another number of type arguments too, which may name a type from outside the repository"
        ));
    }
    for other in found {
        if target_ids(&other) != target_ids(&answer) {
            doubts.push(format!(
                "the file writes `{name}` with different numbers of type arguments, which name different types"
            ));
            answer.alternatives = true;
            for target in other.targets {
                if !answer.targets.iter().any(|(id, _)| *id == target.0) {
                    answer.targets.push(target);
                }
            }
            answer.via.extend(other.via);
        }
        doubts.extend(other.doubt);
    }
    answer.open = open;
    if unread && !answer.targets.is_empty() {
        doubts.push(format!(
            "the index did not read how many type arguments `{name}` is written with here"
        ));
    }
    doubts.sort();
    doubts.dedup();
    answer.doubt = (!doubts.is_empty()).then(|| doubts.join("; "));
    answer
}

fn target_ids(answer: &CSharpTypeAnswer) -> BTreeSet<SymbolId> {
    answer.targets.iter().map(|(id, _)| id.clone()).collect()
}

/// One lookup of `name` written with `arity` type arguments (any number, for `None`), from
/// every project compiling the file.
#[allow(clippy::too_many_arguments)]
fn answer_written(
    repository: &SemanticRepository,
    symbols: &SymbolIndex,
    scopes: Option<&ScopeIndex>,
    inheritance: Option<&InheritanceIndex>,
    file_id: &FileId,
    scope_id: Option<&ScopeId>,
    within: &str,
    name: &str,
    arity: Option<u32>,
) -> CSharpTypeAnswer {
    let view = &repository.csharp;
    let (importers, mut doubts) = importers_of(view, file_id);
    let blocks =
        scope_id.and_then(|scope| scopes.map(|scopes| enclosing_blocks(scopes, symbols, scope)));
    let enclosing =
        scope_id.and_then(|scope| scopes.map(|scopes| enclosing_types(scopes, symbols, scope)));
    let mut answers = importers.into_iter().map(|importer| {
        let mut lookup = Lookup::new(
            repository,
            symbols,
            inheritance,
            file_id,
            importer,
            blocks.as_ref(),
            name,
            arity,
        );
        lookup.scopes = scopes;
        lookup.enclosing = enclosing.as_ref();
        lookup.run(within)
    });
    let Some(mut answer) = answers.next() else {
        return CSharpTypeAnswer::default();
    };
    let mut answer_doubts = answer
        .doubt
        .take()
        .map(|doubt| vec![doubt])
        .unwrap_or_default();
    for other in answers {
        if target_ids(&other) != target_ids(&answer) {
            doubts.insert(DISAGREE.to_string());
            for target in other.targets {
                if !answer.targets.iter().any(|(id, _)| *id == target.0) {
                    answer.targets.push(target);
                }
            }
            answer.via.extend(other.via);
        }
        answer.open |= other.open;
        answer_doubts.extend(other.doubt);
    }
    doubts.extend(answer_doubts);
    answer.doubt = (!doubts.is_empty()).then(|| doubts.into_iter().collect::<Vec<_>>().join("; "));
    answer
}

/// The projects a name written in `file_id` is looked up from, one lookup each (`None`: with no
/// project, where the repository has no project file or none compiles the file), and the doubts
/// about the file itself that hold whatever the lookup finds.
fn importers_of(
    view: &CSharpCompilations,
    file_id: &FileId,
) -> (Vec<Option<u32>>, BTreeSet<String>) {
    let mut doubts = BTreeSet::new();
    let importers = if !view.modelled {
        vec![None]
    } else {
        match view.owners(file_id) {
            [] => {
                // One only a `Compile` item a `Condition` guards brings in has that doubt instead.
                if !view
                    .files
                    .get(file_id)
                    .is_some_and(|placement| placement.conditional || placement.unread)
                {
                    doubts.insert(UNOWNED.to_string());
                }
                vec![None]
            }
            owners => owners.iter().copied().map(Some).collect(),
        }
    };
    if let Some(placement) = view.files.get(file_id) {
        if placement.conditional {
            doubts.insert(CONDITIONALLY_OWNED.to_string());
        }
        if placement.unread {
            doubts.insert(UNREAD_ITEM.to_string());
        }
        if placement.hidden_directives {
            doubts.insert(HIDDEN_DIRECTIVES.to_string());
        }
        if placement.conditional_namespace {
            doubts.insert(CONDITIONAL_NAMESPACE.to_string());
        }
    }
    (importers, doubts)
}

/// [`csharp_type_answer`] for a name written in `scope_id` with `arity` type arguments, inside
/// the declaration the scope is in.
#[allow(clippy::too_many_arguments)]
pub fn csharp_use_answer(
    repository: &SemanticRepository,
    symbols: &SymbolIndex,
    scopes: &ScopeIndex,
    inheritance: &InheritanceIndex,
    file_id: &FileId,
    scope_id: &ScopeId,
    name: &str,
    arity: u32,
) -> CSharpTypeAnswer {
    let within = crate::context::enclosing_qualified_name(scopes, symbols, scope_id);
    csharp_written_type_answer(
        repository,
        symbols,
        Some(scopes),
        Some(inheritance),
        file_id,
        Some(scope_id),
        &within,
        name,
        Some(arity),
    )
}

/// Where a `using` directive of `file_id` leads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CSharpDirectivePlace {
    /// A namespace of the repository a project the file's can name declares, or a type of such
    /// a project an alias or `using static` names: `types` holds that type's parts, with why an
    /// edge to them is not settled when it is not.
    Repository {
        types: Vec<SymbolId>,
        doubt: Option<String>,
    },
    /// Declared in the repository only by projects the file's project cannot name; `package`
    /// when that project references a package, which may declare it.
    Hidden { package: bool },
    /// Declared nowhere in the repository, or opened from an extern alias the index does not
    /// know.
    Outside,
}

/// Places one `using` directive of `file_id`: the namespace it opens, or the type an alias or
/// `using static` names, looked up from the block the directive stands in.
pub fn csharp_directive_place(
    repository: &SemanticRepository,
    symbols: &SymbolIndex,
    file_id: &FileId,
    using: &CSharpUsing,
) -> CSharpDirectivePlace {
    let view = &repository.csharp;
    let (importers, mut doubts) = importers_of(view, file_id);
    if using.conditional {
        doubts.insert("`#if` decides whether the directive is compiled".to_string());
    }
    let key = using.namespace.replace('.', "::");
    let mut types = None::<BTreeSet<SymbolId>>;
    let mut hidden = false;
    let mut namespace_seen = false;
    let mut package = false;
    for importer in importers {
        let mut lookup = Lookup::new(repository, symbols, None, file_id, importer, None, "", None);
        package |= lookup
            .project()
            .is_some_and(|project| !project.packages.is_empty());
        if let Some(alias) = &using.extern_alias {
            // Only a project the file's references under that alias can answer.
            if lookup.alias_projects(alias).is_empty() {
                return CSharpDirectivePlace::Outside;
            }
        }
        let mut found = BTreeSet::new();
        if using.kind != CSharpUsingKind::Namespace {
            let all = lookup.directive_types(using, &key);
            if !all.is_empty() {
                for (target, reach) in lookup.reachable(&all, false, using.extern_alias.as_deref())
                {
                    if let Some(doubt) = lookup
                        .symbols
                        .get(&target)
                        .and_then(|symbol| reach_doubt(reach, &symbol.name))
                    {
                        lookup.doubts.insert(doubt);
                    }
                    lookup.target_doubts(&target);
                    found.insert(target);
                }
                hidden |= found.is_empty();
            }
        }
        if found.is_empty() && !hidden {
            let namespace = match &using.extern_alias {
                Some(_) => {
                    let path = using.target.replace('.', "::");
                    view.namespaces.contains_key(&path).then_some(path)
                }
                None => lookup.directive_namespace(&using.target, using.rooted, &key),
            };
            if let Some(namespace) = namespace {
                let declared = view.namespaces.get(&namespace).into_iter().flatten();
                let alias = using.extern_alias.as_deref();
                let seen = declared
                    .into_iter()
                    .any(|owner| lookup.names_project(*owner, alias));
                namespace_seen |= seen;
                hidden |= !seen;
            }
        }
        doubts.append(&mut lookup.doubts);
        match &types {
            Some(known) if *known != found => {
                doubts.insert(DISAGREE.to_string());
                types = Some(known.union(&found).cloned().collect());
            }
            Some(_) => {}
            None => types = Some(found),
        }
    }
    let types = types.unwrap_or_default();
    if !types.is_empty() || namespace_seen {
        return CSharpDirectivePlace::Repository {
            types: types.into_iter().collect(),
            doubt: (!doubts.is_empty()).then(|| doubts.into_iter().collect::<Vec<_>>().join("; ")),
        };
    }
    if hidden {
        CSharpDirectivePlace::Hidden { package }
    } else {
        CSharpDirectivePlace::Outside
    }
}

/// The namespace blocks enclosing a scope, innermost first, each with its qualified name
/// (`Acme::Web`), and last the file's scope, the compilation unit, with an empty name.
fn enclosing_blocks(
    scopes: &ScopeIndex,
    symbols: &SymbolIndex,
    scope_id: &ScopeId,
) -> Vec<(String, ScopeId)> {
    let mut blocks = Vec::new();
    let mut current = scopes.get(scope_id);
    let mut steps = 0;
    while let Some(scope) = current {
        steps += 1;
        if steps > scopes.scopes.len() + 1 {
            break;
        }
        match scope.kind {
            ScopeKind::Namespace => {
                if let Some(owner) = scope
                    .owner_symbol_id
                    .as_ref()
                    .and_then(|owner| symbols.get(owner))
                {
                    blocks.push((owner.qualified_name.clone(), scope.id.clone()));
                }
            }
            ScopeKind::File => blocks.push((String::new(), scope.id.clone())),
            _ => {}
        }
        current = scope
            .parent_id
            .as_ref()
            .and_then(|parent| scopes.get(parent));
    }
    blocks
}

/// The type declarations enclosing a scope, innermost first, each with its qualified name: the
/// symbols C# looks a name up in, which their qualified names alone do not tell apart from
/// another type's (`Holder` and `Holder<T>`).
fn enclosing_types(
    scopes: &ScopeIndex,
    symbols: &SymbolIndex,
    scope_id: &ScopeId,
) -> Vec<(String, SymbolId)> {
    let mut types = Vec::new();
    let mut current = scopes.get(scope_id);
    let mut steps = 0;
    while let Some(scope) = current {
        steps += 1;
        if steps > scopes.scopes.len() + 1 {
            break;
        }
        if matches!(scope.kind, ScopeKind::Class | ScopeKind::Interface) {
            if let Some(owner) = scope
                .owner_symbol_id
                .as_ref()
                .and_then(|owner| symbols.get(owner))
                .filter(|owner| is_csharp_type(owner))
            {
                types.push((owner.qualified_name.clone(), owner.id.clone()));
            }
        }
        current = scope
            .parent_id
            .as_ref()
            .and_then(|parent| scopes.get(parent));
    }
    types
}

/// Which type a level of the lookup is.
enum Owner {
    /// The type declaration the name is written in, as one of its parts.
    Known(SymbolId),
    /// Several types of the level's qualified name the index cannot tell apart.
    Unknown,
    /// No type: a namespace or a member.
    NotAType,
}

/// One importing project's lookup of one name.
struct Lookup<'l> {
    repository: &'l SemanticRepository,
    view: &'l CSharpCompilations,
    symbols: &'l SymbolIndex,
    /// What each type inherits, for the nested types it inherits; `None` where the caller has
    /// not bound the bases yet.
    inheritance: Option<&'l InheritanceIndex>,
    file_id: &'l FileId,
    /// The project the file is compiled into; `None` for a file no project compiles, or every
    /// file where the repository has no project file.
    importer: Option<u32>,
    /// The namespace blocks around the name and the file's scope: see [`enclosing_blocks`].
    blocks: Option<&'l Vec<(String, ScopeId)>>,
    /// The scopes of the repository, where the caller has them.
    scopes: Option<&'l ScopeIndex>,
    /// The type declarations around the name: see [`enclosing_types`].
    enclosing: Option<&'l Vec<(String, SymbolId)>>,
    name: &'l str,
    /// How many type arguments the name is written with; `None` for any number.
    arity: Option<u32>,
    doubts: BTreeSet<String>,
    /// Doubts of levels searched without an answer: they hold for an answer found further out.
    pending: BTreeSet<String>,
    /// The innermost candidates C# may or may not see where nothing else answers: reached only
    /// through a reference the index could not resolve, or `internal` to a project the
    /// importer is no friend of. The answer when nothing the importer surely sees is found.
    fallback: Vec<(SymbolId, Reach)>,
    /// The doubts pending when the fallback candidates were found: those of levels further out
    /// do not bear on them, as C# would find them first.
    fallback_pending: BTreeSet<String>,
    open: bool,
    /// Looking up the first segment of a dotted name, which may be a namespace as well as a type.
    container: bool,
    /// The namespace a container lookup found the segment to be.
    namespace_found: Option<String>,
}

/// A directive in force at one level, with where a `global using` was written.
struct InForce<'u> {
    using: &'u CSharpUsing,
    origin: Option<&'u CSharpGlobalOrigin>,
}

/// Whether a candidate can be named, and what decides it when that is not settled.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reach {
    Firm,
    /// A `Condition` decides whether the importer references the declaring project.
    Conditional,
    /// The importer references the declaring project under an extern alias and transitively as
    /// well.
    Ambiguous,
    /// A `Condition` or `#if` decides whether the importer is a friend of the declaring project.
    Friend,
    /// In a project the importer does not see, while a `ProjectReference` the index could not
    /// resolve may make it see that project.
    Blind,
    /// `internal` to a project the importer sees but is no friend of.
    Inaccessible,
}

/// Whether code may name a type, as its accessibility and the friends of its project decide.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Yes,
    /// A build configuration decides it.
    Maybe,
    No,
}

/// The doubt a candidate's reach records, if any.
fn reach_doubt(reach: Reach, name: &str) -> Option<String> {
    match reach {
        Reach::Firm => None,
        Reach::Conditional => Some(
            "a `Condition` decides whether the file's project references the one declaring the type"
                .to_string(),
        ),
        Reach::Ambiguous => Some(format!(
            "the file's project references the one declaring `{name}` under an extern alias and transitively as well, which may or may not put it in the global namespace"
        )),
        Reach::Friend => Some(format!(
            "a build configuration (a `Condition` or `#if`) decides whether the file's project is a friend of the one declaring the `internal` `{name}`"
        )),
        Reach::Blind => Some(format!(
            "only a `ProjectReference` the index could not resolve may reach the project declaring `{name}`"
        )),
        Reach::Inaccessible => Some(format!(
            "`{name}` is `internal` to a project the file's project is no friend of, which a friend declaration the index does not read may make one"
        )),
    }
}

impl<'l> Lookup<'l> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        repository: &'l SemanticRepository,
        symbols: &'l SymbolIndex,
        inheritance: Option<&'l InheritanceIndex>,
        file_id: &'l FileId,
        importer: Option<u32>,
        blocks: Option<&'l Vec<(String, ScopeId)>>,
        name: &'l str,
        arity: Option<u32>,
    ) -> Self {
        Self {
            repository,
            view: &repository.csharp,
            symbols,
            inheritance,
            file_id,
            importer,
            blocks,
            scopes: None,
            enclosing: None,
            name,
            arity,
            doubts: BTreeSet::new(),
            pending: BTreeSet::new(),
            fallback: Vec::new(),
            fallback_pending: BTreeSet::new(),
            open: false,
            container: false,
            namespace_found: None,
        }
    }

    fn project(&self) -> Option<&'l CSharpCompilation> {
        let view: &'l CSharpCompilations = self.view;
        self.importer
            .and_then(|importer| view.projects.get(importer as usize))
    }

    fn run(mut self, within: &str) -> CSharpTypeAnswer {
        let name = self.name;
        // A type declaration a syntax error hid or misplaced may be what any segment names
        // (#712): the answer is then not settled, wherever it is found.
        for segment in name.split(['.', ':']).filter(|segment| !segment.is_empty()) {
            if crate::csharp_lookup::a_lost_type_may_be_named(self.symbols, segment) {
                self.doubts.insert(format!(
                    "a syntax error may hide or misplace a declaration of a type `{segment}`"
                ));
            }
        }
        if let Some(path) = name.strip_prefix("global::") {
            return match path.split_once('.') {
                Some((first, rest)) => self.dotted(within, first, rest, true),
                None => {
                    let all = self.types_named(path);
                    let found = self.reachable(&all, false, None);
                    self.answer(found, Vec::new())
                }
            };
        }
        if name.contains("::") {
            // `Vendor::Entry`: a type of an assembly referenced under an extern alias, which
            // the lookup does not follow.
            return CSharpTypeAnswer {
                open: true,
                ..CSharpTypeAnswer::default()
            };
        }
        if let Some((first, rest)) = name.split_once('.') {
            return self.dotted(within, first, rest, false);
        }
        self.search(within)
    }

    /// The types a dotted name `first.rest` reaches (C# spec, "Namespace and type names"):
    /// `first` is looked up outward as a namespace or a type, the first level that has either
    /// deciding, then its directives' aliases and the types of the namespaces they open; `rest`
    /// is then a member of what it names. `rooted` (`global::`) reads `first` in the global
    /// namespace only.
    fn dotted(
        mut self,
        within: &str,
        first: &'l str,
        rest: &str,
        rooted: bool,
    ) -> CSharpTypeAnswer {
        let mut sub = Lookup::new(
            self.repository,
            self.symbols,
            self.inheritance,
            self.file_id,
            self.importer,
            self.blocks,
            first,
            None,
        );
        sub.container = true;
        sub.scopes = self.scopes;
        sub.enclosing = self.enclosing;
        let containers = if rooted {
            if self.view.namespaces.contains_key(first) {
                sub.namespace_found = Some(first.to_string());
                CSharpTypeAnswer::default()
            } else {
                let all = sub.types_named(first);
                let found = sub.reachable(&all, false, None);
                sub.answer(found, Vec::new())
            }
        } else {
            sub.search(within)
        };
        self.open |= containers.open;
        if let Some(doubt) = containers.doubt {
            self.doubts.insert(doubt);
        }
        let rest = rest.replace('.', "::");
        let mut found = Vec::<(SymbolId, Reach)>::new();
        let mut via = Vec::new();
        if let Some(namespace) = sub.namespace_found.take() {
            let all = self.types_named(&join(&namespace, &rest));
            found.extend(self.reachable(&all, false, None));
        }
        for (container, _) in &containers.targets {
            let Some(symbol) = self.symbols.get(container) else {
                continue;
            };
            // Inside the type declaring it, a nested type is named whatever its accessibility.
            let inside = within == symbol.qualified_name
                || within.starts_with(&format!("{}::", symbol.qualified_name));
            for nested in self.types_named(&join(&symbol.qualified_name, &rest)) {
                if found.iter().any(|(known, _)| *known == nested) {
                    continue;
                }
                let Some(nested_symbol) = self.symbols.get(&nested) else {
                    continue;
                };
                let access = if inside {
                    Access::Yes
                } else {
                    self.nested_access(nested_symbol)
                };
                let reach = match access {
                    Access::Yes => Reach::Firm,
                    Access::Maybe => Reach::Friend,
                    Access::No => continue,
                };
                if let Some((_, directive)) = containers.via.iter().find(|(id, _)| id == container)
                {
                    via.push((nested.clone(), directive.clone()));
                }
                found.push((nested, reach));
            }
        }
        self.answer(found, via)
    }

    /// The outward lookup of a simple name from inside `within`.
    fn search(&mut self, within: &str) -> CSharpTypeAnswer {
        let mut levels = within
            .split("::")
            .filter(|level| !level.is_empty())
            .collect::<Vec<_>>();
        loop {
            let key = levels.join("::");
            // A type parameter of a method or type comes before the types around it (C# spec,
            // "Namespace and type names"): `Entry` in `Box<Entry>` names no declaration.
            if !key.is_empty()
                && crate::csharp_lookup::declares_type_parameter(self.symbols, &key, self.name)
            {
                return CSharpTypeAnswer {
                    open: self.open,
                    ..CSharpTypeAnswer::default()
                };
            }
            let namespace_level = key.is_empty() || self.view.namespaces.contains_key(&key);
            let owner = if namespace_level {
                Owner::NotAType
            } else {
                self.owner_at(&key)
            };
            let mut all = self.types_named(&join(&key, self.name));
            if !all.is_empty() {
                self.own_nested(&owner, &key, &mut all);
            }
            let found = self.reachable(&all, !namespace_level, None);
            if self.container && namespace_level {
                // The first segment of a dotted name may be a namespace of this one.
                let namespace = join(&key, self.name);
                if let Some(owners) = self.view.namespaces.get(&namespace) {
                    if !owners.iter().any(|owner| self.names_project(*owner, None)) {
                        self.doubts.insert(format!(
                            "the repository declares the namespace `{}` only in projects the file's project does not reference",
                            namespace.replace("::", ".")
                        ));
                    }
                    self.namespace_found = Some(namespace);
                    return self.answer(found, Vec::new());
                }
            }
            if !found.is_empty() {
                return self.answer(found, Vec::new());
            }
            if !namespace_level {
                if let Some(answer) = self.inherited(&key, &owner) {
                    return answer;
                }
            }
            if namespace_level {
                // The namespace's own types come before the directives of its blocks.
                let mut members = BTreeSet::new();
                self.unplaceable_doubts(&all, &key, &mut members);
                self.inaccessible_doubts(&all, &key, &mut members);
                if !key.is_empty() && self.shares_with_packages(&key) {
                    self.open = true;
                    members.insert(format!(
                        "a package may declare `{}` in the enclosing namespace `{}`",
                        self.name,
                        key.replace("::", ".")
                    ));
                }
                self.pending.append(&mut members);
                // What the directives of this level cannot rule out holds only for an answer
                // further out: at this level C# would reject the name as ambiguous.
                let mut here = BTreeSet::new();
                if let Some(answer) = self.through_directives(&key, &mut here) {
                    return answer;
                }
                self.pending.append(&mut here);
            }
            if levels.pop().is_none() {
                break;
            }
        }
        if !self.fallback.is_empty() {
            return self.answer(Vec::new(), Vec::new());
        }
        CSharpTypeAnswer {
            open: self.open,
            ..CSharpTypeAnswer::default()
        }
    }

    /// Which type level `key` is: the declaration enclosing the name, from its scopes, else
    /// the one type of the qualified name the name's file declares.
    fn owner_at(&self, key: &str) -> Owner {
        let all = types_at(self.symbols, key);
        if all.is_empty() {
            return Owner::NotAType;
        }
        if let Some((_, id)) = self
            .enclosing
            .and_then(|enclosing| enclosing.iter().find(|(qualified, _)| qualified == key))
        {
            return Owner::Known(id.clone());
        }
        let here = all
            .iter()
            .filter(|id| {
                self.symbols
                    .get(id)
                    .is_some_and(|symbol| symbol.file_id == *self.file_id)
            })
            .cloned()
            .collect::<Vec<_>>();
        let candidates = if here.is_empty() { all } else { here };
        let parts = crate::csharp_lookup::parts_of(self.repository, self.symbols, &candidates[0]);
        if candidates.iter().all(|id| parts.contains(id)) {
            Owner::Known(candidates[0].clone())
        } else {
            Owner::Unknown
        }
    }

    /// Keeps of `all`, the types of the name nested at type level `key`, those the type the
    /// name is written in declares: `Holder<T>` does not declare what `Holder` does (#681).
    fn own_nested(&mut self, owner: &Owner, key: &str, all: &mut Vec<SymbolId>) {
        let type_name = key.rsplit("::").next().unwrap_or(key);
        match owner {
            Owner::Known(id) => {
                let parts = crate::csharp_lookup::parts_of(self.repository, self.symbols, id);
                let mut unplaced = false;
                all.retain(|nested| {
                    let Some(symbol) = self.symbols.get(nested) else {
                        return false;
                    };
                    match crate::csharp_lookup::container_of(self.symbols, self.scopes, symbol) {
                        Some(container) => parts.contains(&container),
                        None => {
                            unplaced = true;
                            true
                        }
                    }
                });
                if unplaced && !all.is_empty() {
                    self.doubts.insert(format!(
                        "the index could not tell which declaration of `{type_name}` declares the nested `{}`",
                        self.name
                    ));
                }
            }
            Owner::Unknown => {
                self.doubts.insert(unknown_owner(type_name));
            }
            Owner::NotAType => {}
        }
    }

    /// The nested types of the name the type at level `key` inherits, which C# reads right
    /// after the type's own (C# spec, "Namespace and type names"); `None` to read on outward,
    /// with what a base may declare unseen recorded for an answer found there.
    fn inherited(&mut self, key: &str, owner: &Owner) -> Option<CSharpTypeAnswer> {
        let type_name = key.rsplit("::").next().unwrap_or(key);
        let owner_id = match owner {
            Owner::Known(id) => id,
            Owner::Unknown => {
                self.pending.insert(unknown_owner(type_name));
                return None;
            }
            Owner::NotAType => return None,
        };
        let Some(inheritance) = self.inheritance else {
            // The bases are not bound yet: what a type with a base list inherits is not known.
            let has_bases = crate::csharp_lookup::parts_of(self.repository, self.symbols, owner_id)
                .iter()
                .filter_map(|id| self.symbols.get(id))
                .any(|symbol| {
                    symbol
                        .signature
                        .as_deref()
                        .is_some_and(|signature| !base_names(signature, &symbol.name).is_empty())
                });
            if has_bases {
                self.pending.insert(format!(
                    "a base of `{type_name}` may declare a nested `{}`, which the lookup does not read here",
                    self.name
                ));
            }
            return None;
        };
        match crate::csharp_lookup::inherited_nested_types(
            self.repository,
            self.symbols,
            self.scopes,
            inheritance,
            owner_id,
            self.name,
        ) {
            crate::csharp_lookup::InheritedTypes::Found(ids, doubted) => {
                let mut found = Vec::new();
                for id in with_arity(self.symbols, ids, self.arity) {
                    let Some(symbol) = self.symbols.get(&id) else {
                        continue;
                    };
                    // The project filter of every level: a base's nested type is compiled with
                    // the base, which the file's project may see only conditionally.
                    let Some(reach) = self.reach(symbol, true, None) else {
                        continue;
                    };
                    // A derived type names its base's `protected` nested types.
                    let protected = symbol.signature.as_deref().is_some_and(|signature| {
                        signature.split_whitespace().any(|word| word == "protected")
                    });
                    let access = if protected {
                        Access::Yes
                    } else {
                        self.nested_access(symbol)
                    };
                    match (access, reach) {
                        (Access::No, _) => {}
                        (Access::Maybe, Reach::Firm) => found.push((id, Reach::Friend)),
                        (_, reach) => found.push((id, reach)),
                    }
                }
                if found.is_empty() {
                    self.pending.insert(format!(
                        "a base of `{type_name}` declares a nested `{}` the lookup does not take, and a base further up may declare one it would",
                        self.name
                    ));
                    return None;
                }
                if doubted {
                    self.doubts.insert(format!(
                        "a base of `{type_name}` the lookup cannot read may declare a nearer nested `{}`, or the index could not tell which declaration holds the one found",
                        self.name
                    ));
                }
                Some(self.answer(found, Vec::new()))
            }
            crate::csharp_lookup::InheritedTypes::Open => {
                self.open = true;
                // Another part of the type the parser read only by pattern may nest the name.
                let pattern_part =
                    crate::csharp_lookup::parts_of(self.repository, self.symbols, owner_id)
                        .iter()
                        .filter(|id| *id != owner_id)
                        .filter_map(|id| self.symbols.get(id))
                        .any(|part| part.provenance == EvidenceSourceType::Heuristic);
                self.pending.insert(if pattern_part {
                    format!(
                        "a part of `{type_name}` the parser read only by pattern, or a base, may declare a nested `{}`",
                        self.name
                    )
                } else {
                    format!(
                        "a base of `{type_name}` outside the repository, or one the lookup cannot settle, may declare a nested `{}`",
                        self.name
                    )
                });
                None
            }
            crate::csharp_lookup::InheritedTypes::Absent => None,
        }
    }

    fn answer(
        &mut self,
        found: Vec<(SymbolId, Reach)>,
        via: Vec<(SymbolId, CSharpVia)>,
    ) -> CSharpTypeAnswer {
        let found = if found.is_empty() && !self.fallback.is_empty() {
            self.pending = std::mem::take(&mut self.fallback_pending);
            std::mem::take(&mut self.fallback)
        } else {
            found
        };
        let through_using = !via.is_empty();
        for (target, reach) in &found {
            if let Some(doubt) = self
                .symbols
                .get(target)
                .and_then(|symbol| reach_doubt(*reach, &symbol.name))
            {
                self.doubts.insert(doubt);
            }
            self.target_doubts(target);
        }
        let mut doubts = std::mem::take(&mut self.doubts);
        doubts.append(&mut self.pending);
        CSharpTypeAnswer {
            targets: found
                .into_iter()
                .map(|(target, _)| (target, through_using))
                .collect(),
            doubt: (!doubts.is_empty()).then(|| doubts.into_iter().collect::<Vec<_>>().join("; ")),
            via,
            open: self.open,
            alternatives: false,
        }
    }

    /// What may make a found type another than the one the compiler sees.
    fn target_doubts(&mut self, target: &SymbolId) {
        let Some(symbol) = self.symbols.get(target) else {
            return;
        };
        if self.view.conditional_types.contains(target) {
            self.doubts.insert(format!(
                "`#if` decides whether `{}` is declared where the lookup found it",
                symbol.name
            ));
        }
        let placement = self.view.files.get(&symbol.file_id);
        if placement.is_some_and(|placement| placement.conditional_namespace) {
            self.doubts.insert(format!(
                "an `#if` region holds the file-scoped namespace declaration of the file declaring `{}`, which the index may misplace",
                symbol.name
            ));
        }
        if placement.is_some_and(|placement| placement.conditional) {
            self.doubts.insert(format!(
                "a `Compile` item a `Condition` guards decides whether a project compiles the file declaring `{}`",
                symbol.name
            ));
        }
        if placement.is_some_and(|placement| placement.unread) {
            self.doubts.insert(format!(
                "a `Compile` item spelling a property the index could not expand may take the file declaring `{}` out of its project",
                symbol.name
            ));
        }
        if self.arity.is_some() && type_arity(symbol).is_none() {
            self.doubts.insert(format!(
                "the index did not read how many type parameters `{}` declares",
                symbol.name
            ));
        }
        // A declaration recovery kept whole and in place is exact (medium confidence, tree-sitter
        // provenance); one only a pattern named, inside an error node, may not be what it reads.
        if symbol.provenance != EvidenceSourceType::TreeSitter
            || symbol.confidence == Confidence::Low
        {
            self.doubts.insert(format!(
                "`{}` is named by a pattern in a file the parser could not read",
                symbol.name
            ));
        }
    }

    /// The directives of the blocks at namespace level `key` that enclose the name, and the
    /// project's `global using`s at the compilation unit: aliases of the name first, then the
    /// types of the namespaces they open and the nested types of the types they name.
    fn through_directives(
        &mut self,
        key: &str,
        here: &mut BTreeSet<String>,
    ) -> Option<CSharpTypeAnswer> {
        let in_force = self.in_force(key);
        if in_force.is_empty() {
            return None;
        }
        // An alias names a name written without type arguments only.
        let aliases = in_force
            .iter()
            .filter(|directive| {
                directive.using.kind == CSharpUsingKind::Alias
                    && directive.using.alias.as_deref() == Some(self.name)
                    && self.arity.is_none_or(|arity| arity == 0)
            })
            .collect::<Vec<_>>();
        if !aliases.is_empty() {
            let mut found = Vec::new();
            let mut via = Vec::new();
            for alias in aliases {
                if alias.using.conditional {
                    self.doubts.insert(match alias.origin {
                        Some(CSharpGlobalOrigin::ProjectFile) => format!(
                            "a `Condition` decides whether the `<Using>` item aliasing `{}` applies",
                            self.name
                        ),
                        _ => format!("`#if` decides whether the alias `{}` is compiled", self.name),
                    });
                }
                if self.container {
                    // `using Log = Vendor.Logging;` then `Log.ILogger`.
                    let namespace = match &alias.using.extern_alias {
                        Some(_) => {
                            let path = alias.using.target.replace('.', "::");
                            self.view.namespaces.contains_key(&path).then_some(path)
                        }
                        None => {
                            self.directive_namespace(&alias.using.target, alias.using.rooted, key)
                        }
                    };
                    if let Some(namespace) = namespace {
                        self.namespace_found = Some(namespace);
                        return Some(self.answer(Vec::new(), Vec::new()));
                    }
                }
                let all = self.directive_types(alias.using, key);
                let reachable = self.reachable(&all, false, alias.using.extern_alias.as_deref());
                if reachable.is_empty() {
                    let mut unplaceable = BTreeSet::new();
                    self.unplaceable_doubts(&all, key, &mut unplaceable);
                    self.doubts.append(&mut unplaceable);
                }
                for (target, reach) in reachable {
                    via.push((
                        target.clone(),
                        CSharpVia::of(alias.using, alias.origin, self.file_id),
                    ));
                    found.push((target, reach));
                }
            }
            // The alias is the name: a type outside the repository when it reaches none here.
            return Some(self.answer(found, via));
        }
        let mut found = Vec::new();
        let mut via = Vec::new();
        // The targets some directive no `#if` or `Condition` guards brings in, and what decides
        // the guarded directives that bring in the others.
        let mut firm = BTreeSet::new();
        let mut guards = BTreeSet::new();
        let mut level_doubts = BTreeSet::new();
        // Doubts that hold whether or not this level answers.
        let mut either = BTreeSet::new();
        for directive in &in_force {
            let using = directive.using;
            let described = CSharpVia::of(using, directive.origin, self.file_id).describe();
            let alias = using.extern_alias.as_deref();
            if let Some(alias) = alias {
                if self.alias_projects(alias).is_empty()
                    || self.project().is_some_and(|project| {
                        project.package_aliases.iter().any(|known| known == alias)
                    })
                {
                    // An assembly the index does not hold may answer under that alias.
                    self.open = true;
                    here.insert(format!(
                        "a nearer {described} reads an assembly the index does not know under the extern alias `{alias}`, which may declare `{}`",
                        self.name
                    ));
                    if self.alias_projects(alias).is_empty() {
                        continue;
                    }
                }
            }
            let candidates = match using.kind {
                CSharpUsingKind::Alias => continue,
                CSharpUsingKind::Static => {
                    // A static import brings in its type's nested types as well.
                    let containers = self.directive_types(using, key);
                    if containers.is_empty() {
                        self.open = true;
                        here.insert(format!(
                            "a nearer {described} may bring in a nested type `{}` from outside the repository",
                            self.name
                        ));
                        continue;
                    }
                    match self.static_nested_types(
                        &containers,
                        alias,
                        &mut either,
                        &mut level_doubts,
                    ) {
                        Some(nested) => nested,
                        None => {
                            self.open = true;
                            here.insert(format!(
                                "a nearer {described} names a type the file's project cannot name in the repository; the one it names may declare a nested `{}`",
                                self.name
                            ));
                            continue;
                        }
                    }
                }
                CSharpUsingKind::Namespace => {
                    let namespace = match alias {
                        Some(_) => {
                            let path = using.target.replace('.', "::");
                            self.view.namespaces.contains_key(&path).then_some(path)
                        }
                        None => self.directive_namespace(&using.target, using.rooted, key),
                    };
                    let Some(namespace) = namespace else {
                        self.open = true;
                        here.insert(format!(
                            "a nearer {described} opens a namespace from outside the repository, which may declare `{}`",
                            self.name
                        ));
                        continue;
                    };
                    if alias.is_none() && self.shares_with_packages(&namespace) {
                        self.open = true;
                    }
                    let seen = self
                        .view
                        .namespaces
                        .get(&namespace)
                        .into_iter()
                        .flatten()
                        .any(|owner| self.names_project(*owner, alias));
                    if !seen {
                        // Declared in the repository only where the file's project cannot see
                        // it: a package or assembly it references may declare it all the same.
                        self.open = true;
                        here.insert(format!(
                            "a nearer {described} opens a namespace the repository declares only in projects the file's project does not reference, which a package or assembly it references may declare `{}` in",
                            self.name
                        ));
                    }
                    let all = self.types_named(&join(&namespace, self.name));
                    let reachable = self.reachable(&all, false, alias);
                    if reachable.is_empty() {
                        // What this directive's namespace cannot answer holds only for an
                        // answer further out: at this level another directive's type is the
                        // only one that compiles, a friend or no friend (#681).
                        self.unplaceable_doubts(&all, &namespace, &mut level_doubts);
                        self.inaccessible_doubts(&all, &namespace, &mut level_doubts);
                        continue;
                    }
                    reachable
                }
            };
            for (target, reach) in candidates {
                if using.conditional {
                    guards.insert(match directive.origin {
                        Some(CSharpGlobalOrigin::ProjectFile) => format!(
                            "a `Condition` decides whether the `<Using>` item bringing `{}` in applies",
                            self.name
                        ),
                        Some(CSharpGlobalOrigin::Implicit) => format!(
                            "a `Condition` decides whether the implicit usings bringing `{}` in apply",
                            self.name
                        ),
                        _ => format!(
                            "`#if` decides whether the directive bringing `{}` in is compiled",
                            self.name
                        ),
                    });
                } else {
                    firm.insert(target.clone());
                }
                if !found.iter().any(|(known, _)| *known == target) {
                    via.push((
                        target.clone(),
                        CSharpVia::of(using, directive.origin, self.file_id),
                    ));
                    found.push((target, reach));
                }
            }
        }
        if found.is_empty() {
            here.append(&mut level_doubts);
            here.append(&mut either);
            return None;
        }
        self.doubts.append(&mut either);
        if found.iter().any(|(target, _)| !firm.contains(target)) {
            self.doubts.append(&mut guards);
        }
        Some(self.answer(found, via))
    }

    /// The nested types of the name in the `using static` targets `containers` the importer can
    /// name, each with how it is reached; `None` when it can name none of them. A nested type
    /// whose accessibility the index cannot settle records a doubt in `either` instead.
    fn static_nested_types(
        &mut self,
        containers: &[SymbolId],
        alias: Option<&str>,
        either: &mut BTreeSet<String>,
        skipped: &mut BTreeSet<String>,
    ) -> Option<Vec<(SymbolId, Reach)>> {
        let mut nameable = false;
        let mut found = Vec::new();
        for container in containers {
            let Some(symbol) = self.symbols.get(container) else {
                continue;
            };
            let reach = match self.reach(symbol, false, alias) {
                Some(Reach::Blind | Reach::Inaccessible) | None => continue,
                Some(reach) => reach,
            };
            nameable = true;
            for nested in self.types_named(&join(&symbol.qualified_name, self.name)) {
                let Some(nested_symbol) = self.symbols.get(&nested) else {
                    continue;
                };
                match self.nested_access(nested_symbol) {
                    Access::Yes => {
                        if !found.iter().any(|(known, _)| *known == nested) {
                            found.push((nested, reach));
                        }
                    }
                    Access::Maybe => {
                        either.insert(format!(
                            "the index cannot settle whether the file may name `{}` nested in `{}`, which a `using static` brings in",
                            self.name, symbol.name
                        ));
                    }
                    Access::No => {
                        // An `internal` nested type of a project the importer is no friend of:
                        // C# skips it, unless a friend declaration the index does not read
                        // makes it accessible (#681).
                        let internal = nested_symbol.signature.as_deref().is_some_and(|header| {
                            header
                                .split_whitespace()
                                .take_while(|word| {
                                    !matches!(
                                        *word,
                                        "class"
                                            | "struct"
                                            | "interface"
                                            | "record"
                                            | "enum"
                                            | "delegate"
                                    )
                                })
                                .any(|word| word == "internal")
                        });
                        if internal {
                            skipped.insert(format!(
                                "an `internal` `{}` nested in `{}`, which a `using static` brings in, is skipped as inaccessible, which a friend declaration the index does not read may make accessible",
                                self.name, symbol.name
                            ));
                        }
                    }
                }
            }
        }
        nameable.then_some(found)
    }

    /// Whether code outside a type may name its nested type `symbol`, by the modifiers its
    /// header writes: a nested type is `private` by default.
    fn nested_access(&self, symbol: &Symbol) -> Access {
        let Some(signature) = symbol.signature.as_deref() else {
            return Access::Maybe;
        };
        let modifiers = signature
            .split_whitespace()
            .take_while(|word| {
                !matches!(
                    *word,
                    "class" | "struct" | "interface" | "record" | "enum" | "delegate"
                )
            })
            .collect::<Vec<_>>();
        let has = |modifier: &str| modifiers.contains(&modifier);
        if has("public") {
            Access::Yes
        } else if has("protected") {
            // Only from a type deriving from the one declaring it, which the index does not check.
            Access::Maybe
        } else if has("internal") {
            let Some(importer) = self.project() else {
                return Access::Yes;
            };
            let owners = self.view.owners(&symbol.file_id);
            if self
                .importer
                .is_some_and(|importer| owners.contains(&importer))
            {
                return Access::Yes;
            }
            owners
                .iter()
                .filter_map(|&owner| self.view.projects.get(owner as usize))
                .map(|owner| friendship(owner, importer))
                .fold(Access::No, better_access)
        } else {
            Access::No
        }
    }

    /// The directives in force at namespace level `key`: those of the file's blocks of that
    /// namespace around the name, and at the compilation unit the project's `global using`s, the
    /// file's own among them.
    fn in_force(&self, key: &str) -> Vec<InForce<'l>> {
        let view: &'l CSharpCompilations = self.view;
        let own = view
            .files
            .get(self.file_id)
            .map(|placement| placement.usings.as_slice())
            .unwrap_or_default();
        let dotted = key.replace("::", ".");
        let blocks = self.blocks;
        let mut in_force = own
            .iter()
            .filter(|using| !using.global && using.namespace == dotted)
            .filter(|using| match blocks {
                Some(blocks) => blocks
                    .iter()
                    .any(|(level, scope)| *level == key && *scope == using.scope_id),
                None => true,
            })
            .map(|using| InForce {
                using,
                origin: None,
            })
            .collect::<Vec<_>>();
        if key.is_empty() {
            let globals = match self.importer {
                Some(project) => view
                    .projects
                    .get(project as usize)
                    .map(|project| project.global_usings.as_slice())
                    .unwrap_or_default(),
                None => view.unplaced_global_usings.as_slice(),
            };
            in_force.extend(globals.iter().map(|global| InForce {
                using: &global.using,
                origin: Some(&global.origin),
            }));
        }
        in_force
    }

    /// The repository namespace a `using` directive written at namespace level `key` opens:
    /// its name is looked up from that namespace outward. `None` for one the repository does
    /// not declare.
    fn directive_namespace(&self, target: &str, rooted: bool, key: &str) -> Option<String> {
        let path = target.replace('.', "::");
        let base = self.resolve_first(&path, rooted, key);
        let namespace = join(&base, &path);
        self.view
            .namespaces
            .contains_key(&namespace)
            .then_some(namespace)
    }

    /// The repository types an alias or `using static` directive written at namespace level
    /// `key` names, with as many type parameters as it writes type arguments. From an extern
    /// alias, only those of the projects referenced under it.
    fn directive_types(&self, using: &CSharpUsing, key: &str) -> Vec<SymbolId> {
        let path = using.target.replace('.', "::");
        let all = match &using.extern_alias {
            Some(alias) => {
                let projects = self.alias_projects(alias);
                types_at(self.symbols, &path)
                    .into_iter()
                    .filter(|id| {
                        self.symbols.get(id).is_some_and(|symbol| {
                            self.view
                                .owners(&symbol.file_id)
                                .iter()
                                .any(|owner| projects.iter().any(|(project, _)| project == owner))
                        })
                    })
                    .collect()
            }
            None => {
                let base = self.resolve_first(&path, using.rooted, key);
                types_at(self.symbols, &join(&base, &path))
            }
        };
        with_arity(self.symbols, all, Some(using.arity))
    }

    /// The projects the importer references under the extern alias `alias`, each with whether a
    /// `Condition` decides the reference.
    fn alias_projects(&self, alias: &str) -> Vec<(u32, bool)> {
        self.project()
            .map(|project| {
                project
                    .extern_aliases
                    .iter()
                    .filter(|(known, _, _)| known == alias)
                    .map(|(_, project, conditional)| (*project, *conditional))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Whether the importer can name types of `owner` (`None`: a file no project compiles),
    /// in the global namespace or, with `alias`, through that extern alias.
    fn names_project(&self, owner: Option<u32>, alias: Option<&str>) -> bool {
        match (owner, self.importer, alias) {
            (_, _, Some(alias)) => owner.is_some_and(|owner| {
                self.alias_projects(alias)
                    .iter()
                    .any(|(project, _)| *project == owner)
            }),
            (None, _, None) | (_, None, None) => true,
            (Some(owner), Some(importer), None) => self.view.sees(importer, owner).is_some(),
        }
    }

    /// The repository types the lookup's name may be at the qualified name `qualified`: those
    /// declaring as many type parameters as it is written with type arguments.
    fn types_named(&self, qualified: &str) -> Vec<SymbolId> {
        with_arity(self.symbols, types_at(self.symbols, qualified), self.arity)
    }

    /// Where the first segment of a dotted name written at namespace level `key` is found: the
    /// innermost enclosing namespace holding a namespace or type of that name, else the global
    /// namespace.
    fn resolve_first(&self, path: &str, rooted: bool, key: &str) -> String {
        if rooted {
            return String::new();
        }
        let first = path.split("::").next().unwrap_or(path);
        let mut levels = key
            .split("::")
            .filter(|level| !level.is_empty())
            .collect::<Vec<_>>();
        while !levels.is_empty() {
            let base = levels.join("::");
            let candidate = join(&base, first);
            if self.view.namespaces.contains_key(&candidate)
                || !types_at(self.symbols, &candidate).is_empty()
            {
                return base;
            }
            levels.pop();
        }
        String::new()
    }

    /// The candidates of `all` the importer can name, in the global namespace or through the
    /// extern alias `alias`. A nested type is reached from inside the type declaring it, which
    /// names it whatever its accessibility. Candidates C# may or may not see are kept aside, for
    /// when nothing else answers.
    fn reachable(
        &mut self,
        all: &[SymbolId],
        nested: bool,
        alias: Option<&str>,
    ) -> Vec<(SymbolId, Reach)> {
        let (fallback, found): (Vec<_>, Vec<_>) = all
            .iter()
            .filter_map(|id| {
                let symbol = self.symbols.get(id)?;
                self.reach(symbol, nested, alias)
                    .map(|reach| (id.clone(), reach))
            })
            .partition(|(_, reach)| matches!(reach, Reach::Blind | Reach::Inaccessible));
        if self.fallback.is_empty() && !fallback.is_empty() {
            self.fallback = fallback;
            self.fallback_pending = self.pending.clone();
        }
        found
    }

    fn reach(&self, symbol: &Symbol, nested: bool, alias: Option<&str>) -> Option<Reach> {
        let firm = |access: Access| match access {
            Access::Yes => Some(Reach::Firm),
            Access::Maybe => Some(Reach::Friend),
            Access::No => None,
        };
        if !self.view.modelled {
            return firm(self.access(symbol, None, nested));
        }
        let Some(importer) = self.importer else {
            // A file of no project: nothing says what it compiles against.
            return firm(self.access(symbol, None, nested));
        };
        let mut reach = None::<Reach>;
        let mut inaccessible = false;
        for &owner in self.view.owners(&symbol.file_id) {
            let sight = match alias {
                Some(alias) => {
                    let Some(&(_, conditional)) = self
                        .alias_projects(alias)
                        .iter()
                        .find(|(project, _)| *project == owner)
                    else {
                        continue;
                    };
                    if conditional {
                        CSharpSight::Conditional
                    } else {
                        CSharpSight::Firm
                    }
                }
                None => {
                    let Some(sight) = self.view.sight(importer, owner) else {
                        continue;
                    };
                    sight
                }
            };
            let found = match (self.access(symbol, Some(owner), nested), sight) {
                (Access::No, _) => {
                    inaccessible |= matches!(
                        self.declared_access(symbol, Some(owner)),
                        Visibility::Crate | Visibility::Package
                    );
                    continue;
                }
                (Access::Yes, CSharpSight::Firm) => return Some(Reach::Firm),
                (Access::Yes, CSharpSight::Conditional) => Reach::Conditional,
                (Access::Yes, CSharpSight::Ambiguous) => Reach::Ambiguous,
                (Access::Maybe, _) => Reach::Friend,
            };
            reach.get_or_insert(found);
        }
        if reach.is_some() {
            return reach;
        }
        if inaccessible {
            return Some(Reach::Inaccessible);
        }
        let blind = alias.is_none() && self.project().is_some_and(|project| project.blind);
        if blind
            && self
                .view
                .owners(&symbol.file_id)
                .iter()
                .any(|&owner| self.access(symbol, Some(owner), nested) != Access::No)
        {
            return Some(Reach::Blind);
        }
        None
    }

    /// Whether code of the importing file can name `symbol` as compiled into `owner`.
    fn access(&self, symbol: &Symbol, owner: Option<u32>, nested: bool) -> Access {
        let access = self.declared_access(symbol, owner);
        if access == Visibility::Private && !nested {
            // A `file` type: only its own file names it.
            return if symbol.file_id == *self.file_id {
                Access::Yes
            } else {
                Access::No
            };
        }
        if nested {
            return Access::Yes;
        }
        let (Some(owner), Some(importer)) = (owner, self.importer) else {
            return Access::Yes;
        };
        // A type only a pattern named has no accessibility read; the lookup keeps it, and the
        // doubt its provenance records leaves the answer unproven.
        if owner == importer
            || matches!(
                access,
                Visibility::Public | Visibility::Protected | Visibility::Unknown
            )
        {
            return Access::Yes;
        }
        let (Some(owner), Some(importer)) = (
            self.view.projects.get(owner as usize),
            self.view.projects.get(importer as usize),
        ) else {
            return Access::No;
        };
        friendship(owner, importer)
    }

    /// The accessibility a type has in `owner`: what one of the parts that project compiles
    /// declares, else C#'s default for a type in a namespace (`internal`). A part several
    /// projects compile carries the accessibility of every project's type, so the parts' own
    /// modifiers decide.
    fn declared_access(&self, symbol: &Symbol, owner: Option<u32>) -> Visibility {
        let arity = type_arity(symbol);
        let mut declared = None::<Visibility>;
        let mut unread = false;
        for part in types_at(self.symbols, &symbol.qualified_name)
            .iter()
            .filter_map(|id| self.symbols.get(id))
            .filter(|part| type_arity(part) == arity)
            .filter(|part| match owner {
                Some(owner) => self.view.owners(&part.file_id).contains(&owner),
                None => true,
            })
        {
            match part.signature.as_deref().and_then(declared_access) {
                Some(Some(visibility)) => {
                    if declared.is_none_or(|known| access_rank(visibility) > access_rank(known)) {
                        declared = Some(visibility);
                    }
                }
                Some(None) => {}
                None => unread = true,
            }
        }
        match declared {
            Some(visibility) => visibility,
            None if !unread => Visibility::Crate,
            None => symbol.visibility,
        }
    }

    /// Records, as doubts in `into`, the types of `all` (at namespace level `key`) the project
    /// model cannot place for the importer: in a file no project compiles, one a `Condition`
    /// decides, or a project it does not see while it may see more than the index knows.
    fn unplaceable_doubts(&self, all: &[SymbolId], key: &str, into: &mut BTreeSet<String>) {
        let Some(importer) = self.importer else {
            return;
        };
        let blind = self.project().is_some_and(|project| project.blind);
        let unplaceable = all
            .iter()
            .filter_map(|id| self.symbols.get(id))
            .any(|symbol| {
                let owners = self.view.owners(&symbol.file_id);
                let placement = self.view.files.get(&symbol.file_id);
                owners.is_empty()
                    || placement.is_some_and(|placement| placement.conditional || placement.unread)
                    || (blind
                        && !owners
                            .iter()
                            .any(|&owner| self.view.sees(importer, owner).is_some()))
            });
        if unplaceable {
            into.insert(format!(
                "a type `{}` in {} is one the project model cannot place",
                self.name,
                describe_namespace(key)
            ));
        }
    }

    /// Records, as a doubt in `into`, an `internal` type of `all` (at namespace level `key`) in a
    /// project the importer sees but is no friend of: C# skips a type it cannot access, but a
    /// friend declaration the index does not read (one a build target writes) may grant access.
    fn inaccessible_doubts(&self, all: &[SymbolId], key: &str, into: &mut BTreeSet<String>) {
        let Some(importer) = self.importer else {
            return;
        };
        let skipped = all
            .iter()
            .filter_map(|id| self.symbols.get(id))
            .any(|symbol| {
                self.view.owners(&symbol.file_id).iter().any(|&owner| {
                    self.view.sees(importer, owner).is_some()
                        && self.access(symbol, Some(owner), false) == Access::No
                        && matches!(
                            self.declared_access(symbol, Some(owner)),
                            Visibility::Crate | Visibility::Package
                        )
                })
            });
        if skipped {
            into.insert(format!(
                "an `internal` `{}` in {} is skipped as inaccessible, which a friend declaration the index does not read may make accessible",
                self.name,
                describe_namespace(key)
            ));
        }
    }

    /// Whether code compiled by the importer may see types from outside the repository directly
    /// in `namespace` (`::`-joined): one a package the project references is named after, near
    /// or within, whatever project of the repository is named after it too; or a `System` or
    /// `Microsoft` namespace, unless a project of the repository is named within it.
    fn shares_with_packages(&self, namespace: &str) -> bool {
        let dotted = namespace.replace("::", ".");
        let within = |outer: &str, inner: &str| {
            inner == outer
                || inner
                    .strip_prefix(outer)
                    .is_some_and(|rest| rest.starts_with('.'))
        };
        if let Some(project) = self.project() {
            let named = project.packages.iter().any(|id| {
                // `Vendor.Logging.Abstractions` puts its types in `Vendor.Logging`.
                let prefix = id.rsplit_once('.').map(|(prefix, _)| prefix);
                within(id, &dotted)
                    || (dotted.contains('.') && within(&dotted, id))
                    || prefix.is_some_and(|prefix| prefix.contains('.') && within(prefix, &dotted))
            });
            if named {
                return true;
            }
        }
        let mut prefix = dotted.as_str();
        loop {
            if self.view.project_namespaces.contains(prefix) {
                return false;
            }
            match prefix.rsplit_once('.') {
                Some((outer, _)) => prefix = outer,
                None => break,
            }
        }
        if self.view.project_namespace_prefixes.contains(&dotted) {
            return false;
        }
        within("System", &dotted) || within("Microsoft", &dotted)
    }
}

/// Whether `importer` is a friend of `owner`: its assembly name, and every other name a
/// `Condition` may give it, among the friends `owner` declares in every build configuration.
/// The doubt of a type level whose qualified name the file declares several types of.
fn unknown_owner(type_name: &str) -> String {
    format!(
        "the file declares more than one type `{type_name}`, and the lookup cannot tell which one the name is written in"
    )
}

fn friendship(owner: &CSharpCompilation, importer: &CSharpCompilation) -> Access {
    let firm = |name: &String| owner.friends.contains(name);
    let maybe = |name: &String| owner.conditional_friends.contains(name);
    let names =
        || std::iter::once(&importer.assembly_name).chain(&importer.conditional_assembly_names);
    if names().all(firm) {
        Access::Yes
    } else if names().any(|name| firm(name) || maybe(name)) {
        Access::Maybe
    } else {
        Access::No
    }
}

fn better_access(known: Access, other: Access) -> Access {
    match (known, other) {
        (Access::Yes, _) | (_, Access::Yes) => Access::Yes,
        (Access::Maybe, _) | (_, Access::Maybe) => Access::Maybe,
        _ => Access::No,
    }
}

/// The C# types whose qualified name is `qualified`.
pub(crate) fn types_at(symbols: &SymbolIndex, qualified: &str) -> Vec<SymbolId> {
    symbols
        .by_qualified
        .get(qualified)
        .into_iter()
        .flatten()
        .filter(|id| symbols.get(id).is_some_and(is_csharp_type))
        .cloned()
        .collect()
}

/// The types of `all` that declare `arity` type parameters (all of them for `None`), and those
/// whose header the index did not read.
fn with_arity(symbols: &SymbolIndex, all: Vec<SymbolId>, arity: Option<u32>) -> Vec<SymbolId> {
    let Some(arity) = arity else {
        return all;
    };
    all.into_iter()
        .filter(|id| {
            symbols.get(id).is_some_and(|symbol| {
                type_arity(symbol).is_none_or(|declared| declared == arity as usize)
            })
        })
        .collect()
}

fn is_csharp_type(symbol: &Symbol) -> bool {
    symbol.language == Language::CSharp
        && matches!(
            symbol.kind,
            SymbolKind::Class | SymbolKind::Interface | SymbolKind::Trait
        )
}

fn join(namespace: &str, name: &str) -> String {
    if namespace.is_empty() {
        name.to_string()
    } else {
        format!("{namespace}::{name}")
    }
}

fn describe_namespace(key: &str) -> String {
    if key.is_empty() {
        "the global namespace".to_string()
    } else {
        format!("`{}`", key.replace("::", "."))
    }
}

/// The number of type parameters a type's header declares: `Entry` is 0, `Entry<T>` 1. `None`
/// when the header is not read.
pub fn type_arity(symbol: &Symbol) -> Option<usize> {
    let signature = symbol.signature.as_deref()?;
    let name = symbol.name.as_str();
    // The declared name is the first whole word of that spelling: a base list comes after it.
    let at = signature.match_indices(name).find_map(|(at, _)| {
        let before = signature[..at].chars().next_back();
        let after = signature[at + name.len()..].chars().next();
        let whole = before.is_none_or(|ch| !(ch.is_alphanumeric() || ch == '_' || ch == '@'))
            && after.is_none_or(|ch| !(ch.is_alphanumeric() || ch == '_'));
        whole.then_some(at + name.len())
    })?;
    let rest = signature[at..].trim_start();
    if !rest.starts_with('<') {
        return Some(0);
    }
    let mut depth = 0usize;
    let mut count = 1;
    for ch in rest.chars() {
        match ch {
            '<' => depth += 1,
            '>' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(count);
                }
            }
            ',' if depth == 1 => count += 1,
            _ => {}
        }
    }
    None
}

/// The repository types of C# type `type_id`'s qualified name with another number of type
/// parameters, when a part of the type names its own name in its base list
/// (`class Entry : Entry<object>`, `class Entry<T> : Entry`): a member called on the type may be
/// one such a type declares, which a call site that records no argument cannot tell apart.
pub(crate) fn csharp_same_name_bases(symbols: &SymbolIndex, type_id: &SymbolId) -> Vec<SymbolId> {
    let Some(symbol) = symbols.get(type_id) else {
        return Vec::new();
    };
    if symbol.language != Language::CSharp {
        return Vec::new();
    }
    let arity = type_arity(symbol);
    let (own, others): (Vec<_>, Vec<_>) = types_at(symbols, &symbol.qualified_name)
        .into_iter()
        .partition(|id| {
            symbols
                .get(id)
                .is_some_and(|part| type_arity(part) == arity)
        });
    let named = own.iter().filter_map(|id| symbols.get(id)).any(|part| {
        part.signature
            .as_deref()
            .is_some_and(|signature| base_names(signature, &part.name).contains(&part.name))
    });
    if named {
        others
    } else {
        Vec::new()
    }
}

/// The simple names of the types a C# type header's base list names: `Entry` and `IRow` for
/// `public class Entry<T>(int size) : Entry, Acme.IRow<T> where T : class`.
fn base_names(signature: &str, name: &str) -> Vec<String> {
    bases_of(signature, name)
        .into_iter()
        .map(|(base, _)| base)
        .collect()
}

/// How many type arguments the base list of the C# type header `signature` (of the type `name`)
/// writes the base `base` with (its last segment, for a dotted name); `None` when the header
/// does not name it, or names it with different numbers.
pub(crate) fn csharp_base_arity(signature: &str, name: &str, base: &str) -> Option<u32> {
    let simple = base.rsplit(['.', ':']).next().unwrap_or(base);
    let mut arities = bases_of(signature, name)
        .into_iter()
        .filter(|(written, _)| written == simple)
        .map(|(_, arity)| arity);
    let first = arities.next()?;
    arities.all(|arity| arity == first).then_some(first)
}

/// Each base a C# type header's base list names, by its simple name, with how many type
/// arguments it is written with.
fn bases_of(signature: &str, name: &str) -> Vec<(String, u32)> {
    let Some(at) = signature.match_indices(name).find_map(|(at, _)| {
        let before = signature[..at].chars().next_back();
        let after = signature[at + name.len()..].chars().next();
        (before.is_none_or(|ch| !(ch.is_alphanumeric() || ch == '_' || ch == '@'))
            && after.is_none_or(|ch| !(ch.is_alphanumeric() || ch == '_')))
        .then_some(at + name.len())
    }) else {
        return Vec::new();
    };
    // Past the type parameters and a primary constructor's parameters, to the `:`.
    let mut depth = 0i32;
    let mut list = None;
    let header = &signature[at..];
    for (offset, ch) in header.char_indices() {
        match ch {
            '<' | '(' => depth += 1,
            '>' | ')' => depth -= 1,
            // A `where` clause before any `:` constrains type parameters: there is no base list.
            'w' if depth == 0
                && header[offset..].starts_with("where")
                && header[..offset]
                    .ends_with(|ch: char| ch.is_whitespace() || ch == '>' || ch == ')') =>
            {
                break;
            }
            ':' if depth == 0 => {
                list = Some(&signature[at + offset + 1..]);
                break;
            }
            '{' | ';' if depth == 0 => break,
            _ => {}
        }
    }
    let Some(list) = list else {
        return Vec::new();
    };
    let mut names = Vec::new();
    let mut depth = 0i32;
    let mut current = String::new();
    let push = |current: &mut String, names: &mut Vec<(String, u32)>| {
        let base = current.split(['<', '(']).next().unwrap_or_default();
        let base = base.rsplit(['.', ':']).next().unwrap_or_default().trim();
        // The type arguments: the commas at the top of the first `<...>`, if it comes before a
        // primary constructor's arguments.
        let mut arity = 0;
        if let Some(open) = current
            .find('<')
            .filter(|open| current.find('(').is_none_or(|paren| *open < paren))
        {
            arity = 1;
            let mut depth = 0i32;
            for ch in current[open..].chars() {
                match ch {
                    '<' | '(' => depth += 1,
                    '>' | ')' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    ',' if depth == 1 => arity += 1,
                    _ => {}
                }
            }
        }
        if !base.is_empty() {
            names.push((base.to_string(), arity));
        }
        current.clear();
    };
    for ch in list.chars() {
        match ch {
            '<' | '(' => depth += 1,
            '>' | ')' => depth -= 1,
            ',' if depth == 0 => {
                push(&mut current, &mut names);
                continue;
            }
            '{' | ';' if depth == 0 => break,
            _ => {}
        }
        // The constraints of a `where` clause name no base.
        if depth == 0 && ch.is_whitespace() {
            if let Some(before) = current.trim_end().strip_suffix("where") {
                if before.is_empty() || before.ends_with(|ch: char| ch.is_whitespace() || ch == '>')
                {
                    current = before.to_string();
                    push(&mut current, &mut names);
                    return names;
                }
            }
        }
        current.push(ch);
    }
    push(&mut current, &mut names);
    names
}

/// The accessibility a C# type's header (`public sealed partial class Ledger`) declares:
/// `Some(None)` when it declares none, `None` when no type keyword is read. The parser's reading
/// (`protected internal` is `protected`, `private protected` and `internal` are crate, `file`
/// is private).
fn declared_access(signature: &str) -> Option<Option<Visibility>> {
    let words = signature.split_whitespace().collect::<Vec<_>>();
    let keyword = words.iter().position(|word| {
        matches!(
            *word,
            "class" | "struct" | "interface" | "record" | "enum" | "delegate"
        )
    })?;
    let modifiers = &words[..keyword];
    let has = |modifier: &str| modifiers.contains(&modifier);
    Some(if has("public") {
        Some(Visibility::Public)
    } else if has("protected") {
        Some(if has("private") {
            Visibility::Crate
        } else {
            Visibility::Protected
        })
    } else if has("internal") {
        Some(Visibility::Crate)
    } else if has("private") || has("file") {
        Some(Visibility::Private)
    } else {
        None
    })
}

fn access_rank(visibility: Visibility) -> u8 {
    match visibility {
        Visibility::Unknown => 0,
        Visibility::Private => 1,
        Visibility::Crate | Visibility::Package => 2,
        Visibility::Protected => 3,
        Visibility::Public => 4,
    }
}

/// Whether the C# types of `targets` are the parts of one `partial` type: one qualified name,
/// one arity, and `partial` on every part.
pub fn parts_of_one_type(symbols: &SymbolIndex, targets: &[SymbolId]) -> bool {
    let parts = targets
        .iter()
        .filter_map(|id| symbols.get(id))
        .collect::<Vec<_>>();
    if parts.len() != targets.len() || parts.is_empty() {
        return false;
    }
    let names = parts
        .iter()
        .map(|part| (&part.qualified_name, type_arity(part)))
        .collect::<HashSet<_>>();
    names.len() == 1
        && (parts.len() == 1
            || parts.iter().all(|part| {
                part.signature.as_deref().is_some_and(|signature| {
                    signature.split_whitespace().any(|word| word == "partial")
                })
            }))
}

#[cfg(test)]
mod tests {
    use super::{base_names, csharp_base_arity};

    #[test]
    fn a_base_list_names_its_types_without_arguments_or_constraints() {
        assert_eq!(
            base_names(
                "public abstract class Entry<T>(int size) : Entry, Acme.IRow<T, int> where T : class, new()",
                "Entry"
            ),
            vec!["Entry", "IRow"]
        );
        assert_eq!(
            base_names("public abstract class Bag : Bag<Item> {", "Bag"),
            vec!["Bag"]
        );
        assert_eq!(
            base_names("internal sealed class Sack : global::Acme.Bag", "Sack"),
            vec!["Bag"]
        );
        assert!(base_names("public class Plain<T> where T : Base", "Plain").is_empty());
        assert!(base_names("public class Plain", "Plain").is_empty());
    }

    #[test]
    fn a_base_lists_entry_says_how_many_type_arguments_it_is_written_with() {
        let header = "internal sealed class Entry<TKey, TValue> : Entry, Acme.IRow<TKey, Map<int, TValue>>, IRow";
        assert_eq!(csharp_base_arity(header, "Entry", "Entry"), Some(0));
        assert_eq!(csharp_base_arity(header, "Entry", "Acme.Row"), None);
        // Two entries of one name written with different numbers: no one answer.
        assert_eq!(csharp_base_arity(header, "Entry", "IRow"), None);
        assert_eq!(
            csharp_base_arity(
                "public class Sack(int size) : Bag<Item>(size)",
                "Sack",
                "Bag"
            ),
            Some(1)
        );
        assert_eq!(
            csharp_base_arity("public class Pair : Map<int, List<string>>", "Pair", "Map"),
            Some(2)
        );
    }

    /// A C# class `qualified` declared over `lines` of `src/Holder.cs` with `signature`.
    fn class(
        qualified: &str,
        signature: &str,
        lines: (u32, u32),
        file: &str,
    ) -> open_kioku_core::Symbol {
        use open_kioku_core::{
            Confidence, EvidenceSourceType, FileId, Language, LineRange, Symbol, SymbolId,
            SymbolKind, Visibility,
        };
        let name = qualified.rsplit("::").next().unwrap_or(qualified);
        Symbol {
            id: SymbolId::new(format!("{qualified}{signature}")),
            name: name.into(),
            qualified_name: qualified.into(),
            kind: SymbolKind::Class,
            file_id: FileId::new(file),
            range: Some(LineRange {
                start: lines.0,
                end: lines.1,
            }),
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

    /// Looks `Entry` up inside `Acme::App::Holder` of `src/Holder.cs` with neither scopes nor
    /// bound bases, the doubt it records.
    fn doubt_of(symbols: Vec<open_kioku_core::Symbol>) -> String {
        let mut repository = open_kioku_semantic_model::SemanticRepository::default();
        for namespace in ["Acme", "Acme::App"] {
            repository
                .csharp
                .namespaces
                .insert(namespace.to_string(), vec![None]);
        }
        let symbols = crate::index::SymbolIndex::build(symbols);
        super::csharp_type_answer(
            &repository,
            &symbols,
            None,
            &open_kioku_core::FileId::new("src/Holder.cs"),
            None,
            "Acme::App::Holder",
            "Entry",
        )
        .doubt
        .unwrap_or_default()
    }

    /// Without the scopes of the name, a file declaring `Holder` and `Holder<T>` does not say
    /// which one the name is written in: what either nests or inherits is not taken as certain.
    #[test]
    fn a_type_level_the_file_declares_two_types_of_is_doubted_without_scopes() {
        let file = "src/Holder.cs";
        let nesting = doubt_of(vec![
            class("Acme::App::Holder", "public class Holder", (3, 8), file),
            class(
                "Acme::App::Holder::Entry",
                "public class Entry",
                (5, 7),
                file,
            ),
            class(
                "Acme::App::Holder",
                "public class Holder<T>",
                (10, 13),
                file,
            ),
        ]);
        assert!(nesting.contains("more than one type `Holder`"), "{nesting}");
        let inheriting = doubt_of(vec![
            class(
                "Acme::App::Holder",
                "public class Holder : Base",
                (3, 5),
                file,
            ),
            class("Acme::App::Holder", "public class Holder<T>", (7, 10), file),
            class(
                "Acme::App::Entry",
                "public class Entry",
                (1, 3),
                "src/Entry.cs",
            ),
        ]);
        assert!(
            inheriting.contains("more than one type `Holder`"),
            "{inheriting}"
        );
        let one = doubt_of(vec![
            class(
                "Acme::App::Holder",
                "public class Holder : Base",
                (3, 5),
                file,
            ),
            class(
                "Acme::App::Entry",
                "public class Entry",
                (1, 3),
                "src/Entry.cs",
            ),
        ]);
        assert!(
            one.contains("a base of `Holder` may declare a nested `Entry`, which the lookup does not read here"),
            "{one}"
        );
    }
}
