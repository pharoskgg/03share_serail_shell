/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   路径工具
 *
 * @author  Claude Code
 * @date    2026/11/25
 *
 * @version
 *  date        |version |author              |message
 *  :----       |:----   |:----               |:------
 *  2026/11/25  |V1.0.0  |Claude Code         |create
 * @warning
 */

use std::path::PathBuf;

/* 环境变量名集中定义，测试和文档引用同一个常量，避免拼写漂移 */
pub const HOME_ENV: &str = "SHARECORE_HOME";

/**
 * @brief  返回 sharecore 数据根目录，不创建目录
 * @return 优先取环境变量 SHARECORE_HOME，否则为 `dirs::data_local_dir()/sharecore`；
 *         系统取不到本地数据目录时退回当前目录下的 `sharecore`
 */
pub fn home() -> PathBuf {
    if let Some(value) = std::env::var_os(HOME_ENV) {
        if !value.is_empty() {
            return PathBuf::from(value);
        }
    }
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("sharecore")
}

/**
 * @brief  返回日志目录 `<home>/logs`，目录不存在时创建
 * @return 日志目录路径
 */
pub fn log_dir() -> PathBuf {
    ensure_dir(home().join("logs"))
}

/**
 * @brief  返回运行时目录 `<home>/run`，目录不存在时创建
 * @return 运行时目录路径
 */
pub fn run_dir() -> PathBuf {
    ensure_dir(home().join("run"))
}

/**
 * @brief  返回 Web 客户端配置文件路径
 * @param[in] root  ShareCore 数据根目录
 * @return `<root>/config/web-client.json`
 */
pub fn web_client_config_path(root: &std::path::Path) -> PathBuf {
    root.join("config").join("web-client.json")
}

/**
 * @brief  创建目录并原样返回路径
 * @param[in] dir  目标目录
 * @return 传入的目录路径
 * @note   创建失败时不 panic，后续真正写文件的调用会给出带路径的错误，比这里 panic 更易定位
 */
fn ensure_dir(dir: PathBuf) -> PathBuf {
    let _ = std::fs::create_dir_all(&dir);
    dir
}

#[cfg(test)]
mod tests {
    use super::*;

    /* 环境变量是进程级全局状态，拆成多个测试会互相踩，所以所有断言放在同一个测试里 */
    #[test]
    fn home_env_and_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("core_home");
        std::env::set_var(HOME_ENV, &root);

        assert_eq!(home(), root);
        let logs = log_dir();
        let run = run_dir();
        assert_eq!(logs, root.join("logs"));
        assert_eq!(run, root.join("run"));
        assert!(logs.is_dir());
        assert!(run.is_dir());

        std::env::remove_var(HOME_ENV);
        assert!(home().ends_with("sharecore"));
    }
}
