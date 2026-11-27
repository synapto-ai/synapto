use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use synapto_interface::cognitive::{CognitiveSideState, CognitiveSideStateUpdate};
use synapto_interface::cognitive_output_text::CognitiveOutputText;
use synapto_interface::interaction::CognitiveWritten;
use synapto_interface::llm::LLMSafe;
use synapto_interface::peer_input::PeerInput;
use synapto_interface::peer_input_text::PeerInputText;
use synapto_interface::sync::{broadcast, mpsc, watch};
use synapto_llm::LLM;
use synapto_llm::LLMClient;
use tracing::instrument;

use super::{
    processor::{CognitiveOutputProcessor, SideEffectMetadata, process_llm_output},
    types::{CognitiveLLM, CognitiveLLMContent, CognitiveLLMOutput, LLMUserMessage},
};

use crate::prompt_provider::CognitivePromptProvider;
use crate::{
    config::Config,
    interactions::{InFlightTool, Interaction, InteractionMemory},
};

#[derive(Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Clone, Default, LLMSafe)]
#[serde(default)]
/// Side effects produced by the AI. Omit not used fields.
struct CognitiveSideCommands {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(
        description = "Write a text response back to the user. When replying directly to an active message, copy its 'channel' object from 'user_messages' into 'target_channel' and answer immediately without calling unrelated tools. When fulfilling a past request after a tool has resolved, extract the 'channel' object from the corresponding past interaction in 'interaction_memory' and provide it as 'target_channel'. Null if you have nothing to write now."
    )]
    write: Option<CognitiveOutputText>,

    #[serde(flatten)]
    commands_map: std::collections::BTreeMap<String, serde_json::Value>,
}

struct SideOutputProcessor<'a> {
    cognitive_output_text_tx: Option<&'a mpsc::Sender<CognitiveOutputText>>,
    commands_registry: &'a Arc<synapto_interface::command::CommandRegistryBuilder>,
}

impl<'a> CognitiveOutputProcessor<CognitiveSideCommands> for SideOutputProcessor<'a> {
    fn sanitize_commands(
        &self,
        commands: &mut CognitiveSideCommands,
        evaluation: &super::types::UsersMessagesEvaluation,
        has_resolved_tools: bool,
    ) {
        let is_actionable = matches!(
            evaluation,
            super::types::UsersMessagesEvaluation::Actionable
                | super::types::UsersMessagesEvaluation::NeedsClarification
        );
        if !is_actionable && !has_resolved_tools {
            commands.write = None;
        }

        if self.cognitive_output_text_tx.is_none() && commands.write.is_some() {
            tracing::warn!("Chat plugin not wired; dropping write command.");
            commands.write = None;
        }
    }

    fn has_active_commands(&self, commands: &CognitiveSideCommands) -> bool {
        commands.write.is_some() || !commands.commands_map.is_empty()
    }

    async fn execute_side_effects(
        &mut self,
        model_response: &CognitiveLLMOutput<CognitiveSideCommands>,
    ) -> Option<SideEffectMetadata> {
        if let Some(ref chat_message) = model_response.commands.write
            && let Some(tx) = self.cognitive_output_text_tx
        {
            tx.send(chat_message.clone())
                .await
                .inspect_err(|e| tracing::error!("Channel send failed: {:?}", e))
                .ok();
        }

        for (cmd_name, cmd_args) in &model_response.commands.commands_map {
            let cmd_opt = self
                .commands_registry
                .commands
                .read()
                .unwrap_or_else(|e| panic!("Commands lock poisoned: {:?}", e))
                .get(cmd_name)
                .cloned();
            if let Some(cmd) = cmd_opt {
                if let Err(e) = cmd.erased_execute(cmd_args.clone()).await {
                    tracing::error!("Failed to execute command '{}': {}", cmd_name, e);
                } else {
                    tracing::info!("Successfully executed command '{}'", cmd_name);
                }
            } else {
                tracing::warn!("No command registered for name '{}'", cmd_name);
            }
        }

        let cognitive_written =
            model_response
                .commands
                .write
                .as_ref()
                .map(|cmd| CognitiveWritten {
                    target_channel: cmd.target_channel.clone(),
                    text: cmd.text.clone(),
                });

        Some(SideEffectMetadata {
            cognitive_spoken: None,
            cognitive_written,
        })
    }

    fn on_unintelligible_input(&mut self) {}

    fn on_cycle_finished(&mut self) {}
}

#[instrument(skip_all, fields(subsystem))]
#[allow(clippy::too_many_arguments)]
pub(super) async fn cognitive_side_task<P: CognitivePromptProvider>(
    config: Config,
    system_prompt: Vec<synapto_llm::Instruction>,
    mut text_rx: broadcast::Receiver<PeerInputText>,
    mut interaction_memory_rx: watch::Receiver<InteractionMemory>,
    new_interaction_tx: mpsc::Sender<Interaction>,
    registries: synapto_interface::context::EngineRegistries,

    cognitive_output_text_tx: Option<mpsc::Sender<CognitiveOutputText>>,

    cognitive_side_state_tx: broadcast::Sender<CognitiveSideStateUpdate>,
    llm_executor: synapto_interface::llm::LlmExecutor,
    decision_handle: synapto_interface::decision::DecisionHandle,
    resolve_in_flight_tool_tx: mpsc::Sender<synapto_interface::tool::ToolCallId>,
    working_memory_store: crate::working_memory::WorkingMemoryStore,
) {
    let (tool_resolved_tx, mut tool_resolved_rx) = tokio::sync::mpsc::channel(10);

    let executor = crate::cognitive::types::RegistryToolExecutor {
        tool_resolved_tx,
        tools: registries.tools.clone(),
        cognitive_direct_state_tx: None,
    };

    let rendered_system_prompt = synapto_llm::Instruction::render(&system_prompt, 0);

    let has_chat = cognitive_output_text_tx.is_some();
    let has_speech = false;
    let base_schema = schemars::schema_for!(CognitiveLLMOutput<CognitiveSideCommands>);
    let custom_output_schema = crate::utils::schema::customize_cognitive_commands_schema(
        base_schema,
        "CognitiveSideCommands",
        has_chat,
        has_speech,
        &registries.commands,
    );

    let llm_client: LLMClient<
        CognitiveLLMContent,
        CognitiveLLMOutput<CognitiveSideCommands>,
        synapto_llm::WithTools<crate::cognitive::types::RegistryToolExecutor>,
    > = CognitiveLLM::create_client_with_tools(
        llm_executor,
        config.cognitive.clone().into(),
        system_prompt,
        executor,
        vec![], // Tools are dynamically passed in each turn
    )
    .with_output_schema(custom_output_schema);

    let mut historical_rx = registries
        .context
        .subscribe(synapto_interface::context::TemporalScope::Historical);

    tokio::try_join!(interaction_memory_rx.changed(), async {
        if !registries.context.historical.is_empty() {
            historical_rx.changed().await
        } else {
            Ok(())
        }
    },)
    .inspect_err(|e| tracing::error!("{}", e))
    .unwrap_or_else(|e| panic!("Historical provider background task failed: {:?}", e));

    let mut pending_user_messages: Vec<PeerInput> = Vec::new();
    let mut consecutive_tool_turns: usize = 0;

    loop {
        let mut appended_working_memory_count: usize = 0;
        let (do_process, msg, resolved_tools) = better_tokio_select::tokio_select!(match .. {
            .. if let res = text_rx.recv() => {
                let Ok(msg) = res else {
                    break;
                };
                tracing::debug!("Cognitive Side Task triggered by text message");
                (true, Some(msg), None)
            }
            .. if let res = tool_resolved_rx.recv() => {
                let Some(batch) = res else {
                    break;
                };

                let mut batch_resolved = Vec::with_capacity(batch.len());
                for (doc_text, tool_call) in batch {
                    tracing::debug!(
                        "Cognitive Side Task triggered by tool resolution: {}",
                        tool_call.fn_name
                    );

                    let output_val = serde_json::from_str(&doc_text.to_json_string())
                        .unwrap_or_else(|_| serde_json::Value::String(doc_text.to_json_string()));
                    working_memory_store
                        .append(crate::working_memory::WorkingMemoryEntry {
                            tool_name: tool_call.fn_name.clone(),
                            arguments: tool_call.fn_arguments.clone(),
                            output: output_val,
                            state: crate::working_memory::WorkingMemoryState::Original,
                        })
                        .await;
                    appended_working_memory_count += 1;

                    // Remove the in-flight tool from memory since it has resolved
                    if let Err(e) = resolve_in_flight_tool_tx
                        .send(tool_call.call_id.clone())
                        .await
                    {
                        tracing::warn!("Failed to request resolving in-flight tool marker: {}", e);
                    }

                    batch_resolved.push((tool_call, doc_text));
                }

                (true, None, Some(batch_resolved))
            }
        });

        if !do_process {
            continue;
        }

        if msg.is_some() {
            consecutive_tool_turns = 0;
        } else if resolved_tools.is_some() {
            consecutive_tool_turns += 1;
        }

        let new_messages = if let Some(ref m) = msg {
            vec![PeerInput::Text(m.clone())]
        } else {
            vec![]
        };

        let mut current_messages = pending_user_messages.clone();
        current_messages.extend(new_messages.clone());

        let has_resolved_tools = resolved_tools.is_some();

        if current_messages.is_empty() && !has_resolved_tools {
            continue;
        }

        let mut interaction_memory = interaction_memory_rx.borrow().clone();

        // Wait for the tool resolution to hit the interaction memory watch channel
        if let Some(resolved) = &resolved_tools {
            for (call, _) in resolved {
                let call_id = &call.call_id;
                // Check if the memory already knows it is resolved
                if !interaction_memory
                    .iter()
                    .any(|i| i.resolved_tools.iter().any(|t| t.id == **call_id))
                {
                    // Wait for the update
                    let mut rx = interaction_memory_rx.clone();
                    while let Ok(()) = rx.changed().await {
                        let new_mem = rx.borrow().clone();
                        if new_mem
                            .iter()
                            .any(|i| i.resolved_tools.iter().any(|t| t.id == **call_id))
                        {
                            interaction_memory = new_mem;
                            break;
                        }
                    }
                }
            }
        }

        let mut recent_interactions = Vec::new();
        for i in interaction_memory.iter() {
            let mut peer_input = None;
            if let Some(msg) = i.user_messages.first() {
                match msg {
                    PeerInput::Speech(s) => {
                        peer_input = Some(s.transcript.to_string());
                    }
                    PeerInput::Text(t) => {
                        peer_input = Some(t.text.to_string());
                    }
                }
            }

            let cognitive_output = i
                .cognitive_spoken
                .as_ref()
                .map(|spoken| spoken.0.clone())
                .or_else(|| {
                    i.cognitive_written
                        .as_ref()
                        .map(|written| written.text.clone())
                });

            recent_interactions.push(synapto_interface::context::ContextInteraction {
                peer_input,
                cognitive_reasoning: i.cognitive_reasoning.as_ref().map(|r| r.0.clone()),
                cognitive_output,
            });
        }

        let request = synapto_interface::context::ContextRequest {
            recent_interactions: recent_interactions.clone(),
            resolved_tools_count: resolved_tools.as_ref().map(|v| v.len()).unwrap_or(0),
            ..Default::default()
        };

        let historical_contexts = registries
            .context
            .historical
            .gather_contexts(&request)
            .await;
        let current_contexts = registries.context.current.gather_contexts(&request).await;
        let prospective_contexts = registries
            .context
            .prospective
            .gather_contexts(&request)
            .await;

        if !config.cognitive.disable_preflight_decision
            && !has_resolved_tools
            && decision_handle.is_available()
        {
            let mut questions = std::collections::BTreeMap::new();
            questions.insert(
                "turn_evaluation".to_string(),
                synapto_interface::decision::DecisionQuestion::Choice(
                    super::types::generate_turn_evaluation_question(),
                ),
            );
            let state = serde_json::json!({
                "system_prompt": rendered_system_prompt,
                "contexts": {
                    "historical": historical_contexts,
                    "current": current_contexts,
                    "prospective": prospective_contexts,
                },
                "active_messages": current_messages,
                "recent_interactions": recent_interactions,
            });

            let eval_result = match decision_handle.evaluate(None, state, questions).await {
                Ok(mut answers) => match answers.remove("turn_evaluation") {
                    Some(synapto_interface::decision::DecisionAnswer::Choice {
                        choice, ..
                    }) => Some(choice),
                    _ => None,
                },
                Err(e) => {
                    tracing::warn!(
                        "Decision turn evaluation failed, falling back to generative LLM: {}",
                        e
                    );
                    None
                }
            };

            if let Some(eval) =
                eval_result.and_then(|c| super::types::UsersMessagesEvaluation::from_choice(&c))
            {
                match eval {
                    super::types::UsersMessagesEvaluation::WaitingForMoreInput => {
                        tracing::info!("Turn gating: Waiting for more input.");
                        pending_user_messages.extend(new_messages);
                        continue;
                    }
                    super::types::UsersMessagesEvaluation::Unintelligible => {
                        tracing::info!("Turn gating: Unintelligible text input discarded.");
                        continue;
                    }
                    super::types::UsersMessagesEvaluation::NonActionable => {
                        tracing::info!(
                            "Turn gating: NonActionable text input, recording interaction and clearing pending messages."
                        );
                        pending_user_messages.extend(new_messages);
                        let interaction = Interaction::new(
                            pending_user_messages.clone(),
                            None,
                            None,
                            Some(synapto_interface::cognitive::CognitiveReasoning(
                                "Turn evaluation: non-actionable".to_string(),
                            )),
                            false,
                            vec![],
                        );
                        if let Err(e) = new_interaction_tx.send(interaction).await {
                            tracing::error!("Failed to send interaction to memory: {:?}", e);
                        }
                        pending_user_messages.clear();
                        continue;
                    }
                    super::types::UsersMessagesEvaluation::Actionable
                    | super::types::UsersMessagesEvaluation::NeedsClarification => {
                        // proceed to LLM
                    }
                }
            }
        }

        let content = CognitiveLLMContent {
            historical_contexts,
            current_contexts,
            prospective_contexts,

            interaction_memory: interaction_memory.clone().into(),

            user_messages: current_messages
                .clone()
                .into_iter()
                .map(LLMUserMessage::from)
                .collect(),
        };

        if let Some(msg) = &msg {
            cognitive_side_state_tx
                .send(CognitiveSideStateUpdate {
                    context: msg.channel.context.clone(),
                    state: CognitiveSideState::Thinking,
                })
                .ok();
        }

        let content_value = serde_json::to_value(&content)
            .unwrap_or_else(|e| panic!("Failed to serialize content: {}", e));
        let mut dynamic_tools = crate::cognitive::types::evaluate_dynamic_tools(
            &registries.tools,
            &request,
            &content_value,
        )
        .await;

        if config.cognitive.max_tool_turns > 0
            && consecutive_tool_turns >= config.cognitive.max_tool_turns
        {
            tracing::info!(
                "Max consecutive tool turns ({}) reached; suppressing tools.",
                config.cognitive.max_tool_turns
            );
            dynamic_tools.clear();
        }

        let prompt_config: P::Config =
            serde_json::from_value(config.prompt.clone()).unwrap_or_default();
        let dynamic_instructions = P::get_dynamic_instructions(
            &prompt_config,
            &content,
            false,
            crate::prompt_provider::CognitiveTarget::Side,
        );

        let generated_text_result = llm_client
            .call(
                content,
                Some(dynamic_instructions).filter(|v| !v.is_empty()),
                None,
                resolved_tools.clone(),
                Some(dynamic_tools),
            )
            .await;

        let mut processor = SideOutputProcessor {
            cognitive_output_text_tx: cognitive_output_text_tx.as_ref(),
            commands_registry: &registries.commands,
        };

        let (in_flight_tools, interrupted_tool_calls) = match &generated_text_result {
            Ok(synapto_llm::LLMResult::Interrupted(_, tool_calls)) => (
                tool_calls
                    .iter()
                    .map(|call| InFlightTool {
                        id: call.call_id.0.clone(),
                        name: call.fn_name.clone(),
                        arguments: call.fn_arguments.clone(),
                    })
                    .collect(),
                Some(tool_calls.clone()),
            ),
            _ => (vec![], None),
        };

        let is_interrupted = interrupted_tool_calls.is_some();
        let turn_failed = generated_text_result.is_err();

        process_llm_output(
            new_messages.clone(),
            &mut pending_user_messages,
            generated_text_result,
            &mut processor,
            &new_interaction_tx,
            false,
            in_flight_tools,
            has_resolved_tools,
        )
        .await;

        if turn_failed && appended_working_memory_count > 0 {
            tracing::warn!(
                appended_working_memory_count,
                "Rolling back working memory entries appended during failed tool-resolution turn."
            );
            working_memory_store
                .rollback_tail(appended_working_memory_count)
                .await;
        }

        if let Some(tool_calls) = interrupted_tool_calls {
            llm_client.execute_tools(request, tool_calls).await;
        }

        if !is_interrupted {
            consecutive_tool_turns = 0;
        }

        if let Some(msg) = msg {
            cognitive_side_state_tx
                .send(CognitiveSideStateUpdate {
                    context: msg.channel.context,
                    state: CognitiveSideState::Idle,
                })
                .ok();
        }

        tracing::info!("\n✅ Cognitive task finished.\n");
    }
}
