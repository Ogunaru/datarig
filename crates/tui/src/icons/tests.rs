use super::*;
use crate::text::width;

#[test]
fn every_glyph_is_one_private_use_char_one_column_wide() {
    let glyphs = CURATED.iter().map(|c| c.2).chain(DRIVERS.iter().map(|d| d.2)).chain([
        UNKNOWN_DRIVER,
        SCRIPT,
        FOLDER,
        TABLE,
        DDL,
        FILTER,
        WARNING,
        ENVIRONMENT,
        KEY_PK,
        KEY_FK,
        KEY_UQ,
    ]);
    for g in glyphs {
        let mut chars = g.chars();
        let c = chars.next().unwrap();
        assert!(chars.next().is_none(), "{g:?}: one char");
        assert!(('\u{e000}'..='\u{f8ff}').contains(&c), "{g:?}: in the Private Use Area");
        assert_eq!(width(g), 1, "{g:?}: one column (the cell pads it to {WIDTH})");
    }
}

#[test]
fn names_are_unique_and_stable() {
    assert_eq!(CURATED.len(), 24);
    let mut names: Vec<&str> = CURATED.iter().map(|c| c.0).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), CURATED.len());
    // The plan's list, by name.
    for n in ["database", "server", "cloud", "leaf", "rocket", "chart", "warning"] {
        assert!(by_name(n).is_some(), "{n}");
    }
    assert_eq!(by_name("database"), Some("\u{f1c0}"));
    assert_eq!(for_driver("postgres"), "\u{e76e}");
    assert_eq!(for_driver("pg"), "\u{e76e}");
    assert_eq!(for_driver("elasticsearch"), "\u{e7ca}");
    assert_eq!(for_driver("oracle"), UNKNOWN_DRIVER);
}

/// An engine's name in any case shows its engine's icon, for a profile too; any other name
/// keeps the icon of its exact name, else the unknown one.
#[test]
fn a_driver_name_in_mixed_case_shows_its_engines_icon() {
    let (pg, my, maria) = ("\u{e76e}", "\u{e704}", "\u{e828}");
    for (driver, icon) in [
        ("PostgreSQL", pg),
        ("Postgres", pg),
        ("PG", pg),
        ("Pg", pg),
        ("MySQL", my),
        ("MYSQL", my),
        ("MariaDB", maria),
        ("MARIADB", maria),
    ] {
        assert_eq!(for_driver(driver), icon, "{driver:?}");
        let p = ConnectionConfig { driver: driver.into(), ..ConnectionConfig::default() };
        assert_eq!(glyph(&p), icon, "{driver:?}: a profile without an icon of its own");
    }
    assert_eq!(for_driver("redis"), "\u{e76d}");
    for driver in ["sqlite", "SQLite", "sqlite3"] {
        assert_eq!(for_driver(driver), "\u{e7c4}", "{driver:?}: nf-dev-sqlite");
    }
    for driver in ["mongodb", "MongoDB", "mongo"] {
        assert_eq!(for_driver(driver), "\u{e7a4}", "{driver:?}: nf-dev-mongodb");
    }
    for driver in ["Redis", "Elasticsearch", "ORACLE", "oracle", "sqlite 3", "", " mysql", "mysql ", "my sql", "pg9"] {
        assert_eq!(for_driver(driver), UNKNOWN_DRIVER, "{driver:?}");
    }
}

#[test]
fn profile_icon_falls_back_to_the_driver_and_off_keeps_alignment() {
    let mut p = ConnectionConfig { name: "a".into(), ..ConnectionConfig::default() };
    assert_eq!(glyph(&p), for_driver("postgres"));
    p.icon = Some("rocket".into());
    assert_eq!(glyph(&p), "\u{f135}");
    p.icon = Some("no-such-icon".into());
    assert_eq!(glyph(&p), for_driver("postgres"), "unknown names use the driver's icon");
    assert_eq!(width(&cell(&p, true)), WIDTH);
    assert_eq!(cell(&p, false), "  ", "off: blank but the same width");
    assert_eq!(width(&preview()), 7);
}

#[test]
fn the_hot_plan_node_mark_is_pinned() {
    // nf-md-fire (Nerd Fonts 3.4.0 glyphnames.json): a hot node of a query plan; with icons
    // off the plan says "hot" in words.
    assert_eq!(HOT, "\u{f0238}");
    assert_eq!(width(HOT), 1);
}

#[test]
fn the_tunnel_mark_is_pinned_and_has_a_text_form_without_icons() {
    // nf-md-lan_connect (Nerd Fonts 3.4.0 glyphnames.json: "md-lan_connect", code f0318): a
    // profile's tunnel and the tunnel presets.
    assert_eq!((TUNNEL, tunnel(true), tunnel(false)), ("\u{f0318}", "\u{f0318}", "SSH"));
    assert_eq!(width(TUNNEL), 1);
}

#[test]
fn the_explorer_section_and_read_only_glyphs_are_pinned() {
    // Nerd Fonts 3.4.0 glyphnames.json: "md-server_network" f048d, "md-tunnel" f183d,
    // "md-script_text" f0bc2, "md-square_rounded" f14fb, "md-lock" f033e, "md-tune" f062e,
    // "md-tune_variant" f1542.
    assert_eq!(CONNECTIONS, "\u{f048d}");
    assert_eq!(SESSIONS, "\u{f062e}");
    assert_eq!(SESSION, "\u{f1542}");
    assert_eq!(TUNNELS, "\u{f183d}");
    assert_eq!(SCRIPTS, "\u{f0bc2}");
    assert_eq!(ENVIRONMENT_CHIP, "\u{f14fb}");
    assert_eq!(READ_ONLY, "\u{f033e}");
    for g in [CONNECTIONS, TUNNELS, SCRIPTS, ENVIRONMENT_CHIP, READ_ONLY, TUNNEL, SESSIONS, SESSION] {
        let c = g.chars().next().unwrap();
        assert!(('\u{f0001}'..='\u{f1af0}').contains(&c), "{g:?}: Material Design range");
        assert_eq!(width(g), 1, "{g:?}");
    }
}

#[test]
fn the_environment_mark_is_pinned_and_has_a_text_form_without_icons() {
    // nf-fa-tag (Nerd Fonts 3.5.1 glyphnames.json: "fa-tag", code f02b): an environment is a
    // label its profiles carry.
    assert_eq!((ENVIRONMENT, environment(true), environment(false)), ("\u{f02b}", "\u{f02b}", "ENV"));
    assert_eq!(width(ENVIRONMENT), 1);
}

#[test]
fn the_folder_picker_icon_is_pinned() {
    // nf-fa-folder (Nerd Fonts 3.x glyphnames.json: "fa-folder", code f07b).
    assert_eq!(FOLDER, "\u{f07b}");
    assert_eq!(width(FOLDER), 1);
}

#[test]
fn the_file_picker_icon_is_pinned() {
    // nf-fa-file (Nerd Fonts 3.4.0 glyphnames.json: "fa-file", code f15b).
    assert_eq!(FILE, "\u{f15b}");
    assert_eq!(width(FILE), 1);
}

#[test]
fn the_ddl_tab_icon_is_pinned() {
    // nf-fa-code (Nerd Fonts 3.5.1 glyphnames.json: "fa-code", code f121).
    assert_eq!(DDL, "\u{f121}");
}

#[test]
fn the_filter_marks_are_pinned_and_have_a_text_form_without_icons() {
    // Nerd Fonts 3.4.0 glyphnames.json: "fa-filter" f0b0 (a table tab's name while its rows are
    // filtered); `=` without icons, apart from the `*` of text not saved.
    assert_eq!((filter(true), filter(false)), ("\u{f0b0}", "="));
    // A table tab's conditions on its results' border: the same glyph, `▼` without icons.
    assert_eq!((filter_status(true), filter_status(false)), (FILTER, "\u{25bc}"));
}

#[test]
fn the_sort_marks_are_pinned_and_have_a_text_form_without_icons() {
    // Nerd Fonts 3.4.0 glyphnames.json: "fa-long_arrow_up" f176, "fa-long_arrow_down" f175 (a
    // sorted column's direction), "md-swap_vertical" f04e2 (the header's sort zone), "fa-filter"
    // f0b0 (a column the condition compares).
    assert_eq!((SORT_ASC, SORT_DESC, SORT_ZONE), ("\u{f176}", "\u{f175}", "\u{f04e2}"));
    assert_eq!((sort_mark(true, 1, true), sort_mark(false, 2, true)), ("\u{f176}".into(), "\u{f175}2".into()));
    assert_eq!((sort_mark(true, 1, false), sort_mark(false, 1, false)), ("^".into(), "v".into()));
    assert_eq!((sort_mark(true, 3, false), sort_mark(false, 12, false)), ("^3".into(), "v12".into()));
    assert_eq!((column_filter(true), column_filter(false)), (FILTER, "="));
    assert_eq!((sort_zone(true), sort_zone(false)), ("\u{f04e2}", "^v"));
    assert_eq!((width(sort_zone(true)), width(sort_zone(false))), (1, 2));
    for on in [true, false] {
        assert_eq!(width(column_filter(on)), 1);
        assert_eq!(width(&sort_mark(true, 1, on)), 1);
    }
    for g in [SORT_ASC, SORT_DESC] {
        let c = g.chars().next().unwrap();
        assert!(('\u{e000}'..='\u{f8ff}').contains(&c), "{g:?}: in the Private Use Area");
    }
    let c = SORT_ZONE.chars().next().unwrap();
    assert!(('\u{f0001}'..='\u{f1af0}').contains(&c), "Material Design range");
    assert_eq!(width(SORT_ZONE), 1);
}

#[test]
fn warning_has_a_text_form_without_icons() {
    // nf-fa-warning (Nerd Fonts 3.5.1 glyphnames.json).
    assert_eq!((warning(true), warning(false)), ("\u{f071}", "!"));
}

#[test]
fn key_marks_are_glyphs_or_letters_primary_key_first() {
    use datarig_core::driver::KeyMarks;
    // nf-fa-key, nf-fa-link, nf-fa-fingerprint (Nerd Fonts 3.5.1 glyphnames.json).
    assert_eq!((KEY_PK, KEY_FK, KEY_UQ), ("\u{f084}", "\u{f0c1}", "\u{ee40}"));
    let all = KeyMarks { pk: true, fk: true, unique: true };
    assert_eq!(key_marks(all), [KeyMark::Pk, KeyMark::Fk, KeyMark::Uq]);
    assert_eq!(key_marks_text(all, false), "PK FK UQ ");
    assert_eq!(key_marks_text(KeyMarks { fk: true, ..KeyMarks::default() }, true), "\u{f0c1} ");
    assert_eq!(key_marks_text(KeyMarks::default(), true), "");
    assert_eq!(width(&key_marks_text(all, true)), 6, "one column each, and a space");
}

#[test]
fn tree_and_type_icons_are_pinned_by_name() {
    // Checked against glyphnames.json of Nerd Fonts 3.5.1: each name and its code point.
    let tree: Vec<(&str, u32)> = TREE.iter().map(|t| (t.1, t.2.chars().next().unwrap() as u32)).collect();
    assert_eq!(
        tree,
        [
            ("nf-md-folder_table", 0xf12e3),
            ("nf-md-table_multiple", 0xf13c8),
            ("nf-md-table", 0xf04eb),
            ("nf-md-eye_outline", 0xf06d0),
            ("nf-md-table_eye", 0xf1094),
            ("nf-md-table_refresh", 0xf13a0),
            ("nf-md-script_text", 0xf0bc2),
            ("nf-md-function", 0xf0295),
        ]
    );
    let types: Vec<(&str, u32)> = TYPES.iter().map(|t| (t.1, t.2.chars().next().unwrap() as u32)).collect();
    assert_eq!(
        types,
        [
            ("nf-md-format_text", 0xf0284),
            ("nf-md-numeric", 0xf03a0),
            ("nf-md-calendar_clock", 0xf00f0),
            ("nf-md-toggle_switch_outline", 0xf0a1a),
            ("nf-md-code_json", 0xf0626),
            ("nf-md-identifier", 0xf0efe),
            ("nf-md-hexadecimal", 0xf12a7),
            ("nf-md-code_brackets", 0xf016a),
            ("nf-md-shape_outline", 0xf0832),
        ]
    );
    let groups: Vec<(&str, u32)> = STRUCTURE.iter().map(|t| (t.1, t.2.chars().next().unwrap() as u32)).collect();
    assert_eq!(
        groups,
        [
            ("nf-md-table_column", 0xf0835),
            ("nf-md-key", 0xf0306),
            ("nf-md-key_link", 0xf119f),
            ("nf-md-table_arrow_left", 0xf13bc),
            ("nf-md-format_list_numbered", 0xf027b),
            ("nf-md-fingerprint", 0xf0237),
            ("nf-md-checkbox_marked_outline", 0xf0135),
            ("nf-md-lightning_bolt", 0xf140b),
        ]
    );
    // Every node, category and structure group has its own glyph, one column wide, in the
    // Supplementary Private Use Area-A (where Nerd Fonts v3 puts the Material Design icons).
    let mut all: Vec<&str> =
        TREE.iter().map(|t| t.2).chain(TYPES.iter().map(|t| t.2)).chain(STRUCTURE.iter().map(|t| t.2)).collect();
    for g in &all {
        let mut chars = g.chars();
        let c = chars.next().unwrap();
        assert!(chars.next().is_none(), "{g:?}: one char");
        assert!(('\u{f0000}'..='\u{ffffd}').contains(&c), "{g:?}: in the Supplementary Private Use Area-A");
        assert_eq!(width(g), 1, "{g:?}: one column");
    }
    all.sort_unstable();
    all.dedup();
    assert_eq!(all.len(), TREE.len() + TYPES.len() + STRUCTURE.len(), "no glyph twice");
    assert_eq!(structure(StructureGroup::Triggers), "\u{f140b}");
    assert_eq!(TreeIcon::MaterializedView.glyph(), "\u{f13a0}");
    assert_ne!(TreeIcon::View.glyph(), TreeIcon::MaterializedView.glyph());
}

#[test]
fn type_categories_follow_the_type_name() {
    use TypeCategory::*;
    for (name, want) in [
        ("text", Text),
        ("character varying(20)", Text),
        ("character(3)", Text),
        ("\"char\"", Text),
        ("name", Text),
        ("varchar(255)", Text),
        ("integer", Number),
        ("bigint", Number),
        ("smallint", Number),
        ("numeric(10,2)", Number),
        ("double precision", Number),
        ("real", Number),
        ("money", Number),
        ("int(11)", Number),
        ("timestamp with time zone", DateTime),
        ("timestamp(3) without time zone", DateTime),
        ("time without time zone", DateTime),
        ("date", DateTime),
        ("interval", DateTime),
        ("interval day to second", DateTime),
        ("interval year to month", DateTime),
        ("interval(3)", DateTime),
        ("interval day to second(3)", DateTime),
        ("timestamp(3) with time zone", DateTime),
        ("time with time zone", DateTime),
        ("time(0) without time zone", DateTime),
        ("interval day to second[]", Array),
        ("int unsigned", Number),
        ("bigint(20) unsigned zerofill", Number),
        ("decimal(10,2) unsigned", Number),
        ("datetime", DateTime),
        ("boolean", Boolean),
        ("json", Json),
        ("JSONB", Json),
        ("uuid", Uuid),
        ("objectId", Uuid),
        ("int32", Number),
        ("int64", Number),
        ("long", Number),
        ("decimal128", Number),
        ("object", Json),
        ("document", Json),
        ("array", Array),
        ("binData", Binary),
        ("bytea", Binary),
        ("bit varying(8)", Binary),
        ("integer[]", Array),
        ("text[]", Array),
        ("character varying(20)[]", Array),
        ("order_status", Other),
        ("point", Other),
        ("tsvector", Other),
        ("", Other),
        ("timeline", Other),
    ] {
        assert_eq!(TypeCategory::of(name), want, "{name:?}");
    }
}

#[test]
fn the_encryption_glyphs_are_pinned() {
    // Nerd Fonts 3.5.1 glyphnames.json: "md-shield_lock" f099d, "md-shield_alert" f0ecc,
    // "md-lock_open_alert" f139b. Not the read-only lock (md-lock): a lock means read-only.
    assert_eq!((TLS_VERIFIED, TLS_UNVERIFIED, UNENCRYPTED), ("\u{f099d}", "\u{f0ecc}", "\u{f139b}"));
    for g in [TLS_VERIFIED, TLS_UNVERIFIED, UNENCRYPTED] {
        assert_ne!(g, READ_ONLY);
        let c = g.chars().next().unwrap();
        assert!(('\u{f0001}'..='\u{f1af0}').contains(&c), "{g:?}: Material Design range");
        assert_eq!(width(g), 1, "{g:?}");
    }
}

#[test]
fn the_tip_and_first_step_marks_are_pinned_and_have_a_text_form_without_icons() {
    // Nerd Fonts 3.4.0 glyphnames.json: "md-lightbulb_outline" f0336, "md-check_circle" f05e0,
    // "md-checkbox_blank_circle_outline" f0130.
    assert_eq!((TIP, STEP_DONE, STEP_TODO), ("\u{f0336}", "\u{f05e0}", "\u{f0130}"));
    assert_eq!((step(true, true), step(false, true)), (STEP_DONE, STEP_TODO));
    assert_eq!((step(true, false), step(false, false)), ("[x]", "[ ]"));
    for g in [TIP, STEP_DONE, STEP_TODO] {
        let c = g.chars().next().unwrap();
        assert!(('\u{f0001}'..='\u{f1af0}').contains(&c), "{g:?}: Material Design range");
        assert_eq!(width(g), 1, "{g:?}");
    }
}
