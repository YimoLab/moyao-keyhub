// 墨钥 KeyHub · 桌面程序入口
//
// Windows release 构建时隐藏控制台窗口，避免桌面应用弹出黑框。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // SSH_ASKPASS 辅助模式：
    // ssh-add / ssh-keygen 在设置 SSH_ASKPASS 后会以子进程方式调用本程序索取口令。
    // 口令通过环境变量传入，不经过命令行参数、日志或磁盘；本进程只把它写到标准输出
    // 后立即退出，不会初始化 Tauri 或创建任何窗口。
    if std::env::var("KEYHUB_ASKPASS_MODE").map(|v| v == "1").unwrap_or(false) {
        use std::io::Write;
        if let Ok(pass) = std::env::var("KEYHUB_ASKPASS_VALUE") {
            let mut out = std::io::stdout();
            let _ = out.write_all(pass.as_bytes());
            let _ = out.write_all(b"\n");
            let _ = out.flush();
        }
        return;
    }

    keyhub_lib::run()
}
