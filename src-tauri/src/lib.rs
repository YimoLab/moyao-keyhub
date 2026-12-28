//! 墨钥 KeyHub · Tauri 后端入口
//!
//! 架构分层（对应 PRD 附录交付物 1「分层架构图」）：
//!
//! ```text
//! ┌──────────────────────────────────────────────────────────┐
//! │  表现层  src/views/*.vue + src/components/*.vue           │
//! │  Vue3 + Vite，纯本地渲染，不含业务规则                     │
//! ├──────────────────────────────────────────────────────────┤
//! │  桥接层  src/lib/api.js                                   │
//! │  invoke 封装；把 Rust 的 "CODE:msg" 拆成 e.code/e.message │
//! ├──────────────────────────────────────────────────────────┤
//! │  命令层  src-tauri/src/lib.rs  ← 本文件                    │
//! │  #[tauri::command] 薄适配：参数校验 + 调用领域模块          │
//! ├──────────────────────────────────────────────────────────┤
//! │  领域层  env / keys / config / test / agent / git /        │
//! │          backup / audit / prefs                           │
//! │  业务规则的唯一归属地                                      │
//! ├──────────────────────────────────────────────────────────┤
//! │  基础层  paths / perms / error / time_util                 │
//! │  路径解析、跨平台权限、统一错误模型、时间格式               │
//! ├──────────────────────────────────────────────────────────┤
//! │  系统层  OpenSSH (ssh/ssh-keygen/ssh-add) · icacls · chmod │
//! └──────────────────────────────────────────────────────────┘
//! ```
//!
//! 安全红线在本层的体现：
//! - 不注册任何 fs 通配命令，前端无法任意读写磁盘
//! - 所有写操作的目标路径都由 `paths` 模块在 Rust 侧计算，前端只传文件名
//! - 敏感操作（读私钥、删密钥、回滚、恢复备份、清空 agent）执行前写审计日志

mod agent;
mod audit;
mod backup;
mod config;
mod conn_test;
mod env;
mod error;
mod git;
mod keys;
mod paths;
mod perms;
mod prefs;
mod time_util;

use error::KhResult;

use agent::AgentStatus;
use audit::{AuditEntry, AuditPage, AuditQuery, AuditStats};
use backup::{BackupItem, BackupOpts, BackupPreview, BackupResult};
use config::{CheckIssue, ConfigBackup, ConfigDoc, HostEntry, SaveResult};
use conn_test::{TestHistoryItem, TestOpts, TestResult};
use env::{EnvReport, EnvSummary, InstallGuide};
use git::GitConfig;
use keys::{GenerateOpts, KeyMeta};
use perms::PermInfo;
use prefs::Prefs;

/* ═══════════════════════════════════════════════════════════════
 * 0. 应用生命周期
 * ═══════════════════════════════════════════════════════════════ */

/// 更新完成后的可靠重启。
///
/// macOS 上通过 LaunchServices（open -n）拉起新实例后立即结束当前进程：
/// 不依赖事件循环的退出请求，避免更新后旧进程残留、新旧两个窗口并存。
/// 其它平台沿用 Tauri 的标准重启语义。
#[tauri::command]
fn restart_app(app: tauri::AppHandle) {
    #[cfg(target_os = "macos")]
    {
        let _ = &app;
        // .../KeyHub.app/Contents/MacOS/KeyHub -> .../KeyHub.app
        let bundle = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent()?.parent()?.parent().map(|p| p.to_path_buf()));
        if let Some(bundle) = bundle.filter(|p| p.extension().is_some_and(|e| e == "app")) {
            let _ = std::process::Command::new("/usr/bin/open")
                .arg("-n")
                .arg(&bundle)
                .spawn();
        }
        // 直接结束当前进程，确保旧窗口不会残留
        std::process::exit(0);
    }
    #[cfg(not(target_os = "macos"))]
    {
        app.restart();
    }
}

/* ═══════════════════════════════════════════════════════════════
 * 1. 环境自检（PRD 3.1.1）
 * ═══════════════════════════════════════════════════════════════ */

/// 全量环境自检。`createSshDir` 为 true 时会在缺失时创建 `~/.ssh`。
#[tauri::command]
fn detect_environment(create_ssh_dir: Option<bool>) -> KhResult<EnvReport> {
    env::detect_environment(create_ssh_dir.unwrap_or(false))
}

/// 侧栏状态卡用的精简摘要
#[tauri::command]
fn env_summary() -> KhResult<EnvSummary> {
    env::quick_summary()
}

/// 分平台安装引导
#[tauri::command]
fn get_install_guide() -> InstallGuide {
    env::install_guide()
}

/// Windows 一键启用系统 OpenSSH 客户端（仅 Windows 编译）
#[cfg(windows)]
#[tauri::command]
fn enable_windows_openssh() -> KhResult<String> {
    let r = env::enable_windows_openssh();
    audit::log(
        audit::CAT_SECURITY,
        "env.enableOpenSsh",
        "尝试一键启用 Windows OpenSSH 客户端",
        if r.is_ok() { "ok" } else { "fail" },
        "",
        &r.as_ref().err().map(|e| e.to_string()).unwrap_or_default(),
    );
    r
}

/// 非 Windows 平台占位实现：保持命令注册结构一致，
/// 转发到 env 层的平台实现（macOS / Linux 返回明确的 Unsupported 错误）。
#[cfg(not(windows))]
#[tauri::command]
fn enable_windows_openssh() -> KhResult<String> {
    env::enable_windows_openssh()
}

/// 确保 `~/.ssh` 存在（引导流程用）
#[tauri::command]
fn ensure_ssh_dir() -> KhResult<String> {
    Ok(paths::pretty(&env::ensure_ssh_dir()?))
}

/// 关键路径一览（设置页展示）
#[tauri::command]
fn get_paths() -> KhResult<serde_json::Value> {
    let ssh = paths::ssh_dir()?;
    Ok(serde_json::json!({
        "sshDir": ssh.to_string_lossy(),
        "prettySshDir": paths::pretty(&ssh),
        "config": paths::ssh_config_path()?.to_string_lossy(),
        "prettyConfig": paths::pretty(&paths::ssh_config_path()?),
        "appData": paths::app_data_dir()?.to_string_lossy(),
        "backups": paths::backup_dir()?.to_string_lossy(),
        "configBackups": paths::config_backup_dir()?.to_string_lossy(),
        "audit": paths::audit_path()?.to_string_lossy(),
        "prefs": paths::prefs_path()?.to_string_lossy(),
        "platform": env::current_platform(),
        "home": paths::home_dir()?.to_string_lossy(),
    }))
}

/* ═══════════════════════════════════════════════════════════════
 * 2. 密钥管理（PRD 3.1.2）
 * ═══════════════════════════════════════════════════════════════ */

/// 扫描 `~/.ssh` 下的全部密钥
#[tauri::command]
fn scan_keys() -> KhResult<Vec<KeyMeta>> {
    keys::scan_keys()
}

/// 生成密钥
#[tauri::command]
fn generate_key(opts: GenerateOpts) -> KhResult<KeyMeta> {
    let algo = opts.algorithm.clone();
    let filename = opts.filename.clone();
    let r = keys::generate_key(&opts);
    audit::log(
        audit::CAT_KEY,
        "key.generate",
        &format!("生成密钥 {}", filename),
        if r.is_ok() { "ok" } else { "fail" },
        &filename,
        &format!(
            "算法 {}；{}",
            algo,
            r.as_ref().err().map(|e| e.to_string()).unwrap_or_default()
        ),
    );
    r
}

/// 读取公钥全文（可复制分发）
#[tauri::command]
fn read_public_key(filename: String) -> KhResult<String> {
    keys::read_public_key(&filename)
}

/// 读取私钥全文。
///
/// 这是最高敏感度的操作：仅在用户显式点击「查看私钥」并二次确认后调用。
/// 每次调用都写审计日志，且返回的字符串由前端在关闭弹窗时立即丢弃。
#[tauri::command]
fn read_private_key(filename: String) -> KhResult<String> {
    let r = keys::read_private_key(&filename);
    audit::log(
        audit::CAT_KEY,
        "key.readPrivate",
        &format!("读取私钥明文 {}", filename),
        if r.is_ok() { "warn" } else { "fail" },
        &filename,
        "用户在界面上显式请求查看私钥",
    );
    r
}

/// 删除密钥（连同 .pub）
#[tauri::command]
fn delete_key(filename: String) -> KhResult<Vec<String>> {
    let r = keys::delete_key(&filename);
    audit::log(
        audit::CAT_KEY,
        "key.delete",
        &format!("删除密钥 {}", filename),
        if r.is_ok() { "warn" } else { "fail" },
        &filename,
        &r.as_ref()
            .map(|v| v.join(", "))
            .unwrap_or_else(|e| e.to_string()),
    );
    r
}

/// 给私钥设置 / 修改口令
#[tauri::command]
fn set_key_passphrase(filename: String, old_passphrase: String, new_passphrase: String) -> KhResult<()> {
    let r = keys::set_passphrase(&filename, &old_passphrase, &new_passphrase);
    audit::log(
        audit::CAT_KEY,
        "key.setPassphrase",
        &format!("为 {} 设置口令保护", filename),
        if r.is_ok() { "ok" } else { "fail" },
        &filename,
        // 口令绝不进日志
        "",
    );
    r
}

/// 移除私钥口令
#[tauri::command]
fn remove_key_passphrase(filename: String, old_passphrase: String) -> KhResult<()> {
    let r = keys::remove_passphrase(&filename, &old_passphrase);
    audit::log(
        audit::CAT_KEY,
        "key.removePassphrase",
        &format!("移除 {} 的口令保护", filename),
        if r.is_ok() { "warn" } else { "fail" },
        &filename,
        "",
    );
    r
}

/* ═══════════════════════════════════════════════════════════════
 * 3. SSH Config（PRD 3.1.3）
 * ═══════════════════════════════════════════════════════════════ */

/// 读取并解析 config
#[tauri::command]
fn read_config() -> KhResult<ConfigDoc> {
    config::read_config()
}

/// 保存 config 全文（Raw 模式）
#[tauri::command]
fn write_config(content: String) -> KhResult<SaveResult> {
    let r = config::write_config(&content);
    audit::log(
        audit::CAT_CONFIG,
        "config.writeRaw",
        "以原文模式保存 SSH config",
        if r.is_ok() { "ok" } else { "fail" },
        "config",
        &r.as_ref()
            .map(|s| {
                format!(
                    "{} 行；备份 {}",
                    s.lines,
                    s.backup.clone().unwrap_or_else(|| "无".into())
                )
            })
            .unwrap_or_else(|e| e.to_string()),
    );
    r
}

/// 保存结构化 Host 列表（Form 模式，只重写托管块）
#[tauri::command]
fn write_hosts(hosts: Vec<HostEntry>) -> KhResult<SaveResult> {
    let n = hosts.len();
    let r = config::write_hosts(&hosts);
    audit::log(
        audit::CAT_CONFIG,
        "config.writeHosts",
        &format!("保存 {} 条 Host 配置", n),
        if r.is_ok() { "ok" } else { "fail" },
        "config",
        "",
    );
    r
}

/// 校验 Host 列表（不写盘）
#[tauri::command]
fn validate_hosts(hosts: Vec<HostEntry>) -> Vec<CheckIssue> {
    config::validate_hosts(&hosts)
}

/// 校验一段 config 原文（不写盘）
#[tauri::command]
fn validate_config(content: String) -> KhResult<Vec<CheckIssue>> {
    let (hosts, _) = config::parse_hosts(&content)?;
    Ok(config::validate_hosts(&hosts))
}

/// 列出 config 备份
#[tauri::command]
fn list_config_backups() -> KhResult<Vec<ConfigBackup>> {
    config::list_backups()
}

/// 回滚 config 到指定备份
#[tauri::command]
fn rollback_config(name: String) -> KhResult<SaveResult> {
    let r = config::rollback_config(&name);
    audit::log(
        audit::CAT_CONFIG,
        "config.rollback",
        &format!("回滚 config 到 {}", name),
        if r.is_ok() { "warn" } else { "fail" },
        &name,
        "",
    );
    r
}

/// 读取某个备份的全文（预览）
#[tauri::command]
fn read_config_backup(name: String) -> KhResult<String> {
    config::read_backup(&name)
}

/// 删除一个 config 备份
#[tauri::command]
fn delete_config_backup(name: String) -> KhResult<()> {
    config::delete_backup(&name)
}

/// 生成示例 config（首次使用引导）
#[tauri::command]
fn sample_config() -> String {
    config::sample_config()
}

/// 提取 config 中被引用的 IdentityFile 列表（密钥库标记「已被 Host 引用」）
#[tauri::command]
fn referenced_identities() -> Vec<String> {
    config::referenced_identities()
}

/// 生成一个不与现有 Host 冲突的别名建议（新增 Host 时预填）
#[tauri::command]
fn suggest_alias(base: String) -> String {
    config::suggest_alias(&base)
}

/// config 备份目录的绝对路径（设置页展示）
#[tauri::command]
fn config_backup_dir_path() -> KhResult<String> {
    Ok(config::backup_dir_path()?.to_string_lossy().to_string())
}

/* ═══════════════════════════════════════════════════════════════
 * 4. 权限管理（PRD 3.1.4 / 安全中心）
 * ═══════════════════════════════════════════════════════════════ */

/// 审计 `~/.ssh` 与其下文件的权限
#[tauri::command]
fn audit_permissions() -> KhResult<Vec<PermInfo>> {
    perms::audit_tree()
}

/// 权限标准值文案（Unix 下为 "700" / "600"；Windows 下仅供参考）
#[tauri::command]
fn perm_standard_label(is_dir: bool) -> String {
    perms::standard_label(is_dir).to_string()
}

/// 修复单个路径的权限
#[tauri::command]
fn fix_path_permission(path: String, is_dir: bool) -> KhResult<()> {
    let p = paths::expand(&path)?;
    let r = perms::fix(&p, is_dir);
    audit::log(
        audit::CAT_PERM,
        "perm.fix",
        &format!("修复权限 {}", paths::pretty(&p)),
        if r.is_ok() { "ok" } else { "fail" },
        &paths::pretty(&p),
        if is_dir { "目录 700" } else { "文件 600" },
    );
    r
}

/// 一键修复 `~/.ssh` 全部权限
#[tauri::command]
fn fix_all_permissions() -> KhResult<usize> {
    let r = perms::fix_tree();
    audit::log(
        audit::CAT_PERM,
        "perm.fixAll",
        "一键修复 ~/.ssh 全部权限",
        if r.is_ok() { "ok" } else { "fail" },
        "~/.ssh",
        &r.as_ref().map(|n| format!("修复 {} 项", n)).unwrap_or_else(|e| e.to_string()),
    );
    r
}

/* ═══════════════════════════════════════════════════════════════
 * 5. 连通性测试（PRD 3.1.6）
 * ═══════════════════════════════════════════════════════════════ */

/// 执行连通测试（会发起真实网络连接，前端需先二次确认）
#[tauri::command(async)]
fn test_connection(opts: TestOpts) -> KhResult<TestResult> {
    conn_test::test_connection(opts)
}

/// 预览将要执行的 ssh 命令（不联网）
#[tauri::command]
fn preview_test_command(opts: TestOpts, timeout_secs: Option<u32>) -> String {
    conn_test::preview_command(opts, timeout_secs.unwrap_or(10))
}

/// 连通测试历史
#[tauri::command]
fn read_test_history(limit: Option<u32>) -> KhResult<Vec<TestHistoryItem>> {
    conn_test::read_history(limit.unwrap_or(20))
}

/// 清空连通测试历史
#[tauri::command]
fn clear_test_history() -> KhResult<()> {
    conn_test::clear_history()
}

/// ssh 客户端是否可用
#[tauri::command]
fn ssh_available() -> bool {
    conn_test::ssh_available()
}

/// 查看某主机在 known_hosts 中的记录
#[tauri::command]
fn known_hosts_entries(host: String) -> KhResult<Vec<String>> {
    conn_test::known_hosts_entries(&host)
}

/// 重建无法读写的 known_hosts（损坏文件改名备份，ssh 下次连接自动重建）
#[tauri::command]
fn repair_known_hosts() -> KhResult<String> {
    conn_test::repair_known_hosts()
}

/// 从 known_hosts 移除某主机
#[tauri::command]
fn remove_known_host(host: String) -> KhResult<usize> {
    conn_test::remove_known_host(&host)
}

/// 当前平台
#[tauri::command]
fn platform() -> String {
    conn_test::platform()
}

/* ═══════════════════════════════════════════════════════════════
 * 6. ssh-agent（PRD 3.1.4）
 * ═══════════════════════════════════════════════════════════════ */

/// agent 状态
#[tauri::command(async)]
fn agent_status() -> AgentStatus {
    agent::status()
}

/// 启动 agent
#[tauri::command(async)]
fn agent_start() -> KhResult<AgentStatus> {
    agent::start_agent()
}

/// 停止 agent
#[tauri::command(async)]
fn agent_stop() -> KhResult<AgentStatus> {
    agent::stop_agent()
}

/// 把密钥加入 agent
///
/// `passphrase` 仅用于带口令保护的密钥；后端只把它通过环境变量交给
/// SSH_ASKPASS 子进程，不写入日志、审计或磁盘。
#[tauri::command(async)]
fn agent_add_key(
    filename: String,
    lifetime: Option<u32>,
    passphrase: Option<String>,
) -> KhResult<AgentStatus> {
    agent::add_key(&filename, lifetime.unwrap_or(0), passphrase.as_deref())
}

/// 从 agent 移除密钥
#[tauri::command(async)]
fn agent_remove_key(filename: String) -> KhResult<AgentStatus> {
    agent::remove_key(&filename)
}

/// 按指纹从 agent 移除身份（支持不在 ~/.ssh 中的外部 / 已删除密钥残留）
#[tauri::command(async)]
fn agent_remove_by_fingerprint(fingerprint: String) -> KhResult<AgentStatus> {
    agent::remove_by_fingerprint(&fingerprint)
}

/// 清空 agent
#[tauri::command]
fn agent_remove_all() -> KhResult<AgentStatus> {
    agent::remove_all()
}

/// 设置 agent 开机自启
#[tauri::command]
fn agent_set_autostart(enabled: bool) -> KhResult<AgentStatus> {
    agent::set_autostart(enabled)
}

/// 预览 agent 相关命令（透明化）
#[tauri::command]
fn agent_preview_cmd(action: String) -> String {
    agent::preview_cmd(&action)
}

/* ═══════════════════════════════════════════════════════════════
 * 7. Git 全局配置（PRD 3.1.4 后半）
 * ═══════════════════════════════════════════════════════════════ */

/// 读取 Git 全局配置
#[tauri::command(async)]
fn read_git_config() -> KhResult<GitConfig> {
    git::read_git_config()
}

/// 设置 Git 全局用户
#[tauri::command(async)]
fn write_git_user(name: String, email: String) -> KhResult<GitConfig> {
    git::set_user(&name, &email)
}

/// 为某域名指定密钥
#[tauri::command(async)]
fn git_set_host_key(host: String, identity: String, user: String) -> KhResult<GitConfig> {
    git::set_host_key(&host, &identity, &user)
}

/// 移除某域名的密钥映射
#[tauri::command(async)]
fn git_remove_host_key(host: String) -> KhResult<GitConfig> {
    git::remove_host_key(&host)
}

/// 设置全局 core.sshCommand
#[tauri::command(async)]
fn git_set_ssh_command(command: String) -> KhResult<GitConfig> {
    git::set_core_ssh_command(&command)
}

/// 清除墨钥写入的 Git 配置
#[tauri::command(async)]
fn git_clear_managed() -> KhResult<GitConfig> {
    git::clear_managed()
}

/// git 是否可用
#[tauri::command(async)]
fn git_available() -> bool {
    git::git_available()
}

/// 由密钥推荐 core.sshCommand
#[tauri::command]
fn git_recommend_ssh_command(identity: String) -> String {
    git::recommend_ssh_command(&identity)
}

/// 读取某个项目目录的 Git 身份（项目级 + 生效值）
#[tauri::command(async)]
fn git_read_project(path: String) -> KhResult<git::ProjectGitInfo> {
    git::read_project(&path)
}

/// 设置项目级 Git 用户（写入该仓库 .git/config）
#[tauri::command(async)]
fn git_write_project_user(
    path: String,
    name: String,
    email: String,
) -> KhResult<git::ProjectGitInfo> {
    git::set_project_user(&path, &name, &email)
}

/// 清除项目级 Git 用户（回退到全局身份）
#[tauri::command(async)]
fn git_clear_project_user(path: String) -> KhResult<git::ProjectGitInfo> {
    git::clear_project_user(&path)
}

/// 检查仓库 origin 与 SSH Config 的兼容性
#[tauri::command(async)]
fn git_check_remote(path: String) -> KhResult<git::RemoteCompat> {
    git::check_remote(&path)
}

/// 把仓库 origin 的主机名替换为建议的 Host 别名
#[tauri::command(async)]
fn git_fix_remote_alias(path: String) -> KhResult<git::RemoteCompat> {
    git::fix_remote_alias(&path)
}

/* ═══════════════════════════════════════════════════════════════
 * 8. 加密备份（PRD 3.1.4 备份）
 * ═══════════════════════════════════════════════════════════════ */

/// 预览将备份的内容
#[tauri::command]
fn preview_backup(include_private: Option<bool>) -> KhResult<BackupPreview> {
    backup::preview_backup(include_private.unwrap_or(true))
}

/// 创建备份
#[tauri::command]
fn create_backup(opts: BackupOpts) -> KhResult<BackupResult> {
    backup::create_backup(opts)
}

/// 列出备份
#[tauri::command]
fn list_backups() -> KhResult<Vec<BackupItem>> {
    backup::list_backups()
}

/// 查看备份内容
#[tauri::command]
fn inspect_backup(name: String, passphrase: Option<String>) -> KhResult<Vec<String>> {
    backup::inspect_backup(&name, &passphrase.unwrap_or_default())
}

/// 恢复备份
#[tauri::command]
fn restore_backup(name: String, passphrase: Option<String>, overwrite: Option<bool>) -> KhResult<BackupResult> {
    backup::restore_backup(
        &name,
        &passphrase.unwrap_or_default(),
        overwrite.unwrap_or(false),
    )
}

/// 删除备份
#[tauri::command]
fn delete_backup(name: String) -> KhResult<()> {
    backup::delete_backup(&name)
}

/// 备份目录路径
#[tauri::command]
fn backup_dir_path() -> KhResult<String> {
    backup::backup_dir_path()
}

/* ═══════════════════════════════════════════════════════════════
 * 9. 审计日志（PRD 3.1.5）
 * ═══════════════════════════════════════════════════════════════ */

/// 读取审计日志
#[tauri::command]
fn read_audit_log(query: Option<AuditQuery>) -> KhResult<Vec<AuditEntry>> {
    audit::read_audit(query.unwrap_or_default())
}

/// 分页读取审计日志（附带过滤后的总数）
#[tauri::command]
fn read_audit_page(query: Option<AuditQuery>) -> KhResult<AuditPage> {
    audit::read_audit_page(query.unwrap_or_default())
}

/// 审计统计
#[tauri::command]
fn audit_stats() -> KhResult<AuditStats> {
    audit::audit_stats()
}

/// 导出审计日志为 CSV
#[tauri::command]
fn export_audit_csv(out_dir: Option<String>) -> KhResult<String> {
    let p = audit::export_csv(out_dir)?;
    Ok(paths::pretty(std::path::Path::new(&p)))
}

/// 按保留期清理审计日志
#[tauri::command]
fn prune_audit(days: u32) -> KhResult<usize> {
    audit::prune(days)
}

/// 清空审计日志
#[tauri::command]
fn clear_audit() -> KhResult<()> {
    audit::clear_audit()
}

/// 前端主动写入一条审计（如「用户复制了公钥」）
#[tauri::command]
fn append_audit(
    category: String,
    action: String,
    message: String,
    result: String,
    target: Option<String>,
    detail: Option<String>,
) -> KhResult<()> {
    audit::append(
        &category,
        &action,
        &message,
        &result,
        &target.unwrap_or_default(),
        &detail.unwrap_or_default(),
    )
}

/* ═══════════════════════════════════════════════════════════════
 * 10. 偏好设置（PRD 3.1.5）
 * ═══════════════════════════════════════════════════════════════ */

/// 读取偏好
#[tauri::command]
fn read_prefs() -> KhResult<Prefs> {
    prefs::read_prefs()
}

/// 写入偏好
#[tauri::command]
fn write_prefs(prefs: Prefs) -> KhResult<Prefs> {
    prefs::write_prefs(&prefs)
}

/// 局部更新偏好
#[tauri::command]
fn patch_prefs(patch: Prefs) -> KhResult<Prefs> {
    prefs::patch_prefs(patch)
}

/// 重置偏好
#[tauri::command]
fn reset_prefs() -> KhResult<Prefs> {
    prefs::reset_prefs()
}

/* ═══════════════════════════════════════════════════════════════
 * 启动
 * ═══════════════════════════════════════════════════════════════ */

/// 应用入口（由 main.rs 调用）
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_os::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_notification::init())
        .setup(|_app| {
            // macOS 使用系统原生窗口装饰：原生标题栏、交通灯与窗口圆角；
            // Windows 保持无边框窗口 + 前端自绘标题栏。
            #[cfg(target_os = "macos")]
            {
                use tauri::Manager;
                if let Some(win) = _app.get_webview_window("main") {
                    let _ = win.set_decorations(true);
                    // 13 寸级小屏（逻辑分辨率约 1400x900）上固定的 1280x820
                    // 会几乎铺满屏幕，初始尺寸改为按屏幕自适应：
                    // 约取屏幕 75%，大屏上限 1200x760，下限由 minWidth/minHeight 兜底。
                    if let Ok(Some(mon)) = win.current_monitor() {
                        let s = mon.size().to_logical::<f64>(mon.scale_factor());
                        let w = (s.width * 0.75).clamp(960.0, 1200.0);
                        let h = (s.height * 0.75).clamp(640.0, 760.0);
                        let _ = win.set_size(tauri::LogicalSize::new(w, h));
                        let _ = win.center();
                    }
                }
            }
            // macOS 系统菜单栏中文化（Tauri 默认菜单为英文）。
            // 预定义项沿用系统行为（撤销/拷贝/粘贴等走系统剪贴板与响应链），
            // 这里只替换展示文本，不改语义。
            #[cfg(target_os = "macos")]
            {
                use tauri::menu::{MenuBuilder, PredefinedMenuItem, SubmenuBuilder};

                let app_menu = SubmenuBuilder::new(_app, "墨钥 KeyHub")
                    .item(&PredefinedMenuItem::about(
                        _app,
                        Some("关于 墨钥 KeyHub"),
                        None,
                    )?)
                    .separator()
                    .item(&PredefinedMenuItem::services(_app, Some("服务"))?)
                    .separator()
                    .item(&PredefinedMenuItem::hide(_app, Some("隐藏 墨钥 KeyHub"))?)
                    .item(&PredefinedMenuItem::hide_others(_app, Some("隐藏其他"))?)
                    .item(&PredefinedMenuItem::show_all(_app, Some("显示全部"))?)
                    .separator()
                    .item(&PredefinedMenuItem::quit(_app, Some("退出 墨钥 KeyHub"))?)
                    .build()?;

                let file_menu = SubmenuBuilder::new(_app, "文件")
                    .item(&PredefinedMenuItem::close_window(_app, Some("关闭窗口"))?)
                    .build()?;

                let edit_menu = SubmenuBuilder::new(_app, "编辑")
                    .item(&PredefinedMenuItem::undo(_app, Some("撤销"))?)
                    .item(&PredefinedMenuItem::redo(_app, Some("重做"))?)
                    .separator()
                    .item(&PredefinedMenuItem::cut(_app, Some("剪切"))?)
                    .item(&PredefinedMenuItem::copy(_app, Some("拷贝"))?)
                    .item(&PredefinedMenuItem::paste(_app, Some("粘贴"))?)
                    .item(&PredefinedMenuItem::select_all(_app, Some("全选"))?)
                    .build()?;

                let view_menu = SubmenuBuilder::new(_app, "视图")
                    .item(&PredefinedMenuItem::fullscreen(_app, Some("进入全屏幕"))?)
                    .build()?;

                let window_menu = SubmenuBuilder::new(_app, "窗口")
                    .item(&PredefinedMenuItem::minimize(_app, Some("最小化"))?)
                    .item(&PredefinedMenuItem::maximize(_app, Some("缩放"))?)
                    .build()?;

                let help_menu = SubmenuBuilder::new(_app, "帮助").build()?;

                let menu = MenuBuilder::new(_app)
                    .item(&app_menu)
                    .item(&file_menu)
                    .item(&edit_menu)
                    .item(&view_menu)
                    .item(&window_menu)
                    .item(&help_menu)
                    .build()?;
                _app.set_menu(menu)?;
            }
            // 启动即记录一次会话，便于审计追溯（不记录任何隐私内容）
            audit::log(
                audit::CAT_SECURITY,
                "app.start",
                "墨钥启动",
                "ok",
                "",
                &format!(
                    "平台 {}；版本 {}",
                    env::current_platform(),
                    env!("CARGO_PKG_VERSION")
                ),
            );
            // 按偏好清理过期审计
            if let Ok(p) = prefs::read_prefs() {
                if p.audit_enabled && p.audit_retention_days > 0 {
                    let _ = audit::prune(p.audit_retention_days);
                }
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            // 环境
            detect_environment,
            env_summary,
            get_install_guide,
            enable_windows_openssh,
            ensure_ssh_dir,
            get_paths,
            // 密钥
            scan_keys,
            generate_key,
            read_public_key,
            read_private_key,
            delete_key,
            set_key_passphrase,
            remove_key_passphrase,
            // config
            read_config,
            write_config,
            write_hosts,
            validate_hosts,
            validate_config,
            list_config_backups,
            rollback_config,
            read_config_backup,
            delete_config_backup,
            sample_config,
            referenced_identities,
            suggest_alias,
            config_backup_dir_path,
            // 权限
            audit_permissions,
            perm_standard_label,
            fix_path_permission,
            fix_all_permissions,
            // 连通测试
            test_connection,
            preview_test_command,
            read_test_history,
            clear_test_history,
            ssh_available,
            known_hosts_entries,
            repair_known_hosts,
            remove_known_host,
            platform,
            // agent
            agent_status,
            agent_start,
            agent_stop,
            agent_add_key,
            agent_remove_key,
            agent_remove_by_fingerprint,
            agent_remove_all,
            agent_set_autostart,
            agent_preview_cmd,
            // git
            read_git_config,
            write_git_user,
            git_set_host_key,
            git_remove_host_key,
            git_set_ssh_command,
            git_clear_managed,
            git_available,
            git_recommend_ssh_command,
            git_read_project,
            git_write_project_user,
            git_clear_project_user,
            git_check_remote,
            git_fix_remote_alias,
            // 备份
            preview_backup,
            create_backup,
            list_backups,
            inspect_backup,
            restore_backup,
            delete_backup,
            backup_dir_path,
            // 审计
            read_audit_log,
            read_audit_page,
            audit_stats,
            export_audit_csv,
            prune_audit,
            clear_audit,
            append_audit,
            // 偏好
            read_prefs,
            write_prefs,
            patch_prefs,
            reset_prefs,
            // 应用
            restart_app,
        ])
        .run(tauri::generate_context!())
        .expect("墨钥启动失败");
}
