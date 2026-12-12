//! 海克斯与出装推荐独立窗口
//!
//! 对照 YuumiX `Pages/AramData/AramDataPage.cs`：窗口本体（标题行 + 英雄榜 / 详情两种正文形态）、
//! 数据加载与英雄联动都收在这里；窗口的创建、贴靠与显隐由主窗 `app_window/lifecycle.rs` 负责。
//!
//! 数据分两步到位：先读本地缓存秒开，再比对远端版本，有新版才重新下载。
//! 每类请求以自增序号标记，只有最新一次结果能落到界面。

mod detail;
mod rank_list;
#[cfg(test)]
mod render_tests;

use crate::asset_loader::global_asset_loader;
use crate::components::icon::icon;
use crate::opgg::format::champion_icon;
use crate::platform;
use crate::services::champion_alias::champion_keywords;
use crate::theme::Theme;
use gpui::prelude::FluentBuilder;
use gpui::{
    div, img, px, relative, Context, Div, Entity, FocusHandle, FontWeight, Hsla,
    InteractiveElement, IntoElement, MouseButton, ObjectFit, ParentElement, Point, Render,
    ScrollHandle, SharedString, Stateful, Styled, StyledImage, Window, WindowControlArea,
};
use std::cmp::Ordering;
use std::sync::Arc;
use yuumi_core::aram_data::{
    resolve_api_url, AramChampionDetail, AramChampionSummary, AramDataClient, AramLoadedDataset,
};
use yuumi_core::opgg::ProxyConfig;

/// 窗口 Win32 标题（前缀与板凳席悬浮窗一致，便于在任务栏区分）
pub const ARAM_WINDOW_TITLE: &str = "Yuumi - 海克斯与出装推荐";
/// 标题行显示的名称
const TITLE_LABEL: &str = "海克斯与出装推荐";

/// 图片预热并发上限
const PREWARM_CONCURRENCY: usize = 8;

/// 屏幕上的物理像素矩形（与 Win32 `RECT` 一致：左上角含、右下角不含）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// 推荐窗口在屏幕上的摆放结果（物理像素）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DockRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// 推荐窗口贴靠矩形（对照 YuumiX `ComputeDockedBounds`）：宽度固定 440 逻辑像素，
/// 贴靠主窗可见区域右侧并与主窗同高（不足 480 逻辑像素时取 480），纵向夹取在工作区内（避开任务栏）；
/// 主窗不可见（收进托盘 / 最小化，`main` 为 `None`）时退到工作区右缘，高 760 逻辑像素。
///
/// 全部按物理像素计算；`scale` 是推荐窗自身的缩放系数，与主窗是否被设置页覆盖 DPI 无关。
pub fn docked_rect(scale: f32, work: ScreenRect, main: Option<ScreenRect>) -> DockRect {
    /// 窗口宽度（逻辑像素）
    const WIDTH: f32 = 440.0;
    /// 最小高度（逻辑像素）
    const MIN_HEIGHT: f32 = 480.0;
    /// 主窗不可见时的高度（逻辑像素）
    const FALLBACK_HEIGHT: f32 = 760.0;
    let to_physical = |logical: f32| (logical * scale).round() as i32;

    let width = to_physical(WIDTH);
    let Some(main) = main else {
        return DockRect {
            x: (work.right - width - 8).max(work.left),
            y: work.top + 24,
            width,
            height: to_physical(FALLBACK_HEIGHT),
        };
    };
    let height = to_physical(MIN_HEIGHT).max(main.bottom - main.top);
    // 主窗右侧放不下（会超出工作区）时改贴工作区右缘
    let x = main.right.min(work.right - width).max(work.left);
    // 纵向夹取在工作区内
    let y = main
        .top
        .clamp(work.top, (work.bottom - height).max(work.top));
    DockRect {
        x,
        y,
        width,
        height,
    }
}

/// 英雄榜排序字段
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AramSortField {
    WinRate,
    Tier,
    PickRate,
}

/// 详情页页签
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AramDetailTab {
    Augments,
    Builds,
}

/// 海克斯稀有度筛选
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AramRarityFilter {
    All,
    Prismatic,
    Gold,
    Silver,
}

impl AramRarityFilter {
    fn label(self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::Prismatic => "棱彩",
            Self::Gold => "黄金",
            Self::Silver => "白银",
        }
    }

    fn matches(self, rarity: &str) -> bool {
        match self {
            Self::All => true,
            Self::Prismatic => rarity == "棱彩",
            Self::Gold => rarity == "黄金",
            Self::Silver => rarity == "白银",
        }
    }
}

/// 百分比格式化：0~1 的比例放大 100 倍，已是百分数的原样保留
pub fn format_pct(value: f64) -> String {
    format!("{:.1}%", as_pct(value))
}

/// 折算成百分数（格式化与阈值判断共用同一规则）
fn as_pct(value: f64) -> f64 {
    if value > 0.0 && value <= 1.0 {
        value * 100.0
    } else {
        value
    }
}

/// 胜率着色：≥53% 绿、≥50% 强调色、<47% 红，其余主文字色
fn win_rate_color(win_rate: f64) -> Hsla {
    let pct = as_pct(win_rate);
    if pct >= 53.0 {
        Theme::WIN_TEXT()
    } else if pct >= 50.0 {
        Theme::ACCENT_PRIMARY()
    } else if pct > 0.0 && pct < 47.0 {
        Theme::LOSS_TEXT()
    } else {
        Theme::TEXT_PRIMARY()
    }
}

/// 稀有度着色：棱彩强调色、黄金琥珀金、其余次要文字色
fn rarity_color(rarity: &str) -> Hsla {
    match rarity {
        "棱彩" => Theme::ACCENT_PRIMARY(),
        "黄金" => Theme::GOLD(),
        _ => Theme::TEXT_SECONDARY(),
    }
}

/// 检索规范化：只保留字母、数字与汉字并转小写，抹平空白、分隔符与大小写差异
fn normalize_query(text: &str) -> String {
    text.chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// 英雄是否命中搜索：ID 精确，名称 / 称号 / 英文别名包含，或腾讯别称检索串（拼音、别称）包含
fn champion_matches(champion: &AramChampionSummary, normalized_query: &str) -> bool {
    if normalized_query.is_empty() {
        return true;
    }
    champion.id.to_string() == normalized_query
        || normalize_query(&champion.name).contains(normalized_query)
        || normalize_query(&champion.alias).contains(normalized_query)
        || normalize_query(&champion.title).contains(normalized_query)
        || normalize_query(&champion_keywords(champion.id)).contains(normalized_query)
}

/// 英雄榜排序（对照 YuumiX `SortChampions`）
pub fn sort_champions(
    champions: &mut [AramChampionSummary],
    field: AramSortField,
    descending: bool,
) {
    champions.sort_by(|a, b| {
        // 按方向排好先后次序的两个值
        let ordered = |first: f64, second: f64, desc: bool| {
            let (high, low) = if desc {
                (second, first)
            } else {
                (first, second)
            };
            high.partial_cmp(&low).unwrap_or(Ordering::Equal)
        };
        match field {
            // 梯队缺值时排最后
            AramSortField::WinRate => ordered(a.win_rate, b.win_rate, descending)
                .then_with(|| a.tier.unwrap_or(i32::MAX).cmp(&b.tier.unwrap_or(i32::MAX))),
            AramSortField::Tier => {
                // 梯队数值越小越靠前；降序时缺值梯队沉底
                let key = |tier: Option<i32>| tier.unwrap_or(if descending { 0 } else { i32::MAX });
                let tiers = key(a.tier).cmp(&key(b.tier));
                if descending { tiers.reverse() } else { tiers }
                    .then_with(|| ordered(a.win_rate, b.win_rate, true))
            }
            AramSortField::PickRate => ordered(a.pick_rate, b.pick_rate, descending)
                .then_with(|| ordered(a.win_rate, b.win_rate, true)),
        }
    });
}

/// 标准卡片容器
fn card() -> Div {
    div()
        .p(px(12.0))
        .rounded(Theme::RADIUS_MD)
        .bg(Theme::CARD_BG())
        .border_1()
        .border_color(Theme::CARD_BORDER())
}

/// 说明性小字
fn caption(text: impl Into<SharedString>, color: Hsla) -> Div {
    div()
        .text_size(px(11.52))
        .text_color(color)
        .child(text.into())
}

/// 徽章：小字 + 浅底
fn badge(text: impl Into<SharedString>, color: Hsla) -> Div {
    div()
        .px(px(8.0))
        .py(px(2.0))
        .rounded(Theme::RADIUS_SM)
        .bg(Theme::BADGE_BG())
        .text_size(px(11.52))
        .text_color(color)
        .child(text.into())
}

/// 可点击的小胶囊（页签 / 筛选片 / 路线片）：等分宽度，文案、配色与悬停样式由调用方追加。
/// 悬停样式只能设一次（GPUI 重复设置会断言失败），所以这里不预设，统一交给调用方。
fn chip(
    base_id: &'static str,
    key: impl Into<SharedString>,
    entity: &Entity<AramDataWindow>,
    on_click: impl Fn(&mut AramDataWindow, &mut Context<AramDataWindow>) + 'static,
) -> Stateful<Div> {
    let entity = entity.clone();
    div()
        .id(SharedString::from(format!("{base_id}-{}", key.into())))
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .on_mouse_down(MouseButton::Left, move |_ev, _window, app| {
            entity.update(app, |view, cx| on_click(view, cx));
        })
}

/// 装备图标地址：优先数据集里的地址，缺省回落 CDN 固定模板（预热与渲染共用，保证路径同源）
fn item_icon(dataset: &AramLoadedDataset, item_id: i32) -> String {
    dataset
        .items
        .get(&item_id)
        .and_then(|item| item.icon_url.clone())
        .unwrap_or_else(|| format!("https://cdn.dtodo.cn/hextech/item-icons/{item_id}.png"))
}

fn item_name(dataset: &AramLoadedDataset, item_id: i32) -> String {
    dataset
        .items
        .get(&item_id)
        .map(|item| item.name.clone())
        .unwrap_or_else(|| format!("#{item_id}"))
}

/// 详情页需要预热的图标（英雄头像、强化图标、全部装备图标）
fn detail_icon_paths(dataset: &AramLoadedDataset, detail: &AramChampionDetail) -> Vec<String> {
    let mut paths = vec![champion_icon(detail.champion.id)];
    paths.extend(
        detail
            .augments
            .iter()
            .filter_map(|augment| augment.icon_url.clone()),
    );
    for build in &detail.builds {
        for group in build
            .starting_items
            .iter()
            .chain(&build.core_items)
            .chain(&build.full_items)
        {
            paths.extend(group.item_ids.iter().map(|id| item_icon(dataset, *id)));
        }
        paths.extend(
            build
                .situational_item_ids
                .iter()
                .map(|id| item_icon(dataset, *id)),
        );
    }
    paths
}

/// 海克斯与出装推荐独立窗口
pub struct AramDataWindow {
    /// 数据源地址（空串表示使用默认地址）
    api_url: String,
    client: &'static AramDataClient,
    search_focus: FocusHandle,
    search_query: String,
    sort_field: AramSortField,
    sort_descending: bool,
    active_tab: AramDetailTab,
    rarity_filter: AramRarityFilter,
    selected_build_index: usize,
    show_detail_view: bool,
    is_loading_dataset: bool,
    is_loading_detail: bool,
    status_message: SharedString,
    error_message: Option<SharedString>,
    dataset: Option<Arc<AramLoadedDataset>>,
    selected_champion_id: Option<i32>,
    detail: Option<Arc<AramChampionDetail>>,
    /// 数据集加载代际：每次重新加载自增，旧任务到达时据此丢弃
    load_gen: u64,
    /// 本次加载是否已用数据集应用过初始英雄（本地缓存先行落地或刷新前已有数据集）；
    /// 为 true 时远端结果只换数据，不把界面拉回初始英雄
    navigation_applied: bool,
    /// 英雄详情请求序号：只有最新一次结果能落到界面
    detail_seq: u64,
    /// 窗口是否置顶（默认置顶，标题行图钉切换）
    always_on_top: bool,
    /// 英雄榜滚动位置（与详情区分开，返回英雄榜时保留原位置）
    list_scroll_handle: ScrollHandle,
    /// 详情滚动位置（每打开一个英雄回到顶部）
    detail_scroll_handle: ScrollHandle,
}

impl AramDataWindow {
    pub fn new(
        api_url: String,
        proxy: ProxyConfig,
        initial_champion: Option<i32>,
        cx: &mut Context<Self>,
    ) -> Self {
        let client = AramDataClient::global();
        client.set_proxy(proxy);
        let mut view = Self {
            api_url,
            client,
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
            status_message: "正在初始化...".into(),
            error_message: None,
            dataset: None,
            selected_champion_id: None,
            detail: None,
            load_gen: 0,
            navigation_applied: false,
            detail_seq: 0,
            always_on_top: true,
            list_scroll_handle: ScrollHandle::new(),
            detail_scroll_handle: ScrollHandle::new(),
        };
        view.load_dataset(initial_champion, false, cx);
        view
    }

    // ─── 对外入口（主窗调用）──

    /// 外部联动：切到指定英雄详情（选人换英雄、对局信息页入口）
    pub fn show_champion(&mut self, champion_id: i32, cx: &mut Context<Self>) {
        if self.dataset.is_some() {
            self.load_champion(champion_id, cx);
        } else {
            // 数据集尚未就绪：先记下目标英雄，随数据集一起带出
            self.selected_champion_id = Some(champion_id);
            self.show_detail_view = true;
            self.load_dataset(Some(champion_id), false, cx);
        }
    }

    /// 窗口当前是否置顶
    pub fn always_on_top(&self) -> bool {
        self.always_on_top
    }

    /// 热键呼出时恢复置顶（对照 YuumiX `ShowHoldPreview`）
    pub fn restore_always_on_top(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.always_on_top {
            self.always_on_top = true;
            self.apply_topmost(window);
            cx.notify();
        }
    }

    // ─── 数据 ───

    /// 加载数据集：先读本地缓存秒开，再比对远端版本；`force_refresh` 为强制重新拉取
    fn load_dataset(
        &mut self,
        preferred_champion: Option<i32>,
        force_refresh: bool,
        cx: &mut Context<Self>,
    ) {
        let base_url = resolve_api_url(&self.api_url);
        self.load_gen = self.load_gen.wrapping_add(1);
        let generation = self.load_gen;
        let client = self.client;
        // 已有数据集（刷新）时，远端结果只换数据、不重复应用初始英雄
        self.navigation_applied = force_refresh || self.dataset.is_some();

        if !force_refresh && self.dataset.is_none() {
            let url = base_url.clone();
            cx.spawn(async move |this, cx| {
                let local = client.try_load_local_dataset(Some(&url)).await;
                let _ = this.update(cx, |view, cx| {
                    // 远端结果若先一步落地，则不再用本地旧数据覆盖
                    if view.load_gen != generation || view.navigation_applied {
                        return;
                    }
                    if let Ok(Some(dataset)) = local {
                        view.navigation_applied = true;
                        let initial_id = preferred_champion.or(view.selected_champion_id);
                        view.selected_champion_id = initial_id;
                        view.show_detail_view = initial_id.is_some_and(|id| id > 0);
                        view.status_message = local_status_message(&dataset).into();
                        let paths = champion_icon_paths(&dataset);
                        view.dataset = Some(Arc::new(dataset));
                        view.prewarm(paths, cx);
                        if let Some(champion_id) = initial_id.filter(|id| *id > 0) {
                            view.load_champion(champion_id, cx);
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
        }

        self.is_loading_dataset = true;
        self.error_message = None;
        if force_refresh {
            self.status_message = "正在刷新远端数据...".into();
        } else if self.dataset.is_none() {
            self.status_message = "正在检测远端版本...".into();
        }
        cx.spawn(async move |this, cx| {
            let result = client.check_and_sync(&base_url, force_refresh).await;
            let _ = this.update(cx, |view, cx| {
                if view.load_gen != generation {
                    return;
                }
                view.is_loading_dataset = false;
                match result {
                    Ok(dataset) => {
                        let version_changed = view
                            .dataset
                            .as_ref()
                            .is_some_and(|old| old.data_version != dataset.data_version);
                        if !view.navigation_applied {
                            view.navigation_applied = true;
                            view.selected_champion_id = preferred_champion;
                            view.show_detail_view = preferred_champion.is_some_and(|id| id > 0);
                        }
                        view.status_message = format!(
                            "数据 {} · 游戏版本 {} · {}",
                            dataset.data_version,
                            dataset.game_patch.as_deref().unwrap_or("-"),
                            if dataset.from_local_cache {
                                "已载入缓存"
                            } else {
                                "已更新"
                            }
                        )
                        .into();
                        let paths = champion_icon_paths(&dataset);
                        view.dataset = Some(Arc::new(dataset));
                        view.prewarm(paths, cx);
                        let current = view
                            .selected_champion_id
                            .filter(|id| view.show_detail_view && *id > 0);
                        if let Some(champion_id) = current {
                            if version_changed {
                                // 数据换了版本：后台换新当前英雄详情，保留页签与筛选
                                view.fetch_detail(champion_id, false, cx);
                            } else if view.detail.is_none() && !view.is_loading_detail {
                                view.load_champion(champion_id, cx);
                            }
                        }
                    }
                    Err(e) => {
                        log::warn!("[AramData] 检查远端版本失败: {e}");
                        view.error_message = Some(if view.dataset.is_none() {
                            e.clone().into()
                        } else {
                            format!("检查更新失败：{e}").into()
                        });
                        view.status_message = match view.dataset.as_ref() {
                            Some(dataset) => format!("数据 {} · 离线缓存", dataset.data_version),
                            None => "拉取失败，请检查服务端地址。".to_string(),
                        }
                        .into();
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 加载指定英雄详情：复位页签、稀有度筛选、路线选择与滚动位置
    fn load_champion(&mut self, champion_id: i32, cx: &mut Context<Self>) {
        self.selected_champion_id = Some(champion_id);
        self.show_detail_view = true;
        self.active_tab = AramDetailTab::Augments;
        self.rarity_filter = AramRarityFilter::All;
        self.selected_build_index = 0;
        self.detail_scroll_handle.set_offset(Point::default());
        self.fetch_detail(champion_id, true, cx);
    }

    /// 拉取英雄详情。`show_loading` 为 false（数据换版本后换新）时保留屏幕上的旧详情与页签状态，
    /// 新结果到达后原地替换，失败则继续沿用旧详情。
    fn fetch_detail(&mut self, champion_id: i32, show_loading: bool, cx: &mut Context<Self>) {
        if show_loading {
            self.is_loading_detail = true;
            self.error_message = None;
            self.detail = None;
        }
        self.detail_seq = self.detail_seq.wrapping_add(1);
        let sequence = self.detail_seq;
        let Some(dataset) = self.dataset.clone() else {
            self.is_loading_detail = false;
            self.error_message =
                Some(format!("加载英雄 {champion_id} 详情失败：数据集尚未就绪").into());
            cx.notify();
            return;
        };

        let client = self.client;
        cx.spawn(async move |this, cx| {
            let result = client.load_champion_detail(&dataset, champion_id).await;
            let _ = this.update(cx, |view, cx| {
                if view.detail_seq != sequence {
                    return;
                }
                view.is_loading_detail = false;
                match result {
                    Ok(detail) => {
                        let paths = detail_icon_paths(&dataset, &detail);
                        view.detail = Some(Arc::new(detail));
                        view.prewarm(paths, cx);
                    }
                    Err(e) => {
                        log::warn!("[AramData] 加载英雄 {champion_id} 详情失败: {e}");
                        if show_loading {
                            view.error_message =
                                Some(format!("加载英雄 {champion_id} 详情失败：{e}").into());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 后台预热图片，全部落地后重绘一次（限并发，避免瞬间打满连接）
    fn prewarm(&self, paths: Vec<String>, cx: &mut Context<Self>) {
        let mut pending = paths;
        pending.sort();
        pending.dedup();
        let loader = global_asset_loader();
        pending.retain(|path| loader.get_cached_render_image(path).is_none());
        if pending.is_empty() {
            return;
        }
        let Some(handle) = yuumi_core::runtime::tokio_handle() else {
            log::error!("[AramData] Tokio 运行时未注册，跳过资源预热");
            return;
        };
        cx.spawn(async move |this, cx| {
            let semaphore = Arc::new(tokio::sync::Semaphore::new(PREWARM_CONCURRENCY));
            let mut joins = Vec::with_capacity(pending.len());
            for path in pending {
                let loader = loader.clone();
                let semaphore = semaphore.clone();
                joins.push(handle.spawn(async move {
                    let _permit = semaphore.acquire().await;
                    let _ = loader.load_render_image(&path).await;
                }));
            }
            for join in joins {
                let _ = join.await;
            }
            // 解码落地后统一重绘，避免图片已就绪却不刷新
            let _ = this.update(cx, |_view, cx| cx.notify());
        })
        .detach();
    }

    fn sort_by(&mut self, field: AramSortField, cx: &mut Context<Self>) {
        // 切换到新字段默认降序；梯队默认升序（T1 在前）
        self.sort_descending = if self.sort_field == field {
            !self.sort_descending
        } else {
            field != AramSortField::Tier
        };
        self.sort_field = field;
        cx.notify();
    }

    fn toggle_always_on_top(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.always_on_top = !self.always_on_top;
        self.apply_topmost(window);
        cx.notify();
    }

    fn apply_topmost(&self, window: &mut Window) {
        match platform::native_window_handle(window) {
            Ok(hwnd) => platform::set_window_topmost(hwnd, self.always_on_top),
            Err(e) => log::warn!("[AramData] 未找到窗口 HWND，置顶状态未应用: {e}"),
        }
    }

    // ─── 渲染 ───

    /// 标题行：原生托管拖拽区 + 置顶图钉 + 关闭
    fn render_title_row(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let pinned = self.always_on_top;
        // 标题旁标注实际生效的显隐热键（设置变更后随浮窗重绘更新）
        let title = format!(
            "{TITLE_LABEL}（{}）",
            crate::services::aram_hotkey::hotkey_label()
        );
        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_between()
            .h(Theme::TITLEBAR_HEIGHT)
            .pl(px(12.0))
            .pr(px(6.0))
            .bg(Theme::TITLEBAR_BG())
            .border_b_1()
            .border_color(Theme::CARD_BORDER())
            // 与主窗标题栏一致：命中 HTCAPTION 交给系统原生拖拽
            .window_control_area(WindowControlArea::Drag)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(match crate::assets::logo_image() {
                        Some(logo) => div()
                            .flex_none()
                            .size(px(18.0))
                            .child(img(logo).size_full().object_fit(ObjectFit::Contain)),
                        None => div().flex_none().size(px(18.0)),
                    })
                    .child(
                        div()
                            .text_size(px(12.8))
                            .font_weight(FontWeight::BOLD)
                            .text_color(Theme::TEXT_PRIMARY())
                            .child(title),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.0))
                    .child(
                        div()
                            .id("aram-pin-btn")
                            .occlude()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(28.0))
                            .rounded(px(4.0))
                            .hover(|style| style.bg(Theme::HOVER_BG()))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _ev, window, cx| {
                                    cx.stop_propagation();
                                    this.toggle_always_on_top(window, cx);
                                }),
                            )
                            .child(icon(
                                if pinned {
                                    "icons/pinned.svg"
                                } else {
                                    "icons/pin.svg"
                                },
                                14.0,
                                if pinned {
                                    Theme::ACCENT_PRIMARY()
                                } else {
                                    Theme::TEXT_MUTED()
                                },
                            )),
                    )
                    .child(
                        div()
                            .id("aram-close-btn")
                            .occlude()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(28.0))
                            .rounded(px(4.0))
                            .hover(|style| style.bg(Theme::HOVER_BG()))
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, |_ev, window, cx| {
                                cx.stop_propagation();
                                window.remove_window();
                            })
                            .child(icon("icons/close.svg", 14.0, Theme::TEXT_MUTED())),
                    ),
            )
    }

    /// 顶部状态卡：标题、版本、数据状态与「拉取远端数据」按钮
    fn render_header_card(&self, entity: &Entity<Self>) -> Div {
        let version = self.dataset.as_ref().map(|dataset| {
            let patch = dataset
                .game_patch
                .as_deref()
                .filter(|patch| !patch.is_empty())
                .unwrap_or(&dataset.data_version);
            badge(format!("v{patch}"), Theme::ACCENT_PRIMARY())
        });
        let refresh_entity = entity.clone();
        let error = self.error_message.clone();
        let status = self.status_message.clone();
        let refreshing = self.is_loading_dataset;

        card()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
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
                                            .text_size(px(14.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(Theme::TEXT_PRIMARY())
                                            .child("海克斯英雄榜"),
                                    )
                                    .when_some(version, |el, version| el.child(version)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.52))
                                    .text_color(Theme::TEXT_SECONDARY())
                                    .line_height(relative(1.4))
                                    .child(status),
                            ),
                    )
                    .child(
                        div()
                            .id("aram-refresh-btn")
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(28.0))
                            .rounded(Theme::RADIUS_SM)
                            .border_1()
                            .border_color(Theme::CARD_BORDER())
                            .hover(|style| style.bg(Theme::HOVER_BG()))
                            .when(refreshing, |style| style.opacity(0.4))
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, move |_ev, _window, app| {
                                if refreshing {
                                    return;
                                }
                                refresh_entity.update(app, |view, cx| {
                                    view.load_dataset(None, true, cx);
                                });
                            })
                            .child(icon("icons/refresh.svg", 14.0, Theme::TEXT_SECONDARY())),
                    ),
            )
            .when_some(error, |el, error| {
                el.child(
                    div()
                        .text_size(px(11.52))
                        .text_color(Theme::LOSS_TEXT())
                        .line_height(relative(1.4))
                        .child(error),
                )
            })
    }
}

/// 本地缓存直出时的状态文案
fn local_status_message(dataset: &AramLoadedDataset) -> String {
    format!(
        "本地缓存 v{} · 游戏版本 {}",
        dataset.data_version,
        dataset.game_patch.as_deref().unwrap_or("-")
    )
}

/// 英雄榜需要预热的头像路径
fn champion_icon_paths(dataset: &AramLoadedDataset) -> Vec<String> {
    dataset
        .champions
        .iter()
        .map(|champion| champion_icon(champion.id))
        .collect()
}

impl Render for AramDataWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity().clone();
        let search_focused = self.search_focus.is_focused(window);
        let title_row = self.render_title_row(cx);
        let in_detail = self.selected_champion_id.is_some_and(|id| id > 0) && self.show_detail_view;

        let body = match self.dataset.clone() {
            Some(dataset) if in_detail => detail::render_detail(self, &dataset, &entity),
            Some(dataset) => rank_list::render_rank_list(self, &dataset, &entity, search_focused),
            // 数据集尚未就绪：仅展示状态卡
            None => div()
                .flex_1()
                .min_h_0()
                .p(px(16.0))
                .child(self.render_header_card(&entity))
                .into_any_element(),
        };

        div()
            .id("aram-window-root")
            .size_full()
            .flex()
            .flex_col()
            .bg(Theme::BG_APP())
            .text_color(Theme::TEXT_PRIMARY())
            .font_family(Theme::font_family())
            .child(title_row)
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    // 顶层有 `use gpui::*` 类的 glob 导入时，测试模块必须精确导入，避免 gpui 的 #[test] 宏遮蔽标准宏
    use super::{
        as_pct, champion_matches, docked_rect, format_pct, normalize_query, sort_champions,
        AramChampionSummary, AramSortField, DockRect, ScreenRect,
    };

    fn champion(id: i32, win_rate: f64, pick_rate: f64, tier: Option<i32>) -> AramChampionSummary {
        AramChampionSummary {
            id,
            win_rate,
            pick_rate,
            tier,
            ..Default::default()
        }
    }

    fn ids(champions: &[AramChampionSummary]) -> Vec<i32> {
        champions.iter().map(|champion| champion.id).collect()
    }

    #[test]
    fn pct_scales_ratios_but_keeps_percent_values() {
        assert_eq!(format_pct(0.5434), "54.3%");
        assert_eq!(format_pct(54.34), "54.3%");
        assert_eq!(format_pct(0.0), "0.0%");
        assert_eq!(format_pct(1.0), "100.0%");
        assert_eq!(as_pct(1.0), 100.0);
    }

    #[test]
    fn docked_rect_follows_main_window_within_work_area() {
        let rect = |left, top, right, bottom| ScreenRect {
            left,
            top,
            right,
            bottom,
        };
        let dock = |x, y, width, height| DockRect {
            x,
            y,
            width,
            height,
        };
        // 主窗右侧放得下：贴主窗右缘、同顶同高
        assert_eq!(
            docked_rect(1.0, rect(0, 0, 2560, 1400), Some(rect(100, 60, 1300, 1180))),
            dock(1300, 60, 440, 1120)
        );
        // 主窗不足 480 高：取最小高度，顶部仍与主窗对齐
        assert_eq!(
            docked_rect(1.0, rect(0, 0, 2560, 1400), Some(rect(100, 200, 1300, 410))),
            dock(1300, 200, 440, 480)
        );
        // 主窗贴近工作区右缘：改贴工作区右缘，不超出屏幕
        assert_eq!(
            docked_rect(
                1.0,
                rect(0, 0, 1920, 1040),
                Some(rect(1380, 100, 1900, 900))
            ),
            dock(1480, 100, 440, 800)
        );
        // 主窗顶部太低会压到工作区下沿：上移夹取在任务栏之上
        assert_eq!(
            docked_rect(
                1.0,
                rect(0, 0, 1920, 1040),
                Some(rect(100, 700, 1200, 1020))
            ),
            dock(1200, 560, 440, 480)
        );
    }

    #[test]
    fn docked_rect_falls_back_to_work_area_edge_and_scales() {
        let work = ScreenRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        // 主窗不可见：退到工作区右缘（留 8px）、顶部下移 24px
        assert_eq!(
            docked_rect(1.0, work, None),
            DockRect {
                x: 1472,
                y: 24,
                width: 440,
                height: 760
            }
        );
        // 150% 缩放：宽度与最小高度按比例换算，高度仍与主窗可见区域一致
        let scaled_work = ScreenRect {
            left: 0,
            top: 0,
            right: 3840,
            bottom: 2100,
        };
        let main = ScreenRect {
            left: 150,
            top: 90,
            right: 1950,
            bottom: 1770,
        };
        assert_eq!(
            docked_rect(1.5, scaled_work, Some(main)),
            DockRect {
                x: 1950,
                y: 90,
                width: 660,
                height: 1680
            }
        );
        // 125% 缩放的取整
        assert_eq!(
            docked_rect(1.25, scaled_work, None),
            DockRect {
                x: 3840 - 550 - 8,
                y: 24,
                width: 550,
                height: 950
            }
        );
    }

    #[test]
    fn sort_follows_field_direction_and_tier_defaults_to_ascending() {
        let mut champions = vec![
            champion(1, 0.50, 0.30, Some(2)),
            champion(2, 0.55, 0.10, Some(1)),
            champion(3, 0.45, 0.20, None),
            champion(4, 0.55, 0.25, None),
        ];
        // 胜率降序：同胜率按梯队升序，缺值梯队沉底
        sort_champions(&mut champions, AramSortField::WinRate, true);
        assert_eq!(ids(&champions), vec![2, 4, 1, 3]);
        sort_champions(&mut champions, AramSortField::WinRate, false);
        assert_eq!(ids(&champions), vec![3, 1, 2, 4]);

        // 梯队升序（T1 在前、缺值在后），同梯队按胜率降序；降序时缺值梯队沉底
        sort_champions(&mut champions, AramSortField::Tier, false);
        assert_eq!(ids(&champions), vec![2, 1, 4, 3]);
        sort_champions(&mut champions, AramSortField::Tier, true);
        assert_eq!(ids(&champions), vec![1, 2, 4, 3]);

        // 登场率：同值按胜率降序
        sort_champions(&mut champions, AramSortField::PickRate, true);
        assert_eq!(ids(&champions), vec![1, 4, 3, 2]);
        sort_champions(&mut champions, AramSortField::PickRate, false);
        assert_eq!(ids(&champions), vec![2, 3, 4, 1]);
    }

    #[test]
    fn search_matches_name_alias_title_id_and_keywords() {
        let annie = AramChampionSummary {
            id: 1,
            name: "安妮".into(),
            title: "黑暗之女".into(),
            alias: "Annie".into(),
            ..Default::default()
        };
        // 空查询与「只有空白 / 标点」等价于不筛选
        assert!(champion_matches(&annie, &normalize_query("")));
        assert!(champion_matches(&annie, &normalize_query(" · ")));
        assert!(champion_matches(&annie, &normalize_query("1")));
        assert!(!champion_matches(&annie, &normalize_query("11")));
        assert!(champion_matches(&annie, &normalize_query("安")));
        assert!(champion_matches(&annie, &normalize_query("黑暗")));
        assert!(champion_matches(&annie, &normalize_query("anni")));
        assert!(!champion_matches(&annie, &normalize_query("yasuo")));
        // 英雄 157（亚索）的腾讯别称检索串由运行时库提供；未加载时不应误命中其他英雄
        let yasuo = AramChampionSummary {
            id: 157,
            name: "亚索".into(),
            ..Default::default()
        };
        assert!(champion_matches(&yasuo, &normalize_query("157")));
    }

    #[test]
    fn query_normalization_keeps_letters_digits_and_cjk() {
        assert_eq!(normalize_query("Lee Sin"), "leesin");
        assert_eq!(normalize_query("烈娜塔 · 戈拉斯克"), "烈娜塔戈拉斯克");
        assert_eq!(normalize_query("YASUO！"), "yasuo");
    }
}
