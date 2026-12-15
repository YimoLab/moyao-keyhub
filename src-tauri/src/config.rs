//! SSH Config 可视化编辑（PRD 3.1.3）
//!
//! 能力：
//! 1. 解析 `~/.ssh/config` 为结构化 Host 列表（保留非托管内容）
//! 2. 智能校验：Host 重复、IdentityFile 不存在、端口格式、User 合法性
//! 3. 安全保存：写入前自动备份，支持一键回滚；保存后自动 600 权限
//! 4. Raw / Form 双模式：Raw 模式直接编辑全文，Form 模式仅改动托管块
//!
//! 设计约束（PRD 7.2）：只碰 `~/.ssh/config`，不做任何网络请求。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::env;
use crate::error::{KhError, KhResult};
use crate::paths;
use crate::perms;
use crate::time_util;

/// 托管块标记：由墨钥写入的 Host 段落会被这两行包裹，便于精准替换
const MGR_BEGIN: &str = "# ─── KeyHub managed block begin ───";
const MGR_END: &str = "# ─── KeyHub managed block end ───";

/// 关闭「同时匹配主机名本身」时写入托管块的标记注释。
/// 只在托管块内识别，避免误伤用户自己写的同文注释。
const MATCH_HOSTNAME_OFF_MARK: &str = "# KeyHub: matchHostname off";

fn default_true() -> bool {
    true
}

/// 单个 Host 的托管字段
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostEntry {
    /// 唯一 id（前端用，写入时忽略），格式 `h_<timestamp>_<idx>`
    #[serde(default)]
    pub id: String,
    /// Host 别名（必填）
    pub alias: String,
    /// HostName，可空
    #[serde(default)]
    pub hostname: String,
    /// 是否同时匹配 HostName 本身（默认开启）：
    /// 开启时 Host 行写成 `Host <alias> <hostname>`，别名与原始主机名都能命中本段；
    /// 关闭时只写 `Host <alias>`，并在托管块里留一行关闭标记以便再次解析时保持关闭。
    #[serde(default = "default_true")]
    pub match_hostname: bool,
    /// 端口，0 或空表示未显式配置
    #[serde(default)]
    pub port: u32,
    /// 登录用户
    #[serde(default)]
    pub user: String,
    /// IdentityFile 路径（可能含 ~）
    #[serde(default)]
    pub identity: String,
    /// 备注（写进注释，仅托管块支持）
    #[serde(default)]
    pub note: String,
    /// 额外参数：本行原文里未被识别的键值对，原样保留
    #[serde(default)]
    pub extra: Vec<[String; 2]>,
    /// 该 Host 是否由墨钥托管（决定 Form 模式能否改写）
    #[serde(default)]
    pub managed: bool,
    /// 在原文中的起始行（0 基，仅解析结果有效）
    #[serde(default)]
    pub line: usize,
}

impl Default for HostEntry {
    fn default() -> Self {
        Self {
            id: String::new(),
            alias: String::new(),
            hostname: String::new(),
            match_hostname: true,
            port: 0,
            user: String::new(),
            identity: String::new(),
            note: String::new(),
            extra: Vec::new(),
            managed: false,
            line: 0,
        }
    }
}

/// 解析结果
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigDoc {
    /// 是否存在 config 文件
    pub exists: bool,
    /// 绝对路径
    pub path: String,
    /// 美化路径
    pub pretty_path: String,
    /// 权限串
    pub perm_display: Option<String>,
    /// 权限是否合规（未加密的 config 允许 600 / 644，但 600 更佳）
    pub perm_compliant: bool,
    /// 结构化 Host 列表
    pub hosts: Vec<HostEntry>,
    /// 文件全文（Raw 模式编辑用）
    pub raw: String,
    /// 是否有墨钥托管块
    pub has_managed_block: bool,
    /// 全局段（Host * 之后、第一个具体 Host 之前的顶层指令）原文行
    pub globals: Vec<String>,
}

/// 校验问题
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckIssue {
    /// `error` | `warn` | `info`
    pub level: String,
    /// 关联的 Host 别名，空表示全局
    #[serde(default)]
    pub alias: String,
    /// 问题描述
    pub message: String,
    /// 修复建议
    #[serde(default)]
    pub hint: String,
}

/// 备份条目
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigBackup {
    /// 备份文件名
    pub name: String,
    /// 绝对路径
    pub path: String,
    /// 美化路径
    pub pretty_path: String,
    /// 触发原因：save / rollback / edit
    pub reason: String,
    /// 创建时间 RFC3339
    pub created_at: String,
    /// 文件大小
    pub size: u64,
    /// 行数
    pub lines: usize,
}

/// 保存结果
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveResult {
    /// 备份文件名（用于提示"已备份为 xxx"）
    pub backup: Option<String>,
    /// 写入后的行数
    pub lines: usize,
    /// 写入后的字节数
    pub bytes: usize,
}

// ─────────────────────────── 解析 ───────────────────────────

/// 读取并解析 config。文件不存在时返回空骨架而非报错。
pub fn read_config() -> KhResult<ConfigDoc> {
    let path = paths::ssh_config_path()?;
    let pretty = paths::pretty(&path);

    if !path.exists() {
        return Ok(ConfigDoc {
            exists: false,
            path: path.to_string_lossy().to_string(),
            pretty_path: pretty,
            perm_display: None,
            perm_compliant: true,
            hosts: Vec::new(),
            raw: String::new(),
            has_managed_block: false,
            globals: Vec::new(),
        });
    }

    let raw = std::fs::read_to_string(&path)?;
    let (hosts, globals) = parse_hosts(&raw)?;
    let st = perms::stat(&path, false).ok();
    let has_managed = raw.contains(MGR_BEGIN);

    Ok(ConfigDoc {
        exists: true,
        path: path.to_string_lossy().to_string(),
        pretty_path: pretty,
        perm_display: st.as_ref().map(|s| s.display.clone()),
        perm_compliant: st.as_ref().map(|s| s.compliant).unwrap_or(true),
        hosts,
        raw,
        has_managed_block: has_managed,
        globals,
    })
}

/// 把 config 文本解析为 Host 列表 + 全局段。
///
/// 解析规则（对齐 OpenSSH）：
/// - `Host` 行开始一个新段落，`Host a b` 取第一个别名作为展示别名，其余进 extra
/// - 指令大小写不敏感，`Key = Value` 与 `Key Value` 都接受
/// - `#` 开头为注释；行尾 `#` 不视为注释（OpenSSH 也不支持行尾注释）
/// - `Match` 段整段归入 extra，不拆解
pub fn parse_hosts(raw: &str) -> KhResult<(Vec<HostEntry>, Vec<String>)> {
    let mut hosts: Vec<HostEntry> = Vec::new();
    let mut globals: Vec<String> = Vec::new();
    let mut cur: Option<HostEntry> = None;
    let mut in_managed = false;
    let mut pending_note = String::new();
    let mut pending_match_off = false;

    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();

        // 托管块标记
        if trimmed == MGR_BEGIN {
            in_managed = true;
            continue;
        }
        if trimmed == MGR_END {
            in_managed = false;
            continue;
        }

        // 注释行：托管块内 `# 别名 · 备注 · 由墨钥管理` 作为备注来源
        if trimmed.starts_with('#') {
            if in_managed {
                if trimmed == MATCH_HOSTNAME_OFF_MARK {
                    pending_match_off = true;
                    continue;
                }
                if let Some(rest) = trimmed.trim_start_matches('#').trim().strip_prefix("───") {
                    let body = rest.trim().trim_end_matches("───").trim();
                    // 形如 `github-work · 工作账号 · 由墨钥管理`
                    // 无备注时只有 `别名 · 由墨钥管理`，第二段是固定后缀，不能当成用户备注，
                    // 否则加载后备注框与列表都会显示「由墨钥管理」，预览还会重复两次。
                    let parts: Vec<&str> = body.split('·').map(|s| s.trim()).collect();
                    if parts.len() >= 2 && !parts[1].is_empty() && parts[1] != "由墨钥管理" {
                        pending_note = parts[1].to_string();
                    }
                }
            }
            continue;
        }

        if trimmed.is_empty() {
            continue;
        }

        let (key, value) = split_kv(trimmed);

        if key.eq_ignore_ascii_case("host") {
            // 落库上一个
            if let Some(mut h) = cur.take() {
                drop_hostname_from_extra(&mut h);
                hosts.push(h);
            }
            if value.trim() == "*" {
                // 通配段：作为全局段处理，不进入 Host 列表
                cur = None;
                pending_match_off = false;
                globals.push(line.to_string());
                continue;
            }
            let mut aliases: Vec<String> = value.split_whitespace().map(|s| s.to_string()).collect();
            let alias = aliases.first().cloned().unwrap_or_default();
            let mut extra: Vec<[String; 2]> = Vec::new();
            for a in aliases.drain(1..) {
                extra.push(["HostAlias".into(), a]);
            }
            let note = std::mem::take(&mut pending_note);
            let match_hostname = !std::mem::take(&mut pending_match_off);
            cur = Some(HostEntry {
                id: format!("h_{}_{}", idx, hosts.len()),
                alias,
                match_hostname,
                managed: in_managed,
                note,
                extra,
                line: idx,
                ..Default::default()
            });
            continue;
        }

        // 无 Host 上下文 → 全局指令
        let Some(h) = cur.as_mut() else {
            globals.push(line.to_string());
            continue;
        };

        match key.to_ascii_lowercase().as_str() {
            "hostname" => h.hostname = value.to_string(),
            "port" => h.port = value.trim().parse::<u32>().unwrap_or(0),
            "user" => h.user = value.to_string(),
            "identityfile" => h.identity = value.to_string(),
            // IdentitiesOnly 由 identity 派生：渲染托管块时会在 IdentityFile 之后
            // 统一补一行。这里若再收进 extra，每保存一次就会多追加一行，
            // 最终在 config 里累积成一长串重复项。
            "identitiesonly" => {}
            _ => h.extra.push([key.to_string(), value.to_string()]),
        }
    }

    if let Some(mut h) = cur.take() {
        drop_hostname_from_extra(&mut h);
        hosts.push(h);
    }

    Ok((hosts, globals))
}

/// Host 行里显式写出的 HostName 模式由「同时匹配主机名」开关统一管理，
/// 解析收尾时从 extra 的 HostAlias 中移除，避免渲染时重复写出。
fn drop_hostname_from_extra(h: &mut HostEntry) {
    let hostname = h.hostname.trim();
    if !h.match_hostname || hostname.is_empty() {
        return;
    }
    h.extra.retain(|pair| {
        !(pair[0] == "HostAlias" && pair[1].trim().eq_ignore_ascii_case(hostname))
    });
}

/// 该条目在 `Host` 行上实际声明的匹配模式（去重、忽略大小写）。
///
/// 顺序：别名 → HostName（开关开启且与别名不同）→ 额外 HostAlias。
pub(crate) fn host_match_patterns(h: &HostEntry) -> Vec<String> {
    let mut patterns: Vec<String> = Vec::new();
    let alias = h.alias.trim();
    if !alias.is_empty() {
        patterns.push(alias.to_string());
    }
    let mut push = |p: &str| {
        let p = p.trim();
        if p.is_empty() || p.contains(char::is_whitespace) {
            return;
        }
        if patterns.iter().any(|x| x.eq_ignore_ascii_case(p)) {
            return;
        }
        patterns.push(p.to_string());
    };
    if h.match_hostname {
        push(&h.hostname);
    }
    for pair in &h.extra {
        if pair[0] == "HostAlias" {
            push(&pair[1]);
        }
    }
    patterns
}

/// 拆 `Key Value` / `Key=Value` / `Key = Value`
fn split_kv(line: &str) -> (&str, &str) {
    if let Some(eq) = line.find('=') {
        let k = line[..eq].trim();
        let v = line[eq + 1..].trim();
        // 只有 key 部分不含空格时才认定是 `=` 形式，避免误切 `ProxyCommand x=y`
        if !k.contains(' ') && !k.is_empty() {
            return (k, v);
        }
    }
    match line.find(char::is_whitespace) {
        Some(sp) => (line[..sp].trim(), line[sp..].trim()),
        None => (line.trim(), ""),
    }
}

/// 生成结构化 Host 列表对应的托管块文本
pub fn render_managed_block(hosts: &[HostEntry]) -> String {
    let mut out = String::new();
    out.push_str(MGR_BEGIN);
    out.push('\n');
    for h in hosts {
        let note = h.note.trim();
        if note.is_empty() || note == "由墨钥管理" {
            out.push_str(&format!("# ─── {} · 由墨钥管理\n", h.alias));
        } else {
            out.push_str(&format!("# ─── {} · {} · 由墨钥管理\n", h.alias, note));
        }
        if !h.match_hostname {
            out.push_str(MATCH_HOSTNAME_OFF_MARK);
            out.push('\n');
        }
        let patterns = host_match_patterns(h);
        if patterns.is_empty() {
            out.push_str(&format!("Host {}\n", h.alias));
        } else {
            out.push_str(&format!("Host {}\n", patterns.join(" ")));
        }
        if !h.hostname.trim().is_empty() {
            out.push_str(&format!("    HostName {}\n", h.hostname.trim()));
        }
        if h.port > 0 {
            out.push_str(&format!("    Port {}\n", h.port));
        }
        if !h.user.trim().is_empty() {
            out.push_str(&format!("    User {}\n", h.user.trim()));
        }
        if !h.identity.trim().is_empty() {
            out.push_str(&format!("    IdentityFile {}\n", h.identity.trim()));
            out.push_str("    IdentitiesOnly yes\n");
        }
        for pair in &h.extra {
            if pair[0] == "HostAlias" {
                continue;
            }
            if pair[0].is_empty() {
                continue;
            }
            // 旧版本保存时可能已把 IdentitiesOnly 写进 extra；
            // 该指令由上面的 IdentityFile 分支统一生成，这里跳过以免重复累积。
            if pair[0].eq_ignore_ascii_case("IdentitiesOnly") {
                continue;
            }
            out.push_str(&format!("    {} {}\n", pair[0], pair[1]));
        }
    }
    out.push_str(MGR_END);
    out.push('\n');
    out
}

/// 用新的托管块替换原文中的旧托管块；没有旧块则追加到末尾。
/// 移除原文中所有具体 Host 段，保留 `Host *` 全局段与段外内容。
///
/// 用于首次接管（原文没有托管块）：新托管块会完整描述表单里的 Host，
/// 若同时保留旧 Host 段，OpenSSH 只采用先匹配的旧段，表单修改会静默失效；
/// 旧段里的行尾注释等问题还会让保存被校验拦截。
fn strip_host_sections(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut dropping = false;
    for line in raw.lines() {
        let (key, value) = split_kv(line.trim());
        if key.eq_ignore_ascii_case("host") {
            // `Host *` 是全局默认段，必须保留；其余具体 Host 段整体移除
            let wildcard = value.split_whitespace().next() == Some("*");
            dropping = !wildcard;
            if !dropping {
                out.push_str(line);
                out.push('\n');
            }
            continue;
        }
        if dropping {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

pub fn apply_managed(raw: &str, hosts: &[HostEntry]) -> String {
    let block = render_managed_block(hosts);
    let Some(b) = raw.find(MGR_BEGIN) else {
        // 无托管块：首次接管。
        // 直接追加会让旧 Host 段与新托管块并存，所以先剥离旧的具体 Host 段。
        let stripped = strip_host_sections(raw);
        let mut base = stripped.trim_end().to_string();
        if !base.is_empty() {
            base.push_str("\n\n");
        }
        base.push_str(&block);
        return base;
    };
    let Some(e) = raw[b..].find(MGR_END) else {
        // 有开始没结束：整段替换到文件尾
        let mut head = raw[..b].to_string();
        if !head.is_empty() && !head.ends_with('\n') {
            head.push('\n');
        }
        head.push_str(&block);
        return head;
    };
    let end = b + e + MGR_END.len();
    // 吃掉结束标记后紧跟的一个换行
    let mut end2 = end;
    if raw[end2..].starts_with("\r\n") {
        end2 += 2;
    } else if raw[end2..].starts_with('\n') {
        end2 += 1;
    }
    let mut out = String::with_capacity(raw.len());
    out.push_str(&raw[..b]);
    out.push_str(&block);
    out.push_str(&raw[end2..]);
    out
}

// ─────────────────────────── 校验 ───────────────────────────

/// 智能校验（PRD 3.1.3「智能校验」）
pub fn validate_hosts(hosts: &[HostEntry]) -> Vec<CheckIssue> {
    let mut issues = Vec::new();
    let ssh = paths::ssh_dir().ok();

    // 1) 别名唯一性与合法性
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for h in hosts {
        let a = h.alias.trim();
        if a.is_empty() {
            issues.push(CheckIssue {
                level: "error".into(),
                alias: String::new(),
                message: "存在未填写别名的 Host".into(),
                hint: "别名是 config 的索引键，必须填写，例如 github-work".into(),
            });
            continue;
        }
        if a.contains('*') || a.contains('?') || a.contains('!') {
            issues.push(CheckIssue {
                level: "warn".into(),
                alias: a.into(),
                message: format!("别名 `{}` 含通配符，可能与其它 Host 产生匹配冲突", a),
                hint: "如需通配匹配，建议改为显式的具体别名并在应用层区分".into(),
            });
        }
        if a.contains(char::is_whitespace) {
            issues.push(CheckIssue {
                level: "error".into(),
                alias: a.into(),
                message: format!("别名 `{}` 含空格，OpenSSH 会将其拆成多个模式", a),
                hint: "使用连字符或下划线代替空格，例如 my-server".into(),
            });
        }
        *seen.entry(a.to_ascii_lowercase()).or_insert(0) += 1;
    }
    for (alias, n) in seen.iter() {
        if *n > 1 {
            issues.push(CheckIssue {
                level: "error".into(),
                alias: alias.clone(),
                message: format!("Host 重复：`{}` 出现了 {} 次", alias, n),
                hint: "OpenSSH 只采用第一个匹配段，重复项会让后续配置静默失效，请删除或重命名".into(),
            });
        }
    }

    for h in hosts {
        let a = h.alias.trim();

        // 2) 端口格式
        if h.port > 65535 {
            issues.push(CheckIssue {
                level: "error".into(),
                alias: a.into(),
                message: format!("端口 {} 超出 1-65535 范围", h.port),
                hint: "改为 22 或服务实际监听端口".into(),
            });
        }

        // 3) 主机名
        if h.hostname.trim().is_empty() {
            issues.push(CheckIssue {
                level: "warn".into(),
                alias: a.into(),
                message: "未配置 HostName，将直接按别名解析域名".into(),
                hint: "若别名只是代号，请补上真实域名或 IP".into(),
            });
        } else if h.hostname.contains(char::is_whitespace) {
            // 行尾 `#` 不是注释：OpenSSH 会把整行算进 HostName，这是最常见的误写
            let inline_comment = h.hostname.contains('#');
            issues.push(CheckIssue {
                level: "error".into(),
                alias: a.into(),
                message: if inline_comment {
                    "HostName 含空格，`#` 之后可能被误当作注释".into()
                } else {
                    "HostName 含空格".into()
                },
                hint: if inline_comment {
                    "OpenSSH 不支持行尾注释，`#` 之后的内容会被算进 HostName；请把注释移到单独一行".into()
                } else {
                    "去掉空格，IP 或域名都不能带空格".into()
                },
            });
        }

        // 4) 用户
        if h.user.trim().is_empty() {
            issues.push(CheckIssue {
                level: "info".into(),
                alias: a.into(),
                message: "未配置 User，将使用当前系统用户名".into(),
                hint: "云端服务器通常需要显式指定，如 root / ubuntu".into(),
            });
        } else {
            let user = h.user.trim();
            if user.contains('@') {
                issues.push(CheckIssue {
                    level: "error".into(),
                    alias: a.into(),
                    message: "User 里出现了 @ 符号".into(),
                    hint: "User 只填用户名，主机名写在 HostName 字段".into(),
                });
            } else if user.contains('/') || user.contains('\\') {
                // 典型误填：把 clone 地址里的仓库路径（org/repo）当成了 User。
                // ssh 会拿它当登录名，服务端必然拒绝，提前拦住比事后猜「公钥没加」高效得多。
                issues.push(CheckIssue {
                    level: "error".into(),
                    alias: a.into(),
                    message: format!("User 里出现了路径分隔符：{}", user),
                    hint: "User 只填登录用户名；Git 托管平台通常固定为 git，仓库路径（如 org/repo）只属于 clone 地址，不必写进 config".into(),
                });
            } else if user.contains(':') {
                issues.push(CheckIssue {
                    level: "error".into(),
                    alias: a.into(),
                    message: format!("User 里出现了冒号：{}", user),
                    hint: "`host:path` 是 clone 地址的写法；User 只填登录名，主机名写 HostName，仓库路径只用于 clone".into(),
                });
            } else if user.contains(char::is_whitespace) {
                issues.push(CheckIssue {
                    level: "error".into(),
                    alias: a.into(),
                    message: "User 含空格".into(),
                    hint: "去掉空格，登录用户名不能包含空白字符".into(),
                });
            }
        }

        // 5) IdentityFile 存在性
        let idf = h.identity.trim();
        if idf.is_empty() {
            issues.push(CheckIssue {
                level: "warn".into(),
                alias: a.into(),
                message: "未指定 IdentityFile，将回退到默认密钥或口令登录".into(),
                hint: "建议显式指定密钥，避免认证走到不确定的默认项".into(),
            });
        } else {
            let expanded = paths::expand(idf);
            let found = match expanded {
                Ok(p) if p.is_file() => true,
                _ => ssh
                    .as_ref()
                    .map(|d| {
                        let name = idf.rsplit(['/', '\\']).next().unwrap_or(idf);
                        d.join(name).is_file()
                    })
                    .unwrap_or(false),
            };
            if !found {
                issues.push(CheckIssue {
                    level: "error".into(),
                    alias: a.into(),
                    message: format!("IdentityFile 指向的密钥不存在：{}", idf),
                    hint: "检查路径拼写，或先在密钥库中生成该密钥".into(),
                });
            }
        }
    }

    // 6) 同一匹配模式被多个 Host 段命中：
    // OpenSSH 只采用第一个匹配的段，被遮蔽条目的密钥/用户会静默失效。
    // 典型触发场景：同一主机配多把密钥（github-work / github-personal 都 HostName github.com），
    // 两条都默认开启「同时匹配主机名」时会一起匹配 github.com。
    let mut pattern_owner: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for h in hosts {
        let a = h.alias.trim();
        if a.is_empty() {
            continue;
        }
        let patterns = host_match_patterns(h);
        let mut masked: Option<(String, String)> = None;
        let mut fresh: Vec<String> = Vec::new();
        for p in patterns {
            if p.contains('*')
                || p.contains('?')
                || p.contains('!')
                || p.contains(char::is_whitespace)
            {
                continue;
            }
            let key = p.to_ascii_lowercase();
            match pattern_owner.get(&key) {
                Some(first) if !first.eq_ignore_ascii_case(a) => {
                    if masked.is_none() {
                        masked = Some((p.clone(), first.clone()));
                    }
                }
                Some(_) => {}
                None => fresh.push(key),
            }
        }
        for key in fresh {
            pattern_owner.entry(key).or_insert_with(|| a.to_string());
        }
        if let Some((pat, first)) = masked {
            issues.push(CheckIssue {
                level: "warn".into(),
                alias: a.into(),
                message: format!(
                    "匹配模式 `{}` 已被先出现的 Host「{}」占用，本条目对该地址不会生效",
                    pat, first
                ),
                hint: "OpenSSH 只采用第一个匹配的 Host 段；同一主机配多把密钥时请关闭其中一条的「同时匹配主机名本身」，或调整条目顺序".into(),
            });
        }
    }

    issues
}

// ─────────────────────────── 备份 / 保存 ───────────────────────────

/// 备份当前 config，返回备份文件名。config 不存在时返回 None。
fn backup_current(reason: &str) -> KhResult<Option<String>> {
    let src = paths::ssh_config_path()?;
    if !src.is_file() {
        return Ok(None);
    }
    let dir = paths::config_backup_dir()?;
    let stamp = time_util::file_stamp();
    let name = format!("config.{}.{}.bak", stamp, reason);
    let dst = dir.join(&name);
    std::fs::copy(&src, &dst)?;
    Ok(Some(name))
}

/// 保存 config 全文。
///
/// 流程（PRD 3.1.3「安全保存」）：
/// 1. 校验内容可解析
/// 2. 自动备份现有文件
/// 3. 原子写入（先写临时文件再 rename，避免中途断电损坏 config）
/// 4. 修复权限为 600
pub fn write_config(content: &str) -> KhResult<SaveResult> {
    // 1) 内容自检：能被解析，且不存在致命结构问题
    let (hosts, _) = parse_hosts(content)?;
    let issues = validate_hosts(&hosts);
    let fatal: Vec<&CheckIssue> = issues.iter().filter(|i| i.level == "error").collect();
    if !fatal.is_empty() {
        // 一次性列出全部错误，并带上 Host 别名与修复建议：
        // 只返回第一条、或只说「校验未通过」，用户无法知道该改哪个 Host。
        let detail = fatal
            .iter()
            .map(|i| {
                let who = if i.alias.trim().is_empty() {
                    String::new()
                } else {
                    format!("Host「{}」：", i.alias.trim())
                };
                if i.hint.is_empty() {
                    format!("{}{}", who, i.message)
                } else {
                    format!("{}{}。{}", who, i.message, i.hint)
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        return Err(KhError::InvalidInput(format!(
            "配置未通过校验（{} 个错误）：\n{}",
            fatal.len(),
            detail
        )));
    }

    // 2) 备份
    let backup = backup_current("save")?;

    // 3) 原子写入
    let path = paths::ssh_config_path()?;
    let dir = path
        .parent()
        .ok_or_else(|| KhError::InvalidInput("config 路径异常".into()))?;
    paths::ensure_dir(dir)?;
    let tmp = dir.join(".config.keyhub.tmp");
    std::fs::write(&tmp, content.as_bytes())?;
    // Windows 上 rename 到已存在文件会失败，先移除目标
    if path.exists() {
        let _ = std::fs::remove_file(&path);
    }
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        KhError::Io(e.to_string())
    })?;

    // 4) 权限（config 是文件 → 600）
    let _ = perms::fix(&path, false);

    Ok(SaveResult {
        backup,
        lines: content.lines().count(),
        bytes: content.len(),
    })
}

/// 保存结构化 Host 列表（Form 模式）：只重写托管块，保留其它内容。
pub fn write_hosts(hosts: &[HostEntry]) -> KhResult<SaveResult> {
    let current = read_config()?;
    let updated = apply_managed(&current.raw, hosts);
    write_config(&updated)
}

/// 列出所有 config 备份（按时间倒序）
pub fn list_backups() -> KhResult<Vec<ConfigBackup>> {
    let dir = paths::config_backup_dir()?;
    let mut out: Vec<ConfigBackup> = Vec::new();
    let rd = match std::fs::read_dir(&dir) {
        Ok(r) => r,
        Err(_) => return Ok(out),
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("config.") || !name.ends_with(".bak") {
            continue;
        }
        let lines = std::fs::read_to_string(&p)
            .map(|s| s.lines().count())
            .unwrap_or(0);
        out.push(ConfigBackup {
            name: name.clone(),
            path: p.to_string_lossy().to_string(),
            pretty_path: paths::pretty(&p),
            reason: name
                .trim_end_matches(".bak")
                .rsplit('.')
                .next()
                .unwrap_or("save")
                .to_string(),
            created_at: time_util::file_time_rfc3339(&p).unwrap_or_default(),
            size: std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0),
            lines,
        });
    }
    // 文件名内嵌时间戳，倒序即为时间倒序
    out.sort_by(|a, b| b.name.cmp(&a.name));
    Ok(out)
}

/// 回滚到指定备份（PRD 3.1.3「一键回滚」）。
/// 回滚前会把当前文件另存为一份 `rollback` 备份，保证操作可逆。
pub fn rollback_config(name: &str) -> KhResult<SaveResult> {
    // 防路径穿越：备份名必须是纯文件名
    let safe = Path::new(name)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .ok_or_else(|| KhError::InvalidInput("备份名非法".into()))?;
    if safe != name {
        return Err(KhError::InvalidInput("备份名不能包含路径分隔符".into()));
    }

    let dir = paths::config_backup_dir()?;
    let src = dir.join(&safe);
    if !src.is_file() {
        return Err(KhError::NotFound(format!("备份不存在：{}", name)));
    }

    // 回滚前的现场保护
    let _ = backup_current("rollback");

    let content = std::fs::read_to_string(&src)?;
    let path = paths::ssh_config_path()?;
    let tmp = path.with_file_name(".config.keyhub.tmp");
    std::fs::write(&tmp, content.as_bytes())?;
    if path.exists() {
        let _ = std::fs::remove_file(&path);
    }
    std::fs::rename(&tmp, &path).map_err(|e| KhError::Io(e.to_string()))?;
    // 回滚后的 config 同样是文件 → 600
    let _ = perms::fix(&path, false);

    Ok(SaveResult {
        backup: Some(safe),
        lines: content.lines().count(),
        bytes: content.len(),
    })
}

/// 读取某个备份的全文（供预览）
pub fn read_backup(name: &str) -> KhResult<String> {
    let safe = Path::new(name)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .ok_or_else(|| KhError::InvalidInput("备份名非法".into()))?;
    if safe != name {
        return Err(KhError::InvalidInput("备份名不能包含路径分隔符".into()));
    }
    let p = paths::config_backup_dir()?.join(&safe);
    if !p.is_file() {
        return Err(KhError::NotFound(format!("备份不存在：{}", name)));
    }
    Ok(std::fs::read_to_string(&p)?)
}

/// 删除一个备份（保留用户主动清理的能力）
pub fn delete_backup(name: &str) -> KhResult<()> {
    let safe = Path::new(name)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .ok_or_else(|| KhError::InvalidInput("备份名非法".into()))?;
    if safe != name {
        return Err(KhError::InvalidInput("备份名不能包含路径分隔符".into()));
    }
    let p = paths::config_backup_dir()?.join(&safe);
    if !p.is_file() {
        return Err(KhError::NotFound(format!("备份不存在：{}", name)));
    }
    std::fs::remove_file(&p)?;
    Ok(())
}

/// 提取 config 中引用到的所有 IdentityFile（供密钥库做「被引用」标记）
pub fn referenced_identities() -> Vec<String> {
    let Ok(p) = paths::ssh_config_path() else {
        return Vec::new();
    };
    let Ok(raw) = std::fs::read_to_string(&p) else {
        return Vec::new();
    };
    let Ok((hosts, _)) = parse_hosts(&raw) else {
        return Vec::new();
    };
    hosts
        .iter()
        .filter(|h| !h.identity.trim().is_empty())
        .map(|h| h.identity.trim().to_string())
        .collect()
}

/// 生成一个可用的 Host 别名建议（避免与现有重复）
pub fn suggest_alias(base: &str) -> String {
    let Ok(raw) = std::fs::read_to_string(paths::ssh_config_path().unwrap_or_default()) else {
        return base.to_string();
    };
    let Ok((hosts, _)) = parse_hosts(&raw) else {
        return base.to_string();
    };
    let existing: std::collections::HashSet<String> = hosts
        .iter()
        .map(|h| h.alias.to_ascii_lowercase())
        .collect();
    if !existing.contains(&base.to_ascii_lowercase()) {
        return base.to_string();
    }
    for i in 2..1000 {
        let cand = format!("{}-{}", base, i);
        if !existing.contains(&cand.to_ascii_lowercase()) {
            return cand;
        }
    }
    base.to_string()
}

/// 备份目录绝对路径
pub fn backup_dir_path() -> KhResult<PathBuf> {
    paths::config_backup_dir()
}

/// 生成一份「示例 config」内容（首次使用引导）
pub fn sample_config() -> String {
    let user = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "your-user".into());
    let host = env::hostname().unwrap_or_else(|| "example.com".into());
    format!(
        "# 由墨钥生成的初始配置\n\
         # 修改后会自动备份，可随时一键回滚\n\
         \n\
         Host {}\n\
         \x20   HostName {}\n\
         \x20   User {}\n\
         \x20   Port 22\n\
         \x20   IdentityFile ~/.ssh/id_ed25519\n\
         \x20   IdentitiesOnly yes\n",
        "my-server", host, user
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 首次接管：原文没有托管块时，旧 Host 段必须被移除，
    /// 否则新托管块与旧段并存，OpenSSH 会优先使用旧段，表单修改不生效。
    #[test]
    fn first_save_replaces_existing_host_sections() {
        let raw = "# config\n\n# 旧配置\nHost old\n  HostName old.example.com # 行尾注释\n  Port 22\n\nHost *\n  ServerAliveInterval 30\n";
        let hosts = vec![HostEntry {
            alias: "new".into(),
            hostname: "new.example.com".into(),
            port: 22,
            ..Default::default()
        }];
        let out = apply_managed(raw, &hosts);

        assert!(!out.contains("Host old"), "旧 Host 段应被替换: {out}");
        assert!(out.contains("Host *"), "全局段应保留: {out}");
        assert!(out.contains("Host new"));

        let (parsed, _) = parse_hosts(&out).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].alias, "new");
        assert!(validate_hosts(&parsed).iter().all(|i| i.level != "error"));
    }

    /// 行尾 `#` 不是注释，会被算进 HostName，提示必须说明怎么改。
    #[test]
    fn inline_comment_on_hostname_is_reported_with_hint() {
        let hosts = vec![HostEntry {
            alias: "gl".into(),
            hostname: "gitlab.example.com # ip地址或者域名".into(),
            ..Default::default()
        }];
        let err = validate_hosts(&hosts)
            .into_iter()
            .find(|i| i.level == "error")
            .expect("应报错");
        assert_eq!(err.alias, "gl");
        assert!(err.hint.contains("行尾注释"), "hint 应说明行尾注释: {err:?}");
    }

    /// 备注默认值不应被渲染两次。
    #[test]
    fn managed_note_is_not_duplicated() {
        let hosts = vec![HostEntry {
            alias: "a".into(),
            note: "由墨钥管理".into(),
            ..Default::default()
        }];
        let block = render_managed_block(&hosts);
        assert!(!block.contains("由墨钥管理 · 由墨钥管理"), "{block}");
    }

    /// 把 clone 地址里的仓库路径当成 User 是高频误填，必须拦下并指向 git 用户。
    #[test]
    fn repository_path_in_user_is_reported() {
        let hosts = vec![HostEntry {
            alias: "ftms".into(),
            hostname: "codehub.devcloud.cn-north-4.huaweicloud.com".into(),
            user: "ftms_dms_devops/DMSsrv-TCCN-Dev-leijing".into(),
            ..Default::default()
        }];
        let err = validate_hosts(&hosts)
            .into_iter()
            .find(|i| i.level == "error" && i.message.contains("User"))
            .expect("应报错");
        assert!(
            err.hint.contains("git"),
            "hint 应提示 Git 托管平台的用户名为 git: {err:?}"
        );
    }

    /// IdentitiesOnly 由 IdentityFile 派生：解析时不能进 extra，
    /// 否则每保存一次就多追加一行，config 里会累积出一长串重复指令。
    #[test]
    fn identities_only_is_not_accumulated_on_save() {
        let hosts = vec![HostEntry {
            alias: "gh".into(),
            hostname: "github.com".into(),
            identity: "~/.ssh/gh_ed25519".into(),
            ..Default::default()
        }];

        // 连续保存多次，模拟「保存 → 重新加载 → 再保存」
        let mut raw = String::new();
        for round in 0..3 {
            raw = apply_managed(&raw, &hosts);
            let (parsed, _) = parse_hosts(&raw).unwrap();
            assert!(
                parsed[0]
                    .extra
                    .iter()
                    .all(|p| !p[0].eq_ignore_ascii_case("IdentitiesOnly")),
                "第 {round} 轮 IdentitiesOnly 不应进入 extra: {:?}",
                parsed[0].extra
            );
        }

        assert_eq!(
            raw.matches("IdentitiesOnly yes").count(),
            1,
            "重复保存后应只有一行: {raw}"
        );
    }

    /// 旧版本已经写进 extra 的 IdentitiesOnly 在重新渲染时要去重。
    #[test]
    fn legacy_identities_only_in_extra_is_deduplicated() {
        let hosts = vec![HostEntry {
            alias: "gh".into(),
            identity: "~/.ssh/gh".into(),
            extra: vec![
                ["IdentitiesOnly".into(), "yes".into()],
                ["ForwardAgent".into(), "yes".into()],
            ],
            ..Default::default()
        }];
        let block = render_managed_block(&hosts);
        assert_eq!(block.matches("IdentitiesOnly").count(), 1, "{block}");
        assert!(block.contains("ForwardAgent yes"), "其它指令必须保留: {block}");
    }

    /// 默认开启「同时匹配主机名」：Host 行同时写别名与原始主机名，
    /// 且反复保存解析保持幂等，HostName 不会作为多余模式重复累积。
    #[test]
    fn match_hostname_renders_alias_and_hostname_idempotently() {
        let hosts = vec![HostEntry {
            alias: "FTMS-Huawei".into(),
            hostname: "codehub.devcloud.cn-north-4.huaweicloud.com".into(),
            user: "git".into(),
            identity: "~/.ssh/MoyaoZGY".into(),
            ..Default::default()
        }];
        assert!(hosts[0].match_hostname);
        let block = render_managed_block(&hosts);
        assert!(
            block.contains("Host FTMS-Huawei codehub.devcloud.cn-north-4.huaweicloud.com\n"),
            "Host 行应同时匹配别名与原始主机名: {block}"
        );

        let mut raw = String::new();
        for round in 0..3 {
            raw = apply_managed(&raw, &hosts);
            let (parsed, _) = parse_hosts(&raw).unwrap();
            assert_eq!(parsed.len(), 1);
            assert!(parsed[0].match_hostname, "第 {round} 轮开关应保持开启");
            assert!(
                parsed[0].extra.iter().all(|p| p[0] != "HostAlias"),
                "HostName 不应进 extra 的 HostAlias: {:?}",
                parsed[0].extra
            );
        }
        assert_eq!(
            raw.matches("codehub.devcloud.cn-north-4.huaweicloud.com").count(),
            2,
            "主机名只应出现在 Host 行与 HostName 各一次: {raw}"
        );
    }

    /// 关闭开关后保存再解析必须保持关闭（靠托管块内的标记注释持久化）。
    #[test]
    fn match_hostname_off_persists_across_roundtrip() {
        let hosts = vec![HostEntry {
            alias: "gh".into(),
            hostname: "github.com".into(),
            match_hostname: false,
            ..Default::default()
        }];
        let block = render_managed_block(&hosts);
        assert!(block.contains("# KeyHub: matchHostname off"), "{block}");
        assert!(block.contains("Host gh\n"), "Host 行只写别名: {block}");

        let raw = apply_managed("", &hosts);
        let (parsed, _) = parse_hosts(&raw).unwrap();
        assert!(!parsed[0].match_hostname, "再次解析应保持关闭");
        assert!(parsed[0].extra.iter().all(|p| p[0] != "HostAlias"));
        // 再保存一次不应把主机名加回去
        let raw2 = apply_managed(&raw, &parsed);
        assert!(raw2.contains("Host gh\n"), "{raw2}");
        assert!(!raw2.contains("Host gh github.com"), "{raw2}");
    }

    /// 用户手写的 `Host a b` 且 HostName 为 b 时，b 归开关管理，不会被重复渲染。
    #[test]
    fn hostname_pattern_on_host_line_is_absorbed_by_switch() {
        let raw = "Host ftms codehub.example.com\n    HostName codehub.example.com\n    User git\n";
        let (parsed, _) = parse_hosts(raw).unwrap();
        assert_eq!(parsed[0].alias, "ftms");
        assert!(parsed[0].match_hostname);
        assert!(
            parsed[0].extra.iter().all(|p| p[0] != "HostAlias"),
            "{:?}",
            parsed[0].extra
        );
        let out = apply_managed(raw, &parsed);
        assert!(out.contains("Host ftms codehub.example.com\n"), "{out}");
        assert!(!out.contains("Host ftms codehub.example.com codehub.example.com"), "{out}");
    }

    /// 非 HostName 的额外模式（原样保留）仍随 Host 行写出。
    #[test]
    fn extra_host_alias_is_preserved() {
        let raw = "Host gh gh-alias\n    HostName github.com\n";
        let (parsed, _) = parse_hosts(raw).unwrap();
        assert_eq!(parsed[0].extra, vec![["HostAlias".to_string(), "gh-alias".to_string()]]);
        let out = apply_managed(raw, &parsed);
        assert!(out.contains("Host gh github.com gh-alias\n"), "{out}");
    }

    /// 多条 Host 共用同一 HostName 且都开启开关时，后一条会被前一条遮蔽，必须提醒。
    #[test]
    fn hostname_collision_warns_masked_entry() {
        let hosts = vec![
            HostEntry {
                alias: "github-work".into(),
                hostname: "github.com".into(),
                ..Default::default()
            },
            HostEntry {
                alias: "github-personal".into(),
                hostname: "github.com".into(),
                ..Default::default()
            },
        ];
        let issues = validate_hosts(&hosts);
        let warn = issues
            .iter()
            .find(|i| i.level == "warn" && i.alias == "github-personal")
            .expect("第二条应收到遮蔽提醒");
        assert!(warn.message.contains("github.com"), "{warn:?}");
        assert!(warn.message.contains("github-work"), "{warn:?}");
        assert!(
            !issues
                .iter()
                .any(|i| i.level == "warn" && i.alias == "github-work" && i.message.contains("占用")),
            "先匹配的条目不报冲突: {issues:?}"
        );
    }

    /// 关闭其中一条的开关后不再有匹配冲突。
    #[test]
    fn hostname_collision_disappears_when_switch_off() {
        let hosts = vec![
            HostEntry {
                alias: "github-work".into(),
                hostname: "github.com".into(),
                ..Default::default()
            },
            HostEntry {
                alias: "github-personal".into(),
                hostname: "github.com".into(),
                match_hostname: false,
                ..Default::default()
            },
        ];
        let issues = validate_hosts(&hosts);
        assert!(
            !issues.iter().any(|i| i.message.contains("占用")),
            "关闭后不应报冲突: {issues:?}"
        );
    }

    /// 无备注条目的固定后缀「由墨钥管理」不能被解析成用户备注，
    /// 否则表单备注框、左侧列表和预览都会多出/重复这个后缀。
    #[test]
    fn default_managed_suffix_is_not_parsed_as_note() {
        let hosts = vec![HostEntry {
            alias: "FTMS-Huawei".into(),
            hostname: "codehub.devcloud.cn-north-4.huaweicloud.com".into(),
            ..Default::default()
        }];
        let raw = apply_managed("", &hosts);
        assert!(raw.contains("# ─── FTMS-Huawei · 由墨钥管理\n"), "{raw}");
        let (parsed, _) = parse_hosts(&raw).unwrap();
        assert_eq!(parsed[0].note, "", "固定后缀不应进入 note: {:?}", parsed[0].note);

        // 用户真实备注仍然正常解析
        let with_note = vec![HostEntry {
            alias: "gh".into(),
            note: "工作账号".into(),
            ..Default::default()
        }];
        let raw2 = apply_managed("", &with_note);
        let (parsed2, _) = parse_hosts(&raw2).unwrap();
        assert_eq!(parsed2[0].note, "工作账号");
    }
}
