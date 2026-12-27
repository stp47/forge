use std::path::Path;
use std::sync::Arc;

use forge_server::Config;
use forge_server::config::ModelConfig;

pub const TOKEN: &str = "test-token-123456";

pub fn config(data: &Path, projects: &Path) -> Arc<Config> {
    Arc::new(Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        data_dir: data.to_path_buf(),
        projects_dir: projects.to_path_buf(),
        static_dir: Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../static")
            .canonicalize()
            .unwrap(),
        cookie_secure: false,
        token: TOKEN.into(),
        token_source: "test".into(),
        model: ModelConfig {
            base_url: "http://127.0.0.1:1/v1".into(),
            api_key: String::new(),
            key_source: "test".into(),
            model: "test".into(),
            max_tokens: Some(1024),
            temperature: 0.0,
            timeout: std::time::Duration::from_secs(30),
            allow_net: false,
            context_limit: 8000,
            compact_at: None,
            reasoning_effort: None,
        },
        token_file: "/nonexistent/token".into(),
        toolchains: None,
        web: Default::default(),
        limits: Default::default(),
        child_env: Vec::new(),
        env_file: "/nonexistent/env.sh".into(),
    })
}
