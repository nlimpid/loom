//! Proxy-synthesized MCP Async Tasks (`io.modelcontextprotocol/tasks`).
//!
//! Backends that only support synchronous `tools/call` still gain MCP async
//! task support when fronted by loom: when a client sends `tools/call` with
//! `params.task` (or `_meta["io.modelcontextprotocol/task"]`), loom spawns the
//! call in the background, immediately returns a `CreateTaskResult`, and
//! serves `tasks/get`, `tasks/result`, `tasks/list`, and `tasks/cancel`.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde_json::json;
use serde_json::Value;
use tokio::sync::oneshot;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::task::AbortHandle;

use crate::audit::unix_ms;
use crate::protocol::RpcError;

const DEFAULT_TTL_MS: u64 = 5 * 60 * 1000;
const DEFAULT_POLL_INTERVAL_MS: u64 = 500;
const MAX_TASKS: usize = 256;

/// Snapshot of one proxy-managed async task.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskSummary {
    pub task_id: String,
    /// `"working" | "completed" | "failed" | "cancelled"`
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_message: Option<String>,
    pub server: String,
    pub tool: String,
    pub created_at: u64,
    pub last_updated_at: u64,
    pub updated_at: u64,
    pub ttl: u64,
    pub poll_interval: u64,
}

impl TaskSummary {
    pub fn is_terminal(&self) -> bool {
        self.status != "working"
    }

    /// MCP `CreateTaskResult` payload carrying both top-level fields
    /// (`2026-07-28`) and the nested `task` object (`2025-11-25`).
    pub fn create_result(&self) -> Value {
        json!({
            "resultType": "task",
            "taskId": self.task_id,
            "status": self.status,
            "ttl": self.ttl,
            "pollInterval": self.poll_interval,
            "task": self,
        })
    }
}

/// Snapshot of a task together with its terminal outcome, if finished.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskDetail {
    pub task: TaskSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Result of waiting for a task to reach a terminal state or time out.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskWaitResult {
    pub task: TaskSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub timed_out: bool,
}

struct TaskSlot {
    summary: TaskSummary,
    outcome: Option<Result<Value, String>>,
    done: Arc<Notify>,
    abort: Option<AbortHandle>,
    cancel_tx: Option<oneshot::Sender<()>>,
}

/// Tracks active and recently completed async tool-call tasks.
pub struct TaskManager {
    next_id: AtomicU64,
    tasks: Arc<Mutex<HashMap<String, TaskSlot>>>,
}

impl Default for TaskManager {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskManager {
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            tasks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Spawn an async tool execution and immediately return its initial
    /// [`TaskSummary`] (`status: "working"`).
    pub async fn spawn<F, Fut>(
        &self,
        server: String,
        tool: String,
        ttl_ms: Option<u64>,
        on_done: Option<Arc<dyn Fn() + Send + Sync>>,
        work: F,
    ) -> TaskSummary
    where
        F: FnOnce(oneshot::Receiver<()>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Value, String>> + Send + 'static,
    {
        let seq = self.next_id.fetch_add(1, Ordering::SeqCst);
        let task_id = format!("task-{seq}");
        let now = unix_ms();
        let ttl = ttl_ms.unwrap_or(DEFAULT_TTL_MS).clamp(1_000, 3_600_000);
        let summary = TaskSummary {
            task_id: task_id.clone(),
            status: "working".into(),
            status_message: None,
            server,
            tool,
            created_at: now,
            last_updated_at: now,
            updated_at: now,
            ttl,
            poll_interval: DEFAULT_POLL_INTERVAL_MS,
        };
        let done = Arc::new(Notify::new());
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let tasks_ref = self.tasks.clone();
        let id_for_task = task_id.clone();
        let done_for_task = done.clone();

        let mut guard = self.tasks.lock().await;
        sweep_locked(&mut guard);
        let handle = tokio::spawn(async move {
            let outcome = work(cancel_rx).await;
            let mut guard = tasks_ref.lock().await;
            if let Some(slot) = guard.get_mut(&id_for_task) {
                if !slot.summary.is_terminal() {
                    let now = unix_ms();
                    slot.summary.last_updated_at = now;
                    slot.summary.updated_at = now;
                    match &outcome {
                        Ok(val) => {
                            let is_err =
                                val.get("isError").and_then(Value::as_bool).unwrap_or(false);
                            slot.summary.status = if is_err {
                                "failed".into()
                            } else {
                                "completed".into()
                            };
                        }
                        Err(msg) => {
                            slot.summary.status = "failed".into();
                            slot.summary.status_message = Some(msg.clone());
                        }
                    }
                    slot.outcome = Some(outcome);
                    slot.abort = None;
                    slot.cancel_tx = None;
                }
            }
            drop(guard);
            done_for_task.notify_waiters();
            if let Some(cb) = on_done {
                cb();
            }
        });
        guard.insert(
            task_id,
            TaskSlot {
                summary: summary.clone(),
                outcome: None,
                done,
                abort: Some(handle.abort_handle()),
                cancel_tx: Some(cancel_tx),
            },
        );
        drop(guard);
        summary
    }

    pub async fn get(&self, task_id: &str) -> Option<TaskSummary> {
        let mut guard = self.tasks.lock().await;
        sweep_locked(&mut guard);
        guard.get(task_id).map(|s| s.summary.clone())
    }

    pub async fn get_detail(&self, task_id: &str) -> Option<TaskDetail> {
        let mut guard = self.tasks.lock().await;
        sweep_locked(&mut guard);
        let slot = guard.get(task_id)?;
        let (result, error) = slot_outcome(slot);
        Some(TaskDetail {
            task: slot.summary.clone(),
            result,
            error,
        })
    }

    /// Block until `task_id` reaches a terminal state (`completed`, `failed`,
    /// or `cancelled`) or `timeout` elapses. Returns `None` if `task_id` does
    /// not exist.
    pub async fn wait(&self, task_id: &str, timeout: Duration) -> Option<TaskWaitResult> {
        let done = {
            let mut guard = self.tasks.lock().await;
            sweep_locked(&mut guard);
            let slot = guard.get(task_id)?;
            if slot.summary.is_terminal() {
                return Some(wait_result_from_slot(slot, false));
            }
            slot.done.clone()
        };

        let notified = done.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        {
            let guard = self.tasks.lock().await;
            let slot = guard.get(task_id)?;
            if slot.summary.is_terminal() {
                return Some(wait_result_from_slot(slot, false));
            }
        }

        let timed_out = tokio::time::timeout(timeout, notified).await.is_err();

        let guard = self.tasks.lock().await;
        let slot = guard.get(task_id)?;
        let still_working = !slot.summary.is_terminal();
        Some(wait_result_from_slot(slot, timed_out && still_working))
    }

    pub async fn list(&self) -> Vec<TaskSummary> {
        let mut guard = self.tasks.lock().await;
        sweep_locked(&mut guard);
        let mut items: Vec<TaskSummary> = guard.values().map(|s| s.summary.clone()).collect();
        items.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        items
    }

    pub async fn active_count(&self) -> usize {
        let mut guard = self.tasks.lock().await;
        sweep_locked(&mut guard);
        guard.values().filter(|s| !s.summary.is_terminal()).count()
    }

    /// Wait until `task_id` reaches a terminal state (up to `wait`) and
    /// return its MCP tool result payload.
    pub async fn result(&self, task_id: &str, wait: Duration) -> Result<Value, RpcError> {
        let done = {
            let mut guard = self.tasks.lock().await;
            sweep_locked(&mut guard);
            let slot = guard
                .get(task_id)
                .ok_or_else(|| RpcError::invalid_params(format!("unknown task {task_id}")))?;
            if let Some(res) = read_terminal(slot) {
                return res;
            }
            slot.done.clone()
        };
        let notified = done.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        {
            let guard = self.tasks.lock().await;
            let slot = guard
                .get(task_id)
                .ok_or_else(|| RpcError::invalid_params(format!("unknown task {task_id}")))?;
            if let Some(res) = read_terminal(slot) {
                return res;
            }
        }
        let _ = tokio::time::timeout(wait, notified).await;
        let guard = self.tasks.lock().await;
        let slot = guard
            .get(task_id)
            .ok_or_else(|| RpcError::invalid_params(format!("unknown task {task_id}")))?;
        read_terminal(slot).unwrap_or_else(|| {
            Err(RpcError::internal(format!(
                "task {task_id} is still working"
            )))
        })
    }

    /// Cancel a running task, signaling its upstream cancellation hook first
    /// and scheduling a brief fallback abort so upstream `notifications/cancelled`
    /// is delivered cleanly before the tokio task is force-aborted.
    pub async fn cancel(&self, task_id: &str) -> Option<TaskSummary> {
        let (summary, done, cancel_tx, abort) = {
            let mut guard = self.tasks.lock().await;
            let slot = guard.get_mut(task_id)?;
            if slot.summary.is_terminal() {
                return Some(slot.summary.clone());
            }
            slot.summary.status = "cancelled".into();
            slot.summary.status_message = Some("cancelled by client".into());
            let now = unix_ms();
            slot.summary.last_updated_at = now;
            slot.summary.updated_at = now;
            slot.outcome = Some(Err("task cancelled".into()));
            (
                slot.summary.clone(),
                slot.done.clone(),
                slot.cancel_tx.take(),
                slot.abort.take(),
            )
        };
        if let Some(tx) = cancel_tx {
            let _ = tx.send(());
        }
        if let Some(handle) = abort {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(250)).await;
                handle.abort();
            });
        }
        done.notify_waiters();
        Some(summary)
    }
}

fn slot_outcome(slot: &TaskSlot) -> (Option<Value>, Option<String>) {
    if !slot.summary.is_terminal() {
        return (None, None);
    }
    match &slot.outcome {
        Some(Ok(val)) => (Some(val.clone()), None),
        Some(Err(msg)) => (None, Some(msg.clone())),
        None => (None, slot.summary.status_message.clone()),
    }
}

fn wait_result_from_slot(slot: &TaskSlot, timed_out: bool) -> TaskWaitResult {
    let (result, error) = slot_outcome(slot);
    TaskWaitResult {
        task: slot.summary.clone(),
        result,
        error,
        timed_out,
    }
}

fn read_terminal(slot: &TaskSlot) -> Option<Result<Value, RpcError>> {
    if !slot.summary.is_terminal() {
        return None;
    }
    match &slot.outcome {
        Some(Ok(val)) => Some(Ok(val.clone())),
        Some(Err(msg)) => Some(Err(RpcError::internal(msg.clone()))),
        None => Some(Err(RpcError::internal("task ended with no result"))),
    }
}

fn sweep_locked(tasks: &mut HashMap<String, TaskSlot>) {
    let now = unix_ms();
    tasks.retain(|_, slot| {
        !slot.summary.is_terminal()
            || now.saturating_sub(slot.summary.last_updated_at) < slot.summary.ttl
    });
    if tasks.len() > MAX_TASKS {
        let mut finished: Vec<(String, u64)> = tasks
            .iter()
            .filter(|(_, s)| s.summary.is_terminal())
            .map(|(k, s)| (k.clone(), s.summary.last_updated_at))
            .collect();
        finished.sort_by_key(|(_, ts)| *ts);
        let drop_count = tasks.len().saturating_sub(MAX_TASKS);
        for (id, _) in finished.into_iter().take(drop_count) {
            tasks.remove(&id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn task_completes_and_returns_result() {
        let mgr = TaskManager::new();
        let created = mgr
            .spawn("docs".into(), "search".into(), None, None, |_rx| async {
                tokio::time::sleep(Duration::from_millis(25)).await;
                Ok(json!({"content": [{"type": "text", "text": "done"}], "isError": false}))
            })
            .await;
        assert_eq!(created.status, "working");
        assert_eq!(mgr.active_count().await, 1);

        let res = mgr
            .result(&created.task_id, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(res["content"][0]["text"], "done");
        let after = mgr.get(&created.task_id).await.unwrap();
        assert_eq!(after.status, "completed");
        assert_eq!(mgr.active_count().await, 0);
    }

    #[tokio::test]
    async fn task_cancel_signals_upstream_and_marks_cancelled() {
        let mgr = TaskManager::new();
        let (seen_tx, seen_rx) = oneshot::channel();
        let created = mgr
            .spawn(
                "docs".into(),
                "slow".into(),
                None,
                None,
                |cancel_rx| async move {
                    let _ = cancel_rx.await;
                    let _ = seen_tx.send(true);
                    Ok(json!({}))
                },
            )
            .await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        let cancelled = mgr.cancel(&created.task_id).await.unwrap();
        assert_eq!(cancelled.status, "cancelled");
        assert_eq!(
            tokio::time::timeout(Duration::from_millis(200), seen_rx).await,
            Ok(Ok(true)),
            "cancel_rx must be observed before any fallback abort"
        );
        assert!(mgr
            .result(&created.task_id, Duration::from_millis(50))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn wait_reports_timeout_completion_and_unknown_task() {
        let mgr = TaskManager::new();
        assert!(mgr
            .wait("task-999", Duration::from_millis(10))
            .await
            .is_none());

        let created = mgr
            .spawn("docs".into(), "slow".into(), None, None, |_rx| async {
                tokio::time::sleep(Duration::from_millis(120)).await;
                Ok(json!({"content": [{"type": "text", "text": "finished"}], "isError": false}))
            })
            .await;

        assert_eq!(mgr.get(&created.task_id).await.unwrap().status, "working");
        let timed = mgr
            .wait(&created.task_id, Duration::from_millis(20))
            .await
            .unwrap();
        assert!(timed.timed_out);
        assert_eq!(timed.task.status, "working");
        assert!(timed.result.is_none());

        let done = mgr
            .wait(&created.task_id, Duration::from_secs(2))
            .await
            .unwrap();
        assert!(!done.timed_out);
        assert_eq!(done.task.status, "completed");
        assert_eq!(done.result.unwrap()["content"][0]["text"], "finished");

        let detail = mgr.get_detail(&created.task_id).await.unwrap();
        assert_eq!(detail.task.status, "completed");
        assert_eq!(detail.result.unwrap()["content"][0]["text"], "finished");
        assert!(detail.error.is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn immediate_completion_never_loses_outcome() {
        let mgr = TaskManager::new();
        for i in 0..50 {
            let created = mgr
                .spawn("docs".into(), format!("fast_{i}"), None, None, move |_rx| async move {
                    Ok(json!({"content": [{"type": "text", "text": format!("ok-{i}")}], "isError": false}))
                })
                .await;
            let done = mgr
                .wait(&created.task_id, Duration::from_secs(2))
                .await
                .unwrap();
            assert!(!done.timed_out, "task {i} timed out stuck in working state");
            assert_eq!(done.task.status, "completed");
            assert_eq!(
                done.result.unwrap()["content"][0]["text"],
                format!("ok-{i}")
            );
        }
        assert_eq!(mgr.active_count().await, 0);
    }
}
