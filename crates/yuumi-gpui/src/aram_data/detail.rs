//! 英雄详情视图（对照 YuumiX `BuildDetailView` 及其卡片）
//!
//! 「返回英雄榜」、英雄头部与「海克斯 / 出装」页签固定在滚动区上方，正文独立滚动。

use super::{
    badge, caption, card, chip, format_pct, item_icon, item_name, rarity_color, win_rate_color,
    AramDataWindow, AramDetailTab, AramRarityFilter,
};
use crate::components::lcu_image::LcuImage;
use crate::opgg::format::champion_icon;
use crate::theme::Theme;
use gpui::prelude::FluentBuilder;
use gpui::{
    div, px, relative, transparent_black, AnyElement, Entity, FontWeight, InteractiveElement,
    IntoElement, MouseButton, ParentElement, StatefulInteractiveElement, Styled,
};
use yuumi_core::aram_data::{
    AramChampionAugmentStat, AramChampionBuild, AramChampionDetail, AramChampionSummary,
    AramLoadedDataset,
};

/// 海克斯强化列表最多展示的条数
const MAX_AUGMENT_ROWS: usize = 20;
/// 备选装备最多展示的件数
const MAX_SITUATIONAL_ITEMS: usize = 9;

/// 详情正文：固定区（状态卡、返回、英雄头部、页签）+ 独立滚动的内容区
pub(super) fn render_detail(
    view: &AramDataWindow,
    dataset: &AramLoadedDataset,
    entity: &Entity<AramDataWindow>,
) -> AnyElement {
    let detail = view.detail.as_deref();
    let mut scroll_items: Vec<AnyElement> = Vec::new();
    if view.is_loading_detail {
        scroll_items.push(loading_card());
    } else if let Some(detail) = detail {
        match view.active_tab {
            AramDetailTab::Augments => {
                if detail.augments.is_empty() {
                    scroll_items.push(hint_card("该英雄暂无海克斯强化数据。"));
                } else {
                    scroll_items.push(augments_card(view, detail, entity));
                }
            }
            AramDetailTab::Builds => {
                if detail.builds.is_empty() {
                    scroll_items.push(hint_card("该英雄暂无出装方案数据。"));
                } else {
                    // 路线索引随数据变化可能越界，取安全值
                    let index = view.selected_build_index.min(detail.builds.len() - 1);
                    if detail.builds.len() > 1 {
                        scroll_items.push(route_card(detail, index, entity));
                    }
                    scroll_items.push(build_card(&detail.builds[index], dataset));
                }
            }
        }
    } else {
        // 详情加载失败（原因显示在上方状态卡），内容区不留白
        scroll_items.push(hint_card(
            "英雄详情加载失败，可点击右上角按钮重新拉取数据。",
        ));
    }

    // 加载详情期间只保留「返回」，与 YuumiX 一致
    let champion_header = (!view.is_loading_detail)
        .then(|| {
            dataset
                .champions
                .iter()
                .find(|champion| Some(champion.id) == view.selected_champion_id)
                .map(render_champion_header)
        })
        .flatten();
    let tab_bar = (!view.is_loading_detail).then(|| render_tab_bar(view, entity));

    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .child(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .p(px(16.0))
                .pb(px(12.0))
                .child(view.render_header_card(entity))
                .child(back_button(entity))
                .when_some(champion_header, |el, header| el.child(header))
                .when_some(tab_bar, |el, bar| el.child(bar)),
        )
        .child(
            div()
                .id("aram-detail-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .track_scroll(&view.detail_scroll_handle)
                .flex()
                .flex_col()
                .gap(px(12.0))
                .p(px(16.0))
                .pt(px(12.0))
                .children(scroll_items),
        )
        .into_any_element()
}

fn back_button(entity: &Entity<AramDataWindow>) -> impl IntoElement {
    let entity = entity.clone();
    // 外层行容器让按钮按自身宽度左对齐（纵向布局默认会把子元素拉伸到整行）
    div().flex().w_full().child(
        div()
            .id("aram-back-btn")
            .px(px(10.0))
            .py(px(5.0))
            .rounded(Theme::RADIUS_SM)
            .border_1()
            .border_color(Theme::CARD_BORDER())
            .bg(Theme::CARD_BG())
            .hover(|style| style.bg(Theme::HOVER_BG()))
            .cursor_pointer()
            .text_size(px(12.0))
            .text_color(Theme::TEXT_PRIMARY())
            .on_mouse_down(MouseButton::Left, move |_ev, _window, app| {
                entity.update(app, |view, cx| {
                    view.show_detail_view = false;
                    cx.notify();
                });
            })
            .child("← 返回英雄榜"),
    )
}

/// 英雄头部：头像、名称 / 称号，以及梯队、胜率、登场率三枚徽章
fn render_champion_header(champion: &AramChampionSummary) -> gpui::Div {
    let tier = champion
        .tier
        .map(|tier| tier.to_string())
        .unwrap_or_else(|| "-".to_string());
    card()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            LcuImage::new(champion_icon(champion.id))
                .size(px(56.0))
                .border_color(Theme::CARD_BORDER()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(px(13.6))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(champion.name.clone()),
                )
                .child(caption(champion.title.clone(), Theme::TEXT_SECONDARY()).truncate()),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .items_end()
                .gap(px(4.0))
                .child(badge(
                    format!("梯队 T{tier}"),
                    if champion.tier == Some(1) {
                        Theme::ACCENT_PRIMARY()
                    } else {
                        Theme::TEXT_PRIMARY()
                    },
                ))
                .child(badge(
                    format!("胜率 {}", format_pct(champion.win_rate)),
                    win_rate_color(champion.win_rate),
                ))
                .child(badge(
                    format!("登场率 {}", format_pct(champion.pick_rate)),
                    Theme::TEXT_SECONDARY(),
                )),
        )
}

/// 「海克斯强化 / 推荐出装」分段切换条
fn render_tab_bar(view: &AramDataWindow, entity: &Entity<AramDataWindow>) -> impl IntoElement {
    let active = view.active_tab;
    let tab = |key: &'static str, label: &'static str, tab: AramDetailTab| {
        let on = active == tab;
        chip("aram-tab", key, entity, move |view, cx| {
            view.active_tab = tab;
            cx.notify();
        })
        .py(px(8.0))
        .rounded(Theme::RADIUS_SM)
        .border_1()
        .border_color(if on {
            Theme::CARD_BORDER()
        } else {
            transparent_black()
        })
        .hover(|style| style.bg(Theme::CARD_BG_HOVER()))
        .bg(if on {
            Theme::CARD_BG()
        } else {
            transparent_black()
        })
        .text_size(px(12.48))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(if on {
            Theme::ACCENT_PRIMARY()
        } else {
            Theme::TEXT_SECONDARY()
        })
        .child(label)
    };

    div()
        .flex()
        .gap(px(4.0))
        .p(px(4.0))
        .rounded(Theme::RADIUS_SM)
        .bg(Theme::BADGE_BG())
        .border_1()
        .border_color(Theme::CARD_BORDER())
        .child(tab("augments", "海克斯强化", AramDetailTab::Augments))
        .child(tab("builds", "推荐出装", AramDetailTab::Builds))
}

/// 海克斯强化推荐卡：稀有度筛选 + 按胜率排序的强化列表
fn augments_card(
    view: &AramDataWindow,
    detail: &AramChampionDetail,
    entity: &Entity<AramDataWindow>,
) -> AnyElement {
    let filtered: Vec<&AramChampionAugmentStat> = detail
        .augments
        .iter()
        .filter(|augment| view.rarity_filter.matches(&augment.rarity))
        .collect();

    let mut filter_bar = div().flex().gap(px(4.0));
    for filter in [
        AramRarityFilter::All,
        AramRarityFilter::Prismatic,
        AramRarityFilter::Gold,
        AramRarityFilter::Silver,
    ] {
        let on = view.rarity_filter == filter;
        filter_bar = filter_bar.child(
            chip("aram-rarity", filter.label(), entity, move |view, cx| {
                view.rarity_filter = filter;
                cx.notify();
            })
            .py(px(4.0))
            .rounded(Theme::RADIUS_SM)
            .border_1()
            .border_color(if on {
                Theme::ACCENT_PRIMARY()
            } else {
                Theme::CARD_BORDER()
            })
            .hover(|style| style.bg(Theme::CARD_BG_HOVER()))
            .bg(if on {
                Theme::CARD_BG()
            } else {
                Theme::BADGE_BG()
            })
            .text_size(px(11.52))
            .text_color(if on {
                Theme::ACCENT_PRIMARY()
            } else {
                Theme::TEXT_SECONDARY()
            })
            .child(filter.label()),
        );
    }

    let body = if filtered.is_empty() {
        caption("该稀有度分类下暂无推荐海克斯。", Theme::TEXT_SECONDARY())
            .p(px(8.0))
            .into_any_element()
    } else {
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .children(
                filtered
                    .iter()
                    .take(MAX_AUGMENT_ROWS)
                    .map(|augment| augment_row(augment)),
            )
            .into_any_element()
    };

    card()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(
            div()
                .text_size(px(12.48))
                .font_weight(FontWeight::SEMIBOLD)
                .child(format!("海克斯强化推荐（共 {} 条）", filtered.len())),
        )
        .child(filter_bar)
        .child(body)
        .into_any_element()
}

/// 单条强化：图标、名称与稀有度徽章，第二行为梯队 / 胜率 / 选取率与场次
fn augment_row(augment: &AramChampionAugmentStat) -> AnyElement {
    let icon: AnyElement = match augment
        .icon_url
        .as_deref()
        .filter(|url| !url.trim().is_empty())
    {
        Some(url) => LcuImage::new(url)
            .size(px(28.0))
            .item_slot()
            .into_any_element(),
        // 无图标时以稀有度首字占位
        None => div()
            .flex_none()
            .size(px(28.0))
            .rounded(Theme::RADIUS_SM)
            .bg(Theme::BADGE_BG())
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(12.0))
            .text_color(Theme::ACCENT_PRIMARY())
            .child(
                augment
                    .rarity
                    .chars()
                    .next()
                    .map(String::from)
                    .unwrap_or_else(|| "强".to_string()),
            )
            .into_any_element(),
    };
    let tier = augment
        .tier
        .map(|tier| format!("T{tier}"))
        .unwrap_or_else(|| "T-".to_string());

    div()
        .flex()
        .items_center()
        .gap(px(8.0))
        .px(px(12.0))
        .py(px(8.0))
        .rounded(Theme::RADIUS_SM)
        .bg(Theme::BADGE_BG())
        .child(icon)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(12.48))
                                .font_weight(FontWeight::MEDIUM)
                                .line_height(relative(1.35))
                                .child(augment.name.clone()),
                        )
                        .child(badge(augment.rarity.clone(), rarity_color(&augment.rarity))),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.0))
                        .child(caption(tier, Theme::TEXT_SECONDARY()))
                        .child(caption(
                            format!("胜率 {}", format_pct(augment.win_rate)),
                            win_rate_color(augment.win_rate),
                        ))
                        .child(caption(
                            format!(
                                "选取 {} · {} 场",
                                format_pct(augment.pick_rate),
                                augment.games
                            ),
                            Theme::TEXT_SECONDARY(),
                        )),
                ),
        )
        .into_any_element()
}

/// 出装路线分两行排布：标注 AD / AP 的路线排首行，其余排次行；任一行为空时按每行 2 条对半拆分
fn route_rows(builds: &[AramChampionBuild]) -> Vec<Vec<(usize, &AramChampionBuild)>> {
    let indexed: Vec<(usize, &AramChampionBuild)> = builds.iter().enumerate().collect();
    let is_ad_or_ap = |build: &AramChampionBuild| {
        build.build_label.as_deref().is_some_and(|label| {
            let label = label.to_lowercase();
            label.contains("ad") || label.contains("ap")
        })
    };
    let first: Vec<_> = indexed
        .iter()
        .copied()
        .filter(|(_, build)| is_ad_or_ap(build))
        .collect();
    let second: Vec<_> = indexed
        .iter()
        .copied()
        .filter(|(_, build)| !is_ad_or_ap(build))
        .collect();
    if !first.is_empty() && !second.is_empty() {
        return vec![first, second];
    }
    let split = indexed.len().div_ceil(2);
    vec![indexed[..split].to_vec(), indexed[split..].to_vec()]
}

/// 多路线切换卡：两行路线芯片，点击切换当前展示的出装
fn route_card(
    detail: &AramChampionDetail,
    selected: usize,
    entity: &Entity<AramDataWindow>,
) -> AnyElement {
    let mut content = div().flex().flex_col().gap(px(4.0));
    for row in route_rows(&detail.builds) {
        let mut row_element = div().flex().w_full().gap(px(4.0));
        for (index, build) in row {
            let on = index == selected;
            row_element = row_element.child(
                chip("aram-route", index.to_string(), entity, move |view, cx| {
                    view.selected_build_index = index;
                    cx.notify();
                })
                .flex_col()
                .py(px(8.0))
                .gap(px(2.0))
                .rounded(Theme::RADIUS_SM)
                .border_1()
                .border_color(if on {
                    Theme::ACCENT_PRIMARY()
                } else {
                    Theme::CARD_BORDER()
                })
                .hover(|style| style.bg(Theme::CARD_BG_HOVER()))
                .bg(if on {
                    Theme::CARD_BG()
                } else {
                    Theme::BADGE_BG()
                })
                .child(
                    div()
                        .w_full()
                        .text_center()
                        .truncate()
                        .text_size(px(11.52))
                        .text_color(if on {
                            Theme::ACCENT_PRIMARY()
                        } else {
                            Theme::TEXT_PRIMARY()
                        })
                        .child(
                            build
                                .build_label
                                .clone()
                                .unwrap_or_else(|| format!("路线 {}", index + 1)),
                        ),
                )
                .child(caption(
                    format!("胜率 {}", format_pct(build.win_rate)),
                    if on {
                        Theme::ACCENT_PRIMARY()
                    } else {
                        Theme::TEXT_SECONDARY()
                    },
                )),
            );
        }
        content = content.child(row_element);
    }

    card()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(caption(
            format!("共 {} 条出装路线，点击切换", detail.builds.len()),
            Theme::TEXT_SECONDARY(),
        ))
        .child(content)
        .into_any_element()
}

/// 单条出装路线卡：出门装 / 核心出装 / 六神装 + 备选装备
fn build_card(build: &AramChampionBuild, dataset: &AramLoadedDataset) -> AnyElement {
    let mut sections = div().flex().flex_col().gap(px(12.0));
    for (title, groups, show_arrows) in [
        ("出门装", &build.starting_items, false),
        ("核心出装", &build.core_items, true),
        ("六神装", &build.full_items, true),
    ] {
        if groups.is_empty() {
            continue;
        }
        let mut list = div().flex().flex_col().gap(px(4.0));
        for group in groups.iter().take(3) {
            let mut chain = div().flex().flex_wrap().items_center().gap(px(4.0));
            for (position, item_id) in group.item_ids.iter().enumerate() {
                chain = chain.child(
                    LcuImage::new(item_icon(dataset, *item_id))
                        .size(px(28.0))
                        .item_slot(),
                );
                if show_arrows && position + 1 < group.item_ids.len() {
                    chain = chain.child(caption("›", Theme::TEXT_SECONDARY()));
                }
            }
            let names = group
                .item_ids
                .iter()
                .map(|item_id| item_name(dataset, *item_id))
                .collect::<Vec<_>>()
                .join(" / ");
            list = list.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .p(px(8.0))
                    .rounded(Theme::RADIUS_SM)
                    .bg(Theme::BADGE_BG())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(chain)
                            .child(caption(
                                format!("{} · {} 场", format_pct(group.win_rate), group.games),
                                Theme::TEXT_SECONDARY(),
                            )),
                    )
                    .child(caption(names, Theme::TEXT_SECONDARY())),
            );
        }
        sections = sections.child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(caption(title, Theme::TEXT_SECONDARY()))
                .child(list),
        );
    }

    if !build.situational_item_ids.is_empty() {
        let situational: Vec<i32> = build
            .situational_item_ids
            .iter()
            .copied()
            .take(MAX_SITUATIONAL_ITEMS)
            .collect();
        let mut rows = div().flex().flex_col().gap(px(8.0));
        for chunk in situational.chunks(3) {
            let mut row = div().flex().w_full().gap(px(8.0));
            for item_id in chunk {
                row = row.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .child(
                            LcuImage::new(item_icon(dataset, *item_id))
                                .size(px(24.0))
                                .item_slot(),
                        )
                        .child(
                            caption(item_name(dataset, *item_id), Theme::TEXT_SECONDARY())
                                .truncate(),
                        ),
                );
            }
            rows = rows.child(row);
        }
        sections = sections.child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(caption("备选装备", Theme::TEXT_SECONDARY()))
                .child(rows),
        );
    }

    card().child(sections).into_any_element()
}

fn loading_card() -> AnyElement {
    card()
        .flex()
        .items_center()
        .gap(px(12.0))
        // GPUI 无 CSS 动画，用静态双环指示加载中（同 OP.GG 窗口）
        .child(
            div()
                .flex_none()
                .size(px(20.0))
                .rounded_full()
                .border_2()
                .border_color(Theme::ACCENT_ALPHA_20())
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .size(px(7.0))
                        .rounded_full()
                        .bg(Theme::ACCENT_PRIMARY()),
                ),
        )
        .child(div().text_size(px(13.6)).child("正在加载英雄详情..."))
        .into_any_element()
}

fn hint_card(text: &str) -> AnyElement {
    card()
        .child(
            div()
                .text_size(px(11.52))
                .text_color(Theme::TEXT_SECONDARY())
                .child(text.to_string()),
        )
        .into_any_element()
}
