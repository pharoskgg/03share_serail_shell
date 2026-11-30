/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   每个订阅一个转发任务：把会话输出帧转成二进制帧送进连接的出站通道，处理 paused 与 continue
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

use std::sync::Arc;

use tokio::sync::mpsc;

use crate::protocol::{encode_frame, paused_message, FRAME_OUTPUT, FRAME_REPLAY, FRAME_SNAPSHOT};
use crate::session::queue::OutQueue;
use crate::session::OutFrame;

/* 送往连接写任务的一项；只有写任务持有 WebSocket 发送端 */
#[derive(Debug)]
pub enum Outbound {
    Text(String),
    /* ack 不为 None 时，写任务在帧真正写进 socket 之后调用 queue.done(len)，积压统计才反映真实的发送进度 */
    Frame {
        data: Vec<u8>,
        ack: Option<(Arc<OutQueue>, usize)>,
    },
    Close,
}

/* 连接发给转发任务的控制消息 */
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ctl {
    Continue,
}

/* 一个订阅的固定参数 */
pub struct ForwardSpec {
    /* 本连接内的订阅 id，写进二进制帧头 */
    pub sub: u32,
    /* 会话 id，写进 paused 事件 */
    pub session_id: u32,
    /* 快照帧类型：终端为 FRAME_SNAPSHOT，串口为 FRAME_REPLAY；订阅与 continue 用同一规则 */
    pub snapshot_ty: u8,
    /* 该订阅者的积压统计 */
    pub queue: Arc<OutQueue>,
}

/**
 * @brief  按会话是否有窗口决定快照帧类型
 * @param[in] has_size  SessionInfo.size 是否为 Some
 * @return FRAME_SNAPSHOT 或 FRAME_REPLAY
 */
pub fn snapshot_type(has_size: bool) -> u8 {
    if has_size {
        FRAME_SNAPSHOT
    } else {
        FRAME_REPLAY
    }
}

/**
 * @brief  转发循环；rx 关闭(会话结束或订阅被替换)、ctl 关闭或出站通道关闭时返回
 * @param[in] spec    订阅参数
 * @param[in] rx      会话推给该订阅者的输出帧
 * @param[in] ctl     连接发来的控制消息
 * @param[in] out     连接的出站通道；有界，写得慢时这里会等待，rx 随之积压，进而触发 OutQueue 的暂停规则
 * @param[in] resume  continue 时调用，恢复订阅并返回新快照；做成闭包是为了能脱离真实会话做单元测试
 */
pub async fn forward<F>(
    spec: ForwardSpec,
    mut rx: mpsc::UnboundedReceiver<OutFrame>,
    mut ctl: mpsc::Receiver<Ctl>,
    out: mpsc::Sender<Outbound>,
    mut resume: F,
) where
    F: FnMut() -> Vec<u8> + Send,
{
    let mut paused = false;
    loop {
        if paused {
            /* 暂停期间不读 rx：会话已停止向本订阅者推送，continue 之后的快照覆盖暂停期间的全部变化 */
            match ctl.recv().await {
                Some(Ctl::Continue) => {
                    let snapshot = resume();
                    let frame = Outbound::Frame {
                        data: encode_frame(spec.sub, spec.snapshot_ty, &snapshot),
                        ack: None,
                    };
                    if out.send(frame).await.is_err() {
                        return;
                    }
                    paused = false;
                }
                None => return,
            }
            continue;
        }
        tokio::select! {
            frame = rx.recv() => {
                let item = match frame {
                    Some(OutFrame::Output(data)) => Outbound::Frame {
                        data: encode_frame(spec.sub, FRAME_OUTPUT, &data),
                        ack: Some((Arc::clone(&spec.queue), data.len())),
                    },
                    Some(OutFrame::Snapshot(data)) => Outbound::Frame {
                        data: encode_frame(spec.sub, FRAME_SNAPSHOT, &data),
                        ack: None,
                    },
                    Some(OutFrame::Replay(data)) => Outbound::Frame {
                        data: encode_frame(spec.sub, FRAME_REPLAY, &data),
                        ack: None,
                    },
                    Some(OutFrame::Paused) => {
                        paused = true;
                        Outbound::Text(paused_message(spec.session_id))
                    }
                    None => return,
                };
                if out.send(item).await.is_err() {
                    return;
                }
            }
            cmd = ctl.recv() => {
                /* 没有暂停时 continue 什么都不做，避免多发一个快照 */
                if cmd.is_none() {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use tokio::sync::mpsc::{channel, unbounded_channel, Receiver};
    use tokio::time::timeout;

    use crate::protocol::decode_frame;

    const SNAP: &[u8] = b"SNAP";

    async fn next(out: &mut Receiver<Outbound>) -> Outbound {
        timeout(Duration::from_secs(2), out.recv())
            .await
            .expect("forwarder produced nothing")
            .expect("out closed")
    }

    async fn assert_silent(out: &mut Receiver<Outbound>) {
        assert!(timeout(Duration::from_millis(150), out.recv()).await.is_err());
    }

    fn expect_frame(item: Outbound) -> (u32, u8, Vec<u8>, Option<usize>) {
        match item {
            Outbound::Frame { data, ack } => {
                let (sub, ty, payload) = decode_frame(&data).expect("valid frame");
                (sub, ty, payload.to_vec(), ack.map(|(_, n)| n))
            }
            other => panic!("expected frame, got {other:?}"),
        }
    }

    struct Rig {
        tx: mpsc::UnboundedSender<OutFrame>,
        ctl: mpsc::Sender<Ctl>,
        out: Receiver<Outbound>,
        task: tokio::task::JoinHandle<()>,
    }

    fn rig() -> Rig {
        let (tx, rx) = unbounded_channel();
        let (ctl_tx, ctl_rx) = channel(4);
        let (out_tx, out) = channel(16);
        let spec = ForwardSpec {
            sub: 7,
            session_id: 3,
            snapshot_ty: FRAME_SNAPSHOT,
            queue: OutQueue::new(),
        };
        let task = tokio::spawn(forward(spec, rx, ctl_rx, out_tx, || SNAP.to_vec()));
        Rig {
            tx,
            ctl: ctl_tx,
            out,
            task,
        }
    }

    fn output(data: &[u8]) -> OutFrame {
        OutFrame::Output(Arc::new(data.to_vec()))
    }

    #[tokio::test]
    async fn forward_output_in_order_with_ack() {
        let mut r = rig();
        for data in [&b"a"[..], b"bb", b"ccc"] {
            r.tx.send(output(data)).unwrap();
        }
        for data in [&b"a"[..], b"bb", b"ccc"] {
            let (sub, ty, payload, ack) = expect_frame(next(&mut r.out).await);
            assert_eq!((sub, ty), (7, FRAME_OUTPUT));
            assert_eq!(payload, data);
            assert_eq!(ack, Some(data.len()));
        }
        /* rx 关闭后转发任务退出 */
        drop(r.tx);
        timeout(Duration::from_secs(2), r.task).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn forward_paused_waits_for_continue() {
        let mut r = rig();
        r.tx.send(output(b"before")).unwrap();
        r.tx.send(OutFrame::Paused).unwrap();
        r.tx.send(output(b"later1")).unwrap();
        r.tx.send(output(b"later2")).unwrap();

        let (_, ty, payload, _) = expect_frame(next(&mut r.out).await);
        assert_eq!((ty, payload.as_slice()), (FRAME_OUTPUT, &b"before"[..]));
        match next(&mut r.out).await {
            Outbound::Text(t) => assert_eq!(t, paused_message(3)),
            other => panic!("expected paused message, got {other:?}"),
        }
        assert_silent(&mut r.out).await;

        r.ctl.send(Ctl::Continue).await.unwrap();
        let (sub, ty, payload, ack) = expect_frame(next(&mut r.out).await);
        assert_eq!((sub, ty, payload.as_slice(), ack), (7, FRAME_SNAPSHOT, SNAP, None));
        for data in [&b"later1"[..], b"later2"] {
            let (_, ty, payload, _) = expect_frame(next(&mut r.out).await);
            assert_eq!((ty, payload.as_slice()), (FRAME_OUTPUT, data));
        }
        r.task.abort();
    }

    #[tokio::test]
    async fn forward_continue_when_not_paused_is_noop() {
        let mut r = rig();
        r.ctl.send(Ctl::Continue).await.unwrap();
        assert_silent(&mut r.out).await;
        r.tx.send(output(b"x")).unwrap();
        let (_, ty, payload, _) = expect_frame(next(&mut r.out).await);
        assert_eq!((ty, payload.as_slice()), (FRAME_OUTPUT, &b"x"[..]));
        assert_silent(&mut r.out).await;
        r.task.abort();
    }

    #[test]
    fn snapshot_type_rule() {
        assert_eq!(snapshot_type(true), FRAME_SNAPSHOT);
        assert_eq!(snapshot_type(false), FRAME_REPLAY);
    }
}
