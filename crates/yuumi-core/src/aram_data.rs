//! 海克斯大乱斗（队列 2400）数据客户端
//!
//! 对照 YuumiX `YuumiX.Core/Features/AramData/AramDataClient.cs`：从 myWebAPI
//! （`/api/lol/aram-data/files`）按 `dataVersion` 把英雄榜 / 装备 / 海克斯 / 英雄分片同步到
//! 本地 `aram-cache/versions/<版本>/`，指针文件 `current.json` 记录当前版本。
//! 打开推荐窗口时先读本地缓存秒开，再比对远端版本，有新版才重新下载。
//!
//! 磁盘目录结构与 YuumiX 一致；同一版本内文件内容不可变，完整性以清单里的 `byteSize` 为准。

use futures_util::stream::{self, StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use crate::opgg::ProxyConfig;

/// 默认数据源（对照 YuumiX `GeneralConfig.DefaultAramDataApiUrl`）
pub const DEFAULT_ARAM_DATA_API_URL: &str = "https://lol.ikim.nyc.mn/";

/// 本地缓存可用所需的最小文件集；服务端清单为空时也按这份列表下载
const REQUIRED_BASE_FILES: &[&str] = &[
    "champions.json",
    "items.json",
    "augments.json",
    "champion-shards/index.json",
];

/// 文件下载并发数（对照 C# `SemaphoreSlim(3, 3)`）
const SYNC_CONCURRENCY: usize = 3;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

// ─── 归一化输出模型（供界面直接消费）──

/// 英雄榜条目
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AramChampionSummary {
    pub id: i32,
    pub name: String,
    /// 称号
    pub title: String,
    /// 英文别名（如 "TahmKench"），供搜索匹配
    pub alias: String,
    /// 胜率 / 登场率：0.0~1.0 的原始比例，缺值保持 0
    pub win_rate: f64,
    pub pick_rate: f64,
    pub tier: Option<i32>,
}

/// 装备资料
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AramItemInfo {
    pub id: i32,
    pub name: String,
    pub description: String,
    pub icon_url: Option<String>,
}

/// 海克斯强化资料；`rarity` 已归一化为「白银 / 黄金 / 棱彩」
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AramAugmentInfo {
    pub id: i32,
    pub name: String,
    pub rarity: String,
    pub description: String,
    pub icon_url: Option<String>,
}

/// 一组同时出的装备及其统计
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AramItemGroup {
    pub item_ids: Vec<i32>,
    pub games: i64,
    pub win_rate: f64,
    pub pick_rate: f64,
}

/// 一条出装路线
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AramChampionBuild {
    pub role: String,
    pub tier: String,
    pub games: i64,
    pub win_rate: f64,
    pub pick_rate: f64,
    pub starting_items: Vec<AramItemGroup>,
    pub core_items: Vec<AramItemGroup>,
    pub full_items: Vec<AramItemGroup>,
    pub situational_item_ids: Vec<i32>,
    /// 路线名：取自 `name` / `title` / `label`，缺省时由 `tags` 拼接
    pub build_label: Option<String>,
}

/// 某英雄的单个海克斯强化统计
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AramChampionAugmentStat {
    pub augment_id: i32,
    pub name: String,
    pub rarity: String,
    pub tier: Option<i32>,
    pub win_rate: f64,
    pub pick_rate: f64,
    pub games: i64,
    pub icon_url: Option<String>,
}

/// 英雄详情：出装路线 + 海克斯强化统计
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AramChampionDetail {
    pub champion: AramChampionSummary,
    pub builds: Vec<AramChampionBuild>,
    pub augments: Vec<AramChampionAugmentStat>,
}

/// 已载入的数据集（4 份基础文件解析后的全量字典）
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AramLoadedDataset {
    pub base_url: String,
    pub data_version: String,
    pub game_patch: Option<String>,
    pub champions: Vec<AramChampionSummary>,
    pub items: HashMap<i32, AramItemInfo>,
    pub augments: HashMap<i32, AramAugmentInfo>,
    /// 英雄 ID → 所在分片的相对路径
    pub champion_shard_map: HashMap<i32, String>,
    /// 是否直接取自本地缓存（未发生下载）
    pub from_local_cache: bool,
}

// ─── 原始载荷模型（按线上 schema 定型，字段缺省兜底）──

/// 清单里的单个文件：相对路径与未压缩字节数
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RemoteFile {
    #[serde(alias = "path")]
    pub file_path: String,
    pub byte_size: i64,
}

/// 版本清单（`GET /api/lol/aram-data/files` 的 `data` 载荷）
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AramFilesMeta {
    pub data_version: String,
    pub game_patch: Option<String>,
    pub files: Vec<RemoteFile>,
}

/// 统计块：样本量与梯度在上游缺数据时为 `null`
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct StatBlock {
    tier: Option<i64>,
    #[serde(alias = "num_games")]
    games: Option<i64>,
    #[serde(alias = "win_rate")]
    win_rate: Option<f64>,
    #[serde(alias = "pick_rate")]
    pick_rate: Option<f64>,
}

/// 列表类文件的统一信封：`{ ..., data: [...] }`。
/// `data` 缺省或为 null 时按空列表处理（泛型结构体上不使用 `#[serde(default)]`，避免派生给 `T` 加多余约束）
#[derive(Debug, Deserialize)]
struct ListEnvelope<T> {
    data: Option<Vec<T>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawChampion {
    #[serde(alias = "championId")]
    id: Option<i64>,
    #[serde(alias = "nameCN", alias = "displayName")]
    name: String,
    alias: String,
    title: String,
    stats: Option<StatBlock>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawItem {
    id: Option<i64>,
    name: String,
    description: String,
    #[serde(alias = "iconPath", alias = "icon")]
    icon_url: Option<String>,
}

/// 稀有度既可能是数字（0/1/2）也可能是字符串名
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum NumberOrString {
    Number(i64),
    String(String),
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawAugment {
    id: Option<i64>,
    name: String,
    rarity: Option<NumberOrString>,
    rarity_name: Option<String>,
    description: String,
    #[serde(alias = "iconPath", alias = "icon")]
    icon_url: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawShard {
    champion_ids: Vec<i64>,
    path: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawShardIndex {
    shards: Vec<RawShard>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawItemGroup {
    #[serde(alias = "items")]
    item_ids: Vec<i64>,
    games: Option<i64>,
    #[serde(alias = "win_rate")]
    win_rate: Option<f64>,
    #[serde(alias = "pick_rate")]
    pick_rate: Option<f64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawSituationalItem {
    #[serde(alias = "itemId")]
    id: Option<i64>,
    item_ids: Vec<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawBuild {
    role: String,
    tier: String,
    name: String,
    title: String,
    label: String,
    /// 路线标签：字符串数组，或「标签键 → 文案」对象
    tags: Option<Value>,
    stats: Option<StatBlock>,
    starting_items: Vec<RawItemGroup>,
    core_items: Vec<RawItemGroup>,
    full_items: Vec<RawItemGroup>,
    situational_items: Vec<RawSituationalItem>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawChampionAugment {
    #[serde(alias = "augmentId")]
    id: Option<i64>,
    name: String,
    rarity: Option<NumberOrString>,
    rarity_name: Option<String>,
    #[serde(alias = "iconPath", alias = "icon")]
    icon_url: Option<String>,
    stats: Option<StatBlock>,
}

/// 分片内单个英雄的条目（只建模界面消费的字段）
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawShardChampion {
    builds: Vec<RawBuild>,
    augments: Vec<RawChampionAugment>,
}

/// 本地缓存指针 `current.json`
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct LocalPointer {
    #[serde(default = "default_pointer_base_url")]
    base_url: String,
    data_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    game_patch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    updated_at: Option<String>,
}

fn default_pointer_base_url() -> String {
    "http://localhost:3456".into()
}

// ─── 解析（纯函数）──

/// 配置里的数据源地址为空时回落默认值，并去掉首尾空白
pub fn resolve_api_url(configured: &str) -> String {
    match configured.trim() {
        "" => DEFAULT_ARAM_DATA_API_URL.to_string(),
        url => url.to_string(),
    }
}

/// 校验并规范化服务端地址：仅接受绝对 http / https 地址，返回去掉末尾斜杠的字符串
fn normalize_base_url(base_url: &str) -> Result<String, String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    let valid = url::Url::parse(trimmed).is_ok_and(|url| matches!(url.scheme(), "http" | "https"));
    if !valid {
        return Err("请输入有效的 http:// 或 https:// 服务器地址。".into());
    }
    Ok(trimmed.to_string())
}

/// 版本号会作为缓存目录名，拒绝路径分隔符与上级引用
fn sanitize_version(version: &str) -> Result<String, String> {
    let cleaned = version.trim();
    if cleaned.is_empty()
        || cleaned.contains('/')
        || cleaned.contains('\\')
        || cleaned.contains("..")
    {
        return Err(format!("非法 dataVersion：{version}"));
    }
    Ok(cleaned.to_string())
}

/// 把清单里的相对路径解析为版本目录下的本地路径，拒绝绝对路径、盘符路径与 `..` 越界
fn resolve_safe_path(version_dir: &Path, logical_path: &str) -> Result<PathBuf, String> {
    let normalized = logical_path.replace('\\', "/").trim().to_string();
    // 盘符前缀（"C:x"）与 UNC 路径经分隔符归一后分别落在「含冒号的段」与「以 / 开头」两条规则里
    let valid = !normalized.is_empty()
        && !normalized.starts_with('/')
        && !Path::new(&normalized).has_root()
        && normalized.split('/').all(|segment| {
            !segment.trim().is_empty()
                && segment != "."
                && segment != ".."
                && !segment.contains(':')
        });
    if !valid {
        return Err(format!("非法文件路径：{logical_path}"));
    }

    // 目录名由已校验的段拼成，这里再做一次词法包含性校验兜底
    let root = std::path::absolute(version_dir).map_err(|e| e.to_string())?;
    let combined = std::path::absolute(version_dir.join(&normalized)).map_err(|e| e.to_string())?;
    if !combined.starts_with(&root) {
        return Err(format!("路径越界：{logical_path}"));
    }
    Ok(combined)
}

/// 解析清单响应：兼容 `{ data: {...} }` 包装与字段直接位于根对象两种形态
pub fn parse_files_meta(json: &str) -> Result<AramFilesMeta, String> {
    let root: Value = serde_json::from_str(json).map_err(|e| format!("清单 JSON 解析失败: {e}"))?;
    let body = root
        .get("data")
        .filter(|data| data.is_object())
        .unwrap_or(&root);
    let meta: AramFilesMeta =
        serde_json::from_value(body.clone()).map_err(|e| format!("清单载荷解析失败: {e}"))?;
    if meta.data_version.trim().is_empty() {
        return Err("服务端未返回有效的 dataVersion。".into());
    }
    Ok(meta)
}

fn parse_list<T: serde::de::DeserializeOwned>(json: &str, label: &str) -> Result<Vec<T>, String> {
    serde_json::from_str::<ListEnvelope<T>>(json)
        .map(|envelope| envelope.data.unwrap_or_default())
        .map_err(|e| format!("{label} 解析失败: {e}"))
}

/// 梯队缺值时排在最后
fn tier_sort_key(tier: Option<i32>) -> i32 {
    tier.unwrap_or(i32::MAX)
}

/// 浮点比较的稳定兜底（NaN 视为相等）
fn cmp_f64(a: f64, b: f64) -> std::cmp::Ordering {
    a.partial_cmp(&b).unwrap_or(std::cmp::Ordering::Equal)
}

pub fn parse_champions(json: &str) -> Result<Vec<AramChampionSummary>, String> {
    let mut champions: Vec<AramChampionSummary> = parse_list::<RawChampion>(json, "英雄榜")?
        .into_iter()
        .filter_map(|raw| {
            let id = i32::try_from(raw.id?).ok().filter(|id| *id > 0)?;
            let stats = raw.stats.unwrap_or_default();
            Some(AramChampionSummary {
                id,
                name: if raw.name.trim().is_empty() {
                    format!("英雄 {id}")
                } else {
                    raw.name
                },
                alias: raw.alias,
                title: raw.title,
                win_rate: stats.win_rate.unwrap_or(0.0),
                pick_rate: stats.pick_rate.unwrap_or(0.0),
                tier: stats.tier.and_then(|tier| i32::try_from(tier).ok()),
            })
        })
        .collect();
    champions.sort_by(|a, b| {
        tier_sort_key(a.tier)
            .cmp(&tier_sort_key(b.tier))
            .then_with(|| cmp_f64(b.win_rate, a.win_rate))
    });
    Ok(champions)
}

pub fn parse_items(json: &str) -> Result<HashMap<i32, AramItemInfo>, String> {
    let mut items = HashMap::new();
    for raw in parse_list::<RawItem>(json, "装备")? {
        let Some(id) = raw
            .id
            .and_then(|id| i32::try_from(id).ok())
            .filter(|id| *id > 0)
        else {
            continue;
        };
        items.insert(
            id,
            AramItemInfo {
                id,
                name: if raw.name.trim().is_empty() {
                    format!("装备 {id}")
                } else {
                    raw.name
                },
                description: raw.description,
                icon_url: raw
                    .icon_url
                    .filter(|url| !url.trim().is_empty())
                    .or_else(|| Some(item_icon_fallback(id))),
            },
        );
    }
    Ok(items)
}

fn item_icon_fallback(id: i32) -> String {
    format!("https://cdn.dtodo.cn/hextech/item-icons/{id}.png")
}

/// 稀有度归一化（对照 C# `NormalizeRarity`）：优先取字符串名，否则按数值 0/1/2 映射
fn normalize_rarity(name: Option<&str>, raw: Option<&NumberOrString>) -> String {
    let raw_text = match raw {
        Some(NumberOrString::String(text)) => Some(text.as_str()),
        _ => None,
    };
    let textual = name.or(raw_text).filter(|text| !text.trim().is_empty());
    if let Some(text) = textual {
        return match text.to_lowercase().as_str() {
            "ksilver" | "silver" | "0" => "白银".into(),
            "kgold" | "gold" | "1" => "黄金".into(),
            "kprismatic" | "prismatic" | "2" => "棱彩".into(),
            _ => text.to_string(),
        };
    }
    match raw {
        Some(NumberOrString::Number(0)) => "白银".into(),
        Some(NumberOrString::Number(1)) => "黄金".into(),
        Some(NumberOrString::Number(2)) => "棱彩".into(),
        _ => "未知".into(),
    }
}

pub fn parse_augments(json: &str) -> Result<HashMap<i32, AramAugmentInfo>, String> {
    let mut augments = HashMap::new();
    for raw in parse_list::<RawAugment>(json, "海克斯强化")? {
        let Some(id) = raw
            .id
            .and_then(|id| i32::try_from(id).ok())
            .filter(|id| *id > 0)
        else {
            continue;
        };
        augments.insert(
            id,
            AramAugmentInfo {
                id,
                name: if raw.name.trim().is_empty() {
                    format!("强化 {id}")
                } else {
                    raw.name
                },
                rarity: normalize_rarity(raw.rarity_name.as_deref(), raw.rarity.as_ref()),
                description: raw.description,
                icon_url: raw.icon_url.filter(|url| !url.trim().is_empty()),
            },
        );
    }
    Ok(augments)
}

pub fn parse_shard_index(json: &str) -> Result<HashMap<i32, String>, String> {
    let index: RawShardIndex =
        serde_json::from_str(json).map_err(|e| format!("分片索引解析失败: {e}"))?;
    let mut map = HashMap::new();
    for shard in index.shards {
        let path = shard.path.trim();
        if path.is_empty() {
            continue;
        }
        for id in shard
            .champion_ids
            .into_iter()
            .filter_map(|id| i32::try_from(id).ok())
        {
            if id > 0 {
                map.insert(id, path.to_string());
            }
        }
    }
    Ok(map)
}

fn stat_i64(value: Option<i64>) -> i64 {
    value.unwrap_or(0)
}

fn stat_f64(value: Option<f64>) -> f64 {
    value.unwrap_or(0.0)
}

/// 追加去重后的装备 ID
fn push_unique(id: i32, ids: &mut Vec<i32>) {
    if id > 0 && !ids.contains(&id) {
        ids.push(id);
    }
}

fn parse_item_groups(groups: Vec<RawItemGroup>) -> Vec<AramItemGroup> {
    let mut groups: Vec<AramItemGroup> = groups
        .into_iter()
        .filter_map(|group| {
            let item_ids: Vec<i32> = group
                .item_ids
                .into_iter()
                .filter_map(|id| i32::try_from(id).ok())
                .filter(|id| *id > 0)
                .collect();
            if item_ids.is_empty() {
                return None;
            }
            Some(AramItemGroup {
                item_ids,
                games: stat_i64(group.games),
                win_rate: stat_f64(group.win_rate),
                pick_rate: stat_f64(group.pick_rate),
            })
        })
        .collect();
    groups.sort_by(|a, b| {
        b.games
            .cmp(&a.games)
            .then_with(|| cmp_f64(b.win_rate, a.win_rate))
    });
    groups
}

fn extract_build_label(build: &RawBuild) -> Option<String> {
    let direct = [&build.name, &build.title, &build.label]
        .into_iter()
        .map(|text| text.trim())
        .find(|text| !text.is_empty());
    if let Some(direct) = direct {
        return Some(direct.to_string());
    }
    let tag_texts: Vec<String> = match build.tags.as_ref()? {
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_str)
            .map(|text| text.trim())
            .filter(|text| !text.is_empty())
            .map(String::from)
            .collect(),
        Value::Object(map) => map
            .values()
            .filter_map(Value::as_str)
            .map(|text| text.trim())
            .filter(|text| !text.is_empty())
            .map(String::from)
            .collect(),
        _ => Vec::new(),
    };
    if tag_texts.is_empty() {
        return None;
    }
    Some(tag_texts.join(" / "))
}

fn parse_builds(builds: Vec<RawBuild>) -> Vec<AramChampionBuild> {
    builds
        .into_iter()
        .map(|build| {
            // 先取路线标签：下面的字段移动后 build 不再完整
            let build_label = extract_build_label(&build);
            let stats = build.stats.unwrap_or_default();
            let mut situational_item_ids: Vec<i32> = Vec::new();
            for item in &build.situational_items {
                let direct = item
                    .id
                    .and_then(|id| i32::try_from(id).ok())
                    .filter(|id| *id > 0);
                if let Some(id) = direct {
                    push_unique(id, &mut situational_item_ids);
                    continue;
                }
                for sub_id in &item.item_ids {
                    if let Ok(sub_id) = i32::try_from(*sub_id) {
                        push_unique(sub_id, &mut situational_item_ids);
                    }
                }
            }
            AramChampionBuild {
                role: if build.role.trim().is_empty() {
                    "ALL".into()
                } else {
                    build.role
                },
                tier: if build.tier.trim().is_empty() {
                    "-".into()
                } else {
                    build.tier
                },
                games: stat_i64(stats.games),
                win_rate: stat_f64(stats.win_rate),
                pick_rate: stat_f64(stats.pick_rate),
                starting_items: parse_item_groups(build.starting_items),
                core_items: parse_item_groups(build.core_items),
                full_items: parse_item_groups(build.full_items),
                situational_item_ids,
                build_label,
            }
        })
        .collect()
}

fn parse_champion_augments(
    augments: Vec<RawChampionAugment>,
    augment_dict: &HashMap<i32, AramAugmentInfo>,
) -> Vec<AramChampionAugmentStat> {
    let mut stats: Vec<AramChampionAugmentStat> = augments
        .into_iter()
        .filter_map(|augment| {
            let id = i32::try_from(augment.id?).ok().filter(|id| *id > 0)?;
            let info = augment_dict.get(&id);
            let stats = augment.stats.unwrap_or_default();
            Some(AramChampionAugmentStat {
                augment_id: id,
                name: info
                    .map(|info| info.name.clone())
                    .or_else(|| (!augment.name.trim().is_empty()).then_some(augment.name))
                    .unwrap_or_else(|| format!("强化 {id}")),
                rarity: info.map(|info| info.rarity.clone()).unwrap_or_else(|| {
                    normalize_rarity(augment.rarity_name.as_deref(), augment.rarity.as_ref())
                }),
                tier: stats.tier.and_then(|tier| i32::try_from(tier).ok()),
                win_rate: stat_f64(stats.win_rate),
                pick_rate: stat_f64(stats.pick_rate),
                games: stat_i64(stats.games),
                icon_url: info
                    .and_then(|info| info.icon_url.clone())
                    .or(augment.icon_url)
                    .filter(|url| !url.trim().is_empty()),
            })
        })
        .collect();
    stats.sort_by(|a, b| {
        cmp_f64(b.win_rate, a.win_rate)
            .then_with(|| tier_sort_key(a.tier).cmp(&tier_sort_key(b.tier)))
    });
    stats
}

/// 从英雄分片里取出指定英雄的详情；分片中没有该英雄时返回空路线与空强化列表
pub fn parse_champion_detail(
    shard_json: &str,
    champion_id: i32,
    champion: AramChampionSummary,
    augment_dict: &HashMap<i32, AramAugmentInfo>,
) -> Result<AramChampionDetail, String> {
    let root: Value =
        serde_json::from_str(shard_json).map_err(|e| format!("英雄分片解析失败: {e}"))?;
    let empty = || AramChampionDetail {
        champion: champion.clone(),
        builds: Vec::new(),
        augments: Vec::new(),
    };
    let Some(entry) = root
        .get("champions")
        .and_then(|champions| champions.get(champion_id.to_string()))
    else {
        return Ok(empty());
    };
    // 只对目标英雄的条目做定型解析：同分片其他英雄的异常字段不牵连
    let parsed: RawShardChampion = serde_json::from_value(entry.clone())
        .map_err(|e| format!("英雄 {champion_id} 详情解析失败: {e}"))?;
    Ok(AramChampionDetail {
        champion,
        builds: parse_builds(parsed.builds),
        augments: parse_champion_augments(parsed.augments, augment_dict),
    })
}

/// 从版本目录读取 4 份基础文件并解析为数据集
fn load_dataset_from_dir(
    version_dir: &Path,
    base_url: &str,
    data_version: &str,
    game_patch: Option<String>,
    from_local_cache: bool,
) -> Result<AramLoadedDataset, String> {
    let read = |file: &str| -> Result<String, String> {
        let path = resolve_safe_path(version_dir, file)?;
        std::fs::read_to_string(&path)
            .map_err(|e| format!("读取缓存文件失败 {}: {e}", path.display()))
    };
    Ok(AramLoadedDataset {
        base_url: base_url.to_string(),
        data_version: data_version.to_string(),
        game_patch,
        champions: parse_champions(&read("champions.json")?)?,
        items: parse_items(&read("items.json")?)?,
        augments: parse_augments(&read("augments.json")?)?,
        champion_shard_map: parse_shard_index(&read("champion-shards/index.json")?)?,
        from_local_cache,
    })
}

fn is_local_file_complete(path: &Path, expected_bytes: i64) -> bool {
    std::fs::metadata(path)
        .map(|meta| {
            if expected_bytes > 0 {
                i64::try_from(meta.len()).is_ok_and(|len| len == expected_bytes)
            } else {
                meta.len() > 0
            }
        })
        .unwrap_or(false)
}

/// 同目录临时文件 + 重命名替换，避免写一半被读到
fn write_text_atomic(target: &Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp_path = target.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    std::fs::write(&temp_path, content)?;
    std::fs::rename(&temp_path, target)
}

/// 代理语义对照 YuumiX：未启用配置代理时保留系统默认代理，启用时全程走配置地址
fn build_client(proxy: &ProxyConfig) -> reqwest::Client {
    let mut builder = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .gzip(true);
    if proxy.enable && !proxy.addr.is_empty() {
        let url = if proxy.addr.contains("://") {
            proxy.addr.clone()
        } else {
            format!("http://{}", proxy.addr)
        };
        match reqwest::Proxy::all(&url) {
            Ok(configured) => {
                builder = builder.proxy(configured);
                log::info!("[AramData] 请求已配置代理: {url}");
            }
            Err(err) => log::warn!("[AramData] 代理地址无效 {}: {err}", proxy.addr),
        }
    }
    builder.build().unwrap_or_default()
}

async fn get_text(client: &reqwest::Client, url: &str) -> Result<String, String> {
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("请求失败 ({url}): {e}"))?;
    let status = response.status();
    let body = response.text().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        let snippet: String = body.chars().take(200).collect();
        return Err(format!("HTTP {} ({url}): {}", status.as_u16(), snippet));
    }
    Ok(body)
}

/// HTTP 客户端缓存：代理配置变化时重建
struct HttpState {
    proxy: ProxyConfig,
    client: Option<(ProxyConfig, reqwest::Client)>,
}

/// 海克斯大乱斗数据客户端：远端同步 + 本地版本缓存
pub struct AramDataClient {
    cache_root: PathBuf,
    /// 串行化同步流程（异步锁，可跨 await 持有）
    sync_lock: tokio::sync::Mutex<()>,
    /// 已读取的英雄分片原始 JSON（键：`版本|分片路径`），换版本后清空
    shard_cache: Mutex<HashMap<String, Arc<String>>>,
    http: Mutex<HttpState>,
}

static GLOBAL: LazyLock<AramDataClient> =
    LazyLock::new(|| AramDataClient::new(crate::runtime::app_data_dir().join("aram-cache")));

impl AramDataClient {
    pub fn new(cache_root: impl Into<PathBuf>) -> Self {
        Self {
            cache_root: cache_root.into(),
            sync_lock: tokio::sync::Mutex::new(()),
            shard_cache: Mutex::new(HashMap::new()),
            http: Mutex::new(HttpState {
                proxy: ProxyConfig::default(),
                client: None,
            }),
        }
    }

    /// 进程级共享客户端（缓存目录 `%APPDATA%/Yuumi/aram-cache`）
    pub fn global() -> &'static Self {
        &GLOBAL
    }

    /// 更新代理配置；下次请求时若与现用客户端不一致则重建
    pub fn set_proxy(&self, proxy: ProxyConfig) {
        if let Ok(mut state) = self.http.lock() {
            state.proxy = proxy;
        }
    }

    fn http_client(&self) -> reqwest::Client {
        let mut state = self
            .http
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((cached_proxy, client)) = &state.client {
            if *cached_proxy == state.proxy {
                return client.clone();
            }
        }
        let client = build_client(&state.proxy);
        state.client = Some((state.proxy.clone(), client.clone()));
        client
    }

    fn shard_cache(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<String>>> {
        self.shard_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn pointer_path(&self) -> PathBuf {
        self.cache_root.join("current.json")
    }

    fn version_dir(&self, data_version: &str) -> PathBuf {
        self.cache_root.join("versions").join(data_version)
    }

    fn read_pointer(&self) -> Option<LocalPointer> {
        let json = std::fs::read_to_string(self.pointer_path()).ok()?;
        match serde_json::from_str::<LocalPointer>(&json) {
            Ok(pointer) if !pointer.data_version.trim().is_empty() => Some(pointer),
            Ok(_) => None,
            Err(e) => {
                log::warn!("[AramData] 读取本地缓存指针失败: {e}");
                None
            }
        }
    }

    fn write_pointer(&self, pointer: &LocalPointer) -> Result<(), String> {
        let json = serde_json::to_string_pretty(pointer).map_err(|e| e.to_string())?;
        write_text_atomic(&self.pointer_path(), &json)
            .map_err(|e| format!("写入本地缓存指针失败: {e}"))
    }

    async fn load_from_disk(
        &self,
        base_url: &str,
        data_version: &str,
        game_patch: Option<String>,
        from_local_cache: bool,
    ) -> Result<AramLoadedDataset, String> {
        let version_dir = self.version_dir(data_version);
        // 磁盘读取与 JSON 解析放阻塞池，避免占用 Tokio 异步线程；闭包只捕获所有权值
        let base_url = base_url.to_string();
        let data_version = data_version.to_string();
        tokio::task::spawn_blocking(move || {
            load_dataset_from_dir(
                &version_dir,
                &base_url,
                &data_version,
                game_patch,
                from_local_cache,
            )
        })
        .await
        .map_err(|e| format!("后台读取数据集任务失败: {e}"))?
    }

    /// 直接从本地磁盘缓存载入已激活版本（秒开，不走网络）；缓存不完整时返回 `None`
    pub async fn try_load_local_dataset(
        &self,
        preferred_base_url: Option<&str>,
    ) -> Result<Option<AramLoadedDataset>, String> {
        let Some(pointer) = self.read_pointer() else {
            return Ok(None);
        };
        let version_dir = self.version_dir(&pointer.data_version);
        let complete = REQUIRED_BASE_FILES
            .iter()
            .all(|file| resolve_safe_path(&version_dir, file).is_ok_and(|path| path.is_file()));
        if !complete {
            return Ok(None);
        }
        let base_url = preferred_base_url
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(|url| url.trim_end_matches('/').to_string())
            .unwrap_or(pointer.base_url);
        let dataset = self
            .load_from_disk(&base_url, &pointer.data_version, pointer.game_patch, true)
            .await?;
        Ok(Some(dataset))
    }

    /// 检查远端版本：与本地缓存一致且文件完整则直接复用；否则下载清单内全部文件并更新指针
    pub async fn check_and_sync(
        &self,
        base_url: &str,
        force: bool,
    ) -> Result<AramLoadedDataset, String> {
        let base_url = normalize_base_url(base_url)?;
        let _guard = self.sync_lock.lock().await;

        let meta = parse_files_meta(
            &get_text(
                &self.http_client(),
                &format!("{base_url}/api/lol/aram-data/files"),
            )
            .await?,
        )?;
        let version = sanitize_version(&meta.data_version)?;
        let version_dir = self.version_dir(&version);
        let pointer = self.read_pointer();

        let files: Vec<RemoteFile> = if meta.files.is_empty() {
            REQUIRED_BASE_FILES
                .iter()
                .map(|path| RemoteFile {
                    file_path: (*path).to_string(),
                    byte_size: 0,
                })
                .collect()
        } else {
            meta.files
        };
        let local_files: Vec<(PathBuf, i64)> = files
            .iter()
            .map(|file| {
                Ok((
                    resolve_safe_path(&version_dir, &file.file_path)?,
                    file.byte_size,
                ))
            })
            .collect::<Result<_, String>>()?;

        if !force
            && pointer
                .as_ref()
                .is_some_and(|pointer| pointer.data_version == version)
            && local_files
                .iter()
                .all(|(path, size)| is_local_file_complete(path, *size))
        {
            log::info!("[AramData] 本地缓存已是最新版本 {version}，跳过下载");
            return self
                .load_from_disk(&base_url, &version, meta.game_patch, true)
                .await;
        }

        std::fs::create_dir_all(&version_dir)
            .map_err(|e| format!("创建缓存目录失败 {}: {e}", version_dir.display()))?;

        // 下载任务只持有所有权值，便于后台启动路径投递到 Tokio 运行时
        let jobs: Vec<(reqwest::Client, PathBuf, String, i64)> = local_files
            .iter()
            .enumerate()
            .map(|(index, (path, size))| {
                let url = format!(
                    "{base_url}/api/lol/aram-data/files/{}",
                    files[index].file_path.trim_start_matches('/')
                );
                (self.http_client(), path.clone(), url, *size)
            })
            .collect();
        let downloads = jobs.into_iter().map(|(client, path, url, size)| {
            let display = path.display().to_string();
            async move {
                if !force && is_local_file_complete(&path, size) {
                    return Ok(());
                }
                let content = get_text(&client, &url).await?;
                tokio::task::spawn_blocking(move || write_text_atomic(&path, &content))
                    .await
                    .map_err(|e| format!("后台写入任务失败: {e}"))?
                    .map_err(|e| format!("写入缓存文件失败 {display}: {e}"))
            }
        });
        stream::iter(downloads)
            .buffer_unordered(SYNC_CONCURRENCY)
            .try_collect::<()>()
            .await?;

        self.shard_cache().clear();
        self.write_pointer(&LocalPointer {
            base_url: base_url.clone(),
            data_version: version.clone(),
            game_patch: meta.game_patch.clone(),
            updated_at: Some(chrono::Local::now().to_rfc3339()),
        })?;
        log::info!(
            "[AramData] 本地缓存已更新到版本 {version}（{} 个文件）",
            files.len()
        );

        self.load_from_disk(&base_url, &version, meta.game_patch, false)
            .await
    }

    /// 读取指定英雄的出装与海克斯强化详情：分片优先读本地，缺失时按需从远端补拉并落盘
    pub async fn load_champion_detail(
        &self,
        dataset: &AramLoadedDataset,
        champion_id: i32,
    ) -> Result<AramChampionDetail, String> {
        let champion = dataset
            .champions
            .iter()
            .find(|champion| champion.id == champion_id)
            .cloned()
            .unwrap_or_else(|| AramChampionSummary {
                id: champion_id,
                name: format!("英雄 {champion_id}"),
                ..Default::default()
            });
        let Some(shard_path) = dataset.champion_shard_map.get(&champion_id) else {
            return Ok(AramChampionDetail {
                champion,
                builds: Vec::new(),
                augments: Vec::new(),
            });
        };

        let cache_key = format!("{}|{shard_path}", dataset.data_version);
        // 锁守卫在进入 match 前释放：None 分支里还要再次加锁写入
        let cached = self.shard_cache().get(&cache_key).cloned();
        let shard_json = match cached {
            Some(json) => json,
            None => {
                let version_dir = self.version_dir(&sanitize_version(&dataset.data_version)?);
                let local_path = resolve_safe_path(&version_dir, shard_path)?;
                let json = if local_path.is_file() {
                    let display = local_path.display().to_string();
                    tokio::task::spawn_blocking(move || std::fs::read_to_string(&local_path))
                        .await
                        .map_err(|e| format!("后台读取任务失败: {e}"))?
                        .map_err(|e| format!("读取英雄分片失败 {display}: {e}"))?
                } else {
                    let url = format!(
                        "{}/api/lol/aram-data/files/{}",
                        dataset.base_url,
                        shard_path.trim_start_matches('/')
                    );
                    let json = get_text(&self.http_client(), &url).await?;
                    let json_to_write = json.clone();
                    tokio::task::spawn_blocking(move || {
                        write_text_atomic(&local_path, &json_to_write)
                    })
                    .await
                    .map_err(|e| format!("后台写入任务失败: {e}"))?
                    .map_err(|e| format!("写入英雄分片失败: {e}"))?;
                    json
                };
                let json = Arc::new(json);
                self.shard_cache().entry(cache_key).or_insert(json.clone());
                json
            }
        };

        let augment_dict = dataset.augments.clone();
        tokio::task::spawn_blocking(move || {
            parse_champion_detail(&shard_json, champion_id, champion, &augment_dict)
        })
        .await
        .map_err(|e| format!("后台解析任务失败: {e}"))?
    }
}

/// 应用启动时静默检查一次远端版本，有新版则后台更新本地缓存；失败只记日志
pub fn spawn_startup_sync(configured_api_url: &str) {
    let base_url = resolve_api_url(configured_api_url);
    crate::runtime::spawn_background(async move {
        if let Err(e) = AramDataClient::global()
            .check_and_sync(&base_url, false)
            .await
        {
            log::debug!("[AramData] 启动后台版本检测跳过（服务端可能未启动）: {e}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const META_PATH: &str = "/api/lol/aram-data/files";

    fn fixture(relative: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata/aram")
            .join(relative);
        std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("读取 fixture 失败 {}: {e}", path.display()))
    }

    fn real(name: &str) -> String {
        fixture(&format!("real/{name}"))
    }

    fn temp_cache_dir(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("yuumi_aram_{name}_{}_{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// 真实载荷（裁切样本）应全部可解析，且关键字段归一化正确
    #[test]
    fn real_fixtures_deserialize() {
        let champions = parse_champions(&real("champions.json")).unwrap();
        assert_eq!(champions.len(), 6);
        let annie = champions.iter().find(|c| c.id == 1).unwrap();
        assert_eq!(
            (
                annie.name.as_str(),
                annie.title.as_str(),
                annie.alias.as_str()
            ),
            ("安妮", "黑暗之女", "Annie")
        );
        assert_eq!(annie.tier, Some(5));
        assert!((annie.win_rate - 0.4995).abs() < 1e-9);
        // 默认排序：梯队升序，同梯队按胜率降序；wins / games 为 null 不影响解析
        let tiers: Vec<i32> = champions.iter().map(|c| c.tier.unwrap()).collect();
        assert!(tiers.windows(2).all(|pair| pair[0] <= pair[1]));
        let tahm = champions.iter().find(|c| c.id == 223).unwrap();
        assert!((tahm.pick_rate - 0.1468).abs() < 1e-9);

        let items = parse_items(&real("items.json")).unwrap();
        assert_eq!(items.len(), 23);
        let liandry = items.get(&3118).unwrap();
        assert!(!liandry.name.is_empty() && liandry.description.contains('<'));
        assert_eq!(
            liandry.icon_url.as_deref(),
            Some("https://cdn.dtodo.cn/hextech/item-icons/3118.png")
        );

        let augments = parse_augments(&real("augments.json")).unwrap();
        assert_eq!(augments.len(), 6);
        for augment in augments.values() {
            assert!(
                matches!(augment.rarity.as_str(), "白银" | "黄金" | "棱彩"),
                "{}",
                augment.rarity
            );
            assert!(augment
                .icon_url
                .as_deref()
                .is_some_and(|url| url.starts_with("https://cdn.dtodo.cn/")));
        }

        let shard_map = parse_shard_index(&real("champion-shards/index.json")).unwrap();
        assert_eq!(shard_map.len(), 8);
        assert_eq!(
            shard_map.get(&1).map(String::as_str),
            Some("champion-shards/0.json")
        );

        // 按真实目录布局落盘后整份数据集可载入
        let dir = temp_cache_dir("load");
        let version_dir = dir.join("versions/16.23.6");
        std::fs::create_dir_all(version_dir.join("champion-shards")).unwrap();
        for file in REQUIRED_BASE_FILES {
            std::fs::write(version_dir.join(file), real(file)).unwrap();
        }
        let dataset = load_dataset_from_dir(
            &version_dir,
            "https://example.test",
            "16.23.6",
            Some("16.23".into()),
            false,
        )
        .unwrap();
        assert_eq!(
            (
                dataset.champions.len(),
                dataset.items.len(),
                dataset.augments.len()
            ),
            (6, 23, 6)
        );
        assert_eq!(dataset.game_patch.as_deref(), Some("16.23"));
        assert!(!dataset.from_local_cache);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn champion_detail_from_real_shard() {
        let champions = parse_champions(&real("champions.json")).unwrap();
        let augments = parse_augments(&real("augments.json")).unwrap();
        let annie = champions.iter().find(|c| c.id == 1).cloned().unwrap();
        let shard = real("champion-shards/0.json");

        let detail = parse_champion_detail(&shard, 1, annie.clone(), &augments).unwrap();
        assert_eq!(detail.champion, annie);
        assert_eq!(detail.builds.len(), 1);
        let build = &detail.builds[0];
        assert_eq!(build.build_label.as_deref(), Some("ARAM Mayhem"));
        assert_eq!((build.role.as_str(), build.tier.as_str()), ("ALL", "5"));
        // 路线统计全为 null → 归零而不是解析失败
        assert_eq!(
            (build.games, build.win_rate, build.pick_rate),
            (0, 0.0, 0.0)
        );
        assert!(build.starting_items.is_empty() && build.full_items.is_empty());
        assert_eq!(build.core_items[0].item_ids, vec![3118]);
        assert_eq!(build.core_items[0].games, 76477);
        assert!(build
            .core_items
            .windows(2)
            .all(|pair| pair[0].games >= pair[1].games));
        assert!(
            build.situational_item_ids.contains(&3020)
                && build.situational_item_ids.contains(&4646)
        );
        let mut deduped = build.situational_item_ids.clone();
        deduped.sort();
        deduped.dedup();
        assert_eq!(deduped.len(), build.situational_item_ids.len());

        assert_eq!(detail.augments.len(), 8);
        let inventor = detail
            .augments
            .iter()
            .find(|a| a.augment_id == 1002)
            .unwrap();
        // 名称与稀有度取自字典，统计取自分片
        assert_eq!(
            (inventor.name.as_str(), inventor.rarity.as_str()),
            ("尖端发明家", "黄金")
        );
        assert_eq!((inventor.tier, inventor.games), (Some(3), 987));
        assert!((inventor.win_rate - 0.4681).abs() < 1e-9);
        assert!(detail
            .augments
            .windows(2)
            .all(|pair| pair[0].win_rate >= pair[1].win_rate));

        // 分片中不存在的英雄：空路线与空强化
        let placeholder = AramChampionSummary {
            id: 999,
            ..Default::default()
        };
        let missing = parse_champion_detail(&shard, 999, placeholder, &augments).unwrap();
        assert!(missing.builds.is_empty() && missing.augments.is_empty());
        assert!(parse_champion_detail("{", 1, annie, &augments).is_err());
    }

    /// 合成样本：真实数据每个英雄只有 1 条路线，多路线、标签回退与别名字段在此覆盖
    #[test]
    fn synthetic_build_labels_and_augment_aliases() {
        let shard = fixture("synthetic/build-labels.json");
        let empty_dict = HashMap::new();
        let detail =
            parse_champion_detail(&shard, 7, AramChampionSummary::default(), &empty_dict).unwrap();

        let labels: Vec<Option<&str>> = detail
            .builds
            .iter()
            .map(|build| build.build_label.as_deref())
            .collect();
        assert_eq!(
            labels,
            vec![Some("AD 暴击"), Some("AP 爆发 / 法穿"), Some("坦克")]
        );

        let ad = &detail.builds[0];
        assert_eq!(
            (ad.role.as_str(), ad.tier.as_str(), ad.games),
            ("ALL", "1", 120)
        );
        assert_eq!(ad.starting_items[0].item_ids, vec![1083, 2003]);
        // 「items」别名生效，装备组按场次降序
        let cores: Vec<&[i32]> = ad
            .core_items
            .iter()
            .map(|group| group.item_ids.as_slice())
            .collect();
        assert_eq!(cores, vec![&[3031][..], &[3072, 3046][..]]);
        assert_eq!(ad.situational_item_ids, vec![3026, 3156, 3139, 3142]);

        let ap = &detail.builds[1];
        // 空角色 / 空梯队回落默认值，空装备组被丢弃，null 统计归零
        assert_eq!((ap.role.as_str(), ap.tier.as_str()), ("ALL", "-"));
        assert_eq!(ap.core_items.len(), 1);
        assert_eq!((ap.games, ap.win_rate), (0, 0.0));

        // 同胜率按梯队升序；字符串 / 数值两种稀有度、augmentId 别名、非法 ID 跳过
        let ids: Vec<i32> = detail
            .augments
            .iter()
            .map(|augment| augment.augment_id)
            .collect();
        assert_eq!(ids, vec![5003, 5001, 5002]);
        let rarities: Vec<&str> = detail
            .augments
            .iter()
            .map(|augment| augment.rarity.as_str())
            .collect();
        assert_eq!(rarities, vec!["未知", "棱彩", "黄金"]);
        assert_eq!(detail.augments[0].name, "强化 5003");
        assert_eq!(
            (detail.augments[2].games, detail.augments[2].tier),
            (40, Some(2))
        );
    }

    #[test]
    fn files_meta_accepts_wrapped_and_root_envelopes() {
        let meta = parse_files_meta(&real("files-meta.json")).unwrap();
        assert_eq!(meta.data_version, "16.23.6");
        assert_eq!(meta.game_patch.as_deref(), Some("16.23"));
        assert_eq!(meta.files.len(), 6);
        assert_eq!(
            meta.files[0],
            RemoteFile {
                file_path: "augments.json".into(),
                byte_size: 449168
            }
        );

        // 字段直接位于根对象 + 「path」别名
        let root = parse_files_meta(
            r#"{"dataVersion":"1.2.3","gamePatch":"1.2","files":[{"path":"items.json","byteSize":7}]}"#,
        )
        .unwrap();
        assert_eq!(root.data_version, "1.2.3");
        assert_eq!(root.files[0].file_path, "items.json");

        // 失败响应的 data 为 null：等价于缺 dataVersion
        assert!(parse_files_meta(
            r#"{"success":false,"message":"暂无已同步的 ARAM 数据","data":null}"#
        )
        .unwrap_err()
        .contains("dataVersion"));
        assert!(parse_files_meta("not json").is_err());
    }

    #[test]
    fn version_and_path_guards_reject_traversal() {
        assert_eq!(sanitize_version(" 16.23.6 ").unwrap(), "16.23.6");
        for bad in ["", " ", "a/b", "a\\b", "..", "16..23"] {
            assert!(sanitize_version(bad).is_err(), "{bad:?} 应被拒绝");
        }

        let root = Path::new("/cache/versions/1.0");
        assert!(resolve_safe_path(root, "champion-shards/0.json").is_ok());
        assert!(resolve_safe_path(root, "a\\b.json").is_ok());
        for bad in [
            "",
            "  ",
            "/etc/passwd",
            "../x.json",
            "a/../../x.json",
            "C:evil.json",
            "a/./b.json",
            "a//b.json",
        ] {
            assert!(resolve_safe_path(root, bad).is_err(), "{bad:?} 应被拒绝");
        }
        let inside = resolve_safe_path(root, "sub/file.json").unwrap();
        assert!(inside.starts_with(std::path::absolute(root).unwrap()));

        assert_eq!(
            normalize_base_url(" https://example.test/api/ ").unwrap(),
            "https://example.test/api"
        );
        for bad in ["", "example.test", "ftp://example.test", "localhost:3456"] {
            assert!(normalize_base_url(bad).is_err(), "{bad:?} 应被拒绝");
        }
        assert_eq!(resolve_api_url("  "), DEFAULT_ARAM_DATA_API_URL);
        assert_eq!(resolve_api_url(" http://a.b "), "http://a.b");
    }

    /// 最小 HTTP/1.1 mock 服务：按路径返回预置响应并记录命中路径（对照 update.rs 的集成测试写法）
    struct MockServer {
        base_url: String,
        hits: Arc<Mutex<Vec<String>>>,
    }

    impl MockServer {
        fn paths(&self) -> Vec<String> {
            self.hits.lock().unwrap_or_else(|p| p.into_inner()).clone()
        }

        fn clear(&self) {
            self.hits.lock().unwrap_or_else(|p| p.into_inner()).clear();
        }
    }

    async fn mock_server(routes: HashMap<String, (u16, String)>) -> MockServer {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(Mutex::new(Vec::new()));
        let server_hits = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let routes = routes.clone();
                let hits = server_hits.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buffer = [0u8; 1024];
                    // GET 无请求体，读到请求头结束为止
                    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                        let Ok(n) = socket.read(&mut buffer).await else {
                            break;
                        };
                        if n == 0 {
                            break;
                        }
                        request.extend_from_slice(&buffer[..n]);
                    }
                    let text = String::from_utf8_lossy(&request);
                    let path = text.split_whitespace().nth(1).unwrap_or("").to_string();
                    hits.lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push(path.clone());
                    let (status, body) = routes
                        .get(&path)
                        .cloned()
                        .unwrap_or((404, "not found".to_string()));
                    let response = format!(
                        "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        MockServer { base_url, hits }
    }

    /// 按清单格式生成响应，`byteSize` 取响应体真实字节数
    fn files_meta(version: &str, patch: &str, files: &[(&str, String)]) -> String {
        let entries: Vec<String> = files
            .iter()
            .map(|(path, body)| format!(r#"{{"filePath":"{path}","byteSize":{}}}"#, body.len()))
            .collect();
        format!(
            r#"{{"success":true,"message":"操作成功","data":{{"locale":"zh-CN","dataVersion":"{version}","gamePatch":"{patch}","updatedAt":"2026-12-09T08:44:03Z","files":[{}]}}}}"#,
            entries.join(",")
        )
    }

    /// 同步测试用的文件集：4 份基础文件 + 分片 0
    fn sync_fixture_files() -> Vec<(&'static str, String)> {
        [
            "augments.json",
            "champions.json",
            "items.json",
            "champion-shards/index.json",
            "champion-shards/0.json",
        ]
        .into_iter()
        .map(|path| (path, real(path)))
        .collect()
    }

    #[tokio::test]
    async fn sync_downloads_then_reuses_complete_local_cache() {
        let dir = temp_cache_dir("sync");
        let client = AramDataClient::new(&dir);
        let files = sync_fixture_files();
        let meta = files_meta("16.23.6", "16.23", &files);
        let mut routes = HashMap::from([(META_PATH.to_string(), (200, meta))]);
        for (path, body) in &files {
            routes.insert(format!("{META_PATH}/{path}"), (200, body.clone()));
        }
        let server = mock_server(routes).await;

        // 新版本：清单 + 清单内每个文件各请求一次
        let dataset = client
            .check_and_sync(&server.base_url, false)
            .await
            .unwrap();
        assert!(!dataset.from_local_cache);
        assert_eq!(
            (dataset.data_version.as_str(), dataset.game_patch.as_deref()),
            ("16.23.6", Some("16.23"))
        );
        assert_eq!(
            (dataset.champions.len(), dataset.base_url.as_str()),
            (6, server.base_url.as_str())
        );
        assert_eq!(server.paths().len(), 1 + files.len());
        let version_dir = dir.join("versions/16.23.6");
        for (path, body) in &files {
            assert_eq!(
                std::fs::read_to_string(version_dir.join(path)).unwrap(),
                *body
            );
        }
        let pointer: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("current.json")).unwrap())
                .unwrap();
        assert_eq!(pointer["dataVersion"], "16.23.6");
        assert_eq!(pointer["gamePatch"], "16.23");
        assert_eq!(pointer["baseUrl"], server.base_url.as_str());
        assert!(pointer["updatedAt"].is_string());

        // 版本一致且文件完整：只请求清单，直接复用本地缓存
        server.clear();
        let dataset = client
            .check_and_sync(&server.base_url, false)
            .await
            .unwrap();
        assert!(dataset.from_local_cache);
        assert_eq!(server.paths(), vec![META_PATH.to_string()]);

        // 本地秒开不走网络；未指定数据源时沿用指针里的地址
        let local = client.try_load_local_dataset(None).await.unwrap().unwrap();
        assert!(local.from_local_cache);
        assert_eq!(local.base_url, server.base_url);
        assert_eq!(server.paths().len(), 1);

        // 指定数据源时以传入地址为准（去空白与末尾斜杠）
        let local = client
            .try_load_local_dataset(Some(" https://example.test/x/ "))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(local.base_url, "https://example.test/x");

        // 文件被截断：只重新下载该文件
        std::fs::write(version_dir.join("items.json"), "{}").unwrap();
        server.clear();
        client
            .check_and_sync(&server.base_url, false)
            .await
            .unwrap();
        let mut paths = server.paths();
        paths.sort();
        let mut expected = vec![META_PATH.to_string(), format!("{META_PATH}/items.json")];
        expected.sort();
        assert_eq!(paths, expected);

        // 强制刷新：清单内全部文件重下
        server.clear();
        client.check_and_sync(&server.base_url, true).await.unwrap();
        assert_eq!(server.paths().len(), 1 + files.len());

        // 缺少基础文件时本地缓存不可用
        std::fs::remove_file(version_dir.join("items.json")).unwrap();
        assert!(client.try_load_local_dataset(None).await.unwrap().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sync_errors_leave_pointer_untouched() {
        let dir = temp_cache_dir("sync_err");
        let client = AramDataClient::new(&dir);
        let pointer_path = dir.join("current.json");

        // 清单接口报错：错误信息带上状态码与响应片段
        let server = mock_server(HashMap::from([(
            META_PATH.to_string(),
            (500, "boom".to_string()),
        )]))
        .await;
        let err = client
            .check_and_sync(&server.base_url, false)
            .await
            .unwrap_err();
        assert!(err.contains("HTTP 500") && err.contains("boom"), "{err}");
        assert!(!pointer_path.exists());

        // 清单列出越界路径：整次同步拒绝，不发起任何文件请求
        let meta = r#"{"data":{"dataVersion":"9.9.9","files":[{"filePath":"../../escape.json","byteSize":2}]}}"#;
        let server = mock_server(HashMap::from([(
            META_PATH.to_string(),
            (200, meta.to_string()),
        )]))
        .await;
        let err = client
            .check_and_sync(&server.base_url, false)
            .await
            .unwrap_err();
        assert!(err.contains("非法文件路径"), "{err}");
        assert_eq!(server.paths().len(), 1);
        assert!(!pointer_path.exists());

        // 非法版本号
        let meta = r#"{"data":{"dataVersion":"../evil","files":[]}}"#;
        let server = mock_server(HashMap::from([(
            META_PATH.to_string(),
            (200, meta.to_string()),
        )]))
        .await;
        assert!(client
            .check_and_sync(&server.base_url, false)
            .await
            .unwrap_err()
            .contains("非法 dataVersion"));

        // 文件下载失败：指针不更新，旧版本缓存不受影响
        let meta = files_meta("16.23.6", "16.23", &[("champions.json", "x".to_string())]);
        let server = mock_server(HashMap::from([(META_PATH.to_string(), (200, meta))])).await;
        let err = client
            .check_and_sync(&server.base_url, false)
            .await
            .unwrap_err();
        assert!(err.contains("HTTP 404"), "{err}");
        assert!(!pointer_path.exists());

        // 非法服务端地址
        assert!(client
            .check_and_sync("not a url", false)
            .await
            .unwrap_err()
            .contains("服务器地址"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn champion_detail_fetches_missing_shard_on_demand() {
        let dir = temp_cache_dir("shard");
        let client = AramDataClient::new(&dir);
        let files = sync_fixture_files();
        // 清单只列 4 份基础文件：分片不在同步范围内
        let meta = files_meta("16.23.6", "16.23", &files[..4]);
        let mut routes = HashMap::from([(META_PATH.to_string(), (200, meta))]);
        for (path, body) in &files {
            routes.insert(format!("{META_PATH}/{path}"), (200, body.clone()));
        }
        let server = mock_server(routes).await;
        let dataset = Arc::new(
            client
                .check_and_sync(&server.base_url, false)
                .await
                .unwrap(),
        );
        let shard_file = dir.join("versions/16.23.6").join("champion-shards/0.json");
        assert!(!shard_file.exists());

        // 首次读取：按需补拉分片并落盘
        let detail = client.load_champion_detail(&dataset, 1).await.unwrap();
        assert_eq!((detail.builds.len(), detail.augments.len()), (1, 8));
        assert_eq!(std::fs::read_to_string(&shard_file).unwrap(), files[4].1);

        // 同分片的后续读取命中内存缓存，不再请求网络
        server.clear();
        client.load_champion_detail(&dataset, 1).await.unwrap();
        client.load_champion_detail(&dataset, 2).await.unwrap();
        assert!(server.paths().is_empty());

        // 不在分片索引中的英雄：占位摘要 + 空详情，不触发请求
        let detail = client.load_champion_detail(&dataset, 999).await.unwrap();
        assert_eq!(detail.champion.name, "英雄 999");
        assert!(detail.builds.is_empty() && detail.augments.is_empty());
        assert!(server.paths().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 线上冒烟（会真实请求服务端，默认跳过）：
    /// `cargo test -p yuumi-core live_files_meta_smoke -- --ignored`
    #[tokio::test]
    #[ignore = "访问真实服务端，仅手动运行"]
    async fn live_files_meta_smoke() {
        let client = AramDataClient::new(temp_cache_dir("live"));
        let base = normalize_base_url(DEFAULT_ARAM_DATA_API_URL).unwrap();
        let http = client.http_client();
        let meta = parse_files_meta(
            &get_text(&http, &format!("{base}{META_PATH}"))
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(!meta.data_version.is_empty());
        assert!(meta
            .files
            .iter()
            .any(|file| file.file_path == "champions.json"));
        let champions = parse_champions(
            &get_text(&http, &format!("{base}{META_PATH}/champions.json"))
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(!champions.is_empty());
    }
}
