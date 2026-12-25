//! Places each C# file in the .NET project model (#681): which projects compile it, which
//! projects' types those can name, and which `using` directives hold in it. The C# name lookup
//! (`open_kioku_resolution::csharp_names`) reads the result from the semantic repository.

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use open_kioku_core::csharp::{CSharpFileFacts, CSharpUsing, CSharpUsingKind};
use open_kioku_core::{File, FileId, Language, ScopeId, Symbol, SymbolKind};
use open_kioku_semantic_model::{
    CSharpCompilation, CSharpCompilations, CSharpFilePlacement, CSharpGlobalOrigin,
    CSharpGlobalUsing, DotnetModel, DotnetPatterns, DotnetProject,
};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

/// The namespaces `<ImplicitUsings>enable</ImplicitUsings>` makes `global using` directives of
/// every file of a `Microsoft.NET.Sdk` project, and of every other SDK, which adds its own.
const SDK_IMPLICIT_USINGS: [&str; 7] = [
    "System",
    "System.Collections.Generic",
    "System.IO",
    "System.Linq",
    "System.Net.Http",
    "System.Threading",
    "System.Threading.Tasks",
];
/// What `Microsoft.NET.Sdk.Web` adds.
const WEB_IMPLICIT_USINGS: [&str; 9] = [
    "System.Net.Http.Json",
    "Microsoft.AspNetCore.Builder",
    "Microsoft.AspNetCore.Hosting",
    "Microsoft.AspNetCore.Http",
    "Microsoft.AspNetCore.Routing",
    "Microsoft.Extensions.Configuration",
    "Microsoft.Extensions.DependencyInjection",
    "Microsoft.Extensions.Hosting",
    "Microsoft.Extensions.Logging",
];
/// What `Microsoft.NET.Sdk.Worker` adds.
const WORKER_IMPLICIT_USINGS: [&str; 4] = [
    "Microsoft.Extensions.Configuration",
    "Microsoft.Extensions.DependencyInjection",
    "Microsoft.Extensions.Hosting",
    "Microsoft.Extensions.Logging",
];

/// One project file, with its `Compile` patterns compiled.
struct Project<'m> {
    model: &'m DotnetProject,
    /// Repository-relative directory of the project file, `""` at the root.
    dir: String,
    default_excludes: Patterns,
    /// Its `Compile` items, in MSBuild's order.
    items: Vec<CompileItem>,
}

/// Compiled [`DotnetPatterns`].
struct Patterns {
    firm: Option<GlobSet>,
    conditional: Option<GlobSet>,
    unread: bool,
}

impl Patterns {
    fn of(patterns: &DotnetPatterns) -> Self {
        Self {
            firm: glob_set(&patterns.firm),
            conditional: glob_set(&patterns.conditional),
            unread: patterns.unread,
        }
    }

    /// Whether the patterns match `path` in every build configuration, in some, or only through
    /// a pattern the index could not read.
    fn matching(&self, path: &str) -> Match {
        if self.firm.as_ref().is_some_and(|set| set.is_match(path)) {
            Match::Firm
        } else if self
            .conditional
            .as_ref()
            .is_some_and(|set| set.is_match(path))
        {
            Match::Conditional
        } else if self.unread {
            Match::Unread
        } else {
            Match::None
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Match {
    None,
    Firm,
    Conditional,
    /// A pattern the index could not read may match.
    Unread,
}

struct CompileItem {
    include: Patterns,
    exclude: Patterns,
    remove: Patterns,
    conditional: bool,
}

fn read_projects(model: &DotnetModel) -> Vec<Project<'_>> {
    model
        .projects
        .iter()
        .map(|project| Project {
            model: project,
            dir: slash(project.project_file.parent().unwrap_or(Path::new(""))),
            default_excludes: Patterns::of(&project.default_item_excludes),
            items: project
                .compile_items
                .iter()
                .map(|item| CompileItem {
                    include: Patterns::of(&item.include),
                    exclude: Patterns::of(&item.exclude),
                    remove: Patterns::of(&item.remove),
                    conditional: item.conditional,
                })
                .collect(),
        })
        .collect()
}

/// Whether one project compiles one file, as its `Compile` items, applied in MSBuild's order,
/// leave it: `firm` in the build where no `Condition` holds, and whether a `Condition` (or an
/// item the index could not read) may decide otherwise.
#[derive(Clone, Copy, Default)]
struct Compiled {
    firm: bool,
    conditional: bool,
    unread: bool,
}

impl Compiled {
    /// An item adding (`include`) or removing the file, matched as `matched`, by an item a
    /// `Condition` guards when `guarded`.
    fn apply(&mut self, include: bool, matched: Match, guarded: bool) {
        match (matched, guarded) {
            (Match::None, _) => {}
            (Match::Firm, false) => {
                // Every configuration agrees from here on.
                self.firm = include;
                self.conditional = false;
                self.unread = false;
            }
            (Match::Firm | Match::Conditional, _) => {
                if self.firm != include || self.conditional || self.unread {
                    self.conditional = true;
                }
            }
            (Match::Unread, _) => {
                if self.firm != include || self.conditional || self.unread {
                    self.unread = true;
                }
            }
        }
    }
}

/// Places every C# file of `files`. `facts` holds what the parser read of each; `symbols` are
/// the repository's, whose C# namespaces the lookup must know.
pub(crate) fn place_csharp_files(
    model: &DotnetModel,
    files: &[File],
    symbols: &[Symbol],
    facts: &HashMap<FileId, CSharpFileFacts>,
) -> CSharpCompilations {
    let projects = read_projects(model);
    let by_path = projects
        .iter()
        .enumerate()
        .map(|(index, project)| (project.model.project_file.as_path(), index))
        .collect::<HashMap<_, _>>();
    let mut compilations = CSharpCompilations::default();
    for (index, project) in projects.iter().enumerate() {
        let all = visible_projects(&projects, &by_path, index, true);
        let firm = visible_projects(&projects, &by_path, index, false);
        let index_of = |set: &BTreeSet<usize>| {
            set.iter()
                .filter_map(|&seen| u32::try_from(seen).ok())
                .collect::<Vec<_>>()
        };
        let conditional = all
            .visible
            .difference(&firm.visible)
            .copied()
            .collect::<BTreeSet<_>>();
        let mut extern_aliases = Vec::new();
        for reference in &project.model.aliased_project_references {
            let Some(&referenced) = by_path.get(reference.project.as_path()) else {
                continue;
            };
            let Ok(referenced) = u32::try_from(referenced) else {
                continue;
            };
            for alias in &reference.aliases {
                extern_aliases.push((alias.clone(), referenced, reference.conditional));
            }
        }
        compilations.projects.push(CSharpCompilation {
            project_file: project.model.project_file.clone(),
            assembly_name: project.model.assembly_name.clone(),
            conditional_assembly_names: project.model.conditional_assembly_names.clone(),
            root_namespace: project.model.root_namespace.clone(),
            sees: index_of(&all.visible),
            sees_conditionally: index_of(&conditional),
            sees_ambiguously: index_of(&all.ambiguous),
            extern_aliases,
            package_aliases: project.model.package_aliases.clone(),
            blind: all.visible.iter().any(|&seen| {
                !projects[seen]
                    .model
                    .unresolved_project_references
                    .is_empty()
            }),
            friends: project.model.internals_visible_to.clone(),
            conditional_friends: project.model.conditional_internals_visible_to.clone(),
            global_usings: project_file_globals(project.model),
            packages: project
                .model
                .packages
                .iter()
                .map(|package| package.id.clone())
                .collect(),
        });
    }

    for file in files
        .iter()
        .filter(|file| file.language == Language::CSharp)
    {
        let path = slash(&file.path);
        let compiled = file_owners(&projects, &path);
        let owners = compiled
            .iter()
            .filter(|(_, compiled)| compiled.firm)
            .filter_map(|(owner, _)| u32::try_from(*owner).ok())
            .collect::<Vec<_>>();
        let conditional = compiled.iter().any(|(_, compiled)| compiled.conditional);
        let unread = compiled.iter().any(|(_, compiled)| compiled.unread);
        let file_facts = facts.get(&file.id);
        if let (Some(file_facts), true) = (file_facts, owners.is_empty()) {
            compilations.unplaced_global_usings.extend(
                file_facts
                    .usings
                    .iter()
                    .filter(|using| using.global)
                    .map(|using| CSharpGlobalUsing {
                        using: using.clone(),
                        origin: CSharpGlobalOrigin::File(file.id.clone()),
                    }),
            );
        }
        if let Some(file_facts) = file_facts {
            for &owner in &owners {
                let project = &mut compilations.projects[owner as usize];
                project
                    .friends
                    .extend(file_facts.internals_visible_to.iter().cloned());
                project
                    .conditional_friends
                    .extend(file_facts.conditional_internals_visible_to.iter().cloned());
                project.global_usings.extend(
                    file_facts
                        .usings
                        .iter()
                        .filter(|using| using.global)
                        .map(|using| CSharpGlobalUsing {
                            using: using.clone(),
                            origin: CSharpGlobalOrigin::File(file.id.clone()),
                        }),
                );
            }
            compilations
                .conditional_types
                .extend(file_facts.conditional_types.iter().cloned());
        }
        compilations.modelled |= !owners.is_empty();
        compilations.files.insert(
            file.id.clone(),
            CSharpFilePlacement {
                projects: owners,
                conditional,
                unread,
                arities: file_facts
                    .map(|file_facts| {
                        let mut arities = HashMap::<String, Vec<u32>>::new();
                        for written in &file_facts.arities {
                            let known = arities.entry(written.name.clone()).or_default();
                            if !known.contains(&written.arity) {
                                known.push(written.arity);
                            }
                        }
                        arities
                    })
                    .unwrap_or_default(),
                usings: file_facts
                    .map(|file_facts| file_facts.usings.clone())
                    .unwrap_or_default(),
                hidden_directives: file_facts
                    .is_some_and(|file_facts| file_facts.hidden_directives),
                conditional_namespace: file_facts
                    .is_some_and(|file_facts| file_facts.conditional_namespace),
            },
        );
    }
    for project in &mut compilations.projects {
        project.friends.sort();
        project.friends.dedup();
        project.conditional_friends.sort();
        project.conditional_friends.dedup();
        let friends = &project.friends;
        project
            .conditional_friends
            .retain(|friend| !friends.contains(friend));
        for own in [&project.root_namespace, &project.assembly_name] {
            if own.is_empty() {
                continue;
            }
            compilations.project_namespaces.insert(own.clone());
            let mut current = own.as_str();
            while let Some((outer, _)) = current.rsplit_once('.') {
                compilations
                    .project_namespace_prefixes
                    .insert(outer.to_string());
                current = outer;
            }
        }
    }

    for symbol in symbols {
        if symbol.language != Language::CSharp || symbol.kind != SymbolKind::Package {
            continue;
        }
        let owners = match compilations.owners(&symbol.file_id) {
            [] => vec![None],
            owners => owners.iter().copied().map(Some).collect(),
        };
        let mut current = symbol.qualified_name.as_str();
        while !current.is_empty() {
            let declared = compilations
                .namespaces
                .entry(current.to_string())
                .or_default();
            for owner in &owners {
                if !declared.contains(owner) {
                    declared.push(*owner);
                }
            }
            current = current.rsplit_once("::").map_or("", |(outer, _)| outer);
        }
    }
    compilations
}

/// The project file each C# file is compiled into, for grouping the parts of a `partial` type:
/// the one project compiling it. A file several projects compile (a linked or shared file) is
/// left out of the map and joins every project with a part of its type; a file no project file
/// the index read compiles is placed by `fallback` (the nearest directory holding one).
pub(crate) fn csharp_file_projects(
    compilations: &CSharpCompilations,
    files: &[File],
    mut fallback: impl FnMut(&File) -> Option<PathBuf>,
) -> HashMap<FileId, PathBuf> {
    files
        .iter()
        .filter(|file| file.language == Language::CSharp)
        .filter_map(|file| {
            let project = match compilations.owners(&file.id) {
                [] => fallback(file)?,
                [only] => compilations.projects[*only as usize].project_file.clone(),
                _ => return None,
            };
            Some((file.id.clone(), project))
        })
        .collect()
}

/// The projects whose `Compile` items may take in `path` (repository-relative), each with how:
/// see [`Compiled`]. The SDK's default item comes first: the deepest project whose directory
/// holds the file takes it, unless `bin/`, `obj/`, a hidden directory or `DefaultItemExcludes`
/// leaves it out. Each of the project's own items then adds the files its `Include` names less
/// its `Exclude`, or takes out what its `Remove` names from the items before it.
///
/// MSBuild's default glob also reaches into a project nested in another's directory; a project
/// laid out that way removes the nested one's files (or builds them twice), so only the deepest
/// project takes them by default.
fn file_owners(projects: &[Project<'_>], path: &str) -> Vec<(usize, Compiled)> {
    let mut defaults = Vec::<(usize, usize)>::new();
    for (index, project) in projects.iter().enumerate() {
        if !project.model.default_compile_items && !project.model.conditional_default_compile_items
        {
            continue;
        }
        let Some(relative) = strip_dir(path, &project.dir) else {
            continue;
        };
        // The SDK leaves `bin/`, `obj/` and hidden directories out of its default items.
        let directories = relative.rsplit_once('/').map_or("", |(dir, _)| dir);
        let mut segments = directories.split('/').filter(|segment| !segment.is_empty());
        let first = segments.clone().next();
        if first.is_some_and(|first| {
            first.eq_ignore_ascii_case("bin") || first.eq_ignore_ascii_case("obj")
        }) || segments.any(|segment| segment.starts_with('.'))
        {
            continue;
        }
        let depth = if project.dir.is_empty() {
            0
        } else {
            project.dir.split('/').count()
        };
        defaults.push((index, depth));
    }
    let deepest = defaults.iter().map(|(_, depth)| *depth).max();
    let mut owners = Vec::new();
    for (index, project) in projects.iter().enumerate() {
        let mut compiled = Compiled::default();
        if defaults.contains(&(index, deepest.unwrap_or_default())) {
            let on = project.model.default_compile_items;
            let guarded = project.model.conditional_default_compile_items;
            match project.default_excludes.matching(path) {
                Match::Firm => {}
                Match::None => {
                    compiled.firm = on;
                    compiled.conditional = guarded;
                }
                Match::Conditional => {
                    compiled.firm = on;
                    compiled.conditional = true;
                }
                Match::Unread => {
                    compiled.firm = on;
                    compiled.conditional = guarded;
                    compiled.unread = true;
                }
            }
        }
        for item in &project.items {
            // An `Include` the index could not read names no file it knows of.
            let included = match item.include.matching(path) {
                Match::Unread => Match::None,
                included => included,
            };
            let added = match (included, item.exclude.matching(path)) {
                (Match::None, _) | (_, Match::Firm) => Match::None,
                (Match::Firm, Match::None) => Match::Firm,
                (Match::Firm, Match::Unread) => Match::Unread,
                (_, _) => Match::Conditional,
            };
            compiled.apply(true, added, item.conditional);
            compiled.apply(false, item.remove.matching(path), item.conditional);
        }
        if compiled.firm || compiled.conditional || compiled.unread {
            owners.push((index, compiled));
        }
    }
    owners
}

/// `path` relative to `dir` (both repository-relative), when `dir` holds it.
fn strip_dir<'p>(path: &'p str, dir: &str) -> Option<&'p str> {
    if dir.is_empty() {
        return Some(path);
    }
    path.strip_prefix(dir)?.strip_prefix('/')
}

/// The projects one project can name types of.
struct Visible {
    /// Itself and the projects it references, and with transitive references (an SDK-style
    /// project's default) everything those reference in turn.
    visible: BTreeSet<usize>,
    /// Those of `visible` it references under an extern alias and reaches transitively as
    /// well.
    ambiguous: BTreeSet<usize>,
}

/// The projects `index` can name types of. Without `conditional`, a reference a `Condition`
/// guards is not followed, nor are references transitively when a `Condition` decides whether
/// they are.
///
/// Transitive references are what NuGet's restore graph holds: every project a referenced
/// project references, less those `PrivateAssets="all"` keeps to itself and those
/// `ReferenceOutputAssembly="false"` leaves out of the graph. The SDK adds them as plain
/// `ProjectReference` items (`IncludeTransitiveProjectReferences`), so a project reached
/// through a reference with `Aliases` is in the global namespace all the same. The aliased
/// project itself is not, unless `global` is one of its aliases.
fn visible_projects(
    projects: &[Project<'_>],
    by_path: &HashMap<&Path, usize>,
    index: usize,
    conditional: bool,
) -> Visible {
    let model = projects[index].model;
    let transitive = if conditional {
        model.transitive_project_references || model.conditional_transitive_project_references
    } else {
        model.transitive_project_references && !model.conditional_transitive_project_references
    };
    let mut visible = BTreeSet::from([index]);
    let mut aliased_only = BTreeSet::new();
    let mut pending = Vec::new();
    for reference in &model.project_references {
        if !conditional && model.conditional_project_references.contains(reference) {
            continue;
        }
        let Some(&referenced) = by_path.get(reference.as_path()) else {
            continue;
        };
        visible.insert(referenced);
        pending.push(referenced);
    }
    for reference in &model.aliased_project_references {
        if reference.global || (!conditional && reference.conditional) {
            continue;
        }
        let Some(&referenced) = by_path.get(reference.project.as_path()) else {
            continue;
        };
        aliased_only.insert(referenced);
        pending.push(referenced);
    }
    if !transitive {
        pending.clear();
    }
    let mut expanded = BTreeSet::from([index]);
    let mut reached = BTreeSet::new();
    while let Some(current) = pending.pop() {
        if !expanded.insert(current) {
            continue;
        }
        let model = projects[current].model;
        let plain = model.project_references.iter().filter(|reference| {
            !model.private_project_references.contains(reference)
                && (conditional || !model.conditional_project_references.contains(reference))
        });
        let aliased = model
            .aliased_project_references
            .iter()
            .filter(|reference| {
                !reference.global && !reference.private && (conditional || !reference.conditional)
            })
            .map(|reference| &reference.project);
        for reference in plain.chain(aliased) {
            let Some(&referenced) = by_path.get(reference.as_path()) else {
                continue;
            };
            if referenced == index {
                continue;
            }
            reached.insert(referenced);
            visible.insert(referenced);
            pending.push(referenced);
        }
    }
    let ambiguous = aliased_only.intersection(&reached).copied().collect();
    Visible { visible, ambiguous }
}

/// A glob set of repository-relative MSBuild patterns, matched case-insensitively as MSBuild on
/// Windows does; `None` when there are none or none compiles.
fn glob_set(patterns: &[String]) -> Option<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    let mut added = false;
    for pattern in patterns {
        if let Ok(glob) = GlobBuilder::new(pattern)
            .literal_separator(true)
            .case_insensitive(true)
            .build()
        {
            builder.add(glob);
            added = true;
        }
    }
    if !added {
        return None;
    }
    builder.build().ok()
}

/// The `global using` directives a project file declares: with implicit usings on, its SDK's
/// defaults, then its `<Using>` items, less the namespaces `<Using Remove>` takes out. Those a
/// `Condition` decides are marked conditional.
fn project_file_globals(project: &DotnetProject) -> Vec<CSharpGlobalUsing> {
    let global =
        |kind, target: &str, arity, alias: Option<String>, conditional, origin| CSharpGlobalUsing {
            using: CSharpUsing {
                scope_id: ScopeId::new(""),
                namespace: String::new(),
                kind,
                target: target.to_string(),
                arity,
                alias,
                global: true,
                rooted: false,
                extern_alias: None,
                line: 0,
                conditional,
            },
            origin,
        };
    let mut globals = Vec::new();
    if project.implicit_usings {
        let extra: &[&str] = match project.sdk.as_deref() {
            Some("Microsoft.NET.Sdk.Web") => &WEB_IMPLICIT_USINGS,
            Some("Microsoft.NET.Sdk.Worker") => &WORKER_IMPLICIT_USINGS,
            _ => &[],
        };
        for target in SDK_IMPLICIT_USINGS.iter().chain(extra) {
            globals.push(global(
                CSharpUsingKind::Namespace,
                target,
                0,
                None,
                project.conditional_implicit_usings,
                CSharpGlobalOrigin::Implicit,
            ));
        }
    }
    for using in &project.usings {
        let kind = if using.alias.is_some() {
            CSharpUsingKind::Alias
        } else if using.is_static {
            CSharpUsingKind::Static
        } else {
            CSharpUsingKind::Namespace
        };
        // The target as a dotted name, without its type arguments.
        let target = using
            .target
            .split_once('<')
            .map_or(using.target.as_str(), |(name, _)| name)
            .trim();
        globals.push(global(
            kind,
            target,
            using.arity,
            using.alias.clone(),
            using.conditional,
            CSharpGlobalOrigin::ProjectFile,
        ));
    }
    globals.retain(|global| {
        global.using.alias.is_some() || !project.removed_usings.contains(&global.using.target)
    });
    for global in &mut globals {
        if global.using.alias.is_none()
            && project
                .conditional_removed_usings
                .contains(&global.using.target)
        {
            global.using.conditional = true;
        }
    }
    globals
}

fn slash(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}
