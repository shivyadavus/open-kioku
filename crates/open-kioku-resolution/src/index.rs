use open_kioku_core::{
    Binding, CSharpUnread, FileId, ModuleDeclarationSite, ModuleId, RustEnumVariants,
    RustImplBlock, RustTypeAlias, Scope, ScopeId, ScopeKind, SourceRange, Symbol, SymbolId,
    SymbolKind,
};
use smallvec::SmallVec;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

#[derive(Debug, Clone, Default)]
pub struct SymbolIndex {
    pub by_id: HashMap<SymbolId, Symbol>,
    pub by_name: HashMap<String, SmallVec<[SymbolId; 4]>>,
    pub by_qualified: HashMap<String, SmallVec<[SymbolId; 2]>>,
    pub by_file: HashMap<FileId, Vec<SymbolId>>,
    pub by_file_name: HashMap<(FileId, String), SmallVec<[SymbolId; 2]>>,
    pub by_file_scope_name: HashMap<(FileId, ScopeId, String), SmallVec<[SymbolId; 2]>>,
    pub by_module: HashMap<ModuleId, Vec<SymbolId>>,
    pub by_parent: HashMap<SymbolId, Vec<SymbolId>>,
    /// Every C# namespace the repository declares a part of, by qualified name with each of its
    /// enclosing namespaces: `Acme` and `Acme::Ledger` for `namespace Acme.Ledger`.
    pub csharp_namespaces: HashSet<String>,
    /// What C# files read through syntax errors may declare that no symbol records (#712).
    pub csharp_unread: CSharpUnreadIndex,
}

/// What the C# files read through syntax errors may declare that no symbol records (#712).
#[derive(Debug, Clone, Default)]
pub struct CSharpUnreadIndex {
    /// Each name a method lost to a syntax error in a file tree-sitter read may have, with one
    /// such file. Where it was lost is not known, so it may be an overload of any type's.
    pub methods: HashMap<String, FileId>,
    /// Each name a type lost, or misplaced, by a syntax error may have where the text does not
    /// settle its place, with one such file.
    pub types: HashMap<String, FileId>,
    /// The lost types whose place the text settles, by simple name.
    pub placed_types: HashMap<String, Vec<(open_kioku_core::CSharpLostType, FileId)>>,
    /// The files read by pattern only, by file.
    pub by_pattern: Vec<CSharpPatternFile>,
}

/// A C# file read by pattern only: its types are recorded, and none of their members.
#[derive(Debug, Clone)]
pub struct CSharpPatternFile {
    pub file_id: FileId,
    /// Every name the file writes directly before `(` or `<`, in every `#if` branch: a
    /// superset of the names of the methods it declares.
    pub methods: HashSet<String>,
    /// Whether it may declare an extension method.
    pub extensions: bool,
    /// Whether it may hold a part of a partial type.
    pub partial: bool,
    /// The namespaces each of its declarations is in, by qualified name; `None` for any.
    pub namespaces: Option<Vec<String>>,
}

impl SymbolIndex {
    pub fn build(symbols: Vec<Symbol>) -> Self {
        let mut index = Self::default();
        for sym in symbols {
            if sym.language == open_kioku_core::Language::CSharp && sym.kind == SymbolKind::Package
            {
                let mut prefix = String::new();
                for level in sym.qualified_name.split("::") {
                    if !prefix.is_empty() {
                        prefix.push_str("::");
                    }
                    prefix.push_str(level);
                    index.csharp_namespaces.insert(prefix.clone());
                }
            }
            index
                .by_name
                .entry(sym.name.clone())
                .or_default()
                .push(sym.id.clone());
            index
                .by_qualified
                .entry(sym.qualified_name.clone())
                .or_default()
                .push(sym.id.clone());
            index
                .by_file
                .entry(sym.file_id.clone())
                .or_default()
                .push(sym.id.clone());
            index
                .by_file_name
                .entry((sym.file_id.clone(), sym.name.clone()))
                .or_default()
                .push(sym.id.clone());
            if let Some(scope_id) = &sym.scope_id {
                index
                    .by_file_scope_name
                    .entry((sym.file_id.clone(), scope_id.clone(), sym.name.clone()))
                    .or_default()
                    .push(sym.id.clone());
            }
            if let Some(mod_id) = &sym.module_id {
                index
                    .by_module
                    .entry(mod_id.clone())
                    .or_default()
                    .push(sym.id.clone());
            }
            if let Some(parent_id) = &sym.parent_symbol_id {
                index
                    .by_parent
                    .entry(parent_id.clone())
                    .or_default()
                    .push(sym.id.clone());
            }
            index.by_id.insert(sym.id.clone(), sym);
        }
        for values in index.by_name.values_mut() {
            values.sort_by(|left, right| left.0.cmp(&right.0));
            values.dedup();
        }
        for values in index.by_qualified.values_mut() {
            values.sort_by(|left, right| left.0.cmp(&right.0));
            values.dedup();
        }
        for values in index.by_file.values_mut() {
            values.sort_by(|left, right| left.0.cmp(&right.0));
            values.dedup();
        }
        for values in index.by_file_name.values_mut() {
            values.sort_by(|left, right| left.0.cmp(&right.0));
            values.dedup();
        }
        for values in index.by_file_scope_name.values_mut() {
            values.sort_by(|left, right| left.0.cmp(&right.0));
            values.dedup();
        }
        for values in index.by_module.values_mut() {
            values.sort_by(|left, right| left.0.cmp(&right.0));
            values.dedup();
        }
        for values in index.by_parent.values_mut() {
            values.sort_by(|left, right| left.0.cmp(&right.0));
            values.dedup();
        }
        index
    }

    /// Records what each C# file read through syntax errors may declare unseen.
    pub fn record_csharp_unread(&mut self, files: Vec<(FileId, CSharpUnread)>) {
        for (file_id, unread) in files {
            for name in &unread.types {
                self.csharp_unread
                    .types
                    .entry(name.clone())
                    .or_insert_with(|| file_id.clone());
            }
            if unread.by_pattern {
                self.csharp_unread.by_pattern.push(CSharpPatternFile {
                    methods: unread.methods.into_iter().collect(),
                    extensions: unread.extensions,
                    partial: unread.partial,
                    namespaces: unread.namespaces.map(|namespaces| {
                        namespaces
                            .iter()
                            .map(|namespace| namespace.replace('.', "::"))
                            .collect()
                    }),
                    file_id,
                });
                continue;
            }
            for name in unread.methods {
                self.csharp_unread
                    .methods
                    .entry(name)
                    .or_insert_with(|| file_id.clone());
            }
            for lost in unread.placed_types {
                let name = lost
                    .qualified_name
                    .rsplit("::")
                    .next()
                    .unwrap_or_default()
                    .to_string();
                self.csharp_unread
                    .placed_types
                    .entry(name)
                    .or_default()
                    .push((lost, file_id.clone()));
            }
        }
        self.csharp_unread
            .by_pattern
            .sort_by(|left, right| left.file_id.0.cmp(&right.file_id.0));
    }

    pub fn get(&self, id: &SymbolId) -> Option<&Symbol> {
        self.by_id.get(id)
    }

    pub fn lookup_name(&self, name: &str) -> &[SymbolId] {
        self.by_name.get(name).map(|v| v.as_slice()).unwrap_or(&[])
    }

    pub fn lookup_file_scope_name(
        &self,
        file_id: &FileId,
        scope_id: &ScopeId,
        name: &str,
    ) -> &[SymbolId] {
        self.by_file_scope_name
            .get(&(file_id.clone(), scope_id.clone(), name.to_owned()))
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    pub fn lookup_file_name(&self, file_id: &FileId, name: &str) -> &[SymbolId] {
        self.by_file_name
            .get(&(file_id.clone(), name.to_owned()))
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }
}

#[derive(Debug, Clone, Default)]
pub struct ScopeIndex {
    pub scopes: HashMap<ScopeId, Scope>,
    /// The scope of each Rust `mod` item, by the module symbol that owns it. The parser gives a
    /// bodiless `mod name;` a scope too, so only [`ScopeIndex::module_body`] says which is a block.
    modules_by_owner: HashMap<SymbolId, ScopeId>,
    /// The body scope of each type, such as a Rust `struct`, by the type symbol that owns it;
    /// `None` for an owner with more than one.
    types_by_owner: HashMap<SymbolId, Option<ScopeId>>,
    /// Whether each `mod` scope has a body, from the declarations the parser recorded.
    module_has_body: HashMap<ScopeId, bool>,
    /// `mod` scopes that enclose another scope, which only a block can.
    modules_with_children: HashSet<ScopeId>,
    /// Where the declared module tree places each Rust file of a crate's module tree.
    rust_module_placements: HashMap<FileId, RustModulePlacement>,
    /// The library crates each Rust file can name by crate name, by that name.
    rust_crate_names: HashMap<FileId, Arc<RustCrateNames>>,
    /// The crates outside the repository each Rust file can name by crate name.
    rust_external_crates: HashMap<FileId, Arc<BTreeSet<String>>>,
    /// The modules configuration selects a file for, by the qualified-name prefix of the crate
    /// root whose tree holds them.
    rust_configured_modules: HashMap<String, RustConfiguredModules>,
    /// The Rust files whose crates read a `use` path's first segment in scope (the 2018 edition
    /// and later). In a 2015 crate it is read from the crate root (#632).
    rust_in_scope_use_paths: HashSet<FileId>,
    /// What each name a Rust module brings in with `use` rather than defines names, by the
    /// qualified name tree-sitter would give an item of that name in the module's file
    /// (`src::lib::issue_token` for `pub use auth::issue_token;` in `src/lib.rs`, #476).
    rust_reexports: HashMap<String, RustReexport>,
    /// The Rust structs, enums, unions and type aliases that are types alone (#643): a braced
    /// struct, not a tuple or unit one, whose name is also its constructor's.
    rust_type_only_items: HashSet<SymbolId>,
    /// The variants of each Rust `enum`, by its symbol (#641).
    rust_enum_variants: HashMap<SymbolId, Vec<String>>,
    /// The Rust unit structs, whose name's value is an instance of the struct (#654).
    rust_unit_structs: HashSet<SymbolId>,
    /// The type each Rust `type` alias is written to stand for, by the alias's symbol (#639).
    rust_type_aliases: HashMap<SymbolId, String>,
    /// Each Rust `impl` block, by the scope its methods are declared in (#639).
    rust_impl_blocks: HashMap<ScopeId, RustImplBlock>,
    /// The Rust files where a trait the index does not know may be in scope (#639): see
    /// [`ScopeIndex::rust_trait_scope_is_open`].
    rust_open_trait_scopes: HashSet<FileId>,
}

/// What a name a Rust module brings in with `use` names, for a path through the module:
/// `crate::issue_token` after `pub use auth::issue_token;` in the crate root is
/// `auth::issue_token` (#476). Every step of the chain is exact, or the name is not recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustReexport {
    /// The file whose `use` declarations bring the name in. A path names it only where the
    /// module tree places this file in the path's crate.
    pub file: FileId,
    /// What a path written in the file's own crate names, through any of its module-level `use`
    /// declarations.
    pub in_crate: RustReexportNamespaces,
    /// What a path written in another crate names, through `pub use` declarations alone.
    pub from_other_crates: RustReexportNamespaces,
}

/// What a re-exported Rust name names in each namespace (#643). A module may define a braced
/// `struct S` and bring in a `fn S` with a glob: a call path `m::S()` names the function, the
/// value, and a type path `m::S::new()` the struct.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RustReexportNamespaces {
    /// What a path naming a type reaches.
    pub types: Option<RustReexported>,
    /// What a call path reaches.
    pub values: Option<RustReexported>,
}

impl RustReexportNamespaces {
    /// What the name is in `namespace`.
    pub fn get(&self, namespace: RustNamespace) -> Option<&RustReexported> {
        match namespace {
            RustNamespace::Type => self.types.as_ref(),
            RustNamespace::Value => self.values.as_ref(),
        }
    }

    /// Whether the name is recorded in neither namespace.
    pub fn is_empty(&self) -> bool {
        self.types.is_none() && self.values.is_none()
    }
}

/// A Rust namespace a path reads a name in (#643). A type and a value of one name are separate
/// items: a call names a value, and a path to a type, or through one to its associated function,
/// names a type. Macros live in a namespace of their own, which no path the index reads
/// resolves in: a `macro_rules!` is not an item it records, and a macro invocation is not a
/// call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RustNamespace {
    /// Modules, structs, enums, unions, traits and type aliases.
    Type,
    /// Functions, constants, statics, and the constructors of tuple and unit structs.
    Value,
}

/// What a re-exported Rust name names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RustReexported {
    /// One item, reached through a chain of exact steps.
    Item(SymbolId),
    /// The items of the name in each file a module configuration selects may hold, none of them
    /// proven.
    Alternatives {
        items: Vec<SymbolId>,
        files: RustModuleFiles,
    },
    /// The module defines an item of the name, and a `use` beside it brings in another, which a
    /// `cfg` or another namespace may make the name: the items are candidates, none proven.
    Ambiguous(Vec<SymbolId>),
}

/// The library crates code of one crate names by crate name: the dependencies its package's
/// manifest declares on packages of the repository, and its own package's library. Each is placed
/// as its library crate root is, with `module` the crate root's.
pub type RustCrateNames = BTreeMap<String, RustModulePlacement>;

/// Where a Rust file of a package's module tree sits, for paths the resolver spells from file
/// paths as tree-sitter spells qualified names (`crates/app/src/auth.rs` is `crates::app::src::auth`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustModulePlacement {
    /// Qualified-name prefix of the directory holding the crate's module tree: `crates::app::src`.
    pub crate_dir: String,
    /// Qualified-name prefixes of the crate root files whose module tree holds the file, such as
    /// `crates::app::src::lib`. A package with both `lib.rs` and `main.rs` is two crates, and a
    /// module either declares belongs to that one only.
    pub crate_roots: Vec<String>,
    /// The file's module below the crate root (`["auth", "keys"]`, empty for a crate root) when
    /// every module from the root down is declared as a file by the module above it, or by a
    /// `mod name;` inside inline `mod` blocks of the file above it (#633). `None` for a file the
    /// tree does not place there, such as the default location of a `#[path]` module, a file a
    /// `#[path]` mounts, one below an inline `mod` block that has a `path` attribute, or one
    /// declared inside a macro: its `self::` and `super::` paths cannot be read off its path, and
    /// a path must not end in it.
    pub module: Option<Vec<String>>,
    /// The file may also be compiled into a crate other than those of `crate_roots`: a crate
    /// root the index could not read may declare it, or another crate mounts it with `#[path]`.
    /// A `crate::`, `self::` or `super::` path written in it names an item of each crate, so none
    /// is read from it; a path from one of `crate_roots` still ends in it.
    pub in_other_crates: bool,
    /// Every crate that may compile the file mounts it at the place `module` spells, so the
    /// module files below it are the same files in each crate: a `self::` or `super::` path that
    /// ends below the file's own module names the same item wherever the file is compiled, and is
    /// read even when `in_other_crates` is set. Not so for a file another crate mounts with
    /// `#[path]` (other than a `mod.rs`), whose `mod` items that crate reads from its directory.
    pub own_subtree_in_every_crate: bool,
}

/// The modules of one crate whose file configuration selects (#613): a `mod` item whose `path`
/// attributes are `cfg_attr`s beside its default location, or several `#[cfg]`-gated `mod` items
/// of one name, naming more than one file between them. Rustc compiles one of those files on a
/// given build, and the index does not model the build, so a path into such a module, or below
/// it, reaches an item of each file but proves none. Modules are spelled below the crate root, as
/// [`RustModulePlacement::module`] is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RustConfiguredModules {
    /// The modules whose `mod` items choose between files.
    pub choices: BTreeSet<Vec<String>>,
    /// Each module at or below a choice, with the files that may hold it.
    pub files: BTreeMap<Vec<String>, RustModuleFiles>,
    /// The route to each file at or below a choice that the module tree reaches by one route
    /// alone, by its repository-relative path without `.rs` (#624). A file two routes reach, such
    /// as one both alternatives mount, has none.
    pub routes: BTreeMap<String, RustModuleRoute>,
    /// The repository-relative path without `.rs` of each indexed file at or below a choice.
    pub stems: BTreeMap<FileId, String>,
    /// For each module whose files the index may not all know, the files whose `mod` items for
    /// it hold a `path` the index cannot read or name a file it did not index. A choice's own
    /// declaring file is placed, so it is below no choice.
    pub unread_by: BTreeMap<Vec<String>, BTreeSet<String>>,
}

/// Where a file at or below a configuration choice sits: a build compiles it only with the file
/// this route names for each module above it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RustModuleRoute {
    /// The module the file holds, below the crate root.
    pub module: Vec<String>,
    /// The file each module from the outermost choice above the file down to `module` is
    /// compiled from on a build that compiles the file, repository-relative without `.rs`.
    pub files: BTreeMap<Vec<String>, String>,
}

impl RustModuleRoute {
    /// Whether one build may compile the files of both routes: they name the same file for
    /// every module both hold.
    pub fn agrees_with(&self, other: &Self) -> bool {
        self.files.iter().all(|(module, file)| {
            other
                .files
                .get(module)
                .is_none_or(|other_file| other_file == file)
        })
    }
}

/// The files a module at or below a configuration choice may be compiled from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RustModuleFiles {
    /// Repository-relative paths without `.rs`, sorted.
    pub files: Vec<String>,
    /// A `path` attribute of the choice the index cannot read, or a file of it that was not
    /// indexed, may name another file.
    pub unread: bool,
}

impl RustModuleFiles {
    /// One file, which the index read.
    fn is_single(&self) -> bool {
        self.files.len() == 1 && !self.unread
    }
}

/// What a module path at or below a module whose file configuration selects names, read from
/// one file (#613, #624).
#[derive(Debug, Clone)]
pub struct RustConfiguredRead<'s> {
    modules: &'s RustConfiguredModules,
    from: Option<&'s RustModuleRoute>,
    /// The innermost choice the module is at or below.
    pub choice: Vec<String>,
    /// The files that may hold the module on a build that compiles the reading file; `None` for a
    /// module below the choice that no followed file module is, such as a type or an inline `mod`
    /// block.
    pub files: Option<RustModuleFiles>,
    /// The files that may hold the choice on such a build.
    pub choice_files: RustModuleFiles,
    /// The reading file is compiled only with one readable file for every choice on the path, so
    /// the path names that file's module and the path proves what it reaches there.
    pub proven: bool,
}

impl RustConfiguredRead<'_> {
    /// Whether a build that compiles the reading file may compile `file`: it is below no choice,
    /// or its route agrees with the reading file's.
    pub fn may_compile(&self, file: &FileId) -> bool {
        self.modules
            .stems
            .get(file)
            .is_none_or(|stem| self.modules.route_agrees(stem, self.from))
    }
}

impl RustConfiguredModules {
    /// What `module` names, read from a file whose route is `from` (`None` for a file below no
    /// choice, or one another crate compiles): every file of the module that agrees with the
    /// route, so a file inside one alternative reaches that alternative's files alone. `None`
    /// when the module is below no choice.
    pub fn read<'s>(
        &'s self,
        module: &[String],
        from: Option<&'s RustModuleRoute>,
    ) -> Option<RustConfiguredRead<'s>> {
        let choice = (1..=module.len())
            .rev()
            .map(|len| &module[..len])
            .find(|prefix| self.choices.contains(*prefix))?;
        let choice_files = self.files_from(choice, from)?;
        let files = self.files_from(module, from);
        let proven = from.is_some()
            && files.as_ref().unwrap_or(&choice_files).is_single()
            && (1..=module.len())
                .map(|len| &module[..len])
                .filter(|prefix| self.choices.contains(*prefix))
                .all(|prefix| {
                    self.files_from(prefix, from)
                        .is_some_and(|files| files.is_single())
                });
        Some(RustConfiguredRead {
            modules: self,
            from,
            choice: choice.to_vec(),
            files,
            choice_files,
            proven,
        })
    }

    /// The route of the file at `stem`, when the tree reaches it by one route alone and it holds
    /// `placed`, the module the tree places it at, if any: a file also declared as another module
    /// is compiled with no choice made.
    pub fn route_of(&self, stem: &str, placed: Option<&[String]>) -> Option<&RustModuleRoute> {
        self.routes
            .get(stem)
            .filter(|route| placed.is_none_or(|placed| placed == route.module.as_slice()))
    }

    /// The files of `module` a build that compiles a file of route `from` may compile it from.
    fn files_from(
        &self,
        module: &[String],
        from: Option<&RustModuleRoute>,
    ) -> Option<RustModuleFiles> {
        let files = self.files.get(module)?;
        let Some(from) = from else {
            return Some(files.clone());
        };
        // The reading file is compiled only with the file its own route names for the module.
        if let Some(own) = from.files.get(module) {
            return Some(RustModuleFiles {
                files: vec![own.clone()],
                unread: false,
            });
        }
        Some(RustModuleFiles {
            files: files
                .files
                .iter()
                .filter(|stem| self.route_agrees(stem, Some(from)))
                .cloned()
                .collect(),
            unread: files.unread
                && self.unread_by.get(module).is_none_or(|declaring| {
                    declaring
                        .iter()
                        .any(|stem| self.route_agrees(stem, Some(from)))
                }),
        })
    }

    /// Whether the file at `stem` may be compiled with a file of route `from`. A file without a
    /// route of its own may be.
    fn route_agrees(&self, stem: &str, from: Option<&RustModuleRoute>) -> bool {
        match (self.routes.get(stem), from) {
            (Some(route), Some(from)) => route.agrees_with(from),
            _ => true,
        }
    }
}

/// What the `mod` item a module symbol names turned out to be.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ModuleBody<'s> {
    /// An inline `mod name { .. }` block, and its scope.
    Inline(&'s Scope),
    /// `mod name;`, whose items live in another file.
    OutOfLine,
    /// The index cannot tell.
    Unknown,
}

impl ScopeIndex {
    pub fn build(scopes: Vec<Scope>) -> Self {
        let mut index = Self::default();
        for scope in &scopes {
            if scope.kind == ScopeKind::Module {
                if let Some(owner) = &scope.owner_symbol_id {
                    index
                        .modules_by_owner
                        .insert(owner.clone(), scope.id.clone());
                }
            }
            if scope.kind == ScopeKind::Class {
                if let Some(owner) = &scope.owner_symbol_id {
                    index
                        .types_by_owner
                        .entry(owner.clone())
                        .and_modify(|found| *found = None)
                        .or_insert_with(|| Some(scope.id.clone()));
                }
            }
        }
        let module_scopes = index.modules_by_owner.values().collect::<HashSet<_>>();
        let modules_with_children = scopes
            .iter()
            .filter_map(|scope| scope.parent_id.as_ref())
            .filter(|parent| module_scopes.contains(parent))
            .cloned()
            .collect();
        index.modules_with_children = modules_with_children;
        for scope in scopes {
            index.scopes.insert(scope.id.clone(), scope);
        }
        index
    }

    /// Records which `mod` scopes have a body. A declaration and the scope of its item share
    /// the enclosing scope and the item's range.
    pub fn record_module_declarations(&mut self, declarations: &[ModuleDeclarationSite]) {
        let by_site = self
            .modules_by_owner
            .values()
            .filter_map(|id| self.scopes.get(id))
            .map(|scope| {
                (
                    (scope.parent_id.as_ref(), range_key(&scope.range)),
                    &scope.id,
                )
            })
            .collect::<HashMap<_, _>>();
        let mut has_body = HashMap::new();
        for declaration in declarations {
            let key = (declaration.scope_id.as_ref(), range_key(&declaration.range));
            if let Some(scope_id) = by_site.get(&key) {
                has_body.insert((*scope_id).clone(), declaration.has_body);
            }
        }
        self.module_has_body.extend(has_body);
    }

    /// Records where the declared module tree places Rust files. A Rust `crate::`, `self::` or
    /// `super::` path whose target the resolver spells from file paths starts only in a recorded
    /// file, is read against that file's own crate, and ends only in a file placed in that crate.
    pub fn record_rust_module_placements(
        &mut self,
        placements: HashMap<FileId, RustModulePlacement>,
    ) {
        self.rust_module_placements.extend(placements);
    }

    /// Where `file` sits in its crate's module tree, when it is recorded.
    pub(crate) fn rust_module_placement(&self, file: &FileId) -> Option<&RustModulePlacement> {
        self.rust_module_placements.get(file)
    }

    /// Records the modules configuration selects a file for, by crate root.
    pub fn record_rust_configured_modules(
        &mut self,
        modules: HashMap<String, RustConfiguredModules>,
    ) {
        self.rust_configured_modules.extend(modules);
    }

    /// Whether `module` of a crate of `placement` is at or below a module whose file
    /// configuration selects, and which files may hold it, read from `caller`, the file the path
    /// is written in (`None` for one in another crate). `None` also when the tree places the
    /// caller below the same choice: that file is compiled only with the file of the choice that
    /// holds it, so a path that stays below the choice names that file's modules alone, as the
    /// tree places them, unless a `mod` item outside the choice also reaches it. A caller the
    /// tree does not place, such as a file a `path` attribute mounts, is read by its route
    /// instead (#624).
    pub(crate) fn rust_configured_module(
        &self,
        placement: &RustModulePlacement,
        caller: Option<&FileId>,
        module: &[String],
    ) -> Option<RustConfiguredRead<'_>> {
        placement.crate_roots.iter().find_map(|root| {
            let configured = self.rust_configured_modules.get(root)?;
            let caller_module = caller.and(placement.module.as_deref());
            let stem = caller.and_then(|caller| configured.stems.get(caller));
            let from = stem.and_then(|stem| configured.route_of(stem, caller_module));
            let read = configured.read(module, from)?;
            // A placed file the walk found no one route to, such as one a `path` attribute
            // outside the choice also mounts, is compiled whichever file the choice takes.
            if caller_module.is_some_and(|caller| caller.starts_with(&read.choice))
                && (stem.is_none() || from.is_some())
            {
                return None;
            }
            Some(read)
        })
    }

    /// The module `file` holds by its route through the modules of `placement`'s crate whose file
    /// configuration selects (#633): for a file a `path` attribute mounts inside one alternative,
    /// which the tree does not place, the module that alternative makes it, so a `self::` or
    /// `super::` path written there is read off that module. `None` for a file with no one route,
    /// such as one both alternatives mount, and when the crates of `placement` disagree.
    pub(crate) fn rust_routed_module(
        &self,
        placement: &RustModulePlacement,
        file: &FileId,
    ) -> Option<&[String]> {
        let mut found = None;
        for root in &placement.crate_roots {
            let configured = self.rust_configured_modules.get(root)?;
            let stem = configured.stems.get(file)?;
            let module = configured.route_of(stem, None)?.module.as_slice();
            if found.is_some_and(|known| known != module) {
                return None;
            }
            found = Some(module);
        }
        found
    }

    /// Whether `name` in `file` names a crate its package can name: a dependency its manifest
    /// declares, inside the repository or not, its own library from another of its crates, or
    /// `std`, `core` or `alloc`. A Rust path whose first segment names such a crate and a module
    /// in scope may start from either (#626, #632).
    pub fn rust_names_crate(&self, file: &FileId, name: &str) -> bool {
        self.rust_named_crate(file, name).is_some() || self.rust_names_external_crate(file, name)
    }

    /// Records the Rust files whose crates read a `use` path's first segment in scope, the 2018
    /// edition and later, as their manifests set it.
    pub fn record_rust_in_scope_use_paths(&mut self, files: HashSet<FileId>) {
        self.rust_in_scope_use_paths.extend(files);
    }

    /// Whether a `use` path written in `file` looks its first segment up in scope, as the 2018
    /// edition and later do. Not for a file of a 2015 crate, where it is read from the crate root,
    /// nor for one whose edition the index could not read.
    pub(crate) fn rust_reads_use_paths_in_scope(&self, file: &FileId) -> bool {
        self.rust_in_scope_use_paths.contains(file)
    }

    /// Records which library crates each Rust file names by crate name. A path through one of
    /// those names is read from that crate's root.
    pub fn record_rust_crate_names(&mut self, names: HashMap<FileId, Arc<RustCrateNames>>) {
        self.rust_crate_names.extend(names);
    }

    /// The library crate `file` names `crate_name`, when it names one of the repository.
    pub(crate) fn rust_named_crate(
        &self,
        file: &FileId,
        crate_name: &str,
    ) -> Option<&RustModulePlacement> {
        self.rust_crate_names.get(file)?.get(crate_name)
    }

    /// Records which crates outside the repository each Rust file names by crate name: the
    /// dependencies its package's manifest places outside the repository.
    pub fn record_rust_external_crates(&mut self, names: HashMap<FileId, Arc<BTreeSet<String>>>) {
        self.rust_external_crates.extend(names);
    }

    /// Whether `crate_name` in `file` names a crate outside the repository: the standard library's
    /// `std`, `core` or `alloc`, or a dependency the file's package places outside the repository,
    /// unless a crate of the repository answers to the name.
    pub(crate) fn rust_names_external_crate(&self, file: &FileId, crate_name: &str) -> bool {
        if self.rust_named_crate(file, crate_name).is_some() {
            return false;
        }
        matches!(crate_name, "std" | "core" | "alloc")
            || self
                .rust_external_crates
                .get(file)
                .is_some_and(|crates| crates.contains(crate_name))
    }

    /// Whether the declared module tree places `file` at its path in a crate of `placement`.
    pub(crate) fn is_placed_in_crate_of(
        &self,
        file: &FileId,
        placement: &RustModulePlacement,
    ) -> bool {
        self.rust_module_placement(file).is_some_and(|target| {
            target.module.is_some()
                && target.crate_dir == placement.crate_dir
                && target
                    .crate_roots
                    .iter()
                    .any(|root| placement.crate_roots.contains(root))
        })
    }

    /// Records what the names Rust modules bring in with `use` name (#476).
    pub fn record_rust_reexports(&mut self, reexports: HashMap<String, RustReexport>) {
        self.rust_reexports.extend(reexports);
    }

    /// What the name a Rust path spells as `qualified` names through the `use` declarations of
    /// the module holding it, when that module brings the name in.
    pub(crate) fn rust_reexport(&self, qualified: &str) -> Option<&RustReexport> {
        self.rust_reexports.get(qualified)
    }

    /// Records the Rust type items that are not also values, and the variants of each enum, as
    /// the parser read them (#641, #643).
    pub fn record_rust_type_items(
        &mut self,
        type_only: impl IntoIterator<Item = SymbolId>,
        enum_variants: impl IntoIterator<Item = RustEnumVariants>,
    ) {
        self.rust_type_only_items.extend(type_only);
        self.rust_enum_variants.extend(
            enum_variants
                .into_iter()
                .map(|found| (found.enum_symbol_id, found.variants)),
        );
    }

    /// Whether the Rust item `symbol` lives in `namespace` (#643). A struct, enum, union or
    /// type alias is a type, and a tuple or unit struct also a value: any of them the parser
    /// did not read as a type alone counts as both, as does a symbol of a kind no Rust item has.
    pub fn rust_in_namespace(&self, symbol: &Symbol, namespace: RustNamespace) -> bool {
        match symbol.kind {
            SymbolKind::Module
            | SymbolKind::Package
            | SymbolKind::Trait
            | SymbolKind::Interface => namespace == RustNamespace::Type,
            SymbolKind::Class => {
                namespace == RustNamespace::Type || !self.rust_type_only_items.contains(&symbol.id)
            }
            SymbolKind::Function
            | SymbolKind::Method
            | SymbolKind::Constant
            | SymbolKind::Variable
            | SymbolKind::Field => namespace == RustNamespace::Value,
            SymbolKind::Test
            | SymbolKind::Endpoint
            | SymbolKind::DatabaseTable
            | SymbolKind::Unknown => true,
        }
    }

    /// The variants of the Rust `enum` `item`, `None` for any other item.
    pub fn rust_enum_variants(&self, item: &SymbolId) -> Option<&[String]> {
        self.rust_enum_variants.get(item).map(Vec::as_slice)
    }

    /// Records the Rust unit structs, `type` aliases and `impl` blocks the parser read (#639,
    /// #654).
    pub fn record_rust_type_shapes(
        &mut self,
        unit_structs: impl IntoIterator<Item = SymbolId>,
        aliases: impl IntoIterator<Item = RustTypeAlias>,
        impl_blocks: impl IntoIterator<Item = RustImplBlock>,
    ) {
        self.rust_unit_structs.extend(unit_structs);
        self.rust_type_aliases.extend(
            aliases
                .into_iter()
                .map(|alias| (alias.alias_symbol_id, alias.target)),
        );
        self.rust_impl_blocks.extend(
            impl_blocks
                .into_iter()
                .map(|block| (block.scope_id.clone(), block)),
        );
    }

    /// Whether the Rust struct `item` is a unit struct.
    pub fn rust_is_unit_struct(&self, item: &SymbolId) -> bool {
        self.rust_unit_structs.contains(item)
    }

    /// The type the Rust `type` alias `alias` is written to stand for, `None` for any other
    /// symbol and for an alias of a type parameter.
    pub fn rust_alias_target(&self, alias: &SymbolId) -> Option<&str> {
        self.rust_type_aliases.get(alias).map(String::as_str)
    }

    /// The Rust `impl` block whose methods are declared in `scope`.
    pub fn rust_impl_block(&self, scope: &ScopeId) -> Option<&RustImplBlock> {
        self.rust_impl_blocks.get(scope)
    }

    /// Records the Rust files where a trait the index does not know may be in scope.
    pub fn record_rust_open_trait_scopes(&mut self, files: impl IntoIterator<Item = FileId>) {
        self.rust_open_trait_scopes.extend(files);
    }

    /// Whether a trait whose methods the index does not know may be in scope in the Rust file
    /// `file` (#639): one an import from outside the repository and the standard library may
    /// bring in, or a glob that may bring one in. Such a trait implemented for `Rc<S>` or
    /// `Box<S>` may answer a method call on one before `S` does.
    pub fn rust_trait_scope_is_open(&self, file: &FileId) -> bool {
        self.rust_open_trait_scopes.contains(file)
    }

    /// The block scope of the inline `mod name { .. }` item `module`, `None` for a `mod name;`
    /// or one the index cannot tell.
    pub fn inline_module_body(&self, module: &SymbolId) -> Option<&Scope> {
        match self.module_body(module) {
            ModuleBody::Inline(body) => Some(body),
            ModuleBody::OutOfLine | ModuleBody::Unknown => None,
        }
    }

    pub fn get(&self, id: &ScopeId) -> Option<&Scope> {
        self.scopes.get(id)
    }

    /// The one body scope of the type `owner`, such as the scope a Rust `struct`'s fields are
    /// declared in.
    pub(crate) fn type_body(&self, owner: &SymbolId) -> Option<&Scope> {
        self.types_by_owner
            .get(owner)?
            .as_ref()
            .and_then(|id| self.scopes.get(id))
    }

    /// What the `mod` item of `module` is. Without its declaration, a `mod` scope enclosing
    /// another scope is a block, and an empty one is either.
    pub(crate) fn module_body(&self, module: &SymbolId) -> ModuleBody<'_> {
        let Some(scope) = self
            .modules_by_owner
            .get(module)
            .and_then(|id| self.scopes.get(id))
        else {
            return ModuleBody::Unknown;
        };
        match self.module_has_body.get(&scope.id) {
            Some(true) => ModuleBody::Inline(scope),
            Some(false) => ModuleBody::OutOfLine,
            None if self.modules_with_children.contains(&scope.id) => ModuleBody::Inline(scope),
            None => ModuleBody::Unknown,
        }
    }
}

fn range_key(range: &SourceRange) -> (u32, u32, u32, u32) {
    (
        range.start_line,
        range.start_column,
        range.end_line,
        range.end_column,
    )
}

#[derive(Debug, Clone, Default)]
pub struct BindingIndex {
    pub bindings_by_scope_name: HashMap<(ScopeId, String), Vec<Binding>>,
}

impl BindingIndex {
    pub fn build(bindings: Vec<Binding>) -> Self {
        let mut index = Self::default();
        for binding in bindings {
            index
                .bindings_by_scope_name
                .entry((binding.scope_id.clone(), binding.name.clone()))
                .or_default()
                .push(binding);
        }
        for values in index.bindings_by_scope_name.values_mut() {
            values.sort_by(|left, right| {
                (
                    left.range.start_line,
                    left.range.start_column,
                    left.range.end_line,
                    left.range.end_column,
                )
                    .cmp(&(
                        right.range.start_line,
                        right.range.start_column,
                        right.range.end_line,
                        right.range.end_column,
                    ))
                    .then_with(|| left.id.0.cmp(&right.id.0))
            });
        }
        index
    }

    pub fn resolve_before(
        &self,
        scope_id: &ScopeId,
        name: &str,
        call_range: &SourceRange,
        scopes: &ScopeIndex,
    ) -> Option<&Binding> {
        let mut current = Some(scope_id.clone());
        let mut visited = std::collections::HashSet::new();
        let call_pos = (call_range.start_line, call_range.start_column);
        while let Some(sid) = current {
            if !visited.insert(sid.clone()) {
                break;
            }
            if let Some(list) = self
                .bindings_by_scope_name
                .get(&(sid.clone(), name.to_string()))
            {
                if let Some(binding) = list.iter().rev().find(|binding| {
                    (binding.range.start_line, binding.range.start_column) <= call_pos
                }) {
                    return Some(binding);
                }
            }
            current = scopes.get(&sid).and_then(|scope| scope.parent_id.clone());
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use open_kioku_core::{
        BindingId, Confidence, EvidenceSourceType, Language, LineRange, SymbolKind, Visibility,
    };

    fn symbol(id: &str, name: &str, file: &str) -> Symbol {
        Symbol {
            id: SymbolId::new(id),
            name: name.into(),
            qualified_name: format!("pkg::{id}"),
            kind: SymbolKind::Function,
            file_id: FileId::new(file),
            range: Some(LineRange { start: 1, end: 2 }),
            language: Language::Rust,
            confidence: Confidence::Exact,
            provenance: EvidenceSourceType::TreeSitter,
            module_id: None,
            parent_symbol_id: None,
            scope_id: None,
            signature: None,
            visibility: Visibility::Public,
            alias_of: None,
        }
    }

    #[test]
    fn symbol_candidate_indexes_do_not_depend_on_insertion_order() {
        let first = symbol("symbol:a", "run", "file:lib.rs");
        let second = symbol("symbol:b", "run", "file:lib.rs");

        let forward = SymbolIndex::build(vec![first.clone(), second.clone()]);
        let reversed = SymbolIndex::build(vec![second, first]);

        assert_eq!(forward.lookup_name("run"), reversed.lookup_name("run"));
        assert_eq!(
            forward.by_file.get(&FileId::new("file:lib.rs")),
            reversed.by_file.get(&FileId::new("file:lib.rs"))
        );
        assert_eq!(
            forward
                .lookup_name("run")
                .iter()
                .map(|id| id.0.as_str())
                .collect::<Vec<_>>(),
            vec!["symbol:a", "symbol:b"]
        );
        assert_eq!(
            forward
                .lookup_file_scope_name(
                    &FileId::new("file:lib.rs"),
                    &ScopeId::new("scope:file"),
                    "run"
                )
                .iter()
                .map(|id| id.0.as_str())
                .collect::<Vec<_>>(),
            Vec::<&str>::new()
        );
        assert_eq!(
            forward
                .lookup_file_name(&FileId::new("file:lib.rs"), "run")
                .iter()
                .map(|id| id.0.as_str())
                .collect::<Vec<_>>(),
            vec!["symbol:a", "symbol:b"]
        );
    }

    #[test]
    fn file_scope_name_lookup_is_deterministic_and_exact() {
        let mut first = symbol("symbol:a", "run", "file:lib.rs");
        first.scope_id = Some(ScopeId::new("scope:inner"));
        let mut second = symbol("symbol:b", "run", "file:lib.rs");
        second.scope_id = Some(ScopeId::new("scope:inner"));
        let mut third = symbol("symbol:c", "run", "file:lib.rs");
        third.scope_id = Some(ScopeId::new("scope:outer"));

        let forward = SymbolIndex::build(vec![first.clone(), second.clone(), third.clone()]);
        let reversed = SymbolIndex::build(vec![third, second, first]);
        let file_id = FileId::new("file:lib.rs");
        let inner = ScopeId::new("scope:inner");

        assert_eq!(
            forward.lookup_file_scope_name(&file_id, &inner, "run"),
            reversed.lookup_file_scope_name(&file_id, &inner, "run")
        );
        assert_eq!(
            forward
                .lookup_file_scope_name(&file_id, &inner, "run")
                .iter()
                .map(|id| id.0.as_str())
                .collect::<Vec<_>>(),
            vec!["symbol:a", "symbol:b"]
        );
        assert!(forward
            .lookup_file_scope_name(&file_id, &inner, "other")
            .is_empty());
        assert_eq!(
            forward
                .lookup_file_name(&file_id, "run")
                .iter()
                .map(|id| id.0.as_str())
                .collect::<Vec<_>>(),
            vec!["symbol:a", "symbol:b", "symbol:c"]
        );
    }

    #[test]
    fn binding_ties_have_a_deterministic_order() {
        let scope = ScopeId::new("scope:file");
        let range = SourceRange {
            start_line: 4,
            start_column: 2,
            end_line: 4,
            end_column: 8,
        };
        let make = |id: &str| Binding {
            id: BindingId::new(id),
            file_id: FileId::new("file:lib.rs"),
            scope_id: scope.clone(),
            name: "value".into(),
            declared_type: Some("Thing".into()),
            inferred_type: None,
            range: range.clone(),
        };

        let index = BindingIndex::build(vec![make("binding:z"), make("binding:a")]);
        let ids = index
            .bindings_by_scope_name
            .get(&(scope, "value".into()))
            .unwrap()
            .iter()
            .map(|binding| binding.id.0.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["binding:a", "binding:z"]);
    }
}
