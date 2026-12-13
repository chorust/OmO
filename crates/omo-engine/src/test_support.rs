use duckdb::{Config, Connection};

use crate::{
    bootstrap::{BootstrapError, run_channel_load_for_test},
    config::Channel,
    conn::BootstrappedConn,
};

pub fn run_channel_load(
    channel: Channel,
    load: impl FnOnce(Channel) -> Result<(), String>,
) -> Result<(), BootstrapError> {
    run_channel_load_for_test(channel, load)
}

pub fn connection(conn: &BootstrappedConn) -> Result<&Connection, BootstrapError> {
    conn.connection()
}

pub fn new_unbootstrapped_conn() -> Result<BootstrappedConn, BootstrapError> {
    let config =
        Config::default()
            .with("threads", "1")
            .map_err(|error| BootstrapError::DuckDb {
                stage: "test_config",
                reason: error.to_string(),
            })?;
    let connection = Connection::open_with_flags(":memory:", config).map_err(|error| {
        BootstrapError::DuckDb {
            stage: "test_connection",
            reason: error.to_string(),
        }
    })?;
    Ok(BootstrappedConn::from_test_connection(connection))
}
