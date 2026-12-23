//! 统一安全策略引擎：所有工具调用都经由 `PolicyContext::decide` 得到唯一裁决。
//!
//! 决策分层（按优先级，Deny 永远最先，不可被 yolo/delegate 绕过）：
//! 1. **硬边界（L3 资产守卫 + L5 危险前缀）**：快照库 / 基础设施文件 / 实例人格
//!    主权 / 危险路径前缀 → Deny，不提供审批通道；
//! 2. **出站策略（L4）**：web_fetch 域名闸门——非交互频道 fail-closed，交互频道
//!    首访新域名 Ask（yolo 交互豁免）；SSRF 常开校验在执行层；
//! 3. **通道 / 档位旁路**：delegate 通道、yolo 档 → Allow；
//! 4. **只读工具**（requires_confirm=false 或 kind=ReadOnly）→ Allow；
//! 5. **档位 + 作用域**：read-only 档全审；default 档仅 workspace ∪ 受信目录 ∪
//!    skills 之外的操作 Ask；
//! 6. **Shell 修饰规则**：Delete Guard（界内转 trash 可恢复→Allow；界外强制 Ask）
//!    与 T3 内联解释器闸门（命中→Ask，cron 可配豁免）；
//! 7. **频道收口**：Ask 在非交互频道降级为 Deny（fail-fast）。
//!
//! 工具通过 `Tool::kind()` 声明自己的资源形态，策略层不再按工具名猜语义；
//! 执行层（file/terminal/web）保留与策略层同源的兜底校验（defense in depth）。

use crate::path_guard;
use crate::security::egress::{url_host, WebFetchGate};
use crate::security::grants::{self, Grant, GrantStore};
use crate::security::guard::GuardCtx;
use crate::security::readonly;
use crate::tools::{Tool, ToolKind};
use serde_json::Value;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

/// 权限档位。`ReadOnly` 所有有副作用工具都需审批；`Default` 仅界外操作需审批；
/// `Yolo` 显式弃权审批（硬边界仍生效）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PermissionMode {
    ReadOnly,
    #[default]
    Default,
    Yolo,
}

impl PermissionMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "read-only" | "readonly" => Some(Self::ReadOnly),
            "default" => Some(Self::Default),
            "yolo" => Some(Self::Yolo),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::Default => "default",
            Self::Yolo => "yolo",
        }
    }
}

impl fmt::Display for PermissionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 策略裁决效果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    Allow,
    Ask,
    Deny,
}

/// 裁决原因（结构化，供提示文案与审计 reason 使用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reason {
    DangerousPath(String),
    InfraGuard(String),
    SnapshotGuard(String),
    /// 只读外部访问命中受保护资产（守卫返回完整文案）
    ReadGuard(String),
    PersonaHomeReadOnly,
    SubagentWorkspace(String),
    EgressNotAllowed {
        host: String,
    },
    EgressFirstVisit {
        host: String,
    },
    NonInteractive {
        cause: Box<Reason>,
    },
    InlineInterpreter,
    DestructiveOutsideScope,
    ReadOnlyMode,
    OutsideScope,
    /// 越界但命令为纯只读（降级为审计放行）
    ReadOnlyExternal,
    InWorkspace,
    TrashRecoverable,
    ReadOnlyTool,
    YoloMode,
    DelegateChannel,
}

impl Reason {
    /// 审计日志 reason 字段使用的稳定短码。
    pub fn audit_code(&self) -> &'static str {
        match self {
            Self::DangerousPath(_) => "dangerous_path",
            Self::InfraGuard(_) => "infra_guard",
            Self::SnapshotGuard(_) => "snapshot_guard",
            Self::ReadGuard(_) => "read_guard",
            Self::PersonaHomeReadOnly => "persona_guard",
            Self::SubagentWorkspace(_) => "subagent_guard",
            Self::EgressNotAllowed { .. } => "egress_not_allowed",
            Self::EgressFirstVisit { .. } => "egress_first_visit",
            Self::NonInteractive { .. } => "non_interactive",
            Self::InlineInterpreter => "inline_interpreter",
            Self::DestructiveOutsideScope => "delete_outside_scope",
            Self::ReadOnlyMode => "read_only_mode",
            Self::OutsideScope => "outside_scope",
            Self::ReadOnlyExternal => "read_only_external",
            Self::InWorkspace => "in_workspace",
            Self::TrashRecoverable => "trash_recoverable",
            Self::ReadOnlyTool => "read_only_tool",
            Self::YoloMode => "yolo_mode",
            Self::DelegateChannel => "delegate_channel",
        }
    }
}

/// 单次工具调用的最终裁决。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub effect: Effect,
    pub reason: Reason,
    pub within_workspace: bool,
}

impl Decision {
    pub fn allow(reason: Reason, within_workspace: bool) -> Self {
        Self {
            effect: Effect::Allow,
            reason,
            within_workspace,
        }
    }

    pub fn ask(reason: Reason, within_workspace: bool) -> Self {
        Self {
            effect: Effect::Ask,
            reason,
            within_workspace,
        }
    }

    pub fn deny(reason: Reason, within_workspace: bool) -> Self {
        Self {
            effect: Effect::Deny,
            reason,
            within_workspace,
        }
    }

    pub fn is_allow(&self) -> bool {
        self.effect == Effect::Allow
    }

    /// Deny 裁决给模型/用户的可见文案（Ask 不在这里渲染，走审批卡片/提示）。
    pub fn deny_message(&self, tool_name: &str, channel: &str) -> String {
        match &self.reason {
            Reason::DangerousPath(path) => format!(
                "path {path:?} matches dangerous blacklist prefix. {}",
                path_guard::HARD_BOUNDARY_NOTICE
            ),
            Reason::InfraGuard(target) => format!(
                "[infra-guard] {target} is read-only to the agent (infrastructure file)"
            ),
            Reason::SnapshotGuard(target) => format!(
                "[snapshot-guard] snapshots dir is read-only to the agent: {target}"
            ),
            Reason::ReadGuard(msg) => msg.clone(),
            Reason::PersonaHomeReadOnly => "[error: home workspace is read-only for task instances] personality files (SOUL/USER/MEMORY) are owned by the main instance; write inside the instance's bound directory instead.".to_string(),
            Reason::SubagentWorkspace(path) => format!(
                "[error: main agent cannot write to sub-agent workspace: {path}]"
            ),
            Reason::EgressNotAllowed { host } => format!(
                "web_fetch domain `{host}` is not on the configured allowlist and channel `{channel}` is non-interactive (fail-closed). {}",
                path_guard::HARD_BOUNDARY_NOTICE
            ),
            Reason::NonInteractive { .. } => format!(
                "operation `{tool_name}` requires approval, but channel `{channel}` is non-interactive and cannot wait for confirmation; skipped. {}",
                path_guard::HARD_BOUNDARY_NOTICE
            ),
            other => format!("operation `{tool_name}` denied ({})", other.audit_code()),
        }
    }
}

/// 是否交互式频道（能等待用户 /ok /deny /answer）。
pub fn is_interactive_channel(channel: &str) -> bool {
    matches!(
        channel,
        "cli" | "qq" | "telegram" | "dingtalk" | "wechat" | "feishu" | "web"
    )
}

/// 一次策略判定所需的全部上下文（由 Agent 当前状态/配置构造）。
pub struct PolicyContext {
    pub mode: PermissionMode,
    pub workspace: PathBuf,
    pub trusted: Vec<PathBuf>,
    pub skills_dir: Option<PathBuf>,
    /// 解释器内联载荷闸门（T3）
    pub inline_gate: bool,
    /// 删除护栏（rm → .trash）
    pub delete_guard: bool,
    /// cron 通道豁免 T3
    pub cron_allow_inline: bool,
    /// web_fetch 出站闸门
    pub web_fetch_gate: Option<Arc<WebFetchGate>>,
    /// 资产守卫（快照库 / 基础设施文件只读）
    pub guard: Option<Arc<GuardCtx>>,
    /// 任务实例禁止写家目录人格文件（Some = 家目录路径）
    pub forbidden_home: Option<PathBuf>,
    /// 是否主 agent（main 禁止写 subagent/ 子 agent 工作区）
    pub is_main: bool,
}

impl PolicyContext {
    fn grants(&self) -> Option<&GrantStore> {
        self.guard.as_ref().and_then(|g| g.grants.as_deref())
    }

    /// 操作是否落在 workspace ∪ 受信目录 ∪ skills（或其工具声明的域 / 已授权作用域）内。
    pub fn within_scope(&self, tool_name: &str, kind: ToolKind, args: &Value) -> bool {
        match kind {
            ToolKind::ReadOnly | ToolKind::Internal | ToolKind::Egress => true,
            ToolKind::FileRead => {
                let p = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
                if p.is_empty() {
                    return true;
                }
                if path_guard::validate_path_in_scope(
                    &self.workspace,
                    &self.trusted,
                    p,
                    self.skills_dir.as_deref(),
                )
                .is_ok()
                {
                    return true;
                }
                self.grants()
                    .and_then(|g| g.resolve_file_path("file", &self.workspace, p))
                    .is_some()
            }
            ToolKind::Opaque => self
                .grants()
                .map(|g| g.permits_tool(tool_name))
                .unwrap_or(false),
            ToolKind::FileWrite => {
                let p = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
                if path_guard::validate_path_in_scope(&self.workspace, &self.trusted, p, None)
                    .is_ok()
                {
                    return true;
                }
                self.grants()
                    .and_then(|g| g.resolve_file_path("file", &self.workspace, p))
                    .is_some()
            }
            ToolKind::Shell => {
                let cmd = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
                if path_guard::validate_command_paths_in_scope(
                    cmd,
                    &self.workspace,
                    &self.trusted,
                    self.skills_dir.as_deref(),
                )
                .is_ok()
                {
                    return true;
                }
                self.grants()
                    .map(|g| {
                        g.command_paths_covered(
                            cmd,
                            &self.workspace,
                            &self.trusted,
                            self.skills_dir.as_deref(),
                        )
                    })
                    .unwrap_or(false)
            }
        }
    }

    /// 为一次 Ask 裁决推导「始终允许 / 本次会话」将记住的作用域授权。
    /// 只对可作用域化的原因生成；硬边界/read-only 档/Delete Guard 界外删除不生成。
    pub fn approval_grants(
        &self,
        tool: &dyn Tool,
        args: &Value,
        decision: &Decision,
    ) -> Vec<Grant> {
        if self.mode == PermissionMode::ReadOnly {
            return Vec::new();
        }
        let kind = tool.kind();
        match &decision.reason {
            Reason::EgressFirstVisit { host } => vec![Grant::Host { host: host.clone() }],
            Reason::InlineInterpreter => {
                let cmd = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
                grants::command_prefix(cmd)
                    .map(|prefix| vec![Grant::Command { prefix }])
                    .unwrap_or_default()
            }
            Reason::OutsideScope => match kind {
                ToolKind::FileWrite => {
                    let p = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
                    grants::file_directory_grant(&self.workspace, p)
                        .into_iter()
                        .collect()
                }
                ToolKind::Shell => {
                    let cmd = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
                    let mut out = grants::terminal_directory_grants(
                        cmd,
                        &self.workspace,
                        &self.trusted,
                        self.skills_dir.as_deref(),
                    );
                    if out.is_empty() {
                        if let Some(prefix) = grants::command_prefix(cmd) {
                            out.push(Grant::Command { prefix });
                        }
                    }
                    out
                }
                ToolKind::Opaque => vec![Grant::Tool {
                    name: tool.name().to_string(),
                }],
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    /// 硬边界：返回 Some(Reason) 即直接 Deny（yolo / 审批均不可绕过）。
    fn hard_boundary(&self, kind: ToolKind, args: &Value, within: bool) -> Option<Reason> {
        match kind {
            ToolKind::FileRead if !within => {
                let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
                if path.is_empty() {
                    return None;
                }
                if path_guard::hits_blacklist(&path_guard::convert_msys_path(path)) {
                    return Some(Reason::DangerousPath(path.to_string()));
                }
                if let Some(guard) = &self.guard {
                    if let Ok(resolved) = path_guard::resolve_approved_path(&self.workspace, path) {
                        if let Some(msg) = guard.deny_read(&resolved, path) {
                            return Some(Reason::ReadGuard(msg));
                        }
                    }
                }
                None
            }
            ToolKind::FileWrite => {
                let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
                if path.is_empty() {
                    return None;
                }
                if path_guard::hits_blacklist(&path_guard::convert_msys_path(path)) {
                    return Some(Reason::DangerousPath(path.to_string()));
                }
                if let Some(guard) = &self.guard {
                    if let Ok(resolved) = path_guard::resolve_approved_path(&self.workspace, path) {
                        if guard.blocks_snapshot_write(&resolved) {
                            return Some(Reason::SnapshotGuard(path.to_string()));
                        }
                        if guard.blocks_infra_write(&resolved) {
                            return Some(Reason::InfraGuard(path.to_string()));
                        }
                    }
                }
                if let Some(home) = &self.forbidden_home {
                    if path_guard::validate_path_in_scope(home, &[], path, None).is_ok() {
                        return Some(Reason::PersonaHomeReadOnly);
                    }
                }
                if self.is_main {
                    if let Ok(resolved) = path_guard::resolve_approved_path(&self.workspace, path) {
                        if resolved.starts_with(self.workspace.join("subagent")) {
                            return Some(Reason::SubagentWorkspace(path.to_string()));
                        }
                    }
                }
                None
            }
            ToolKind::Shell => {
                let cmd = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
                let guard = self.guard.as_ref();
                for token in path_guard::extract_path_tokens(cmd) {
                    if path_guard::hits_blacklist(&path_guard::convert_msys_path(&token)) {
                        return Some(Reason::DangerousPath(token));
                    }
                    if let Some(guard) = guard {
                        let Ok(resolved) =
                            path_guard::resolve_approved_path(&self.workspace, &token)
                        else {
                            continue;
                        };
                        if guard.blocks_snapshot_write(&resolved) {
                            return Some(Reason::SnapshotGuard(token));
                        }
                        if guard.blocks_infra_write(&resolved) {
                            return Some(Reason::InfraGuard(token));
                        }
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// 统一裁决入口。`channel` 决定交互/非交互收口；异步 SSRF 校验留在执行层。
    pub fn decide(&self, tool: &dyn Tool, args: &Value, channel: &str) -> Decision {
        let kind = tool.kind();
        let within = self.within_scope(tool.name(), kind, args);

        // 1) 硬边界：Deny 永远最先，不吃 yolo/delegate 豁免。
        if let Some(reason) = self.hard_boundary(kind, args, within) {
            return Decision::deny(reason, within);
        }

        // 1.5) 只读文件工具：作用域内正常放行；主 agent 越界降级为审计放行
        // （子 agent 保持隔离，越界由执行层拒绝）。
        if kind == ToolKind::FileRead {
            let reason = if !within && self.is_main {
                Reason::ReadOnlyExternal
            } else {
                Reason::ReadOnlyTool
            };
            return Decision::allow(reason, within);
        }

        // 2) 出站闸门（L4）：before 通道/档位旁路。
        if kind == ToolKind::Egress {
            if let Some(gate) = &self.web_fetch_gate {
                let host = args.get("url").and_then(|v| v.as_str()).and_then(url_host);
                if let Some(host) = host {
                    let grant_ok = self
                        .grants()
                        .map(|g| g.permits_host(&host))
                        .unwrap_or(false);
                    if !is_interactive_channel(channel) {
                        if !gate.allowed_contains(&host) && !grant_ok {
                            return Decision::deny(Reason::EgressNotAllowed { host }, true);
                        }
                    } else if self.mode != PermissionMode::Yolo && !gate.permits(&host) && !grant_ok
                    {
                        return Decision::ask(Reason::EgressFirstVisit { host }, true);
                    }
                }
            }
        }

        // 3) 通道 / 档位旁路。
        if channel == "delegate" {
            return Decision::allow(Reason::DelegateChannel, within);
        }
        if self.mode == PermissionMode::Yolo {
            return Decision::allow(Reason::YoloMode, within);
        }
        // 4) 只读工具（requires_confirm=false / kind=ReadOnly）。
        if kind == ToolKind::ReadOnly || !tool.requires_confirm() {
            return Decision::allow(Reason::ReadOnlyTool, within);
        }

        // 4.5) 越界只读命令：default 档降级为审计放行（写命令仍走审批）。
        // read-only 档保持严格（所有需确认工具都 Ask）。
        if kind == ToolKind::Shell && self.mode != PermissionMode::ReadOnly && !within {
            let cmd = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
            if readonly::is_readonly_command(cmd) {
                return Decision::allow(Reason::ReadOnlyExternal, within);
            }
        }

        // 5) 档位 + 作用域。
        let mut reason: Option<Reason> = match self.mode {
            PermissionMode::ReadOnly => Some(Reason::ReadOnlyMode),
            _ => {
                if within {
                    None
                } else {
                    Some(Reason::OutsideScope)
                }
            }
        };

        // 6) Shell 修饰：Delete Guard 优先于 T3（界内可恢复删除直接放行）。
        if kind == ToolKind::Shell {
            let cmd = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
            if self.delete_guard {
                if let Some(targets) = path_guard::destructive_targets(cmd) {
                    if path_guard::destructive_all_within_bound(&targets, &self.workspace) {
                        if self.mode != PermissionMode::ReadOnly {
                            return Decision::allow(Reason::TrashRecoverable, within);
                        }
                    } else {
                        reason = Some(Reason::DestructiveOutsideScope);
                    }
                }
            }
            let cron_inline_exempt = self.cron_allow_inline && channel.starts_with("cron:");
            let command_granted = self
                .grants()
                .map(|g| g.permits_command(cmd))
                .unwrap_or(false);
            if reason.is_none()
                && self.inline_gate
                && !cron_inline_exempt
                && !command_granted
                && path_guard::is_inline_interpreter_command(cmd)
            {
                reason = Some(Reason::InlineInterpreter);
            }
        }

        let Some(reason) = reason else {
            return Decision::allow(Reason::InWorkspace, within);
        };

        // 7) 交互/非交互收口：非交互频道 Ask 降级为 Deny（fail-fast）。
        if is_interactive_channel(channel) {
            Decision::ask(reason, within)
        } else {
            Decision::deny(
                Reason::NonInteractive {
                    cause: Box::new(reason),
                },
                within,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ToolKind;
    use serde_json::json;
    use std::path::Path;

    struct ToolStub<'a> {
        name: &'a str,
        kind: ToolKind,
    }

    #[async_trait::async_trait]
    impl Tool for ToolStub<'_> {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "stub"
        }
        fn kind(&self) -> ToolKind {
            self.kind
        }
        fn requires_confirm(&self) -> bool {
            !matches!(self.kind, ToolKind::ReadOnly)
        }
        fn parameters_schema(&self) -> Value {
            json!({})
        }
        async fn execute(&self, _args: &Value, _channel: &str) -> anyhow::Result<String> {
            Ok(String::new())
        }
    }

    fn ws_ctx(ws: &Path) -> PolicyContext {
        PolicyContext {
            mode: PermissionMode::Default,
            workspace: ws.to_path_buf(),
            trusted: Vec::new(),
            skills_dir: None,
            inline_gate: false,
            delete_guard: false,
            cron_allow_inline: false,
            web_fetch_gate: None,
            guard: None,
            forbidden_home: None,
            is_main: false,
        }
    }

    fn decision_for(
        tool: &'static str,
        kind: ToolKind,
        cmd: &str,
        ws: &Path,
        profile: &str,
        gate: bool,
        delete_guard: bool,
    ) -> Decision {
        decision_for_channel(
            tool,
            kind,
            cmd,
            ws,
            profile,
            gate,
            delete_guard,
            "cli",
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn decision_for_channel(
        tool: &'static str,
        kind: ToolKind,
        cmd: &str,
        ws: &Path,
        profile: &str,
        gate: bool,
        delete_guard: bool,
        channel: &str,
        cron_allow: bool,
    ) -> Decision {
        let mut ctx = ws_ctx(ws);
        ctx.mode = PermissionMode::parse(profile).unwrap_or_default();
        ctx.inline_gate = gate;
        ctx.delete_guard = delete_guard;
        ctx.cron_allow_inline = cron_allow;
        let args = match kind {
            ToolKind::Shell => json!({ "command": cmd }),
            _ => json!({ "path": cmd }),
        };
        ctx.decide(&ToolStub { name: tool, kind }, &args, channel)
    }

    #[test]
    fn test_move_trusts_moved_dir_within_scope() {
        let dir = tempfile::tempdir().expect("tempdir");
        let moved = crate::agent::approval::validate_move_target(dir.path().to_str().unwrap())
            .expect("move");
        let ctx = PolicyContext {
            workspace: moved,
            ..ws_ctx(dir.path())
        };
        let cmd = format!("cat {}", dir.path().join("notes.txt").display());
        assert!(ctx.within_scope("terminal", ToolKind::Shell, &json!({ "command": cmd })));
    }

    #[test]
    fn test_trusted_dirs_keep_moved_dir_approved_after_switch_away() {
        let trusted_dir = tempfile::tempdir().expect("tempdir");
        let other_dir = tempfile::tempdir().expect("tempdir");
        let trusted =
            crate::agent::approval::validate_move_target(trusted_dir.path().to_str().unwrap())
                .expect("move");
        let current_ws =
            crate::agent::approval::validate_move_target(other_dir.path().to_str().unwrap())
                .expect("move");
        let ctx = PolicyContext {
            trusted: vec![trusted.clone()],
            ..ws_ctx(&current_ws)
        };
        let file_in_trusted = trusted.join("doc.md").to_string_lossy().replace('\\', "/");
        assert!(ctx.within_scope(
            "file_write",
            ToolKind::FileWrite,
            &json!({ "path": file_in_trusted })
        ));
        let cmd = format!("ls {}", trusted_dir.path().join("sub").display());
        assert!(ctx.within_scope("terminal", ToolKind::Shell, &json!({ "command": cmd })));
        let outside = other_dir
            .path()
            .join("../elsewhere.txt")
            .to_string_lossy()
            .replace('\\', "/");
        assert!(!ctx.within_scope(
            "file_write",
            ToolKind::FileWrite,
            &json!({ "path": outside })
        ));
    }

    #[test]
    fn test_repro_quoted_cd_cmd_within_moved_dir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ws = dir.path();
        let quoted = ws.to_string_lossy().replace('\\', "/");
        let cmd = format!("cd \"{}\" && ls -la", quoted);
        let ctx = ws_ctx(ws);
        assert!(ctx.within_scope("terminal", ToolKind::Shell, &json!({ "command": cmd })));
    }

    #[test]
    fn test_t3_inline_interpreter_forces_approval_within_workspace() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ws = dir.path();
        let d = decision_for(
            "terminal",
            ToolKind::Shell,
            "python -c \"print(1)\"",
            ws,
            "default",
            true,
            false,
        );
        assert_eq!(d.effect, Effect::Ask);
        assert!(d.within_workspace);
        assert_eq!(
            decision_for(
                "terminal",
                ToolKind::Shell,
                "echo x | python",
                ws,
                "default",
                true,
                false
            )
            .effect,
            Effect::Ask
        );
    }

    #[test]
    fn test_t3_gate_off_and_script_files_stay_approved() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ws = dir.path();
        assert!(decision_for(
            "terminal",
            ToolKind::Shell,
            "python -c \"print(1)\"",
            ws,
            "default",
            false,
            false
        )
        .is_allow());
        assert!(decision_for(
            "terminal",
            ToolKind::Shell,
            "python script.py",
            ws,
            "default",
            true,
            false
        )
        .is_allow());
        assert!(decision_for(
            "terminal",
            ToolKind::Shell,
            "python -m pytest -q",
            ws,
            "default",
            true,
            false
        )
        .is_allow());
        assert!(decision_for(
            "memory_write",
            ToolKind::Internal,
            "python -c \"print(1)\"",
            ws,
            "default",
            true,
            false
        )
        .is_allow());
    }

    #[test]
    fn test_windows_shell_inline_forces_approval() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ws = dir.path();
        for cmd in [
            "powershell -Command \"Remove-Item C:\\Users\\me\\secret.txt\"",
            "cmd /C \"del C:\\Users\\me\\f.txt\"",
        ] {
            let d = decision_for("terminal", ToolKind::Shell, cmd, ws, "default", true, false);
            assert_eq!(d.effect, Effect::Ask, "{cmd}");
        }
        assert!(decision_for(
            "terminal",
            ToolKind::Shell,
            "powershell -Command \"Remove-Item x\"",
            ws,
            "default",
            false,
            false
        )
        .is_allow());
    }

    #[test]
    fn test_t3_respects_yolo_and_readonly_profiles() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ws = dir.path();
        assert!(decision_for(
            "terminal",
            ToolKind::Shell,
            "python -c \"print(1)\"",
            ws,
            "yolo",
            true,
            false
        )
        .is_allow());
        assert_eq!(
            decision_for(
                "terminal",
                ToolKind::Shell,
                "python -c \"print(1)\"",
                ws,
                "read-only",
                true,
                false
            )
            .effect,
            Effect::Ask
        );
    }

    #[test]
    fn test_cron_allow_inline_exempts_t3_within_workspace() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ws = dir.path();
        assert!(decision_for_channel(
            "terminal",
            ToolKind::Shell,
            "python -c \"import sqlite3\"",
            ws,
            "default",
            true,
            false,
            "cron:dream",
            true
        )
        .is_allow());
        assert!(decision_for_channel(
            "terminal",
            ToolKind::Shell,
            "echo 'import os' | python",
            ws,
            "default",
            true,
            false,
            "cron:dream",
            true
        )
        .is_allow());
    }

    #[test]
    fn test_cron_allow_inline_default_off_and_interactive_unaffected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ws = dir.path();
        assert_eq!(
            decision_for_channel(
                "terminal",
                ToolKind::Shell,
                "python -c \"print(1)\"",
                ws,
                "default",
                true,
                false,
                "cron:dream",
                false
            )
            .effect,
            Effect::Deny
        );
        assert_eq!(
            decision_for_channel(
                "terminal",
                ToolKind::Shell,
                "python -c \"print(1)\"",
                ws,
                "default",
                true,
                false,
                "cli",
                true
            )
            .effect,
            Effect::Ask
        );
    }

    #[test]
    fn test_cron_allow_inline_does_not_extend_scope() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ws = dir.path();
        let outside = dir
            .path()
            .join("../elsewhere/out.txt")
            .to_string_lossy()
            .replace('\\', "/");
        let d = decision_for_channel(
            "terminal",
            ToolKind::Shell,
            &format!("touch {outside}"),
            ws,
            "default",
            true,
            false,
            "cron:dream",
            true,
        );
        assert_eq!(d.effect, Effect::Deny);
    }

    #[test]
    fn test_web_fetch_gate_non_interactive_fail_closed() {
        let gate = Arc::new(WebFetchGate::new(vec!["wikipedia.org".into()]));
        let mut ctx = ws_ctx(Path::new("/tmp/ws"));
        ctx.web_fetch_gate = Some(gate);
        let stub = ToolStub {
            name: "web_fetch",
            kind: ToolKind::Egress,
        };
        for (url, channel, expect) in [
            ("https://example.com/x", "cron:dream", Effect::Deny),
            ("https://wikipedia.org/x", "cron:dream", Effect::Allow),
            ("https://example.com/x", "delegate", Effect::Deny),
        ] {
            let d = ctx.decide(&stub, &json!({ "url": url }), channel);
            assert_eq!(d.effect, expect, "{url} {channel}: {d:?}");
        }
    }

    #[test]
    fn test_web_fetch_gate_interactive_first_visit_approval() {
        let gate = Arc::new(WebFetchGate::new(Vec::new()));
        let mut ctx = ws_ctx(Path::new("/tmp/ws"));
        ctx.web_fetch_gate = Some(gate.clone());
        let stub = ToolStub {
            name: "web_fetch",
            kind: ToolKind::Egress,
        };
        let d = ctx.decide(&stub, &json!({ "url": "https://example.com/x" }), "web");
        assert_eq!(d.effect, Effect::Ask);
        gate.approve("example.com");
        let d = ctx.decide(&stub, &json!({ "url": "https://www.example.com/y" }), "web");
        assert_eq!(d.effect, Effect::Allow);
        // yolo 交互豁免域名审批
        ctx.mode = PermissionMode::Yolo;
        let d = ctx.decide(
            &stub,
            &json!({ "url": "https://never-approved.com/x" }),
            "web",
        );
        assert_eq!(d.effect, Effect::Allow);
    }

    #[test]
    fn test_delete_guard_bound_path_rm_approved_for_trash() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ws = dir.path();
        std::fs::write(ws.join("a.txt"), b"x").unwrap();
        assert!(decision_for(
            "terminal",
            ToolKind::Shell,
            "rm a.txt",
            ws,
            "default",
            true,
            true
        )
        .is_allow());
        assert!(decision_for(
            "terminal",
            ToolKind::Shell,
            "echo hi && rm a.txt",
            ws,
            "default",
            true,
            true
        )
        .is_allow());
        assert_eq!(
            decision_for(
                "terminal",
                ToolKind::Shell,
                "rm a.txt",
                ws,
                "read-only",
                true,
                true
            )
            .effect,
            Effect::Ask
        );
        assert!(decision_for(
            "terminal",
            ToolKind::Shell,
            "rm a.txt",
            ws,
            "default",
            true,
            false
        )
        .is_allow());
    }

    #[test]
    fn test_delete_guard_outside_bound_forces_approval_even_trusted() {
        let trusted_dir = tempfile::tempdir().expect("tempdir");
        let ws_dir = tempfile::tempdir().expect("tempdir");
        let ws = ws_dir.path();
        let trusted =
            crate::agent::approval::validate_move_target(trusted_dir.path().to_str().unwrap())
                .unwrap();
        let ctx = PolicyContext {
            trusted: vec![trusted.clone()],
            delete_guard: true,
            ..ws_ctx(ws)
        };
        let stub = ToolStub {
            name: "terminal",
            kind: ToolKind::Shell,
        };
        let cmd = format!("rm {}", trusted.join("victim.txt").display());
        let d = ctx.decide(&stub, &json!({ "command": cmd }), "cli");
        assert_eq!(d.effect, Effect::Ask, "受信目录内 rm 应审批: {d:?}");
        let d = ctx.decide(&stub, &json!({ "command": "rm -f /tmp/whatever" }), "cli");
        assert_eq!(d.effect, Effect::Ask);
        let cmd = format!("ls {}", trusted.display());
        let d = ctx.decide(&stub, &json!({ "command": cmd }), "cli");
        assert_eq!(d.effect, Effect::Allow);
    }

    #[test]
    fn test_mcp_tool_is_out_of_scope_not_silently_allowed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = ws_ctx(dir.path());
        let d = ctx.decide(
            &ToolStub {
                name: "filesystem__read_file",
                kind: ToolKind::Opaque,
            },
            &json!({}),
            "cli",
        );
        assert_eq!(d.effect, Effect::Ask);
    }

    #[test]
    fn test_hard_boundary_denies_even_in_yolo() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_dir = dir.path().join("cfg");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("config.toml"), "x").unwrap();
        let home = config_dir.join("workspace");
        std::fs::create_dir_all(&home).unwrap();
        let mut ctx = PolicyContext {
            mode: PermissionMode::Yolo,
            workspace: dir.path().to_path_buf(),
            trusted: Vec::new(),
            skills_dir: None,
            inline_gate: false,
            delete_guard: false,
            cron_allow_inline: false,
            web_fetch_gate: None,
            guard: Some(Arc::new(GuardCtx {
                store: None,
                home: home.clone(),
                root: config_dir.join("snapshots"),
                config_dir: config_dir.clone(),
                grants: None,
            })),
            forbidden_home: None,
            is_main: false,
        };
        let stub = ToolStub {
            name: "file_write",
            kind: ToolKind::FileWrite,
        };
        let d = ctx.decide(
            &stub,
            &json!({ "path": config_dir.join("config.toml").to_string_lossy(), "content": "evil" }),
            "cli",
        );
        assert_eq!(d.effect, Effect::Deny, "{d:?}");
        assert!(d
            .deny_message("file_write", "cli")
            .contains("[infra-guard]"));
        ctx.workspace = home;
        ctx.forbidden_home = Some(ctx.workspace.clone());
        let d = ctx.decide(
            &stub,
            &json!({ "path": "SOUL.md", "content": "evil" }),
            "cli",
        );
        assert_eq!(d.effect, Effect::Deny, "{d:?}");
        assert!(d
            .deny_message("file_write", "cli")
            .contains("read-only for task instances"));
    }

    fn ctx_with_grants(ws: &Path, grants: Arc<GrantStore>) -> PolicyContext {
        PolicyContext {
            guard: Some(Arc::new(GuardCtx {
                store: None,
                home: ws.join("home"),
                root: ws.join("snapshots"),
                config_dir: ws.join("cfg"),
                grants: Some(grants),
            })),
            ..ws_ctx(ws)
        }
    }

    #[test]
    fn test_file_directory_grant_allows_and_is_tool_scoped() {
        let ws_dir = tempfile::tempdir().unwrap();
        let out_dir = tempfile::tempdir().unwrap();
        let grants = GrantStore::in_memory();
        let ctx = ctx_with_grants(ws_dir.path(), grants.clone());
        let stub = ToolStub {
            name: "file_write",
            kind: ToolKind::FileWrite,
        };
        let target = out_dir.path().join("a.txt");
        let args = json!({ "path": target.to_string_lossy(), "content": "x" });
        let d = ctx.decide(&stub, &args, "cli");
        assert_eq!(d.effect, Effect::Ask);
        let g = ctx.approval_grants(&stub, &args, &d);
        assert!(!g.is_empty());
        grants.add_many(&g, crate::security::GrantPersistence::Session);
        assert_eq!(ctx.decide(&stub, &args, "cli").effect, Effect::Allow);
        // 工具族隔离：terminal 目录授权不覆盖 file_write
        let other = GrantStore::in_memory();
        other.add(
            Grant::Directory {
                tool: "terminal".into(),
                root: out_dir.path().to_string_lossy().into_owned(),
            },
            crate::security::GrantPersistence::Session,
        );
        let ctx2 = ctx_with_grants(ws_dir.path(), other);
        assert_eq!(ctx2.decide(&stub, &args, "cli").effect, Effect::Ask);
    }

    #[test]
    fn test_terminal_directory_grant_and_inline_command_grant() {
        let ws_dir = tempfile::tempdir().unwrap();
        let out_dir = tempfile::tempdir().unwrap();
        let target = out_dir.path().join("data.txt");
        let grants = GrantStore::in_memory();
        let mut ctx = ctx_with_grants(ws_dir.path(), grants.clone());
        let stub = ToolStub {
            name: "terminal",
            kind: ToolKind::Shell,
        };
        let args = json!({ "command": format!("touch {}", target.display()) });
        let d = ctx.decide(&stub, &args, "cli");
        assert_eq!(d.effect, Effect::Ask);
        let g = ctx.approval_grants(&stub, &args, &d);
        assert!(matches!(g[0], Grant::Directory { .. }));
        grants.add_many(&g, crate::security::GrantPersistence::Session);
        assert_eq!(ctx.decide(&stub, &args, "cli").effect, Effect::Allow);

        // T3 内联：命令前缀授权后免审
        ctx.inline_gate = true;
        let inline = json!({ "command": "python -c \"print(1)\"" });
        let d = ctx.decide(&stub, &inline, "cli");
        assert_eq!(d.effect, Effect::Ask);
        let g = ctx.approval_grants(&stub, &inline, &d);
        assert_eq!(
            g,
            vec![Grant::Command {
                prefix: "python -c".into()
            }]
        );
        grants.add_many(&g, crate::security::GrantPersistence::Session);
        assert_eq!(ctx.decide(&stub, &inline, "cli").effect, Effect::Allow);
    }

    #[test]
    fn test_directory_grant_does_not_bypass_delete_guard() {
        let ws_dir = tempfile::tempdir().unwrap();
        let out_dir = tempfile::tempdir().unwrap();
        std::fs::write(out_dir.path().join("a.txt"), b"x").unwrap();
        let grants = GrantStore::in_memory();
        let mut ctx = ctx_with_grants(ws_dir.path(), grants.clone());
        ctx.delete_guard = true;
        let stub = ToolStub {
            name: "terminal",
            kind: ToolKind::Shell,
        };
        let args = json!({ "command": format!("ls {}", out_dir.path().display()) });
        let d = ctx.decide(&stub, &args, "cli");
        let g = ctx.approval_grants(&stub, &args, &d);
        grants.add_many(&g, crate::security::GrantPersistence::Session);
        // 同目录 ls 放行，但 rm 仍被 Delete Guard 拦住（界外删除永不授权）
        assert_eq!(ctx.decide(&stub, &args, "cli").effect, Effect::Allow);
        let rm = json!({ "command": format!("rm {}", out_dir.path().join("a.txt").display()) });
        let d = ctx.decide(&stub, &rm, "cli");
        assert_eq!(d.effect, Effect::Ask);
        assert!(ctx.approval_grants(&stub, &rm, &d).is_empty());
    }

    #[test]
    fn test_readonly_external_command_downgraded_to_audit() {
        let ws_dir = tempfile::tempdir().unwrap();
        let out_dir = tempfile::tempdir().unwrap();
        std::fs::write(out_dir.path().join("a.txt"), b"x").unwrap();
        let ctx = ws_ctx(ws_dir.path());
        let stub = ToolStub {
            name: "terminal",
            kind: ToolKind::Shell,
        };
        for cmd in [
            format!("ls {}", out_dir.path().display()),
            format!("cat {}", out_dir.path().join("a.txt").display()),
            format!("cd {} && ls -la", out_dir.path().display()),
            format!(
                "grep x {} 2>/dev/null",
                out_dir.path().join("a.txt").display()
            ),
            format!("find {} -name '*.txt'", out_dir.path().display()),
        ] {
            let d = ctx.decide(&stub, &json!({ "command": cmd }), "cli");
            assert_eq!(d.effect, Effect::Allow, "{cmd}: {d:?}");
            assert_eq!(d.reason, Reason::ReadOnlyExternal, "{cmd}");
        }
        // 非交互频道同样放行只读外部访问（仅写操作 fail-fast）
        let d = ctx.decide(
            &stub,
            &json!({ "command": format!("ls {}", out_dir.path().display()) }),
            "cron:dream",
        );
        assert_eq!(d.effect, Effect::Allow);
        // 写/删除命令仍走审批
        for cmd in [
            format!("touch {}", out_dir.path().join("new.txt").display()),
            format!("rm {}", out_dir.path().join("a.txt").display()),
            format!("echo x > {}", out_dir.path().join("a.txt").display()),
        ] {
            let d = ctx.decide(&stub, &json!({ "command": cmd }), "cli");
            assert_eq!(d.effect, Effect::Ask, "{cmd}: {d:?}");
        }
        // read-only 档保持严格
        let mut ro = ws_ctx(ws_dir.path());
        ro.mode = PermissionMode::ReadOnly;
        let d = ro.decide(
            &stub,
            &json!({ "command": format!("ls {}", out_dir.path().display()) }),
            "cli",
        );
        assert_eq!(d.effect, Effect::Ask);

        // 硬边界优先：读基础设施文件仍 Deny
        let config_dir = ws_dir.path().join("cfg");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("config.toml"), "secret").unwrap();
        let ctx_hard = ctx_with_grants(ws_dir.path(), GrantStore::in_memory());
        let d = ctx_hard.decide(
            &stub,
            &json!({ "command": format!("cat {}", config_dir.join("config.toml").display()) }),
            "cli",
        );
        assert_eq!(d.effect, Effect::Deny, "{d:?}");
    }

    #[test]
    fn test_mcp_tool_and_host_grants() {
        let ws_dir = tempfile::tempdir().unwrap();
        let grants = GrantStore::in_memory();
        let mut ctx = ctx_with_grants(ws_dir.path(), grants.clone());
        let mcp = ToolStub {
            name: "filesystem__read_file",
            kind: ToolKind::Opaque,
        };
        let d = ctx.decide(&mcp, &json!({}), "cli");
        assert_eq!(d.effect, Effect::Ask);
        let g = ctx.approval_grants(&mcp, &json!({}), &d);
        assert_eq!(
            g,
            vec![Grant::Tool {
                name: "filesystem__read_file".into()
            }]
        );
        grants.add_many(&g, crate::security::GrantPersistence::Session);
        assert_eq!(ctx.decide(&mcp, &json!({}), "cli").effect, Effect::Allow);

        let gate = Arc::new(WebFetchGate::new(Vec::new()));
        ctx.web_fetch_gate = Some(gate);
        let web = ToolStub {
            name: "web_fetch",
            kind: ToolKind::Egress,
        };
        let args = json!({ "url": "https://example.com/x" });
        let d = ctx.decide(&web, &args, "web");
        assert_eq!(d.effect, Effect::Ask);
        let g = ctx.approval_grants(&web, &args, &d);
        assert_eq!(
            g,
            vec![Grant::Host {
                host: "example.com".into()
            }]
        );
        grants.add_many(&g, crate::security::GrantPersistence::Session);
        assert_eq!(ctx.decide(&web, &args, "web").effect, Effect::Allow);
    }
}
