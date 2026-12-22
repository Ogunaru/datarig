use super::*;
use bson::doc;
use datarig_core::mongo::parse::parse_command;

#[test]
fn preserves_key_order_and_decodes_ejson_v2() {
    let cmd = parse_command(
        r#"{
            "find": "customers",
            "filter": {
                "_id": {"$oid": "650000000000000000000001"},
                "created_at": {"$gt": {"$date": "2024-01-01T00:00:00Z"}},
                "balance": {"$numberDecimal": "189000.50"},
                "points": {"$numberLong": "9007199254740993"},
                "count": {"$numberInt": "42"},
                "score": {"$numberDouble": "98.75"},
                "ext": {"$uuid": "00112233-4455-6677-8899-aabbccddeeff"},
                "bin": {"$binary": {"base64": "ZGF0YXJpZy1iaW4=", "subType": "00"}},
                "pat": {"$regularExpression": {"pattern": "^vip", "options": "i"}}
            },
            "sort": {"z": -1, "a": 1}
        }"#,
    )
    .expect("parse");

    let doc = ordered_entries_to_doc(&cmd.entries).expect("to bson");
    let top_keys: Vec<&str> = doc.keys().map(String::as_str).collect();
    assert_eq!(top_keys, vec!["find", "filter", "sort"]);

    let sort_doc = doc.get_document("sort").unwrap();
    let sort_keys: Vec<&str> = sort_doc.keys().map(String::as_str).collect();
    assert_eq!(sort_keys, vec!["z", "a"]);

    let filter = doc.get_document("filter").unwrap();
    assert!(matches!(filter.get("_id"), Some(Bson::ObjectId(_))));
    assert!(matches!(filter.get_document("created_at").unwrap().get("$gt"), Some(Bson::DateTime(_))));
    assert!(matches!(filter.get("balance"), Some(Bson::Decimal128(_))));
    assert!(matches!(filter.get("points"), Some(Bson::Int64(9007199254740993))));
    assert!(matches!(filter.get("count"), Some(Bson::Int32(42))));
    assert!(matches!(filter.get("score"), Some(Bson::Double(_))));
    assert!(matches!(filter.get("ext"), Some(Bson::Binary(_))));
    assert!(matches!(filter.get("bin"), Some(Bson::Binary(_))));
    assert!(matches!(filter.get("pat"), Some(Bson::RegularExpression(_))));
}

#[test]
fn projection_places_id_first_and_routes_unseen_keys_to_extra() {
    let first_batch = vec![
        doc! { "name": "alice", "_id": 1i32, "age": 30i32 },
        doc! { "_id": 2i32, "name": "bob", "email": "bob@example.com" },
    ];
    let (proj, metas) = Projection::from_first_batch(&first_batch, true);
    let col_names: Vec<&str> = metas.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(col_names, vec!["_id", "name", "age", "email", "_extra"]);
    assert!(metas.iter().all(|m| m.kind == ValueKind::Json && m.json));

    let page1 = proj.project(&first_batch);
    assert_eq!(page1.len(), 2);
    assert_eq!(page1[0][0].as_deref(), Some(r#"{"$numberInt":"1"}"#));
    assert_eq!(page1[0][1].as_deref(), Some(r#""alice""#));
    assert_eq!(page1[0][3], None); // missing email
    assert_eq!(page1[0][4], None); // no extra fields on page 1

    // Page 2 introduces an unseen field `late_key` that must land in `_extra`.
    let page2_docs = vec![doc! { "_id": 3i32, "name": "carol", "late_key": "surprise" }];
    let page2 = proj.project(&page2_docs);
    assert_eq!(page2[0][4].as_deref(), Some(r#"{"late_key":"surprise"}"#));
}

#[test]
fn projection_overflows_past_max_columns_into_extra() {
    let mut big_doc = Document::new();
    big_doc.insert("_id", 1i32);
    for i in 0..(MAX_PROJECTED_COLUMNS + 5) {
        big_doc.insert(format!("k{i:03}"), i as i32);
    }
    let (proj, metas) = Projection::from_first_batch(&[big_doc.clone()], false);
    assert_eq!(metas.len(), MAX_PROJECTED_COLUMNS + 1);
    assert_eq!(metas[0].name, "_id");
    assert_eq!(metas.last().unwrap().name, "_extra");

    let rows = proj.project(&[big_doc]);
    let extra = rows[0].last().unwrap().as_deref().expect("_extra populated");
    assert!(extra.contains("k068"));
}
