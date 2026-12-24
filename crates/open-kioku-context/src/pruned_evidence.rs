//! Evidence that ties a task name to a pruned directory holding tracked source (#679).
//!
//! A name the index does not define is not thereby in a pruned directory: a library type
//! (`HashMap`, `OrderedDict`), a field, a local or a name the task asks to create is absent
//! too. So a name is tied to a directory only on positive evidence, gathered without reading any
//! file under it:
//!
//! - **An import of a selected file** whose module resolves under the directory, read from the
//!   index's import records: `from tools.build.plan import Planner`, `import tools.build.plan as
//!   plan` used as `plan.Planner`, `import { renderBundle } from "../tools/build/bundle"`, `use
//!   crate::build::plan::BuildPlan` (or `use build::plan::BuildPlan` from the module holding
//!   `build`), `import tools.build.Plan`, `using static Tools.Build.StepFormatter`, and a Go
//!   import used as `legacy.Settle`. A Go import counts only when its path is the module path of
//!   the `go.mod` holding the directory followed by the directory's path below that `go.mod`, so
//!   a standard-library or third-party path that happens to end in the directory's name never
//!   does. The index records the module of a Python, TypeScript, JavaScript or Go import but not
//!   the names it brings in, so those are read from the import statement's own lines in the
//!   importing file, only when the file on disk still has the indexed content hash.
//! - **A file Git tracks under the directory named after a compound name**, word for word and
//!   ignoring case: `SettleQueue.cs` or `settle_queue.py` for `SettleQueue`, `build_plan.rs` for
//!   `BuildPlan`, but not `github.py` for `GitHub`. Only names of two or more words count. A
//!   single word (`Config`, `Path`, `Planner`) is tied only by an import: a `config.py`,
//!   `utils.py` or `path.py` is too common to say where a `Config` is defined. Only program source files count, never Markdown, text, data or
//!   configuration files. A name some selected file imports, or qualifies with a module alias,
//!   from a module outside every such directory (`from pathlib import Path`,
//!   `packages.NeedFiles`) is not tied this way, and neither is a name any indexed symbol has,
//!   whatever its case. Only paths are read, from one `git ls-files` in the queried repository,
//!   never contents.
//!
//! Without such evidence a name links nothing. Every failure (an unreadable store, no
//! repository root, no Git) means no evidence, never a failed pack.
//!
//! Known misses, each silent rather than wrong: a Go package whose name is neither its import
//! path's last segment nor that segment without a version or `go-` affix; a C# namespace
//! `using` that names no type (`using Tools.Build;`), which ties a single-word type only through
//! a file named after a compound name; and any import form the index records no module for.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use open_kioku_core::{
    is_secret_like_path, named_anchors, File, IndexCoverage, Language, LineRange, PrunedDir,
    SearchResult,
};
use open_kioku_storage::OkStore;
use sha2::{Digest, Sha256};

/// At most this many symbols are read to decide whether a name is defined. `symbols_named`
/// matches case-insensitively, so the exact-case check needs more than one row.
const DEFINITION_LOOKUP_LIMIT: usize = 64;

/// Above this many bytes of pathspecs, the one `git ls-files` call lists every tracked path
/// instead, and the caller keeps those under the directories: a command line has a size limit.
const PATHSPEC_BYTES_LIMIT: usize = 64 * 1024;

/// Runs `git ls-files -z` in a repository root with the given pathspecs (every path when
/// there are none): [`git_ls_files`], or a stand-in in tests.
type GitLister<'a> = dyn FnMut(&Path, &[String]) -> Option<Vec<u8>> + 'a;

/// `(name, directory path)` for each task name that positive evidence ties to one of
/// `coverage`'s hidden-source directories and that no indexed symbol defines (with that exact
/// spelling for an import tie, in any case for a file-name tie). `root` is the queried
/// repository's root: importing files are read, and Git is asked, there.
pub(crate) fn tied_undefined_names(
    store: &dyn OkStore,
    coverage: &IndexCoverage,
    task: &str,
    selected: &[&SearchResult],
    root: Option<&Path>,
) -> Vec<(String, String)> {
    tied_undefined_names_with(store, coverage, task, selected, root, &mut git_ls_files)
}

/// [`tied_undefined_names`] with the `git ls-files` runner supplied, so a test can count calls.
fn tied_undefined_names_with(
    store: &dyn OkStore,
    coverage: &IndexCoverage,
    task: &str,
    selected: &[&SearchResult],
    root: Option<&Path>,
    lister: &mut GitLister<'_>,
) -> Vec<(String, String)> {
    let dirs = coverage.hidden_source_dirs();
    if dirs.is_empty() {
        return Vec::new();
    }
    let mut definitions = Definitions::new(store);
    // An import ties only a name no symbol has with that exact spelling, and a file stem only a
    // compound name no symbol has in any case. A task whose names are all defined stops here,
    // before any file or Git is read.
    let candidates = task_name_candidates(task)
        .into_iter()
        .filter(|name| !definitions.exact(name))
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        return Vec::new();
    }
    let stem_pool = candidates
        .iter()
        .filter(|name| is_compound(name) && !definitions.any_case(name))
        .cloned()
        .collect::<HashSet<_>>();
    let mut repo = RepositoryPaths::new(root, &dirs, lister);
    let imports = selection_imports(store, &dirs, &candidates, &stem_pool, selected, &mut repo);
    let mut ties = imports.ties;
    let tied = ties
        .iter()
        .map(|(name, _)| name.clone())
        .collect::<HashSet<_>>();
    let stem_names = candidates
        .iter()
        .filter(|name| {
            stem_pool.contains(*name) && !tied.contains(*name) && !imports.foreign.contains(*name)
        })
        .collect::<Vec<_>>();
    if stem_names.is_empty() {
        return ties;
    }
    let Some(listing) = repo.listing() else {
        return ties;
    };
    for dir in &dirs {
        let Some(stems) = listing.stems.get(&dir.path) else {
            continue;
        };
        for name in &stem_names {
            if word_key(name).is_some_and(|key| stems.contains(&key)) {
                ties.push(((*name).clone(), dir.path.clone()));
            }
        }
    }
    ties
}

/// Whether indexed symbols define a name, looked up once per name. A failed lookup counts as
/// defined, so an unreadable store links nothing.
struct Definitions<'a> {
    store: &'a dyn OkStore,
    /// `(some symbol has exactly this name, some symbol has it in any case)`.
    seen: HashMap<String, (bool, bool)>,
}

impl<'a> Definitions<'a> {
    fn new(store: &'a dyn OkStore) -> Self {
        Self {
            store,
            seen: HashMap::new(),
        }
    }

    fn lookup(&mut self, name: &str) -> (bool, bool) {
        if let Some(found) = self.seen.get(name) {
            return *found;
        }
        let found = self
            .store
            .symbols_named(name, DEFINITION_LOOKUP_LIMIT)
            .map_or((true, true), |symbols| {
                let full = symbols.len() >= DEFINITION_LOOKUP_LIMIT;
                (
                    full || symbols.iter().any(|symbol| symbol.name == name),
                    full || !symbols.is_empty(),
                )
            });
        self.seen.insert(name.to_owned(), found);
        found
    }

    fn exact(&mut self, name: &str) -> bool {
        self.lookup(name).0
    }

    fn any_case(&mut self, name: &str) -> bool {
        self.lookup(name).1
    }
}

/// The task's names worth looking for: its named anchors (identifiers it spells as code), and
/// single-word capitalised names (`Planner`, `Poster`), which [`named_anchors`] leaves out as
/// possible prose. A single word is tied only by an import, so a sentence-initial capital is
/// kept too: it ties nothing unless a selected file imports that very name from a pruned
/// directory. Hyphenated anchors (`--dry-run`) are flags, headers or package names, never a
/// symbol of an indexed language.
pub(crate) fn task_name_candidates(task: &str) -> Vec<String> {
    let mut names = named_anchors(task)
        .into_iter()
        .filter(|name| !name.contains('-'))
        .collect::<Vec<_>>();
    for word in task
        .split(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
        .filter(|word| !word.is_empty())
    {
        let mut chars = word.chars();
        let single_hump = chars.next().is_some_and(|ch| ch.is_ascii_uppercase())
            && word.len() >= 3
            && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit());
        if single_hump && !names.iter().any(|name| name == word) {
            names.push(word.to_owned());
        }
    }
    names
}

/// The lowercase words of a name or file stem, split at `_`, `-` and each case change:
/// `SettleQueue`, `settle_queue` and `settle-queue` give `settle`, `queue`; `HTTPServer` gives
/// `http`, `server`; `Base64Codec` gives `base64`, `codec`.
pub(crate) fn name_words(name: &str) -> Vec<String> {
    let mut words = Vec::new();
    for part in name.split(['_', '-']) {
        let chars = part.chars().collect::<Vec<_>>();
        let mut word = String::new();
        for (at, current) in chars.iter().copied().enumerate() {
            let boundary = at > 0
                && current.is_uppercase()
                && (chars[at - 1].is_lowercase()
                    || chars[at - 1].is_ascii_digit()
                    || (chars[at - 1].is_uppercase()
                        && chars.get(at + 1).is_some_and(|next| next.is_lowercase())));
            if boundary && !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
            word.extend(current.to_lowercase());
        }
        if !word.is_empty() {
            words.push(word);
        }
    }
    words
}

/// Whether a name has two or more words (see [`name_words`]): `SettleQueue`, `buildPlan`,
/// `build_plan`, `settle-day`. `Planner`, `Config`, `ID` and `_private` have one.
pub(crate) fn is_compound(name: &str) -> bool {
    name_words(name).len() >= 2
}

/// A compound name's words joined by `_`, the key a file stem must equal: `SettleQueue.cs`,
/// `settle_queue.py` and `settle-queue.ts` all give `settle_queue`, while `settlequeue.py`
/// gives none, as a one-word stem says nothing about where a two-word name is defined.
fn word_key(name: &str) -> Option<String> {
    let words = name_words(name);
    (words.len() >= 2).then(|| words.join("_"))
}

/// What the selected files' imports say about the task's names.
struct SelectionImports {
    /// `(name, directory)` for each candidate an import from under a directory binds or
    /// qualifies.
    ties: Vec<(String, String)>,
    /// Names from `stem_pool` that an import from outside every directory binds or qualifies:
    /// a file named after one says nothing about where it is defined.
    foreign: HashSet<String>,
}

/// Reads each selected file's imports once. Imports from outside every directory are read only
/// for names in `stem_pool`, so a task whose names are all defined reads no file.
fn selection_imports(
    store: &dyn OkStore,
    dirs: &[&PrunedDir],
    candidates: &[String],
    stem_pool: &HashSet<String>,
    selected: &[&SearchResult],
    repo: &mut RepositoryPaths<'_>,
) -> SelectionImports {
    let mut found = SelectionImports {
        ties: Vec::new(),
        foreign: HashSet::new(),
    };
    let mut seen_paths = HashSet::new();
    for result in selected {
        if !seen_paths.insert(result.path.as_path()) {
            continue;
        }
        let Ok(Some(file)) = store.get_file_by_path(&result.path) else {
            continue;
        };
        let Ok(imports) = store.imports_for_file(&file.id) else {
            continue;
        };
        let importer = slash_path(&file.path);
        let snippets = selected
            .iter()
            .filter(|other| other.path == result.path)
            .map(|other| other.snippet.as_str())
            .collect::<Vec<_>>();
        let mut source: Option<Option<Vec<String>>> = None;
        for import in imports {
            let mut under = Vec::new();
            for dir in dirs {
                let go_prefix = if file.language == Language::Go {
                    repo.go_import_prefix(&dir.path)
                } else {
                    None
                };
                if import_lies_under(
                    file.language.clone(),
                    &importer,
                    &import.imported,
                    &dir.path,
                    go_prefix.as_deref(),
                ) {
                    under.push(dir.path.as_str());
                }
            }
            if under.is_empty() && stem_pool.is_empty() {
                continue;
            }
            let names = bound_names(
                &file,
                &import.imported,
                import.range.as_ref(),
                &snippets,
                &mut source,
                repo.root,
            );
            for name in names {
                if under.is_empty() {
                    if stem_pool.contains(&name) {
                        found.foreign.insert(name);
                    }
                    continue;
                }
                if !candidates.contains(&name) {
                    continue;
                }
                for dir in &under {
                    if !found
                        .ties
                        .iter()
                        .any(|(tied, path)| *tied == name && path == dir)
                    {
                        found.ties.push((name.clone(), (*dir).to_owned()));
                    }
                }
            }
        }
    }
    found
}

/// The names one import of `file` brings into the selection: the item a Rust, Java or C#
/// import names; each name a Python `from … import` or a script `import … from` binds; and each
/// `alias.Name` a selected snippet of the file writes through the module alias of a plain Python
/// `import`, a script namespace import or a Go import.
fn bound_names(
    file: &File,
    imported: &str,
    range: Option<&LineRange>,
    snippets: &[&str],
    source: &mut Option<Option<Vec<String>>>,
    root: Option<&Path>,
) -> Vec<String> {
    let mut statement_text = || {
        let lines = source.get_or_insert_with(|| indexed_lines(root, file));
        statement(lines.as_deref(), range)
    };
    match file.language {
        Language::Rust | Language::Java | Language::CSharp => {
            last_segment(&file.language, imported).into_iter().collect()
        }
        Language::Python => match statement_text() {
            Some(text) if text.trim_start().starts_with("from ") => python_imported_names(&text),
            Some(text) => python_module_alias(&text, imported)
                .map(|alias| qualified_uses(&[alias], snippets))
                .unwrap_or_default(),
            None => Vec::new(),
        },
        Language::TypeScript | Language::JavaScript => match statement_text() {
            Some(text) => match script_namespace_alias(&text) {
                Some(alias) => qualified_uses(&[alias], snippets),
                None => script_imported_names(&text),
            },
            None => Vec::new(),
        },
        Language::Go => {
            let aliases = match statement_text().and_then(|text| go_import_alias(&text)) {
                Some(alias) => vec![alias],
                None => go_package_names(imported),
            };
            qualified_uses(&aliases, snippets)
        }
        _ => Vec::new(),
    }
}

/// The importing file's lines, read from disk under `root` only when its bytes still hash to
/// the indexed content hash, so a line range from the index names the same text.
fn indexed_lines(root: Option<&Path>, file: &File) -> Option<Vec<String>> {
    let bytes = std::fs::read(root?.join(&file.path)).ok()?;
    if format!("{:x}", Sha256::digest(&bytes)) != file.content_hash {
        return None;
    }
    Some(
        String::from_utf8_lossy(&bytes)
            .lines()
            .map(str::to_owned)
            .collect(),
    )
}

/// The text of the import statement on `range`'s lines.
fn statement(lines: Option<&[String]>, range: Option<&LineRange>) -> Option<String> {
    let (lines, range) = (lines?, range?);
    let start = range.start.max(1) as usize - 1;
    let end = (range.end.max(range.start) as usize).min(lines.len());
    (start < end).then(|| lines[start..end].join("\n"))
}

/// `/`-separated form of a repository-relative path.
fn slash_path(path: &Path) -> String {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// The directory holding a `/`-separated path (`""` at the root).
fn parent_of(path: &str) -> &str {
    path.rfind('/').map_or("", |slash| &path[..slash])
}

/// `base/rest`, with `.` and `..` segments resolved; `None` when it climbs above the root.
fn join_normalized(base: &str, rest: &str) -> Option<String> {
    let mut segments: Vec<&str> = Vec::new();
    for segment in base.split('/').chain(rest.split('/')) {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop()?;
            }
            segment => segments.push(segment),
        }
    }
    Some(segments.join("/"))
}

/// Whether `path` is `dir` or lies below it.
fn under(path: &str, dir: &str) -> bool {
    path == dir
        || path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Whether the module an `imported` specifier names, read from `importer` (a
/// repository-relative path), lies under `dir`. Python and Java modules are looked for under
/// every directory holding the importer, as a source root may be any of them; a relative
/// Python, TypeScript or JavaScript specifier is read from the importer's directory, and a bare
/// package specifier names no directory. A Rust path is read from the crate's `src/`
/// (`crate::`), the importer's module (`self::`, `super::`, or a first segment naming a child
/// module, as Rust 2018 allows), never from `std`, `core` or `alloc`. A C# namespace must spell
/// the directory's path in full, or end with it, in two or more segments, ignoring case. A Go
/// import must be `go_prefix` (the directory's import path under its module, see
/// [`RepositoryPaths::go_import_prefix`]) or lie below it; without one, no Go import does.
fn import_lies_under(
    language: Language,
    importer: &str,
    imported: &str,
    dir: &str,
    go_prefix: Option<&str>,
) -> bool {
    let importer_dir = parent_of(importer);
    match language {
        Language::Python => {
            let dots = imported.chars().take_while(|ch| *ch == '.').count();
            let module = imported[dots..].replace('.', "/");
            if dots > 0 {
                let mut base = importer_dir.to_owned();
                for _ in 1..dots {
                    if base.is_empty() {
                        return false;
                    }
                    base = parent_of(&base).to_owned();
                }
                join_normalized(&base, &module).is_some_and(|path| under(&path, dir))
            } else {
                ancestors(importer_dir).any(|base| {
                    join_normalized(base, &module).is_some_and(|path| under(&path, dir))
                })
            }
        }
        Language::TypeScript | Language::JavaScript => {
            if !(imported.starts_with("./") || imported.starts_with("../")) {
                return false;
            }
            join_normalized(importer_dir, imported)
                .map(|path| strip_script_extension(&path).to_owned())
                .is_some_and(|path| under(&path, dir))
        }
        Language::Rust => {
            let segments = imported.split("::").collect::<Vec<_>>();
            let Some((_, modules)) = segments.split_last() else {
                return false;
            };
            let module_dir = || {
                let stem = importer.rsplit('/').next().unwrap_or_default();
                match stem.strip_suffix(".rs") {
                    Some("mod" | "lib" | "main") | None => importer_dir.to_owned(),
                    Some(stem) => join_normalized(importer_dir, stem).unwrap_or_default(),
                }
            };
            let (base, modules) = match modules.split_first() {
                Some((&"crate", rest)) => {
                    let Some(src) =
                        ancestors(importer_dir).find(|base| base.rsplit('/').next() == Some("src"))
                    else {
                        return false;
                    };
                    (src.to_owned(), rest)
                }
                Some((&"self", rest)) | Some((&"super", rest)) => {
                    let mut base = module_dir();
                    let mut rest = rest;
                    if modules.first() == Some(&"super") {
                        base = parent_of(&base).to_owned();
                        while rest.first() == Some(&"super") {
                            base = parent_of(&base).to_owned();
                            rest = &rest[1..];
                        }
                    }
                    (base, rest)
                }
                Some((&("std" | "core" | "alloc"), _)) | None => return false,
                // Rust 2018 reads a leading child module name as `self::` would.
                Some(_) => (module_dir(), modules),
            };
            join_normalized(&base, &modules.join("/")).is_some_and(|path| under(&path, dir))
        }
        Language::Java => {
            let segments = imported.split('.').collect::<Vec<_>>();
            let package = segments[..segments.len().saturating_sub(1)].join("/");
            !package.is_empty()
                && ancestors(importer_dir).any(|base| {
                    join_normalized(base, &package).is_some_and(|path| under(&path, dir))
                })
        }
        Language::CSharp => {
            let segments = imported.split('.').collect::<Vec<_>>();
            let namespace = segments[..segments.len().saturating_sub(1)]
                .join("/")
                .to_lowercase();
            let dir = dir.to_lowercase();
            let long = |path: &str| path.split('/').count() >= 2;
            !namespace.is_empty()
                && (under(&namespace, &dir)
                    || (long(&namespace) && dir.ends_with(&format!("/{namespace}")))
                    || (long(&dir) && namespace.ends_with(&format!("/{dir}"))))
        }
        Language::Go => go_prefix.is_some_and(|prefix| under(imported, prefix)),
        _ => false,
    }
}

/// `dir` and each directory holding it, innermost first, ending at the root (`""`).
fn ancestors(dir: &str) -> impl Iterator<Item = &str> {
    let mut next = Some(dir);
    std::iter::from_fn(move || {
        let current = next?;
        next = (!current.is_empty()).then(|| parent_of(current));
        Some(current)
    })
}

fn strip_script_extension(path: &str) -> &str {
    for extension in [".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".mts", ".cts"] {
        if let Some(stem) = path.strip_suffix(extension) {
            return stem;
        }
    }
    path
}

/// The item a Rust, Java or C# import names: its last segment, unless it is a glob or a
/// module keyword.
fn last_segment(language: &Language, imported: &str) -> Option<String> {
    let separator = if *language == Language::Rust {
        "::"
    } else {
        "."
    };
    let last = imported.rsplit(separator).next()?;
    (!last.is_empty() && !matches!(last, "*" | "self" | "super" | "crate")).then(|| last.to_owned())
}

/// `statement` with each line's comment (from `marker` on) dropped, joined by spaces.
fn without_comments(statement: &str, marker: &str) -> String {
    statement
        .lines()
        .map(|line| line.split(marker).next().unwrap_or_default())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Every name a Python `from … import …` statement binds, original and alias:
/// `from m import (a, b as c)` gives `a`, `b`, `c`. A plain `import m` binds a module (see
/// [`python_module_alias`]), so it gives nothing.
pub(crate) fn python_imported_names(statement: &str) -> Vec<String> {
    let code = without_comments(statement, "#");
    let code = code.trim_start();
    if !code.starts_with("from ") {
        return Vec::new();
    }
    let Some(at) = code.find(" import ") else {
        return Vec::new();
    };
    identifiers_of_list(&code[at + " import ".len()..])
}

/// The name a plain Python `import` statement binds `module` to, which code then qualifies:
/// `m` for `import tools.build.plan as m`, and the dotted path itself for `import
/// tools.build.plan`.
pub(crate) fn python_module_alias(statement: &str, module: &str) -> Option<String> {
    let code = without_comments(statement, "#");
    let list = code.trim_start().strip_prefix("import ")?;
    list.split(',').find_map(|item| {
        let words = item
            .split(|ch: char| ch.is_whitespace() || matches!(ch, '(' | ')' | '\\' | ';'))
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>();
        match words.as_slice() {
            [name] if *name == module => Some(module.to_owned()),
            [name, "as", alias] if *name == module && is_identifier(alias) => {
                Some((*alias).to_owned())
            }
            _ => None,
        }
    })
}

/// Every name a TypeScript or JavaScript `import … from` statement binds, original and alias:
/// a default import, and each named import (`type` markers dropped). A namespace import
/// (`* as ns`) binds a module object (see [`script_namespace_alias`]), so it gives nothing.
pub(crate) fn script_imported_names(statement: &str) -> Vec<String> {
    let Some(clause) = script_import_clause(statement) else {
        return Vec::new();
    };
    if clause.starts_with('*') {
        return Vec::new();
    }
    let mut names = Vec::new();
    let (default, named) = match clause.find('{') {
        Some(open) => (
            &clause[..open],
            clause[open + 1..].split('}').next().unwrap_or_default(),
        ),
        None => (clause.as_str(), ""),
    };
    for part in default.split(',') {
        let part = part.trim();
        if is_identifier(part) {
            names.push(part.to_owned());
        }
    }
    names.extend(identifiers_of_list(named));
    names
}

/// The alias of a script namespace import: `ns` for `import * as ns from "…"`.
pub(crate) fn script_namespace_alias(statement: &str) -> Option<String> {
    let clause = script_import_clause(statement)?;
    let alias = clause.strip_prefix('*')?.trim().strip_prefix("as ")?.trim();
    is_identifier(alias).then(|| alias.to_owned())
}

/// The binding clause of a script `import … from` statement, `type` marker dropped: `{ a, b }`
/// for `import type { a, b } from "m"`.
fn script_import_clause(statement: &str) -> Option<String> {
    let code = without_comments(statement, "//");
    let rest = code.trim_start().strip_prefix("import")?;
    let clause = rest[..rest.rfind(" from ")?].trim();
    Some(
        clause
            .strip_prefix("type ")
            .unwrap_or(clause)
            .trim()
            .to_owned(),
    )
}

/// The identifiers of an import list: `a, b as c, type d` gives `a`, `b`, `c`, `d`.
fn identifiers_of_list(list: &str) -> Vec<String> {
    list.split(',')
        .flat_map(|item| {
            item.split(|ch: char| ch.is_whitespace() || matches!(ch, '(' | ')' | '\\' | ';'))
                .filter(|word| !matches!(*word, "" | "as" | "type"))
                .filter(|word| is_identifier(word))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect()
}

fn is_identifier(word: &str) -> bool {
    let mut chars = word.chars();
    chars
        .next()
        .is_some_and(|ch| ch.is_alphabetic() || ch == '_' || ch == '$')
        && chars.all(|ch| ch.is_alphanumeric() || ch == '_' || ch == '$')
}

/// The local name a Go import line gives its package: `alias "path"`, or `None` for an
/// unaliased line (the caller derives it from the path, see [`go_package_names`]). A blank
/// import gives `_`, which qualifies no use.
pub(crate) fn go_import_alias(statement: &str) -> Option<String> {
    let line = statement.trim();
    let line = line.strip_prefix("import").map_or(line, str::trim);
    let line = line.trim_start_matches('(').trim();
    let (alias, _) = line.split_once('"')?;
    let alias = alias.trim();
    is_identifier(alias).then(|| alias.to_owned())
}

/// The names an unaliased Go import of `path` may give its package: the last segment (the one
/// before it when the last is a major version, `…/ledger/v2`), and that segment without a
/// `.vN` suffix, a `go-` prefix or a `-go` suffix (`yaml.v3`, `go-yaml` and `yaml-go` all give
/// `yaml`). A package named otherwise is missed.
pub(crate) fn go_package_names(path: &str) -> Vec<String> {
    let segments = path.split('/').collect::<Vec<_>>();
    let is_major = |segment: &str| {
        segment.strip_prefix('v').is_some_and(|digits| {
            !digits.is_empty() && digits.chars().all(|ch| ch.is_ascii_digit())
        })
    };
    let last = match segments.as_slice() {
        [.., previous, last] if is_major(last) => *previous,
        [.., last] => *last,
        [] => return Vec::new(),
    };
    let mut trimmed = last;
    if let Some((stem, version)) = trimmed.rsplit_once('.') {
        if is_major(version) {
            trimmed = stem;
        }
    }
    trimmed = trimmed.strip_prefix("go-").unwrap_or(trimmed);
    trimmed = trimmed.strip_suffix("-go").unwrap_or(trimmed);
    let mut names = Vec::new();
    for name in [
        last.to_owned(),
        trimmed.to_owned(),
        trimmed.replace(['-', '.'], ""),
    ] {
        if is_identifier(&name) && !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// Each name a snippet writes as `alias.Name`, for any of `aliases` (a dotted alias such as
/// `tools.build.plan` included), as a whole qualified word.
fn qualified_uses(aliases: &[String], snippets: &[&str]) -> Vec<String> {
    let mut names = Vec::new();
    for alias in aliases {
        let prefix = format!("{alias}.");
        for snippet in snippets {
            for (at, _) in snippet.match_indices(&prefix) {
                let before = snippet[..at].chars().next_back();
                if before.is_some_and(|ch| ch.is_alphanumeric() || ch == '_' || ch == '.') {
                    continue;
                }
                let rest = &snippet[at + prefix.len()..];
                let end = rest
                    .find(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
                    .unwrap_or(rest.len());
                let name = &rest[..end];
                if is_identifier(name) && !names.iter().any(|seen| seen == name) {
                    names.push(name.to_owned());
                }
            }
        }
    }
    names
}

/// Whether a tracked path is program source whose name may be a definition's: Rust, Java,
/// TypeScript, JavaScript, Python, Go or C#. Markdown, text, data and configuration files never
/// are, nor is a secret-like path.
fn is_program_source(path: &str) -> bool {
    let path = Path::new(path);
    !is_secret_like_path(path)
        && matches!(
            open_kioku_languages::detect_language(path),
            Language::Rust
                | Language::Java
                | Language::TypeScript
                | Language::JavaScript
                | Language::Python
                | Language::Go
                | Language::CSharp
        )
}

/// The [`word_key`] of a file name up to its first `.`: `SettleQueue.cs` and
/// `settle_queue.test.ts` give `settle_queue`; `Plan.cs` gives none.
fn file_stem_key(path: &str) -> Option<String> {
    let name = path.rsplit('/').next().unwrap_or_default();
    word_key(name.split('.').next().unwrap_or_default())
}

/// What one `git ls-files` says about the hidden directories, by path only.
#[derive(Debug, Default)]
struct Listing {
    /// The compound program-source file stems under each directory (see [`file_stem_key`]).
    stems: HashMap<String, HashSet<String>>,
    /// The tracked `go.mod` files among those [`RepositoryPaths`] asked about.
    go_mods: HashSet<String>,
}

/// Paths of the queried repository that the evidence reads: the tracked files under every
/// hidden directory and the `go.mod` files that may hold one, from a single `git ls-files`
/// run on first need, and each directory's Go import path.
struct RepositoryPaths<'a> {
    root: Option<&'a Path>,
    dirs: Vec<String>,
    lister: &'a mut GitLister<'a>,
    listing: Option<Option<Listing>>,
    go_prefixes: HashMap<String, Option<String>>,
}

impl<'a> RepositoryPaths<'a> {
    fn new(root: Option<&'a Path>, dirs: &[&PrunedDir], lister: &'a mut GitLister<'a>) -> Self {
        Self {
            root,
            dirs: dirs.iter().map(|dir| dir.path.clone()).collect(),
            lister,
            listing: None,
            go_prefixes: HashMap::new(),
        }
    }

    /// The `go.mod` below the root that may hold a directory: one in each directory holding
    /// it, short of the root, and outside every hidden directory.
    fn nested_go_mods(&self, dir: &str) -> Vec<String> {
        ancestors(parent_of(dir))
            .filter(|base| !base.is_empty())
            .filter(|base| !self.dirs.iter().any(|hidden| under(base, hidden)))
            .map(|base| format!("{base}/go.mod"))
            .collect()
    }

    /// The listing, from one `git ls-files` covering every hidden directory and every nested
    /// `go.mod` that may hold one. Pathspecs are literal: a `*` or a leading `:` in a directory
    /// name is no pattern.
    fn listing(&mut self) -> Option<&Listing> {
        if self.listing.is_none() {
            self.listing = Some(self.list());
        }
        self.listing.as_ref().and_then(Option::as_ref)
    }

    fn list(&mut self) -> Option<Listing> {
        let root = self.root?;
        let dir_set = self.dirs.iter().map(String::as_str).collect::<HashSet<_>>();
        let go_mod_set = self
            .dirs
            .iter()
            .flat_map(|dir| self.nested_go_mods(dir))
            .collect::<HashSet<_>>();
        let mut pathspecs = self
            .dirs
            .iter()
            .map(|dir| format!("{dir}/"))
            .collect::<Vec<_>>();
        pathspecs.extend(go_mod_set.iter().cloned());
        pathspecs.sort();
        if pathspecs.iter().map(String::len).sum::<usize>() > PATHSPEC_BYTES_LIMIT {
            pathspecs.clear();
        }
        let output = (self.lister)(root, &pathspecs)?;
        let mut listing = Listing::default();
        for path in output.split(|byte| *byte == 0) {
            let Ok(path) = std::str::from_utf8(path) else {
                continue;
            };
            if path.is_empty() {
                continue;
            }
            if go_mod_set.contains(path) {
                listing.go_mods.insert(path.to_owned());
                continue;
            }
            if !is_program_source(path) {
                continue;
            }
            let Some(key) = file_stem_key(path) else {
                continue;
            };
            for (at, _) in path.match_indices('/') {
                let dir = &path[..at];
                if dir_set.contains(dir) {
                    listing
                        .stems
                        .entry(dir.to_owned())
                        .or_default()
                        .insert(key.clone());
                }
            }
        }
        Some(listing)
    }

    /// The Go import path of the code under `dir`: the module path of the innermost `go.mod`
    /// holding it (the root's, or a tracked one below the root and outside every hidden
    /// directory), followed by `dir`'s path below that `go.mod`. `None` without such a `go.mod`,
    /// so no Go import ties a name to `dir`.
    fn go_import_prefix(&mut self, dir: &str) -> Option<String> {
        if let Some(prefix) = self.go_prefixes.get(dir) {
            return prefix.clone();
        }
        let prefix = self.compute_go_import_prefix(dir);
        self.go_prefixes.insert(dir.to_owned(), prefix.clone());
        prefix
    }

    fn compute_go_import_prefix(&mut self, dir: &str) -> Option<String> {
        let root = self.root?;
        let nested = self.nested_go_mods(dir);
        let innermost = if nested.is_empty() {
            None
        } else {
            let listing = self.listing()?;
            nested
                .into_iter()
                .find(|go_mod| listing.go_mods.contains(go_mod))
        };
        let (base, go_mod) = match innermost {
            Some(go_mod) => (parent_of(&go_mod).to_owned(), go_mod),
            None => (String::new(), "go.mod".to_owned()),
        };
        let module = go_module_path(&std::fs::read_to_string(root.join(go_mod)).ok()?)?;
        let below = if base.is_empty() {
            dir
        } else {
            dir.strip_prefix(&base)?.strip_prefix('/')?
        };
        Some(format!("{module}/{below}"))
    }
}

/// The module path a `go.mod` declares: `example.com/ledger` for `module example.com/ledger`
/// (quoted or not, comments dropped).
pub(crate) fn go_module_path(go_mod: &str) -> Option<String> {
    go_mod.lines().find_map(|line| {
        let line = line.split("//").next().unwrap_or_default().trim();
        let path = line.strip_prefix("module")?;
        if !path.starts_with([' ', '\t', '"']) {
            return None;
        }
        let path = path.trim().trim_matches('"').trim();
        (!path.is_empty()).then(|| path.to_owned())
    })
}

/// `git ls-files -z` in `root`, with literal pathspecs; every path when `pathspecs` is empty.
/// `None` when Git cannot run or fails.
fn git_ls_files(root: &Path, pathspecs: &[String]) -> Option<Vec<u8>> {
    let output = std::process::Command::new("git")
        .arg("--literal-pathspecs")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z", "--"])
        .args(pathspecs)
        .output()
        .ok()?;
    output.status.success().then_some(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn candidates_are_named_anchors_and_single_word_capitalised_names() {
        assert_eq!(
            task_name_candidates("fix Planner rounding in settle_day"),
            ["settle_day", "Planner"]
        );
        // A sentence-initial capital is kept: as a single word it ties only by an import.
        assert_eq!(
            task_name_candidates("Planner rounds wrong in settle_day"),
            ["settle_day", "Planner"]
        );
        // A hyphenated flag is not a candidate.
        assert_eq!(
            task_name_candidates("Rename the --dry-run flag"),
            ["Rename"]
        );
        assert_eq!(
            task_name_candidates("add a step limit to BuildPlan"),
            ["BuildPlan"]
        );
    }

    #[test]
    fn only_a_name_of_two_or_more_words_is_compound() {
        for name in [
            "SettleQueue",
            "buildPlan",
            "build_plan",
            "settle-day",
            "HTTPServer",
            "Base64Codec",
            "_private_name",
        ] {
            assert!(is_compound(name), "{name}");
        }
        for name in [
            "Planner", "Config", "Path", "Task", "Logger", "ID", "HTTP", "utils", "_private",
            "__init__", "Base64",
        ] {
            assert!(!is_compound(name), "{name}");
        }
    }

    #[test]
    fn python_and_script_import_statements_give_the_names_they_bind() {
        assert_eq!(
            python_imported_names("from tools.build.plan import Planner"),
            ["Planner"]
        );
        assert_eq!(
            python_imported_names(
                "from tools.build.plan import (\n    compile_release_plan,  # the entry point\n    PlanStep as Step,\n)"
            ),
            ["compile_release_plan", "PlanStep", "Step"]
        );
        assert_eq!(
            python_imported_names("from tools.build.plan import a, \\\n    b"),
            ["a", "b"]
        );
        assert!(python_imported_names("import tools.build.plan as plan").is_empty());
        assert!(python_imported_names("from tools.build.plan import *").is_empty());
        assert_eq!(
            python_module_alias("import tools.build.plan as plan", "tools.build.plan").as_deref(),
            Some("plan")
        );
        assert_eq!(
            python_module_alias("import os, tools.build.plan  # x", "tools.build.plan").as_deref(),
            Some("tools.build.plan")
        );
        assert_eq!(
            python_module_alias("from tools.build import plan", "tools.build"),
            None
        );

        assert_eq!(
            script_imported_names(
                "import { renderBundle, type BundleSpec as Spec } from \"../tools/build/bundle\";"
            ),
            ["renderBundle", "BundleSpec", "Spec"]
        );
        assert_eq!(
            script_imported_names(
                "import type {\n  BundleOptions,\n} from \"../tools/build/options\";"
            ),
            ["BundleOptions"]
        );
        assert_eq!(
            script_imported_names("import DefaultBundle, { helper } from './build/x';"),
            ["DefaultBundle", "helper"]
        );
        assert!(
            script_imported_names("import * as bundles from \"../tools/build/bundle\";").is_empty()
        );
        assert_eq!(
            script_namespace_alias("import * as bundles from \"../tools/build/bundle\";")
                .as_deref(),
            Some("bundles")
        );
        assert!(script_imported_names("import \"../tools/build/side-effect\";").is_empty());

        assert_eq!(
            go_import_alias("\tsub \"example.com/ledger/tools/build/sub\""),
            Some("sub".to_owned())
        );
        assert_eq!(
            go_import_alias("\t\"example.com/ledger/tools/build\""),
            None
        );
        assert_eq!(
            go_import_alias("import _ \"example.com/x\"").as_deref(),
            Some("_")
        );
    }

    #[test]
    fn a_go_package_name_is_read_from_its_import_path() {
        assert_eq!(
            go_package_names("example.com/ledger/internal/legacy"),
            ["legacy"]
        );
        assert_eq!(go_package_names("example.com/ledger/v2"), ["ledger"]);
        assert_eq!(go_package_names("gopkg.in/yaml.v3"), ["yaml"]);
        assert_eq!(go_package_names("example.com/ledger/go-settle"), ["settle"]);
        assert_eq!(go_package_names("example.com/ledger/settle-go"), ["settle"]);
        assert_eq!(
            go_module_path("// ledger\nmodule example.com/ledger // the module\n\ngo 1.22\n")
                .as_deref(),
            Some("example.com/ledger")
        );
        assert_eq!(
            go_module_path("module \"example.com/quoted\"\n").as_deref(),
            Some("example.com/quoted")
        );
        assert_eq!(go_module_path("modules x\n"), None);
    }

    #[test]
    fn qualified_uses_read_whole_names_after_an_alias() {
        let snippets = [
            "pkgs, err := packages.Load(cfg)\nx := subpackages.Other\ny := legacy.Settle(1)",
            "z := plan.Planner(entries)",
        ];
        assert_eq!(
            qualified_uses(&["packages".to_owned()], &snippets),
            ["Load"]
        );
        assert_eq!(
            qualified_uses(&["legacy".to_owned()], &snippets),
            ["Settle"]
        );
        assert_eq!(
            qualified_uses(
                &["tools.build.plan".to_owned()],
                &["tools.build.plan.Planner()"]
            ),
            ["Planner"]
        );
        assert!(qualified_uses(&["plan".to_owned()], &["self.plan.Planner"]).is_empty());
    }

    #[test]
    fn an_import_lies_under_a_directory_by_its_language_rules() {
        let python = |importer: &str, imported: &str| {
            import_lies_under(Language::Python, importer, imported, "tools/build", None)
        };
        assert!(python("app/settle.py", "tools.build.plan"));
        assert!(python("app/settle.py", "tools.build"));
        assert!(python("tools/run.py", "build.plan"));
        assert!(python("tools/build_cli/run.py", "..build.plan"));
        assert!(!python("app/settle.py", "collections"));
        assert!(!python("app/settle.py", "tools.builder"));
        assert!(!python("app/settle.py", ".tools.build"));

        let script = |importer: &str, imported: &str| {
            import_lies_under(
                Language::TypeScript,
                importer,
                imported,
                "tools/build",
                None,
            )
        };
        assert!(script("web/page.ts", "../tools/build/bundle"));
        assert!(script("web/page.ts", "../tools/build/bundle.js"));
        assert!(!script("web/page.ts", "./tools/build/bundle"));
        assert!(!script("web/page.ts", "react"));
        assert!(!script("web/page.ts", "@/tools/build/bundle"));

        let rust = |importer: &str, imported: &str, dir: &str| {
            import_lies_under(Language::Rust, importer, imported, dir, None)
        };
        assert!(rust(
            "src/lib.rs",
            "crate::build::plan::BuildPlan",
            "src/build"
        ));
        assert!(rust("src/app/mod.rs", "super::build::Plan", "src/build"));
        assert!(rust("src/app.rs", "self::build::Plan", "src/app/build"));
        // Rust 2018 reads a leading child module as `self::` would.
        assert!(rust("src/lib.rs", "build::plan::BuildPlan", "src/build"));
        assert!(rust("src/app.rs", "build::Plan", "src/app/build"));
        assert!(!rust("src/lib.rs", "build::plan::BuildPlan", "tools/build"));
        assert!(!rust("src/lib.rs", "std::collections::HashMap", "src/std"));
        assert!(!rust("src/lib.rs", "crate::builder::Plan", "src/build"));

        let java = |importer: &str, imported: &str| {
            import_lies_under(
                Language::Java,
                importer,
                imported,
                "src/main/java/tools/build",
                None,
            )
        };
        assert!(java("src/main/java/app/Main.java", "tools.build.Plan"));
        assert!(!java("src/main/java/app/Main.java", "java.util.HashMap"));

        let csharp = |imported: &str, dir: &str| {
            import_lies_under(
                Language::CSharp,
                "src/Ledger/Poster.cs",
                imported,
                dir,
                None,
            )
        };
        assert!(csharp("Tools.Build.StepFormatter", "tools/build"));
        assert!(csharp("Ledger.Tools.Build.StepFormatter", "tools/build"));
        assert!(csharp("Tools.Build.StepFormatter", "src/Tools/Build"));
        // A namespace import alone is `Tools` plus a type `Build`: no directory.
        assert!(!csharp("Tools.Build", "tools/build"));
        // One segment is too little to tie a namespace to a directory.
        assert!(!csharp("Build.Plan", "tools/build"));
        assert!(!csharp("System.Text.StringBuilder", "tools/build"));
    }

    /// A Go import ties only through the module path: a standard-library or third-party path
    /// that ends in the directory's name is not under it.
    #[test]
    fn a_go_import_lies_under_a_directory_only_through_its_module_path() {
        let go = |imported: &str, dir: &str, prefix: Option<&str>| {
            import_lies_under(Language::Go, "cmd/ledger/main.go", imported, dir, prefix)
        };
        let tools = Some("example.com/ledger/tools");
        assert!(go("example.com/ledger/tools", "tools", tools));
        assert!(go("example.com/ledger/tools/gen", "tools", tools));
        assert!(!go("example.com/ledger/toolsx", "tools", tools));
        assert!(!go("golang.org/x/tools/go/packages", "tools", tools));
        assert!(!go("golang.org/x/tools", "tools", tools));
        let build = Some("example.com/ledger/build");
        assert!(!go("go/build", "build", build));
        assert!(!go(
            "k8s.io/api/core/v1",
            "api",
            Some("example.com/ledger/api")
        ));
        // Without a module path, no Go import ties anything.
        assert!(!go("example.com/ledger/tools", "tools", None));
    }

    #[test]
    fn a_stem_matches_a_compound_name_word_for_word() {
        assert_eq!(word_key("build_plan"), word_key("BuildPlan"));
        assert_eq!(word_key("SettleQueue").as_deref(), Some("settle_queue"));
        assert_eq!(word_key("HTTPServer").as_deref(), Some("http_server"));
        assert_eq!(word_key("Base64Codec").as_deref(), Some("base64_codec"));
        assert_eq!(word_key("Planner"), None);
        for path in [
            "tools/build/SettleQueue.cs",
            "tools/build/settle_queue.py",
            "tools/build/settle-queue.test.ts",
        ] {
            assert_eq!(
                file_stem_key(path).as_deref(),
                Some("settle_queue"),
                "{path}"
            );
        }
        // One word in the file name, two in the task's: `github.py` is not `GitHub`.
        assert_eq!(file_stem_key("tools/build/github.py"), None);
        assert_eq!(file_stem_key("tools/build/settlequeue.py"), None);
        assert_eq!(file_stem_key("tools/build/Plan.cs"), None);
        assert_eq!(
            last_segment(&Language::Rust, "crate::build::plan::BuildPlan").as_deref(),
            Some("BuildPlan")
        );
        assert_eq!(last_segment(&Language::Java, "tools.build.*"), None);
    }

    #[test]
    fn only_program_source_files_give_stems() {
        for path in [
            "b/settle_queue.py",
            "b/SettleQueue.cs",
            "b/build_plan.rs",
            "b/x.go",
            "b/x.ts",
            "b/x.tsx",
            "b/x.js",
            "b/X.java",
        ] {
            assert!(is_program_source(path), "{path}");
        }
        for path in [
            "b/README.md",
            "b/release_notes.txt",
            "b/build_settings.yaml",
            "b/package.json",
            "b/Cargo.toml",
            "b/schema_dump.sql",
            "b/Makefile",
            "ops/.ssh/rotate_key.py",
        ] {
            assert!(!is_program_source(path), "{path}");
        }
    }

    fn pruned(path: &str) -> PrunedDir {
        PrunedDir {
            path: path.into(),
            reason: open_kioku_core::PruneReason::UndeclaredBuildDir,
            tracked_source_files: Some(1),
        }
    }

    /// M3 guard: one `git ls-files` covers every hidden directory and nested `go.mod`, however
    /// many there are, and bucketing tens of thousands of tracked paths stays linear.
    #[test]
    fn one_git_listing_covers_every_directory_and_stays_linear() {
        let dirs = (0..300)
            .map(|index| pruned(&format!("packages/p{index:04}/dist")))
            .chain([pruned("vendor/big")])
            .collect::<Vec<_>>();
        let refs = dirs.iter().collect::<Vec<_>>();
        let mut output = Vec::new();
        for index in 0..300 {
            output.extend_from_slice(
                format!("packages/p{index:04}/dist/ledger_entry.js\0").as_bytes(),
            );
        }
        for index in 0..40_000 {
            output.extend_from_slice(
                format!("vendor/big/pkg{}/module_{index:06}_x.py\0", index / 1000).as_bytes(),
            );
        }
        output.extend_from_slice(
            b"vendor/big/settle_notes.md\0vendor/big/plan.py\0packages/p0001/go.mod\0app/x.py\0",
        );
        // A stand-in for Git: the tracked paths under any pathspec, by prefix.
        let mut calls = Vec::new();
        let mut lister = |_: &Path, pathspecs: &[String]| {
            calls.push(pathspecs.to_vec());
            let specs = pathspecs.iter().map(String::as_str).collect::<HashSet<_>>();
            let mut listed = Vec::new();
            for path in output
                .split(|byte| *byte == 0)
                .filter(|path| !path.is_empty())
            {
                let text = std::str::from_utf8(path).unwrap();
                let matched = specs.is_empty()
                    || specs.contains(text)
                    || text
                        .match_indices('/')
                        .any(|(at, _)| specs.contains(&text[..=at]));
                if matched {
                    listed.extend_from_slice(path);
                    listed.push(0);
                }
            }
            Some(listed)
        };
        let started = std::time::Instant::now();
        let root = PathBuf::from("/nonexistent");
        let mut repo = RepositoryPaths::new(Some(&root), &refs, &mut lister);
        let listing = repo.listing().expect("listing");
        assert_eq!(listing.stems["vendor/big"].len(), 40_000);
        assert!(listing.stems["vendor/big"].contains("module_000123_x"));
        assert!(!listing.stems["vendor/big"].contains("settle_notes"));
        assert!(listing.stems["packages/p0007/dist"].contains("ledger_entry"));
        assert!(listing.go_mods.contains("packages/p0001/go.mod"));
        repo.listing();
        repo.go_import_prefix("packages/p0001/dist");
        repo.go_import_prefix("packages/p0002/dist");
        let elapsed = started.elapsed();
        drop(repo);
        assert_eq!(calls.len(), 1, "one git ls-files for every directory");
        let pathspecs = &calls[0];
        assert!(pathspecs.contains(&"vendor/big/".to_owned()));
        assert!(pathspecs.contains(&"packages/p0299/dist/".to_owned()));
        assert!(pathspecs.contains(&"packages/p0001/go.mod".to_owned()));
        assert!(pathspecs.contains(&"packages/go.mod".to_owned()));
        // Linear work takes well under a second even unoptimised; the quadratic scan this
        // replaced took tens of seconds on the same 40,000 paths.
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "{elapsed:?} to bucket 40,300 paths"
        );
    }

    /// The runner gets literal pathspecs from the real repository: a directory named with
    /// pattern characters matches itself and nothing else.
    #[test]
    fn git_ls_files_reads_pathspecs_literally() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for path in ["a/[x]/settle_queue.py", "a/x/other_name.py"] {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "X = 1\n").unwrap();
        }
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(root)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "--quiet"]);
        git(&["add", "-A"]);
        let listed = git_ls_files(root, &["a/[x]/".to_owned()]).expect("git ls-files");
        assert_eq!(listed, b"a/[x]/settle_queue.py\0");
    }
}
