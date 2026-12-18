//! Aggregated numbers for the statistics page: playtime, library size and the
//! first unlock of every achievement across all instances.

use chrono::{Datelike, Local, NaiveDate};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use super::instance::get_full_path;
use super::instance::{
    WorldSummary, advancement_catalog, list_worlds,
    world_completed_all_players, world_datapack_advancements,
};
use crate::State;
use crate::state::instances::adapters::sqlite::playtime;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DayPoint {
    pub date: String,
    pub seconds: u64,
    pub top_instance: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceTotal {
    pub name: String,
    pub seconds: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelineEntry {
    pub id: String,
    pub title: String,
    pub icon_path: Option<String>,
    pub instance_name: String,
    pub world_name: String,
    pub completed_at: Option<i64>,
}

/// One achievement's first completion, kept in a small JSON history so deleting
/// an instance does not erase what it unlocked.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedAchievement {
    id: String,
    title: String,
    icon_path: Option<String>,
    instance_name: String,
    world_name: String,
    completed_at: Option<i64>,
}

fn history_path(state: &State) -> std::path::PathBuf {
    state
        .directories
        .databases_dir()
        .join("achievement-history.json")
}

fn load_history(path: &std::path::Path) -> HashMap<String, SavedAchievement> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    let Ok(entries) = serde_json::from_str::<Vec<SavedAchievement>>(&text)
    else {
        return HashMap::new();
    };
    entries
        .into_iter()
        .map(|entry| (entry.id.clone(), entry))
        .collect()
}

fn save_history(
    path: &std::path::Path,
    entries: &[SavedAchievement],
) -> crate::Result<()> {
    let Some(json) = serde_json::to_string_pretty(entries).ok() else {
        return Ok(());
    };
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    std::fs::create_dir_all(parent)?;
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, json)?;
    std::fs::rename(&temporary, path)?;
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatsOverview {
    pub total_seconds: u64,
    pub launch_count: u64,
    pub instance_count: u64,
    pub screenshot_count: u64,
    pub achievement_total: u64,
    pub days: Vec<DayPoint>,
    pub instances: Vec<InstanceTotal>,
    pub timeline: Vec<TimelineEntry>,
    /// Years that have playtime records, oldest first.
    pub years: Vec<i32>,
}

/// Numeric parts of a game version, so `1.26.3` sorts after `1.20.1`.
fn version_parts(version: &str) -> Vec<u64> {
    version
        .split(['-', '+'])
        .next()
        .unwrap_or_default()
        .split('.')
        .map(|part| part.parse().unwrap_or(0))
        .collect()
}

/// Readable fallback for an advancement the catalogue does not know. Datapack
/// entries keep their raw id, so show the last path segment as words instead.
fn fallback_title(id: &str) -> String {
    let path = id.rsplit_once(':').map_or(id, |(_, path)| path);
    let leaf = path.rsplit('/').next().unwrap_or(path);
    let mut title = String::new();
    for word in leaf.split(['_', '-']).filter(|word| !word.is_empty()) {
        if !title.is_empty() {
            title.push(' ');
        }
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            title.extend(first.to_uppercase());
            title.push_str(chars.as_str());
        }
    }
    if title.is_empty() {
        return id.to_string();
    }
    title
}

/// Counts screenshots in the instance folder, including screenshots filed into
/// subfolders such as `2026-11/`.
fn count_screenshots(root: &std::path::Path) -> u64 {
    fn is_image(path: &std::path::Path) -> bool {
        path.extension()
            .and_then(|value| value.to_str())
            .map(|value| {
                matches!(
                    value.to_ascii_lowercase().as_str(),
                    "png" | "jpg" | "jpeg" | "webp"
                )
            })
            .unwrap_or(false)
    }

    fn walk(dir: &std::path::Path, depth: u8) -> u64 {
        if depth > 2 {
            return 0;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        let mut total = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                total += walk(&path, depth + 1);
            } else if meta.is_file() && is_image(&path) {
                total += 1;
            }
        }
        total
    }

    walk(&root.join("screenshots"), 0)
}

/// Cached result of the expensive part of the page: the whole-library scan.
#[derive(Clone)]
struct CachedOverview {
    fingerprint: String,
    year: i32,
    overview: StatsOverview,
}

static CACHE: std::sync::Mutex<Option<CachedOverview>> =
    std::sync::Mutex::new(None);

fn cached() -> Option<CachedOverview> {
    CACHE.lock().ok().and_then(|guard| guard.clone())
}

fn store_cache(entry: CachedOverview) {
    if let Ok(mut guard) = CACHE.lock() {
        *guard = Some(entry);
    }
}

fn modified_stamp(path: &std::path::Path) -> u128 {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or(0)
}

/// Newest modification stamp under a world's `saves` folder. Writing a player's
/// advancement file updates the containing folder, not `saves` itself, so the
/// per-world folders and their advancement folders are sampled too.
fn saves_stamp(root: &std::path::Path) -> u128 {
    let saves = root.join("saves");
    let mut newest = modified_stamp(&saves);
    let Ok(entries) = std::fs::read_dir(&saves) else {
        return newest;
    };
    for entry in entries.flatten() {
        let world = entry.path();
        newest = newest.max(modified_stamp(&world));
        newest = newest.max(modified_stamp(&world.join("level.dat")));
        newest = newest
            .max(modified_stamp(&world.join("players").join("advancements")));
    }
    newest
}

/// Newest modification stamp under a world's `screenshots` folder, including one
/// level of subfolders because the counter walks them too.
fn screenshots_stamp(root: &std::path::Path) -> u128 {
    let shots = root.join("screenshots");
    let mut newest = modified_stamp(&shots);
    let Ok(entries) = std::fs::read_dir(&shots) else {
        return newest;
    };
    for entry in entries.flatten() {
        newest = newest.max(modified_stamp(&entry.path()));
    }
    newest
}

/// Cheap change detector: instance identities, their saves and screenshot
/// folders, game versions and the playtime table. Statting these is far cheaper
/// than parsing every world.
async fn fingerprint(
    instance_list: &[crate::state::InstanceMetadata],
) -> String {
    let mut parts: Vec<String> = vec![format!("n{}", instance_list.len())];
    for meta in instance_list {
        let id = &meta.instance.id;
        match get_full_path(id).await {
            Ok(root) => parts.push(format!(
                "{id}:{}:{}:{}",
                meta.instance.name,
                saves_stamp(&root),
                screenshots_stamp(&root)
            )),
            Err(_) => parts.push(format!("{id}:missing")),
        }
    }
    if let Ok(state) = State::get().await {
        parts.push(format!(
            "v{}",
            modified_stamp(&state.directories.versions_dir())
        ));
        if let Ok(Some(stamp)) = playtime::get_last_modified(&state.pool).await
        {
            parts.push(format!("p{stamp}"));
        }
    }
    parts.join("|")
}

pub async fn overview(
    year: Option<i32>,
    force: bool,
) -> crate::Result<StatsOverview> {
    let state = State::get().await?;
    let year = year.unwrap_or_else(|| Local::now().year());
    let instance_list = super::instance::list().await.unwrap_or_default();
    let fingerprint = fingerprint(&instance_list).await;

    if !force {
        if let Some(entry) = cached() {
            // Icons arrive from a background download, so a cached result without
            // them is refreshed once they exist.
            let icons_ready = entry
                .overview
                .timeline
                .iter()
                .all(|item| item.icon_path.is_some());
            if entry.year == year
                && entry.fingerprint == fingerprint
                && icons_ready
            {
                return Ok(entry.overview);
            }
        }
    }

    let start = NaiveDate::from_ymd_opt(year, 1, 1).ok_or_else(|| {
        crate::ErrorKind::InputError("Invalid year".to_string())
    })?;
    let end = NaiveDate::from_ymd_opt(year, 12, 31).ok_or_else(|| {
        crate::ErrorKind::InputError("Invalid year".to_string())
    })?;

    let days = playtime::get_daily_playtime(start, end, &state.pool)
        .await?
        .into_iter()
        .map(|entry| DayPoint {
            date: entry.date,
            seconds: entry.played_seconds,
            top_instance: entry.top_instance_name,
        })
        .collect();

    let total_seconds =
        playtime::get_total_seconds(&state.pool).await?.max(0) as u64;
    let launch_count =
        playtime::get_total_launches(&state.pool).await?.max(0) as u64;
    let instances = playtime::get_instance_totals(&state.pool)
        .await?
        .into_iter()
        .map(|(name, seconds)| InstanceTotal {
            name,
            seconds: seconds.max(0) as u64,
        })
        .collect();

    let instance_list = super::instance::list().await.unwrap_or_default();
    let instance_count = instance_list.len() as u64;

    let mut screenshot_count = 0u64;
    // The denominator counts the achievements every installed version offers, so
    // "23 / 122" means the same thing whatever mix of versions is installed. The
    // union of all catalogues grew with every extra version and read as a total
    // nobody could ever reach.
    // The total counts the achievements of the newest game version among the
    // installed instances, so a mix of older versions cannot inflate it. When
    // no catalogue is readable the union of everything seen is the fallback.
    let mut newest: Option<(Vec<u64>, std::collections::HashSet<String>)> =
        None;
    let mut all_ids: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    // First unlock per achievement, taken across every instance, world and player.
    let mut first_unlocks: HashMap<String, (String, Option<i64>, String)> =
        HashMap::new();
    // Title and icon for every achievement the catalogue knows about.
    let mut catalog_meta: HashMap<String, (String, Option<String>)> =
        HashMap::new();

    for meta in &instance_list {
        let id = meta.instance.id.clone();

        if let Ok(root) = get_full_path(&id).await {
            screenshot_count += count_screenshots(&root);
        }

        let catalog = advancement_catalog(Some(id.clone()))
            .await
            .unwrap_or_default();
        for entry in &catalog {
            catalog_meta.entry(entry.id.clone()).or_insert_with(|| {
                (entry.title.clone(), entry.icon_path.clone())
            });
        }
        let ids: std::collections::HashSet<String> =
            catalog.iter().map(|entry| entry.id.clone()).collect();
        all_ids.extend(ids.iter().cloned());
        if ids.is_empty() {
            continue;
        }
        let version = version_parts(&meta.applied_content_set.game_version);
        if newest.as_ref().is_none_or(|(seen, _)| version > *seen) {
            newest = Some((version, ids));
        }
    }

    let known_ids = match newest {
        Some((_, ids)) => ids,
        None => all_ids,
    };

    for meta in &instance_list {
        let id = meta.instance.id.clone();
        let name = meta.instance.name.clone();

        let worlds: Vec<WorldSummary> =
            list_worlds(&id).await.unwrap_or_default();
        for world in worlds {
            if !world.has_advancements {
                continue;
            }
            let Ok(completed) =
                world_completed_all_players(&id, &world.name).await
            else {
                continue;
            };
            for entry in completed {
                let replace = match first_unlocks.get(&entry.id) {
                    Some((_, recorded, _)) => {
                        match (recorded, entry.completed_at) {
                            (Some(current), Some(candidate)) => {
                                candidate < *current
                            }
                            (None, Some(_)) => true,
                            _ => false,
                        }
                    }
                    None => true,
                };
                if replace {
                    first_unlocks.insert(
                        entry.id.clone(),
                        (world.name.clone(), entry.completed_at, name.clone()),
                    );
                }
            }
        }
    }
    let achievement_total = known_ids.len();

    // Achievements from a map's datapack are not in the vanilla catalogue, so
    // resolve their titles from the world's datapacks. Every unlock is then
    // merged into a persistent history, which outlives a deleted instance.
    let instance_ids: HashMap<String, String> = instance_list
        .iter()
        .map(|meta| (meta.instance.name.clone(), meta.instance.id.clone()))
        .collect();
    let mut datapack_meta: HashMap<String, (String, Option<String>)> =
        HashMap::new();
    let mut pending: HashMap<(String, String), Vec<String>> = HashMap::new();
    for (entry_id, (world_name, _, instance_name)) in &first_unlocks {
        if catalog_meta.contains_key(entry_id) {
            continue;
        }
        if let Some(instance_id) = instance_ids.get(instance_name) {
            pending
                .entry((instance_id.clone(), world_name.clone()))
                .or_default()
                .push(entry_id.clone());
        }
    }
    for ((instance_id, world_name), ids) in pending {
        let resolved =
            world_datapack_advancements(&instance_id, &world_name, &ids).await;
        for (id, entry) in resolved {
            datapack_meta.entry(id).or_insert(entry);
        }
    }

    let path = history_path(&state);
    let mut history = load_history(&path);
    for (entry_id, (world_name, completed_at, instance_name)) in &first_unlocks
    {
        let (title, icon_path) = catalog_meta
            .get(entry_id)
            .cloned()
            .or_else(|| datapack_meta.get(entry_id).cloned())
            .unwrap_or_else(|| (fallback_title(entry_id), None));
        let saved = SavedAchievement {
            id: entry_id.clone(),
            title,
            icon_path,
            instance_name: instance_name.clone(),
            world_name: world_name.clone(),
            completed_at: *completed_at,
        };
        let Some(existing) = history.get_mut(entry_id) else {
            history.insert(entry_id.clone(), saved);
            continue;
        };
        let earlier = match (existing.completed_at, saved.completed_at) {
            (Some(current), Some(candidate)) => candidate < current,
            (None, Some(_)) => true,
            _ => false,
        };
        if earlier {
            *existing = saved;
        } else if existing.title == entry_id.as_str()
            || existing.title == fallback_title(entry_id)
        {
            if let Some((title, icon_path)) = catalog_meta
                .get(entry_id)
                .or_else(|| datapack_meta.get(entry_id))
            {
                existing.title = title.clone();
                if icon_path.is_some() {
                    existing.icon_path = icon_path.clone();
                }
            }
        }
    }
    let mut saved_entries: Vec<SavedAchievement> =
        history.into_values().collect();
    saved_entries
        .sort_by(|left, right| right.completed_at.cmp(&left.completed_at));
    if let Err(error) = save_history(&path, &saved_entries) {
        tracing::warn!("Failed to save the achievement history: {error}");
    }
    let timeline: Vec<TimelineEntry> = saved_entries
        .into_iter()
        .take(500)
        .map(|saved| TimelineEntry {
            id: saved.id,
            title: saved.title,
            icon_path: saved.icon_path,
            instance_name: saved.instance_name,
            world_name: saved.world_name,
            completed_at: saved.completed_at,
        })
        .collect();

    let mut years: Vec<i32> = Vec::new();
    if let Ok(Some(first)) = playtime::get_first_play_date(&state.pool).await {
        if let Ok(parsed) = chrono::NaiveDate::parse_from_str(
            &format!("{first}-01"),
            "%Y-%m-%d",
        ) {
            let current = Local::now().year();
            let start_year = parsed.year().min(current);
            for candidate in start_year..=current {
                years.push(candidate);
            }
        }
    }
    if !years.contains(&year) {
        years.push(year);
        years.sort_unstable();
    }

    let overview = StatsOverview {
        total_seconds,
        launch_count,
        instance_count,
        screenshot_count,
        achievement_total: achievement_total as u64,
        days,
        instances,
        timeline,
        years,
    };
    store_cache(CachedOverview {
        fingerprint,
        year,
        overview: overview.clone(),
    });
    Ok(overview)
}
