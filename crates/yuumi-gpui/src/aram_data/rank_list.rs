//! 英雄榜视图（对照 YuumiX `BuildChampionRankListCard`）
//!
//! 搜索框、数量说明与表头固定在卡片顶部，英雄行在卡片内独立滚动；
//! 表头「梯队 / 胜率 / 登场」可点击切换排序。

use super::{
    caption, card, champion_matches, format_pct, normalize_query, sort_champions, AramDataWindow,
    AramSortField,
};
use crate::components::lcu_image::LcuImage;
use crate::components::text_field::{text_field, TextFieldOptions};
use crate::opgg::format::champion_icon;
use crate::theme::Theme;
use gpui::prelude::FluentBuilder;
use gpui::{
    div, px, transparent_black, AnyElement, Entity, FontWeight, InteractiveElement, IntoElement,
    MouseButton, ParentElement, SharedString, StatefulInteractiveElement, Styled,
};
use yuumi_core::aram_data::{AramChampionSummary, AramLoadedDataset};

/// 梯队列宽
const COL_TIER: f32 = 56.0;
/// 胜率 / 登场率列宽
const COL_STAT: f32 = 68.0;
/// 搜索框宽度：窗口固定 440，扣除页面与卡片内边距
const SEARCH_WIDTH: f32 = 384.0;

/// 英雄榜正文：状态卡 + 榜单卡片
pub(super) fn render_rank_list(
    view: &AramDataWindow,
    dataset: &AramLoadedDataset,
    entity: &Entity<AramDataWindow>,
    search_focused: bool,
) -> AnyElement {
    let query = normalize_query(&view.search_query);
    let total = dataset.champions.len();
    let mut champions: Vec<AramChampionSummary> = dataset
        .champions
        .iter()
        .filter(|champion| champion_matches(champion, &query))
        .cloned()
        .collect();
    sort_champions(&mut champions, view.sort_field, view.sort_descending);
    let shown = champions.len();

    let change_entity = entity.clone();
    let clear_entity = entity.clone();
    let search = text_field(
        "aram-champion-search",
        &view.search_query,
        "搜索英雄名称、称号、拼音、别称或 ID...",
        px(SEARCH_WIDTH),
        &view.search_focus,
        search_focused,
        TextFieldOptions::default(),
        move |value, _window, app| {
            change_entity.update(app, |view, cx| {
                view.search_query = value;
                cx.notify();
            })
        },
        move |_window, app| {
            clear_entity.update(app, |view, cx| {
                view.search_query.clear();
                cx.notify();
            })
        },
        // 列表随输入实时过滤，回车不触发额外动作
        |_value, _window, _app| {},
    );

    let rows: Vec<AnyElement> = champions
        .iter()
        .enumerate()
        .map(|(index, champion)| render_row(champion, index, entity))
        .collect();

    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .p(px(16.0))
        .child(view.render_header_card(entity))
        .child(
            card()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(search)
                .child(caption(
                    format!("显示 {shown} / {total} 位英雄（默认按胜率由高到低）"),
                    Theme::TEXT_SECONDARY(),
                ))
                .child(header_row(view, entity))
                .child(
                    div()
                        .id("aram-rank-scroll")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .track_scroll(&view.list_scroll_handle)
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .when(champions.is_empty(), |el| {
                            el.child(
                                div()
                                    .p(px(20.0))
                                    .text_size(px(12.0))
                                    .text_color(Theme::TEXT_SECONDARY())
                                    .child("没有匹配的英雄"),
                            )
                        })
                        .children(rows),
                ),
        )
        .into_any_element()
}

/// 表头：英雄列不可排序，其余三列点击切换排序并显示方向箭头
fn header_row(view: &AramDataWindow, entity: &Entity<AramDataWindow>) -> impl IntoElement {
    let sort_arrow = |field: AramSortField| {
        if view.sort_field == field {
            if view.sort_descending {
                " ↓"
            } else {
                " ↑"
            }
        } else {
            ""
        }
    };
    let mut header = div()
        .flex()
        .items_center()
        .px(px(12.0))
        .py(px(8.0))
        .border_b_1()
        .border_color(Theme::CARD_BORDER())
        .child(caption("英雄", Theme::TEXT_SECONDARY()).flex_1());
    for (field, label, width) in [
        (AramSortField::Tier, "梯队", COL_TIER),
        (AramSortField::WinRate, "胜率", COL_STAT),
        (AramSortField::PickRate, "登场", COL_STAT),
    ] {
        let select = entity.clone();
        header = header.child(
            div()
                .id(SharedString::from(format!("aram-sort-{label}")))
                .w(px(width))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .px(px(4.0))
                .py(px(2.0))
                .rounded(Theme::RADIUS_SM)
                .hover(|style| style.bg(Theme::HOVER_BG()))
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, move |_ev, _window, app| {
                    select.update(app, |view, cx| view.sort_by(field, cx));
                })
                .child(caption(
                    format!("{label}{}", sort_arrow(field)),
                    Theme::TEXT_SECONDARY(),
                )),
        );
    }
    header
}

/// 单个英雄行：头像 + 名称 / 称号、梯队、胜率、登场率；整行可点进入详情
fn render_row(
    champion: &AramChampionSummary,
    index: usize,
    entity: &Entity<AramDataWindow>,
) -> AnyElement {
    let tier = champion.tier;
    let tier_label = tier.map_or_else(|| "-".to_string(), |tier| format!("T{tier}"));
    let tier_text_color = match tier {
        Some(1) => Theme::ACCENT_PRIMARY(),
        Some(2) => Theme::TEXT_PRIMARY(),
        _ => Theme::TEXT_SECONDARY(),
    };
    let champion_id = champion.id;
    let select = entity.clone();

    div()
        .id(SharedString::from(format!("aram-champion-{champion_id}")))
        .flex()
        .items_center()
        .px(px(12.0))
        .py(px(8.0))
        .rounded(Theme::RADIUS_SM)
        // 斑马纹：偶数行浅底
        .bg(if index.is_multiple_of(2) {
            Theme::BADGE_BG()
        } else {
            transparent_black()
        })
        .hover(|style| style.bg(Theme::HOVER_BG_STRONG()))
        .cursor_pointer()
        .on_mouse_down(MouseButton::Left, move |_ev, _window, app| {
            select.update(app, |view, cx| view.load_champion(champion_id, cx));
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    LcuImage::new(champion_icon(champion_id))
                        .size(px(32.0))
                        .circle(),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .text_size(px(12.48))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(Theme::TEXT_PRIMARY())
                                .truncate()
                                .child(champion.name.clone()),
                        )
                        .child(caption(champion.title.clone(), Theme::TEXT_SECONDARY()).truncate()),
                ),
        )
        .child(
            div()
                .w(px(COL_TIER))
                .flex_none()
                .flex()
                .justify_center()
                .child(
                    div()
                        .px(px(8.0))
                        .py(px(2.0))
                        .rounded(Theme::RADIUS_SM)
                        .bg(if tier == Some(1) {
                            Theme::BADGE_BG()
                        } else {
                            transparent_black()
                        })
                        .text_size(px(11.52))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(tier_text_color)
                        .child(tier_label),
                ),
        )
        .child(
            div()
                .w(px(COL_STAT))
                .flex_none()
                .text_right()
                .text_size(px(12.48))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if tier == Some(1) {
                    Theme::ACCENT_PRIMARY()
                } else {
                    Theme::TEXT_PRIMARY()
                })
                .child(format_pct(champion.win_rate)),
        )
        .child(
            div()
                .w(px(COL_STAT))
                .flex_none()
                .text_right()
                .child(caption(
                    format_pct(champion.pick_rate),
                    Theme::TEXT_SECONDARY(),
                )),
        )
        .into_any_element()
}
