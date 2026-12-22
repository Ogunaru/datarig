//! The engines by name, and what a profile names before any server answered.

/// A database engine datarig serves. On a connection it is decided from the server's own
/// reports, never from the profile alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EngineId {
    Postgres,
    MySql,
    MariaDb,
    Sqlite,
    SqlServer,
    MongoDb,
}

/// The engines a profile's driver name allows before any server answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Expected {
    /// Only this engine serves the name.
    One(EngineId),
    /// Any engine of this family may answer (a MySQL profile may reach MariaDB, and the
    /// reverse): the server decides. `named` is the engine the name names, whose spec the
    /// profile reads before connect.
    Family { named: EngineId, family: &'static [EngineId] },
    /// No engine serves the name, kept as written.
    Unknown(String),
}

impl Expected {
    /// The engine the name names (of a family too); `None` for a name no engine serves.
    pub fn named(&self) -> Option<EngineId> {
        match self {
            Expected::One(id) | Expected::Family { named: id, .. } => Some(*id),
            Expected::Unknown(_) => None,
        }
    }

    /// Whether engine `e` may answer a profile that expects this: the one engine, or any of the
    /// family; none for a name no engine serves.
    pub fn admits(&self, e: EngineId) -> bool {
        match self {
            Expected::One(id) => *id == e,
            Expected::Family { family, .. } => family.contains(&e),
            Expected::Unknown(_) => false,
        }
    }
}
