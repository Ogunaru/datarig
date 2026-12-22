use super::*;
use crate::sql::dialect::DollarQuotes;

const PG: Dialect = Dialect::Postgres;

fn col(name: &str, kind: Kind) -> Column<'_> {
    Column { name, kind }
}

/// id (number), name (text), note (text), ok (bool), doc (json).
fn cols() -> Vec<Column<'static>> {
    vec![
        col("id", Kind::Number),
        col("name", Kind::Text),
        col("note", Kind::Text),
        col("ok", Kind::Bool),
        col("doc", Kind::Json),
    ]
}

fn rows() -> Vec<Row<'static>> {
    vec![
        vec![Some("1"), Some("陳大文 🐘"), None, Some("true"), Some(r#"{"a": [1, 2]}"#)],
        vec![Some("-2.5"), Some(""), Some("tab\there\nnew \"line\""), Some("false"), None],
        vec![Some("NaN"), Some("O'Reilly, Inc."), Some("a|b\\c"), None, Some("not json")],
    ]
}

#[test]
fn kinds_come_from_the_column_type() {
    assert_eq!(Kind::of("int8", true, false), Kind::Number);
    assert_eq!(Kind::of("jsonb", false, true), Kind::Json);
    assert_eq!(Kind::of("bool", false, false), Kind::Bool);
    assert_eq!(Kind::of("text", false, false), Kind::Text);
    assert_eq!(Kind::of("bytea", false, false), Kind::Text);
}

/// A text column its table's catalogue says holds JSON documents (MariaDB's JSON) is written as
/// JSON; its kind stays text. Unmarked, or of another kind, it is what its kind says; a value of
/// it that does not parse is written as a string.
#[test]
fn a_text_column_marked_json_is_json() {
    let text =
        |json: bool| ColumnMeta { json, ..ColumnMeta::new("doc".into(), "longtext".into(), ValueKind::Text, None) };
    assert_eq!(Kind::of_column(&text(true)), Kind::Json);
    assert_eq!(Kind::of_column(&text(false)), Kind::Text);
    let int = ColumnMeta { json: true, ..ColumnMeta::new("n".into(), "int".into(), ValueKind::Integer, None) };
    assert_eq!(Kind::of_column(&int), Kind::Number, "only a text column is read so");
    let doc = [col("doc", Kind::of_column(&text(true)))];
    let rows = [vec![Some(r#"{"a": [1, 2]}"#)], vec![Some("not json")], vec![None]];
    assert_eq!(json(&doc, &rows), "[\n  {\"doc\": {\"a\": [1, 2]}},\n  {\"doc\": \"not json\"},\n  {\"doc\": null}\n]");
}

#[test]
fn tsv_quotes_tabs_newlines_and_quotes_and_leaves_null_empty() {
    assert_eq!(
        tsv(&cols(), &rows(), true),
        "id\tname\tnote\tok\tdoc\n\
         1\t陳大文 🐘\t\ttrue\t{\"a\": [1, 2]}\n\
         -2.5\t\t\"tab\there\nnew \"\"line\"\"\"\tfalse\t\n\
         NaN\tO'Reilly, Inc.\ta|b\\c\t\tnot json"
    );
    assert_eq!(tsv(&cols()[1..2], &[vec![Some("\"quoted\" start")]], false), "\"\"\"quoted\"\" start\"");
    assert_eq!(tsv(&cols()[..1], &[vec![Some("7")]], false), "7", "one cell, no header");
}

#[test]
fn csv_follows_rfc_4180_and_tells_null_from_empty() {
    assert_eq!(
        csv(&cols(), &rows(), true),
        "id,name,note,ok,doc\n\
         1,陳大文 🐘,,true,\"{\"\"a\"\": [1, 2]}\"\n\
         -2.5,\"\",\"tab\there\nnew \"\"line\"\"\",false,\n\
         NaN,\"O'Reilly, Inc.\",a|b\\c,,not json"
    );
}

#[test]
fn json_keeps_types_embeds_json_and_names_duplicates() {
    assert_eq!(
        json(&cols(), &rows()),
        "[\n  {\"id\": 1, \"name\": \"陳大文 🐘\", \"note\": null, \"ok\": true, \"doc\": {\"a\": [1, 2]}},\n  \
         {\"id\": -2.5, \"name\": \"\", \"note\": \"tab\\there\\nnew \\\"line\\\"\", \"ok\": false, \"doc\": null},\n  \
         {\"id\": \"NaN\", \"name\": \"O'Reilly, Inc.\", \"note\": \"a|b\\\\c\", \"ok\": null, \"doc\": \"not json\"}\n]"
    );
    let dup = [col("id", Kind::Number), col("id", Kind::Number), col("id", Kind::Text)];
    assert_eq!(
        json(&dup, &[vec![Some("1"), Some("2"), Some("x")]]),
        "[\n  {\"id\": 1, \"id_2\": 2, \"id_3\": \"x\"}\n]"
    );
    assert_eq!(json(&dup, &[]), "[]");
    // Every output parses, with the values it had.
    let parsed: serde_json::Value = serde_json::from_str(&json(&cols(), &rows())).unwrap();
    assert_eq!(parsed[1]["note"], "tab\there\nnew \"line\"");
    assert_eq!(parsed[0]["name"], "陳大文 🐘");
}

#[test]
fn markdown_escapes_pipes_and_line_breaks() {
    assert_eq!(
        markdown(&cols(), &rows()),
        "| id | name | note | ok | doc |\n\
         | ---: | --- | --- | --- | --- |\n\
         | 1 | 陳大文 🐘 | NULL | true | {\"a\": [1, 2]} |\n\
         | -2.5 |  | tab\there<br>new \"line\" | false | NULL |\n\
         | NaN | O'Reilly, Inc. | a\\|b\\\\c | NULL | not json |"
    );
}

#[test]
fn only_plain_numbers_are_sql_numbers() {
    for n in ["0", "12", "-3", "1.5", ".5", "5.", "1e10", "-2.5E-3"] {
        assert!(sql_number(n), "{n}");
    }
    for n in ["", "-", ".", "NaN", "Infinity", "1,000", "1e", "0x1F", "+1", "1 2"] {
        assert!(!sql_number(n), "{n}");
    }
}

/// An identity column's value is written with PostgreSQL's `OVERRIDING SYSTEM VALUE`, where the
/// server needs it to take one; MySQL and MariaDB write the value alone.
#[test]
fn the_overriding_clause_is_written_where_the_engine_needs_it() {
    for d in every_engine() {
        for overriding in [true, false] {
            let t = Target::Table { schema: "s", name: "t", columns: vec!["id"], overriding };
            let sql = sql_insert(d, &t, &[col("id", Kind::Number)], &[vec![Some("7")]]);
            let want = match (d, overriding) {
                (Dialect::Postgres, true) => "INSERT INTO \"s\".\"t\" (\"id\") OVERRIDING SYSTEM VALUE VALUES (7);",
                (Dialect::Postgres, false) => "INSERT INTO \"s\".\"t\" (\"id\") VALUES (7);",
                (Dialect::MySql(_) | Dialect::MariaDb(_), _) => "INSERT INTO `s`.`t` (`id`) VALUES (7);",
                (Dialect::Sqlite, _) => "INSERT INTO \"s\".\"t\" (\"id\") VALUES (7);",
                (Dialect::Mssql, _) => "INSERT INTO [s].[t] ([id]) VALUES (7);",
            };
            assert_eq!(sql, want, "{d:?} {overriding}");
        }
    }
}

#[test]
fn sql_insert_writes_default_where_it_is_asked_to() {
    let t = Target::Table { schema: "s", name: "t", columns: vec!["a", "b"], overriding: false };
    let c = [col("a", Kind::Number), col("b", Kind::Text)];
    let rows = [vec![Some("1"), Some("x")], vec![Some("2"), None]];
    assert_eq!(
        sql_insert_with(PG, &t, &c, &rows, &|i, j| (i, j) == (0, 1)),
        "INSERT INTO \"s\".\"t\" (\"a\", \"b\") VALUES (1, DEFAULT);\n\
         INSERT INTO \"s\".\"t\" (\"a\", \"b\") VALUES (2, NULL);"
    );
}

#[test]
fn sql_insert_names_the_table_or_a_placeholder() {
    let target = Target::Table {
        schema: "shop",
        name: "order items",
        columns: vec!["id", "name", "note", "ok", "doc"],
        overriding: false,
    };
    assert_eq!(
        sql_insert(PG, &target, &cols(), &rows()),
        "INSERT INTO \"shop\".\"order items\" (\"id\", \"name\", \"note\", \"ok\", \"doc\") VALUES (1, '陳大文 🐘', NULL, true, '{\"a\": [1, 2]}');\n\
         INSERT INTO \"shop\".\"order items\" (\"id\", \"name\", \"note\", \"ok\", \"doc\") VALUES (-2.5, '', 'tab\there\nnew \"line\"', false, NULL);\n\
         INSERT INTO \"shop\".\"order items\" (\"id\", \"name\", \"note\", \"ok\", \"doc\") VALUES ('NaN', 'O''Reilly, Inc.', E'a|b\\\\c', NULL, 'not json');"
    );
    let aliased = Target::Table { schema: "s", name: "t", columns: vec!["real_name"], overriding: false };
    assert_eq!(
        sql_insert(PG, &aliased, &[col("alias", Kind::Text)], &[vec![Some("x")]]),
        "INSERT INTO \"s\".\"t\" (\"real_name\") VALUES ('x');",
        "the table's column names, not the aliases"
    );
    assert_eq!(
        sql_insert(PG, &Target::Unknown, &[col("n", Kind::Text)], &[vec![Some("\\x0102")]]),
        "INSERT INTO <table> (\"n\") VALUES (E'\\\\x0102');",
        "bytea as its hex input form"
    );
    assert_eq!(sql_insert(PG, &Target::Unknown, &[col("n", Kind::Text)], &[]), "");
    assert_eq!(
        sql_insert(
            PG,
            &Target::Unknown,
            &[col("f", Kind::Number)],
            &[vec![Some("-0")], vec![Some("-0.0e0")], vec![Some("0")]]
        ),
        "INSERT INTO <table> (\"f\") VALUES ('-0');\nINSERT INTO <table> (\"f\") VALUES ('-0.0e0');\nINSERT INTO <table> (\"f\") VALUES (0);",
        "a float's negative zero keeps its sign"
    );
    // An identity column that is GENERATED ALWAYS takes a value only with OVERRIDING SYSTEM VALUE.
    let identity = Target::Table { schema: "s", name: "t", columns: vec!["id"], overriding: true };
    assert_eq!(
        sql_insert(PG, &identity, &[col("id", Kind::Number)], &[vec![Some("7")]]),
        "INSERT INTO \"s\".\"t\" (\"id\") OVERRIDING SYSTEM VALUE VALUES (7);"
    );
}

#[test]
fn json_numbers_keep_every_digit_and_special_values_are_strings() {
    let n = [col("n", Kind::Number)];
    let one = |v: &str| json(&n, &[vec![Some(v)]]);
    for exact in [
        "1234567890123456789012345678901234567890.123456789",
        "9007199254740993",
        "-9223372036854775808",
        "18446744073709551616",
        "0.10000000000000000000000000000000000001",
        "1.7976931348623157e+308",
        "1e-300",
        "0",
        "-0.5",
        "1234.50",
    ] {
        assert_eq!(one(exact), format!("[\n  {{\"n\": {exact}}}\n]"), "{exact}");
    }
    for special in ["NaN", "Infinity", "-Infinity", "$1,234.00", "+1", "01", "1.", ".5", "1e", "0x10", ""] {
        assert_eq!(one(special), format!("[\n  {{\"n\": \"{special}\"}}\n]"), "{special}");
    }
    let doc = [col("doc", Kind::Json)];
    assert_eq!(
        json(&doc, &[vec![Some(r#"{"big": 123456789012345678901234567890.5, "i": 9007199254740993}"#)]]),
        "[\n  {\"doc\": {\"big\": 123456789012345678901234567890.5, \"i\": 9007199254740993}}\n]",
        "numbers inside json keep their digits too"
    );
    // The output still parses as JSON.
    let v: serde_json::Value =
        serde_json::from_str(&one("1234567890123456789012345678901234567890.123456789")).unwrap();
    assert!(v[0]["n"].is_number());
}

#[test]
fn arrays_nest_in_json_and_stay_literals_elsewhere() {
    assert_eq!(Kind::of("int4[]", false, false), Kind::Array(Element::Number));
    assert_eq!(Kind::of("text[]", false, false), Kind::Array(Element::Text));
    assert_eq!(Kind::of("bool[]", false, false), Kind::Array(Element::Bool));
    assert_eq!(Kind::of("jsonb[]", false, false), Kind::Array(Element::Json));
    assert_eq!(Kind::of("box[]", false, false), Kind::Text);
    let one = |kind: Kind, v: &str| json(&[col("a", kind)], &[vec![Some(v)]]);
    let n = Kind::Array(Element::Number);
    assert_eq!(one(n, "{{1,2},{3,NULL}}"), "[\n  {\"a\": [[1,2],[3,null]]}\n]");
    assert_eq!(one(n, "{{{1},{2}},{{3},{4}}}"), "[\n  {\"a\": [[[1],[2]],[[3],[4]]]}\n]");
    assert_eq!(one(n, "{}"), "[\n  {\"a\": []}\n]");
    assert_eq!(
        one(n, "{1.5,NaN,123456789012345678901234567890}"),
        "[\n  {\"a\": [1.5,\"NaN\",123456789012345678901234567890]}\n]"
    );
    assert_eq!(one(n, "[0:1]={7,8}"), "[\n  {\"a\": \"[0:1]={7,8}\"}\n]", "bounds: the literal as a string");
    let t = Kind::Array(Element::Text);
    assert_eq!(
        one(t, r#"{{"a b","q\"uote"},{"back\\slash",NULL},{"NULL",""}}"#),
        "[\n  {\"a\": [[\"a b\",\"q\\\"uote\"],[\"back\\\\slash\",null],[\"NULL\",\"\"]]}\n]"
    );
    assert_eq!(one(Kind::Array(Element::Bool), "{t,f,true}"), "[\n  {\"a\": [true,false,true]}\n]");
    assert_eq!(one(Kind::Array(Element::Json), r#"{"{\"k\": 1}",NULL}"#), "[\n  {\"a\": [{\"k\": 1},null]}\n]");
    assert_eq!(one(n, "{1,2"), "[\n  {\"a\": \"{1,2\"}\n]", "not an array literal: a string");
    // Every other format writes the literal, which PostgreSQL reads back.
    let c = [col("a", n)];
    let r = [vec![Some("{{1,2},{3,4}}")]];
    assert_eq!(csv(&c, &r, false), "\"{{1,2},{3,4}}\"");
    assert_eq!(tsv(&c, &r, false), "{{1,2},{3,4}}");
    assert_eq!(sql_insert(PG, &Target::Unknown, &c, &r), "INSERT INTO <table> (\"a\") VALUES ('{{1,2},{3,4}}');");
}

#[test]
fn a_writer_fed_in_chunks_writes_the_same_text() {
    let c = cols();
    let all = rows();
    let target =
        Target::Table { schema: "s", name: "t", columns: c.iter().map(|c| c.name).collect(), overriding: false };
    let update = UpdateTarget { schema: "s", name: "t", set: vec![(1, "name"), (2, "note")], keys: vec![(0, "id")] };
    let formats = [
        (Format::Tsv { header: true }, tsv(&c, &all, true), tsv(&c, &[], true)),
        (Format::Tsv { header: false }, tsv(&c, &all, false), tsv(&c, &[], false)),
        (Format::Csv { header: true }, csv(&c, &all, true), csv(&c, &[], true)),
        (Format::Csv { header: false }, csv(&c, &all, false), csv(&c, &[], false)),
        (Format::Json, json(&c, &all), json(&c, &[])),
        (Format::Markdown, markdown(&c, &all), markdown(&c, &[])),
        (Format::Sql(PG, target.clone()), sql_insert(PG, &target, &c, &all), sql_insert(PG, &target, &c, &[])),
        (Format::JsonPretty, json_pretty(&c, &all), json_pretty(&c, &[])),
        (Format::List, comma_list(&all), comma_list(&[])),
        (Format::Html, html(&c, &all), html(&c, &[])),
        (Format::Xml, xml(&c, &all), xml(&c, &[])),
        (Format::Update(PG, update.clone()), sql_update(PG, &update, &c, &all), sql_update(PG, &update, &c, &[])),
    ];
    for (format, whole, empty) in formats {
        for chunk in 1..=all.len() + 1 {
            let mut w = Writer::new(format.clone(), &c);
            for part in all.chunks(chunk) {
                w.rows(part);
                w.rows(&[]);
            }
            assert_eq!(w.count(), all.len());
            assert_eq!(w.finish(), whole, "{format:?} in chunks of {chunk}");
        }
        assert_eq!(Writer::new(format.clone(), &c).finish(), empty, "{format:?} without rows");
    }
}

// ── ─────────────────────────────────────────────────────────

#[test]
fn a_comma_list_flattens_rows_left_to_right() {
    assert_eq!(comma_list(&[vec![Some("a")], vec![Some("b")], vec![None]]), "a, b, NULL");
    assert_eq!(comma_list(&[vec![Some("1"), Some("x")], vec![Some("2"), Some("中文 🐘")]]), "1, x, 2, 中文 🐘");
    assert_eq!(comma_list(&[]), "");
}

#[test]
fn pretty_json_indents_and_keeps_every_token() {
    let c = [col("n", Kind::Number), col("doc", Kind::Json), col("s", Kind::Text)];
    let one = [vec![Some("12345678901234567890.5"), Some(r#"{"a":[1, {}], "b": "x, y: {z}"}"#), Some("改\n行")]];
    assert_eq!(
        json_pretty(&c, &one),
        "[\n  {\n    \"n\": 12345678901234567890.5,\n    \"doc\": {\n      \"a\": [\n        1,\n        {}\n      ],\n      \
         \"b\": \"x, y: {z}\"\n    },\n    \"s\": \"改\\n行\"\n  }\n]"
    );
    assert_eq!(json_pretty(&c, &[]), "[]");
    // Still the same JSON.
    let a: serde_json::Value = serde_json::from_str(&json_pretty(&cols(), &rows())).unwrap();
    let b: serde_json::Value = serde_json::from_str(&json(&cols(), &rows())).unwrap();
    assert_eq!(a, b);
}

#[test]
fn html_escapes_everything_and_marks_null() {
    assert_eq!(html_text(r#"<a href="x">&'</a>"#), "&lt;a href=&quot;x&quot;&gt;&amp;&#39;&lt;/a&gt;");
    assert_eq!(html_text("a\r\nb\nc\rd"), "a<br>b<br>c<br>d");
    // Control characters HTML does not allow (they were left raw).
    assert_eq!(
        html_text("a\u{0}b\u{1}c\u{1b}[31md\u{7f}e\u{85}f\u{FFFF}g\th"),
        "a\u{FFFD}b\u{FFFD}c\u{FFFD}[31md\u{FFFD}e\u{FFFD}f\u{FFFD}g\th"
    );
    let c = [col("名前 <x>", Kind::Text), col("n", Kind::Number)];
    let rows = [vec![Some("陳大文 🐘 & co"), None], vec![Some(""), Some("1")]];
    assert_eq!(
        html(&c, &rows),
        "<table>\n  <thead>\n    <tr><th>名前 &lt;x&gt;</th><th>n</th></tr>\n  </thead>\n  <tbody>\n    \
         <tr><td>陳大文 🐘 &amp; co</td><td>NULL</td></tr>\n    <tr><td></td><td>1</td></tr>\n  </tbody>\n</table>"
    );
}

#[test]
fn xml_escapes_everything_and_tells_null_from_empty() {
    assert_eq!(xml_text("<&>\"'"), "&lt;&amp;&gt;&quot;&apos;");
    assert_eq!(xml_text("a\tb\nc\rd"), "a\tb\nc&#13;d", "tab and newline kept, CR as a reference");
    assert_eq!(xml_text("bell\u{7}nul\u{0}"), "bell\u{FFFD}nul\u{FFFD}", "no XML 1.0 form: U+FFFD");
    let c = [col("a\"b", Kind::Text), col("note", Kind::Text)];
    let rows = [vec![Some("中文 🐘"), None], vec![Some("x<y"), Some("")]];
    assert_eq!(
        xml(&c, &rows),
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<rows>\n  <row>\n    <column name=\"a&quot;b\">中文 🐘</column>\n    \
         <column name=\"note\" null=\"true\"/>\n  </row>\n  <row>\n    <column name=\"a&quot;b\">x&lt;y</column>\n    \
         <column name=\"note\"></column>\n  </row>\n</rows>"
    );
    assert_eq!(xml(&c, &[]), "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<rows>\n</rows>");
}

#[test]
fn an_in_list_quotes_literals_skips_null_and_repeats_and_takes_one_column() {
    let text = [col("t", Kind::Text)];
    let rows = [vec![Some("O'Reilly")], vec![None], vec![Some("中文 🐘")], vec![Some("O'Reilly")], vec![Some("")]];
    assert_eq!(sql_in(PG, &text, &rows), Ok("('O''Reilly', '中文 🐘', '')".to_string()));
    let num = [col("n", Kind::Number)];
    assert_eq!(
        sql_in(PG, &num, &[vec![Some("1")], vec![Some("-2.5")], vec![Some("NaN")]]),
        Ok("(1, -2.5, 'NaN')".into())
    );
    assert_eq!(sql_in(PG, &[col("a", Kind::Text), col("b", Kind::Text)], &[]), Err(NotInList::SeveralColumns));
    assert_eq!(sql_in(PG, &text, &[vec![None]]), Err(NotInList::NoValues));
    assert_eq!(sql_in(PG, &text, &[]), Err(NotInList::NoValues));
}

#[test]
fn updates_set_the_other_columns_where_the_key_matches() {
    let c = [col("id", Kind::Number), col("name", Kind::Text), col("note", Kind::Text), col("k", Kind::Text)];
    let target = UpdateTarget {
        schema: "my s",
        name: "t\"x",
        set: vec![(1, "name"), (2, "note")],
        keys: vec![(0, "id"), (3, "k")],
    };
    let rows = [vec![Some("5"), Some("陳 'q'"), None, Some("a\nb")], vec![Some("6"), Some(""), Some("x"), Some("z")]];
    assert_eq!(
        sql_update(PG, &target, &c, &rows),
        "UPDATE \"my s\".\"t\"\"x\" SET \"name\" = '陳 ''q''', \"note\" = NULL WHERE \"id\" = 5 AND \"k\" = 'a\nb';\n\
         UPDATE \"my s\".\"t\"\"x\" SET \"name\" = '', \"note\" = 'x' WHERE \"id\" = 6 AND \"k\" = 'z';"
    );
    assert!(!sql_update(PG, &target, &c, &rows).contains("IS NULL"));
}

mod golden;

/// Bytes and bits are written as text is, in every format.
#[test]
fn bytes_and_bits_are_written_as_text() {
    let rows = [vec![Some("\\x0102ff")], vec![Some("0101")], vec![None], vec![Some("it's")]];
    let whole = |k: Kind| {
        let c = [col("b", k)];
        let target = Target::Table { schema: "s", name: "t", columns: vec!["b"], overriding: false };
        let update = UpdateTarget { schema: "s", name: "t", set: vec![(0, "b")], keys: vec![(0, "b")] };
        let formats = [
            Format::Tsv { header: true },
            Format::Csv { header: true },
            Format::Json,
            Format::JsonPretty,
            Format::Markdown,
            Format::Sql(PG, target),
            Format::List,
            Format::Html,
            Format::Xml,
            Format::Update(PG, update),
        ];
        let mut out: Vec<String> = formats
            .into_iter()
            .map(|f| {
                let mut w = Writer::new(f, &c);
                w.rows(&rows);
                w.finish()
            })
            .collect();
        out.push(format!("{:?}", sql_in(PG, &c, &rows)));
        out.extend(rows.iter().map(|r| sql_value(PG, k, r[0])));
        out
    };
    assert_eq!(whole(Kind::Bytes), whole(Kind::Text));
    assert_eq!(whole(Kind::Bit), whole(Kind::Text));
    assert_eq!(Kind::from(ValueKind::Bytes), Kind::Bytes);
    assert_eq!(Kind::from(ValueKind::Bit), Kind::Bit);
}

/// A dialect of each SQL engine, in the order of [`crate::engine::EngineId::ALL`].
fn every_engine() -> [Dialect; 5] {
    let all = [PG, MY, Dialect::MariaDb(crate::sql::dialect::MySqlMode::default()), Dialect::Sqlite, Dialect::Mssql];
    let sql_engines: Vec<_> =
        crate::engine::EngineId::ALL.iter().copied().filter(|e| e.spec().language.sql_dialect().is_some()).collect();
    assert_eq!(all.map(Dialect::engine).as_slice(), sql_engines.as_slice(), "one dialect of each SQL engine");
    all
}

const MY: Dialect = Dialect::MySql(crate::sql::dialect::MySqlMode {
    ansi_quotes: false,
    no_backslash_escapes: false,
    dollar_quotes: DollarQuotes::NotRead,
    ignore_space: false,
    foreign_charset: false,
});

/// MySQL's bytes (`0x…`) and bits (`b'…'`) are written as hexadecimal and bit literals;
/// strings read the same in every sql mode: as they are, or as their UTF-8 bytes when they hold
/// a backslash or a NUL. PostgreSQL's stay string literals.
#[test]
fn mysql_values_are_mysql_literals() {
    let plain = Dialect::MySql(crate::sql::dialect::MySqlMode { no_backslash_escapes: true, ..Default::default() });
    for d in [MY, plain] {
        assert_eq!(sql_value(d, Kind::Bytes, Some("0x00FF27")), "X'00FF27'");
        assert_eq!(sql_value(d, Kind::Bytes, Some("0x")), "X''");
        assert_eq!(sql_value(d, Kind::Bit, Some("b'0101'")), "b'0101'");
        assert_eq!(sql_value(d, Kind::Text, Some("it's")), "'it''s'");
        assert_eq!(sql_value(d, Kind::Text, Some("a\\b")), "_utf8mb4 X'615C62'");
        assert_eq!(sql_value(d, Kind::Text, Some("n\0")), "_utf8mb4 X'6E00'");
        assert_eq!(sql_value(d, Kind::Json, Some(r#"{"a": "b\\c"}"#)), "_utf8mb4 X'7B2261223A2022625C5C63227D'");
        assert_eq!(sql_value(d, Kind::Text, Some("é😀")), "'é😀'");
    }
    assert_eq!(sql_value(MY, Kind::Number, Some("18446744073709551615")), "18446744073709551615");
    assert_eq!(sql_value(PG, Kind::Bytes, Some("\\x00ff")), r"E'\\x00ff'");
    assert_eq!(sql_value(PG, Kind::Text, Some("a\\b")), r"E'a\\b'");
    let insert = sql_insert(
        MY,
        &Target::Table { schema: "shop", name: "t", columns: vec!["b", "n"], overriding: true },
        &[col("b", Kind::Bytes), col("n", Kind::Number)],
        &[vec![Some("0x41"), None]],
    );
    assert_eq!(insert, "INSERT INTO `shop`.`t` (`b`, `n`) VALUES (X'41', NULL);", "no OVERRIDING on MySQL");
}

fn sqlc<'a>(name: &'a str, type_name: &'a str, kind: crate::driver::ValueKind) -> SqlColumn<'a> {
    SqlColumn {
        name,
        type_name,
        kind,
        auto_increment: false,
        ascii_whole_only: false,
        undecodable: false,
        may_be_cut: false,
    }
}

fn session(zone: &str, charset: &str) -> crate::driver::ReadIn {
    crate::driver::ReadIn::Values(crate::driver::SessionValues { time_zone: zone.into(), charset: charset.into() })
}

/// MySQL's `FLOAT` is sent rounded (`16777215` shows as `16777200`): its column is refused, by
/// name; `DOUBLE` is sent whole.
#[test]
fn a_mysql_float_is_not_copied_as_sql() {
    use crate::driver::ValueKind as V;
    let utf8 = session("+00:00", "utf8mb4");
    let cols = [sqlc("id", "int", V::Integer), sqlc("ratio", "float", V::Float)];
    assert_eq!(sql_cells(MY, &cols, &utf8, None), Err(Refused { column: "ratio".into(), why: NotWhole::Float }));
    let unsigned = [sqlc("r", "float unsigned", V::Float)];
    assert!(sql_cells(MY, &unsigned, &utf8, None).is_err());
    let double = [sqlc("d", "double", V::Float)];
    assert_eq!(sql_cells(MY, &double, &utf8, None).unwrap().cell(0, "1.2345678").unwrap(), "1.2345678");
    assert!(
        sql_cells(PG, &cols, &crate::driver::ReadIn::Unknown, None).is_ok(),
        "PostgreSQL's float4 is text the driver writes whole"
    );
}

/// A `TIMESTAMP` is copied with the offset of the session's zone when that is fixed, and is
/// refused, naming the zone, when it is not (a time in the hour a clock goes back is two
/// instants).
#[test]
fn a_mysql_timestamp_is_copied_with_its_offset_or_refused() {
    use crate::driver::ValueKind as V;
    let ts = [sqlc("at", "timestamp", V::TimestampTz)];
    let cells = |zone: &str, server: Option<&str>| sql_cells(MY, &ts, &session(zone, "utf8mb4"), server);
    let utc = cells("+00:00", None).unwrap();
    assert_eq!(utc.cell(0, "2024-10-27 00:30:00").unwrap(), "2024-10-27 00:30:00+00:00");
    assert_eq!(utc.cell(0, "2024-10-27 00:30:00.500").unwrap(), "2024-10-27 00:30:00.500+00:00");
    assert_eq!(utc.cell(0, "0000-00-00 00:00:00").unwrap(), "0000-00-00 00:00:00", "no instant, no offset");
    assert_eq!(cells("-03:30", None).unwrap().cell(0, "2024-01-01 00:00:00").unwrap(), "2024-01-01 00:00:00-03:30");
    assert_eq!(cells("+5:30", None).unwrap().cell(0, "2024-01-01 00:00:00").unwrap(), "2024-01-01 00:00:00+05:30");
    assert!(cells("SYSTEM", Some("UTC")).is_ok());
    for (zone, server) in [("Europe/Berlin", None), ("SYSTEM", Some("CET")), ("SYSTEM", None)] {
        assert_eq!(
            cells(zone, server),
            Err(Refused { column: "at".into(), why: NotWhole::TimeZone(zone.into()) }),
            "{zone} {server:?}"
        );
    }
    let unknown = sql_cells(MY, &ts, &crate::driver::ReadIn::Unknown, None);
    assert_eq!(unknown, Err(Refused { column: "at".into(), why: NotWhole::SessionUnknown }));
    // A DATETIME has no zone.
    let dt = [sqlc("dt", "datetime", V::Timestamp)];
    assert_eq!(
        sql_cells(MY, &dt, &crate::driver::ReadIn::Unknown, None).unwrap().cell(0, "2024-10-27 02:30:00").unwrap(),
        "2024-10-27 02:30:00"
    );
}

/// Text read in a character set that is not UTF-8 is not the text: refused. With UTF-8, a text
/// that looks like bytes (`0xE9`) is text. Bytes and bits must be in the driver's form; an
/// `AUTO_INCREMENT` 0 is refused.
#[test]
fn only_whole_values_are_written_as_sql() {
    use crate::driver::ValueKind as V;
    let cols = [sqlc("t", "varchar", V::Text), sqlc("b", "varbinary", V::Bytes), sqlc("n", "int", V::Integer)];
    let latin1 = sql_cells(MY, &cols, &session("+00:00", "latin1"), None).unwrap();
    assert_eq!(latin1.cell(0, "abc"), Err(Refused { column: "t".into(), why: NotWhole::Charset("latin1".into()) }));
    assert_eq!(latin1.cell(2, "7").unwrap(), "7", "numbers are numbers in any character set");
    let utf8 = sql_cells(MY, &cols, &session("+00:00", "utf8mb4"), None).unwrap();
    assert_eq!(utf8.cell(0, "0xE9").unwrap(), "0xE9");
    assert_eq!(utf8.cell(1, "0x00FF").unwrap(), "0x00FF");
    assert_eq!(utf8.cell(1, "0x0"), Err(Refused { column: "b".into(), why: NotWhole::NotShownWhole }));
    let auto = [SqlColumn { auto_increment: true, ..sqlc("id", "int", V::Integer) }];
    let auto = sql_cells(MY, &auto, &session("+00:00", "utf8mb4"), None).unwrap();
    assert_eq!(auto.cell(0, "0"), Err(Refused { column: "id".into(), why: NotWhole::AutoIncrementZero }));
    assert_eq!(auto.cell(0, "7").unwrap(), "7");
    let pg = sql_cells(PG, &cols, &crate::driver::ReadIn::Unknown, None).unwrap();
    assert_eq!(pg.cell(1, "anything").unwrap(), "anything");
}

/// A value of a column past the last one the rules were made for is refused, with no column to
/// name, on every engine; no column refuses every value there either.
#[test]
fn a_cell_past_the_last_column_is_refused() {
    use crate::driver::ValueKind as V;
    let cols = [sqlc("t", "varchar", V::Text), sqlc("n", "int", V::Integer)];
    let past = Err(Refused { column: String::new(), why: NotWhole::NotShownWhole });
    for d in every_engine() {
        let cells = sql_cells(d, &cols, &session("+00:00", "utf8mb4"), None).unwrap();
        assert_eq!(cells.cell(1, "7").unwrap(), "7", "{d:?}");
        assert_eq!(cells.cell(2, "7"), past, "{d:?}");
        assert_eq!(cells.column_refused(2), None, "{d:?}");
    }
}

#[test]
fn fixed_offsets_are_read_from_zone_names() {
    assert_eq!(fixed_offset("UTC", None).as_deref(), Some("+00:00"));
    assert_eq!(fixed_offset("SYSTEM", Some("GMT")).as_deref(), Some("+00:00"));
    assert_eq!(fixed_offset("+09:00", None).as_deref(), Some("+09:00"));
    // `Z` is no zone MySQL reports.
    for zone in ["Europe/Berlin", "+9", "+09:0", "KST", "+09:00:00", "", "Z"] {
        assert_eq!(fixed_offset(zone, None), None, "{zone}");
    }
}

/// A result is judged by what its pages were read in: a `TIMESTAMP` or a text read before the
/// session said, or across a change of its time zone or character set, is refused; numbers are
/// not.
#[test]
fn values_read_in_an_unknown_or_changed_session_are_refused() {
    use crate::driver::{ReadIn, SessionValues, ValueKind as V};
    let cols = [sqlc("at", "timestamp", V::TimestampTz)];
    let text = [sqlc("n", "int", V::Integer), sqlc("t", "varchar", V::Text)];
    for (read_in, why) in [(ReadIn::Unknown, NotWhole::SessionUnknown), (ReadIn::Changed, NotWhole::SessionChanged)] {
        assert_eq!(sql_cells(MY, &cols, &read_in, None), Err(Refused { column: "at".into(), why: why.clone() }));
        let cells = sql_cells(MY, &text, &read_in, None).unwrap();
        assert_eq!(cells.cell(0, "7").unwrap(), "7");
        assert_eq!(cells.cell(1, "x"), Err(Refused { column: "t".into(), why }));
    }
    let utc = SessionValues { time_zone: "+00:00".into(), charset: "utf8mb4".into() };
    let mut read = ReadIn::first(Some(&utc));
    read.page(Some(&utc));
    assert_eq!(read, ReadIn::Values(utc.clone()));
    read.page(Some(&SessionValues { time_zone: "Europe/Berlin".into(), ..utc.clone() }));
    assert_eq!(read, ReadIn::Changed);
    assert_eq!(ReadIn::first(None), ReadIn::Unknown);
}

/// SQLite writes a value only as what it holds. A form two kinds of value are shown in is
/// refused in every column (`0x…`: a blob, text that is not UTF-8 or text spelling it; `Inf`: a
/// float's infinity or the text), and so is a number in a column whose values are stored as they
/// come (`BLOB`, `ANY`, no type: the integer `1` or the text `'1'`), where no affinity converts it
/// back. Any other value is text, as no other kind is shown so: written as text, also `true`
/// and `false`, which the library reads bare as the integers 1 and 0.
#[test]
fn sqlite_writes_a_value_only_as_what_it_holds() {
    use crate::driver::{ColumnMeta, ReadIn, ValueKind as V};
    let d = Dialect::Sqlite;
    let values = ["0xABCD", "Inf", "-Inf", "1", "1.5", "1e300", "abc", "true", "NaN", "0xab", ""];
    let written = |c: SqlColumn| {
        let kind = Kind::of_column(&ColumnMeta::new(c.name.into(), c.type_name.into(), c.kind, None));
        let cells = sql_cells(d, &[c], &ReadIn::Unknown, None).unwrap();
        let each = values.iter().map(|v| match cells.cell(0, v) {
            Ok(taken) => sql_value(d, kind, Some(&taken)),
            Err(r) => format!("{:?}", r.why),
        });
        format!("{} {}: {}", c.name, c.type_name, each.collect::<Vec<_>>().join(" | "))
    };
    let got: Vec<String> = [
        sqlc("b", "BLOB", V::Bytes),
        sqlc("n", "", V::Other),
        sqlc("a", "ANY", V::Other),
        sqlc("r", "REAL", V::Float),
        sqlc("i", "INTEGER", V::Integer),
        sqlc("t", "TEXT", V::Text),
        sqlc("m", "NUMERIC", V::Other),
        sqlc("f", "boolean", V::Other),
    ]
    .into_iter()
    .map(written)
    .collect();
    let alike = "ShownAlike | ShownAlike | ShownAlike";
    let as_they_come = format!("{alike} | {alike} | 'abc' | 'true' | 'NaN' | '0xab' | ''");
    assert_eq!(
        got,
        [
            format!("b BLOB: {as_they_come}"),
            format!("n : {as_they_come}"),
            format!("a ANY: {as_they_come}"),
            format!("r REAL: {alike} | 1 | 1.5 | 1e300 | 'abc' | 'true' | 'NaN' | '0xab' | ''"),
            format!("i INTEGER: {alike} | 1 | 1.5 | 1e300 | 'abc' | 'true' | 'NaN' | '0xab' | ''"),
            format!("t TEXT: {alike} | '1' | '1.5' | '1e300' | 'abc' | 'true' | 'NaN' | '0xab' | ''"),
            format!("m NUMERIC: {alike} | '1' | '1.5' | '1e300' | 'abc' | 'true' | 'NaN' | '0xab' | ''"),
            format!("f boolean: {alike} | '1' | '1.5' | '1e300' | 'abc' | 'true' | 'NaN' | '0xab' | ''"),
        ]
    );
}

/// SQL Server reads `2026-01-02 10:00:00` for a `datetime` or a `smalldatetime` by the session's
/// `DATEFORMAT`, which its language sets (1 February under `SET LANGUAGE British`, and no date at
/// all for the 13th): every date and time (`datetime`, `smalldatetime`, `datetime2`,
/// `datetimeoffset`) is written with a `T` between them, which every setting reads alike, as the
/// edits write it. A date alone is a typed literal (see the next test), a time alone reads alike
/// already, and text stays as it is. A `sql_variant` is shown as the value it holds and would be
/// written as text (`N'5'` of an `int` 5, which the column stores as `nvarchar`): each of its
/// values is refused, NULL is not.
#[test]
fn mssql_writes_dates_and_times_with_a_t_and_refuses_a_sql_variant() {
    use crate::driver::{ColumnMeta, ReadIn, ValueKind as V};
    let d = Dialect::Mssql;
    let written = |c: SqlColumn, values: &[Option<&str>]| {
        let kind = Kind::of_column(&ColumnMeta::new(c.name.into(), c.type_name.into(), c.kind, None));
        let cells = sql_cells(d, &[c], &ReadIn::Unknown, None).unwrap();
        let each = values.iter().map(|v| match v.map(|v| cells.cell(0, v)) {
            None => sql_value(d, kind, None),
            Some(Ok(taken)) => sql_value(d, kind, Some(&taken)),
            Some(Err(r)) => format!("{:?}", r.why),
        });
        format!("{} {}: {}", c.name, c.type_name, each.collect::<Vec<_>>().join(" | "))
    };
    let got = [
        written(
            sqlc("dt", "datetime", V::Timestamp),
            &[Some("2026-01-02 10:00:00.000"), Some("2026-01-13 23:59:59.997"), None],
        ),
        written(sqlc("sdt", "smalldatetime", V::Timestamp), &[Some("2079-06-06 23:59:00")]),
        written(
            sqlc("dt2", "datetime2", V::Timestamp),
            &[Some("0001-01-01 00:00:00.0000000"), Some("2026-01-02 10:00:00")],
        ),
        written(sqlc("dto", "datetimeoffset", V::TimestampTz), &[Some("2026-01-02 10:00:00.1234567+05:30")]),
        written(sqlc("d", "date", V::Date), &[Some("2026-01-02")]),
        written(sqlc("t", "time", V::Time), &[Some("10:00:00.1234567")]),
        written(
            sqlc("v", "sql_variant", V::Other),
            &[Some("5"), Some("0xABCD"), Some("true"), Some("2026-01-02 10:00:00.000"), None],
        ),
        written(sqlc("n", "nvarchar", V::Text), &[Some("2026-01-02 10:00:00")]),
    ];
    assert_eq!(
        got,
        [
            "dt datetime: N'2026-01-02T10:00:00.000' | N'2026-01-13T23:59:59.997' | NULL",
            "sdt smalldatetime: N'2079-06-06T23:59:00'",
            "dt2 datetime2: N'0001-01-01T00:00:00.0000000' | N'2026-01-02T10:00:00'",
            "dto datetimeoffset: N'2026-01-02T10:00:00.1234567+05:30'",
            "d date: CAST(N'2026-01-02' AS date)",
            "t time: N'10:00:00.1234567'",
            "v sql_variant: Variant | Variant | Variant | Variant | NULL",
            "n nvarchar: N'2026-01-02 10:00:00'",
        ]
    );
    // Every value of a `sql_variant` column, whatever it holds.
    let variant = sql_cells(d, &[sqlc("v", "sql_variant", V::Other)], &ReadIn::Unknown, None).unwrap();
    assert_eq!(format!("{:?}", variant.column_refused(0)), "Some(Refused { column: \"v\", why: Variant })");
    // The other engines write a date and time as they did.
    for other in [PG, MY, Dialect::Sqlite] {
        let cells = sql_cells(other, &[sqlc("dt", "datetime", V::Timestamp)], &ReadIn::Unknown, None).unwrap();
        assert_eq!(cells.cell(0, "2026-01-02 10:00:00").unwrap(), "2026-01-02 10:00:00", "{other:?}");
    }
}

/// A MySQL or MariaDB session whose results are binary (`SET NAMES binary`) gets text, and
/// MariaDB's `INET6`, `UUID` and `INET4`, in the binary character set, so the driver takes such a
/// value for bytes of its text: written as `X'…'`, an `INET6` text of 16 characters restores as
/// another address. Bytes of a string type are copied only from results whose character set is
/// known and is not binary (in any other, text arrives as text); a geometry is bytes in every
/// session, and numbers and NULL are written as they are.
#[test]
fn mysql_bytes_read_with_binary_results_are_not_copied() {
    use crate::driver::{ReadIn, ValueKind as V};
    let cols = [sqlc("i", "binary", V::Bytes), sqlc("g", "geometry", V::Bytes), sqlc("n", "int", V::Integer)];
    let values = ["0x323030313A6462383A3A313A323A3334", "0x0101", "7"];
    let copied = |d: Dialect, read_in: ReadIn| match sql_cells(d, &cols, &read_in, None) {
        Err(r) => format!("refused {r:?}"),
        Ok(cells) => (0..values.len())
            .map(|i| match cells.cell(i, values[i]) {
                Ok(v) => v.into_owned(),
                Err(r) => format!("{} {:?}", r.column, r.why),
            })
            .collect::<Vec<_>>()
            .join(" | "),
    };
    let maria = Dialect::MariaDb(crate::sql::dialect::MySqlMode::default());
    for d in [MY, maria] {
        let got = [
            copied(d, session("+00:00", "binary")),
            copied(d, session("+00:00", "utf8mb4")),
            copied(d, session("+00:00", "latin1")),
            copied(d, ReadIn::Unknown),
            copied(d, session("unknown", "unknown")),
            copied(d, ReadIn::Changed),
        ];
        let written = format!("{} | 0x0101 | 7", values[0]);
        assert_eq!(
            got,
            [
                "i BinaryResults | 0x0101 | 7".to_string(),
                written.clone(),
                written,
                "i SessionUnknown | 0x0101 | 7".to_string(),
                "i SessionUnknown | 0x0101 | 7".to_string(),
                "i SessionChanged | 0x0101 | 7".to_string(),
            ],
            "{d:?}"
        );
    }
}

/// A SQL Server `date` is written as a typed literal, `CAST(N'2026-01-02' AS date)`: the server
/// reads the text for a `date` alike under every `DATEFORMAT` and language, and a column of another
/// type the copy goes into converts from the date, not from a string (`N'2026-01-02'` into a
/// `datetime` is 1 February under `SET LANGUAGE British`; into text it is still `2026-01-02`). In
/// an `INSERT`, an `UPDATE` and an `IN` list alike; JSON and the other engines write a date as
/// text, as before.
#[test]
fn mssql_writes_a_date_as_a_typed_literal() {
    use crate::driver::{ColumnMeta, ValueKind as V};
    let kind = Kind::of_column(&ColumnMeta::new("d".into(), "date".into(), V::Date, None));
    let cols = [col("id", Kind::Number), col("d", kind)];
    let rows = [vec![Some("1"), Some("2026-01-02")], vec![Some("2"), None]];
    let d = Dialect::Mssql;
    let target = Target::Table { schema: "dbo", name: "t", columns: vec!["id", "d"], overriding: false };
    assert_eq!(
        sql_insert(d, &target, &cols, &rows),
        "INSERT INTO [dbo].[t] ([id], [d]) VALUES (1, CAST(N'2026-01-02' AS date));\n\
         INSERT INTO [dbo].[t] ([id], [d]) VALUES (2, NULL);"
    );
    let update = UpdateTarget { schema: "dbo", name: "t", set: vec![(1, "d")], keys: vec![(0, "id")] };
    assert_eq!(
        sql_update(d, &update, &cols, &rows[..1]),
        "UPDATE [dbo].[t] SET [d] = CAST(N'2026-01-02' AS date) WHERE [id] = 1;"
    );
    let one = [col("d", kind)];
    let listed = sql_in(d, &one, &[vec![Some("2026-01-02")], vec![Some("2026-01-13")], vec![None]]);
    assert_eq!(listed.as_deref(), Ok("(CAST(N'2026-01-02' AS date), CAST(N'2026-01-13' AS date))"));
    for other in [PG, MY, Dialect::Sqlite] {
        assert_eq!(sql_value(other, kind, Some("2026-01-02")), "'2026-01-02'", "{other:?}");
    }
    assert_eq!(json(&one, &[vec![Some("2026-01-02")]]), "[\n  {\"d\": \"2026-01-02\"}\n]");
}

/// SQLite: a value whose storage class the driver said is written as the literal of that class,
/// whatever form it is shown in and whatever its column's type: a blob `X'…'`, a real's
/// infinity `9e999`, a number bare, text as text (also text that spells a blob, a number or an
/// infinity). Text that is not UTF-8 is refused. On every other engine no value has a class.
#[test]
fn sqlite_writes_a_value_of_a_known_class_as_its_literal() {
    use crate::driver::{ReadIn, StorageClass::*, ValueKind as V};
    let d = Dialect::Sqlite;
    let cols = [sqlc("n", "", V::Other), sqlc("b", "BLOB", V::Bytes), sqlc("r", "REAL", V::Float)];
    let cells = sql_cells(d, &cols, &ReadIn::Unknown, None).unwrap();
    for (class, shown, want) in [
        (Blob, "0xABCD", "X'ABCD'"),
        (Blob, "0x", "X''"),
        (Real, "Inf", "9e999"),
        (Real, "-Inf", "-9e999"),
        (Real, "1.5", "1.5"),
        (Real, "1e300", "1e300"),
        (Integer, "-9223372036854775808", "-9223372036854775808"),
        (Text, "0xABCD", "'0xABCD'"),
        (Text, "Inf", "'Inf'"),
        (Text, "1", "'1'"),
        (Text, "it's", "'it''s'"),
        (Text, "a\0b", "('a' || char(0) || 'b')"),
    ] {
        for i in 0..cols.len() {
            assert_eq!(cells.class_literal(d, i, shown, class).as_deref(), Ok(want), "{class:?} {shown:?} column {i}");
        }
    }
    let refused = Refused { column: "b".into(), why: NotWhole::ShownAlike };
    assert_eq!(cells.class_literal(d, 1, "0x61FF", TextNotUtf8), Err(refused));
    // A form its class is never shown in: no literal.
    assert!(cells.class_literal(d, 0, "abc", Integer).is_err());
    assert!(cells.class_literal(d, 0, "abc", Blob).is_err());
    assert_eq!(cells.class_literal(d, 3, "1", Integer).map_err(|r| r.why), Err(NotWhole::NotShownWhole), "no column 3");
    for d in every_engine().into_iter().filter(|d| *d != Dialect::Sqlite) {
        let values = d.engine().spec().values;
        assert_eq!(values.class_literal(Blob, "0xAB"), None, "{d:?}");
        assert_eq!(values.literal_class(Kind::Bytes, "0xAB"), None, "{d:?}");
    }
    // A literal already is written as it is, only in SQL.
    assert_eq!(sql_value(d, Kind::Literal, Some("X'AB'")), "X'AB'");
    assert_eq!(sql_value(d, Kind::Literal, None), "NULL");
}

/// SQLite: the storage class an edit's literal of a value holds, as [`SqlCells`]'s writer
/// writes it by its column's kind: bytes `X'…'` a blob, a number written bare its form's class,
/// anything else text (a number of a text column, an infinity, `true`).
#[test]
fn sqlite_says_the_class_a_literal_holds() {
    use crate::driver::StorageClass::*;
    let values = Dialect::Sqlite.engine().spec().values;
    for (kind, v, class) in [
        (Kind::Bytes, "0xABCD", Blob),
        (Kind::Bytes, "abc", Text),
        (Kind::Number, "5", Integer),
        (Kind::Number, "2.5", Real),
        (Kind::Number, "Inf", Text),
        (Kind::Number, "-0", Text),
        (Kind::Text, "5", Text),
        (Kind::Text, "0xABCD", Text),
        (Kind::Bool, "true", Text),
    ] {
        assert_eq!(values.literal_class(kind, v), Some(class), "{kind:?} {v:?}");
    }
}

/// Only `utf8mb4` holds every character: text read in `utf8mb3` (an emoji arrives as `?`) is
/// refused like any other character set.
#[test]
fn text_read_in_utf8mb3_is_refused() {
    use crate::driver::ValueKind as V;
    let cols = [sqlc("t", "varchar", V::Text)];
    let cells = sql_cells(MY, &cols, &session("+00:00", "utf8mb3"), None).unwrap();
    assert_eq!(cells.cell(0, "a?"), Err(Refused { column: "t".into(), why: NotWhole::Charset("utf8mb3".into()) }));
}

/// The facts of a server of `detail` whose version is `version`.
fn facts(
    version: crate::engine::Fact<crate::engine::Version>,
    detail: crate::engine::EngineFacts,
) -> crate::engine::ServerFacts {
    use crate::engine::{Fact, ServerFacts, Topology, Why};
    ServerFacts {
        version,
        version_text: None,
        provider: Fact::Unknown(Why::NotChecked),
        topology: Fact::Known(Topology::Direct),
        detail,
    }
}

/// A MySQL server of `version` (its greeting's number the same, or 8.0.36 when it is not known).
fn mysql_at(version: crate::engine::Fact<crate::engine::Version>) -> crate::engine::ServerFacts {
    use crate::engine::{EngineFacts, EngineId, Fact, MyFacts, Version};
    let handshake = match &version {
        Fact::Known(v) => *v,
        Fact::No(_) | Fact::Unknown(_) => Version::new(8, 0, 36),
    };
    facts(version, EngineFacts::MySql(MyFacts::new(handshake, EngineId::MySql)))
}

/// A `TIMESTAMP` is written into SQL with its offset only where the server that read it reads
/// one: MySQL from 8.0.19; not MySQL 8.0.18, not MariaDB, not a server whose version is not
/// known. NULL and a zero date pass everywhere, every other column is written as `cell` writes
/// it, and `cell` itself still writes the offset (the filter and the edit checks use it).
#[test]
fn a_timestamp_literal_needs_a_server_that_reads_its_offset() {
    use crate::driver::ValueKind as V;
    use crate::engine::{EngineFacts, EngineId, Fact, MyFacts, PgFacts, Version, Why};
    let [pg, my, maria, _, _] = every_engine();
    let answer = |d: Dialect, f: &crate::engine::ServerFacts| d.engine().spec().values.zoned_literal(f);
    let v = |major, minor, patch| Fact::Known(Version::new(major, minor, patch));
    assert_eq!(answer(my, &mysql_at(v(8, 0, 19))), Fact::Known(()));
    assert_eq!(answer(my, &mysql_at(v(8, 4, 6))), Fact::Known(()));
    let old = Fact::No(Why::VersionTooOld { needed: Version::new(8, 0, 19) });
    assert_eq!(answer(my, &mysql_at(v(8, 0, 18))), old);
    let mariadb = facts(v(11, 4, 13), EngineFacts::MariaDb(MyFacts::new(Version::new(11, 4, 13), EngineId::MariaDb)));
    assert_eq!(answer(maria, &mariadb), Fact::No(Why::NotOnEngine));
    assert_eq!(answer(my, &mariadb), Fact::No(Why::NotOnEngine), "MySQL's rules on a MariaDB server");
    let postgres = facts(v(17, 2, 0), EngineFacts::Postgres(PgFacts::default()));
    assert_eq!(answer(pg, &postgres), Fact::Known(()));

    let cols = [sqlc("at", "timestamp", V::TimestampTz), sqlc("t", "varchar", V::Text)];
    let cells = sql_cells(MY, &cols, &session("+02:00", "utf8mb4"), None).unwrap();
    let at = "2024-01-01 10:00:00";
    assert_eq!(cells.literal(0, at, &Fact::Known(())).unwrap(), "2024-01-01 10:00:00+02:00");
    assert_eq!(cells.cell(0, at).unwrap(), "2024-01-01 10:00:00+02:00", "cell is unchanged");
    let unknown = Fact::Unknown(Why::NotChecked);
    for refused in [old.clone(), Fact::No(Why::NotOnEngine), unknown.clone()] {
        let why = match &refused {
            Fact::No(w) | Fact::Unknown(w) => w.clone(),
            Fact::Known(()) => unreachable!(),
        };
        assert_eq!(
            cells.literal(0, at, &refused),
            Err(Refused { column: "at".into(), why: NotWhole::NoOffsetLiteral(why) }),
            "{refused:?}"
        );
        assert_eq!(cells.literal(0, "0000-00-00 00:00:00", &refused).unwrap(), "0000-00-00 00:00:00");
        assert_eq!(cells.literal(1, "x", &refused).unwrap(), "x", "not a TIMESTAMP");
    }
    // A refusal of the whole column comes first, as with `cell`.
    let latin1 = sql_cells(MY, &cols, &session("+00:00", "latin1"), None).unwrap();
    assert_eq!(latin1.literal(1, "x", &unknown), latin1.cell(1, "x"));
    // PostgreSQL's values are written as they are, whatever the answer.
    let pg_cells = sql_cells(PG, &cols, &crate::driver::ReadIn::Unknown, None).unwrap();
    assert_eq!(pg_cells.literal(0, "2024-01-01 10:00:00+02", &unknown).unwrap(), "2024-01-01 10:00:00+02");
}

/// A server whose version is not known takes the safe side: its `TIMESTAMP`s are not written
/// with an offset (its own reports did not parse, or disagree, or name two engines).
#[test]
fn the_offset_literal_takes_its_fail_safe_side_on_an_unknown_version() {
    use crate::engine::{EngineFacts, EngineId, Fact, MyFacts, Version, Why};
    let [_, my, maria, _, _] = every_engine();
    for why in [Why::VersionUnknown, Why::VersionsDisagree, Why::EnginesDisagree] {
        let f = mysql_at(Fact::Unknown(why.clone()));
        assert_eq!(my.engine().spec().values.zoned_literal(&f), Fact::Unknown(why.clone()), "{why:?}");
        let mariadb = facts(
            Fact::Unknown(why.clone()),
            EngineFacts::MariaDb(MyFacts::new(Version::new(11, 4, 13), EngineId::MariaDb)),
        );
        assert_eq!(maria.engine().spec().values.zoned_literal(&mariadb), Fact::No(Why::NotOnEngine), "{why:?}");
    }
}

/// A column whose values are read whole only while all ASCII (SQL Server text decoded with a
/// table that does not agree with the server's code page): an ASCII value is copied as it is,
/// a value with another character is not shown whole, on every engine; a column without the
/// mark is copied as before, and one its engine writes otherwise than as it is (bytes in their
/// shown form) is refused whole.
#[test]
fn a_column_read_whole_only_in_ascii_refuses_other_characters() {
    use crate::driver::ValueKind as V;
    let unsure = |name| SqlColumn { ascii_whole_only: true, ..sqlc(name, "varchar", V::Text) };
    let none = crate::driver::ReadIn::Unknown;
    for d in [Dialect::Mssql, PG, MY] {
        let read_in = if d == MY { session("+00:00", "utf8mb4") } else { none.clone() };
        let cells = sql_cells(d, &[unsure("v"), sqlc("w", "varchar", V::Text)], &read_in, None).expect("copied");
        assert_eq!(cells.cell(0, "abc 1;'").as_deref(), Ok("abc 1;'"), "{d:?}");
        assert_eq!(cells.cell(0, "").as_deref(), Ok(""), "{d:?}");
        let refused = Refused { column: "v".into(), why: NotWhole::NotShownWhole };
        for v in ["\u{20ac}", "a\u{e9}", "\u{7bb8}", "\u{e76c}"] {
            assert_eq!(cells.cell(0, v), Err(refused.clone()), "{d:?} {v:?}");
            assert_eq!(cells.literal(0, v, &crate::engine::Fact::Known(())), Err(refused.clone()), "{d:?} {v:?}");
        }
        assert_eq!(cells.cell(1, "\u{20ac}").as_deref(), Ok("\u{20ac}"), "{d:?}: not marked");
        assert_eq!(cells.column_refused(0), None, "{d:?}: judged per value");
    }
    let bytes = SqlColumn { ascii_whole_only: true, ..sqlc("b", "varbinary", V::Bytes) };
    let cells = sql_cells(Dialect::Mssql, &[bytes], &none, None).expect("judged per column");
    let refused = Refused { column: "b".into(), why: NotWhole::NotShownWhole };
    assert_eq!(cells.column_refused(0), Some(refused.clone()));
    assert_eq!(cells.cell(0, "0x41"), Err(refused));
}

/// The text formats' one cause of refusal: a value of a column read whole only in ASCII that
/// holds another character, or a value the driver could not decode of a column that may hold
/// one. A column without the marks is never refused here, whatever else keeps its values from
/// being shown whole (a MySQL `FLOAT`).
#[test]
fn only_the_code_page_refuses_a_value_in_the_text_formats() {
    let refused = Some(Refused { column: "zh".into(), why: NotWhole::NotShownWhole });
    assert_eq!(code_page_refused("zh", true, false, "\u{20ac}"), refused);
    assert_eq!(code_page_refused("zh", true, false, "x\u{7bb8}"), refused);
    assert_eq!(code_page_refused("zh", true, false, "abc 1;\"'"), None);
    assert_eq!(code_page_refused("zh", true, false, ""), None);
    assert_eq!(code_page_refused("zh", false, false, "\u{20ac}"), None);
    assert_eq!(code_page_refused("ratio", false, false, "0.1"), None);
    let not_decoded = Some(Refused { column: "zh".into(), why: NotWhole::NotDecoded });
    for (ascii, undecodable) in [(true, true), (false, true), (true, false)] {
        assert_eq!(code_page_refused("zh", ascii, undecodable, "\u{FFFD}0xC9A1"), not_decoded, "{ascii} {undecodable}");
    }
    assert_eq!(code_page_refused("zh", false, false, "\u{FFFD}0xC9A1"), None, "not marked");
    assert_eq!(code_page_refused("zh", false, true, "\u{ac00}"), None);
    assert_eq!(code_page_refused("zh", false, true, "0xC9A1"), None, "text that spells bytes");
}

/// A column that may hold a value the driver could not decode (SQL Server text in a code page):
/// such a value (U+FFFD, `0x` and its bytes) is refused as not decoded in every SQL copy, on any
/// engine the mark is given on; every other value, text that spells bytes too, is copied as
/// before; with the ASCII mark too, other characters are still not shown whole.
#[test]
fn a_value_not_decoded_is_never_copied() {
    use crate::driver::{ValueKind as V, not_decoded};
    let undecodable = |name| SqlColumn { undecodable: true, ..sqlc(name, "varchar", V::Text) };
    let both = SqlColumn { ascii_whole_only: true, undecodable: true, ..sqlc("w", "varchar", V::Text) };
    let none = crate::driver::ReadIn::Unknown;
    for d in [Dialect::Mssql, PG, MY] {
        let read_in = if d == MY { session("+00:00", "utf8mb4") } else { none.clone() };
        let cols = [undecodable("v"), both, sqlc("x", "varchar", V::Text)];
        let cells = sql_cells(d, &cols, &read_in, None).expect("copied");
        let ud = not_decoded(&[0xC9, 0xA1]);
        assert_eq!(ud, "\u{FFFD}0xC9A1");
        for (i, name) in [(0, "v"), (1, "w")] {
            let refused = Err(Refused { column: name.into(), why: NotWhole::NotDecoded });
            assert_eq!(cells.cell(i, &ud), refused, "{d:?} {name}");
            assert_eq!(cells.literal(i, &ud, &crate::engine::Fact::Known(())), refused, "{d:?} {name}");
            assert_eq!(cells.cell(i, "\u{FFFD}0x"), refused, "{d:?}: no bytes");
            for v in ["0xC9A1", "abc", "\u{FFFD}", "\u{FFFD}0xc9a1", "\u{FFFD}0xC9A"] {
                // Not the form of a value not decoded: as the column's other values.
                let as_before = match i == 1 && !v.is_ascii() {
                    true => Err(Refused { column: name.into(), why: NotWhole::NotShownWhole }),
                    false => Ok(v),
                };
                assert_eq!(cells.cell(i, v).as_deref().map_err(Clone::clone), as_before, "{d:?} {name} {v:?}");
            }
            assert_eq!(cells.column_refused(i), None, "{d:?}: judged per value");
        }
        assert_eq!(cells.cell(0, "\u{ac00}").as_deref(), Ok("\u{ac00}"), "{d:?}");
        let w = Err(Refused { column: "w".into(), why: NotWhole::NotShownWhole });
        assert_eq!(cells.cell(1, "\u{ac00}"), w, "{d:?}");
        assert_eq!(cells.cell(2, &ud).as_deref(), Ok(ud.as_str()), "{d:?}: not marked");
    }
}

/// A column whose values may have come cut (SQL Server's `TEXTSIZE`): every value of it is
/// refused in every SQL copy and every text format, whatever it holds and whatever its other
/// marks, on any engine the mark is given on; NULL is copied; an unmarked column as before.
#[test]
fn a_value_that_may_have_come_cut_is_never_copied() {
    use crate::driver::ValueKind as V;
    let cut = |name, type_name, kind| SqlColumn { may_be_cut: true, ..sqlc(name, type_name, kind) };
    let none = crate::driver::ReadIn::Unknown;
    for d in [Dialect::Mssql, PG, MY] {
        let read_in = if d == MY { session("+00:00", "utf8mb4") } else { none.clone() };
        let both = SqlColumn { ascii_whole_only: true, undecodable: true, ..cut("w", "varchar", V::Text) };
        let cols =
            [cut("nv", "nvarchar", V::Text), cut("vb", "varbinary", V::Bytes), both, sqlc("x", "nvarchar", V::Text)];
        let cells = sql_cells(d, &cols, &read_in, None).expect("judged per value");
        for (i, name, v) in
            [(0, "nv", "01234"), (0, "nv", ""), (1, "vb", "0x0001"), (2, "w", "abc"), (2, "w", "\u{ac00}")]
        {
            let refused = Refused { column: name.into(), why: NotWhole::MayBeCut };
            assert_eq!(cells.cell(i, v), Err(refused.clone()), "{d:?} {name} {v:?}");
            assert_eq!(cells.literal(i, v, &crate::engine::Fact::Known(())), Err(refused.clone()), "{d:?} {name}");
            assert_eq!(cells.column_refused(i), Some(refused), "{d:?} {name}: the column's every value");
        }
        assert_eq!(cells.cell(3, "01234").as_deref(), Ok("01234"), "{d:?}: not marked");
        assert_eq!(cells.column_refused(3), None, "{d:?}");
    }
    assert_eq!(cut_refused("nv", true), Some(Refused { column: "nv".into(), why: NotWhole::MayBeCut }));
    assert_eq!(cut_refused("nv", false), None);
}
