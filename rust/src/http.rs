//! One shared HTTP client for the whole process (rustls, no system roots needed).
use std::sync::OnceLock;

static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

/// Returns the process-wide client, building it on first use.
pub fn client() -> &'static reqwest::Client {
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent("izies-pet")
            .pool_max_idle_per_host(2)
            .build()
            .expect("failed to build HTTP client")
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn client_is_shared() {
        let a: *const reqwest::Client = super::client();
        let b: *const reqwest::Client = super::client();
        assert_eq!(a, b);
    }
}
