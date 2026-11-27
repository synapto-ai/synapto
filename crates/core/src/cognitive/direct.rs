use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use synapto_interface::cognitive::{
    CognitiveDirectState, CognitiveDirectStateUpdate, CognitiveOutputSpeech, DirectTurnEvaluation,
};
use synapto_interface::cognitive_output_text::CognitiveOutputText;
use synapto_interface::interaction::{CognitiveSpoken, CognitiveWritten};
use synapto_interface::llm::LLMSafe;
use synapto_interface::peer_input::{PeerInput, PeerInputSpeech};
use synapto_interface::sync::{Notify, futures::Notified};
use synapto_interface::sync::{broadcast, mpsc, watch};
//
use synapto_llm::LLM;
use synapto_llm::LLMClient;
use tracing::instrument;

use crate::config::Config;
use crate::interactions::InteractionMemory;
use crate::interactions::{InFlightTool, Interaction};
use crate::prompt_provider::{CognitivePromptProvider, CognitiveTarget};

use super::{
    processor::{CognitiveOutputProcessor, SideEffectMetadata, process_llm_output},
    types::{CognitiveLLM, CognitiveLLMContent, CognitiveLLMOutput},
};

#[derive(Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Clone, Default, LLMSafe)]
#[serde(default)]
/// Commands to send to the robot you control. Omit not used fields.
struct CognitiveDirectCommands {
    #[serde(skip_serializing_if = "Option::is_none")]
    /// tell something loudly. Don't use abbreviation. Omit the field if you have nothing to say now.
    say: Option<CognitiveOutputSpeech>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// Write something to the chat. Snippets, code, links. Everything that is not natural to say. Mention it in the speech when you have written something in the chat. Omit the field if you have nothing to write now.
    write: Option<CognitiveOutputText>,

    #[serde(flatten)]
    commands_map: std::collections::BTreeMap<String, serde_json::Value>,
}

#[derive(Clone, Default)]
pub(crate) struct CognitiveDirectTrigger(Arc<Notify>);

impl CognitiveDirectTrigger {
    #[track_caller]
    pub(crate) fn trigger(&self) {
        let caller = std::panic::Location::caller();
        tracing::debug!(
            "CognitiveDirectTrigger triggered from {}:{}:{}",
            caller.file(),
            caller.line(),
            caller.column()
        );
        self.0.notify_one();
    }

    fn triggered(&self) -> Notified<'_> {
        self.0.notified()
    }
}

#[derive(Clone, Default)]
pub(crate) struct CognitiveDirectInterrupt(Arc<Notify>);

impl CognitiveDirectInterrupt {
    #[allow(unused)]
    fn interrupt(&self) {
        self.0.notify_waiters();
    }

    fn interrupted(&self) -> Notified<'_> {
        self.0.notified()
    }

    pub(crate) fn inner(&self) -> &Arc<Notify> {
        &self.0
    }
}

struct DirectOutputProcessor<'a> {
    cognitive_speech_tx: &'a broadcast::Sender<CognitiveOutputSpeech>,
    cognitive_output_text_tx: Option<&'a mpsc::Sender<CognitiveOutputText>>,
    cognitive_direct_state_tx: &'a broadcast::Sender<CognitiveDirectStateUpdate>,
    initial_cognitive_trigger: &'a mut bool,
    commands_registry: &'a Arc<synapto_interface::command::CommandRegistryBuilder>,
}

impl<'a> CognitiveOutputProcessor<CognitiveDirectCommands> for DirectOutputProcessor<'a> {
    fn sanitize_commands(
        &self,
        commands: &mut CognitiveDirectCommands,
        evaluation: &super::types::UsersMessagesEvaluation,
        has_resolved_tools: bool,
    ) {
        let is_actionable = matches!(
            evaluation,
            super::types::UsersMessagesEvaluation::Actionable
                | super::types::UsersMessagesEvaluation::NeedsClarification
        );
        if !is_actionable && !has_resolved_tools {
            commands.say = None;
            commands.write = None;
        }

        if self.cognitive_output_text_tx.is_none() && commands.write.is_some() {
            tracing::warn!("Chat plugin not wired; dropping write command.");
            commands.write = None;
        }
    }

    fn has_active_commands(&self, commands: &CognitiveDirectCommands) -> bool {
        commands.say.is_some() || commands.write.is_some() || !commands.commands_map.is_empty()
    }

    async fn execute_side_effects(
        &mut self,
        model_response: &CognitiveLLMOutput<CognitiveDirectCommands>,
    ) -> Option<SideEffectMetadata> {
        let say_command = model_response.commands.say.clone();

        if let Some(ref say) = say_command {
            self.cognitive_speech_tx
                .send(say.clone())
                .inspect_err(|e| tracing::error!("Channel send failed: {:?}", e))
                .ok();
            tracing::info!("\n🔊 '{:?}'", say);

            self.cognitive_direct_state_tx
                .send(CognitiveDirectStateUpdate {
                    state: CognitiveDirectState::Speaking,
                })
                .ok();
        }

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

        let cognitive_spoken = say_command.map(|cmd| CognitiveSpoken(cmd.text.clone()));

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
            cognitive_spoken,
            cognitive_written,
        })
    }

    fn on_unintelligible_input(&mut self) {
        *self.initial_cognitive_trigger = false;
    }

    fn on_cycle_finished(&mut self) {
        *self.initial_cognitive_trigger = false;
    }
}

#[instrument(skip_all, fields(subsystem))]
#[allow(clippy::too_many_arguments)]
pub(super) async fn cognitive_direct_task<P: CognitivePromptProvider>(
    config: Config,
    system_prompt: Vec<synapto_llm::Instruction>,
    trigger: CognitiveDirectTrigger,
    interrupt: CognitiveDirectInterrupt,
    cognitive_speaking_semaphore: Arc<tokio::sync::Semaphore>,
    mut peer_input_speech_rx: mpsc::Receiver<PeerInputSpeech>,
    mut interaction_memory_rx: watch::Receiver<InteractionMemory>,
    cognitive_speech_tx: broadcast::Sender<CognitiveOutputSpeech>,
    new_interaction_tx: mpsc::Sender<Interaction>,
    video_rx: Option<watch::Receiver<synapto_interface::camera::CameraInputFrame>>,
    registries: synapto_interface::context::EngineRegistries,
    cognitive_output_text_tx: Option<mpsc::Sender<CognitiveOutputText>>,
    cognitive_direct_state_tx: broadcast::Sender<CognitiveDirectStateUpdate>,
    llm_executor: synapto_interface::llm::LlmExecutor,
    decision_handle: synapto_interface::decision::DecisionHandle,
    resolve_in_flight_tool_tx: mpsc::Sender<synapto_interface::tool::ToolCallId>,
    working_memory_store: crate::working_memory::WorkingMemoryStore,
) {
    let (tool_resolved_tx, mut tool_resolved_rx) = tokio::sync::mpsc::channel(10);

    let executor = crate::cognitive::types::RegistryToolExecutor {
        tool_resolved_tx,
        tools: registries.tools.clone(),
        cognitive_direct_state_tx: Some(cognitive_direct_state_tx.clone()),
    };

    let rendered_system_prompt = synapto_llm::Instruction::render(&system_prompt, 0);

    let has_chat = cognitive_output_text_tx.is_some();
    let has_speech = true;
    let base_schema = schemars::schema_for!(CognitiveLLMOutput<CognitiveDirectCommands>);
    let custom_output_schema = crate::utils::schema::customize_cognitive_commands_schema(
        base_schema,
        "CognitiveDirectCommands",
        has_chat,
        has_speech,
        &registries.commands,
    );

    let llm_client: LLMClient<
        CognitiveLLMContent,
        CognitiveLLMOutput<CognitiveDirectCommands>,
        synapto_llm::WithTools<crate::cognitive::types::RegistryToolExecutor>,
    > = CognitiveLLM::create_client_with_tools(
        llm_executor,
        config.cognitive.clone().into(),
        system_prompt,
        executor,
        vec![], // dynamically provided each turn
    )
    .with_output_schema(custom_output_schema);

    // -- Build the chat request

    // model.safety_settings = Some(vec![
    //     google_ai_rs::proto::SafetySetting {
    //         category: google_ai_rs::proto::HarmCategory::Harassment.into(),
    //         threshold: google_ai_rs::proto::safety_setting::HarmBlockThreshold::BlockLowAndAbove
    //             .into(),
    //     },
    //     google_ai_rs::proto::SafetySetting {
    //         category: google_ai_rs::proto::HarmCategory::HateSpeech.into(),
    //         threshold: google_ai_rs::proto::safety_setting::HarmBlockThreshold::BlockLowAndAbove
    //             .into(),
    //     },
    //     google_ai_rs::proto::SafetySetting {
    //         category: google_ai_rs::proto::HarmCategory::SexuallyExplicit.into(),
    //         threshold: google_ai_rs::proto::safety_setting::HarmBlockThreshold::BlockLowAndAbove
    //             .into(),
    //     },
    //     google_ai_rs::proto::SafetySetting {
    //         category: google_ai_rs::proto::HarmCategory::DangerousContent.into(),
    //         threshold: google_ai_rs::proto::safety_setting::HarmBlockThreshold::BlockLowAndAbove
    //             .into(),
    //     },
    //     google_ai_rs::proto::SafetySetting {
    //         category: google_ai_rs::proto::HarmCategory::CivicIntegrity.into(),
    //         threshold: google_ai_rs::proto::safety_setting::HarmBlockThreshold::BlockLowAndAbove
    //             .into(),
    //     },
    // ]);

    let mut pending_user_messages: Vec<PeerInput> = Vec::new();

    let mut initial_cognitive_trigger = config.initial_run.automatic_cognitive_trigger;

    let mut run_after_unpaused = false;

    let mut historical_rx = registries
        .context
        .subscribe(synapto_interface::context::TemporalScope::Historical);

    // wait for all memories are loaded
    tokio::try_join!(
        interaction_memory_rx.changed(),
        async {
            if !registries.context.historical.is_empty() {
                historical_rx.changed().await
            } else {
                Ok(())
            }
        },
        async { Ok(()) },
    )
    .inspect_err(|e| tracing::error!("{}", e))
    .unwrap_or_else(|e| panic!("Historical provider background task failed: {:?}", e));

    let mut consecutive_tool_turns: usize = 0;

    loop {
        let mut resolved_tools = None;
        let mut appended_working_memory_count: usize = 0;
        let mut _cycle_permit: Option<tokio::sync::OwnedSemaphorePermit> = None;

        if !initial_cognitive_trigger {
            cognitive_direct_state_tx
                .send(CognitiveDirectStateUpdate {
                    state: CognitiveDirectState::Idle,
                })
                .ok();
        }

        // Ignore notifications when cognitive task is paused
        if initial_cognitive_trigger {
            tracing::debug!("First run: bypassing pause checks and proceeding immediately");
            _cycle_permit = Some(
                cognitive_speaking_semaphore
                    .clone()
                    .acquire_owned()
                    .await
                    .unwrap_or_else(|e| panic!("Semaphore closed: {:?}", e)),
            );
        } else {
            loop {
                better_tokio_select::tokio_select!(match .. {
                    .. if let _ = trigger.triggered() => {
                        if config.barge_in || cognitive_speaking_semaphore.available_permits() > 0 {
                            tracing::debug!("Trigger detected. Waiting for interaction lock...");
                            run_after_unpaused = true;
                        } else {
                            tracing::debug!(
                                "Trigger ignored: AI is speaking and barge-in is disabled"
                            );
                        }
                    }
                    .. if let permit = cognitive_speaking_semaphore.clone().acquire_owned()
                        && run_after_unpaused =>
                    {
                        tracing::debug!("Interaction lock acquired. Proceeding.");
                        _cycle_permit =
                            Some(permit.unwrap_or_else(|e| panic!("Semaphore closed: {:?}", e)));
                        break;
                    }
                    .. if let res = tool_resolved_rx.recv() => {
                        if let Some(batch) = res {
                            let batch_len = batch.len();
                            for (doc_text, tool_call) in batch {
                                tracing::debug!(
                                    "Cognitive Direct Task triggered by tool resolution: {}",
                                    tool_call.fn_name
                                );

                                let output_val = serde_json::from_str(&doc_text.to_json_string())
                                    .unwrap_or_else(|_| {
                                        serde_json::Value::String(doc_text.to_json_string())
                                    });
                                working_memory_store
                                    .append(crate::working_memory::WorkingMemoryEntry {
                                        tool_name: tool_call.fn_name.clone(),
                                        arguments: tool_call.fn_arguments.clone(),
                                        output: output_val,
                                        state: crate::working_memory::WorkingMemoryState::Original,
                                    })
                                    .await;

                                // Remove the in-flight tool from memory since it has resolved
                                if let Err(e) = resolve_in_flight_tool_tx
                                    .send(tool_call.call_id.clone())
                                    .await
                                {
                                    tracing::warn!(
                                        "Failed to request resolving in-flight tool marker: {}",
                                        e
                                    );
                                }

                                // Accumulate all resolved tools across the batch without overwriting
                                // earlier entries if multiple batches arrive while waiting for the speaking lock.
                                resolved_tools
                                    .get_or_insert_with(Vec::new)
                                    .push((tool_call, doc_text));
                            }
                            appended_working_memory_count += batch_len;
                            // Document results also need the lock to start a cycle
                            run_after_unpaused = true;
                        } else {
                            break;
                        }
                    }
                })
            }
        }

        run_after_unpaused = false;

        tracing::info!("\n💡 AI woken up. Starting cognitive cycle...");

        let new_speech_messages: Vec<PeerInputSpeech> =
            std::iter::from_fn(|| peer_input_speech_rx.try_recv().ok()).collect();

        if resolved_tools.is_some() {
            consecutive_tool_turns += 1;
        } else if !new_speech_messages.is_empty() {
            consecutive_tool_turns = 0;
        }

        let mut current_messages = pending_user_messages.clone();
        current_messages.extend(
            new_speech_messages
                .clone()
                .into_iter()
                .map(PeerInput::Speech),
        );

        let has_resolved_tools = resolved_tools.is_some();

        if current_messages.is_empty() && !initial_cognitive_trigger && !has_resolved_tools {
            tracing::debug!(
                "Cognitive direct task woken up with empty input and no active trigger. Exiting cycle."
            );
            continue;
        }

        let _video_frame = video_rx
            .as_ref()
            .map(|rx| rx.borrow().clone().data)
            .unwrap_or_default();
        let interaction_memory = interaction_memory_rx.borrow().clone();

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

            let cognitive_output = if let Some(spoken) = &i.cognitive_spoken {
                Some(spoken.0.clone())
            } else {
                i.cognitive_written
                    .as_ref()
                    .map(|written| written.text.clone())
            };

            recent_interactions.push(synapto_interface::context::ContextInteraction {
                peer_input,
                cognitive_reasoning: i.cognitive_reasoning.as_ref().map(|r| r.0.clone()),
                cognitive_output,
            });
        }

        let request = synapto_interface::context::ContextRequest {
            recent_interactions: recent_interactions.clone(),
            initial_run: initial_cognitive_trigger,
            resolved_tools_count: resolved_tools.as_ref().map(|v| v.len()).unwrap_or(0),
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
            && !initial_cognitive_trigger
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
                let direct_eval = match eval {
                    super::types::UsersMessagesEvaluation::WaitingForMoreInput => {
                        DirectTurnEvaluation::WaitingForMoreInput
                    }
                    super::types::UsersMessagesEvaluation::Unintelligible => {
                        DirectTurnEvaluation::Unintelligible
                    }
                    super::types::UsersMessagesEvaluation::NonActionable => {
                        DirectTurnEvaluation::NonActionable
                    }
                    super::types::UsersMessagesEvaluation::NeedsClarification => {
                        DirectTurnEvaluation::NeedsClarification
                    }
                    super::types::UsersMessagesEvaluation::Actionable => {
                        DirectTurnEvaluation::Actionable
                    }
                };
                cognitive_direct_state_tx
                    .send(CognitiveDirectStateUpdate {
                        state: CognitiveDirectState::TurnGated(direct_eval),
                    })
                    .ok();

                match eval {
                    super::types::UsersMessagesEvaluation::WaitingForMoreInput => {
                        tracing::info!(
                            "Turn gating: Waiting for more input or incomplete sentence."
                        );
                        pending_user_messages
                            .extend(new_speech_messages.into_iter().map(PeerInput::Speech));
                        let mut processor = DirectOutputProcessor {
                            cognitive_speech_tx: &cognitive_speech_tx,
                            cognitive_output_text_tx: cognitive_output_text_tx.as_ref(),
                            cognitive_direct_state_tx: &cognitive_direct_state_tx,
                            initial_cognitive_trigger: &mut initial_cognitive_trigger,
                            commands_registry: &registries.commands,
                        };
                        processor.on_cycle_finished();
                        continue;
                    }
                    super::types::UsersMessagesEvaluation::Unintelligible => {
                        tracing::info!("Turn gating: Unintelligible noise input discarded.");
                        let mut processor = DirectOutputProcessor {
                            cognitive_speech_tx: &cognitive_speech_tx,
                            cognitive_output_text_tx: cognitive_output_text_tx.as_ref(),
                            cognitive_direct_state_tx: &cognitive_direct_state_tx,
                            initial_cognitive_trigger: &mut initial_cognitive_trigger,
                            commands_registry: &registries.commands,
                        };
                        processor.on_unintelligible_input();
                        processor.on_cycle_finished();
                        continue;
                    }
                    super::types::UsersMessagesEvaluation::NonActionable => {
                        tracing::info!(
                            "Turn gating: NonActionable input, recording interaction and clearing pending messages."
                        );
                        pending_user_messages
                            .extend(new_speech_messages.into_iter().map(PeerInput::Speech));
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
                        let mut processor = DirectOutputProcessor {
                            cognitive_speech_tx: &cognitive_speech_tx,
                            cognitive_output_text_tx: cognitive_output_text_tx.as_ref(),
                            cognitive_direct_state_tx: &cognitive_direct_state_tx,
                            initial_cognitive_trigger: &mut initial_cognitive_trigger,
                            commands_registry: &registries.commands,
                        };
                        processor.on_cycle_finished();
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

            interaction_memory: interaction_memory.into(),

            user_messages: current_messages
                .clone()
                .into_iter()
                .map(Into::into)
                .collect(),
        };

        let current_is_initial_run = initial_cognitive_trigger;

        let override_reasoning_effort = if initial_cognitive_trigger {
            Some(config.initial_run.reasoning_effort)
        } else {
            None
        };

        let content_value = serde_json::to_value(&content)
            .unwrap_or_else(|e| panic!("Failed to serialize content: {}", e));
        let mut dynamic_tools =
            super::types::evaluate_dynamic_tools(&registries.tools, &request, &content_value).await;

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
            initial_cognitive_trigger,
            CognitiveTarget::Direct,
        );

        cognitive_direct_state_tx
            .send(CognitiveDirectStateUpdate {
                state: CognitiveDirectState::Thinking,
            })
            .ok();

        let generated_text_result = better_tokio_select::tokio_select!(match .. {
            .. if let res = llm_client.call(
                content,
                Some(dynamic_instructions).filter(|v| !v.is_empty()),
                override_reasoning_effort,
                resolved_tools.clone(),
                Some(dynamic_tools),
            ) =>
                res,
            .. if let _ = interrupt.interrupted() => {
                tracing::info!("Cognitive task interrupted");
                pending_user_messages
                    .extend(new_speech_messages.into_iter().map(PeerInput::Speech));
                continue;
            }
        });

        if !matches!(
            &generated_text_result,
            Ok(synapto_llm::LLMResult::Interrupted(..))
        ) {
            consecutive_tool_turns = 0;
        }

        let mut processor = DirectOutputProcessor {
            cognitive_speech_tx: &cognitive_speech_tx,
            cognitive_output_text_tx: cognitive_output_text_tx.as_ref(),
            cognitive_direct_state_tx: &cognitive_direct_state_tx,
            initial_cognitive_trigger: &mut initial_cognitive_trigger,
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

        let turn_failed = generated_text_result.is_err();

        process_llm_output(
            new_speech_messages
                .into_iter()
                .map(PeerInput::Speech)
                .collect(),
            &mut pending_user_messages,
            generated_text_result,
            &mut processor,
            &new_interaction_tx,
            current_is_initial_run && config.initial_run.discard_interaction,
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
    }
}
