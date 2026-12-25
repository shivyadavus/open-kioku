use open_kioku_core::csharp::CSharpUsing;
use open_kioku_core::{EvidenceId, FileId, Language, ModuleId, ScopeId, SymbolId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ModuleInfo {
    pub id: ModuleId,
    pub language: Language,
    pub semantic_path: String,
    pub project_root: PathBuf,
    pub source_root: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ProjectRoot {
    pub path: PathBuf,
    pub language: Language,
    pub package_name: Option<String>,
    pub source_roots: Vec<PathBuf>,
    /// Repository-relative root file of a Rust package's library crate when its manifest sets one
    /// with `[lib] path`; `None` means the default `src/lib.rs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library_root: Option<PathBuf>,
    /// The binary, integration test, example and bench crate roots a Rust package's manifest
    /// names, and the target kinds whose auto-discovery it turns off.
    #[serde(default, skip_serializing_if = "CargoTargets::is_empty")]
    pub cargo_targets: CargoTargets,
    /// What a Rust package's manifest declares about the package itself and the packages it
    /// depends on, when the manifest parses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cargo_manifest: Option<CargoManifest>,
}

/// A parsed `Cargo.toml`: its package, its workspace, and the dependencies it declares on other
/// packages of the repository.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CargoManifest {
    /// `[package] name`; `None` for a virtual workspace manifest, which declares no package.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    /// `[lib] proc-macro = true`: the library is a procedural-macro crate, whose macros expand
    /// into code of the crates that use them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub proc_macro: bool,
    /// The manifest has a `[workspace]` table.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub workspace: bool,
    /// Repository-relative path prefixes of the workspace's `members`, each glob cut at its first
    /// wildcard; a literal member ends in `/`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspace_members: Vec<String>,
    /// Dependencies on packages whose manifests are in the repository, found through a `path`
    /// (directly, or from `[workspace.dependencies]` for `name.workspace = true`). A registry or
    /// git dependency names no directory here and is left out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<CargoDependency>,
    /// Dependencies the manifest places outside the repository: a registry or git dependency, or
    /// a `path` that leaves the repository, whose package the workspace root's `[patch]` or
    /// `[replace]` does not point at a `path` in the repository. No item of their crates is
    /// indexed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub external_dependencies: Vec<CargoExternalDependency>,
    /// The Rust edition the package's crates are compiled with: `[package] edition`, the
    /// workspace's `[workspace.package] edition` for `edition.workspace = true`, or `2015` when
    /// the package sets none. It decides where a `use` path's first segment is looked up: from
    /// the crate root in 2015, in scope since 2018. `None` for a virtual manifest, and for an
    /// edition the manifest does not let the index read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edition: Option<String>,
}

/// One dependency of a Rust package on a package outside the repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CargoExternalDependency {
    /// The name the dependent's code writes the dependency's crate under: the dependency table's
    /// key with `-` read as `_`.
    pub crate_name: String,
    pub kind: CargoDependencyKind,
}

impl CargoExternalDependency {
    /// Whether code of the crate rooted at `importer` can name this dependency; see
    /// [`CargoDependency::visible_to`].
    pub fn visible_to(&self, importer: CargoImporter) -> bool {
        match importer {
            CargoImporter::BuildScript => self.kind == CargoDependencyKind::Build,
            CargoImporter::Crate => self.kind != CargoDependencyKind::Build,
        }
    }
}

/// One dependency of a Rust package on another package of the repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CargoDependency {
    /// The name the dependent's code writes the dependency's crate under, with `-` read as `_`:
    /// the key of a renamed dependency (`alias = { package = "real" }`), otherwise the
    /// dependency's library crate name. `None` while the dependency's own manifest has not been
    /// read, and for one whose directory holds no discovered manifest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crate_name: Option<String>,
    /// The key the dependency table writes, which is the package name unless it renames one.
    pub key: String,
    /// The package the dependency names: `package = "..."`, or the key.
    pub package: String,
    /// Repository-relative directory of the dependency's manifest, keyed by path rather than
    /// package name: two workspaces may each have a package of one name.
    pub manifest_dir: PathBuf,
    pub kind: CargoDependencyKind,
    /// Declared under `[target.'cfg(...)'.*dependencies]`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub target_specific: bool,
    /// Declared with `workspace = true` and read from the workspace's `[workspace.dependencies]`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inherited: bool,
}

impl CargoDependency {
    /// Whether code of the crate rooted at `importer` can name this dependency: a build script
    /// only its build dependencies, every other crate of the package its normal and dev ones
    /// (`#[cfg(test)]` code of the library and binaries included).
    pub fn visible_to(&self, importer: CargoImporter) -> bool {
        match importer {
            CargoImporter::BuildScript => self.kind == CargoDependencyKind::Build,
            CargoImporter::Crate => self.kind != CargoDependencyKind::Build,
        }
    }
}

/// Which dependency table declared a dependency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CargoDependencyKind {
    Normal,
    Dev,
    Build,
}

/// The kind of crate a file compiled into, as far as which dependencies it can name goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CargoImporter {
    BuildScript,
    Crate,
}

/// What a Cargo manifest says about its package's non-library targets.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CargoTargets {
    /// Repository-relative crate root files of the `[[bin]]`, `[[test]]`, `[[example]]` and
    /// `[[bench]]` targets whose `path` is set, and of those a target kind with auto-discovery
    /// turned off names without one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roots: Vec<PathBuf>,
    /// Target kinds whose files Cargo does not discover (`autobins = false`, `autotests = false`,
    /// `autoexamples = false`, `autobenches = false`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_autodiscovered: Vec<CargoTargetKind>,
}

impl CargoTargets {
    pub fn is_empty(&self) -> bool {
        self.roots.is_empty() && self.not_autodiscovered.is_empty()
    }

    /// Whether Cargo discovers the crate roots of `kind` from the package's file layout.
    pub fn autodiscovers(&self, kind: CargoTargetKind) -> bool {
        !self.not_autodiscovered.contains(&kind)
    }
}

/// A kind of Cargo target other than the library. Cargo's target kinds are a closed set, so the
/// enum is exhaustive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CargoTargetKind {
    Bin,
    Test,
    Example,
    Bench,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PathAlias {
    pub owner_root: PathBuf,
    pub pattern: String,
    pub targets: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ProjectModel {
    pub roots: Vec<ProjectRoot>,
    pub modules: HashMap<ModuleId, ModuleInfo>,
    pub aliases: Vec<PathAlias>,
    pub dependencies: HashSet<String>,
    /// The .NET projects and solutions of the repository (#681).
    #[serde(default)]
    pub dotnet: DotnetModel,
}

/// The .NET project files (`.csproj`) and solutions (`.sln`, `.slnx`) of a repository, as the
/// import resolver reads them: which project compiles each C# file, which projects each one
/// references, and the `using` directives a project applies to all of its files.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DotnetModel {
    /// Every project file the manifest walk found, by repository-relative path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<DotnetProject>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub solutions: Vec<DotnetSolution>,
}

/// One `.csproj`, with what `Directory.Build.props` and `Directory.Packages.props` above it add.
///
/// MSBuild evaluates properties and conditions this model does not: a `Condition` is not
/// evaluated. Every conditional item counts and the ones the resolver reads are marked
/// conditional; a property a `Condition` sets keeps the value unconditional writes give it, and
/// what it decides is marked conditional. A property or path spelled with an unknown
/// `$(Property)` keeps its spelling. The resolver treats what this leaves unknown as unknown,
/// never as absent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DotnetProject {
    /// Repository-relative path of the project file.
    pub project_file: PathBuf,
    /// The SDK an SDK-style project names (`Microsoft.NET.Sdk`, `Microsoft.NET.Sdk.Web`);
    /// `None` for a legacy project, which lists every file it compiles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk: Option<String>,
    /// `AssemblyName`, else the project file's name without its extension.
    pub assembly_name: String,
    /// Other names a `Condition` may give the assembly.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditional_assembly_names: Vec<String>,
    /// `RootNamespace`, else the assembly name. MSBuild uses it for new files and resources; no
    /// name lookup reads it.
    pub root_namespace: String,
    /// `ImplicitUsings` is `enable` or `true`: the SDK's default namespaces are `global using`
    /// directives of every file.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub implicit_usings: bool,
    /// A `Condition` decides whether implicit usings are on.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub conditional_implicit_usings: bool,
    /// The SDK's default `Compile` items apply: every `.cs` file below the project's directory,
    /// outside `bin/`, `obj/` and hidden directories. Off for a legacy project and where
    /// `EnableDefaultCompileItems` or `EnableDefaultItems` is `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub default_compile_items: bool,
    /// A `Condition` decides whether the default `Compile` items apply.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub conditional_default_compile_items: bool,
    /// What `DefaultItemExcludes` and `DefaultItemExcludesInProjectFolder` leave out of the
    /// default items, repository-relative, beyond `bin/`, `obj/` and hidden directories.
    #[serde(default, skip_serializing_if = "DotnetPatterns::is_empty")]
    pub default_item_excludes: DotnetPatterns,
    /// The `Compile` items, in the order MSBuild evaluates them: each removes from the items
    /// before it, or adds files to them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compile_items: Vec<DotnetCompileItem>,
    /// `<Using>` items: `global using` directives the project file declares.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub usings: Vec<DotnetUsing>,
    /// Namespaces a `<Using Remove>` item takes out of the implicit or declared ones.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_usings: Vec<String>,
    /// Namespaces a `<Using Remove>` item a `Condition` decides takes out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditional_removed_usings: Vec<String>,
    /// `ProjectReference` items naming a project file of the repository, by repository-relative
    /// path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub project_references: Vec<PathBuf>,
    /// The `project_references` every `ProjectReference` to which a `Condition` guards (on the
    /// item, its `ItemGroup` or a `When`): a build configuration decides whether they are
    /// referenced.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditional_project_references: Vec<PathBuf>,
    /// The `project_references` whose item sets `PrivateAssets="all"` (or `compile`): they do not
    /// flow on to the projects that reference this one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub private_project_references: Vec<PathBuf>,
    /// `ProjectReference` items to a project file of the repository with
    /// `ReferenceOutputAssembly="false"`: the project is built first, but neither its types nor
    /// the projects it references reach this one. They are not in `project_references`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unlinked_project_references: Vec<PathBuf>,
    /// `ProjectReference` items to a project file of the repository with `Aliases`: its types are
    /// named through `extern alias` under each alias, and in the global namespace only when
    /// `global` is one. The projects it references flow on as usual, into the global namespace.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliased_project_references: Vec<DotnetAliasedReference>,
    /// The extern aliases `PackageReference` items give packages.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub package_aliases: Vec<String>,
    /// `ProjectReference` items naming no project file the repository holds, as written.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_project_references: Vec<String>,
    /// Referenced projects' own references are visible too: SDK-style projects reference
    /// transitively unless `DisableTransitiveProjectReferences` is `true`; legacy ones never do.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub transitive_project_references: bool,
    /// A `Condition` decides `DisableTransitiveProjectReferences`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub conditional_transitive_project_references: bool,
    /// `PackageReference` items and `packages.config` entries: packages outside the repository.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub packages: Vec<DotnetPackage>,
    /// `InternalsVisibleTo` items the SDK turns into attributes: assemblies that may name the
    /// project's `internal` types. None in a legacy project, or where `GenerateAssemblyInfo` or
    /// `GenerateInternalsVisibleToAttributes` is `false`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub internals_visible_to: Vec<String>,
    /// `InternalsVisibleTo` items a `Condition` decides: on the item, or on a property that
    /// decides whether the SDK writes the attribute.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditional_internals_visible_to: Vec<String>,
    /// The project file is not XML the index can read; nothing above was read from it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unreadable: bool,
}

/// Repository-relative MSBuild patterns: those that hold in every build configuration, those a
/// `Condition` decides, and whether one spells a property the index could not expand.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DotnetPatterns {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub firm: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditional: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unread: bool,
}

impl DotnetPatterns {
    pub fn is_empty(&self) -> bool {
        self.firm.is_empty() && self.conditional.is_empty() && !self.unread
    }
}

/// One `Compile` item: `Include` (less its `Exclude`) or `Remove`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DotnetCompileItem {
    #[serde(default, skip_serializing_if = "DotnetPatterns::is_empty")]
    pub include: DotnetPatterns,
    #[serde(default, skip_serializing_if = "DotnetPatterns::is_empty")]
    pub exclude: DotnetPatterns,
    #[serde(default, skip_serializing_if = "DotnetPatterns::is_empty")]
    pub remove: DotnetPatterns,
    /// A `Condition` guards the item (on it, its `ItemGroup`, a `When` or the import that
    /// reads it).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub conditional: bool,
}

/// A `ProjectReference` with `Aliases`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DotnetAliasedReference {
    pub project: PathBuf,
    /// Its aliases other than `global`.
    pub aliases: Vec<String>,
    /// `global` is one of them too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub global: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub conditional: bool,
    /// `PrivateAssets="all"`: it does not flow on to the projects referencing this one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub private: bool,
}

/// A `<Using Include="..">` item of a project file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DotnetUsing {
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_static: bool,
    /// The number of type arguments its last segment is written with
    /// (`Acme.Ledger.Entry<int>`).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub arity: u32,
    /// A `Condition` guards the item: a build configuration decides whether it applies.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub conditional: bool,
}

/// A package a project depends on from outside the repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DotnetPackage {
    pub id: String,
    /// The version the project, its `packages.config` or a central `Directory.Packages.props`
    /// sets, when one does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// One `.sln` or `.slnx` file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DotnetSolution {
    /// Repository-relative path of the solution file.
    pub path: PathBuf,
    /// The C# project files it lists that the manifest walk found, repository-relative.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<PathBuf>,
    /// The C# project files it lists that the repository does not hold (or the walk skips), as
    /// written.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_projects: Vec<String>,
}

impl ProjectModel {
    pub fn new() -> Self {
        Self::default()
    }

    /// Selects the nearest owning project root for a given file path.
    pub fn nearest_root_for(
        &self,
        file_path: &std::path::Path,
        language: Language,
    ) -> Option<&ProjectRoot> {
        let matching_roots = self.roots.iter().filter(|r| r.language == language);
        let mut best: Option<(&ProjectRoot, usize)> = None;

        for root in matching_roots {
            if file_path.starts_with(&root.path) {
                let depth = root.path.components().count();
                match best {
                    Some((_, best_depth)) if depth > best_depth => {
                        best = Some((root, depth));
                    }
                    None => {
                        best = Some((root, depth));
                    }
                    _ => {}
                }
            }
        }

        best.map(|(root, _)| root)
    }

    /// The Rust package whose manifest is in `dir`, repository-relative.
    pub fn rust_root_at(&self, dir: &std::path::Path) -> Option<&ProjectRoot> {
        self.roots
            .iter()
            .find(|root| root.language == Language::Rust && root.path == dir)
    }

    /// The package `crate_name` names in code of `importer`'s package, when that package declares
    /// exactly one dependency visible to `kind` under that name and its manifest is in the
    /// repository. Two declarations of one name pointing at different directories name neither.
    pub fn rust_dependency(
        &self,
        importer: &ProjectRoot,
        crate_name: &str,
        kind: CargoImporter,
    ) -> Option<&ProjectRoot> {
        let manifest = importer.cargo_manifest.as_ref()?;
        let mut dirs = manifest
            .dependencies
            .iter()
            .filter(|dependency| {
                dependency.visible_to(kind) && dependency.crate_name.as_deref() == Some(crate_name)
            })
            .map(|dependency| dependency.manifest_dir.as_path())
            .collect::<Vec<_>>();
        dirs.sort();
        dirs.dedup();
        match dirs.as_slice() {
            [dir] => self.rust_root_at(dir),
            _ => None,
        }
    }

    /// Whether `crate_name` in code of `importer`'s package names a crate outside the repository:
    /// the package declares a dependency visible to `kind` under that name that the manifest
    /// places outside the repository, and none under that name that it places inside.
    pub fn rust_external_dependency(
        &self,
        importer: &ProjectRoot,
        crate_name: &str,
        kind: CargoImporter,
    ) -> bool {
        let Some(manifest) = importer.cargo_manifest.as_ref() else {
            return false;
        };
        manifest
            .external_dependencies
            .iter()
            .any(|dependency| dependency.visible_to(kind) && dependency.crate_name == crate_name)
            && !manifest.dependencies.iter().any(|dependency| {
                dependency.visible_to(kind)
                    && (dependency.crate_name.as_deref() == Some(crate_name)
                        || dependency.key.replace('-', "_") == crate_name)
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ImportOrigin {
    Internal,
    External,
    Builtin,
    Unknown,
}

/// Local name under which the import registry records a glob import (`use a::*;`), so name lookup
/// can tell that a glob in scope may supply a name.
pub const GLOB_IMPORT_LOCAL_NAME: &str = "*";

/// The rule that set an import binding's `target_file` or `target_symbol`, so a resolver can name
/// the evidence a relationship through the binding rests on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ImportBindingRule {
    /// Unresolved, or resolved from the module-key map and a name match in the target file.
    #[default]
    ModuleKey,
    /// A Rust `use` path followed through declared file modules from the importer's crate root.
    RustModulePath,
    /// A Rust `use` path through a crate name that reaches its item only by following `pub use`
    /// re-exports of that crate's modules.
    RustReexport,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ImportBinding {
    pub file_id: FileId,
    pub scope_id: ScopeId,
    pub local_name: String,
    pub imported_name: String,
    pub source_module: String,
    pub resolved_module: Option<ModuleId>,
    pub target_file: Option<FileId>,
    pub target_symbol: Option<SymbolId>,
    pub origin: ImportOrigin,
    pub is_type_only: bool,
    pub is_glob: bool,
    pub evidence: Vec<EvidenceId>,
    #[serde(default)]
    pub rule: ImportBindingRule,
    /// Set on a Rust import whose path, or a `pub use` it is followed through, passes through a
    /// module whose file configuration selects (#615): what the path names in each file that may
    /// hold that module. `target_file` and `target_symbol` keep what the module tree as placed
    /// reaches, which is one of them or none; a relationship through the binding proves none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configured_targets: Option<ConfiguredImportTargets>,
}

/// What a Rust import path names in each file of a module whose file configuration selects, of
/// which a build compiles one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfiguredImportTargets {
    /// The module-level item of the imported name in each file, for a path naming an item.
    pub items: Vec<SymbolId>,
    /// Each file that may hold the module, for a path naming a module.
    pub module_files: Vec<FileId>,
    /// The files of the configuration choice, repository-relative without `.rs`, sorted.
    pub files: Vec<String>,
    /// A `path` attribute of the choice the index cannot read, or a file of it that was not
    /// indexed, may name another file.
    pub unread: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ImportIndex {
    pub by_file_local_name: HashMap<(FileId, String), Vec<ImportBinding>>,
    pub by_scope_local_name: HashMap<(ScopeId, String), Vec<ImportBinding>>,
}

impl ImportIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, binding: ImportBinding) {
        self.by_file_local_name
            .entry((binding.file_id.clone(), binding.local_name.clone()))
            .or_default()
            .push(binding.clone());

        self.by_scope_local_name
            .entry((binding.scope_id.clone(), binding.local_name.clone()))
            .or_default()
            .push(binding);
    }

    pub fn lookup(
        &self,
        file_id: &FileId,
        scope_id: Option<&ScopeId>,
        local_name: &str,
    ) -> Vec<&ImportBinding> {
        if let Some(sid) = scope_id {
            if let Some(bindings) = self
                .by_scope_local_name
                .get(&(sid.clone(), local_name.to_string()))
            {
                if !bindings.is_empty() {
                    return bindings.iter().collect();
                }
            }
        }

        if let Some(bindings) = self
            .by_file_local_name
            .get(&(file_id.clone(), local_name.to_string()))
        {
            return bindings.iter().collect();
        }

        Vec::new()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ExportBinding {
    pub file_id: FileId,
    pub exported_name: String,
    pub origin_symbol: Option<SymbolId>,
    pub source_module: Option<ModuleId>,
    pub is_type_only: bool,
    pub is_glob: bool,
    pub evidence: Vec<EvidenceId>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ExportIndex {
    pub by_module_exported_name: HashMap<(ModuleId, String), Vec<ExportBinding>>,
}

impl ExportIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, module_id: ModuleId, binding: ExportBinding) {
        self.by_module_exported_name
            .entry((module_id, binding.exported_name.clone()))
            .or_default()
            .push(binding);
    }

    pub fn lookup(&self, module_id: &ModuleId, exported_name: &str) -> Vec<&ExportBinding> {
        self.by_module_exported_name
            .get(&(module_id.clone(), exported_name.to_string()))
            .map(|list| list.iter().collect())
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct SemanticRepository {
    pub project: ProjectModel,
    pub imports: ImportIndex,
    pub exports: ExportIndex,
    /// Where the .NET project model places each C# file, for the C# name lookup (#681).
    #[serde(skip)]
    pub csharp: CSharpCompilations,
}

/// Where the .NET project model places each C# file for the C# name lookup (#681): the projects
/// compiling it, the projects whose types those can name, and the `using` directives in force.
/// Built by the indexer from [`DotnetModel`] and what the parser read of each C# file.
#[derive(Debug, Clone, Default)]
pub struct CSharpCompilations {
    /// A project file the index read compiles a C# file of the repository. Without one, every
    /// C# file is read as part of one compilation whose types all see each other.
    pub modelled: bool,
    pub projects: Vec<CSharpCompilation>,
    /// Every C# file the parser read.
    pub files: HashMap<FileId, CSharpFilePlacement>,
    /// Every namespace a C# file declares, each enclosing one included (`Acme::Ledger` and
    /// `Acme`), with the projects whose files declare it; `None` stands for a file no project
    /// compiles.
    pub namespaces: HashMap<String, Vec<Option<u32>>>,
    /// Type declarations written under `#if`, `#elif` or `#else`.
    pub conditional_types: HashSet<SymbolId>,
    /// The `global using` directives of the C# files no project compiles: in a repository with
    /// no project file, every file's, which all hold for every file.
    pub unplaced_global_usings: Vec<CSharpGlobalUsing>,
    /// Each project's root namespace and assembly name, dotted: namespaces the repository's own
    /// projects are named within.
    pub project_namespaces: HashSet<String>,
    /// Every namespace enclosing one of `project_namespaces`, dotted.
    pub project_namespace_prefixes: HashSet<String>,
}

/// What the project model says of one C# file.
#[derive(Debug, Clone, Default)]
pub struct CSharpFilePlacement {
    /// The projects compiling the file, by index into [`CSharpCompilations::projects`]; empty
    /// when none the index read does.
    pub projects: Vec<u32>,
    /// A `Compile` item a `Condition` guards includes or removes the file, so a build
    /// configuration decides which projects compile it.
    pub conditional: bool,
    /// A `Compile` item spelling a property the index could not expand may remove the file.
    pub unread: bool,
    /// The numbers of type arguments the file writes each simple type name with.
    pub arities: HashMap<String, Vec<u32>>,
    /// The file's own `using` directives, `global using` included.
    pub usings: Vec<CSharpUsing>,
    /// A syntax error of the file stands where a `using` directive may.
    pub hidden_directives: bool,
    /// A file-scoped namespace declaration of the file stands in an `#if` region.
    pub conditional_namespace: bool,
}

/// One project, as the C# name lookup reads it.
#[derive(Debug, Clone, Default)]
pub struct CSharpCompilation {
    /// Repository-relative path of the project file.
    pub project_file: PathBuf,
    pub assembly_name: String,
    pub root_namespace: String,
    /// The projects whose types its files can name: itself and every project it references,
    /// transitively where MSBuild does, by index, sorted.
    pub sees: Vec<u32>,
    /// Those of `sees` it reaches only through a `ProjectReference` a `Condition` guards, or
    /// transitively where a `Condition` decides whether references are transitive.
    pub sees_conditionally: Vec<u32>,
    /// Those of `sees` it references under an extern alias and reaches transitively as well,
    /// where whether the global namespace holds their types is not settled.
    pub sees_ambiguously: Vec<u32>,
    /// The projects it references under each extern alias, with whether a `Condition` decides
    /// the reference.
    pub extern_aliases: Vec<(String, u32, bool)>,
    /// The extern aliases it gives packages.
    pub package_aliases: Vec<String>,
    /// Other names a `Condition` may give its assembly.
    pub conditional_assembly_names: Vec<String>,
    /// It or a project it sees has a `ProjectReference` the index could not resolve, so it may
    /// see projects `sees` leaves out.
    pub blind: bool,
    /// Assemblies that may name its `internal` types: `InternalsVisibleTo` items and attributes.
    pub friends: Vec<String>,
    /// Assemblies a `Condition` or `#if` decides are friends.
    pub conditional_friends: Vec<String>,
    /// The `global using` directives of every file it compiles, of its project file and of its
    /// SDK's implicit usings.
    pub global_usings: Vec<CSharpGlobalUsing>,
    /// The packages it references.
    pub packages: Vec<String>,
}

/// How one project sees another's types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CSharpSight {
    Firm,
    /// A `Condition` decides it.
    Conditional,
    /// Referenced under an extern alias and transitively as well.
    Ambiguous,
}

/// A `global using` directive of a project, and where it is written.
#[derive(Debug, Clone)]
pub struct CSharpGlobalUsing {
    pub using: CSharpUsing,
    pub origin: CSharpGlobalOrigin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CSharpGlobalOrigin {
    /// A `global using` line of a C# file.
    File(FileId),
    /// A `<Using>` item of the project file.
    ProjectFile,
    /// The SDK's implicit usings.
    Implicit,
}

impl CSharpCompilations {
    /// The projects compiling `file`; empty for a file no project the index read compiles.
    pub fn owners(&self, file: &FileId) -> &[u32] {
        self.files
            .get(file)
            .map(|placement| placement.projects.as_slice())
            .unwrap_or_default()
    }

    /// Whether code compiled by `importer` can name the types of `owner`, and whether a
    /// `Condition` decides it: `None` when it cannot.
    pub fn sees(&self, importer: u32, owner: u32) -> Option<bool> {
        self.sight(importer, owner)
            .map(|sight| sight != CSharpSight::Firm)
    }

    /// How code compiled by `importer` sees the types of `owner`: `None` when it cannot.
    pub fn sight(&self, importer: u32, owner: u32) -> Option<CSharpSight> {
        let project = self.projects.get(importer as usize)?;
        project.sees.binary_search(&owner).ok()?;
        Some(if project.sees_ambiguously.binary_search(&owner).is_ok() {
            CSharpSight::Ambiguous
        } else if project.sees_conditionally.binary_search(&owner).is_ok() {
            CSharpSight::Conditional
        } else {
            CSharpSight::Firm
        })
    }
}

impl SemanticRepository {
    pub fn new() -> Self {
        Self::default()
    }
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}
