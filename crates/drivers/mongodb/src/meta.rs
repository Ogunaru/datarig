//! Metadata session queries: databases (`listDatabases` with fallback), collections & views
//! (`listCollections`), completion [`Catalog`], and collection/view [`TableStructure`]
//! (indexes, `$jsonSchema` validator, `collStats`, and bounded document field sampling).

use crate::connect::{CommandError, MongoConn};
use crate::values::bson_type_name;
use crate::wire::MongoServerError;
use bson::{Bson, Document, doc};
use datarig_core::driver::structure::{
    CheckConstraint, ColumnFill, Index, KeyConstraint, RelationKind, StructureColumn, TableStructure,
};
use datarig_core::driver::{Changing, DbError, SchemaObjects};
use datarig_core::sql::complete::{Catalog, Relation};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Internal MongoDB databases filtered out of the explorer unless explicitly configured.
const INTERNAL_DATABASES: &[&str] = &["admin", "config", "local"];

/// Maximum `getMore` pages drained when listing collections or indexes.
const MAX_META_PAGES: usize = 100;

/// Maximum documents sampled during `LoadStructure` to infer undeclared top-level fields.
const STRUCTURE_SAMPLE_LIMIT: i32 = 20;

/// Timeout in milliseconds for the best-effort `LoadStructure` document sample.
const STRUCTURE_SAMPLE_MAX_TIME_MS: i64 = 3000;

/// List authorized databases on the server, falling back to `fallback_db` verified via
/// `listCollections` when `listDatabases` is unauthorized or unsupported.
pub(crate) async fn load_schemas(conn: &mut MongoConn, fallback_db: &str) -> Result<Vec<String>, DbError> {
    let cmd = doc! {
        "listDatabases": 1i32,
        "authorizedDatabases": true,
        "nameOnly": true,
    };
    match conn.run_command("admin", &cmd).await {
        Ok(reply) => {
            let mut dbs = parse_database_names(&reply, fallback_db);
            if dbs.is_empty() && !fallback_db.is_empty() && probe_db_accessible(conn, fallback_db).await {
                dbs.push(fallback_db.to_string());
            }
            Ok(dbs)
        }
        Err(CommandError::Transport(e)) => Err(e),
        Err(CommandError::Server(srv)) => {
            if !fallback_db.is_empty() && probe_db_accessible(conn, fallback_db).await {
                Ok(vec![fallback_db.to_string()])
            } else {
                Err(srv.into_db_error())
            }
        }
    }
}

pub(crate) fn parse_database_names(reply: &Document, explicit_db: &str) -> Vec<String> {
    let mut names: Vec<String> = reply
        .get_array("databases")
        .ok()
        .map(|arr| {
            arr.iter()
                .filter_map(Bson::as_document)
                .filter_map(|d| d.get_str("name").ok())
                .filter(|name| !name.is_empty())
                .filter(|name| *name == explicit_db || !INTERNAL_DATABASES.contains(name))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names.dedup();
    names
}

async fn probe_db_accessible(conn: &mut MongoConn, db: &str) -> bool {
    let cmd = doc! { "listCollections": 1i32, "nameOnly": true };
    match conn.run_command(db, &cmd).await {
        Ok(reply) => {
            if let Some((cursor_id, coll)) = cursor_id_and_coll(&reply)
                && cursor_id != 0
            {
                let _ = kill_cursor_best_effort(conn, db, &coll, cursor_id).await;
            }
            true
        }
        Err(_) => false,
    }
}

/// List collections (`tables`) and views (`views`) in database `db`, skipping `system.*`.
pub(crate) async fn load_objects(conn: &mut MongoConn, db: &str) -> Result<SchemaObjects, DbError> {
    let docs = drain_cursor_command(conn, db, doc! { "listCollections": 1i32 }).await?;
    let mut tables = Vec::new();
    let mut views = Vec::new();
    for entry in docs {
        let Ok(name) = entry.get_str("name") else { continue };
        if name.is_empty() || name.starts_with("system.") {
            continue;
        }
        let kind = entry.get_str("type").unwrap_or("collection");
        if kind == "view" {
            views.push(name.to_string());
        } else {
            tables.push(name.to_string());
        }
    }
    tables.sort();
    views.sort();
    Ok(SchemaObjects {
        tables,
        views,
        materialized: BTreeSet::new(),
        stats: BTreeMap::new(),
        changing: Changing::default(),
    })
}

/// Build the completion [`Catalog`] across all accessible databases.
pub(crate) async fn load_catalog(conn: &mut MongoConn, fallback_db: &str) -> Result<Catalog, DbError> {
    let schemas = load_schemas(conn, fallback_db).await?;
    let mut relations = Vec::new();
    for db in &schemas {
        match load_objects(conn, db).await {
            Ok(objs) => {
                for name in objs.tables {
                    relations.push(Relation { schema: db.clone(), name, is_view: false, columns: Vec::new() });
                }
                for name in objs.views {
                    relations.push(Relation { schema: db.clone(), name, is_view: true, columns: Vec::new() });
                }
            }
            Err(DbError::Server(_)) => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(Catalog { schemas, relations })
}

/// Load the [`TableStructure`] of collection or view `db.coll`:
/// validator (`$jsonSchema`), indexes (`listIndexes`), storage stats (`collStats`), and bounded
/// document field sampling.
pub(crate) async fn load_structure(conn: &mut MongoConn, db: &str, coll: &str) -> Result<Box<TableStructure>, DbError> {
    let infos = drain_cursor_command(conn, db, doc! { "listCollections": 1i32, "filter": { "name": coll } }).await?;
    let Some(info) = infos.into_iter().find(|d| d.get_str("name").ok() == Some(coll)) else {
        return Err(DbError::NotFound);
    };

    let is_view = info.get_str("type").unwrap_or("collection") == "view";
    let kind = if is_view { RelationKind::View } else { RelationKind::Collection };
    let mut structure = TableStructure::new(kind);
    structure.estimates = false;

    // Extract validator ($jsonSchema / query validator) if defined in collection options.
    let mut schema_fields: Vec<SchemaFieldSpec> = Vec::new();
    if let Ok(options) = info.get_document("options")
        && let Ok(validator) = options.get_document("validator")
    {
        let level = options.get_str("validationLevel").unwrap_or("strict");
        let action = options.get_str("validationAction").unwrap_or("error");
        let (check, parsed_fields) = parse_validator(validator, level, action);
        structure.checks.push(check);
        schema_fields = parsed_fields;
    }

    if !is_view {
        structure.primary_key = Some(KeyConstraint {
            name: "_id_".to_string(),
            columns: vec!["_id".to_string()],
            definition: "{ _id: 1 }".to_string(),
        });

        // List indexes (ignore Unauthorized gracefully if restricted).
        match drain_cursor_command(conn, db, doc! { "listIndexes": coll }).await {
            Ok(index_docs) => {
                structure.indexes = index_docs.iter().filter_map(parse_index_doc).collect();
                structure.indexes.sort_by(|a, b| b.primary.cmp(&a.primary).then_with(|| a.name.cmp(&b.name)));
            }
            Err(DbError::Server(_)) => {}
            Err(e) => return Err(e),
        }

        // Best-effort collStats for estimated_rows & total_bytes.
        if let Ok(stats) = conn.run_command(db, &doc! { "collStats": coll }).await {
            structure.estimated_rows = doc_u64(&stats, "count");
            structure.total_bytes = doc_u64(&stats, "totalSize").or_else(|| {
                let storage = doc_u64(&stats, "storageSize")?;
                let index = doc_u64(&stats, "totalIndexSize").unwrap_or(0);
                Some(storage.saturating_add(index))
            });
            structure.estimates = true;
        }
    }

    // Best-effort bounded document sample to discover fields beyond $jsonSchema.
    let sample_docs = sample_collection_docs(conn, db, coll).await;
    structure.columns = build_structure_columns(kind, &schema_fields, &sample_docs);

    Ok(Box::new(structure))
}

async fn sample_collection_docs(conn: &mut MongoConn, db: &str, coll: &str) -> Vec<Document> {
    let cmd = doc! {
        "find": coll,
        "limit": STRUCTURE_SAMPLE_LIMIT,
        "batchSize": STRUCTURE_SAMPLE_LIMIT,
        "maxTimeMS": STRUCTURE_SAMPLE_MAX_TIME_MS,
    };
    let Ok(reply) = conn.run_command(db, &cmd).await else {
        return Vec::new();
    };
    if let Some((cursor_id, ns_coll)) = cursor_id_and_coll(&reply)
        && cursor_id != 0
    {
        let _ = kill_cursor_best_effort(conn, db, &ns_coll, cursor_id).await;
    }
    extract_batch(&reply, "firstBatch")
}

/// Parsed property declaration from a `$jsonSchema` validator.
#[derive(Clone, Debug)]
pub(crate) struct SchemaFieldSpec {
    pub(crate) name: String,
    pub(crate) type_name: String,
    pub(crate) required: bool,
    pub(crate) enum_labels: Vec<String>,
}

pub(crate) fn parse_validator(
    validator: &Document,
    level: &str,
    action: &str,
) -> (CheckConstraint, Vec<SchemaFieldSpec>) {
    let expression = Bson::Document(validator.clone()).into_relaxed_extjson().to_string();
    let definition = serde_json::json!({
        "validator": Bson::Document(validator.clone()).into_relaxed_extjson(),
        "validationLevel": level,
        "validationAction": action,
    })
    .to_string();

    let mut fields = Vec::new();
    let mut columns = Vec::new();

    if let Ok(js) = validator.get_document("$jsonSchema") {
        let required_set: HashSet<String> = js
            .get_array("required")
            .ok()
            .map(|arr| arr.iter().filter_map(Bson::as_str).map(str::to_string).collect())
            .unwrap_or_default();

        if let Ok(props) = js.get_document("properties") {
            for (prop_name, prop_val) in props {
                let mut type_name = String::new();
                let mut enum_labels = Vec::new();
                if let Some(pdoc) = prop_val.as_document() {
                    type_name = match pdoc.get("bsonType") {
                        Some(Bson::String(s)) => s.clone(),
                        Some(Bson::Array(arr)) => arr
                            .iter()
                            .filter_map(Bson::as_str)
                            .collect::<Vec<_>>()
                            .join(" | "),
                        _ => String::new(),
                    };
                    if let Ok(enum_arr) = pdoc.get_array("enum") {
                        for item in enum_arr {
                            enum_labels.push(match item {
                                Bson::String(s) => s.clone(),
                                other => other.clone().into_relaxed_extjson().to_string(),
                            });
                        }
                        if type_name.is_empty() {
                            type_name = "enum".to_string();
                        }
                    }
                }
                if type_name.is_empty() {
                    type_name = "bson".to_string();
                }
                columns.push(prop_name.clone());
                fields.push(SchemaFieldSpec {
                    name: prop_name.clone(),
                    type_name,
                    required: required_set.contains(prop_name),
                    enum_labels,
                });
            }
        }
        for req in &required_set {
            if !columns.iter().any(|c| c == req) {
                columns.push(req.clone());
                fields.push(SchemaFieldSpec {
                    name: req.clone(),
                    type_name: "bson".to_string(),
                    required: true,
                    enum_labels: Vec::new(),
                });
            }
        }
    }

    let check = CheckConstraint {
        name: format!("validator ({level}/{action})"),
        expression,
        columns,
        definition,
    };
    (check, fields)
}

pub(crate) fn build_structure_columns(
    kind: RelationKind,
    schema_fields: &[SchemaFieldSpec],
    sample_docs: &[Document],
) -> Vec<StructureColumn> {
    let mut order: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut sampled_types: HashMap<String, Option<&'static str>> = HashMap::new();

    // `_id` first for collections or if present in sample/schema.
    let has_id = kind == RelationKind::Collection
        || sample_docs.iter().any(|d| d.contains_key("_id"))
        || schema_fields.iter().any(|f| f.name == "_id");
    if has_id {
        order.push("_id".to_string());
        seen.insert("_id".to_string());
    }

    // Add declared $jsonSchema fields first.
    let mut schema_map: HashMap<&str, &SchemaFieldSpec> = HashMap::new();
    for spec in schema_fields {
        schema_map.insert(spec.name.as_str(), spec);
        if seen.insert(spec.name.clone()) {
            order.push(spec.name.clone());
        }
    }

    // Merge sampled document fields and observed BSON types.
    for doc in sample_docs {
        for (k, v) in doc {
            if seen.insert(k.clone()) {
                order.push(k.clone());
            }
            if !matches!(v, Bson::Null) {
                let ty = bson_type_name(v);
                sampled_types
                    .entry(k.clone())
                    .and_modify(|prev| {
                        if let Some(p) = *prev
                            && p != ty
                        {
                            *prev = Some("mixed");
                        } else if prev.is_none() {
                            *prev = Some(ty);
                        }
                    })
                    .or_insert(Some(ty));
            }
        }
    }

    order
        .into_iter()
        .map(|name| {
            let schema_spec = schema_map.get(name.as_str()).copied();
            let sampled_ty = sampled_types.get(&name).copied().flatten();
            let type_name = match (schema_spec, sampled_ty) {
                (Some(s), _) if s.type_name != "bson" => s.type_name.clone(),
                (_, Some(t)) => t.to_string(),
                (Some(s), None) => s.type_name.clone(),
                (None, None) if name == "_id" => "objectId".to_string(),
                (None, None) => "null".to_string(),
            };
            let not_null = name == "_id" || schema_spec.is_some_and(|s| s.required);
            let enum_labels = schema_spec.map(|s| s.enum_labels.clone()).unwrap_or_default();
            StructureColumn {
                name,
                type_name,
                not_null,
                default: None,
                fill: ColumnFill::Default,
                enum_labels,
                collation: None,
                invisible: false,
                base_type: None,
            }
        })
        .collect()
}

pub(crate) fn parse_index_doc(doc: &Document) -> Option<Index> {
    let name = doc.get_str("name").ok()?.to_string();
    let key_doc = doc.get_document("key").ok()?;

    let mut columns = Vec::new();
    let mut options = Vec::new();
    let mut key_columns = Vec::new();
    let mut special_method: Option<&'static str> = None;

    for (field, spec) in key_doc {
        columns.push(field.clone());
        key_columns.push(Some(field.clone()));
        let opt = match spec {
            Bson::Int32(1) | Bson::Int64(1) => String::new(),
            Bson::Int32(-1) | Bson::Int64(-1) => "DESC".to_string(),
            Bson::Double(f) if *f == 1.0 => String::new(),
            Bson::Double(f) if *f == -1.0 => "DESC".to_string(),
            Bson::String(s) if s == "text" => {
                special_method.get_or_insert("text");
                "TEXT".to_string()
            }
            Bson::String(s) if s == "2dsphere" => {
                special_method.get_or_insert("2dsphere");
                "2DSPHERE".to_string()
            }
            Bson::String(s) if s == "2d" => {
                special_method.get_or_insert("2d");
                "2D".to_string()
            }
            Bson::String(s) if s == "hashed" => {
                special_method.get_or_insert("hashed");
                "HASHED".to_string()
            }
            Bson::String(s) => s.to_ascii_uppercase(),
            other => other.clone().into_relaxed_extjson().to_string(),
        };
        options.push(opt);
    }

    let primary = name == "_id_";
    let unique = primary || doc.get_bool("unique").unwrap_or(false);
    let has_ttl = doc.get("expireAfterSeconds").is_some();
    let method = if has_ttl {
        "ttl".to_string()
    } else {
        special_method.unwrap_or("btree").to_string()
    };
    let predicate = doc
        .get_document("partialFilterExpression")
        .ok()
        .map(|p| Bson::Document(p.clone()).into_relaxed_extjson().to_string());
    let definition = Bson::Document(doc.clone()).into_relaxed_extjson().to_string();

    Some(Index {
        name,
        columns,
        options,
        include: Vec::new(),
        key_columns,
        include_columns: Vec::new(),
        unique,
        method,
        predicate,
        primary,
        constraint: primary,
        valid: true,
        definition,
    })
}

async fn drain_cursor_command(conn: &mut MongoConn, db: &str, cmd: Document) -> Result<Vec<Document>, DbError> {
    let reply = conn.run_command(db, &cmd).await.map_err(CommandError::into_db_error)?;
    let mut out = extract_batch(&reply, "firstBatch");
    let Some((mut cursor_id, coll)) = cursor_id_and_coll(&reply) else {
        return Ok(out);
    };

    for _ in 0..MAX_META_PAGES {
        if cursor_id == 0 {
            break;
        }
        let more_cmd = doc! { "getMore": cursor_id, "collection": &coll };
        let more_reply = match conn.run_command(db, &more_cmd).await {
            Ok(r) => r,
            Err(CommandError::Server(s)) if s.code == Some(MongoServerError::UNAUTHORIZED) => break,
            Err(e) => {
                let _ = kill_cursor_best_effort(conn, db, &coll, cursor_id).await;
                return Err(e.into_db_error());
            }
        };
        out.extend(extract_batch(&more_reply, "nextBatch"));
        cursor_id = more_reply
            .get_document("cursor")
            .ok()
            .and_then(|c| c.get_i64("id").ok())
            .unwrap_or(0);
    }
    if cursor_id != 0 {
        let _ = kill_cursor_best_effort(conn, db, &coll, cursor_id).await;
    }
    Ok(out)
}

pub(crate) fn extract_batch(reply: &Document, field: &str) -> Vec<Document> {
    reply
        .get_document("cursor")
        .ok()
        .and_then(|c| c.get_array(field).ok())
        .map(|arr| arr.iter().filter_map(Bson::as_document).cloned().collect())
        .unwrap_or_default()
}

pub(crate) fn cursor_id_and_coll(reply: &Document) -> Option<(i64, String)> {
    let cursor = reply.get_document("cursor").ok()?;
    let id = cursor.get_i64("id").ok().or_else(|| cursor.get_i32("id").ok().map(i64::from))?;
    let ns = cursor.get_str("ns").ok().unwrap_or_default();
    let coll = ns.split_once('.').map_or(ns, |(_, c)| c).to_string();
    Some((id, coll))
}

pub(crate) async fn kill_cursor_best_effort(conn: &mut MongoConn, db: &str, coll: &str, cursor_id: i64) {
    if cursor_id == 0 || coll.is_empty() {
        return;
    }
    let cmd = doc! { "killCursors": coll, "cursors": [cursor_id] };
    let _ = conn.run_command_unchecked(db, &cmd).await;
}

fn doc_u64(doc: &Document, key: &str) -> Option<u64> {
    match doc.get(key) {
        Some(Bson::Int32(n)) => u64::try_from(*n).ok(),
        Some(Bson::Int64(n)) => u64::try_from(*n).ok(),
        Some(Bson::Double(f)) if *f >= 0.0 && f.is_finite() => Some(*f as u64),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
