//! The .NET project model (#681): which `.csproj` compiles each C# file, which projects each one
//! references, which packages it takes from outside the repository, and which `using`
//! directives it applies to every file.
//!
//! MSBuild is a programming language; this reads the declarative part of it that settles C# name
//! lookup. A project's properties and items are read from the project file, from the
//! `Directory.Build.props` and `Directory.Build.targets` MSBuild imports for it (the nearest one
//! above, and each one above that it imports in turn), and from each file of the repository
//! one of those `<Import>`s names, a `$([MSBuild]::GetDirectoryNameOfFileAbove(..))` or
//! `GetPathOfFileAbove(..)` path included; package versions come from the nearest
//! `Directory.Packages.props`. An `InternalsVisibleTo` item a `Condition` guards grants nothing.
//! A `Condition` is not evaluated: an item it guards (on the item, its `ItemGroup` or a `When`)
//! counts and is marked conditional. A property it guards keeps the value the unconditional
//! writes before it give, in MSBuild's order, and every value it may take is kept beside that:
//! an item or a setting such a property decides is marked conditional too. Items inside a
//! `<Target>` run at build time and are not read, and a `$(Property)` the files do not set keeps
//! its spelling. Solutions (`.sln`,
//! `.slnx`) name the projects they build; a project listed there that the repository does not
//! hold is reported, and one the walk found but no solution lists is still a project.

use crate::rust_use_path::normalize_path;
use open_kioku_semantic_model::{
    DotnetAliasedReference, DotnetCompileItem, DotnetModel, DotnetPackage, DotnetPatterns,
    DotnetProject, DotnetSolution, DotnetUsing,
};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

/// The MSBuild and solution files the manifest walk found, repository-relative.
#[derive(Debug, Default)]
pub(crate) struct DotnetFiles {
    pub(crate) projects: Vec<PathBuf>,
    pub(crate) solutions: Vec<PathBuf>,
    pub(crate) build_props: Vec<PathBuf>,
    pub(crate) build_targets: Vec<PathBuf>,
    pub(crate) package_props: Vec<PathBuf>,
}

impl DotnetFiles {
    /// Records `path` (repository-relative) when its name is one this model reads.
    pub(crate) fn record(&mut self, path: PathBuf) {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            return;
        };
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".csproj") {
            self.projects.push(path);
        } else if lower.ends_with(".sln") || lower.ends_with(".slnx") {
            self.solutions.push(path);
        } else if lower == "directory.build.props" {
            self.build_props.push(path);
        } else if lower == "directory.build.targets" {
            self.build_targets.push(path);
        } else if lower == "directory.packages.props" {
            self.package_props.push(path);
        }
    }
}

/// Reads every project and solution the walk found under `repo_root`.
pub(crate) fn read_dotnet_model(repo_root: &Path, found: &DotnetFiles) -> DotnetModel {
    let mut projects = found.projects.clone();
    projects.sort();
    projects.dedup();
    // A `ProjectReference` is matched to a project file the walk found, whatever case the
    // reference spells it in: MSBuild on Windows, where such references are written, ignores it.
    let by_lower = projects
        .iter()
        .map(|path| (slash(path).to_ascii_lowercase(), path.clone()))
        .collect::<HashMap<_, _>>();
    let props = PropsFiles::read(repo_root, &found.build_props);
    let targets = PropsFiles::read(repo_root, &found.build_targets);
    let package_props = PropsFiles::read(repo_root, &found.package_props);
    let model_projects = projects
        .iter()
        .map(|path| {
            read_project(
                repo_root,
                path,
                &Directories {
                    props: &props,
                    targets: &targets,
                    packages: &package_props,
                },
                &by_lower,
            )
        })
        .collect();
    let mut solutions = found
        .solutions
        .iter()
        .filter_map(|path| read_solution(repo_root, path, &by_lower))
        .collect::<Vec<_>>();
    solutions.sort_by(|left, right| left.path.cmp(&right.path));
    DotnetModel {
        projects: model_projects,
        solutions,
    }
}

/// One MSBuild file's declarative content, in document order.
#[derive(Debug, Default, Clone)]
struct MsBuildFile {
    sdk: Option<String>,
    /// Each property element: its name, its text, and whether a `Condition` guards it (on it,
    /// its `PropertyGroup` or a `When`).
    properties: Vec<(String, String, bool)>,
    items: Vec<MsBuildItem>,
    imports: Vec<MsBuildImport>,
}

/// An `<Import Project="..">` of an MSBuild file.
#[derive(Debug, Default, Clone)]
struct MsBuildImport {
    project: String,
    /// A `Condition` on the import or an element around it.
    conditional: bool,
}

#[derive(Debug, Default, Clone)]
struct MsBuildItem {
    kind: String,
    include: Option<String>,
    exclude: Option<String>,
    remove: Option<String>,
    metadata: BTreeMap<String, String>,
    /// A `Condition` on the item or an element around it (its `ItemGroup`, a `When`).
    conditional: bool,
}

impl MsBuildItem {
    fn metadata(&self, name: &str) -> Option<&str> {
        self.metadata
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Whether a build configuration decides whether MSBuild evaluates `node`: a `Condition` on it
/// or an element around it, or a `<Choose>` branch around it. `<Otherwise>` has no `Condition`
/// but applies only when no `<When>` does (#681).
fn conditional_node(node: roxmltree::Node) -> bool {
    node.ancestors()
        .filter(roxmltree::Node::is_element)
        .any(|element| {
            element.attribute("Condition").is_some()
                || matches!(element.tag_name().name(), "When" | "Otherwise")
        })
}

/// Reads the elements of an MSBuild file this model uses. `None` for a file that is not XML.
fn read_msbuild(content: &str) -> Option<MsBuildFile> {
    let content = content.trim_start_matches('\u{feff}');
    let options = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..roxmltree::ParsingOptions::default()
    };
    let document = roxmltree::Document::parse_with_options(content, options).ok()?;
    let root = document.root_element();
    let mut file = MsBuildFile {
        sdk: root.attribute("Sdk").map(str::to_string),
        ..MsBuildFile::default()
    };
    for node in root.descendants().filter(roxmltree::Node::is_element) {
        // An item or property inside a target is set when the target runs, not when the
        // project is evaluated.
        if node
            .ancestors()
            .any(|ancestor| ancestor.tag_name().name() == "Target")
        {
            continue;
        }
        let name = node.tag_name().name();
        let parent = node.parent_element().map(|parent| parent.tag_name().name());
        match (parent, name) {
            (Some("Project"), "Sdk") => {
                if let Some(sdk) = node.attribute("Name") {
                    file.sdk.get_or_insert_with(|| sdk.to_string());
                }
            }
            (_, "Import") => {
                if let Some(sdk) = node.attribute("Sdk") {
                    file.sdk.get_or_insert_with(|| sdk.to_string());
                }
                if let Some(project) = node.attribute("Project") {
                    file.imports.push(MsBuildImport {
                        project: project.to_string(),
                        conditional: conditional_node(node),
                    });
                }
            }
            (Some("PropertyGroup"), property) => {
                let value = node.text().unwrap_or_default().trim().to_string();
                let conditional = conditional_node(node);
                file.properties
                    .push((property.to_string(), value, conditional));
            }
            (Some("ItemGroup"), kind) => {
                let mut metadata = BTreeMap::new();
                for attribute in node.attributes() {
                    if !matches!(
                        attribute.name(),
                        "Include" | "Exclude" | "Remove" | "Update" | "Condition"
                    ) {
                        metadata
                            .insert(attribute.name().to_string(), attribute.value().to_string());
                    }
                }
                for child in node.children().filter(roxmltree::Node::is_element) {
                    let value = child.text().unwrap_or_default().trim().to_string();
                    metadata.insert(child.tag_name().name().to_string(), value);
                }
                file.items.push(MsBuildItem {
                    kind: kind.to_string(),
                    include: node.attribute("Include").map(str::to_string),
                    exclude: node.attribute("Exclude").map(str::to_string),
                    remove: node.attribute("Remove").map(str::to_string),
                    metadata,
                    conditional: conditional_node(node),
                });
            }
            _ => {}
        }
    }
    // `Microsoft.NET.Sdk/8.0.100` names a version; `A;B` names two SDKs, the first of which
    // decides the implicit usings.
    file.sdk = file.sdk.map(|sdk| {
        let first = sdk.split(';').next().unwrap_or_default();
        first
            .split('/')
            .next()
            .unwrap_or_default()
            .trim()
            .to_string()
    });
    file.sdk = file.sdk.filter(|sdk| !sdk.is_empty());
    Some(file)
}

/// The `Directory.Build.props` or `Directory.Packages.props` files of a repository, read.
struct PropsFiles {
    /// By the repository-relative directory holding the file.
    by_dir: HashMap<String, MsBuildFile>,
}

impl PropsFiles {
    fn read(repo_root: &Path, paths: &[PathBuf]) -> Self {
        let by_dir = paths
            .iter()
            .filter_map(|path| {
                let content = fs::read_to_string(repo_root.join(path)).ok()?;
                let file = read_msbuild(&content)?;
                let dir = slash(path.parent().unwrap_or(Path::new("")));
                Some((dir, file))
            })
            .collect();
        Self { by_dir }
    }

    /// The files MSBuild imports for a project in `dir`: the nearest one at or above it, then,
    /// while one imports the next above it, that one. Outermost first, the order MSBuild
    /// evaluates them in.
    fn chain(&self, dir: &str) -> Vec<(String, &MsBuildFile)> {
        let mut chain = Vec::new();
        let mut from = Some(dir.to_string());
        while let Some(start) = from.take() {
            let Some((found_dir, file)) = ancestors(&start).find_map(|candidate| {
                self.by_dir
                    .get(&candidate)
                    .map(|file| (candidate.clone(), file))
            }) else {
                break;
            };
            let next = (imports_parent_props(file) && !found_dir.is_empty())
                .then(|| parent_dir(&found_dir).to_string());
            chain.push((found_dir, file));
            from = next;
        }
        chain.reverse();
        chain
    }
}

/// Whether a props file imports the next file of its own name above it, as
/// `$([MSBuild]::GetPathOfFileAbove('Directory.Build.props', '$(MSBuildThisFileDirectory)../'))`
/// or `../Directory.Build.props` does.
fn imports_parent_props(file: &MsBuildFile) -> bool {
    file.imports.iter().any(|import| {
        let lower = import.project.to_ascii_lowercase();
        (lower.contains("getpathoffileabove") || lower.contains(".."))
            && (lower.contains("directory.build.props")
                || lower.contains("directory.build.targets")
                || lower.contains("directory.packages.props"))
    })
}

/// `dir`, then each directory above it, ending at the repository root `""`.
fn ancestors(dir: &str) -> impl Iterator<Item = String> + '_ {
    let mut next = Some(dir.to_string());
    std::iter::from_fn(move || {
        let current = next.take()?;
        if !current.is_empty() {
            next = Some(parent_dir(&current).to_string());
        }
        Some(current)
    })
}

fn parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// The `Directory.*` files MSBuild imports by directory.
struct Directories<'d> {
    props: &'d PropsFiles,
    targets: &'d PropsFiles,
    packages: &'d PropsFiles,
}

/// The MSBuild files a project's evaluation reads, in the order it reads them, each with its
/// repository-relative directory and whether a `Condition` decides its import.
struct Evaluation<'r> {
    repo_root: &'r Path,
    seen: std::collections::HashSet<String>,
    sources: Vec<(String, MsBuildFile, bool)>,
}

/// How deep `<Import>`s are followed.
const IMPORT_DEPTH: usize = 8;

impl Evaluation<'_> {
    /// Reads `file` (in `dir`, at the repository-relative `path`): first each file of the
    /// repository it imports, then its own properties. A property set after an `<Import>` is
    /// read after the imported file's, as MSBuild does for the usual layout.
    fn visit(
        &mut self,
        dir: &str,
        path: &str,
        file: MsBuildFile,
        conditional: bool,
        properties: &mut Properties,
        depth: usize,
    ) {
        self.seen.insert(path.to_ascii_lowercase());
        if depth < IMPORT_DEPTH {
            for import in &file.imports {
                let expanded =
                    expand_property_functions(self.repo_root, &import.project, dir, properties);
                let Some(imported) = join_dir(dir, &properties.expand_in(&expanded, dir)) else {
                    continue;
                };
                let lower = imported.to_ascii_lowercase();
                if self.seen.contains(&lower)
                    || !(lower.ends_with(".props")
                        || lower.ends_with(".targets")
                        || lower.ends_with(".projitems"))
                {
                    continue;
                }
                let Some(child) = fs::read_to_string(self.repo_root.join(&imported))
                    .ok()
                    .and_then(|content| read_msbuild(&content))
                else {
                    continue;
                };
                self.visit(
                    parent_dir(&imported),
                    &imported,
                    child,
                    conditional || import.conditional,
                    properties,
                    depth + 1,
                );
            }
        }
        for (name, value, guarded) in &file.properties {
            properties.set_in(name, value, dir, conditional || *guarded);
        }
        self.sources.push((dir.to_string(), file, conditional));
    }
}

/// `text` with the MSBuild property functions that find a file above a directory evaluated
/// against the repository: `$([MSBuild]::GetDirectoryNameOfFileAbove(start, 'name'))` and
/// `$([MSBuild]::GetPathOfFileAbove('name', start))`. Any other is kept.
fn expand_property_functions(
    repo_root: &Path,
    text: &str,
    file_dir: &str,
    properties: &Properties,
) -> String {
    let mut out = String::new();
    let mut rest = text;
    loop {
        let lower = rest.to_ascii_lowercase();
        let found = ["getdirectorynameoffileabove(", "getpathoffileabove("]
            .iter()
            .filter_map(|function| lower.find(function).map(|at| (at, *function)))
            .min();
        let Some((at, function)) = found else {
            out.push_str(rest);
            return out;
        };
        let Some(start) = lower[..at].rfind("$([msbuild]::") else {
            out.push_str(rest);
            return out;
        };
        let arguments_start = at + function.len();
        let Some(close) = rest[arguments_start..].find("))") else {
            out.push_str(rest);
            return out;
        };
        let arguments = rest[arguments_start..arguments_start + close]
            .split(',')
            .map(|argument| {
                properties.expand_in(
                    argument.trim().trim_matches(|ch| ch == '\'' || ch == '"'),
                    file_dir,
                )
            })
            .collect::<Vec<_>>();
        let directory_of = |argument: Option<&String>| -> Option<String> {
            match argument {
                None => Some(file_dir.to_string()),
                Some(argument) => {
                    let argument = argument.replace('\\', "/");
                    let from_root = argument.strip_prefix(REPOSITORY_ROOT)?;
                    let from_root = from_root.trim_matches('/');
                    if from_root.is_empty() {
                        Some(String::new())
                    } else {
                        join_dir("", from_root)
                    }
                }
            }
        };
        let (name, from, whole_path) = if function == "getpathoffileabove(" {
            (arguments.first(), directory_of(arguments.get(1)), true)
        } else {
            (arguments.get(1), directory_of(arguments.first()), false)
        };
        let value = name.zip(from).and_then(|(name, from)| {
            ancestors(&from).find_map(|candidate| {
                let path = if candidate.is_empty() {
                    name.clone()
                } else {
                    format!("{candidate}/{name}")
                };
                repo_root.join(&path).is_file().then(|| {
                    if whole_path {
                        format!("{REPOSITORY_ROOT}{path}")
                    } else if candidate.is_empty() {
                        REPOSITORY_ROOT.to_string()
                    } else {
                        format!("{REPOSITORY_ROOT}{candidate}/")
                    }
                })
            })
        });
        out.push_str(&rest[..start]);
        match value {
            Some(value) => out.push_str(&value),
            None => out.push_str(&rest[start..arguments_start + close + 2]),
        }
        rest = &rest[arguments_start + close + 2..];
    }
}

fn read_project(
    repo_root: &Path,
    path: &Path,
    directories: &Directories<'_>,
    projects: &HashMap<String, PathBuf>,
) -> DotnetProject {
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default()
        .to_string();
    let dir = slash(path.parent().unwrap_or(Path::new("")));
    let unreadable = || DotnetProject {
        project_file: path.to_path_buf(),
        assembly_name: stem.clone(),
        root_namespace: stem.clone(),
        unreadable: true,
        ..DotnetProject::default()
    };
    let Some(file) = fs::read_to_string(repo_root.join(path))
        .ok()
        .and_then(|content| read_msbuild(&content))
    else {
        return unreadable();
    };
    let sdk = file.sdk.clone();
    // The `Directory.Build.props` chain, the project file, then the `Directory.Build.targets`
    // chain, each after the repository files it imports: a shared project's `.projitems` lists
    // files the project compiles, usually by `$(MSBuildThisFileDirectory)`, its own directory.
    let mut properties = Properties::new(&stem, &dir);
    let mut evaluation = Evaluation {
        repo_root,
        seen: std::collections::HashSet::new(),
        sources: Vec::new(),
    };
    let chain_path = |source_dir: &str, name: &str| {
        if source_dir.is_empty() {
            name.to_string()
        } else {
            format!("{source_dir}/{name}")
        }
    };
    for (source_dir, source) in directories.props.chain(&dir) {
        let path = chain_path(&source_dir, "Directory.Build.props");
        evaluation.visit(
            &source_dir,
            &path,
            source.clone(),
            false,
            &mut properties,
            0,
        );
    }
    evaluation.visit(&dir, &slash(path), file, false, &mut properties, 0);
    for (source_dir, source) in directories.targets.chain(&dir) {
        let path = chain_path(&source_dir, "Directory.Build.targets");
        evaluation.visit(
            &source_dir,
            &path,
            source.clone(),
            false,
            &mut properties,
            0,
        );
    }
    let sources = evaluation.sources;
    properties.default_to("AssemblyName", &stem);
    let assembly_name = properties.get("AssemblyName").unwrap_or(&stem).to_string();
    let conditional_assembly_names = properties.alternatives("AssemblyName");
    let root_namespace = properties
        .get("RootNamespace")
        .filter(|name| !name.is_empty())
        .unwrap_or(&stem)
        .to_string();
    let is_true =
        |value: Option<&str>| value.is_some_and(|value| value.eq_ignore_ascii_case("true"));
    let is_false =
        |value: Option<&str>| value.is_some_and(|value| value.eq_ignore_ascii_case("false"));
    // Each setting with whether a `Condition` decides it: a property a `Condition` sets may
    // hold another value than the one the unconditional writes give it.
    let (implicit, implicit_conditional) = properties.decided("ImplicitUsings", |value| {
        value.is_some_and(|value| {
            value.eq_ignore_ascii_case("enable") || value.eq_ignore_ascii_case("true")
        })
    });
    let (no_default_compile, no_default_compile_conditional) =
        properties.decided("EnableDefaultCompileItems", is_false);
    let (no_default_items, no_default_items_conditional) =
        properties.decided("EnableDefaultItems", is_false);
    let (not_transitive, transitivity_conditional) =
        properties.decided("DisableTransitiveProjectReferences", is_true);
    // The SDK writes an `InternalsVisibleTo` item as an attribute only while it generates the
    // assembly info and those attributes (`Microsoft.NET.GenerateAssemblyInfo.targets`).
    let (no_assembly_info, assembly_info_conditional) =
        properties.decided("GenerateAssemblyInfo", is_false);
    let (no_friend_attributes, friend_attributes_conditional) =
        properties.decided("GenerateInternalsVisibleToAttributes", is_false);
    // Whether it may write them in some build configuration, and whether it does in every one.
    let friend_items = sdk.is_some()
        && (!no_assembly_info || assembly_info_conditional)
        && (!no_friend_attributes || friend_attributes_conditional);
    let friend_items_conditional = assembly_info_conditional || friend_attributes_conditional;
    let default_compile_items = sdk.is_some() && !no_default_compile && !no_default_items;
    let mut project = DotnetProject {
        project_file: path.to_path_buf(),
        implicit_usings: sdk.is_some() && (implicit || implicit_conditional),
        conditional_implicit_usings: sdk.is_some() && implicit_conditional,
        default_compile_items,
        conditional_default_compile_items: sdk.is_some()
            && (no_default_compile_conditional || no_default_items_conditional),
        default_item_excludes: default_item_excludes(&properties, &dir),
        transitive_project_references: sdk.is_some() && !not_transitive,
        conditional_transitive_project_references: sdk.is_some() && transitivity_conditional,
        sdk,
        assembly_name,
        conditional_assembly_names,
        root_namespace,
        ..DotnetProject::default()
    };
    let central = directories
        .packages
        .chain(&dir)
        .into_iter()
        .flat_map(|(_, file)| file.items.iter())
        .filter(|item| item.kind == "PackageVersion")
        .filter_map(|item| Some((item.include.as_deref()?, item.metadata("Version")?)))
        .map(|(id, version)| (id.to_ascii_lowercase(), version.to_string()))
        .collect::<HashMap<_, _>>();
    // Item paths are relative to the project's directory wherever the item is written;
    // `$(MSBuildThisFileDirectory)` names the directory of the file that writes it.
    for (source_dir, item, import_conditional) in
        sources
            .iter()
            .flat_map(|(source_dir, source, conditional)| {
                source
                    .items
                    .iter()
                    .map(move |item| (source_dir.as_str(), item, *conditional))
            })
    {
        let conditional = item.conditional || import_conditional;
        // Each entry with whether a `Condition` decides it: on the item, or on a property its
        // spelling reads.
        let entries = |text: &Option<String>| {
            text.as_deref()
                .map(|text| {
                    properties
                        .entries(text, source_dir)
                        .into_iter()
                        .map(|(entry, guarded)| (entry, guarded || conditional))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        };
        let includes = entries(&item.include);
        let removes = entries(&item.remove);
        match item.kind.as_str() {
            "Compile" => {
                if !includes.is_empty() {
                    project.compile_items.push(DotnetCompileItem {
                        include: patterns(&dir, &includes),
                        exclude: patterns(&dir, &entries(&item.exclude)),
                        conditional,
                        ..DotnetCompileItem::default()
                    });
                }
                if !removes.is_empty() {
                    project.compile_items.push(DotnetCompileItem {
                        remove: patterns(&dir, &removes),
                        conditional,
                        ..DotnetCompileItem::default()
                    });
                }
            }
            "ProjectReference" => {
                // A reference that does not compile against the project's assembly brings in
                // none of its types, and NuGet leaves it out of the restore graph, so none of
                // the projects it references either (`GetRestoreProjectReferencesTask`).
                let no_assembly = item
                    .metadata("ReferenceOutputAssembly")
                    .is_some_and(|value| value.trim().eq_ignore_ascii_case("false"));
                let aliases = item
                    .metadata("Aliases")
                    .map(|aliases| {
                        aliases
                            .split(',')
                            .map(str::trim)
                            .filter(|alias| !alias.is_empty())
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let global = aliases.is_empty() || aliases.iter().any(|alias| alias == "global");
                let named = aliases
                    .iter()
                    .filter(|alias| *alias != "global")
                    .cloned()
                    .collect::<Vec<_>>();
                // `PrivateAssets="all"` keeps the reference from flowing to the projects that
                // reference this one.
                let private = item.metadata("PrivateAssets").is_some_and(|assets| {
                    assets.split(';').any(|asset| {
                        let asset = asset.trim();
                        asset.eq_ignore_ascii_case("all") || asset.eq_ignore_ascii_case("compile")
                    })
                });
                for (include, guarded) in includes {
                    match join_dir(&dir, &include)
                        .and_then(|joined| projects.get(&joined.to_ascii_lowercase()))
                    {
                        Some(reference) if no_assembly => {
                            if !project.unlinked_project_references.contains(reference) {
                                project.unlinked_project_references.push(reference.clone());
                            }
                        }
                        Some(reference) => {
                            if !named.is_empty() {
                                project
                                    .aliased_project_references
                                    .push(DotnetAliasedReference {
                                        project: reference.clone(),
                                        aliases: named.clone(),
                                        global,
                                        conditional: guarded,
                                        private,
                                    });
                            }
                            if !global {
                                continue;
                            }
                            if private && !project.private_project_references.contains(reference) {
                                project.private_project_references.push(reference.clone());
                            }
                            if !project.project_references.contains(reference) {
                                project.project_references.push(reference.clone());
                                if guarded {
                                    project
                                        .conditional_project_references
                                        .push(reference.clone());
                                }
                            } else if !guarded {
                                // Referenced unconditionally too.
                                project
                                    .conditional_project_references
                                    .retain(|known| known != reference);
                            }
                        }
                        None => project.unresolved_project_references.push(include),
                    }
                }
            }
            "PackageReference" => {
                if let Some(aliases) = item.metadata("Aliases") {
                    project.package_aliases.extend(
                        aliases
                            .split(',')
                            .map(str::trim)
                            .filter(|alias| !alias.is_empty() && *alias != "global")
                            .map(str::to_string),
                    );
                }
                for (id, _) in includes {
                    let version = item
                        .metadata("Version")
                        .or_else(|| item.metadata("VersionOverride"))
                        .map(str::to_string)
                        .or_else(|| central.get(&id.to_ascii_lowercase()).cloned());
                    project.packages.push(DotnetPackage { id, version });
                }
            }
            "Using" => {
                for (target, guarded) in includes {
                    project.usings.push(DotnetUsing {
                        arity: written_arity(&target),
                        target,
                        alias: item
                            .metadata("Alias")
                            .filter(|alias| !alias.is_empty())
                            .map(str::to_string),
                        is_static: item
                            .metadata("Static")
                            .is_some_and(|value| value.eq_ignore_ascii_case("true")),
                        conditional: guarded,
                    });
                }
                for (target, guarded) in removes {
                    if guarded {
                        project.conditional_removed_usings.push(target);
                    } else {
                        project.removed_usings.push(target);
                    }
                }
            }
            // A friend only a `Condition` may grant is no sure one: an `internal` type it would
            // reach is kept, but nothing through it is proven.
            "InternalsVisibleTo" if friend_items => {
                for (include, guarded) in includes {
                    let Some(assembly) = include
                        .split(',')
                        .next()
                        .map(str::trim)
                        .filter(|assembly| !assembly.is_empty())
                    else {
                        continue;
                    };
                    if guarded || friend_items_conditional {
                        project
                            .conditional_internals_visible_to
                            .push(assembly.to_string());
                    } else {
                        project.internals_visible_to.push(assembly.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    // A legacy project's packages are listed in `packages.config` beside it.
    let config = repo_root.join(&dir).join("packages.config");
    if let Some(packages) = fs::read_to_string(config)
        .ok()
        .and_then(|content| read_packages_config(&content))
    {
        project.packages.extend(packages);
    }
    project
}

/// The number of type arguments the last segment of a dotted name spells:
/// `Acme.Ledger.Entry<int, string>` is 2.
fn written_arity(target: &str) -> u32 {
    let Some(open) = target.find('<') else {
        return 0;
    };
    let mut depth = 0usize;
    let mut count = 1;
    for ch in target[open..].chars() {
        match ch {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            ',' if depth == 1 => count += 1,
            _ => {}
        }
    }
    count
}

/// The patterns of item entries written in the project in `dir`. An entry still spelling a
/// property the index could not expand marks them unread; one leaving the repository is dropped.
fn patterns(dir: &str, entries: &[(String, bool)]) -> DotnetPatterns {
    let mut patterns = DotnetPatterns::default();
    for (entry, conditional) in entries {
        match join_dir(dir, entry) {
            Some(pattern) if *conditional => patterns.conditional.push(pattern),
            Some(pattern) => patterns.firm.push(pattern),
            None => {
                patterns.unread |= ["$(", "@(", "%(", REPOSITORY_ROOT]
                    .iter()
                    .any(|unknown| entry.contains(unknown));
            }
        }
    }
    patterns
}

/// What `DefaultItemExcludes` and `DefaultItemExcludesInProjectFolder` leave out of the default
/// items of the project in `dir`. The SDK's own entries (its output and intermediate
/// directories) are the `bin/` and `obj/` the placement leaves out already.
fn default_item_excludes(properties: &Properties, dir: &str) -> DotnetPatterns {
    const SDK_OWN: [&str; 6] = [
        "$(defaultitemexcludes)",
        "$(defaultitemexcludesinprojectfolder)",
        "$(baseoutputpath)",
        "$(baseintermediateoutputpath)",
        "$(outputpath)",
        "$(intermediateoutputpath)",
    ];
    let entries = ["DefaultItemExcludes", "DefaultItemExcludesInProjectFolder"]
        .iter()
        .flat_map(|name| properties.entries(&format!("$({name})"), dir))
        .filter(|(entry, _)| {
            let lower = entry.to_ascii_lowercase();
            !SDK_OWN.iter().any(|own| lower.starts_with(own))
        })
        .collect::<Vec<_>>();
    patterns(dir, &entries)
}

/// The `<package id=".." version=".." />` entries of a `packages.config`.
fn read_packages_config(content: &str) -> Option<Vec<DotnetPackage>> {
    let content = content.trim_start_matches('\u{feff}');
    let document = roxmltree::Document::parse(content).ok()?;
    Some(
        document
            .descendants()
            .filter(|node| node.has_tag_name("package"))
            .filter_map(|node| {
                Some(DotnetPackage {
                    id: node.attribute("id")?.to_string(),
                    version: node.attribute("version").map(str::to_string),
                })
            })
            .collect(),
    )
}

/// What a directory property (`$(MSBuildThisFileDirectory)`, `$(MSBuildProjectDirectory)`)
/// expands to before the repository-relative directory it names: MSBuild's are absolute, and
/// [`join_dir`] reads a path starting with this from the repository root.
const REPOSITORY_ROOT: &str = "\u{1}";

/// MSBuild properties as the project's evaluation sets them, for `$(Name)` expansion.
///
/// A property a `Condition` guards may or may not be set: it keeps the value the unconditional
/// writes before it give (MSBuild's order), and every value it may take instead is kept beside
/// it. What such a property spells is then each of those, and a `Condition` decides which.
struct Properties {
    values: HashMap<String, Property>,
}

#[derive(Debug, Default, Clone)]
struct Property {
    /// What the unconditional writes give it; `None` before the first.
    value: Option<String>,
    /// The other values a `Condition` may give it.
    alternatives: Vec<String>,
    /// It may take more values than `alternatives` holds.
    unbounded: bool,
}

/// How many spellings of one text are followed through conditional properties.
const VARIANTS: usize = 8;

impl Properties {
    /// The properties of the project `project_name` in the repository-relative `project_dir`.
    fn new(project_name: &str, project_dir: &str) -> Self {
        let mut values = HashMap::new();
        let fixed = |value: String| Property {
            value: Some(value),
            ..Property::default()
        };
        values.insert(
            "msbuildprojectname".to_string(),
            fixed(project_name.to_string()),
        );
        values.insert(
            "msbuildprojectdirectory".to_string(),
            fixed(format!("{REPOSITORY_ROOT}{project_dir}")),
        );
        Self { values }
    }

    /// Sets `name` to `value` as the file in the repository-relative `file_dir` writes it; with
    /// `conditional`, as a value it may take.
    fn set_in(&mut self, name: &str, value: &str, file_dir: &str, conditional: bool) {
        let (variants, unbounded) = self.variants_in(value, file_dir);
        let key = name.to_ascii_lowercase();
        if conditional {
            let property = self.values.entry(key).or_default();
            for variant in variants {
                if property.value.as_ref() != Some(&variant)
                    && !property.alternatives.contains(&variant)
                {
                    property.alternatives.push(variant);
                }
            }
            property.unbounded |= unbounded;
            if property.alternatives.len() > VARIANTS {
                property.alternatives.truncate(VARIANTS);
                property.unbounded = true;
            }
        } else {
            let mut variants = variants.into_iter();
            let value = variants.next();
            let alternatives = variants
                .filter(|variant| Some(variant) != value.as_ref())
                .collect();
            self.values.insert(
                key,
                Property {
                    value,
                    alternatives,
                    unbounded,
                },
            );
        }
    }

    /// Gives `name` the value MSBuild defaults it to where no unconditional write set it.
    fn default_to(&mut self, name: &str, value: &str) {
        let property = self.values.entry(name.to_ascii_lowercase()).or_default();
        if property.value.as_deref().is_none_or(str::is_empty) {
            property.value = Some(value.to_string());
            property.alternatives.retain(|known| known != value);
        }
    }

    /// The value the unconditional writes give `name`.
    fn get(&self, name: &str) -> Option<&str> {
        self.values
            .get(&name.to_ascii_lowercase())
            .and_then(|property| property.value.as_deref())
    }

    /// The other values a `Condition` may give `name`; one spelled `$(Name)` when it may take
    /// more than the index follows.
    fn alternatives(&self, name: &str) -> Vec<String> {
        let Some(property) = self.values.get(&name.to_ascii_lowercase()) else {
            return Vec::new();
        };
        let mut alternatives = property.alternatives.clone();
        if property.unbounded {
            alternatives.push(format!("$({name})"));
        }
        alternatives
    }

    /// What `test` says of `name`'s value, and whether a `Condition` decides it: a value it
    /// may take says otherwise.
    fn decided(&self, name: &str, test: impl Fn(Option<&str>) -> bool) -> (bool, bool) {
        let property = self.values.get(&name.to_ascii_lowercase());
        let value = test(property.and_then(|property| property.value.as_deref()));
        let conditional = property.is_some_and(|property| {
            property.unbounded
                || property
                    .alternatives
                    .iter()
                    .any(|alternative| test(Some(alternative)) != value)
        });
        (value, conditional)
    }

    /// `text`, written by the file in the repository-relative `file_dir`, with each `$(Name)`
    /// the properties set replaced by the value unconditional writes give it; any other is
    /// kept. A directory property expands to the directory from the repository root, which
    /// [`join_dir`] reads as such.
    fn expand_in(&self, text: &str, file_dir: &str) -> String {
        self.variants_in(text, file_dir)
            .0
            .into_iter()
            .next()
            .unwrap_or_default()
    }

    /// Every spelling of `text` the properties it reads may give it, the one
    /// [`Self::expand_in`] gives first, and whether there may be more than these.
    fn variants_in(&self, text: &str, file_dir: &str) -> (Vec<String>, bool) {
        let mut spellings = vec![String::new()];
        let mut unbounded = false;
        let push = |spellings: &mut Vec<String>, text: &str| {
            for spelling in spellings.iter_mut() {
                spelling.push_str(text);
            }
        };
        let mut rest = text;
        while let Some(start) = rest.find("$(") {
            push(&mut spellings, &rest[..start]);
            let after = &rest[start + 2..];
            match after.find(')') {
                Some(end) if !after[..end].contains('(') => {
                    let name = &after[..end];
                    let spelled = &rest[start..start + 2 + end + 1];
                    let options = if name.eq_ignore_ascii_case("MSBuildThisFileDirectory") {
                        let mut directory = REPOSITORY_ROOT.to_string();
                        if !file_dir.is_empty() {
                            directory.push_str(file_dir);
                            directory.push('/');
                        }
                        vec![directory]
                    } else {
                        match self.values.get(&name.to_ascii_lowercase()) {
                            Some(property) => {
                                unbounded |= property.unbounded;
                                let mut options = vec![property
                                    .value
                                    .clone()
                                    .unwrap_or_else(|| spelled.to_string())];
                                options.extend(property.alternatives.iter().cloned());
                                options
                            }
                            None => vec![spelled.to_string()],
                        }
                    };
                    let mut next = Vec::new();
                    'spellings: for spelling in &spellings {
                        for option in &options {
                            if next.len() == VARIANTS {
                                unbounded = true;
                                break 'spellings;
                            }
                            next.push(format!("{spelling}{option}"));
                        }
                    }
                    spellings = next;
                    rest = &after[end + 1..];
                }
                _ => {
                    push(&mut spellings, &rest[start..]);
                    rest = "";
                }
            }
        }
        push(&mut spellings, rest);
        let mut seen = std::collections::HashSet::new();
        spellings.retain(|spelling| seen.insert(spelling.clone()));
        (spellings, unbounded)
    }

    /// The entries of the item list `text` spells, each with whether a `Condition` on a
    /// property it reads decides it: an entry some spelling of `text` lacks.
    fn entries(&self, text: &str, file_dir: &str) -> Vec<(String, bool)> {
        let (variants, unbounded) = self.variants_in(text, file_dir);
        let lists = variants
            .iter()
            .map(|variant| split_list(variant))
            .collect::<Vec<_>>();
        let mut entries = Vec::<(String, bool)>::new();
        for entry in lists.iter().flatten() {
            if entries.iter().any(|(known, _)| known == entry) {
                continue;
            }
            let everywhere = !unbounded && lists.iter().all(|list| list.contains(entry));
            entries.push((entry.clone(), !everywhere));
        }
        entries
    }
}

/// An MSBuild item list: `;`-separated, each entry trimmed, empty ones dropped.
fn split_list(text: &str) -> Vec<String> {
    text.split(';')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_string)
        .collect()
}

/// `path` (as an MSBuild file writes it, `\` or `/` separated) relative to the
/// repository-relative `dir`, normalized; `None` when it leaves the repository, is absolute, or
/// still spells a property this model could not expand.
fn join_dir(dir: &str, path: &str) -> Option<String> {
    let path = path.replace('\\', "/");
    if path.contains("$(") || path.contains("@(") || path.contains("%(") {
        return None;
    }
    // A path a directory property starts is from the repository root.
    let joined = match path.strip_prefix(REPOSITORY_ROOT) {
        Some(from_root) => from_root.trim_start_matches('/').to_string(),
        None if path.contains(REPOSITORY_ROOT) => return None,
        None if dir.is_empty() => path,
        None => format!("{dir}/{path}"),
    };
    normalize_path(&joined).filter(|normal| !normal.is_empty())
}

fn read_solution(
    repo_root: &Path,
    path: &Path,
    projects: &HashMap<String, PathBuf>,
) -> Option<DotnetSolution> {
    let content = fs::read_to_string(repo_root.join(path)).ok()?;
    let dir = slash(path.parent().unwrap_or(Path::new("")));
    let listed = if path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("slnx"))
    {
        let content = content.trim_start_matches('\u{feff}');
        let document = roxmltree::Document::parse(content).ok()?;
        document
            .descendants()
            .filter(|node| node.has_tag_name("Project"))
            .filter_map(|node| node.attribute("Path").map(str::to_string))
            .collect::<Vec<_>>()
    } else {
        content.lines().filter_map(sln_project_path).collect()
    };
    let mut solution = DotnetSolution {
        path: path.to_path_buf(),
        ..DotnetSolution::default()
    };
    for written in listed {
        if !written.to_ascii_lowercase().ends_with(".csproj") {
            continue;
        }
        match join_dir(&dir, &written).and_then(|joined| projects.get(&joined.to_ascii_lowercase()))
        {
            Some(project) => {
                if !solution.projects.contains(project) {
                    solution.projects.push(project.clone());
                }
            }
            None => solution.missing_projects.push(written),
        }
    }
    Some(solution)
}

/// The project path of a `.sln` line `Project("{type}") = "Name", "path\Name.csproj", "{id}"`.
fn sln_project_path(line: &str) -> Option<String> {
    let rest = line.trim_start().strip_prefix("Project(")?;
    let (_, values) = rest.split_once('=')?;
    let mut quoted = values.split('"').skip(1).step_by(2);
    let _name = quoted.next()?;
    let path = quoted.next()?;
    (!path.is_empty()).then(|| path.to_string())
}

fn slash(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write(root: &Path, path: &str, content: &str) {
        let full = root.join(path);
        fs::create_dir_all(full.parent().expect("file has a parent")).expect("dir");
        fs::write(full, content).expect("write");
    }

    fn model(root: &Path, paths: &[&str]) -> DotnetModel {
        let mut found = DotnetFiles::default();
        for path in paths {
            found.record(PathBuf::from(path));
        }
        read_dotnet_model(root, &found)
    }

    /// The `Compile` patterns `project` includes (or with `remove`, removes): those a
    /// `Condition` decides with `conditional`, else the others.
    fn compile(project: &DotnetProject, remove: bool, conditional: bool) -> Vec<String> {
        project
            .compile_items
            .iter()
            .flat_map(|item| {
                let patterns = if remove { &item.remove } else { &item.include };
                if item.conditional {
                    if conditional {
                        patterns
                            .firm
                            .iter()
                            .chain(&patterns.conditional)
                            .cloned()
                            .collect()
                    } else {
                        Vec::new()
                    }
                } else if conditional {
                    patterns.conditional.clone()
                } else {
                    patterns.firm.clone()
                }
            })
            .collect()
    }

    fn project<'m>(model: &'m DotnetModel, path: &str) -> &'m DotnetProject {
        model
            .projects
            .iter()
            .find(|project| project.project_file == Path::new(path))
            .unwrap_or_else(|| panic!("{path} in {model:#?}"))
    }

    #[test]
    fn an_sdk_style_project_reads_its_properties_items_and_props_above_it() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        write(
            root,
            "Directory.Build.props",
            "<Project>\n  <PropertyGroup>\n    <ImplicitUsings>enable</ImplicitUsings>\n    <RootNamespace>Acme.$(MSBuildProjectName)</RootNamespace>\n  </PropertyGroup>\n  <ItemGroup>\n    <Using Include=\"Acme.Shared\" />\n  </ItemGroup>\n</Project>\n",
        );
        write(
            root,
            "Directory.Packages.props",
            "<Project>\n  <ItemGroup>\n    <PackageVersion Include=\"Ledger.Json\" Version=\"13.0.3\" />\n  </ItemGroup>\n</Project>\n",
        );
        write(
            root,
            "src/Web/Web.csproj",
            "\u{feff}<Project Sdk=\"Microsoft.NET.Sdk.Web\">\n  <PropertyGroup>\n    <AssemblyName>Acme.Web</AssemblyName>\n  </PropertyGroup>\n  <ItemGroup>\n    <ProjectReference Include=\"..\\Core\\Core.csproj\" />\n    <ProjectReference Include=\"..\\Gone\\Gone.csproj\" />\n    <PackageReference Include=\"Ledger.Json\" />\n    <PackageReference Include=\"Ledger.Log\" Version=\"2.1.0\" />\n    <Compile Remove=\"Legacy\\**\" />\n    <Compile Include=\"..\\Shared\\Clock.cs\" Link=\"Clock.cs\" />\n    <Using Include=\"Acme.Core.Rules\" Static=\"true\" />\n    <Using Include=\"Acme.Core\" Alias=\"Core\" />\n    <Using Remove=\"System.Net.Http\" />\n    <InternalsVisibleTo Include=\"Acme.Web.Tests\" />\n  </ItemGroup>\n  <Target Name=\"Late\">\n    <ItemGroup>\n      <Compile Include=\"Generated\\**\" />\n    </ItemGroup>\n  </Target>\n</Project>\n",
        );
        write(
            root,
            "src/Core/Core.csproj",
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup>\n    <ImplicitUsings>disable</ImplicitUsings>\n    <DisableTransitiveProjectReferences>true</DisableTransitiveProjectReferences>\n    <EnableDefaultCompileItems>false</EnableDefaultCompileItems>\n  </PropertyGroup>\n</Project>\n",
        );
        let model = model(
            root,
            &[
                "Directory.Build.props",
                "Directory.Packages.props",
                "src/Web/Web.csproj",
                "src/Core/Core.csproj",
            ],
        );
        let web = project(&model, "src/Web/Web.csproj");
        assert_eq!(web.sdk.as_deref(), Some("Microsoft.NET.Sdk.Web"));
        assert_eq!(web.assembly_name, "Acme.Web");
        // The props file's `$(MSBuildProjectName)` is the project's name.
        assert_eq!(web.root_namespace, "Acme.Web");
        assert!(web.implicit_usings);
        assert!(web.default_compile_items);
        assert!(web.transitive_project_references);
        assert_eq!(
            web.project_references,
            vec![PathBuf::from("src/Core/Core.csproj")]
        );
        assert_eq!(
            web.unresolved_project_references,
            vec!["..\\Gone\\Gone.csproj".to_string()]
        );
        assert_eq!(
            web.packages,
            vec![
                DotnetPackage {
                    id: "Ledger.Json".into(),
                    version: Some("13.0.3".into())
                },
                DotnetPackage {
                    id: "Ledger.Log".into(),
                    version: Some("2.1.0".into())
                },
            ]
        );
        assert_eq!(
            compile(web, true, false),
            vec!["src/Web/Legacy/**".to_string()]
        );
        // An item inside a target is not read.
        assert_eq!(
            compile(web, false, false),
            vec!["src/Shared/Clock.cs".to_string()]
        );
        assert_eq!(
            web.usings,
            vec![
                DotnetUsing {
                    target: "Acme.Shared".into(),
                    alias: None,
                    is_static: false,
                    arity: 0,
                    conditional: false
                },
                DotnetUsing {
                    target: "Acme.Core.Rules".into(),
                    alias: None,
                    is_static: true,
                    arity: 0,
                    conditional: false
                },
                DotnetUsing {
                    target: "Acme.Core".into(),
                    alias: Some("Core".into()),
                    is_static: false,
                    arity: 0,
                    conditional: false
                },
            ]
        );
        assert_eq!(web.removed_usings, vec!["System.Net.Http".to_string()]);
        assert_eq!(web.internals_visible_to, vec!["Acme.Web.Tests".to_string()]);

        let core = project(&model, "src/Core/Core.csproj");
        assert_eq!(core.assembly_name, "Core");
        assert_eq!(core.root_namespace, "Acme.Core");
        // The project's own property overrides the props file's.
        assert!(!core.implicit_usings);
        assert!(!core.default_compile_items);
        assert!(!core.transitive_project_references);
    }

    #[test]
    fn items_a_condition_guards_are_recorded_as_conditional() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        write(
            root,
            "src/Core/Core.csproj",
            "<Project Sdk=\"Microsoft.NET.Sdk\" />\n",
        );
        write(
            root,
            "src/Old/Old.csproj",
            "<Project Sdk=\"Microsoft.NET.Sdk\" />\n",
        );
        write(
            root,
            "src/Web/Web.csproj",
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup Condition=\"'$(TargetFramework)' == 'net48'\">\n    <ProjectReference Include=\"../Old/Old.csproj\" />\n    <Compile Remove=\"Modern/**\" />\n  </ItemGroup>\n  <Choose>\n    <When Condition=\"'$(Os)' == 'win'\">\n      <ItemGroup>\n        <Using Include=\"Acme.Windows\" />\n        <ProjectReference Include=\"../Core/Core.csproj\" />\n      </ItemGroup>\n    </When>\n  </Choose>\n  <ItemGroup>\n    <ProjectReference Include=\"../Core/Core.csproj\" />\n    <Compile Include=\"../Shared/*.cs\" Condition=\"'$(Shared)' == 'true'\" />\n  </ItemGroup>\n</Project>\n",
        );
        let model = model(
            root,
            &[
                "src/Core/Core.csproj",
                "src/Old/Old.csproj",
                "src/Web/Web.csproj",
            ],
        );
        let web = project(&model, "src/Web/Web.csproj");
        assert_eq!(
            web.project_references,
            vec![
                PathBuf::from("src/Old/Old.csproj"),
                PathBuf::from("src/Core/Core.csproj")
            ]
        );
        // `Core` is also referenced without a condition.
        assert_eq!(
            web.conditional_project_references,
            vec![PathBuf::from("src/Old/Old.csproj")]
        );
        assert!(compile(web, true, false).is_empty());
        assert_eq!(
            compile(web, true, true),
            vec!["src/Web/Modern/**".to_string()]
        );
        assert_eq!(
            compile(web, false, true),
            vec!["src/Shared/*.cs".to_string()]
        );
        assert_eq!(web.usings.len(), 1);
        assert!(web.usings[0].conditional);
    }

    #[test]
    fn a_legacy_project_lists_its_files_and_packages_config() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        write(
            root,
            "Old/Old.csproj",
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<Project ToolsVersion=\"15.0\" xmlns=\"http://schemas.microsoft.com/developer/msbuild/2003\">\n  <PropertyGroup>\n    <RootNamespace>Acme.Old</RootNamespace>\n    <AssemblyName>Acme.Old</AssemblyName>\n  </PropertyGroup>\n  <ItemGroup>\n    <Compile Include=\"Ledger\\Entry.cs\" />\n    <Compile Include=\"Properties\\AssemblyInfo.cs\" />\n  </ItemGroup>\n  <Import Project=\"$(MSBuildToolsPath)\\Microsoft.CSharp.targets\" />\n</Project>\n",
        );
        write(
            root,
            "Old/packages.config",
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<packages>\n  <package id=\"Ledger.Json\" version=\"6.0.8\" targetFramework=\"net45\" />\n</packages>\n",
        );
        let model = model(root, &["Old/Old.csproj"]);
        let old = project(&model, "Old/Old.csproj");
        assert_eq!(old.sdk, None);
        assert!(!old.default_compile_items);
        assert!(!old.implicit_usings);
        assert!(!old.transitive_project_references);
        assert_eq!(
            compile(old, false, false),
            vec![
                "Old/Ledger/Entry.cs".to_string(),
                "Old/Properties/AssemblyInfo.cs".to_string()
            ]
        );
        assert_eq!(
            old.packages,
            vec![DotnetPackage {
                id: "Ledger.Json".into(),
                version: Some("6.0.8".into())
            }]
        );
    }

    #[test]
    fn a_props_file_that_imports_the_one_above_it_is_read_after_that_one() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        write(
            root,
            "Directory.Build.props",
            "<Project>\n  <PropertyGroup>\n    <ImplicitUsings>enable</ImplicitUsings>\n    <AssemblyName>Outer</AssemblyName>\n  </PropertyGroup>\n</Project>\n",
        );
        write(
            root,
            "src/Directory.Build.props",
            "<Project>\n  <Import Project=\"$([MSBuild]::GetPathOfFileAbove('Directory.Build.props', '$(MSBuildThisFileDirectory)../'))\" />\n  <PropertyGroup>\n    <AssemblyName>Inner</AssemblyName>\n  </PropertyGroup>\n</Project>\n",
        );
        write(
            root,
            "tools/Directory.Build.props",
            "<Project>\n  <PropertyGroup>\n    <AssemblyName>Tool</AssemblyName>\n  </PropertyGroup>\n</Project>\n",
        );
        write(
            root,
            "src/A/A.csproj",
            "<Project Sdk=\"Microsoft.NET.Sdk\" />\n",
        );
        write(
            root,
            "tools/B/B.csproj",
            "<Project Sdk=\"Microsoft.NET.Sdk\" />\n",
        );
        let model = model(
            root,
            &[
                "Directory.Build.props",
                "src/Directory.Build.props",
                "tools/Directory.Build.props",
                "src/A/A.csproj",
                "tools/B/B.csproj",
            ],
        );
        let a = project(&model, "src/A/A.csproj");
        assert_eq!(a.assembly_name, "Inner");
        assert!(a.implicit_usings);
        // Without the import, only the nearest props file applies.
        let b = project(&model, "tools/B/B.csproj");
        assert_eq!(b.assembly_name, "Tool");
        assert!(!b.implicit_usings);
    }

    #[test]
    fn solutions_list_their_projects_and_report_missing_ones() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        write(
            root,
            "src/A/A.csproj",
            "<Project Sdk=\"Microsoft.NET.Sdk\" />\n",
        );
        write(
            root,
            "Acme.sln",
            "Microsoft Visual Studio Solution File, Format Version 12.00\nProject(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"A\", \"src\\A\\A.csproj\", \"{1}\"\nEndProject\nProject(\"{2150E333-8FDC-42A3-9474-1A3956D46DE8}\") = \"docs\", \"docs\", \"{2}\"\nEndProject\nProject(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"B\", \"src\\B\\B.csproj\", \"{3}\"\nEndProject\n",
        );
        write(
            root,
            "Acme.slnx",
            "<Solution>\n  <Folder Name=\"/src/\">\n    <Project Path=\"src/a/a.csproj\" />\n  </Folder>\n  <Project Path=\"tools/Gen/Gen.fsproj\" />\n</Solution>\n",
        );
        let model = model(root, &["src/A/A.csproj", "Acme.sln", "Acme.slnx"]);
        assert_eq!(
            model.solutions,
            vec![
                DotnetSolution {
                    path: "Acme.sln".into(),
                    projects: vec!["src/A/A.csproj".into()],
                    missing_projects: vec!["src\\B\\B.csproj".into()],
                },
                DotnetSolution {
                    path: "Acme.slnx".into(),
                    projects: vec!["src/A/A.csproj".into()],
                    missing_projects: vec![],
                },
            ]
        );
    }

    #[test]
    fn a_project_file_that_is_not_xml_is_unreadable_and_named_after_its_file() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        write(
            root,
            "Broken/Broken.csproj",
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n",
        );
        let model = model(root, &["Broken/Broken.csproj"]);
        let broken = project(&model, "Broken/Broken.csproj");
        assert!(broken.unreadable);
        assert_eq!(broken.assembly_name, "Broken");
        assert!(!broken.default_compile_items);
    }

    #[test]
    fn directory_properties_and_shared_projects_are_read_from_the_file_that_names_them() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        write(
            root,
            "Directory.Build.props",
            "<Project>\n  <PropertyGroup>\n    <SolutionTop>$(MSBuildThisFileDirectory)</SolutionTop>\n    <BuildDir>$(MSBuildThisFileDirectory)..\\build\\</BuildDir>\n  </PropertyGroup>\n</Project>\n",
        );
        write(
            root,
            "src/App/App.csproj",
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <Import Project=\"$(SolutionTop)src/Shared/Shared.projitems\" Label=\"Shared\" />\n  <Import Project=\"../Optional/Optional.projitems\" Condition=\"'$(Configuration)' == 'Debug'\" />\n  <ItemGroup>\n    <ProjectReference Include=\"$(SolutionTop)src/Core/Core.csproj\" />\n    <ProjectReference Include=\"$(MSBuildProjectDirectory)/../Data/Data.csproj\" />\n    <ProjectReference Include=\"$(MSBuildThisFileDirectory)..\\Tools\\Tools.csproj\" />\n    <Compile Include=\"$(MSBuildThisFileDirectory)Generated/*.cs\" />\n  </ItemGroup>\n</Project>\n",
        );
        write(
            root,
            "src/Shared/Shared.projitems",
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<Project xmlns=\"http://schemas.microsoft.com/developer/msbuild/2003\">\n  <ItemGroup>\n    <Compile Include=\"$(MSBuildThisFileDirectory)Clock.cs\" />\n  </ItemGroup>\n</Project>\n",
        );
        write(
            root,
            "src/Optional/Optional.projitems",
            "<Project>\n  <ItemGroup>\n    <Compile Include=\"$(MSBuildThisFileDirectory)Debug.cs\" />\n  </ItemGroup>\n</Project>\n",
        );
        for project in ["Core", "Data", "Tools"] {
            write(
                root,
                &format!("src/{project}/{project}.csproj"),
                "<Project Sdk=\"Microsoft.NET.Sdk\">\n</Project>\n",
            );
        }
        let model = model(
            root,
            &[
                "Directory.Build.props",
                "src/App/App.csproj",
                "src/Core/Core.csproj",
                "src/Data/Data.csproj",
                "src/Tools/Tools.csproj",
            ],
        );
        let app = project(&model, "src/App/App.csproj");
        assert_eq!(
            app.project_references,
            vec![
                PathBuf::from("src/Core/Core.csproj"),
                PathBuf::from("src/Data/Data.csproj"),
                PathBuf::from("src/Tools/Tools.csproj"),
            ]
        );
        assert!(app.unresolved_project_references.is_empty(), "{app:#?}");
        // The `.projitems` the project file imports first is read first.
        assert_eq!(
            compile(app, false, false),
            vec![
                "src/Shared/Clock.cs".to_string(),
                "src/App/Generated/*.cs".to_string()
            ]
        );
        assert_eq!(
            compile(app, false, true),
            vec!["src/Optional/Debug.cs".to_string()]
        );
    }

    #[test]
    fn files_of_the_repository_a_project_imports_are_read_with_it() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        write(root, "Acme.slnx", "<Solution />\n");
        write(
            root,
            "Directory.Build.props",
            "<Project>\n  <Import Project=\"$(MsBuildThisFileDirectory)eng/Common.props\" />\n</Project>\n",
        );
        write(
            root,
            "eng/Common.props",
            "<Project>\n  <PropertyGroup>\n    <ImplicitUsings>enable</ImplicitUsings>\n    <LedgerDir>$(MSBuildThisFileDirectory)../src/Ledger/</LedgerDir>\n  </PropertyGroup>\n  <ItemGroup>\n    <Using Include=\"Acme.Clock\" />\n  </ItemGroup>\n</Project>\n",
        );
        write(
            root,
            "test/Directory.Build.props",
            "<Project>\n  <Import Project=\"$([MSBuild]::GetDirectoryNameOfFileAbove($(MSBuildProjectDirectory), 'Acme.slnx'))\\eng\\Test.props\" />\n  <Import Project=\"$([MSBuild]::GetPathOfFileAbove('Directory.Build.props', '$(MSBuildThisFileDirectory)../'))\" />\n</Project>\n",
        );
        write(
            root,
            "eng/Test.props",
            "<Project>\n  <ItemGroup>\n    <Using Include=\"Acme.Testing\" />\n  </ItemGroup>\n</Project>\n",
        );
        write(
            root,
            "Directory.Build.targets",
            "<Project>\n  <Import Project=\"$(MSBuildThisFileDirectory)eng/$(ProjectType).targets\" Condition=\"'$(ProjectType)' != ''\" />\n  <ItemGroup>\n    <Using Include=\"Acme.Late\" />\n  </ItemGroup>\n</Project>\n",
        );
        write(
            root,
            "eng/Library.targets",
            "<Project>\n  <ItemGroup>\n    <InternalsVisibleTo Include=\"Acme.Ledger.Tests\" />\n  </ItemGroup>\n</Project>\n",
        );
        write(
            root,
            "src/Ledger/Ledger.csproj",
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup>\n    <ProjectType>Library</ProjectType>\n  </PropertyGroup>\n</Project>\n",
        );
        write(
            root,
            "test/Ledger.Tests/Ledger.Tests.csproj",
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <ProjectReference Include=\"$(LedgerDir)Ledger.csproj\" />\n  </ItemGroup>\n</Project>\n",
        );
        let model = model(
            root,
            &[
                "Directory.Build.props",
                "test/Directory.Build.props",
                "Directory.Build.targets",
                "src/Ledger/Ledger.csproj",
                "test/Ledger.Tests/Ledger.Tests.csproj",
            ],
        );
        let ledger = project(&model, "src/Ledger/Ledger.csproj");
        assert!(ledger.implicit_usings, "{ledger:#?}");
        // A friend only a `Condition` may grant is no friend the lookup relies on.
        assert!(ledger.internals_visible_to.is_empty(), "{ledger:#?}");
        let usings = |project: &DotnetProject| {
            let mut usings = project
                .usings
                .iter()
                .map(|using| (using.target.clone(), using.conditional))
                .collect::<Vec<_>>();
            usings.sort();
            usings
        };
        assert_eq!(
            usings(ledger),
            vec![
                ("Acme.Clock".to_string(), false),
                ("Acme.Late".to_string(), false)
            ]
        );
        let tests = project(&model, "test/Ledger.Tests/Ledger.Tests.csproj");
        assert_eq!(
            usings(tests),
            vec![
                ("Acme.Clock".to_string(), false),
                ("Acme.Late".to_string(), false),
                ("Acme.Testing".to_string(), false)
            ]
        );
        assert_eq!(
            tests.project_references,
            vec![PathBuf::from("src/Ledger/Ledger.csproj")]
        );
    }

    #[test]
    fn reference_metadata_says_which_references_bring_types_and_flow_on() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        write(
            root,
            "App/App.csproj",
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <ProjectReference Include=\"../Lib/Lib.csproj\" PrivateAssets=\"all\" />\n    <ProjectReference Include=\"../Gen/Gen.csproj\" ReferenceOutputAssembly=\"false\" OutputItemType=\"Analyzer\" />\n    <ProjectReference Include=\"../Old/Old.csproj\">\n      <Aliases>Legacy</Aliases>\n    </ProjectReference>\n    <ProjectReference Include=\"../Both/Both.csproj\" Aliases=\"global,Both\" />\n  </ItemGroup>\n</Project>\n",
        );
        for project in ["Lib", "Gen", "Old", "Both"] {
            write(
                root,
                &format!("{project}/{project}.csproj"),
                "<Project Sdk=\"Microsoft.NET.Sdk\">\n</Project>\n",
            );
        }
        let model = model(
            root,
            &[
                "App/App.csproj",
                "Lib/Lib.csproj",
                "Gen/Gen.csproj",
                "Old/Old.csproj",
                "Both/Both.csproj",
            ],
        );
        let app = project(&model, "App/App.csproj");
        assert_eq!(
            app.project_references,
            vec![
                PathBuf::from("Lib/Lib.csproj"),
                PathBuf::from("Both/Both.csproj")
            ]
        );
        assert_eq!(
            app.private_project_references,
            vec![PathBuf::from("Lib/Lib.csproj")]
        );
        assert_eq!(
            app.unlinked_project_references,
            vec![PathBuf::from("Gen/Gen.csproj")]
        );
        assert_eq!(
            app.aliased_project_references,
            vec![
                DotnetAliasedReference {
                    project: PathBuf::from("Old/Old.csproj"),
                    aliases: vec!["Legacy".to_string()],
                    global: false,
                    conditional: false,
                    private: false,
                },
                DotnetAliasedReference {
                    project: PathBuf::from("Both/Both.csproj"),
                    aliases: vec!["Both".to_string()],
                    global: true,
                    conditional: false,
                    private: false,
                },
            ]
        );
    }

    /// A property a `Condition` sets keeps the value the unconditional writes before it give,
    /// with each value it may take beside it: what it spells is each of those, decided by a
    /// `Condition`. Unconditional writes keep MSBuild's order.
    #[test]
    fn a_property_a_condition_sets_keeps_every_value_it_may_take() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        write(
            root,
            "App/App.csproj",
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup>\n    <CoreDir>../Gone/</CoreDir>\n    <CoreDir>../Old/</CoreDir>\n    <AssemblyName>App</AssemblyName>\n    <ImplicitUsings>enable</ImplicitUsings>\n    <DefaultItemExcludes>$(DefaultItemExcludes);Generated/**</DefaultItemExcludes>\n  </PropertyGroup>\n  <PropertyGroup Condition=\"'$(Modern)' == 'true'\">\n    <CoreDir>../New/</CoreDir>\n    <AssemblyName>Acme.App.Shipped</AssemblyName>\n    <DisableTransitiveProjectReferences>true</DisableTransitiveProjectReferences>\n  </PropertyGroup>\n  <PropertyGroup>\n    <ImplicitUsings Condition=\"'$(Lean)' == 'true'\">disable</ImplicitUsings>\n  </PropertyGroup>\n  <ItemGroup>\n    <ProjectReference Include=\"$(CoreDir)Core.csproj\" />\n    <InternalsVisibleTo Include=\"$(AssemblyName).Tests\" />\n  </ItemGroup>\n</Project>\n",
        );
        for core in ["Old", "New"] {
            write(
                root,
                &format!("{core}/Core.csproj"),
                "<Project Sdk=\"Microsoft.NET.Sdk\">\n</Project>\n",
            );
        }
        let model = model(
            root,
            &["App/App.csproj", "Old/Core.csproj", "New/Core.csproj"],
        );
        let app = project(&model, "App/App.csproj");
        assert_eq!(
            app.project_references,
            vec![
                PathBuf::from("Old/Core.csproj"),
                PathBuf::from("New/Core.csproj")
            ]
        );
        assert_eq!(app.conditional_project_references, app.project_references);
        assert_eq!(app.assembly_name, "App");
        assert_eq!(app.conditional_assembly_names, vec!["Acme.App.Shipped"]);
        assert!(app.transitive_project_references);
        assert!(app.conditional_transitive_project_references);
        assert!(app.implicit_usings && app.conditional_implicit_usings);
        assert!(app.internals_visible_to.is_empty());
        assert_eq!(
            app.conditional_internals_visible_to,
            vec!["App.Tests", "Acme.App.Shipped.Tests"]
        );
        assert_eq!(app.default_item_excludes.firm, vec!["App/Generated/**"]);
    }

    /// The SDK writes `<InternalsVisibleTo>` items as attributes only while it generates the
    /// assembly info and those attributes; a legacy project does not at all.
    #[test]
    fn friend_items_grant_only_while_the_sdk_writes_them() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        let friend = "  <ItemGroup>\n    <InternalsVisibleTo Include=\"App\" />\n  </ItemGroup>\n";
        write(
            root,
            "Off/Off.csproj",
            &format!("<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup>\n    <GenerateAssemblyInfo>false</GenerateAssemblyInfo>\n  </PropertyGroup>\n{friend}</Project>\n"),
        );
        write(
            root,
            "Maybe/Maybe.csproj",
            &format!("<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup Condition=\"'$(Ci)' == 'true'\">\n    <GenerateInternalsVisibleToAttributes>false</GenerateInternalsVisibleToAttributes>\n  </PropertyGroup>\n{friend}</Project>\n"),
        );
        write(
            root,
            "On/On.csproj",
            &format!("<Project Sdk=\"Microsoft.NET.Sdk\">\n{friend}</Project>\n"),
        );
        write(
            root,
            "Back/Back.csproj",
            &format!("<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup>\n    <GenerateAssemblyInfo>false</GenerateAssemblyInfo>\n    <GenerateAssemblyInfo Condition=\"'$(Ci)' == 'true'\">true</GenerateAssemblyInfo>\n  </PropertyGroup>\n{friend}</Project>\n"),
        );
        let model = model(
            root,
            &[
                "Off/Off.csproj",
                "Maybe/Maybe.csproj",
                "On/On.csproj",
                "Back/Back.csproj",
            ],
        );
        let back = project(&model, "Back/Back.csproj");
        assert!(back.internals_visible_to.is_empty());
        assert_eq!(back.conditional_internals_visible_to, vec!["App"]);
        let off = project(&model, "Off/Off.csproj");
        assert!(
            off.internals_visible_to.is_empty() && off.conditional_internals_visible_to.is_empty()
        );
        let maybe = project(&model, "Maybe/Maybe.csproj");
        assert!(maybe.internals_visible_to.is_empty());
        assert_eq!(maybe.conditional_internals_visible_to, vec!["App"]);
        let on = project(&model, "On/On.csproj");
        assert_eq!(on.internals_visible_to, vec!["App"]);
    }
}
