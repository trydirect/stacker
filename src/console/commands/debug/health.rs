use crate::configuration::get_configuration;
use crate::health::{dependency_report, HealthChecker};
use actix_web::{rt, Result};
use sqlx::postgres::PgPoolOptions;
use std::sync::Arc;
use std::time::Duration;

/// `console debug health`: the dependency table the server prints at startup,
/// on demand. Runs inside the container; nothing is exposed over the network.
pub struct HealthCommand;

impl HealthCommand {
    pub fn new() -> Self {
        Self
    }
}

impl Default for HealthCommand {
    fn default() -> Self {
        Self::new()
    }
}

impl crate::console::commands::CallableTrait for HealthCommand {
    fn call(&self) -> Result<(), Box<dyn std::error::Error>> {
        rt::System::new().block_on(async {
            let settings = get_configuration()?;
            // Lazy: an unreachable database is a row in the table, not a crash.
            let pool = PgPoolOptions::new()
                .acquire_timeout(Duration::from_secs(5))
                .connect_lazy(&settings.database.connection_string())?;

            let checker = HealthChecker::new(Arc::new(pool), Arc::new(settings));
            println!("{}", dependency_report(&checker).await);
            Ok(())
        })
    }
}
