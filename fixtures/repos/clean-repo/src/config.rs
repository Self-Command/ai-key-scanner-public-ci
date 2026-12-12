use std::env;

#[derive(Debug)]
pub struct Settings {
    pub service_name: String,
    pub bind_address: String,
    pub log_level: String,
}

impl Settings {
    pub fn from_env() -> Self {
        Self {
            service_name: env::var("SERVICE_NAME").unwrap_or_else(|_| "clean-repo".into()),
            bind_address: env::var("BIND_ADDRESS").unwrap_or_else(|_| "127.0.0.1:8080".into()),
            log_level: env::var("LOG_LEVEL").unwrap_or_else(|_| "info".into()),
        }
    }
}
