//! What a C# file writes about the names it uses, beyond its symbols, calls and bindings: read by
//! the parser for the C# name lookup and its `using` directives (#681).
//!
//! A C# `using` names a namespace, never a file: `using Acme.Ledger;` makes every type of that
//! namespace nameable, wherever the repository declares it, and only within the block that holds
//! the directive. A `global using` holds for every file of the project. These facts keep what the
//! lookup needs and the shared facts do not: where each directive stands and whether a build
//! configuration decides it, the type names a file writes outside its bindings and base lists,
//! the declarations that may stand in for a type name, and what syntax errors may hide.

use crate::{ScopeId, SymbolId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The C# name facts of one file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CSharpFileFacts {
    /// The file's `using` directives, `global using` included, in source order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub usings: Vec<CSharpUsing>,
    /// The type names the file writes outside its `using` directives, once per scope, spelling
    /// and context, at the first line each is written on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uses: Vec<CSharpNameUse>,
    /// Every type parameter name the file declares. A type name spelled like one of them may be
    /// that parameter.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_parameters: Vec<String>,
    /// Every local, parameter, pattern, range and loop variable name the file declares, and
    /// every field. A member-access receiver spelled like one of them may be that variable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variables: Vec<String>,
    /// The type declarations written inside an `#if`, `#elif` or `#else` region: a build
    /// configuration decides whether they are compiled.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditional_types: Vec<SymbolId>,
    /// The assemblies an `[assembly: InternalsVisibleTo("Name")]` attribute of the file names,
    /// without a public key: they may name the project's `internal` types.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub internals_visible_to: Vec<String>,
    /// The assemblies such an attribute written inside an `#if`, `#elif` or `#else` region
    /// names: a build configuration decides whether they are friends.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditional_internals_visible_to: Vec<String>,
    /// Each simple type name the file writes where a type can stand, by its last segment
    /// (`Entry` of `Acme.Ledger.Entry<int>`), with the number of type arguments it is written
    /// with, once each: C# looks a name up only among the types declaring that many type
    /// parameters.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub arities: Vec<CSharpWrittenArity>,
    /// An error node stands where a `using` directive may (in the compilation unit or a
    /// namespace body, before its first declaration): a directive of the file may be missing,
    /// so no lookup in the file proves anything.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden_directives: bool,
    /// A file-scoped namespace declaration of the file stands in an `#if`, `#elif` or `#else`
    /// region: the parser reads what follows the region outside the namespace, so neither the
    /// namespace a name is written in nor the one a type is declared in is certain.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub conditional_namespace: bool,
}

/// A simple type name a file writes, and how many type arguments it is written with.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
pub struct CSharpWrittenArity {
    pub name: String,
    pub arity: u32,
}

/// What a `using` directive brings into scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CSharpUsingKind {
    /// `using Acme.Ledger;`: the types of a namespace.
    Namespace,
    /// `using static Acme.Ledger.Rules;`: the static members and nested types of a type.
    Static,
    /// `using Rules = Acme.Ledger.Rules;`: one name for a namespace or a type.
    Alias,
}

/// One `using` directive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CSharpUsing {
    /// The scope that holds the directive: the file's, or a namespace block's. A directive in a
    /// namespace block applies inside that block only, after the namespace's own types.
    pub scope_id: ScopeId,
    /// The namespace of that block, dotted (`Acme.Web`); empty for the compilation unit.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub namespace: String,
    pub kind: CSharpUsingKind,
    /// The dotted name the directive names, without `global::`, an extern alias or generic
    /// arguments: `Acme.Ledger`, `System.Collections.Generic.List`.
    pub target: String,
    /// The number of type arguments the target's last segment is written with: 1 for
    /// `using Entries = Acme.Ledger.Entry<int>;`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub arity: u32,
    /// The name an alias directive declares.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    /// `global using`: a directive of every file of the project, at the compilation unit.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub global: bool,
    /// The name is written from `global::`, so it is read from the global namespace.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rooted: bool,
    /// The extern alias the name starts from (`Legacy::Acme.Old`): an assembly the project
    /// references under that alias, not a namespace of the repository's own types.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extern_alias: Option<String>,
    pub line: u32,
    /// Written inside an `#if`, `#elif` or `#else` region: a build configuration decides
    /// whether it is compiled.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub conditional: bool,
}

/// Where a type name is written, which decides what else its spelling may name.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum CSharpNameContext {
    /// Where only a namespace or a type can stand: a declared, parameter, return, base, cast,
    /// pattern, `typeof`, `new` or generic argument type, or a constraint.
    Type,
    /// An attribute's name, which names the type `Name` or `NameAttribute`.
    Attribute,
    /// The receiver of a member access (`Rules.Apply()`), which a variable or an inherited
    /// member of the same name takes before any type.
    Receiver,
}

/// One type name a file writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CSharpNameUse {
    /// The scope the name is looked up from: where it is written, or for a base list the scope
    /// around the type declaring it.
    pub scope_id: ScopeId,
    /// The first segment as written: `Rules` of `Rules`, `Rules.Kind` or `Rules<T>.Kind`.
    pub name: String,
    /// The segment after the first, when there is one: what an alias of a namespace names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    /// The number of type arguments the first segment is written with: 1 for `Entry<int>`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub arity: u32,
    pub context: CSharpNameContext,
    pub line: u32,
    /// Written inside an `#if`, `#elif` or `#else` region: a build configuration decides
    /// whether it is compiled.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub conditional: bool,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}
