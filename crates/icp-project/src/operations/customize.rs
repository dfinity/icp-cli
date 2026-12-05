use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::ops::Deref;

use camino::Utf8Component;
use candid::types::Label;
use candid::types::value::VariantValue;
use candid::types::{Type, TypeEnv, TypeInner};
use candid::{IDLArgs, IDLValue};
use candid_parser::{parse_idl_args, utils::CandidSource};
use serde::de::{self, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use snafu::{ResultExt, Snafu};

use crate::CanisterArgs;
use crate::canister::Settings;
use crate::files::{FileSystem, FsError};
use crate::manifest::ArgsFormat;
use crate::prelude::*;

pub const CUSTOMIZE_FILE: &str = "icp_customize.yaml";

#[derive(Debug, Deserialize)]
#[serde(try_from = "CustomizeManifestRepr")]
pub struct CustomizeManifest {
    pub(crate) variables: Vec<CustomizeVariable>,
}

/// The manifest as the file spells it. What [`TryFrom`] checks over it is what
/// needs the whole file in hand: a name is unique only against the other
/// variables, and a destination is written by at most one of them.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CustomizeManifestRepr {
    variables: Vec<CustomizeVariable>,
}

impl TryFrom<CustomizeManifestRepr> for CustomizeManifest {
    type Error = ParseCustomizeManifestError;

    fn try_from(repr: CustomizeManifestRepr) -> Result<Self, Self::Error> {
        {
            let mut names: HashSet<&str> = HashSet::new();
            for variable in &repr.variables {
                if !names.insert(variable.name.as_str()) {
                    return DuplicateNameSnafu {
                        name: &variable.name,
                    }
                    .fail();
                }
            }
            check_destinations_are_unique(&repr.variables)?;
        }
        Ok(Self {
            variables: repr.variables,
        })
    }
}

/// How two targets are compared for addressing the same place.
///
/// Field paths are compared by what they address rather than by how they are
/// spelled, so `.supply` and `0.supply` are recognised as the one destination
/// they are.
#[derive(Clone, PartialEq, Eq, Hash)]
enum DestinationKey {
    InitArgField {
        arg_index: usize,
        fields: Vec<String>,
    },
    EnvVar {
        name: String,
    },
}

/// Reject a place two variables would both write, where whichever was asked
/// last would silently win. One variable fans out across the workspace, so this
/// is easy to do by accident between two of them that look unrelated.
fn check_destinations_are_unique(
    variables: &[CustomizeVariable],
) -> Result<(), ParseCustomizeManifestError> {
    let mut seen: HashMap<(String, DestinationKey), &str> = HashMap::new();
    for variable in variables {
        for target in &variable.targets {
            let key = match &target.destination {
                Destination::EnvVar { name } => DestinationKey::EnvVar { name: name.clone() },
                Destination::InitArgField { field_path } => DestinationKey::InitArgField {
                    arg_index: field_path.arg_index,
                    fields: field_path.fields.clone(),
                },
            };
            for reference in target.canister.iter() {
                let canister = reference.store_key();
                let Some(first) = seen.insert((canister.clone(), key.clone()), &variable.name)
                else {
                    continue;
                };
                let destination = target.destination.describe();
                return match first == variable.name {
                    true => RepeatedDestinationSnafu {
                        name: &variable.name,
                        canister,
                        destination,
                    }
                    .fail(),
                    false => DuplicateDestinationSnafu {
                        canister,
                        destination,
                        first,
                        second: &variable.name,
                    }
                    .fail(),
                };
            }
        }
    }
    Ok(())
}

/// One user-configurable value: what to ask about, what type the answer is, and
/// every place across the workspace it is written to.
#[derive(Debug, Deserialize)]
#[serde(try_from = "CustomizeVariableRepr")]
pub(crate) struct CustomizeVariable {
    /// Unique within the file. Labels the variable's prompt and names it in
    /// every message about it; nothing addresses it from outside the file yet.
    pub(crate) name: String,
    pub(crate) description: String,
    /// The Candid type the answer is a value of, shared by every target: the
    /// question is asked once, so there is one type it can be asked at.
    /// Defaults to `text`, which is what a variable written only into
    /// environment variables wants.
    pub(crate) candid_type: String,
    /// Never empty — a variable written nowhere would prompt for nothing.
    pub(crate) targets: Vec<CustomizeTarget>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CustomizeVariableRepr {
    name: String,
    description: String,
    #[serde(rename = "type", default = "default_candid_type")]
    candid_type: String,
    targets: Vec<CustomizeTarget>,
}

fn default_candid_type() -> String {
    "text".to_string()
}

impl TryFrom<CustomizeVariableRepr> for CustomizeVariable {
    type Error = ParseCustomizeVariableError;

    fn try_from(repr: CustomizeVariableRepr) -> Result<Self, Self::Error> {
        let CustomizeVariableRepr {
            name,
            description,
            candid_type,
            targets,
        } = repr;
        if name.is_empty() {
            return Err(ParseCustomizeVariableError::EmptyName);
        }
        if targets.is_empty() {
            return EmptyTargetsSnafu { name }.fail();
        }
        Ok(Self {
            name,
            description,
            candid_type,
            targets,
        })
    }
}

/// One place a variable's answer is written: which canisters, and what in them.
#[derive(Debug, Deserialize)]
#[serde(try_from = "CustomizeTargetRepr")]
pub(crate) struct CustomizeTarget {
    pub(crate) canister: CanisterRefs,
    pub(crate) destination: Destination,
}

/// What a target writes. Each addresses one or the other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Destination {
    /// A field of the init args the canister is installed with, already parsed:
    /// a path that does not parse is a malformed file, not a question that can
    /// be asked and then fail. The type it is asked at is the variable's, shared
    /// with that variable's other targets.
    InitArgField { field_path: FieldPath },
    /// One of the canister's environment variables. The variable need not be
    /// among the canister's manifest settings — the answer is laid over them
    /// either way.
    EnvVar { name: String },
}

impl Destination {
    /// How the place is named in messages about it.
    fn describe(&self) -> String {
        match self {
            Self::InitArgField { field_path } => format!("field path {:?}", field_path.text),
            Self::EnvVar { name } => format!("environment variable {name:?}"),
        }
    }
}

/// A [`CustomizeTarget`] as the file spells it, with both destinations' fields
/// flat and optional. Written this way rather than as an untagged enum, which
/// rejects a half-written target as "did not match any variant" — saying nothing
/// about which half is missing.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CustomizeTargetRepr {
    canister: CanisterRefs,
    field_path: Option<String>,
    env: Option<String>,
}

impl TryFrom<CustomizeTargetRepr> for CustomizeTarget {
    type Error = ParseCustomizeTargetError;

    fn try_from(repr: CustomizeTargetRepr) -> Result<Self, Self::Error> {
        let CustomizeTargetRepr {
            canister,
            field_path,
            env,
        } = repr;
        let destination = match (field_path, env) {
            (Some(field_path), None) => Destination::InitArgField {
                field_path: parse_field_path(&field_path)?,
            },
            (None, Some(name)) if name.is_empty() => {
                return Err(ParseCustomizeTargetError::EmptyEnvVarName);
            }
            // `env: KEY=value` is the shape of a shell assignment, not of a name.
            (None, Some(name)) if name.contains('=') => {
                return EnvVarNameHasEqualsSnafu { name }.fail();
            }
            (None, Some(name)) => Destination::EnvVar { name },
            (Some(_), Some(_)) => return Err(ParseCustomizeTargetError::MixedDestination),
            (None, None) => return Err(ParseCustomizeTargetError::NoDestination),
        };
        Ok(Self {
            canister,
            destination,
        })
    }
}

/// The canisters one target writes: a single reference, or a list to give every
/// canister in it the same answer at the same place. Never empty — a target
/// writing nothing would be a place the variable does not reach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CanisterRefs(Vec<CanisterRef>);

impl Deref for CanisterRefs {
    type Target = [CanisterRef];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<'de> Deserialize<'de> for CanisterRefs {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Written by hand rather than as an untagged enum, which reports a
        // malformed reference as "did not match any variant" and throws away
        // what `CanisterRef::parse` had to say about it.
        struct OneOrMany;

        impl<'de> Visitor<'de> for OneOrMany {
            type Value = CanisterRefs;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a canister reference, or a list of canister references")
            }

            fn visit_str<E: de::Error>(self, reference: &str) -> Result<Self::Value, E> {
                CanisterRef::parse(reference)
                    .map(|r| CanisterRefs(vec![r]))
                    .map_err(de::Error::custom)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut refs = Vec::with_capacity(seq.size_hint().unwrap_or(1));
                while let Some(reference) = seq.next_element::<CanisterRef>()? {
                    refs.push(reference);
                }
                if refs.is_empty() {
                    return Err(de::Error::custom(
                        "`canister` is an empty list; name at least one canister",
                    ));
                }
                Ok(CanisterRefs(refs))
            }
        }

        deserializer.deserialize_any(OneOrMany)
    }
}

/// The canister an option customizes: its local name, optionally preceded by the
/// workspace-relative path of the project that declares it — `backend` for a
/// canister of the root project, `services/open-crm:backend` for one belonging to
/// a vendored dependency. This is the store key the rest of the CLI addresses that
/// canister by, so [`Self::store_key`] round-trips into `icp deploy`'s naming.
///
/// A workspace has one customizations file, at its root; the prefix is how that
/// file reaches into a member project.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
#[serde(try_from = "String")]
pub(crate) struct CanisterRef {
    /// Owning project's directory relative to the workspace root, forward-slash
    /// separated with no `.` segments. Empty for the root project itself.
    project: String,
    local: String,
}

impl CanisterRef {
    /// Split a reference at its last `:`, the same way consolidation splits a
    /// store key — a canister's local name never contains one, while a project
    /// path can (a Windows drive prefix, which normalization then rejects).
    fn parse(reference: &str) -> Result<Self, ParseCanisterRefError> {
        if reference.is_empty() {
            return Err(ParseCanisterRefError::EmptyReference);
        }
        let (project, local) = match reference.rsplit_once(':') {
            Some((project, local)) => (normalize_project_path(project, reference)?, local),
            None => (String::new(), reference),
        };
        if local.is_empty() {
            return EmptyCanisterNameSnafu { reference }.fail();
        }
        Ok(Self {
            project,
            local: local.to_owned(),
        })
    }

    /// The consolidated name of this canister in the workspace: a root project's
    /// canisters keep their bare local names, a member's are prefixed.
    pub(crate) fn store_key(&self) -> String {
        match self.project.is_empty() {
            true => self.local.clone(),
            false => format!("{}:{}", self.project, self.local),
        }
    }
}

impl fmt::Display for CanisterRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.store_key())
    }
}

impl TryFrom<String> for CanisterRef {
    type Error = ParseCanisterRefError;

    fn try_from(reference: String) -> Result<Self, Self::Error> {
        Self::parse(&reference)
    }
}

/// Restate a hand-written project path in the spelling store-key prefixes use, so
/// `./services/open-crm` and `services/open-crm/` address the same member as
/// `services/open-crm`. `..` survives: a dependency can be declared through a
/// path that leaves the workspace root.
fn normalize_project_path(project: &str, reference: &str) -> Result<String, ParseCanisterRefError> {
    let slashed = project.replace('\\', "/");
    let mut segments: Vec<&str> = Vec::new();
    for component in Path::new(&slashed).components() {
        match component {
            Utf8Component::CurDir => {}
            Utf8Component::ParentDir => segments.push(".."),
            Utf8Component::Normal(segment) => segments.push(segment),
            Utf8Component::Prefix(_) | Utf8Component::RootDir => {
                return AbsoluteProjectPathSnafu { project, reference }.fail();
            }
        }
    }
    Ok(segments.join("/"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FieldPath {
    pub(crate) arg_index: usize,
    pub(crate) fields: Vec<String>,
    /// The path as the manifest spells it, for messages about where a value
    /// could not be applied.
    pub(crate) text: String,
}

/// Reading the customizations file. The file comes through the
/// [`FileSystem`] seam, whose error is carried whole, so each variant names
/// the path itself.
#[derive(Debug, Snafu)]
pub enum LoadCustomizeManifestError {
    #[snafu(display("failed to read '{path}'"))]
    Read { path: PathBuf, source: FsError },

    #[snafu(display("failed to parse '{path}'"))]
    Parse {
        path: PathBuf,
        source: serde_yaml::Error,
    },
}

#[derive(Debug, Snafu)]
pub(crate) enum ParseCustomizeManifestError {
    #[snafu(display("two variables are both named {name:?}; each name is unique in the file"))]
    DuplicateName { name: String },

    #[snafu(display(
        "{destination} of canister {canister:?} is set by variable {first:?} and again by \
         variable {second:?}; whichever was asked last would be the one that took effect"
    ))]
    DuplicateDestination {
        canister: String,
        destination: String,
        first: String,
        second: String,
    },

    #[snafu(display("variable {name:?} sets {destination} of canister {canister:?} twice"))]
    RepeatedDestination {
        name: String,
        canister: String,
        destination: String,
    },
}

#[derive(Debug, Snafu)]
pub(crate) enum ParseCustomizeVariableError {
    #[snafu(display("variable has an empty `name`; each one is named uniquely in the file"))]
    EmptyName,

    #[snafu(display(
        "variable {name:?} has an empty `targets`; a variable is written somewhere, or \
         there is nothing to ask for"
    ))]
    EmptyTargets { name: String },
}

#[derive(Debug, Snafu)]
pub(crate) enum ParseCustomizeTargetError {
    // Reported as the path error itself: its message already says which path it
    // is and what is wrong with it, and serde adds where in the file it sits.
    #[snafu(transparent)]
    FieldPath { source: ParseFieldPathError },

    #[snafu(display(
        "a target writes an init argument field or an environment variable, not both — \
         give it either `field_path` or `env`"
    ))]
    MixedDestination,

    #[snafu(display(
        "target writes nothing — give it `field_path` to set a field of the canister's init \
         args, or `env` to set one of its environment variables"
    ))]
    NoDestination,

    #[snafu(display("`env` names no environment variable"))]
    EmptyEnvVarName,

    #[snafu(display(
        "environment variable name {name:?} contains '='; `env` takes the name alone, \
         and the value is what the variable prompts for"
    ))]
    EnvVarNameHasEquals { name: String },
}

#[derive(Debug, Snafu)]
pub(crate) enum ParseCanisterRefError {
    #[snafu(display("canister reference is empty"))]
    EmptyReference,

    #[snafu(display(
        "canister reference {reference:?} names no canister after its ':' — \
         write the project path first, like \"services/open-crm:backend\""
    ))]
    EmptyCanisterName { reference: String },

    #[snafu(display(
        "project path {project:?} in canister reference {reference:?} is absolute; \
         it must be relative to the workspace root, like \"services/open-crm:backend\""
    ))]
    AbsoluteProjectPath { project: String, reference: String },
}

#[derive(Debug, Snafu)]
#[snafu(display(
    "canister {reference:?} in {path} is not part of this workspace. \
     Its canisters are: {known}"
))]
pub struct UnknownCanisterError {
    reference: String,
    known: String,
    path: PathBuf,
}

#[derive(Debug, Snafu)]
pub enum ParseFieldPathError {
    #[snafu(display("field path is empty"))]
    Empty,
    #[snafu(display(
        "field path {path_str:?} must start with an arg index — \
         try \".{path_str}\" (shorthand for arg 0) or \"<n>.{path_str}\""
    ))]
    InvalidIndex { path_str: String },
    /// `0.` or `.a..b`: a `.` with no field name after it. Caught here rather
    /// than left to substitution, which would report it as a record having no
    /// field named "".
    #[snafu(display("field path {path_str:?} has a '.' with no field name after it"))]
    EmptySegment { path_str: String },
}

#[derive(Debug, Snafu)]
#[snafu(display("failed to parse Candid type {type_str:?}"))]
pub struct ParseCandidTypeError {
    #[snafu(source(from(candid_parser::Error, Box::new)))]
    source: Box<candid_parser::Error>,
    type_str: String,
}

#[derive(Debug, Snafu)]
pub enum SubstituteError {
    #[snafu(display("arg index {index} out of bounds (init args has {len} args) in {path}"))]
    ArgIndexOutOfBounds {
        index: usize,
        len: usize,
        path: PathBuf,
    },
    #[snafu(display("field {field:?} not found in record in {path}"))]
    FieldNotFound { field: String, path: PathBuf },
    #[snafu(display("cannot traverse {kind} to reach field {field:?} in {path}"))]
    NotTraversable {
        kind: &'static str,
        field: String,
        path: PathBuf,
    },
}

/// Everything about the file that is wrong on its own terms, found without
/// knowing what is being deployed.
///
/// What a file says about canisters that do not exist is
/// [`UnknownCanisterError`]'s; what cannot be deserialized at all never becomes
/// a [`CustomizeManifest`] in the first place.
#[derive(Debug, Snafu)]
pub enum ValidateCustomizationsError {
    #[snafu(display("invalid `type` for variable {variable:?} in {path}"))]
    CandidType {
        source: ParseCandidTypeError,
        variable: String,
        path: PathBuf,
    },

    #[snafu(display(
        "variable {variable:?} writes an environment variable, whose value is text, but its \
         type {type_str:?} has no spelling as text (referenced from {path})"
    ))]
    EnvVarType {
        variable: String,
        type_str: String,
        path: PathBuf,
    },
}

/// Everything that can stop the questions from being settled on, before any of
/// them is asked.
#[derive(Debug, Snafu)]
pub enum PlanCustomizationsError {
    // Everything about the file alone, which `plan_customizations` checks over
    // the whole of it before settling on any question — including the variables
    // this deploy has no canister for, since a malformed file is malformed
    // whoever is deploying.
    #[snafu(transparent)]
    Validate { source: ValidateCustomizationsError },
    #[snafu(display("failed to parse init_args for canister {canister:?} in {path}"))]
    ParseInitArgs {
        #[snafu(source(from(candid_parser::Error, Box::new)))]
        source: Box<candid_parser::Error>,
        canister: String,
        path: PathBuf,
    },
    #[snafu(display(
        "init args for canister {canister:?} use a non-Candid format \
         and cannot be field-customized (referenced from {path})"
    ))]
    UnsupportedInitArgsFormat { canister: String, path: PathBuf },
}

/// Everything that can stop the answers from being collected once the questions
/// are settled.
#[derive(Debug, Snafu)]
pub enum ResolveCustomizationsError {
    // Which places the question was for is what locates it in the file, and a
    // variable can be written to several.
    #[snafu(display(
        "interactive prompt failed for variable {variable:?}, which sets {targets} (from {path})"
    ))]
    Prompt {
        #[snafu(source(from(candid_parser::Error, Box::new)))]
        source: Box<candid_parser::Error>,
        variable: String,
        targets: String,
        path: PathBuf,
    },
    // One variable writes several places, so which canister rejected the value
    // is not implied by the variable alone.
    #[snafu(display(
        "cannot apply variable {variable:?} to field path {field_path:?} of canister {canister:?}"
    ))]
    Substitute {
        // Boxed to keep the error small: a variable, a canister and a field path
        // sit alongside it, and every operation returning this pays for its size.
        #[snafu(source(from(SubstituteError, Box::new)))]
        source: Box<SubstituteError>,
        variable: String,
        canister: String,
        field_path: String,
    },
}

/// The project's customizations file, or `None` where it declares none.
///
/// Read through the [`FileSystem`] seam rather than off this machine's disk:
/// the same project can be described by something that is not a filesystem at
/// all, and that seam is how the rest of the project model reads its files.
pub async fn load_customize_manifest(
    files: &dyn FileSystem,
    project_dir: &Path,
) -> Result<Option<CustomizeManifest>, LoadCustomizeManifestError> {
    let path = project_dir.join(CUSTOMIZE_FILE);
    if !files.exists(&path).await {
        return Ok(None);
    }
    let bytes = files.read(&path).await.context(ReadSnafu { path: &path })?;
    let manifest =
        serde_yaml::from_slice::<CustomizeManifest>(&bytes).context(ParseSnafu { path: &path })?;
    Ok(Some(manifest))
}

/// Check every target against the canisters the workspace actually declares.
///
/// Without this, a misspelled project path is indistinguishable from a canister
/// that simply isn't part of the current deploy, and
/// [`plan_customizations`] would skip it with a warning — leaving the canister
/// to be installed with unintended init args.
pub fn validate_canister_refs(
    manifest: &CustomizeManifest,
    workspace_canisters: &[&str],
    customize_path: &Path,
) -> Result<(), UnknownCanisterError> {
    let known: BTreeSet<&str> = workspace_canisters.iter().copied().collect();
    let references = manifest
        .variables
        .iter()
        .flat_map(|variable| &variable.targets)
        .flat_map(|target| target.canister.iter());
    for reference in references {
        let store_key = reference.store_key();
        if !known.contains(store_key.as_str()) {
            return UnknownCanisterSnafu {
                reference: store_key,
                known: known.iter().copied().collect::<Vec<_>>().join(", "),
                path: customize_path,
            }
            .fail();
        }
    }
    Ok(())
}

/// Everything about the file that can be checked without knowing what is being
/// deployed: that every variable's `type` is a Candid type, and that one written
/// into an environment variable has a spelling as text.
///
/// The rest of the file's own validity is settled before this: the YAML shape, a
/// target naming one destination rather than two, a field path that parses, a
/// name unique in the file and a destination written by only one variable are
/// all checked as the file is deserialized, so a [`CustomizeManifest`] that
/// exists has already passed them.
///
/// Separate from [`plan_customizations`] because `icp project bundle` has no
/// deploy to plan: it archives the file for someone else to answer later, and
/// has to reject what that person could not be asked.
pub fn validate_customizations(
    manifest: &CustomizeManifest,
    customize_path: &Path,
) -> Result<(), ValidateCustomizationsError> {
    for variable in &manifest.variables {
        variable_type(variable, customize_path)?;
    }
    Ok(())
}

/// The Candid type one variable is asked at, checked against where its answer
/// goes.
fn variable_type(
    variable: &CustomizeVariable,
    customize_path: &Path,
) -> Result<(TypeEnv, Type), ValidateCustomizationsError> {
    let (type_env, ty) =
        parse_contextfree_candid_type_string(&variable.candid_type).context(CandidTypeSnafu {
            variable: &variable.name,
            path: customize_path,
        })?;

    let writes_env_var = variable
        .targets
        .iter()
        .any(|target| matches!(target.destination, Destination::EnvVar { .. }));
    if writes_env_var && !is_env_renderable(&type_env, &ty) {
        return EnvVarTypeSnafu {
            variable: &variable.name,
            type_str: &variable.candid_type,
            path: customize_path,
        }
        .fail();
    }

    Ok((type_env, ty))
}

/// Warn about a customizations file belonging to a member project, whose
/// variables are not read.
///
/// A workspace collects its prompts once, in the root's file, where a
/// `<project path>:` prefix reaches a member's canisters. A member's own file is
/// still legitimate — it is what that project uses when deployed on its own — so
/// finding one is not an error, but its variables are silently inert here, which
/// would install the canister with unintended init args.
///
/// Members are read off the store keys of `workspace_canisters`, whose prefix is
/// the owning project's workspace-relative directory.
pub async fn warn_unread_member_customize_files(
    files: &dyn FileSystem,
    root_dir: &Path,
    workspace_canisters: &[&str],
) {
    let members: BTreeSet<&str> = workspace_canisters
        .iter()
        .filter_map(|name| name.rsplit_once(':'))
        .map(|(project, _)| project)
        .filter(|project| !project.is_empty())
        .collect();

    for member in members {
        let path = root_dir.join(member).join(CUSTOMIZE_FILE);
        if files.is_file(&path).await {
            tracing::warn!(
                "Ignoring '{path}': a workspace declares its customizations once, in \
                 '{CUSTOMIZE_FILE}' at its root. To prompt for these, copy the variables there \
                 and prefix each target's `canister` with '{member}:'."
            );
        }
    }
}

fn parse_field_path(s: &str) -> Result<FieldPath, ParseFieldPathError> {
    if s.is_empty() {
        return Err(ParseFieldPathError::Empty);
    }
    let index = |text: &str| {
        text.parse::<usize>()
            .map_err(|_| ParseFieldPathError::InvalidIndex {
                path_str: s.to_string(),
            })
    };
    // Every `.` introduces a field name, so what follows the last one is a
    // name too — an empty one where the path ends in `.`, which the check
    // below rejects rather than leaving substitution to report a record as
    // having no field named "".
    let split = |rest: &str| -> Vec<String> { rest.split('.').map(str::to_string).collect() };

    // `.supply` is shorthand for `0.supply`, and a bare `.` for the whole of
    // arg 0 — the one spelling with no field names after the dot at all.
    let (arg_index, fields) = match s.strip_prefix('.') {
        Some("") => (0, Vec::new()),
        Some(rest) => (0, split(rest)),
        None => match s.split_once('.') {
            None => (index(s)?, Vec::new()),
            Some((first, rest)) => (index(first)?, split(rest)),
        },
    };
    if fields.iter().any(String::is_empty) {
        return EmptySegmentSnafu {
            path_str: s.to_string(),
        }
        .fail();
    }
    Ok(FieldPath {
        arg_index,
        fields,
        text: s.to_string(),
    })
}

fn parse_contextfree_candid_type_string(
    type_str: &str,
) -> Result<(TypeEnv, candid::types::Type), ParseCandidTypeError> {
    let source = format!("type T = {}; service : {{}}", type_str);
    let (env, _) = CandidSource::Text(&source)
        .load()
        .context(ParseCandidTypeSnafu {
            type_str: type_str.to_string(),
        })?;
    let ty = env
        .find_type("T")
        .expect("T was just defined in the synthetic source")
        .clone();
    Ok((env, ty))
}

fn idl_value_kind(v: &IDLValue) -> &'static str {
    match v {
        IDLValue::Bool(_) => "bool",
        IDLValue::Null => "null",
        IDLValue::Text(_) => "text",
        IDLValue::Number(_) => "number",
        IDLValue::Float64(_) => "float64",
        IDLValue::Float32(_) => "float32",
        IDLValue::Opt(_) => "opt",
        IDLValue::Vec(_) => "vec",
        IDLValue::Record(_) => "record",
        IDLValue::Variant(_) => "variant",
        IDLValue::Principal(_) => "principal",
        IDLValue::Service(_) => "service",
        IDLValue::Func(_, _) => "func",
        IDLValue::None => "none",
        IDLValue::Int(_) => "int",
        IDLValue::Nat(_) => "nat",
        IDLValue::Int8(_) | IDLValue::Int16(_) | IDLValue::Int32(_) | IDLValue::Int64(_) => "int_N",
        IDLValue::Nat8(_) | IDLValue::Nat16(_) | IDLValue::Nat32(_) | IDLValue::Nat64(_) => "nat_N",
        IDLValue::Reserved => "reserved",
        IDLValue::Blob(_) => "blob",
    }
}

/// The field id one segment of a field path addresses.
///
/// Digits name a field by its id rather than by a hashed name: that is how a
/// tuple's elements are addressed — `record { nat; text }` has fields `0` and
/// `1` — and how a record written as `record { 0 = ... }` names its own. It is
/// Candid's spelling too, where an unquoted number is an id and a quoted one a
/// name, so `.0` here reaches the same field `0` does there. A path has no
/// quoting of its own, so a field genuinely *named* "0" cannot be addressed;
/// nothing is known to write one.
fn segment_id(segment: &str) -> u32 {
    match segment.parse::<u32>() {
        Ok(id) => id,
        Err(_) => Label::Named(segment.to_owned()).get_id(),
    }
}

fn substitute_value(
    value: &mut IDLValue,
    fields: &[String],
    replacement: IDLValue,
    path: &Path,
) -> Result<(), SubstituteError> {
    if fields.is_empty() {
        *value = replacement;
        return Ok(());
    }
    match value {
        IDLValue::Variant(VariantValue(inner_field, _)) => {
            // Pass through the variant without consuming a path segment.
            // The variant selection is already made in the existing init args.
            substitute_value(&mut inner_field.val, fields, replacement, path)
        }
        IDLValue::Opt(inner) => {
            // Likewise for an optional: the existing init args already decided
            // the value is present, so the path reaches straight into it. An
            // absent one is not an `Opt` at all and falls through as an error —
            // there is no payload to place a field in.
            substitute_value(inner, fields, replacement, path)
        }
        IDLValue::Record(record_fields) => {
            let field_name = &fields[0];
            let target_id = segment_id(field_name);
            match record_fields
                .iter_mut()
                .find(|f| f.id.get_id() == target_id)
            {
                Some(f) => substitute_value(&mut f.val, &fields[1..], replacement, path),
                None => Err(SubstituteError::FieldNotFound {
                    field: field_name.clone(),
                    path: path.to_path_buf(),
                }),
            }
        }
        other => Err(SubstituteError::NotTraversable {
            kind: idl_value_kind(other),
            field: fields[0].clone(),
            path: path.to_path_buf(),
        }),
    }
}

fn substitute_field(
    args: &mut IDLArgs,
    path: &FieldPath,
    replacement: IDLValue,
    customize_path: &Path,
) -> Result<(), SubstituteError> {
    if path.arg_index >= args.args.len() {
        return Err(SubstituteError::ArgIndexOutOfBounds {
            index: path.arg_index,
            len: args.args.len(),
            path: customize_path.to_path_buf(),
        });
    }
    substitute_value(
        &mut args.args[path.arg_index],
        &path.fields,
        replacement,
        customize_path,
    )
}

/// Renumber every variant in an answer to the only index an untyped encoding
/// can carry.
///
/// A prompt knows the type it is asking at, so the value it comes back with
/// numbers the chosen case by its position in that type — `b` of
/// `variant { a; b }` is case 1. The args are encoded untyped, though, from the
/// values alone, and a value on its own describes a variant of exactly the one
/// case it holds, where the only valid index is 0. Left as it came, case 1 is
/// written against a one-case type and the canister cannot decode it at all —
/// after every question has already been answered.
///
/// Zeroing it loses nothing: the encoding then says `variant { b }`, which is a
/// subtype of the `variant { a; b }` the canister declares and decodes as the
/// same value. Candid's own deserializer numbers variants this way for exactly
/// this reason.
fn renumber_variants(value: &mut IDLValue) {
    match value {
        IDLValue::Variant(variant) => {
            variant.1 = 0;
            renumber_variants(&mut variant.0.val);
        }
        IDLValue::Opt(inner) => renumber_variants(inner),
        IDLValue::Vec(values) => values.iter_mut().for_each(renumber_variants),
        IDLValue::Record(fields) => fields
            .iter_mut()
            .for_each(|f| renumber_variants(&mut f.val)),
        _ => {}
    }
}

/// Whether a value of this type can be written into an environment variable,
/// whose value is a string.
///
/// The scalars have one unambiguous spelling as text and go in as it — a `nat`
/// as its digits, a `principal` as its textual form. A `record`, `variant`,
/// `vec` or `opt` has none: its Candid spelling is a thing no canister is
/// likely to parse back out of an environment variable, so a variable typed
/// that way and written to one is rejected before any question is asked rather
/// than quietly filled with Candid source.
fn is_env_renderable(env: &TypeEnv, ty: &Type) -> bool {
    let Ok(traced) = env.trace_type(ty) else {
        return false;
    };
    matches!(
        traced.as_ref(),
        TypeInner::Bool
            | TypeInner::Text
            | TypeInner::Principal
            | TypeInner::Nat
            | TypeInner::Int
            | TypeInner::Nat8
            | TypeInner::Nat16
            | TypeInner::Nat32
            | TypeInner::Nat64
            | TypeInner::Int8
            | TypeInner::Int16
            | TypeInner::Int32
            | TypeInner::Int64
            | TypeInner::Float32
            | TypeInner::Float64
    )
}

/// An answer as the text an environment variable holds.
///
/// Not [`IDLValue`]'s own `Display`, which spells a value as Candid source:
/// text comes back quoted and escaped, which is not what a canister reading the
/// variable expects to find in it.
///
/// `None` for exactly what [`is_env_renderable`] rejects, which is why nothing
/// that cannot be written ever reaches here.
fn render_env_value(value: &IDLValue) -> Option<String> {
    Some(match value {
        IDLValue::Text(text) => text.clone(),
        IDLValue::Bool(b) => b.to_string(),
        IDLValue::Principal(p) => p.to_text(),
        IDLValue::Nat(n) => n.to_string(),
        IDLValue::Int(i) => i.to_string(),
        IDLValue::Nat8(n) => n.to_string(),
        IDLValue::Nat16(n) => n.to_string(),
        IDLValue::Nat32(n) => n.to_string(),
        IDLValue::Nat64(n) => n.to_string(),
        IDLValue::Int8(n) => n.to_string(),
        IDLValue::Int16(n) => n.to_string(),
        IDLValue::Int32(n) => n.to_string(),
        IDLValue::Int64(n) => n.to_string(),
        IDLValue::Float32(f) => f.to_string(),
        IDLValue::Float64(f) => f.to_string(),
        // An untyped numeric literal, already held as the digits it was written
        // with.
        IDLValue::Number(n) => n.clone(),
        _ => return None,
    })
}

/// A canister's init args from the manifest, as the Candid values the answers
/// are substituted into. A canister with none starts from no args, which only a
/// whole-argument field path (`0`) can then fill.
fn manifest_init_args(
    init_args: &HashMap<String, Option<CanisterArgs>>,
    canister: &str,
    customize_path: &Path,
) -> Result<IDLArgs, PlanCustomizationsError> {
    match init_args.get(canister).and_then(Option::as_ref).cloned() {
        None => Ok(IDLArgs { args: vec![] }),
        Some(CanisterArgs::Text {
            content,
            format: ArgsFormat::Candid,
        }) => parse_idl_args(content.trim()).context(ParseInitArgsSnafu {
            canister,
            path: customize_path,
        }),
        Some(CanisterArgs::Text { .. } | CanisterArgs::Binary(_)) => {
            UnsupportedInitArgsFormatSnafu {
                canister,
                path: customize_path,
            }
            .fail()
        }
    }
}

/// One variable resolved against the deploy: what to ask, and every place in
/// it the answer goes. Everything here is parsed before any prompt runs.
#[derive(Debug)]
pub struct CustomizePrompt {
    /// The variable's name, as the file spells it: what labels the question and
    /// what every message about it names.
    pub name: String,
    /// What the file says to ask for.
    pub description: String,
    /// The Candid type the answer is a value of, and the environment to read it
    /// in. One per variable, however many places the answer is written to — the
    /// question is asked once, so there is one type to ask it at.
    pub type_env: TypeEnv,
    /// See [`type_env`](Self::type_env).
    pub ty: Type,
    /// Every place this deploy writes the answer, one entry per canister — never
    /// empty.
    targets: Vec<PlannedTarget>,
}

impl CustomizePrompt {
    /// Every place this answer goes, for messages about the question as a whole.
    fn describe_targets(&self) -> String {
        self.targets
            .iter()
            .map(PlannedTarget::describe)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// One destination of a prompt, resolved to a single canister of this deploy. A
/// target naming several canisters becomes one of these for each.
#[derive(Debug)]
struct PlannedTarget {
    /// Store key of the canister written to.
    canister: String,
    destination: PlannedDestination,
}

/// A [`Destination`] with everything the file spells as text already parsed.
#[derive(Debug, Clone)]
enum PlannedDestination {
    InitArgField { field_path: FieldPath },
    EnvVar { name: String },
}

impl PlannedTarget {
    /// How this one place is named in messages about the variable.
    fn describe(&self) -> String {
        let destination = match &self.destination {
            PlannedDestination::InitArgField { field_path } => {
                format!("field path {:?}", field_path.text)
            }
            PlannedDestination::EnvVar { name } => format!("environment variable {name:?}"),
        };
        format!("{destination} of canister {:?}", self.canister)
    }
}

/// Where the init args an init-arg target writes into come from.
pub enum InitArgsSource<'a> {
    /// Each canister's `init_args` as the manifest wrote them, keyed by store
    /// key. Answers are substituted into these.
    Manifest(&'a HashMap<String, Option<CanisterArgs>>),
    /// `--args`/`--args-file`, which replace a canister's init args outright
    /// and outrank the file's variables. Every init-arg target is dropped —
    /// its answer would go into args the deploy then discards — while a
    /// variable's environment-variable targets are unaffected, so one written
    /// to both places is still asked about.
    CommandLine,
}

/// The questions one `--customize` run is to ask, and the args their answers
/// are substituted into.
///
/// Nothing here asks anything: [`resolve`](Self::resolve) takes the terminal —
/// or whatever else is answering — as a closure.
#[derive(Debug)]
pub struct CustomizePlan {
    prompts: Vec<CustomizePrompt>,
    /// Each canister's args, accumulated across every variable that names it.
    /// Seeded from the manifest before the first question, so an init_args
    /// format that cannot be customized is caught before the prompts rather
    /// than between them.
    working: Customizations,
    customize_path: PathBuf,
}

impl CustomizePlan {
    /// The questions, in the order the file lists them.
    pub fn prompts(&self) -> &[CustomizePrompt] {
        &self.prompts
    }

    /// Ask every question and substitute the answers, yielding what each
    /// canister is to be customized with.
    ///
    /// `ask` must return a value of the prompt's [`ty`](CustomizePrompt::ty).
    pub fn resolve(
        mut self,
        mut ask: impl FnMut(&CustomizePrompt) -> Result<IDLValue, candid_parser::Error>,
    ) -> Result<Customizations, ResolveCustomizationsError> {
        for prompt in &self.prompts {
            let mut value = ask(prompt).context(PromptSnafu {
                variable: &prompt.name,
                targets: prompt.describe_targets(),
                path: &self.customize_path,
            })?;
            // The answer is about to be substituted into args that are encoded
            // from their values alone. See [`renumber_variants`].
            renumber_variants(&mut value);

            for target in &prompt.targets {
                match &target.destination {
                    PlannedDestination::InitArgField { field_path } => apply_answer(
                        &mut self.working.init_args,
                        &prompt.name,
                        &target.canister,
                        field_path,
                        value.clone(),
                        &self.customize_path,
                    )?,
                    PlannedDestination::EnvVar { name } => {
                        let text = render_env_value(&value).expect(
                            "a variable whose type has no spelling as text is rejected \
                             before any prompt runs",
                        );
                        self.working
                            .env_vars
                            .entry(target.canister.clone())
                            .or_default()
                            .insert(name.clone(), text);
                    }
                }
            }
        }

        Ok(self.working)
    }
}

/// The answers one `--customize` run collected, keyed by canister store key. A
/// canister appears under `init_args` only once a variable has written a field
/// of its init args, and under `env_vars` only once one has written an
/// environment variable of its own — the two are set through different calls and
/// neither implies the other.
#[derive(Debug, Default)]
pub struct Customizations {
    pub init_args: HashMap<String, IDLArgs>,
    pub env_vars: HashMap<String, BTreeMap<String, String>>,
}

impl Customizations {
    /// Lay a canister's answers over the environment variables it would
    /// otherwise deploy with, leaving every environment variable the file says
    /// nothing about as the manifest wrote it.
    pub fn overlay_env_vars(&self, canister: &str, settings: &mut Settings) {
        let Some(answers) = self.env_vars.get(canister) else {
            return;
        };
        settings
            .environment_variables
            .get_or_insert_default()
            .extend(answers.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
}

/// Substitute one answer into one canister's init args.
///
/// `result` holds each canister's args across the whole run, so several
/// variables accumulate onto one canister and one variable's answer reaches all
/// of its canisters. Every init-arg target is present before this is called.
fn apply_answer(
    result: &mut HashMap<String, IDLArgs>,
    variable: &str,
    canister: &str,
    field_path: &FieldPath,
    value: IDLValue,
    customize_path: &Path,
) -> Result<(), ResolveCustomizationsError> {
    let working_args = result
        .get_mut(canister)
        .expect("every init-arg target's args are built before the prompts run");
    substitute_field(working_args, field_path, value, customize_path).context(SubstituteSnafu {
        variable,
        canister,
        field_path: &field_path.text,
    })
}

/// Settle on every question this deploy is to be asked, without asking any of
/// them. Only called once the user has opted in with `--customize`.
///
/// Everything that can be rejected is parsed here, before the first question —
/// an unparseable `type` or an uncustomizable init_args format three variables
/// down must not surface after the user has already typed answers that would
/// then be thrown away.
pub fn plan_customizations(
    manifest: &CustomizeManifest,
    cnames: &[String],
    init_args: InitArgsSource<'_>,
    customize_path: &Path,
) -> Result<CustomizePlan, PlanCustomizationsError> {
    let cname_set: HashSet<&str> = cnames.iter().map(String::as_str).collect();

    let mut prompts: Vec<CustomizePrompt> = Vec::new();
    // A reference that resolves to no canister at all is rejected by
    // `validate_canister_refs`, so what is skipped here is only ever a canister
    // outside the current scope — worth reporting, since a member-scoped deploy
    // drops the rest of the workspace's variables.
    let mut skipped: BTreeSet<String> = BTreeSet::new();
    // Init-arg targets dropped because the command line already fixed the args
    // they would be substituted into. Reported for the same reason: a place the
    // user asked to have written is going unwritten.
    let mut skipped_for_args: BTreeSet<String> = BTreeSet::new();

    for variable in &manifest.variables {
        // Before the scope filtering, and for every variable rather than only
        // the ones this deploy would ask about: what is wrong with the file is
        // wrong whoever is deploying, and saying so only when the right subset
        // is deployed would leave it to be found by someone else.
        let (type_env, ty) = variable_type(variable, customize_path)?;

        let mut planned: Vec<PlannedTarget> = Vec::new();

        for target in &variable.targets {
            // Nothing written into the init args would survive `--args`, which
            // replaces them outright. The variable's other targets are no
            // business of that flag's, so only these are dropped.
            if matches!(target.destination, Destination::InitArgField { .. })
                && matches!(init_args, InitArgsSource::CommandLine)
            {
                skipped_for_args.insert(variable.name.clone());
                continue;
            }

            let mut canisters: Vec<String> = Vec::new();
            for reference in target.canister.iter() {
                let store_key = reference.store_key();
                match cname_set.contains(store_key.as_str()) {
                    true => canisters.push(store_key),
                    false => {
                        skipped.insert(store_key);
                    }
                }
            }
            // No canister here would receive the answer.
            if canisters.is_empty() {
                continue;
            }

            // Nothing left to parse: a field path and an environment variable
            // name are both settled as the file is read, and the type is the
            // variable's.
            let destination = match &target.destination {
                Destination::InitArgField { field_path } => PlannedDestination::InitArgField {
                    field_path: field_path.clone(),
                },
                Destination::EnvVar { name } => PlannedDestination::EnvVar { name: name.clone() },
            };

            planned.extend(canisters.into_iter().map(|canister| PlannedTarget {
                canister,
                destination: destination.clone(),
            }));
        }

        // Nowhere left to write the answer, so do not ask for it.
        if planned.is_empty() {
            continue;
        }

        prompts.push(CustomizePrompt {
            name: variable.name.clone(),
            description: variable.description.clone(),
            type_env,
            ty,
            targets: planned,
        });
    }

    if !skipped.is_empty() {
        let names = skipped
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        tracing::warn!(
            "Customize targets skipped because their canister is not being deployed: {names}"
        );
    }

    if !skipped_for_args.is_empty() {
        let names = skipped_for_args
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        tracing::warn!(
            "Init argument targets skipped because --args or --args-file replaces the init args \
             outright, for customize variable(s): {names}"
        );
    }

    let mut working = Customizations::default();

    // Only the canisters an init-arg target names are entered: an
    // environment-variable target has no use for its canister's init args, and
    // must not be blocked by a format they cannot be customized in.
    if let InitArgsSource::Manifest(init_args) = init_args {
        for target in prompts.iter().flat_map(|p| &p.targets) {
            if !matches!(target.destination, PlannedDestination::InitArgField { .. }) {
                continue;
            }
            if !working.init_args.contains_key(&target.canister) {
                working.init_args.insert(
                    target.canister.clone(),
                    manifest_init_args(init_args, &target.canister, customize_path)?,
                );
            }
        }
    }

    Ok(CustomizePlan {
        prompts,
        working,
        customize_path: customize_path.to_path_buf(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use candid::types::value::{IDLField, VariantValue};
    use std::collections::HashMap as StdHashMap;

    /// A [`FileSystem`] holding one project directory's files in memory, so
    /// the loader can be exercised without a disk — which the core of this
    /// crate has no business reaching for anyway.
    struct MemoryFiles {
        files: StdHashMap<PathBuf, Vec<u8>>,
    }

    impl MemoryFiles {
        fn with(path: &str, contents: &str) -> Self {
            Self {
                files: StdHashMap::from([(PathBuf::from(path), contents.as_bytes().to_vec())]),
            }
        }

        fn empty() -> Self {
            Self {
                files: StdHashMap::new(),
            }
        }
    }

    #[async_trait::async_trait]
    impl FileSystem for MemoryFiles {
        async fn read(&self, path: &Path) -> Result<Vec<u8>, FsError> {
            self.files
                .get(path)
                .cloned()
                .ok_or_else(|| FsError::new(std::io::Error::other(format!("no such file {path}"))))
        }

        async fn read_to_string(&self, path: &Path) -> Result<String, FsError> {
            let bytes = self.read(path).await?;
            String::from_utf8(bytes).map_err(FsError::new)
        }

        async fn write(&self, _path: &Path, _contents: &[u8]) -> Result<(), FsError> {
            unimplemented!("MemoryFiles::write")
        }

        async fn create_dir_all(&self, _path: &Path) -> Result<(), FsError> {
            unimplemented!("MemoryFiles::create_dir_all")
        }

        async fn copy(&self, _from: &Path, _to: &Path) -> Result<(), FsError> {
            unimplemented!("MemoryFiles::copy")
        }

        async fn exists(&self, path: &Path) -> bool {
            self.files.contains_key(path)
        }

        async fn is_file(&self, path: &Path) -> bool {
            self.files.contains_key(path)
        }

        async fn is_dir(&self, _path: &Path) -> bool {
            false
        }

        async fn read_dir(&self, _path: &Path) -> Result<Vec<PathBuf>, FsError> {
            unimplemented!("MemoryFiles::read_dir")
        }

        async fn canonicalize(&self, _path: &Path) -> Option<PathBuf> {
            unimplemented!("MemoryFiles::canonicalize")
        }

        async fn scratch_dir(&self) -> Result<Box<dyn crate::files::Scratch>, FsError> {
            unimplemented!("MemoryFiles::scratch_dir")
        }
    }

    /// The customizations file of a project rooted at `/project`.
    fn project_files(contents: &str) -> MemoryFiles {
        MemoryFiles::with(&format!("/project/{CUSTOMIZE_FILE}"), contents)
    }

    const PROJECT_DIR: &str = "/project";

    /// A field path the file would have had to parse for the manifest to exist
    /// at all, so the tests that build one by hand can take it as read.
    fn field_path_of(text: &str) -> FieldPath {
        parse_field_path(text).expect("field path should parse")
    }

    fn cref(reference: &str) -> CanisterRef {
        CanisterRef::parse(reference).expect("reference should parse")
    }

    fn crefs(references: &[&str]) -> CanisterRefs {
        CanisterRefs(references.iter().copied().map(cref).collect())
    }

    /// A variable writing `.x` of one canister's init args, at `nat64`.
    fn variable_for(name: &str, reference: &str) -> CustomizeVariable {
        variable_for_many(name, &[reference])
    }

    /// The same, as one target naming several canisters.
    fn variable_for_many(name: &str, references: &[&str]) -> CustomizeVariable {
        field_variable(name, &[(references, ".x")], "nat64")
    }

    /// A variable writing one init-arg field per `(canisters, field path)` pair.
    fn field_variable(
        name: &str,
        targets: &[(&[&str], &str)],
        candid_type: &str,
    ) -> CustomizeVariable {
        CustomizeVariable {
            name: name.to_string(),
            description: "desc".to_string(),
            candid_type: candid_type.to_string(),
            targets: targets
                .iter()
                .map(|(references, field_path)| CustomizeTarget {
                    canister: crefs(references),
                    destination: Destination::InitArgField {
                        field_path: field_path_of(field_path),
                    },
                })
                .collect(),
        }
    }

    /// A variable writing one environment variable of one canister, at `text`.
    fn env_variable_for(name: &str, reference: &str, env: &str) -> CustomizeVariable {
        CustomizeVariable {
            name: name.to_string(),
            description: "desc".to_string(),
            candid_type: "text".to_string(),
            targets: vec![CustomizeTarget {
                canister: crefs(&[reference]),
                destination: Destination::EnvVar {
                    name: env.to_string(),
                },
            }],
        }
    }

    /// A manifest of variables that have already been built, bypassing the
    /// whole-file checks — which have their own tests, over YAML.
    fn manifest_of(variables: Vec<CustomizeVariable>) -> CustomizeManifest {
        CustomizeManifest { variables }
    }

    /// Manifest init args in the Candid text form `plan_customizations` reads
    /// them from.
    fn candid_init_args(entries: &[(&str, &str)]) -> HashMap<String, Option<CanisterArgs>> {
        entries
            .iter()
            .map(|(canister, args)| {
                (
                    (*canister).to_string(),
                    Some(CanisterArgs::Text {
                        content: (*args).to_string(),
                        format: ArgsFormat::Candid,
                    }),
                )
            })
            .collect()
    }

    /// One named field of a single-argument record, by the id its name hashes
    /// to — which is what a substituted record is keyed by.
    fn field_of(args: &IDLArgs, name: &str) -> Option<IDLValue> {
        let IDLValue::Record(fields) = args.args.first()? else {
            return None;
        };
        let id = Label::Named(name.to_string()).get_id();
        fields
            .iter()
            .find(|f| f.id.get_id() == id)
            .map(|f| f.val.clone())
    }

    fn nat64_record_args(supply: u64) -> IDLArgs {
        IDLArgs {
            args: vec![IDLValue::Record(vec![IDLField {
                id: Label::Named("supply".to_string()),
                val: IDLValue::Nat64(supply),
            }])],
        }
    }

    #[test]
    fn parse_field_path_index_only() {
        let fp = parse_field_path("0").unwrap();
        assert_eq!(fp.arg_index, 0);
        assert!(fp.fields.is_empty());
    }

    #[test]
    fn parse_field_path_with_fields() {
        let fp = parse_field_path("0.supply").unwrap();
        assert_eq!(fp.arg_index, 0);
        assert_eq!(fp.fields, vec!["supply"]);
    }

    #[test]
    fn parse_field_path_nested() {
        let fp = parse_field_path("1.a.b.c").unwrap();
        assert_eq!(fp.arg_index, 1);
        assert_eq!(fp.fields, vec!["a", "b", "c"]);
    }

    #[test]
    fn parse_field_path_empty_err() {
        assert!(matches!(
            parse_field_path(""),
            Err(ParseFieldPathError::Empty)
        ));
    }

    #[test]
    fn parse_field_path_non_integer_index_err() {
        assert!(matches!(
            parse_field_path("foo.bar"),
            Err(ParseFieldPathError::InvalidIndex { .. })
        ));
    }

    #[test]
    fn parse_field_path_trailing_dot_err() {
        // `0.` names a field with no name. Rejected here rather than left to
        // substitution, which would report it as a missing field called "".
        assert!(matches!(
            parse_field_path("0."),
            Err(ParseFieldPathError::EmptySegment { .. })
        ));
    }

    #[test]
    fn parse_field_path_doubled_dot_err() {
        assert!(matches!(
            parse_field_path(".a..b"),
            Err(ParseFieldPathError::EmptySegment { .. })
        ));
    }

    #[test]
    fn parse_field_path_dot_shorthand() {
        let fp = parse_field_path(".supply").unwrap();
        assert_eq!(fp.arg_index, 0);
        assert_eq!(fp.fields, vec!["supply"]);
    }

    #[test]
    fn parse_field_path_dot_shorthand_nested() {
        let fp = parse_field_path(".a.b.c").unwrap();
        assert_eq!(fp.arg_index, 0);
        assert_eq!(fp.fields, vec!["a", "b", "c"]);
    }

    #[test]
    fn parse_field_path_bare_dot() {
        let fp = parse_field_path(".").unwrap();
        assert_eq!(fp.arg_index, 0);
        assert!(fp.fields.is_empty());
    }

    #[test]
    fn parse_field_path_bare_field_error_suggests_shorthand() {
        let err = parse_field_path("field1").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("\".field1\""), "message was: {msg}");
        assert!(msg.contains("shorthand for arg 0"), "message was: {msg}");
    }

    #[test]
    fn substitute_simple_field() {
        let mut args = nat64_record_args(0);
        let path = parse_field_path("0.supply").unwrap();
        substitute_field(
            &mut args,
            &path,
            IDLValue::Nat64(42),
            Path::new("test.yaml"),
        )
        .unwrap();
        if let IDLValue::Record(fields) = &args.args[0] {
            assert!(matches!(fields[0].val, IDLValue::Nat64(42)));
        } else {
            panic!("expected record");
        }
    }

    #[test]
    fn substitute_into_a_tuple_element() {
        // A tuple's elements are fields `0`, `1`, ... — addressable only if a
        // numeric segment is read as a field id rather than hashed as a name.
        let mut args = parse_idl_args(r#"(record { 7 : nat64; "x" : text })"#).unwrap();
        let path = parse_field_path(".1").unwrap();
        substitute_field(
            &mut args,
            &path,
            IDLValue::Text("y".to_string()),
            Path::new("test.yaml"),
        )
        .unwrap();
        let IDLValue::Record(fields) = &args.args[0] else {
            panic!("expected record");
        };
        assert_eq!(fields[1].val, IDLValue::Text("y".to_string()));
        // The element the path did not name is untouched.
        assert_eq!(fields[0].val, IDLValue::Nat64(7));
    }

    #[test]
    fn substitute_into_a_numerically_named_record_field() {
        let mut args = parse_idl_args("(record { 0 = 7 : nat64 })").unwrap();
        let path = parse_field_path(".0").unwrap();
        substitute_field(
            &mut args,
            &path,
            IDLValue::Nat64(42),
            Path::new("test.yaml"),
        )
        .unwrap();
        let IDLValue::Record(fields) = &args.args[0] else {
            panic!("expected record");
        };
        assert_eq!(fields[0].val, IDLValue::Nat64(42));
    }

    /// A name is still hashed: `0` and a field called "0" are different fields,
    /// and only the former is what a numeric segment reaches.
    #[test]
    fn segment_id_reads_digits_as_an_id_and_everything_else_as_a_name() {
        assert_eq!(segment_id("0"), 0);
        assert_eq!(segment_id("1"), 1);
        assert_eq!(segment_id("supply"), Label::Named("supply".into()).get_id());
        assert_ne!(segment_id("0"), Label::Named("0".into()).get_id());
    }

    #[test]
    fn substitute_out_of_bounds_err() {
        let mut args = IDLArgs { args: vec![] };
        let path = parse_field_path("0").unwrap();
        let err =
            substitute_field(&mut args, &path, IDLValue::Null, Path::new("test.yaml")).unwrap_err();
        assert!(matches!(
            err,
            SubstituteError::ArgIndexOutOfBounds {
                index: 0,
                len: 0,
                ..
            }
        ));
    }

    #[test]
    fn substitute_field_not_found_err() {
        let mut args = nat64_record_args(0);
        let path = parse_field_path("0.missing").unwrap();
        let err = substitute_field(&mut args, &path, IDLValue::Nat64(1), Path::new("test.yaml"))
            .unwrap_err();
        assert!(matches!(err, SubstituteError::FieldNotFound { .. }));
    }

    #[test]
    fn substitute_passes_through_variant() {
        // Structure: record { status = variant { active = record { value = 0 : nat64 } } }
        // The variant is transparent in the path: "0.status.value" navigates through the variant.
        let payload_field = IDLField {
            id: Label::Named("value".to_string()),
            val: IDLValue::Nat64(0),
        };
        let variant_inner = IDLField {
            id: Label::Named("active".to_string()),
            val: IDLValue::Record(vec![payload_field]),
        };
        let status_field = IDLField {
            id: Label::Named("status".to_string()),
            val: IDLValue::Variant(VariantValue(Box::new(variant_inner), 0)),
        };
        let mut args = IDLArgs {
            args: vec![IDLValue::Record(vec![status_field])],
        };
        let path = parse_field_path("0.status.value").unwrap();
        substitute_field(
            &mut args,
            &path,
            IDLValue::Nat64(99),
            Path::new("test.yaml"),
        )
        .unwrap();

        if let IDLValue::Record(fields) = &args.args[0]
            && let IDLValue::Variant(VariantValue(inner, _)) = &fields[0].val
            && let IDLValue::Record(payload_fields) = &inner.val
        {
            assert!(matches!(payload_fields[0].val, IDLValue::Nat64(99)));
            return;
        }
        panic!("unexpected args structure");
    }

    #[test]
    fn substitute_passes_through_opt() {
        // `opt` is transparent in the path the same way a variant is: ".supply"
        // reaches the record inside the optional without a segment of its own.
        let mut args = parse_idl_args("(opt record { supply = 0 : nat64 })").unwrap();
        substitute_field(
            &mut args,
            &parse_field_path(".supply").unwrap(),
            IDLValue::Nat64(42),
            Path::new("test.yaml"),
        )
        .unwrap();

        let IDLValue::Opt(inner) = &args.args[0] else {
            panic!("expected opt, got {:?}", args.args[0]);
        };
        let IDLValue::Record(fields) = inner.as_ref() else {
            panic!("expected record inside the opt");
        };
        assert!(matches!(fields[0].val, IDLValue::Nat64(42)));
    }

    #[test]
    fn substitute_passes_through_opt_nested_in_record() {
        // An optional partway down the path is stepped over, not counted:
        // ".config.supply" spans record -> opt -> record.
        let mut args =
            parse_idl_args("(record { config = opt record { supply = 0 : nat64 } })").unwrap();
        substitute_field(
            &mut args,
            &parse_field_path(".config.supply").unwrap(),
            IDLValue::Nat64(42),
            Path::new("test.yaml"),
        )
        .unwrap();

        let IDLValue::Record(outer) = &args.args[0] else {
            panic!("expected record");
        };
        let IDLValue::Opt(inner) = &outer[0].val else {
            panic!("expected opt, got {:?}", outer[0].val);
        };
        let IDLValue::Record(fields) = inner.as_ref() else {
            panic!("expected record inside the opt");
        };
        assert!(matches!(fields[0].val, IDLValue::Nat64(42)));
    }

    #[test]
    fn substitute_into_absent_opt_err() {
        // An absent optional holds no payload to place a field in, so the path
        // cannot reach through it.
        let mut args = parse_idl_args("(record { config = null })").unwrap();
        let err = substitute_field(
            &mut args,
            &parse_field_path(".config.supply").unwrap(),
            IDLValue::Nat64(42),
            Path::new("test.yaml"),
        )
        .unwrap_err();
        assert!(matches!(err, SubstituteError::NotTraversable { .. }));
        assert!(err.to_string().contains("supply"), "got: {err}");
    }

    #[test]
    fn substitute_replaces_whole_opt() {
        // With no fields left to walk, the optional itself is what gets replaced —
        // which is how an absent one is filled in.
        let mut args = parse_idl_args("(record { config = null })").unwrap();
        substitute_field(
            &mut args,
            &parse_field_path(".config").unwrap(),
            IDLValue::Opt(Box::new(IDLValue::Nat64(42))),
            Path::new("test.yaml"),
        )
        .unwrap();

        let IDLValue::Record(outer) = &args.args[0] else {
            panic!("expected record");
        };
        let IDLValue::Opt(inner) = &outer[0].val else {
            panic!("expected opt, got {:?}", outer[0].val);
        };
        assert!(matches!(inner.as_ref(), IDLValue::Nat64(42)));
    }

    #[test]
    fn substitute_not_traversable_err() {
        let mut args = IDLArgs {
            args: vec![IDLValue::Nat64(0)],
        };
        let path = parse_field_path("0.field").unwrap();
        let err = substitute_field(&mut args, &path, IDLValue::Nat64(1), Path::new("test.yaml"))
            .unwrap_err();
        assert!(matches!(err, SubstituteError::NotTraversable { .. }));
    }

    #[test]
    fn parse_candid_type_nat64() {
        let (_, ty) = parse_contextfree_candid_type_string("nat64").unwrap();
        assert!(matches!(ty.as_ref(), candid::types::TypeInner::Nat64));
    }

    #[test]
    fn parse_candid_type_principal() {
        let (_, ty) = parse_contextfree_candid_type_string("principal").unwrap();
        assert!(matches!(ty.as_ref(), candid::types::TypeInner::Principal));
    }

    #[test]
    fn parse_candid_type_invalid_err() {
        assert!(parse_contextfree_candid_type_string("@@@invalid").is_err());
    }

    #[tokio::test]
    async fn load_missing_file_returns_none() {
        let files = MemoryFiles::empty();
        let result = load_customize_manifest(&files, Path::new(PROJECT_DIR))
            .await
            .unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn load_valid_file() {
        let files = project_files(
            r#"
variables:
  - name: initial_supply
    description: "Initial supply"
    type: "nat64"
    targets:
      - canister: my-canister
        field_path: "0.supply"
"#,
        );
        let manifest = load_customize_manifest(&files, Path::new(PROJECT_DIR))
            .await
            .unwrap()
            .unwrap();
        let [variable] = &manifest.variables[..] else {
            panic!("expected one variable");
        };
        assert_eq!(variable.name, "initial_supply");
        assert_eq!(variable.candid_type, "nat64");
        assert_eq!(variable.targets[0].canister, crefs(&["my-canister"]));
    }

    /// A variable written only into environment variables has no type to
    /// declare: the value is text, which is what the default says.
    #[tokio::test]
    async fn load_file_defaults_the_type_to_text() {
        let files = project_files(
            r#"
variables:
  - name: api_endpoint
    description: "Upstream API base URL"
    targets:
      - canister: frontend
        env: API_ENDPOINT
"#,
        );
        let manifest = load_customize_manifest(&files, Path::new(PROJECT_DIR))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(manifest.variables[0].candid_type, "text");
    }

    #[tokio::test]
    async fn load_malformed_file_err() {
        let files = project_files("variables: }{bad yaml");
        let err = load_customize_manifest(&files, Path::new(PROJECT_DIR))
            .await
            .unwrap_err();
        assert!(matches!(err, LoadCustomizeManifestError::Parse { .. }));
    }

    #[test]
    fn plan_rejects_binary_init_args() {
        // Surfaces the format check before any interactive prompt by giving the canister
        // non-Candid init args.
        let manifest = manifest_of(vec![variable_for("supply", "c")]);
        let init_args = HashMap::from([("c".to_string(), Some(CanisterArgs::Binary(vec![0u8])))]);
        let err = plan_customizations(
            &manifest,
            &["c".to_string()],
            InitArgsSource::Manifest(&init_args),
            Path::new("icp_customize.yaml"),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            PlanCustomizationsError::UnsupportedInitArgsFormat { .. }
        ));
        let msg = err.to_string();
        assert!(msg.contains("non-Candid format"), "got: {msg}");
        assert!(msg.contains("icp_customize.yaml"), "got: {msg}");
    }

    #[test]
    fn plan_asks_nothing_when_no_variable_matches_the_deployment() {
        // Manifest targets canister "a", deployment is for "b" — every target is
        // filtered out, leaving nothing to ask.
        let manifest = manifest_of(vec![variable_for("supply", "a")]);
        let plan = plan_customizations(
            &manifest,
            &["b".to_string()],
            InitArgsSource::Manifest(&HashMap::new()),
            Path::new("icp_customize.yaml"),
        )
        .unwrap();
        assert!(plan.prompts().is_empty());
    }

    #[test]
    fn plan_skips_init_arg_targets_when_the_command_line_supplies_args() {
        // `--args` replaces the init args outright, so asking for a field of
        // them would collect an answer the deploy discards. The canister's
        // environment is not part of that, so that variable is still asked.
        let manifest = manifest_of(vec![
            variable_for("supply", "c"),
            env_variable_for("endpoint", "c", "API_ENDPOINT"),
        ]);
        let plan = plan_customizations(
            &manifest,
            &["c".to_string()],
            InitArgsSource::CommandLine,
            Path::new(CUSTOMIZE_FILE),
        )
        .unwrap();
        let [prompt] = plan.prompts() else {
            panic!("expected only the environment variable to be asked");
        };
        assert_eq!(prompt.name, "endpoint");
    }

    /// `--args` is about the init args, so it drops a variable's init-arg
    /// targets and leaves the rest of them — the variable is still asked, and
    /// its answer still reaches the places the flag has nothing to say about.
    #[test]
    fn plan_keeps_the_other_targets_of_a_variable_the_command_line_half_silences() {
        let manifest = manifest_of(vec![CustomizeVariable {
            name: "endpoint".to_string(),
            description: "desc".to_string(),
            candid_type: "text".to_string(),
            targets: vec![
                CustomizeTarget {
                    canister: crefs(&["backend"]),
                    destination: Destination::InitArgField {
                        field_path: field_path_of(".endpoint"),
                    },
                },
                CustomizeTarget {
                    canister: crefs(&["frontend"]),
                    destination: Destination::EnvVar {
                        name: "API_ENDPOINT".to_string(),
                    },
                },
            ],
        }]);
        let plan = plan_customizations(
            &manifest,
            &["backend".to_string(), "frontend".to_string()],
            InitArgsSource::CommandLine,
            Path::new(CUSTOMIZE_FILE),
        )
        .unwrap();

        let [prompt] = plan.prompts() else {
            panic!("the variable is still asked for its environment variable target");
        };
        let [target] = &prompt.targets[..] else {
            panic!("expected only the environment variable target to survive");
        };
        assert_eq!(target.canister, "frontend");
    }

    #[test]
    fn plan_does_not_read_init_args_the_command_line_replaces() {
        // The format check is moot for the same reason the prompt is: nothing
        // is substituted into args that are about to be thrown away.
        let manifest = manifest_of(vec![variable_for("supply", "c")]);
        plan_customizations(
            &manifest,
            &["c".to_string()],
            InitArgsSource::CommandLine,
            Path::new(CUSTOMIZE_FILE),
        )
        .expect("the uncustomizable init args are never looked at");
    }

    #[test]
    fn parse_ref_without_project_is_root() {
        let r = cref("backend");
        assert_eq!(r.project, "");
        assert_eq!(r.local, "backend");
        assert_eq!(r.store_key(), "backend");
    }

    #[test]
    fn parse_ref_with_project_prefix() {
        let r = cref("services/open-crm:backend");
        assert_eq!(r.project, "services/open-crm");
        assert_eq!(r.local, "backend");
        assert_eq!(r.store_key(), "services/open-crm:backend");
    }

    #[test]
    fn parse_ref_normalizes_project_spelling() {
        // The store-key prefix is a clean forward-slash path relative to the
        // workspace root; these spellings all name the same member.
        for reference in [
            "./services/open-crm:backend",
            "services/open-crm/:backend",
            "services/./open-crm:backend",
            r"services\open-crm:backend",
        ] {
            assert_eq!(
                cref(reference).store_key(),
                "services/open-crm:backend",
                "reference was: {reference}"
            );
        }
    }

    #[test]
    fn parse_ref_keeps_parent_segments() {
        // A dependency can be declared through a path that leaves the workspace
        // root, and its store-key prefix keeps the `..`.
        assert_eq!(cref("../shared:backend").store_key(), "../shared:backend");
    }

    #[test]
    fn parse_ref_bare_project_is_root() {
        // A prefix that normalizes away addresses the root project, whose
        // canisters are keyed by their bare names.
        assert_eq!(cref(":backend").store_key(), "backend");
        assert_eq!(cref(".:backend").store_key(), "backend");
    }

    #[test]
    fn parse_ref_empty_err() {
        assert!(matches!(
            CanisterRef::parse(""),
            Err(ParseCanisterRefError::EmptyReference)
        ));
    }

    #[test]
    fn parse_ref_missing_canister_name_err() {
        let err = CanisterRef::parse("services/open-crm:").unwrap_err();
        assert!(matches!(
            err,
            ParseCanisterRefError::EmptyCanisterName { .. }
        ));
    }

    #[test]
    fn parse_ref_absolute_project_err() {
        let err = CanisterRef::parse("/srv/open-crm:backend").unwrap_err();
        assert!(matches!(
            err,
            ParseCanisterRefError::AbsoluteProjectPath { .. }
        ));
        let msg = err.to_string();
        assert!(msg.contains("relative to the workspace root"), "got: {msg}");
    }

    #[tokio::test]
    async fn load_file_with_project_prefix() {
        let files = project_files(
            r#"
variables:
  - name: supply
    description: "Initial supply"
    type: "nat64"
    targets:
      - canister: services/open-crm:backend
        field_path: ".supply"
"#,
        );
        let manifest = load_customize_manifest(&files, Path::new(PROJECT_DIR))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            manifest.variables[0].targets[0].canister,
            crefs(&["services/open-crm:backend"])
        );
    }

    #[tokio::test]
    async fn load_file_with_absolute_project_err() {
        // The reference is rejected while deserializing, so the failure names the
        // file rather than surfacing later as a missing canister.
        let files = project_files(
            r#"
variables:
  - name: supply
    description: "Initial supply"
    type: "nat64"
    targets:
      - canister: /srv/open-crm:backend
        field_path: ".supply"
"#,
        );
        let err = load_customize_manifest(&files, Path::new(PROJECT_DIR))
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains(CUSTOMIZE_FILE), "got: {msg}");
    }

    #[test]
    fn validate_accepts_member_canister() {
        let manifest = manifest_of(vec![variable_for("supply", "services/open-crm:backend")]);
        validate_canister_refs(
            &manifest,
            &["frontend", "services/open-crm:backend"],
            Path::new(CUSTOMIZE_FILE),
        )
        .unwrap();
    }

    #[test]
    fn validate_rejects_misspelled_project() {
        // The canister exists, but under a different member — the kind of mistake
        // the scope filter in `plan_customizations` would otherwise swallow.
        let manifest = manifest_of(vec![variable_for("supply", "services/open_crm:backend")]);
        let err = validate_canister_refs(
            &manifest,
            &["frontend", "services/open-crm:backend"],
            Path::new(CUSTOMIZE_FILE),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("services/open_crm:backend"), "got: {msg}");
        assert!(msg.contains("services/open-crm:backend"), "got: {msg}");
    }

    #[test]
    fn parse_refs_single_string() {
        let manifest: CustomizeManifest = serde_yaml::from_str(
            r#"
variables:
  - name: site_title
    description: "Site title"
    type: "text"
    targets:
      - canister: frontend
        field_path: ".title"
"#,
        )
        .unwrap();
        assert_eq!(
            manifest.variables[0].targets[0].canister,
            crefs(&["frontend"])
        );
    }

    #[test]
    fn parse_refs_list() {
        let manifest: CustomizeManifest = serde_yaml::from_str(
            r#"
variables:
  - name: admin
    description: "Administrator"
    type: "principal"
    targets:
      - canister: [frontend, "services/open-crm:backend"]
        field_path: ".admin"
"#,
        )
        .unwrap();
        assert_eq!(
            manifest.variables[0].targets[0].canister,
            crefs(&["frontend", "services/open-crm:backend"])
        );
    }

    #[test]
    fn parse_refs_empty_list_err() {
        let err = serde_yaml::from_str::<CustomizeManifest>(
            r#"
variables:
  - name: admin
    description: "Administrator"
    type: "principal"
    targets:
      - canister: []
        field_path: ".admin"
"#,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("empty list"), "got: {msg}");
    }

    #[test]
    fn parse_refs_list_keeps_reference_error() {
        // The hand-written visitor must not flatten a bad reference inside a list
        // into a generic "did not match any variant".
        let err = serde_yaml::from_str::<CustomizeManifest>(
            r#"
variables:
  - name: admin
    description: "Administrator"
    type: "principal"
    targets:
      - canister: [frontend, "/srv/open-crm:backend"]
        field_path: ".admin"
"#,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("relative to the workspace root"), "got: {msg}");
    }

    /// The point of a target naming several canisters: one question, and every
    /// canister in it substituted into its own args.
    #[test]
    fn resolve_writes_one_answer_to_every_canister_of_a_target() {
        let manifest = manifest_of(vec![field_variable(
            "supply",
            &[(&["frontend", "services/open-crm:backend"], ".supply")],
            "nat64",
        )]);
        let init_args = candid_init_args(&[
            ("frontend", "(record { supply = 0 : nat64 })"),
            (
                "services/open-crm:backend",
                "(record { supply = 7 : nat64 })",
            ),
        ]);
        let answered = plan_customizations(
            &manifest,
            &[
                "frontend".to_string(),
                "services/open-crm:backend".to_string(),
            ],
            InitArgsSource::Manifest(&init_args),
            Path::new(CUSTOMIZE_FILE),
        )
        .unwrap()
        .resolve(|_| Ok(IDLValue::Nat64(42)))
        .unwrap();

        for canister in ["frontend", "services/open-crm:backend"] {
            assert_eq!(
                field_of(&answered.init_args[canister], "supply"),
                Some(IDLValue::Nat64(42)),
                "{canister} did not receive the answer"
            );
        }
    }

    /// The point of the whole shape: one question, written into unrelated
    /// places — a field of one canister's init args and an environment variable
    /// of another.
    #[test]
    fn resolve_writes_one_answer_to_destinations_of_different_kinds() {
        let manifest = manifest_of(vec![CustomizeVariable {
            name: "api_endpoint".to_string(),
            description: "Upstream API base URL".to_string(),
            candid_type: "text".to_string(),
            targets: vec![
                CustomizeTarget {
                    canister: crefs(&["backend"]),
                    destination: Destination::InitArgField {
                        field_path: field_path_of(".endpoint"),
                    },
                },
                CustomizeTarget {
                    canister: crefs(&["frontend", "admin-ui"]),
                    destination: Destination::EnvVar {
                        name: "API_ENDPOINT".to_string(),
                    },
                },
            ],
        }]);
        let init_args = candid_init_args(&[("backend", "(record { endpoint = \"\" })")]);
        let answered = plan_customizations(
            &manifest,
            &[
                "backend".to_string(),
                "frontend".to_string(),
                "admin-ui".to_string(),
            ],
            InitArgsSource::Manifest(&init_args),
            Path::new(CUSTOMIZE_FILE),
        )
        .unwrap()
        .resolve(|_| Ok(IDLValue::Text("https://api".to_string())))
        .unwrap();

        assert_eq!(
            field_of(&answered.init_args["backend"], "endpoint"),
            Some(IDLValue::Text("https://api".to_string()))
        );
        for canister in ["frontend", "admin-ui"] {
            assert_eq!(
                answered.env_vars[canister]["API_ENDPOINT"], "https://api",
                "{canister} did not receive the answer"
            );
        }
        // The init args of a canister only an environment variable was written
        // to are never read, so they are not carried as customized either.
        assert!(!answered.init_args.contains_key("frontend"));
    }

    /// A canister named by more than one variable keeps the earlier answers: the
    /// second substitutes into the args the first one produced.
    #[test]
    fn resolve_accumulates_across_variables() {
        let manifest = manifest_of(vec![
            field_variable("supply", &[(&["frontend"], ".supply")], "nat64"),
            field_variable("limit", &[(&["frontend"], ".limit")], "nat64"),
        ]);
        let init_args = candid_init_args(&[(
            "frontend",
            "(record { supply = 0 : nat64; limit = 0 : nat64 })",
        )]);
        let mut answers = [IDLValue::Nat64(42), IDLValue::Nat64(99)].into_iter();
        let answered = plan_customizations(
            &manifest,
            &["frontend".to_string()],
            InitArgsSource::Manifest(&init_args),
            Path::new(CUSTOMIZE_FILE),
        )
        .unwrap()
        .resolve(|_| Ok(answers.next().expect("one answer per prompt")))
        .unwrap();

        let args = &answered.init_args["frontend"];
        assert_eq!(field_of(args, "supply"), Some(IDLValue::Nat64(42)));
        assert_eq!(field_of(args, "limit"), Some(IDLValue::Nat64(99)));
    }

    /// Only one of the variable's canisters lacks the field, so the error has to
    /// say which — the variable itself names several.
    #[test]
    fn resolve_names_the_failing_canister() {
        let manifest = manifest_of(vec![field_variable(
            "supply",
            &[(&["frontend", "services/open-crm:backend"], ".supply")],
            "nat64",
        )]);
        let init_args = candid_init_args(&[
            ("frontend", "(record { supply = 0 : nat64 })"),
            (
                "services/open-crm:backend",
                "(record { other = 0 : nat64 })",
            ),
        ]);
        let err = plan_customizations(
            &manifest,
            &[
                "frontend".to_string(),
                "services/open-crm:backend".to_string(),
            ],
            InitArgsSource::Manifest(&init_args),
            Path::new(CUSTOMIZE_FILE),
        )
        .unwrap()
        .resolve(|_| Ok(IDLValue::Nat64(42)))
        .unwrap_err();

        assert!(matches!(err, ResolveCustomizationsError::Substitute { .. }));
        let msg = err.to_string();
        assert!(msg.contains("services/open-crm:backend"), "got: {msg}");
        assert!(msg.contains(".supply"), "got: {msg}");
        assert!(msg.contains("supply"), "got: {msg}");
    }

    #[test]
    fn plan_skips_a_variable_whose_canisters_are_all_out_of_scope() {
        // Neither canister is being deployed, so there is nothing to apply an
        // answer to and nothing to ask.
        let manifest = manifest_of(vec![variable_for_many("supply", &["a", "services/dep:b"])]);
        let plan = plan_customizations(
            &manifest,
            &["c".to_string()],
            InitArgsSource::Manifest(&HashMap::new()),
            Path::new(CUSTOMIZE_FILE),
        )
        .unwrap();
        assert!(plan.prompts().is_empty());
    }

    #[test]
    fn parse_target_with_env_destination() {
        let manifest: CustomizeManifest = serde_yaml::from_str(
            r#"
variables:
  - name: api_endpoint
    description: "Upstream API base URL"
    targets:
      - canister: frontend
        env: API_ENDPOINT
"#,
        )
        .unwrap();
        assert_eq!(
            manifest.variables[0].targets[0].destination,
            Destination::EnvVar {
                name: "API_ENDPOINT".to_string()
            }
        );
    }

    /// The two destinations are alternatives, and a half-written target names
    /// neither unambiguously. Each shape gets its own message, which an untagged
    /// enum would have flattened into "did not match any variant".
    #[test]
    fn parse_target_rejects_ambiguous_destinations() {
        for (fields, expected) in [
            ("field_path: \".supply\"\n        env: SUPPLY", "not both"),
            ("", "writes nothing"),
        ] {
            let yaml = format!(
                "variables:\n  - name: v\n    description: d\n    targets:\n      \
                 - canister: frontend\n        {fields}\n",
            );
            let err = serde_yaml::from_str::<CustomizeManifest>(&yaml).unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains(expected), "for {fields:?}, got: {msg}");
        }
    }

    #[test]
    fn parse_target_rejects_env_name_carrying_a_value() {
        // `env: KEY=value` is a shell assignment; the value is what the variable
        // prompts for, so the name stands alone.
        let err = serde_yaml::from_str::<CustomizeManifest>(
            r#"
variables:
  - name: api_endpoint
    description: "Upstream API base URL"
    targets:
      - canister: frontend
        env: "API_ENDPOINT=https://api.example.com"
"#,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("takes the name alone"), "got: {msg}");
    }

    #[test]
    fn parse_target_rejects_empty_env_name() {
        let err = serde_yaml::from_str::<CustomizeManifest>(
            r#"
variables:
  - name: api_endpoint
    description: "Upstream API base URL"
    targets:
      - canister: frontend
        env: ""
"#,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("names no environment variable"),
            "got: {err}"
        );
    }

    #[test]
    fn parse_target_rejects_unknown_field() {
        // A misspelled destination key would otherwise read as a target writing
        // nothing at all, blaming the wrong thing. `candid_type` is among what
        // this catches: the type is the variable's now, not the target's.
        for (field, expected) in [
            ("env_var: API_ENDPOINT", "env_var"),
            (
                "field_path: \".x\"\n        candid_type: text",
                "candid_type",
            ),
        ] {
            let yaml = format!(
                "variables:\n  - name: v\n    description: d\n    targets:\n      \
                 - canister: frontend\n        {field}\n",
            );
            let err = serde_yaml::from_str::<CustomizeManifest>(&yaml).unwrap_err();
            assert!(err.to_string().contains(expected), "got: {err}");
        }
    }

    #[test]
    fn parse_rejects_a_variable_writing_nowhere() {
        let err = serde_yaml::from_str::<CustomizeManifest>(
            "variables:\n  - name: v\n    description: d\n    targets: []\n",
        )
        .unwrap_err();
        assert!(err.to_string().contains("empty `targets`"), "got: {err}");
    }

    #[test]
    fn parse_rejects_a_variable_with_no_name() {
        let err = serde_yaml::from_str::<CustomizeManifest>(
            "variables:\n  - name: \"\"\n    description: d\n    targets:\n      \
             - canister: frontend\n        env: X\n",
        )
        .unwrap_err();
        assert!(err.to_string().contains("empty `name`"), "got: {err}");
    }

    #[test]
    fn parse_rejects_two_variables_sharing_a_name() {
        let err = serde_yaml::from_str::<CustomizeManifest>(
            r#"
variables:
  - name: endpoint
    description: d
    targets:
      - canister: frontend
        env: A
  - name: endpoint
    description: d
    targets:
      - canister: frontend
        env: B
"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("both named"), "got: {err}");
    }

    /// Two variables writing one place would leave whichever was asked last
    /// silently winning. Spelling the field path differently does not make them
    /// different places, so the comparison is of parsed paths.
    #[test]
    fn parse_rejects_two_variables_writing_the_same_field() {
        let err = serde_yaml::from_str::<CustomizeManifest>(
            r#"
variables:
  - name: supply
    description: d
    type: nat64
    targets:
      - canister: [frontend, backend]
        field_path: ".supply"
  - name: initial_supply
    description: d
    type: nat64
    targets:
      - canister: backend
        field_path: "0.supply"
"#,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("\"supply\""), "got: {msg}");
        assert!(msg.contains("\"initial_supply\""), "got: {msg}");
        assert!(msg.contains("\"backend\""), "got: {msg}");
    }

    #[test]
    fn parse_rejects_two_variables_writing_the_same_env_var() {
        let err = serde_yaml::from_str::<CustomizeManifest>(
            r#"
variables:
  - name: endpoint
    description: d
    targets:
      - canister: frontend
        env: API_ENDPOINT
  - name: upstream
    description: d
    targets:
      - canister: frontend
        env: API_ENDPOINT
"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("API_ENDPOINT"), "got: {err}");
    }

    #[test]
    fn parse_rejects_one_variable_writing_a_place_twice() {
        let err = serde_yaml::from_str::<CustomizeManifest>(
            r#"
variables:
  - name: endpoint
    description: d
    targets:
      - canister: [frontend, backend]
        env: API_ENDPOINT
      - canister: backend
        env: API_ENDPOINT
"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("twice"), "got: {err}");
    }

    /// A field path that does not parse makes the file invalid, not a question
    /// that is asked and then fails to be applied — and it is rejected as the
    /// file is read, so nothing downstream has to carry a half-parsed path.
    #[test]
    fn parse_rejects_an_unparseable_field_path() {
        for (path, expected) in [
            ("0.", "no field name after it"),
            (".a..b", "no field name after it"),
            ("", "field path is empty"),
            ("supply", "must start with an arg index"),
        ] {
            let yaml = format!(
                "variables:\n  - name: v\n    description: d\n    type: nat64\n    \
                 targets:\n      - canister: frontend\n        field_path: {path:?}\n",
            );
            let err = serde_yaml::from_str::<CustomizeManifest>(&yaml).unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains(expected), "for {path:?}, got: {msg}");
        }
    }

    /// With the path rejected as the file is read, a file that is wrong in two
    /// ways at once reports the path rather than reaching the destination
    /// comparison with half of one.
    #[test]
    fn parse_reports_the_bad_field_path_of_a_file_that_also_collides() {
        let err = serde_yaml::from_str::<CustomizeManifest>(
            r#"
variables:
  - name: supply
    description: d
    type: nat64
    targets:
      - canister: frontend
        field_path: ".supply"
  - name: initial_supply
    description: d
    type: nat64
    targets:
      - canister: frontend
        field_path: "0.supply."
"#,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("no field name after it"),
            "got: {err}"
        );
    }

    /// `icp project bundle` has no deploy to plan, so what it can reject is what
    /// the file gets wrong on its own terms.
    #[test]
    fn validate_rejects_a_type_that_is_not_candid() {
        let manifest = manifest_of(vec![field_variable(
            "supply",
            &[(&["frontend"], ".supply")],
            "nat64 }{",
        )]);
        let err = validate_customizations(&manifest, Path::new(CUSTOMIZE_FILE)).unwrap_err();
        assert!(matches!(
            err,
            ValidateCustomizationsError::CandidType { .. }
        ));
        let msg = err.to_string();
        assert!(msg.contains("\"supply\""), "got: {msg}");
        assert!(msg.contains(CUSTOMIZE_FILE), "got: {msg}");
    }

    #[test]
    fn validate_rejects_a_composite_type_written_to_an_env_var() {
        let manifest = manifest_of(vec![CustomizeVariable {
            name: "limits".to_string(),
            description: "desc".to_string(),
            candid_type: "record { soft : nat }".to_string(),
            targets: vec![CustomizeTarget {
                canister: crefs(&["frontend"]),
                destination: Destination::EnvVar {
                    name: "LIMITS".to_string(),
                },
            }],
        }]);
        let err = validate_customizations(&manifest, Path::new(CUSTOMIZE_FILE)).unwrap_err();
        assert!(matches!(
            err,
            ValidateCustomizationsError::EnvVarType { .. }
        ));
    }

    #[test]
    fn validate_accepts_a_file_whose_variables_are_all_well_formed() {
        let manifest = manifest_of(vec![
            field_variable("supply", &[(&["frontend"], ".supply")], "nat64"),
            env_variable_for("endpoint", "frontend", "API_ENDPOINT"),
        ]);
        validate_customizations(&manifest, Path::new(CUSTOMIZE_FILE)).expect("file is valid");
    }

    /// A deploy that reaches only some of the workspace still rejects a variable
    /// it would never ask about: the file is wrong whoever is deploying, and
    /// saying so only for the right subset would leave it to be found by
    /// somebody else.
    #[test]
    fn plan_rejects_a_bad_type_on_a_variable_it_would_not_ask_about() {
        let manifest = manifest_of(vec![field_variable(
            "supply",
            &[(&["out-of-scope"], ".supply")],
            "nat64 }{",
        )]);
        let err = plan_customizations(
            &manifest,
            &["frontend".to_string()],
            InitArgsSource::Manifest(&HashMap::new()),
            Path::new(CUSTOMIZE_FILE),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            PlanCustomizationsError::Validate {
                source: ValidateCustomizationsError::CandidType { .. }
            }
        ));
    }

    /// A variable written to an environment variable has to have a spelling as
    /// text. A composite does not, and is rejected before the question is asked
    /// rather than filling the variable with Candid source.
    #[test]
    fn plan_rejects_a_composite_type_written_to_an_env_var() {
        let manifest = manifest_of(vec![CustomizeVariable {
            name: "limits".to_string(),
            description: "desc".to_string(),
            candid_type: "record { soft : nat; hard : nat }".to_string(),
            targets: vec![CustomizeTarget {
                canister: crefs(&["frontend"]),
                destination: Destination::EnvVar {
                    name: "LIMITS".to_string(),
                },
            }],
        }]);
        let err = plan_customizations(
            &manifest,
            &["frontend".to_string()],
            InitArgsSource::Manifest(&HashMap::new()),
            Path::new(CUSTOMIZE_FILE),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            PlanCustomizationsError::Validate {
                source: ValidateCustomizationsError::EnvVarType { .. }
            }
        ));
        let msg = err.to_string();
        assert!(msg.contains("\"limits\""), "got: {msg}");
    }

    /// The same type written only into init args is fine: a record goes into a
    /// record field as the value it is.
    #[test]
    fn plan_accepts_a_composite_type_written_only_to_init_args() {
        let manifest = manifest_of(vec![field_variable(
            "limits",
            &[(&["frontend"], ".limits")],
            "record { soft : nat; hard : nat }",
        )]);
        let init_args = candid_init_args(&[(
            "frontend",
            "(record { limits = record { soft = 0; hard = 0 } })",
        )]);
        plan_customizations(
            &manifest,
            &["frontend".to_string()],
            InitArgsSource::Manifest(&init_args),
            Path::new(CUSTOMIZE_FILE),
        )
        .expect("a record is a fine value for a record field");
    }

    /// A non-text scalar goes into an environment variable as the text it
    /// plainly spells — digits, not the Candid source `42 : nat64` and not a
    /// quoted string.
    #[test]
    fn resolve_renders_a_scalar_into_an_env_var() {
        let manifest = manifest_of(vec![CustomizeVariable {
            name: "port".to_string(),
            description: "desc".to_string(),
            candid_type: "nat16".to_string(),
            targets: vec![CustomizeTarget {
                canister: crefs(&["frontend"]),
                destination: Destination::EnvVar {
                    name: "PORT".to_string(),
                },
            }],
        }]);
        let answered = plan_customizations(
            &manifest,
            &["frontend".to_string()],
            InitArgsSource::Manifest(&HashMap::new()),
            Path::new(CUSTOMIZE_FILE),
        )
        .unwrap()
        .resolve(|_| Ok(IDLValue::Nat16(8080)))
        .unwrap();
        assert_eq!(answered.env_vars["frontend"]["PORT"], "8080");
    }

    /// Text goes in bare. `IDLValue`'s own `Display` would quote and escape it,
    /// which is Candid source rather than what a canister reads out of the
    /// variable.
    #[test]
    fn resolve_renders_text_into_an_env_var_unquoted() {
        let manifest = manifest_of(vec![env_variable_for("endpoint", "frontend", "API")]);
        let answered = plan_customizations(
            &manifest,
            &["frontend".to_string()],
            InitArgsSource::Manifest(&HashMap::new()),
            Path::new(CUSTOMIZE_FILE),
        )
        .unwrap()
        .resolve(|_| Ok(IDLValue::Text("https://api\"x".to_string())))
        .unwrap();
        assert_eq!(answered.env_vars["frontend"]["API"], "https://api\"x");
    }

    #[test]
    fn plan_does_not_read_init_args_for_an_env_var_target() {
        // Init args are parsed up front for the canisters an init-arg target
        // names — an env-var target has no use for them, and a canister whose
        // init args cannot be customized is still free to have its environment
        // customized. Both canisters here have uncustomizable init args, so the
        // failure naming only "d" is what shows "c" was left alone.
        let manifest = manifest_of(vec![
            env_variable_for("endpoint", "c", "API_ENDPOINT"),
            variable_for("supply", "d"),
        ]);
        let init_args = HashMap::from([
            ("c".to_string(), Some(CanisterArgs::Binary(vec![0u8]))),
            ("d".to_string(), Some(CanisterArgs::Binary(vec![0u8]))),
        ]);
        let err = plan_customizations(
            &manifest,
            &["c".to_string(), "d".to_string()],
            InitArgsSource::Manifest(&init_args),
            Path::new(CUSTOMIZE_FILE),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("\"d\""), "got: {msg}");
        assert!(!msg.contains("\"c\""), "got: {msg}");
    }

    #[test]
    fn overlay_env_vars_adds_to_a_canister_that_declared_none() {
        let customizations = Customizations {
            init_args: HashMap::new(),
            env_vars: HashMap::from([(
                "frontend".to_string(),
                BTreeMap::from([("API_ENDPOINT".to_string(), "https://api".to_string())]),
            )]),
        };
        let mut settings = Settings::default();
        customizations.overlay_env_vars("frontend", &mut settings);
        assert_eq!(
            settings.environment_variables,
            Some(HashMap::from([(
                "API_ENDPOINT".to_string(),
                "https://api".to_string()
            )]))
        );
    }

    #[test]
    fn overlay_env_vars_keeps_the_variables_nothing_asked_about() {
        let customizations = Customizations {
            init_args: HashMap::new(),
            env_vars: HashMap::from([(
                "frontend".to_string(),
                BTreeMap::from([("API_ENDPOINT".to_string(), "https://api".to_string())]),
            )]),
        };
        let mut settings = Settings {
            environment_variables: Some(HashMap::from([
                ("API_ENDPOINT".to_string(), "https://manifest".to_string()),
                ("LOG_LEVEL".to_string(), "debug".to_string()),
            ])),
            ..Settings::default()
        };
        customizations.overlay_env_vars("frontend", &mut settings);
        let vars = settings.environment_variables.unwrap();
        assert_eq!(vars["API_ENDPOINT"], "https://api");
        assert_eq!(vars["LOG_LEVEL"], "debug");
    }

    #[test]
    fn overlay_env_vars_leaves_an_unanswered_canister_alone() {
        // Not even an empty map: `sync_settings` reads `None` as "the manifest
        // says nothing about this canister's environment" and skips it, which is
        // not the same as "set it to nothing".
        let customizations = Customizations::default();
        let mut settings = Settings::default();
        customizations.overlay_env_vars("frontend", &mut settings);
        assert_eq!(settings.environment_variables, None);
    }

    #[test]
    fn validate_rejects_unknown_canister_in_a_list() {
        let manifest = manifest_of(vec![variable_for_many(
            "supply",
            &["frontend", "services/open_crm:backend"],
        )]);
        let err = validate_canister_refs(
            &manifest,
            &["frontend", "services/open-crm:backend"],
            Path::new(CUSTOMIZE_FILE),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("services/open_crm:backend"),
            "got: {err}"
        );
    }

    #[test]
    fn validate_rejects_member_canister_named_without_prefix() {
        // A member's canister is only reachable through its project path, so the
        // bare local name is not a canister of the workspace.
        let manifest = manifest_of(vec![variable_for("supply", "backend")]);
        assert!(
            validate_canister_refs(
                &manifest,
                &["services/open-crm:backend"],
                Path::new(CUSTOMIZE_FILE),
            )
            .is_err()
        );
    }

    /// A prompt numbers the case it was answered with by its position in the
    /// type it asked at, but the args are encoded from their values alone,
    /// where a variant has the one case it holds and the only valid index is 0.
    /// Left as it came, the canister could not decode its own init args.
    #[test]
    fn resolve_renumbers_an_answered_variant_so_the_args_encode() {
        let manifest = manifest_of(vec![field_variable(
            "mode",
            &[(&["c"], ".mode")],
            "variant { fast; slow }",
        )]);
        let init_args = candid_init_args(&[("c", "(record { mode = variant { fast } })")]);
        let plan = plan_customizations(
            &manifest,
            &["c".to_string()],
            InitArgsSource::Manifest(&init_args),
            Path::new(CUSTOMIZE_FILE),
        )
        .unwrap();

        // What `assist` hands back for the *second* case of the type it asked
        // at: the index is that case's position in the declared variant.
        let answered = plan
            .resolve(|_| {
                Ok(IDLValue::Variant(VariantValue(
                    Box::new(IDLField {
                        id: Label::Named("slow".to_string()),
                        val: IDLValue::Null,
                    }),
                    1,
                )))
            })
            .unwrap();

        let bytes = answered.init_args["c"].to_bytes().expect("encodes");
        let (env, _) =
            CandidSource::Text("type T = record { mode : variant { fast; slow } }; service : {}")
                .load()
                .unwrap();
        let ty = env.find_type("T").unwrap().clone();
        let decoded = IDLArgs::from_bytes_with_types(&bytes, &env, &[ty])
            .expect("the canister must be able to decode its own init args");
        assert_eq!(
            decoded.args[0].to_string(),
            "record { mode = variant { slow } }"
        );
    }
}
