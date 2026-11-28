use std::borrow::Cow;
use std::future::Future;
use std::sync::Arc;

use async_trait::async_trait;
use genai::resolver::{AuthData, AuthResolver};
use serde::{Deserialize, Serialize};
use synapto_credentials_google::GoogleCloudTarget;
use synapto_interface::credentials::CredentialsHandle;
use synapto_interface::llm::{
    LlmProvider, RawLlmExecutor, RawLlmOptions, RawLlmResponse, ReasoningEffort, ToolCall,
};
use synapto_interface::tool::ToolCallId;

/// Explicit configuration struct for Google Gemini / Vertex AI provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoogleLlmConfig {
    pub google_project_id: Option<String>,
    pub google_vertex_ai_location: Option<String>,
    pub gemini_api_key: Option<synapto_interface::secrets::Secret<String>>,
}

pub struct GoogleLlmExecutor {
    client: genai::Client,
    is_vertex: bool,
}

fn vertex_generate_content_url(
    project_id: &str,
    location: &str,
    model: &genai::ModelIden,
) -> String {
    let (_, model_name) = model.model_name.namespace_and_name();
    if location == "global" {
        format!(
            "https://aiplatform.googleapis.com/v1/projects/{}/locations/{}/publishers/google/models/{}:generateContent",
            project_id, location, model_name
        )
    } else {
        format!(
            "https://{}-aiplatform.googleapis.com/v1/projects/{}/locations/{}/publishers/google/models/{}:generateContent",
            location, project_id, location, model_name
        )
    }
}

fn resolve_execution_model<'a>(is_vertex: bool, model: &'a str) -> Result<Cow<'a, str>, String> {
    if !is_vertex {
        return Ok(Cow::Borrowed(model));
    }
    if let Some((namespace, _)) = model.split_once("::") {
        if namespace == "gemini_ix" || namespace == "gemini_interactions" {
            return Err(format!(
                "Vertex AI ':generateContent' endpoint does not support Interactions namespace '{}' for model '{}'",
                namespace, model
            ));
        }
        return Ok(Cow::Borrowed(model));
    }
    // genai 0.7.4+ maps unnamespaced `gemini-4*` models to `AdapterKind::GeminiIx`
    // (Interactions API), which is incompatible with the Vertex AI `:generateContent` endpoint.
    Ok(Cow::Owned(format!("gemini::{}", model)))
}

impl GoogleLlmExecutor {
    pub fn new(config: GoogleLlmConfig, credentials: CredentialsHandle) -> Result<Self, String> {
        let location = config.google_vertex_ai_location;
        let project_id = config.google_project_id;
        let gemini_api_key = config.gemini_api_key;
        let creds_handle = credentials.clone();

        let (is_vertex, auth_resolver) = if let (Some(location), Some(project_id)) =
            (location, project_id)
        {
            let resolver = AuthResolver::from_resolver_async_fn(
                move |model: genai::ModelIden| -> std::pin::Pin<
                    Box<
                        dyn Future<Output = Result<Option<AuthData>, genai::resolver::Error>>
                            + Send
                            + 'static,
                    >,
                > {
                    let project_id = project_id.clone();
                    let location = location.clone();
                    let creds_handle = creds_handle.clone();
                    Box::pin(async move {
                        let target = GoogleCloudTarget {
                            scopes: vec![
                                "https://www.googleapis.com/auth/cloud-platform".to_string(),
                            ],
                            subject: None,
                        };
                        let token = creds_handle
                            .resolve_bearer_token(&target)
                            .await
                            .map_err(genai::resolver::Error::Custom)?;

                        let url = vertex_generate_content_url(&project_id, &location, &model);

                        let auth_value = format!("Bearer {}", token.expose_secret());
                        let auth_header = genai::Headers::from(("Authorization", auth_value));
                        Ok(Some(AuthData::RequestOverride {
                            headers: auth_header,
                            url,
                        }))
                    })
                },
            );
            (true, resolver)
        } else if let Some(key) = gemini_api_key {
            let resolver = AuthResolver::from_resolver_async_fn(
                move |_model: genai::ModelIden| -> std::pin::Pin<
                    Box<
                        dyn Future<Output = Result<Option<AuthData>, genai::resolver::Error>>
                            + Send
                            + 'static,
                    >,
                > {
                    let key = key.clone();
                    Box::pin(
                        async move { Ok(Some(AuthData::Key(key.expose_secret().to_string()))) },
                    )
                },
            );
            (false, resolver)
        } else {
            return Err(
                "GoogleLlm requires either (google_project_id and google_vertex_ai_location) or gemini_api_key"
                    .to_string(),
            );
        };

        let client_config = genai::ClientConfig::default().with_auth_resolver(auth_resolver);
        let client = genai::Client::builder()
            .with_config(client_config)
            .build()
            .map_err(|e| format!("Failed to build genai client: {:?}", e))?;

        Ok(Self { client, is_vertex })
    }
}

#[async_trait]
impl RawLlmExecutor for GoogleLlmExecutor {
    async fn execute_raw(
        &self,
        model: &str,
        system_prompt: &str,
        prompt: &str,
        options: RawLlmOptions,
    ) -> Result<RawLlmResponse, String> {
        let mut chat_req = if prompt.is_empty() {
            genai::chat::ChatRequest::default()
        } else {
            genai::chat::ChatRequest::from_user(prompt.to_string())
        };
        if !system_prompt.is_empty() {
            chat_req = chat_req.with_system(system_prompt.to_string());
        }

        let mut chat_options = genai::chat::ChatOptions::default()
            .with_temperature(0.0)
            .with_top_p(0.95);

        if let Some(effort) = options.reasoning_effort {
            let mapped = match effort {
                ReasoningEffort::None => genai::chat::ReasoningEffort::Zero,
                ReasoningEffort::Minimal => genai::chat::ReasoningEffort::Minimal,
                ReasoningEffort::Low => genai::chat::ReasoningEffort::Low,
                ReasoningEffort::Medium => genai::chat::ReasoningEffort::Medium,
                ReasoningEffort::High => genai::chat::ReasoningEffort::High,
            };
            chat_options = chat_options.with_reasoning_effort(mapped);
        }

        if let Some(ref output_schema) = options.output_schema {
            chat_options =
                chat_options.with_response_format(genai::chat::ChatResponseFormat::JsonSpec(
                    genai::chat::JsonSpec::new("schema", output_schema.clone()),
                ));
        }

        if let Some(tools) = options.tools
            && !tools.is_empty()
        {
            let genai_tools: Vec<genai::chat::Tool> = tools
                .into_iter()
                .map(|tool_def| {
                    let mut tool = genai::chat::Tool::new(tool_def.name);
                    if let Some(desc) = tool_def.description {
                        tool = tool.with_description(desc);
                    }
                    if let Some(schema) = tool_def.schema {
                        tool = tool.with_schema(schema);
                    }
                    tool
                })
                .collect();
            chat_req = chat_req.with_tools(genai_tools);
        }

        if let Some(resolved_tools) = options.resolved_tools
            && !resolved_tools.is_empty()
        {
            let mut tool_calls = Vec::with_capacity(resolved_tools.len());
            for (call, _) in &resolved_tools {
                let sigs = call
                    .provider_metadata
                    .as_ref()
                    .map(|meta| serde_json::from_value::<Vec<String>>(meta.clone()))
                    .transpose()
                    .map_err(|e| {
                        format!(
                            "Invalid provider_metadata for tool call '{}': {}",
                            call.fn_name, e
                        )
                    })?;
                tool_calls.push(genai::chat::ToolCall {
                    call_id: call.call_id.0.clone(),
                    fn_name: call.fn_name.clone(),
                    fn_arguments: call.fn_arguments.clone(),
                    thought_signatures: sigs,
                });
            }
            chat_req = chat_req.append_message(genai::chat::ChatMessage::from(tool_calls));

            for (call, response) in resolved_tools {
                chat_req = chat_req.append_message(genai::chat::ChatMessage::from(
                    genai::chat::ToolResponse::new(call.call_id.0, response),
                ));
            }
        }

        let effective_model = resolve_execution_model(self.is_vertex, model)?;
        let mut retry_count = 0;

        let response_obj = loop {
            match self
                .client
                .exec_chat(
                    effective_model.as_ref(),
                    chat_req.clone(),
                    Some(&chat_options),
                )
                .await
            {
                Ok(val) => {
                    break val;
                }
                Err(err) => {
                    let err_msg = format!("{:?}", err);
                    if retry_count < 5
                        && (err_msg.contains("503")
                            || err_msg.contains("UNAVAILABLE")
                            || err_msg.contains("high demand"))
                    {
                        retry_count += 1;
                        tracing::warn!(?err, "Retry {}/5: Gemini high demand (503)", retry_count);
                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        continue;
                    }
                    tracing::error!(?err, "Failed");
                    return Err(format!("Model call failed: {:?}", err));
                }
            }
        };

        let texts = response_obj
            .texts()
            .into_iter()
            .map(str::to_string)
            .collect();
        let tool_calls = response_obj
            .tool_calls()
            .into_iter()
            .map(|tc| {
                let provider_metadata = tc
                    .thought_signatures
                    .as_ref()
                    .map(serde_json::to_value)
                    .transpose()
                    .map_err(|e| {
                        format!(
                            "Failed to serialize thought_signatures for tool call '{}': {}",
                            tc.fn_name, e
                        )
                    })?;
                Ok(ToolCall {
                    call_id: ToolCallId(tc.call_id.clone()),
                    fn_name: tc.fn_name.clone(),
                    fn_arguments: tc.fn_arguments.clone(),
                    provider_metadata,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;

        Ok(RawLlmResponse { texts, tool_calls })
    }
}

pub struct GoogleLlm {
    executor: Arc<GoogleLlmExecutor>,
}

impl LlmProvider for GoogleLlm {
    type Config = GoogleLlmConfig;

    fn init(config: Self::Config, credentials: CredentialsHandle) -> Result<Self, String> {
        let executor = Arc::new(GoogleLlmExecutor::new(config, credentials)?);
        Ok(Self { executor })
    }

    fn raw_llm_executor(&self) -> Arc<dyn RawLlmExecutor> {
        self.executor.clone()
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use genai::ModelIden;
    use genai::adapter::AdapterKind;

    #[test]
    fn vertex_url_strips_namespace_for_global_location() {
        let iden = ModelIden::new(AdapterKind::Gemini, "gemini::gemini-4-hydrogen");
        assert_eq!(
            vertex_generate_content_url("proj-1", "global", &iden),
            "https://aiplatform.googleapis.com/v1/projects/proj-1/locations/global/publishers/google/models/gemini-4-hydrogen:generateContent"
        );
    }

    #[test]
    fn vertex_url_strips_namespace_for_regional_location() {
        let iden = ModelIden::new(AdapterKind::Vertex, "vertex::gemini-4-hydrogen");
        assert_eq!(
            vertex_generate_content_url("proj-1", "europe-west1", &iden),
            "https://europe-west1-aiplatform.googleapis.com/v1/projects/proj-1/locations/europe-west1/publishers/google/models/gemini-4-hydrogen:generateContent"
        );
    }

    #[test]
    fn vertex_mode_routes_unnamespaced_gemini_4_to_gemini_adapter() {
        let resolved = resolve_execution_model(true, "gemini-4-hydrogen").expect("valid model");
        assert_eq!(resolved, "gemini::gemini-4-hydrogen");
        assert_eq!(
            AdapterKind::from_model(&resolved).expect("adapter kind"),
            AdapterKind::Gemini
        );
    }

    #[test]
    fn vertex_mode_preserves_explicit_vertex_or_gemini_namespace() {
        assert_eq!(
            resolve_execution_model(true, "vertex::gemini-4-hydrogen").expect("valid"),
            "vertex::gemini-4-hydrogen"
        );
        assert_eq!(
            resolve_execution_model(true, "gemini::gemini-4-hydrogen").expect("valid"),
            "gemini::gemini-4-hydrogen"
        );
    }

    #[test]
    fn vertex_mode_rejects_gemini_ix_namespace() {
        assert!(resolve_execution_model(true, "gemini_ix::gemini-4-hydrogen").is_err());
        assert!(resolve_execution_model(true, "gemini_interactions::gemini-4-hydrogen").is_err());
    }

    #[test]
    fn api_key_mode_preserves_model_and_default_genai_routing() {
        let resolved = resolve_execution_model(false, "gemini-4-hydrogen").expect("valid");
        assert_eq!(resolved, "gemini-4-hydrogen");
        assert_eq!(
            AdapterKind::from_model(&resolved).expect("adapter kind"),
            AdapterKind::GeminiIx
        );
    }
}
