//! 真实 LCU 实时连接与数据编排管理服务

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{broadcast, watch, RwLock};
use tokio::task::JoinHandle;
use tokio::time::{sleep, Duration};
use yuumi_core::agents::{
    auto_bp::{request_bench_swap, ChampSelectSession},
    auto_match::ReadyCheckData,
    config::{AutoBpConfig, AutoMatchConfig},
    lifecycle::{GamePhase, LifecycleManager},
    supervisor::AgentSupervisor,
};
use yuumi_core::gameflow::team_builder::MapSide;
use yuumi_core::lcu::{
    asset_cache::AssetCache,
    game_data::{fetch_game_data_assets, GameDataAssets},
    monitor::{
        clear_last_lcu_connection, load_last_lcu_connection, ping_lcu_alive, probe_processes,
        save_last_lcu_connection, LcuConnectionInfo,
    },
    sgp::{get_sgp_token, get_sgp_token_force_refresh, is_tencent_server, update_sgp_token_cache},
    ws::{start_ws, LcuWsEvent, LcuWsHandle},
};
use yuumi_core::parsers::game_info::{
    clear_player_data_cache, fetch_live_game_info_missing_progressive,
    fetch_live_game_info_progressive, fetch_live_game_info_quick, fetch_liveclient_snapshot,
    fetch_ranked_stats, find_incomplete_player_puuids, liveclient_map_side, liveclient_teams,
    merge_liveclient_teams, merge_missing_players_from_prev, merge_updated_players,
    ChampSelectSnapshot, GameInfoSource, GameflowSessionSnapshot, LiveGameInfo, RankedStats,
};
use yuumi_core::parsers::loot::{EssenceBalances, LootInventoryItem};
use yuumi_core::parsers::loot_actions::{
    self, LootActionItem, LootActionKind, LootActionProgress, MAX_LOOP_COUNT,
};
use yuumi_core::parsers::mastery::ChampionMasteryItem;
use yuumi_core::parsers::match_parser::{fetch_match_history_smart, MatchDisplay};
use yuumi_core::parsers::summoner::{fetch_current_summoner, SummonerInfo};
use yuumi_core::parsers::teammates::{fetch_recent_teammates, RecentTeammate};

use crate::bench_overlay::{bench_user_hidden, reset_bench_user_hidden}; // [D07-a]
use crate::services::agent_runtime::{AgentRuntime, BpAgentEvent, MatchAgentEvent};
use yuumi_core::storage::SavedPlayersStorage; // [D04-e]

/// 选人会话变化后的对局信息拉取防抖间隔
const CHAMP_SELECT_DEBOUNCE: Duration = Duration::from_millis(500);
/// 进入对局阶段后的拉取延迟（等待 gameflow session 填充 gameData）
const IN_PROGRESS_DELAY: Duration = Duration::from_millis(800);
/// 对局结束到战绩落库的等待时间
const POST_GAME_HISTORY_DELAY: Duration = Duration::from_secs(3);
/// 生涯页展示的近期对局条数（LCU 产品接口实际会多返回一场，统一裁剪）
const CAREER_MATCH_LIMIT: usize = 20;
/// 挂起态下游戏进程退出后，等待客户端回来的宽限期（对局结束后客户端会自动重启）
const CLIENT_RETURN_GRACE: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConnectionTransition {
    Keep,
    Connect,
    Disconnect,
    Reconnect,
}

/// 轮询循环单轮要执行的动作
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopAction {
    Keep,
    Connect,
    Reconnect,
    /// LCU 进程退出但对局仍在进行：保留数据挂起，而不是按「客户端退出」拆除
    Suspend,
    Disconnect,
}

/// 根据连接状态迁移、挂起标记与游戏进程情况决定本轮动作
fn resolve_tick_action(
    suspended: bool,
    transition: &ConnectionTransition,
    lcu_detected: bool,
    game_alive: bool,
    game_gone_for: Option<Duration>,
) -> LoopAction {
    if !suspended {
        return match transition {
            ConnectionTransition::Disconnect if game_alive => LoopAction::Suspend,
            ConnectionTransition::Keep => LoopAction::Keep,
            ConnectionTransition::Connect => LoopAction::Connect,
            ConnectionTransition::Reconnect => LoopAction::Reconnect,
            ConnectionTransition::Disconnect => LoopAction::Disconnect,
        };
    }

    // 挂起态下已无活跃连接：客户端回来即重建；对局结束且超过宽限期仍未回来才真正断开
    if lcu_detected {
        return LoopAction::Connect;
    }
    if !game_alive && game_gone_for.is_some_and(|gone| gone >= CLIENT_RETURN_GRACE) {
        return LoopAction::Disconnect;
    }
    LoopAction::Keep
}

/// 是否为同一条 LCU 连接：只看 `(port, token)`。
/// 前端 `LeagueClientUx.exe` 重启会换 pid，在游戏期间关闭后则丢失 UX 命令行里的 server，
/// 二者都不意味着后端 LCU 连接发生了变化。
fn same_lcu_endpoint(a: &LcuConnectionInfo, b: &LcuConnectionInfo) -> bool {
    a.port == b.port && a.token == b.token
}

fn classify_connection_transition(
    active: Option<&LcuConnectionInfo>,
    detected: Option<&LcuConnectionInfo>,
) -> ConnectionTransition {
    match (active, detected) {
        (None, None) => ConnectionTransition::Keep,
        (None, Some(_)) => ConnectionTransition::Connect,
        (Some(_), None) => ConnectionTransition::Disconnect,
        (Some(prev), Some(next)) if same_lcu_endpoint(prev, next) => ConnectionTransition::Keep,
        (Some(_), Some(_)) => ConnectionTransition::Reconnect,
    }
}

/// 已连接但探测不到凭据（前端 LeagueClientUx.exe 已在游戏期间关闭）时，
/// 是否沿用当前连接，以及新的连续探活失败计数。
/// 后端存活且探活成功即沿用；单次探活失败容忍 1 轮抖动；后端不存活或连续 2 轮失败则不再沿用。
fn keep_alive_decision(league_client_alive: bool, ping_ok: bool, miss_streak: u8) -> (bool, u8) {
    if !league_client_alive {
        return (false, 0);
    }
    if ping_ok {
        (true, 0)
    } else if miss_streak < 1 {
        (true, miss_streak + 1)
    } else {
        (false, 0)
    }
}

/// 全局连接状态
#[derive(Debug, Clone, PartialEq)]
pub enum ConnectionStatus {
    Disconnected,
    Connecting,
    Connected {
        info: LcuConnectionInfo,
        summoner: Box<Option<SummonerInfo>>,
    },
    /// 对局进行中但客户端进程已退出（客户端开启了「在游戏期间关闭客户端」）：
    /// LCU 接口不可用，但开局前拉取的数据与 SGP 令牌仍然有效，界面保持可用
    InGameClientClosed {
        summoner: Box<Option<SummonerInfo>>,
    },
}

impl ConnectionStatus {
    /// 当前登录的召唤师（已连接，或对局中客户端暂时关闭）
    pub fn summoner(&self) -> Option<&SummonerInfo> {
        match self {
            ConnectionStatus::Connected { summoner, .. }
            | ConnectionStatus::InGameClientClosed { summoner } => (**summoner).as_ref(),
            _ => None,
        }
    }

    /// 是否持有可继续展示的会话数据（已连接，或对局中客户端暂时关闭）。
    /// 需要实时 LCU 的操作仍应只认 [`ConnectionStatus::Connected`]。
    pub fn has_session(&self) -> bool {
        matches!(
            self,
            ConnectionStatus::Connected { .. } | ConnectionStatus::InGameClientClosed { .. }
        )
    }

    /// 对局进行中但客户端进程已退出（LCU 接口不可用，仅缓存数据与 SGP 查询可用）
    pub fn is_in_game_client_closed(&self) -> bool {
        matches!(self, ConnectionStatus::InGameClientClosed { .. })
    }
}

/// 实时分发的 LCU 领域事件
#[derive(Debug, Clone)]
pub enum LiveLcuEvent {
    ConnectionChanged(ConnectionStatus),
    GamePhaseChanged(GamePhase),
    ChampSelectUpdated(ChampSelectSession),
    MatchHistoryLoaded(Vec<MatchDisplay>),
    ChampionMasteryLoaded(Vec<ChampionMasteryItem>),
    /// 英雄熟练度拉取失败（对照 Vue E01，由生涯页以 Toast 呈现）
    MasteryLoadFailed(String),
    LootSummaryLoaded(EssenceBalances, Vec<LootInventoryItem>),
    /// 战利品写动作的单条进度（由 run_loot_action 逐条广播）
    LootActionProgress(LootActionProgress),
    /// 可开启战利品列表（含真实配方名、钥匙需求与钥匙持有量）
    OpenableLootLoaded(Vec<loot_actions::OpenableLoot>),
    /// 最近队友聚合完成（近期最多 20 场同队队友列表）
    RecentTeammatesLoaded(Vec<RecentTeammate>),
    /// 本人排位数据（单排 / 灵活等队列段位）
    RankedStatsLoaded(RankedStats),
    /// 10 人对局信息开始拉取（前端置加载态）
    GameInfoLoading,
    /// 10 人对局信息快照更新（退回大厅后仍保留最后一次）
    GameInfoUpdated(Arc<LiveGameInfo>),
    GameDataReady(Arc<GameDataAssets>),
    /// 前端界面进程（LeagueClientUx.exe）是否在游戏期间已关闭（true = 仅后端 LeagueClient.exe 在线）
    ClientUxStateChanged(bool),
}

/// 实时 LCU 管理服务句柄
#[derive(Clone)]
pub struct LiveLcuService {
    pub status: Arc<watch::Sender<ConnectionStatus>>,
    pub event_tx: broadcast::Sender<LiveLcuEvent>,
    cloud_events: broadcast::Sender<LcuWsEvent>,
    pub supervisor: Arc<AgentSupervisor>,
    pub lifecycle: Arc<LifecycleManager>,
    pub asset_cache: Arc<AssetCache>,
    pub auto_match_cfg: Arc<watch::Sender<AutoMatchConfig>>,
    pub auto_bp_cfg: Arc<watch::Sender<AutoBpConfig>>,
    _auto_match_rx: Arc<watch::Receiver<AutoMatchConfig>>,
    _auto_bp_rx: Arc<watch::Receiver<AutoBpConfig>>,
    pub client: Arc<tokio::sync::RwLock<Option<yuumi_core::lcu::client::LcuClient>>>,
    pub game_data_assets: Arc<tokio::sync::RwLock<Option<Arc<GameDataAssets>>>>,
    /// 本次连接是否已成功从 LCU 同步过完整的 GameDataAssets
    game_data_synced_from_lcu: Arc<std::sync::atomic::AtomicBool>,
    /// 防止多任务并发拉取 GameDataAssets
    game_data_fetch_lock: Arc<tokio::sync::Mutex<()>>,
    /// 当前连接生命周期内的 Agent 后台运行时（未连接时为 None）
    agent_runtime: Arc<tokio::sync::RwLock<Option<AgentRuntime>>>,
    /// 本人近期真实战绩（宿命对局判定与生涯页共用）
    recent_matches: Arc<RwLock<Vec<MatchDisplay>>>,
    /// 最近一次对局信息快照（退回大厅后保留）
    game_info: Arc<RwLock<Option<Arc<LiveGameInfo>>>>,
    /// 当前 gameflow 阶段
    current_phase: Arc<RwLock<String>>,
    /// 本轮选人已确认的地图阵营（仅缓存 pin-drop 结果，进入新选人时清空）
    champ_select_side: Arc<RwLock<Option<MapSide>>>,
    /// 对局信息拉取任务（防抖用）
    game_info_task: Arc<RwLock<Option<JoinHandle<()>>>>,
    /// 对局结算后的生涯战绩刷新任务（同一局只调度一次）
    career_refresh_task: Arc<RwLock<Option<JoinHandle<()>>>>,
    /// 最近一次拉取的会话指纹，避免同内容重复拉取
    last_game_info_key: Arc<RwLock<String>>,
    /// 对局信息拉取串行化
    refresh_lock: Arc<RwLock<()>>,
    /// 当前活跃的 WS 订阅句柄（供手动重置时取消旧连接）
    ws_handle: Arc<RwLock<Option<LcuWsHandle>>>,
    /// 连接代际：每次建立/断开/切换连接时自增，用于拦截旧连接的迟到异步结果
    connection_gen: Arc<std::sync::atomic::AtomicU64>,
    /// 当前连接已确认的召唤师 PUUID
    active_owner_puuid: Arc<RwLock<Option<String>>>,
    /// 对局中客户端已关闭期间保留的 LCU 连接凭据：仅供 SGP 战绩查询复用缓存令牌与
    /// 大区信息，不对 LCU 发起请求；客户端回来或真正断开时清空
    suspended_client: Arc<RwLock<Option<yuumi_core::lcu::client::LcuClient>>>,
    /// 当前活跃连接的前端界面进程（LeagueClientUx.exe）是否已关闭（仅后端 LeagueClient.exe 在线）
    client_ux_closed: Arc<std::sync::atomic::AtomicBool>,
}

impl LiveLcuService {
    pub fn new(asset_cache: Arc<AssetCache>) -> Self {
        let (status_tx, _) = watch::channel(ConnectionStatus::Disconnected);
        let (event_tx, _) = broadcast::channel(128);
        let (cloud_events, _) = broadcast::channel(64);
        let (match_tx, match_rx) = watch::channel(AutoMatchConfig::default());
        let (bp_tx, bp_rx) = watch::channel(AutoBpConfig::default());

        Self {
            status: Arc::new(status_tx),
            event_tx,
            cloud_events,
            supervisor: Arc::new(AgentSupervisor::new()),
            lifecycle: Arc::new(LifecycleManager::new()),
            asset_cache,
            auto_match_cfg: Arc::new(match_tx),
            auto_bp_cfg: Arc::new(bp_tx),
            _auto_match_rx: Arc::new(match_rx),
            _auto_bp_rx: Arc::new(bp_rx),
            client: Arc::new(tokio::sync::RwLock::new(None)),
            game_data_assets: Arc::new(tokio::sync::RwLock::new(None)),
            game_data_synced_from_lcu: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            game_data_fetch_lock: Arc::new(tokio::sync::Mutex::new(())),
            agent_runtime: Arc::new(tokio::sync::RwLock::new(None)),
            recent_matches: Arc::new(RwLock::new(Vec::new())),
            game_info: Arc::new(RwLock::new(None)),
            current_phase: Arc::new(RwLock::new("None".to_string())),
            champ_select_side: Arc::new(RwLock::new(None)),
            game_info_task: Arc::new(RwLock::new(None)),
            career_refresh_task: Arc::new(RwLock::new(None)),
            last_game_info_key: Arc::new(RwLock::new(String::new())),
            refresh_lock: Arc::new(RwLock::new(())),
            ws_handle: Arc::new(RwLock::new(None)),
            connection_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            active_owner_puuid: Arc::new(RwLock::new(None)),
            suspended_client: Arc::new(RwLock::new(None)),
            client_ux_closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// 前端界面进程（LeagueClientUx.exe）是否已关闭（仅后端 LeagueClient.exe 在线）
    pub fn is_client_ux_closed(&self) -> bool {
        self.client_ux_closed
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 更新前端 UX 关闭标记：仅在值发生变化时广播事件，避免每轮轮询冗余重绘
    fn set_client_ux_closed(&self, closed: bool) {
        let prev = self
            .client_ux_closed
            .swap(closed, std::sync::atomic::Ordering::SeqCst);
        if prev != closed {
            let _ = self
                .event_tx
                .send(LiveLcuEvent::ClientUxStateChanged(closed));
        }
    }

    /// 获取当前连接代际编号
    pub fn current_connection_gen(&self) -> u64 {
        self.connection_gen
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 获取当前活跃连接所属召唤师 PUUID
    pub async fn current_owner_puuid(&self) -> Option<String> {
        self.active_owner_puuid.read().await.clone()
    }

    /// 校验当前连接代际与召唤师归属是否仍匹配（用于拦截跨换号/跨断连的迟到异步结果）
    async fn is_account_scope_valid(&self, expected_gen: u64, expected_puuid: &str) -> bool {
        if self.current_connection_gen() != expected_gen {
            return false;
        }
        match self.active_owner_puuid.read().await.as_deref() {
            Some(current) => current == expected_puuid,
            None => false,
        }
    }

    /// 广播队列发生积压（Lagged）后，生成供 UI 收敛的最新快照事件序列
    pub async fn current_recovery_events(&self) -> Vec<LiveLcuEvent> {
        let mut events = Vec::new();
        events.push(LiveLcuEvent::ConnectionChanged(
            self.status.borrow().clone(),
        ));
        events.push(LiveLcuEvent::ClientUxStateChanged(
            self.is_client_ux_closed(),
        ));
        let phase_str = self.current_phase.read().await.clone();
        events.push(LiveLcuEvent::GamePhaseChanged(GamePhase::from(
            phase_str.as_str(),
        )));
        if let Some(assets) = self.game_data_assets.read().await.clone() {
            events.push(LiveLcuEvent::GameDataReady(assets));
        }
        if let Some(info) = self.game_info.read().await.clone() {
            events.push(LiveLcuEvent::GameInfoUpdated(info));
        }
        events
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<LiveLcuEvent> {
        self.event_tx.subscribe()
    }

    pub fn subscribe_cloud_events(&self) -> broadcast::Receiver<LcuWsEvent> {
        self.cloud_events.subscribe()
    }

    pub fn subscribe_status(&self) -> watch::Receiver<ConnectionStatus> {
        self.status.subscribe()
    }

    /// 更新 Match Agent 配置并立即同步至 channel（确保无接收端时值也能被更新）
    pub fn update_auto_match_cfg(&self, cfg: AutoMatchConfig) {
        self.auto_match_cfg.send_replace(cfg);
    }

    /// 更新 BP Agent 配置并立即同步至 channel（确保无接收端时值也能被更新）
    pub fn update_auto_bp_cfg(&self, cfg: AutoBpConfig) {
        self.auto_bp_cfg.send_replace(cfg);
    }

    /// 重置大厅创建状态并尝试建房（配置变更或用户手动触发时）
    pub async fn reset_lobby_state(&self) {
        let guard = self.agent_runtime.read().await;
        if let Some(runtime) = guard.as_ref() {
            runtime.dispatcher().dispatch_reset_lobby();
        }
    }

    /// 获取当前的 LcuClient（若已连接）
    pub async fn get_client(&self) -> Option<yuumi_core::lcu::client::LcuClient> {
        self.client.read().await.clone()
    }

    /// 对局中客户端已关闭时可用的 SGP 查询凭据（其它状态为 None）。
    /// 只应交给 `fetch_match_history_sgp` 这类不回 LCU 的远程查询，不能用于 LCU 请求；
    /// 仅挂起凭据确实能走 SGP（腾讯国服）时才返回。
    pub async fn sgp_only_client(&self) -> Option<yuumi_core::lcu::client::LcuClient> {
        let client = self.suspended_client.read().await.clone()?;
        let server = client.server.as_deref()?.to_lowercase();
        is_tencent_server(&server).then_some(client)
    }

    /// 获取当前预加载的 GameDataAssets
    pub async fn get_game_data_assets(&self) -> Option<Arc<GameDataAssets>> {
        self.game_data_assets.read().await.clone()
    }

    /// 优先用本地磁盘缓存零耗时预热内存字典，使早期界面即时可用
    async fn hydrate_game_data_from_disk(&self) {
        if self.game_data_assets.read().await.is_some() {
            return;
        }
        if let Some(assets) = yuumi_core::lcu::game_data::load_cached_assets() {
            let mut guard = self.game_data_assets.write().await;
            if guard.is_none() {
                log::info!(
                    "[LiveLcu] 已从磁盘缓存预热 GameData 字典: items={}, spells={}, champions={}",
                    assets.items.len(),
                    assets.spells.len(),
                    assets.champions.len()
                );
                super::champion_alias::store_spell_icons(&assets);
                let arc_assets = Arc::new(assets);
                *guard = Some(arc_assets.clone());
                let _ = self.event_tx.send(LiveLcuEvent::GameDataReady(arc_assets));
            }
        }
    }

    /// 从当前 LCU 同步最新完整的 GameDataAssets（由 Tokio 运行时执行与互斥锁防重入）
    pub async fn sync_game_data_from_lcu(
        &self,
        client: &yuumi_core::lcu::client::LcuClient,
    ) -> Arc<GameDataAssets> {
        if let Some(handle) = yuumi_core::runtime::tokio_handle() {
            let this = self.clone();
            let client = client.clone();
            if let Ok(res) = handle
                .spawn(async move { this.sync_game_data_from_lcu_inner(&client).await })
                .await
            {
                return res;
            }
        }
        self.sync_game_data_from_lcu_inner(client).await
    }

    async fn sync_game_data_from_lcu_inner(
        &self,
        client: &yuumi_core::lcu::client::LcuClient,
    ) -> Arc<GameDataAssets> {
        let _guard = self.game_data_fetch_lock.lock().await;
        if self
            .game_data_synced_from_lcu
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            if let Some(existing) = self.game_data_assets.read().await.clone() {
                if existing.is_complete() {
                    return existing;
                }
            }
        }

        log::info!("[LiveLcu] 正在从 LCU 预加载 GameData 资源字典...");
        let mut assets = fetch_game_data_assets(client).await;
        if let Some(existing) = self.game_data_assets.read().await.as_ref() {
            assets.merge_missing(existing);
        }

        if assets.is_complete() {
            self.game_data_synced_from_lcu
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }

        log::info!(
            "[LiveLcu] GameData 字典加载完毕: items={}, spells={}, runes={}, champions={}, augments={}",
            assets.items.len(),
            assets.spells.len(),
            assets.runes.len(),
            assets.champions.len(),
            assets.augments.len(),
        );

        super::champion_alias::store_spell_icons(&assets);
        super::champion_alias::spawn_fetch_tencent_keywords();

        let arc_assets = Arc::new(assets);
        *self.game_data_assets.write().await = Some(arc_assets.clone());
        let _ = self
            .event_tx
            .send(LiveLcuEvent::GameDataReady(arc_assets.clone()));
        arc_assets
    }

    /// 确保 GameDataAssets 可用且核心项（装备/技能/英雄）就绪
    pub async fn ensure_game_data_assets(
        &self,
        client: &yuumi_core::lcu::client::LcuClient,
    ) -> Arc<GameDataAssets> {
        if let Some(existing) = self.game_data_assets.read().await.clone() {
            if existing.is_complete() {
                return existing;
            }
        }
        self.hydrate_game_data_from_disk().await;
        if let Some(existing) = self.game_data_assets.read().await.clone() {
            if existing.is_complete() {
                return existing;
            }
        }
        self.sync_game_data_from_lcu(client).await
    }

    /// 当前 gameflow 阶段
    pub async fn get_current_phase(&self) -> String {
        self.current_phase.read().await.clone()
    }

    /// 重建 LCU WebSocket 订阅（「修复无限加载」入口）
    ///
    /// WS 循环只在连接报错/断开时重连，半开连接会静默停表；此处主动换一条新连接，
    /// 并用当前阶段重放一次事件，使界面与 Agent 立即恢复。
    pub async fn reset_ws_listeners(&self) {
        let Some(client) = self.get_client().await else {
            return;
        };
        if let Some(old) = self.ws_handle.write().await.take() {
            old.cancel();
        }

        let handle = start_ws(client.port, client.token.clone());
        let rx = handle.subscribe_events();
        let conn_gen = self.current_connection_gen();
        self.spawn_ws_consumer(rx, conn_gen, "手动重置");
        *self.ws_handle.write().await = Some(handle);
        log::info!("[LiveLcu] 已手动重置 LCU WebSocket 订阅");

        self.replay_current_gameflow_phase(&client).await;
    }

    /// 订阅 WS 广播并在发生 `RecvError::Lagged` 时恢复消费、补拉当前游戏阶段
    fn spawn_ws_consumer(
        &self,
        mut rx: broadcast::Receiver<LcuWsEvent>,
        expected_gen: u64,
        label: &'static str,
    ) {
        let this = self.clone();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(event) => {
                        if this.current_connection_gen() != expected_gen {
                            break;
                        }
                        this.handle_ws_event(event).await;
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        log::warn!(
                            "[LiveLcu] WS 事件消费滞后({label})，跳过 {skipped} 条，恢复消费并同步当前阶段"
                        );
                        if this.current_connection_gen() != expected_gen {
                            break;
                        }
                        if let Some(client) = this.get_client().await {
                            this.replay_current_gameflow_phase(&client).await;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            log::info!("[LiveLcu] WS 事件读取任务已结束（{label}）");
        });
    }

    /// 主动拉取并重放当前 gameflow 阶段（代际守卫会避免重复执行已触发过的副作用）
    async fn replay_current_gameflow_phase(&self, client: &yuumi_core::lcu::client::LcuClient) {
        let Ok(serde_json::Value::String(phase)) =
            client.get("/lol-gameflow/v1/gameflow-phase").await
        else {
            return;
        };
        self.handle_ws_event(LcuWsEvent {
            uri: "/lol-gameflow/v1/gameflow-phase".to_string(),
            event_type: "Update".to_string(),
            data: serde_json::Value::String(phase),
        })
        .await;
    }

    /// 获取本人近期真实战绩（宿命判定数据源）
    async fn get_recent_matches(&self) -> Vec<MatchDisplay> {
        self.recent_matches.read().await.clone()
    }

    /// 启动后台常驻监控与 WebSocket 分发循环
    pub fn start(&self) {
        let this = self.clone();
        tokio::spawn(async move {
            this.run_loop().await;
        });
    }

    async fn run_loop(&self) {
        let mut active_info: Option<LcuConnectionInfo> = None;
        // 对局中客户端已退出后的挂起态：游戏进程存活期间保留已拉取的数据，等客户端回来再重建
        let mut suspended = false;
        let mut game_gone_at: Option<Instant> = None;
        // 连续探活失败计数：前端已关闭但后端仍在时，容忍 1 轮探活抖动不误断
        let mut ping_miss_streak: u8 = 0;

        loop {
            // 进程枚举是同步系统调用：放到阻塞线程池执行，不占 Tokio worker；
            // 阶段先取出并释放读锁，枚举期间不持有 current_phase 的锁
            let suspendable = is_suspendable_phase(&self.current_phase.read().await);
            // 仅在可能挂起（或已挂起）时判定游戏进程：用于判定是否挂起，以及挂起期间对局是否已结束
            let check_game = suspended || suspendable;
            let probe = tokio::task::spawn_blocking(move || probe_processes(check_game)).await;
            let snapshot = match probe {
                Ok(snapshot) => snapshot,
                Err(e) => {
                    // 探测任务异常（阻塞线程 panic）：本轮不改变连接状态
                    log::warn!("[LiveLcu] LCU 进程探测任务异常，跳过本轮: {}", e);
                    sleep(Duration::from_secs(2)).await;
                    continue;
                }
            };
            let mut detected = snapshot.detected;
            let game_alive = snapshot.game_alive;

            if let Some(active) = active_info.as_mut() {
                if detected.is_none() {
                    // 情况 1：已连接，但前端 LeagueClientUx.exe 在游戏期间关闭导致探测不到凭据。
                    // 后端 LeagueClient.exe 仍存活且端口探活成功时沿用当前连接，不挂起、不断开
                    let ping_ok = snapshot.league_client_alive
                        && ping_lcu_alive(active.port, &active.token).await;
                    let (keep_alive, streak) = keep_alive_decision(
                        snapshot.league_client_alive,
                        ping_ok,
                        ping_miss_streak,
                    );
                    ping_miss_streak = streak;
                    if keep_alive {
                        detected = Some(active.clone());
                    }
                } else {
                    ping_miss_streak = 0;
                    // 同端点保持连接：合并两端探测到的 server（UX 关闭期间缺失，重启后带回）
                    if let Some(next) = detected.as_mut() {
                        if same_lcu_endpoint(active, next) {
                            if next.server.is_none() {
                                next.server = active.server.clone();
                            } else if active.server.is_none() {
                                active.server = next.server.clone();
                                if let Some(c) = self.client.write().await.as_mut() {
                                    c.server = next.server.clone();
                                }
                                spawn_save_lcu_connection(active);
                                self.spawn_sgp_token_warm();
                            }
                        }
                    }
                }
            } else if detected.is_none()
                && snapshot.league_client_alive
                && !snapshot.league_client_ux_alive
            {
                // 情况 2：未连接或挂起态，UX 已关闭但后端仍在（UX 关闭期间重启 Yuumi、
                // 或 WeGame 渠道 lockfile 为 0 字节）：用上次落盘的凭据直连恢复
                if let Ok(Some(cached)) =
                    tokio::task::spawn_blocking(load_last_lcu_connection).await
                {
                    if ping_lcu_alive(cached.port, &cached.token).await {
                        log::info!(
                            "[LiveLcu] UX 已关闭但 LeagueClient.exe 在线，使用缓存凭据恢复连接: port={}",
                            cached.port
                        );
                        detected = Some(cached);
                    } else if !suspended {
                        // 过期的落盘凭据只可能出现在「未连接」时（如端口已被换了令牌的新后端复用），清掉；
                        // 挂起态落盘的正是当前挂起凭据本身，后端假死期间保留它，恢复后才能自愈，
                        // 真正断开（宽限期满）时由 disconnect_active 统一清理
                        let _ = tokio::task::spawn_blocking(clear_last_lcu_connection).await;
                    }
                }
            }

            if !suspended || game_alive {
                game_gone_at = None;
            } else if game_gone_at.is_none() {
                game_gone_at = Some(Instant::now());
            }

            let transition =
                classify_connection_transition(active_info.as_ref(), detected.as_ref());
            match resolve_tick_action(
                suspended,
                &transition,
                detected.is_some(),
                game_alive,
                game_gone_at.as_ref().map(Instant::elapsed),
            ) {
                LoopAction::Keep => {}
                LoopAction::Suspend => {
                    log::info!(
                        "[LiveLcu] LCU 进程已退出但对局仍在进行（客户端可能在游戏期间关闭），保留已拉取的数据"
                    );
                    self.suspend_active().await;
                    active_info = None;
                    suspended = true;
                }
                LoopAction::Disconnect => {
                    log::info!("[LiveLcu] LCU 进程已退出，重置连接状态");
                    self.disconnect_active().await;
                    active_info = None;
                    suspended = false;
                }
                LoopAction::Reconnect => {
                    if let (Some(prev), Some(next)) = (active_info.as_ref(), detected.as_ref()) {
                        log::info!(
                            "[LiveLcu] 检测到 LCU 连接身份变化: pid {} -> {}, port {} -> {}，执行断开并重建",
                            prev.pid,
                            next.pid,
                            prev.port,
                            next.port
                        );
                    }
                    self.disconnect_active().await;
                    active_info = None;
                    suspended = false;
                    if let Some(info) = detected {
                        active_info = self.connect_with_info(info).await;
                    }
                }
                LoopAction::Connect => {
                    let resuming = suspended;
                    if resuming {
                        log::info!("[LiveLcu] 挂起期间客户端已回来，重建连接");
                    }
                    suspended = false;
                    if let Some(info) = detected {
                        active_info = self.connect_with_info(info).await;
                    }
                    // 挂起恢复时重建失败：挂起凭据已随「连接中」释放，保留的数据已无处可用，
                    // 按客户端退出收尾；否则客户端此时再消失会一直停在「连接中」
                    if resuming && active_info.is_none() {
                        log::warn!("[LiveLcu] 挂起恢复后重建连接失败，按客户端退出处理");
                        self.disconnect_active().await;
                    }
                }
            }

            // 同步前端界面进程（LeagueClientUx.exe）关闭状态：
            // 仅在活跃连接下且 UX 进程缺席时为 true（对应勾选「在游戏期间关闭客户端」）
            self.set_client_ux_closed(active_info.is_some() && !snapshot.league_client_ux_alive);

            sleep(Duration::from_secs(2)).await;
        }
    }

    async fn connect_with_info(&self, info: LcuConnectionInfo) -> Option<LcuConnectionInfo> {
        log::info!(
            "[LiveLcu] 检测到本地 LCU 进程: pid={}, port={}",
            info.pid,
            info.port
        );
        let _ = self.status.send(ConnectionStatus::Connecting);
        // LCU 已可用，SGP 查询回到常规流程：挂起期间保留的凭据与按旧连接缓存的令牌一并作废
        // （挂起恢复不经过 disconnect_active；客户端若在挂起期间换号且端口被复用，旧令牌会误命中）
        yuumi_core::lcu::sgp::clear_sgp_token_cache();
        *self.suspended_client.write().await = None;

        let Ok(client) = yuumi_core::lcu::client::LcuClient::new(
            info.pid,
            info.port,
            info.token.clone(),
            info.server.clone(),
        ) else {
            return None;
        };

        let conn_gen = self
            .connection_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            .wrapping_add(1);

        // 优先从本地缓存秒级水合 GameDataAssets，再在后台同步 LCU 最新字典（不阻塞 WS 与 Agent 启动）
        self.hydrate_game_data_from_disk().await;
        let this_assets = self.clone();
        let client_assets = client.clone();
        tokio::spawn(async move {
            this_assets.sync_game_data_from_lcu(&client_assets).await;
        });

        // 同步活跃 LCU 客户端至 AssetCache，以便图片优先通过活跃客户端拉取
        self.asset_cache.set_lcu_client(Some(client.clone()));
        *self.client.write().await = Some(client.clone());

        // 客户端刚重启时 HTTP 服务可能尚未就绪：轻量等待（最多 3 次、间隔 500ms），
        // 避免恢复连接时因请求失败让初始阶段退回 "None"
        for _ in 0..3 {
            if ping_lcu_alive(info.port, &info.token).await {
                break;
            }
            sleep(Duration::from_millis(500)).await;
        }

        // 获取当前召唤师
        log::info!("[LiveLcu] 正在获取当前登录召唤师信息...");
        let summoner = match fetch_current_summoner(&client).await {
            Ok(s) => {
                log::info!(
                    "[LiveLcu] 成功获取召唤师: {} (puuid: {})",
                    s.full_name(),
                    s.puuid
                );
                Some(s)
            }
            Err(e) => {
                log::warn!("[LiveLcu] 获取当前召唤师失败: {}", e);
                None
            }
        };

        // 如果在拉取召唤师期间连接已被替换，放弃本次连接初始化
        if self.current_connection_gen() != conn_gen {
            return None;
        }

        *self.active_owner_puuid.write().await = summoner.as_ref().map(|s| s.puuid.clone());

        // 连接确认可用：落盘凭据（供 UX 在游戏期间关闭后恢复连接或回填 server）并温和预热 SGP 令牌；
        // 走「登录兜底」的连接在 apply_current_summoner 首次成功时再落盘
        if summoner.is_some() {
            spawn_save_lcu_connection(&info);
            self.spawn_sgp_token_warm();
        }

        let _ = self.status.send(ConnectionStatus::Connected {
            info: info.clone(),
            summoner: Box::new(summoner.clone()),
        });
        let _ = self.event_tx.send(LiveLcuEvent::ConnectionChanged(
            ConnectionStatus::Connected {
                info: info.clone(),
                summoner: Box::new(summoner.clone()),
            },
        ));

        // 异步并发拉取召唤师战绩、英雄熟练度与战利品
        let this_career = self.clone();
        tokio::spawn(async move {
            this_career.refresh_career_data().await;
        });

        // 「先开软件后开客户端」登录兜底：连接建立时客户端可能尚未登录完成
        if summoner.is_none() {
            let this_login = self.clone();
            let login_client = client.clone();
            tokio::spawn(async move {
                loop {
                    sleep(Duration::from_secs(2)).await;
                    if this_login.current_connection_gen() != conn_gen {
                        break;
                    }
                    let alive = match this_login.client.read().await.clone() {
                        None => false,
                        Some(current) => {
                            current.pid == login_client.pid && current.port == login_client.port
                        }
                    };
                    if !alive {
                        log::info!("[LiveLcu] 客户端已断开，停止登录完成探测");
                        break;
                    }
                    let has_summoner = matches!(
                        &*this_login.status.borrow(),
                        ConnectionStatus::Connected { summoner, .. }
                            if summoner.is_some()
                    );
                    if has_summoner {
                        break;
                    }
                    if this_login.apply_current_summoner(&login_client).await {
                        log::info!("[LiveLcu] 登录完成探测成功，已获取当前召唤师");
                        break;
                    }
                }
            });
        }

        // 启动 Agent 后台 Worker（与本次连接同生命周期）
        let runtime = AgentRuntime::start(
            client.clone(),
            self.supervisor.clone(),
            self.lifecycle.clone(),
            self.auto_match_cfg.clone(),
            self.auto_bp_cfg.clone(),
        );
        let dispatcher = runtime.dispatcher();
        *self.agent_runtime.write().await = Some(runtime);

        // 获取初始游戏阶段并分发给 Agent、Lifecycle 与 UI
        let initial_phase = match client.get("/lol-gameflow/v1/gameflow-phase").await {
            Ok(serde_json::Value::String(p)) => p,
            _ => "None".to_string(),
        };
        log::info!("[LiveLcu] 获取到初始游戏阶段: {}", initial_phase);
        *self.current_phase.write().await = initial_phase.clone();
        let initial_game_phase = GamePhase::from(initial_phase.as_str());
        let _ = self.lifecycle.on_phase_changed(&initial_phase).await;
        dispatcher.dispatch_match(MatchAgentEvent::PhaseChanged(initial_phase.clone()));
        let _ = self
            .event_tx
            .send(LiveLcuEvent::GamePhaseChanged(initial_game_phase));

        // 重连时已处于对局：趁 LCU 仍在预先换取 SGP 令牌，客户端随后关闭也能撑住整局战绩查询
        if is_in_game_phase(&initial_phase) {
            self.spawn_sgp_token_preload();
        }

        // 处于选人阶段时，主动拉取一次会话以激活 BP Agent 与 UI
        if initial_phase == "ChampSelect" {
            if let Ok(val) = client.get("/lol-champ-select/v1/session").await {
                if let Ok(session) =
                    serde_json::from_value::<yuumi_core::agents::auto_bp::ChampSelectSession>(val)
                {
                    dispatcher.dispatch_bp(super::agent_runtime::BpAgentEvent::ChampSelect(
                        Box::new(session.clone()),
                    ));
                    let _ = self
                        .event_tx
                        .send(LiveLcuEvent::ChampSelectUpdated(session));
                }
            }
        } else if initial_phase == "ReadyCheck" {
            if let Ok(val) = client.get("/lol-matchmaking/v1/ready-check").await {
                if let Ok(ready) =
                    serde_json::from_value::<yuumi_core::agents::auto_match::ReadyCheckData>(val)
                {
                    dispatcher
                        .dispatch_match(super::agent_runtime::MatchAgentEvent::ReadyCheck(ready));
                }
            }
        }

        // 重连后若正处于对局，补拉当前 10 人对局信息
        self.schedule_game_info_refresh(initial_phase, Duration::ZERO)
            .await;

        // 建立 WebSocket 连接
        let ws_handle = start_ws(info.port, info.token.clone());
        let ws_rx = ws_handle.subscribe_events();
        self.spawn_ws_consumer(ws_rx, conn_gen, "主连接");

        *self.ws_handle.write().await = Some(ws_handle);
        Some(info)
    }

    /// 开局阶段预先向 LCU 换一枚 SGP accessToken。客户端若开启「在游戏期间关闭客户端」，
    /// 开局后 LCU 即退出、无法再换取令牌；提前刷新可让对局期间的 SGP 战绩查询覆盖整局。
    fn spawn_sgp_token_preload(&self) {
        let this = self.clone();
        tokio::spawn(async move {
            let Some(client) = this.client.read().await.clone() else {
                return;
            };
            let Some(server) = client.server.as_deref().map(str::to_lowercase) else {
                return;
            };
            if !is_tencent_server(&server) {
                return;
            }
            let auth = yuumi_core::lcu::client::build_auth_header(&client.token);
            match get_sgp_token_force_refresh(client.port, &auth).await {
                Ok(_) => log::debug!(
                    "[LiveLcu] 已预先换取 SGP accessToken，客户端在游戏期间关闭后仍可查询战绩"
                ),
                Err(e) => log::debug!("[LiveLcu] 预先换取 SGP accessToken 失败: {}", e),
            }
        });
    }

    /// 连接建立后温和预热一次 SGP accessToken（非强刷，命中缓存直接返回）：
    /// 客户端若在选人或刚进对局时关闭，缓存里已有可用令牌
    fn spawn_sgp_token_warm(&self) {
        let this = self.clone();
        tokio::spawn(async move {
            let Some(client) = this.client.read().await.clone() else {
                return;
            };
            let Some(server) = client.server.as_deref().map(str::to_lowercase) else {
                return;
            };
            if !is_tencent_server(&server) {
                return;
            }
            let auth = yuumi_core::lcu::client::build_auth_header(&client.token);
            match get_sgp_token(client.port, &auth).await {
                Ok(_) => log::debug!("[LiveLcu] 已预热 SGP accessToken"),
                Err(e) => log::debug!("[LiveLcu] 预热 SGP accessToken 失败: {}", e),
            }
        });
    }

    /// LCU 进程在对局进行中退出（客户端开启了「在游戏期间关闭客户端」）：
    /// 只停掉依赖 LCU 的部件，保留已拉取的数据、资源字典与 SGP 令牌，
    /// 等客户端在对局结束后回来再重建连接。
    async fn suspend_active(&self) {
        self.connection_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let summoner = match &*self.status.borrow() {
            ConnectionStatus::Connected { summoner, .. } => summoner.clone(),
            _ => Box::new(None),
        };
        // 选人结束瞬间触发挂起时 WS 已停，收不到局内阶段推送，界面会一直停在选人：就地推进到局内
        let advanced_to_in_progress = {
            let mut phase = self.current_phase.write().await;
            if *phase == "ChampSelect" {
                *phase = "InProgress".to_string();
                true
            } else {
                false
            }
        };
        if advanced_to_in_progress {
            let _ = self
                .event_tx
                .send(LiveLcuEvent::GamePhaseChanged(GamePhase::InProgress));
        }

        if let Some(ws) = self.ws_handle.write().await.take() {
            ws.cancel();
        }
        self.asset_cache.set_lcu_client(None);
        // 保留连接凭据：对局期间战绩查询只走 SGP（复用缓存令牌与大区信息），不回 LCU
        let client = self.client.write().await.take();
        *self.suspended_client.write().await = client;
        self.supervisor.cancel_all().await;

        // 取消依赖 LCU 的在途拉取任务
        if let Some(task) = self.game_info_task.write().await.take() {
            task.abort();
        }
        if let Some(task) = self.career_refresh_task.write().await.take() {
            task.abort();
        }

        // 关闭 Agent Worker：先取出（释放锁）再带超时等待，避免跨 await 持锁
        let runtime = { self.agent_runtime.write().await.take() };
        if let Some(runtime) = runtime {
            runtime.shutdown().await;
        }

        let _ = self.lifecycle.on_phase_changed("None").await;
        self.set_client_ux_closed(false);
        let status = ConnectionStatus::InGameClientClosed { summoner };
        let _ = self.status.send(status.clone());
        let _ = self.event_tx.send(LiveLcuEvent::ConnectionChanged(status));
    }

    async fn disconnect_active(&self) {
        self.connection_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *self.active_owner_puuid.write().await = None;

        if let Some(ws) = self.ws_handle.write().await.take() {
            ws.cancel();
        }
        yuumi_core::lcu::sgp::clear_sgp_token_cache();
        // 真正断开：落盘的连接凭据随之失效（挂起不清理，供客户端回来时恢复）
        spawn_clear_saved_lcu_connection();
        *self.suspended_client.write().await = None;
        self.asset_cache.set_lcu_client(None);
        *self.client.write().await = None;
        self.game_data_synced_from_lcu
            .store(false, std::sync::atomic::Ordering::SeqCst);
        *self.game_data_assets.write().await = None;
        self.supervisor.cancel_all().await;

        // 取消对局信息拉取与生涯刷新任务并重置去重指纹
        if let Some(task) = self.game_info_task.write().await.take() {
            task.abort();
        }
        if let Some(task) = self.career_refresh_task.write().await.take() {
            task.abort();
        }
        *self.last_game_info_key.write().await = String::new();
        *self.recent_matches.write().await = Vec::new();
        *self.current_phase.write().await = "None".to_string();
        *self.champ_select_side.write().await = None;

        // 关闭 Agent Worker：先取出（释放锁）再带超时等待，避免跨 await 持锁
        let runtime = { self.agent_runtime.write().await.take() };
        if let Some(runtime) = runtime {
            runtime.shutdown().await;
        }

        let _ = self.lifecycle.on_phase_changed("None").await;
        self.set_client_ux_closed(false);
        let _ = self.status.send(ConnectionStatus::Disconnected);
        let _ = self.event_tx.send(LiveLcuEvent::ConnectionChanged(
            ConnectionStatus::Disconnected,
        ));
    }

    /// 将 WS 事件分发给后台 Agent Worker，并向 UI 广播领域事件
    async fn handle_ws_event(&self, event: LcuWsEvent) {
        if self.cloud_events.receiver_count() > 0 && yuumi_core::signalr::forwards_event(&event.uri)
        {
            let _ = self.cloud_events.send(event.clone());
        }
        let dispatcher = {
            let guard = self.agent_runtime.read().await;
            guard.as_ref().map(|runtime| runtime.dispatcher())
        };

        match event.uri.as_str() {
            "/lol-gameflow/v1/gameflow-phase" => {
                let Some(phase_str) = event.data.as_str().map(|s| s.to_string()) else {
                    return;
                };
                if let Some(d) = &dispatcher {
                    d.dispatch_match(MatchAgentEvent::PhaseChanged(phase_str.clone()));
                }
                // [D07-a] 进入新一轮选人：清除「本会话用户已隐藏」标志，允许下轮自动弹出
                let previous_phase = self.get_current_phase().await;
                if phase_str.as_str() == "ChampSelect" && previous_phase != "ChampSelect" {
                    reset_bench_user_hidden();
                    // 新一轮对局：清空玩家数据缓存与落盘快照，避免复用上一局拉到的战绩与段位
                    clear_player_data_cache();
                    LiveGameInfo::clear_cache();
                    // 阵营缓存按选人轮次隔离，避免新对局沿用上一局的蓝/红方判定
                    *self.champ_select_side.write().await = None;
                }
                let phase = GamePhase::from(phase_str.as_str());
                *self.current_phase.write().await = phase_str.clone();
                let _ = self
                    .event_tx
                    .send(LiveLcuEvent::GamePhaseChanged(phase.clone()));

                match phase {
                    GamePhase::ChampSelect => {
                        // 进入选人阶段时主动拉取一次最新会话作为保底，避免极速/自定义房间首帧事件缺失导致 Auto BP 漏触发
                        let this = self.clone();
                        tokio::spawn(async move {
                            sleep(Duration::from_millis(150)).await;
                            if this.get_current_phase().await == "ChampSelect" {
                                if let Some(client) = this.get_client().await {
                                    if let Ok(val) =
                                        client.get("/lol-champ-select/v1/session").await
                                    {
                                        if let Ok(session) =
                                            serde_json::from_value::<ChampSelectSession>(val)
                                        {
                                            let guard = this.agent_runtime.read().await;
                                            if let Some(runtime) = guard.as_ref() {
                                                runtime.dispatcher().dispatch_bp(
                                                    BpAgentEvent::ChampSelect(Box::new(
                                                        session.clone(),
                                                    )),
                                                );
                                            }
                                            let ui_session = if bench_user_hidden() {
                                                let mut hidden = session.clone();
                                                hidden.queue_id = 0;
                                                hidden.is_custom_game = false;
                                                hidden.bench_enabled = false;
                                                hidden
                                            } else {
                                                session
                                            };
                                            let _ = this
                                                .event_tx
                                                .send(LiveLcuEvent::ChampSelectUpdated(ui_session));
                                        }
                                    }
                                }
                            }
                        });
                        self.schedule_game_info_refresh(phase_str, CHAMP_SELECT_DEBOUNCE)
                            .await;
                    }
                    GamePhase::GameStart | GamePhase::InProgress | GamePhase::Reconnect => {
                        // 客户端可能随后在游戏期间关闭：趁 LCU 仍在预先换取 SGP 令牌。
                        // 局内阶段会接连重复推送（GameStart → InProgress），只在进入局内时换取一次
                        if !is_in_game_phase(&previous_phase) {
                            self.spawn_sgp_token_preload();
                        }
                        self.schedule_game_info_refresh(phase_str, IN_PROGRESS_DELAY)
                            .await;
                    }
                    GamePhase::PreEndOfGame | GamePhase::WaitingForStats | GamePhase::EndOfGame => {
                        // 若对局进行期间未及时拿到带 gameId 的 10 人快照，结算阶段兜底补拉一次以便记录路人集
                        let missing_game_id = self
                            .game_info
                            .read()
                            .await
                            .as_ref()
                            .and_then(|g| g.game_id)
                            .unwrap_or(0)
                            == 0;
                        if missing_game_id {
                            self.schedule_game_info_refresh(phase_str, Duration::ZERO)
                                .await;
                        }
                        // 对局结束：延迟刷新生涯战绩，10 人快照保留。
                        // 同一局会依次推送 WaitingForStats → PreEndOfGame → EndOfGame，
                        // 只在首次进入结算阶段时刷新一次；EndOfGame 时若本局战绩尚未落库再补刷一次。
                        let entering_post_game = !is_post_game_phase(&previous_phase);
                        if entering_post_game
                            || (phase == GamePhase::EndOfGame
                                && self.finished_match_missing_from_recent().await)
                        {
                            self.schedule_post_game_career_refresh(POST_GAME_HISTORY_DELAY)
                                .await;
                        }
                    }
                    _ => {}
                }
            }
            "/lol-matchmaking/v1/ready-check" => {
                if let Ok(ready) = serde_json::from_value::<ReadyCheckData>(event.data) {
                    if let Some(d) = &dispatcher {
                        d.dispatch_match(MatchAgentEvent::ReadyCheck(ready));
                    }
                }
            }
            "/lol-champ-select/v1/session" => {
                if let Ok(session) = serde_json::from_value::<ChampSelectSession>(event.data) {
                    if let Some(d) = &dispatcher {
                        d.dispatch_bp(BpAgentEvent::ChampSelect(Box::new(session.clone())));
                    }

                    // [D04-e] tag_reminder 开启时，从路人集存储只读构造 puuid→标签 映射并
                    // 投递给 auto_match Worker；同局去重由 handle_tag_reminders 按 match_epoch 完成。
                    let tag_reminder_enabled = self.auto_match_cfg.borrow().tag_reminder;
                    if tag_reminder_enabled {
                        let self_puuid = current_self_puuid(&self.status);
                        let tagged = load_tagged_players_map(&self_puuid);
                        if !tagged.is_empty() {
                            if let Some(d) = &dispatcher {
                                d.dispatch_match(MatchAgentEvent::TagReminders(tagged));
                            }
                        }
                    }

                    // [D07-a] 用户本会话已隐藏板凳席：广播「非板凳席」会话，使主窗清空
                    // bench_session，sync_bench_overlay 判定 should_show=false，重复选人事件
                    // 与 persist_config 都不会再自动重开悬浮窗。
                    let ui_session = if bench_user_hidden() {
                        let mut hidden = session.clone();
                        hidden.queue_id = 0;
                        hidden.is_custom_game = false;
                        hidden.bench_enabled = false;
                        hidden
                    } else {
                        session.clone()
                    };
                    let _ = self
                        .event_tx
                        .send(LiveLcuEvent::ChampSelectUpdated(ui_session));
                }
                // 选人内容变化（锁英雄 / 换位）时刷新对局信息看板
                if self.get_current_phase().await == "ChampSelect" {
                    self.schedule_game_info_refresh(
                        "ChampSelect".to_string(),
                        CHAMP_SELECT_DEBOUNCE,
                    )
                    .await;
                }
            }
            "/lol-gameflow/v1/session" => {
                let phase = self.get_current_phase().await;
                if matches!(phase.as_str(), "GameStart" | "InProgress" | "Reconnect") {
                    self.schedule_game_info_refresh(phase, IN_PROGRESS_DELAY)
                        .await;
                }
            }
            // 结算荣誉投票：交给 auto_match 决定是否自动点赞
            "/lol-honor-v2/v1/ballot" => {
                if let Some(d) = &dispatcher {
                    if let Ok(ballot) = serde_json::from_value::<
                        yuumi_core::agents::auto_match::HonorBallot,
                    >(event.data)
                    {
                        d.dispatch_match(MatchAgentEvent::HonorBallot(Box::new(ballot)));
                    }
                }
            }
            // 收到的组队邀请：交给 auto_match 决定是否自动接受
            "/lol-lobby/v2/received-invitations" => {
                if let Some(d) = &dispatcher {
                    if let Ok(invitations) = serde_json::from_value::<
                        Vec<yuumi_core::agents::auto_match::ReceivedInvitation>,
                    >(event.data)
                    {
                        d.dispatch_match(MatchAgentEvent::ReceivedInvitations(invitations));
                    }
                }
            }
            // 当前登录召唤师信息就绪或切换账号：同步状态并触发生涯战绩刷新
            "/lol-summoner/v1/current-summoner" => {
                let this = self.clone();
                tokio::spawn(async move {
                    if let Some(client) = this.get_client().await {
                        this.apply_current_summoner(&client).await;
                    }
                });
            }
            // SGP accessToken 推送：实时刷新令牌缓存，客户端在游戏期间关闭后仅 SGP 查询仍可用
            "/entitlements/v1/token" => {
                if let Some(token) = event.data.get("accessToken").and_then(|v| v.as_str()) {
                    if let Some(client) = self.get_client().await {
                        update_sgp_token_cache(client.port, token.to_string());
                        log::debug!("[LiveLcu] 已通过 WS 更新 SGP accessToken 缓存");
                    }
                }
            }
            _ => {}
        }
    }

    /// 拉取并应用当前登录召唤师：成功时更新连接状态、广播事件并按需刷新生涯数据。
    ///
    /// 供 WS 推送（`/lol-summoner/v1/current-summoner`）与登录完成轮询兜底共用。
    /// 返回 true 表示本次成功取到召唤师资料；同一账号重复推送不会重刷生涯数据。
    pub async fn apply_current_summoner(
        &self,
        client: &yuumi_core::lcu::client::LcuClient,
    ) -> bool {
        let Ok(s) = fetch_current_summoner(client).await else {
            return false;
        };
        log::info!(
            "[LiveLcu] 收到当前召唤师更新: {} (puuid: {})",
            s.full_name(),
            s.puuid
        );
        let current_status = self.status.borrow().clone();
        // 同一账号重复推送（例如对局结束后客户端再推一次）无需重刷全部生涯数据
        let same_summoner = matches!(
            &current_status,
            ConnectionStatus::Connected { summoner, .. }
                if matches!(&**summoner, Some(prev) if prev.puuid == s.puuid)
        );
        if let ConnectionStatus::Connected {
            info,
            summoner: prev,
            ..
        } = current_status
        {
            *self.active_owner_puuid.write().await = Some(s.puuid.clone());
            // 「登录兜底」首次拿到召唤师：连接此时才确认可用，落盘凭据并温和预热 SGP 令牌
            if prev.is_none() {
                spawn_save_lcu_connection(&info);
                self.spawn_sgp_token_warm();
            }
            let new_status = ConnectionStatus::Connected {
                info,
                summoner: Box::new(Some(s)),
            };
            let _ = self.status.send(new_status.clone());
            let _ = self
                .event_tx
                .send(LiveLcuEvent::ConnectionChanged(new_status));
        }
        if !self
            .game_data_synced_from_lcu
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            self.sync_game_data_from_lcu(client).await;
        }
        if !same_summoner {
            self.refresh_career_data().await;
        }
        true
    }

    /// 刷新当前登录召唤师的生涯数据（默认最近 20 场战绩）
    pub async fn refresh_career_data(&self) {
        self.refresh_career_data_with_limit(CAREER_MATCH_LIMIT)
            .await;
    }

    /// 刷新当前登录召唤师的生涯数据，指定拉取的战绩场数上限（1..=100）
    pub async fn refresh_career_data_with_limit(&self, limit: usize) {
        let expected_gen = self.current_connection_gen();
        let client_opt = self.client.read().await.clone();
        let Some(client) = client_opt else {
            log::warn!("[LiveLcu] 无法刷新生涯数据: LCU client 未连接");
            return;
        };

        // 1. 获取当前召唤师
        let summoner = match fetch_current_summoner(&client).await {
            Ok(s) => s,
            Err(e) => {
                log::error!("[LiveLcu] 刷新生涯数据失败，无法获取召唤师: {}", e);
                return;
            }
        };
        if self.current_connection_gen() != expected_gen {
            log::info!("[LiveLcu] 连接代际已变化，放弃过期生涯刷新");
            return;
        }
        *self.active_owner_puuid.write().await = Some(summoner.puuid.clone());

        // 2. 获取 GameDataAssets（若未就绪或残缺则优先拉取/等待完整字典）
        let assets = self.ensure_game_data_assets(&client).await;
        if !self
            .is_account_scope_valid(expected_gen, &summoner.puuid)
            .await
        {
            return;
        }

        log::info!(
            "[LiveLcu] 开始并发拉取召唤师 [{}] 的生涯对局历史 (限 {} 场)、熟练度与战利品...",
            summoner.full_name(),
            limit
        );

        let fetch_limit = limit.clamp(1, 100);
        let end_idx = (fetch_limit as u32).saturating_sub(1);

        // 并发拉取战绩 (endIndex 为闭区间故取 fetch_limit - 1)
        let c_matches = client.clone();
        let puuid_clone = summoner.puuid.clone();
        let assets_clone = assets.clone();
        let this_matches = self.clone();
        let matches_task = tokio::spawn(async move {
            match fetch_match_history_smart(
                &c_matches,
                &puuid_clone,
                0,
                end_idx,
                &assets_clone,
                false,
            )
            .await
            {
                Ok(mut matches) => {
                    if !this_matches
                        .is_account_scope_valid(expected_gen, &puuid_clone)
                        .await
                    {
                        return;
                    }
                    matches.truncate(fetch_limit);
                    log::info!("[LiveLcu] 成功拉取当前召唤师战绩: count={}", matches.len());
                    // 同步缓存本人近期战绩，供宿命对局判定复用
                    *this_matches.recent_matches.write().await = matches.clone();

                    let game_ids: Vec<u64> = matches.iter().map(|m| m.game_id).collect();
                    let _ = this_matches
                        .event_tx
                        .send(LiveLcuEvent::MatchHistoryLoaded(matches));

                    // 异步聚合近 20 场同队队友数据
                    let c_tm = c_matches.clone();
                    let puuid_tm = puuid_clone.clone();
                    let this_tm = this_matches.clone();
                    tokio::spawn(async move {
                        let tagged_map = std::collections::HashMap::new();
                        match fetch_recent_teammates(&c_tm, &game_ids, &puuid_tm, &tagged_map).await
                        {
                            Ok(teammates) => {
                                if !this_tm
                                    .is_account_scope_valid(expected_gen, &puuid_tm)
                                    .await
                                {
                                    return;
                                }
                                log::info!("[LiveLcu] 成功聚合最近队友: count={}", teammates.len());
                                let _ = this_tm
                                    .event_tx
                                    .send(LiveLcuEvent::RecentTeammatesLoaded(teammates));
                            }
                            Err(e) => {
                                log::warn!("[LiveLcu] 聚合最近队友失败: {}", e);
                            }
                        }
                    });
                }
                Err(e) => {
                    log::error!("[LiveLcu] 拉取当前召唤师战绩失败: {}", e);
                }
            }
        });

        // 并发拉取英雄熟练度
        let c_mastery = client.clone();
        let this_mastery = self.clone();
        let puuid_mastery = summoner.puuid.clone();
        let mastery_task = tokio::spawn(async move {
            match yuumi_core::parsers::mastery::fetch_champion_mastery_list(&c_mastery).await {
                Ok(masteries) => {
                    if !this_mastery
                        .is_account_scope_valid(expected_gen, &puuid_mastery)
                        .await
                    {
                        return;
                    }
                    log::info!("[LiveLcu] 成功拉取英雄熟练度: count={}", masteries.len());
                    let _ = this_mastery
                        .event_tx
                        .send(LiveLcuEvent::ChampionMasteryLoaded(masteries));
                }
                Err(e) => {
                    if !this_mastery
                        .is_account_scope_valid(expected_gen, &puuid_mastery)
                        .await
                    {
                        return;
                    }
                    log::warn!("[LiveLcu] 拉取英雄熟练度失败: {}", e);
                    let _ = this_mastery
                        .event_tx
                        .send(LiveLcuEvent::MasteryLoadFailed(e));
                }
            }
        });

        // 并发拉取战利品与精粹
        let c_loot = client.clone();
        let this_loot = self.clone();
        let puuid_loot = summoner.puuid.clone();
        let loot_task = tokio::spawn(async move {
            match yuumi_core::parsers::loot::fetch_loot_summary(&c_loot).await {
                Ok((balances, items)) => {
                    if !this_loot
                        .is_account_scope_valid(expected_gen, &puuid_loot)
                        .await
                    {
                        return;
                    }
                    log::info!(
                        "[LiveLcu] 成功拉取战利品: 蓝精粹={}, 橙精粹={}, 神话精粹={}, 物品数={}",
                        balances.blue_essence,
                        balances.orange_essence,
                        balances.mythic_essence,
                        items.len()
                    );
                    let _ = this_loot
                        .event_tx
                        .send(LiveLcuEvent::LootSummaryLoaded(balances, items));
                }
                Err(e) => {
                    log::warn!("[LiveLcu] 拉取战利品库存失败: {}", e);
                }
            }
        });

        // 并发拉取排位数据（单排 / 灵活）
        let c_ranked = client.clone();
        let puuid_ranked = summoner.puuid.clone();
        let this_ranked = self.clone();
        let ranked_task = tokio::spawn(async move {
            match fetch_ranked_stats(&c_ranked, &puuid_ranked).await {
                Ok(stats) => {
                    if !this_ranked
                        .is_account_scope_valid(expected_gen, &puuid_ranked)
                        .await
                    {
                        return;
                    }
                    log::info!(
                        "[LiveLcu] 成功拉取排位数据: 队列数={}",
                        stats.queue_map.len()
                    );
                    let _ = this_ranked
                        .event_tx
                        .send(LiveLcuEvent::RankedStatsLoaded(stats));
                }
                Err(e) => {
                    log::warn!("[LiveLcu] 拉取排位数据失败: {}", e);
                }
            }
        });

        // 并发拉取可开启战利品（需要逐个查询配方，独立于库存拉取）
        let c_openable = client.clone();
        let this_openable = self.clone();
        let puuid_openable = summoner.puuid.clone();
        let openable_task = tokio::spawn(async move {
            match loot_actions::fetch_openable_loots(&c_openable).await {
                Ok(openables) => {
                    if !this_openable
                        .is_account_scope_valid(expected_gen, &puuid_openable)
                        .await
                    {
                        return;
                    }
                    log::info!("[LiveLcu] 成功拉取可开启战利品: count={}", openables.len());
                    let _ = this_openable
                        .event_tx
                        .send(LiveLcuEvent::OpenableLootLoaded(openables));
                }
                Err(e) => {
                    log::warn!("[LiveLcu] 拉取可开启战利品失败: {}", e);
                }
            }
        });

        let _ = tokio::join!(
            matches_task,
            mastery_task,
            loot_task,
            ranked_task,
            openable_task
        );

        log::info!("[LiveLcu] 召唤师生涯数据全部拉取完毕并派发完成");
    }

    /// 战利品写动作统一入口（供 GPUI 在用户主动点击时调用）。
    ///
    /// 这里只提供入口：启动流程与任何自动流程都不会调用本方法，也不会在内部
    /// 常驻后台任务。每完成一条动作就通过 `LiveLcuEvent::LootActionProgress`
    /// 即时上报（对照 Vue 的 `loot-*-progress` 事件），同时聚合返回。
    pub async fn run_loot_action(
        &self,
        kind: LootActionKind,
        items: Vec<LootActionItem>,
    ) -> Result<Vec<LootActionProgress>, String> {
        let client = self
            .get_client()
            .await
            .ok_or_else(|| "英雄联盟客户端未连接".to_string())?;

        let tx = self.event_tx.clone();
        let mut sink = move |p: &LootActionProgress| {
            let _ = tx.send(LiveLcuEvent::LootActionProgress(p.clone()));
        };

        let progress = match kind {
            LootActionKind::Open => {
                let first = items
                    .first()
                    .ok_or_else(|| "开启动作缺少条目".to_string())?;
                loot_actions::batch_open_loots(
                    &client,
                    &first.recipe_name,
                    &first.ingredients,
                    first.count,
                    Some(&mut sink),
                )
                .await?
            }
            LootActionKind::SmartOpenAll => {
                let batches: Vec<loot_actions::OpenBatchItem> = items
                    .iter()
                    .map(|i| loot_actions::OpenBatchItem {
                        loot_id: i.loot_id.clone(),
                        name: i.name.clone(),
                        count: i.count,
                        recipe_name: i.recipe_name.clone(),
                        ingredients: i.ingredients.clone(),
                    })
                    .collect();
                loot_actions::smart_open_all_loots(&client, &batches, Some(&mut sink)).await?
            }
            LootActionKind::Disenchant => {
                let jobs = to_disenchant_items(&items);
                loot_actions::disenchant_loot(&client, &jobs, Some(&mut sink)).await?
            }
            LootActionKind::Reroll => {
                // 对照 Vue：每个条目按 count 展开为 loot_id，3 个一组重铸
                let mut ids = Vec::new();
                for item in &items {
                    let n = item.count.clamp(0, MAX_LOOP_COUNT);
                    for _ in 0..n {
                        ids.push(item.loot_id.clone());
                    }
                }
                loot_actions::reroll_loot(&client, &ids, Some(&mut sink)).await?
            }
            LootActionKind::Upgrade => {
                let jobs = to_disenchant_items(&items);
                loot_actions::upgrade_loot(&client, &jobs, Some(&mut sink)).await?
            }
        };

        Ok(progress)
    }

    /// 获取当前玩家在选人会话中可用的英雄 ID 列表（拥有 + 周免），未激活选人时 LCU 返回 404
    pub async fn fetch_pickable_champion_ids(&self) -> Result<Vec<i32>, String> {
        let client = self
            .get_client()
            .await
            .ok_or_else(|| "英雄联盟客户端未连接".to_string())?;
        let value = client
            .get("/lol-champ-select/v1/pickable-champion-ids")
            .await?;
        Ok(value
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_i64().map(|n| n as i32))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// 一键换取大乱斗板凳席英雄
    pub async fn swap_bench_champion(&self, champion_id: i32) -> Result<(), String> {
        let client = self
            .get_client()
            .await
            .ok_or_else(|| "英雄联盟客户端未连接".to_string())?;
        request_bench_swap(&client, champion_id).await
    }

    /// 防抖调度对局结束后的生涯战绩刷新：若上一次结算刷新仍在进行则忽略重复请求
    async fn schedule_post_game_career_refresh(&self, delay: Duration) {
        let mut slot = self.career_refresh_task.write().await;
        if slot.as_ref().is_some_and(|handle| !handle.is_finished()) {
            return;
        }
        let this = self.clone();
        *slot = Some(tokio::spawn(async move {
            if !delay.is_zero() {
                sleep(delay).await;
            }
            this.refresh_career_data().await;
        }));
    }

    /// 结算阶段判断本局是否尚未出现在最近战绩中（用于决定是否需要补刷一次）
    async fn finished_match_missing_from_recent(&self) -> bool {
        let game_id = self
            .game_info
            .read()
            .await
            .as_ref()
            .and_then(|g| g.game_id)
            .unwrap_or(0);
        if game_id == 0 {
            return false;
        }
        !self
            .recent_matches
            .read()
            .await
            .iter()
            .any(|m| m.game_id == game_id)
    }

    /// 防抖调度对局信息刷新：取消上一次未完成的任务，延迟后重新拉取
    async fn schedule_game_info_refresh(&self, phase: String, delay: Duration) {
        let mut slot = self.game_info_task.write().await;
        if let Some(handle) = slot.take() {
            handle.abort();
        }
        let this = self.clone();
        *slot = Some(tokio::spawn(async move {
            if !delay.is_zero() {
                sleep(delay).await;
            }
            this.refresh_game_info(&phase).await;
        }));
    }

    /// 读取当前阶段的 10 人会话并并发拉取段位 / 近期 KDA / 宿命对局
    async fn refresh_game_info(&self, phase: &str) {
        let _guard = self.refresh_lock.write().await;

        let Some(client) = self.get_client().await else {
            log::debug!("[LiveLcu] LCU 未连接，跳过对局信息拉取");
            return;
        };

        // 局内事件排队的拉取可能到对局结束后才执行（如结算瞬间的 Reconnect 刷新），
        // 阶段已切换时直接放弃，避免把过期快照重新刷回对局信息页
        if self.is_stale_game_info_fetch(phase).await {
            log::debug!(
                "[LiveLcu] 跳过已过期阶段的对局信息拉取: requested={}",
                phase
            );
            return;
        }

        let mut source = match phase {
            "ChampSelect" => {
                // 同一轮选人的阵营不会变：仅沿用本轮缓存，避免跨局复用上一局或选人结束时残留的阵营
                let known_side = *self.champ_select_side.read().await;
                let pin_side = match known_side {
                    Some(side) => Some(side),
                    None => {
                        let side = fetch_pin_drop_side(&client).await;
                        let side = if side.is_some() {
                            side
                        } else {
                            sleep(Duration::from_millis(400)).await;
                            fetch_pin_drop_side(&client).await
                        };
                        if let Some(side) = side {
                            *self.champ_select_side.write().await = Some(side);
                        }
                        side
                    }
                };
                match client.get("/lol-champ-select/v1/session").await {
                    Ok(value) => match serde_json::from_value::<ChampSelectSnapshot>(value) {
                        Ok(snapshot) => GameInfoSource::from_champ_select(&snapshot, pin_side),
                        Err(e) => {
                            log::warn!("[LiveLcu] 解析选人会话失败: {}", e);
                            None
                        }
                    },
                    Err(e) => {
                        log::debug!("[LiveLcu] 读取选人会话失败: {}", e);
                        None
                    }
                }
            }
            "GameStart" | "InProgress" | "Reconnect" => {
                // 对局刚开始时，LCU gameflow session 可能双边或单边尚为空；
                // 非自定义/非人机对局做短间隔重试（双边空最多 5 次，单边空最多 3 次）
                let mut session_val = None;
                let mut retries = 0u8;
                loop {
                    let max_retries = match client.get("/lol-gameflow/v1/session").await {
                        Ok(value) => {
                            let t1_len = value
                                .pointer("/gameData/teamOne")
                                .and_then(|v| v.as_array())
                                .map(|a| a.len())
                                .unwrap_or(0);
                            let t2_len = value
                                .pointer("/gameData/teamTwo")
                                .and_then(|v| v.as_array())
                                .map(|a| a.len())
                                .unwrap_or(0);
                            let is_custom = value
                                .pointer("/gameData/queue/isCustom")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            let queue_id = value
                                .pointer("/gameData/queue/id")
                                .and_then(|v| v.as_i64())
                                .unwrap_or(0);
                            let is_bot_queue = (800..=899).contains(&queue_id);
                            session_val = Some(value);
                            if is_custom || is_bot_queue || (t1_len > 0 && t2_len > 0) {
                                break;
                            }
                            let limit = if t1_len == 0 && t2_len == 0 { 5 } else { 3 };
                            log::debug!(
                                "[LiveLcu] 对局会话队伍尚不完整 (t1={}, t2={})，已重试 {}/{} 次",
                                t1_len,
                                t2_len,
                                retries,
                                limit
                            );
                            limit
                        }
                        Err(e) => {
                            let limit = 5;
                            log::debug!(
                                "[LiveLcu] 读取对局会话失败 (已重试 {}/{} 次): {}",
                                retries,
                                limit,
                                e
                            );
                            limit
                        }
                    };
                    if retries >= max_retries {
                        break;
                    }
                    retries += 1;
                    sleep(Duration::from_millis(350)).await;
                    if self.is_stale_game_info_fetch(phase).await {
                        log::debug!(
                            "[LiveLcu] 队伍重试期间阶段已离开局内，放弃拉取: requested={}",
                            phase
                        );
                        return;
                    }
                }

                match session_val {
                    Some(value) => match serde_json::from_value::<GameflowSessionSnapshot>(value) {
                        Ok(snapshot) => GameInfoSource::from_gameflow(phase, &snapshot),
                        Err(e) => {
                            log::warn!("[LiveLcu] 解析对局会话失败: {}", e);
                            None
                        }
                    },
                    None => None,
                }
            }
            _ => match client.get("/lol-gameflow/v1/session").await {
                Ok(value) => serde_json::from_value::<GameflowSessionSnapshot>(value)
                    .ok()
                    .and_then(|snapshot| GameInfoSource::from_gameflow(phase, &snapshot)),
                Err(e) => {
                    log::debug!("[LiveLcu] 读取对局会话失败: {}", e);
                    None
                }
            },
        };

        let Some(ref mut src) = source else {
            log::debug!("[LiveLcu] 当前阶段（{}）暂无可用对局会话", phase);
            return;
        };

        let assets = self
            .get_game_data_assets()
            .await
            .unwrap_or_else(|| Arc::new(GameDataAssets::default()));
        // 连接期已持有召唤师信息，直接复用；仅在状态缺失时才请求 LCU
        let cached_summoner = self.status.borrow().summoner().cloned();
        let summoner = match cached_summoner {
            Some(summoner) => Some(summoner),
            None => fetch_current_summoner(&client).await.ok(),
        };
        let Some(summoner) = summoner else {
            log::debug!("[LiveLcu] 召唤师信息未就绪，跳过对局信息拉取");
            return;
        };

        let self_summoner_id = summoner.summoner_id.and_then(|id| i64::try_from(id).ok());

        // 对局阶段 2999 LiveClientData 兜底：补全缺失玩家与英雄 ID（原因 D），
        // 并复用同一次拉取结果做阵营判定，避免重复请求
        let matched_direct = src.blue.iter().chain(src.red.iter()).any(|p| {
            p.resolved_puuid() == Some(summoner.puuid.as_str())
                || (self_summoner_id.is_some() && p.resolved_summoner_id() == self_summoner_id)
        });
        let mut liveclient_snap = None;
        if src.phase != "ChampSelect" {
            let needs_completion = src.blue.is_empty()
                || src.red.is_empty()
                || src
                    .blue
                    .iter()
                    .chain(src.red.iter())
                    .any(|p| p.resolved_champion_id() <= 0);
            let needs_side = src.detected_side.is_none() && !matched_direct;
            if needs_completion || needs_side {
                liveclient_snap = fetch_liveclient_snapshot().await;
                if let Some(snap) = &liveclient_snap {
                    let (live_blue, live_red) = liveclient_teams(snap, &assets);
                    if merge_liveclient_teams(
                        &mut src.blue,
                        &mut src.red,
                        live_blue,
                        live_red,
                        &assets,
                    ) {
                        log::info!("[LiveLcu] 已通过 2999 LiveClientData 补全对局队伍与英雄数据");
                    }
                }
            }
        }

        // 对局阶段若 teamOne/teamTwo 均未能直接匹配本人（如脱敏排位或极简会话），尝试 2999 端口与历史阵营兜底
        if src.phase != "ChampSelect" && src.detected_side.is_none() && !matched_direct {
            let fallback_side = match liveclient_snap.as_ref().and_then(liveclient_map_side) {
                Some(side) => Some(side),
                None => self
                    .game_info
                    .read()
                    .await
                    .as_ref()
                    .and_then(|g| g.user_side),
            };
            if let Some(side) = fallback_side {
                src.detected_side = Some(side);
            }
        }

        let key = src.refresh_key();
        if self.game_info.read().await.is_some() && *self.last_game_info_key.read().await == key {
            return;
        }

        // 局内同 gameId 的完整快照直接复用；若仍有非人机/非隐藏玩家缺失战绩，仅针对缺项 PUUID 静默补全
        if src.game_id.unwrap_or(0) > 0 {
            let existing_snapshot = {
                let guard = self.game_info.read().await;
                guard
                    .as_ref()
                    .filter(|info| {
                        info.game_id == src.game_id
                            && !info.blue_team.is_empty()
                            && !info.red_team.is_empty()
                    })
                    .cloned()
            };
            if let Some(existing) = existing_snapshot {
                let missing_puuids = find_incomplete_player_puuids(&existing);
                // 面板可能在断线时被清空过：先把已有快照重新广播一次，避免恢复成空态
                let _ = self
                    .event_tx
                    .send(LiveLcuEvent::GameInfoUpdated(existing.clone()));

                if missing_puuids.is_empty() {
                    *self.last_game_info_key.write().await = key;
                    log::debug!("[LiveLcu] 局内快照已完整，跳过重拉");
                    return;
                }

                let missing_set: HashSet<String> = missing_puuids.iter().cloned().collect();
                log::info!(
                    "[LiveLcu] 局内快照存在 {} 名缺项玩家，发起增量补全",
                    missing_set.len()
                );
                let recent = self.get_recent_matches().await;
                let source_cloned = src.clone();
                let this = self;
                let missing_ref = &missing_set;
                let existing_ref = existing.as_ref();
                let updated = fetch_live_game_info_missing_progressive(
                    &client,
                    &summoner.puuid,
                    self_summoner_id,
                    source_cloned,
                    &recent,
                    &assets,
                    &missing_set,
                    move |partial| async move {
                        if this.is_stale_game_info_fetch(phase).await {
                            log::debug!(
                                "[LiveLcu] 增量补全期间阶段已过期，中止推送: requested={}",
                                phase
                            );
                            return false;
                        }
                        let mut merged = {
                            let guard = this.game_info.read().await;
                            guard
                                .as_ref()
                                .map(|g| (**g).clone())
                                .unwrap_or_else(|| existing_ref.clone())
                        };
                        if merge_updated_players(&mut merged, &partial, missing_ref) {
                            let merged = Arc::new(merged);
                            *this.game_info.write().await = Some(merged.clone());
                            let _ = this.event_tx.send(LiveLcuEvent::GameInfoUpdated(merged));
                        }
                        true
                    },
                )
                .await;

                if self.is_stale_game_info_fetch(phase).await {
                    log::debug!("[LiveLcu] 丢弃过期阶段的增量补全快照: requested={}", phase);
                    return;
                }

                let mut final_merged = {
                    let guard = self.game_info.read().await;
                    guard
                        .as_ref()
                        .map(|g| (**g).clone())
                        .unwrap_or_else(|| updated.clone())
                };
                merge_updated_players(&mut final_merged, &updated, &missing_set);
                final_merged.save_cache();
                let final_merged = Arc::new(final_merged);
                *self.last_game_info_key.write().await = key;
                *self.game_info.write().await = Some(final_merged.clone());
                let _ = self
                    .event_tx
                    .send(LiveLcuEvent::GameInfoUpdated(final_merged));
                return;
            }
        }

        // 应用重启 / LCU 重连后：落盘快照与本局 gameId 一致时直接恢复，不重新拉取
        if self.game_info.read().await.is_none() {
            if let Some(game_id) = src.game_id.filter(|id| *id > 0) {
                if let Some(saved) = LiveGameInfo::load_cache().filter(|saved| {
                    saved.game_id == Some(game_id)
                        && !saved.blue_team.is_empty()
                        && !saved.red_team.is_empty()
                }) {
                    log::info!("[LiveLcu] 从本地快照恢复对局信息: game_id={game_id}");
                    *self.last_game_info_key.write().await = key;
                    let saved = Arc::new(saved);
                    *self.game_info.write().await = Some(saved.clone());
                    let _ = self.event_tx.send(LiveLcuEvent::GameInfoUpdated(saved));
                    return;
                }
            }
        }

        let source = source.unwrap();
        let recent = self.get_recent_matches().await;

        log::info!(
            "[LiveLcu] 开始拉取对局信息: phase={}, queue={}, 玩家={}",
            source.phase,
            source.queue_id,
            source.puuids().len()
        );
        let _ = self.event_tx.send(LiveLcuEvent::GameInfoLoading);

        // 在快取覆写前捕获上一份快照：对局阶段隐藏战绩玩家会被 gameflow 从
        // teamOne/teamTwo 剔除，需要从同局上一份快照（含选人阶段）把人补回
        let prev_snapshot = self.game_info.read().await.clone();

        // 第一段：身份 + 段位（快），先把 10 人骨架顶上去，避免面板空等 8~9 秒
        let mut quick = fetch_live_game_info_quick(
            &client,
            &summoner.puuid,
            self_summoner_id,
            source.clone(),
            &recent,
            &assets,
        )
        .await;
        merge_prev_teams(&mut quick, prev_snapshot.as_deref());
        // 拉取期间阶段已切换（对局结束）时丢弃本次快照，避免覆盖结算页面
        if self.is_stale_game_info_fetch(phase).await {
            log::debug!("[LiveLcu] 丢弃过期阶段的对局信息快照: requested={}", phase);
            return;
        }
        {
            let quick = Arc::new(quick);
            *self.game_info.write().await = Some(quick.clone());
            let _ = self.event_tx.send(LiveLcuEvent::GameInfoUpdated(quick));
        }

        // 第二段：逐人渐进拉取战绩/熟练度，10 人基础战绩就绪后再异步回捞宿命（复用上面的骨架缓存）
        let prev_for_stream = self.game_info.read().await.clone();
        let this = self;
        let prev_ref = prev_for_stream.as_deref();
        let mut info = fetch_live_game_info_progressive(
            &client,
            &summoner.puuid,
            self_summoner_id,
            source,
            &recent,
            &assets,
            move |mut partial| async move {
                // 对局进行中精简防丢：session 偶发残缺（隐藏战绩玩家被剔除 / 加载瞬间有人未连入），
                // 从上一份同局快照补回缺失玩家，不让整列消失
                merge_prev_teams(&mut partial, prev_ref);
                if this.is_stale_game_info_fetch(phase).await {
                    log::debug!(
                        "[LiveLcu] 丢弃过期阶段的渐进对局信息快照: requested={}",
                        phase
                    );
                    return false;
                }
                let partial = Arc::new(partial);
                *this.game_info.write().await = Some(partial.clone());
                let _ = this.event_tx.send(LiveLcuEvent::GameInfoUpdated(partial));
                true
            },
        )
        .await;

        merge_prev_teams(&mut info, prev_for_stream.as_deref());

        log::info!(
            "[LiveLcu] 对局信息就绪: {} vs {} (user_side={:?})",
            info.blue_team.len(),
            info.red_team.len(),
            info.user_side
        );

        // 拉取耗时较长，提交前再校验一次阶段，避免结算后被过期快照覆盖
        if self.is_stale_game_info_fetch(phase).await {
            log::debug!("[LiveLcu] 丢弃过期阶段的对局信息快照: requested={}", phase);
            return;
        }

        // 真实对局（带 gameId）落盘，供断线重连 / 应用重启后直接恢复
        info.save_cache();

        let info = Arc::new(info);
        *self.last_game_info_key.write().await = key;
        *self.game_info.write().await = Some(info.clone());
        let _ = self.event_tx.send(LiveLcuEvent::GameInfoUpdated(info));
    }

    /// 局内阶段的拉取请求在当前阶段已离开局内时视为过期（对局结束后不再提交旧快照）
    async fn is_stale_game_info_fetch(&self, requested_phase: &str) -> bool {
        is_in_game_phase(requested_phase) && !is_in_game_phase(&self.get_current_phase().await)
    }
}

/// 队伍残缺时从上一份同局快照补回缺失玩家（隐藏战绩玩家会被 gameflow 从
/// teamOne/teamTwo 剔除，选人阶段却仍在），返回是否发生补回
fn merge_prev_teams(info: &mut LiveGameInfo, prev: Option<&LiveGameInfo>) -> bool {
    let Some(prev) = prev else {
        return false;
    };
    let (blue, red) = merge_missing_players_from_prev(info, prev);
    if blue == 0 && red == 0 {
        return false;
    }
    log::info!("[LiveLcu] 对局队伍残缺，已从上一份快照补回缺失玩家: 蓝方 +{blue} / 红方 +{red}");
    true
}

/// 是否处于对局结算阶段（同一局会依次推送 WaitingForStats → PreEndOfGame → EndOfGame）
fn is_post_game_phase(phase: &str) -> bool {
    matches!(phase, "PreEndOfGame" | "WaitingForStats" | "EndOfGame")
}

/// 是否处于局内加载 / 进行中阶段
fn is_in_game_phase(phase: &str) -> bool {
    matches!(phase, "GameStart" | "InProgress" | "Reconnect")
}

/// 是否处于可能发生「对局中客户端关闭」的阶段：局内加载 / 进行中，
/// 以及选人刚结束、游戏进程已拉起但局内阶段推送尚未到达的瞬间（选人期间游戏进程本不存在，
/// 进程已在运行即可视为已开局）
fn is_suspendable_phase(phase: &str) -> bool {
    is_in_game_phase(phase) || phase == "ChampSelect"
}

/// 本进程是否已落盘过 LCU 连接凭据。未落盘过时 `disconnect_active` 不去清理磁盘上的凭据文件：
/// 单测会直接调用 `disconnect_active`，而 app 数据目录在测试里解析到的是真实路径
static SAVED_LCU_CONNECTION: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// 异步落盘最近一次有效 LCU 连接凭据（供 UX 在游戏期间关闭后恢复连接或回填 server）
fn spawn_save_lcu_connection(info: &LcuConnectionInfo) {
    SAVED_LCU_CONNECTION.store(true, std::sync::atomic::Ordering::SeqCst);
    let info = info.clone();
    tokio::task::spawn_blocking(move || save_last_lcu_connection(&info));
}

/// 断开时清理落盘的 LCU 连接凭据；本进程从未落盘过则不触碰磁盘文件
fn spawn_clear_saved_lcu_connection() {
    if SAVED_LCU_CONNECTION.swap(false, std::sync::atomic::Ordering::SeqCst) {
        tokio::task::spawn_blocking(clear_last_lcu_connection);
    }
}

/// 从选人 pin-drop-notification 读取实时红蓝阵营
async fn fetch_pin_drop_side(client: &yuumi_core::lcu::client::LcuClient) -> Option<MapSide> {
    let data = client
        .get("/lol-champ-select/v1/pin-drop-notification")
        .await
        .ok()?;
    let side = data.get("mapSide").and_then(|v| v.as_str())?;
    match side.trim().to_ascii_lowercase().as_str() {
        "blue" => Some(MapSide::Blue),
        "red" => Some(MapSide::Red),
        _ => None,
    }
}

/// 把统一入口条目转换为分解 / 升级请求条目
fn to_disenchant_items(items: &[LootActionItem]) -> Vec<loot_actions::DisenchantItem> {
    items
        .iter()
        .map(|i| loot_actions::DisenchantItem {
            loot_id: i.loot_id.clone(),
            count: i.count,
            upgrade_recipe_name: i.upgrade_recipe_name.clone(),
        })
        .collect()
}

/// [D04-e] 同步读取当前登录召唤师 puuid（只借用 watch Ref，不跨 await 持有）。
fn current_self_puuid(status: &watch::Sender<ConnectionStatus>) -> String {
    status
        .borrow()
        .summoner()
        .map(|s| s.puuid.clone())
        .unwrap_or_default()
}

/// [D04-e] 从路人集存储只读构造 `puuid → 标签` 映射。
///
/// 对齐旧版 `query_tagged_for_reminder` 的 self_puuid 作用域（self_puuid 为空的记录视为
/// 全局）；C 工单已通过 `SavedPlayersStorage::export_tagged_players` 暴露该数据契约，
/// 本函数只消费、不修改 storage 模块。
fn load_tagged_players_map(self_puuid: &str) -> HashMap<String, String> {
    if self_puuid.is_empty() {
        return HashMap::new();
    }
    let Ok(storage) = SavedPlayersStorage::open_default() else {
        log::warn!("[LiveLcu] 标记提醒：路人集数据库不可用");
        return HashMap::new();
    };
    match storage.export_tagged_players() {
        Ok(records) => records
            .into_iter()
            .filter(|r| r.self_puuid.is_empty() || r.self_puuid.as_str() == self_puuid)
            .filter_map(|r| {
                let tag = r.tag.unwrap_or_default();
                (!tag.is_empty()).then_some((r.puuid, tag))
            })
            .collect(),
        Err(e) => {
            log::warn!("[LiveLcu] 标记提醒：读取标记玩家失败: {}", e);
            HashMap::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_phase_classification_helpers() {
        // 结算阶段：同一局只应触发一次生涯战绩刷新
        for phase in ["WaitingForStats", "PreEndOfGame", "EndOfGame"] {
            assert!(is_post_game_phase(phase), "{phase} 应属于结算阶段");
        }
        for phase in ["None", "Lobby", "ChampSelect", "InProgress", "Reconnect"] {
            assert!(!is_post_game_phase(phase), "{phase} 不应属于结算阶段");
        }
        // 局内阶段：对局结束后才执行的排队拉取判为过期
        for phase in ["GameStart", "InProgress", "Reconnect"] {
            assert!(is_in_game_phase(phase), "{phase} 应属于局内阶段");
        }
        for phase in [
            "None",
            "Lobby",
            "WaitingForStats",
            "PreEndOfGame",
            "EndOfGame",
        ] {
            assert!(!is_in_game_phase(phase), "{phase} 不应属于局内阶段");
        }
    }

    #[tokio::test]
    async fn test_agent_config_sync_startup_runtime_and_reconnect() {
        let asset_cache = Arc::new(AssetCache::new(None));
        let service = LiveLcuService::new(asset_cache);

        // 1. 启动加载自定义项（测试代表：自动接受匹配关闭、延迟 3 秒；自动禁用开启、候选 [1, 2, 3]、延迟 5 秒）
        let mut match_cfg = AutoMatchConfig {
            auto_accept: false,
            auto_accept_delay: 3,
            ..AutoMatchConfig::default()
        };

        let mut bp_cfg = AutoBpConfig {
            auto_ban: true,
            ban_champion_ids: vec![1, 2, 3],
            ban_delay_ms: 5000,
            ..AutoBpConfig::default()
        };

        service.update_auto_match_cfg(match_cfg.clone());
        service.update_auto_bp_cfg(bp_cfg.clone());

        assert!(!service.auto_match_cfg.borrow().auto_accept);
        assert_eq!(service.auto_match_cfg.borrow().auto_accept_delay, 3);
        assert!(service.auto_bp_cfg.borrow().auto_ban);
        assert_eq!(service.auto_bp_cfg.borrow().ban_champion_ids, vec![1, 2, 3]);
        assert_eq!(service.auto_bp_cfg.borrow().ban_delay_ms, 5000);

        // 2. 运行中开启再关闭
        match_cfg.auto_accept = true;
        match_cfg.auto_accept_delay = 0;
        service.update_auto_match_cfg(match_cfg.clone());
        assert!(service.auto_match_cfg.borrow().auto_accept);
        assert_eq!(service.auto_match_cfg.borrow().auto_accept_delay, 0);

        match_cfg.auto_accept = false;
        service.update_auto_match_cfg(match_cfg.clone());
        assert!(!service.auto_match_cfg.borrow().auto_accept);

        bp_cfg.auto_ban = false;
        bp_cfg.ban_champion_ids.clear();
        service.update_auto_bp_cfg(bp_cfg.clone());
        assert!(!service.auto_bp_cfg.borrow().auto_ban);
        assert!(service.auto_bp_cfg.borrow().ban_champion_ids.is_empty());

        // 3. 模拟 LCU 重连：重新引用的 channel 读取到的仍是最新保留的配置
        let reconnected_match_cfg = service.auto_match_cfg.borrow().clone();
        let reconnected_bp_cfg = service.auto_bp_cfg.borrow().clone();
        assert!(!reconnected_match_cfg.auto_accept);
        assert!(!reconnected_bp_cfg.auto_ban);
    }

    #[test]
    fn champ_select_counts_as_suspendable_for_game_start_race() {
        // 局内阶段，以及游戏进程已拉起但局内阶段推送尚未到达的选人阶段
        for phase in ["GameStart", "InProgress", "Reconnect", "ChampSelect"] {
            assert!(is_suspendable_phase(phase), "{phase}");
        }
        for phase in ["Lobby", "Matchmaking", "ReadyCheck", "None", "EndOfGame"] {
            assert!(!is_suspendable_phase(phase), "{phase}");
        }
    }

    #[test]
    fn tick_action_suspends_while_game_runs_and_resumes_when_client_returns() {
        let info = LcuConnectionInfo {
            pid: 1001,
            port: 50001,
            token: "tok_a".into(),
            server: None,
        };

        // 未挂起：LCU 消失时，游戏进程仍在才挂起，否则按「客户端退出」断开
        let gone = classify_connection_transition(Some(&info), None);
        assert_eq!(
            resolve_tick_action(false, &gone, false, true, None),
            LoopAction::Suspend
        );
        assert_eq!(
            resolve_tick_action(false, &gone, false, false, None),
            LoopAction::Disconnect
        );

        // 其余迁移不受游戏进程影响
        let keep = classify_connection_transition(Some(&info), Some(&info));
        assert_eq!(
            resolve_tick_action(false, &keep, true, true, None),
            LoopAction::Keep
        );
        let connect = classify_connection_transition(None, Some(&info));
        assert_eq!(
            resolve_tick_action(false, &connect, true, true, None),
            LoopAction::Connect
        );

        // 挂起态：客户端一回来就重建连接，与游戏是否结束无关
        let none = classify_connection_transition(None, None);
        assert_eq!(
            resolve_tick_action(true, &none, true, true, None),
            LoopAction::Connect
        );
        assert_eq!(
            resolve_tick_action(true, &none, true, false, Some(CLIENT_RETURN_GRACE)),
            LoopAction::Connect
        );

        // 挂起态：游戏仍在进行则继续挂起
        assert_eq!(
            resolve_tick_action(true, &none, false, true, None),
            LoopAction::Keep
        );
        // 游戏已结束：宽限期内继续等客户端回来，超过宽限期才真正断开
        assert_eq!(
            resolve_tick_action(true, &none, false, false, None),
            LoopAction::Keep
        );
        assert_eq!(
            resolve_tick_action(
                true,
                &none,
                false,
                false,
                Some(CLIENT_RETURN_GRACE - Duration::from_millis(1))
            ),
            LoopAction::Keep
        );
        assert_eq!(
            resolve_tick_action(true, &none, false, false, Some(CLIENT_RETURN_GRACE)),
            LoopAction::Disconnect
        );
    }

    #[tokio::test]
    async fn suspend_keeps_cached_data_while_disconnect_clears_it() {
        let asset_cache = Arc::new(AssetCache::new(None));
        let service = LiveLcuService::new(asset_cache);

        // 模拟已连接并处于对局中
        let client =
            yuumi_core::lcu::client::LcuClient::new(1, 50001, "tok".into(), Some("HN1".into()))
                .unwrap();
        *service.client.write().await = Some(client);
        *service.game_data_assets.write().await = Some(Arc::new(GameDataAssets::default()));
        *service.current_phase.write().await = "InProgress".to_string();
        // watch 通道没有接收端时 send 不会写入新值；运行期由 CloudTasks 常驻订阅，这里同样保活
        let _status_rx = service.subscribe_status();
        let mut events = service.subscribe_events();

        service.suspend_active().await;
        assert!(
            service.get_client().await.is_none(),
            "挂起后不得再对 LCU 发起请求"
        );
        assert!(
            service.sgp_only_client().await.is_some(),
            "挂起期间保留 SGP 查询凭据"
        );
        assert!(
            service.get_game_data_assets().await.is_some(),
            "挂起期间保留资源字典"
        );
        assert_eq!(service.get_current_phase().await, "InProgress");
        assert!(matches!(
            &*service.status.borrow(),
            ConnectionStatus::InGameClientClosed { .. }
        ));
        assert!(matches!(
            events.try_recv(),
            Ok(LiveLcuEvent::ConnectionChanged(
                ConnectionStatus::InGameClientClosed { .. }
            ))
        ));

        // 对局结束且客户端未回来：真正断开时全部清空
        service.disconnect_active().await;
        assert!(service.sgp_only_client().await.is_none());
        assert!(service.get_game_data_assets().await.is_none());
        assert_eq!(service.get_current_phase().await, "None");
        assert!(matches!(
            &*service.status.borrow(),
            ConnectionStatus::Disconnected
        ));
    }

    #[tokio::test]
    async fn suspend_active_advances_champ_select_to_in_progress_before_notifying() {
        let asset_cache = Arc::new(AssetCache::new(None));
        let service = LiveLcuService::new(asset_cache);
        *service.current_phase.write().await = "ChampSelect".to_string();
        let _status_rx = service.subscribe_status();
        let mut events = service.subscribe_events();

        service.suspend_active().await;
        assert_eq!(service.get_current_phase().await, "InProgress");
        // 先广播阶段推进，再广播挂起状态
        assert!(matches!(
            events.try_recv(),
            Ok(LiveLcuEvent::GamePhaseChanged(GamePhase::InProgress))
        ));
        assert!(matches!(
            events.try_recv(),
            Ok(LiveLcuEvent::ConnectionChanged(
                ConnectionStatus::InGameClientClosed { .. }
            ))
        ));
    }

    #[tokio::test]
    async fn suspend_active_keeps_non_champ_select_phase_and_emits_no_phase_event() {
        let asset_cache = Arc::new(AssetCache::new(None));
        let service = LiveLcuService::new(asset_cache);
        *service.current_phase.write().await = "Lobby".to_string();
        let _status_rx = service.subscribe_status();
        let mut events = service.subscribe_events();

        service.suspend_active().await;
        assert_eq!(service.get_current_phase().await, "Lobby");
        // 阶段不变：事件通道第一条就是挂起状态，之前没有阶段事件
        assert!(matches!(
            events.try_recv(),
            Ok(LiveLcuEvent::ConnectionChanged(
                ConnectionStatus::InGameClientClosed { .. }
            ))
        ));
    }

    #[tokio::test]
    async fn sgp_only_client_requires_tencent_server_credentials() {
        let asset_cache = Arc::new(AssetCache::new(None));
        let service = LiveLcuService::new(asset_cache);
        assert!(
            service.sgp_only_client().await.is_none(),
            "未挂起时没有 SGP 凭据"
        );

        for (server, available) in [(Some("HN1"), true), (Some("KR"), false), (None, false)] {
            let client = yuumi_core::lcu::client::LcuClient::new(
                1,
                50001,
                "tok".into(),
                server.map(str::to_string),
            )
            .unwrap();
            *service.suspended_client.write().await = Some(client);
            assert_eq!(
                service.sgp_only_client().await.is_some(),
                available,
                "server={server:?}"
            );
        }
    }

    #[test]
    fn keep_alive_decision_tolerates_single_ping_miss() {
        // 后端存活且探活成功：沿用并清零计数
        assert_eq!(keep_alive_decision(true, true, 1), (true, 0));
        // 后端存活、首次探活失败：容忍 1 轮抖动，仍沿用并计数
        assert_eq!(keep_alive_decision(true, false, 0), (true, 1));
        // 后端存活、连续第 2 轮探活失败：不再沿用并归零
        assert_eq!(keep_alive_decision(true, false, 1), (false, 0));
        // 后端不存活：不沿用且计数归零（run_loop 此时根本不发起探活）
        assert_eq!(keep_alive_decision(false, false, 0), (false, 0));
        assert_eq!(keep_alive_decision(false, false, 1), (false, 0));
    }

    #[tokio::test]
    async fn client_ux_closed_state_emits_only_on_change_and_recovers() {
        let asset_cache = Arc::new(AssetCache::new(None));
        let service = LiveLcuService::new(asset_cache);
        let mut events = service.subscribe_events();

        assert!(!service.is_client_ux_closed());
        // 相同值不重复广播
        service.set_client_ux_closed(false);
        assert!(events.try_recv().is_err());

        // 切换为 true：广播一次，并包含在恢复快照中
        service.set_client_ux_closed(true);
        assert!(service.is_client_ux_closed());
        assert!(matches!(
            events.try_recv(),
            Ok(LiveLcuEvent::ClientUxStateChanged(true))
        ));
        service.set_client_ux_closed(true);
        assert!(events.try_recv().is_err());

        let recovered = service.current_recovery_events().await;
        assert!(recovered
            .iter()
            .any(|ev| matches!(ev, LiveLcuEvent::ClientUxStateChanged(true))));

        // 恢复为 false：再次广播
        service.set_client_ux_closed(false);
        assert!(!service.is_client_ux_closed());
        assert!(matches!(
            events.try_recv(),
            Ok(LiveLcuEvent::ClientUxStateChanged(false))
        ));
    }

    #[test]
    fn connection_transition_handles_direct_identity_switch_and_disconnect() {
        let info_a = LcuConnectionInfo {
            pid: 1001,
            port: 50001,
            token: "tok_a".into(),
            server: None,
        };
        let info_b = LcuConnectionInfo {
            pid: 1002,
            port: 50002,
            token: "tok_b".into(),
            server: None,
        };

        // None -> A -> B -> B（不经过 None）
        assert_eq!(
            classify_connection_transition(None, None),
            ConnectionTransition::Keep
        );
        assert_eq!(
            classify_connection_transition(None, Some(&info_a)),
            ConnectionTransition::Connect
        );
        assert_eq!(
            classify_connection_transition(Some(&info_a), Some(&info_b)),
            ConnectionTransition::Reconnect
        );
        assert_eq!(
            classify_connection_transition(Some(&info_b), Some(&info_b)),
            ConnectionTransition::Keep
        );

        // UX 重启：同一后端连接仅 pid 变化，仍保持连接
        let ux_restarted = LcuConnectionInfo {
            pid: 2002,
            ..info_b.clone()
        };
        assert_eq!(
            classify_connection_transition(Some(&info_b), Some(&ux_restarted)),
            ConnectionTransition::Keep
        );

        // UX 在游戏期间关闭丢失 server（或反向带回 server）：仍保持连接
        let with_server = LcuConnectionInfo {
            server: Some("HN1".into()),
            ..info_b.clone()
        };
        assert_eq!(
            classify_connection_transition(Some(&with_server), Some(&info_b)),
            ConnectionTransition::Keep
        );
        assert_eq!(
            classify_connection_transition(Some(&info_b), Some(&with_server)),
            ConnectionTransition::Keep
        );

        // 端口或令牌任一变化才是新的 LCU 连接
        let new_port = LcuConnectionInfo {
            port: 50003,
            ..info_b.clone()
        };
        assert_eq!(
            classify_connection_transition(Some(&info_b), Some(&new_port)),
            ConnectionTransition::Reconnect
        );
        let new_token = LcuConnectionInfo {
            token: "tok_c".into(),
            ..info_b.clone()
        };
        assert_eq!(
            classify_connection_transition(Some(&info_b), Some(&new_token)),
            ConnectionTransition::Reconnect
        );

        // A -> None -> B
        assert_eq!(
            classify_connection_transition(Some(&info_a), None),
            ConnectionTransition::Disconnect
        );
        assert_eq!(
            classify_connection_transition(None, Some(&info_b)),
            ConnectionTransition::Connect
        );
    }

    #[tokio::test]
    async fn ws_consumer_survives_broadcast_lag_and_keeps_processing() {
        let asset_cache = Arc::new(AssetCache::new(None));
        let service = LiveLcuService::new(asset_cache);
        let (tx, rx) = broadcast::channel::<LcuWsEvent>(4);

        let expected_gen = service.current_connection_gen();
        service.spawn_ws_consumer(rx, expected_gen, "lag_test");

        // 发送超过通道容量 4 的事件，制造 RecvError::Lagged，同时最后一个事件是游戏阶段更新
        for i in 0..20 {
            let phase = if i == 19 { "Lobby" } else { "None" };
            let _ = tx.send(LcuWsEvent {
                uri: "/lol-gameflow/v1/gameflow-phase".to_string(),
                event_type: "Update".to_string(),
                data: serde_json::Value::String(phase.to_string()),
            });
        }

        // 等待消费循环处理完积压并恢复到最新事件
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(service.get_current_phase().await, "Lobby");

        // 确认消费者仍然存活并能继续处理后续事件
        let _ = tx.send(LcuWsEvent {
            uri: "/lol-gameflow/v1/gameflow-phase".to_string(),
            event_type: "Update".to_string(),
            data: serde_json::Value::String("Matchmaking".to_string()),
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(service.get_current_phase().await, "Matchmaking");
    }

    #[tokio::test]
    async fn account_scope_validation_blocks_stale_generation_and_other_puuid() {
        let asset_cache = Arc::new(AssetCache::new(None));
        let service = LiveLcuService::new(asset_cache);

        let gen1 = service
            .connection_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            .wrapping_add(1);
        *service.active_owner_puuid.write().await = Some("puuid-a".into());

        assert!(service.is_account_scope_valid(gen1, "puuid-a").await);
        assert!(!service.is_account_scope_valid(gen1, "puuid-b").await);

        // 推进连接代际（模拟断连/重建）后，旧代际即使同 PUUID 也失效
        let gen2 = service
            .connection_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            .wrapping_add(1);
        assert!(!service.is_account_scope_valid(gen1, "puuid-a").await);
        assert!(service.is_account_scope_valid(gen2, "puuid-a").await);
    }
}
