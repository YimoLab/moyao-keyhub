//! ssh-agent 管理（PRD 3.1.4 后半 / 安全中心）
//!
//! 职责：
//! - 探测 agent 是否运行、已加载哪些密钥
//! - 启动 agent（Windows: ssh-agent 服务；Unix: 常驻 ssh-agent 进程）
//! - 把密钥加入 / 移除 agent
//! - 配置 agent 开机自启
//!
//! 安全说明：本模块不接触私钥明文，只把文件路径交给系统 ssh-add，
//! 由 OpenSSH 自己解密并托管到内存。

use std::io::Read;
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::env;
use crate::error::{KhError, KhResult};
use crate::paths;

/// agent 中一把密钥的摘要（ssh-add -l 的输出行）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentKey {
    /// 位长
    pub bits: u32,
    /// 指纹
    pub fingerprint: String,
    /// 注释（通常是路径或邮箱）
    pub comment: String,
    /// 算法（SSH-2.0 之前的显示名，如 RSA / ED25519）
    pub algorithm: String,
}

/// agent 状态
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentStatus {
    /// 是否运行
    pub running: bool,
    /// 已加载密钥数
    pub count: usize,
    /// 密钥列表
    pub keys: Vec<AgentKey>,
    /// 状态描述（中文，供 UI 直接展示）
    pub label: String,
    /// 语义类：`ok` | `idle` | `error`
    pub tone: String,
    /// ssh-add 可执行文件路径
    pub ssh_add: Option<String>,
    /// 当前 SSH_AUTH_SOCK / 或 Windows 管道名
    pub sock: Option<String>,
    /// 是否已配置自启
    pub autostart: bool,
    /// 平台
    pub platform: String,
}

// ─────────────────────── 探测 ───────────────────────

/// 读取 agent 状态
pub fn status() -> AgentStatus {
    let ssh_add = env::find_ssh_add();
    let platform = std::env::consts::OS.to_string();
    let sock = detect_sock();

    let Some(ssh_add) = ssh_add else {
        return AgentStatus {
            running: false,
            count: 0,
            keys: Vec::new(),
            label: "未找到 ssh-add，无法管理 agent".into(),
            tone: "error".into(),
            ssh_add: None,
            sock,
            autostart: is_autostart_enabled(),
            platform,
        };
    };

    match list_keys() {
        Ok(keys) => {
            let running = true;
            let count = keys.len();
            let label = if count == 0 {
                "agent 已运行，尚未加载密钥".to_string()
            } else {
                format!("agent 已运行，已加载 {} 把密钥", count)
            };
            AgentStatus {
                running,
                count,
                keys,
                label,
                tone: if count > 0 { "ok".into() } else { "idle".into() },
                ssh_add: Some(ssh_add.to_string_lossy().to_string()),
                sock,
                autostart: is_autostart_enabled(),
                platform,
            }
        }
        Err(e) => {
            // 区分「agent 没运行」与「其它错误」
            let msg = e.to_string();
            let not_running = msg.contains("Could not open a connection")
                || msg.contains("connection to your authentication agent")
                || msg.contains("error connecting to agent")
                || msg.to_lowercase().contains("no such file");
            AgentStatus {
                running: !not_running,
                count: 0,
                keys: Vec::new(),
                label: if not_running {
                    "agent 未运行".into()
                } else {
                    format!("agent 状态异常：{}", msg)
                },
                tone: if not_running { "idle".into() } else { "error".into() },
                ssh_add: Some(ssh_add.to_string_lossy().to_string()),
                sock,
                autostart: is_autostart_enabled(),
                platform,
            }
        }
    }
}

/// 解析 `ssh-add -l` 输出
pub fn list_keys() -> KhResult<Vec<AgentKey>> {
    let ssh_add = env::find_ssh_add()
        .ok_or_else(|| KhError::SshMissing("未找到 ssh-add".into()))?;

    let out = run_capture(&ssh_add, &["-l"])?;
    let (code, stdout, stderr) = out;

    if code == 1 {
        // 1 = agent 运行但没有密钥
        return Ok(Vec::new());
    }
    if code == 2 {
        // 2 = 无法连接 agent
        return Err(KhError::CommandFailed(if stderr.trim().is_empty() {
            "无法连接 ssh-agent".into()
        } else {
            stderr.trim().to_string()
        }));
    }
    if code != 0 {
        return Err(KhError::CommandFailed(if stderr.trim().is_empty() {
            format!("ssh-add -l 退出码 {}", code)
        } else {
            stderr.trim().to_string()
        }));
    }

    // 行格式：`4096 SHA256:xxx comment... (RSA)`
    let mut keys = Vec::new();
    for line in stdout.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let mut it = t.splitn(3, ' ');
        let bits = it.next().unwrap_or("0").parse::<u32>().unwrap_or(0);
        let fp = it.next().unwrap_or("").to_string();
        let rest = it.next().unwrap_or("").to_string();
        // 尾部 `(RSA)` 是算法
        let (comment, algorithm) = match (rest.rfind('('), rest.ends_with(')')) {
            (Some(i), true) => (
                rest[..i].trim().to_string(),
                rest[i + 1..rest.len() - 1].to_string(),
            ),
            _ => (rest.trim().to_string(), String::new()),
        };
        keys.push(AgentKey {
            bits,
            fingerprint: fp,
            comment,
            algorithm,
        });
    }
    Ok(keys)
}

/// 探测 SSH_AUTH_SOCK / Windows 命名管道
fn detect_sock() -> Option<String> {
    if let Ok(v) = std::env::var("SSH_AUTH_SOCK") {
        if !v.trim().is_empty() {
            return Some(v);
        }
    }
    None
}

// ─────────────────────── 启停 ───────────────────────

/// 启动 agent
pub fn start_agent() -> KhResult<AgentStatus> {
    // 已经是运行状态，直接返回（幂等）
    let cur = status();
    if cur.running {
        return Ok(cur);
    }

    #[cfg(windows)]
    {
        start_agent_windows()?;
    }

    #[cfg(not(windows))]
    {
        // Unix：无法从子进程长期持有 agent 会话（进程组隔离），
        // 因此这里只做「检测 + 引导」：尝试 eval ssh-agent 的常见做法不可行，
        // 改为启动一个 detached 的 ssh-agent 并写回环境文件供后续调用读取。
        start_agent_unix()?;
    }

    // 给系统一点时间让服务就绪
    std::thread::sleep(std::time::Duration::from_millis(500));

    let st = status();
    crate::audit::log(
        crate::audit::CAT_AGENT,
        "agent.start",
        if st.running { "启动 ssh-agent" } else { "尝试启动 ssh-agent" },
        if st.running { "ok" } else { "fail" },
        "",
        &st.label,
    );
    Ok(st)
}

#[cfg(windows)]
fn start_agent_windows() -> KhResult<()> {
    // Windows 上的 ssh-agent 是一个服务，标准做法是用管理员权限设置为自动启动并启动
    let script = "Set-Service -Name ssh-agent -StartupType Automatic -ErrorAction SilentlyContinue; \
                  Start-Service -Name ssh-agent -ErrorAction SilentlyContinue; \
                  (Get-Service -Name ssh-agent).Status";
    let out = run_capture(
        std::path::Path::new("powershell.exe"),
        &["-NoProfile", "-NonInteractive", "-Command", script],
    )?;
    let (_code, stdout, stderr) = out;
    let s = stdout.trim();
    if s.eq_ignore_ascii_case("Running") {
        return Ok(());
    }
    Err(KhError::Permission(if stderr.trim().is_empty() {
        "启动 ssh-agent 服务失败：可能需要以管理员身份运行墨钥（Windows 服务操作需要提权）".into()
    } else {
        format!("启动 ssh-agent 失败：{}", stderr.trim())
    }))
}

#[cfg(not(windows))]
fn start_agent_unix() -> KhResult<()> {
    // 检查是否已有 agent 可用
    if let Ok(cur) = list_keys() {
        let _ = cur;
        return Ok(());
    }
    // 启动一个 detached ssh-agent，并把环境写回文件，后续调用读取
    let out = run_capture(std::path::Path::new("ssh-agent"), &["-s"])?;
    let (code, stdout, stderr) = out;
    if code != 0 {
        return Err(KhError::CommandFailed(format!(
            "启动 ssh-agent 失败：{}",
            if stderr.trim().is_empty() { "未知错误" } else { stderr.trim() }
        )));
    }
    // 解析 SSH_AUTH_SOCK=...; export SSH_AUTH_SOCK;
    let sock = stdout
        .lines()
        .find_map(|l| l.strip_prefix("SSH_AUTH_SOCK="))
        .map(|v| v.trim().trim_end_matches(';').to_string())
        .unwrap_or_default();
    if !sock.is_empty() {
        let p = paths::app_data_dir()?.join("agent.env");
        let _ = std::fs::write(&p, format!("SSH_AUTH_SOCK={}\n", sock));
        // 同进程内设置，让本次会话后续命令也能用
        std::env::set_var("SSH_AUTH_SOCK", &sock);
    }
    Ok(())
}

/// 停止 agent（Windows 停服务；Unix 杀进程组）
pub fn stop_agent() -> KhResult<AgentStatus> {
    #[cfg(windows)]
    {
        let out = run_capture(
            std::path::Path::new("powershell.exe"),
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Stop-Service -Name ssh-agent -Force -ErrorAction SilentlyContinue; \
                 (Get-Service -Name ssh-agent).Status",
            ],
        )?;
        let (_c, stdout, stderr) = out;
        if stdout.trim().eq_ignore_ascii_case("Stopped") {
            crate::audit::log(
                crate::audit::CAT_AGENT,
                "agent.stop",
                "停止 ssh-agent 服务",
                "ok",
                "",
                "",
            );
            return Ok(status());
        }
        return Err(KhError::Permission(if stderr.trim().is_empty() {
            "停止 ssh-agent 需要管理员权限".into()
        } else {
            format!("停止失败：{}", stderr.trim())
        }));
    }
    #[cfg(not(windows))]
    {
        let _ = run_capture(std::path::Path::new("ssh-agent"), &["-k"])?;
        crate::audit::log(
            crate::audit::CAT_AGENT,
            "agent.stop",
            "停止 ssh-agent",
            "ok",
            "",
            "",
        );
        Ok(status())
    }
}

// ─────────────────────── 增删密钥 ───────────────────────

/// 把密钥加入 agent。
///
/// `lifetime` 为 0 表示不过期。
///
/// 安全说明：
/// - 口令只通过环境变量传给「墨钥自身作为 SSH_ASKPASS 助手」的子进程，
///   不进入命令行参数、审计日志或磁盘；本函数也不记录、不回显口令。
/// - 带口令的密钥先用 `ssh-keygen -y` 校验口令（错误口令时快速失败），
///   再做 `ssh-add`，避免 ssh-add 在错误口令下反复调用 askpass 卡死。
pub fn add_key(filename: &str, lifetime: u32, passphrase: Option<&str>) -> KhResult<AgentStatus> {
    let (path, meta) = resolve_key(filename)?;

    let pass = if meta.has_passphrase {
        let p = passphrase.unwrap_or("");
        if p.is_empty() {
            return Err(KhError::InvalidInput(format!(
                "密钥 {} 带口令保护，请输入密钥口令后再加入 ssh-agent。",
                filename
            )));
        }
        if p.contains('\r') || p.contains('\n') || p.contains('\0') {
            return Err(KhError::InvalidInput(
                "口令不能包含换行符或空字符".into(),
            ));
        }
        Some(p)
    } else {
        None
    };

    let ask_env = match pass {
        Some(p) => {
            let keygen = env::find_ssh_keygen()
                .ok_or_else(|| KhError::SshMissing("未找到 ssh-keygen，无法校验密钥口令".into()))?;
            let askpass = build_askpass_env(p)?;

            // 预校验口令：错误口令时 ssh-keygen 会立即失败（ssh-add 则会无限重试）
            let path_s = path.to_string_lossy().to_string();
            let v = run_capture_env(
                &keygen,
                &["-y", "-f", &path_s],
                &askpass,
                Duration::from_secs(15),
            )?;
            if v.timed_out {
                return Err(KhError::CommandFailed(
                    "校验密钥口令超时，ssh-keygen 未响应".into(),
                ));
            }
            if v.code != 0 {
                let raw = v.stderr.trim();
                let friendly = if is_passphrase_error(raw) {
                    "口令不正确，请重新输入".to_string()
                } else if raw.is_empty() {
                    format!("无法验证密钥口令（ssh-keygen 退出码 {}）", v.code)
                } else {
                    format!("无法验证密钥口令：{}", raw)
                };
                crate::audit::log(
                    crate::audit::CAT_AGENT,
                    "agent.add",
                    &format!("加入 agent 失败：{}", filename),
                    "fail",
                    filename,
                    &friendly,
                );
                return Err(KhError::InvalidInput(friendly));
            }
            Some(askpass)
        }
        None => None,
    };

    let ssh_add = env::find_ssh_add()
        .ok_or_else(|| KhError::SshMissing("未找到 ssh-add".into()))?;

    let mut args: Vec<String> = Vec::new();
    if lifetime > 0 {
        args.push("-t".into());
        args.push(lifetime.to_string());
    }
    args.push(path.to_string_lossy().to_string());

    let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let envs: &[(String, String)] = match &ask_env {
        Some(v) => v,
        None => &[],
    };
    let out = run_capture_env(&ssh_add, &arg_refs, envs, Duration::from_secs(20))?;
    let (code, stderr) = (out.code, out.stderr);

    if out.timed_out {
        crate::audit::log(
            crate::audit::CAT_AGENT,
            "agent.add",
            &format!("加入 agent 超时：{}", filename),
            "fail",
            filename,
            "ssh-add 超时",
        );
        return Err(KhError::CommandFailed(
            "ssh-add 等待口令超时，已终止；请确认口令后重试".into(),
        ));
    }

    if code != 0 {
        let msg = stderr.trim().to_string();
        // 常见错误翻译（不要把原始 stderr 里的任何内容当成口令回显）
        let friendly = if msg.contains("Could not open a connection") {
            "ssh-agent 未运行，请先启动 agent".to_string()
        } else if is_passphrase_error(&msg) {
            "口令不正确，请重新输入".to_string()
        } else if msg.contains("Permission denied") {
            "私钥权限过宽，请先修复权限".to_string()
        } else if msg.is_empty() {
            format!("ssh-add 退出码 {}", code)
        } else {
            msg
        };
        crate::audit::log(
            crate::audit::CAT_AGENT,
            "agent.add",
            &format!("加入 agent 失败：{}", filename),
            "fail",
            filename,
            &friendly,
        );
        return Err(KhError::InvalidInput(friendly));
    }

    crate::audit::log(
        crate::audit::CAT_AGENT,
        "agent.add",
        &format!("把 {} 加入 ssh-agent", filename),
        "ok",
        filename,
        "",
    );
    Ok(status())
}

/// 判断 OpenSSH 输出是否属于口令错误
fn is_passphrase_error(msg: &str) -> bool {
    let low = msg.to_lowercase();
    low.contains("incorrect passphrase")
        || low.contains("bad passphrase")
        || low.contains("wrong passphrase")
        || low.contains("error in libcrypto")
        || low.contains("failed to decrypt")
}

/// 构造 SSH_ASKPASS 环境：让 OpenSSH 把口令询问交给当前可执行文件的辅助模式。
/// 口令只存在于子进程环境变量中，不进入命令行参数。
fn build_askpass_env(passphrase: &str) -> KhResult<Vec<(String, String)>> {
    let exe = std::env::current_exe()
        .map_err(|e| KhError::CommandFailed(format!("无法定位墨钥可执行文件：{}", e)))?;
    let exe = exe.to_string_lossy().to_string();
    let mut envs = vec![
        ("SSH_ASKPASS".into(), exe),
        ("SSH_ASKPASS_REQUIRE".into(), "force".into()),
        ("KEYHUB_ASKPASS_MODE".into(), "1".into()),
        ("KEYHUB_ASKPASS_VALUE".into(), passphrase.to_string()),
    ];
    // 旧版 OpenSSH（< 8.4，如 macOS 11 及更早）不识别 SSH_ASKPASS_REQUIRE，
    // 需要 DISPLAY 非空才会走 askpass；补一个占位值，helper 本身不使用它。
    #[cfg(not(windows))]
    if std::env::var_os("DISPLAY").is_none() {
        envs.push(("DISPLAY".into(), ":0".into()));
    }
    Ok(envs)
}

/// 从 agent 移除密钥（按文件路径匹配）
pub fn remove_key(filename: &str) -> KhResult<AgentStatus> {
    let (path, _) = resolve_key(filename)?;
    let ssh_add = env::find_ssh_add()
        .ok_or_else(|| KhError::SshMissing("未找到 ssh-add".into()))?;

    let (code, _o, stderr) = run_capture(&ssh_add, &["-d", &path.to_string_lossy()])?;
    if code != 0 {
        let msg = stderr.trim();
        return Err(KhError::CommandFailed(if msg.is_empty() {
            "移除失败：agent 中可能没有该密钥".into()
        } else {
            msg.to_string()
        }));
    }
    crate::audit::log(
        crate::audit::CAT_AGENT,
        "agent.remove",
        &format!("从 ssh-agent 移除 {}", filename),
        "ok",
        filename,
        "",
    );
    Ok(status())
}

/// 尽力从 ssh-agent 移除与某个密钥文件匹配的身份（不写审计、不抛错）。
/// 建议传 `.pub` 路径：ssh-add -d 读取公钥即可匹配，带口令私钥也不会触发口令询问。
/// 返回是否确实移除了一个身份（未加载 / agent 未运行时返回 false）。
pub fn remove_identity_file_best_effort(path: &std::path::Path) -> bool {
    let Some(ssh_add) = env::find_ssh_add() else {
        return false;
    };
    match run_capture(&ssh_add, &["-d", &path.to_string_lossy()]) {
        Ok((0, _, _)) => true,
        _ => false,
    }
}

/// 去掉指纹的 `SHA256:` 前缀与末尾 `=` 填充，便于比较
fn normalize_fp(fp: &str) -> String {
    let s = fp.trim();
    let s = match s.get(..7) {
        Some(prefix) if prefix.eq_ignore_ascii_case("SHA256:") => &s[7..],
        _ => s,
    };
    s.trim_end_matches('=').to_string()
}

/// 仅含公钥的临时文件（非私钥），离开作用域立即删除
struct TempPubFile(std::path::PathBuf);

impl Drop for TempPubFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn write_temp_pub(content: &str, label: &str) -> KhResult<TempPubFile> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = std::env::temp_dir().join(format!(
        "keyhub-agent-{}-{}-{}.pub",
        label,
        std::process::id(),
        nanos
    ));
    std::fs::write(&path, content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(TempPubFile(path))
}

/// 按指纹从 agent 移除身份。
///
/// 支持移除「不对应 ~/.ssh 中任何密钥」的外部 / 已删除密钥残留：
/// 通过 `ssh-add -L` 找到对应公钥行，写入仅含公钥的临时文件交给
/// `ssh-add -d`，随后立即删除临时文件。私钥始终不离开 agent / 原文件。
pub fn remove_by_fingerprint(fingerprint: &str) -> KhResult<AgentStatus> {
    let want = normalize_fp(fingerprint);
    if want.is_empty() || fingerprint.len() > 256 {
        return Err(KhError::InvalidInput("密钥指纹不合法".into()));
    }
    let ssh_add = env::find_ssh_add()
        .ok_or_else(|| KhError::SshMissing("未找到 ssh-add".into()))?;
    let keygen = env::find_ssh_keygen()
        .ok_or_else(|| KhError::SshMissing("未找到 ssh-keygen，无法识别密钥指纹".into()))?;

    let (code, stdout, stderr) = run_capture(&ssh_add, &["-L"])?;
    if code == 1 {
        return Err(KhError::NotFound("ssh-agent 中没有已加载的密钥".into()));
    }
    if code != 0 {
        let msg = stderr.trim();
        let not_running = msg.contains("Could not open a connection")
            || msg.contains("connection to your authentication agent")
            || msg.contains("error connecting to agent");
        return Err(KhError::CommandFailed(if not_running {
            "ssh-agent 未运行，请先启动 agent".into()
        } else if msg.is_empty() {
            format!("ssh-add -L 退出码 {}", code)
        } else {
            msg.to_string()
        }));
    }

    let lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return Err(KhError::NotFound("ssh-agent 中没有已加载的密钥".into()));
    }

    // 公钥列表（非私钥）临时落盘以便 ssh-keygen 计算指纹
    let list_file = write_temp_pub(&format!("{}\n", lines.join("\n")), "list")?;
    let list_path = list_file.0.to_string_lossy().to_string();
    let (kc, kout, kerr) = run_capture(&keygen, &["-lf", &list_path])?;
    if kc != 0 {
        return Err(KhError::CommandFailed(if kerr.trim().is_empty() {
            format!("ssh-keygen -lf 退出码 {}", kc)
        } else {
            format!("无法计算指纹：{}", kerr.trim())
        }));
    }
    let fps: Vec<String> = kout
        .lines()
        .filter_map(|l| l.split_whitespace().nth(1).map(|s| s.to_string()))
        .collect();
    let Some(idx) = fps.iter().position(|fp| normalize_fp(fp) == want) else {
        return Err(KhError::NotFound(
            "ssh-agent 中未找到该指纹对应的密钥（可能已被移除）".into(),
        ));
    };
    let Some(target_line) = lines.get(idx) else {
        return Err(KhError::NotFound("无法定位该指纹对应的公钥".into()));
    };

    let target_file = write_temp_pub(&format!("{}\n", target_line), "target")?;
    let target_path = target_file.0.to_string_lossy().to_string();
    let (rc, _o, rerr) = run_capture(&ssh_add, &["-d", &target_path])?;
    // 先清理临时文件再返回（target_file/list_file 也会在 Drop 时清理）
    drop(target_file);
    drop(list_file);

    if rc != 0 {
        let msg = rerr.trim();
        let friendly = if msg.contains("Could not open a connection")
            || msg.contains("connection to your authentication agent")
        {
            "ssh-agent 未运行，请先启动 agent".to_string()
        } else if msg.is_empty() {
            format!("ssh-add -d 退出码 {}", rc)
        } else if msg.contains("not found") || msg.contains("Not found") {
            "ssh-agent 中未找到该密钥（可能已被移除）".to_string()
        } else {
            msg.to_string()
        };
        crate::audit::log(
            crate::audit::CAT_AGENT,
            "agent.remove",
            &format!("从 ssh-agent 移除指纹 {} 的密钥失败", fingerprint),
            "fail",
            fingerprint,
            &friendly,
        );
        return Err(KhError::CommandFailed(friendly));
    }

    crate::audit::log(
        crate::audit::CAT_AGENT,
        "agent.remove",
        &format!("从 ssh-agent 移除指纹 {} 的密钥", fingerprint),
        "ok",
        fingerprint,
        "",
    );
    Ok(status())
}

/// 清空 agent 中全部密钥
pub fn remove_all() -> KhResult<AgentStatus> {
    let ssh_add = env::find_ssh_add()
        .ok_or_else(|| KhError::SshMissing("未找到 ssh-add".into()))?;
    let (code, _o, stderr) = run_capture(&ssh_add, &["-D"])?;
    if code != 0 {
        return Err(KhError::CommandFailed(if stderr.trim().is_empty() {
            "清空失败".into()
        } else {
            stderr.trim().to_string()
        }));
    }
    crate::audit::log(
        crate::audit::CAT_AGENT,
        "agent.clear",
        "清空 ssh-agent 中的全部密钥",
        "warn",
        "",
        "",
    );
    Ok(status())
}

fn resolve_key(filename: &str) -> KhResult<(std::path::PathBuf, crate::keys::KeyMeta)> {
    paths::validate_filename(filename)?;
    let dir = paths::ssh_dir()?;
    let path = dir.join(filename);
    if !path.is_file() {
        return Err(KhError::NotFound(format!("密钥不存在：{}", filename)));
    }
    let meta = crate::keys::describe_key(&path)?;
    Ok((path, meta))
}

// ─────────────────────── 开机自启 ───────────────────────

/// 是否已启用 agent 自启
pub fn is_autostart_enabled() -> bool {
    #[cfg(windows)]
    {
        let out = run_capture(
            std::path::Path::new("powershell.exe"),
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "(Get-Service -Name ssh-agent -ErrorAction SilentlyContinue).StartType",
            ],
        );
        match out {
            Ok((_, stdout, _)) => stdout.trim().eq_ignore_ascii_case("Automatic"),
            Err(_) => false,
        }
    }
    #[cfg(not(windows))]
    {
        // Unix 默认由桌面会话或 shell profile 管理，这里读我们的偏好文件
        crate::prefs::read_prefs()
            .map(|p| p.agent_autostart)
            .unwrap_or(false)
    }
}

/// 设置 agent 开机自启（PRD 3.1.4）
pub fn set_autostart(enabled: bool) -> KhResult<AgentStatus> {
    #[cfg(windows)]
    {
        let st = if enabled { "Automatic" } else { "Manual" };
        let script = format!(
            "Set-Service -Name ssh-agent -StartupType {} -ErrorAction Stop; \
             (Get-Service -Name ssh-agent).StartType",
            st
        );
        let out = run_capture(
            std::path::Path::new("powershell.exe"),
            &["-NoProfile", "-NonInteractive", "-Command", &script],
        )?;
        let (code, stdout, stderr) = out;
        if code != 0 {
            return Err(KhError::Permission(if stderr.trim().is_empty() {
                "修改 ssh-agent 启动类型需要管理员权限".into()
            } else {
                format!("设置失败：{}", stderr.trim())
            }));
        }
        let _ = stdout;
        // 若开启自启，顺手确保当前也在运行
        if enabled {
            let _ = start_agent();
        }
    }
    #[cfg(not(windows))]
    {
        let mut p = crate::prefs::read_prefs()?;
        p.agent_autostart = enabled;
        crate::prefs::write_prefs(&p)?;
    }

    // 同步偏好记录
    if let Ok(mut p) = crate::prefs::read_prefs() {
        p.agent_autostart = enabled;
        let _ = crate::prefs::write_prefs(&p);
    }

    crate::audit::log(
        crate::audit::CAT_AGENT,
        "agent.autostart",
        if enabled {
            "启用 ssh-agent 开机自启"
        } else {
            "关闭 ssh-agent 开机自启"
        },
        "ok",
        "",
        "",
    );
    Ok(status())
}

// ─────────────────────── 工具 ───────────────────────

/// 执行命令并捕获输出，返回 (退出码, stdout, stderr)
fn run_capture(exe: &std::path::Path, args: &[&str]) -> KhResult<(i32, String, String)> {
    let out = run_capture_env(exe, args, &[], Duration::from_secs(30))?;
    if out.timed_out {
        return Err(KhError::CommandFailed(format!("执行 {} 超时", exe.display())));
    }
    Ok((out.code, out.stdout, out.stderr))
}

struct CmdOutput {
    code: i32,
    stdout: String,
    stderr: String,
    timed_out: bool,
}

/// 执行命令并捕获输出，支持附加环境变量与超时终止。
/// 子进程的 stdout/stderr 由独立线程读取，避免管道写满导致死锁；
/// 超时后 kill 子进程并回收，防止错误口令下 ssh-add 反复询问造成卡死。
fn run_capture_env(
    exe: &std::path::Path,
    args: &[&str],
    envs: &[(String, String)],
    timeout: Duration,
) -> KhResult<CmdOutput> {
    let mut cmd = crate::perms::hidden_command(&exe.to_string_lossy());
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| KhError::CommandFailed(format!("无法执行 {}：{}", exe.display(), e)))?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stdout_pipe {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stderr_pipe {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });

    let start = Instant::now();
    let mut timed_out = false;
    let mut exit_code = -1;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                exit_code = st.code().unwrap_or(-1);
                break;
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(KhError::CommandFailed(format!(
                    "等待 {} 退出失败：{}",
                    exe.display(),
                    e
                )));
            }
        }
    }

    let out_buf = out_thread.join().unwrap_or_default();
    let err_buf = err_thread.join().unwrap_or_default();
    Ok(CmdOutput {
        code: exit_code,
        stdout: String::from_utf8_lossy(&out_buf).to_string(),
        stderr: String::from_utf8_lossy(&err_buf).to_string(),
        timed_out,
    })
}

/// 供 UI 展示的 agent 相关命令（透明化，让用户知道程序会调用什么）
pub fn preview_cmd(action: &str) -> String {
    match action {
        "list" => "ssh-add -l".into(),
        "start" => {
            if cfg!(windows) {
                "powershell Start-Service ssh-agent".into()
            } else {
                "ssh-agent -s".into()
            }
        }
        "stop" => {
            if cfg!(windows) {
                "powershell Stop-Service ssh-agent".into()
            } else {
                "ssh-agent -k".into()
            }
        }
        "add" => "ssh-add <keyfile>".into(),
        "remove" => "ssh-add -d <keyfile>".into(),
        "clear" => "ssh-add -D".into(),
        other => other.to_string(),
    }
}
