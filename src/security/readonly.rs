//! 只读命令分类（read-only downgrade）。
//!
//! 目标：越出 workspace 的 **只读** 文件访问不再逐次审批，降为审计留痕；
//! 任何可能写文件的命令仍走原有审批 / T3 / Delete Guard 闸门。
//!
//! 保守原则（误判方向永远选安全侧）：
//! - 白名单制：只认明确只读的程序；未知程序一律判写（走审批）；
//! - 有输出重定向（除 `/dev/null`、`NUL`、fd 复制 `2>&1`）判写；
//! - 解释器 / shell 包装 / `$()` / 反引号 / 进程替换 / 管道喂 shell 判写；
//! - `find -delete`、`find -exec`、`find -fprint*`、`sort -o`、`tree -o`、`rg --pre`、
//!   `git` 写子命令等已知带副作用形态判写；
//! - 多段命令（`&&`/`;`/管道）要求每一段都只读。
//!
//! 误判代价：只读命令被当作写操作 → 回到原审批路径，不影响安全。
//!
//! 根递归收紧（2026-12-26 `find /` 挂死事故）：递归扫描文件系统根 / 盘符根 /
//! 家目录根（`find /`、`grep -r ... /`、`ls -R /e`、`du /`、`rg /`、`tree /`，
//! 以及经 `cd /` 后对 `.` / 相对路径的递归）不再判只读，回落审批路径；
//! 具名子目录（`find /e/apps ...`、`grep -rn foo /outside`）维持免审。
//! 同一标准也覆盖 `/proc`、`/sys` 等伪文件系统根（MSYS 的 `/proc/registry`
//! 句柄泄漏正是本机卡死点）。

use crate::path_guard;

/// 命令是否可判定为纯只读（所有段均只读、无写重定向、无动态执行构造）。
pub fn is_readonly_command(command: &str) -> bool {
    if !redirections_safe(command) {
        return false;
    }
    if command.contains("$(")
        || command.contains('`')
        || command.contains(">(")
        || command.contains("<(")
        || command.contains("|&")
        || has_shell_expansion(command)
    {
        return false;
    }
    let mut any = false;
    // 跟踪 `cd` 后的当前目录是否为根：`cd / && find .` 的 find 也按根递归处理
    let mut cwd_is_root = false;
    for seg in path_guard::split_command_segments(command) {
        let tokens = path_guard::command_tokens(&seg);
        let mut idx = 0;
        while idx < tokens.len() && path_guard::is_env_assignment(&tokens[idx]) {
            idx += 1;
        }
        if idx >= tokens.len() {
            continue;
        }
        any = true;
        let prog = normalize_prog(&tokens[idx]);
        let args = &tokens[idx + 1..];
        if matches!(prog.as_str(), "cd" | "pushd") {
            cwd_is_root = cd_target_is_root(args, cwd_is_root);
            continue;
        }
        if !segment_is_readonly(&prog, args) {
            return false;
        }
        if segment_scans_root(&prog, args, cwd_is_root) {
            return false;
        }
    }
    any
}

/// shell 变量展开（`$VAR` / `${VAR}` / `%VAR%`）会让静态路径判定失真，保守判写。
fn has_shell_expansion(command: &str) -> bool {
    let bytes = command.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'$' {
            if let Some(&n) = bytes.get(i + 1) {
                if n.is_ascii_alphabetic() || n == b'{' || n == b'_' {
                    return true;
                }
            }
        }
        if b == b'%' {
            if let Some(rest) = command.get(i + 1..) {
                if let Some(end) = rest.find('%') {
                    let name = &rest[..end];
                    if !name.is_empty()
                        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// 重定向扫描：引号外出现的 `>`/`>>` 只允许目标为 null 设备或 fd 复制。
/// 输入重定向 `<` 只读，放行（`<>` 会被后续 `>` 捕获）。
fn redirections_safe(command: &str) -> bool {
    let chars: Vec<char> = command.chars().collect();
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\'' if !in_double => {
                in_single = !in_single;
                i += 1;
            }
            '"' if !in_single => {
                in_double = !in_double;
                i += 1;
            }
            '\\' if !in_single => {
                i += 2;
            }
            '>' if !in_single && !in_double => {
                let mut j = i + 1;
                if j < chars.len() && chars[j] == '>' {
                    j += 1;
                }
                if j < chars.len() && chars[j] == '&' {
                    j += 1;
                    let mut advanced = false;
                    while j < chars.len() && (chars[j].is_ascii_digit() || chars[j] == '-') {
                        j += 1;
                        advanced = true;
                    }
                    if !advanced {
                        return false;
                    }
                    i = j;
                    continue;
                }
                while j < chars.len() && chars[j].is_whitespace() {
                    j += 1;
                }
                let start = j;
                while j < chars.len()
                    && !chars[j].is_whitespace()
                    && !matches!(chars[j], ';' | '&' | '|')
                {
                    j += 1;
                }
                let target: String = chars[start..j].iter().collect();
                let t = target
                    .trim_matches(|c| c == '"' || c == '\'')
                    .to_ascii_lowercase();
                let null_target =
                    matches!(t.as_str(), "/dev/null" | "nul" | "\\\\.\\nul" | "$null");
                if !null_target {
                    return false;
                }
                i = j;
            }
            _ => i += 1,
        }
    }
    true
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

fn segment_is_readonly(prog: &str, rest: &[String]) -> bool {
    let lower_args: Vec<String> = rest.iter().map(|t| t.to_ascii_lowercase()).collect();
    let has_flag = |name: &str| {
        lower_args
            .iter()
            .any(|t| t == name || t.starts_with(&format!("{name}=")))
    };
    match prog {
        // shell 内建：只改 shell 自身状态 / 写 stdout（写文件重定向已在上层拒绝）
        "cd" | "pushd" | "popd" | "echo" | "printf" => true,
        // 纯读取文件/目录/元信息/文本过滤
        "ls" | "ll" | "dir" | "cat" | "head" | "tail" | "less" | "more" | "wc" | "stat"
        | "file" | "du" | "df" | "pwd" | "realpath" | "readlink" | "basename" | "dirname"
        | "md5sum" | "sha1sum" | "sha256sum" | "cksum" | "od" | "xxd" | "hexdump" | "strings"
        | "nl" | "cut" | "tr" | "comm" | "diff" | "cmp" | "fold" | "fmt" | "rev" | "tac"
        | "paste" | "join" | "expand" | "unexpand" | "column" | "which" | "where" | "type"
        | "ffprobe" | "jq" | "ps" | "tasklist" | "uname" | "whoami" | "id" | "hostname"
        | "nproc" | "free" | "uptime" => true,
        "sort" | "tree" => !has_flag("-o") && !has_flag("--output") && !short_flag_has_o(rest),
        "grep" | "egrep" | "fgrep" => true,
        "rg" | "ag" => !has_flag("--pre"),
        "find" => !lower_args.iter().any(|t| {
            matches!(
                t.as_str(),
                "-delete" | "-exec" | "-execdir" | "-ok" | "-okdir" | "-fls"
            ) || t.starts_with("-fprint")
        }),
        "command" => lower_args
            .first()
            .map(|t| t == "-v" || t == "-V")
            .unwrap_or(false),
        "git" => git_readonly(rest),
        _ => false,
    }
}

/// 该段是否在做“以根为起点的递归扫描”。
///
/// 只读白名单里会递归遍历目录的命令分三类：
/// - 默认递归：`find` / `du` / `tree` / `rg` / `ag`；
/// - 带递归开关才递归：`grep -r/-R/--recursive/--dereference-recursive`；
/// - 仅 `-R`/`--recursive` 才递归：`ls` / `ll` / `dir`。
///
/// 起点的作用域判定：命中文件系统根 / 盘符根 / 家目录根 / 伪文件系统根 →
/// 不算只读（回落审批）；具名子目录照常免审。`cd` 到根后无参或相对路径的
/// 递归扫描（`cd / && find .`）同样收紧。
fn segment_scans_root(prog: &str, args: &[String], cwd_is_root: bool) -> bool {
    let recursive = match prog {
        "find" | "du" | "tree" | "rg" | "ag" => true,
        "grep" | "egrep" | "fgrep" => args.iter().any(|t| is_grep_recursive_flag(t)),
        // Windows cmd 兜底路径（无 Git Bash）：cmd 内建 `dir /s`、`where /r` 也是
        // 整目录递归，与 POSIX 的 ls -R / grep -r 同等对待。
        "ls" | "ll" => args.iter().any(|t| is_ls_recursive_flag(t)),
        "dir" => {
            args.iter().any(|t| is_ls_recursive_flag(t))
                || args.iter().any(|t| t.eq_ignore_ascii_case("/s"))
        }
        "where" => args.iter().any(|t| t.eq_ignore_ascii_case("/r")),
        _ => return false,
    };
    if !recursive {
        return false;
    }
    let mut saw_path = false;
    for token in args {
        // 选项跳过；grep 的 pattern 也当位置参数一并检查（最坏只会误判更保守）
        if token.starts_with('-') {
            continue;
        }
        saw_path = true;
        if path_hits_root(token, cwd_is_root) {
            return true;
        }
    }
    // 没有显式路径：作用于 cwd，cwd 在根时即根递归
    !saw_path && cwd_is_root
}

fn is_grep_recursive_flag(token: &str) -> bool {
    if matches!(token, "--recursive" | "--dereference-recursive") {
        return true;
    }
    let Some(rest) = token.strip_prefix('-') else {
        return false;
    };
    if rest.is_empty() || rest.starts_with('-') {
        return false;
    }
    rest.contains('r') || rest.contains('R')
}

fn is_ls_recursive_flag(token: &str) -> bool {
    if token == "--recursive" {
        return true;
    }
    let Some(rest) = token.strip_prefix('-') else {
        return false;
    };
    if rest.is_empty() || rest.starts_with('-') {
        return false;
    }
    rest.contains('R')
}

/// `cd` / `pushd` 的目标是否把 cwd 带到“根”一级（根 / 盘符根 / 家目录）。
fn cd_target_is_root(args: &[String], cwd_is_root: bool) -> bool {
    let target = args
        .iter()
        .find(|t| !t.starts_with('-') || t.as_str() == "-");
    match target {
        // 无参 cd → 家目录根
        None => true,
        // 上一个目录未知，不按根处理
        Some(t) if t == "-" => false,
        Some(t) => {
            let norm = normalize_path_token(t);
            if is_root_literal(&norm) {
                return true;
            }
            if has_parent_component(t) {
                // `/e/..` 这类绝对路径可能回到根；相对的 `cd ..` 只在 cwd 已位于根时仍是根
                return !is_relative_token(t) || cwd_is_root;
            }
            // 根上的 `cd .` 仍是根
            cwd_is_root && norm == "."
        }
    }
}

/// 位置参数路径是否命中“根”级作用域。
fn path_hits_root(token: &str, cwd_is_root: bool) -> bool {
    let t = token.trim_matches(|c| c == '"' || c == '\'');
    if t.is_empty() {
        return false;
    }
    let raw = t.trim_end_matches(['/', '\\']).to_ascii_lowercase();
    if is_root_literal(&raw) {
        return true;
    }
    // 根下通配（`/*`、`/e/*`、`C:\*`）等价于扫整根
    if let Some(base) = t.strip_suffix("/*").or_else(|| t.strip_suffix("\\*")) {
        let base_raw = base.trim_end_matches(['/', '\\']).to_ascii_lowercase();
        if is_root_literal(&base_raw) {
            return true;
        }
    }
    // 含 `..` 的路径（`/e/..`、`/e/apps/../../..`、`../../..`）可能回到根，保守按根处理
    if has_parent_component(t) {
        return true;
    }
    // cwd 已在根时，任何相对路径（`.`、`*`、`etc`…）都是根下扫描
    cwd_is_root && is_relative_token(t)
}

fn has_parent_component(token: &str) -> bool {
    token
        .trim_matches(|c| c == '"' || c == '\'')
        .split(['/', '\\'])
        .any(|part| part == "..")
}

fn normalize_path_token(token: &str) -> String {
    token
        .trim_matches(|c| c == '"' || c == '\'')
        .trim_end_matches(['/', '\\'])
        .to_ascii_lowercase()
}

/// `raw` 为去引号、去尾斜杠、转小写后的路径；判断它是否根级。
fn is_root_literal(raw: &str) -> bool {
    // "/" / "///" / "\" 等纯分隔符（去尾斜杠后为空）
    if raw.is_empty() || raw == "~" {
        return true;
    }
    if let Some(rest) = raw.strip_prefix('/') {
        // MSYS 单字母盘符：/c、/d、/e…
        if rest.len() == 1 && rest.as_bytes()[0].is_ascii_alphabetic() {
            return true;
        }
        // Cygwin / WSL 风格盘符挂载：/cygdrive/c、/mnt/c
        for prefix in ["cygdrive/", "mnt/"] {
            if let Some(d) = rest.strip_prefix(prefix) {
                if d.len() == 1 && d.as_bytes()[0].is_ascii_alphabetic() {
                    return true;
                }
            }
        }
        // 伪文件系统根（MSYS /proc/registry 句柄泄漏是 find / 卡死点）
        return matches!(rest, "proc" | "sys" | "dev" | "cygdrive");
    }
    // Windows 盘符根：c:（c:\ 去尾斜杠后即 c:）
    let b = raw.as_bytes();
    b.len() == 2 && b[1] == b':' && b[0].is_ascii_alphabetic()
}

fn is_relative_token(t: &str) -> bool {
    if t.starts_with('/') || t.starts_with('\\') || t.starts_with('~') {
        return false;
    }
    let b = t.as_bytes();
    !(b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic())
}

fn short_flag_has_o(rest: &[String]) -> bool {
    rest.iter().any(|t| {
        let t = t.as_str();
        t.starts_with('-') && !t.starts_with("--") && t.len() > 1 && t[1..].contains('o')
    })
}

fn git_readonly(rest: &[String]) -> bool {
    let lower: Vec<String> = rest.iter().map(|t| t.to_ascii_lowercase()).collect();
    if lower
        .iter()
        .any(|t| t == "--output" || t.starts_with("--output="))
    {
        return false;
    }
    // 跳过 git 全局选项（-C <path> / -c <k=v>）找子命令
    let mut i = 0;
    while i < lower.len() {
        let t = &lower[i];
        if t == "-c" || t == "-C" || t == "--git-dir" || t == "--work-tree" || t == "--namespace" {
            i += 2;
            continue;
        }
        if t == "--no-pager" || t.starts_with('-') {
            i += 1;
            continue;
        }
        break;
    }
    let Some(sub) = lower.get(i).map(String::as_str) else {
        return false;
    };
    let tail = &lower[i + 1..];
    match sub {
        "status" | "log" | "show" | "diff" | "rev-parse" | "ls-files" | "ls-tree" | "blame"
        | "shortlog" | "describe" | "rev-list" | "cat-file" | "grep" | "show-ref"
        | "for-each-ref" | "name-rev" | "merge-base" | "version" | "help" => true,
        "branch" => tail.iter().all(|a| {
            matches!(
                a.as_str(),
                "--list"
                    | "-l"
                    | "-a"
                    | "-r"
                    | "-v"
                    | "-vv"
                    | "--show-current"
                    | "--all"
                    | "--remotes"
            )
        }),
        "remote" => tail
            .iter()
            .all(|a| matches!(a.as_str(), "-v" | "--verbose")),
        "tag" => {
            tail.is_empty()
                || tail
                    .iter()
                    .all(|a| matches!(a.as_str(), "-l" | "--list" | "-n"))
        }
        "config" => tail.iter().any(|a| {
            matches!(
                a.as_str(),
                "--get" | "--get-all" | "--get-regexp" | "--list" | "-l" | "--show-origin"
            )
        }),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_readonly_common_commands() {
        for cmd in [
            "ls -la /tmp",
            "cat /etc/hosts",
            "head -n 20 /var/log/x.log",
            "tail -f /tmp/a.log",
            "grep -rn foo /outside 2>/dev/null",
            "find /outside -name '*.mp4' -type f",
            "cd /outside && ls -la",
            "wc -l /tmp/a.txt | sort -n",
            "git status",
            "git -C /outside log --oneline -10",
            "git diff --stat",
            "ffprobe -v error /outside/a.mp4",
            "echo hello | cat",
            "ls /tmp > /dev/null 2>&1",
        ] {
            assert!(is_readonly_command(cmd), "应判只读: {cmd}");
        }
    }

    #[test]
    fn test_mutating_or_dynamic_commands_rejected() {
        for cmd in [
            "rm /tmp/a",
            "rm -rf /tmp/x",
            "mv /tmp/a /tmp/b",
            "cp /tmp/a /tmp/b",
            "touch /tmp/a",
            "tee /tmp/a",
            "echo hi > /tmp/a",
            "echo hi >> /tmp/a",
            "ls /tmp &> /tmp/out",
            "sort -o /tmp/out /tmp/a",
            "tree -o /tmp/out /outside",
            "find /outside -name '*.tmp' -delete",
            "find /outside -exec rm {} \\;",
            "find /outside -fprintf /tmp/out '%p'",
            "rg --pre 'sh -c x' foo /outside",
            "sed -i 's/a/b/' /outside/a",
            "python -c \"print(1)\"",
            "python script.py",
            "node -e '1'",
            "sh -c 'ls /tmp'",
            "curl https://example.com -o /tmp/a",
            "echo $(cat /etc/passwd)",
            "echo `id`",
            "ls /tmp | xargs rm",
            "git branch new-branch",
            "git tag v1",
            "git remote add origin https://x",
            "git config user.name x",
            "git diff --output=/tmp/x",
            "cd /tmp && touch a",
            "make",
            "cargo build",
            "powershell -Command Get-ChildItem",
        ] {
            assert!(!is_readonly_command(cmd), "应判非只读: {cmd}");
        }
    }

    #[test]
    fn test_git_readonly_forms() {
        assert!(is_readonly_command("git  log -5"));
        assert!(is_readonly_command("git branch -a"));
        assert!(is_readonly_command("git remote -v"));
        assert!(is_readonly_command("git config --get user.name"));
        assert!(!is_readonly_command("git branch foo"));
        assert!(!is_readonly_command("git config user.name foo"));
    }

    /// 根递归收紧：以文件系统根 / 盘符根 / 家目录根 / 伪文件系统根为起点的
    /// 递归扫描不再免审（回落审批），避免 `find /` 之类把整轮 turn 拖死。
    #[test]
    fn test_root_recursive_scans_fall_back_to_approval() {
        for cmd in [
            "find / -name 'ffprobe' -type f",
            "find / -maxdepth 2 -iname '*.exe'",
            "find /e -maxdepth 2",
            "find /e/ -name x",
            "find /cygdrive/e -name x",
            r#"find 'C:\' -name x"#,
            "find C:/ -name x",
            "find ~ -name x",
            "find ~/ -maxdepth 2",
            "find /proc -name registry",
            "find /sys -maxdepth 1",
            "find /* -maxdepth 1",
            "find /e/* -maxdepth 2",
            "cd / && find . -name x",
            "cd /e && find . -maxdepth 2",
            "cd && find . -name x",
            "cd / && grep -rn foo .",
            "grep -rn foo /",
            "grep --recursive foo /e",
            "grep -R foo /",
            "ls -R /",
            "ls -lRa /e",
            "ls --recursive /",
            "cd / && ls -R",
            "rg foo /",
            "rg --files /e",
            "du -sh /",
            "du -sh /e",
            "tree -L 2 /",
            // 含 `..` 可绕回根
            "find /e/.. -name x",
            "find /e/apps/../../.. -maxdepth 1",
            "cd /e && cd .. && find .",
            // Windows cmd 兜底 shell 的递归形态
            r#"dir /s 'C:\'"#,
            r#"where /r 'C:\' ffprobe"#,
        ] {
            assert!(!is_readonly_command(cmd), "根递归应回落审批: {cmd}");
        }
    }

    /// 收紧的边界：具名子目录里的递归只读照常免审；非递归的根目录列表也免审。
    #[test]
    fn test_scoped_recursive_scans_stay_readonly() {
        for cmd in [
            "find /e/apps -maxdepth 4 -iname 'ffprobe*'",
            "find /etc -name hosts",
            "find /proc/self -maxdepth 1",
            "grep -rn foo /outside",
            "rg foo /outside",
            "ls -R /e/apps",
            "ls -la /",
            "du -sh /e/apps",
            "tree -L 2 /e/apps",
            "cd /e/apps && find . -name x",
            "cd / && ls -la",
            "cd /e/apps && grep -rn foo .",
            "grep foo /etc/hosts",
            "cd .. && find . -maxdepth 1",
            "where ffprobe",
        ] {
            assert!(
                is_readonly_command(cmd),
                "具名子目录/非递归应保持只读: {cmd}"
            );
        }
    }
}
