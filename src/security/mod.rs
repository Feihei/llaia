//! 统一安全策略层。
//!
//! 子系统分工（对应主流 agent 安全模型的分层）：
//! - [`policy`]：**策略决策点**——`PolicyContext::decide` 是全部工具调用的唯一裁决入口，
//!   输出 Allow / Ask / Deny 与结构化原因（硬边界 > 出站 > 模式/作用域 > 频道收口）；
//! - [`guard`]：**资产守卫（L1/L3）**——保护 A0 人格文件 / A1 凭据 / A2 隐私历史与
//!   快照库；执行层与策略层共用同一守卫上下文；
//! - [`egress`]：**出站护栏（L4）**——SSRF 常开 + web_fetch 域名闸门；
//! - [`crate::path_guard`]：**底层启发式（L5）**——路径提取、黑名单、内联解释器识别、
//!   删除目标解析；只作为策略输入与审计线索，不再自行承担审批决策。
//!
//! 审批传输（pending 注册、`/ok` `/deny` 解析、提示渲染）留在
//! [`crate::agent::approval`]，不参与策略判定。

pub mod egress;
pub mod grants;
pub mod guard;
pub mod policy;
pub mod readonly;

pub use egress::{ssrf_check, url_host, WebFetchGate};
pub use grants::{describe_grants, Grant, GrantPersistence, GrantStore};
pub use guard::{main_home, GuardCtx};
pub use policy::{is_interactive_channel, Decision, Effect, PermissionMode, PolicyContext, Reason};
