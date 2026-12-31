use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderMeta {
    pub id: String,
    pub name: String,
    pub alias: String,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub auth_modes: Option<Vec<String>>,
    #[serde(default)]
    pub no_auth: bool,
    #[serde(default)]
    pub service_kinds: Vec<String>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub models_url: Option<String>,
    #[serde(default)]
    pub headers: Option<HashMap<String, String>>,
    #[serde(default)]
    pub auth_type: Option<String>,
    #[serde(default)]
    pub auth_header: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StaticModelMeta {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default, rename = "type")]
    pub kind_type: Option<String>,
    #[serde(default)]
    pub is_free: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderRegistry {
    pub alias_to_id: HashMap<String, String>,
    #[allow(dead_code)]
    pub id_to_alias: HashMap<String, String>,
    pub providers: HashMap<String, ProviderMeta>,
    #[serde(skip)]
    pub provider_models: HashMap<String, Vec<StaticModelMeta>>,
}

impl ProviderRegistry {
    pub fn load_embedded() -> Self {
        const RAW: &str = include_str!("../../config/providers.json");
        const MODELS_RAW: &str = include_str!("../../config/provider_models.json");
        let mut reg: Self = serde_json::from_str(RAW).expect("embedded providers.json must be valid");
        reg.provider_models = serde_json::from_str(MODELS_RAW)
            .expect("embedded provider_models.json must be valid");
        reg
    }

    pub fn normalize_id(&self, raw: &str) -> String {
        let trimmed = raw.trim();
        if self.providers.contains_key(trimmed) {
            return trimmed.to_string();
        }
        if let Some(id) = self.alias_to_id.get(trimmed) {
            return id.clone();
        }
        let lower = trimmed.to_lowercase();
        if self.providers.contains_key(&lower) {
            return lower;
        }
        if let Some(id) = self.alias_to_id.get(&lower) {
            return id.clone();
        }
        trimmed.to_string()
    }

    pub fn get(&self, id_or_alias: &str) -> Option<&ProviderMeta> {
        let id = self.normalize_id(id_or_alias);
        self.providers.get(&id)
    }

    #[allow(dead_code)]
    pub fn alias_for(&self, id: &str) -> String {
        self.id_to_alias
            .get(id)
            .cloned()
            .unwrap_or_else(|| id.to_string())
    }

    pub fn static_models_for(&self, provider_id: &str, alias: &str) -> &[StaticModelMeta] {
        self.provider_models
            .get(alias)
            .or_else(|| self.provider_models.get(provider_id))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

pub fn is_openai_compatible_provider(id: &str) -> bool {
    id.starts_with("openai-compatible-")
}

pub fn is_anthropic_compatible_provider(id: &str) -> bool {
    id.starts_with("anthropic-compatible-")
}

pub fn is_custom_embedding_provider(id: &str) -> bool {
    id.starts_with("custom-embedding-")
}

pub fn is_custom_node_provider(id: &str) -> bool {
    is_openai_compatible_provider(id)
        || is_anthropic_compatible_provider(id)
        || is_custom_embedding_provider(id)
}
