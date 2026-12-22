use std::time::Duration;

use crate::error::CliError;

/// Builds a configured HTTP client for OIM REST API requests.
///
/// # Errors
///
/// Returns [`CliError::Http`] if the TLS backend or client builder fails to initialize.
pub fn rest_client(
    timeout_secs: u64,
    accept_invalid_certs: bool,
) -> Result<reqwest::Client, CliError> {
    let client = reqwest::Client::builder()
        .danger_accept_invalid_certs(accept_invalid_certs)
        .timeout(Duration::from_secs(timeout_secs))
        .build()?;

    Ok(client)
}
