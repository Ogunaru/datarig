use super::lex::{JsonTok, lex};
use super::parse::{MAX_BYTES, MAX_DEPTH, OrderedJson, ParseError, ParsedCommand, parse_command};
use super::risk::{classify, is_read_only_command};
use super::split::split;
use crate::sql::risk::{Class, Danger, ReadOnlyBlock};

fn assert_lex_invariants(src: &str) -> Vec<super::lex::JsonToken> {
    let tokens = lex(src);
    if src.is_empty() {
        assert!(tokens.is_empty(), "empty input should produce no tokens");
        return tokens;
    }
    assert_eq!(tokens[0].start, 0, "tokens must start at byte 0");
    let mut pos = 0;
    for t in &tokens {
        assert_eq!(t.start, pos, "tokens must be contiguous");
        assert!(t.start < t.end, "token must be non-empty: {t:?}");
        assert!(src.is_char_boundary(t.start), "start not on char boundary");
        assert!(src.is_char_boundary(t.end), "end not on char boundary");
        let _ = t.text(src);
        pos = t.end;
    }
    assert_eq!(pos, src.len(), "tokens must cover all bytes of input");
    tokens
}

// ---------------------------------------------------------------------------
// lex tests
// ---------------------------------------------------------------------------

#[test]
fn lex_basic_command_and_operator_keys() {
    let src = r#"{"find": "customers", "filter": {"$gt": 10, "\u0024lt": 20}, "ok": true, "no": false, "empty": null, "arr": ["$not_op", -3.5e+2]}"#;
    let tokens = assert_lex_invariants(src);
    let non_ws: Vec<(JsonTok, &str)> = tokens
        .iter()
        .filter(|t| t.kind != JsonTok::Whitespace)
        .map(|t| (t.kind, t.text(src)))
        .collect();

    assert_eq!(
        non_ws,
        vec![
            (JsonTok::LBrace, "{"),
            (JsonTok::Key, "\"find\""),
            (JsonTok::Colon, ":"),
            (JsonTok::Str, "\"customers\""),
            (JsonTok::Comma, ","),
            (JsonTok::Key, "\"filter\""),
            (JsonTok::Colon, ":"),
            (JsonTok::LBrace, "{"),
            (JsonTok::Operator, "\"$gt\""),
            (JsonTok::Colon, ":"),
            (JsonTok::Number, "10"),
            (JsonTok::Comma, ","),
            (JsonTok::Operator, "\"\\u0024lt\""),
            (JsonTok::Colon, ":"),
            (JsonTok::Number, "20"),
            (JsonTok::RBrace, "}"),
            (JsonTok::Comma, ","),
            (JsonTok::Key, "\"ok\""),
            (JsonTok::Colon, ":"),
            (JsonTok::Bool, "true"),
            (JsonTok::Comma, ","),
            (JsonTok::Key, "\"no\""),
            (JsonTok::Colon, ":"),
            (JsonTok::Bool, "false"),
            (JsonTok::Comma, ","),
            (JsonTok::Key, "\"empty\""),
            (JsonTok::Colon, ":"),
            (JsonTok::Null, "null"),
            (JsonTok::Comma, ","),
            (JsonTok::Key, "\"arr\""),
            (JsonTok::Colon, ":"),
            (JsonTok::LBracket, "["),
            (JsonTok::Str, "\"$not_op\""),
            (JsonTok::Comma, ","),
            (JsonTok::Number, "-3.5e+2"),
            (JsonTok::RBracket, "]"),
            (JsonTok::RBrace, "}"),
        ]
    );
}

#[test]
fn lex_key_requires_enclosing_object() {
    let top = r#""$gt": 1"#;
    let tokens = assert_lex_invariants(top);
    assert_eq!(tokens[0].kind, JsonTok::Str);

    let in_array = r#"["$gt": 1]"#;
    let tokens = assert_lex_invariants(in_array);
    assert_eq!(tokens[1].kind, JsonTok::Str);
}

#[test]
fn lex_tolerant_malformed_and_utf8_inputs() {
    let cases = [
        "",
        "   \t\r\n  ",
        r#""unterminated"#,
        r#""trailing backslash \"#,
        "\"escaped hangul \\한글\"",
        "{\"이름\": \"서울 🇰🇷\", \"이모지\": \"👨‍👩‍👧‍👦\"}",
        "true1 false_ nullx - 12. 1e+ ??? \u{00a0} 한글",
        r#"{"a": "\\"} {"b": "\"}"}"#,
        "{{[[}}]]",
    ];
    for case in cases {
        let _ = assert_lex_invariants(case);
    }

    let words = assert_lex_invariants("true1 false_ nullx");
    assert_eq!(words.len(), 5);
    assert_eq!(words[0].kind, JsonTok::Invalid);
    assert_eq!(words[2].kind, JsonTok::Invalid);
    assert_eq!(words[4].kind, JsonTok::Invalid);
}

// ---------------------------------------------------------------------------
// split tests
// ---------------------------------------------------------------------------

#[test]
fn split_empty_and_whitespace() {
    assert!(split("").is_empty());
    assert!(split("   \n\t\r\n  ").is_empty());
}

#[test]
fn split_multiple_objects_and_nested_braces() {
    let src = "  {\"find\": \"a\", \"filter\": {\"x\": {\"$in\": [1, 2]}}}\n\n{\"find\": \"b\"}{\"listCollections\": 1}  ";
    let stmts = split(src);
    let bodies: Vec<&str> = stmts.iter().map(|s| s.body(src)).collect();
    assert_eq!(
        bodies,
        vec![
            r#"{"find": "a", "filter": {"x": {"$in": [1, 2]}}}"#,
            r#"{"find": "b"}"#,
            r#"{"listCollections": 1}"#,
        ]
    );
}

#[test]
fn split_braces_inside_escaped_strings_and_utf8() {
    let src = r#"{"find": "고객", "filter": {"msg": "} \" } \\"} } {"find": "🚀", "note": "\\\"{"}"#;
    let stmts = split(src);
    let bodies: Vec<&str> = stmts.iter().map(|s| s.body(src)).collect();
    assert_eq!(
        bodies,
        vec![
            r#"{"find": "고객", "filter": {"msg": "} \" } \\"} }"#,
            r#"{"find": "🚀", "note": "\\\"{"}"#,
        ]
    );
}

#[test]
fn split_unbalanced_and_trailing_or_leading_garbage_preserved() {
    let unbalanced = r#"{"find": "a"} {"find": "b"   "#;
    let stmts = split(unbalanced);
    let bodies: Vec<&str> = stmts.iter().map(|s| s.body(unbalanced)).collect();
    assert_eq!(bodies, vec![r#"{"find": "a"}"#, r#"{"find": "b""#]);

    let with_garbage = r#"foo {"find": "a"} bar"#;
    let stmts = split(with_garbage);
    let bodies: Vec<&str> = stmts.iter().map(|s| s.body(with_garbage)).collect();
    assert_eq!(bodies, vec!["foo", r#"{"find": "a"}"#, "bar"]);

    let array_root = r#"[{"find": "a"}, {"find": "b"}]"#;
    let stmts = split(array_root);
    let bodies: Vec<&str> = stmts.iter().map(|s| s.body(array_root)).collect();
    assert_eq!(bodies, vec![array_root]);

    let extra_close = r#"{"find": "a"}}"#;
    let stmts = split(extra_close);
    let bodies: Vec<&str> = stmts.iter().map(|s| s.body(extra_close)).collect();
    assert_eq!(bodies, vec![r#"{"find": "a"}"#, "}"]);
}

// ---------------------------------------------------------------------------
// parse_command tests
// ---------------------------------------------------------------------------

#[test]
fn parse_preserves_key_order_for_command_and_nested_sort() {
    let src = r#"{"find": "customers", "sort": {"z": -1, "a": 1, "m": -1}, "limit": 50, "singleBatch": true}"#;
    let cmd = parse_command(src).expect("valid command");
    assert_eq!(cmd.name, "find");
    assert_eq!(cmd.target.as_deref(), Some("customers"));
    let root_keys: Vec<&str> = cmd.entries.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(root_keys, vec!["find", "sort", "limit", "singleBatch"]);

    let sort = cmd.get("sort").and_then(OrderedJson::as_object).expect("sort object");
    let sort_keys: Vec<&str> = sort.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(sort_keys, vec!["z", "a", "m"]);
    assert_eq!(cmd.get("sort").and_then(|s| s.get("z")).and_then(OrderedJson::as_i64), Some(-1));
    assert_eq!(cmd.get("limit").and_then(OrderedJson::as_u64), Some(50));
    assert_eq!(cmd.get("singleBatch").and_then(OrderedJson::as_bool), Some(true));
}

#[test]
fn parse_first_key_is_command_name_even_when_out_of_alphabetical_order() {
    let cmd = parse_command(r#"{"filter": {}, "find": "users"}"#).expect("valid JSON object");
    assert_eq!(cmd.name, "filter");
    assert_eq!(cmd.target, None);

    let cmd = parse_command(r#"{"find": ""}"#).expect("empty target string");
    assert_eq!(cmd.name, "find");
    assert_eq!(cmd.target, None);

    let cmd = parse_command(r#"{"listCollections": 1}"#).expect("numeric command value");
    assert_eq!(cmd.name, "listCollections");
    assert_eq!(cmd.target, None);
}

#[test]
fn parse_rejects_duplicate_keys_root_nested_and_unicode_escaped() {
    assert_eq!(
        parse_command(r#"{"find": "a", "find": "b"}"#),
        Err(ParseError::DuplicateKey("find".into()))
    );
    assert_eq!(
        parse_command(r#"{"find": "a", "filter": {"x": 1, "x": 2}}"#),
        Err(ParseError::DuplicateKey("x".into()))
    );
    assert_eq!(
        parse_command(r#"{"find": "a", "\u0066ind": "b"}"#),
        Err(ParseError::DuplicateKey("find".into()))
    );
    assert_eq!(
        parse_command(r#"{"aggregate": "a", "pipeline": [{"$match": {"k": 1, "k": 2}}]}"#),
        Err(ParseError::DuplicateKey("k".into()))
    );
}

#[test]
fn parse_rejects_empty_non_object_empty_object_and_trailing_tokens() {
    assert_eq!(parse_command(""), Err(ParseError::Empty));
    assert_eq!(parse_command("  \t\r\n "), Err(ParseError::Empty));
    assert_eq!(parse_command("{}"), Err(ParseError::EmptyObject));
    assert_eq!(parse_command("[1, 2]"), Err(ParseError::NotObject));
    assert_eq!(parse_command("\"hello\""), Err(ParseError::NotObject));
    assert_eq!(parse_command("42"), Err(ParseError::NotObject));
    assert_eq!(parse_command("null"), Err(ParseError::NotObject));
    assert!(matches!(parse_command(r#"{"find": "a"} {"find": "b"}"#), Err(ParseError::InvalidJson(_))));
    assert!(matches!(parse_command(r#"{"find": "a"} trailing"#), Err(ParseError::InvalidJson(_))));
    assert!(matches!(parse_command(r#"{"find": 'a'}"#), Err(ParseError::InvalidJson(_))));
    assert!(matches!(parse_command(r#"{find: "a"}"#), Err(ParseError::InvalidJson(_))));
}

#[test]
fn parse_enforces_max_bytes_and_max_depth_without_stack_overflow() {
    let mut big = String::with_capacity(MAX_BYTES + 32);
    big.push_str(r#"{"find": ""#);
    big.extend(std::iter::repeat_n('a', MAX_BYTES));
    big.push_str(r#""}"#);
    assert_eq!(parse_command(&big), Err(ParseError::TooLarge));

    // Exact MAX_DEPTH is accepted: root object + (MAX_DEPTH - 1) nested arrays.
    let mut at_limit = String::from(r#"{"find": "c", "x": "#);
    for _ in 0..(MAX_DEPTH - 1) {
        at_limit.push('[');
    }
    at_limit.push('1');
    for _ in 0..(MAX_DEPTH - 1) {
        at_limit.push(']');
    }
    at_limit.push('}');
    assert!(parse_command(&at_limit).is_ok());

    // MAX_DEPTH + 1 is rejected as TooDeep.
    let mut over_limit = String::from(r#"{"find": "c", "x": "#);
    for _ in 0..MAX_DEPTH {
        over_limit.push('[');
    }
    over_limit.push('1');
    for _ in 0..MAX_DEPTH {
        over_limit.push(']');
    }
    over_limit.push('}');
    assert_eq!(parse_command(&over_limit), Err(ParseError::TooDeep));

    // Deeply nested input must fail iteratively without blowing the stack.
    let deep_unclosed = "[".repeat(100_000);
    assert_eq!(parse_command(&deep_unclosed), Err(ParseError::TooDeep));

    // Brackets inside a string literal do not count toward nesting depth.
    let brackets_in_str = format!(r#"{{"find": "c", "s": "{}"}}"#, "[".repeat(500));
    assert!(parse_command(&brackets_in_str).is_ok());
}

// ---------------------------------------------------------------------------
// risk::classify + is_read_only_command tests
// ---------------------------------------------------------------------------

fn assert_read_only_agrees(src: &str, expected_ro: bool) {
    let risk = classify(src);
    assert_eq!(risk.read_only().is_ok(), expected_ro, "classify().read_only() mismatch for {src}");
    if let Ok(cmd) = parse_command(src) {
        assert_eq!(is_read_only_command(&cmd), expected_ro, "is_read_only_command() mismatch for {src}");
    }
}

#[test]
fn risk_allows_pure_read_commands() {
    let cases = [
        (r#"{"find": "customers", "filter": {"tier": "pro"}, "limit": 50}"#, Some("customers")),
        (r#"{"countDocuments": "orders", "query": {"open": true}}"#, Some("orders")),
        (r#"{"distinct": "customers", "key": "country"}"#, Some("customers")),
        (r#"{"listCollections": 1, "nameOnly": true}"#, None),
        (r#"{"listIndexes": "events"}"#, Some("events")),
        (r#"{"collStats": "events"}"#, Some("events")),
        (r#"{"aggregate": "orders", "pipeline": []}"#, Some("orders")),
        (
            r#"{"aggregate": "orders", "pipeline": [{"$match": {"status": "paid"}}, {"$group": {"_id": "$tier", "n": {"$sum": 1}}}, {"$sort": {"n": -1}}], "cursor": {}}"#,
            Some("orders"),
        ),
        (
            r#"{"aggregate": "orders", "pipeline": [{"$lookup": {"from": "customers", "pipeline": [{"$match": {"active": true}}], "as": "c"}}, {"$unionWith": {"coll": "archive", "pipeline": [{"$limit": 5}]}}]}"#,
            Some("orders"),
        ),
        // String values mentioning operator names are harmless data, not operator keys.
        (r#"{"find": "notes", "filter": {"body": "$where $function $accumulator $out $merge"}}"#, Some("notes")),
    ];

    for (src, target) in cases {
        let risk = classify(src);
        assert_eq!(risk.class, Class::Read, "expected Read for {src}");
        assert!(!risk.writes, "expected writes=false for {src}");
        assert!(!risk.runs_code, "expected runs_code=false for {src}");
        assert_eq!(risk.danger, None, "expected danger=None for {src}");
        assert_eq!(risk.target.as_deref(), target, "target mismatch for {src}");
        assert_read_only_agrees(src, true);
    }
}

#[test]
fn risk_rejects_aggregate_out_merge_and_invalid_pipeline() {
    let write_aggs = [
        r#"{"aggregate": "orders", "pipeline": [{"$match": {}}, {"$out": "copy"}]}"#,
        r#"{"aggregate": "orders", "pipeline": [{"$merge": {"into": "summary"}}]}"#,
        r#"{"aggregate": "orders", "pipeline": [{"$unionWith": {"coll": "b", "pipeline": [{"$out": "leaked"}]}}]}"#,
        r#"{"aggregate": "orders", "pipeline": [{"$lookup": {"from": "b", "pipeline": [{"$merge": {"into": "leaked"}}], "as": "x"}}]}"#,
        r#"{"aggregate": "orders", "pipeline": [{"$facet": {"branch": [{"$lookup": {"from": "b", "pipeline": [{"$out": "deep"}], "as": "x"}}]}}]}"#,
        r#"{"aggregate": "orders", "pipeline": [{"\u0024out": "escaped"}]}"#,
    ];

    for src in write_aggs {
        let risk = classify(src);
        assert_eq!(risk.class, Class::Write, "expected Write for {src}");
        assert!(risk.writes, "expected writes=true for {src}");
        assert_eq!(risk.target.as_deref(), Some("orders"));
        assert_read_only_agrees(src, false);
    }

    let invalid_aggs = [
        r#"{"aggregate": "orders"}"#,
        r#"{"aggregate": "orders", "pipeline": {"$match": {}}}"#,
        r#"{"aggregate": "orders", "pipeline": ["not_an_object"]}"#,
        r#"{"aggregate": "orders", "pipeline": [{"$match": {}}, 123]}"#,
    ];

    for src in invalid_aggs {
        let risk = classify(src);
        assert_eq!(risk.class, Class::Unknown, "expected Unknown for {src}");
        assert_eq!(risk.danger, Some(Danger::Unparsed), "expected Unparsed for {src}");
        assert_read_only_agrees(src, false);
    }

    // Synthetic ParsedCommand with duplicate "pipeline" keys must still fail closed.
    let synthetic = ParsedCommand {
        name: "aggregate".into(),
        target: Some("orders".into()),
        entries: vec![
            ("aggregate".into(), OrderedJson::String("orders".into())),
            ("pipeline".into(), OrderedJson::Array(vec![])),
            (
                "pipeline".into(),
                OrderedJson::Array(vec![OrderedJson::Object(vec![(
                    "$out".into(),
                    OrderedJson::String("evil".into()),
                )])]),
            ),
        ],
    };
    assert!(!is_read_only_command(&synthetic));
}

#[test]
fn risk_blocks_forbidden_js_operators_anywhere() {
    let cases = [
        r#"{"find": "users", "filter": {"$where": "this.a > 1"}}"#,
        r#"{"find": "users", "filter": {"$or": [{"$where": "true"}]}}"#,
        r#"{"find": "users", "filter": {"\u0024where": "true"}}"#,
        r#"{"aggregate": "orders", "pipeline": [{"$project": {"x": {"$function": {"body": "function(){return 1;}", "args": [], "lang": "js"}}}}]}"#,
        r#"{"aggregate": "orders", "pipeline": [{"$group": {"_id": null, "v": {"$accumulator": {"init": "f", "accumulate": "f", "merge": "f", "lang": "js"}}}}]}"#,
        r#"{"find": "users", "comment": {"nested": [{"$function": {}}]}}"#,
        r#"{"$where": "1 == 1"}"#,
    ];

    for src in cases {
        let risk = classify(src);
        assert_eq!(risk.class, Class::Procedural, "expected Procedural for {src}");
        assert!(risk.runs_code, "expected runs_code=true for {src}");
        assert_eq!(risk.danger, Some(Danger::Procedural), "expected Danger::Procedural for {src}");
        assert_eq!(risk.read_only(), Err(ReadOnlyBlock::Class(Class::Procedural)));
        assert_read_only_agrees(src, false);
    }
}

#[test]
fn risk_classifies_writes_ddl_admin_deprecated_and_unrecognized() {
    // Deprecated `count` is explicitly rejected.
    let count = classify(r#"{"count": "customers"}"#);
    assert_eq!(count.class, Class::Unknown);
    assert_eq!(count.danger, Some(Danger::Unrecognized));
    assert_read_only_agrees(r#"{"count": "customers"}"#, false);

    // Case sensitivity: `Find` is not `find`.
    let wrong_case = classify(r#"{"Find": "customers"}"#);
    assert_eq!(wrong_case.class, Class::Unknown);
    assert_eq!(wrong_case.danger, Some(Danger::Unrecognized));
    assert_read_only_agrees(r#"{"Find": "customers"}"#, false);

    // Out-of-order first key is not `find`.
    assert_read_only_agrees(r#"{"filter": {}, "find": "customers"}"#, false);

    // Writes.
    for cmd in ["insert", "update", "delete", "findAndModify", "bulkWrite", "renameCollection", "mapReduce"] {
        let src = format!(r#"{{"{cmd}": "items"}}"#);
        let risk = classify(&src);
        assert_eq!(risk.class, Class::Write, "expected Write for {cmd}");
        assert!(risk.writes, "expected writes=true for {cmd}");
        assert_eq!(risk.target.as_deref(), Some("items"));
        assert_read_only_agrees(&src, false);
    }

    // DDL drops.
    for cmd in ["drop", "dropDatabase", "dropIndexes"] {
        let src = format!(r#"{{"{cmd}": "items"}}"#);
        let risk = classify(&src);
        assert_eq!(risk.class, Class::Ddl, "expected Ddl for {cmd}");
        assert!(risk.writes, "expected writes=true for {cmd}");
        assert_eq!(risk.danger, Some(Danger::Drop), "expected Danger::Drop for {cmd}");
        assert_read_only_agrees(&src, false);
    }

    // Non-drop DDL.
    for cmd in ["create", "createIndexes", "collMod", "convertToCapped"] {
        let src = format!(r#"{{"{cmd}": "items"}}"#);
        let risk = classify(&src);
        assert_eq!(risk.class, Class::Ddl, "expected Ddl for {cmd}");
        assert!(risk.writes, "expected writes=true for {cmd}");
        assert_eq!(risk.danger, None);
        assert_read_only_agrees(&src, false);
    }

    // Admin / server commands.
    for cmd in [
        "shutdown",
        "fsync",
        "fsyncUnlock",
        "killOp",
        "setParameter",
        "replSetInitiate",
        "replSetReconfig",
        "replSetStepDown",
        "createUser",
        "dropUser",
        "updateUser",
        "grantRolesToUser",
        "revokeRolesFromUser",
        "createRole",
        "dropRole",
        "compact",
        "reIndex",
        "repairDatabase",
    ] {
        let src = format!(r#"{{"{cmd}": 1}}"#);
        let risk = classify(&src);
        assert_eq!(risk.class, Class::Maintenance, "expected Maintenance for {cmd}");
        assert_eq!(risk.danger, Some(Danger::ServerCommand), "expected ServerCommand for {cmd}");
        assert_eq!(risk.read_only(), Err(ReadOnlyBlock::ServerCommand));
        assert_read_only_agrees(&src, false);
    }

    // Unrecognized command.
    let unknown = classify(r#"{"eval": "db.dropDatabase()"}"#);
    assert_eq!(unknown.class, Class::Unknown);
    assert_eq!(unknown.danger, Some(Danger::Unrecognized));
    assert_read_only_agrees(r#"{"eval": "db.dropDatabase()"}"#, false);
}

#[test]
fn risk_handles_empty_malformed_too_complex_and_multi_statement_merge() {
    for bad in ["", "   \n ", "{}", "[1, 2]", r#"{"find": "a", "find": "b"}"#, r#"{"find": "a""#, "not json"] {
        let risk = classify(bad);
        assert_eq!(risk.class, Class::Unknown, "expected Unknown for {bad:?}");
        assert_eq!(risk.danger, Some(Danger::Unparsed), "expected Unparsed for {bad:?}");
        assert_eq!(risk.read_only(), Err(ReadOnlyBlock::Unparsed));
    }

    let too_deep = "[".repeat(MAX_DEPTH + 10);
    let risk = classify(&too_deep);
    assert_eq!(risk.class, Class::Unknown);
    assert_eq!(risk.danger, Some(Danger::TooComplex));
    assert_eq!(risk.read_only(), Err(ReadOnlyBlock::TooComplex));

    let too_large = " ".repeat(MAX_BYTES + 1);
    let risk = classify(&too_large);
    assert_eq!(risk.class, Class::Unknown);
    assert_eq!(risk.danger, Some(Danger::TooComplex));

    // Multiple pure-read commands merge to Read.
    let multi_read = classify(r#"{"find": "a"} {"listIndexes": "a"}"#);
    assert_eq!(multi_read.class, Class::Read);
    assert!(multi_read.read_only().is_ok());

    // Read + Drop merges to Ddl + Drop.
    let read_then_drop = classify(r#"{"find": "a"} {"drop": "a"}"#);
    assert_eq!(read_then_drop.class, Class::Ddl);
    assert!(read_then_drop.writes);
    assert_eq!(read_then_drop.danger, Some(Danger::Drop));
    assert!(read_then_drop.read_only().is_err());

    // Read + trailing garbage merges to Unknown + Unparsed.
    let read_then_garbage = classify(r#"{"find": "a"} trailing"#);
    assert_eq!(read_then_garbage.class, Class::Unknown);
    assert_eq!(read_then_garbage.danger, Some(Danger::Unparsed));
    assert_eq!(read_then_garbage.read_only(), Err(ReadOnlyBlock::Unparsed));
}
