//! Driver registry: maps a profile's `driver` name to an implementation. The core crate only
//! defines the [`Driver`] interface; this is where concrete driver crates are plugged in.
//! Tests replace the registry ([`crate::app::App::set_drivers`]) with fake drivers whose
//! sessions are plain channels.

use datarig_core::driver::Driver;
use datarig_core::engine::{self, EngineId, Expected};
use datarig_driver_mongodb::MongoDriver;
use datarig_driver_mssql::MssqlDriver;
use datarig_driver_mysql::MyDriver;
use datarig_driver_postgres::PgDriver;
use datarig_driver_sqlite::SqliteDriver;
use std::sync::Arc;

/// The driver name of MariaDB's row in the profile form and of its icon
/// (`EngineSpec::form_key`).
pub const MARIADB_FORM_KEY: &str = "mariadb";

/// Looks a driver up by the profile's `driver` name.
pub type DriverLookup = Arc<dyn Fn(&str) -> Option<Arc<dyn Driver>> + Send + Sync>;

pub(crate) fn driver_for(name: &str) -> Option<Arc<dyn Driver>> {
    match engine::expected(name) {
        // A family's engines share one driver: the named engine's.
        Expected::One(id) | Expected::Family { named: id, .. } => Some(serving(id)),
        Expected::Unknown(_) => None,
    }
}

/// The driver that serves engine `id`.
fn serving(id: EngineId) -> Arc<dyn Driver> {
    match id {
        EngineId::Postgres => Arc::new(PgDriver),
        EngineId::MySql | EngineId::MariaDb => Arc::new(MyDriver),
        EngineId::Sqlite => Arc::new(SqliteDriver),
        EngineId::SqlServer => Arc::new(MssqlDriver),
        EngineId::MongoDb => Arc::new(MongoDriver),
    }
}

#[cfg(test)]
mod tests;
