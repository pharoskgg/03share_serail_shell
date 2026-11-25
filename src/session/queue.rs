/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   每个(客户端 x 会话)的输出积压统计，用于判定慢客户端并暂停推送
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

use std::sync::{Arc, Mutex, MutexGuard};

/* 积压字节数超过该值就暂停推送；8 MB 约为单会话 4 MB 历史缓冲的两倍，客户端落后到这个程度回放也追不上了 */
pub const PAUSE_BYTES: usize = 8 * 1024 * 1024;

/* 最旧未发数据等待超过该毫秒数就暂停推送，覆盖积压字节不多但客户端已经卡死的情况 */
pub const PAUSE_AGE_MS: u64 = 5000;

#[derive(Debug, Default)]
struct QueueState {
    /* 已入队但客户端尚未确认写出的字节数 */
    pending: usize,
    /* 积压从 0 变为非 0 的时刻，积压清零后复位 */
    since_ms: Option<u64>,
}

/* 单个(客户端 x 会话)的输出积压统计。只记账不存数据，由 session manager 决定何时暂停推送 */
#[derive(Debug, Default)]
pub struct OutQueue {
    state: Mutex<QueueState>,
}

impl OutQueue {
    /**
     * @brief  创建空队列
     * @return 可在多个任务间共享的 OutQueue
     */
    pub fn new() -> Arc<OutQueue> {
        Arc::new(OutQueue::default())
    }

    /* 持锁期间只做整数运算，即使别的线程 panic 导致 poison，数据仍然一致，直接取回 */
    fn lock(&self) -> MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /**
     * @brief  记录新增的待发字节
     * @param[in] n       新增字节数；0 不做任何事
     * @param[in] now_ms  当前时间(毫秒)，积压从 0 变为非 0 时作为最旧未发数据的起点
     */
    pub fn add(&self, n: usize, now_ms: u64) {
        if n == 0 {
            return;
        }
        let mut state = self.lock();
        if state.pending == 0 {
            state.since_ms = Some(now_ms);
        }
        state.pending = state.pending.saturating_add(n);
    }

    /**
     * @brief  记录已经写出的字节
     * @param[in] n  已写出字节数；超过积压时按 0 处理，避免下溢。积压清零后计时复位
     */
    pub fn done(&self, n: usize) {
        let mut state = self.lock();
        state.pending = state.pending.saturating_sub(n);
        if state.pending == 0 {
            state.since_ms = None;
        }
    }

    /**
     * @brief  判断是否应暂停向该客户端推送该会话的输出
     * @param[in] now_ms  当前时间(毫秒)
     * @return 积压超过 PAUSE_BYTES，或积压大于 0 且已持续超过 PAUSE_AGE_MS 时为 true
     */
    pub fn should_pause(&self, now_ms: u64) -> bool {
        let state = self.lock();
        if state.pending > PAUSE_BYTES {
            return true;
        }
        state.pending > 0
            && state
                .since_ms
                .is_some_and(|since| now_ms.saturating_sub(since) > PAUSE_AGE_MS)
    }

    /**
     * @brief  取当前积压字节数
     * @return 已入队但未写出的字节数
     */
    pub fn pending(&self) -> usize {
        self.lock().pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_pause_by_bytes() {
        let queue = OutQueue::new();
        queue.add(PAUSE_BYTES + 1, 0);
        assert!(queue.should_pause(0));
    }

    #[test]
    fn queue_exactly_pause_bytes_does_not_pause() {
        let queue = OutQueue::new();
        queue.add(PAUSE_BYTES, 0);
        assert!(!queue.should_pause(0));
    }

    #[test]
    fn queue_pause_by_age() {
        let queue = OutQueue::new();
        queue.add(10, 0);
        assert!(!queue.should_pause(4999));
        assert!(!queue.should_pause(5000));
        assert!(queue.should_pause(5001));
        queue.done(10);
        assert!(!queue.should_pause(9999));
    }

    #[test]
    fn queue_age_counts_from_first_pending_not_latest_add() {
        let queue = OutQueue::new();
        queue.add(10, 0);
        queue.add(10, 4000);
        assert_eq!(queue.pending(), 20);
        assert!(queue.should_pause(5001));
    }

    #[test]
    fn queue_age_restarts_after_backlog_drains() {
        let queue = OutQueue::new();
        queue.add(10, 0);
        queue.done(10);
        queue.add(10, 8000);
        assert!(!queue.should_pause(8000 + 4999));
        assert!(queue.should_pause(8000 + 5001));
    }

    #[test]
    fn queue_partial_done_keeps_age() {
        let queue = OutQueue::new();
        queue.add(10, 0);
        queue.done(4);
        assert_eq!(queue.pending(), 6);
        assert!(queue.should_pause(5001));
    }

    #[test]
    fn queue_done_saturates_at_zero() {
        let queue = OutQueue::new();
        queue.add(5, 0);
        queue.done(100);
        assert_eq!(queue.pending(), 0);
        assert!(!queue.should_pause(10_000));
        queue.done(1);
        assert_eq!(queue.pending(), 0);
    }

    #[test]
    fn queue_add_zero_does_not_start_age() {
        let queue = OutQueue::new();
        queue.add(0, 0);
        queue.add(10, 6000);
        assert!(!queue.should_pause(6001));
    }

    #[test]
    fn queue_empty_never_pauses() {
        let queue = OutQueue::new();
        assert_eq!(queue.pending(), 0);
        assert!(!queue.should_pause(u64::MAX));
    }

    #[test]
    fn queue_works_behind_arc_across_threads() {
        let queue = OutQueue::new();
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let queue = std::sync::Arc::clone(&queue);
                std::thread::spawn(move || {
                    for _ in 0..100 {
                        queue.add(3, 0);
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(queue.pending(), 1200);
    }
}
