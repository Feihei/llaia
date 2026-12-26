use crate::agent::TurnEvent;
use crate::provider::ToolSpec;
use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::mpsc;

pub mod ask_user;
pub mod cron;
pub mod delegate;
pub mod file;
pub mod image_gen;
pub mod mcp;
pub mod memory;
pub mod search;
pub mod send_media;
pub mod skill_create;
pub mod skill_edit;
pub mod sqlite_query;
pub mod terminal;
pub mod todo;
pub mod tts;
pub mod web;

/// 工具的资源形态声明（策略层据此判定作用域与限制，不再按工具名硬编码）：
/// - `ReadOnly`：无副作用（requires_confirm=false 的工具默认归此类）；
/// - `FileRead`：只读文件工具（file_read/file_list/file_grep），越界访问降级为审计；
/// - `Internal`：副作用默认落在 assistant 作用域内的普通工具（记忆/技能/媒体等）；
/// - `FileWrite`：按 `path` 参数做工作区作用域与资产守卫校验（file_write/file_edit）；
/// - `Shell`：任意命令执行，走路径提取 / T3 / Delete Guard；
/// - `Egress`：出站网络访问（web_fetch，走域名闸门与 SSRF）；
/// - `Opaque`：不透明副作用（MCP 等第三方工具），一律视为作用域外。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolKind {
    ReadOnly,
    FileRead,
    Internal,
    FileWrite,
    Shell,
    Egress,
    Opaque,
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn parameters_schema(&self) -> Value;

    /// 工具的资源形态；默认只读工具 → ReadOnly，需确认工具 → Internal。
    /// 特殊形态（文件写/终端/web_fetch/MCP）在各自实现里 override。
    fn kind(&self) -> ToolKind {
        if self.requires_confirm() {
            ToolKind::Internal
        } else {
            ToolKind::ReadOnly
        }
    }

    /// 工具自身的执行上限（秒，含清理宽限）。runner 的通用兜底超时取
    /// `max([runtime].tool_timeout_secs, 本值)`，避免把自带超时与清理逻辑的工具
    /// 提前取消（terminal 超时需要自己杀进程树，delegate 自带子任务超时）。
    fn timeout_secs(&self) -> Option<u64> {
        None
    }

    async fn execute(&self, args: &Value, channel: &str) -> Result<String>;

    /// 带事件转发的 execute：默认实现忽略 event_tx，直接调用 execute。
    /// 需要向 channel 转发进度的工具（如 delegate）override 此方法。
    async fn execute_with_events(
        &self,
        args: &Value,
        channel: &str,
        event_tx: Option<&mpsc::Sender<TurnEvent>>,
    ) -> Result<String> {
        let _ = event_tx;
        self.execute(args, channel).await
    }

    /// 批准后的执行入口（ADR-0020：`/ok` 即执行真实操作）。
    ///
    /// 默认透传 `execute_with_events`。带 workspace 白名单的工具（terminal /
    /// file_*）override 本方法：跳过越界拒绝（用户已在审批提示里看到完整操作并
    /// 显式批准，白名单不再是拦截点），但命令策略与危险路径黑名单等兜底防线保留。
    /// 没有这一入口时，批准的 workspace 外操作会在执行层被二次拒绝，审批形同虚设。
    async fn execute_approved(
        &self,
        args: &Value,
        channel: &str,
        event_tx: Option<&mpsc::Sender<TurnEvent>>,
    ) -> Result<String> {
        self.execute_with_events(args, channel, event_tx).await
    }

    /// 是否需要确认（有副作用）。默认 false（只读工具）。
    /// 有副作用的工具（file_write, terminal, memory_write 等）应 override 返回 true。
    fn requires_confirm(&self) -> bool {
        false
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name().to_string(),
            description: self.description().to_string(),
            parameters: self.parameters_schema(),
        }
    }
}
