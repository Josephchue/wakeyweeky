//! round98（外部协同 v1）：对外 JSON 的 **camelCase 镜像**。
//!
//! 为什么另起一层而不是改核心结构体：`Task` / `Block` / `Sequence` / `Stats` 这些结构体
//! 同时被前端 IPC 与备份导出使用（snake_case），给它们加 `rename_all` 会**直接改坏界面**。
//! 所以对外 API 用这一层显式镜像：字段是逐个写的，核心结构体加字段时 `From` 会编译不过
//! （提醒同步），不会静默漏字段。
//!
//! 只包含 v1 的读端点需要的形状；写 DTO 留 round99。

use serde::Serialize;

use crate::db::{Block, Sequence, SequenceMember, Task};
use crate::repeats::Repeat;
use crate::review::MosaicBlock;
use crate::sanity::{DayEnergy, SanityWeek};
use crate::stats::{Stats, StatsCategoryRow, StatsDayRow, StatsWeekRow};
use crate::templates::TemplateInfo;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskDto {
    pub id: String,
    pub title: String,
    pub category: Option<String>,
    pub created_at: i64,
    pub is_elastic: bool,
    pub estimated_minutes: Option<i64>,
    pub archived_at: Option<i64>,
    pub sanity_exempt: bool,
    pub sort_order: i64,
}

impl From<&Task> for TaskDto {
    fn from(t: &Task) -> Self {
        Self {
            id: t.id.clone(),
            title: t.title.clone(),
            category: t.category.clone(),
            created_at: t.created_at,
            is_elastic: t.is_elastic != 0,
            estimated_minutes: t.estimated_minutes,
            archived_at: t.archived_at,
            sanity_exempt: t.sanity_exempt,
            sort_order: t.sort_order,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockDto {
    pub id: String,
    pub task_id: String,
    pub start_at: i64,
    pub end_at: i64,
    pub status: String,
    pub layer: String,
    pub external_source: Option<String>,
    pub final_status: Option<String>,
    pub postponed_from: Option<String>,
    pub label: Option<String>,
    pub sanity_exempt: bool,
    pub is_temp: bool,
    pub priority: String,
    pub repeat_note: Option<String>,
    pub created_at: i64,
}

impl From<&Block> for BlockDto {
    fn from(b: &Block) -> Self {
        Self {
            id: b.id.clone(),
            task_id: b.task_id.clone(),
            start_at: b.start_at,
            end_at: b.end_at,
            status: b.status.clone(),
            layer: b.layer.clone(),
            external_source: b.external_source.clone(),
            final_status: b.final_status.clone(),
            postponed_from: b.postponed_from.clone(),
            label: b.label.clone(),
            sanity_exempt: b.sanity_exempt,
            is_temp: b.is_temp,
            priority: b.priority.clone(),
            repeat_note: b.repeat_note.clone(),
            created_at: b.created_at,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SequenceMemberDto {
    pub block_id: String,
    pub order_index: i64,
}

impl From<&SequenceMember> for SequenceMemberDto {
    fn from(m: &SequenceMember) -> Self {
        Self { block_id: m.block_id.clone(), order_index: m.order_index }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SequenceDto {
    pub id: String,
    pub name: String,
    pub created_at: i64,
    pub members: Vec<SequenceMemberDto>,
    pub has_prev_week: bool,
    pub has_next_week: bool,
}

impl From<&Sequence> for SequenceDto {
    fn from(s: &Sequence) -> Self {
        Self {
            id: s.id.clone(),
            name: s.name.clone(),
            created_at: s.created_at,
            members: s.members.iter().map(SequenceMemberDto::from).collect(),
            has_prev_week: s.has_prev_week,
            has_next_week: s.has_next_week,
        }
    }
}

/// `events` 表的一行（`payload` 原样给 —— 不做二次解释，免得把别人的格式吃掉）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EventDto {
    pub id: String,
    pub block_id: Option<String>,
    pub event_type: String,
    pub payload: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WeekDto {
    pub week_start: i64,
    pub tasks: Vec<TaskDto>,
    pub blocks: Vec<BlockDto>,
    pub sequences: Vec<SequenceDto>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MosaicBlockDto {
    pub id: String,
    pub task_id: String,
    pub title: String,
    pub label: Option<String>,
    pub category: Option<String>,
    pub is_temp: bool,
    pub start_at: i64,
    pub end_at: i64,
    pub layer: String,
    pub mosaic_state: String,
    pub day_start: i64,
    pub exempt: bool,
    pub rearranged: u32,
    pub skipped: bool,
}

impl From<&MosaicBlock> for MosaicBlockDto {
    fn from(m: &MosaicBlock) -> Self {
        Self {
            id: m.id.clone(),
            task_id: m.task_id.clone(),
            title: m.title.clone(),
            label: m.label.clone(),
            category: m.category.clone(),
            is_temp: m.is_temp,
            start_at: m.start_at,
            end_at: m.end_at,
            layer: m.layer.clone(),
            mosaic_state: m.mosaic_state.clone(),
            day_start: m.day_start,
            exempt: m.exempt,
            rearranged: m.rearranged,
            skipped: m.skipped,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DayEnergyDto {
    pub day_start: i64,
    pub minutes: i64,
    pub budget: i64,
    pub energy_pct: i64,
    pub state: String,
    pub blocks: u32,
    pub rearranged: u32,
    pub skipped: u32,
}

impl From<&DayEnergy> for DayEnergyDto {
    fn from(d: &DayEnergy) -> Self {
        Self {
            day_start: d.day_start,
            minutes: d.minutes,
            budget: d.budget,
            energy_pct: d.energy_pct,
            state: d.state.clone(),
            blocks: d.blocks,
            rearranged: d.rearranged,
            skipped: d.skipped,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SanityWeekDto {
    pub week_start: i64,
    pub week_end: i64,
    pub today_index: i64,
    pub worst_state: String,
    pub budget: i64,
    pub enabled: bool,
    pub days: Vec<DayEnergyDto>,
}

impl From<&SanityWeek> for SanityWeekDto {
    fn from(s: &SanityWeek) -> Self {
        Self {
            week_start: s.week_start,
            week_end: s.week_end,
            today_index: s.today_index,
            worst_state: s.worst_state.clone(),
            budget: s.budget,
            enabled: s.enabled,
            days: s.days.iter().map(DayEnergyDto::from).collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatsDayRowDto {
    pub day: i64,
    pub done: u32,
}

impl From<&StatsDayRow> for StatsDayRowDto {
    fn from(r: &StatsDayRow) -> Self {
        Self { day: r.day, done: r.done }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatsCategoryRowDto {
    pub category: String,
    pub done: u32,
    pub minutes: i64,
}

impl From<&StatsCategoryRow> for StatsCategoryRowDto {
    fn from(r: &StatsCategoryRow) -> Self {
        Self { category: r.category.clone(), done: r.done, minutes: r.minutes }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatsWeekRowDto {
    pub week_start: i64,
    pub done: u32,
    pub missed: u32,
    pub postponed: u32,
}

impl From<&StatsWeekRow> for StatsWeekRowDto {
    fn from(r: &StatsWeekRow) -> Self {
        Self {
            week_start: r.week_start,
            done: r.done,
            missed: r.missed,
            postponed: r.postponed,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatsDto {
    pub first_event_at: Option<i64>,
    pub active_days: u32,
    pub total_events: u32,
    pub complete: u32,
    pub skip: u32,
    pub rate_pct: Option<i64>,
    pub created: u32,
    pub created_temp: u32,
    pub moved: u32,
    pub stretched: u32,
    pub postponed: u32,
    pub cascaded: u32,
    pub deleted: u32,
    pub merged: u32,
    pub linked: u32,
    pub unlinked: u32,
    pub done_minutes: i64,
    pub done_timed: u32,
    pub trend: Vec<StatsDayRowDto>,
    pub on_time: u32,
    pub rated: u32,
    pub on_time_pct: Option<i64>,
    pub avg_minutes: Option<i64>,
    pub streak_now: u32,
    pub streak_best: u32,
    pub categories: Vec<StatsCategoryRowDto>,
    pub weeks: Vec<StatsWeekRowDto>,
}

impl From<&Stats> for StatsDto {
    fn from(s: &Stats) -> Self {
        Self {
            first_event_at: s.first_event_at,
            active_days: s.active_days,
            total_events: s.total_events,
            complete: s.complete,
            skip: s.skip,
            rate_pct: s.rate_pct,
            created: s.created,
            created_temp: s.created_temp,
            moved: s.moved,
            stretched: s.stretched,
            postponed: s.postponed,
            cascaded: s.cascaded,
            deleted: s.deleted,
            merged: s.merged,
            linked: s.linked,
            unlinked: s.unlinked,
            done_minutes: s.done_minutes,
            done_timed: s.done_timed,
            trend: s.trend.iter().map(StatsDayRowDto::from).collect(),
            on_time: s.on_time,
            rated: s.rated,
            on_time_pct: s.on_time_pct,
            avg_minutes: s.avg_minutes,
            streak_now: s.streak_now,
            streak_best: s.streak_best,
            categories: s.categories.iter().map(StatsCategoryRowDto::from).collect(),
            weeks: s.weeks.iter().map(StatsWeekRowDto::from).collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WeekSummaryDto {
    pub mosaic: Vec<MosaicBlockDto>,
    pub sanity_curve: SanityWeekDto,
    pub stats: StatsDto,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateDto {
    pub id: String,
    pub name: String,
    pub block_count: usize,
    pub created_at: i64,
}

impl From<&TemplateInfo> for TemplateDto {
    fn from(t: &TemplateInfo) -> Self {
        Self {
            id: t.id.clone(),
            name: t.name.clone(),
            block_count: t.block_count,
            created_at: t.created_at,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepeatDto {
    pub id: String,
    pub task_id: String,
    pub weekday: i64,
    pub start_min: i64,
    pub layer: String,
    pub enabled: bool,
    pub created_at: i64,
}

impl From<&Repeat> for RepeatDto {
    fn from(r: &Repeat) -> Self {
        Self {
            id: r.id.clone(),
            task_id: r.task_id.clone(),
            weekday: r.weekday,
            start_min: r.start_min,
            layer: r.layer.clone(),
            enabled: r.enabled,
            created_at: r.created_at,
        }
    }
}
