//! 作用域持久授权（scoped grants）。
//!
//! 审批不再只是一次性 `/ok`：用户可以选择 **本次会话**（内存，进程/reload 结束即失效）
//! 或 **始终允许**（持久化到 `<config_dir>/grants.json`）。授权按资源作用域记忆：
//! - `Directory`：某工具族在目录前缀内免审（`file` = file_write/file_edit；`terminal` = 命令中的路径）；
//! - `Command`：terminal 命令前缀（主要覆盖 T3 内联解释器等形态）；
//! - `Host`：web_fetch 域名（含子域；与旧 `web_domains.json` 迁移合并）；
//! - `Tool`：不透明工具（MCP 等）按完整工具名免审。
//!
//! 硬边界（基础设施/快照/人格/subagent/危险路径/SSRF）不在此列，授权永远不能覆盖。

use crate::path_guard;
use crate::security::egress::domain_matches;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

/// 单条作用域授权。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Grant {
    /// 工具族在目录前缀内免审（`tool`: `file` / `terminal`）
    Directory { tool: String, root: String },
    /// terminal 命令前缀免审（如 `python -c`）
    Command { prefix: String },
    /// web_fetch 域名免审（精确或子域）
    Host { host: String },
    /// 不透明工具（MCP 等）按完整工具名免审
    Tool { name: String },
}

impl Grant {
    /// 展示给用户的单行描述（审批卡片/提示用）。
    pub fn label(&self) -> String {
        match self {
            Self::Directory { tool, root } => match tool.as_str() {
                "file" => format!("file access in {root}"),
                "terminal" => format!("terminal paths in {root}"),
                other => format!("{other} in {root}"),
            },
            Self::Command { prefix } => format!("terminal command `{prefix} ...`"),
            Self::Host { host } => format!("web_fetch host {host}"),
            Self::Tool { name } => format!("tool {name}"),
        }
    }
}

/// 授权保留范围。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrantPersistence {
    /// 不记忆（只批准这一次）
    Once,
    /// 本次会话（内存）
    Session,
    /// 始终允许（写 grants.json）
    Always,
}

impl GrantPersistence {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "once" => Some(Self::Once),
            "session" => Some(Self::Session),
            "always" => Some(Self::Always),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Session => "session",
            Self::Always => "always",
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct GrantsFile {
    #[serde(default)]
    grants: Vec<Grant>,
}

/// 会话 + 持久两层授权存储。`Arc` 共享给策略层与执行层（经 `GuardCtx`）。
pub struct GrantStore {
    path: PathBuf,
    session: RwLock<Vec<Grant>>,
    persistent: RwLock<Vec<Grant>>,
}

impl GrantStore {
    /// 生产构造：加载 `<config_dir>/grants.json`；同时合并旧 `web_domains.json`
    /// 的已批准域名（一次性迁移，之后由 grants.json 统一承载）。
    pub fn load(config_dir: &Path) -> Arc<Self> {
        let mut persistent: Vec<Grant> = std::fs::read_to_string(config_dir.join("grants.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<GrantsFile>(&t).ok())
            .map(|f| f.grants)
            .unwrap_or_default();
        if let Ok(text) = std::fs::read_to_string(config_dir.join("web_domains.json")) {
            if let Ok(hosts) = serde_json::from_str::<Vec<String>>(&text) {
                for host in hosts {
                    let g = Grant::Host { host };
                    if !persistent.contains(&g) {
                        persistent.push(g);
                    }
                }
            }
        }
        Arc::new(Self {
            path: config_dir.join("grants.json"),
            session: RwLock::new(Vec::new()),
            persistent: RwLock::new(persistent),
        })
    }

    /// 测试用：纯内存、不落盘。
    pub fn in_memory() -> Arc<Self> {
        Arc::new(Self {
            path: PathBuf::new(),
            session: RwLock::new(Vec::new()),
            persistent: RwLock::new(Vec::new()),
        })
    }

    fn all(&self) -> Vec<Grant> {
        let mut out = self.session.read().map(|g| g.clone()).unwrap_or_default();
        if let Ok(p) = self.persistent.read() {
            out.extend(p.iter().cloned());
        }
        out
    }

    /// 登记一条授权（去重）；`Always` 时原子写盘（写失败仅 warn，内存仍生效）。
    pub fn add(&self, grant: Grant, persistence: GrantPersistence) {
        match persistence {
            GrantPersistence::Once => (),
            GrantPersistence::Session => {
                if let Ok(mut set) = self.session.write() {
                    if !set.contains(&grant) {
                        set.push(grant);
                    }
                }
            }
            GrantPersistence::Always => {
                let mut changed = false;
                if let Ok(mut set) = self.persistent.write() {
                    if !set.contains(&grant) {
                        set.push(grant);
                        changed = true;
                    }
                    if changed {
                        self.save_locked(&set);
                    }
                }
            }
        }
    }

    pub fn add_many(&self, grants: &[Grant], persistence: GrantPersistence) {
        for g in grants {
            self.add(g.clone(), persistence);
        }
    }

    fn save_locked(&self, grants: &[Grant]) {
        if self.path.as_os_str().is_empty() {
            return;
        }
        let Some(parent) = self.path.parent() else {
            return;
        };
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
        let body = match serde_json::to_string_pretty(&GrantsFile {
            grants: grants.to_vec(),
        }) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(error = %e, "serialize grants failed");
                return;
            }
        };
        let tmp = self.path.with_extension("json.tmp");
        if std::fs::write(&tmp, body + "\n").is_err() || std::fs::rename(&tmp, &self.path).is_err()
        {
            let _ = std::fs::remove_file(&tmp);
            tracing::warn!(path = %self.path.display(), "persist grants failed (session-only)");
        }
    }

    /// 目录授权匹配：`resolved` 须为绝对路径；根目录按 canonical 形态比较。
    pub fn permits_directory(&self, tool: &str, resolved: &Path) -> bool {
        let resolved_str = resolved.to_string_lossy();
        self.all().iter().any(|g| match g {
            Grant::Directory { tool: t, root } if t == tool => {
                let root_p = Path::new(root);
                let root_norm = std::fs::canonicalize(root_p)
                    .map(|p| path_guard::strip_verbatim_prefix(&p))
                    .unwrap_or_else(|_| path_guard::normalize_lexical(root_p));
                path_guard::validate_path(&root_norm, &resolved_str, None).is_ok()
            }
            _ => false,
        })
    }

    pub fn permits_host(&self, host: &str) -> bool {
        self.all()
            .iter()
            .any(|g| matches!(g, Grant::Host { host: h } if domain_matches(host, h)))
    }

    pub fn permits_tool(&self, name: &str) -> bool {
        self.all()
            .iter()
            .any(|g| matches!(g, Grant::Tool { name: n } if n == name))
    }

    /// 命令前缀匹配：首 token 归一化程序名相同；第二段按修饰符/子命令匹配。
    pub fn permits_command(&self, command: &str) -> bool {
        let tokens = normalized_command_tokens(command);
        let Some((prog, rest)) = tokens.split_first() else {
            return false;
        };
        self.all().iter().any(|g| match g {
            Grant::Command { prefix } => command_prefix_matches(prog, rest, prefix),
            _ => false,
        })
    }

    /// 文件工具作用域兜底：路径在已授权目录内时返回解析后的绝对路径。
    pub fn resolve_file_path(
        &self,
        tool_key: &str,
        workspace: &Path,
        path: &str,
    ) -> Option<PathBuf> {
        let resolved = path_guard::resolve_approved_path(workspace, path).ok()?;
        self.permits_directory(tool_key, &resolved)
            .then_some(resolved)
    }

    /// terminal 路径作用域兜底：所有路径 token 要么在基础范围内，要么落在
    /// 已授权的 `terminal` 目录前缀内。
    pub fn command_paths_covered(
        &self,
        command: &str,
        workspace: &Path,
        trusted: &[PathBuf],
        skills_dir: Option<&Path>,
    ) -> bool {
        for token in path_guard::extract_path_tokens(command) {
            if token == "/" {
                continue;
            }
            if path_guard::validate_path_in_scope(workspace, trusted, &token, skills_dir).is_ok() {
                continue;
            }
            let Ok(resolved) = path_guard::resolve_approved_path(workspace, &token) else {
                return false;
            };
            if !self.permits_directory("terminal", &resolved) {
                return false;
            }
        }
        true
    }
}

/// 目录授权根：文件取父目录，目录取自身；canonical 化后返回。
pub fn grant_root_for_path(resolved: &Path) -> PathBuf {
    let root = if resolved.is_dir() {
        resolved.to_path_buf()
    } else {
        resolved
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| resolved.to_path_buf())
    };
    std::fs::canonicalize(&root)
        .map(|p| path_guard::strip_verbatim_prefix(&p))
        .unwrap_or_else(|_| path_guard::normalize_lexical(&root))
}

/// 文件写类工具的目录授权（`file_write` / `file_edit` 共用 `file` 作用域）。
pub fn file_directory_grant(workspace: &Path, path: &str) -> Option<Grant> {
    let resolved = path_guard::resolve_approved_path(workspace, path).ok()?;
    let root = grant_root_for_path(&resolved);
    Some(Grant::Directory {
        tool: "file".into(),
        root: root.to_string_lossy().into_owned(),
    })
}

/// terminal 命令中越界路径的目录授权（每个越界 token 一个目录根）。
pub fn terminal_directory_grants(
    command: &str,
    workspace: &Path,
    trusted: &[PathBuf],
    skills_dir: Option<&Path>,
) -> Vec<Grant> {
    let mut out: Vec<Grant> = Vec::new();
    for token in path_guard::extract_path_tokens(command) {
        if token == "/" {
            continue;
        }
        if path_guard::validate_path_in_scope(workspace, trusted, &token, skills_dir).is_ok() {
            continue;
        }
        let Ok(resolved) = path_guard::resolve_approved_path(workspace, &token) else {
            continue;
        };
        let root = grant_root_for_path(&resolved);
        let g = Grant::Directory {
            tool: "terminal".into(),
            root: root.to_string_lossy().into_owned(),
        };
        if !out.contains(&g) {
            out.push(g);
        }
    }
    out
}

/// 归一化 token 列表（首 token 为小写程序名，去路径前缀与 .exe 后缀；跳过段首 env 赋值）。
fn normalized_command_tokens(command: &str) -> Vec<String> {
    let tokens = path_guard::command_tokens(command);
    let mut idx = 0;
    while idx < tokens.len() && is_env_assignment(&tokens[idx]) {
        idx += 1;
    }
    if idx >= tokens.len() {
        return Vec::new();
    }
    let prog = normalize_prog(&tokens[idx]);
    let mut out = vec![prog];
    out.extend(tokens[idx + 1..].iter().cloned());
    out
}

fn is_env_assignment(token: &str) -> bool {
    match token.split_once('=') {
        Some((k, _)) => {
            !k.is_empty()
                && k.chars()
                    .next()
                    .map(|c| c.is_ascii_alphabetic() || c == '_')
                    .unwrap_or(false)
                && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        None => false,
    }
}

fn normalize_prog(token: &str) -> String {
    let t = token.trim_matches(|c| c == '"' || c == '\'');
    let base = t.rsplit(['\\', '/']).next().unwrap_or(t);
    let lower = base.to_ascii_lowercase();
    for suffix in [".exe", ".cmd", ".bat"] {
        if let Some(stripped) = lower.strip_suffix(suffix) {
            return stripped.to_string();
        }
    }
    lower
}

fn normalize_flag(token: &str) -> String {
    token
        .trim_matches(|c| c == '"' || c == '\'')
        .to_ascii_lowercase()
        .trim_start_matches('/')
        .to_string()
}

/// terminal 命令前缀推导：程序 + 内联标志（如 `python -c`）/ 子命令（如 `git status`）。
pub fn command_prefix(command: &str) -> Option<String> {
    let tokens = normalized_command_tokens(command);
    let (prog, rest) = tokens.split_first()?;
    let mut modifier: Option<String> = None;
    for t in rest {
        let low = t.to_ascii_lowercase();
        let bare = low.trim_matches(|c| c == '"' || c == '\'');
        if path_guard::INLINE_INTERPRETER_FLAGS.contains(&bare)
            || bare == "-"
            || bare.starts_with("<<")
            || (matches!(prog.as_str(), "powershell" | "pwsh")
                && (bare == "-c" || bare == "-command" || bare.starts_with("-enc")))
            || (prog == "cmd" && matches!(normalize_flag(bare).as_str(), "c" | "k"))
        {
            modifier = Some(if bare.starts_with("<<") {
                "<<".to_string()
            } else if prog == "cmd" {
                normalize_flag(bare)
            } else {
                bare.to_string()
            });
            break;
        }
    }
    if modifier.is_none() {
        if let Some(second) = rest.first() {
            let t = second.trim_matches(|c| c == '"' || c == '\'');
            if !t.is_empty() && !t.starts_with('-') && !t.starts_with('/') {
                modifier = Some(t.to_ascii_lowercase());
            }
        }
    }
    Some(match modifier {
        Some(m) => format!("{prog} {m}"),
        None => prog.clone(),
    })
}

fn command_prefix_matches(prog: &str, rest: &[String], prefix: &str) -> bool {
    let parts: Vec<&str> = prefix.split_whitespace().collect();
    if parts.is_empty() || parts[0] != prog {
        return false;
    }
    if parts.len() == 1 {
        return true;
    }
    let modifier = parts[1];
    if modifier == "<<" {
        return rest
            .iter()
            .any(|t| t.trim_matches(['"', '\'']).starts_with("<<"));
    }
    if modifier.starts_with('-') || matches!(modifier, "c" | "k") {
        return rest.iter().any(|t| {
            let low = t.trim_matches(['"', '\'']).to_ascii_lowercase();
            low == modifier || normalize_flag(&low) == modifier
        });
    }
    rest.first()
        .map(|t| t.trim_matches(['"', '\'']).to_ascii_lowercase() == modifier)
        .unwrap_or(false)
}

/// 把授权列表压成一行展示文案（无授权返回 None）。
pub fn describe_grants(grants: &[Grant]) -> Option<String> {
    if grants.is_empty() {
        return None;
    }
    Some(
        grants
            .iter()
            .map(Grant::label)
            .collect::<Vec<_>>()
            .join(" + "),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_add_session_and_persistent_roundtrip() {
        let dir = tempdir().unwrap();
        {
            let store = GrantStore::load(dir.path());
            store.add(
                Grant::Host {
                    host: "example.com".into(),
                },
                GrantPersistence::Session,
            );
            store.add(
                Grant::Tool {
                    name: "fs__read_file".into(),
                },
                GrantPersistence::Always,
            );
            assert!(store.permits_host("example.com"));
            assert!(store.permits_host("www.example.com"));
            assert!(store.permits_tool("fs__read_file"));
        }
        // 重建：session 消失，always 仍在
        let store = GrantStore::load(dir.path());
        assert!(!store.permits_host("example.com"));
        assert!(store.permits_tool("fs__read_file"));
    }

    #[test]
    fn test_web_domains_migrated_into_grants() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("web_domains.json"), r#"["github.com"]"#).unwrap();
        let store = GrantStore::load(dir.path());
        assert!(store.permits_host("github.com"));
        assert!(store.permits_host("raw.github.com"));
    }

    #[test]
    fn test_directory_grant_matches_under_root() {
        let dir = tempdir().unwrap();
        let sub = dir.path().join("proj");
        std::fs::create_dir_all(&sub).unwrap();
        let store = GrantStore::in_memory();
        let grant = file_directory_grant(&sub, sub.join("a.txt").to_str().unwrap()).unwrap();
        store.add(grant, GrantPersistence::Session);
        assert!(store.permits_directory("file", &sub.join("a.txt")));
        assert!(store.permits_directory("file", &sub.join("deep/b.txt")));
        assert!(!store.permits_directory("file", dir.path()));
        // 工具族隔离
        assert!(!store.permits_directory("terminal", &sub.join("a.txt")));
        // 执行层路径解析入口
        let resolved = store
            .resolve_file_path("file", &sub, sub.join("a.txt").to_str().unwrap())
            .unwrap();
        assert!(resolved.ends_with("a.txt"));
        assert!(store
            .resolve_file_path("terminal", &sub, sub.join("a.txt").to_str().unwrap())
            .is_none());
    }

    #[test]
    fn test_command_paths_covered_uses_terminal_grants() {
        let ws = tempdir().unwrap();
        let out = tempdir().unwrap();
        std::fs::write(out.path().join("a.txt"), b"x").unwrap();
        let cmd = format!("cat {}", out.path().join("a.txt").display());
        let store = GrantStore::in_memory();
        assert!(!store.command_paths_covered(&cmd, ws.path(), &[], None));
        let g = terminal_directory_grants(&cmd, ws.path(), &[], None);
        assert_eq!(g.len(), 1);
        store.add_many(&g, GrantPersistence::Session);
        assert!(store.command_paths_covered(&cmd, ws.path(), &[], None));
        // 另一条界外路径仍被挡
        let other = tempdir().unwrap();
        let cmd2 = format!("cat {}", other.path().join("b.txt").display());
        assert!(!store.command_paths_covered(&cmd2, ws.path(), &[], None));
    }

    #[test]
    fn test_command_prefix_matching() {
        assert_eq!(
            command_prefix("python -c \"print(1)\"").as_deref(),
            Some("python -c")
        );
        assert_eq!(command_prefix("git status").as_deref(), Some("git status"));
        assert_eq!(
            command_prefix("powershell -NoProfile -Command x").as_deref(),
            Some("powershell -command")
        );
        let store = GrantStore::in_memory();
        store.add(
            Grant::Command {
                prefix: "python -c".into(),
            },
            GrantPersistence::Session,
        );
        assert!(store.permits_command("python -c \"print(1)\""));
        assert!(store.permits_command("python -X utf8 -c \"print(1)\""));
        assert!(!store.permits_command("python script.py"));
        assert!(!store.permits_command("node -e \"1\""));
    }
}
