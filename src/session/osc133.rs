/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   OSC 133 shell integration 标记识别，用来判断命令何时开始、结束及退出码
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

use serde::{Deserialize, Serialize};

/* 单个 OSC 内容(不含 ESC ] 和结束符)的最大长度；超过后丢弃，避免坏序列让解析器一直缓冲 */
pub const MAX_OSC133_LEN: usize = 1024;

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;

/* shell integration 标记，对应 OSC 133 的 A/B/C/D */
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellMark {
    /* A：提示符开始 */
    PromptStart,
    /* B：提示符结束，用户命令输入开始 */
    CommandStart,
    /* C：命令开始执行，之后是命令输出 */
    CommandExecuted,
    /* D：命令结束，带退出码；退出码缺失或不是整数时为 None */
    CommandFinished(Option<i32>),
}

/* 解析状态，跨 push 保留，因为 PTY 读取边界可能落在序列中间 */
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    /* 普通输出 */
    #[default]
    Ground,
    /* 刚收到 ESC */
    Esc,
    /* 在 OSC 内容中 */
    Osc,
    /* OSC 内容中收到 ESC，下一个字节是 `\` 则为 ST 结束符 */
    OscEsc,
    /* OSC 超长，丢弃后续内容直到下一个 ESC */
    Discard,
}

/* OSC 133 识别器。只观察输出流，不修改输出，调用方仍把原始字节原样转发 */
#[derive(Debug, Default)]
pub struct Osc133Parser {
    state: State,
    /* 当前 OSC 的内容，不含 ESC ] */
    buf: Vec<u8>,
}

impl Osc133Parser {
    /**
     * @brief  创建处于普通输出状态的解析器
     * @return 新的 Osc133Parser
     */
    pub fn new() -> Self {
        Self::default()
    }

    /**
     * @brief  扫描一段输出，识别其中的 OSC 133 标记
     * @param[in] data  原始字节，序列可以被拆在多次调用之间
     * @return 本次调用中完成的标记，按出现顺序排列；未结束的序列留在内部状态里
     */
    pub fn push(&mut self, data: &[u8]) -> Vec<ShellMark> {
        let mut marks = Vec::new();
        for &byte in data {
            match self.state {
                State::Ground => {
                    if byte == ESC {
                        self.state = State::Esc;
                    }
                }
                State::Esc => self.on_esc_follow(byte),
                State::Osc => match byte {
                    BEL => self.finish(&mut marks),
                    ESC => self.state = State::OscEsc,
                    _ => {
                        self.buf.push(byte);
                        if self.buf.len() > MAX_OSC133_LEN {
                            self.buf.clear();
                            self.state = State::Discard;
                        }
                    }
                },
                State::OscEsc => {
                    if byte == b'\\' {
                        self.finish(&mut marks);
                    } else {
                        /* ESC 后不是 `\`，当前 OSC 被打断，这个字节按新序列的第二个字节处理 */
                        self.on_esc_follow(byte);
                    }
                }
                State::Discard => {
                    if byte == ESC {
                        self.state = State::Esc;
                    }
                }
            }
        }
        marks
    }

    /* 处理 ESC 之后的字节：`]` 开始新的 OSC，ESC 保持等待，其他字节说明不是 OSC */
    fn on_esc_follow(&mut self, byte: u8) {
        match byte {
            b']' => {
                self.buf.clear();
                self.state = State::Osc;
            }
            ESC => self.state = State::Esc,
            _ => self.state = State::Ground,
        }
    }

    /* OSC 正常结束，解析内容并回到普通状态 */
    fn finish(&mut self, marks: &mut Vec<ShellMark>) {
        if let Some(mark) = parse_osc133(&self.buf) {
            marks.push(mark);
        }
        self.buf.clear();
        self.state = State::Ground;
    }
}

/* 解析 OSC 内容 `133;<A|B|C|D>[;参数...]`，不是 133 或子命令未知时返回 None */
fn parse_osc133(content: &[u8]) -> Option<ShellMark> {
    let mut fields = content.split(|&b| b == b';');
    if fields.next()? != b"133" {
        return None;
    }
    match fields.next()? {
        b"A" => Some(ShellMark::PromptStart),
        b"B" => Some(ShellMark::CommandStart),
        b"C" => Some(ShellMark::CommandExecuted),
        b"D" => {
            let code = fields
                .next()
                .and_then(|field| std::str::from_utf8(field).ok())
                .and_then(|text| text.parse::<i32>().ok());
            Some(ShellMark::CommandFinished(code))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /* 每次只喂一个字节，验证序列被拆在任意位置都能识别 */
    fn push_bytewise(parser: &mut Osc133Parser, data: &[u8]) -> Vec<ShellMark> {
        let mut marks = Vec::new();
        for byte in data {
            marks.extend(parser.push(std::slice::from_ref(byte)));
        }
        marks
    }

    #[test]
    fn osc133_split() {
        let mut parser = Osc133Parser::new();
        assert!(parser.push(b"x\x1b]133;D;").is_empty());
        assert_eq!(parser.push(b"2\x07y"), vec![ShellMark::CommandFinished(Some(2))]);
    }

    #[test]
    fn osc133_st_terminator() {
        let mut parser = Osc133Parser::new();
        assert_eq!(parser.push(b"\x1b]133;A\x1b\\"), vec![ShellMark::PromptStart]);
    }

    #[test]
    fn osc133_all_marks_in_one_push() {
        let mut parser = Osc133Parser::new();
        let data = b"\x1b]133;A\x07$ \x1b]133;B\x07ls\r\n\x1b]133;C\x07out\x1b]133;D;0\x07";
        assert_eq!(
            parser.push(data),
            vec![
                ShellMark::PromptStart,
                ShellMark::CommandStart,
                ShellMark::CommandExecuted,
                ShellMark::CommandFinished(Some(0)),
            ]
        );
    }

    #[test]
    fn osc133_split_at_every_byte_position() {
        let data = b"a\x1b]133;A\x07b\x1b]133;D;130\x1b\\c\x1b]133;C\x07";
        let expected = vec![
            ShellMark::PromptStart,
            ShellMark::CommandFinished(Some(130)),
            ShellMark::CommandExecuted,
        ];

        let mut parser = Osc133Parser::new();
        assert_eq!(push_bytewise(&mut parser, data), expected);

        for split in 0..=data.len() {
            let mut parser = Osc133Parser::new();
            let mut marks = parser.push(&data[..split]);
            marks.extend(parser.push(&data[split..]));
            assert_eq!(marks, expected, "split at {split}");
        }
    }

    #[test]
    fn osc133_finished_without_code() {
        let mut parser = Osc133Parser::new();
        assert_eq!(parser.push(b"\x1b]133;D\x07"), vec![ShellMark::CommandFinished(None)]);
        assert_eq!(parser.push(b"\x1b]133;D;\x07"), vec![ShellMark::CommandFinished(None)]);
    }

    #[test]
    fn osc133_finished_with_non_numeric_code() {
        let mut parser = Osc133Parser::new();
        assert_eq!(
            parser.push(b"\x1b]133;D;abc\x07"),
            vec![ShellMark::CommandFinished(None)]
        );
        assert_eq!(
            parser.push(b"\x1b]133;D;99999999999\x07"),
            vec![ShellMark::CommandFinished(None)]
        );
    }

    #[test]
    fn osc133_finished_negative_code_and_extra_params() {
        let mut parser = Osc133Parser::new();
        assert_eq!(
            parser.push(b"\x1b]133;D;-1\x07"),
            vec![ShellMark::CommandFinished(Some(-1))]
        );
        assert_eq!(
            parser.push(b"\x1b]133;D;7;extra\x07"),
            vec![ShellMark::CommandFinished(Some(7))]
        );
    }

    #[test]
    fn osc133_prompt_start_with_options() {
        let mut parser = Osc133Parser::new();
        assert_eq!(parser.push(b"\x1b]133;A;k=i\x07"), vec![ShellMark::PromptStart]);
    }

    #[test]
    fn osc133_unknown_letter_is_ignored() {
        let mut parser = Osc133Parser::new();
        assert!(parser.push(b"\x1b]133;Z\x07").is_empty());
        assert!(parser.push(b"\x1b]133;\x07").is_empty());
        assert!(parser.push(b"\x1b]133;AB\x07").is_empty());
        assert!(parser.push(b"\x1b]133\x07").is_empty());
    }

    #[test]
    fn osc133_other_osc_is_ignored() {
        let mut parser = Osc133Parser::new();
        assert!(parser.push(b"\x1b]0;title\x07").is_empty());
        assert!(parser.push(b"\x1b]1330;A\x07").is_empty());
        assert!(parser.push(b"\x1b]7;file:///tmp\x1b\\").is_empty());
    }

    #[test]
    fn osc133_plain_text_and_csi_are_ignored() {
        let mut parser = Osc133Parser::new();
        assert!(parser.push(b"hello \x1b[31mred\x1b[0m world\r\n").is_empty());
    }

    #[test]
    fn osc133_oversized_sequence_is_discarded() {
        let mut parser = Osc133Parser::new();
        let mut data = b"\x1b]133;A;".to_vec();
        data.extend(std::iter::repeat_n(b'x', 2000));
        data.push(0x07);
        assert!(parser.push(&data).is_empty());
        /* 超长序列丢弃后，下一个 ESC 开始的合法序列仍要能识别 */
        assert_eq!(parser.push(b"\x1b]133;B\x07"), vec![ShellMark::CommandStart]);
    }

    #[test]
    fn osc133_oversized_sequence_in_split_chunks_is_discarded() {
        let mut parser = Osc133Parser::new();
        assert!(parser.push(b"\x1b]133;A;").is_empty());
        for _ in 0..10 {
            assert!(parser.push(&[b'x'; 300]).is_empty());
        }
        assert!(parser.push(b"\x1b\\").is_empty());
        assert_eq!(parser.push(b"\x1b]133;C\x07"), vec![ShellMark::CommandExecuted]);
    }

    #[test]
    fn osc133_length_limit_boundary() {
        /* 内容 "133;A;" 共 6 字节，补齐到恰好 MAX_OSC133_LEN 仍然有效，多 1 字节就丢弃 */
        let mut at_limit = b"\x1b]133;A;".to_vec();
        at_limit.extend(std::iter::repeat_n(b'p', MAX_OSC133_LEN - 6));
        at_limit.push(0x07);
        assert_eq!(Osc133Parser::new().push(&at_limit), vec![ShellMark::PromptStart]);

        let mut over_limit = b"\x1b]133;A;".to_vec();
        over_limit.extend(std::iter::repeat_n(b'p', MAX_OSC133_LEN - 5));
        over_limit.push(0x07);
        assert!(Osc133Parser::new().push(&over_limit).is_empty());
    }

    #[test]
    fn osc133_new_esc_restarts_unterminated_sequence() {
        let mut parser = Osc133Parser::new();
        assert_eq!(parser.push(b"\x1b]133;D;1\x1b]133;A\x07"), vec![ShellMark::PromptStart]);
        assert_eq!(
            parser.push(b"\x1b]133;D;1\x1b[0m\x1b]133;B\x07"),
            vec![ShellMark::CommandStart]
        );
    }

    #[test]
    fn shell_mark_serializes_in_snake_case() {
        assert_eq!(
            serde_json::to_string(&ShellMark::PromptStart).unwrap(),
            "\"prompt_start\""
        );
        assert_eq!(
            serde_json::to_string(&ShellMark::CommandStart).unwrap(),
            "\"command_start\""
        );
        assert_eq!(
            serde_json::to_string(&ShellMark::CommandExecuted).unwrap(),
            "\"command_executed\""
        );
        assert_eq!(
            serde_json::to_string(&ShellMark::CommandFinished(Some(2))).unwrap(),
            "{\"command_finished\":2}"
        );
        assert_eq!(
            serde_json::to_string(&ShellMark::CommandFinished(None)).unwrap(),
            "{\"command_finished\":null}"
        );
        let back: ShellMark = serde_json::from_str("{\"command_finished\":null}").unwrap();
        assert_eq!(back, ShellMark::CommandFinished(None));
    }
}
