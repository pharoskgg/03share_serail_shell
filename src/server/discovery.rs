/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   发现文件 run/core.json 的读写，以及保证单实例的 run/core.lock 文件锁
 *
 * @author  Claude Code
 * @date    2026/11/30
 *
 * @version
 *  date        |version |author              |message
 *  :----       |:----   |:----               |:------
 *  2026/11/30  |V1.0.0  |Claude Code         |create
 * @warning
 */

use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

use anyhow::Context;
use fs4::fs_std::FileExt;
use serde::{Deserialize, Serialize};

/* 发现文件名；客户端据此找到 core 的端口 */
pub const DISCOVERY_FILE: &str = "core.json";
/* 锁文件名；只要 core 活着就持有它的排他锁 */
pub const LOCK_FILE: &str = "core.lock";

/* 发现文件内容 */
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Discovery {
    pub port: u16,
    pub pid: u32,
    /* core 的软件版本(CARGO_PKG_VERSION)，便于排查客户端与 core 版本不一致 */
    pub version: String,
}

impl Discovery {
    /**
     * @brief  构造本进程的发现信息
     * @param[in] port  实际监听端口
     * @return 发现信息
     */
    pub fn current(port: u16) -> Discovery {
        Discovery {
            port,
            pid: std::process::id(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }
}

/**
 * @brief  发现文件路径
 * @param[in] run_dir  运行时目录
 * @return run_dir/core.json
 */
pub fn path(run_dir: &Path) -> PathBuf {
    run_dir.join(DISCOVERY_FILE)
}

/**
 * @brief  读取发现文件
 * @param[in] run_dir  运行时目录
 * @return 发现信息；文件不存在或内容无法解析为 None
 */
pub fn read(run_dir: &Path) -> Option<Discovery> {
    let text = fs::read_to_string(path(run_dir)).ok()?;
    serde_json::from_str(&text).ok()
}

/**
 * @brief  原子地写入发现文件：先写临时文件再改名，读者不会看到写了一半的内容
 * @param[in] run_dir  运行时目录
 * @param[in] d        发现信息
 * @return 写入或改名失败时为错误
 */
pub fn write(run_dir: &Path, d: &Discovery) -> anyhow::Result<()> {
    let target = path(run_dir);
    let tmp = run_dir.join(format!("{DISCOVERY_FILE}.tmp"));
    fs::write(&tmp, serde_json::to_vec(d)?).with_context(|| format!("write {}", tmp.display()))?;
    if fs::rename(&tmp, &target).is_err() {
        /* 个别 Windows 环境下目标被占用时改名会失败，删除目标后重试一次 */
        let _ = fs::remove_file(&target);
        fs::rename(&tmp, &target).with_context(|| format!("rename to {}", target.display()))?;
    }
    Ok(())
}

/**
 * @brief  删除发现文件；文件本就不存在不算错误
 * @param[in] run_dir  运行时目录
 */
pub fn remove(run_dir: &Path) {
    let _ = fs::remove_file(path(run_dir));
}

/**
 * @brief  获取单实例锁；返回的文件句柄要在 core 整个生命周期内持有，关闭句柄即释放锁
 * @param[in] run_dir  运行时目录
 * @return 持有排他锁的文件；锁已被占用时错误信息包含 "already running"
 */
pub fn acquire_lock(run_dir: &Path) -> anyhow::Result<File> {
    let lock_path = run_dir.join(LOCK_FILE);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("open {}", lock_path.display()))?;
    /* 非阻塞：已有 core 在运行时立即失败，而不是排队等它退出 */
    let locked = FileExt::try_lock_exclusive(&file).with_context(|| format!("lock {}", lock_path.display()))?;
    if !locked {
        anyhow::bail!("sharecore is already running (lock {} is held)", lock_path.display());
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_then_read_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read(dir.path()), None);
        let d = Discovery::current(4321);
        write(dir.path(), &d).unwrap();
        assert_eq!(read(dir.path()), Some(d.clone()));
        /* 覆盖已有文件 */
        let d2 = Discovery { port: 1, ..d };
        write(dir.path(), &d2).unwrap();
        assert_eq!(read(dir.path()), Some(d2));
        assert!(!dir.path().join("core.json.tmp").exists());
        remove(dir.path());
        assert_eq!(read(dir.path()), None);
    }

    #[test]
    fn read_garbage_is_none() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(path(dir.path()), b"{not json").unwrap();
        assert_eq!(read(dir.path()), None);
    }

    #[test]
    fn lock_is_exclusive() {
        let dir = tempfile::tempdir().unwrap();
        let held = acquire_lock(dir.path()).unwrap();
        let err = acquire_lock(dir.path()).unwrap_err();
        assert!(err.to_string().contains("already running"), "{err}");
        drop(held);
        assert!(acquire_lock(dir.path()).is_ok());
    }
}
