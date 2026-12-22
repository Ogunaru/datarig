//! Safety classifier for MongoDB JSON command documents.
//!
//! Allowlist-based: only explicitly allowed pure-read commands with valid structure and no
//! embedded server-side JavaScript (`$where`, `$function`, `$accumulator`) or write pipeline
//! stages (`$out`, `$merge`, including inside nested sub-pipelines such as `$lookup` and
//! `$unionWith`) classify as [`Class::Read`]. Unparsed, too-complex, deprecated (`count`),
//! write, DDL, admin, and unrecognized commands all fail closed.

use super::parse::{MAX_BYTES, OrderedJson, ParseError, ParsedCommand, parse_command};
use super::split::split;
use crate::sql::risk::{Class, Danger, Explain, Risk};

const FORBIDDEN_JS_KEYS: &[&str] = &["$where", "$function", "$accumulator"];

/// Classify one or more MongoDB JSON command documents into a [`Risk`].
pub fn classify(src: &str) -> Risk {
    if src.len() > MAX_BYTES {
        return risk_danger(Class::Unknown, Danger::TooComplex, None);
    }
    let stmts = split(src);
    if stmts.is_empty() {
        return risk_danger(Class::Unknown, Danger::Unparsed, None);
    }
    stmts
        .into_iter()
        .map(|s| classify_one(s.body(src)))
        .reduce(merge_risk)
        .unwrap_or_else(|| risk_danger(Class::Unknown, Danger::Unparsed, None))
}

/// Whether `cmd` is an allowed pure-read MongoDB command with valid structure and no forbidden
/// JavaScript operators or write pipeline stages. Agrees 100% with [`classify`].
pub fn is_read_only_command(cmd: &ParsedCommand) -> bool {
    let risk = classify_command(cmd);
    risk.class == Class::Read && !risk.writes && !risk.runs_code && risk.danger.is_none()
}

fn classify_one(src: &str) -> Risk {
    match parse_command(src) {
        Ok(cmd) => classify_command(&cmd),
        Err(ParseError::TooLarge | ParseError::TooDeep) => risk_danger(Class::Unknown, Danger::TooComplex, None),
        Err(
            ParseError::Empty
            | ParseError::InvalidJson(_)
            | ParseError::NotObject
            | ParseError::EmptyObject
            | ParseError::DuplicateKey(_),
        ) => risk_danger(Class::Unknown, Danger::Unparsed, None),
    }
}

fn classify_command(cmd: &ParsedCommand) -> Risk {
    if has_forbidden_js(&cmd.entries) {
        return Risk {
            runs_code: true,
            danger: Some(Danger::Procedural),
            target: cmd.target.clone(),
            ..risk_of(Class::Procedural)
        };
    }

    match cmd.name.as_str() {
        "find" | "countDocuments" | "distinct" | "listCollections" | "listIndexes" | "collStats" => {
            Risk { target: cmd.target.clone(), ..risk_of(Class::Read) }
        }
        "aggregate" => classify_aggregate(cmd),
        "count" => risk_danger(Class::Unknown, Danger::Unrecognized, cmd.target.clone()),
        "insert" | "update" | "delete" | "findAndModify" | "bulkWrite" | "renameCollection" | "mapReduce" => {
            Risk { writes: true, target: cmd.target.clone(), ..risk_of(Class::Write) }
        }
        "drop" | "dropDatabase" | "dropIndexes" => Risk {
            writes: true,
            danger: Some(Danger::Drop),
            target: cmd.target.clone(),
            ..risk_of(Class::Ddl)
        },
        "create" | "createIndexes" | "collMod" | "convertToCapped" => {
            Risk { writes: true, target: cmd.target.clone(), ..risk_of(Class::Ddl) }
        }
        "shutdown"
        | "fsync"
        | "fsyncUnlock"
        | "killOp"
        | "setParameter"
        | "replSetInitiate"
        | "replSetReconfig"
        | "replSetStepDown"
        | "createUser"
        | "dropUser"
        | "updateUser"
        | "grantRolesToUser"
        | "revokeRolesFromUser"
        | "createRole"
        | "dropRole"
        | "compact"
        | "reIndex"
        | "repairDatabase" => risk_danger(Class::Maintenance, Danger::ServerCommand, cmd.target.clone()),
        _ => risk_danger(Class::Unknown, Danger::Unrecognized, cmd.target.clone()),
    }
}

fn classify_aggregate(cmd: &ParsedCommand) -> Risk {
    let mut pipelines = cmd.entries.iter().filter(|(k, _)| k == "pipeline").map(|(_, v)| v);
    let (Some(pipeline), None) = (pipelines.next(), pipelines.next()) else {
        return risk_danger(Class::Unknown, Danger::Unparsed, cmd.target.clone());
    };
    let Some(stages) = pipeline.as_array() else {
        return risk_danger(Class::Unknown, Danger::Unparsed, cmd.target.clone());
    };
    if !stages.iter().all(|stage| stage.as_object().is_some()) {
        return risk_danger(Class::Unknown, Danger::Unparsed, cmd.target.clone());
    }
    if pipeline_has_write_stage(stages) {
        return Risk { writes: true, target: cmd.target.clone(), ..risk_of(Class::Write) };
    }
    Risk { target: cmd.target.clone(), ..risk_of(Class::Read) }
}

/// Iteratively walk every nested object and array in `entries` to detect server-side JS keys.
fn has_forbidden_js(entries: &[(String, OrderedJson)]) -> bool {
    let mut stack: Vec<&OrderedJson> = Vec::with_capacity(entries.len());
    for (k, v) in entries {
        if FORBIDDEN_JS_KEYS.contains(&k.as_str()) {
            return true;
        }
        stack.push(v);
    }
    while let Some(node) = stack.pop() {
        match node {
            OrderedJson::Object(map) => {
                for (k, v) in map {
                    if FORBIDDEN_JS_KEYS.contains(&k.as_str()) {
                        return true;
                    }
                    stack.push(v);
                }
            }
            OrderedJson::Array(items) => {
                stack.extend(items.iter());
            }
            OrderedJson::Null | OrderedJson::Bool(_) | OrderedJson::Number(_) | OrderedJson::String(_) => {}
        }
    }
    false
}

/// Iteratively walk an aggregation pipeline (including nested `$lookup`, `$unionWith`, `$facet`,
/// and any further sub-pipelines) to detect `$out` or `$merge` stages.
fn pipeline_has_write_stage(stages: &[OrderedJson]) -> bool {
    let mut stack: Vec<&OrderedJson> = stages.iter().collect();
    while let Some(node) = stack.pop() {
        match node {
            OrderedJson::Object(map) => {
                for (k, v) in map {
                    if matches!(k.as_str(), "$out" | "$merge") {
                        return true;
                    }
                    stack.push(v);
                }
            }
            OrderedJson::Array(items) => {
                stack.extend(items.iter());
            }
            OrderedJson::Null | OrderedJson::Bool(_) | OrderedJson::Number(_) | OrderedJson::String(_) => {}
        }
    }
    false
}

fn risk_of(class: Class) -> Risk {
    Risk {
        class,
        explain: Explain::No,
        writes: false,
        no_where: None,
        danger: None,
        target: None,
        safe_setting: false,
        custom_setting: None,
        sets_unsafe_setting: false,
        resets_all: false,
        read_write: false,
        stdio: false,
        runs_code: false,
        session_path: false,
        implicit_commit: false,
        unchecked_call: None,
        unchecked_calls: Vec::new(),
        stored_calls: Vec::new(),
        no_tx_block: false,
        adds_enum_value: false,
    }
}

fn risk_danger(class: Class, danger: Danger, target: Option<String>) -> Risk {
    Risk { danger: Some(danger), target, ..risk_of(class) }
}

fn merge_risk(a: Risk, b: Risk) -> Risk {
    Risk {
        class: a.class.max(b.class),
        explain: if a.explain == Explain::No { b.explain } else { a.explain },
        writes: a.writes || b.writes,
        no_where: a.no_where.or(b.no_where),
        danger: a.danger.or(b.danger),
        target: a.target.or(b.target),
        safe_setting: a.safe_setting && b.safe_setting,
        custom_setting: a.custom_setting.or(b.custom_setting),
        sets_unsafe_setting: a.sets_unsafe_setting || b.sets_unsafe_setting,
        resets_all: a.resets_all || b.resets_all,
        read_write: a.read_write || b.read_write,
        stdio: a.stdio || b.stdio,
        runs_code: a.runs_code || b.runs_code,
        session_path: a.session_path || b.session_path,
        implicit_commit: a.implicit_commit || b.implicit_commit,
        unchecked_call: a.unchecked_call.or(b.unchecked_call),
        unchecked_calls: union_vec(a.unchecked_calls, b.unchecked_calls),
        stored_calls: union_vec(a.stored_calls, b.stored_calls),
        no_tx_block: a.no_tx_block || b.no_tx_block,
        adds_enum_value: a.adds_enum_value || b.adds_enum_value,
    }
}

fn union_vec<T: PartialEq>(mut a: Vec<T>, b: Vec<T>) -> Vec<T> {
    for item in b {
        if !a.contains(&item) {
            a.push(item);
        }
    }
    a
}
