//! BitRouter Cloud account settings, and this application's account
//! persistence and assembly.

/// Account credential persistence and schema.
pub(crate) mod credentials;
/// Account credential resolution for hosted requests.
pub(crate) mod manager;
/// Account OAuth configuration resolution.
pub mod settings;

mod transaction;
