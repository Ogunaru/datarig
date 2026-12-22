//! How each engine's catalogue names what a result reads (`CatalogueRules`), how the DDL of its
//! objects is shown and opened in a console (`DdlRules`) and how its namespaces nest
//! (`EngineSpec::hierarchy`). No answer depends on the server's version.

use crate::Case;
use crate::Engine::{self, MariaDb, MongoDb, MySql, Pg, Sqlite};
use datarig_core::engine::Fact;

/// `CatalogueRules::invisible` of engine `e`: whether a table read may name the columns
/// `SELECT *` leaves out.
pub fn invisible(e: Engine, _: &()) -> String {
    format!("{:?}", e.engine().spec().catalogue.invisible())
}

pub fn invisible_cases() -> Vec<Case<()>> {
    vec![Case {
        name: "a table read names its invisible columns",
        input: (),
        expect: &[
            (Pg, "No(NotOnEngine)"),
            (MySql, "Known(())"),
            (MariaDb, "Known(())"),
            (Sqlite, "No(NotBuilt)"),
            (Engine::SqlServer, "No(NotBuilt)"),
            (MongoDb, "No(NotOnEngine)"),
        ],
    }]
}

/// `CatalogueRules::links` of engine `e`: whether the key catalogue holds the links between
/// tables.
pub fn links(e: Engine, _: &()) -> String {
    format!("{:?}", e.engine().spec().catalogue.links())
}

pub fn links_cases() -> Vec<Case<()>> {
    vec![Case {
        name: "the key catalogue holds the links between tables",
        input: (),
        expect: &[
            (Pg, "Known(())"),
            (MySql, "Known(())"),
            (MariaDb, "Known(())"),
            (Sqlite, "Known(())"),
            (Engine::SqlServer, "Known(())"),
            (MongoDb, "No(NotOnEngine)"),
        ],
    }]
}

/// `CatalogueRules::object_terms` of engine `e`.
pub fn object_terms(e: Engine, _: &()) -> String {
    format!("{:?}", e.engine().spec().catalogue.object_terms())
}

pub fn object_terms_cases() -> Vec<Case<()>> {
    vec![Case {
        name: "the explorer's primary relation group",
        input: (),
        expect: &[
            (Pg, "Tables"),
            (MySql, "Tables"),
            (MariaDb, "Tables"),
            (Sqlite, "Tables"),
            (Engine::SqlServer, "Tables"),
            (MongoDb, "Collections"),
        ],
    }]
}

/// A question of the engine's DDL rules.
pub enum DdlQuestion {
    /// `DdlRules::index_ddl`.
    IndexDdl,
    /// `DdlRules::to_console`.
    ToConsole,
    /// `DdlRules::typed_name`.
    TypedName,
    RoutinesShownTo,
}

/// `CatalogueRules::result_tables` of engine `e`.
pub fn result_tables(e: Engine, _: &()) -> String {
    format!("{:?}", e.engine().spec().catalogue.result_tables())
}

/// The answer of engine `e`'s DDL rules to `q`, or why it has none.
pub fn ddl(e: Engine, q: &DdlQuestion) -> String {
    match &e.engine().spec().ddl {
        Fact::Known(rules) => match q {
            DdlQuestion::IndexDdl => format!("{:?}", rules.index_ddl()),
            DdlQuestion::ToConsole => format!("{:?}", rules.to_console()),
            DdlQuestion::TypedName => format!("{:?}", rules.typed_name()),
            DdlQuestion::RoutinesShownTo => format!("{:?}", rules.routines_shown_to()),
        },
        Fact::No(why) => format!("No({why:?})"),
        Fact::Unknown(why) => format!("Unknown({why:?})"),
    }
}

/// `EngineSpec::hierarchy` of engine `e`.
pub fn hierarchy(e: Engine, _: &()) -> String {
    format!("{:?}", e.engine().spec().hierarchy)
}

pub fn catalogue_cases() -> Vec<Case<()>> {
    vec![Case {
        name: "a result names its tables",
        input: (),
        expect: &[
            (Pg, "ByNumber"),
            (MySql, "ByName"),
            (MariaDb, "ByName"),
            (Sqlite, "ByName"),
            (Engine::SqlServer, "ByName"),
            (MongoDb, "ByName"),
        ],
    }]
}

pub fn ddl_cases() -> Vec<Case<DdlQuestion>> {
    vec![
        Case {
            name: "the DDL of an index",
            input: DdlQuestion::IndexDdl,
            expect: &[
                (Pg, "Own"),
                (MySql, "Table"),
                (MariaDb, "Table"),
                (Sqlite, "Own"),
                (Engine::SqlServer, "Table"),
                (MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "a DDL tab's text in a console",
            input: DdlQuestion::ToConsole,
            expect: &[
                (Pg, "AsRead"),
                (MySql, "Requoted"),
                (MariaDb, "Requoted"),
                (Sqlite, "AsRead"),
                (Engine::SqlServer, "AsRead"),
                (MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "a typed name's quotes",
            input: DdlQuestion::TypedName,
            expect: &[
                (Pg, "ServerReads"),
                (MySql, "Backticks"),
                (MariaDb, "Backticks"),
                (Sqlite, "Backticks"),
                (Engine::SqlServer, "Brackets"),
                (MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "who sees a routine's definition",
            input: DdlQuestion::RoutinesShownTo,
            expect: &[
                (Pg, "NeverHidden"),
                (MySql, "ShowRoutine"),
                (MariaDb, "ShowCreateRoutine"),
                (Sqlite, "NeverHidden"),
                (Engine::SqlServer, "NeverHidden"),
                (MongoDb, "No(NotBuilt)"),
            ],
        },
    ]
}

pub fn hierarchy_cases() -> Vec<Case<()>> {
    vec![Case {
        name: "namespaces",
        input: (),
        expect: &[
            (Pg, "DatabaseSchema"),
            (MySql, "SchemaOnly"),
            (MariaDb, "SchemaOnly"),
            (Sqlite, "SchemaOnly"),
            (Engine::SqlServer, "DatabaseSchema"),
            (MongoDb, "SchemaOnly"),
        ],
    }]
}

/// What engine `e`'s filter rules answer of catalogue type `ty`: the result column it is
/// described as (`-`: none), whether it is shown in the session's zone, and the kind its
/// literals are written for (`FilterSql::catalogue_meta`, `catalogue_zoned`, `catalogue_kind`).
pub fn filter_types(e: Engine, ty: &&'static str) -> String {
    match &e.engine().spec().filter {
        Fact::Known(f) => {
            let meta = f.catalogue_meta("c", ty).map_or("-".to_string(), |m| format!("{} {:?}", m.type_name, m.kind));
            format!("{meta} | {} | {:?}", f.catalogue_zoned(ty), f.catalogue_kind(ty))
        }
        Fact::No(why) => format!("No({why:?})"),
        Fact::Unknown(why) => format!("Unknown({why:?})"),
    }
}

/// Catalogue types on each engine; the name of a case is its type.
pub fn filter_type_cases() -> Vec<Case<&'static str>> {
    vec![
        Case {
            name: "tinyint(1)",
            input: "tinyint(1)",
            expect: &[
                (Pg, "- | false | Other"),
                (MySql, "tinyint(1) Integer | false | Number"),
                (MariaDb, "tinyint(1) Integer | false | Number"),
                (Sqlite, "- | false | Number"),
                (Engine::SqlServer, "- | false | Number"),
                (MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "int unsigned",
            input: "int unsigned",
            expect: &[
                (Pg, "- | false | Number"),
                (MySql, "int unsigned Integer | false | Number"),
                (MariaDb, "int unsigned Integer | false | Number"),
                (Sqlite, "- | false | Number"),
                (Engine::SqlServer, "- | false | Number"),
                (MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "timestamp",
            input: "timestamp",
            expect: &[
                (Pg, "- | false | Other"),
                (MySql, "timestamp TimestampTz | true | Other"),
                (MariaDb, "timestamp TimestampTz | true | Other"),
                (Sqlite, "- | false | Other"),
                (Engine::SqlServer, "- | false | Bytes"),
                (MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "datetime",
            input: "datetime",
            expect: &[
                (Pg, "- | false | Other"),
                (MySql, "datetime Timestamp | false | Other"),
                (MariaDb, "datetime Timestamp | false | Other"),
                (Sqlite, "- | false | Other"),
                (Engine::SqlServer, "- | false | Other"),
                (MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "float",
            input: "float",
            expect: &[
                (Pg, "- | false | Other"),
                (MySql, "float Float | false | Real"),
                (MariaDb, "float Float | false | Real"),
                (Sqlite, "- | false | Number"),
                (Engine::SqlServer, "- | false | Number"),
                (MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "double precision",
            input: "double precision",
            expect: &[
                (Pg, "- | false | Number"),
                (MySql, "double precision Other | false | Number"),
                (MariaDb, "double precision Other | false | Number"),
                (Sqlite, "- | false | Number"),
                (Engine::SqlServer, "- | false | Other"),
                (MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "real",
            input: "real",
            expect: &[
                (Pg, "- | false | Real"),
                (MySql, "real Other | false | Number"),
                (MariaDb, "real Other | false | Number"),
                (Sqlite, "- | false | Number"),
                (Engine::SqlServer, "- | false | Number"),
                (MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "bytea",
            input: "bytea",
            expect: &[
                (Pg, "- | false | Bytes"),
                (MySql, "bytea Other | false | Other"),
                (MariaDb, "bytea Other | false | Other"),
                (Sqlite, "- | false | Other"),
                (Engine::SqlServer, "- | false | Other"),
                (MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "varchar(20)",
            input: "varchar(20)",
            expect: &[
                (Pg, "- | false | Text"),
                (MySql, "varchar Text | false | Text"),
                (MariaDb, "varchar Text | false | Text"),
                (Sqlite, "- | false | Text"),
                (Engine::SqlServer, "- | false | Text"),
                (MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "character varying(20)",
            input: "character varying(20)",
            expect: &[
                (Pg, "- | false | Text"),
                (MySql, "character varying Other | false | Other"),
                (MariaDb, "character varying Other | false | Other"),
                (Sqlite, "- | false | Text"),
                (Engine::SqlServer, "- | false | Other"),
                (MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "numeric",
            input: "numeric",
            expect: &[
                (Pg, "- | false | Number"),
                (MySql, "numeric Other | false | Number"),
                (MariaDb, "numeric Other | false | Number"),
                (Sqlite, "- | false | Other"),
                (Engine::SqlServer, "- | false | Number"),
                (MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "point",
            input: "point",
            expect: &[
                (Pg, "- | false | Other"),
                (MySql, "geometry Bytes | false | Other"),
                (MariaDb, "geometry Bytes | false | Other"),
                (Sqlite, "- | false | Number"),
                (Engine::SqlServer, "- | false | Other"),
                (MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "vector",
            input: "vector",
            expect: &[
                (Pg, "- | false | Other"),
                (MySql, "vector Bytes | false | Other"),
                (MariaDb, "vector Bytes | false | Other"),
                (Sqlite, "- | false | Other"),
                (Engine::SqlServer, "- | false | Other"),
                (MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "text[]",
            input: "text[]",
            expect: &[
                (Pg, "- | false | Other"),
                (MySql, "text[] Other | false | Other"),
                (MariaDb, "text[] Other | false | Other"),
                (Sqlite, "- | false | Text"),
                (Engine::SqlServer, "- | false | Other"),
                (MongoDb, "No(NotBuilt)"),
            ],
        },
        Case {
            name: "my_domain",
            input: "my_domain",
            expect: &[
                (Pg, "- | false | Other"),
                (MySql, "my_domain Other | false | Other"),
                (MariaDb, "my_domain Other | false | Other"),
                (Sqlite, "- | false | Other"),
                (Engine::SqlServer, "- | false | Other"),
                (MongoDb, "No(NotBuilt)"),
            ],
        },
    ]
}
