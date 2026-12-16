//! 轨迹采集、纯折叠投影、三泳道时间轴、异常检测与重复调用守卫
//!（参考 `deepseek-harness` `ui-trajectory` / `session-stats` / `repeat-tool-reminder`）。

pub mod collector;
pub mod export;
pub mod guard;

pub use collector::{
    AnomalyFinding, EVENT_TRAJECTORY_ANOMALY, EVENT_TRAJECTORY_EVENT, TrajectoryAnomalyEvent,
    TrajectoryConfig, TrajectoryContextExt, TrajectoryEventEmitted, TrajectoryRuntime,
    TrajectoryStatsSummary, trace_events_from_entries, trace_events_from_session,
};
pub use export::{
    DEFAULT_TOOL_RESULT_SUMMARY_MAX_CHARS, TRAJECTORY_EXPORT_SCHEMA_VERSION, TraceExportMeta,
    TraceHandoffEvent, TraceStepSummary, TraceToolCallEntry, TraceToolResultSummary,
    TraceTurnSummary, TraceUsageSummary, TrajectoryExport, build_trajectory_export,
    extract_handoff_events_from_entries, truncate_tool_result_summary, write_trace_export_atomic,
};
pub use guard::{
    EVENT_GUARD_REPEAT, GuardRepeatEvent, GuardSignalKind, REPEAT_REMINDER_SOURCE,
    RepeatGuardConfig, RepeatToolGuardPlugin,
};
pub use mizar_trajectory_core::{
    DetectorConfig, RecordKind, SessionStats, Severity, TimelineMode, TimelineModel, TimelineSpan,
    TimelineTurnBoundary, TraceEvent, TraceEventKind, TrajectoryFinding, TrajectoryRecord,
    TrajectoryReport, TrajectorySnapshot, TrajectoryStep, TrajectorySummary, TrajectoryTurn,
    canonicalize_args_str, canonicalize_json, derive_timeline, detect_anomalies, fold_trajectory,
    preview_chars, sort_json_value, wildcard_matches,
};
