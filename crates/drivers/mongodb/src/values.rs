//! Order-preserving `OrderedJson` -> BSON (with Extended JSON v2 support) conversion and
//! fixed-column Canonical Extended JSON v2 result projection (`_id` + sampled top-level keys +
//! `_extra`).

use bson::{Bson, Document, spec::BinarySubtype};
use datarig_core::driver::{Cell, ColumnMeta, ValueKind};
use datarig_core::mongo::parse::OrderedJson;
use std::collections::{HashMap, HashSet};

/// Maximum number of explicit top-level columns projected from the first batch (excluding `_extra`).
pub(crate) const MAX_PROJECTED_COLUMNS: usize = 64;

/// Extended JSON v2 single-key wrapper tags handled via `bson`'s EJSON deserializer.
const EJSON_SINGLE_KEYS: &[&str] = &[
    "$oid",
    "$date",
    "$numberInt",
    "$numberLong",
    "$numberDouble",
    "$numberDecimal",
    "$binary",
    "$uuid",
    "$regularExpression",
    "$timestamp",
    "$minKey",
    "$maxKey",
    "$undefined",
    "$symbol",
    "$dbPointer",
    "$code",
];

/// Convert root `(key, OrderedJson)` entries into a [`bson::Document`] preserving exact source key
/// order while decoding Extended JSON v2 objects.
pub(crate) fn ordered_entries_to_doc(entries: &[(String, OrderedJson)]) -> Result<Document, String> {
    let mut doc = Document::new();
    for (k, v) in entries {
        doc.insert(k.clone(), ordered_json_to_bson(v)?);
    }
    Ok(doc)
}

/// Convert an [`OrderedJson`] value into [`bson::Bson`], preserving exact object key order and
/// decoding Extended JSON v2 wrappers (`$oid`, `$date`, `$numberInt`, `$numberLong`,
/// `$numberDouble`, `$numberDecimal`, `$binary`, `$uuid`, `$regularExpression`, `$timestamp`,
/// `$minKey`, `$maxKey`, `$undefined`, `$symbol`, `$code`, `$dbPointer`).
pub(crate) fn ordered_json_to_bson(val: &OrderedJson) -> Result<Bson, String> {
    match val {
        OrderedJson::Null => Ok(Bson::Null),
        OrderedJson::Bool(b) => Ok(Bson::Boolean(*b)),
        OrderedJson::String(s) => Ok(Bson::String(s.clone())),
        OrderedJson::Number(n) => {
            if let Some(i) = n.as_i64() {
                if let Ok(i32_val) = i32::try_from(i) {
                    Ok(Bson::Int32(i32_val))
                } else {
                    Ok(Bson::Int64(i))
                }
            } else if let Some(u) = n.as_u64() {
                if let Ok(i64_val) = i64::try_from(u) {
                    Ok(Bson::Int64(i64_val))
                } else {
                    Ok(Bson::Double(u as f64))
                }
            } else if let Some(f) = n.as_f64() {
                Ok(Bson::Double(f))
            } else {
                Err(format!("unsupported JSON number: {n}"))
            }
        }
        OrderedJson::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(ordered_json_to_bson(item)?);
            }
            Ok(Bson::Array(out))
        }
        OrderedJson::Object(entries) => {
            if is_ejson_wrapper(entries) {
                if entries.len() == 2 && entries.iter().any(|(k, _)| k == "$code") && entries.iter().any(|(k, _)| k == "$scope") {
                    let code = entries
                        .iter()
                        .find(|(k, _)| k == "$code")
                        .and_then(|(_, v)| v.as_str())
                        .ok_or_else(|| "invalid $code value in Extended JSON".to_string())?;
                    let scope_entries = entries
                        .iter()
                        .find(|(k, _)| k == "$scope")
                        .and_then(|(_, v)| v.as_object())
                        .ok_or_else(|| "invalid $scope value in Extended JSON".to_string())?;
                    let scope = ordered_entries_to_doc(scope_entries)?;
                    return Ok(Bson::JavaScriptCodeWithScope(bson::JavaScriptCodeWithScope {
                        code: code.to_string(),
                        scope,
                    }));
                }
                let json_val = ordered_to_serde_value(val);
                let parsed: Bson = serde_json::from_value(json_val)
                    .map_err(|e| format!("invalid Extended JSON value: {e}"))?;
                return Ok(parsed);
            }
            Ok(Bson::Document(ordered_entries_to_doc(entries)?))
        }
    }
}

fn is_ejson_wrapper(entries: &[(String, OrderedJson)]) -> bool {
    match entries {
        [(k, _)] => EJSON_SINGLE_KEYS.contains(&k.as_str()),
        [(k1, _), (k2, _)] => (k1 == "$code" && k2 == "$scope") || (k1 == "$scope" && k2 == "$code"),
        _ => false,
    }
}

fn ordered_to_serde_value(val: &OrderedJson) -> serde_json::Value {
    match val {
        OrderedJson::Null => serde_json::Value::Null,
        OrderedJson::Bool(b) => serde_json::Value::Bool(*b),
        OrderedJson::Number(n) => serde_json::Value::Number(n.clone()),
        OrderedJson::String(s) => serde_json::Value::String(s.clone()),
        OrderedJson::Array(items) => serde_json::Value::Array(items.iter().map(ordered_to_serde_value).collect()),
        OrderedJson::Object(entries) => {
            let mut map = serde_json::Map::with_capacity(entries.len());
            for (k, v) in entries {
                map.insert(k.clone(), ordered_to_serde_value(v));
            }
            serde_json::Value::Object(map)
        }
    }
}

/// Serialize a BSON value to Canonical Extended JSON v2 text.
pub(crate) fn bson_to_canonical_ejson(val: &Bson) -> String {
    let json_val = val.clone().into_canonical_extjson();
    serde_json::to_string(&json_val).unwrap_or_else(|_| json_val.to_string())
}

/// Human-readable BSON type name for `ColumnMeta::type_name` and `StructureColumn::type_name`.
pub(crate) fn bson_type_name(val: &Bson) -> &'static str {
    match val {
        Bson::Double(_) => "double",
        Bson::String(_) => "string",
        Bson::Array(_) => "array",
        Bson::Document(_) => "object",
        Bson::Boolean(_) => "bool",
        Bson::Null => "null",
        Bson::RegularExpression(_) => "regex",
        Bson::JavaScriptCode(_) => "javascript",
        Bson::JavaScriptCodeWithScope(_) => "javascriptWithScope",
        Bson::Int32(_) => "int32",
        Bson::Int64(_) => "int64",
        Bson::Timestamp(_) => "timestamp",
        Bson::Binary(bin) => match bin.subtype {
            BinarySubtype::Uuid | BinarySubtype::UuidOld => "uuid",
            _ => "binary",
        },
        Bson::ObjectId(_) => "objectId",
        Bson::DateTime(_) => "date",
        Bson::Symbol(_) => "symbol",
        Bson::Decimal128(_) => "decimal128",
        Bson::Undefined => "undefined",
        Bson::MaxKey => "maxKey",
        Bson::MinKey => "minKey",
        Bson::DbPointer(_) => "dbPointer",
    }
}

/// Fixed column projection established from the first batch of a MongoDB result.
#[derive(Clone, Debug)]
pub(crate) struct Projection {
    /// Fixed top-level field names (`_id` first when present), excluding `_extra`.
    columns: Vec<String>,
    /// Fast membership check for routing unseen top-level keys into `_extra`.
    column_set: HashSet<String>,
    /// Whether an `_extra` JSON catch-all column is appended at the end.
    has_extra: bool,
}

impl Projection {
    /// Derive a fixed column projection and corresponding [`ColumnMeta`] list from `first_batch`.
    ///
    /// When `has_more` is `true`, `_extra` is always included so unseen top-level keys on later
    /// cursor pages are preserved rather than silently dropped.
    pub(crate) fn from_first_batch(first_batch: &[Document], has_more: bool) -> (Self, Vec<ColumnMeta>) {
        if first_batch.is_empty() {
            if has_more {
                let proj = Self { columns: Vec::new(), column_set: HashSet::new(), has_extra: true };
                let meta = vec![ColumnMeta::new("_extra".into(), "object".into(), ValueKind::Json, None)];
                return (proj, meta);
            }
            return (
                Self { columns: Vec::new(), column_set: HashSet::new(), has_extra: false },
                Vec::new(),
            );
        }

        let mut columns = Vec::new();
        let mut column_set = HashSet::new();
        let mut overflowed = false;
        let mut types: HashMap<String, Option<&'static str>> = HashMap::new();

        // Always place `_id` first if any document in the first batch carries it.
        if first_batch.iter().any(|d| d.contains_key("_id")) {
            columns.push("_id".to_string());
            column_set.insert("_id".to_string());
        }

        for doc in first_batch {
            for (k, v) in doc {
                if !column_set.contains(k) {
                    if columns.len() < MAX_PROJECTED_COLUMNS {
                        columns.push(k.clone());
                        column_set.insert(k.clone());
                    } else {
                        overflowed = true;
                        continue;
                    }
                }
                if !matches!(v, Bson::Null) {
                    let ty = bson_type_name(v);
                    types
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

        let has_extra = overflowed || has_more;
        let mut metas = Vec::with_capacity(columns.len() + usize::from(has_extra));
        for col in &columns {
            let type_name = types.get(col).copied().flatten().unwrap_or("bson").to_string();
            metas.push(ColumnMeta::new(col.clone(), type_name, ValueKind::Json, None));
        }
        if has_extra {
            metas.push(ColumnMeta::new("_extra".into(), "object".into(), ValueKind::Json, None));
        }

        (Self { columns, column_set, has_extra }, metas)
    }

    /// Project a batch of documents onto this fixed column layout.
    pub(crate) fn project(&self, docs: &[Document]) -> Vec<Vec<Cell>> {
        let width = self.columns.len() + usize::from(self.has_extra);
        let mut rows = Vec::with_capacity(docs.len());
        for doc in docs {
            let mut row = Vec::with_capacity(width);
            for col in &self.columns {
                let cell = match doc.get(col) {
                    None | Some(Bson::Null) => None,
                    Some(v) => Some(bson_to_canonical_ejson(v)),
                };
                row.push(cell);
            }
            if self.has_extra {
                let mut extra = Document::new();
                for (k, v) in doc {
                    if !self.column_set.contains(k) {
                        extra.insert(k.clone(), v.clone());
                    }
                }
                if extra.is_empty() {
                    row.push(None);
                } else {
                    row.push(Some(bson_to_canonical_ejson(&Bson::Document(extra))));
                }
            }
            rows.push(row);
        }
        rows
    }
}

/// Build a single-column result for `distinct` values.
pub(crate) fn project_distinct(values: &[Bson]) -> (Vec<ColumnMeta>, Vec<Vec<Cell>>) {
    let mut ty: Option<&'static str> = None;
    let mut rows = Vec::with_capacity(values.len());
    for v in values {
        if !matches!(v, Bson::Null) {
            let t = bson_type_name(v);
            ty = match ty {
                None => Some(t),
                Some(prev) if prev == t => Some(prev),
                Some(_) => Some("mixed"),
            };
        }
        let cell = if matches!(v, Bson::Null) { None } else { Some(bson_to_canonical_ejson(v)) };
        rows.push(vec![cell]);
    }
    let meta = vec![ColumnMeta::new("value".into(), ty.unwrap_or("bson").into(), ValueKind::Json, None)];
    (meta, rows)
}

#[cfg(test)]
mod tests;
