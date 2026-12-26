//! 审批传输层：pending 注册/消费、提示文案、`/move` 目标校验。
//!
//! 策略判定已收拢到 [`crate::security`]（`PolicyContext::decide`）；本模块只负责
//! 把 Ask 裁决变成待确认请求、渲染提示，并让 `/ok` `/deny` 解析后续跑。
//! 审批门控独立于 agent 锁，以便非 CLI 频道也能在不死锁的情况下解析。

use crate::security::{Grant, PolicyContext};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

pub use crate::security::is_interactive_channel;

/// pending 类型：审批（待执行操作需批准）或提问（ask_user 待回答）。
/// 二者共用注册表与续跑机制，但语义/UI/路由不同。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PendingKind {
    Approval,
    Question,
}

/// 一次待确认/待回答的请求
#[derive(Clone)]
pub struct PendingApproval {
    pub id: String,
    pub kind: PendingKind,
    pub tool_name: String,
    pub args: Value,
    /// 原始 tool_call 的 id（用于把结果写回对应 tool 消息）
    pub tool_call_id: String,
    pub channel: String,
    pub agent_alias: String,
    /// 操作是否落在 workspace 内（用于审批提示文案）
    pub within_workspace: bool,
    /// ask_user 的问题文本（kind==Question 时有效）
    pub question: String,
    /// ask_user 的可选结构化单选选项（kind==Question 时有效）
    pub choices: Option<Vec<String>>,
    /// 注册时的 unix 时间戳（秒），用于超时判定
    pub created_at: u64,
    /// 超时秒数（kind==Question 时有效；0 = 不超时）
    pub timeout_secs: u64,
    /// 本次审批若选 session/always 将记住的作用域授权（空 = 不可记忆）
    pub grants: Vec<Grant>,
}

/// 审批门控：保存当前待确认请求。独立锁，避免与 agent 锁相互阻塞。
pub struct ApprovalGate {
    inner: Mutex<HashMap<String, PendingApproval>>,
    counter: AtomicU64,
    /// 进程生命周期内唯一的前缀（构造时刻毫秒的 base36）。id 拼进 nonce 是因为
    /// 前端审批/问题卡片按 id 去重（同一 id 只渲染一次），而页面内存桶的存活期
    /// 可以横跨多次 serve 重启——纯计数器 id 重启后归零，新审批会被上一进程的
    /// 旧卡片去重吞掉（2026-10-16 实测：WebUI 审批卡片"不出现"）。实例各有独立
    /// gate，nonce 同时避免跨实例同号。
    nonce: String,
}

/// u128 → base36（小写字母数字），把启动毫秒压成短唯一前缀。
fn base36(mut v: u128) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if v == 0 {
        return "0".to_string();
    }
    let mut buf = Vec::new();
    while v > 0 {
        buf.push(DIGITS[(v % 36) as usize]);
        v /= 36;
    }
    buf.reverse();
    // DIGITS 全为 ASCII，from_utf8 不可能失败
    String::from_utf8(buf).unwrap_or_default()
}

impl ApprovalGate {
    pub fn new() -> Arc<Self> {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        Arc::new(Self {
            inner: Mutex::new(HashMap::new()),
            counter: AtomicU64::new(0),
            nonce: base36(millis),
        })
    }

    fn now_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    /// 注册一条待确认（操作）请求，返回 id
    #[allow(clippy::too_many_arguments)]
    pub async fn register(
        &self,
        tool_name: &str,
        args: &Value,
        tool_call_id: &str,
        channel: &str,
        agent_alias: &str,
        within_workspace: bool,
        grants: Vec<Grant>,
    ) -> String {
        let n = self.counter.fetch_add(1, Ordering::Relaxed) + 1;
        let id = format!("ap{}-{}", self.nonce, n);
        let pending = PendingApproval {
            id: id.clone(),
            kind: PendingKind::Approval,
            tool_name: tool_name.to_string(),
            args: args.clone(),
            tool_call_id: tool_call_id.to_string(),
            channel: channel.to_string(),
            agent_alias: agent_alias.to_string(),
            within_workspace,
            question: String::new(),
            choices: None,
            created_at: Self::now_secs(),
            timeout_secs: 0,
            grants,
        };
        self.inner.lock().await.insert(id.clone(), pending);
        id
    }

    /// 注册一条待回答（ask_user）请求，返回 id。
    /// `timeout_secs` 为 0 表示永不超时。
    pub async fn register_question(
        &self,
        question: &str,
        choices: Option<Vec<String>>,
        channel: &str,
        agent_alias: &str,
        timeout_secs: u64,
    ) -> String {
        let n = self.counter.fetch_add(1, Ordering::Relaxed) + 1;
        let id = format!("q{}-{}", self.nonce, n);
        let pending = PendingApproval {
            id: id.clone(),
            kind: PendingKind::Question,
            tool_name: "ask_user".to_string(),
            args: Value::Null,
            tool_call_id: String::new(),
            channel: channel.to_string(),
            agent_alias: agent_alias.to_string(),
            within_workspace: false,
            question: question.to_string(),
            choices,
            created_at: Self::now_secs(),
            timeout_secs,
            grants: Vec::new(),
        };
        self.inner.lock().await.insert(id.clone(), pending);
        id
    }

    /// 取出一条待确认请求（消费式，避免重复处理）
    pub async fn take(&self, id: &str) -> Option<PendingApproval> {
        self.inner.lock().await.remove(id)
    }

    /// 取出一条待回答问题（仅 Question 类，消费式）
    pub async fn take_question(&self, id: &str) -> Option<PendingApproval> {
        let mut g = self.inner.lock().await;
        match g.get(id) {
            Some(p) if p.kind == PendingKind::Question => g.remove(id),
            _ => None,
        }
    }

    /// 列出当前所有待确认/待回答（用于审计/调试）
    pub async fn list(&self) -> Vec<PendingApproval> {
        self.inner.lock().await.values().cloned().collect()
    }

    /// 门控是否为空（无任何 pending question / 审批）。
    /// 实例 idle 判定（ADR-0032）用它：gate 非空 = 实例在等用户输入，不可切线/dormant。
    pub async fn is_empty(&self) -> bool {
        self.inner.lock().await.is_empty()
    }

    /// 列出所有待回答问题
    pub async fn questions(&self) -> Vec<PendingApproval> {
        self.inner
            .lock()
            .await
            .values()
            .filter(|p| p.kind == PendingKind::Question)
            .cloned()
            .collect()
    }

    /// 若当前恰有一个待回答问题，返回它（用于"单 pending 时用户下一条消息即答案"）。
    /// 多个或零个 pending 时返回 None（需显式 /answer <id>）。
    pub async fn single_question(&self) -> Option<PendingApproval> {
        let qs = self.questions().await;
        if qs.len() == 1 {
            // 上一行已判定 len==1，next() 必有值
            Some(qs.into_iter().next().unwrap())
        } else {
            None
        }
    }

    /// 判断一条待回答问题是否已超时（timeout_secs>0 且超过）
    pub fn is_question_expired(p: &PendingApproval, now: u64) -> bool {
        p.kind == PendingKind::Question
            && p.timeout_secs > 0
            && now.saturating_sub(p.created_at) > p.timeout_secs
    }
}

/// 工具调用执行上下文：策略上下文 + 审批门控 + 审计/实例路由等执行期信息。
pub struct ApprovalContext {
    /// 安全策略上下文（模式、作用域、守卫、出站闸门）
    pub policy: PolicyContext,
    pub gate: Arc<ApprovalGate>,
    pub agent_alias: String,
    pub audit: Option<Arc<crate::audit::AuditLog>>,
    /// ask_user 超时秒数（ADR-0022），构造自 `[runtime].ask_user_timeout_secs`
    pub ask_user_timeout_secs: u64,
    /// 单个工具执行兜底超时秒数，构造自 `[runtime].tool_timeout_secs`；
    /// 与工具自报超时（`Tool::timeout_secs`）取较大值作为 runner 的等待上限。
    pub tool_timeout_secs: u64,
    /// 实例私有 MEMORY 路径（ADR-0032 T5）：仅任务实例 Some——runner 据此把
    /// memory_write 路由到 `<home>/workspace/instances/<n>/MEMORY.md`；
    /// main 为 None（走共享 MemoryWrite 工具写主 MEMORY，现状不变）。
    pub instance_memory_path: Option<PathBuf>,
    /// `[runtime].timezone`（实例 memory 路由的条目日期用；随 live_config 读）。
    pub timezone: Option<String>,
}

/// 审批提示与 WebUI 审批卡片共用的单行参数摘要字符上限。
/// QQ/Telegram 等频道会把超长内容拆成多条消息，卡片也会被撑爆。
pub const SUMMARY_CAP: usize = 220;

/// 简短摘要（用于提示文案），避免把完整 JSON 推给用户
pub fn summarize_args(tool_name: &str, args: &Value) -> String {
    match tool_name {
        "file_write" | "file_edit" => args
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or("?")
            .to_string(),
        "terminal" => args
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("?")
            .to_string(),
        "memory_write" => args
            .get("entry")
            .and_then(|v| v.as_str())
            .map(|s| {
                let t = s.trim();
                if t.len() > 40 {
                    format!("{}…", &t[..40])
                } else {
                    t.to_string()
                }
            })
            .unwrap_or_else(|| "?".to_string()),
        _ => {
            // 取第一个非空的标量值作为摘要
            if let Some(obj) = args.as_object() {
                for (k, v) in obj {
                    if let Some(s) = v.as_str() {
                        if !s.is_empty() {
                            return format!("{}={}", k, s);
                        }
                    }
                }
            }
            "…".to_string()
        }
    }
}

/// 单行参数摘要（已按 `SUMMARY_CAP` 截断）。
///
/// 审批提示文案与 WebUI 审批卡片共用同一份摘要，避免两处各截各的、长度口径漂移。
pub fn summarize_args_for_display(tool_name: &str, args: &Value) -> String {
    let summary = summarize_args(tool_name, args);
    if summary.chars().count() > SUMMARY_CAP {
        let cut: String = summary.chars().take(SUMMARY_CAP).collect();
        format!("{}… (truncated)", cut)
    } else {
        summary
    }
}

/// 生成给用户看的审批提示文案
pub fn format_approval_prompt(
    tool_name: &str,
    args: &Value,
    workspace: &Path,
    within_workspace: bool,
) -> String {
    let summary = summarize_args_for_display(tool_name, args);
    let scope = if within_workspace {
        "within workspace"
    } else {
        "outside workspace"
    };
    let target = match tool_name {
        "terminal" => format!("command: {}", summary),
        _ => format!("target: {}", summary),
    };
    format!(
        "\n🔐 Requesting approval to execute `{}` ({})\n   {}\n   workspace: {}\n   Reply `/ok` to approve once, `/ok <id> session|always` to remember, or `/deny` to reject.\n",
        tool_name,
        scope,
        target,
        workspace.display(),
    )
}

/// 格式化 /move 审批提示
pub fn format_move_prompt(new_workspace: &Path) -> String {
    format!(
        "\n🔀 Requesting approval to switch the working directory (workspace) to:\n   {}\n   ⚠️ After switching, file/terminal tools will only operate inside this directory; operations within it are approved by default (no per-step confirmation). Only paths touching outside the directory still require approval. The directory is remembered as trusted (persisted across restarts), so switching back later keeps it auto-approved.\n   Reply `/ok` to confirm the switch or `/deny` to cancel.\n",
        new_workspace.display(),
    )
}

/// 校验 /move 目标目录：必须真实存在且非危险前缀
pub fn validate_move_target(path: &str) -> anyhow::Result<PathBuf> {
    let p = PathBuf::from(path);
    let abs = if p.is_absolute() {
        p.clone()
    } else {
        std::env::current_dir()?.join(p)
    };
    if !abs.exists() {
        anyhow::bail!("directory does not exist: {}", abs.display());
    }
    if !abs.is_dir() {
        anyhow::bail!("not a directory: {}", abs.display());
    }
    let canon = std::fs::canonicalize(&abs)?;
    if crate::path_guard::hits_blacklist(&canon.to_string_lossy()) {
        anyhow::bail!(
            "target directory hits the dangerous-path blacklist, refusing to switch: {}",
            canon.display()
        );
    }
    // Windows canonicalize 返回带 `\\?\` verbatim 前缀；若直接存进 workspace_root，
    // 后续 validate_path 里 norm_ws（保留前缀）与命令路径 canonicalize 后 strip 的
    // 结果（无前缀）永远 starts_with 不匹配 → moved 目录内的绝对路径操作全部误判为
    // workspace 外、每次都要审批。统一剥掉前缀，保持普通路径形态。
    Ok(crate::path_guard::strip_verbatim_prefix(&canon))
}

// ---- 摘要文案：平台无关，单独放一个门（下面的 tests 模块被门控到 Windows） ----
#[cfg(test)]
mod summary_tests {
    use super::*;
    use serde_json::json;

    /// 摘要口径是审批提示与 WebUI 卡片共用的：短值原样、长值截断到 SUMMARY_CAP
    /// 并带省略标记（两处各截各的会让同一操作在 CLI 与卡片上显示得不一样）。
    #[test]
    fn test_summarize_args_for_display_caps_long_values() {
        let short = summarize_args_for_display("file_write", &json!({ "path": "a.txt" }));
        assert_eq!(short, "a.txt");

        let long_path = "x".repeat(SUMMARY_CAP + 50);
        let capped = summarize_args_for_display("file_write", &json!({ "path": long_path }));
        assert!(capped.ends_with("… (truncated)"), "{capped}");
        assert_eq!(
            capped.chars().count(),
            SUMMARY_CAP + "… (truncated)".chars().count()
        );

        // 到上限为止不截断（边界不多不少）
        let exact = "y".repeat(SUMMARY_CAP);
        let out = summarize_args_for_display("file_write", &json!({ "path": exact }));
        assert_eq!(out.chars().count(), SUMMARY_CAP);

        // terminal 的摘要就是命令本身；无匹配字段时退化成 `k=v` / `…`
        assert_eq!(
            summarize_args_for_display("terminal", &json!({ "command": "ls -la" })),
            "ls -la"
        );
        assert_eq!(summarize_args_for_display("foo", &json!({})), "…");
    }

    /// 审批提示文案与卡片摘要同源：提示里的 target 必须包含同一份摘要，
    /// 否则卡片和 CLI 会各说各话。
    #[test]
    fn test_format_approval_prompt_reuses_summary() {
        let args = json!({ "command": "rm -rf /tmp/x" });
        let prompt = format_approval_prompt("terminal", &args, Path::new("/ws"), false);
        assert!(prompt.contains("command: rm -rf /tmp/x"), "{prompt}");
        assert!(prompt.contains("outside workspace"), "{prompt}");
        assert!(prompt.contains("/ok"), "{prompt}");
    }
}
