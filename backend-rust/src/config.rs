use std::env;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct AppConfig {
    pub port: u16,
    pub database_url: Option<String>,
    #[allow(dead_code)]
    pub data_dir: PathBuf,
    pub sqlite_path: PathBuf,
    pub frontend_dist: PathBuf,
    #[allow(dead_code)]
    pub frontend_origin: String,
    pub jwt_secret: String,
    pub api_key_secret: String,
    pub initial_password: Option<String>,
    pub auth_cookie_secure: bool,
    pub node_fallback_url: Option<String>,
    pub allow_private_upstreams: bool,
    pub enable_request_logs: bool,
    pub enable_translator: bool,
    pub version: String,
}

impl AppConfig {
    pub fn from_env() -> Self {
        let port = env::var("PORT")
            .ok()
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or(3000);

        let database_url = env::var("DATABASE_URL")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());

        let data_dir = env::var("DATA_DIR")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let home = env::var("HOME").unwrap_or_else(|_| ".".to_string());
                PathBuf::from(home).join(".9router-v3")
            });

        let sqlite_path = data_dir.join("db").join("data.sqlite");

        let frontend_dist = env::var("FRONTEND_DIST")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("../frontend/dist"));

        let frontend_origin = env::var("FRONTEND_ORIGIN")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| format!("http://localhost:{port}"));

        let jwt_secret = load_or_create_secret("JWT_SECRET", &data_dir.join("jwt-secret"));
        let api_key_secret =
            load_or_create_secret("API_KEY_SECRET", &data_dir.join("api-key-secret"));

        let initial_password = env::var("INITIAL_PASSWORD")
            .ok()
            .filter(|v| !v.is_empty());

        let auth_cookie_secure = env::var("AUTH_COOKIE_SECURE")
            .map(|v| v == "true" || v == "1")
            .unwrap_or(false);

        let node_fallback_url = env::var("NODE_FALLBACK_URL")
            .ok()
            .map(|v| v.trim().trim_end_matches('/').to_string())
            .filter(|v| !v.is_empty());

        let allow_private_upstreams = env::var("ALLOW_PRIVATE_UPSTREAMS")
            .map(|v| v == "true" || v == "1")
            .unwrap_or(false);

        let enable_request_logs = env::var("ENABLE_REQUEST_LOGS")
            .map(|v| v == "true" || v == "1")
            .unwrap_or(false);

        let enable_translator = env::var("ENABLE_TRANSLATOR")
            .map(|v| v == "true" || v == "1")
            .unwrap_or(false);

        Self {
            port,
            database_url,
            data_dir,
            sqlite_path,
            frontend_dist,
            frontend_origin,
            jwt_secret,
            api_key_secret,
            initial_password,
            auth_cookie_secure,
            node_fallback_url,
            allow_private_upstreams,
            enable_request_logs,
            enable_translator,
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }
}

fn load_or_create_secret(env_key: &str, file_path: &PathBuf) -> String {
    if let Ok(v) = env::var(env_key) {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Ok(content) = std::fs::read_to_string(file_path) {
        let trimmed = content.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    let generated = hex::encode(bytes);
    if let Some(parent) = file_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(err) = write_secret_file(file_path, &generated) {
        tracing::warn!(?err, "could not persist generated secret; keeping in memory");
    }
    generated
}

#[cfg(unix)]
fn write_secret_file(path: &PathBuf, secret: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(secret.as_bytes())
}

#[cfg(not(unix))]
fn write_secret_file(path: &PathBuf, secret: &str) -> std::io::Result<()> {
    std::fs::write(path, secret)
}
