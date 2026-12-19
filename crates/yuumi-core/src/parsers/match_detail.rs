//! 对局详情数据解析与清洗模型 (GameDetail / 10 人对抗详情)

use serde::{Deserialize, Serialize};

use crate::lcu::client::{build_auth_header, LcuClient};
use crate::lcu::game_data::GameDataAssets;
use crate::parsers::match_parser::{dedupe_augment_ids, LcuMatchStats, LcuParticipantTimeline};

// ─── LCU 原始响应结构 ───

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawGameDetail {
    pub game_id: u64,
    pub queue_id: i32,
    pub map_id: Option<u32>,
    pub game_creation: u64,
    pub game_duration: u64,
    #[serde(default)]
    pub participant_identities: Vec<RawParticipantIdentity>,
    #[serde(default)]
    pub participants: Vec<RawParticipant>,
    #[serde(default)]
    pub teams: Vec<RawTeam>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawParticipantIdentity {
    pub participant_id: i32,
    #[serde(default)]
    pub player: Option<RawPlayerInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawPlayerInfo {
    #[serde(default)]
    pub game_name: String,
    #[serde(default)]
    pub tag_line: String,
    #[serde(default)]
    pub summoner_name: String,
    #[serde(default)]
    pub puuid: String,
    #[serde(default)]
    pub summoner_id: u64,
    #[serde(default)]
    pub profile_icon: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawParticipant {
    pub participant_id: i32,
    pub team_id: i32,
    pub champion_id: i32,
    pub spell1_id: i32,
    pub spell2_id: i32,
    pub stats: LcuMatchStats,
    #[serde(default)]
    pub timeline: Option<LcuParticipantTimeline>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RawTeam {
    pub team_id: i32,
    #[serde(default)]
    pub win: Option<StringOrBool>,
    #[serde(default)]
    pub baron_kills: i32,
    #[serde(default)]
    pub dragon_kills: i32,
    #[serde(default)]
    pub tower_kills: i32,
    #[serde(default)]
    pub inhibitor_kills: i32,
    #[serde(default)]
    pub rift_herald_kills: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StringOrBool {
    String(String),
    Bool(bool),
}

impl StringOrBool {
    pub fn is_win(&self) -> bool {
        match self {
            StringOrBool::String(s) => s.eq_ignore_ascii_case("Win"),
            StringOrBool::Bool(b) => *b,
        }
    }
}

// ─── 清洗后的展示结构体 ───

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GameDetail {
    pub game_id: u64,
    pub queue_id: i32,
    pub map_id: u32,
    pub duration: String,
    pub date: String,
    /// 对局创建时间（毫秒时间戳），宿命对局时间展示用
    pub game_creation: u64,
    pub queue_name: String,
    pub map_name: String,
    pub win: bool,
    pub blue: GameDetailTeam,
    pub red: GameDetailTeam,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GameDetailTeam {
    pub team_id: i32,
    pub win: bool,
    pub kills: i32,
    pub tower_kills: i32,
    pub inhibitor_kills: i32,
    pub baron_kills: i32,
    pub dragon_kills: i32,
    pub rift_herald_kills: i32,
    pub players: Vec<GameDetailPlayer>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GameDetailPlayer {
    pub participant_id: i32,
    pub team_id: i32,
    pub champion_id: i32,
    pub name: String,
    pub puuid: String,
    pub summoner_id: u64,
    pub level: i32,
    pub kills: i32,
    pub deaths: i32,
    pub assists: i32,
    pub cs: i32,
    pub gold: i32,
    pub damage: i32,
    pub win: bool,
    pub spell1_id: i32,
    pub spell2_id: i32,
    pub rune_id: i32,
    pub item_ids: Vec<i32>,
    pub ward_item_id: Option<i32>,
    pub champion_icon_url: String,
    pub spell1_icon_url: String,
    pub spell2_icon_url: String,
    pub rune_icon_url: String,
    pub item_icon_urls: Vec<String>,
    pub ward_icon_url: String,
    pub augment_ids: Vec<i32>,
    pub augment_names: Vec<String>,
    pub augment_icon_urls: Vec<String>,
}

impl RawGameDetail {
    /// 清洗为前端 10 人对局详情
    pub fn to_game_detail(&self, assets: &GameDataAssets) -> GameDetail {
        let mins = self.game_duration / 60;
        let secs = self.game_duration % 60;
        let duration = format!("{}:{:02}", mins, secs);

        let date = if self.game_creation > 0 {
            use chrono::{DateTime, Local, Utc};
            let dt = DateTime::<Utc>::from_timestamp_millis(self.game_creation as i64)
                .map(|t| t.with_timezone(&Local))
                .unwrap_or_else(Local::now);
            dt.format("%Y-%m-%d %H:%M").to_string()
        } else {
            String::new()
        };

        let queue_name = match self.queue_id {
            420 => "排位单双排",
            440 => "排位灵活组排",
            430 => "匹配模式",
            450 => "极地大乱斗",
            2400 => "海克斯大乱斗",
            2450 => "经典海斗",
            400 => "征召模式",
            480 | 490 => "快速模式",
            1700 => "斗魂竞技场",
            _ => "其他模式",
        }
        .to_string();

        let map_id = self.map_id.unwrap_or(11);
        let map_name = match map_id {
            11 => "召唤师峡谷",
            12 => "嚎哭深渊",
            30 => "斗魂竞技场",
            _ => "符文大陆",
        }
        .to_string();

        // 建立 participantId -> 玩家身份映射
        let mut player_map = std::collections::HashMap::new();
        for id in &self.participant_identities {
            if let Some(player) = &id.player {
                let base_name = if !player.game_name.is_empty() {
                    player.game_name.clone()
                } else if !player.summoner_name.is_empty() {
                    player.summoner_name.clone()
                } else {
                    format!("玩家{}", id.participant_id)
                };
                let display_name = if !player.tag_line.is_empty() {
                    format!("{}#{}", base_name, player.tag_line)
                } else {
                    base_name
                };
                player_map.insert(
                    id.participant_id,
                    (display_name, player.puuid.clone(), player.summoner_id),
                );
            }
        }

        let mut blue_players = Vec::new();
        let mut red_players = Vec::new();

        for p in &self.participants {
            let (name, puuid, summoner_id) = player_map
                .get(&p.participant_id)
                .cloned()
                .unwrap_or_else(|| (format!("玩家{}", p.participant_id), String::new(), 0));

            let stats = &p.stats;
            let cs =
                stats.total_minions_killed.unwrap_or(0) + stats.neutral_minions_killed.unwrap_or(0);
            let gold = stats.gold_earned.unwrap_or(0);
            let damage = stats.total_damage_dealt_to_champions.unwrap_or(0);

            let item_ids = vec![
                stats.item0,
                stats.item1,
                stats.item2,
                stats.item3,
                stats.item4,
                stats.item5,
            ];
            let ward_item_id = if stats.item6 > 0 {
                Some(stats.item6)
            } else {
                None
            };

            let mut item_icon_urls = Vec::new();
            for &id in &item_ids {
                if id > 0 {
                    let path = assets.items.get(&id).cloned().unwrap_or_else(|| {
                        format!("/lol-game-data/assets/v1/item-icons/{}.png", id)
                    });
                    item_icon_urls.push(path);
                } else {
                    item_icon_urls.push(String::new());
                }
            }

            let ward_icon_url =
                if let Some(wid) = ward_item_id {
                    assets.items.get(&wid).cloned().unwrap_or_else(|| {
                        format!("/lol-game-data/assets/v1/item-icons/{}.png", wid)
                    })
                } else {
                    String::new()
                };

            let champion_icon_url = format!(
                "/lol-game-data/assets/v1/champion-icons/{}.png",
                p.champion_id
            );

            let spell1_icon_url = assets.spells.get(&p.spell1_id).cloned().unwrap_or_default();
            let spell2_icon_url = assets.spells.get(&p.spell2_id).cloned().unwrap_or_default();
            let rune_icon_url = assets.runes.get(&stats.perk0).cloned().unwrap_or_default();

            let aug_ids = dedupe_augment_ids(stats.augments.iter().copied().chain([
                stats.player_augment1,
                stats.player_augment2,
                stats.player_augment3,
                stats.player_augment4,
                stats.player_augment5,
            ]));

            let mut augment_names = Vec::new();
            let mut augment_icon_urls = Vec::new();
            for &aid in &aug_ids {
                let (name, icon) = match assets.augments.get(&aid) {
                    Some(a) => (a.name.clone(), a.icon_path.clone()),
                    None => ("海克斯强化".to_string(), String::new()),
                };
                augment_names.push(name);
                augment_icon_urls.push(icon);
            }

            let player = GameDetailPlayer {
                participant_id: p.participant_id,
                team_id: p.team_id,
                champion_id: p.champion_id,
                name,
                puuid,
                summoner_id,
                level: stats.champ_level,
                kills: stats.kills,
                deaths: stats.deaths,
                assists: stats.assists,
                cs,
                gold,
                damage,
                win: stats.win,
                spell1_id: p.spell1_id,
                spell2_id: p.spell2_id,
                rune_id: stats.perk0,
                item_ids,
                ward_item_id,
                champion_icon_url,
                spell1_icon_url,
                spell2_icon_url,
                rune_icon_url,
                item_icon_urls,
                ward_icon_url,
                augment_ids: aug_ids,
                augment_names,
                augment_icon_urls,
            };

            if p.team_id == 100 {
                blue_players.push(player);
            } else {
                red_players.push(player);
            }
        }

        let blue_team_raw = self.teams.iter().find(|t| t.team_id == 100);
        let red_team_raw = self.teams.iter().find(|t| t.team_id == 200);

        let blue_win = blue_team_raw
            .and_then(|t| t.win.as_ref().map(|w| w.is_win()))
            .or_else(|| blue_players.first().map(|p| p.win))
            .unwrap_or(false);

        let red_win = red_team_raw
            .and_then(|t| t.win.as_ref().map(|w| w.is_win()))
            .or_else(|| red_players.first().map(|p| p.win))
            .unwrap_or(false);

        let blue_kills = blue_players.iter().map(|p| p.kills).sum();
        let red_kills = red_players.iter().map(|p| p.kills).sum();

        let blue = GameDetailTeam {
            team_id: 100,
            win: blue_win,
            kills: blue_kills,
            tower_kills: blue_team_raw.map(|t| t.tower_kills).unwrap_or(0),
            inhibitor_kills: blue_team_raw.map(|t| t.inhibitor_kills).unwrap_or(0),
            baron_kills: blue_team_raw.map(|t| t.baron_kills).unwrap_or(0),
            dragon_kills: blue_team_raw.map(|t| t.dragon_kills).unwrap_or(0),
            rift_herald_kills: blue_team_raw.map(|t| t.rift_herald_kills).unwrap_or(0),
            players: blue_players,
        };

        let red = GameDetailTeam {
            team_id: 200,
            win: red_win,
            kills: red_kills,
            tower_kills: red_team_raw.map(|t| t.tower_kills).unwrap_or(0),
            inhibitor_kills: red_team_raw.map(|t| t.inhibitor_kills).unwrap_or(0),
            baron_kills: red_team_raw.map(|t| t.baron_kills).unwrap_or(0),
            dragon_kills: red_team_raw.map(|t| t.dragon_kills).unwrap_or(0),
            rift_herald_kills: red_team_raw.map(|t| t.rift_herald_kills).unwrap_or(0),
            players: red_players,
        };

        GameDetail {
            game_id: self.game_id,
            queue_id: self.queue_id,
            map_id,
            duration,
            date,
            game_creation: self.game_creation,
            queue_name,
            map_name,
            win: blue_win,
            blue,
            red,
        }
    }
}

/// 从 LCU 获取单局 10 人完整对局详情
pub async fn fetch_game_detail(
    client: &LcuClient,
    game_id: u64,
    assets: &GameDataAssets,
) -> Result<GameDetail, String> {
    let url = format!(
        "https://127.0.0.1:{}/lol-match-history/v1/games/{}",
        client.port, game_id
    );
    let auth = build_auth_header(&client.token);

    let resp = client
        .http_client
        .get(&url)
        .header("Authorization", auth)
        .send()
        .await
        .map_err(|e| format!("LCU 请求失败: {}", e))?;

    if !resp.status().is_success() {
        return Err(format!("获取对局详情失败: HTTP {}", resp.status()));
    }

    let raw: RawGameDetail = resp
        .json()
        .await
        .map_err(|e| format!("解析对局详情 JSON 失败: {}", e))?;

    Ok(raw.to_game_detail(assets))
}

// ─── SGP 单局详情（本地 LCU 不可用时的兜底，仅腾讯国服可用） ───

/// 读取数值字段（按 JSON Pointer 定位），缺失或类型不符时按 0 处理
fn num_or_zero(val: &serde_json::Value, pointer: &str) -> i64 {
    val.pointer(pointer)
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .unwrap_or(0)
}

/// 读取字符串字段，缺失或类型不符时按空串处理
fn str_or_empty(val: &serde_json::Value, key: &str) -> String {
    val.get(key)
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string()
}

/// 召唤师技能 ID：优先 `spell{n}Id`，缺失时回退 `summoner{n}Id`
fn spell_id_or_fallback(participant: &serde_json::Value, primary: &str, fallback: &str) -> i32 {
    let id = num_or_zero(participant, primary);
    (if id != 0 {
        id
    } else {
        num_or_zero(participant, fallback)
    }) as i32
}

/// 解析腾讯 SGP 单局 SUMMARY 响应为 `GameDetail`（纯函数，便于单测）
///
/// SGP 的统计字段直接平铺在 `participant` 上（没有 `stats` / `timeline`，也没有 `perk0`），
/// 这里把 JSON 适配为 LCU 路径的 `RawGameDetail` 后复用 `to_game_detail`，
/// 保证两条路径的展示清洗规则（队列名 / 地图名 / 时长 / 日期 / 图标 / 海克斯等）完全一致
pub fn parse_sgp_game_detail(
    val: &serde_json::Value,
    assets: &GameDataAssets,
) -> Result<GameDetail, String> {
    // 对局数据在 `json` 里，同时兼容没有 `json` 包裹的裸对象
    let g = val.get("json").unwrap_or(val);

    let participants = g
        .get("participants")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "SGP 对局详情响应缺少 participants 数组".to_string())?;
    let teams = g
        .get("teams")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "SGP 对局详情响应缺少 teams 数组".to_string())?;

    let mut participant_identities = Vec::with_capacity(participants.len());
    let mut raw_participants = Vec::with_capacity(participants.len());

    for p in participants {
        let participant_id = num_or_zero(p, "/participantId") as i32;

        participant_identities.push(RawParticipantIdentity {
            participant_id,
            player: Some(RawPlayerInfo {
                game_name: str_or_empty(p, "riotIdGameName"),
                tag_line: str_or_empty(p, "riotIdTagline"),
                summoner_name: str_or_empty(p, "summonerName"),
                puuid: str_or_empty(p, "puuid"),
                summoner_id: num_or_zero(p, "/summonerId") as u64,
                profile_icon: num_or_zero(p, "/profileIcon") as u32,
            }),
        });

        // SGP 没有 `perk0` 字段，基石符文取 `perks.styles[0].selections[0].perk`
        let stats = LcuMatchStats {
            win: p.get("win").and_then(|v| v.as_bool()).unwrap_or(false),
            kills: num_or_zero(p, "/kills") as i32,
            deaths: num_or_zero(p, "/deaths") as i32,
            assists: num_or_zero(p, "/assists") as i32,
            champ_level: num_or_zero(p, "/champLevel") as i32,
            item0: num_or_zero(p, "/item0") as i32,
            item1: num_or_zero(p, "/item1") as i32,
            item2: num_or_zero(p, "/item2") as i32,
            item3: num_or_zero(p, "/item3") as i32,
            item4: num_or_zero(p, "/item4") as i32,
            item5: num_or_zero(p, "/item5") as i32,
            item6: num_or_zero(p, "/item6") as i32,
            perk0: num_or_zero(p, "/perks/styles/0/selections/0/perk") as i32,
            total_minions_killed: Some(num_or_zero(p, "/totalMinionsKilled") as i32),
            neutral_minions_killed: Some(num_or_zero(p, "/neutralMinionsKilled") as i32),
            gold_earned: Some(num_or_zero(p, "/goldEarned") as i32),
            total_damage_dealt_to_champions: Some(
                num_or_zero(p, "/totalDamageDealtToChampions") as i32
            ),
            total_heal: Some(num_or_zero(p, "/totalHeal") as i32),
            game_ended_in_early_surrender: false,
            subteam_placement: None,
            augments: Vec::new(),
            player_augment1: num_or_zero(p, "/playerAugment1") as i32,
            player_augment2: num_or_zero(p, "/playerAugment2") as i32,
            player_augment3: num_or_zero(p, "/playerAugment3") as i32,
            player_augment4: num_or_zero(p, "/playerAugment4") as i32,
            player_augment5: num_or_zero(p, "/playerAugment5") as i32,
            role_bound_item: None,
        };

        raw_participants.push(RawParticipant {
            participant_id,
            team_id: num_or_zero(p, "/teamId") as i32,
            champion_id: num_or_zero(p, "/championId") as i32,
            spell1_id: spell_id_or_fallback(p, "/spell1Id", "/summoner1Id"),
            spell2_id: spell_id_or_fallback(p, "/spell2Id", "/summoner2Id"),
            stats,
            timeline: None,
        });
    }

    let teams = teams
        .iter()
        .map(|t| {
            let objective_kills = |objective: &str| {
                num_or_zero(t, &format!("/objectives/{}/kills", objective)) as i32
            };
            RawTeam {
                team_id: num_or_zero(t, "/teamId") as i32,
                win: t
                    .get("win")
                    .and_then(|v| v.as_bool())
                    .map(StringOrBool::Bool),
                baron_kills: objective_kills("baron"),
                dragon_kills: objective_kills("dragon"),
                tower_kills: objective_kills("tower"),
                inhibitor_kills: objective_kills("inhibitor"),
                rift_herald_kills: objective_kills("riftHerald"),
            }
        })
        .collect();

    let raw = RawGameDetail {
        game_id: num_or_zero(g, "/gameId") as u64,
        queue_id: num_or_zero(g, "/queueId") as i32,
        map_id: g.get("mapId").and_then(|v| v.as_u64()).map(|v| v as u32),
        game_creation: num_or_zero(g, "/gameCreation") as u64,
        game_duration: num_or_zero(g, "/gameDuration") as u64,
        participant_identities,
        participants: raw_participants,
        teams,
    };

    Ok(raw.to_game_detail(assets))
}

/// 通过腾讯 SGP 接口获取单局 10 人对局详情（本地 LCU 不可用时的兜底，仅腾讯国服可用）
///
/// `sgp_only` 为 true 表示 LCU 已确认不可用：只读取缓存中未过期的 accessToken，
/// 遇到 401 不回本地 LCU 强制刷新（撞已关闭的端口会卡 1~10 秒）
pub async fn fetch_game_detail_sgp(
    client: &LcuClient,
    game_id: u64,
    assets: &GameDataAssets,
    sgp_only: bool,
) -> Result<GameDetail, String> {
    // 大区校验必须先于任何网络请求
    let Some(server) = &client.server else {
        return Err("当前大区不支持 SGP 查询".to_string());
    };
    let server_lower = server.to_lowercase();
    if !crate::lcu::sgp::is_tencent_server(&server_lower) {
        return Err("当前大区不支持 SGP 查询".to_string());
    }

    let auth = build_auth_header(&client.token);

    // 1. 获取 SGP accessToken（仅 SGP 模式只读缓存；常规模式经本地 LCU 换取，30 分钟缓存复用）
    let sgp_token = if sgp_only {
        crate::lcu::sgp::get_cached_sgp_token(client.port)?
    } else {
        crate::lcu::sgp::get_sgp_token(client.port, &auth).await?
    };

    // 2. 构建 SGP base URL 与共享客户端
    let sgp_url = format!(
        "{}/match-history-query/v1/products/lol/{}_{}/SUMMARY",
        crate::lcu::sgp::sgp_base_url(&server_lower),
        server.to_uppercase(),
        game_id
    );
    let sgp_client = crate::lcu::sgp::get_sgp_client();

    let mut sgp_resp = sgp_client
        .get(&sgp_url)
        .header("Authorization", format!("Bearer {}", sgp_token))
        .send()
        .await
        .map_err(|e| format!("SGP 对局详情请求失败: {}", e))?;

    // 遇到 401 时强制刷新 token 并重试一次（仅 SGP 模式下 LCU 已不可用，不重试直接返回 401）
    if sgp_resp.status().as_u16() == 401 && !sgp_only {
        log::warn!("[SGP] SGP 对局详情返回 401 未授权，尝试强制刷新 accessToken 重试");
        if let Ok(refreshed_token) =
            crate::lcu::sgp::get_sgp_token_force_refresh(client.port, &auth).await
        {
            sgp_resp = sgp_client
                .get(&sgp_url)
                .header("Authorization", format!("Bearer {}", refreshed_token))
                .send()
                .await
                .map_err(|e| format!("SGP 对局详情重试请求失败: {}", e))?;
        }
    }

    if !sgp_resp.status().is_success() {
        return Err(format!(
            "SGP 对局详情返回错误: HTTP {}",
            sgp_resp.status().as_u16()
        ));
    }

    let sgp_data: serde_json::Value = sgp_resp
        .json()
        .await
        .map_err(|e| format!("解析 SGP 对局详情响应失败: {}", e))?;

    parse_sgp_game_detail(&sgp_data, assets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lcu::game_data::CherryAugmentDetail;
    use serde_json::json;

    /// 召唤师峡谷（q430）SGP 单局 SUMMARY 响应：按 2026-12-19 真实客户端抓取蒸馏，身份已替换
    const SGP_SUMMARY_SR_430: &str = r#"{"metadata":{"data_version":"2","match_id":"SAMPLE_MATCH"},"json":{"gameCreation":1797604433109,"gameDuration":1717,"gameId":11584054447,"gameMode":"CLASSIC","mapId":11,"participants":[{"participantId":1,"teamId":100,"championId":111,"champLevel":13,"kills":0,"deaths":12,"assists":12,"win":false,"totalMinionsKilled":37,"neutralMinionsKilled":0,"goldEarned":7528,"totalDamageDealtToChampions":5630,"spell1Id":4,"spell2Id":14,"item0":2031,"item1":3190,"item2":3869,"item3":3047,"item4":3075,"item5":1033,"item6":3364,"playerAugment1":0,"playerAugment2":0,"playerAugment3":0,"playerAugment4":0,"playerAugment5":0,"playerAugment6":0,"puuid":"sample-puuid-1","summonerId":1000000000,"riotIdGameName":"SamplePlayer1","riotIdTagline":"TAG01","summonerName":"","perks":{"styles":[{"style":8400,"selections":[{"perk":8439},{"perk":8401},{"perk":8473},{"perk":8242}]},{"style":8300,"selections":[{"perk":8345},{"perk":8410}]}]}},{"participantId":2,"teamId":100,"championId":11,"champLevel":13,"kills":4,"deaths":6,"assists":4,"win":false,"totalMinionsKilled":10,"neutralMinionsKilled":142,"goldEarned":10810,"totalDamageDealtToChampions":13585,"spell1Id":11,"spell2Id":4,"item0":2021,"item1":3111,"item2":3124,"item3":1042,"item4":6672,"item5":3044,"item6":3364,"playerAugment1":0,"playerAugment2":0,"playerAugment3":0,"playerAugment4":0,"playerAugment5":0,"playerAugment6":0,"puuid":"sample-puuid-2","summonerId":1000000001,"riotIdGameName":"SamplePlayer2","riotIdTagline":"TAG01","summonerName":"","perks":{"styles":[{"style":8100,"selections":[{"perk":9923},{"perk":8143},{"perk":8140},{"perk":8135}]},{"style":8000,"selections":[{"perk":9104},{"perk":9111}]}]}},{"participantId":3,"teamId":100,"championId":86,"champLevel":18,"kills":5,"deaths":6,"assists":1,"win":false,"totalMinionsKilled":253,"neutralMinionsKilled":0,"goldEarned":11681,"totalDamageDealtToChampions":19077,"spell1Id":4,"spell2Id":14,"item0":3046,"item1":6631,"item2":1036,"item3":3078,"item4":1036,"item5":3006,"item6":3340,"playerAugment1":0,"playerAugment2":0,"playerAugment3":0,"playerAugment4":0,"playerAugment5":0,"playerAugment6":0,"puuid":"sample-puuid-3","summonerId":1000000002,"riotIdGameName":"SamplePlayer3","riotIdTagline":"TAG01","summonerName":"","perks":{"styles":[{"style":8000,"selections":[{"perk":8010},{"perk":9111},{"perk":9105},{"perk":8299}]},{"style":8200,"selections":[{"perk":8224},{"perk":8234}]}]}},{"participantId":4,"teamId":100,"championId":429,"champLevel":14,"kills":11,"deaths":8,"assists":2,"win":false,"totalMinionsKilled":218,"neutralMinionsKilled":3,"goldEarned":14258,"totalDamageDealtToChampions":25060,"spell1Id":4,"spell2Id":21,"item0":1086,"item1":6665,"item2":3087,"item3":3124,"item4":3302,"item5":0,"item6":3340,"playerAugment1":0,"playerAugment2":0,"playerAugment3":0,"playerAugment4":0,"playerAugment5":0,"playerAugment6":0,"puuid":"sample-puuid-4","summonerId":1000000003,"riotIdGameName":"SamplePlayer4","riotIdTagline":"TAG01","summonerName":"","perks":{"styles":[{"style":8000,"selections":[{"perk":8008},{"perk":9111},{"perk":9104},{"perk":8299}]},{"style":8100,"selections":[{"perk":8143},{"perk":8135}]}]}},{"participantId":5,"teamId":100,"championId":157,"champLevel":15,"kills":7,"deaths":10,"assists":2,"win":false,"totalMinionsKilled":161,"neutralMinionsKilled":9,"goldEarned":10208,"totalDamageDealtToChampions":20416,"spell1Id":14,"spell2Id":4,"item0":1086,"item1":3031,"item2":3172,"item3":6673,"item4":2019,"item5":1036,"item6":3363,"playerAugment1":0,"playerAugment2":0,"playerAugment3":0,"playerAugment4":0,"playerAugment5":0,"playerAugment6":0,"puuid":"sample-puuid-5","summonerId":1000000004,"riotIdGameName":"SamplePlayer5","riotIdTagline":"TAG01","summonerName":"","perks":{"styles":[{"style":8000,"selections":[{"perk":8008},{"perk":9101},{"perk":9104},{"perk":8299}]},{"style":8400,"selections":[{"perk":8444},{"perk":8451}]}]}},{"participantId":6,"teamId":200,"championId":84,"champLevel":17,"kills":8,"deaths":8,"assists":8,"win":true,"totalMinionsKilled":196,"neutralMinionsKilled":0,"goldEarned":13563,"totalDamageDealtToChampions":30182,"spell1Id":14,"spell2Id":4,"item0":2420,"item1":3146,"item2":4645,"item3":4646,"item4":3175,"item5":1082,"item6":3364,"playerAugment1":0,"playerAugment2":0,"playerAugment3":0,"playerAugment4":0,"playerAugment5":0,"playerAugment6":0,"puuid":"sample-puuid-6","summonerId":1000000005,"riotIdGameName":"SamplePlayer6","riotIdTagline":"TAG01","summonerName":"","perks":{"styles":[{"style":8100,"selections":[{"perk":8112},{"perk":8143},{"perk":8140},{"perk":8106}]},{"style":8400,"selections":[{"perk":8444},{"perk":8451}]}]}},{"participantId":7,"teamId":200,"championId":104,"champLevel":18,"kills":21,"deaths":2,"assists":6,"win":true,"totalMinionsKilled":82,"neutralMinionsKilled":224,"goldEarned":19479,"totalDamageDealtToChampions":36312,"spell1Id":4,"spell2Id":11,"item0":6676,"item1":3142,"item2":3036,"item3":3006,"item4":3031,"item5":3072,"item6":3364,"playerAugment1":0,"playerAugment2":0,"playerAugment3":0,"playerAugment4":0,"playerAugment5":0,"playerAugment6":0,"puuid":"sample-puuid-7","summonerId":1000000006,"riotIdGameName":"SamplePlayer7","riotIdTagline":"TAG01","summonerName":"","perks":{"styles":[{"style":8100,"selections":[{"perk":8128},{"perk":8143},{"perk":8141},{"perk":8135}]},{"style":8000,"selections":[{"perk":9111},{"perk":9104}]}]}},{"participantId":8,"teamId":200,"championId":17,"champLevel":16,"kills":1,"deaths":6,"assists":3,"win":true,"totalMinionsKilled":203,"neutralMinionsKilled":4,"goldEarned":9798,"totalDamageDealtToChampions":15387,"spell1Id":4,"spell2Id":14,"item0":3006,"item1":2031,"item2":3087,"item3":6653,"item4":3108,"item5":1056,"item6":3364,"playerAugment1":0,"playerAugment2":0,"playerAugment3":0,"playerAugment4":0,"playerAugment5":0,"playerAugment6":0,"puuid":"sample-puuid-8","summonerId":1000000007,"riotIdGameName":"SamplePlayer8","riotIdTagline":"TAG01","summonerName":"","perks":{"styles":[{"style":8000,"selections":[{"perk":8005},{"perk":9111},{"perk":9104},{"perk":8299}]},{"style":8400,"selections":[{"perk":8473},{"perk":8451}]}]}},{"participantId":9,"teamId":200,"championId":201,"champLevel":14,"kills":2,"deaths":4,"assists":27,"win":true,"totalMinionsKilled":32,"neutralMinionsKilled":0,"goldEarned":9891,"totalDamageDealtToChampions":11490,"spell1Id":4,"spell2Id":3,"item0":3869,"item1":3190,"item2":3109,"item3":3047,"item4":3082,"item5":3024,"item6":3364,"playerAugment1":0,"playerAugment2":0,"playerAugment3":0,"playerAugment4":0,"playerAugment5":0,"playerAugment6":0,"puuid":"sample-puuid-9","summonerId":1000000008,"riotIdGameName":"SamplePlayer9","riotIdTagline":"TAG01","summonerName":"","perks":{"styles":[{"style":8400,"selections":[{"perk":8465},{"perk":8463},{"perk":8473},{"perk":8242}]},{"style":8300,"selections":[{"perk":8345},{"perk":8347}]}]}},{"participantId":10,"teamId":200,"championId":236,"champLevel":15,"kills":10,"deaths":7,"assists":13,"win":true,"totalMinionsKilled":141,"neutralMinionsKilled":4,"goldEarned":12197,"totalDamageDealtToChampions":22851,"spell1Id":7,"spell2Id":4,"item0":3508,"item1":2031,"item2":6676,"item3":1055,"item4":6675,"item5":6670,"item6":3340,"playerAugment1":0,"playerAugment2":0,"playerAugment3":0,"playerAugment4":0,"playerAugment5":0,"playerAugment6":0,"puuid":"sample-puuid-10","summonerId":1000000009,"riotIdGameName":"SamplePlayer10","riotIdTagline":"TAG01","summonerName":"","perks":{"styles":[{"style":8000,"selections":[{"perk":8005},{"perk":8009},{"perk":9103},{"perk":8014}]},{"style":8300,"selections":[{"perk":8345},{"perk":8304}]}]}}],"queueId":430,"teams":[{"teamId":100,"win":false,"objectives":{"baron":{"first":false,"kills":0},"dragon":{"first":true,"kills":1},"tower":{"first":true,"kills":3},"inhibitor":{"first":false,"kills":0},"riftHerald":{"first":true,"kills":1}}},{"teamId":200,"win":true,"objectives":{"baron":{"first":true,"kills":1},"dragon":{"first":false,"kills":3},"tower":{"first":false,"kills":8},"inhibitor":{"first":true,"kills":2},"riftHerald":{"first":false,"kills":0}}}]}}"#;

    /// 海克斯大乱斗（q2400）SGP 单局 SUMMARY 响应：按 2026-12-19 真实客户端抓取蒸馏，身份已替换
    const SGP_SUMMARY_HEX_2400: &str = r#"{"metadata":{"data_version":"2","match_id":"SAMPLE_MATCH"},"json":{"gameCreation":1797152853390,"gameDuration":1373,"gameId":11567336151,"gameMode":"KIWI","gameModeMutators":["mapskin_map12_bloom"],"mapId":12,"participants":[{"participantId":1,"teamId":100,"championId":55,"champLevel":18,"kills":24,"deaths":13,"assists":25,"win":true,"totalMinionsKilled":80,"neutralMinionsKilled":0,"goldEarned":23660,"totalDamageDealtToChampions":94570,"spell1Id":32,"spell2Id":4,"item0":3153,"item1":3146,"item2":3302,"item3":6672,"item4":6333,"item5":3091,"item6":220013,"playerAugment1":3078,"playerAugment2":1310,"playerAugment3":1238,"playerAugment4":3086,"playerAugment5":0,"playerAugment6":0,"puuid":"sample-puuid-1","summonerId":1000000000,"riotIdGameName":"SamplePlayer1","riotIdTagline":"TAG01","summonerName":"","perks":{"styles":[{"style":0,"selections":[{"perk":0},{"perk":0},{"perk":0},{"perk":0}]},{"style":0,"selections":[{"perk":0},{"perk":0}]}]}},{"participantId":2,"teamId":100,"championId":31,"champLevel":18,"kills":13,"deaths":12,"assists":30,"win":true,"totalMinionsKilled":32,"neutralMinionsKilled":0,"goldEarned":21047,"totalDamageDealtToChampions":58210,"spell1Id":4,"spell2Id":32,"item0":3084,"item1":3111,"item2":6665,"item3":3083,"item4":2504,"item5":4401,"item6":220013,"playerAugment1":1353,"playerAugment2":2098,"playerAugment3":1149,"playerAugment4":3129,"playerAugment5":0,"playerAugment6":0,"puuid":"sample-puuid-2","summonerId":1000000001,"riotIdGameName":"SamplePlayer2","riotIdTagline":"TAG01","summonerName":"","perks":{"styles":[{"style":0,"selections":[{"perk":0},{"perk":0},{"perk":0},{"perk":0}]},{"style":0,"selections":[{"perk":0},{"perk":0}]}]}},{"participantId":3,"teamId":100,"championId":223,"champLevel":18,"kills":17,"deaths":6,"assists":29,"win":true,"totalMinionsKilled":47,"neutralMinionsKilled":0,"goldEarned":22593,"totalDamageDealtToChampions":103781,"spell1Id":4,"spell2Id":32,"item0":3084,"item1":4633,"item2":2510,"item3":3083,"item4":3065,"item5":6665,"item6":220013,"playerAugment1":1152,"playerAugment2":1041,"playerAugment3":3088,"playerAugment4":3078,"playerAugment5":0,"playerAugment6":0,"puuid":"sample-puuid-3","summonerId":1000000002,"riotIdGameName":"SamplePlayer3","riotIdTagline":"TAG01","summonerName":"","perks":{"styles":[{"style":0,"selections":[{"perk":0},{"perk":0},{"perk":0},{"perk":0}]},{"style":0,"selections":[{"perk":0},{"perk":0}]}]}},{"participantId":4,"teamId":100,"championId":17,"champLevel":18,"kills":15,"deaths":12,"assists":30,"win":true,"totalMinionsKilled":59,"neutralMinionsKilled":0,"goldEarned":21948,"totalDamageDealtToChampions":61950,"spell1Id":4,"spell2Id":32,"item0":3118,"item1":3158,"item2":6653,"item3":2503,"item4":3116,"item5":3040,"item6":220013,"playerAugment1":1211,"playerAugment2":1045,"playerAugment3":3118,"playerAugment4":1068,"playerAugment5":0,"playerAugment6":0,"puuid":"sample-puuid-4","summonerId":1000000003,"riotIdGameName":"SamplePlayer4","riotIdTagline":"TAG01","summonerName":"","perks":{"styles":[{"style":0,"selections":[{"perk":0},{"perk":0},{"perk":0},{"perk":0}]},{"style":0,"selections":[{"perk":0},{"perk":0}]}]}},{"participantId":5,"teamId":100,"championId":350,"champLevel":18,"kills":5,"deaths":6,"assists":60,"win":true,"totalMinionsKilled":20,"neutralMinionsKilled":0,"goldEarned":21221,"totalDamageDealtToChampions":39622,"spell1Id":4,"spell2Id":32,"item0":6655,"item1":3107,"item2":3089,"item3":6617,"item4":3504,"item5":4645,"item6":220013,"playerAugment1":2100,"playerAugment2":1015,"playerAugment3":1420,"playerAugment4":1151,"playerAugment5":0,"playerAugment6":0,"puuid":"sample-puuid-5","summonerId":1000000004,"riotIdGameName":"SamplePlayer5","riotIdTagline":"TAG01","summonerName":"","perks":{"styles":[{"style":0,"selections":[{"perk":0},{"perk":0},{"perk":0},{"perk":0}]},{"style":0,"selections":[{"perk":0},{"perk":0}]}]}},{"participantId":6,"teamId":200,"championId":875,"champLevel":18,"kills":14,"deaths":14,"assists":28,"win":false,"totalMinionsKilled":70,"neutralMinionsKilled":0,"goldEarned":22689,"totalDamageDealtToChampions":144102,"spell1Id":32,"spell2Id":4,"item0":223069,"item1":3084,"item2":3083,"item3":2501,"item4":2517,"item5":2502,"item6":220013,"playerAugment1":2102,"playerAugment2":1361,"playerAugment3":3263,"playerAugment4":1353,"playerAugment5":0,"playerAugment6":0,"puuid":"sample-puuid-6","summonerId":1000000005,"riotIdGameName":"SamplePlayer6","riotIdTagline":"TAG01","summonerName":"","perks":{"styles":[{"style":0,"selections":[{"perk":0},{"perk":0},{"perk":0},{"perk":0}]},{"style":0,"selections":[{"perk":0},{"perk":0}]}]}},{"participantId":7,"teamId":200,"championId":27,"champLevel":18,"kills":6,"deaths":15,"assists":35,"win":false,"totalMinionsKilled":91,"neutralMinionsKilled":0,"goldEarned":21257,"totalDamageDealtToChampions":58693,"spell1Id":32,"spell2Id":6,"item0":6653,"item1":4401,"item2":3742,"item3":3009,"item4":6657,"item5":3116,"item6":220013,"playerAugment1":3129,"playerAugment2":1062,"playerAugment3":3263,"playerAugment4":1238,"playerAugment5":0,"playerAugment6":0,"puuid":"sample-puuid-7","summonerId":1000000006,"riotIdGameName":"SamplePlayer7","riotIdTagline":"TAG01","summonerName":"","perks":{"styles":[{"style":0,"selections":[{"perk":0},{"perk":0},{"perk":0},{"perk":0}]},{"style":0,"selections":[{"perk":0},{"perk":0}]}]}},{"participantId":8,"teamId":200,"championId":30,"champLevel":18,"kills":16,"deaths":21,"assists":23,"win":false,"totalMinionsKilled":57,"neutralMinionsKilled":0,"goldEarned":23291,"totalDamageDealtToChampions":99012,"spell1Id":4,"spell2Id":32,"item0":3135,"item1":3020,"item2":6653,"item3":3118,"item4":4645,"item5":3089,"item6":0,"playerAugment1":1390,"playerAugment2":1053,"playerAugment3":1084,"playerAugment4":3118,"playerAugment5":0,"playerAugment6":0,"puuid":"sample-puuid-8","summonerId":1000000007,"riotIdGameName":"SamplePlayer8","riotIdTagline":"TAG01","summonerName":"","perks":{"styles":[{"style":0,"selections":[{"perk":0},{"perk":0},{"perk":0},{"perk":0}]},{"style":0,"selections":[{"perk":0},{"perk":0}]}]}},{"participantId":9,"teamId":200,"championId":36,"champLevel":18,"kills":4,"deaths":9,"assists":22,"win":false,"totalMinionsKilled":14,"neutralMinionsKilled":0,"goldEarned":18653,"totalDamageDealtToChampions":34838,"spell1Id":32,"spell2Id":4,"item0":3084,"item1":3083,"item2":3065,"item3":3009,"item4":3075,"item5":1031,"item6":2052,"playerAugment1":3263,"playerAugment2":1344,"playerAugment3":2096,"playerAugment4":1002,"playerAugment5":0,"playerAugment6":0,"puuid":"sample-puuid-9","summonerId":1000000008,"riotIdGameName":"SamplePlayer9","riotIdTagline":"TAG01","summonerName":"","perks":{"styles":[{"style":0,"selections":[{"perk":0},{"perk":0},{"perk":0},{"perk":0}]},{"style":0,"selections":[{"perk":0},{"perk":0}]}]}},{"participantId":10,"teamId":200,"championId":61,"champLevel":18,"kills":9,"deaths":15,"assists":27,"win":false,"totalMinionsKilled":59,"neutralMinionsKilled":0,"goldEarned":20677,"totalDamageDealtToChampions":44667,"spell1Id":6,"spell2Id":4,"item0":6657,"item1":6655,"item2":3089,"item3":6653,"item4":3135,"item5":3020,"item6":220013,"playerAugment1":3116,"playerAugment2":2087,"playerAugment3":1103,"playerAugment4":2132,"playerAugment5":0,"playerAugment6":0,"puuid":"sample-puuid-10","summonerId":1000000009,"riotIdGameName":"SamplePlayer10","riotIdTagline":"TAG01","summonerName":"","perks":{"styles":[{"style":0,"selections":[{"perk":0},{"perk":0},{"perk":0},{"perk":0}]},{"style":0,"selections":[{"perk":0},{"perk":0}]}]}}],"queueId":2400,"teams":[{"teamId":100,"win":true,"objectives":{"baron":{"first":false,"kills":0},"dragon":{"first":false,"kills":0},"tower":{"first":false,"kills":3},"inhibitor":{"first":false,"kills":1},"riftHerald":{"first":false,"kills":0}}},{"teamId":200,"win":false,"objectives":{"baron":{"first":false,"kills":0},"dragon":{"first":false,"kills":0},"tower":{"first":true,"kills":2},"inhibitor":{"first":true,"kills":1},"riftHerald":{"first":false,"kills":0}}}]}}"#;

    fn sgp_summary(sample: &str) -> serde_json::Value {
        serde_json::from_str(sample).unwrap()
    }

    /// 构造 SGP 对局详情查询测试用客户端（仅构建 HTTP 客户端，不发起请求）
    fn sgp_client(port: u16, server: Option<&str>) -> LcuClient {
        LcuClient::new(1234, port, "mock".to_string(), server.map(str::to_string)).unwrap()
    }

    #[test]
    fn parse_sgp_game_detail_maps_summoners_rift_summary() {
        let mut assets = GameDataAssets::default();
        assets
            .spells
            .insert(4, "/lol-game-data/assets/spell/SummonerFlash.png".into());
        assets
            .runes
            .insert(8439, "/lol-game-data/assets/rune/8439.png".into());
        assets
            .items
            .insert(2031, "/lol-game-data/assets/items/2031.png".into());

        let detail = parse_sgp_game_detail(&sgp_summary(SGP_SUMMARY_SR_430), &assets).unwrap();

        // 对局元信息：队列名 / 地图名 / 时长格式与 LCU 路径一致
        assert_eq!(detail.game_id, 11584054447);
        assert_eq!(detail.queue_id, 430);
        assert_eq!(detail.map_id, 11);
        assert_eq!(detail.queue_name, "匹配模式");
        assert_eq!(detail.map_name, "召唤师峡谷");
        assert_eq!(detail.duration, "28:37");
        assert_eq!(detail.game_creation, 1797604433109);
        assert!(!detail.date.is_empty());

        // 10 人按 teamId 100 / 200 分成 5 + 5
        assert_eq!(detail.blue.players.len(), 5);
        assert_eq!(detail.red.players.len(), 5);
        assert!(detail.blue.players.iter().all(|p| p.team_id == 100));
        assert!(detail.red.players.iter().all(|p| p.team_id == 200));

        // 队伍胜负取 teams[].win，objectives.*.kills 映射到各目标击杀，kills 为队员击杀合计
        assert!(!detail.win);
        assert!(!detail.blue.win);
        assert!(detail.red.win);
        assert_eq!(detail.blue.kills, 27);
        assert_eq!(detail.blue.tower_kills, 3);
        assert_eq!(detail.blue.inhibitor_kills, 0);
        assert_eq!(detail.blue.baron_kills, 0);
        assert_eq!(detail.blue.dragon_kills, 1);
        assert_eq!(detail.blue.rift_herald_kills, 1);
        assert_eq!(detail.red.kills, 42);
        assert_eq!(detail.red.tower_kills, 8);
        assert_eq!(detail.red.inhibitor_kills, 2);
        assert_eq!(detail.red.baron_kills, 1);
        assert_eq!(detail.red.dragon_kills, 3);
        assert_eq!(detail.red.rift_herald_kills, 0);

        // 1 号玩家：身份、KDA / 等级 / cs / 金币 / 伤害、召唤师技能、基石符文、装备与饰品
        let p1 = &detail.blue.players[0];
        assert_eq!(p1.participant_id, 1);
        assert_eq!(p1.champion_id, 111);
        assert_eq!(p1.name, "SamplePlayer1#TAG01");
        assert_eq!(p1.puuid, "sample-puuid-1");
        assert_eq!(p1.summoner_id, 1000000000);
        assert_eq!((p1.kills, p1.deaths, p1.assists), (0, 12, 12));
        assert_eq!(p1.level, 13);
        assert_eq!(p1.cs, 37);
        assert_eq!(p1.gold, 7528);
        assert_eq!(p1.damage, 5630);
        assert!(!p1.win);
        assert_eq!((p1.spell1_id, p1.spell2_id), (4, 14));
        assert_eq!(p1.rune_id, 8439);
        assert_eq!(p1.item_ids, vec![2031, 3190, 3869, 3047, 3075, 1033]);
        assert_eq!(p1.ward_item_id, Some(3364));
        assert!(p1.augment_ids.is_empty());
        assert_eq!(
            p1.champion_icon_url,
            "/lol-game-data/assets/v1/champion-icons/111.png"
        );
        // 图标 URL：优先资源映射，缺失时回退 LCU 默认路径或空串（与 LCU 路径一致）
        assert_eq!(
            p1.spell1_icon_url,
            "/lol-game-data/assets/spell/SummonerFlash.png"
        );
        assert_eq!(p1.spell2_icon_url, "");
        assert_eq!(p1.rune_icon_url, "/lol-game-data/assets/rune/8439.png");
        assert_eq!(p1.item_icon_urls[0], "/lol-game-data/assets/items/2031.png");
        assert_eq!(
            p1.item_icon_urls[1],
            "/lol-game-data/assets/v1/item-icons/3190.png"
        );
        assert_eq!(
            p1.ward_icon_url,
            "/lol-game-data/assets/v1/item-icons/3364.png"
        );

        // cs = totalMinionsKilled + neutralMinionsKilled
        let p2 = &detail.blue.players[1];
        assert_eq!(p2.cs, 152);
        assert_eq!(p2.rune_id, 9923);

        // item0..5 中的 0 保持为空位
        let p4 = &detail.blue.players[3];
        assert_eq!(p4.item_ids, vec![1086, 6665, 3087, 3124, 3302, 0]);
        assert_eq!(p4.cs, 221);
        assert_eq!(p4.item_icon_urls[5], "");
        assert_eq!(p4.ward_item_id, Some(3340));

        // 红队（teamId 200）玩家
        let p6 = &detail.red.players[0];
        assert_eq!(p6.participant_id, 6);
        assert_eq!(p6.champion_id, 84);
        assert_eq!(p6.name, "SamplePlayer6#TAG01");
        assert_eq!(p6.puuid, "sample-puuid-6");
        assert_eq!(p6.summoner_id, 1000000005);
        assert_eq!((p6.kills, p6.deaths, p6.assists), (8, 8, 8));
        assert_eq!(p6.level, 17);
        assert_eq!(p6.cs, 196);
        assert_eq!(p6.gold, 13563);
        assert_eq!(p6.damage, 30182);
        assert!(p6.win);
        assert_eq!((p6.spell1_id, p6.spell2_id), (14, 4));
        assert_eq!(p6.rune_id, 8112);
        assert_eq!(p6.ward_item_id, Some(3364));
        assert_eq!(detail.red.players[4].name, "SamplePlayer10#TAG01");
        assert_eq!(detail.red.players[4].rune_id, 8005);
    }

    #[test]
    fn parse_sgp_game_detail_maps_hexkill_summary_augments() {
        let mut assets = GameDataAssets::default();
        assets.augments.insert(
            3078,
            CherryAugmentDetail {
                id: 3078,
                name: "示例海克斯强化".into(),
                icon_path: "/fe/lol-loot/aug_3078.png".into(),
            },
        );

        let detail = parse_sgp_game_detail(&sgp_summary(SGP_SUMMARY_HEX_2400), &assets).unwrap();

        assert_eq!(detail.game_id, 11567336151);
        assert_eq!(detail.queue_id, 2400);
        assert_eq!(detail.map_id, 12);
        assert_eq!(detail.queue_name, "海克斯大乱斗");
        assert_eq!(detail.map_name, "嚎哭深渊");
        assert_eq!(detail.duration, "22:53");
        assert!(detail.win);
        assert!(detail.blue.win);
        assert!(!detail.red.win);
        assert_eq!(detail.blue.players.len(), 5);
        assert_eq!(detail.red.players.len(), 5);

        // 嚎哭深渊只有推塔 / 水晶目标，龙 / 男爵 / 峡谷先锋均为 0
        assert_eq!(detail.blue.tower_kills, 3);
        assert_eq!(detail.blue.inhibitor_kills, 1);
        assert_eq!(detail.red.tower_kills, 2);
        assert_eq!(detail.red.inhibitor_kills, 1);
        for team in [&detail.blue, &detail.red] {
            assert_eq!(
                team.baron_kills + team.dragon_kills + team.rift_herald_kills,
                0
            );
        }

        // 每人解析出 4 个非零海克斯，且基石符文为 0
        for p in detail.blue.players.iter().chain(&detail.red.players) {
            assert_eq!(p.augment_ids.len(), 4, "玩家 {} 海克斯数量异常", p.name);
            assert_eq!(p.augment_names.len(), 4);
            assert_eq!(p.augment_icon_urls.len(), 4);
            assert!(p.augment_ids.iter().all(|id| *id != 0));
            assert_eq!(p.rune_id, 0);
            assert_eq!(p.rune_icon_url, "");
            assert!(p.name.ends_with("#TAG01"));
        }

        let p1 = &detail.blue.players[0];
        assert_eq!(p1.name, "SamplePlayer1#TAG01");
        assert_eq!(p1.puuid, "sample-puuid-1");
        assert_eq!(p1.summoner_id, 1000000000);
        assert_eq!(p1.champion_id, 55);
        assert_eq!((p1.kills, p1.deaths, p1.assists), (24, 13, 25));
        assert_eq!(p1.level, 18);
        assert_eq!(p1.cs, 80);
        assert_eq!(p1.gold, 23660);
        assert_eq!(p1.damage, 94570);
        assert!(p1.win);
        assert_eq!((p1.spell1_id, p1.spell2_id), (32, 4));
        assert_eq!(p1.item_ids, vec![3153, 3146, 3302, 6672, 6333, 3091]);
        assert_eq!(p1.augment_ids, vec![3078, 1310, 1238, 3086]);
        // 海克斯名称与图标：优先资源映射，缺失时回退占位（与 LCU 路径一致）
        assert_eq!(p1.augment_names[0], "示例海克斯强化");
        assert_eq!(p1.augment_icon_urls[0], "/fe/lol-loot/aug_3078.png");
        assert_eq!(p1.augment_names[1], "海克斯强化");
        assert_eq!(p1.augment_icon_urls[1], "");

        // item6 > 0 为饰品，为 0 则没有饰品
        assert_eq!(p1.ward_item_id, Some(220013));
        assert_eq!(
            p1.ward_icon_url,
            "/lol-game-data/assets/v1/item-icons/220013.png"
        );
        assert_eq!(detail.red.players[2].ward_item_id, None);
        assert_eq!(detail.red.players[2].ward_icon_url, "");
        assert_eq!(detail.red.players[3].ward_item_id, Some(2052));
    }

    #[test]
    fn parse_sgp_game_detail_accepts_wrapped_and_bare_payloads() {
        let assets = GameDataAssets::default();
        let wrapped = sgp_summary(SGP_SUMMARY_SR_430);
        let bare = wrapped["json"].clone();

        let from_wrapped = parse_sgp_game_detail(&wrapped, &assets).unwrap();
        let from_bare = parse_sgp_game_detail(&bare, &assets).unwrap();
        assert_eq!(
            serde_json::to_value(&from_wrapped).unwrap(),
            serde_json::to_value(&from_bare).unwrap()
        );
    }

    #[test]
    fn parse_sgp_game_detail_rejects_missing_json_or_non_array_collections() {
        let assets = GameDataAssets::default();
        let err = |val: serde_json::Value| {
            parse_sgp_game_detail(&val, &assets).expect_err("缺少对局数据时应返回 Err")
        };

        // 没有 `json` 包裹，裸对象里也没有 participants / teams
        assert_eq!(
            err(json!({ "metadata": { "data_version": "2" } })),
            "SGP 对局详情响应缺少 participants 数组"
        );
        assert_eq!(
            err(json!({ "json": { "gameId": 1, "participants": [] } })),
            "SGP 对局详情响应缺少 teams 数组"
        );
        // participants / teams 不是数组，或 `json` / 整个载荷不是对象
        assert!(parse_sgp_game_detail(
            &json!({ "json": { "participants": {}, "teams": [] } }),
            &assets
        )
        .is_err());
        assert!(parse_sgp_game_detail(
            &json!({ "json": { "participants": [], "teams": "100" } }),
            &assets
        )
        .is_err());
        assert!(parse_sgp_game_detail(&json!({ "json": null }), &assets).is_err());
        assert!(parse_sgp_game_detail(&json!(null), &assets).is_err());
        assert!(parse_sgp_game_detail(&json!("pong"), &assets).is_err());
    }

    #[test]
    fn parse_sgp_game_detail_tolerates_missing_fields_and_falls_back_names() {
        let val = json!({
            "json": {
                "gameId": 7,
                "queueId": 430,
                "participants": [
                    // 没有 Riot ID：回退 summonerName；类型不符的统计按 0 处理
                    json!({
                        "participantId": 1,
                        "teamId": 100,
                        "championId": 1,
                        "riotIdGameName": "",
                        "riotIdTagline": "",
                        "summonerName": "旧昵称",
                        "kills": "bad",
                        "win": true
                    }),
                    // 名字全缺：回退 玩家{participantId}；召唤师技能回退 summoner{n}Id
                    json!({
                        "participantId": 2,
                        "teamId": 100,
                        "championId": 2,
                        "riotIdGameName": "",
                        "summonerName": "",
                        "summoner1Id": 11,
                        "summoner2Id": 4
                    }),
                    // 只有 Riot ID 游戏名、没有 tagline：不带 #tagline
                    json!({
                        "participantId": 3,
                        "teamId": 200,
                        "championId": 3,
                        "riotIdGameName": "OnlyName",
                        "riotIdTagline": "",
                        "win": true
                    })
                ],
                "teams": [
                    { "teamId": 100, "win": false },
                    { "teamId": 200 }
                ]
            }
        });

        let detail = parse_sgp_game_detail(&val, &GameDataAssets::default()).unwrap();

        // mapId 缺失时与 LCU 路径一样默认 11；时长 / 创建时间缺失时为 0
        assert_eq!(detail.map_id, 11);
        assert_eq!(detail.map_name, "召唤师峡谷");
        assert_eq!(detail.duration, "0:00");
        assert!(detail.date.is_empty());

        let p1 = &detail.blue.players[0];
        assert_eq!(p1.name, "旧昵称");
        assert_eq!(p1.puuid, "");
        assert_eq!(p1.summoner_id, 0);
        assert_eq!(
            (p1.kills, p1.deaths, p1.assists, p1.cs, p1.gold, p1.damage, p1.level),
            (0, 0, 0, 0, 0, 0, 0)
        );
        assert!(p1.win);
        assert_eq!(p1.spell1_id, 0);
        assert_eq!(p1.spell2_id, 0);
        assert_eq!(p1.rune_id, 0);
        assert_eq!(p1.item_ids, vec![0; 6]);
        assert!(p1.ward_item_id.is_none());
        assert!(p1.augment_ids.is_empty());

        let p2 = &detail.blue.players[1];
        assert_eq!(p2.name, "玩家2");
        assert_eq!((p2.spell1_id, p2.spell2_id), (11, 4));

        assert_eq!(detail.red.players[0].name, "OnlyName");

        // 队伍自带 win 时以队伍为准；缺失时回退队员胜负。objectives 缺失按 0 处理
        assert!(!detail.blue.win);
        assert!(detail.red.win);
        assert_eq!(detail.blue.tower_kills, 0);
        assert_eq!(detail.red.dragon_kills, 0);
    }

    #[tokio::test]
    async fn fetch_game_detail_sgp_rejects_unsupported_server_before_any_request() {
        let assets = GameDataAssets::default();
        for server in [None, Some("KR")] {
            for sgp_only in [true, false] {
                // 端口 2999 在 SGP 令牌缓存中不存在（sgp.rs 的缓存测试只用 54321/54322）：
                // 实现若先去取令牌，错误信息会是 "获取 SGP token 失败: ..." 或 "SGP 缓存令牌不可用或已过期"
                let err = fetch_game_detail_sgp(&sgp_client(2999, server), 1, &assets, sgp_only)
                    .await
                    .expect_err("大区缺失或非腾讯国服时应返回 Err");
                assert_eq!(err, "当前大区不支持 SGP 查询");
            }
        }
    }

    #[test]
    fn test_parse_real_fixture_top_solo() {
        let fixture_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata")
            .join("match")
            .join("real")
            .join("top-solo.json");

        if let Ok(content) = std::fs::read_to_string(&fixture_path) {
            let val: serde_json::Value = serde_json::from_str(&content).unwrap();
            let game_val = &val["games"]["games"][0];
            let raw: RawGameDetail = serde_json::from_value(game_val.clone()).unwrap();

            let assets = GameDataAssets::default();
            let detail = raw.to_game_detail(&assets);

            assert_eq!(detail.game_id, 11395344574);
            assert_eq!(detail.queue_id, 430);
            assert_eq!(detail.map_name, "召唤师峡谷");
            assert_eq!(detail.blue.players.len(), 1);
            assert_eq!(detail.blue.players[0].champion_id, 17);
            assert_eq!(detail.blue.players[0].kills, 1);
            assert_eq!(detail.blue.players[0].deaths, 5);
            assert_eq!(detail.blue.players[0].assists, 6);
        }
    }
}
