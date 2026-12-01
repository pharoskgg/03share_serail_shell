/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   WebSocket 服务入口：单实例锁、发现文件、接受连接、空闲退出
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

mod conn;
pub mod discovery;
pub mod forward;
mod web_client;

use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::backend::Registry;
use crate::protocol::WebClientStatus;
use crate::session::Manager;
use web_client::WebClientSnapshot;

pub use conn::{HELLO_TIMEOUT_SECS, HISTORY_READ_DEFAULT, HISTORY_READ_MAX, OUTBOUND_CAP};

/* 没有会话也没有连接持续这么久就退出；防止被自动拉起后无人使用一直挂着 */
pub const IDLE_EXIT_SECS: u64 = 30;
/* 退出时等待各连接排空出站队列的时限；超时后强行中止，避免一个不读数据的客户端拖住 core 退出 */
pub const SHUTDOWN_DRAIN_MS: u64 = 2000;

/* 服务启动参数 */
#[derive(Debug, Clone)]
pub struct ServerOptions {
    /* core 的 home 目录；日志在 home/logs，发现文件与锁在 home/run。
     * 服务代码只认这个字段，不读 SHARECORE_HOME，同一进程里才能并发运行多个不同 home 的服务(测试需要) */
    pub home: PathBuf,
    /* 监听端口，0 表示由系统分配 */
    pub port: u16,
    /* 允许的 Origin，按字符串精确匹配；第一阶段为空 */
    pub allowed_origins: Vec<String>,
    /* 是否启用空闲退出 */
    pub idle_exit: bool,
}

/* 连接任务共享的状态 */
pub(crate) struct Shared {
    pub(crate) manager: Arc<Manager>,
    pub(crate) allowed_origins: Vec<String>,
    /* 退出信号：置为 true 后各连接停止读取新请求，把已排队的应答写完再关闭。
     * 关闭最后一个会话会立刻触发空闲退出，而此时那条 close_session 的 ok 应答才刚入队，
     * 直接中止连接会让客户端收不到应答，所以退出必须先让连接自己收尾 */
    pub(crate) shutdown: watch::Sender<bool>,
    pub(crate) home: PathBuf,
    pub(crate) web_config: watch::Sender<WebClientSnapshot>,
    pub(crate) web_status: watch::Sender<WebClientStatus>,
    pub(crate) web_applied_revision: watch::Sender<u64>,
    pub(crate) web_config_lock: tokio::sync::Mutex<()>,
}

/* 发现文件守卫：任何正常退出路径(空闲、ctrl-c、绑定之后的错误)都删除 core.json，客户端不会连到已退出的 core */
struct DiscoveryGuard {
    run_dir: PathBuf,
}

impl Drop for DiscoveryGuard {
    fn drop(&mut self) {
        discovery::remove(&self.run_dir);
    }
}

/* 连接计数守卫：连接任务结束(包括被 abort)时计数减一 */
struct ConnGuard(watch::Sender<usize>);

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

fn ensure_dir(dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))
}

/**
 * @brief  运行 core 服务，直到空闲退出或收到 ctrl-c
 * @param[in] opts  启动参数
 * @return 正常退出为 Ok；已有实例在运行时错误信息包含 "already running"，此时不会改动 core.json
 */
pub async fn run_server(opts: ServerOptions) -> anyhow::Result<()> {
    let logs = opts.home.join("logs");
    let run = opts.home.join("run");
    ensure_dir(&logs)?;
    ensure_dir(&run)?;
    /* 锁在整个函数内持有；声明在发现文件守卫之前，退出时先删 core.json 再释放锁，
     * 新实例拿到锁时旧的发现文件一定已经不在了 */
    let lock = discovery::acquire_lock(&run)?;

    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, opts.port)))
        .await
        .with_context(|| format!("bind 127.0.0.1:{}", opts.port))?;
    let port = listener.local_addr()?.port();

    let manager = Manager::new(Registry::with_builtin(), logs);
    let guard = DiscoveryGuard { run_dir: run.clone() };
    discovery::write(&run, &discovery::Discovery::current(port))?;

    let initial_web_config = web_client::load_config(&opts.home)?;
    let (web_config, mut web_config_rx) = watch::channel(WebClientSnapshot {
        config: initial_web_config,
        revision: 1,
    });
    let (web_status, _) = watch::channel(WebClientStatus::default());
    let (web_applied_revision, _) = watch::channel(0);

    let shared = Arc::new(Shared {
        manager: Arc::clone(&manager),
        allowed_origins: opts.allowed_origins.clone(),
        shutdown: watch::channel(false).0,
        home: opts.home.clone(),
        web_config,
        web_status,
        web_applied_revision,
        web_config_lock: tokio::sync::Mutex::new(()),
    });
    let (conns_tx, conns_rx) = watch::channel(0usize);
    let web_task = tokio::spawn(web_client::run(Arc::clone(&shared), web_config_rx.clone()));
    let idle = async {
        if opts.idle_exit {
            let sessions = manager.session_count_watch();
            loop {
                if web_config_rx.borrow_and_update().config.enabled {
                    if web_config_rx.changed().await.is_err() {
                        return;
                    }
                    continue;
                }
                tokio::select! {
                    _ = idle_wait(sessions.clone(), conns_rx.clone(), Duration::from_secs(IDLE_EXIT_SECS)) => return,
                    changed = web_config_rx.changed() => {
                        if changed.is_err() {
                            return;
                        }
                    }
                }
            }
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::pin!(idle);

    let mut tasks = JoinSet::new();
    let result = loop {
        /* 回收已结束的连接任务 */
        while tasks.try_join_next().is_some() {}
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else {
                    /* 文件句柄耗尽等临时错误不应让服务退出，稍等再接受 */
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                conns_tx.send_modify(|n| *n += 1);
                let count = ConnGuard(conns_tx.clone());
                let shared = Arc::clone(&shared);
                tasks.spawn(async move {
                    let _count = count;
                    conn::handle_connection(stream, shared).await;
                });
            }
            _ = &mut idle => break Ok(()),
            signal = tokio::signal::ctrl_c() => break signal.context("wait for ctrl-c"),
        }
    };

    /* 空闲退出与 ctrl-c 共用同一套收尾：先停止接受，通知连接排空已排队的应答并自行关闭，
     * 限时等待后仍未结束的才中止(连接 Drop 时取消订阅)，最后关闭会话 */
    drop(listener);
    shared.shutdown.send_replace(true);
    let _ = tokio::time::timeout(Duration::from_millis(SHUTDOWN_DRAIN_MS), web_task).await;
    let drained = tokio::time::timeout(Duration::from_millis(SHUTDOWN_DRAIN_MS), async {
        while tasks.join_next().await.is_some() {}
    })
    .await;
    if drained.is_err() {
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
    }
    manager.shutdown();
    drop(guard);
    drop(lock);
    result
}

/* 等到应该空闲退出的时刻。会话数只在插入或移除会话时发布，
 * 所以观察到一次值为 0 的变化就说明会话数刚从大于 0 变为 0；
 * 用变化而不是对比前后两次读到的值，是因为 watch 会合并快速的创建再关闭 */
async fn idle_wait(mut sessions: watch::Receiver<usize>, mut conns: watch::Receiver<usize>, quiet_for: Duration) {
    loop {
        let idle = *sessions.borrow_and_update() == 0 && *conns.borrow_and_update() == 0;
        let quiet = async {
            if idle {
                tokio::time::sleep(quiet_for).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            _ = quiet => return,
            changed = sessions.changed() => {
                if changed.is_err() || *sessions.borrow_and_update() == 0 {
                    return;
                }
            }
            changed = conns.changed() => {
                if changed.is_err() {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /* tokio 未启用 test-util，无法暂停时钟；用短的空闲时长代替 30 秒 */
    const QUIET: Duration = Duration::from_millis(300);

    #[tokio::test]
    async fn idle_exits_after_quiet_period() {
        let (_s, srx) = watch::channel(0usize);
        let (_c, crx) = watch::channel(0usize);
        let start = tokio::time::Instant::now();
        idle_wait(srx, crx, QUIET).await;
        assert!(start.elapsed() >= QUIET);
    }

    #[tokio::test]
    async fn idle_waits_while_connected() {
        let (_s, srx) = watch::channel(0usize);
        let (c, crx) = watch::channel(1usize);
        let task = tokio::spawn(idle_wait(srx, crx, QUIET));
        tokio::time::sleep(QUIET * 3).await;
        assert!(!task.is_finished());
        /* 最后一个连接断开后重新计时 */
        c.send_replace(0);
        let start = tokio::time::Instant::now();
        task.await.unwrap();
        assert!(start.elapsed() >= QUIET);
    }

    #[tokio::test]
    async fn idle_exits_when_last_session_closes() {
        let (s, srx) = watch::channel(0usize);
        let (_c, crx) = watch::channel(1usize);
        let task = tokio::spawn(idle_wait(srx, crx, Duration::from_secs(30)));
        /* 让任务先读到初始值，与服务中 watch 在会话创建前就已订阅的情形一致 */
        tokio::time::sleep(Duration::from_millis(10)).await;
        /* 创建与关闭紧挨着发生，watch 只保留最终值 0，也要能识别 */
        s.send_replace(1);
        s.send_replace(0);
        let start = tokio::time::Instant::now();
        task.await.unwrap();
        assert!(start.elapsed() < Duration::from_secs(1));
    }
}
