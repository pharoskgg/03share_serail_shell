/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   会话原始输出的环形历史缓冲，供 attach 回放和 AI 按偏移读取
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

use std::collections::VecDeque;

/* read_since 的返回值 */
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryRead {
    /* 读到的原始字节 */
    pub data: Vec<u8>,
    /* 下次继续读取的偏移，等于读取时的 end_offset */
    pub next: u64,
    /* 调用方想要的数据有一部分拿不到(已被挤出缓冲，或超过 max 被裁掉头部)时为 true */
    pub truncated: bool,
}

/* 会话原始输出的环形缓冲。偏移是累计写入的字节数，不随缓冲回绕而重置，调用方可以用它增量读取 */
#[derive(Debug)]
pub struct History {
    buf: VecDeque<u8>,
    cap: usize,
    /* 累计写入总字节数，即下一个写入字节的偏移 */
    total: u64,
}

impl History {
    /**
     * @brief  创建历史缓冲
     * @param[in] cap  最多保留的字节数；0 表示只累计偏移、不保留内容
     * @return 空的 History
     */
    pub fn new(cap: usize) -> Self {
        Self {
            buf: VecDeque::with_capacity(cap.min(64 * 1024)),
            cap,
            total: 0,
        }
    }

    /**
     * @brief  追加输出，超出容量时丢弃最旧的字节
     * @param[in] data  新输出；比 cap 还长时只保留尾部 cap 字节，但偏移仍按完整长度累加
     */
    pub fn push(&mut self, data: &[u8]) {
        self.total += data.len() as u64;
        if self.cap == 0 {
            return;
        }
        if data.len() >= self.cap {
            self.buf.clear();
            self.buf.extend(&data[data.len() - self.cap..]);
            return;
        }
        let overflow = (self.buf.len() + data.len()).saturating_sub(self.cap);
        self.buf.drain(..overflow);
        self.buf.extend(data);
    }

    /**
     * @brief  取累计写入的总字节数
     * @return 下一个写入字节的偏移
     */
    pub fn end_offset(&self) -> u64 {
        self.total
    }

    /**
     * @brief  按偏移读取历史
     * @param[in] since  起始偏移；早于缓冲起点时从起点读并置 truncated
     * @param[in] max    最多返回的字节数；结果更长时只取最后 max 字节并置 truncated
     * @return 读取结果；since 不小于 end_offset 时 data 为空、truncated 为 false
     */
    pub fn read_since(&self, since: u64, max: usize) -> HistoryRead {
        let end = self.total;
        if since >= end {
            return HistoryRead {
                data: Vec::new(),
                next: end,
                truncated: false,
            };
        }
        /* 缓冲里第一个字节的偏移 */
        let start = end - self.buf.len() as u64;
        let mut truncated = since < start;
        let mut from = since.max(start);
        let available = end - from;
        if available > max as u64 {
            from = end - max as u64;
            truncated = true;
        }
        let skip = (from - start) as usize;
        HistoryRead {
            data: self.buf.range(skip..).copied().collect(),
            next: end,
            truncated,
        }
    }

    /**
     * @brief  取当前缓冲内全部内容，用于 attach 回放
     * @return 按写入顺序排列的字节拷贝
     */
    pub fn snapshot(&self) -> Vec<u8> {
        self.buf.iter().copied().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /* 构造 cap 8、已写入 abcdef 与 ghij 的缓冲，最早的 2 字节已被挤出 */
    fn wrapped_history() -> History {
        let mut history = History::new(8);
        history.push(b"abcdef");
        history.push(b"ghij");
        history
    }

    #[test]
    fn history_wraps() {
        let history = wrapped_history();
        assert_eq!(history.snapshot(), b"cdefghij");
        assert_eq!(history.end_offset(), 10);

        let read = history.read_since(0, 100);
        assert_eq!(read.data, b"cdefghij");
        assert!(read.truncated);
        assert_eq!(read.next, 10);
    }

    #[test]
    fn history_tail_limit() {
        let history = wrapped_history();
        let read = history.read_since(2, 3);
        assert_eq!(read.data, b"hij");
        assert!(read.truncated);
        assert_eq!(read.next, 10);
    }

    #[test]
    fn history_read_within_buffer_is_not_truncated() {
        let history = wrapped_history();
        let read = history.read_since(4, 100);
        assert_eq!(read.data, b"efghij");
        assert!(!read.truncated);
        assert_eq!(read.next, 10);
    }

    #[test]
    fn history_read_at_or_after_end_is_empty() {
        let history = wrapped_history();
        for since in [10, 11, u64::MAX] {
            let read = history.read_since(since, 100);
            assert!(read.data.is_empty());
            assert_eq!(read.next, 10);
            assert!(!read.truncated);
        }
    }

    #[test]
    fn history_read_max_zero_returns_nothing_but_reports_truncation() {
        let history = wrapped_history();
        let read = history.read_since(2, 0);
        assert!(read.data.is_empty());
        assert!(read.truncated);
        assert_eq!(read.next, 10);
    }

    #[test]
    fn history_push_larger_than_cap_keeps_tail() {
        let mut history = History::new(4);
        history.push(b"ab");
        history.push(b"0123456789");
        assert_eq!(history.snapshot(), b"6789");
        assert_eq!(history.end_offset(), 12);

        let read = history.read_since(0, 100);
        assert_eq!(read.data, b"6789");
        assert!(read.truncated);
        assert_eq!(read.next, 12);
    }

    #[test]
    fn history_push_exactly_cap_replaces_everything() {
        let mut history = History::new(4);
        history.push(b"ab");
        history.push(b"wxyz");
        assert_eq!(history.snapshot(), b"wxyz");
        assert_eq!(history.end_offset(), 6);
    }

    #[test]
    fn history_empty_push_changes_nothing() {
        let mut history = History::new(4);
        history.push(b"ab");
        history.push(b"");
        assert_eq!(history.snapshot(), b"ab");
        assert_eq!(history.end_offset(), 2);
    }

    #[test]
    fn history_empty_buffer_reads_empty() {
        let history = History::new(4);
        assert!(history.snapshot().is_empty());
        assert_eq!(history.end_offset(), 0);

        let read = history.read_since(0, 10);
        assert!(read.data.is_empty());
        assert_eq!(read.next, 0);
        assert!(!read.truncated);
    }

    #[test]
    fn history_zero_cap_only_counts_offsets() {
        let mut history = History::new(0);
        history.push(b"abc");
        assert!(history.snapshot().is_empty());
        assert_eq!(history.end_offset(), 3);

        let read = history.read_since(0, 10);
        assert!(read.data.is_empty());
        assert_eq!(read.next, 3);
        assert!(read.truncated);
    }
}
