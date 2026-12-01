/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   会话管理器：按 kind 创建会话、去重、命名、查找、关闭，并广播会话事件与会话数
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

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::sync::{broadcast, mpsc, watch};

use super::live::{close_backend_detached, Session, SessionSpec};
use super::{lock, CoreEvent, SessionInfo};
use crate::backend::Registry;
use crate::log::{LogWriter, SessionMeta};
use crate::permission::{check_permission, ClientInfo, CoreError, Op};

/* 后端事件 channel 容量；满时后端读线程阻塞，形成背压 */
const BACKEND_CHANNEL_CAP: usize = 256;
/* 事件广播容量；慢连接落后超过这么多条会收到 Lagged */
const EVENT_CHANNEL_CAP: usize = 1024;
const MAX_NAME_LEN: usize = 64;

/* 管理器表；只在短小的 map 操作期间持锁，从不跨越 open */
#[derive(Default)]
struct Table {
    /* BTreeMap 让 list 天然按 id 排序 */
    sessions: BTreeMap<u32, Arc<Session>>,
    next_id: u32,
    /* 正在 open 的去重键，防止并发 create 把同一个串口打开两次 */
    pending: HashSet<String>,
}

/* 会话管理器 */
pub struct Manager {
    registry: Registry,
    log_dir: PathBuf,
    table: Mutex<Table>,
    events: broadcast::Sender<CoreEvent>,
    count: watch::Sender<usize>,
}

/* 名字必须 1-64 字符且不能全是 ASCII 数字，否则 find 按 id 和按名字会有歧义 */
fn validate_name(name: &str) -> Result<(), CoreError> {
    let len = name.chars().count();
    if len == 0 || len > MAX_NAME_LEN {
        return Err(CoreError::InvalidParams(format!(
            "name must be 1-{MAX_NAME_LEN} characters"
        )));
    }
    if name.bytes().all(|b| b.is_ascii_digit()) {
        return Err(CoreError::InvalidParams("name must not be all digits".into()));
    }
    Ok(())
}

/* 去重键的占位，离开作用域(包括 open 失败和 future 被取消)时自动释放 */
struct PendingGuard<'a> {
    manager: &'a Manager,
    key: Option<String>,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            lock(&self.manager.table).pending.remove(&key);
        }
    }
}

impl Manager {
    /**
     * @brief  创建会话管理器
     * @param[in] registry  后端工厂注册表
     * @param[in] log_dir   会话日志目录
     * @return 共享的 Manager
     */
    pub fn new(registry: Registry, log_dir: PathBuf) -> Arc<Manager> {
        let (events, _) = broadcast::channel(EVENT_CHANNEL_CAP);
        let (count, _) = watch::channel(0);
        Arc::new(Manager {
            registry,
            log_dir,
            table: Mutex::new(Table {
                next_id: 1,
                ..Table::default()
            }),
            events,
            count,
        })
    }

    /**
     * @brief  创建会话；去重键命中已有会话时直接返回它
     * @param[in] c       创建者
     * @param[in] kind    后端类型
     * @param[in] name    会话名，None 时为 <kind><id>
     * @param[in] params  后端参数，原样写入日志 Meta
     * @return (会话信息, 是否命中已有会话)；未知 kind 或名字非法为 InvalidParams，同键正在打开为 Busy
     */
    pub async fn create(
        self: &Arc<Self>,
        c: &ClientInfo,
        kind: &str,
        name: Option<String>,
        params: Value,
    ) -> Result<(SessionInfo, bool), CoreError> {
        check_permission(c, Op::Create)?;
        /* kind 会进入日志文件名，只接受已注册的类型 */
        let factory = self
            .registry
            .get(kind)
            .ok_or_else(|| CoreError::InvalidParams(format!("unknown kind {kind:?}")))?;
        let kind = factory.kind();
        let key = factory.dedupe_key(&params)?;

        let mut guard = PendingGuard {
            manager: self,
            key: None,
        };
        let id = {
            let mut t = lock(&self.table);
            if let Some(key) = &key {
                if let Some(existing) = t.sessions.values().find(|s| s.dedupe_key() == Some(key.as_str())) {
                    return Ok((existing.info(), true));
                }
                if t.pending.contains(key) {
                    return Err(CoreError::Busy("opening".into()));
                }
            }
            if let Some(name) = &name {
                validate_name(name)?;
                if t.sessions.values().any(|s| s.name() == name) {
                    return Err(CoreError::InvalidParams(format!("name {name:?} already in use")));
                }
            }
            if let Some(key) = &key {
                t.pending.insert(key.clone());
                guard.key = Some(key.clone());
            }
            let id = t.next_id;
            t.next_id += 1;
            id
        };
        let name = name.unwrap_or_else(|| format!("{kind}{id}"));

        /* 打开串口可能要等一会，放到 blocking 线程，且不持有表锁 */
        let (tx, rx) = mpsc::channel(BACKEND_CHANNEL_CAP);
        let open_factory = Arc::clone(&factory);
        let open_params = params.clone();
        let backend = tokio::task::spawn_blocking(move || open_factory.open(&open_params, tx))
            .await
            .map_err(|e| CoreError::Io(format!("open task failed: {e}")))??;

        let created_ms = chrono::Utc::now().timestamp_millis();
        let meta = SessionMeta {
            id,
            name: name.clone(),
            kind: kind.to_string(),
            creator: c.source(),
            created_ms,
            params: params.clone(),
        };
        let writer = match LogWriter::create(&self.log_dir, &meta) {
            Ok(writer) => writer,
            Err(e) => {
                let slot = Arc::new(Mutex::new(Some(backend)));
                close_backend_detached(&slot);
                return Err(CoreError::Io(format!("create log: {e}")));
            }
        };
        let spec = SessionSpec {
            id,
            name: name.clone(),
            kind: kind.to_string(),
            creator: c.source(),
            created_ms,
            summary: factory.summary(&params),
            dedupe_key: key,
        };
        let session = Session::start(spec, backend, rx, writer, self.events.clone(), Arc::downgrade(self)).map_err(
            |(err, slot)| {
                close_backend_detached(&slot);
                err
            },
        )?;

        /* open 期间可能有人用了同一个名字，插入前再查一次 */
        let duplicate = {
            let mut t = lock(&self.table);
            let duplicate = t.sessions.values().any(|s| s.name() == name);
            if !duplicate {
                t.sessions.insert(id, Arc::clone(&session));
                self.count.send_replace(t.sessions.len());
            }
            duplicate
        };
        drop(guard);
        if duplicate {
            session.mark_closed();
            close_backend_detached(session.backend_slot());
            return Err(CoreError::InvalidParams(format!("name {name:?} already in use")));
        }
        let info = session.info();
        let _ = self.events.send(CoreEvent::SessionCreated(info.clone()));
        Ok((info, false))
    }

    /**
     * @brief  列出所有会话
     * @return 按 id 升序的会话信息
     */
    pub fn list(&self) -> Vec<SessionInfo> {
        let sessions: Vec<Arc<Session>> = lock(&self.table).sessions.values().cloned().collect();
        sessions.iter().map(|s| s.info()).collect()
    }

    /* 连接断开时丢弃尚未按回车提交的人类输入 */
    pub(crate) fn discard_client_pending_input(&self, conn_id: u64) {
        let sessions: Vec<Arc<Session>> = lock(&self.table).sessions.values().cloned().collect();
        for session in sessions {
            session.discard_pending_input(conn_id);
        }
    }

    /**
     * @brief  查找会话
     * @param[in] key  十进制 id 或会话名，先按 id 匹配
     * @return 会话；找不到为 None
     */
    pub fn find(&self, key: &str) -> Option<Arc<Session>> {
        let t = lock(&self.table);
        if let Ok(id) = key.parse::<u32>() {
            if let Some(s) = t.sessions.get(&id) {
                return Some(Arc::clone(s));
            }
        }
        t.sessions.values().find(|s| s.name() == key).cloned()
    }

    /**
     * @brief  关闭会话；立即从表中移除，不等待后端退出
     * @param[in] c    客户端
     * @param[in] key  十进制 id 或会话名
     * @return 只读客户端为 Readonly，找不到为 NotFound
     */
    pub async fn close(&self, c: &ClientInfo, key: &str) -> Result<(), CoreError> {
        check_permission(c, Op::Close)?;
        let session = self.find(key).ok_or(CoreError::NotFound)?;
        if !self.remove_and_close(&session, format!("closed by {}", c.source())) {
            return Err(CoreError::NotFound);
        }
        Ok(())
    }

    /**
     * @brief  关闭全部会话，服务退出时调用；不做权限检查
     */
    pub fn shutdown(&self) {
        let sessions: Vec<Arc<Session>> = lock(&self.table).sessions.values().cloned().collect();
        for session in sessions {
            self.remove_and_close(&session, "shutdown".to_string());
        }
    }

    /* 移除、广播 SessionClosed、丢掉订阅者，最后在后台关闭后端；已被别人移除时返回 false */
    fn remove_and_close(&self, session: &Arc<Session>, reason: String) -> bool {
        let id = session.id();
        {
            let mut t = lock(&self.table);
            if t.sessions.remove(&id).is_none() {
                return false;
            }
            self.count.send_replace(t.sessions.len());
        }
        let _ = self.events.send(CoreEvent::SessionClosed { id, reason });
        session.mark_closed();
        close_backend_detached(session.backend_slot());
        true
    }

    /* 会话线程收到 Exited 时调用；已被 close 移除的会话不再广播 */
    pub(crate) fn on_session_exited(&self, id: u32, code: Option<i32>) {
        let removed = {
            let mut t = lock(&self.table);
            let removed = t.sessions.remove(&id).is_some();
            if removed {
                self.count.send_replace(t.sessions.len());
            }
            removed
        };
        if removed {
            let _ = self.events.send(CoreEvent::Exited { id, code });
            let _ = self.events.send(CoreEvent::SessionClosed {
                id,
                reason: "exited".to_string(),
            });
        }
    }

    /**
     * @brief  订阅会话事件
     * @return 广播接收端
     */
    pub fn events(&self) -> broadcast::Receiver<CoreEvent> {
        self.events.subscribe()
    }

    /**
     * @brief  观察会话数，空闲退出依赖它
     * @return watch 接收端
     */
    pub fn session_count_watch(&self) -> watch::Receiver<usize> {
        self.count.subscribe()
    }
}
