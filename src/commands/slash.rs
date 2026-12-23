use crate::agent::approval::{format_move_prompt, validate_move_target, PendingKind};
use crate::agent::Agent;
use crate::agent::AgentRegistry;
use crate::config::{Config, ModelKind};
use crate::memory::markdown::compress_memory;
use crate::provider::{ChatMessage, ChatRequest, Role};
use anyhow::Result;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use uuid::Uuid;

#[derive(Debug)]
pub enum SlashOutcome {
    Handled(String),
    Exit,
    NotSlash,
    /// 解决待定审批后，启动一轮 continuation turn 让模型基于结果继续。
    /// `notice` 立即呈现给用户（如工具结果摘要），`message` 作为 continuation 的用户消息喂给模型。
    Resume {
        notice: String,
        message: String,
    },
}

/// 处理斜杠命令，返回 (outcome, 输出文本)。
/// 输出文本由调用方决定如何呈现（CLI 打印，QQ 发回用户）。
/// `registry` 用于后台委派管理（/delegate-list / /delegate-cancel），无则相关命令提示缺失。
pub async fn try_handle(
    line: &str,
    agent: &mut Agent,
    registry: Option<Arc<AgentRegistry>>,
) -> Result<SlashOutcome> {
    let trimmed = line.trim();
    if !trimmed.starts_with('/') {
        return Ok(SlashOutcome::NotSlash);
    }
    let (cmd, args) = match trimmed.split_once(' ') {
        Some((c, a)) => (c, a.trim()),
        None => (trimmed, ""),
    };
    // 命令单词大小写不敏感（/OK、/Move、/stop 均等效）；参数保持原样。
    let cmd_lc = cmd.to_ascii_lowercase();
    match cmd_lc.as_str() {
        "/exit" | "/quit" => Ok(SlashOutcome::Exit),
"/help" => Ok(SlashOutcome::Handled(
"commands: /archive [days] (move messages older than N days into an archived line, default 30) /session [<name>|close] /sessions (aliases /task /tasks) /exit /stop /compact /memory-compact /clear (context + todo list) /stats /remember <text> /provider [--temp] <n|id.alias> /permission [read-only|default|yolo] /reasoning [auto|none|low|medium|high|max] /skill list [--all] /btw <question> (side question, context read-only) /steer <message> (inject into a running turn) /ok <id> /deny <id> /answer <id> <text> /cancel <id> /move [<path>|home] (alias /cd) — no arg or `/move home` restores the home workspace /config /env /migrate-secrets /delegate-list /delegate-cancel <id> /help"
.into(),
)),
        "/permission" => {
            if args.is_empty() {
                let cur = *agent.permission_profile.read().await;
                return Ok(SlashOutcome::Handled(format!(
                    "current permission profile: {}\nusage: /permission <read-only|default|yolo>",
                    cur
                )));
            }
            match crate::security::PermissionMode::parse(args) {
                Some(mode) => {
                    agent.set_permission_profile(mode).await;
                    Ok(SlashOutcome::Handled(format!(
                        "[permission profile set to {}]",
                        mode
                    )))
                }
                None => Ok(SlashOutcome::Handled(
                    "invalid profile, use one of: read-only | default | yolo".into(),
                )),
            }
        }
        "/ok" | "/deny" => {
            let approve = cmd_lc == "/ok";
            let tokens: Vec<&str> = args.split_whitespace().collect();
            let mut id_arg = String::new();
            let mut persistence = crate::security::GrantPersistence::Once;
            if approve {
                match tokens.as_slice() {
                    [] => {}
                    [only]
                        if crate::security::GrantPersistence::parse(only).is_some() =>
                    {
                        persistence = crate::security::GrantPersistence::parse(only)
                            .unwrap_or(persistence);
                    }
                    [id] => id_arg = (*id).to_string(),
                    [id, scope] => match crate::security::GrantPersistence::parse(scope) {
                        Some(p) => {
                            id_arg = (*id).to_string();
                            persistence = p;
                        }
                        None => {
                            return Ok(SlashOutcome::Handled(
                                "usage: /ok [<id>] [once|session|always]".into(),
                            ))
                        }
                    },
                    _ => {
                        return Ok(SlashOutcome::Handled(
                            "usage: /ok [<id>] [once|session|always]".into(),
                        ))
                    }
                }
            } else {
                id_arg = tokens.first().copied().unwrap_or("").to_string();
            }
            if id_arg.is_empty() {
                // 无 id（裸 /ok 或 /deny）：绝大多数时候交互式频道一次只有一条待审批，
                // 自动选唯一的 Approval；多条或没有时给明确提示，不猜测。
                let pendings: Vec<_> = agent
                    .approval_gate
                    .list()
                    .await
                    .into_iter()
                    .filter(|p| p.kind == PendingKind::Approval)
                    .collect();
                match pendings.split_first() {
                    // 取最旧一条即可（裸 /ok 或 /deny 自动批最旧的，不必带 id）
                    Some((first, _)) => id_arg = first.id.clone(),
                    // 无待审批
                    None => {
                        return Ok(SlashOutcome::Handled(
                            "[no pending approval to confirm]".into(),
                        ))
                    }
                }
            }
            match resolve_approval(agent, &id_arg, approve, persistence).await {
                Ok(Some(ApprovalOutcome::Resume { notice, message })) => {
                    Ok(SlashOutcome::Resume { notice, message })
                }
                Ok(Some(ApprovalOutcome::Done { notice })) => Ok(SlashOutcome::Handled(notice)),
                Ok(None) => Ok(SlashOutcome::Handled(format!(
                    "[{}] no pending approval {}",
                    cmd, args
                ))),
                Err(e) => Ok(SlashOutcome::Handled(format!("[{} failed: {}]", cmd, e))),
            }
        }
        "/answer" => {
            if args.is_empty() {
                return Ok(SlashOutcome::Handled(
                    "usage: /answer <id> <answer>".into(),
                ));
            }
            let (id, text) = match args.split_once(' ') {
                Some((i, t)) if !t.trim().is_empty() => (i.trim(), t.trim().to_string()),
                _ => {
                    return Ok(SlashOutcome::Handled(
                        "usage: /answer <id> <answer>  (multiple pending questions require the id)".into(),
                    ))
                }
            };
            match resolve_question(agent, id, &text).await {
                Ok(Some((notice, message))) => Ok(SlashOutcome::Resume { notice, message }),
                Ok(None) => Ok(SlashOutcome::Handled(format!(
                    "[/answer] no pending question {}",
                    id
                ))),
                Err(e) => Ok(SlashOutcome::Handled(format!("[answer failed: {}]", e))),
            }
        }
        "/cancel" => {
            if args.is_empty() {
                return Ok(SlashOutcome::Handled("usage: /cancel <id>".into()));
            }
            let id = args.trim();
            // 先尝试取消 pending question，再尝试审批
            if let Some(q) = agent.approval_gate.take_question(id).await {
                return Ok(SlashOutcome::Handled(format!(
                    "[cancelled question {}] {}",
                    id, q.question
                )));
            }
            if agent.approval_gate.take(id).await.is_some() {
                return Ok(SlashOutcome::Handled(format!("[cancelled approval {}]", id)));
            }
            Ok(SlashOutcome::Handled(format!("[/cancel] no pending {}", id)))
        }
        "/move" | "/cd" => {
            let arg = args.trim();
            // 无参数 / home / ~ / - ：快速恢复到原始（家目录）workspace，无需审批
            if arg.is_empty() || arg == "home" || arg == "~" || arg == "-" {
                let home = agent.workspace.clone();
                let current = agent.workspace_root.read().await.clone();
                if current == home {
                    return Ok(SlashOutcome::Handled(format!(
                        "workspace is already the home directory: {}",
                        home.display()
                    )));
                }
                agent.set_workspace(home.clone()).await;
                // /move 管 bound_dir：在线上回 home = 解绑（home 是默认态，不入库为绑定）
                let mut notice = format!(
                    "[restored to home workspace] {} (was: {})",
                    home.display(),
                    current.display()
                );
                if let Some(t) = agent.active_task.clone() {
                    let _ = agent.session_store.set_bound_path(agent.session_id, None);
                    agent.refresh_task_state().await;
                    notice.push_str(&format!(
                        "\n[scope] line \"{}\" unbound (was {})",
                        t.title,
                        t.bound_path
                            .map(|b| b.display().to_string())
                            .unwrap_or_else(|| "no dir".into())
                    ));
                }
                return Ok(SlashOutcome::Handled(notice));
            }
            match validate_move_target(args) {
                Ok(target) => {
                    let _id = agent
                        .approval_gate
                        .register(
                            "__move_workspace",
                            &json!({ "path": target.to_string_lossy() }),
                            "move",
                            "cli",
                            &agent.alias,
                            false,
                            Vec::new(),
                        )
                        .await;
                    let prompt = format_move_prompt(&target);
                    Ok(SlashOutcome::Handled(format!(
                        "[switch requested] {}",
                        prompt
                    )))
                }
                Err(e) => Ok(SlashOutcome::Handled(format!("[move failed: {}]", e))),
            }
        }
        "/archive" => {
            // 会话线模型收口（2026-09-11 定案）：主线恒一条，「换一页」= 消息级归档。
            // 与 WebUI archive-older 同一条 `archive_messages_before` 通路：搬移 N 天前
            // 的消息进归档桶，源线继续当活跃线，live context 零感知。无参默认 30 天。
            let days: i64 = if args.is_empty() {
                30
            } else {
                match args.parse::<i64>() {
                    Ok(n) if (1..=3650).contains(&n) => n,
                    _ => {
                        return Ok(SlashOutcome::Handled(
                            "usage: /archive <days> (1-3650, default 30)".into(),
                        ))
                    }
                }
            };
            let cutoff = (chrono::Utc::now() - chrono::Duration::days(days)).to_rfc3339();
            match agent
                .session_store
                .archive_messages_before(agent.session_id, &cutoff)
            {
                Ok(0) => Ok(SlashOutcome::Handled(format!(
                    "[no messages older than {} day(s) to archive]",
                    days
                ))),
                Ok(moved) => Ok(SlashOutcome::Handled(format!(
                    "[archived {} message(s) older than {} day(s) into an archived line — live context untouched]",
                    moved, days
                ))),
                Err(e) => Ok(SlashOutcome::Handled(format!("[archive failed: {}]", e))),
            }
        }
        // /session（原 /task，ADR-0031 2026-09-07 修订）：旧名保留为纯转发别名。
        // 只管历史记录与上下文回灌；目录作用域归 /move 管，两者对应关系靠 [scope] 提示。
        "/session" | "/task" => match args.trim() {
            // 无参 = 回通用线（ADR-0031 未决 2 定案）；看列表用 /sessions
            "" => switch_to_main(agent).await,
            // close = 归档当前任务线并回通用线
            "close" => {
                let cur = agent.active_task.as_ref().map(|t| t.title.clone());
                match cur {
                    Some(title) => {
                        agent.session_store.archive_session(agent.session_id)?;
                        // 归档即不可续写；切回通用线并回灌其尾部
                        match switch_to_main(agent).await {
                            Ok(SlashOutcome::Handled(msg)) => Ok(SlashOutcome::Handled(format!(
                                "[session \"{}\" archived]\n{}",
                                title, msg
                            ))),
                            other => other,
                        }
                    }
                    None => Ok(SlashOutcome::Handled(
                        "[not in a session line] usage: /session <name> | /session close | /session (back to main)"
                            .into(),
                    )),
                }
            }
            name => {
                let name = name.trim();
                // 已在同名任务线：幂等提示
                if agent.active_task.as_ref().map(|t| t.title.as_str()) == Some(name) {
                    return Ok(SlashOutcome::Handled(format!(
                        "[already in session \"{}\"]",
                        name
                    )));
                }
                match agent.session_store.find_open_task(name)? {
                    // 存在 → 切回并回灌该任务线尾部（ADR-0031 未决 5：不回灌则续做体验不成立）
                    Some(task_id) => {
                        let n =
                            switch_session(agent, task_id, TASK_BACKFILL_CHAR_BUDGET).await?;
                        Ok(SlashOutcome::Handled(format!(
                            "[switched to session \"{}\"] {} message(s) restored from this line\n{}",
                            name,
                            n,
                            scope_status_line(agent).await
                        )))
                    }
                    // 不存在 → 新建；回灌通用线尾部当 brief，任务不丢主线背景
                    None => {
                        let channel = agent
                            .session_store
                            .channel_of(agent.session_id)?
                            .unwrap_or_else(|| "cli".to_string());
                        // 绑定目录：当前工作目录在 home 之外时记录（"该线当前所在"，
                        // last-writer 语义，由 /move 维护；纯元数据，不参与审批判定）
                        let current_root = agent.workspace_root.read().await.clone();
                        let bound = if current_root != agent.workspace {
                            Some(current_root.to_string_lossy().to_string())
                        } else {
                            None
                        };
                        // 通用线尾部先取（仍处于旧 session 时取的是通用线自身的尾部）
                        let main_id = if agent.active_task.is_some() {
                            agent.session_store.latest_main_session()?
                        } else {
                            Some(agent.session_id)
                        };
                        let brief_n = match main_id {
                            Some(mid) => {
                                let msgs = agent
                                    .session_store
                                    .recent_messages_within_budget(
                                        mid,
                                        TASK_BACKFILL_CHAR_BUDGET,
                                    )
                                    .unwrap_or_default();
                                backfill_context(agent, msgs)
                            }
                            None => 0,
                        };
                        let task_id = agent.session_store.create_task_session(
                            &Uuid::new_v4().to_string(),
                            &channel,
                            name,
                            bound.as_deref(),
                        )?;
                        agent.session_id = task_id;
                        agent.context.summary = None;
                        agent.refresh_task_state().await;
                        Ok(SlashOutcome::Handled(format!(
                            "[new session \"{}\"{}] started; {} message(s) of main-line context carried over\n{}",
                            name,
                            bound
                                .as_ref()
                                .map(|b| format!(" (bound: {})", b))
                                .unwrap_or_default(),
                            brief_n,
                            scope_status_line(agent).await
                        )))
                    }
                }
            }
        },
        "/sessions" | "/tasks" => {
            let tasks = agent.session_store.list_open_tasks()?;
            if tasks.is_empty() {
                return Ok(SlashOutcome::Handled(
                    "[no open session lines] usage: /session <name> to start one".into(),
                ));
            }
            let active = agent.active_task.as_ref().map(|t| t.title.as_str());
            let mut out = String::from("open session lines:\n");
            for t in &tasks {
                let mark = if active == Some(t.title.as_str()) {
                    " *"
                } else {
                    ""
                };
                out.push_str(&format!(
                    "- {}{} — {} · {} · last activity {}\n",
                    t.title,
                    mark,
                    t.bound_path.as_deref().unwrap_or("(no bound dir)"),
                    t.channel,
                    t.last_activity
                ));
            }
            out.push_str("\n`/session <name>` to switch · `/session close` to archive the current one · `/session` to return to the main line");
            Ok(SlashOutcome::Handled(out))
        }
        "/btw" => {
            let q = args.trim();
            if q.is_empty() {
                return Ok(SlashOutcome::Handled(
                    "usage: /btw <question>  (side question: reads the current context but never writes to it)"
                        .into(),
                ));
            }
            // busy 语义由 channel 层保证：web 在 turn 运行中根本进不到 slash 分支（Busy），
            // CLI 运行中该命令被拦截提示；这里到达即 idle。
            match run_btw(agent, q).await {
                Ok(answer) => Ok(SlashOutcome::Handled(answer)),
                Err(e) => Ok(SlashOutcome::Handled(format!("[btw failed: {}]", e))),
            }
        }
        "/clear" => {
            agent.context.clear();
            agent.context.summary = None;
            // 会话线模型收口（2026-09-11 定案）：todo 定位短期小计划，与内存上下文
            // 同生命周期——主线 uuid 恒定，不清则清单永生。
            agent.tools.todo_store.clear_current();
            Ok(SlashOutcome::Handled("[context cleared (todo list cleared too)]".into()))
        }
        "/compact" => match agent.provider_for_compact().await {
            Some(p) => {
                let context_size = agent.context_size_now().await;
                match agent.context.compact(p.as_ref(), 6, context_size).await {
                    Ok(_) => Ok(SlashOutcome::Handled("[compacted]".into())),
                    Err(e) => Ok(SlashOutcome::Handled(format!("[compact failed: {}]", e))),
                }
            }
            None => Ok(SlashOutcome::Handled(
                "[compact failed: provider not configured]".into(),
            )),
        },
        "/memory-compact" => {
            // 先 compact_provider，否则主 provider；两者皆无则降级报错（ADR-0025 显式持久化压缩路径）
            let provider = match agent.compact_provider_snapshot().await {
                Some(p) => p,
                None => match agent.provider_snapshot().await {
                    Some(p) => p,
                    None => {
                        return Ok(SlashOutcome::Handled(
                            "[memory-compact failed: no provider configured; set [provider.default] or runtime.compact_model first]"
                                .into(),
                        ))
                    }
                },
            };
            // 操作对象跟随当前 agent 的写入目标（ADR-0032 T5）：任务实例压缩
            // 自己的实例 MEMORY，main 压缩主 MEMORY。
            let memory_path = match &agent.instance_name {
                Some(n) => {
                    let p = agent.workspace.join("instances").join(n).join("MEMORY.md");
                    if let Some(parent) = p.parent() {
                        tokio::fs::create_dir_all(parent).await.ok();
                    }
                    p
                }
                None => agent.workspace.join("MEMORY.md"),
            };
            let backup_dir = agent.workspace.join("backups");
            let tz = agent.timezone().await;
            // A0 写前留底（ADR-0033 L1）：workspace/backups 备份在家目录内、agent
            // 可触碰，不构成 agent 之外的留底；快照库（config_dir/snapshots/）才是。
            if let Some(guard) = &agent.asset_guard {
                guard
                    .snapshot_target(&memory_path, "before_memory_compact")
                    .await;
            }
            match compress_memory(&memory_path, provider.as_ref(), &backup_dir, &tz, None).await {
                Ok(report) => Ok(SlashOutcome::Handled(format!(
                    "[memory-compact] {report} (backup in workspace/backups/). Restart to apply in the running session."
                ))),
                Err(e) => Ok(SlashOutcome::Handled(format!(
                    "[memory-compact failed: {}]",
                    e
                ))),
            }
        }
        "/stats" => {
            // 文本部分（system/summary/history/状态栏/todo/env）+ tool definitions
            // （实际发送给 provider 的 tools JSON schema）合并估算，避免低估真实发送量。
            let tokens = agent.context.estimate_tokens();
            let tools_tokens = agent.tool_def_tokens();
            let total = tokens + tools_tokens;
            // 懒解析窗口（跟随活动 provider），不读构建期冻结基线（plan.md #F 残留）
            let context_size = agent.context_size_now().await;
            let threshold_tokens = (context_size as f64 * agent.context_threshold) as usize;
            let usage = if context_size > 0 {
                (total as f64 / context_size as f64 * 100.0) as u32
            } else {
                0
            };
            let summary_status = if agent.context.summary.is_some() {
                "yes"
            } else {
                "no"
            };
            // 工具分组计数：MCP 工具名为 `<server_id>__<tool_name>`，据此归类
            let tools_summary = {
                let mut builtin = 0usize;
                let mut mcp: HashMap<String, usize> = HashMap::new();
                for name in agent.tools.names() {
                    if let Some((server, _)) = name.split_once("__") {
                        *mcp.entry(server.to_string()).or_default() += 1;
                    } else {
                        builtin += 1;
                    }
                }
                let mcp_part = if mcp.is_empty() {
                    String::new()
                } else {
                    let mut servers: Vec<String> = mcp
                        .iter()
                        .map(|(s, n)| format!("{}: {}", s, n))
                        .collect();
                    servers.sort();
                    format!(" + {} mcp ({})", mcp.values().sum::<usize>(), servers.join(", "))
                };
                format!("{} builtin{}", builtin, mcp_part)
            };
            let info = format!(
                "context_size: {}\ncontext_threshold: {} ({} tokens)\n\
                 current tokens (est.): {} ({}% used, text {} + tools {})\n\
                 history msgs: {}
session_id: {}
summary: {}
tools: {}
\
                 compact_provider: {}",
                context_size,
                agent.context_threshold,
                threshold_tokens,
                total,
                usage,
                tokens,
                tools_tokens,
                agent.context.history.len(),
                agent.session_id,
                summary_status,
                tools_summary,
                if agent.compact_provider_snapshot().await.is_some() {
                    "configured"
                } else {
                    "fallback to main"
                },
            );
            Ok(SlashOutcome::Handled(info))
        }
        "/remember" => {
            if args.is_empty() {
                Ok(SlashOutcome::Handled("usage: /remember <text>".into()))
            } else if let Some(tool) = agent.tools.get("memory_write") {
                let _ = tool
                    .execute(&serde_json::json!({"entry": args}), "cli")
                    .await;
                Ok(SlashOutcome::Handled("[remembered]".into()))
            } else {
                Ok(SlashOutcome::Handled(
                    "[memory_write tool not registered]".into(),
                ))
            }
        }
        // P8：/models 是主名（模型目录），/providers 列连接注册表，/provider 留作
        // /models 的别名转发（肌肉记忆兜底；原两段式 ref 语义已随 P8 退役）。
        "/provider" | "/models" => {
            if args.is_empty() {
                Ok(SlashOutcome::Handled(list_providers(agent).await))
            } else {
                match switch_provider(agent, args).await {
                    Ok(msg) => Ok(SlashOutcome::Handled(msg)),
                    Err(e) => Ok(SlashOutcome::Handled(format!("[switch failed: {}]", e))),
                }
            }
        }
        "/providers" => Ok(SlashOutcome::Handled(list_registry(agent).await)),
        "/config" => {
            let context_size = agent.context_size_now().await;
            let info = format!(
                "context_threshold: {}\nmax_iterations: {}\ncontext_size: {}\nhistory msgs: {}\nsummary: {}\ntools: {:?}",
                agent.context_threshold,
                agent.max_iterations,
                context_size,
                agent.context.history.len(),
                agent.context.summary.is_some(),
                agent.tools.names()
            );
            Ok(SlashOutcome::Handled(info))
        }
        "/skill" => {
            // 技能管理：/skill list [--all] 查看已加载技能及 active 状态
            let args = args.trim();
            if args == "list" || args == "list --all" {
                let skills_dir = agent.config_dir.join("skills");
                let skills = crate::skill::loader::load_skills(&skills_dir);
                let show_all = args.contains("--all");
                if skills.is_empty() {
                    return Ok(SlashOutcome::Handled("[no skills found] run `llaia init` to seed examples".into()));
                }
                let mut out = String::from("skills:\n");
                for s in &skills {
                    if !show_all && !s.active { continue; }
                    let mark = if s.active { "✓" } else { "✗" };
                    out.push_str(&format!("{} {} — {} (path: {})\n", mark, s.name, s.description, s.path.display()));
                }
                if !show_all {
                    out.push_str("\nuse `/skill list --all` to show inactive skills");
                }
                return Ok(SlashOutcome::Handled(out));
            }
            Ok(SlashOutcome::Handled("usage: /skill list [--all]".into()))
        }
        "/env" => {
            // 手动刷新环境探测（P5 E1）：重探本机工具链并更新注入文本。
            let env_text = crate::envprobe::probe().await;
            agent.context.env_state = (!env_text.is_empty()).then_some(env_text);
            let cur = agent
                .context
                .env_state
                .clone()
                .unwrap_or_else(|| "[env] (none detected)".into());
            Ok(SlashOutcome::Handled(format!(
                "[env refreshed] {}",
                cur
            )))
        }
"/reasoning" => {
// P1（D1/D5）：规范档位 auto|none|low|medium|high|max，小写归一；
// legacy on/off 作别名（on→auto，off→none）。意图按能力声明求值三态回显：
// 生效 / 该模型不支持（拒收，不改设置）/ 通路被忽略（unknown 仍可设，回显提示）。
let arg = args.trim().to_ascii_lowercase();
let intent = match arg.as_str() {
"" => None,
"auto" | "on" => Some(crate::provider::ThinkingIntent::Auto),
"off" | "none" => Some(crate::provider::ThinkingIntent::None),
"low" => Some(crate::provider::ThinkingIntent::Level(
crate::provider::ThinkingLevel::Low,
)),
"medium" => Some(crate::provider::ThinkingIntent::Level(
crate::provider::ThinkingLevel::Medium,
)),
"high" => Some(crate::provider::ThinkingIntent::Level(
crate::provider::ThinkingLevel::High,
)),
"max" => Some(crate::provider::ThinkingIntent::Level(
crate::provider::ThinkingLevel::Max,
)),
other => {
return Ok(SlashOutcome::Handled(format!(
"[unknown arg '{}'] usage: /reasoning [auto|none|low|medium|high|max]",
other
)));
}
};
match intent {
// 无参：回显当前意图 × 能力
None => {
let cfg = agent.thinking_capability().await;
let echo = match crate::provider::evaluate_reasoning(agent.thinking_intent, cfg.as_ref())
{
Ok(s) => s,
Err(e) => format!("unsupported on this model: {e}"),
};
Ok(SlashOutcome::Handled(format!(
"[reasoning: {}] {}",
agent.thinking_intent.name(),
echo
)))
}
Some(i) => {
let cfg = agent.thinking_capability().await;
match crate::provider::evaluate_reasoning(i, cfg.as_ref()) {
Ok(echo) => {
agent.thinking_intent = i;
Ok(SlashOutcome::Handled(format!(
"[reasoning: {}] {echo}",
i.name()
)))
}
Err(e) => {
// D1：none 落在不支持关的模型上 → 报错，不静默降级
Ok(SlashOutcome::Handled(format!(
"[reasoning rejected: {e}]"
)))
}
}
}
}
}
        "/migrate-secrets" => {
            // 敏感信息 .env 自动化（P5 S1）：把 config.toml 里的明文敏感字段
            // 迁移到 .env（config 改为 ${VAR} 引用），保留注释。
            let config_path = agent.config_dir.join("config.toml");
            match crate::config::secrets::migrate_config_secrets(&config_path) {
                Ok(0) => Ok(SlashOutcome::Handled(
                    "[no plaintext secrets found] config.toml already uses ${VAR} refs".into(),
                )),
                Ok(n) => Ok(SlashOutcome::Handled(format!(
                    "[migrated {} secret(s) to {}] config.toml now uses ${{VAR}} references; restart serve for env expansion",
                    n,
                    agent.config_dir.join(".env").display()
                ))),
                Err(e) => Ok(SlashOutcome::Handled(format!(
                    "[migrate-secrets failed: {}]",
                    e
                ))),
            }
        }
        "/delegate-list" => {
            match &registry {
                Some(reg) => {
                    let tasks = reg.background_tasks.lock().unwrap_or_else(|e| e.into_inner());
                    if tasks.is_empty() {
                        Ok(SlashOutcome::Handled("[no background delegate tasks]".into()))
                    } else {
                        let mut s = String::from("background delegate tasks:\n");
                        for t in tasks.values() {
                            let secs = t.started.elapsed().as_secs();
                            s.push_str(&format!(
                                "- {} [{}] running {}s\n",
                                t.id,
                                t.agent_name,
                                secs
                            ));
                        }
                        Ok(SlashOutcome::Handled(s))
                    }
                }
                None => Ok(SlashOutcome::Handled(
                    "[delegate-list] no registry in this environment".into(),
                )),
            }
        }
        "/delegate-cancel" => {
            if args.is_empty() {
                Ok(SlashOutcome::Handled("usage: /delegate-cancel <id>".into()))
            } else {
                match &registry {
                    Some(reg) => {
                        let mut tasks = reg.background_tasks.lock().unwrap_or_else(|e| e.into_inner());
                        match tasks.remove(args) {
                            Some(t) => {
                                drop(tasks);
                                t.handle.abort();
                                Ok(SlashOutcome::Handled(format!(
                                    "[cancelled background task {}]",
                                    args
                                )))
                            }
                            None => Ok(SlashOutcome::Handled(format!(
                                "[delegate-cancel] no such task {}",
                                args
                            ))),
                        }
                    }
                    None => Ok(SlashOutcome::Handled(
                        "[delegate-cancel] no registry in this environment".into(),
                    )),
                }
            }
        }
        _ => Ok(SlashOutcome::Handled(format!("[unknown command: {}]", cmd))),
    }
}

/// 审批解析结果：区分「需要 continuation turn」与「仅展示即可」。
enum ApprovalOutcome {
    /// 展示 notice，并把 message 作为用户消息喂给模型续跑（如普通工具执行结果）。
    Resume { notice: String, message: String },
    /// 仅展示 notice，不触发 continuation（如 /move 切换目录——纯环境操作，
    /// 模型无需参与，避免其基于旧上下文在新目录里自行开始干活）。
    Done { notice: String },
}

/// 解析一条待确认审批：从门控取出 pending，按批准/拒绝决定执行与否。
///
/// - 普通工具：批准则 `execute_approved` 真正执行（workspace 白名单豁免），拒绝则返回拒绝提示。
/// - `__move_workspace`：批准则把 agent 工作目录切到目标，拒绝则不动。
///
/// 返回 `Some(Resume)` 时，调用方应启动一次 continuation turn，
/// 把 `message` 作为用户消息喂给模型，让其基于工具结果继续。
/// `__move_workspace` 返回 `Done`（仅展示切换结果，不续跑）。
async fn resolve_approval(
    agent: &mut Agent,
    id: &str,
    approve: bool,
    persistence: crate::security::GrantPersistence,
) -> Result<Option<ApprovalOutcome>> {
    let pending = agent.approval_gate.take(id).await;
    let pending = match pending {
        Some(p) => p,
        None => return Ok(None),
    };

    if pending.tool_name == "__move_workspace" {
        let notice = if approve {
            let target = validate_move_target(
                pending
                    .args
                    .get("path")
                    .and_then(|v| v.as_str())
                    .unwrap_or(""),
            )?;
            agent.set_workspace(target.clone()).await;
            // #B：批准过的目录登记为受信目录——之后 /move home 切走再回来、
            // 或切换期间触碰该目录内路径，均免审批（逃出全部受信范围的仍需审批）。
            // 持久化到 config_dir，重启后受信记录保留。
            agent.add_trusted_dir(target.clone()).await;
            let mut lines = vec![format!(
                "[switched working directory to {}] (trusted; persists across restarts)",
                target.display()
            )];
            // /move 管 bound_dir：线上自动维护该线绑定（last-writer，覆盖不静默）；
            // 主线不动 sqlite，但若有 open 线正绑着该目录，提示切过去（矩阵 5/6 分支）
            if let Some(t) = agent.active_task.clone() {
                let _ = agent
                    .session_store
                    .set_bound_path(agent.session_id, Some(&target.to_string_lossy()));
                agent.refresh_task_state().await;
                lines.push(match t.bound_path {
                    Some(old) if old != target => format!(
                        "[scope] line \"{}\" bound to {} (was {})",
                        t.title,
                        target.display(),
                        old.display()
                    ),
                    Some(_) => format!(
                        "[scope] line \"{}\" bound to {} (unchanged)",
                        t.title,
                        target.display()
                    ),
                    None => format!("[scope] line \"{}\" bound to {}", t.title, target.display()),
                });
            } else {
                match bound_line_tip(agent, &target) {
                    Some(tip) => lines.push(tip),
                    // ADR-0031 Q1：/move 到外部目录是"在该目录执行主线以外任务"的意图信号，
                    // 提示（不自动创建）绑定该目录的 session 线。
                    None => lines.push(
                        "tip: to run this as an isolated task with its own context, start one with `/session <name>`"
                            .to_string(),
                    ),
                }
            }
            lines.join("\n")
        } else {
            "[denied] working directory unchanged".to_string()
        };
        // 只回显切换结果，不把消息喂给模型：/move 是用户主动的环境操作，
        // 模型无需基于它续跑（否则会带着旧上下文在新目录里自行开始干活）。
        return Ok(Some(ApprovalOutcome::Done { notice }));
    }

    let tool = match agent.tools.get(&pending.tool_name) {
        Some(t) => t.clone(),
        None => {
            return Ok(Some(ApprovalOutcome::Done {
                notice: format!("[tool not found: {}]", pending.tool_name),
            }));
        }
    };

    // 作用域持久授权：批准且选择 session/always 时，把 pending 推导出的 grants
    // 写入 GrantStore（session 内存 / always 落盘 grants.json）。
    let mut remembered = false;
    if approve
        && persistence != crate::security::GrantPersistence::Once
        && !pending.grants.is_empty()
    {
        if let Some(grants) = agent.asset_guard.as_ref().and_then(|g| g.grants.as_deref()) {
            grants.add_many(&pending.grants, persistence);
            remembered = true;
        }
    }

    let result = if approve {
        // 批准豁免入口：terminal / file_* 跳过 workspace 白名单（ADR-0020：/ok 即
        // 执行真实操作），否则批准的越界操作会在执行层被二次拒绝、审批形同虚设。
        match tool
            .execute_approved(&pending.args, &pending.channel, None)
            .await
        {
            Ok(s) => s,
            Err(e) => format!("[error: {}]", e),
        }
    } else {
        // 拒绝：明确要求模型停止当前任务，而不是仅中性告知"被拒绝"。
        // 幂等提示词，防止模型换工具/换方案继续同一任务（见 /deny 反馈 bug）。
        // 不要求"静默结束回合"：听话的模型输出空回复会撞 Generation Guard 的
        // 空输出判退化，重试 hint 又与停止指令矛盾（2026-09-20 /deny 假阳性
        // 实测）。改为一句话确认收尾——合规响应非空，guard 不触发。
        format!(
            "The user denied execution of `{}`. This is an explicit stop signal: immediately stop the current task and do NOT retry this operation, attempt an alternative approach, or take any further steps. Reply with a one-sentence acknowledgment that the operation was cancelled, then wait for the user's new instructions.",
            pending.tool_name
        )
    };

    // 审计批准执行（P9 Phase 2 顺手收口）：/ok 路径此前绕过 execute_tool_calls、
    // 完全不过 audit.log（P3-a「记录所有 requires_confirm 调用」的漏网）。
    // terminal 网络命令同样按 L4 留痕口径附 reason=network=<prog>。
    if approve {
        if let Some(a) = &agent.audit {
            let network_marker = (pending.tool_name == "terminal")
                .then(|| pending.args.get("command").and_then(|v| v.as_str()))
                .flatten()
                .and_then(crate::path_guard::network_command_hit)
                .map(|prog| format!("network={prog}"));
            let outcome = if result.starts_with("[error:") {
                "error"
            } else {
                "ok"
            };
            let _ = a
                .write(
                    &agent.alias,
                    &pending.channel,
                    &pending.tool_name,
                    &pending.args.to_string(),
                    outcome,
                    network_marker.as_deref(),
                )
                .await;
        }
    }

    let notice = format!(
        "[{}] {}{}",
        if approve { "approved" } else { "denied" },
        pending.tool_name,
        if remembered {
            format!(" (remembered for {})", persistence.as_str())
        } else {
            String::new()
        }
    );
    // 裸结果会以 role='user' 落库，WebUI 会话回放里与真人发言无法区分（2026-09-11 用户反馈）。
    // 带标记前缀：人看得出这是工具结果，模型也能识别"这是执行产物而非用户新指令"
    // （与 /answer 的 "[The user answered ...]" 前缀同风格）。
    // 批准路径必须显式声明因果（2026-10-16 实测）：模型只看到 "[awaiting confirmation]"
    // 占位 + 突然出现的执行结果，会把"批准后执行"误读成"没等审批就跑了"（agent 据此
    // 对用户断言"审批闸门失效"，实际 audit.log 证明每次都先 blocked 后才 execute）。
    let message = if approve {
        format!(
            "[the user APPROVED pending approval {} via /ok — the tool result below comes from executing it now, not from an earlier unapproved run]\n[tool result: {}]\n{}",
            pending.id, pending.tool_name, result
        )
    } else {
        format!("[tool result: {}]\n{}", pending.tool_name, result)
    };
    Ok(Some(ApprovalOutcome::Resume { notice, message }))
}

/// 解析一条待回答问题：取出 pending question，把 text 作为用户回答，
/// 返回 Resume 让模型基于答案继续（与审批 resume 同路径）。
async fn resolve_question(
    agent: &mut Agent,
    id: &str,
    text: &str,
) -> Result<Option<(String, String)>> {
    let q = match agent.approval_gate.take_question(id).await {
        Some(q) => q,
        None => return Ok(None),
    };
    let notice = format!("[answered {}] {}", id, q.question);
    let message = format!(
        "[The user answered the question you asked]\nQuestion: {}\nAnswer: {}",
        q.question, text
    );
    Ok(Some((notice, message)))
}

// ---- ADR-0031 任务线：切线 / 回灌 ----

/// 切线回灌的字符预算（≈1500 token）：够带过最近的讨论脉络，又不会把
/// 通用线的大段历史整体搬进任务线（那会破坏任务隔离）。
/// pub(crate)：任务实例 spawn（`agent::instances::spawn_task_instance`）走同一口径回灌，
/// 避免"切线回灌 6000、spawn 回灌另一个数"的口径漂移。
pub(crate) const TASK_BACKFILL_CHAR_BUDGET: usize = 6000;

/// /btw 侧问读取主上下文的字符预算（快照仅用于回答，不进上下文）。
const BTW_CONTEXT_CHAR_BUDGET: usize = 6000;

/// `/session`（无参）/`/session close` 的回归路径：切到最近的通用线并回灌其尾部。
async fn switch_to_main(agent: &mut Agent) -> Result<SlashOutcome> {
    if agent.active_task.is_none() {
        return Ok(SlashOutcome::Handled(
            "[already on the main line] usage: /session <name> to enter a session line".into(),
        ));
    }
    let main_id = match agent.session_store.latest_main_session()? {
        Some(id) => id,
        None => {
            // 没有可用通用线（理论上少见）：新建一条
            let channel = agent
                .session_store
                .channel_of(agent.session_id)?
                .unwrap_or_else(|| "cli".to_string());
            agent
                .session_store
                .create_session(&Uuid::new_v4().to_string(), &channel)?
        }
    };
    let n = switch_session(agent, main_id, TASK_BACKFILL_CHAR_BUDGET).await?;
    Ok(SlashOutcome::Handled(format!(
        "[back to main line] {} message(s) restored from the main line\n{}",
        n,
        scope_status_line(agent).await
    )))
}

/// 提示矩阵的统一状态行（2026-09-07 session 定案）：报"线 ↔ 作用域"当前对应关系，
/// 失配附 /move 对齐 tip、无绑定附 /move 即绑定 tip、一致只报状态——框架摆事实，
/// 是否同步留给用户。`/session` 切线与 `/move` 落地的 notice 都拼这一行。
async fn scope_status_line(agent: &Agent) -> String {
    let root = agent.workspace_root.read().await.clone();
    match agent.active_task.as_ref() {
        Some(t) => match &t.bound_path {
            Some(b) if *b == root => {
                format!(
                    "[scope] line \"{}\" bound to {} · current scope matches",
                    t.title,
                    b.display()
                )
            }
            Some(b) => format!(
                "[scope] line \"{}\" bound to {} · current scope {} — tip: /move {} to align scope (optional)",
                t.title,
                b.display(),
                root.display(),
                b.display()
            ),
            None => format!(
                "[scope] line \"{}\" has no bound dir · current scope {} — tip: a /move inside this line will bind it",
                t.title,
                root.display()
            ),
        },
        None => format!("[scope] main line · current scope {}", root.display()),
    }
}

/// 主线 /move 落地时：若有 open 任务线正绑定该目录，提示切到对应线（矩阵第 5 分支）。
/// bound_path 与 target 均为 canonical 字符串（validate_move_target 保证），直接比对。
fn bound_line_tip(agent: &Agent, dir: &std::path::Path) -> Option<String> {
    let hits: Vec<String> = agent
        .session_store
        .list_open_tasks()
        .ok()?
        .into_iter()
        .filter(|t| {
            t.bound_path
                .as_deref()
                .map(std::path::PathBuf::from)
                .as_deref()
                == Some(dir)
        })
        .map(|t| t.title)
        .collect();
    if hits.is_empty() {
        return None;
    }
    Some(format!(
        "tip: {} bound here — /session {} to resume (optional)",
        if hits.len() == 1 {
            "a session line is".to_string()
        } else {
            format!("{} session lines are", hits.len())
        },
        hits.first()?,
    ))
}

/// 切换到目标 session 并回灌其 sqlite 尾部（ADR-0031 未决 5 定案）：
/// context.clear + 回灌目标线尾部（user/assistant 正文，按预算封顶不截半条）。
/// 切换必 clear → 回灌天然幂等，无需跨切换游标。
/// 返回回灌条数。
/// pub(crate)：任务实例 spawn 复用同一回灌通路（ADR-0032 T2）。
pub(crate) async fn switch_session(
    agent: &mut Agent,
    session_id: i64,
    char_budget: usize,
) -> Result<usize> {
    agent.session_id = session_id;
    agent.context.clear();
    agent.context.summary = None;
    let msgs = agent
        .session_store
        .recent_messages_within_budget(session_id, char_budget)
        .unwrap_or_default();
    let n = backfill_context(agent, msgs);
    agent.refresh_task_state().await;
    Ok(n)
}

/// WebUI chat 左侧栏切线结果（ADR-0031 的 WebUI 侧通路）。
pub struct WebLineSwitch {
    /// 切线 notice（含 [scope] 状态行），由前端以工具气泡展示。
    pub notice: String,
    /// 目标线尾部消息（时间正序，user/assistant/tool），供前端直接渲染对话气泡。
    /// assistant 带 reasoning（思考原文折叠块用）；tool 行是工具结果留底。
    pub backfill: Vec<WebBackfillMsg>,
}

/// 切线回灌的单条消息。模型侧回灌仍走 `backfill_context`（只取 user/assistant 正文，
/// 与此无关）；这里只服务前端回放，所以多带 reasoning 与 tool 行。
#[derive(serde::Serialize)]
pub struct WebBackfillMsg {
    pub role: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
}

/// WebUI chat 左侧栏切线入口：`target` = `"main"` 或任务线 session_uuid。
/// 复用 `/session` 的 switch_session / switch_to_main（上下文回灌逻辑完全一致）；
/// 差异点：点击切换是显式用户意图，切线后**同步**把工作目录切到该线的 bound_path
/// ——绑定目录此前必然经过 /move 审批才落库，这里无需二次审批；回主线则恢复
/// 家目录 scope（对齐 /move home 语义）。绑定目录已不存在时仍切（提示，不阻断）。
pub async fn switch_line_for_web(agent: &mut Agent, target: &str) -> Result<WebLineSwitch> {
    let mut notice;
    if target == "main" {
        match switch_to_main(agent).await? {
            SlashOutcome::Handled(m) => notice = m,
            _ => notice = String::new(),
        }
        let home = agent.workspace.clone();
        let root = agent.workspace_root.read().await.clone();
        if root != home {
            agent.set_workspace(home).await;
            notice.push_str("\n[scope] restored to home workspace");
        }
    } else {
        let Some((sid, row)) = agent.session_store.session_by_uuid(target).unwrap_or(None) else {
            anyhow::bail!("session not found: {}", target);
        };
        if row.state == "archived" {
            anyhow::bail!("session \"{}\" is archived and cannot be resumed", target);
        }
        let kind = agent
            .session_store
            .session_kind(sid)?
            .ok_or_else(|| anyhow::anyhow!("session not found: {}", target))?;
        if kind.kind != "task" {
            anyhow::bail!(
                "\"{}\" is a main line — use target \"main\" to switch to it",
                target
            );
        }
        let title = kind.title.clone().unwrap_or_else(|| target.to_string());
        let n = switch_session(agent, sid, TASK_BACKFILL_CHAR_BUDGET).await?;
        notice = format!(
            "[switched to session \"{}\"] {} message(s) restored",
            title, n
        );
        match &kind.bound_path {
            Some(b) => {
                let bound = std::path::PathBuf::from(b);
                let root = agent.workspace_root.read().await.clone();
                if root == bound {
                    notice.push_str(&format!(
                        "\n[scope] line \"{}\" bound to {} · current scope matches",
                        title, b
                    ));
                } else {
                    agent.set_workspace(bound).await;
                    notice.push_str(&format!("\n[scope] moved to bound dir {}", b));
                    if !std::path::Path::new(b).exists() {
                        notice.push_str(" (warning: directory does not exist on disk)");
                    }
                }
            }
            None => notice.push_str(&format!(
                "\n[scope] line \"{}\" has no bound dir · current scope unchanged",
                title
            )),
        }
    }
    // 切完线后读目标线尾部（时间正序），给前端直接渲染。
    // 带 tool 行与 reasoning：此前只回 user/assistant 正文，切线后 chat 页丢思考/工具
    // 信息（2026-09-11 用户反馈）；tool 结果落库是 Role::Tool 消息，直接透出即可。
    let backfill = agent
        .session_store
        .recent_messages_within_budget(agent.session_id, TASK_BACKFILL_CHAR_BUDGET)
        .unwrap_or_default()
        .into_iter()
        .filter(|m| m.role == "user" || m.role == "assistant" || m.role == "tool")
        .map(|m| WebBackfillMsg {
            role: m.role,
            content: m.content,
            reasoning: m.reasoning_content.filter(|r| !r.is_empty()),
        })
        .collect();
    Ok(WebLineSwitch { notice, backfill })
}

/// 把 sqlite 消息行装回内存 context（回灌）。只取 user/assistant 正文：
/// tool 消息的 tool_call_id 配对无法从 messages 表重建，硬塞会产生
/// 孤儿 tool 消息违反 OpenAI 协议（严格端点 400）。返回回灌条数。
/// pub(crate)：任务实例 spawn（`agent::instances::spawn_task_instance`）复用，
/// 保证「切线回灌」与「实例回灌」装回的口径完全一致（ADR-0032 T2）。
pub(crate) fn backfill_context(
    agent: &mut Agent,
    msgs: Vec<crate::memory::sqlite::MessageRow>,
) -> usize {
    let mut n = 0usize;
    for m in msgs {
        let msg = match m.role.as_str() {
            "user" => ChatMessage::user(m.content),
            "assistant" => ChatMessage::assistant(m.content),
            _ => continue, // system/tool 不回灌
        };
        if n == 0 {
            // 边界标记：让模型知道历史从何处恢复，不至于误以为是完整对话
            agent.context.push(ChatMessage::user(
                "[context restored: the most recent messages of this line follow]",
            ));
        }
        agent.context.push(msg);
        n += 1;
    }
    n
}

// ---- /btw 侧问（plan.md #H）----

/// 跑一次 /btw 侧问：锁内快照 context → 独立 provider 单轮调用（无工具、
/// 不经 handle_message_streaming、不写 context）→ 落 side_messages。
/// 自连上下文：拼入同进程内最近 2 组侧问 Q&A，追问无需重新交代背景。
/// 供 slash `/btw` 与 web 频道（Side 事件渲染）共用。
pub async fn run_btw(agent: &mut Agent, question: &str) -> Result<String> {
    let provider = match agent.compact_provider_snapshot().await {
        Some(p) => Some(p),
        None => agent.provider_snapshot().await,
    };
    let provider = provider.ok_or_else(|| anyhow::anyhow!("no provider configured"))?;

    // 快照：context 尾部（预算封顶，user/assistant 正文）+ 已有摘要
    let mut snapshot: Vec<ChatMessage> = Vec::new();
    if let Some(s) = &agent.context.summary {
        snapshot.push(ChatMessage::system(format!(
            "[Previous conversation summary]\n{}",
            s
        )));
    }
    let mut used = 0usize;
    for m in agent.context.history.iter().rev() {
        if m.role != Role::User && m.role != Role::Assistant {
            continue;
        }
        let t = m.content.as_text();
        if t.trim().is_empty() {
            continue;
        }
        let len = t.chars().count();
        if used + len > BTW_CONTEXT_CHAR_BUDGET && !snapshot.is_empty() {
            break;
        }
        used += len;
        snapshot.push(m.clone());
        if used >= BTW_CONTEXT_CHAR_BUDGET {
            break;
        }
    }
    snapshot.reverse();

    // 自连：最近 2 组侧问 Q&A（时间正序）
    let prior = agent
        .session_store
        .recent_side_messages(agent.session_id, 2)
        .unwrap_or_default();
    let prior = if prior.is_empty() {
        agent.btw_recent.clone()
    } else {
        prior
            .into_iter()
            .map(|r| (r.question, r.answer))
            .collect::<Vec<_>>()
    };

    let mut messages = vec![ChatMessage::system(
        "You are answering a quick side question the user asked while working on something else. \
         You can see a snapshot of the current conversation for context, but your answer will \
         NOT be added to it. Be concise and direct. Answer in the language of the question.",
    )];
    if !prior.is_empty() {
        let mut p = String::from("[earlier side questions in this process]\n");
        for (q, a) in &prior {
            p.push_str(&format!("Q: {}\nA: {}\n", q, a));
        }
        messages.push(ChatMessage::user(p));
    }
    if !snapshot.is_empty() {
        messages.push(ChatMessage::user(
            "[conversation snapshot (read-only)]".to_string(),
        ));
        messages.extend(snapshot);
    }
    messages.push(ChatMessage::user(question.to_string()));

    let req = ChatRequest {
        messages: &messages,
        tools: None,
        thinking: Some(crate::provider::ThinkingIntent::None),
    };
    let resp = provider.chat(&req).await?;
    let answer = resp
        .text
        .filter(|t| !t.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("empty answer"))?;

    // 落库（独立表，不进 messages/FTS）+ 更新进程内自连缓存（cap 2）
    if let Err(e) = agent
        .session_store
        .add_side_message(agent.session_id, question, &answer)
    {
        tracing::warn!(error = %e, "persist side_message failed");
    }
    agent
        .btw_recent
        .push((question.to_string(), answer.clone()));
    let cap = 2;
    if agent.btw_recent.len() > cap {
        let drop_n = agent.btw_recent.len() - cap;
        agent.btw_recent.drain(..drop_n);
    }
    Ok(answer)
}

// ---- /steer 前缀解析（channel 层共用，plan.md #I）----

/// 识别 `/steer <msg>` 前缀（大小写不敏感）。返回 `Some(rest)`：
/// - rest 非空 → 插话内容；
/// - rest 为空 → 用户只敲了 `/steer`（channel 层给 usage 提示）。
///
/// idle 时 channel 层对非空 rest 做「降级为普通消息」处理（对齐 OpenClaw）。
pub fn split_steer(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    if lower == "/steer" {
        return Some("");
    }
    let rest = lower
        .strip_prefix("/steer ")
        .or_else(|| lower.strip_prefix("/steer\t"))?;
    // 原文对应切片（保留原始大小写）
    Some(&trimmed[trimmed.len() - rest.len()..])
}

/// 把模型目录中所有**已启用**的 **chat** 条目 id 排序成列表，作为 `/provider <序号>` 的索引基准。
/// `enabled = false` 的模型不进列表也不占序号（`enabled` 只管可发现性）；非 chat 条目
/// （tts/image）不可作为对话模型，同样不进列表。显式写 `/provider <model_id>` 仍可切换，
/// 见 `model_from_ref`。
pub fn flatten_model_refs(config: &Config) -> Vec<String> {
    let mut ids: Vec<&String> = config
        .models
        .iter()
        .filter(|(_, m)| m.enabled && m.kind == ModelKind::Chat)
        .map(|(id, _)| id)
        .collect();
    ids.sort();
    ids.into_iter().cloned().collect()
}

/// `/provider`：列出模型目录，当前模型标 `*`。
///
/// 行格式紧凑成 `序号. id @provider`，服务端 model 名与 id 不同才补 `(model)`——
/// 目录允许不同 provider 挂同名 model，所以 provider 必须显式可见；
/// kind 不打印（列表只收 kind = chat，逐行相同是纯噪声）。
async fn list_providers(agent: &Agent) -> String {
    // 必须在拿 live_config 读锁**之前**取：current_model_ref 内部也要读同一把锁，
    // tokio RwLock write-preferring，锁内重入读有死锁风险。
    let current_ref = agent.current_model_ref().await;
    let current_label = match agent.provider_snapshot().await {
        Some(p) => p.label(),
        None => String::new(),
    };
    let live_arc = agent.live_config();
    let live = live_arc.read().await;
    let refs = flatten_model_refs(&live);
    if refs.is_empty() {
        if live.models.is_empty() {
            return "no models configured — add [model.<id>] entries to config.toml".into();
        }
        return "no enabled models — every catalog entry has enabled = false ([model.<id>].enabled)"
            .into();
    }
    let mut out = String::from("models:\n");
    let mut current_listed = false;
    for (i, r) in refs.iter().enumerate() {
        let entry = &live.models[r];
        let mark = if current_ref.as_deref() == Some(r.as_str()) {
            current_listed = true;
            " *"
        } else {
            ""
        };
        let server_model = if entry.model == *r {
            String::new()
        } else {
            format!(" ({})", entry.model)
        };
        out.push_str(&format!(
            "{}. {} @{}{}{}\n",
            i + 1,
            r,
            entry.provider,
            server_model,
            mark,
        ));
    }
    // 当前模型本身被 enabled = false 隐藏（或已从目录移除）时上面不会有 `*`——
    // 不说明的话像模型丢了
    if !current_listed {
        let hint = current_ref
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| Some(current_label).filter(|s| !s.is_empty()));
        if let Some(h) = hint {
            out.push_str(&format!(
                "(current model '{h}' is not listed: enabled = false or kind != \"chat\". \
                 /provider [--temp] <model_id> still switches to it explicitly)\n"
            ));
        }
    }
    out.push_str("usage: /provider [--temp] <num> | /provider [--temp] <model_id>");
    out.push_str("   (default persists to [agent].model; --temp switches in memory only)");
    out
}

/// `/providers`：列出连接注册表（llm family + service family 分列）。
async fn list_registry(agent: &Agent) -> String {
    let live_arc = agent.live_config();
    let live = live_arc.read().await;
    if live.provider.is_empty() {
        return "no providers configured".into();
    }
    let mut ids: Vec<&String> = live.provider.keys().collect();
    ids.sort();
    let mut out = String::from("providers (connection registry):\n");
    for id in ids {
        let p = &live.provider[id];
        let family = if p.is_service() { "service" } else { "llm" };
        let hosted: Vec<&String> = live
            .models
            .iter()
            .filter(|(_, m)| m.provider == *id)
            .map(|(mid, _)| mid)
            .collect();
        out.push_str(&format!(
            "- {} (type={}, {} family) → models: {}\n",
            id,
            p.effective_type(),
            family,
            if hosted.is_empty() {
                "(none)".into()
            } else {
                hosted
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        ));
    }
    out.push_str("usage: /models to browse the model catalog; /provider <model_id> to switch");
    out
}

/// `/provider <n>` 或 `/provider <model_id>`：切换到指定模型。
///
/// **默认持久化**：把新模型写进 `[agent.<alias>].model`（config.toml）并同步内存
/// `live_config`，重启/WebUI 保存后仍保持。若要纯临时试跑不落地，用 `--temp`：
/// `/provider --temp <n|model_id>`（仅内存切换，重启即回落到 config 值）。
///
/// 走 build_provider_chain 而非 model_from_ref：保留 [agent.<alias>].fallback 降级链，
/// 否则切换后 FallbackProvider 被裸替换丢失（回归见 test_provider_switch_preserves_fallback_chain）。
async fn switch_provider(agent: &mut Agent, arg: &str) -> Result<String> {
    let (persist, sel) = parse_switch_arg(arg);
    let live_arc = agent.live_config();
    let (model_ref, provider) = {
        let live = live_arc.read().await;
        let refs = flatten_model_refs(&live);
        let model_ref = if let Ok(n) = sel.parse::<usize>() {
            refs.get(
                n.checked_sub(1)
                    .ok_or_else(|| anyhow::anyhow!("index starts at 1"))?,
            )
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("index {} out of range (1-{})", n, refs.len()))?
        } else {
            sel.to_string()
        };
        let fallback = live
            .agent
            .get(&agent.alias)
            .map(|a| a.fallback.clone())
            .unwrap_or_default();
        let provider = crate::provider::build_provider_chain(&model_ref, &fallback, &live)?
            .ok_or_else(|| anyhow::anyhow!("provider unavailable"))?;
        (model_ref, provider)
    };
    if persist {
        // 先同步内存 live_config（serve 模式共享，保证后续枚举/索引与磁盘一致）
        {
            let mut w = live_arc.write().await;
            if let Some(a) = w.agent.get_mut(&agent.alias) {
                a.model = model_ref.clone();
            }
        }
        // 磁盘写 best-effort：失败仅 warn 降级为纯内存切换（不中断切换本身）
        let config_path = agent.config_dir.join("config.toml");
        if let Err(e) = persist_agent_model(&config_path, &agent.alias, &model_ref) {
            tracing::warn!(
                error = %e,
                alias = %agent.alias,
                model = %model_ref,
                "persist agent.model to config.toml failed; keeping in-memory switch only"
            );
        }
    }
    agent.reload_provider(Some(provider)).await;
    // 记录切换到的目录 id：`reload_provider` 会清空该记录（热保存以配置为准），
    // 所以必须在其后写入。`--temp` 也写——`/provider` 的 `*` 要跟随实际生效的模型。
    agent.set_active_model_ref(model_ref.as_str()).await;
    tracing::info!(model = %model_ref, persist, "provider switched at runtime");
    let suffix = if persist { "" } else { " (temporary)" };
    // 默认持久化保持既有消息格式 `[switched to X]`，临时切换追加 `(temporary)` 标注。
    let mut msg = format!("[switched to {}{}]", model_ref, suffix);
    // P1-7：切换后重估思考意图——新模型可能不支持当前 /reasoning 设置。
    // 不改用户设置（意图是显式意愿），只提示生效态变化，请求层会短路不发参数。
    if agent.thinking_intent != crate::provider::ThinkingIntent::Auto {
        let cap = agent.thinking_capability().await;
        if let Err(e) = crate::provider::evaluate_reasoning(agent.thinking_intent, cap.as_ref()) {
            msg.push_str(&format!(
                "\n[note] /reasoning {} is no longer effective on this model: {e}",
                agent.thinking_intent.name()
            ));
        }
    }
    Ok(msg)
}

/// 解析 `/provider` 参数：`--temp <sel>` 临时切换（不写 config），其余默认持久化。
/// 返回 `(persist, selector)`；selector 为序号或 model 目录 id。
fn parse_switch_arg(arg: &str) -> (bool, &str) {
    let arg = arg.trim();
    match arg.strip_prefix("--temp ") {
        Some(rest) => (false, rest.trim()),
        None => (true, arg),
    }
}

/// 用 toml_edit 定点改 `[agent.<alias>].model`，保留磁盘上其余段落与注释。
fn persist_agent_model(config_path: &std::path::Path, alias: &str, model_ref: &str) -> Result<()> {
    let text = std::fs::read_to_string(config_path)?;
    let mut doc = text
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e| anyhow::anyhow!("parse config.toml: {}", e))?;
    // 确保 `[agent]` 与 `[agent.<alias>]` 表存在，再定点写入 model
    let agent_tbl = doc
        .entry("agent")
        .or_insert(toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_mut()
        .ok_or_else(|| anyhow::anyhow!("[agent] in config.toml is not a table"))?;
    let alias_tbl = agent_tbl
        .entry(alias)
        .or_insert(toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_mut()
        .ok_or_else(|| anyhow::anyhow!("[agent.{}] in config.toml is not a table", alias))?;
    alias_tbl.insert("model", toml_edit::value(model_ref));
    std::fs::write(config_path, doc.to_string())?;
    Ok(())
}

// ---- ADR-0032 T3：/session 家族的实例层接管 ----

/// `/session` 切线 = 频道附着换绑（idle 检查 + spawn/复用 + 旧实例 dormant 化），
/// 不再原地改写当前 agent 的 session_id/context——实例的 Agent 与 session 线
/// 一一钉死，切线即换实例。`/sessions` 列实例（活跃 + dormant 线标注）。
///
/// 在各 channel 的 slash 分发点、**取 agent 锁之前**调用（busy 判定用 try_lock，
/// 持锁后调用会误判 busy）。返回 `None` 表示本命令不归实例层管——非 /session
/// 家族，或实例层未激活（无 main 实例：旧测试与 WebUI T7 前的通路）——调用方
/// 继续走 `try_handle` 的原地切线语义。
pub async fn try_session_command(
    line: &str,
    registry: &Arc<AgentRegistry>,
    channel: &str,
) -> Option<Result<SlashOutcome>> {
    let trimmed = line.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let (cmd, args) = match trimmed.split_once(' ') {
        Some((c, a)) => (c, a.trim()),
        None => (trimmed, ""),
    };
    let cmd = cmd.to_ascii_lowercase();
    if !matches!(cmd.as_str(), "/session" | "/task" | "/sessions" | "/tasks") {
        return None;
    }
    // 实例层未激活（main 实例未注册）→ 退回 try_handle 原地切线
    registry.instances.get("main").await.as_ref()?;
    Some(session_instance_command(&cmd, args, registry, channel).await)
}

/// /session 切走后处理旧实例：task 实例尝试 dormant 化（此刻本频道已换绑走；
/// busy / 有 WebUI 订阅 / 仍被其它频道附着时保留存活，不阻塞切线）。
/// 返回附加到 notice 的说明行。
async fn detach_instance(
    registry: &Arc<AgentRegistry>,
    cur: &Arc<crate::agent::instances::InstanceHandle>,
) -> String {
    if cur.kind != crate::agent::instances::InstanceKind::Task {
        return String::new();
    }
    match registry.instances.dormantize(&cur.name).await {
        Ok(()) => format!("\n[instance \"{}\" released]", cur.name),
        Err(e) => format!("\n[instance \"{}\" kept alive: {}]", cur.name, e),
    }
}

async fn session_instance_command(
    cmd: &str,
    args: &str,
    registry: &Arc<AgentRegistry>,
    channel: &str,
) -> Result<SlashOutcome> {
    use crate::agent::instances::InstanceKind;
    let cur = registry.instances.attached(channel).await;
    match cmd {
        // /sessions：列活跃实例（main 置顶、标注 idle/busy 与附着）+ dormant 线
        "/sessions" | "/tasks" => {
            let instances = registry.instances.list().await;
            let open = registry.main.lock().await.session_store.list_open_tasks()?;
            let mut out = String::from("instances:\n");
            for h in &instances {
                let state = if h.is_idle().await { "idle" } else { "busy" };
                let mark = if h.name == cur.name { " *" } else { "" };
                let bound = h
                    .bound_path
                    .as_ref()
                    .map(|p| format!(" · bound {}", p.display()))
                    .unwrap_or_default();
                let kind = match h.kind {
                    InstanceKind::Main => "main",
                    InstanceKind::Task => "task",
                };
                out.push_str(&format!(
                    "- ({kind}) {name}{mark} — {state}{bound}\n",
                    kind = kind,
                    name = h.name,
                    mark = mark,
                    state = state,
                    bound = bound
                ));
            }
            let mut dormant = Vec::new();
            for t in open {
                if registry.instances.get(&t.title).await.is_none() {
                    dormant.push(t);
                }
            }
            if !dormant.is_empty() {
                out.push_str("dormant session lines (use /session <name> to spawn):\n");
                for t in dormant {
                    out.push_str(&format!(
                        "- {} — bound {} · last activity {}\n",
                        t.title,
                        t.bound_path.as_deref().unwrap_or("-"),
                        t.last_activity
                    ));
                }
            }
            Ok(SlashOutcome::Handled(out))
        }
        _ => {
            match args {
                // 无参 = 回 main 实例
                "" => {
                    if cur.kind == InstanceKind::Main {
                        return Ok(SlashOutcome::Handled(
                            "[already on the main instance] usage: /session <name> to enter a session line"
                                .into(),
                        ));
                    }
                    registry.instances.attach(channel, "main").await?;
                    let extra = detach_instance(registry, &cur).await;
                    Ok(SlashOutcome::Handled(format!(
                        "[back to main instance]{}",
                        extra
                    )))
                }
                // close = 归档当前任务线 + 回 main + dormant
                "close" => {
                    if cur.kind == InstanceKind::Main {
                        return Ok(SlashOutcome::Handled(
                            "[not in a session line] usage: /session <name> | /session close | /session (back to main)"
                                .into(),
                        ));
                    }
                    if let Some(reason) = cur.busy_reason().await {
                        return Ok(SlashOutcome::Handled(format!(
                            "[busy: instance \"{}\" is {} — finish it or /stop, /cancel before closing]",
                            cur.name, reason
                        )));
                    }
                    registry
                        .main
                        .lock()
                        .await
                        .session_store
                        .archive_session(cur.session_id)?;
                    registry.instances.attach(channel, "main").await?;
                    let extra = detach_instance(registry, &cur).await;
                    Ok(SlashOutcome::Handled(format!(
                        "[session \"{}\" archived]\n[back to main instance]{}",
                        cur.name, extra
                    )))
                }
                name => {
                    if name == cur.name {
                        return Ok(SlashOutcome::Handled(format!(
                            "[already in session \"{}\"]",
                            name
                        )));
                    }
                    // 当前实例必须 idle（try_lock 判定：运行中 / 等回答 / 等审批都拒切）
                    if let Some(reason) = cur.busy_reason().await {
                        return Ok(SlashOutcome::Handled(format!(
                            "[busy: instance \"{}\" is {} — finish it or /stop, /cancel before switching]",
                            cur.name, reason
                        )));
                    }
                    // 目标实例已存在且 busy → 拒绝（它正在被别的频道/面板使用）
                    if let Some(t) = registry.instances.get(name).await {
                        if let Some(reason) = t.busy_reason().await {
                            return Ok(SlashOutcome::Handled(format!(
                                "[busy: instance \"{}\" is {} — try again later]",
                                name, reason
                            )));
                        }
                    }
                    // spawn（幂等：已活跃直接复用）→ 换绑 → 旧实例 dormant
                    let (h, backfilled) = {
                        let main_g = registry.main.lock().await;
                        crate::agent::instances::spawn_task_instance(
                            &main_g,
                            &registry.instances,
                            name,
                        )
                        .await?
                    };
                    registry.instances.attach(channel, name).await?;
                    let extra = detach_instance(registry, &cur).await;
                    Ok(SlashOutcome::Handled(format!(
                        "[switched to instance \"{}\"] {} message(s) restored from this line{}",
                        h.name, backfilled, extra
                    )))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Agent;
    use crate::config::{AgentConfig, ModelEntry, ProviderConfig};
    use crate::memory::sqlite::SessionStore;
    use crate::provider::{ChatRequest, ChatResponse, Provider, StreamEvent};
    use async_trait::async_trait;
    use futures_util::stream::BoxStream;
    use std::sync::Arc;

    struct LabelProvider(String);

    #[async_trait]
    impl Provider for LabelProvider {
        async fn chat(&self, _req: &ChatRequest<'_>) -> Result<ChatResponse> {
            Ok(ChatResponse::default())
        }
        async fn chat_stream(&self, _req: &ChatRequest<'_>) -> BoxStream<'_, Result<StreamEvent>> {
            Box::pin(futures_util::stream::empty())
        }
        fn native_tool_calling(&self) -> bool {
            true
        }
        fn label(&self) -> String {
            self.0.clone()
        }
    }

    /// run_btw 用：chat() 返回固定文本
    struct AnswerProvider(&'static str);
    #[async_trait]
    impl Provider for AnswerProvider {
        async fn chat(&self, _req: &ChatRequest<'_>) -> Result<ChatResponse> {
            Ok(ChatResponse {
                text: Some(self.0.to_string()),
                tool_calls: vec![],
                usage: None,
                finish_reason: None,
                reasoning: None,
            })
        }
        async fn chat_stream(&self, _req: &ChatRequest<'_>) -> BoxStream<'_, Result<StreamEvent>> {
            Box::pin(futures_util::stream::empty())
        }
        fn native_tool_calling(&self) -> bool {
            true
        }
    }

    fn test_config() -> Config {
        let mut config = Config::default_for_workspace("/tmp/llaia-test");
        config.provider.insert(
            "b".into(),
            ProviderConfig {
                provider_type: "openai_compatible".into(),
                base_url: "http://localhost:8080/v1".into(),
                api_key: String::new(),
                platform: None,
                compat: None,
            },
        );
        config.provider.insert(
            "a".into(),
            ProviderConfig {
                provider_type: "openai_compatible".into(),
                base_url: "http://localhost:8081/v1".into(),
                api_key: String::new(),
                platform: None,
                compat: None,
            },
        );
        config.models.insert(
            "small".into(),
            ModelEntry {
                provider: "b".into(),
                model: "small-model".into(),
                kind: crate::config::ModelKind::Chat,
                enabled: true,
                context_size: None,
                max_tokens: None,
                native_tool_calling: Some(true),
                thinking: None,
                size: None,
                capabilities: Vec::new(),
            },
        );
        config.models.insert(
            "big".into(),
            ModelEntry {
                provider: "a".into(),
                model: "big-model".into(),
                kind: crate::config::ModelKind::Chat,
                enabled: true,
                context_size: None,
                max_tokens: None,
                native_tool_calling: Some(true),
                thinking: None,
                size: None,
                capabilities: Vec::new(),
            },
        );
        config.agent.insert(
            "main".into(),
            AgentConfig {
                model: "big".into(),
                soul: None,
                user: None,
                memory: None,
                denied_tools: vec![],
                delegate_timeout: 120,
                fallback: vec![],
                memory_token_budget: crate::config::default_memory_token_budget(),
            },
        );
        config
    }

    async fn test_agent(config: Config) -> Agent {
        test_agent_at(config, "/tmp/llaia-test").await
    }

    async fn test_agent_at(config: Config, config_dir: &str) -> Agent {
        let store = SessionStore::open_in_memory().unwrap();
        let sid = store.create_session("test", "test").unwrap();
        Agent::new(
            &config,
            Some(Arc::new(LabelProvider("big-model".into()))),
            None,
            None,
            Arc::new(crate::agent::runner::ToolRegistry::new()),
            Arc::new(store),
            sid,
            "sys".into(),
            8192,
            "/tmp/llaia-test/workspace".into(),
            std::sync::Arc::new(tokio::sync::RwLock::new(std::path::PathBuf::from(
                "/tmp/llaia-test/workspace",
            ))),
            std::sync::Arc::new(tokio::sync::RwLock::new(Vec::new())),
            config_dir.into(),
            true,
            "main".into(),
            None,
        )
        .await
    }

    #[test]
    fn test_flatten_model_refs_sorted() {
        // default_for_workspace 自带 default.qwen，加上测试插入的 big/small
        let refs = flatten_model_refs(&test_config());
        assert_eq!(refs, vec!["big", "qwen", "small"]);
    }

    #[test]
    fn test_flatten_model_refs_hides_disabled() {
        // enabled = false 的模型不进列表、也不占 /provider <序号> 的位置
        let mut cfg = test_config();
        cfg.models.get_mut("big").unwrap().enabled = false;
        assert_eq!(flatten_model_refs(&cfg), vec!["qwen", "small"]);
    }

    #[test]
    fn test_flatten_model_refs_only_chat() {
        // tts/image 条目不可作为对话模型，不进列表、不占序号
        let mut cfg = test_config();
        let mut entry = cfg.models.get("small").unwrap().clone();
        entry.kind = crate::config::ModelKind::Tts;
        cfg.models.insert("speaker".into(), entry);
        assert_eq!(flatten_model_refs(&cfg), vec!["big", "qwen", "small"]);
    }

    #[tokio::test]
    async fn test_provider_list_marks_current() {
        let agent = test_agent(test_config()).await;
        let out = list_providers(&agent).await;
        assert!(out.contains("1. big @a (big-model) *"), "{out}");
        assert!(out.contains("small @b (small-model)"), "{out}");
        assert!(!out.contains("small @b (small-model) *"));
        // 当前模型在列表里时不该有「not listed」补充说明
        assert!(!out.contains("is not listed"));
    }

    #[tokio::test]
    async fn test_provider_list_marks_only_current_when_model_name_shared() {
        // 目录允许不同 provider 挂同名服务端模型（openai/gpt-4o vs openrouter/openai/gpt-4o）：
        // `*` 必须按条目 id 判定，按 model 名比对会同时点亮两行
        let mut cfg = test_config();
        let mut twin = cfg.models.get("big").unwrap().clone();
        twin.provider = "b".into();
        cfg.models.insert("big-twin".into(), twin);
        let agent = test_agent(cfg).await;
        let out = list_providers(&agent).await;
        assert!(out.contains("big @a (big-model) *"), "{out}");
        assert!(out.contains("big-twin @b (big-model)"), "{out}");
        assert!(!out.contains("big-twin @b (big-model) *"), "{out}");
    }

    #[tokio::test]
    async fn test_provider_list_notes_hidden_current() {
        // 把 main 正在用的模型关掉：列表里没有它，也就没有 `*`——必须说明，否则像模型丢了
        let mut cfg = test_config();
        cfg.models.get_mut("big").unwrap().enabled = false;
        let agent = test_agent(cfg).await;
        let out = list_providers(&agent).await;
        assert!(!out.contains("big @a"), "disabled 模型不进列表");
        assert!(
            out.contains("current model 'big' is not listed: enabled = false"),
            "missing hidden-current note:\n{out}"
        );
    }

    #[tokio::test]
    async fn test_provider_switch_by_index_and_ref() {
        let mut agent = test_agent(test_config()).await;

        // 按序号切换（fixture 含 default.qwen，排序后 1=big 2=qwen 3=small）
        let msg = switch_provider(&mut agent, "2").await.unwrap();
        assert_eq!(msg, "[switched to qwen]");
        let p = agent.provider_snapshot().await.unwrap();
        assert_eq!(p.label(), "qwen2.5:7b");

        // 按 ref 切换
        let msg = switch_provider(&mut agent, "big").await.unwrap();
        assert_eq!(msg, "[switched to big]");
        let p = agent.provider_snapshot().await.unwrap();
        assert_eq!(p.label(), "big-model");
    }

    #[tokio::test]
    async fn test_provider_switch_invalid() {
        let mut agent = test_agent(test_config()).await;
        assert!(switch_provider(&mut agent, "9").await.is_err());
        assert!(switch_provider(&mut agent, "0").await.is_err());
        assert!(switch_provider(&mut agent, "nope").await.is_err());
        // 切换失败不动现有 provider
        let p = agent.provider_snapshot().await.unwrap();
        assert_eq!(p.label(), "big-model");
    }

    #[tokio::test]
    async fn test_provider_switch_preserves_fallback_chain() {
        // 回归：bug 版本 switch_provider 用 model_from_ref 裸替换，
        // [agent.main].fallback 降级链被丢弃（kind 变回 "provider"）。
        let mut config = test_config();
        config.agent.get_mut("main").unwrap().fallback = vec!["small".into()];
        let mut agent = test_agent(config).await;
        let msg = switch_provider(&mut agent, "big").await.unwrap();
        assert_eq!(msg, "[switched to big]");
        let p = agent.provider_snapshot().await.unwrap();
        assert_eq!(p.label(), "big-model");
        // 链必须保留：FallbackProvider kind == "fallback"
        assert_eq!(p.kind(), "fallback");
    }

    #[tokio::test]
    async fn test_provider_switch_without_fallback_is_bare() {
        // 未配置 fallback 时不包链（保持裸 provider，行为与旧版一致）
        let mut agent = test_agent(test_config()).await;
        switch_provider(&mut agent, "big").await.unwrap();
        let p = agent.provider_snapshot().await.unwrap();
        assert_eq!(p.kind(), "provider");
    }

    #[tokio::test]
    async fn test_provider_list_star_follows_temp_switch() {
        // `--temp` 不落盘：`*` 必须跟随运行时记录（active_model_ref），而非配置值
        let mut agent = test_agent(test_config()).await;
        switch_provider(&mut agent, "--temp 2").await.unwrap();
        let out = list_providers(&agent).await;
        assert!(!out.contains("big @a (big-model) *"), "{out}");
        assert_eq!(
            out.lines().filter(|l| l.ends_with(" *")).count(),
            1,
            "exactly one row must be starred:\n{out}"
        );
    }

    #[tokio::test]
    async fn test_provider_switch_temp_does_not_persist() {
        let mut agent = test_agent(test_config()).await;
        let msg = switch_provider(&mut agent, "--temp 1").await.unwrap();
        assert_eq!(msg, "[switched to big (temporary)]");
        let p = agent.provider_snapshot().await.unwrap();
        assert_eq!(p.label(), "big-model");
        // live_config 保持原 [agent.main].model（"big"），未被动过
        let model = agent
            .live_config()
            .read()
            .await
            .agent
            .get("main")
            .unwrap()
            .model
            .clone();
        assert_eq!(model, "big");
    }

    #[tokio::test]
    async fn test_provider_switch_persists_to_config_file() {
        // 默认（非 --temp）应把新模型写进 config.toml 的 [agent.<alias>].model，并同步内存 live_config
        let cfg = test_config();
        let dir = std::env::temp_dir().join(format!("llaia-switch-persist-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("config.toml");
        std::fs::write(&config_path, toml::to_string(&cfg).unwrap()).unwrap();

        let mut agent = test_agent_at(cfg, &dir.to_string_lossy()).await;
        // fixture 含 default.qwen，排序后序号 2 = qwen（P8 一元 ref）
        let msg = switch_provider(&mut agent, "2").await.unwrap();
        assert_eq!(msg, "[switched to qwen]");
        let p = agent.provider_snapshot().await.unwrap();
        assert_eq!(p.label(), "qwen2.5:7b");

        // 内存 live_config 已同步为新模型
        let model = agent
            .live_config()
            .read()
            .await
            .agent
            .get("main")
            .unwrap()
            .model
            .clone();
        assert_eq!(model, "qwen");

        // 磁盘 config.toml 已定点更新（保留其余字段，仅 [agent.main].model 变化）
        let disk = std::fs::read_to_string(&config_path).unwrap();
        let doc: toml_edit::DocumentMut = disk.parse().unwrap();
        assert_eq!(doc["agent"]["main"]["model"].as_str(), Some("qwen"));

        // 清理临时目录
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_split_steer() {
        assert_eq!(split_steer("/steer 加上 X"), Some("加上 X"));
        assert_eq!(
            split_steer("  /STEER  保持大小写 Msg"),
            Some(" 保持大小写 Msg")
        );
        assert_eq!(split_steer("/steer"), Some(""));
        assert_eq!(split_steer("/steered"), None);
        assert_eq!(split_steer("hello /steer"), None);
        assert_eq!(split_steer("/other"), None);
    }

    #[tokio::test]
    async fn test_web_line_switch_main_task_and_bound_dir() {
        let mut agent = test_agent(test_config()).await;
        let main_sid = agent.session_id;
        agent
            .session_store
            .append_message(main_sid, &Role::User, "主线问题")
            .unwrap();
        agent
            .session_store
            .append_message(main_sid, &Role::Assistant, "主线回答")
            .unwrap();
        agent.context.clear();

        // 建任务线（/session 通路），并在任务线内落一条消息
        let _ = try_handle("/session 整理", &mut agent, None).await.unwrap();
        let task_sid = agent.session_id;
        assert_ne!(task_sid, main_sid);
        agent
            .session_store
            .append_message(task_sid, &Role::User, "任务内消息")
            .unwrap();

        // web 切回主线：回主线 + 回灌主线尾部（不含任务内消息）
        let r = switch_line_for_web(&mut agent, "main").await.unwrap();
        assert_eq!(agent.session_id, main_sid);
        assert!(agent.active_task.is_none());
        assert!(r.notice.contains("[back to main line]"), "{}", r.notice);
        let contents: Vec<&str> = r.backfill.iter().map(|m| m.content.as_str()).collect();
        assert!(contents.contains(&"主线问题"));
        assert!(!contents.iter().any(|c| c.contains("任务内消息")));

        // web 按 uuid 切回任务线：回灌任务线尾部 + 线名进 notice
        let uuid = agent.session_store.session_uuid(task_sid).unwrap().unwrap();
        let r = switch_line_for_web(&mut agent, &uuid).await.unwrap();
        assert_eq!(agent.session_id, task_sid);
        assert!(r.notice.contains("整理"), "{}", r.notice);
        // 任务线建在 home 上（无 bound dir）→ scope 不动
        assert!(r.notice.contains("has no bound dir"), "{}", r.notice);
        assert!(r.backfill.iter().any(|m| m.content == "任务内消息"));

        // 幂等：目标线不存在时报错；main 线 uuid 不能走任务线分支
        assert!(switch_line_for_web(&mut agent, "no-such-uuid")
            .await
            .is_err());
        let main_uuid = agent.session_store.session_uuid(main_sid).unwrap().unwrap();
        assert!(switch_line_for_web(&mut agent, &main_uuid).await.is_err());
    }

    /// /ok 批准后的工具结果必须带 "[tool result: <name>]" 标记：此前裸结果按 role='user'
    /// 落库，WebUI 会话回放里与真人发言无法区分（2026-09-11 用户反馈）。
    #[tokio::test]
    async fn test_ok_approval_result_is_labeled() {
        struct NoteTool;
        #[async_trait::async_trait]
        impl crate::tools::Tool for NoteTool {
            fn name(&self) -> &str {
                "note"
            }
            fn description(&self) -> &str {
                "test tool"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            async fn execute(
                &self,
                _args: &serde_json::Value,
                _channel: &str,
            ) -> anyhow::Result<String> {
                Ok("did the thing".into())
            }
        }
        let mut agent = test_agent(test_config()).await;
        agent.tools.register(std::sync::Arc::new(NoteTool));
        // 裸 /ok 自动选最旧一条待审批，注册返回的 id 无需引用
        let _id = agent
            .approval_gate
            .register(
                "note",
                &serde_json::json!({}),
                "call-1",
                "web",
                "main",
                true,
                Vec::new(),
            )
            .await;
        let out = try_handle("/ok", &mut agent, None).await.unwrap();
        match out {
            SlashOutcome::Resume { notice, message } => {
                assert!(notice.contains("approved"), "{}", notice);
                assert!(
                    message.starts_with("[the user APPROVED pending approval ap"),
                    "message should declare the approval provenance: {}",
                    message
                );
                assert!(message.contains("[tool result: note]"), "{}", message);
                assert!(message.contains("did the thing"), "{}", message);
            }
            other => panic!("unexpected outcome: {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_ok_scope_persists_grant() {
        struct NoteTool;
        #[async_trait::async_trait]
        impl crate::tools::Tool for NoteTool {
            fn name(&self) -> &str {
                "note"
            }
            fn description(&self) -> &str {
                "test tool"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            async fn execute(
                &self,
                _args: &serde_json::Value,
                _channel: &str,
            ) -> anyhow::Result<String> {
                Ok("did the thing".into())
            }
        }
        let grants = crate::security::GrantStore::in_memory();
        let mut agent = test_agent(test_config()).await;
        agent.asset_guard = Some(std::sync::Arc::new(crate::security::GuardCtx {
            store: None,
            home: "/tmp/llaia-test/workspace".into(),
            root: "/tmp/llaia-test/snapshots".into(),
            config_dir: "/tmp/llaia-test".into(),
            grants: Some(grants.clone()),
        }));
        agent.tools.register(std::sync::Arc::new(NoteTool));
        let grant = crate::security::Grant::Tool {
            name: "note".into(),
        };

        // once：不记忆
        let id = agent
            .approval_gate
            .register(
                "note",
                &serde_json::json!({}),
                "call-1",
                "web",
                "main",
                true,
                vec![grant.clone()],
            )
            .await;
        let out = try_handle(&format!("/ok {id}"), &mut agent, None)
            .await
            .unwrap();
        assert!(matches!(out, SlashOutcome::Resume { .. }));
        assert!(!grants.permits_tool("note"));

        // always：记录并持久（内存 store 里可查）
        let id = agent
            .approval_gate
            .register(
                "note",
                &serde_json::json!({}),
                "call-2",
                "web",
                "main",
                true,
                vec![grant.clone()],
            )
            .await;
        let out = try_handle(&format!("/ok {id} always"), &mut agent, None)
            .await
            .unwrap();
        match out {
            SlashOutcome::Resume { notice, .. } => {
                assert!(notice.contains("remembered for always"), "{notice}")
            }
            other => panic!("unexpected outcome: {:?}", other),
        }
        assert!(grants.permits_tool("note"));
    }

    #[tokio::test]
    async fn test_web_line_switch_moves_to_bound_dir() {
        let mut agent = test_agent(test_config()).await;
        // 直接落一条带 bound_path 的任务线（目录真实存在）
        let dir = tempfile::tempdir().unwrap();
        let task_sid = agent
            .session_store
            .create_task_session(
                "uuid-bound",
                "web",
                "绑定线",
                Some(dir.path().to_string_lossy().as_ref()),
            )
            .unwrap();
        agent
            .session_store
            .append_message(task_sid, &Role::User, "绑定线消息")
            .unwrap();

        let r = switch_line_for_web(&mut agent, "uuid-bound").await.unwrap();
        assert_eq!(agent.session_id, task_sid);
        assert!(r.notice.contains("moved to bound dir"), "{}", r.notice);
        let root = agent.workspace_root.read().await.clone();
        assert_eq!(root, dir.path());

        // 回主线：scope 恢复家目录
        let r = switch_line_for_web(&mut agent, "main").await.unwrap();
        assert!(
            r.notice.contains("restored to home workspace"),
            "{}",
            r.notice
        );
        let root = agent.workspace_root.read().await.clone();
        assert_eq!(root, agent.workspace);
        assert!(agent.active_task.is_none());
    }

    #[tokio::test]
    async fn test_task_switch_backfill_and_archive() {
        let mut agent = test_agent(test_config()).await;
        // 通用线攒一些消息
        let main_sid = agent.session_id;
        agent
            .session_store
            .append_message(main_sid, &Role::User, "主线问题")
            .unwrap();
        agent
            .session_store
            .append_message(main_sid, &Role::Assistant, "主线回答")
            .unwrap();
        agent.context.clear();

        // /session 整理：新任务线 + 回灌通用线尾部当 brief（home 上开线 = 无绑定，矩阵第 3 分支）
        let out = try_handle("/session 整理", &mut agent, None).await.unwrap();
        match out {
            SlashOutcome::Handled(msg) => {
                assert!(msg.contains("[new session \"整理\"]"), "{}", msg);
                assert!(
                    msg.contains("[scope] line \"整理\" has no bound dir"),
                    "{}",
                    msg
                );
            }
            other => panic!("unexpected outcome: {:?}", other),
        }
        assert!(agent.active_task.is_some());
        let task_sid = agent.session_id;
        assert_ne!(task_sid, main_sid);
        // 回灌：标记 + 主线两条
        let texts: Vec<String> = agent
            .context
            .history
            .iter()
            .map(|m| m.content.as_text())
            .collect();
        assert!(texts.iter().any(|t| t.contains("context restored")));
        assert!(texts.iter().any(|t| t == "主线问题"));
        assert!(texts.iter().any(|t| t == "主线回答"));
        // task_state 注入
        agent.refresh_task_state().await;
        assert!(agent
            .context
            .task_state
            .as_deref()
            .unwrap()
            .contains("整理"));

        // 任务线内落消息
        agent
            .session_store
            .append_message(task_sid, &Role::User, "任务内消息")
            .unwrap();

        // /sessions 列表含该任务线（别名 /tasks 冒烟同臂转发）
        let out = try_handle("/sessions", &mut agent, None).await.unwrap();
        match out {
            SlashOutcome::Handled(msg) => assert!(msg.contains("整理"), "{}", msg),
            other => panic!("unexpected outcome: {:?}", other),
        }
        let out = try_handle("/tasks", &mut agent, None).await.unwrap();
        assert!(matches!(&out, SlashOutcome::Handled(m) if m.contains("整理")));

        // /session 无参：回通用线并回灌通用线尾部（不含任务内消息）
        let out = try_handle("/session", &mut agent, None).await.unwrap();
        match out {
            SlashOutcome::Handled(msg) => assert!(msg.contains("[back to main line]"), "{}", msg),
            other => panic!("unexpected outcome: {:?}", other),
        }
        assert_eq!(agent.session_id, main_sid);
        assert!(agent.active_task.is_none());
        assert!(agent.context.task_state.is_none());
        let texts: Vec<String> = agent
            .context
            .history
            .iter()
            .map(|m| m.content.as_text())
            .collect();
        assert!(texts.iter().any(|t| t == "主线问题"));
        assert!(!texts.iter().any(|t| t == "任务内消息"));

        // /task 整理（别名顺手冒烟）：切回任务线，回灌其尾部（含任务内消息），带 [scope] 行
        let out = try_handle("/task 整理", &mut agent, None).await.unwrap();
        match out {
            SlashOutcome::Handled(msg) => {
                assert!(msg.contains("[switched to session \"整理\"]"), "{}", msg);
                assert!(msg.contains("[scope]"), "{}", msg);
            }
            other => panic!("unexpected outcome: {:?}", other),
        }
        assert_eq!(agent.session_id, task_sid);
        let texts: Vec<String> = agent
            .context
            .history
            .iter()
            .map(|m| m.content.as_text())
            .collect();
        assert!(texts.iter().any(|t| t == "任务内消息"));

        // /session close：归档 + 回通用线；归档后不可再切回
        let out = try_handle("/session close", &mut agent, None)
            .await
            .unwrap();
        match out {
            SlashOutcome::Handled(msg) => {
                assert!(msg.contains("[session \"整理\" archived]"), "{}", msg)
            }
            other => panic!("unexpected outcome: {:?}", other),
        }
        assert_eq!(agent.session_id, main_sid);
        assert_eq!(agent.session_store.find_open_task("整理").unwrap(), None);
        // 同名再建：新建一条全新任务线（不复用归档）
        try_handle("/session 整理", &mut agent, None).await.unwrap();
        assert_ne!(agent.session_id, task_sid);
    }

    /// 会话线模型收口（2026-09-11）：/archive 换一页 + /clear 连带清 todo。
    #[tokio::test]
    async fn test_archive_noop_and_clear_todo() {
        let mut agent = test_agent(test_config()).await;

        // /archive：刚写的消息不会被 30 天 cutoff 命中 → no-op 分支
        //（真搬移语义由 sqlite::test_archive_messages_before 覆盖）
        agent
            .session_store
            .append_message(agent.session_id, &Role::User, "fresh")
            .unwrap();
        let out = try_handle("/archive 30", &mut agent, None).await.unwrap();
        match out {
            SlashOutcome::Handled(msg) => {
                assert!(msg.contains("no messages older than 30 day(s)"), "{}", msg)
            }
            other => panic!("unexpected outcome: {:?}", other),
        }
        // 无参默认 30 天
        let out = try_handle("/archive", &mut agent, None).await.unwrap();
        assert!(
            matches!(&out, SlashOutcome::Handled(m) if m.contains("no messages older than 30 day(s)")),
            "{:?}",
            out
        );
        // 参数越界 / 非数字 → usage，不碰存储
        for bad in ["/archive 0", "/archive 9999", "/archive abc"] {
            let out = try_handle(bad, &mut agent, None).await.unwrap();
            assert!(
                matches!(&out, SlashOutcome::Handled(m) if m.contains("usage: /archive")),
                "{} -> {:?}",
                bad,
                out
            );
        }

        // /clear 连带清 todo：换上带 workspace 的 TodoStore（生产装配即替换 registry.todo_store）
        let dir = tempfile::tempdir().unwrap();
        let mut registry = crate::agent::runner::ToolRegistry::new();
        registry.todo_store =
            std::sync::Arc::new(crate::tools::todo::TodoStore::new(dir.path().to_path_buf()));
        agent.tools = std::sync::Arc::new(registry);
        let uuid = agent
            .session_store
            .session_uuid(agent.session_id)
            .unwrap()
            .unwrap();
        agent.tools.todo_store.set_current_session(&uuid);
        agent.tools.todo_store.add("step one").unwrap();
        assert!(!agent.tools.todo_store.list().unwrap().is_empty());
        let out = try_handle("/clear", &mut agent, None).await.unwrap();
        match out {
            SlashOutcome::Handled(msg) => {
                assert!(msg.contains("todo list cleared"), "{}", msg)
            }
            other => panic!("unexpected outcome: {:?}", other),
        }
        assert!(agent.tools.todo_store.list().unwrap().is_empty());
        assert!(!dir
            .path()
            .join("todos")
            .join(format!("{uuid}.json"))
            .exists());
    }

    async fn test_agent_with_provider(provider: Arc<dyn Provider>) -> Agent {
        let store = SessionStore::open_in_memory().unwrap();
        let sid = store.create_session("test", "test").unwrap();
        Agent::new(
            &test_config(),
            Some(provider),
            None,
            None,
            Arc::new(crate::agent::runner::ToolRegistry::new()),
            Arc::new(store),
            sid,
            "sys".into(),
            8192,
            "/tmp/llaia-test/workspace".into(),
            std::sync::Arc::new(tokio::sync::RwLock::new(std::path::PathBuf::from(
                "/tmp/llaia-test/workspace",
            ))),
            std::sync::Arc::new(tokio::sync::RwLock::new(Vec::new())),
            "/tmp/llaia-test".into(),
            true,
            "main".into(),
            None,
        )
        .await
    }

    #[tokio::test]
    async fn test_btw_answers_without_polluting_context() {
        let mut agent = test_agent_with_provider(Arc::new(AnswerProvider("侧问答案"))).await;
        // 主上下文已有对话
        agent.context.push(ChatMessage::user("主线问题"));
        agent.context.push(ChatMessage::assistant("主线回答"));
        let history_len = agent.context.history.len();

        let answer = run_btw(&mut agent, "顺带一问").await.unwrap();
        assert_eq!(answer, "侧问答案");
        // 零污染：history 不变
        assert_eq!(agent.context.history.len(), history_len);
        // 落 side_messages 独立表（不在 messages）
        let rows = agent
            .session_store
            .recent_side_messages(agent.session_id, 5)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].question, "顺带一问");
        assert_eq!(rows[0].answer, "侧问答案");
        assert!(agent
            .session_store
            .recent_messages(agent.session_id, 10)
            .unwrap()
            .is_empty());
        // 自连缓存
        assert_eq!(agent.btw_recent.len(), 1);

        // 追问：再次 /btw，自连上下文生效（缓存 cap 2）
        run_btw(&mut agent, "追问").await.unwrap();
        assert_eq!(agent.btw_recent.len(), 2);
        run_btw(&mut agent, "再追问").await.unwrap();
        assert_eq!(agent.btw_recent.len(), 2);
        assert_eq!(agent.btw_recent[1].0, "再追问");
    }

    #[tokio::test]
    async fn test_btw_carries_recent_side_qa() {
        // 自连：第二次调用的 prompt 应包含第一次的问答文本
        // （用记录请求的 provider 验证）
        use std::sync::Mutex as StdMutex;
        struct RecordingProvider {
            seen: StdMutex<Vec<String>>,
        }
        #[async_trait]
        impl Provider for RecordingProvider {
            async fn chat(&self, req: &ChatRequest<'_>) -> Result<ChatResponse> {
                let dump = req
                    .messages
                    .iter()
                    .map(|m| m.content.as_text())
                    .collect::<Vec<_>>()
                    .join("\n");
                self.seen
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(dump);
                Ok(ChatResponse {
                    text: Some("答".into()),
                    tool_calls: vec![],
                    usage: None,
                    finish_reason: None,
                    reasoning: None,
                })
            }
            async fn chat_stream(
                &self,
                _req: &ChatRequest<'_>,
            ) -> BoxStream<'_, Result<StreamEvent>> {
                Box::pin(futures_util::stream::empty())
            }
            fn native_tool_calling(&self) -> bool {
                true
            }
        }
        let seen = Arc::new(RecordingProvider {
            seen: StdMutex::new(Vec::new()),
        });
        let mut agent = test_agent_with_provider(seen.clone()).await;
        agent.context.push(ChatMessage::user("主线话题"));
        run_btw(&mut agent, "第一问").await.unwrap();
        run_btw(&mut agent, "第二问").await.unwrap();
        let calls = seen.seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(calls.len(), 2);
        // 第二次调用包含第一问的问答 + 主线快照 + 第二问本身
        assert!(calls[1].contains("Q: 第一问"));
        assert!(calls[1].contains("主线话题"));
        assert!(calls[1].contains("第二问"));
    }

    // ---- ADR-0032 T3：/session 实例层接管 ----

    use crate::agent::instances::InstanceKind;

    /// 构造激活实例层的 registry（main 包装为 Main 实例）。
    async fn test_instance_registry() -> Arc<AgentRegistry> {
        let agent = test_agent(test_config()).await;
        let sid = agent.session_id;
        let ws = agent.workspace.clone();
        let registry = Arc::new(AgentRegistry::new(
            Arc::new(tokio::sync::Mutex::new(agent)),
            ws,
        ));
        registry
            .instances
            .register_main(registry.main.clone(), sid)
            .await;
        registry
    }

    #[tokio::test]
    async fn test_session_switch_rejected_when_not_idle() {
        let registry = test_instance_registry().await;

        // 先正常切到 foo
        let out = try_session_command("/session foo", &registry, "cli")
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(out, SlashOutcome::Handled(_)));
        assert_eq!(registry.instances.attached("cli").await.name, "foo");

        // foo 的 gate 挂 pending question → 切线必须被拒
        let gate = registry
            .instances
            .get("foo")
            .await
            .unwrap()
            .agent
            .lock()
            .await
            .approval_gate
            .clone();
        gate.register_question("q?", None, "cli", "foo", 0).await;

        let out = try_session_command("/session bar", &registry, "cli")
            .await
            .unwrap()
            .unwrap();
        match out {
            SlashOutcome::Handled(msg) => {
                assert!(msg.contains("[busy:"), "拒绝提示应含 busy 标记: {}", msg);
                assert!(msg.contains("waiting for an answer"), "{}", msg);
            }
            other => panic!("unexpected outcome: {:?}", other),
        }
        // 附着不变
        assert_eq!(registry.instances.attached("cli").await.name, "foo");
    }

    #[tokio::test]
    async fn test_session_switch_rebinds_attachment() {
        let registry = test_instance_registry().await;

        // idle → /session foo：spawn + 换绑
        let out = try_session_command("/session foo", &registry, "cli")
            .await
            .unwrap()
            .unwrap();
        match out {
            SlashOutcome::Handled(msg) => {
                assert!(msg.contains("switched to instance \"foo\""), "{}", msg);
            }
            other => panic!("unexpected outcome: {:?}", other),
        }
        let foo = registry.instances.get("foo").await.unwrap();
        assert_eq!(foo.kind, InstanceKind::Task);
        // main 不被 dormant
        assert!(registry.instances.get("main").await.is_some());

        // 回 main：旧实例 dormant 化（无订阅者、无其它附着）
        let out = try_session_command("/session", &registry, "cli")
            .await
            .unwrap()
            .unwrap();
        match out {
            SlashOutcome::Handled(msg) => {
                assert!(msg.contains("back to main instance"), "{}", msg);
                assert!(msg.contains("released"), "{}", msg);
            }
            other => panic!("unexpected outcome: {:?}", other),
        }
        assert_eq!(registry.instances.attached("cli").await.name, "main");
        assert!(
            registry.instances.get("foo").await.is_none(),
            "dormant 后句柄应移除"
        );
        // session 线留在 sqlite，可重新 spawn
        assert!(registry
            .main
            .lock()
            .await
            .session_store
            .find_open_task("foo")
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn test_session_close_archives_and_dormants() {
        let registry = test_instance_registry().await;

        try_session_command("/session foo", &registry, "cli")
            .await
            .unwrap()
            .unwrap();
        let foo_sid = registry.instances.get("foo").await.unwrap().session_id;

        let out = try_session_command("/session close", &registry, "cli")
            .await
            .unwrap()
            .unwrap();
        match out {
            SlashOutcome::Handled(msg) => {
                assert!(msg.contains("archived"), "{}", msg);
            }
            other => panic!("unexpected outcome: {:?}", other),
        }
        assert_eq!(registry.instances.attached("cli").await.name, "main");
        assert!(registry.instances.get("foo").await.is_none());
        // 线已归档：find_open_task 不再命中
        assert!(registry
            .main
            .lock()
            .await
            .session_store
            .find_open_task("foo")
            .unwrap()
            .is_none());
        let _ = foo_sid;
    }

    #[tokio::test]
    async fn test_session_busy_guard_blocks_close() {
        let registry = test_instance_registry().await;
        try_session_command("/session foo", &registry, "cli")
            .await
            .unwrap()
            .unwrap();
        // 模拟 in-flight 回合：持有 foo 的 agent 锁
        let foo = registry.instances.get("foo").await.unwrap();
        let _g = foo.agent.lock().await;
        let out = try_session_command("/session close", &registry, "cli")
            .await
            .unwrap()
            .unwrap();
        match out {
            SlashOutcome::Handled(msg) => {
                assert!(msg.contains("[busy:"), "{}", msg);
                assert!(msg.contains("running a turn"), "{}", msg);
            }
            other => panic!("unexpected outcome: {:?}", other),
        }
        // 附着不变（close 被拒后仍附着 foo）
        assert_eq!(registry.instances.attached("cli").await.name, "foo");
    }

    #[tokio::test]
    async fn test_sessions_lists_instances_and_dormant_lines() {
        let registry = test_instance_registry().await;
        // 预置一条 dormant 线（sqlite 有、实例无）
        registry
            .main
            .lock()
            .await
            .session_store
            .create_task_session("uuid-dormant", "web", "sleepy", None)
            .unwrap();

        let out = try_session_command("/sessions", &registry, "cli")
            .await
            .unwrap()
            .unwrap();
        match out {
            SlashOutcome::Handled(msg) => {
                assert!(msg.contains("(main) main"), "{}", msg);
                assert!(msg.contains("dormant session lines"), "{}", msg);
                assert!(msg.contains("sleepy"), "{}", msg);
            }
            other => panic!("unexpected outcome: {:?}", other),
        }
    }

    /// 非实例层场景（无 main 实例）→ try_session_command 返回 None，退回 try_handle。
    #[tokio::test]
    async fn test_session_command_falls_back_without_instance_layer() {
        let agent = test_agent(test_config()).await;
        let sid = agent.session_id;
        let ws = agent.workspace.clone();
        let registry = Arc::new(AgentRegistry::new(
            Arc::new(tokio::sync::Mutex::new(agent)),
            ws,
        ));
        // 未 register_main：实例层未激活
        let r = try_session_command("/session foo", &registry, "cli").await;
        assert!(r.is_none(), "实例层未激活必须返回 None");
        let _ = sid;
    }
}
