//! Adapter from [`mk_core::traits::LlmService`] to [`LlmClient`].
//!
//! The knowledge crate's generators (hindsight notes, summaries) are written
//! against [`LlmClient`], while the server resolves a per-tenant
//! `LlmService`. [`LlmServiceClient`] joins them: it forwards prompts to
//! `LlmService::generate`.
//!
//! `LlmService` has a single prompt parameter, so
//! [`LlmClient::complete_with_system`] sends the system prompt and the user
//! prompt as one string joined by [`SYSTEM_USER_SEPARATOR`].

use std::error::Error;
use std::sync::Arc;

use async_trait::async_trait;
use mk_core::traits::LlmService;

use super::{LlmClient, LlmError};

/// Marker line placed between the system and the user prompt.
pub const SYSTEM_USER_SEPARATOR: &str =
    "\n\n--- END OF SYSTEM INSTRUCTIONS; USER INPUT FOLLOWS ---\n\n";

/// Type-erased service the adapter wraps.
pub type DynLlmService = dyn LlmService<Error = Box<dyn Error + Send + Sync>>;

/// [`LlmClient`] backed by an `Arc<dyn LlmService>`.
#[derive(Clone)]
pub struct LlmServiceClient {
    service: Arc<DynLlmService>,
}

impl LlmServiceClient {
    #[must_use]
    pub fn new(service: Arc<DynLlmService>) -> Self {
        Self { service }
    }

    async fn generate(&self, prompt: &str) -> Result<String, LlmError> {
        self.service
            .generate(prompt)
            .await
            .map_err(|e| LlmError::RequestFailed(e.to_string()))
    }
}

#[async_trait]
impl LlmClient for LlmServiceClient {
    async fn complete(&self, prompt: &str) -> Result<String, LlmError> {
        self.generate(prompt).await
    }

    async fn complete_with_system(&self, system: &str, user: &str) -> Result<String, LlmError> {
        let prompt = format!("{system}{SYSTEM_USER_SEPARATOR}{user}");
        self.generate(&prompt).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mk_core::types::{Policy, ValidationResult};
    use std::sync::Mutex;

    struct RecordingService {
        prompts: Mutex<Vec<String>>,
        reply: Result<String, String>,
    }

    #[async_trait]
    impl LlmService for RecordingService {
        type Error = Box<dyn Error + Send + Sync>;

        async fn generate(&self, prompt: &str) -> Result<String, Self::Error> {
            self.prompts.lock().unwrap().push(prompt.to_string());
            self.reply.clone().map_err(Into::into)
        }

        async fn analyze_drift(
            &self,
            _content: &str,
            _policies: &[Policy],
        ) -> Result<ValidationResult, Self::Error> {
            Err("not used".into())
        }
    }

    fn client(reply: Result<String, String>) -> (LlmServiceClient, Arc<RecordingService>) {
        let svc = Arc::new(RecordingService {
            prompts: Mutex::new(Vec::new()),
            reply,
        });
        (LlmServiceClient::new(svc.clone()), svc)
    }

    #[tokio::test]
    async fn complete_forwards_the_prompt_unchanged() {
        let (c, svc) = client(Ok("answer".to_string()));
        assert_eq!(c.complete("hello").await.unwrap(), "answer");
        assert_eq!(*svc.prompts.lock().unwrap(), vec!["hello".to_string()]);
    }

    #[tokio::test]
    async fn complete_with_system_joins_system_and_user_with_a_separator() {
        let (c, svc) = client(Ok("ok".to_string()));
        c.complete_with_system("be terse", "what is 2+2")
            .await
            .unwrap();
        let prompts = svc.prompts.lock().unwrap();
        assert_eq!(prompts.len(), 1);
        assert_eq!(
            prompts[0],
            format!("be terse{SYSTEM_USER_SEPARATOR}what is 2+2")
        );
        let sep = prompts[0].find("END OF SYSTEM INSTRUCTIONS").unwrap();
        assert!(prompts[0].find("be terse").unwrap() < sep);
        assert!(sep < prompts[0].find("what is 2+2").unwrap());
    }

    #[tokio::test]
    async fn service_errors_become_request_failed() {
        let (c, _) = client(Err("provider down".to_string()));
        let err = c.complete("x").await.unwrap_err();
        assert!(matches!(&err, LlmError::RequestFailed(m) if m.contains("provider down")));
        let err = c.complete_with_system("s", "u").await.unwrap_err();
        assert!(matches!(err, LlmError::RequestFailed(_)));
    }
}
