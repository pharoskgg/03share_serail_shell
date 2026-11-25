/* @file
 * @note    Hangzhou Hikrobot Co., Ltd. All rights reserved.
 * @brief   基于 vt100 的当前屏幕模型，用于新客户端的屏幕快照和 AI 读取屏幕文本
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

/* 当前终端屏幕。不保留 scrollback，历史由 History 负责，这里只回答"屏幕现在长什么样" */
pub struct Screen {
    parser: vt100::Parser,
}

impl Screen {
    /**
     * @brief  创建空白屏幕
     * @param[in] rows  行数
     * @param[in] cols  列数
     * @return 光标在左上角的 Screen
     */
    pub fn new(rows: u16, cols: u16) -> Self {
        Self {
            parser: vt100::Parser::new(rows, cols, 0),
        }
    }

    /**
     * @brief  把一段原始输出喂给终端模型
     * @param[in] data  原始字节，转义序列可以被拆在多次调用之间
     */
    pub fn process(&mut self, data: &[u8]) {
        self.parser.process(data);
    }

    /**
     * @brief  调整屏幕大小
     * @param[in] rows  新行数
     * @param[in] cols  新列数
     */
    pub fn resize(&mut self, rows: u16, cols: u16) {
        self.parser.set_size(rows, cols);
    }

    /**
     * @brief  取屏幕上的纯文本，供 AI 读取
     * @return 逐行文本，行间以换行分隔，不含颜色属性
     */
    pub fn text(&self) -> String {
        self.parser.screen().contents()
    }

    /**
     * @brief  取可重建当前屏幕的转义序列，新客户端 attach 时先发这个再接实时输出
     * @return 含颜色属性的字节序列
     */
    pub fn formatted(&self) -> Vec<u8> {
        self.parser.screen().contents_formatted()
    }

    /**
     * @brief  取光标位置
     * @return (行, 列)，从 0 开始
     */
    pub fn cursor(&self) -> (u16, u16) {
        self.parser.screen().cursor_position()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_text() {
        let mut screen = Screen::new(2, 10);
        screen.process(b"ab\r\ncd");
        let text = screen.text();
        let mut lines = text.lines();
        assert_eq!(lines.next(), Some("ab"));
        assert_eq!(lines.next(), Some("cd"));
    }

    #[test]
    fn screen_cursor_is_row_then_col() {
        let mut screen = Screen::new(5, 20);
        assert_eq!(screen.cursor(), (0, 0));
        screen.process(b"ab\r\ncde");
        assert_eq!(screen.cursor(), (1, 3));
    }

    #[test]
    fn screen_process_handles_split_escape_sequence() {
        let mut screen = Screen::new(2, 10);
        screen.process(b"ab\x1b[");
        screen.process(b"1;1Hz");
        assert_eq!(screen.text().lines().next(), Some("zb"));
    }

    #[test]
    fn screen_resize_changes_dimensions() {
        let mut screen = Screen::new(2, 10);
        screen.process(b"ab");
        screen.resize(4, 6);
        screen.process(b"\r\n\r\n\r\nend");
        let text = screen.text();
        assert_eq!(text.lines().next(), Some("ab"));
        assert_eq!(text.lines().last(), Some("end"));
        assert_eq!(screen.cursor(), (3, 3));
    }

    #[test]
    fn screen_formatted_replays_to_same_text() {
        let mut screen = Screen::new(3, 12);
        screen.process(b"\x1b[31mred\x1b[0m\r\nplain");
        let formatted = screen.formatted();
        assert!(!formatted.is_empty());

        let mut replica = Screen::new(3, 12);
        replica.process(&formatted);
        assert_eq!(replica.text(), screen.text());
        assert_eq!(replica.cursor(), screen.cursor());
    }
}
