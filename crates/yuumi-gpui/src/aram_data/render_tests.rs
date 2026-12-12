//! 推荐窗口各形态的渲染冒烟测试。
//!
//! 在 GPUI 测试窗口里把元素树完整走一遍布局与绘制。GPUI 的部分约束只在构建 / 渲染期断言
//! （例如同一元素重复设置悬停样式会触发 `hover style already set`），纯函数测试覆盖不到，
//! 这里保证每种形态至少能画出来。

use super::{set_always_on_top, AramDataWindow, AramDetailTab, AramRarityFilter, AramSortField};
use gpui::{
    point, px, size, AppContext, Context, Entity, ScrollHandle, TestAppContext, VisualTestContext,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use yuumi_core::aram_data::{
    AramChampionAugmentStat, AramChampionBuild, AramChampionDetail, AramChampionSummary,
    AramDataClient, AramItemGroup, AramItemInfo, AramLoadedDataset,
};

/// 不经 `new`（它会发起数据加载）直接搭出一份初始状态的窗口
fn window_state(cx: &mut Context<AramDataWindow>) -> AramDataWindow {
    AramDataWindow {
        api_url: String::new(),
        client: AramDataClient::global(),
        search_focus: cx.focus_handle(),
        search_query: String::new(),
        sort_field: AramSortField::WinRate,
        sort_descending: true,
        active_tab: AramDetailTab::Augments,
        rarity_filter: AramRarityFilter::All,
        selected_build_index: 0,
        show_detail_view: false,
        is_loading_dataset: false,
        is_loading_detail: false,
        status_message: "测试状态".into(),
        error_message: None,
        dataset: None,
        selected_champion_id: None,
        detail: None,
        load_gen: 0,
        navigation_applied: false,
        detail_seq: 0,
        list_scroll_handle: ScrollHandle::new(),
        detail_scroll_handle: ScrollHandle::new(),
    }
}

fn champion(id: i32, name: &str, tier: Option<i32>) -> AramChampionSummary {
    AramChampionSummary {
        id,
        name: name.into(),
        title: format!("{name}的称号"),
        alias: format!("Alias{id}"),
        win_rate: 0.5,
        pick_rate: 0.1,
        tier,
    }
}

fn item_group(ids: &[i32]) -> AramItemGroup {
    AramItemGroup {
        item_ids: ids.to_vec(),
        games: 1200,
        win_rate: 0.53,
        pick_rate: 0.42,
    }
}

fn build(role: &str) -> AramChampionBuild {
    AramChampionBuild {
        role: role.into(),
        tier: "T1".into(),
        games: 5000,
        win_rate: 0.52,
        pick_rate: 0.6,
        starting_items: vec![item_group(&[1054, 2031]), item_group(&[2003, 3301])],
        core_items: vec![item_group(&[3004, 3046, 6672])],
        full_items: vec![item_group(&[3004, 3046, 6672, 3031, 3026, 3047])],
        situational_item_ids: vec![3026, 3036, 3102],
        build_label: Some(role.into()),
    }
}

fn augment(id: i32, rarity: &str) -> AramChampionAugmentStat {
    AramChampionAugmentStat {
        augment_id: id,
        name: format!("强化 {id}"),
        rarity: rarity.into(),
        tier: Some(1),
        win_rate: 0.54,
        pick_rate: 0.3,
        games: 900,
        icon_url: Some(format!("https://example.invalid/augments/{id}.png")),
    }
}

fn dataset() -> AramLoadedDataset {
    AramLoadedDataset {
        base_url: "https://example.invalid".into(),
        data_version: "2026-12-12".into(),
        game_patch: Some("25.12".into()),
        champions: vec![
            champion(1, "安妮", Some(1)),
            champion(157, "亚索", Some(2)),
            champion(223, "贝蕾亚", None),
        ],
        items: HashMap::from([(
            1054,
            AramItemInfo {
                id: 1054,
                name: "多兰之刃".into(),
                ..Default::default()
            },
        )]),
        augments: HashMap::new(),
        champion_shard_map: HashMap::from([(1, "champion-shards/0.json".to_string())]),
        from_local_cache: true,
    }
}

/// 改完状态后按窗口实际尺寸重新布局并绘制一遍
fn paint(
    view: &Entity<AramDataWindow>,
    cx: &mut VisualTestContext,
    state: impl FnOnce(&mut AramDataWindow),
) {
    cx.update(|_, app| view.update(app, |view, _| state(view)));
    // 直接把视图实体当元素画：GPUI 会包一层「当前渲染的视图」，交互监听靠它取所属视图
    cx.draw(
        point(px(0.0), px(0.0)),
        size(px(440.0), px(760.0)),
        |_, _| view.clone(),
    );
}

/// 置顶状态是进程级全局量，读写它的测试必须串行
static PIN_LOCK: Mutex<()> = Mutex::new(());

#[gpui::test]
fn renders_every_view_state_without_panicking(cx: &mut TestAppContext) {
    // 末尾会切到未置顶形态画标题行
    let _guard = PIN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let cx = cx.add_empty_window();
    let view = cx.update(|_, cx| cx.new(window_state));
    let augments = vec![
        augment(1002, "棱彩"),
        augment(1004, "黄金"),
        augment(1011, "白银"),
        augment(1018, "棱彩"),
    ];
    let detail = Arc::new(AramChampionDetail {
        champion: champion(1, "安妮", Some(1)),
        builds: vec![build("暴击流"), build("穿甲流")],
        augments: augments.clone(),
    });

    // 数据集未就绪：只剩状态卡
    paint(&view, cx, |_| {});

    // 英雄榜：全量、搜索无结果、切换排序
    let loaded = Arc::new(dataset());
    paint(&view, cx, move |view| view.dataset = Some(loaded));
    paint(&view, cx, |view| view.search_query = "没有这个英雄".into());
    paint(&view, cx, |view| {
        view.search_query.clear();
        view.sort_field = AramSortField::Tier;
        view.sort_descending = false;
    });

    // 详情：加载中 → 海克斯页签（各稀有度）→ 出装页签（两条路线，切换路线）
    paint(&view, cx, |view| {
        view.show_detail_view = true;
        view.selected_champion_id = Some(1);
        view.is_loading_detail = true;
    });
    paint(&view, cx, |view| {
        view.is_loading_detail = false;
        view.detail = Some(detail.clone());
    });
    for filter in [
        AramRarityFilter::Prismatic,
        AramRarityFilter::Gold,
        AramRarityFilter::Silver,
    ] {
        paint(&view, cx, move |view| view.rarity_filter = filter);
    }
    paint(&view, cx, |view| view.active_tab = AramDetailTab::Builds);
    paint(&view, cx, |view| view.selected_build_index = 1);

    // 空数据：当前页签没有内容时给出提示卡
    paint(&view, cx, |view| {
        view.detail = Some(Arc::new(AramChampionDetail {
            builds: detail.builds.clone(),
            ..Default::default()
        }));
        view.active_tab = AramDetailTab::Augments;
    });
    paint(&view, cx, |view| {
        view.detail = Some(Arc::new(AramChampionDetail {
            augments: augments.clone(),
            ..Default::default()
        }));
        view.active_tab = AramDetailTab::Builds;
    });

    // 字段缺省兜底：单条路线且无路线名，强化无图标、无稀有度
    let bare = Arc::new(AramChampionDetail {
        builds: vec![AramChampionBuild::default()],
        augments: vec![AramChampionAugmentStat::default()],
        ..Default::default()
    });
    paint(&view, cx, move |view| {
        view.detail = Some(bare);
        view.active_tab = AramDetailTab::Augments;
    });
    paint(&view, cx, |view| view.active_tab = AramDetailTab::Builds);

    // 加载失败：详情为空且不在加载中
    paint(&view, cx, |view| {
        view.detail = None;
        view.error_message = Some("加载英雄 1 详情失败：测试".into());
    });

    // 返回英雄榜、标题行未置顶
    paint(&view, cx, |view| view.show_detail_view = false);
    set_always_on_top(false);
    paint(&view, cx, |_| {});
    set_always_on_top(true);
}
