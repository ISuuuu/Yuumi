// 主窗生命周期接线：LCU 领域事件分派、配置同步、独立窗口（板凳席 / OP.GG / 海克斯推荐）生命周期。
use super::*;
use crate::aram_data::{always_on_top, docked_rect, ScreenRect};
use windows::Win32::Foundation::RECT;

impl MainWindow {
    pub(super) fn handle_live_event(&mut self, event: LiveLcuEvent, cx: &mut Context<Self>) {
        match event {
            LiveLcuEvent::ConnectionChanged(status) => {
                // 已连接或对局中客户端暂时关闭：之后真正断开时同样要回首页
                let was_in_session = self.connection_status.has_session();
                if let ConnectionStatus::Connected { summoner, .. } = &status {
                    if let Some(s) = summoner.as_ref() {
                        let is_new_account = self
                            .own_summoner
                            .as_ref()
                            .map(|o| o.puuid != s.puuid)
                            .unwrap_or(false);
                        if is_new_account {
                            // 换号清理上一账号的对局信息、段位、生涯缓存、TFT 与路人集状态
                            self.game_info = None;
                            self.own_ranked = None;
                            self.own_matches.clear();
                            self.own_stats = CareerHeaderStats::compute(&[]);
                            if !self.career_view.is_viewing_other {
                                self.matches.clear();
                                self.stats = CareerHeaderStats::compute(&[]);
                                self.career_view.ranked = None;
                                self.career_view.recent_teammates.clear();
                                self.career_view.recent_teammates_for = None;
                                self.career_view.recent_teammates_loading = false;
                            } else {
                                self.career_view.ranked = None;
                            }
                            self.career_view.mastery_list.clear();
                            self.career_view.loot_items.clear();
                            self.career_view.loot_openables.clear();

                            // 清空云顶之弈账号缓存并使在途请求失效（公共阵容与海克斯字典保留）
                            self.tft_view.summary = None;
                            self.tft_view.ranked = None;
                            self.tft_view.error.clear();
                            self.tft_view.loading = false;
                            self.tft_view.detail_game_id = None;
                            self.tft_view.career_request_gen =
                                self.tft_view.career_request_gen.wrapping_add(1);

                            self.saved_players_view.players.clear();
                            self.saved_players_view.total_count = 0;
                            self.saved_players_view.expanded_puuid = None;
                            self.saved_players_view.expanded_games.clear();
                        }
                        self.own_summoner = Some(s.clone());
                        if is_new_account && self.current_route == Route::Tft {
                            self.ensure_tft_data(cx);
                        }
                        self.cloud_tasks
                            .upload_matches(s.puuid.clone(), Vec::new(), false);
                        if !self.career_view.is_viewing_other {
                            self.career_view.summoner = Some(s.clone());
                        }
                        if is_new_account {
                            self.search_view.current_summoner_puuid = Some(s.puuid.clone());
                            self.search_view.current_summoner_name = None;
                            self.search_view.current_summoner_id = s.summoner_id.unwrap_or(0);
                            self.search_view.matches.clear();
                            self.search_view.current_page = 1;
                            self.search_view.loaded_game_index = 0;
                            self.search_view.has_reached_end = false;
                            self.search_view.is_loading_more = false;
                            self.search_view.pending_next_page = None;
                        } else if self.search_view.current_summoner_puuid.is_none() {
                            self.search_view.current_summoner_puuid = Some(s.puuid.clone());
                            self.search_view.current_summoner_id = s.summoner_id.unwrap_or(0);
                        }
                        // [P2-1] 记录本人 PUUID 后走异步重载（不再同步查库阻塞 UI）
                        self.saved_players_view.self_puuid = Some(s.puuid.clone());
                        self.reload_saved_players(cx);
                        // 资料卡头像也要预热，否则 LcuImage 只显示占位文字
                        prewarm_assets(vec![s.icon_path()], cx);
                        // 连接新账号后触发路人身份异步补齐
                        self.backfill_saved_players_identity(cx);
                    }
                    // 新首页即数据看板：连接后停留在首页展示召唤师概览，不再自动跳转生涯页
                    // 客户端连接建立后：自动检测 LOL 安装路径（若尚未配置）并回读设置只读锁定开关
                    if self.app_config.general.lol_path.is_empty()
                        || self
                            .app_config
                            .general
                            .lol_path
                            .iter()
                            .all(|p| p == yuumi_core::config::WEGAME_MARKER)
                    {
                        if let Some(detected) = services::detect_lol_path() {
                            if !self.app_config.general.lol_path.contains(&detected) {
                                self.app_config.general.lol_path.insert(0, detected);
                                self.sync_home_paths();
                                let _ = self.app_config.save();
                            }
                        }
                    }
                    self.tools_view.is_game_settings_locked =
                        services::game_settings_readonly_state(&self.app_config.general.lol_path);
                }
                if matches!(status, ConnectionStatus::Disconnected) {
                    self.client_ux_closed = false;
                    // 客户端断开：立即收起悬浮窗，避免残留空窗
                    self.bench_session = None;
                    self.cloud_tasks.set_in_game(false);
                    self.cloud_game_id = None;
                    self.cloud_match_played = false;
                    self.game_info_loading = false;
                    self.close_bench_overlay(cx);
                    // 客户端断开：海克斯推荐窗口的本局弹出状态复位
                    self.aram_opened_for_match = false;
                    self.aram_last_champion = 0;
                    // 客户端断开：收起工具箱所有卡片
                    self.tools_view.open_cards.clear();
                    // 客户端断开连接时自动返回首页（对照 Vue 行为）
                    if was_in_session {
                        self.switch_route(Route::Home, cx);
                    }
                    if !self.app_config.functions.enable_reserve_gameinfo {
                        self.game_info = None;
                    }
                }
                if status.is_in_game_client_closed() {
                    self.client_ux_closed = false;
                    // 对局中客户端已关闭（「在游戏期间关闭客户端」）：对局看板、生涯与查询页的
                    // 已有数据原样保留，不回首页；只收起依赖实时 LCU 的工具箱卡片
                    self.tools_view.open_cards.clear();
                    // 挂起会中止在途的对局信息拉取：复位加载态，避免对局信息页一直停在「正在读取」
                    self.game_info_loading = false;
                    // 选人结束瞬间触发挂起时收不到阶段事件：收起板凳席悬浮窗，避免残留到局内
                    self.bench_session = None;
                    self.close_bench_overlay(cx);
                }
                self.connection_status = status;
                if self.current_route == Route::Tft {
                    self.ensure_tft_data(cx);
                }
                cx.notify();
            }
            LiveLcuEvent::MatchHistoryLoaded(matches) => {
                log::info!("[MainWindow] 接收到真实战绩数据: count={}", matches.len());
                let items: Vec<MatchItem> = matches.into_iter().map(MatchItem::new).collect();
                self.stats = CareerHeaderStats::compute(&items);

                // B06 规范：隔离本人刷新与他人搜索，若当前正在查询他人，绝不替换搜索列表
                let viewing_other_in_search =
                    match (&self.search_view.current_summoner_puuid, &self.own_summoner) {
                        (Some(curr_puuid), Some(own)) => curr_puuid != &own.puuid,
                        _ => false,
                    };

                if !viewing_other_in_search {
                    if let Some(own) = &self.own_summoner {
                        if self.search_view.current_summoner_puuid.is_none() {
                            self.search_view.current_summoner_puuid = Some(own.puuid.clone());
                            self.search_view.current_summoner_name = Some(own.full_name());
                            self.search_view.current_summoner_id = own.summoner_id.unwrap_or(0);
                        }
                    }

                    if self.search_view.matches.len() <= items.len() {
                        self.search_view.matches = items.clone();
                        self.search_view.loaded_game_index =
                            items.len().max(views::search::INITIAL_BATCH);
                        self.search_view.has_reached_end = items.is_empty();
                        self.search_view.is_loading_more = false;
                        self.search_view.pending_next_page = None;
                    } else {
                        // 保留用户已预载的后页对局，仅将最新对局合入头部
                        let existing_ids: std::collections::HashSet<u64> = self
                            .search_view
                            .matches
                            .iter()
                            .map(|m| m.display.game_id)
                            .collect();
                        let mut prepended: Vec<MatchItem> = items
                            .iter()
                            .filter(|m| !existing_ids.contains(&m.display.game_id))
                            .cloned()
                            .collect();
                        if !prepended.is_empty() {
                            self.search_view.loaded_game_index += prepended.len();
                            prepended.append(&mut self.search_view.matches);
                            self.search_view.matches = prepended;
                        }
                    }

                    // 未搜索场景下（进入战绩查询页自动带出的战绩）也要选中并载入首局详情，
                    // 否则右栏会一直停在「等待详情载入」的空态
                    let keep_selected = self
                        .search_view
                        .selected_game_id
                        .filter(|id| items.iter().any(|m| m.display.game_id == *id));
                    if keep_selected.is_none() {
                        if let Some(first_id) = items.first().map(|m| m.display.game_id) {
                            self.load_match_detail(first_id, cx);
                        }
                    }
                }

                // 异步预热战绩资源：路径必须与渲染同源
                // （装备格渲染用 item_icon_urls，旧逻辑按 item_id 拼 /items/{id}.png 导致缓存永远不命中）
                let mut asset_paths = Vec::new();
                for m in &items {
                    let d = &m.display;
                    for url in [
                        &d.champion_icon_url,
                        &d.spell1_icon_url,
                        &d.spell2_icon_url,
                        &d.rune_icon_url,
                    ] {
                        if !url.is_empty() {
                            asset_paths.push(url.clone());
                        }
                    }
                    asset_paths.extend(d.item_icon_urls.iter().filter(|u| !u.is_empty()).cloned());
                    asset_paths.extend(
                        d.augment_icon_urls
                            .iter()
                            .filter(|u| !u.is_empty())
                            .cloned(),
                    );
                }
                // 20 场战绩里装备/英雄高度重复，去重以免打爆 LCU 请求
                asset_paths.sort();
                asset_paths.dedup();
                prewarm_assets(asset_paths, cx);

                if !self.career_view.is_viewing_other {
                    self.own_matches = items.clone();
                    self.own_stats = self.stats.clone();
                    self.matches = items;
                }
                cx.notify();
            }
            LiveLcuEvent::RankedStatsLoaded(stats) => {
                log::info!(
                    "[MainWindow] 接收到真实排位数据: 队列数={}",
                    stats.queue_map.len()
                );
                if !self.career_view.is_viewing_other {
                    self.own_ranked = Some(stats.clone());
                    self.career_view.ranked = Some(stats);
                }
                cx.notify();
            }
            LiveLcuEvent::ChampionMasteryLoaded(mut masteries) => {
                log::info!(
                    "[MainWindow] 接收到真实熟练度数据: count={}",
                    masteries.len()
                );
                // 解析层不依赖资产字典，英雄名在此用已预加载的资源补全
                if let Some(assets) = self.game_assets.as_ref() {
                    for item in masteries.iter_mut() {
                        if let Some(name) = assets.champions.get(&(item.champion_id as i32)) {
                            item.champion_name = name.clone();
                        }
                    }
                }
                let asset_paths: Vec<String> = masteries
                    .iter()
                    .map(|m| m.champion_icon_url.clone())
                    .filter(|u| !u.is_empty())
                    .collect();
                prewarm_assets(asset_paths, cx);

                self.career_view.mastery_list = masteries;
                cx.notify();
            }
            LiveLcuEvent::MasteryLoadFailed(e) => {
                log::warn!("[MainWindow] 英雄熟练度拉取失败: {}", e);
                // 对照 Vue E01：仅本次加载无数据时提示，避免反复刷新刷屏
                if self.career_view.mastery_list.is_empty() {
                    self.toast(
                        ToastKind::Error,
                        crate::i18n::t("settings.masteryLoadFailed"),
                        cx,
                    );
                }
                cx.notify();
            }
            LiveLcuEvent::LootSummaryLoaded(balances, items) => {
                log::info!(
                    "[MainWindow] 接收到真实战利品数据: 蓝精粹={}, 橙精粹={}, 物品数={}",
                    balances.blue_essence,
                    balances.orange_essence,
                    items.len()
                );
                // 战利品格子图标预热，避免整页只显示「碎」占位文字
                let tile_paths: Vec<String> = items
                    .iter()
                    .filter_map(|item| item.tile_path.clone())
                    .filter(|p| !p.is_empty())
                    .collect();
                prewarm_assets(tile_paths, cx);
                self.career_view.essences = balances;
                self.career_view.loot_items = items;
                cx.notify();
            }
            LiveLcuEvent::GameDataReady(assets) => {
                // 预热召唤师技能图标与英雄头像（供工具箱技能/英雄选择器使用）
                let mut asset_paths: Vec<String> = assets
                    .spells
                    .values()
                    .filter(|p| !p.is_empty())
                    .cloned()
                    .collect();
                for champion_id in assets.champions.keys() {
                    if *champion_id > 0 {
                        asset_paths.push(format!(
                            "/lol-game-data/assets/v1/champion-icons/{}.png",
                            champion_id
                        ));
                    }
                }

                // 若之前战绩已加载但部分图标缺失，在此用最新字典补齐图标并预热
                for m in self.matches.iter_mut() {
                    m.rehydrate_icons(&assets);
                    asset_paths.extend(m.display.item_icon_urls.iter().cloned());
                    if !m.display.spell1_icon_url.is_empty() {
                        asset_paths.push(m.display.spell1_icon_url.clone());
                    }
                    if !m.display.spell2_icon_url.is_empty() {
                        asset_paths.push(m.display.spell2_icon_url.clone());
                    }
                    if !m.display.rune_icon_url.is_empty() {
                        asset_paths.push(m.display.rune_icon_url.clone());
                    }
                    asset_paths.extend(m.display.augment_icon_urls.iter().cloned());
                }
                for m in self.own_matches.iter_mut() {
                    m.rehydrate_icons(&assets);
                }
                for m in self.search_view.matches.iter_mut() {
                    m.rehydrate_icons(&assets);
                }

                // 补齐可能滞后的英雄熟练度中文名
                for item in self.career_view.mastery_list.iter_mut() {
                    if item.champion_name.is_empty() {
                        if let Some(name) = assets.champions.get(&(item.champion_id as i32)) {
                            item.champion_name = name.clone();
                        }
                    }
                }

                asset_paths.sort();
                asset_paths.dedup();
                prewarm_assets(asset_paths, cx);
                self.game_assets = Some(assets);
                cx.notify();
            }
            LiveLcuEvent::GamePhaseChanged(phase) => {
                log::info!("[MainWindow] 接收到游戏阶段更新: {:?}", phase);
                // 与 Vue 的 watch 语义对齐：只在“进入”选人阶段时自动开窗。
                // LCU 会重复推送同一阶段，若按每次通知开窗，用户手动关闭后会被再次拉起。
                let previous_phase = self.current_phase.clone();
                let entering_champ_select =
                    phase == GamePhase::ChampSelect && previous_phase != "ChampSelect";
                self.current_phase = phase.as_str().to_string();
                let in_game = matches!(
                    phase,
                    GamePhase::GameStart | GamePhase::InProgress | GamePhase::Reconnect
                );
                self.cloud_tasks.set_in_game(in_game);
                if in_game {
                    self.cloud_match_played = true;
                } else if matches!(phase.as_str(), "ChampSelect" | "ReadyCheck") {
                    self.cloud_match_played = false;
                    self.cloud_game_id = None;
                } else if matches!(phase.as_str(), "EndOfGame" | "Lobby" | "None")
                    && std::mem::take(&mut self.cloud_match_played)
                {
                    let id = self.cloud_game_id.take();
                    if let Some(player) = self.own_summoner.as_ref() {
                        self.cloud_tasks.upload_finished(player.puuid.clone(), id);
                    }
                }
                if !matches!(
                    self.current_phase.as_str(),
                    "ChampSelect" | "GameStart" | "InProgress" | "Reconnect"
                ) {
                    self.game_info_loading = false;
                }
                // 进入对局：预缓存本局 10 人身份，结算阶段一次性消费后写入路人集
                // （对齐 Vue 版 spawn_cache_current_game；对局中才有的 gameData 在这里最完整）
                if phase == GamePhase::InProgress {
                    self.cache_current_game(cx);
                }
                // 进入选人阶段按配置自动弹出 OP.GG（已有窗口则聚焦），并重置对局看板
                if phase == GamePhase::ChampSelect {
                    self.game_info = None;
                    // 新一局开始：丢弃上一局未消费的预缓存，避免结算时错记
                    self.current_game_cache = None;
                    // 只在「进入」选人阶段时开窗：LCU 会重复推送同一阶段，
                    // 否则用户手动关闭的窗口会被下一次重复通知再次拉起。
                    if entering_champ_select && self.app_config.functions.auto_show_opgg {
                        self.open_opgg_window(cx);
                    }
                }
                if phase != GamePhase::ChampSelect {
                    // 选人结束（或进入其它阶段）即收起板凳席悬浮窗
                    self.bench_session = None;
                    self.close_bench_overlay(cx);
                }

                // [P0-5] 「开局最小化」语义已对齐设置页文案：改为「软件启动后自动隐藏主窗口」，
                // 在 main.rs 启动初始化主窗口后按配置执行；不再在进入对局时误触发最小化。

                // 离开对局阶段（返回大厅/未在对局）：根据配置项决定是否保留上一局看板
                if matches!(
                    phase,
                    GamePhase::None | GamePhase::Lobby | GamePhase::Matchmaking
                ) && !self.app_config.functions.enable_reserve_gameinfo
                {
                    self.game_info = None;
                }

                // 对局结束（结算阶段）：若存在 10 人快照，自动持久化记录同局相遇玩家
                if matches!(
                    phase,
                    GamePhase::PreEndOfGame | GamePhase::EndOfGame | GamePhase::WaitingForStats
                ) {
                    self.try_record_encounters(cx);
                }

                // 对齐旧版 Vue：进入选人 / 开局 / 对局中时自动跳到「对局信息」。
                // 只切路由，保留用户上次选的视图（按队伍 / 全部战绩）与队伍页签。
                // 阶段值未变化时（LCU 会重复推送）不重复跳转，避免打断用户当前操作。
                let live_phase = matches!(
                    phase,
                    GamePhase::ChampSelect | GamePhase::GameStart | GamePhase::InProgress
                );
                if live_phase && previous_phase != self.current_phase {
                    if self.current_route != Route::GameInfo {
                        log::info!(
                            "[MainWindow] 进入阶段 {}，自动切换到对局信息页",
                            self.current_phase
                        );
                        self.switch_route(Route::GameInfo, cx);
                    } else {
                        log::debug!(
                            "[MainWindow] 进入阶段 {}，已在对局信息页，无需跳转",
                            self.current_phase
                        );
                    }
                }
                // 海克斯大乱斗推荐窗口：进入时自动弹出一次；离开选人 / 对局阶段时复位
                self.sync_aram_auto_open(cx);
                cx.notify();
            }
            LiveLcuEvent::GameInfoLoading => {
                self.game_info_loading = true;
                cx.notify();
            }
            LiveLcuEvent::GameInfoUpdated(info) => {
                log::info!(
                    "[MainWindow] 对局信息更新: {} 蓝{}人 vs 红{}人",
                    info.phase_label,
                    info.blue_team.len(),
                    info.red_team.len()
                );
                // 预热 10 人英雄头像，避免看板首帧只有占位块
                let asset_paths: Vec<String> = info
                    .players()
                    .filter(|p| p.champion_id > 0)
                    .map(|p| {
                        format!(
                            "/lol-game-data/assets/v1/champion-icons/{}.png",
                            p.champion_id
                        )
                    })
                    .collect();
                prewarm_assets(asset_paths, cx);

                if !info.is_demo
                    && self.cloud_match_played
                    && matches!(
                        self.current_phase.as_str(),
                        "GameStart" | "InProgress" | "Reconnect" | "PreEndOfGame"
                    )
                {
                    self.cloud_game_id = info.game_id.filter(|id| *id > 0).or(self.cloud_game_id);
                }
                self.game_info = Some(info);
                self.game_info_loading = false;
                self.try_record_encounters(cx);
                cx.notify();
            }
            LiveLcuEvent::ChampSelectUpdated(session) => {
                if session.is_aram() {
                    self.bench_session = Some(session);
                } else {
                    self.bench_session = None;
                }
                self.sync_bench_overlay(cx);
                self.sync_aram_auto_open(cx);
                cx.notify();
            }
            LiveLcuEvent::LootActionProgress(progress) => {
                let mut state = self
                    .career_view
                    .loot_progress
                    .take()
                    .unwrap_or(LootProgress {
                        title: "正在处理战利品".to_string(),
                        current: 0,
                        total: 0,
                        success: 0,
                        failed: 0,
                        current_name: String::new(),
                        last_message: String::new(),
                    });
                state.current = progress.current.max(0) as usize;
                state.total = state.total.max(progress.total.max(0) as usize);
                state.current_name = progress.loot_name;
                if progress.success {
                    state.success += 1;
                    state.last_message = if progress.reward_desc.is_empty() {
                        "处理成功".to_string()
                    } else {
                        format!("获得: {}", progress.reward_desc)
                    };
                } else {
                    state.failed += 1;
                    state.last_message = format!(
                        "失败: {}",
                        progress.error_msg.unwrap_or_else(|| "未知错误".to_string())
                    );
                }
                self.career_view.loot_progress = Some(state);
                cx.notify();
            }
            LiveLcuEvent::OpenableLootLoaded(openables) => {
                log::info!("[MainWindow] 接收到可开启战利品: count={}", openables.len());
                let tile_paths: Vec<String> = openables
                    .iter()
                    .filter_map(|loot| loot.tile_path.clone())
                    .filter(|p| !p.is_empty())
                    .collect();
                prewarm_assets(tile_paths, cx);
                self.career_view.loot_openables = openables;
                cx.notify();
            }
            LiveLcuEvent::RecentTeammatesLoaded(teammates) => {
                // 该事件只描述登录账号，查看他人生涯时不能覆盖对方数据
                if self.career_view.is_viewing_other {
                    return;
                }
                let icon_paths: Vec<String> = teammates.iter().map(|t| t.icon.clone()).collect();
                prewarm_assets(icon_paths, cx);
                self.career_view.recent_teammates = teammates;
                self.career_view.recent_teammates_for =
                    self.career_view.summoner.as_ref().map(|s| s.puuid.clone());
                self.career_view.recent_teammates_loading = false;
                cx.notify();
            }
            LiveLcuEvent::ClientUxStateChanged(closed) => {
                self.client_ux_closed = closed;
                cx.notify();
            }
        }
    }

    /// 依据开关状态与当前选人会话同步大乱斗板凳席悬浮窗
    pub(super) fn sync_bench_overlay(&mut self, cx: &mut Context<Self>) {
        let should_show = self.automation.aram_bench_overlay
            && self
                .bench_session
                .as_ref()
                .map(|session| session.is_aram())
                .unwrap_or(false);

        if !should_show {
            self.close_bench_overlay(cx);
            return;
        }

        let Some(session) = self.bench_session.clone() else {
            return;
        };

        // 已开窗：仅推送最新数据
        if let Some(handle) = &self.overlay_window {
            let assets = self.game_assets.clone();
            let result = handle.update(cx, |view, _window, cx| {
                view.apply_session(&session, assets.as_deref(), cx);
            });
            if result.is_err() {
                log::warn!("[BenchOverlay] 悬浮窗已失效，重新创建");
                self.overlay_window = None;
            } else {
                return;
            }
        }

        self.open_bench_overlay(cx);
    }

    /// 创建置顶工具窗口并灌入当前板凳席数据
    pub(super) fn open_bench_overlay(&mut self, cx: &mut Context<Self>) {
        let service = self.live_service.clone();
        let session = self.bench_session.clone();
        let assets = self.game_assets.clone();

        let window_options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                // 恢复上次拖拽后的位置，首次运行落在默认坐标
                origin: load_saved_origin().unwrap_or(Point {
                    x: px(420.0),
                    y: px(140.0),
                }),
                size: Size {
                    width: px(550.0),
                    height: px(70.0),
                },
            })),
            // 无系统装饰，仅保留标题供 Win32 定位到 HWND（置顶 / 工具窗样式）
            titlebar: Some(TitlebarOptions {
                title: Some(BENCH_WINDOW_TITLE.into()),
                appears_transparent: true,
                traffic_light_position: None,
            }),
            kind: WindowKind::Normal,
            focus: false,
            is_movable: true,
            is_resizable: false,
            // Vue 浮窗用透明窗口 + 圆角卡面（.bench-overlay-wrapper 的 border-radius）；
            // Opaque 时四角会被清成黑色，改为 Transparent 后由 DWM 透出桌面
            window_background: WindowBackgroundAppearance::Transparent,
            ..Default::default()
        };

        let new_handle = cx.open_window(window_options, move |window, cx| {
            // [P0-5] 直接取原生句柄设置置顶与工具窗样式（替代原 100ms sleep 轮询线程），
            // 并绑定窗口边界监听以持久化拖拽后的坐标
            if let Ok(hwnd) = platform::native_window_handle(window) {
                platform::set_window_topmost(hwnd, true);
                platform::set_window_toolwindow(hwnd);
            } else {
                log::warn!("[BenchOverlay] 未找到悬浮窗 HWND，置顶样式未应用");
            }
            cx.new(move |cx| {
                let mut view = BenchOverlayView::new(service);
                if let Some(session) = &session {
                    view.apply_session(session, assets.as_deref(), cx);
                }
                view.bind_window(window, cx);
                view
            })
        });

        if let Ok(handle) = new_handle {
            self.overlay_window = Some(handle);
        }
    }

    /// 关闭并销毁悬浮窗
    pub(super) fn close_bench_overlay(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = self.overlay_window.take() {
            let _ = handle.update(cx, |view, window, cx| {
                view.clear(cx);
                window.remove_window();
            });
        }
    }

    /// 打开 OP.GG 独立窗口；未连接 LCU 时给出提示并返回。
    /// 对局中客户端已关闭时同样允许打开：英雄数据来自 OP.GG，不依赖 LCU。
    ///
    /// 已有窗口时直接聚焦复用，句柄失效则重建（对照 Vue 的 `getByLabel("opgg")`）。
    pub(super) fn open_opgg_window(&mut self, cx: &mut Context<Self>) {
        if !self.connection_status.has_session() {
            self.show_opgg_hint(crate::i18n::t("common.lcuNotConnected"), cx);
            return;
        }

        if let Some(handle) = &self.opgg_window {
            let alive = handle
                .update(cx, |_view, window, _cx| window.activate_window())
                .is_ok();
            if alive {
                return;
            }
            log::warn!("[OPGG] 窗口句柄已失效，重新创建");
            self.opgg_window = None;
        }

        let service = self.live_service.clone();
        let proxy = self.opgg_proxy();
        let on_top = self.app_config.functions.enable_opgg_on_top;
        let initial_champion = self.initial_opgg_champion();
        let window_options = WindowOptions {
            window_bounds: Some(opgg_window_bounds(cx, self.main_window_bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some(OPGG_WINDOW_TITLE.into()),
                appears_transparent: false,
                traffic_light_position: None,
            }),
            kind: WindowKind::Normal,
            focus: true,
            is_movable: true,
            is_resizable: true,
            ..Default::default()
        };

        match cx.open_window(window_options, move |window, cx| {
            if on_top {
                if let Ok(hwnd) = platform::native_window_handle(window) {
                    platform::set_window_topmost(hwnd, true);
                }
            }
            cx.new(move |cx| OpggWindow::new(service, proxy, initial_champion, cx))
        }) {
            Ok(handle) => {
                self.opgg_window = Some(handle);
            }
            Err(err) => log::error!("[OPGG] 创建窗口失败: {}", err),
        }
    }

    fn opgg_proxy(&self) -> yuumi_core::opgg::ProxyConfig {
        yuumi_core::opgg::ProxyConfig {
            enable: self.app_config.general.enable_http_proxy,
            addr: self.app_config.general.http_proxy_addr.clone(),
        }
    }

    pub(super) fn apply_opgg_proxy(&self, cx: &mut Context<Self>) {
        if let Some(handle) = self.opgg_window {
            let proxy = self.opgg_proxy();
            let _ = handle.update(cx, |view, _, cx| view.set_proxy(proxy, cx));
        }
    }

    /// 关闭并销毁 OP.GG 独立窗口
    /// 关闭并销毁 OP.GG 独立窗口（基线已有的动作，当前入口由窗口自身关闭）
    #[allow(dead_code)]
    pub(super) fn close_opgg_window(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = self.opgg_window.take() {
            let _ = handle.update(cx, |_view, window, _cx| window.remove_window());
        }
    }

    // ─── 海克斯与出装推荐窗口 ───

    /// 当前是否处于海克斯大乱斗（队列 2400）的选人阶段（演示数据不算）
    fn in_aram_champ_select(&self) -> bool {
        self.current_phase == "ChampSelect"
            && self
                .bench_session
                .as_ref()
                .is_some_and(|session| session.queue_id == 2400)
    }

    /// 选人 / 对局期间本人的英雄 ID（未确定为 0）：选人阶段取选人会话，开局后按本人 PUUID 取对局信息
    fn aram_my_champion(&self) -> i32 {
        if self.current_phase == "ChampSelect" {
            return self
                .bench_session
                .as_ref()
                .map(ChampSelectSession::local_champion_id)
                .unwrap_or(0);
        }
        let Some(info) = self.game_info.as_ref() else {
            return 0;
        };
        // 选人阶段留下的快照可能落后于最后一次换牌：开局后重新拉取的对局数据到位前不据此联动
        if info.phase == "ChampSelect" {
            return 0;
        }
        let Some(puuid) = self
            .own_summoner
            .as_ref()
            .map(|summoner| summoner.puuid.as_str())
        else {
            return 0;
        };
        info.players()
            .find(|player| player.puuid == puuid)
            .map(|player| player.champion_id)
            .unwrap_or(0)
    }

    /// 对照 YuumiX `AramDataAutoOpenCoordinator`：进入海克斯大乱斗选人时自动弹出一次推荐窗口，
    /// 选人换英雄时联动跳转；关闭「主动弹出」时只在窗口已打开的情况下联动。
    /// 只在选人阶段拉起：开局后（含结算）不再弹出，避免对局中已隐藏的窗口在结束时被重新拉起，
    /// 下一局选人时再弹。
    fn sync_aram_auto_open(&mut self, cx: &mut Context<Self>) {
        if !self.in_aram_champ_select() {
            self.aram_opened_for_match = false;
            self.aram_last_champion = 0;
            return;
        }
        let my_champion = self.aram_my_champion();
        let auto_open = self.app_config.general.aram_data_auto_open;
        if !self.aram_opened_for_match {
            self.aram_opened_for_match = true;
            if my_champion > 0 {
                self.aram_last_champion = my_champion;
            }
            if auto_open {
                log::info!(
                    "[AramData] 海克斯大乱斗自动弹出窗口 phase={}, champId={}",
                    self.current_phase,
                    my_champion
                );
                self.open_aram_window((my_champion > 0).then_some(my_champion), cx);
            } else if my_champion > 0 {
                self.notify_aram_champion_if_open(my_champion, cx);
            }
        } else if my_champion > 0 && my_champion != self.aram_last_champion {
            self.aram_last_champion = my_champion;
            if auto_open {
                log::info!("[AramData] 海克斯大乱斗选人联动跳转 champId={my_champion}");
                self.open_aram_window(Some(my_champion), cx);
            } else {
                self.notify_aram_champion_if_open(my_champion, cx);
            }
        }
    }

    /// 打开或显示海克斯推荐窗口，贴靠主窗右侧并保持同高；已存在（含被热键隐藏）时复用。
    /// 全程不激活窗口，避免对局中抢走游戏焦点。置顶与否一律沿用图钉上的选择（进程内记忆）：
    /// 用户取消置顶后，任何入口（含热键呼出）都不再主动置顶；未置顶时只提到普通窗口最前。
    pub(super) fn open_aram_window(&mut self, champion_id: Option<i32>, cx: &mut Context<Self>) {
        if let Some(handle) = self.aram_window.take() {
            let shown = handle.update(cx, |view, window, cx| {
                if let Some(champion_id) = champion_id {
                    view.show_champion(champion_id, cx);
                }
                dock_and_show_aram_window(window, always_on_top());
            });
            if shown.is_ok() {
                self.aram_window = Some(handle);
                return;
            }
            log::warn!("[AramData] 推荐窗口句柄已失效，重新创建");
        }

        let proxy = self.opgg_proxy();
        let api_url = self.app_config.general.aram_data_api_url.clone();
        log::info!("[AramData] 创建海克斯推荐窗口 champId={champion_id:?}");
        let window_options = WindowOptions {
            // 位置与尺寸由下方 Win32 按贴靠规则摆放，不交给 GPUI 的初始摆放
            window_bounds: None,
            // 无系统装饰，仅保留标题供任务栏显示
            titlebar: Some(TitlebarOptions {
                title: Some(ARAM_WINDOW_TITLE.into()),
                appears_transparent: true,
                traffic_light_position: None,
            }),
            kind: WindowKind::Normal,
            // GPUI 在 Windows 上不消费 focus 选项，直接创建会激活窗口抢走焦点：
            // 先隐藏创建，随后由 Win32 不激活地显示
            show: false,
            focus: false,
            is_movable: true,
            // 宽度锁定 440、高度跟随主窗，不开放拉伸
            is_resizable: false,
            ..Default::default()
        };

        match cx.open_window(window_options, move |window, cx| {
            if let Ok(hwnd) = platform::native_window_handle(window) {
                platform::set_window_topmost(hwnd, always_on_top());
                platform::set_window_rounded_corners(hwnd);
            }
            dock_and_show_aram_window(window, always_on_top());
            cx.new(move |cx| AramDataWindow::new(api_url, proxy, champion_id, cx))
        }) {
            Ok(handle) => self.aram_window = Some(handle),
            Err(err) => log::error!("[AramData] 创建推荐窗口失败: {}", err),
        }
    }

    /// 对局信息页「海克斯出装」与首页快捷入口：按本人当前英雄打开推荐窗口
    pub(super) fn open_aram_window_for_current_game(&mut self, cx: &mut Context<Self>) {
        let champion_id = self.aram_my_champion();
        self.open_aram_window((champion_id > 0).then_some(champion_id), cx);
    }

    /// 推荐窗口已打开时静默切换到指定英雄，不主动弹出
    fn notify_aram_champion_if_open(&mut self, champion_id: i32, cx: &mut Context<Self>) {
        if let Some(handle) = self.aram_window.take() {
            if handle
                .update(cx, |view, _window, cx| view.show_champion(champion_id, cx))
                .is_ok()
            {
                self.aram_window = Some(handle);
            } else {
                log::warn!("[AramData] 推荐窗口已关闭，选人联动跳过");
            }
        }
    }

    /// 热键切换显隐（对照 YuumiX `ToggleHoldPreview`）：已显示则隐藏（保留实例，下次秒开）；
    /// 未显示或已关闭则带本人英雄呼出，置顶与否沿用图钉上的选择。
    pub(super) fn toggle_aram_window(&mut self, cx: &mut Context<Self>) {
        let champion_id = self.aram_my_champion();
        let champion_id = (champion_id > 0).then_some(champion_id);
        if let Some(handle) = self.aram_window.take() {
            let visible = handle.update(cx, |_view, window, _cx| {
                platform::native_window_handle(window).map(platform::is_window_visible)
            });
            match visible {
                Ok(Ok(true)) => {
                    let _ = handle.update(cx, |_view, window, _cx| {
                        if let Ok(hwnd) = platform::native_window_handle(window) {
                            platform::hide_window(hwnd);
                        }
                    });
                    self.aram_window = Some(handle);
                }
                Ok(_) => {
                    self.aram_window = Some(handle);
                    self.open_aram_window(champion_id, cx);
                }
                Err(_) => self.open_aram_window(champion_id, cx),
            }
            return;
        }
        self.open_aram_window(champion_id, cx);
    }

    /// 关闭并销毁海克斯推荐窗口
    pub(super) fn close_aram_window(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = self.aram_window.take() {
            let _ = handle.update(cx, |_view, window, _cx| window.remove_window());
        }
    }

    /// 首屏进详情用的英雄：对局进行中定位到本人本局英雄（此时已无选人事件可跟随），
    /// 其余阶段按自动选人配置依次检查通用与五个分路
    pub(super) fn initial_opgg_champion(&self) -> Option<i32> {
        if matches!(
            self.current_phase.as_str(),
            "GameStart" | "InProgress" | "Reconnect"
        ) {
            let in_game_champion = self.aram_my_champion();
            if in_game_champion > 0 {
                return Some(in_game_champion);
            }
        }
        let functions = &self.app_config.functions;
        if !functions.enable_auto_select_champion {
            return None;
        }
        let candidates: [&Vec<i32>; 6] = [
            &functions.auto_select_champion,
            &functions.auto_select_champion_mid,
            &functions.auto_select_champion_top,
            &functions.auto_select_champion_sup,
            &functions.auto_select_champion_jug,
            &functions.auto_select_champion_bot,
        ];
        candidates
            .iter()
            .find_map(|list| list.first().copied().filter(|id| *id > 0))
    }

    /// OP.GG 入口提示（对照 Vue A02：未连接时打开 OP.GG 的警告 Toast）
    pub(super) fn show_opgg_hint(&mut self, message: &str, cx: &mut Context<Self>) {
        self.toast(ToastKind::Warning, message.to_string(), cx);
    }

    /// LCU 不可用时的提示文案：区分「客户端未启动」与「对局期间客户端已关闭」
    pub(super) fn lcu_unavailable_hint(&self) -> &'static str {
        self.lcu_hint_or(crate::i18n::t("common.lcuNotConnected"))
    }

    /// 对局期间客户端已关闭时给出该原因，否则沿用调用方的默认文案（供带具体语境的入口复用）
    pub(super) fn lcu_hint_or(&self, default: &'static str) -> &'static str {
        if self.connection_status.is_in_game_client_closed() {
            crate::i18n::t("common.clientClosedInGame")
        } else {
            default
        }
    }

    pub(super) fn trigger_reconnect(&mut self, cx: &mut Context<Self>) {
        log::info!("[MainWindow] 用户触发修复无限加载/重新连接");
        // 未连接时只提示警告，不发起请求
        if !matches!(self.connection_status, ConnectionStatus::Connected { .. }) {
            self.toast(
                ToastKind::Warning,
                self.lcu_unavailable_hint().to_string(),
                cx,
            );
            cx.notify();
            return;
        }
        let live = self.live_service.clone();
        cx.spawn(async move |entity, cx| {
            let Some(client) = live.get_client().await else {
                let _ = entity.update(cx, |this, cx| {
                    this.toast(ToastKind::Warning, this.lcu_unavailable_hint(), cx);
                });
                return;
            };

            // 1. 现查阶段，避免使用 WS 缓存值（WS 失效时缓存恰恰是旧的）
            //    查询失败说明客户端端口已关或假死，get_client() 可能是过期实例，按未连接处理
            let phase = match client.get("/lol-gameflow/v1/gameflow-phase").await {
                Ok(serde_json::Value::String(p)) => p,
                _ => {
                    let _ = entity.update(cx, |this, cx| {
                        this.toast(ToastKind::Warning, this.lcu_unavailable_hint(), cx)
                    });
                    return;
                }
            };

            // 2. 对局进行中：只给提示，不做任何操作（该阶段 reconnect 只会返回 403）
            if phase == "InProgress" {
                let _ = entity.update(cx, |this, cx| {
                    this.toast(ToastKind::Info, crate::i18n::t("common.inGameNoFix"), cx)
                });
                return;
            }

            // 3. 重建自己的 LCU 订阅：WS 半开时循环不会自动重连，页面会一直转圈
            live.reset_ws_listeners().await;

            let phase_name = phase_label(&phase).unwrap_or(phase.as_str());
            let reset_msg = if phase_name.is_empty() {
                format!("🔄 {}", crate::i18n::t("common.lcuReset"))
            } else {
                format!("🔄 {} ({})", crate::i18n::t("common.lcuReset"), phase_name)
            };

            match phase.as_str() {
                // 4. 加载/等待重连 → 调用 reconnect API（指数退避重试最多 5 次）
                "GameStart" | "Reconnect" => {
                    let mut last_err = None;
                    for i in 0..5 {
                        match client
                            .request("POST", "/lol-gameflow/v1/reconnect", None, false)
                            .await
                        {
                            Ok(_) => {
                                log::info!("[MainWindow] 游戏重连 API 调用成功");
                                last_err = None;
                                break;
                            }
                            Err(e) => {
                                last_err = Some(e);
                                if i < 4 {
                                    tokio::time::sleep(Duration::from_millis(500 * (1 << i))).await;
                                }
                            }
                        }
                    }
                    let _ = entity.update(cx, |this, cx| match last_err {
                        None => this.toast(
                            ToastKind::Success,
                            format!("🔄 {}", crate::i18n::t("common.reconnectTriggered")),
                            cx,
                        ),
                        Some(e) => this.toast(
                            ToastKind::Error,
                            format!("{}: {}", crate::i18n::t("common.reconnectFailed"), e),
                            cx,
                        ),
                    });
                }
                // 5. 结算态 → play-again 重建大厅（仅结算流程内可用，其余阶段 LCU 返回 400）
                "WaitingForStats" | "PreEndOfGame" | "EndOfGame" => {
                    let result = client
                        .post("/lol-lobby/v2/play-again", Some(serde_json::json!({})))
                        .await;
                    let _ = entity.update(cx, |this, cx| match result {
                        Ok(_) => this.toast(ToastKind::Success, reset_msg, cx),
                        Err(e) => this.toast(
                            ToastKind::Error,
                            format!("{}: {}", crate::i18n::t("common.reconnectFailed"), e),
                            cx,
                        ),
                    });
                }
                // 6. 选人/排队等阶段 → 只重置监听，避免拆房或掉队
                _ => {
                    let _ =
                        entity.update(cx, |this, cx| this.toast(ToastKind::Info, reset_msg, cx));
                }
            }
        })
        .detach();
        cx.notify();
    }

    /// 版本更新后首次启动时默认展示一次公告；展示后记录当前版本，后续启动不再弹出。
    ///
    /// 与手动打开公告不同，这里不启动 8 秒自动关闭计时，留给用户自行阅读并关闭。
    pub(super) fn show_update_notice_once(&mut self, cx: &mut Context<Self>) {
        const SEEN_VERSION_KEY: &str = "NoticeSeenVersion";
        let current_version = env!("CARGO_PKG_VERSION");
        let seen = self
            .app_config
            .other
            .get(SEEN_VERSION_KEY)
            .and_then(|value| value.as_str());
        if seen == Some(current_version) {
            return;
        }

        self.app_config.other.insert(
            SEEN_VERSION_KEY.to_string(),
            serde_json::Value::String(current_version.to_string()),
        );
        self.notice_popup_open = true;
        self.fetch_notice(cx);
        self.persist_config_silent(cx);
    }

    /// 真实拉取 GitHub 公告数据并更新状态
    pub(super) fn fetch_notice(&mut self, cx: &mut Context<Self>) {
        self.notice_loading = true;
        self.notice_error = false;
        cx.notify();

        let proxy_cfg = yuumi_core::opgg::ProxyConfig {
            enable: self.app_config.general.enable_http_proxy,
            addr: self.app_config.general.http_proxy_addr.clone(),
        };

        const NOTICE_URL: &str = "https://raw.githubusercontent.com/ISuuuu/Yuumi/main/NOTICE.md";

        cx.spawn(async move |entity, cx| {
            let res = yuumi_core::opgg::fetch_github_text(NOTICE_URL, &proxy_cfg).await;
            let _ = entity.update(cx, |this, cx| {
                this.notice_loading = false;
                match res {
                    Ok(text) => {
                        log::info!("[Notice] 成功拉取 GitHub 公告，字符数: {}", text.len());
                        this.notice_content = Some(text);
                        this.notice_error = false;
                    }
                    Err(e) => {
                        log::warn!("[Notice] 拉取 GitHub 公告失败: {}", e);
                        this.notice_error = true;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 处理系统托盘分发动作
    pub(super) fn handle_tray_action(&mut self, action: TrayAction, cx: &mut Context<Self>) {
        match action {
            TrayAction::ShowWindow => {
                if let Some(hwnd) = platform::find_main_window_hwnd() {
                    platform::restore_and_foreground(hwnd);
                }
                cx.notify();
            }
            TrayAction::ToggleWindow => {
                if let Some(hwnd) = platform::find_main_window_hwnd() {
                    let is_visible = platform::is_window_visible(hwnd);
                    let is_minimized = platform::is_window_minimized(hwnd);
                    let is_foreground = platform::is_foreground_window(hwnd);

                    // 仅当窗口完全可见、非最小化且已是当前前台焦点时，才切换为隐藏
                    if is_visible && !is_minimized && is_foreground {
                        platform::hide_window(hwnd);
                    } else {
                        platform::restore_and_foreground(hwnd);
                    }
                }
                cx.notify();
            }
            TrayAction::Navigate(route) => {
                if let Some(hwnd) = platform::find_main_window_hwnd() {
                    platform::restore_and_foreground(hwnd);
                }
                self.switch_route(route, cx);
                cx.notify();
            }
            TrayAction::Quit => {
                self.quit_application(cx);
            }
        }
    }

    /// 显式退出应用：彻底关闭独立窗口、释放后台资源并退出
    pub(super) fn quit_application(&mut self, cx: &mut Context<Self>) {
        log::info!("[MainWindow] 用户触发显式退出，释放资源并退出应用");
        self.close_bench_overlay(cx);
        self.close_opgg_window(cx);
        self.close_aram_window(cx);
        cx.quit();
    }

    /// 将全局配置同步进磁盘、Agent 运行时与悬浮窗（带保存成功 Toast 反馈）
    pub(super) fn persist_config(&mut self, cx: &mut Context<Self>) {
        self.persist_config_impl(true, false, cx);
    }

    /// 静默同步全局配置（已有专用 Toast 反馈的场景使用，避免双重提示）
    pub(super) fn persist_config_silent(&mut self, cx: &mut Context<Self>) {
        self.persist_config_impl(false, false, cx);
    }

    /// 合并连续高频调整（如取色器拖拽）：UI 立即预览，写盘防抖后台执行
    pub(super) fn persist_config_debounced(&mut self, cx: &mut Context<Self>) {
        self.persist_config_impl(false, true, cx);
    }

    fn persist_config_impl(&mut self, show_toast: bool, debounce: bool, cx: &mut Context<Self>) {
        self.automation = self.app_config.to_automation_settings();
        self.search_view.has_upload_api_url =
            !self.app_config.general.upload_api_url.trim().is_empty();
        self.search_view.upload_enabled = self.app_config.functions.upload_enabled;
        self.cloud_tasks.apply(&self.app_config);
        services::logging::set_level(self.app_config.general.log_level);
        self.apply_theme();
        self.apply_language();
        // 海克斯数据源请求随代理配置即时生效（客户端按代理变化惰性重建）
        yuumi_core::aram_data::AramDataClient::global().set_proxy(self.opgg_proxy());

        self.live_service
            .update_auto_match_cfg(self.automation.auto_match.clone());
        self.live_service
            .update_auto_bp_cfg(self.automation.auto_bp.clone());

        let hide_tft = self.app_config.functions.hide_tft;
        if self.last_tray_hide_tft != Some(hide_tft) {
            self.last_tray_hide_tft = Some(hide_tft);
            if let Some(tray) = self.tray.as_mut() {
                let _ = tray.update_menu(hide_tft);
            }
        }

        // 悬浮窗开关变更需立即生效
        self.sync_bench_overlay(cx);
        cx.notify();

        self.config_save_gen = self.config_save_gen.wrapping_add(1);
        let save_gen = self.config_save_gen;
        let cfg_snapshot = self.app_config.clone();

        cx.spawn(async move |entity, cx| {
            if debounce {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(250))
                    .await;
                let still_latest = entity
                    .update(cx, |this, _| this.config_save_gen == save_gen)
                    .unwrap_or(false);
                if !still_latest {
                    return;
                }
            }

            let save_res = if let Some(handle) = yuumi_core::runtime::tokio_handle() {
                handle
                    .spawn_blocking(move || cfg_snapshot.save())
                    .await
                    .unwrap_or_else(|e| Err(format!("配置保存任务异常: {}", e)))
            } else {
                cfg_snapshot.save()
            };

            let _ = entity.update(cx, |this, cx| {
                if this.config_save_gen != save_gen {
                    return;
                }
                match save_res {
                    Ok(()) => {
                        if show_toast {
                            this.toast(ToastKind::Success, crate::i18n::t("settings.autoSave"), cx);
                        }
                    }
                    Err(e) => {
                        log::warn!("[Config] 全局配置持久化失败: {}", e);
                        this.toast(
                            ToastKind::Error,
                            crate::i18n::t("settings.saveFailedDetail").replace("{error}", &e),
                            cx,
                        );
                    }
                }
            });
        })
        .detach();
    }

    /// 进入对局后预缓存本局 10 人身份（对齐 Vue 版 `spawn_cache_current_game`）。
    ///
    /// 结算阶段的 LCU 载荷里玩家名常为空，这里在对局中就逐人解析真实 Riot ID 缓存起来；
    /// 等待 1.5 秒让 `gameData` 就绪（与 Vue 版一致）。
    fn cache_current_game(&mut self, cx: &mut Context<Self>) {
        let live_service = self.live_service.clone();
        let handle = yuumi_core::runtime::tokio_handle();
        cx.spawn(async move |entity, cx| {
            let Some(handle) = handle else {
                return;
            };
            let cache = handle
                .spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                    let client = live_service.get_client().await?;
                    yuumi_core::parsers::game_info::fetch_current_game_cache(&client).await
                })
                .await
                .unwrap_or(None);

            let Some(cache) = cache else {
                log::debug!("[MainWindow] 本局信息缓存失败，跳过预缓存");
                return;
            };
            log::info!(
                "[MainWindow] 已缓存本局信息: game_id={}, queue_id={}, 玩家数={}",
                cache.game_id,
                cache.queue_id,
                cache.players.len()
            );
            let _ = entity.update(cx, |this, _cx| {
                this.current_game_cache = Some(cache);
            });
        })
        .detach();
    }

    /// 对局结束（结算阶段）：消费对局中预缓存的本局玩家并写入路人集。
    ///
    /// 对齐 Vue 版：先取本人 puuid，再一次性取走缓存（`take`）。
    /// 没有缓存说明本进程没见过这局的对局阶段（例如在结算页才启动应用），直接跳过，
    /// 避免把历史对局补记成刚发生的相遇。
    ///
    /// [P2-1] SQLite 写入完全剥离到 Tokio 阻塞池，完成后异步刷新路人集列表。
    pub(super) fn try_record_encounters(&mut self, cx: &mut Context<Self>) {
        if !matches!(
            self.current_phase.as_str(),
            "PreEndOfGame" | "EndOfGame" | "WaitingForStats"
        ) {
            return;
        }

        let Some(storage) = self.saved_players_view.storage.clone() else {
            return;
        };

        // 优先使用登录账号自身 PUUID，避免查看他人生涯时写入错位
        let self_puuid = self
            .own_summoner
            .as_ref()
            .map(|sum| sum.puuid.clone())
            .or_else(|| {
                self.career_view
                    .summoner
                    .as_ref()
                    .filter(|_| !self.career_view.is_viewing_other)
                    .map(|sum| sum.puuid.clone())
            })
            .unwrap_or_default();

        if self_puuid.is_empty() {
            log::warn!("[MainWindow] 对局结束：无法获取自己的 puuid，跳过相遇记录");
            return;
        }

        // 一次性消费：取走即失效，结算阶段连发多个事件也不会重复写入
        let Some(cache) = self.current_game_cache.take() else {
            log::debug!("[MainWindow] 对局结束：无本局信息缓存，跳过相遇记录");
            return;
        };

        let game_id = cache.game_id;
        let queue_type = cache.queue_id.to_string();
        let players_to_record: Vec<yuumi_core::storage::GamePlayerRecord> = cache
            .players
            .into_iter()
            .map(|p| yuumi_core::storage::GamePlayerRecord {
                puuid: p.puuid,
                summoner_name: p.summoner_name,
                tag_line: p.tag_line,
                profile_icon_id: p.profile_icon_id,
                champion_id: p.champion_id,
            })
            .collect();

        if !players_to_record.is_empty() {
            let handle = yuumi_core::runtime::tokio_handle();
            cx.spawn(async move |entity, cx| {
                let Some(handle) = handle else {
                    return;
                };
                let res = handle
                    .spawn(async move {
                        tokio::task::spawn_blocking(move || {
                            storage.record_encounters(
                                &players_to_record,
                                &self_puuid,
                                game_id,
                                &queue_type,
                            )
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()))
                    })
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));

                let _ = entity.update(cx, |this, cx| {
                    match res {
                        Ok(rec) => {
                            log::info!(
                                "[MainWindow] 对局结束自动记录相遇玩家: 共 {} 人 (game_id={})",
                                rec,
                                game_id
                            );
                        }
                        Err(e) => {
                            log::warn!("[MainWindow] 自动记录相遇玩家失败: {}", e);
                        }
                    }
                    // 写入完成后异步刷新路人集列表（storage 就绪时生效）
                    this.reload_saved_players(cx);
                    cx.notify();
                });
            })
            .detach();
        }
    }
}

/// OP.GG 窗口默认 760 × 820 逻辑像素，贴靠主窗口所在屏幕的右上角
/// （对照 Vue `openOpggWindow` 的 `x = pos.x + width - 760 - 2, y = pos.y + 2`），
/// 工作区不足时先收敛尺寸，保证标题栏与内容可达。
///
/// 显示器优先取包含主窗中心点的那一块（双屏时跟随主窗），取不到再退回主显示器。
pub(super) fn opgg_window_bounds(cx: &App, anchor: Option<Bounds<Pixels>>) -> WindowBounds {
    let mut width = px(760.0);
    let mut height = px(820.0);
    let display = anchor
        .and_then(|bounds| {
            let center = bounds.center();
            cx.displays().into_iter().find(|display| {
                let screen = display.bounds();
                let right = screen.origin.x + screen.size.width;
                let bottom = screen.origin.y + screen.size.height;
                center.x >= screen.origin.x
                    && center.x <= right
                    && center.y >= screen.origin.y
                    && center.y <= bottom
            })
        })
        .or_else(|| cx.primary_display());
    if let Some(display) = display {
        let bounds = display.bounds();
        width = width.min((bounds.size.width - px(40.0)).max(px(600.0)));
        height = height.min((bounds.size.height - px(80.0)).max(px(520.0)));
        let origin = Point {
            x: bounds.origin.x + bounds.size.width - width - px(2.0),
            y: bounds.origin.y + px(2.0),
        };
        return WindowBounds::Windowed(Bounds {
            origin,
            size: Size { width, height },
        });
    }
    WindowBounds::Windowed(Bounds {
        origin: Point {
            x: px(120.0),
            y: px(60.0),
        },
        size: Size { width, height },
    })
}

/// 按贴靠规则摆放推荐窗口的可见区域并显示，全程不激活。
/// 矩形取自 Win32 的主窗可见区域与显示器工作区（物理像素），规则见 `aram_data::docked_rect`。
fn dock_and_show_aram_window(window: &gpui::Window, topmost: bool) {
    let Ok(hwnd) = platform::native_window_handle(window) else {
        log::warn!("[AramData] 未找到推荐窗口 HWND，跳过贴靠");
        return;
    };
    let to_rect = |rect: RECT| ScreenRect {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    };
    // 工作区查询失败时按 1080p 主屏估算
    let work = platform::main_monitor_work_area()
        .map(to_rect)
        .unwrap_or(ScreenRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        });
    let main = platform::main_window_visible_rect().map(to_rect);
    let dock = docked_rect(window.scale_factor(), work, main);
    log::info!(
        "[AramData] 推荐窗口贴靠 pos=({}, {}) size={}x{} topmost={}",
        dock.x,
        dock.y,
        dock.width,
        dock.height,
        topmost
    );
    platform::set_window_bounds(hwnd, dock.x, dock.y, dock.width, dock.height, Some(topmost));
    platform::show_window_no_activate(hwnd);
}
