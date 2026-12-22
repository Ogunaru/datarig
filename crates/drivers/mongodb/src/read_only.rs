//! Read-only proof for MongoDB sessions (`opts.read_only == true`).
//!
//! Queries `{ connectionStatus: 1, showPrivileges: true }` on `admin` and verifies that the
//! authenticated account holds strictly read-only roles and privileges. Unauthenticated
//! connections (where any write may succeed) and accounts with write or admin roles are refused.

use crate::connect::MongoConn;
use bson::{Bson, Document, doc};
use datarig_core::driver::{DbError, WriteFact};

/// Built-in MongoDB roles known to grant strictly read-only access.
const READ_ONLY_BUILTIN_ROLES: &[&str] = &["read", "readAnyDatabase", "clusterMonitor"];

/// Built-in MongoDB roles that are definitely capable of writing or administering the cluster.
const KNOWN_WRITE_ROLES: &[&str] = &[
    "readWrite",
    "readWriteAnyDatabase",
    "dbAdmin",
    "dbAdminAnyDatabase",
    "dbOwner",
    "userAdmin",
    "userAdminAnyDatabase",
    "clusterAdmin",
    "clusterManager",
    "hostManager",
    "root",
    "restore",
    "atlasAdmin",
    "__system",
];

/// Privilege actions permitted for a read-only MongoDB session.
const READ_ONLY_ACTIONS: &[&str] = &[
    "buildInfo",
    "changeStream",
    "collStats",
    "connectionStatus",
    "connPoolStats",
    "dbHash",
    "dbStats",
    "find",
    "getCmdLineOpts",
    "getLog",
    "getParameter",
    "hostInfo",
    "indexStats",
    "inprog",
    "killCursors",
    "listCollections",
    "listDatabases",
    "listIndexes",
    "listSearchIndexes",
    "listSessions",
    "listShards",
    "netstat",
    "ping",
    "planCacheRead",
    "replSetGetConfig",
    "replSetGetStatus",
    "serverStatus",
    "storageDetails",
    "top",
    "validate",
    "viewRole",
    "viewUser",
    "whatsmyuri",
];

/// Prove via `connectionStatus` that the current connection's authenticated account cannot write.
pub(crate) async fn prove(conn: &mut MongoConn) -> Result<(), DbError> {
    let cmd = doc! { "connectionStatus": 1i32, "showPrivileges": true };
    let reply = conn
        .run_command("admin", &cmd)
        .await
        .map_err(|e| DbError::ReadOnlyUnchecked(format!("connectionStatus failed: {}", e.into_db_error().raw())))?;
    evaluate_connection_status(&reply)
}

/// Pure evaluator of a `connectionStatus` response document (unit-tested directly).
pub(crate) fn evaluate_connection_status(reply: &Document) -> Result<(), DbError> {
    let auth_info = reply
        .get_document("authInfo")
        .map_err(|_| DbError::ReadOnlyUnchecked("connectionStatus reply missing authInfo".into()))?;

    let users = auth_info.get_array("authenticatedUsers").ok();
    if users.is_none_or(|u| u.is_empty()) {
        return Err(DbError::ReadOnlyUnchecked(
            "unauthenticated MongoDB connection cannot be proven read-only".into(),
        ));
    }

    let roles = auth_info.get_array("authenticatedUserRoles").ok();
    let Some(roles) = roles.filter(|r| !r.is_empty()) else {
        return Err(DbError::ReadOnlyUnchecked("authenticated user has no reported roles".into()));
    };

    let mut all_roles_known_ro = true;
    for entry in roles {
        let Some(role_doc) = entry.as_document() else {
            return Err(DbError::ReadOnlyUnchecked("malformed role entry in connectionStatus".into()));
        };
        let role = role_doc.get_str("role").unwrap_or_default();
        let db = role_doc.get_str("db").ok().filter(|s| !s.is_empty()).map(str::to_string);

        if KNOWN_WRITE_ROLES.contains(&role) {
            return Err(DbError::ReadOnlyWrites {
                fact: WriteFact::DatabaseRole,
                what: role.to_string(),
                database: db,
            });
        }
        if !READ_ONLY_BUILTIN_ROLES.contains(&role) {
            all_roles_known_ro = false;
        }
    }

    // Inspect flattened privileges when present; reject any non-read action even on custom roles.
    let privileges = auth_info.get_array("authenticatedUserPrivileges").ok();
    if let Some(privs) = privileges
        && !privs.is_empty()
    {
        for p in privs {
            let Some(pdoc) = p.as_document() else {
                return Err(DbError::ReadOnlyUnchecked("malformed privilege entry in connectionStatus".into()));
            };
            let db = pdoc
                .get_document("resource")
                .ok()
                .and_then(|r| r.get_str("db").ok())
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let Some(actions) = pdoc.get_array("actions").ok() else {
                return Err(DbError::ReadOnlyUnchecked("privilege missing actions array".into()));
            };
            for act in actions {
                let Some(act_name) = act.as_str() else {
                    return Err(DbError::ReadOnlyUnchecked("non-string action in privilege".into()));
                };
                if !READ_ONLY_ACTIONS.contains(&act_name) {
                    return Err(DbError::ReadOnlyWrites {
                        fact: WriteFact::DatabasePermission,
                        what: act_name.to_string(),
                        database: db,
                    });
                }
            }
        }
        return Ok(());
    }

    if all_roles_known_ro {
        return Ok(());
    }

    // Custom role without flattened privileges cannot be proven read-only.
    let role_names: Vec<String> = roles
        .iter()
        .filter_map(Bson::as_document)
        .filter_map(|d| d.get_str("role").ok())
        .map(str::to_string)
        .collect();
    Err(DbError::ReadOnlyUnchecked(format!(
        "cannot verify custom roles without privileges: {}",
        role_names.join(", ")
    )))
}

#[cfg(test)]
mod tests;
