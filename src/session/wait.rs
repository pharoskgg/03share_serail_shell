/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   等待条件(命令结束、静默、正则)的定义与纯判定逻辑，不涉及线程，便于单元测试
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

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::permission::CoreError;

/* 会话从未出现过 OSC 133 时，CommandDone 退化为这么长的静默 */
pub const FALLBACK_QUIET_MS: u64 = 1500;

/* AI 等待输出的条件；JSON 形如 {"type":"quiet","ms":500} */
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WaitCond {
    /** 等到 since 之后出现 OSC 133 D(命令结束) */
    CommandDone,
    /** 等到连续 ms 毫秒没有新输出 */
    Quiet { ms: u64 },
    /** 等到 since 之后的文本视图匹配正则 */
    Regex { pattern: String },
}

/* wait 的结果；next 是返回时的历史末尾偏移，调用方用它接着 read_since */
#[derive(Debug, Clone, Serialize)]
pub struct WaitOutcome {
    pub matched: bool,
    pub reason: String,
    pub next: u64,
}

/* 判定时需要的会话状态快照，由调用方在分发锁内取出 */
#[derive(Debug, Clone, Copy)]
pub(crate) struct WaitState<'a> {
    pub now_ms: u64,
    /* 最近一次输出的 now_ms()；从未有输出时为 0 */
    pub last_output_ms: u64,
    pub last_finish_offset: Option<u64>,
    /* 会话已退出或已被关闭 */
    pub ended: bool,
    /* since 之后输出的文本视图，只有正则条件需要 */
    pub text: Option<&'a str>,
}

/* 预处理后的等待条件：正则只编译一次，CommandDone 在没有 OSC 133 时已换成静默 */
#[derive(Debug)]
pub(crate) enum Plan {
    CommandDone {
        since: u64,
    },
    Quiet {
        ms: u64,
        start_ms: u64,
        reason: &'static str,
    },
    Regex(Regex),
}

impl Plan {
    /**
     * @brief  把等待条件转成判定计划
     * @param[in] cond        等待条件
     * @param[in] since       起始偏移
     * @param[in] saw_osc133  会话是否出现过 OSC 133
     * @param[in] start_ms    wait 调用开始时的 now_ms()
     * @return 判定计划；正则非法为 InvalidParams
     */
    pub(crate) fn new(cond: &WaitCond, since: u64, saw_osc133: bool, start_ms: u64) -> Result<Plan, CoreError> {
        Ok(match cond {
            WaitCond::CommandDone if saw_osc133 => Plan::CommandDone { since },
            /* shell 没有集成 OSC 133 时无法知道命令何时结束，只能用一段静默近似 */
            WaitCond::CommandDone => Plan::Quiet {
                ms: FALLBACK_QUIET_MS,
                start_ms,
                reason: "fallback_quiet",
            },
            WaitCond::Quiet { ms } => Plan::Quiet {
                ms: *ms,
                start_ms,
                reason: "quiet",
            },
            WaitCond::Regex { pattern } => {
                Plan::Regex(Regex::new(pattern).map_err(|e| CoreError::InvalidParams(format!("invalid regex: {e}")))?)
            }
        })
    }

    /**
     * @brief  是否需要文本视图；只有正则需要，其余条件可以省掉一次历史拷贝
     * @return 需要时为 true
     */
    pub(crate) fn needs_text(&self) -> bool {
        matches!(self, Plan::Regex(_))
    }

    /**
     * @brief  判定等待是否结束
     * @param[in] st  会话状态快照
     * @return 结束原因；条件满足优先于 "exited"，尚未结束为 None
     */
    pub(crate) fn decide(&self, st: &WaitState) -> Option<&'static str> {
        let hit = match self {
            Plan::CommandDone { since } => st
                .last_finish_offset
                .is_some_and(|off| off > *since)
                .then_some("command_done"),
            Plan::Quiet { reason, .. } => self
                .quiet_deadline(st.last_output_ms)
                .is_some_and(|at| st.now_ms >= at)
                .then_some(*reason),
            Plan::Regex(re) => st.text.is_some_and(|t| re.is_match(t)).then_some("regex"),
        };
        hit.or(st.ended.then_some("exited"))
    }

    /**
     * @brief  静默条件下预计满足的时刻，供调用方定时重查；静默期间没有通知可等
     * @param[in] last_output_ms  最近一次输出的 now_ms()
     * @return 满足时刻(now_ms 刻度)；非静默条件为 None
     */
    pub(crate) fn quiet_deadline(&self, last_output_ms: u64) -> Option<u64> {
        match self {
            Plan::Quiet { ms, start_ms, .. } => Some((*start_ms).max(last_output_ms).saturating_add(*ms)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(now_ms: u64) -> WaitState<'static> {
        WaitState {
            now_ms,
            last_output_ms: 0,
            last_finish_offset: None,
            ended: false,
            text: None,
        }
    }

    #[test]
    fn command_done_needs_finish_after_since() {
        let plan = Plan::new(&WaitCond::CommandDone, 10, true, 0).unwrap();
        assert_eq!(plan.decide(&state(0)), None);
        let mut st = state(0);
        st.last_finish_offset = Some(10);
        assert_eq!(plan.decide(&st), None);
        st.last_finish_offset = Some(11);
        assert_eq!(plan.decide(&st), Some("command_done"));
    }

    #[test]
    fn command_done_without_osc133_falls_back_to_quiet() {
        let plan = Plan::new(&WaitCond::CommandDone, 0, false, 100).unwrap();
        assert_eq!(plan.decide(&state(100 + FALLBACK_QUIET_MS - 1)), None);
        assert_eq!(plan.decide(&state(100 + FALLBACK_QUIET_MS)), Some("fallback_quiet"));
    }

    #[test]
    fn quiet_counts_from_later_of_start_and_last_output() {
        let plan = Plan::new(&WaitCond::Quiet { ms: 500 }, 0, false, 1000).unwrap();
        assert_eq!(plan.quiet_deadline(0), Some(1500));
        assert_eq!(plan.quiet_deadline(1200), Some(1700));
        let mut st = state(1600);
        st.last_output_ms = 1200;
        assert_eq!(plan.decide(&st), None);
        st.now_ms = 1700;
        assert_eq!(plan.decide(&st), Some("quiet"));
    }

    #[test]
    fn regex_matches_text_and_rejects_bad_pattern() {
        let plan = Plan::new(
            &WaitCond::Regex {
                pattern: "hel+o".into(),
            },
            0,
            false,
            0,
        )
        .unwrap();
        assert!(plan.needs_text());
        let mut st = state(0);
        st.text = Some("say hello");
        assert_eq!(plan.decide(&st), Some("regex"));
        st.text = Some("help");
        assert_eq!(plan.decide(&st), None);
        assert!(matches!(
            Plan::new(&WaitCond::Regex { pattern: "(".into() }, 0, false, 0),
            Err(CoreError::InvalidParams(_))
        ));
    }

    #[test]
    fn ended_reports_exited_unless_condition_already_met() {
        let plan = Plan::new(&WaitCond::Regex { pattern: "x".into() }, 0, false, 0).unwrap();
        let mut st = state(0);
        st.ended = true;
        st.text = Some("abc");
        assert_eq!(plan.decide(&st), Some("exited"));
        st.text = Some("x");
        assert_eq!(plan.decide(&st), Some("regex"));
        assert_eq!(plan.quiet_deadline(0), None);
    }
}
