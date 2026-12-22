//! MongoDB driver's engine-seam module: the single place in `datarig-driver-mongodb` that names
//! `EngineId::MongoDb` and `EngineFacts::MongoDb`.

use datarig_core::driver::{Capabilities, SessionRole};
use datarig_core::engine::{
    EngineFacts, EngineId, Fact, MongoFacts, OpenVerdict, PingIdentity, Provider, ReadOnlyProof, ServerFacts, Topology,
    Version, Why,
};

/// The engine this driver serves.
pub(crate) const ENGINES: &[EngineId] = &[EngineId::MongoDb];

/// Phase 1 capabilities of the MongoDB driver.
pub(crate) fn capabilities() -> Capabilities {
    Capabilities {
        server_paging: true,
        introspection: true,
        key_metadata: false,
        contexts: false,
        structure: true,
        routines: false,
        ddl: false,
        explain: None,
        reads_held_to_end: false,
        export: false,
        manual_commit: false,
        edit: None,
        monitor: false,
    }
}

/// Build [`ServerFacts`] from the version string returned by `buildInfo` (if available).
pub(crate) fn facts_of(version_text: Option<&str>) -> ServerFacts {
    let version = version_text
        .and_then(Version::parse)
        .map_or(Fact::Unknown(Why::VersionUnknown), Fact::Known);
    ServerFacts {
        version,
        version_text: version_text.map(str::to_string),
        provider: Fact::Known(Provider::Standard),
        topology: Fact::Known(Topology::Direct),
        detail: EngineFacts::MongoDb(MongoFacts {}),
    }
}

/// Build [`PingIdentity`] from [`ServerFacts`].
pub(crate) fn identity(facts: &ServerFacts) -> PingIdentity {
    PingIdentity { engine: Fact::Known(EngineId::MongoDb), version: facts.version.clone() }
}

/// Ask MongoDB's engine spec whether a read-only session of `role` may open given `proof`.
pub(crate) fn check_read_only(role: SessionRole, proof: ReadOnlyProof) -> OpenVerdict {
    EngineId::MongoDb.spec().session.read_only_open(role, proof)
}
