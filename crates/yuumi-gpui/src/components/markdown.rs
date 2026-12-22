//! 极简 Markdown 渲染器（更新日志弹窗与第三方许可声明弹窗共用）。
//!
//! 覆盖 GitHub Release 文案与许可声明实际使用的语法子集：
//! 标题 (`#`~`####`)、无序/有序列表、引用 (`>`)、分隔线 (`---`)、
//! 围栏代码块 (`` ``` ``)、管道表格，
//! 行内 `**粗体**`、`` `行内代码` ``、`[链接](url)`（可点击，经 `App::open_url` 打开）。
//! 其余语法按普通文本段落降级，渲染观感对齐 Vue 版 `marked` + `markdown-body`。

use std::ops::Range;

use crate::theme::Theme;
use gpui::prelude::FluentBuilder;
use gpui::*;

/// 行内样式段
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum InlineStyle {
    Plain,
    Bold,
    Code,
    /// 链接目标 URL
    Link(String),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct InlineSpan {
    pub text: String,
    pub style: InlineStyle,
}

/// 块级元素
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Block {
    Heading(u8, String),
    /// 无序列表 `marker=None`，有序列表携带编号
    ListItem(Option<String>, String),
    Quote(String),
    Rule,
    Paragraph(String),
    /// 围栏代码块（``` 包裹的原文）
    Code(String),
    /// Markdown 表格（表头 + 数据行）
    Table {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
    },
}

/// 块级解析：逐行扫描，连续普通行各自独立成段（中文文案不做空格拼接）。
/// 支持围栏代码块与管道表格（第三方许可声明文件使用）。
pub(crate) fn parse_blocks(src: &str) -> Vec<Block> {
    let lines: Vec<&str> = src.lines().collect();
    let mut blocks = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let t = line.trim_start();
        if t.is_empty() {
            i += 1;
            continue;
        }
        // 围栏代码块：保留内部原始行，直到下一个 ``` 行
        if t.starts_with("```") {
            i += 1;
            let mut code = Vec::new();
            while i < lines.len() && !lines[i].trim_start().starts_with("```") {
                code.push(lines[i]);
                i += 1;
            }
            if i < lines.len() {
                i += 1;
            }
            blocks.push(Block::Code(code.join("\n")));
            continue;
        }
        // 管道表格：表头行 + 分隔行 + 若干数据行
        if t.starts_with('|') && i + 1 < lines.len() && is_table_separator(lines[i + 1]) {
            let headers = split_table_row(t);
            i += 2;
            let mut rows = Vec::new();
            while i < lines.len() && lines[i].trim_start().starts_with('|') {
                rows.push(split_table_row(lines[i].trim_start()));
                i += 1;
            }
            blocks.push(Block::Table { headers, rows });
            continue;
        }
        i += 1;
        if let Some(block) = parse_single_line(t) {
            blocks.push(block);
        }
    }
    blocks
}

fn parse_single_line(t: &str) -> Option<Block> {
    for (prefix, level) in [("# ", 1u8), ("## ", 2), ("### ", 3), ("#### ", 4)] {
        if let Some(rest) = t.strip_prefix(prefix) {
            return Some(Block::Heading(level, rest.trim().into()));
        }
    }
    if is_horizontal_rule(t) {
        return Some(Block::Rule);
    }
    if t == ">" || t.starts_with("> ") {
        return Some(Block::Quote(t.trim_start_matches('>').trim().into()));
    }
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = t.strip_prefix(marker) {
            return Some(Block::ListItem(None, rest.into()));
        }
    }
    if let Some(rest) = ordered_list_rest(t) {
        let (num, body) = rest;
        return Some(Block::ListItem(Some(num), body.into()));
    }
    Some(Block::Paragraph(t.into()))
}

/// 拆分管道表格行：去掉首尾 `|` 后按 `|` 切分并 trim 各单元格。
fn split_table_row(line: &str) -> Vec<String> {
    line.trim()
        .trim_matches('|')
        .split('|')
        .map(|cell| cell.trim().to_string())
        .collect()
}

/// 判断表格分隔行（如 `| --- | --- | --- |`）。
fn is_table_separator(line: &str) -> bool {
    let t = line.trim();
    if !t.starts_with('|') || !t.ends_with('|') {
        return false;
    }
    let cells = split_table_row(t);
    !cells.is_empty()
        && cells
            .iter()
            .all(|c| !c.is_empty() && c.contains('-') && c.chars().all(|ch| ch == '-' || ch == ':'))
}

fn is_horizontal_rule(t: &str) -> bool {
    t.len() >= 3 && ['-', '*', '_'].iter().any(|c| t.chars().all(|ch| ch == *c))
}

/// 匹配 `1. ` / `12) ` 形式的有序列表项，返回 (编号, 正文)
fn ordered_list_rest(t: &str) -> Option<(String, &str)> {
    let digits: &str = t
        .split_once(|c: char| !c.is_ascii_digit())
        .map(|(d, _)| d)?;
    if digits.is_empty() {
        return None;
    }
    let after = &t[digits.len()..];
    let body = after
        .strip_prefix(". ")
        .or_else(|| after.strip_prefix(") "))?;
    Some((digits.into(), body))
}

/// 行内解析：识别 `**粗体**`、`` `代码` `` 与 `[文本](URL)` 链接；
/// 未闭合的标记字符按普通文本降级，不嵌套解析。
pub(crate) fn parse_inline(text: &str) -> Vec<InlineSpan> {
    let mut spans = Vec::new();
    let mut plain = String::new();
    let mut rest = text;

    let flush_plain = |plain: &mut String, spans: &mut Vec<InlineSpan>| {
        if !plain.is_empty() {
            spans.push(InlineSpan {
                text: std::mem::take(plain),
                style: InlineStyle::Plain,
            });
        }
    };

    while !rest.is_empty() {
        let bold_at = rest.find("**");
        let code_at = rest.find('`');
        let link_at = rest
            .find('[')
            .and_then(|at| find_link(&rest[at..]).map(|_| at));
        let next = bold_at.into_iter().chain(code_at).chain(link_at).min();

        match next {
            None => {
                plain.push_str(rest);
                break;
            }
            Some(at) => {
                plain.push_str(&rest[..at]);
                rest = &rest[at..];
                if bold_at == Some(at) {
                    if let Some(end) = rest[2..].find("**") {
                        flush_plain(&mut plain, &mut spans);
                        spans.push(InlineSpan {
                            text: rest[2..2 + end].into(),
                            style: InlineStyle::Bold,
                        });
                        rest = &rest[2 + end + 2..];
                        continue;
                    }
                } else if code_at == Some(at) {
                    if let Some(end) = rest[1..].find('`') {
                        flush_plain(&mut plain, &mut spans);
                        spans.push(InlineSpan {
                            text: rest[1..1 + end].into(),
                            style: InlineStyle::Code,
                        });
                        rest = &rest[1 + end + 1..];
                        continue;
                    }
                } else if let Some((display, url)) = rest
                    .find('[')
                    .filter(|at| *at == 0)
                    .and_then(|_| find_link(rest))
                {
                    flush_plain(&mut plain, &mut spans);
                    spans.push(InlineSpan {
                        text: display,
                        style: InlineStyle::Link(url),
                    });
                    // 跳过 [text](url) 整段
                    let consumed = rest.find(')').map(|p| p + 1).unwrap_or(rest.len());
                    rest = &rest[consumed..];
                    continue;
                }
                // 未闭合标记降级为普通文本字符
                let mut chars = rest.chars();
                plain.push(chars.next().unwrap_or_default());
                rest = chars.as_str();
            }
        }
    }
    flush_plain(&mut plain, &mut spans);
    spans
}

/// 解析从 `[` 开始的链接 `[文本](URL)`，返回 (显示文本, URL)
fn find_link(rest: &str) -> Option<(String, String)> {
    let start = rest.find('[')?;
    let mid = rest[start..].find("](")? + start;
    let end = rest[mid..].find(')')? + mid;
    let display = &rest[start + 1..mid];
    let url = &rest[mid + 2..end];
    (!display.is_empty() && !url.is_empty()).then(|| (display.to_string(), url.to_string()))
}

/// 渲染 Markdown 为块元素列表；字号与配色由各块自持，容器只需提供纵向布局。
pub fn render_markdown(md: &str) -> Vec<AnyElement> {
    render_blocks(&parse_blocks(md))
}

/// 渲染预解析的块级元素列表（便于静态长文档通过 `OnceLock` 缓存解析结果）。
pub(crate) fn render_blocks(blocks: &[Block]) -> Vec<AnyElement> {
    let mut elements = Vec::new();
    for (ix, block) in blocks.iter().enumerate() {
        match block {
            Block::Heading(level, text) => {
                let size = match level {
                    1..=2 => px(15.0),
                    3 => px(14.0),
                    _ => px(13.0),
                };
                elements.push(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_size(size)
                        .font_weight(FontWeight::BOLD)
                        .text_color(Theme::TEXT_PRIMARY())
                        .child(inline_element(&parse_inline(text), ix))
                        .into_any_element(),
                );
            }
            Block::ListItem(marker, text) => {
                let marker_text = marker.clone().unwrap_or_else(|| "•".into());
                elements.push(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .pl(px(10.0))
                        .gap(px(8.0))
                        .text_size(px(12.5))
                        .line_height(relative(1.5))
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_color(Theme::TEXT_MUTED())
                                .child(marker_text),
                        )
                        // 正文须占据剩余宽度（min_w_0 解除弹性项的 min-content 下限），否则长行在 flex_row 里不会换行
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(inline_element(&parse_inline(text), ix)),
                        )
                        .into_any_element(),
                );
            }
            Block::Quote(text) => {
                elements.push(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .border_l_2()
                        .border_color(Theme::ACCENT_PRIMARY().opacity(0.45))
                        .pl(px(10.0))
                        .text_size(px(12.5))
                        .line_height(relative(1.5))
                        .text_color(Theme::TEXT_MUTED())
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(inline_element(&parse_inline(text), ix)),
                        )
                        .into_any_element(),
                );
            }
            Block::Rule => {
                elements.push(
                    div()
                        .w_full()
                        .h(px(1.0))
                        .bg(Theme::CARD_BORDER())
                        .into_any_element(),
                );
            }
            Block::Code(code) => {
                elements.push(
                    div()
                        .w_full()
                        .min_w_0()
                        .px(px(14.0))
                        .py(px(12.0))
                        .rounded_md()
                        .bg(Theme::HOVER_BG())
                        .border_1()
                        .border_color(Theme::CARD_BORDER().opacity(0.4))
                        .font_family("Consolas")
                        .text_size(px(11.5))
                        .line_height(relative(1.5))
                        .text_color(Theme::TEXT_SECONDARY())
                        .child(code.clone())
                        .into_any_element(),
                );
            }
            Block::Table { headers, rows } => {
                let cols = headers.len().max(1);
                let mut table = div()
                    .w_full()
                    .border_1()
                    .border_color(Theme::CARD_BORDER().opacity(0.5))
                    .rounded_md()
                    .overflow_hidden()
                    .flex()
                    .flex_col();
                let mut header_row = div()
                    .flex()
                    .w_full()
                    .bg(Theme::HOVER_BG())
                    .border_b_1()
                    .border_color(Theme::CARD_BORDER().opacity(0.5));
                for cell in headers {
                    header_row = header_row.child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .px(px(8.0))
                            .py(px(5.0))
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(Theme::TEXT_PRIMARY())
                            .child(cell.clone()),
                    );
                }
                table = table.child(header_row);
                for (r, row) in rows.iter().enumerate() {
                    let mut row_el = div().flex().w_full().when(r + 1 < rows.len(), |d| {
                        d.border_b_1()
                            .border_color(Theme::CARD_BORDER().opacity(0.35))
                    });
                    for c in 0..cols {
                        let cell = row.get(c).map(String::as_str).unwrap_or("");
                        let cell_id = ix.saturating_mul(100_000) + r * cols + c;
                        let cell_el = div()
                            .flex_1()
                            .min_w_0()
                            .px(px(8.0))
                            .py(px(4.0))
                            .text_size(px(11.0))
                            .line_height(relative(1.4));
                        let cell_el = if cell.contains(['*', '`', '[']) {
                            cell_el.child(inline_element(&parse_inline(cell), cell_id))
                        } else {
                            cell_el
                                .text_color(Theme::TEXT_SECONDARY())
                                .child(cell.to_string())
                        };
                        row_el = row_el.child(cell_el);
                    }
                    table = table.child(row_el);
                }
                elements.push(table.into_any_element());
            }
            Block::Paragraph(text) => {
                elements.push(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_size(px(12.5))
                        .line_height(relative(1.5))
                        .text_color(Theme::TEXT_SECONDARY())
                        .child(inline_element(&parse_inline(text), ix))
                        .into_any_element(),
                );
            }
        }
    }
    elements
}

/// 将行内片段渲染为富文本；含链接时包装为可点击的 InteractiveText（`line_id` 用于元素标识）。
fn inline_element(spans: &[InlineSpan], line_id: usize) -> AnyElement {
    let mut text = String::new();
    let mut runs = Vec::new();
    let mut link_ranges: Vec<Range<usize>> = Vec::new();
    let mut link_urls: Vec<String> = Vec::new();

    for span in spans {
        let start = text.len();
        text.push_str(&span.text);
        let len = text.len() - start;
        if len == 0 {
            continue;
        }
        let font = font(Theme::font_family());
        let (font, color, background, underline) = match &span.style {
            InlineStyle::Plain => (font, Theme::TEXT_SECONDARY(), None, None),
            InlineStyle::Bold => (font.bold(), Theme::TEXT_PRIMARY(), None, None),
            InlineStyle::Code => (font, Theme::TEXT_SECONDARY(), Some(Theme::HOVER_BG()), None),
            InlineStyle::Link(url) => {
                link_ranges.push(start..text.len());
                link_urls.push(url.clone());
                (
                    font,
                    Theme::ACCENT_PRIMARY(),
                    None,
                    Some(UnderlineStyle {
                        thickness: px(1.0),
                        color: Some(Theme::ACCENT_PRIMARY()),
                        wavy: false,
                    }),
                )
            }
        };
        runs.push(TextRun {
            len,
            font,
            color,
            background_color: background,
            underline,
            strikethrough: None,
        });
    }

    let styled = StyledText::new(text).with_runs(runs);
    if link_ranges.is_empty() {
        styled.into_any_element()
    } else {
        InteractiveText::new(ElementId::from(("md-line", line_id)), styled)
            .on_click(link_ranges, move |ix, _window, cx| {
                if let Some(url) = link_urls.get(ix) {
                    cx.open_url(url);
                }
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    // 精确导入规避 gpui::test 宏遮蔽标准 #[test]（见 theme.rs 先例）
    use super::{parse_blocks, parse_inline, Block, InlineSpan, InlineStyle};
    use gpui::{InteractiveElement, ParentElement, Styled};

    #[test]
    fn parse_blocks_covers_changelog_subset() {
        let blocks = parse_blocks(
            "## [0.5.0] - 2026-11-13\n\n### 新增\n\n- **主窗口**：无边框窗口\n- 支持 `Mica` 特效\n1. 第一项\n2. 第二项\n\n> 引用说明\n\n---\n\n普通段落文本\n",
        );
        assert_eq!(
            blocks,
            vec![
                Block::Heading(2, "[0.5.0] - 2026-11-13".into()),
                Block::Heading(3, "新增".into()),
                Block::ListItem(None, "**主窗口**：无边框窗口".into()),
                Block::ListItem(None, "支持 `Mica` 特效".into()),
                Block::ListItem(Some("1".into()), "第一项".into()),
                Block::ListItem(Some("2".into()), "第二项".into()),
                Block::Quote("引用说明".into()),
                Block::Rule,
                Block::Paragraph("普通段落文本".into()),
            ]
        );
    }

    #[test]
    fn parse_blocks_supports_fenced_code_and_tables() {
        let blocks = parse_blocks(
            "## 依赖清单\n\n| Crate | Version | License |\n| --- | --- | --- |\n| gpui | 0.2.2 | Apache-2.0 |\n| serde | 1.0.0 | MIT OR Apache-2.0 |\n\n```text\nPermission is hereby granted\n```\n",
        );
        assert_eq!(
            blocks,
            vec![
                Block::Heading(2, "依赖清单".into()),
                Block::Table {
                    headers: vec!["Crate".into(), "Version".into(), "License".into()],
                    rows: vec![
                        vec!["gpui".into(), "0.2.2".into(), "Apache-2.0".into()],
                        vec!["serde".into(), "1.0.0".into(), "MIT OR Apache-2.0".into()],
                    ],
                },
                Block::Code("Permission is hereby granted".into()),
            ]
        );
    }

    #[test]
    fn parse_inline_mixed_styles() {
        let spans = parse_inline("由 `yuumi-core` 提供 **Windows 11** Mica，参考 [Keep a Changelog](https://example.com) 文档");
        assert_eq!(
            spans,
            vec![
                InlineSpan {
                    text: "由 ".into(),
                    style: InlineStyle::Plain
                },
                InlineSpan {
                    text: "yuumi-core".into(),
                    style: InlineStyle::Code
                },
                InlineSpan {
                    text: " 提供 ".into(),
                    style: InlineStyle::Plain
                },
                InlineSpan {
                    text: "Windows 11".into(),
                    style: InlineStyle::Bold
                },
                InlineSpan {
                    text: " Mica，参考 ".into(),
                    style: InlineStyle::Plain
                },
                InlineSpan {
                    text: "Keep a Changelog".into(),
                    style: InlineStyle::Link("https://example.com".into()),
                },
                InlineSpan {
                    text: " 文档".into(),
                    style: InlineStyle::Plain
                },
            ]
        );
    }

    #[test]
    fn unterminated_markers_fall_back_to_plain_text() {
        let spans = parse_inline("a **b `c [d]( e");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].style, InlineStyle::Plain);
        // 未闭合标记降级后原文完整保留（无信息丢失）
        assert_eq!(spans[0].text, "a **b `c [d]( e");
    }

    #[test]
    fn backtick_bold_candidates_not_confused_by_link_bracket() {
        // 链接前存在更早的粗体起点时，应优先处理粗体
        let spans = parse_inline("**bold** then [link](https://x.y)");
        assert_eq!(
            spans,
            vec![
                InlineSpan {
                    text: "bold".into(),
                    style: InlineStyle::Bold
                },
                InlineSpan {
                    text: " then ".into(),
                    style: InlineStyle::Plain
                },
                InlineSpan {
                    text: "link".into(),
                    style: InlineStyle::Link("https://x.y".into()),
                },
            ]
        );
    }

    /// 列表项与引用都是 flex_row：正文若不占据剩余宽度，长行不会折行（公告弹窗里会横向溢出）
    #[gpui::test]
    fn long_line_blocks_wrap_in_narrow_container(cx: &mut gpui::TestAppContext) {
        let text = "欢迎使用 Yuumi！这里是官方公告板，用于发布功能上新、重要提醒与维护通知。";
        let cases = [
            (format!("- {text}"), "列表项"),
            (format!("> {text}"), "引用"),
        ];
        let cx = cx.add_empty_window();
        for (src, label) in cases {
            let _ = cx.draw(
                gpui::point(gpui::px(0.), gpui::px(0.)),
                gpui::size(gpui::px(120.), gpui::px(600.)),
                |_, _| {
                    super::render_markdown(&src).into_iter().fold(
                        gpui::div()
                            .w(gpui::px(120.))
                            .flex()
                            .flex_col()
                            .debug_selector(|| "md-wrap".into()),
                        |d, el| d.child(el),
                    )
                },
            );
            let bounds = cx
                .debug_bounds("md-wrap")
                .unwrap_or_else(|| panic!("{label} 未完成布局"));
            // 单行行高 12.5 * 1.5 = 18.75px，能折行才可能超过两行
            assert!(
                bounds.size.height >= gpui::px(37.5),
                "{} 未在容器宽度内折行: {:?}",
                label,
                bounds
            );
        }
    }

    #[test]
    fn horizontal_rule_requires_repeated_char() {
        assert!(parse_blocks("---").contains(&Block::Rule));
        assert!(!parse_blocks("- item")
            .iter()
            .any(|b| matches!(b, Block::Rule)));
    }
}
