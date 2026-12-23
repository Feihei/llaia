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
        if !segment_is_readonly(&prog, &tokens[idx + 1..]) {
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
}
