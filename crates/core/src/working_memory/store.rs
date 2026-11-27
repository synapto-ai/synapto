use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use synapto_interface::context::{ContextProvider, ContextRequest, TemporalScope};
use synapto_interface::llm::LLMSafe;
use synapto_interface::sync::watch;
use tokio::sync::RwLock;

#[derive(Serialize, Deserialize, JsonSchema, Clone, Copy, Debug, PartialEq, Eq, LLMSafe)]
pub(crate) enum WorkingMemoryState {
    /// The raw, uncompressed output directly from the tool execution.
    Original,
    /// A distilled summary of the tool output produced by background consolidation.
    Condensed,
}

#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug, PartialEq, Eq, LLMSafe)]
#[schemars(
    description = "A resolved tool execution output from the active session. If the required information is present here, answer directly without re-invoking the tool."
)]
pub(crate) struct WorkingMemoryEntry {
    #[schemars(description = "Name of the tool that generated this output.")]
    pub tool_name: String,
    #[schemars(description = "Arguments that were passed to the tool invocation.")]
    pub arguments: serde_json::Value,
    #[schemars(description = "Execution result returned by the tool.")]
    pub output: serde_json::Value,
    #[schemars(
        description = "Whether this is the verbatim raw tool output (Original) or a condensed summary (Condensed)."
    )]
    pub state: WorkingMemoryState,
}

#[derive(
    Serialize,
    Deserialize,
    JsonSchema,
    Clone,
    Debug,
    Default,
    PartialEq,
    Eq,
    LLMSafe,
    derive_more::Deref,
    derive_more::DerefMut,
    derive_more::IntoIterator,
)]
#[schemars(
    description = "Active working memory containing outputs of previously resolved tools. Consult this memory before calling any tool; if the required information is already available here, answer immediately using these facts instead of re-executing tools."
)]
pub(crate) struct ActiveWorkingMemory(pub Vec<WorkingMemoryEntry>);

impl ActiveWorkingMemory {
    pub(crate) fn new(entries: Vec<WorkingMemoryEntry>) -> Self {
        Self(entries)
    }
}

// Bounds prevent oversized tool outputs from exceeding LLM context limits across turns.
const MAX_WORKING_MEMORY_ENTRY_BYTES: usize = 256 * 1024;
const MAX_WORKING_MEMORY_TOTAL_BYTES: usize = 512 * 1024;

fn entry_serialized_bytes(entry: &WorkingMemoryEntry) -> usize {
    serde_json::to_vec(entry).map(|v| v.len()).unwrap_or(0)
}

fn bound_entry_output(mut entry: WorkingMemoryEntry) -> WorkingMemoryEntry {
    let entry_bytes = entry_serialized_bytes(&entry);
    if entry_bytes <= MAX_WORKING_MEMORY_ENTRY_BYTES {
        return entry;
    }

    let serialized_output = serde_json::to_string(&entry.output).unwrap_or_default();
    let original_bytes = serialized_output.len();
    let max_preview_bytes = MAX_WORKING_MEMORY_ENTRY_BYTES / 2;
    let mut end = serialized_output.len().min(max_preview_bytes);
    while end > 0 && !serialized_output.is_char_boundary(end) {
        end -= 1;
    }
    let preview = &serialized_output[..end];

    tracing::warn!(
        tool_name = %entry.tool_name,
        original_bytes,
        entry_bytes,
        max_entry_bytes = MAX_WORKING_MEMORY_ENTRY_BYTES,
        "Working memory entry exceeded maximum byte size; truncating output preview."
    );

    entry.output = serde_json::json!({
        "truncated": true,
        "original_bytes": original_bytes,
        "preview": preview,
    });
    entry
}

#[derive(Clone)]
pub(crate) struct WorkingMemoryStore {
    memory: Arc<RwLock<Vec<WorkingMemoryEntry>>>,
    change_tx: watch::Sender<()>,
    change_rx: watch::Receiver<()>,
}

impl Default for WorkingMemoryStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "rerun")]
fn log_working_memory_to_rerun(mem: &[WorkingMemoryEntry]) {
    if let Ok(json) = serde_json::to_string_pretty(mem) {
        synapto_telemetry::log_to_rerun(
            "memory/working_memory",
            &synapto_telemetry::archetypes::TextDocument::new(json),
        );
    }
}

#[cfg(not(feature = "rerun"))]
fn log_working_memory_to_rerun(_mem: &[WorkingMemoryEntry]) {}

impl WorkingMemoryStore {
    pub(crate) fn new() -> Self {
        let (change_tx, change_rx) = watch::channel(());
        log_working_memory_to_rerun(&[]);
        Self {
            memory: Arc::new(RwLock::new(Vec::new())),
            change_tx,
            change_rx,
        }
    }

    pub(crate) async fn append(&self, entry: WorkingMemoryEntry) {
        let entry = bound_entry_output(entry);
        let mut mem = self.memory.write().await;
        mem.push(entry);

        let mut total_bytes: usize = mem.iter().map(entry_serialized_bytes).sum();
        while mem.len() > 1 && total_bytes > MAX_WORKING_MEMORY_TOTAL_BYTES {
            let removed = mem.remove(0);
            let removed_bytes = entry_serialized_bytes(&removed);
            total_bytes = total_bytes.saturating_sub(removed_bytes);
            tracing::warn!(
                tool_name = %removed.tool_name,
                removed_bytes,
                remaining_entries = mem.len(),
                max_total_bytes = MAX_WORKING_MEMORY_TOTAL_BYTES,
                "Working memory exceeded maximum total byte budget; evicted oldest entry."
            );
        }

        log_working_memory_to_rerun(&mem);
        self.change_tx.send_replace(());
    }

    pub(crate) async fn rollback_tail(&self, count: usize) {
        if count == 0 {
            return;
        }
        let mut mem = self.memory.write().await;
        let new_len = mem.len().saturating_sub(count);
        mem.truncate(new_len);
        log_working_memory_to_rerun(&mem);
        self.change_tx.send_replace(());
    }

    pub(crate) async fn replace(&self, new_memory: Vec<WorkingMemoryEntry>) {
        let mut mem = self.memory.write().await;
        *mem = new_memory;
        log_working_memory_to_rerun(&mem);
        self.change_tx.send_replace(());
    }

    pub(crate) async fn get(&self) -> ActiveWorkingMemory {
        let mem = self.memory.read().await;
        ActiveWorkingMemory::new(mem.clone())
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<()> {
        self.change_rx.clone()
    }
}

#[derive(Clone)]
pub(crate) struct WorkingMemoryProvider {
    store: WorkingMemoryStore,
}

impl WorkingMemoryProvider {
    pub(crate) fn new(store: WorkingMemoryStore) -> Self {
        Self { store }
    }
}

#[async_trait::async_trait]
impl ContextProvider for WorkingMemoryProvider {
    type Context = ActiveWorkingMemory;
    const NAME: &'static str = "working_memory";
    const SCOPE: TemporalScope = TemporalScope::Current;

    async fn context(&self, request: &ContextRequest) -> Result<Self::Context, String> {
        let mem = self.store.memory.read().await;
        let visible_len = mem.len().saturating_sub(request.resolved_tools_count);
        Ok(ActiveWorkingMemory::new(mem[..visible_len].to_vec()))
    }

    fn subscribe(&self) -> Option<watch::Receiver<()>> {
        Some(self.store.subscribe())
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn test_working_memory_tail_slicing() {
        let store = WorkingMemoryStore::new();
        let provider = WorkingMemoryProvider::new(store.clone());

        // 1. Initial state: empty
        let req_empty = ContextRequest::default();
        let ctx = provider.context(&req_empty).await.unwrap();
        assert_eq!(ctx.len(), 0);

        // 2. Append tool A (simulating arrival in Turn 1)
        store
            .append(WorkingMemoryEntry {
                tool_name: "tool_a".to_string(),
                arguments: json!({"arg": 1}),
                output: json!({"res": "A"}),
                state: WorkingMemoryState::Original,
            })
            .await;

        // Turn 1 compilation: 1 tool just resolved (k = 1) -> should be excluded from prompt
        let req_turn1 = ContextRequest {
            resolved_tools_count: 1,
            ..Default::default()
        };
        let ctx_turn1 = provider.context(&req_turn1).await.unwrap();
        assert_eq!(ctx_turn1.len(), 0);

        // Turn 2 follow-up: k = 0 -> tool A is now visible in working_memory
        let req_turn2 = ContextRequest {
            resolved_tools_count: 0,
            ..Default::default()
        };
        let ctx_turn2 = provider.context(&req_turn2).await.unwrap();
        assert_eq!(ctx_turn2.len(), 1);
        assert_eq!(ctx_turn2[0].tool_name, "tool_a");
        assert_eq!(ctx_turn2[0].state, WorkingMemoryState::Original);

        // 3. Append tool B (simulating staggered resolution in Turn 2)
        store
            .append(WorkingMemoryEntry {
                tool_name: "tool_b".to_string(),
                arguments: json!({"arg": 2}),
                output: json!({"res": "B"}),
                state: WorkingMemoryState::Original,
            })
            .await;

        // Turn 2 resolution: k = 1 (Tool B on wire) -> prompt should see Tool A only
        let req_turn2_res = ContextRequest {
            resolved_tools_count: 1,
            ..Default::default()
        };
        let ctx_turn2_res = provider.context(&req_turn2_res).await.unwrap();
        assert_eq!(ctx_turn2_res.len(), 1);
        assert_eq!(ctx_turn2_res[0].tool_name, "tool_a");

        // Turn 3: k = 0 -> prompt sees BOTH Tool A and Tool B
        let req_turn3 = ContextRequest {
            resolved_tools_count: 0,
            ..Default::default()
        };
        let ctx_turn3 = provider.context(&req_turn3).await.unwrap();
        assert_eq!(ctx_turn3.len(), 2);
        assert_eq!(ctx_turn3[0].tool_name, "tool_a");
        assert_eq!(ctx_turn3[1].tool_name, "tool_b");

        // 4. Test distillation replacement
        store
            .replace(vec![WorkingMemoryEntry {
                tool_name: "tool_distilled".to_string(),
                arguments: json!({}),
                output: json!({"summary": "A+B done"}),
                state: WorkingMemoryState::Condensed,
            }])
            .await;

        let ctx_distilled = provider.context(&req_turn3).await.unwrap();
        assert_eq!(ctx_distilled.len(), 1);
        assert_eq!(ctx_distilled[0].tool_name, "tool_distilled");
        assert_eq!(ctx_distilled[0].state, WorkingMemoryState::Condensed);
    }

    #[tokio::test]
    async fn test_working_memory_multi_tool_batch_slicing() {
        let store = WorkingMemoryStore::new();
        let provider = WorkingMemoryProvider::new(store.clone());

        for name in ["mock_lookup_key", "mock_slow_lookup_key", "mock_slow_read"] {
            store
                .append(WorkingMemoryEntry {
                    tool_name: name.to_string(),
                    arguments: json!({}),
                    output: json!({"ok": true}),
                    state: WorkingMemoryState::Original,
                })
                .await;
        }

        // During the batch resolution turn (k = 3), all 3 entries are on the wire as ToolResponses
        // and must be excluded from working_memory context to prevent duplication.
        let req_batch_turn = ContextRequest {
            resolved_tools_count: 3,
            ..Default::default()
        };
        let ctx_batch = provider.context(&req_batch_turn).await.unwrap();
        assert_eq!(ctx_batch.len(), 0);

        // On the subsequent turn (k = 0), all 3 entries are visible in working_memory.
        let req_next_turn = ContextRequest {
            resolved_tools_count: 0,
            ..Default::default()
        };
        let ctx_next = provider.context(&req_next_turn).await.unwrap();
        assert_eq!(ctx_next.len(), 3);
        assert_eq!(ctx_next[0].tool_name, "mock_lookup_key");
        assert_eq!(ctx_next[1].tool_name, "mock_slow_lookup_key");
        assert_eq!(ctx_next[2].tool_name, "mock_slow_read");
    }

    #[tokio::test]
    async fn test_working_memory_bounds_oversized_entry_output() {
        let store = WorkingMemoryStore::new();
        let oversized = "é".repeat(200 * 1024);

        store
            .append(WorkingMemoryEntry {
                tool_name: "oversized_tool".to_string(),
                arguments: json!({"query": "big"}),
                output: json!({"data": oversized}),
                state: WorkingMemoryState::Original,
            })
            .await;

        let memory = store.get().await;
        assert_eq!(memory.len(), 1);
        let entry = &memory[0];
        assert!(entry_serialized_bytes(entry) <= MAX_WORKING_MEMORY_ENTRY_BYTES);
        assert_eq!(entry.output.get("truncated"), Some(&json!(true)));
        assert!(
            entry
                .output
                .get("original_bytes")
                .and_then(|v| v.as_u64())
                .is_some()
        );
        assert!(
            entry
                .output
                .get("preview")
                .and_then(|v| v.as_str())
                .is_some()
        );
    }

    #[tokio::test]
    async fn test_working_memory_evicts_oldest_fifo_when_total_exceeds_limit() {
        let store = WorkingMemoryStore::new();
        let payload = "x".repeat(200 * 1024);

        for name in ["t1", "t2", "t3", "t4"] {
            store
                .append(WorkingMemoryEntry {
                    tool_name: name.to_string(),
                    arguments: json!({}),
                    output: json!(payload),
                    state: WorkingMemoryState::Original,
                })
                .await;
        }

        let memory = store.get().await;
        let total_bytes: usize = memory.iter().map(entry_serialized_bytes).sum();
        assert!(total_bytes <= MAX_WORKING_MEMORY_TOTAL_BYTES);
        let names: Vec<&str> = memory.iter().map(|e| e.tool_name.as_str()).collect();
        assert_eq!(names, vec!["t3", "t4"]);
    }

    #[tokio::test]
    async fn test_working_memory_rollback_tail() {
        let store = WorkingMemoryStore::new();

        for name in ["a", "b", "c"] {
            store
                .append(WorkingMemoryEntry {
                    tool_name: name.to_string(),
                    arguments: json!({}),
                    output: json!({"ok": true}),
                    state: WorkingMemoryState::Original,
                })
                .await;
        }

        store.rollback_tail(2).await;
        let memory = store.get().await;
        assert_eq!(memory.len(), 1);
        assert_eq!(memory[0].tool_name, "a");

        store.rollback_tail(5).await;
        let memory_empty = store.get().await;
        assert!(memory_empty.is_empty());
    }
}
