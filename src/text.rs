/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   文本工具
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

/* OSC 内容的最大缓冲长度；超过仍没有 BEL 或 ESC \ 时视为坏序列并丢弃，避免之后的正文被一直吞掉 */
const MAX_OSC_LEN: usize = 4096;

/* ANSI 转义序列的解析状态，跨 push 保留，因为 PTY 读取边界可能落在序列中间 */
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum AnsiState {
    /* 普通文本 */
    #[default]
    Normal,
    /* 刚收到 ESC，等待序列类型字节 */
    Esc,
    /* ESC 后跟中间字节(如 `(`、`)`)，还需吞掉一个 designator 字节 */
    EscIntermediate,
    /* CSI(ESC [)，等待 0x40-0x7E 的终止字节 */
    Csi,
    /* OSC(ESC ])，等待 BEL 或 ESC \ 终止 */
    Osc,
    /* OSC 内部收到 ESC，下一个字节若是 `\` 则序列结束 */
    OscEsc,
}

/* 去除 ANSI 转义序列与多余控制符，让 AI 读到的文本视图不带颜色、光标控制等噪声 */
#[derive(Debug, Default)]
pub struct AnsiStripper {
    state: AnsiState,
    /* 当前 OSC 已吞掉的内容字节数，用于 MAX_OSC_LEN 上限判断 */
    osc_len: usize,
}

impl AnsiStripper {
    /**
     * @brief  创建处于普通文本状态的 AnsiStripper
     * @return 新的 AnsiStripper
     */
    pub fn new() -> Self {
        Self::default()
    }

    /**
     * @brief  过滤一段输出，去掉 CSI、OSC、两字节 ESC 序列和 `\n` `\t` `\r` 以外的 C0 控制符与 DEL
     * @param[in] input  原始字节，序列可以被拆在多次调用之间
     * @return 过滤后的字节；未结束的序列留在内部状态里，不会输出
     */
    pub fn push(&mut self, input: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(input.len());
        for &byte in input {
            self.feed(byte, &mut out);
        }
        out
    }

    /* 处理单个字节；序列被破坏时把字节交给新状态重新处理，通过递归调用完成。
     * 最深链路是 OscEsc -> Esc -> Normal，递归深度最多 2 层，每层都会切换到不同状态，不会无限递归 */
    fn feed(&mut self, byte: u8, out: &mut Vec<u8>) {
        match self.state {
            AnsiState::Normal => match byte {
                0x1B => self.state = AnsiState::Esc,
                b'\n' | b'\t' | b'\r' => out.push(byte),
                0x00..=0x1F | 0x7F => {}
                _ => out.push(byte),
            },
            AnsiState::Esc => match byte {
                b'[' => self.state = AnsiState::Csi,
                b']' => {
                    self.state = AnsiState::Osc;
                    self.osc_len = 0;
                }
                /* 连续 ESC 时以最后一个为准 */
                0x1B => {}
                /* 0x20-0x2F 是中间字节，`(` `)` 选字符集属于此类，后面还跟一个 designator */
                0x20..=0x2F => self.state = AnsiState::EscIntermediate,
                /* 两字节序列：Fp(0x30-0x3F，如 ESC 7 / ESC =)、Fe(0x40-0x5F)、Fs(0x60-0x7E，如 ESC c) */
                0x30..=0x7E => self.state = AnsiState::Normal,
                /* 非法序列：放弃 ESC，字节按普通文本处理，避免吞掉后续正文 */
                _ => {
                    self.state = AnsiState::Normal;
                    self.feed(byte, out);
                }
            },
            AnsiState::EscIntermediate => match byte {
                0x1B => self.state = AnsiState::Esc,
                0x20..=0x2F => {}
                _ => self.state = AnsiState::Normal,
            },
            AnsiState::Csi => match byte {
                0x40..=0x7E => self.state = AnsiState::Normal,
                0x1B => self.state = AnsiState::Esc,
                /* 参数字节与中间字节继续吞掉，CSI 内的 C0 控制符同样丢弃 */
                0x00..=0x3F => {}
                /* 0x7F 与高位字节不可能出现在合法 CSI 中，视为序列被破坏，避免吞掉后续正文 */
                _ => {
                    self.state = AnsiState::Normal;
                    self.feed(byte, out);
                }
            },
            AnsiState::Osc => match byte {
                0x07 => self.state = AnsiState::Normal,
                0x1B => self.state = AnsiState::OscEsc,
                _ => {
                    self.osc_len += 1;
                    /* 超长且没有终止符，多半是坏序列，丢弃已吞的内容并恢复输出 */
                    if self.osc_len > MAX_OSC_LEN {
                        self.state = AnsiState::Normal;
                    }
                }
            },
            AnsiState::OscEsc => match byte {
                b'\\' => self.state = AnsiState::Normal,
                /* ESC 后不是 `\`，说明 OSC 被新序列打断，从 Esc 状态重新解析当前字节 */
                _ => {
                    self.state = AnsiState::Esc;
                    self.feed(byte, out);
                }
            },
        }
    }
}

/* 把字节流按 UTF-8 解码，非法字节输出成 `\xNN`，保证文本视图不丢信息也不出现乱码 */
#[derive(Debug, Default)]
pub struct Utf8HexDecoder {
    /* 上次 push 末尾不完整的多字节序列，最多 3 字节 */
    pending: Vec<u8>,
}

impl Utf8HexDecoder {
    /**
     * @brief  创建没有残留字节的解码器
     * @return 新的 Utf8HexDecoder
     */
    pub fn new() -> Self {
        Self::default()
    }

    /**
     * @brief  解码一段字节
     * @param[in] input  新到的字节，多字节字符可以被拆在多次调用之间
     * @return 已确定的文本；末尾可能还会补全的字节留到下次，确定非法的字节输出为 `\xNN`
     */
    pub fn push(&mut self, input: &[u8]) -> String {
        let mut data = std::mem::take(&mut self.pending);
        data.extend_from_slice(input);

        let mut out = String::with_capacity(data.len());
        let mut rest: &[u8] = &data;
        while !rest.is_empty() {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    out.push_str(valid);
                    break;
                }
                Err(err) => {
                    let valid_len = err.valid_up_to();
                    /* valid_up_to 之前的内容已被 from_utf8 校验为合法 UTF-8，这里不会失败 */
                    out.push_str(&String::from_utf8_lossy(&rest[..valid_len]));
                    rest = &rest[valid_len..];
                    match err.error_len() {
                        Some(bad_len) => {
                            push_hex(&mut out, &rest[..bad_len]);
                            rest = &rest[bad_len..];
                        }
                        /* error_len 为 None 表示只是尾部不完整，等下一次 push 补全 */
                        None => {
                            self.pending = rest.to_vec();
                            break;
                        }
                    }
                }
            }
        }
        out
    }

    /**
     * @brief  输出残留的不完整字节，用于流结束时
     * @return 残留字节的 `\xNN` 形式；没有残留时为空字符串
     */
    pub fn finish(&mut self) -> String {
        let mut out = String::new();
        push_hex(&mut out, &self.pending);
        self.pending.clear();
        out
    }
}

/* 追加 `\xNN` 形式，十六进制固定两位大写，方便 AI 与人对照原始字节 */
fn push_hex(out: &mut String, bytes: &[u8]) {
    for byte in bytes {
        out.push_str(&format!("\\x{:02X}", byte));
    }
}

/* 文本视图：先去转义序列再按 UTF-8 解码，core 不改动换行，原样交给上层 */
#[derive(Debug, Default)]
pub struct TextView {
    stripper: AnsiStripper,
    decoder: Utf8HexDecoder,
}

impl TextView {
    /**
     * @brief  创建文本视图
     * @return 新的 TextView
     */
    pub fn new() -> Self {
        Self::default()
    }

    /**
     * @brief  把原始输出转成文本视图
     * @param[in] input  原始字节
     * @return 去掉转义序列并解码后的文本
     */
    pub fn push(&mut self, input: &[u8]) -> String {
        let stripped = self.stripper.push(input);
        self.decoder.push(&stripped)
    }

    /**
     * @brief  流结束时输出解码器里残留的不完整字节，避免末尾的半个 UTF-8 字符凭空消失
     * @return 残留字节的 `\xNN` 形式；没有残留时为空字符串
     */
    pub fn finish(&mut self) -> String {
        self.decoder.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /* 同时覆盖 CSI 与 OSC(BEL 结尾)，两者是终端输出里最常见的控制序列 */
    #[test]
    fn strip_csi_and_osc() {
        let mut stripper = AnsiStripper::new();
        let out = stripper.push(b"\x1b[31mred\x1b[0m \x1b]0;title\x07ok");
        assert_eq!(out, b"red ok");
    }

    /* 序列被拆在两次读取之间时，状态必须跨 push 保留，否则会把参数字节当成正文输出 */
    #[test]
    fn strip_split_sequence() {
        let mut stripper = AnsiStripper::new();
        let mut out = stripper.push(b"a\x1b[");
        out.extend(stripper.push(b"32mb"));
        assert_eq!(out, b"ab");
    }

    #[test]
    fn decode_split_utf8() {
        let bytes = "中".as_bytes();
        let mut decoder = Utf8HexDecoder::new();
        assert_eq!(decoder.push(&bytes[0..1]), "");
        assert_eq!(decoder.push(&bytes[1..3]), "中");
    }

    #[test]
    fn decode_invalid_hex() {
        let mut decoder = Utf8HexDecoder::new();
        assert_eq!(decoder.push(&[0x61, 0xFF, 0x62]), "a\\xFFb");
    }

    #[test]
    fn finish_flushes_partial() {
        let mut decoder = Utf8HexDecoder::new();
        assert_eq!(decoder.push(&[0xE4, 0xB8]), "");
        assert_eq!(decoder.finish(), "\\xE4\\xB8");
    }

    /* 多字节序列中途遇到非续字节时，已收到的前缀必须按非法字节输出，后面的字节照常解码 */
    #[test]
    fn decode_invalid_midsequence() {
        let mut decoder = Utf8HexDecoder::new();
        let mut out = decoder.push(&[0xE4, 0xB8]);
        out.push_str(&decoder.push(&[0x41]));
        assert_eq!(out, "\\xE4\\xB8A");
    }

    /* OSC 也可以用 ESC \ (ST) 结尾，和 BEL 结尾同样常见 */
    #[test]
    fn strip_osc_st_terminator() {
        let mut stripper = AnsiStripper::new();
        assert_eq!(stripper.push(b"\x1b]0;t\x1b\\ok"), b"ok");
    }

    #[test]
    fn strip_osc_split() {
        let mut stripper = AnsiStripper::new();
        let mut out = stripper.push(b"a\x1b]0;ti");
        out.extend(stripper.push(b"tle\x07b"));
        assert_eq!(out, b"ab");
    }

    #[test]
    fn strip_two_byte_esc() {
        let mut stripper = AnsiStripper::new();
        assert_eq!(stripper.push(b"a\x1b7b\x1b(Bc"), b"abc");
    }

    #[test]
    fn strip_keeps_crlf_tab_drops_other_c0() {
        let mut stripper = AnsiStripper::new();
        assert_eq!(stripper.push(b"a\r\n\tb\x00\x07\x7fc"), b"a\r\n\tbc");
    }

    /* 没有终止符的 OSC 不能无限吞字节，否则一个坏序列会让之后的输出全部消失 */
    #[test]
    fn strip_unterminated_osc_capped() {
        let mut stripper = AnsiStripper::new();
        let mut out = stripper.push(b"\x1b]0;");
        out.extend(stripper.push(&vec![b'x'; 5000]));
        out.extend(stripper.push(b"after"));
        assert!(out.ends_with(b"after"));
    }

    #[test]
    fn textview_finish_flushes() {
        let mut view = TextView::new();
        assert_eq!(view.push(&"中".as_bytes()[0..2]), "");
        assert_eq!(view.finish(), "\\xE4\\xB8");
    }
}
