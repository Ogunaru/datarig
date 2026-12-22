use super::*;
use bson::doc;

#[test]
fn filters_internal_databases_unless_explicit() {
    let reply = doc! {
        "databases": [
            { "name": "admin" },
            { "name": "config" },
            { "name": "local" },
            { "name": "shop" },
            { "name": "datarig" },
        ],
        "ok": 1.0
    };
    assert_eq!(parse_database_names(&reply, "shop"), vec!["datarig", "shop"]);
    assert_eq!(parse_database_names(&reply, "admin"), vec!["admin", "datarig", "shop"]);
}

#[test]
fn parses_indexes_with_directions_special_keys_ttl_and_partial_filter() {
    let id_idx = parse_index_doc(&doc! { "v": 2, "key": { "_id": 1 }, "name": "_id_" }).unwrap();
    assert!(id_idx.primary && id_idx.unique && id_idx.constraint);
    assert_eq!(id_idx.method, "btree");
    assert_eq!(id_idx.options, vec![""]);

    let ttl_idx = parse_index_doc(&doc! {
        "v": 2,
        "key": { "expire_at": 1 },
        "name": "ttl_events_expire_at",
        "expireAfterSeconds": 86400
    })
    .unwrap();
    assert_eq!(ttl_idx.method, "ttl");
    assert!(!ttl_idx.primary);

    let comp_idx = parse_index_doc(&doc! {
        "v": 2,
        "key": { "is_active": 1, "created_at": -1 },
        "name": "ix_active_created",
        "partialFilterExpression": { "is_active": true }
    })
    .unwrap();
    assert_eq!(comp_idx.columns, vec!["is_active", "created_at"]);
    assert_eq!(comp_idx.options, vec!["", "DESC"]);
    assert!(comp_idx.predicate.is_some());

    let text_idx = parse_index_doc(&doc! {
        "v": 2,
        "key": { "name": "text", "bio": "text" },
        "name": "tx_name_bio"
    })
    .unwrap();
    assert_eq!(text_idx.method, "text");
    assert_eq!(text_idx.options, vec!["TEXT", "TEXT"]);
}

#[test]
fn parses_json_schema_validator_and_merges_with_sample_docs() {
    let validator = doc! {
        "$jsonSchema": {
            "bsonType": "object",
            "required": ["order_no", "status"],
            "properties": {
                "order_no": { "bsonType": "string" },
                "total": { "bsonType": ["decimal", "double"] },
                "status": { "enum": ["pending", "paid", "shipped"] }
            }
        }
    };
    let (check, fields) = parse_validator(&validator, "strict", "error");
    assert_eq!(check.name, "validator (strict/error)");
    assert_eq!(check.columns, vec!["order_no", "total", "status"]);

    let sample = vec![doc! {
        "_id": bson::oid::ObjectId::new(),
        "order_no": "ORD-1",
        "status": "paid",
        "extra_note": "hi"
    }];
    let cols = build_structure_columns(RelationKind::Collection, &fields, &sample);
    let names: Vec<&str> = cols.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, vec!["_id", "order_no", "total", "status", "extra_note"]);
    assert!(cols[0].not_null);
    assert_eq!(cols[0].type_name, "objectId");
    assert!(cols[1].not_null);
    assert_eq!(cols[2].type_name, "decimal | double");
    assert_eq!(cols[3].enum_labels, vec!["pending", "paid", "shipped"]);
    assert_eq!(cols[4].type_name, "string");
}
