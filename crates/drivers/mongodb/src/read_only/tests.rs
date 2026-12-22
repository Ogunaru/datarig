use super::*;
use bson::doc;

#[test]
fn confirms_builtin_read_role() {
    let reply = doc! {
        "authInfo": {
            "authenticatedUsers": [{ "user": "datarig_ro", "db": "admin" }],
            "authenticatedUserRoles": [{ "role": "read", "db": "shop" }],
            "authenticatedUserPrivileges": [{
                "resource": { "db": "shop", "collection": "" },
                "actions": ["find", "listCollections", "listIndexes", "collStats", "dbStats", "killCursors"]
            }]
        },
        "ok": 1.0
    };
    evaluate_connection_status(&reply).expect("read-only user must be confirmed");
}

#[test]
fn rejects_read_write_role() {
    let reply = doc! {
        "authInfo": {
            "authenticatedUsers": [{ "user": "datarig", "db": "admin" }],
            "authenticatedUserRoles": [{ "role": "readWrite", "db": "shop" }],
            "authenticatedUserPrivileges": []
        },
        "ok": 1.0
    };
    let err = evaluate_connection_status(&reply).expect_err("readWrite must be refused");
    assert!(matches!(
        err,
        DbError::ReadOnlyWrites { fact: WriteFact::DatabaseRole, ref what, .. } if what == "readWrite"
    ));
}

#[test]
fn rejects_unauthenticated_connection() {
    let reply = doc! {
        "authInfo": {
            "authenticatedUsers": [],
            "authenticatedUserRoles": [],
            "authenticatedUserPrivileges": []
        },
        "ok": 1.0
    };
    let err = evaluate_connection_status(&reply).expect_err("anonymous must be refused");
    assert!(matches!(err, DbError::ReadOnlyUnchecked(_)));
}

#[test]
fn rejects_custom_role_with_write_action() {
    let reply = doc! {
        "authInfo": {
            "authenticatedUsers": [{ "user": "custom", "db": "admin" }],
            "authenticatedUserRoles": [{ "role": "analyst", "db": "shop" }],
            "authenticatedUserPrivileges": [{
                "resource": { "db": "shop", "collection": "events" },
                "actions": ["find", "insert"]
            }]
        },
        "ok": 1.0
    };
    let err = evaluate_connection_status(&reply).expect_err("custom role with insert must be refused");
    assert!(matches!(
        err,
        DbError::ReadOnlyWrites { fact: WriteFact::DatabasePermission, ref what, .. } if what == "insert"
    ));
}

#[test]
fn confirms_custom_role_with_read_only_actions() {
    let reply = doc! {
        "authInfo": {
            "authenticatedUsers": [{ "user": "custom_ro", "db": "admin" }],
            "authenticatedUserRoles": [{ "role": "shopReader", "db": "shop" }],
            "authenticatedUserPrivileges": [{
                "resource": { "db": "shop", "collection": "" },
                "actions": ["find", "listCollections", "listIndexes"]
            }]
        },
        "ok": 1.0
    };
    evaluate_connection_status(&reply).expect("custom read-only role confirmed");
}
