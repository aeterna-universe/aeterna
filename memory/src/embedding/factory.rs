use serde::{Deserialize, Serialize};
use std::sync::Arc;

use mk_core::traits::EmbeddingService;

#[derive(Debug, thiserror::Error)]
pub enum EmbeddingFactoryError {
    #[error("Embedding provider configuration error: {0}")]
    Configuration(String),
    #[error("Embedding provider unavailable in this build: {0}")]
    Unavailable(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EmbeddingProviderType {
    Openai,
    Google,
    Bedrock,
    #[default]
    None,
}

impl std::fmt::Display for EmbeddingProviderType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EmbeddingProviderType::Openai => write!(f, "openai"),
            EmbeddingProviderType::Google => write!(f, "google"),
            EmbeddingProviderType::Bedrock => write!(f, "bedrock"),
            EmbeddingProviderType::None => write!(f, "none"),
        }
    }
}

impl std::str::FromStr for EmbeddingProviderType {
    type Err = EmbeddingFactoryError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "openai" => Ok(EmbeddingProviderType::Openai),
            "google" | "vertex" | "vertex_ai" | "vertexai" | "gemini" => {
                Ok(EmbeddingProviderType::Google)
            }
            "bedrock" | "aws_bedrock" | "aws-bedrock" => Ok(EmbeddingProviderType::Bedrock),
            "none" => Ok(EmbeddingProviderType::None),
            _ => Err(EmbeddingFactoryError::Configuration(format!(
                "Unknown embedding provider: {s}. Valid options: openai, google, bedrock, none"
            ))),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct OpenAiEmbeddingConfig {
    pub model: String,
    pub api_key: String,
    /// Optional override for the OpenAI-compatible API base URL. See
    /// [`crate::llm::factory::OpenAiLlmConfig::base_url`] for context.
    pub base_url: Option<String>,
    /// Vector size the endpoint returns (`AETERNA_OPENAI_EMBEDDING_DIMENSION`).
    /// Needed for OpenAI-compatible servers whose model the service does not
    /// know (for example a local `bge-small-en-v1.5` server returns 384);
    /// `None` keeps the built-in table (1536 for unknown models). It sizes
    /// the Qdrant collections; it is not sent to the endpoint.
    #[serde(default)]
    pub dimension: Option<usize>,
}

impl OpenAiEmbeddingConfig {
    pub fn from_env() -> Result<Self, EmbeddingFactoryError> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// Same as [`Self::from_env`] with an injectable variable lookup.
    pub fn from_lookup(
        get: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, EmbeddingFactoryError> {
        let dimension = match get("AETERNA_OPENAI_EMBEDDING_DIMENSION").filter(|v| !v.is_empty()) {
            Some(v) => Some(v.parse::<usize>().ok().filter(|n| *n > 0).ok_or_else(|| {
                EmbeddingFactoryError::Configuration(format!(
                    "AETERNA_OPENAI_EMBEDDING_DIMENSION must be a positive integer, got {v:?}"
                ))
            })?),
            None => None,
        };
        Ok(Self {
            model: get("AETERNA_OPENAI_EMBEDDING_MODEL")
                .unwrap_or_else(|| "text-embedding-3-small".to_string()),
            api_key: get("OPENAI_API_KEY").ok_or_else(|| {
                EmbeddingFactoryError::Configuration("OPENAI_API_KEY not set".into())
            })?,
            base_url: get("AETERNA_OPENAI_BASE_URL").filter(|s| !s.is_empty()),
            dimension,
        })
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct GoogleEmbeddingConfig {
    pub project_id: String,
    pub location: String,
    pub model: String,
}

impl GoogleEmbeddingConfig {
    pub fn from_env() -> Result<Self, EmbeddingFactoryError> {
        Ok(Self {
            project_id: std::env::var("AETERNA_GOOGLE_PROJECT_ID").map_err(|_| {
                EmbeddingFactoryError::Configuration("AETERNA_GOOGLE_PROJECT_ID not set".into())
            })?,
            location: std::env::var("AETERNA_GOOGLE_LOCATION").map_err(|_| {
                EmbeddingFactoryError::Configuration("AETERNA_GOOGLE_LOCATION not set".into())
            })?,
            model: std::env::var("AETERNA_GOOGLE_EMBEDDING_MODEL").map_err(|_| {
                EmbeddingFactoryError::Configuration(
                    "AETERNA_GOOGLE_EMBEDDING_MODEL not set".into(),
                )
            })?,
        })
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct BedrockEmbeddingConfig {
    pub region: String,
    pub model_id: String,
}

impl BedrockEmbeddingConfig {
    pub fn from_env() -> Result<Self, EmbeddingFactoryError> {
        Ok(Self {
            region: std::env::var("AETERNA_BEDROCK_REGION").map_err(|_| {
                EmbeddingFactoryError::Configuration("AETERNA_BEDROCK_REGION not set".into())
            })?,
            model_id: std::env::var("AETERNA_BEDROCK_EMBEDDING_MODEL").map_err(|_| {
                EmbeddingFactoryError::Configuration(
                    "AETERNA_BEDROCK_EMBEDDING_MODEL not set".into(),
                )
            })?,
        })
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct EmbeddingProviderConfig {
    pub provider_type: EmbeddingProviderType,
    pub openai: Option<OpenAiEmbeddingConfig>,
    pub google: Option<GoogleEmbeddingConfig>,
    pub bedrock: Option<BedrockEmbeddingConfig>,
}

impl EmbeddingProviderConfig {
    pub fn from_env() -> Result<Self, EmbeddingFactoryError> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// Provider selection: `AETERNA_EMBEDDING_PROVIDER` when set, otherwise
    /// `AETERNA_LLM_PROVIDER` (the historical behaviour, one provider for
    /// both). An LLM-only provider (`anthropic`) needs an explicit
    /// `AETERNA_EMBEDDING_PROVIDER`.
    pub fn from_lookup(
        get: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, EmbeddingFactoryError> {
        let provider_type: EmbeddingProviderType =
            match get("AETERNA_EMBEDDING_PROVIDER").filter(|v| !v.trim().is_empty()) {
                Some(explicit) => explicit.parse()?,
                None => {
                    let llm = get("AETERNA_LLM_PROVIDER").unwrap_or_else(|| "none".to_string());
                    if matches!(llm.to_lowercase().as_str(), "anthropic" | "claude") {
                        return Err(EmbeddingFactoryError::Configuration(format!(
                            "AETERNA_LLM_PROVIDER={llm} has no embedding API; set \
                             AETERNA_EMBEDDING_PROVIDER (openai, google, bedrock or none)"
                        )));
                    }
                    llm.parse()?
                }
            };

        Ok(Self {
            provider_type,
            openai: matches!(provider_type, EmbeddingProviderType::Openai)
                .then(|| OpenAiEmbeddingConfig::from_lookup(&get))
                .transpose()?,
            google: matches!(provider_type, EmbeddingProviderType::Google)
                .then(GoogleEmbeddingConfig::from_env)
                .transpose()?,
            bedrock: matches!(provider_type, EmbeddingProviderType::Bedrock)
                .then(BedrockEmbeddingConfig::from_env)
                .transpose()?,
        })
    }
}

pub fn create_embedding_service_from_env() -> Result<
    Option<
        Arc<dyn EmbeddingService<Error = Box<dyn std::error::Error + Send + Sync>> + Send + Sync>,
    >,
    EmbeddingFactoryError,
> {
    let config = EmbeddingProviderConfig::from_env()?;
    create_embedding_service(config)
}

pub fn create_embedding_service(
    config: EmbeddingProviderConfig,
) -> Result<
    Option<
        Arc<dyn EmbeddingService<Error = Box<dyn std::error::Error + Send + Sync>> + Send + Sync>,
    >,
    EmbeddingFactoryError,
> {
    match config.provider_type {
        EmbeddingProviderType::None => Ok(None),
        EmbeddingProviderType::Openai => {
            #[allow(unused_variables)]
            let openai = config.openai.ok_or_else(|| {
                EmbeddingFactoryError::Configuration("OpenAI embedding config missing".into())
            })?;

            #[cfg(feature = "embedding-integration")]
            {
                let mut service = super::openai::OpenAIEmbeddingService::new(
                    openai.api_key,
                    &openai.model,
                    openai.base_url.as_deref(),
                );
                if let Some(dimension) = openai.dimension {
                    service = service.with_dimension(dimension);
                }
                Ok(Some(Arc::new(service)))
            }

            #[cfg(not(feature = "embedding-integration"))]
            {
                return Err(EmbeddingFactoryError::Unavailable(
                    "openai embeddings require the embedding-integration feature".into(),
                ));
            }
        }
        EmbeddingProviderType::Google => {
            let google = config.google.ok_or_else(|| {
                EmbeddingFactoryError::Configuration("Google embedding config missing".into())
            })?;

            #[cfg(feature = "google-provider")]
            {
                let service = super::google::GoogleEmbeddingService::new(
                    google.project_id,
                    google.location,
                    google.model,
                );
                Ok(Some(Arc::new(service)))
            }

            #[cfg(not(feature = "google-provider"))]
            {
                let _ = google;
                return Err(EmbeddingFactoryError::Unavailable(
                    "google support requires the google-provider feature".into(),
                ));
            }
        }
        EmbeddingProviderType::Bedrock => {
            let bedrock = config.bedrock.ok_or_else(|| {
                EmbeddingFactoryError::Configuration("Bedrock embedding config missing".into())
            })?;

            #[cfg(feature = "bedrock-provider")]
            {
                let service =
                    super::bedrock::BedrockEmbeddingService::new(bedrock.region, bedrock.model_id);
                Ok(Some(Arc::new(service)))
            }

            #[cfg(not(feature = "bedrock-provider"))]
            {
                let _ = bedrock;
                return Err(EmbeddingFactoryError::Unavailable(
                    "bedrock support requires the bedrock-provider feature".into(),
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_provider_aliases() {
        assert_eq!(
            "openai".parse::<EmbeddingProviderType>().unwrap(),
            EmbeddingProviderType::Openai
        );
        assert_eq!(
            "vertexai".parse::<EmbeddingProviderType>().unwrap(),
            EmbeddingProviderType::Google
        );
        assert_eq!(
            "bedrock".parse::<EmbeddingProviderType>().unwrap(),
            EmbeddingProviderType::Bedrock
        );
        assert_eq!(
            "none".parse::<EmbeddingProviderType>().unwrap(),
            EmbeddingProviderType::None
        );
    }

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |k| map.get(k).cloned()
    }

    #[test]
    fn embedding_provider_defaults_to_the_llm_provider() {
        let cfg = EmbeddingProviderConfig::from_lookup(lookup(&[
            ("AETERNA_LLM_PROVIDER", "openai"),
            ("OPENAI_API_KEY", "sk"),
        ]))
        .unwrap();
        assert_eq!(cfg.provider_type, EmbeddingProviderType::Openai);
        let none = EmbeddingProviderConfig::from_lookup(lookup(&[])).unwrap();
        assert_eq!(none.provider_type, EmbeddingProviderType::None);
    }

    #[test]
    fn explicit_embedding_provider_wins_over_the_llm_provider() {
        let cfg = EmbeddingProviderConfig::from_lookup(lookup(&[
            ("AETERNA_LLM_PROVIDER", "anthropic"),
            ("AETERNA_EMBEDDING_PROVIDER", "openai"),
            ("OPENAI_API_KEY", "unused"),
            ("AETERNA_OPENAI_BASE_URL", "http://127.0.0.1:8081/v1"),
            ("AETERNA_OPENAI_EMBEDDING_MODEL", "BAAI/bge-small-en-v1.5"),
            ("AETERNA_OPENAI_EMBEDDING_DIMENSION", "384"),
        ]))
        .unwrap();
        assert_eq!(cfg.provider_type, EmbeddingProviderType::Openai);
        let openai = cfg.openai.expect("openai config");
        assert_eq!(openai.dimension, Some(384));
        assert_eq!(openai.base_url.as_deref(), Some("http://127.0.0.1:8081/v1"));
        assert_eq!(openai.model, "BAAI/bge-small-en-v1.5");
    }

    #[test]
    fn an_llm_only_provider_needs_an_explicit_embedding_provider() {
        let err =
            EmbeddingProviderConfig::from_lookup(lookup(&[("AETERNA_LLM_PROVIDER", "anthropic")]))
                .unwrap_err();
        assert!(
            err.to_string().contains("AETERNA_EMBEDDING_PROVIDER"),
            "{err}"
        );
    }

    #[test]
    fn invalid_embedding_dimension_is_rejected() {
        let err = OpenAiEmbeddingConfig::from_lookup(lookup(&[
            ("OPENAI_API_KEY", "sk"),
            ("AETERNA_OPENAI_EMBEDDING_DIMENSION", "zero"),
        ]))
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("AETERNA_OPENAI_EMBEDDING_DIMENSION")
        );
    }

    #[test]
    #[cfg(feature = "embedding-integration")]
    fn configured_dimension_sizes_the_openai_service() {
        let service = create_embedding_service(EmbeddingProviderConfig {
            provider_type: EmbeddingProviderType::Openai,
            openai: Some(OpenAiEmbeddingConfig {
                model: "BAAI/bge-small-en-v1.5".into(),
                api_key: "unused".into(),
                base_url: Some("http://127.0.0.1:9/v1".into()),
                dimension: Some(384),
            }),
            ..Default::default()
        })
        .unwrap()
        .expect("service");
        assert_eq!(service.dimension(), 384);
    }

    #[test]
    fn rejects_unknown_provider() {
        let err = "wat".parse::<EmbeddingProviderType>().unwrap_err();
        assert!(err.to_string().contains("Unknown embedding provider"));
    }

    #[test]
    fn none_provider_returns_no_service() {
        let config = EmbeddingProviderConfig {
            provider_type: EmbeddingProviderType::None,
            openai: None,
            google: None,
            bedrock: None,
        };

        let service = create_embedding_service(config).unwrap();
        assert!(service.is_none());
    }

    #[test]
    #[cfg(not(feature = "bedrock-provider"))]
    fn bedrock_provider_is_explicitly_unavailable() {
        let config = EmbeddingProviderConfig {
            provider_type: EmbeddingProviderType::Bedrock,
            openai: None,
            google: None,
            bedrock: Some(BedrockEmbeddingConfig {
                region: "eu-west-1".into(),
                model_id: "amazon.titan-embed-text-v2:0".into(),
            }),
        };

        let err = match create_embedding_service(config) {
            Ok(_) => panic!("expected bedrock provider to be unavailable"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("bedrock"));
    }

    #[test]
    #[cfg(feature = "bedrock-provider")]
    fn bedrock_provider_is_constructed_when_feature_enabled() {
        let config = EmbeddingProviderConfig {
            provider_type: EmbeddingProviderType::Bedrock,
            openai: None,
            google: None,
            bedrock: Some(BedrockEmbeddingConfig {
                region: "us-east-1".into(),
                model_id: "amazon.titan-embed-text-v2:0".into(),
            }),
        };

        let service = create_embedding_service(config).unwrap();
        assert!(service.is_some());
    }
}
