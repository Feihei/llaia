//! L1/L3 资产守卫上下文：快照库只读 + 基础设施只读 + 人格主权锚点。
//!
//! 从 `snapshot.rs` 收拢到这里——快照存储是机制（L1），守卫判定属于安全策略（L3）。
//! 全 agent 注入（堵 delegate 拿子 agent 工具写主家基础设施的口）；`store` 仅
//! main 且 `snapshot_enabled` 时 Some——快照挂钩与快照库守卫随之启停，
//! infra 只读守卫不受总开关影响。

use std::path::{Path, PathBuf};
use std::sync::Arc;

/// 工具侧资产守卫上下文（ADR-0033 L1 快照 + L3 基础设施只读）。
/// 由 build_single_agent 构造，注入 FileWrite / FileEdit / MemoryWrite / Terminal
/// 与 `Agent.asset_guard`（slash 命令、PolicyContext 复用同一 Arc）。
#[derive(Clone)]
pub struct GuardCtx {
    /// A0/A2 快照存储（main 专属；None = 快照关闭，快照守卫一并失活）
    pub store: Option<Arc<crate::snapshot::SnapshotStore>>,
    /// 主 agent 家目录（固定）：A0 判定基准 + sessions.db 守卫锚点。
    /// 全 agent 统一指 main 家（子 agent 的 ctx 也守主家基础设施）。
    pub home: PathBuf,
    /// 快照库根，写入目标命中即拒（`[snapshot-guard]`）
    pub root: PathBuf,
    /// 配置根目录：基础设施文件（config.toml/.env/mcp.toml/trusted_dirs.json）锚点
    pub config_dir: PathBuf,
    /// 作用域持久授权（会话 + 持久两层）：策略层与 file/terminal/web_fetch 执行层共用
    pub grants: Option<Arc<crate::security::grants::GrantStore>>,
}

impl GuardCtx {
    /// 目标落在家目录 A0 人格文件（SOUL.md / USER.md / MEMORY.md，含实例与子
    /// agent 的 MEMORY）上时返回快照 key（相对家目录的 `/` 分隔路径）。
    pub fn persona_write_target(&self, resolved: &Path) -> Option<String> {
        let rel = resolved.strip_prefix(&self.home).ok()?;
        let name = rel.file_name()?.to_str()?;
        if !matches!(name, "SOUL.md" | "USER.md" | "MEMORY.md") {
            return None;
        }
        Some(rel.to_string_lossy().replace('\\', "/"))
    }

    /// 快照库只读守卫：目标（审批解析或范围校验后的规范化路径）命中快照库根。
    /// 快照总开关关闭（store = None）时不启用——没有要保护的东西。
    pub fn blocks_snapshot_write(&self, resolved: &Path) -> bool {
        self.store.is_some() && resolved.starts_with(&self.root)
    }

    /// 基础设施文件只读守卫（L3/A1+A2）：A1 凭据文件与 A2 会话库对 agent 只读，
    /// execute 与 execute_approved 同拒（判据 2：A1 直接拒不给人审被哄骗的机会）。
    pub fn blocks_infra_write(&self, resolved: &Path) -> bool {
        crate::path_guard::infra_readonly_target(resolved, &self.config_dir, &self.home)
    }

    /// 统一的写入目标硬边界判定：返回对用户/模型可见的拒绝文案。
    /// 政策层与执行层共用同一口径（避免两处判据漂移）。
    pub fn deny_write(&self, resolved: &Path, display: &str) -> Option<String> {
        if self.blocks_snapshot_write(resolved) {
            return Some(format!(
                "[snapshot-guard] snapshots dir is read-only to the agent: {display}"
            ));
        }
        if self.blocks_infra_write(resolved) {
            return Some(format!(
                "[infra-guard] {display} is read-only to the agent (infrastructure file)"
            ));
        }
        None
    }

    /// 只读外部访问的资产守卫：受保护文件/目录不允许被读（防止只读降级
    /// 绕过 A0/A1/A2 的读入侧收缩）。
    pub fn deny_read(&self, resolved: &Path, display: &str) -> Option<String> {
        // 文件系统根（递归读会遍历一切）
        if resolved.parent().is_none() {
            return Some(format!(
                "[infra-guard] {display} is not readable to the agent (filesystem root)"
            ));
        }
        if self.blocks_snapshot_write(resolved) {
            return Some(format!(
                "[snapshot-guard] snapshots dir is not readable to the agent: {display}"
            ));
        }
        if self.blocks_infra_write(resolved) {
            return Some(format!(
                "[infra-guard] {display} is not readable to the agent (infrastructure file)"
            ));
        }
        if self.persona_write_target(resolved).is_some() {
            return Some(format!(
                "[persona-guard] {display} is not readable to the agent (persona file)"
            ));
        }
        // 受保护目录本身（递归 grep/list 会暴露内部受保护文件）；子目录（如 career/）仍可读
        let protected_dirs = [
            self.config_dir.as_path(),
            self.home.as_path(),
            self.root.as_path(),
            &self.home.join("uploads"),
            &self.home.join("instances"),
        ];
        if protected_dirs.contains(&resolved) {
            return Some(format!(
                "[infra-guard] {display} is not readable to the agent (protected directory)"
            ));
        }
        // glob 直接展开受保护目录（如 `~/.llaia/*`）同样拦截
        let has_glob = display.contains('*') || display.contains('?') || display.contains('[');
        if has_glob {
            if let Some(parent) = resolved.parent() {
                if protected_dirs.contains(&parent) {
                    return Some(format!(
                        "[infra-guard] {display} is not readable to the agent (protected directory glob)"
                    ));
                }
            }
        }
        None
    }

    /// A0 写前留底：目标是家目录人格文件时快照旧内容。失败仅 log warn
    /// 不阻断主操作（快照与目标同盘，快照失败时写入大概率也失败）。
    pub async fn snapshot_target(&self, resolved: &Path, reason: &str) {
        let Some(store) = &self.store else { return };
        if let Some(key) = self.persona_write_target(resolved) {
            if let Err(e) = store.snapshot_file(resolved, &key, reason).await {
                tracing::warn!(error = %format!("{:#}", e), key, reason, "pre-write snapshot failed");
            }
        }
    }
}

/// 主 agent 家目录（`config_dir/workspace`）：GuardCtx 的 home/sessions.db
/// 锚点与 sweep 根统一从这里取——子 agent 的守卫上下文也锚主家资产。
pub fn main_home(config_dir: &Path) -> PathBuf {
    config_dir.join("workspace")
}
