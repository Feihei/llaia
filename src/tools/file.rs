use crate::path_guard;
use crate::security::GuardCtx;
use crate::tools::{Tool, ToolKind};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::RwLock;

pub struct FileRead {
    workspace: Arc<RwLock<PathBuf>>,
    /// 会话级受信目录（plan.md #B，与 Agent 共享同一 Arc）：执行层边界 = workspace ∪ 受信
    trusted: Arc<RwLock<Vec<PathBuf>>>,
    is_main: bool,
    /// skills 目录（<config_dir>/skills）：SKILL.md 特殊放行用，None 时不放行
    skills_dir: Option<PathBuf>,
    /// 资产守卫（外部只读降级时阻止读取受保护资产）
    guard: Option<Arc<GuardCtx>>,
}
pub struct FileWrite {
    workspace: Arc<RwLock<PathBuf>>,
    trusted: Arc<RwLock<Vec<PathBuf>>>,
    is_main: bool,
    /// 资产守卫上下文（ADR-0033，全 agent 注入）：A0 写前留底（main）+ 快照库 /
    /// 基础设施文件只读守卫。默认 None（测试不受影响）。
    guard: Option<Arc<GuardCtx>>,
}
pub struct FileEdit {
    workspace: Arc<RwLock<PathBuf>>,
    trusted: Arc<RwLock<Vec<PathBuf>>>,
    is_main: bool,
    /// 同 FileWrite.guard
    guard: Option<Arc<GuardCtx>>,
}

impl FileRead {
    pub fn new(
        workspace: Arc<RwLock<PathBuf>>,
        trusted: Arc<RwLock<Vec<PathBuf>>>,
        is_main: bool,
        skills_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            workspace,
            trusted,
            is_main,
            skills_dir,
            guard: None,
        }
    }

    pub fn with_guard(mut self, guard: Option<Arc<GuardCtx>>) -> Self {
        self.guard = guard;
        self
    }
}
impl FileWrite {
    pub fn new(
        workspace: Arc<RwLock<PathBuf>>,
        trusted: Arc<RwLock<Vec<PathBuf>>>,
        is_main: bool,
    ) -> Self {
        Self {
            workspace,
            trusted,
            is_main,
            guard: None,
        }
    }

    /// 注入资产守卫上下文（ADR-0033）。
    pub fn with_guard(mut self, guard: Option<Arc<GuardCtx>>) -> Self {
        self.guard = guard;
        self
    }
}
impl FileEdit {
    pub fn new(
        workspace: Arc<RwLock<PathBuf>>,
        trusted: Arc<RwLock<Vec<PathBuf>>>,
        is_main: bool,
    ) -> Self {
        Self {
            workspace,
            trusted,
            is_main,
            guard: None,
        }
    }

    /// 注入资产守卫上下文（ADR-0033）。
    pub fn with_guard(mut self, guard: Option<Arc<GuardCtx>>) -> Self {
        self.guard = guard;
        self
    }
}

/// 保留旧函数签名供 cli.rs 的 @path 图片解析复用
pub(crate) fn resolve_within(workspace: &Path, p: &str) -> Result<PathBuf> {
    path_guard::validate_path(workspace, p, None)
}

/// 行尾宽容匹配（Windows CRLF 陷阱）：文件与 old_string 行尾不一致导致逐字节
/// 匹配必失手——即使模型逐字复制 file_read 的内容，`\n` 也匹配不上 `\r\n`。
/// 首选完全一致；未命中且仅行尾不同（单侧 CRLF）时换算行尾重试。
/// 返回 (生效 old, 生效 new, 命中次数)；都不命中时按原文返回 0 次让上层报错。
fn match_with_eol_tolerance(content: &str, old: &str, new: &str) -> (String, String, usize) {
    let exact = content.matches(old).count();
    if exact > 0 {
        return (old.to_string(), new.to_string(), exact);
    }
    let content_crlf = content.contains("\r\n");
    let old_crlf = old.contains("\r\n");
    // 只处理纯单侧行尾，混合行尾（同一 old 里 \n 与 \r\n 并存）不在宽容范围
    if content_crlf && !old_crlf && !old.contains('\r') && old.contains('\n') {
        let old2 = old.replace('\n', "\r\n");
        let n = content.matches(&old2).count();
        if n > 0 {
            return (old2, new.replace('\n', "\r\n"), n);
        }
    } else if !content_crlf && old_crlf && !content.contains('\r') {
        let old2 = old.replace("\r\n", "\n");
        let n = content.matches(&old2).count();
        if n > 0 {
            return (old2, new.replace("\r\n", "\n"), n);
        }
    }
    (old.to_string(), new.to_string(), 0)
}

/// old_string 未命中时的报错附录：用 old_string 里首个能在文件中找到的行做锚点，
/// 摘出文件对应片段（带 1 起始行号、限量），让模型对照差异自我纠正——
/// 凭印象改写 / 引用过期版本内容是主要失败模式，只报 "not found" 会让模型盲试。
/// 返回值以 `\n` 开头（无锚点时给行动指引）。
fn not_found_hint(content: &str, old: &str) -> String {
    const MAX_LINES: usize = 24;
    const MAX_CHARS: usize = 1000;
    // 锚点行要求非空且 ≥8 字符，避免拿空行/常见短行匹配到无关位置
    let anchor = old
        .lines()
        .map(str::trim)
        .filter(|l| l.len() >= 8)
        .find_map(|needle| {
            content
                .lines()
                .position(|line| line.trim() == needle)
                .map(|pos| (needle, pos))
        });
    let Some((needle, pos)) = anchor else {
        return "\n[hint] no line of old_string exists in this file - the content may be stale or from an older version; re-read the file with file_read and copy old_string verbatim.".to_string();
    };
    let span = old.lines().count().min(MAX_LINES);
    let mut excerpt = String::new();
    let mut chars = 0;
    for (i, line) in content
        .lines()
        .skip(pos)
        .take(span)
        .take_while(|l| {
            chars += l.len() + 1;
            chars <= MAX_CHARS
        })
        .enumerate()
    {
        excerpt.push_str(&format!("{:>5} | {}\n", pos + i + 1, line));
    }
    format!(
        "\n[hint] closest match at line {} (anchored by {:?}); actual file content there:\n{}compare your old_string against the excerpt and retry with content copied verbatim from file_read.",
        pos + 1,
        needle,
        excerpt
    )
}

/// 主 agent 可读 subagent/ 子目录的额外路径
fn extra_readable_for_main(workspace: &Path) -> Option<PathBuf> {
    Some(workspace.join("subagent"))
}

/// 只读工具路径解析：作用域内正常校验；越界时降级为审计放行
/// （`resolve_approved_path` 仍拦危险黑名单/变量展开，`guard.deny_read` 拦 A0/A1/A2）。
/// 返回 `(resolved, external)`。
fn resolve_read_path(
    workspace: &Path,
    trusted: &[PathBuf],
    path: &str,
    extra: Option<&Path>,
    guard: Option<&GuardCtx>,
    allow_external: bool,
) -> Result<(PathBuf, bool)> {
    match path_guard::validate_path_in_scope(workspace, trusted, path, extra) {
        Ok(p) => Ok((p, false)),
        Err(e) => {
            if !allow_external {
                return Err(e);
            }
            let resolved = path_guard::resolve_approved_path(workspace, path)?;
            if let Some(guard) = guard {
                if let Some(msg) = guard.deny_read(&resolved, path) {
                    anyhow::bail!("{msg}");
                }
            }
            Ok((resolved, true))
        }
    }
}

#[async_trait]
impl Tool for FileRead {
    fn name(&self) -> &str {
        "file_read"
    }
    fn description(&self) -> &str {
        "Read the content of a file at the given path. Relative paths resolve to the agent workspace."
    }
    fn parameters_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Absolute or relative file path (relative to agent workspace)" }
            },
            "required": ["path"]
        })
    }
    fn kind(&self) -> ToolKind {
        ToolKind::FileRead
    }
    async fn execute(&self, args: &Value, _channel: &str) -> Result<String> {
        self.run(args, false).await
    }

    /// 批准豁免（ADR-0020）：`/ok` 后跳过 workspace 白名单，危险前缀黑名单保留。
    async fn execute_approved(
        &self,
        args: &Value,
        _channel: &str,
        _event_tx: Option<&tokio::sync::mpsc::Sender<crate::agent::TurnEvent>>,
    ) -> Result<String> {
        self.run(args, true).await
    }
}

impl FileRead {
    async fn run(&self, args: &Value, approved: bool) -> Result<String> {
        let path = args
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("missing 'path' argument"))?;
        let ws = self.workspace.read().await;
        // 特殊放行：skills 目录内的 SKILL.md（位于 agent workspace 之外，ADR-0015）
        if let Some(skills_dir) = &self.skills_dir {
            if let Some(skill_path) =
                crate::skill::loader::resolve_skill_path(skills_dir, &ws, path)
            {
                let content = tokio::fs::read_to_string(&skill_path)
                    .await
                    .map_err(|e| anyhow!("read {:?}: {}", skill_path, e))?;
                return Ok(content);
            }
        }
        let resolved = if approved {
            path_guard::resolve_approved_path(&ws, path)?
        } else {
            let extra = if self.is_main {
                extra_readable_for_main(&ws)
            } else {
                None
            };
            let trusted = self.trusted.read().await.clone();
            resolve_read_path(
                &ws,
                &trusted,
                path,
                extra.as_deref(),
                self.guard.as_deref(),
                self.is_main,
            )?
            .0
        };
        let content = tokio::fs::read_to_string(&resolved)
            .await
            .map_err(|e| anyhow!("read {:?}: {}", resolved, e))?;
        Ok(content)
    }
}

#[async_trait]
impl Tool for FileWrite {
    fn name(&self) -> &str {
        "file_write"
    }
    fn description(&self) -> &str {
        "Write content to a file (overwrites). Relative paths resolve to the agent workspace."
    }
    fn parameters_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Absolute or relative file path (relative to agent workspace)" },
                "content": { "type": "string" }
            },
            "required": ["path", "content"]
        })
    }
    fn requires_confirm(&self) -> bool {
        true
    }
    fn kind(&self) -> ToolKind {
        ToolKind::FileWrite
    }
    async fn execute(&self, args: &Value, _channel: &str) -> Result<String> {
        self.run(args, false).await
    }

    /// 批准豁免（ADR-0020）：`/ok` 后跳过 workspace 白名单，危险前缀黑名单保留。
    async fn execute_approved(
        &self,
        args: &Value,
        _channel: &str,
        _event_tx: Option<&tokio::sync::mpsc::Sender<crate::agent::TurnEvent>>,
    ) -> Result<String> {
        self.run(args, true).await
    }
}

impl FileWrite {
    async fn run(&self, args: &Value, approved: bool) -> Result<String> {
        let path = args
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("missing 'path'"))?;
        let content = args
            .get("content")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("missing 'content'"))?;

        let ws = self.workspace.read().await;
        // 主 agent 写 subagent/ 路径时拒绝（.inbox/ 例外由 delegate 系统层处理，不经 file 工具）
        let resolved = if approved {
            path_guard::resolve_approved_path(&ws, path)?
        } else {
            let trusted = self.trusted.read().await.clone();
            match path_guard::validate_path_in_scope(&ws, &trusted, path, None) {
                Ok(p) => p,
                Err(e) => self
                    .guard
                    .as_ref()
                    .and_then(|g| g.grants.as_deref())
                    .and_then(|gr| gr.resolve_file_path("file", &ws, path))
                    .ok_or(e)?,
            }
        };
        if self.is_main {
            let subagent_dir = ws.join("subagent");
            if resolved.starts_with(&subagent_dir) {
                anyhow::bail!("main agent cannot write to sub-agent workspace: {}", path);
            }
        }

        // 资产守卫（ADR-0033）：快照库只读（L1）+ 基础设施文件只读（L3/A1+A2），
        // execute 与 execute_approved 同拒
        if let Some(guard) = &self.guard {
            if let Some(msg) = guard.deny_write(&resolved, path) {
                anyhow::bail!("{msg}");
            }
            guard.snapshot_target(&resolved, "before_file_write").await;
        }

        if let Some(parent) = resolved.parent() {
            tokio::fs::create_dir_all(parent).await.ok();
        }
        tokio::fs::write(&resolved, content)
            .await
            .map_err(|e| anyhow!("write {:?}: {}", resolved, e))?;
        Ok(format!(
            "wrote {} bytes to {}",
            content.len(),
            resolved.display()
        ))
    }
}

#[async_trait]
impl Tool for FileEdit {
    fn name(&self) -> &str {
        "file_edit"
    }
    fn description(&self) -> &str {
        "Replace old_string with new_string in a file. Relative paths resolve to the agent workspace."
    }
    fn parameters_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Absolute or relative file path (relative to agent workspace)" },
                "old_string": { "type": "string" },
                "new_string": { "type": "string" }
            },
            "required": ["path", "old_string", "new_string"]
        })
    }
    fn requires_confirm(&self) -> bool {
        true
    }
    fn kind(&self) -> ToolKind {
        ToolKind::FileWrite
    }
    async fn execute(&self, args: &Value, _channel: &str) -> Result<String> {
        self.run(args, false).await
    }

    /// 批准豁免（ADR-0020）：`/ok` 后跳过 workspace 白名单，危险前缀黑名单保留。
    async fn execute_approved(
        &self,
        args: &Value,
        _channel: &str,
        _event_tx: Option<&tokio::sync::mpsc::Sender<crate::agent::TurnEvent>>,
    ) -> Result<String> {
        self.run(args, true).await
    }
}

impl FileEdit {
    async fn run(&self, args: &Value, approved: bool) -> Result<String> {
        let path = args
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("missing 'path'"))?;
        let old = args
            .get("old_string")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("missing 'old_string'"))?;
        let new = args
            .get("new_string")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("missing 'new_string'"))?;

        let ws = self.workspace.read().await;
        let resolved = if approved {
            path_guard::resolve_approved_path(&ws, path)?
        } else {
            let trusted = self.trusted.read().await.clone();
            match path_guard::validate_path_in_scope(&ws, &trusted, path, None) {
                Ok(p) => p,
                Err(e) => self
                    .guard
                    .as_ref()
                    .and_then(|g| g.grants.as_deref())
                    .and_then(|gr| gr.resolve_file_path("file", &ws, path))
                    .ok_or(e)?,
            }
        };
        if self.is_main {
            let subagent_dir = ws.join("subagent");
            if resolved.starts_with(&subagent_dir) {
                anyhow::bail!("main agent cannot write to sub-agent workspace: {}", path);
            }
        }

        // 资产守卫（ADR-0033）：快照库只读（L1）+ 基础设施文件只读（L3/A1+A2）
        // + A0 写前留底，execute 与 execute_approved 同拒
        if let Some(guard) = &self.guard {
            if let Some(msg) = guard.deny_write(&resolved, path) {
                anyhow::bail!("{msg}");
            }
            guard.snapshot_target(&resolved, "before_file_edit").await;
        }

        let content = tokio::fs::read_to_string(&resolved)
            .await
            .map_err(|e| anyhow!("read {:?}: {}", resolved, e))?;
        let new_content = if old.is_empty() {
            new.to_string()
        } else {
            let (old_eff, new_eff, count) = match_with_eol_tolerance(&content, old, new);
            if count == 0 {
                return Err(anyhow!(
                    "old_string not found in {}.{}",
                    resolved.display(),
                    not_found_hint(&content, old)
                ));
            }
            if count > 1 {
                return Err(anyhow!(
                    "old_string appears {} times in {}, need unique match",
                    count,
                    resolved.display()
                ));
            }
            content.replacen(&old_eff, &new_eff, 1)
        };
        tokio::fs::write(&resolved, &new_content)
            .await
            .map_err(|e| anyhow!("write {:?}: {}", resolved, e))?;
        Ok(format!("edited {}", resolved.display()))
    }
}

/// 只读列目录工具（2026-10-13）：消掉「列目录/按名找文件只能走 terminal → 引用
/// 界外路径必审批」的结构性摩擦（2026-10-11 skill 查看任务 12 次审批里 ls/find
/// 占半数）。范围与 FileRead 同口径：workspace ∪ 受信目录 ∪ main 的 subagent/
/// 额外可读 ∪ skills 目录特殊放行（resolve_skill_path 对目录同样成立）。
/// requires_confirm 缺省 false → default 档全免审批。
pub struct FileList {
    workspace: Arc<RwLock<PathBuf>>,
    trusted: Arc<RwLock<Vec<PathBuf>>>,
    is_main: bool,
    skills_dir: Option<PathBuf>,
    guard: Option<Arc<GuardCtx>>,
}

/// 条目输出上限：防深目录（node_modules 类）刷爆上下文
const FILE_LIST_MAX_ENTRIES: usize = 500;
/// 递归深度上限（pattern 模式递归 walk 用）
const FILE_LIST_MAX_DEPTH: usize = 8;

impl FileList {
    pub fn new(
        workspace: Arc<RwLock<PathBuf>>,
        trusted: Arc<RwLock<Vec<PathBuf>>>,
        is_main: bool,
        skills_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            workspace,
            trusted,
            is_main,
            skills_dir,
            guard: None,
        }
    }

    pub fn with_guard(mut self, guard: Option<Arc<GuardCtx>>) -> Self {
        self.guard = guard;
        self
    }

    async fn run(&self, args: &Value) -> Result<String> {
        let path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
        let pattern = args
            .get("pattern")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty());
        let ws = self.workspace.read().await;
        // skills 目录特殊放行（同 FileRead：resolve_skill_path 对目录同样成立）
        let root = match self
            .skills_dir
            .as_deref()
            .and_then(|d| crate::skill::loader::resolve_skill_path(d, &ws, path))
        {
            Some(p) => p,
            None => {
                let extra = if self.is_main {
                    extra_readable_for_main(&ws)
                } else {
                    None
                };
                let trusted = self.trusted.read().await.clone();
                resolve_read_path(
                    &ws,
                    &trusted,
                    path,
                    extra.as_deref(),
                    self.guard.as_deref(),
                    self.is_main,
                )?
                .0
            }
        };
        if !root.is_dir() {
            anyhow::bail!("not a directory: {}", root.display());
        }
        let mut entries = Vec::new();
        let mut truncated = false;
        list_dir(&root, &root, 0, pattern, &mut entries, &mut truncated).await?;
        entries.sort();
        if entries.is_empty() {
            return Ok(match pattern {
                Some(p) => format!("(no match for `{p}`)"),
                None => "(empty directory)".into(),
            });
        }
        let mut out = entries.join("\n");
        if truncated {
            out.push_str(&format!("\n(truncated at {FILE_LIST_MAX_ENTRIES} entries)"));
        }
        Ok(out)
    }
}

async fn list_dir(
    dir: &Path,
    base: &Path,
    depth: usize,
    pattern: Option<&str>,
    out: &mut Vec<String>,
    truncated: &mut bool,
) -> Result<()> {
    if out.len() >= FILE_LIST_MAX_ENTRIES {
        *truncated = true;
        return Ok(());
    }
    if depth > FILE_LIST_MAX_DEPTH {
        return Ok(());
    }
    let mut rd = tokio::fs::read_dir(dir)
        .await
        .map_err(|e| anyhow!("read_dir {:?}: {}", dir, e))?;
    while let Some(entry) = rd
        .next_entry()
        .await
        .map_err(|e| anyhow!("read_dir {:?}: {}", dir, e))?
    {
        if out.len() >= FILE_LIST_MAX_ENTRIES {
            *truncated = true;
            return Ok(());
        }
        let is_dir = entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false);
        let rel = entry
            .path()
            .strip_prefix(base)
            .unwrap_or(entry.path().as_path())
            .to_string_lossy()
            .replace('\\', "/");
        let display = if is_dir {
            format!("{rel}/")
        } else {
            let size = entry.metadata().await.map(|m| m.len()).unwrap_or(0);
            format!("{rel} ({size} B)")
        };
        if pattern.is_none_or(|p| wildcard_match(p, &rel)) {
            out.push(display);
        }
        // 有 pattern 才递归；无 pattern 保持「列一层」直觉
        if is_dir && pattern.is_some() {
            Box::pin(list_dir(
                &entry.path(),
                base,
                depth + 1,
                pattern,
                out,
                truncated,
            ))
            .await?;
        }
    }
    Ok(())
}

/// 通配符匹配（`*` 任意串、`?` 单字符，大小写不敏感）：file_list pattern 用。
/// 两点式回溯，避免为一个小功能引 glob 依赖。
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None::<usize>, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// 内置内容搜索（2026-10-19）：file_list 的内容面补全——消掉「文件内容检索只能
/// 走 terminal grep → cmd 回退下无 grep（环境不稳定）+ 界外路径必审批」的摩擦。
/// 搜索执行用 ripgrep 官方库栈（grep-searcher：二进制检测 / UTF-16 转码 / 行号；
/// grep-regex：matcher），walk 层复用 file_list 的范围口径（workspace ∪ 受信 ∪
/// main 的 subagent/ 额外可读 ∪ skills 目录放行），requires_confirm 缺省 false →
/// default 档全免审批。刻意不用 ignore crate：它尊重 .gitignore，agent 有时要搜
/// 被忽略的文件，且与 file_list 口径不一致；改为跳过已知构建产物目录防预算耗尽。
pub struct FileGrep {
    workspace: Arc<RwLock<PathBuf>>,
    trusted: Arc<RwLock<Vec<PathBuf>>>,
    is_main: bool,
    skills_dir: Option<PathBuf>,
    guard: Option<Arc<GuardCtx>>,
}

/// 命中条数上限：防宽 pattern 刷爆上下文
const FILE_GREP_MAX_MATCHES: usize = 200;
/// 扫描文件数上限
const FILE_GREP_MAX_FILES: usize = 2000;
/// 单文件大小上限：超过跳过（4 MiB，minified/打包产物类）
const FILE_GREP_MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// 单行输出截断
const FILE_GREP_MAX_LINE_CHARS: usize = 300;
/// 递归深度上限（同 file_list）
const FILE_GREP_MAX_DEPTH: usize = 8;

/// 已知构建产物/依赖目录：搜索默认跳过（rg 尊重 .gitignore 的廉价近似）。
/// SKIP_PREFIXES 是前缀匹配（实测 .venv-ii 这类带后缀的虚拟环境目录）。
const FILE_GREP_SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "__pycache__",
    ".venv",
    "venv",
];
const FILE_GREP_SKIP_PREFIXES: &[&str] = &[".venv", "venv"];

impl FileGrep {
    pub fn new(
        workspace: Arc<RwLock<PathBuf>>,
        trusted: Arc<RwLock<Vec<PathBuf>>>,
        is_main: bool,
        skills_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            workspace,
            trusted,
            is_main,
            skills_dir,
            guard: None,
        }
    }

    pub fn with_guard(mut self, guard: Option<Arc<GuardCtx>>) -> Self {
        self.guard = guard;
        self
    }

    async fn run(&self, args: &Value) -> Result<String> {
        let pattern = args
            .get("pattern")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("missing 'pattern' argument"))?;
        let path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
        let glob = args
            .get("glob")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let ws = self.workspace.read().await;
        // skills 目录特殊放行（同 FileRead/FileList 口径）
        let (root, external) = match self
            .skills_dir
            .as_deref()
            .and_then(|d| crate::skill::loader::resolve_skill_path(d, &ws, path))
        {
            Some(p) => (p, false),
            None => {
                let extra = if self.is_main {
                    extra_readable_for_main(&ws)
                } else {
                    None
                };
                let trusted = self.trusted.read().await.clone();
                resolve_read_path(
                    &ws,
                    &trusted,
                    path,
                    extra.as_deref(),
                    self.guard.as_deref(),
                    self.is_main,
                )?
            }
        };
        drop(ws);

        let matcher = grep_regex::RegexMatcherBuilder::new()
            .build(pattern)
            .map_err(|e| anyhow!("invalid regex pattern {:?}: {}", pattern, e))?;

        // 单文件直接搜；目录则递归收集候选文件
        let mut files: Vec<(String, PathBuf)> = Vec::new();
        let mut files_truncated = false;
        if root.is_file() {
            let rel = root
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            files.push((rel, root.clone()));
        } else if root.is_dir() {
            collect_files(&root, &root, 0, glob, &mut files, &mut files_truncated).await?;
        } else {
            anyhow::bail!("not a file or directory: {}", root.display());
        }

        let mut out: Vec<String> = Vec::new();
        let mut total = 0usize;
        let mut skipped_large = 0usize;
        let mut unreadable = 0usize;
        let mut searcher = grep_searcher::SearcherBuilder::new()
            .line_number(true)
            .binary_detection(grep_searcher::BinaryDetection::quit(0))
            .build();

        for (rel, file) in &files {
            if total >= FILE_GREP_MAX_MATCHES || out.len() >= FILE_GREP_MAX_MATCHES {
                break;
            }
            // 外部目录搜索：跳过受保护资产（A0/A1/A2），避免 grep 递归泄露
            if external {
                if let Some(guard) = &self.guard {
                    if guard.deny_read(file, rel).is_some() {
                        continue;
                    }
                }
            }
            let size = match tokio::fs::metadata(file).await {
                Ok(m) => m.len(),
                Err(_) => {
                    unreadable += 1;
                    continue;
                }
            };
            if size > FILE_GREP_MAX_FILE_BYTES {
                skipped_large += 1;
                continue;
            }
            let bytes = match tokio::fs::read(file).await {
                Ok(b) => b,
                Err(_) => {
                    unreadable += 1;
                    continue;
                }
            };
            let mut sink = GrepSink {
                out: &mut out,
                rel,
                total: &mut total,
            };
            let _ = searcher.search_slice(&matcher, &bytes, &mut sink);
        }

        if out.is_empty() {
            let mut msg = format!("(no matches for `{pattern}`)");
            if files_truncated {
                msg.push_str(&format!(
                    "\n(note: file scan truncated at {FILE_GREP_MAX_FILES} files)"
                ));
            }
            if skipped_large > 0 {
                msg.push_str(&format!(
                    "\n(note: {skipped_large} file(s) skipped for exceeding size limit)"
                ));
            }
            return Ok(msg);
        }
        let mut result = out.join("\n");
        if total >= FILE_GREP_MAX_MATCHES {
            result.push_str(&format!("\n(truncated at {FILE_GREP_MAX_MATCHES} matches)"));
        }
        if files_truncated {
            result.push_str(&format!(
                "\n(note: file scan truncated at {FILE_GREP_MAX_FILES} files)"
            ));
        }
        if skipped_large > 0 {
            result.push_str(&format!(
                "\n(note: {skipped_large} file(s) skipped for exceeding size limit)"
            ));
        }
        if unreadable > 0 {
            result.push_str(&format!("\n(note: {unreadable} file(s) unreadable)"));
        }
        Ok(result)
    }
}

/// 命中收集 sink：输出 `rel:line:text`，命中总数达上限即停（Ok(false) 中止搜索）
struct GrepSink<'a> {
    out: &'a mut Vec<String>,
    rel: &'a str,
    total: &'a mut usize,
}

impl grep_searcher::Sink for GrepSink<'_> {
    type Error = std::io::Error;

    fn matched(
        &mut self,
        _searcher: &grep_searcher::Searcher,
        mat: &grep_searcher::SinkMatch<'_>,
    ) -> std::result::Result<bool, Self::Error> {
        if *self.total >= FILE_GREP_MAX_MATCHES {
            return Ok(false);
        }
        let line_no = mat.line_number().unwrap_or(0);
        let raw = String::from_utf8_lossy(mat.bytes());
        let text = raw.trim_end_matches(['\r', '\n']);
        self.out.push(format!(
            "{}:{}:{}",
            self.rel,
            line_no,
            clip_chars(text, FILE_GREP_MAX_LINE_CHARS)
        ));
        *self.total += 1;
        Ok(*self.total < FILE_GREP_MAX_MATCHES)
    }
}

/// 字符感知截断（字节截断会把中文切出 U+FFFD）
fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let clipped: String = s.chars().take(max).collect();
        format!("{clipped}…")
    }
}

/// 递归收集候选文件（相对路径 + 全路径）。只收文件；SKIP_DIRS 命中的目录整棵跳过；
/// glob 有值时按相对路径通配过滤（同 file_list 的 wildcard_match）。
async fn collect_files(
    dir: &Path,
    base: &Path,
    depth: usize,
    glob: Option<&str>,
    out: &mut Vec<(String, PathBuf)>,
    truncated: &mut bool,
) -> Result<()> {
    if out.len() >= FILE_GREP_MAX_FILES {
        *truncated = true;
        return Ok(());
    }
    if depth > FILE_GREP_MAX_DEPTH {
        return Ok(());
    }
    let mut rd = tokio::fs::read_dir(dir)
        .await
        .map_err(|e| anyhow!("read_dir {:?}: {}", dir, e))?;
    while let Some(entry) = rd
        .next_entry()
        .await
        .map_err(|e| anyhow!("read_dir {:?}: {}", dir, e))?
    {
        if out.len() >= FILE_GREP_MAX_FILES {
            *truncated = true;
            return Ok(());
        }
        let is_dir = entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false);
        let rel = entry
            .path()
            .strip_prefix(base)
            .unwrap_or(entry.path().as_path())
            .to_string_lossy()
            .replace('\\', "/");
        if is_dir {
            let name = entry.file_name().to_string_lossy().to_string();
            if FILE_GREP_SKIP_DIRS.contains(&name.as_str())
                || FILE_GREP_SKIP_PREFIXES.iter().any(|p| name.starts_with(p))
            {
                continue;
            }
            Box::pin(collect_files(
                &entry.path(),
                base,
                depth + 1,
                glob,
                out,
                truncated,
            ))
            .await?;
        } else if glob.is_none_or(|g| wildcard_match(g, &rel)) {
            out.push((rel, entry.path()));
        }
    }
    Ok(())
}

#[async_trait]
impl Tool for FileGrep {
    fn name(&self) -> &str {
        "file_grep"
    }
    fn description(&self) -> &str {
        "Search file contents with a regex pattern (read-only). Returns `path:line:text` per match. Recursively searches the given directory (or a single file); common build/dependency dirs (.git, node_modules, target, __pycache__, .venv, venv) are skipped. Optional `glob` (wildcards * and ?) filters which files are searched. Use this instead of terminal grep."
    }
    fn parameters_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "Regular expression to search for (Rust regex syntax)" },
                "path": { "type": "string", "description": "File or directory to search (relative paths resolve to the agent workspace). Defaults to the workspace root." },
                "glob": { "type": "string", "description": "Optional wildcard filter (* and ?) on relative paths, e.g. `*.rs`" }
            },
            "required": ["pattern"]
        })
    }
    fn kind(&self) -> ToolKind {
        ToolKind::FileRead
    }
    async fn execute(&self, args: &Value, _channel: &str) -> Result<String> {
        self.run(args).await
    }
}

#[async_trait]
impl Tool for FileList {
    fn name(&self) -> &str {
        "file_list"
    }
    fn description(&self) -> &str {
        "List directory entries (read-only). One entry per line: `dir/` for directories, `file (N B)` for files. Optional `pattern` uses wildcards (* and ?) matched case-insensitively against relative paths and searches recursively. Use this instead of terminal ls/find."
    }
    fn parameters_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Directory to list (relative paths resolve to the agent workspace). Defaults to the workspace root." },
                "pattern": { "type": "string", "description": "Optional wildcard filter (* and ?) matched against relative paths; when present the listing is recursive." }
            }
        })
    }
    fn kind(&self) -> ToolKind {
        ToolKind::FileRead
    }
    async fn execute(&self, args: &Value, _channel: &str) -> Result<String> {
        self.run(args).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;
    use tempfile::tempdir;
    use tokio::sync::RwLock;

    #[tokio::test]
    async fn test_file_read_write() {
        let ws = tempdir().unwrap();
        let ws_path = ws.path().to_path_buf();
        std::fs::write(ws_path.join("test.txt"), "hello world").unwrap();
        let tool = FileRead::new(
            Arc::new(RwLock::new(ws_path)),
            Arc::new(RwLock::new(Vec::new())),
            true,
            None,
        );
        let result = tool
            .execute(&json!({"path": "test.txt"}), "cli")
            .await
            .unwrap();
        assert!(result.contains("hello world"));
    }

    #[tokio::test]
    async fn test_workspace_boundary_blocks_parent_traversal() {
        let ws = tempdir().unwrap();
        let ws_path = ws.path().to_path_buf();
        let write_tool = FileWrite::new(
            Arc::new(RwLock::new(ws_path.clone())),
            Arc::new(RwLock::new(Vec::new())),
            true,
        );
        write_tool
            .execute(&json!({"path": "inside.txt", "content": "ok"}), "cli")
            .await
            .unwrap();

        let read_tool = FileRead::new(
            Arc::new(RwLock::new(ws_path)),
            Arc::new(RwLock::new(Vec::new())),
            true,
            None,
        );
        let escaped = read_tool
            .execute(&json!({"path": "../outside.txt"}), "cli")
            .await;
        assert!(escaped.is_err());
    }

    /// 回归（ADR-0020 审批豁免）：`/ok` 批准的 workspace 外写入必须在执行层放行，
    /// 不再被白名单二次拒绝；但灾难前缀黑名单（C:\Windows 等）仍保留。
    #[tokio::test]
    async fn test_approved_out_of_workspace_write_executes() {
        let ws = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let target = outside.path().join("out.txt");
        let tool = FileWrite::new(
            Arc::new(RwLock::new(ws.path().to_path_buf())),
            Arc::new(RwLock::new(Vec::new())),
            true,
        );

        // 未批准：越界拒绝
        let result = tool
            .execute(
                &json!({"path": target.display().to_string(), "content": "x"}),
                "cli",
            )
            .await;
        assert!(result.is_err(), "未批准的越界写入应拒绝");

        // 批准豁免：放行并真实写入
        tool.execute_approved(
            &json!({"path": target.display().to_string(), "content": "ok"}),
            "cli",
            None,
        )
        .await
        .expect("approved out-of-workspace write should run");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "ok");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn test_approved_write_still_blocks_dangerous_prefix() {
        let ws = tempdir().unwrap();
        let tool = FileWrite::new(
            Arc::new(RwLock::new(ws.path().to_path_buf())),
            Arc::new(RwLock::new(Vec::new())),
            true,
        );
        let result = tool
            .execute_approved(
                &json!({"path": r"C:\Windows\evil.txt", "content": "x"}),
                "cli",
                None,
            )
            .await;
        assert!(result.is_err(), "approved mode must keep blacklist prefix");
    }

    /// 回归（plan.md #B 执行层）：受信目录内的操作在执行层必须放行——
    /// 审批层按 workspace ∪ 受信放行后，执行层若仍只认 workspace_root，
    /// 会出现「批准了却执行失败」的割裂。信任列表与工具共享同一 Arc，
    /// /move 批准登记后（无需 /move 切走）目标目录内读写即时生效。
    #[tokio::test]
    async fn test_trusted_dir_operations_execute_after_move_away() {
        let home = tempdir().unwrap();
        let moved = tempdir().unwrap();
        let home_ws = home.path().join("workspace");
        std::fs::create_dir_all(&home_ws).unwrap();
        let moved_dir = moved.path().to_path_buf();

        let trusted: Arc<RwLock<Vec<PathBuf>>> = Arc::new(RwLock::new(Vec::new()));
        // workspace_root 已 /move 到 moved_dir，home 的旧 workspace 进受信集合
        *trusted.write().await = vec![home_ws.clone()];

        let write_tool = FileWrite::new(
            Arc::new(RwLock::new(moved_dir.clone())),
            trusted.clone(),
            true,
        );
        write_tool
            .execute(
                &json!({"path": home_ws.join("note.md").to_str().unwrap(), "content": "hi"}),
                "cli",
            )
            .await
            .expect("受信目录内写入应放行");

        let read_tool = FileRead::new(Arc::new(RwLock::new(moved_dir)), trusted, true, None);
        let out = read_tool
            .execute(
                &json!({"path": home_ws.join("note.md").to_str().unwrap()}),
                "cli",
            )
            .await
            .expect("受信目录内读取应放行");
        assert!(out.contains("hi"));

        // 未受信的第三方目录仍拒绝
        let other = tempdir().unwrap();
        let result = read_tool
            .execute(
                &json!({"path": other.path().join("x.txt").to_str().unwrap()}),
                "cli",
            )
            .await;
        assert!(result.is_err(), "逃出 workspace ∪ 受信的路径应拒绝");
    }

    /// CRLF 行尾宽容：文件是 CRLF、old_string 是 LF（模型从 file_read 复制后
    /// 串行化丢失 \r 的常见形态）也应命中，且写回不整篇改行尾。
    #[tokio::test]
    async fn test_file_edit_tolerates_crlf_file_with_lf_old_string() {
        let ws = tempdir().unwrap();
        let ws_path = ws.path().to_path_buf();
        std::fs::write(ws_path.join("crlf.txt"), "alpha\r\nbeta\r\ngamma\r\n").unwrap();
        let tool = FileEdit::new(
            Arc::new(RwLock::new(ws_path.clone())),
            Arc::new(RwLock::new(Vec::new())),
            true,
        );
        tool.execute(
            &json!({"path": "crlf.txt", "old_string": "beta\r\ngamma", "new_string": "BETA"}),
            "cli",
        )
        .await
        .expect("CRLF 文件 + CRLF old_string 应命中");

        // 同一文件再试 LF old_string
        tool.execute(
            &json!({"path": "crlf.txt", "old_string": "alpha\nBETA", "new_string": "ALPHA"}),
            "cli",
        )
        .await
        .expect("CRLF 文件 + LF old_string 应宽容命中");
        let out = std::fs::read_to_string(ws_path.join("crlf.txt")).unwrap();
        assert_eq!(out, "ALPHA\r\n"); // old_string 命中片段被整体替换，未触碰片段保持 CRLF

        // 反向：LF 文件 + CRLF old_string
        std::fs::write(ws_path.join("lf.txt"), "one\ntwo\n").unwrap();
        tool.execute(
            &json!({"path": "lf.txt", "old_string": "one\r\ntwo", "new_string": "1\n2"}),
            "cli",
        )
        .await
        .expect("LF 文件 + CRLF old_string 应宽容命中");
        assert_eq!(
            std::fs::read_to_string(ws_path.join("lf.txt")).unwrap(),
            "1\n2\n"
        );
    }

    /// not found 报错应附上最接近片段（带行号），而非裸报错让模型盲试。
    #[tokio::test]
    async fn test_file_edit_not_found_error_includes_excerpt_hint() {
        let ws = tempdir().unwrap();
        let ws_path = ws.path().to_path_buf();
        std::fs::write(
            ws_path.join("code.txt"),
            "fn a() {\n    // real comment\n    work();\n}\n",
        )
        .unwrap();
        let tool = FileEdit::new(
            Arc::new(RwLock::new(ws_path)),
            Arc::new(RwLock::new(Vec::new())),
            true,
        );
        let err = tool
            .execute(
                &json!({
                    "path": "code.txt",
                    "old_string": "fn a() {\n    // hallucinated comment\n    work();\n}",
                    "new_string": "x"
                }),
                "cli",
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("old_string not found"));
        assert!(err.contains("[hint]"));
        assert!(
            err.contains("// real comment"),
            "excerpt 应含文件真实行: {err}"
        );
        assert!(err.contains("2 |"), "excerpt 应带行号: {err}");
    }

    /// old_string 里没有任何一行存在于文件（过期内容）时，报错应指向重新 file_read。
    #[tokio::test]
    async fn test_file_edit_not_found_without_anchor_suggests_reread() {
        let ws = tempdir().unwrap();
        let ws_path = ws.path().to_path_buf();
        std::fs::write(ws_path.join("f.txt"), "current content\n").unwrap();
        let tool = FileEdit::new(
            Arc::new(RwLock::new(ws_path)),
            Arc::new(RwLock::new(Vec::new())),
            true,
        );
        let err = tool
            .execute(
                &json!({
                    "path": "f.txt",
                    "old_string": "stale paragraph from an older version of this file",
                    "new_string": "x"
                }),
                "cli",
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("stale"), "应提示内容可能过期: {err}");
        assert!(err.contains("file_read"));
    }

    #[tokio::test]
    async fn test_main_agent_can_read_subagent() {
        let ws = tempdir().unwrap();
        let ws_path = ws.path().to_path_buf();
        let subagent_dir = ws_path.join("subagent").join("coder");
        std::fs::create_dir_all(&subagent_dir).unwrap();
        std::fs::write(subagent_dir.join("result.md"), "sub output").unwrap();

        let tool = FileRead::new(
            Arc::new(RwLock::new(ws_path)),
            Arc::new(RwLock::new(Vec::new())),
            true,
            None,
        );
        let result = tool
            .execute(&json!({"path": "subagent/coder/result.md"}), "cli")
            .await;
        assert!(result.is_ok());
        assert!(result.unwrap().contains("sub output"));
    }

    #[tokio::test]
    async fn test_main_agent_cannot_write_subagent() {
        let ws = tempdir().unwrap();
        let ws_path = ws.path().to_path_buf();
        std::fs::create_dir_all(ws_path.join("subagent").join("coder")).unwrap();

        let tool = FileWrite::new(
            Arc::new(RwLock::new(ws_path)),
            Arc::new(RwLock::new(Vec::new())),
            true,
        );
        let result = tool
            .execute(
                &json!({"path": "subagent/coder/evil.txt", "content": "hack"}),
                "cli",
            )
            .await;
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("cannot write to sub-agent"));
    }

    #[tokio::test]
    async fn test_sub_agent_cannot_read_subagent_sibling() {
        let ws = tempdir().unwrap();
        // 子 agent workspace 是 subagent/coder/
        let coder_ws = ws.path().join("subagent").join("coder");
        std::fs::create_dir_all(&coder_ws).unwrap();
        // 兄弟子 agent searcher 的文件
        let searcher_ws = ws.path().join("subagent").join("searcher");
        std::fs::create_dir_all(&searcher_ws).unwrap();
        std::fs::write(searcher_ws.join("secret.txt"), "secret").unwrap();

        let tool = FileRead::new(
            Arc::new(RwLock::new(coder_ws)),
            Arc::new(RwLock::new(Vec::new())),
            false,
            None,
        );
        let result = tool
            .execute(&json!({"path": "../searcher/secret.txt"}), "cli")
            .await;
        assert!(result.is_err());
    }

    /// 特殊放行：workspace 外的 skills 目录内任意文件可读（SKILL.md、脚本、资产），
    /// 但路径穿越到 skills 目录外仍拒绝。
    #[tokio::test]
    async fn test_file_read_skill_md_special_allow() {
        let root = tempdir().unwrap();
        let ws_path = root.path().join("workspace");
        let skills_dir = root.path().join("skills");
        std::fs::create_dir_all(&ws_path).unwrap();
        let skill_dir = skills_dir.join("demo");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo\n---\nskill body",
        )
        .unwrap();
        std::fs::write(skill_dir.join("secret.txt"), "secret").unwrap();

        let tool = FileRead::new(
            Arc::new(RwLock::new(ws_path)),
            Arc::new(RwLock::new(Vec::new())),
            true,
            Some(skills_dir.clone()),
        );
        // SKILL.md 可读（绝对路径）
        let result = tool
            .execute(
                &json!({"path": skill_dir.join("SKILL.md").to_str().unwrap()}),
                "cli",
            )
            .await;
        assert!(result.is_ok());
        assert!(result.unwrap().contains("skill body"));
        // 同目录非 SKILL.md 配套文件（脚本/配置/资产）也可读
        let result = tool
            .execute(
                &json!({"path": skill_dir.join("secret.txt").to_str().unwrap()}),
                "cli",
            )
            .await;
        assert!(result.is_ok());
        assert!(result.unwrap().contains("secret"));
        // 路径穿越到 skills 目录外：文件不存在仍报错
        // （主 agent 的越界只读会降级为审计放行，但不存在路径自然失败）
        let escape = "demo/../../secret.txt";
        let result = tool.execute(&json!({"path": escape}), "cli").await;
        assert!(result.is_err());
        // 未配 skills_dir 时 SKILL.md 走主 agent 越界只读（审计放行）
        let tool_no_skills = FileRead::new(
            Arc::new(RwLock::new(root.path().join("workspace"))),
            Arc::new(RwLock::new(Vec::new())),
            true,
            None,
        );
        let result = tool_no_skills
            .execute(
                &json!({"path": skill_dir.join("SKILL.md").to_str().unwrap()}),
                "cli",
            )
            .await;
        assert!(result.is_ok());
        assert!(result.unwrap().contains("skill body"));
        // 子 agent 仍不允许越界读（隔离保持）
        let sub_tool = FileRead::new(
            Arc::new(RwLock::new(root.path().join("workspace"))),
            Arc::new(RwLock::new(Vec::new())),
            false,
            None,
        );
        assert!(sub_tool
            .execute(
                &json!({"path": skill_dir.join("SKILL.md").to_str().unwrap()}),
                "cli",
            )
            .await
            .is_err());
    }

    // ---------------- file_list ----------------

    #[test]
    fn test_wildcard_match() {
        assert!(wildcard_match("*.md", "README.md"));
        assert!(wildcard_match("*.md", "a/b/NOTE.MD"), "大小写不敏感");
        assert!(!wildcard_match("*.md", "README.txt"));
        assert!(wildcard_match("SKILL.md", "skill.md"));
        assert!(wildcard_match("file?.txt", "file1.txt"));
        assert!(!wildcard_match("file?.txt", "file10.txt"));
        assert!(wildcard_match("*", "anything/here"));
        assert!(wildcard_match("a*b*c", "a-x-b-y-c"));
        assert!(!wildcard_match("a*b*c", "a-x-y-c"));
        assert!(wildcard_match("", ""));
        assert!(!wildcard_match("", "x"));
    }

    #[tokio::test]
    async fn test_file_list_basic_and_pattern() {
        let ws = tempdir().unwrap();
        let ws_path = ws.path().to_path_buf();
        std::fs::write(ws_path.join("a.txt"), "hello").unwrap();
        std::fs::create_dir_all(ws_path.join("sub/deep")).unwrap();
        std::fs::write(ws_path.join("sub/b.md"), "x").unwrap();
        std::fs::write(ws_path.join("sub/deep/c.md"), "yy").unwrap();
        let tool = FileList::new(
            Arc::new(RwLock::new(ws_path)),
            Arc::new(RwLock::new(Vec::new())),
            true,
            None,
        );

        // 无 pattern：只列一层
        let out = tool.execute(&json!({"path": "."}), "cli").await.unwrap();
        assert!(out.contains("a.txt (5 B)"), "{out}");
        assert!(out.contains("sub/"), "{out}");
        assert!(!out.contains("b.md"), "无 pattern 不应递归: {out}");

        // 有 pattern：递归 + 相对路径匹配
        let out = tool
            .execute(&json!({"path": ".", "pattern": "*.md"}), "cli")
            .await
            .unwrap();
        assert!(out.contains("sub/b.md"), "{out}");
        assert!(out.contains("sub/deep/c.md (2 B)"), "{out}");
        assert!(!out.contains("a.txt"), "{out}");

        // 子目录
        let out = tool.execute(&json!({"path": "sub"}), "cli").await.unwrap();
        assert!(out.contains("deep/"), "{out}");
        assert!(out.contains("b.md"), "{out}");

        // 非目录 / 不存在 → 报错
        assert!(tool
            .execute(&json!({"path": "a.txt"}), "cli")
            .await
            .is_err());
        assert!(tool.execute(&json!({"path": "nope"}), "cli").await.is_err());
    }

    #[tokio::test]
    async fn test_file_list_skills_dir_and_outside_rejected() {
        let root = tempdir().unwrap();
        let skills_dir = root.path().join("skills");
        let skill_dir = skills_dir.join("demo");
        std::fs::create_dir_all(skill_dir.join("ref")).unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), "body").unwrap();
        std::fs::write(skill_dir.join("ref/data.json"), "{}").unwrap();

        let tool = FileList::new(
            Arc::new(RwLock::new(root.path().join("workspace"))),
            Arc::new(RwLock::new(Vec::new())),
            true,
            Some(skills_dir.clone()),
        );

        // skills 目录可列（同 FileRead 放行口径），含子目录递归
        let out = tool
            .execute(
                &json!({"path": skills_dir.join("demo").to_str().unwrap()}),
                "cli",
            )
            .await
            .unwrap();
        assert!(out.contains("SKILL.md"), "{out}");
        assert!(out.contains("ref/"), "{out}");

        let out = tool
            .execute(
                &json!({"path": skills_dir.join("demo").to_str().unwrap(), "pattern": "*.json"}),
                "cli",
            )
            .await
            .unwrap();
        assert!(out.contains("ref/data.json"), "{out}");

        // 主 agent 越界目录列举降级为审计放行（非受保护目录）
        let outside = root.path().join("elsewhere");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("note.txt"), "x").unwrap();
        let result = tool
            .execute(&json!({"path": outside.to_str().unwrap()}), "cli")
            .await;
        assert!(result.is_ok(), "外部只读目录列举应放行: {result:?}");
        assert!(result.unwrap().contains("note.txt"));
        // 子 agent 仍拒绝越界
        let sub_tool = FileList::new(
            Arc::new(RwLock::new(root.path().join("workspace"))),
            Arc::new(RwLock::new(Vec::new())),
            false,
            None,
        );
        assert!(sub_tool
            .execute(&json!({"path": outside.to_str().unwrap()}), "cli")
            .await
            .is_err());
    }

    // ---------------- file_grep ----------------

    #[tokio::test]
    async fn test_file_grep_basic_and_glob() {
        let ws = tempdir().unwrap();
        let ws_path = ws.path().to_path_buf();
        std::fs::write(ws_path.join("a.txt"), "hello world\nsecond line\n").unwrap();
        std::fs::create_dir_all(ws_path.join("sub")).unwrap();
        std::fs::write(ws_path.join("sub/b.rs"), "fn hello() {}\n").unwrap();
        std::fs::write(ws_path.join("sub/c.md"), "no match here\n").unwrap();
        let tool = FileGrep::new(
            Arc::new(RwLock::new(ws_path)),
            Arc::new(RwLock::new(Vec::new())),
            true,
            None,
        );

        // 递归 + 行号
        let out = tool
            .execute(&json!({"pattern": "hello"}), "cli")
            .await
            .unwrap();
        assert!(out.contains("a.txt:1:hello world"), "{out}");
        assert!(out.contains("sub/b.rs:1:fn hello() {}"), "{out}");
        assert!(!out.contains("c.md"), "{out}");

        // glob 过滤
        let out = tool
            .execute(&json!({"pattern": "hello", "glob": "*.rs"}), "cli")
            .await
            .unwrap();
        assert!(out.contains("sub/b.rs:1"), "{out}");
        assert!(!out.contains("a.txt"), "{out}");

        // 单文件搜索
        let out = tool
            .execute(&json!({"pattern": "second", "path": "a.txt"}), "cli")
            .await
            .unwrap();
        assert!(out.contains("a.txt:2:second line"), "{out}");

        // 无命中
        let out = tool
            .execute(&json!({"pattern": "zzz-not-there"}), "cli")
            .await
            .unwrap();
        assert!(out.contains("no matches"), "{out}");

        // 非法 regex 报错
        assert!(tool
            .execute(&json!({"pattern": "(["}), "cli")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_file_grep_skips_binary_and_build_dirs() {
        let ws = tempdir().unwrap();
        let ws_path = ws.path().to_path_buf();
        // 二进制文件（NUL 字节触发 BinaryDetection quit）
        std::fs::write(ws_path.join("blob.bin"), b"hello\x00hello".as_slice()).unwrap();
        // 构建产物目录里的文件：整棵跳过
        std::fs::create_dir_all(ws_path.join("node_modules/pkg")).unwrap();
        std::fs::write(ws_path.join("node_modules/pkg/index.js"), "hello binary\n").unwrap();
        // 虚拟环境带后缀（实测 .venv-ii）：前缀匹配跳过
        std::fs::create_dir_all(ws_path.join(".venv-ii/lib")).unwrap();
        std::fs::write(ws_path.join(".venv-ii/lib/x.py"), "hello venv\n").unwrap();
        std::fs::create_dir_all(ws_path.join("venv_dev")).unwrap();
        std::fs::write(ws_path.join("venv_dev/y.py"), "hello venv\n").unwrap();
        // 深层可搜文件
        std::fs::write(ws_path.join("keep.txt"), "hello\n").unwrap();
        let tool = FileGrep::new(
            Arc::new(RwLock::new(ws_path)),
            Arc::new(RwLock::new(Vec::new())),
            true,
            None,
        );
        let out = tool
            .execute(&json!({"pattern": "hello"}), "cli")
            .await
            .unwrap();
        assert!(out.contains("keep.txt:1:hello"), "{out}");
        assert!(!out.contains("node_modules"), "构建产物目录应跳过: {out}");
        assert!(!out.contains("blob.bin"), "二进制文件应跳过: {out}");
        assert!(!out.contains(".venv-ii"), "带后缀虚拟环境应跳过: {out}");
        assert!(!out.contains("venv_dev"), "前缀变体虚拟环境应跳过: {out}");
    }

    #[tokio::test]
    async fn test_file_grep_out_of_scope_downgraded_to_audit() {
        let ws = tempdir().unwrap();
        let outside = tempdir().unwrap();
        std::fs::write(outside.path().join("x.txt"), "hello\n").unwrap();
        let tool = FileGrep::new(
            Arc::new(RwLock::new(ws.path().to_path_buf())),
            Arc::new(RwLock::new(Vec::new())),
            true,
            None,
        );
        let result = tool
            .execute(
                &json!({"pattern": "hello", "path": outside.path().join("x.txt").display().to_string()}),
                "cli",
            )
            .await;
        assert!(result.is_ok(), "主 agent 越界只读搜索应放行: {result:?}");
        assert!(result.unwrap().contains("hello"));
        // 子 agent 仍拒绝越界
        let sub_tool = FileGrep::new(
            Arc::new(RwLock::new(ws.path().to_path_buf())),
            Arc::new(RwLock::new(Vec::new())),
            false,
            None,
        );
        assert!(sub_tool
            .execute(
                &json!({"pattern": "hello", "path": outside.path().join("x.txt").display().to_string()}),
                "cli",
            )
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_readonly_external_blocks_protected_assets() {
        let dir = tempdir().unwrap();
        let config_dir = dir.path().join("cfg");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join(".env"), "SECRET=1").unwrap();
        let home = config_dir.join("workspace");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("SOUL.md"), "soul").unwrap();
        let guard = Arc::new(GuardCtx {
            store: None,
            home: home.clone(),
            root: config_dir.join("snapshots"),
            config_dir: config_dir.clone(),
            grants: None,
        });
        let tool = FileRead::new(
            Arc::new(RwLock::new(home.clone())),
            Arc::new(RwLock::new(Vec::new())),
            true,
            None,
        )
        .with_guard(Some(guard));
        let err = tool
            .execute(
                &json!({"path": config_dir.join(".env").to_str().unwrap()}),
                "cli",
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("[infra-guard]"), "{err}");
        // 移出 home 后读人格文件也被守卫拒绝
        let moved = tempdir().unwrap();
        let tool_moved = FileRead::new(
            Arc::new(RwLock::new(moved.path().to_path_buf())),
            Arc::new(RwLock::new(Vec::new())),
            true,
            None,
        )
        .with_guard(Some(Arc::new(GuardCtx {
            store: None,
            home: home.clone(),
            root: config_dir.join("snapshots"),
            config_dir: config_dir.clone(),
            grants: None,
        })));
        let err = tool_moved
            .execute(
                &json!({"path": home.join("SOUL.md").to_str().unwrap()}),
                "cli",
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("[persona-guard]"), "{err}");
    }

    #[tokio::test]
    async fn test_file_grep_utf8_and_line_clip() {
        let ws = tempdir().unwrap();
        let ws_path = ws.path().to_path_buf();
        std::fs::write(ws_path.join("cn.txt"), "中文内容也要能搜到\n").unwrap();
        std::fs::write(
            ws_path.join("long.txt"),
            format!("{}tail\n", "y".repeat(500)),
        )
        .unwrap();
        let tool = FileGrep::new(
            Arc::new(RwLock::new(ws_path)),
            Arc::new(RwLock::new(Vec::new())),
            true,
            None,
        );
        let out = tool
            .execute(&json!({"pattern": "中文"}), "cli")
            .await
            .unwrap();
        assert!(out.contains("cn.txt:1:中文内容也要能搜到"), "{out}");
        let out = tool
            .execute(&json!({"pattern": "tail", "path": "long.txt"}), "cli")
            .await
            .unwrap();
        assert!(out.contains('…'), "超长行应截断: {out}");
        assert!(!out.contains(&"y".repeat(500)), "不应输出完整长行");
    }
}
