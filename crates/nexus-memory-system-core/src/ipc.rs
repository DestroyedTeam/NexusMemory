//! Local IPC Protocol, Server, and Client (`nexus.ipc.v1`).
//!
//! Uses newline-delimited JSON frames over an owner-only (`0600`) Unix Domain Socket on Unix
//! (with `127.0.0.1` loopback TCP fallback on non-Unix platforms).
//! All state transitions execute sequentially on `nexusd`'s single arbiter loop, guaranteeing
//! true arrival-order FIFO fairness and zero lock-order deadlocks.

use crate::adapters::{
    HarnessBinding, IngestReport, ProjectRecord, ProjectionReport, SectionGroupRecord,
    WorkspaceGuardResult,
};
use crate::convergence::{run_authoritative_convergence_pass, ConvergenceReport};
use crate::coordinator::{
    AcquireMode, AcquireOutcome, AcquireRequest, OsProcessProbe, ProcessLivenessProbe,
    QuarantinedConflict, SessionLease, TicketPollOutcome, DEFAULT_LEASE_TTL_MS,
    DEFAULT_WAIT_TIMEOUT_MS,
};
use crate::cross_harness_gc::{run_cross_harness_gc, CrossHarnessGcPolicy, CrossHarnessGcReport};
use crate::file_ops::{
    execute_batch, execute_single_op, record_file_ops_audit_event, wrap_single_outcome,
    BatchFileReport, BatchFileRequest, BatchMode, FileOpRequest,
};
use crate::mesh_sync::{lookup_t3_excluded_reason_for_native, SessionWatchMesh};
use crate::resources::{
    McpRegistryEntry, McpSyncReport, PluginRegistryEntry, ResourceScanReport, ResourceWatchRoot,
    RuleRegistryEntry, RuleSyncReport, SkillRegistryEntry, SkillSyncReport,
};
use crate::runtime_guards::{
    verify_external_sqlite_schema, DeferredFlushReport, DeferredProjectionRecord,
    OsGuiProcessProbe, SchemaGuardStatus,
};
use crate::scheduler::{
    HarnessScheduleProjection, ScheduleDefinition, ScheduleDispatchReport, ScheduleRunRecord,
    SlotClaimOutcome,
};
use crate::search::{
    ConflictResolutionReport, ForkSessionReport, SessionSearchHit, SessionSummary,
};
use crate::storage_gc::{DoctorReport, GcPolicy, MaintenanceGcReport};
use crate::store::{EventStore, StoreError};
use crate::time_util::now_epoch_ms;
use crate::watcher::WatchTickReport;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const IPC_SCHEMA_ID: &str = "nexus.ipc.v1";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum IpcRequest {
    Ping,
    Shutdown,
    ListLocks,
    AcquireLock {
        session_id: String,
        actor_id: String,
        harness_id: String,
        owner_pid: Option<u32>,
        proc_start_tag: Option<String>,
        mode: AcquireMode,
        lease_ttl_ms: Option<i64>,
    },
    PollTicket {
        session_id: String,
        ticket_id: String,
    },
    HeartbeatLock {
        session_id: String,
        lease_id: String,
        lease_ttl_ms: Option<i64>,
    },
    ReleaseLock {
        session_id: String,
        lease_id: Option<String>,
        actor_id: Option<String>,
        owner_pid: Option<u32>,
    },
    ForceUnlock {
        session_id: String,
    },
    BindHarnessSession {
        session_id: String,
        harness_id: String,
        native_session_id: String,
        native_locator: String,
    },
    ResolveSession {
        harness_id: String,
        native_session_id: String,
    },
    IngestJsonl {
        session_id: String,
        harness_id: String,
        native_session_id: String,
        path: String,
        lease_id: Option<String>,
    },
    ProjectSession {
        session_id: String,
        target_harness: String,
        native_session_id: String,
        target_path: String,
        #[serde(default, alias = "extra_home")]
        codex_home: Option<String>,
        cwd: String,
    },
    SyncIfStale {
        harness_id: String,
        native_session_id: String,
        transcript_path: Option<String>,
        cwd: Option<String>,
    },
    WatchTick {
        #[serde(default)]
        eager_sync: bool,
    },
    ListConflicts {
        session_id: String,
    },
    ScanResources {
        home_root: Option<String>,
        project_root: Option<String>,
        canonical_skills_root: Option<String>,
        project_id: Option<String>,
    },
    SyncSkills {
        target_harness: String,
        scope: String,
        project_id: Option<String>,
        target_base_root: String,
    },
    SyncMcp {
        target_harness: String,
        scope: String,
        project_id: Option<String>,
        config_path: String,
    },
    RegisterSchedule {
        definition: ScheduleDefinition,
    },
    ApproveSchedule {
        schedule_id: String,
        active_executor_harness: String,
        enabled: bool,
    },
    ClaimScheduleSlot {
        schedule_id: String,
        scheduled_slot_utc: String,
        caller_executor_harness: String,
    },
    ProjectSchedule {
        schedule_id: String,
        target_harness: String,
    },
    RegisterResourceWatch {
        watch_id: String,
        scope: String,
        project_id: Option<String>,
        base_root: String,
        canonical_skills_root: Option<String>,
        harnesses: Vec<String>,
        #[serde(default = "default_true")]
        auto_sync_skills: bool,
        #[serde(default = "default_true")]
        auto_sync_mcp: bool,
        #[serde(default = "default_true")]
        auto_sync_rules: bool,
    },
    RegisterSessionMesh {
        mesh_id: String,
        home_root: String,
        project_root: Option<String>,
        project_id: Option<String>,
        harnesses: Vec<String>,
        #[serde(default = "default_true")]
        auto_project_siblings: bool,
    },
    ListSessionMeshes,
    UpsertProject {
        project_id: String,
        canonical_root_path: String,
        title: String,
        git_remote: Option<String>,
    },
    ListProjects,
    UpsertSection {
        section_id: String,
        section_name: String,
        source_origin: String,
        session_id: String,
    },
    ListSections,
    ListRules {
        scope: Option<String>,
        project_id: Option<String>,
    },
    SyncRules {
        target_harness: String,
        scope: String,
        project_id: Option<String>,
        target_base_root: String,
    },
    RollbackTarget {
        target_path: String,
    },
    InstallHooks {
        target_harness: String,
        config_path: String,
        nexus_hook_bin: String,
        socket_path: String,
    },
    UninstallHooks {
        config_path: String,
    },
    RemoveSkill {
        skill_name: String,
        scope: String,
        project_id: Option<String>,
    },
    RemoveMcp {
        server_name: String,
        scope: String,
        project_id: Option<String>,
    },
    RemoveRule {
        rule_key: String,
        scope: String,
        project_id: Option<String>,
    },
    ListSchedules,
    ListScheduleRuns {
        schedule_id: Option<String>,
    },
    RunMaintenanceGc {
        #[serde(default)]
        extra_tmp_dirs: Vec<String>,
    },
    RunCrossHarnessGc {
        #[serde(default)]
        policy: CrossHarnessGcPolicy,
        #[serde(default)]
        home_root: Option<String>,
    },
    RunConvergence,
    Doctor,
    ListSkills {
        scope: Option<String>,
        project_id: Option<String>,
    },
    ListMcp {
        scope: Option<String>,
        project_id: Option<String>,
    },
    ListPlugins,
    ApprovePlugin {
        plugin_id: String,
        enabled: bool,
    },
    ListSessions {
        limit: Option<usize>,
    },
    SearchSessions {
        query: String,
        project_id: Option<String>,
        limit: Option<usize>,
    },
    ForkSession {
        source_session_id: String,
        new_session_id: Option<String>,
        title: Option<String>,
    },
    ListAllConflicts,
    ResolveConflict {
        conflict_id: String,
        action: String,
    },
    DispatchSchedules {
        runner_bin: Option<String>,
        timeout_ms: Option<u64>,
    },
    CheckWorkspaceGuard {
        session_id: String,
        cwd: String,
    },
    CheckExternalSchema {
        harness_id: String,
        db_path: String,
    },
    ListDeferredProjections,
    FlushDeferredProjections,
    WarmDeltaSync {
        session_id: String,
        actor_id: String,
        #[serde(default)]
        record_only: bool,
    },
    FileOp {
        workspace_root: String,
        operation: FileOpRequest,
        #[serde(default)]
        dry_run: bool,
        #[serde(default)]
        session_id: Option<String>,
    },
    FileBatch {
        workspace_root: String,
        #[serde(default)]
        mode: BatchMode,
        ops: Vec<FileOpRequest>,
        #[serde(default)]
        dry_run: bool,
        #[serde(default)]
        session_id: Option<String>,
    },
    RecordFileOpsAudit {
        session_id: String,
        actor_id: String,
        report: BatchFileReport,
    },
    FeedbackStatus,
    FeedbackSetConfig {
        config: crate::watchdog::WatchdogFeedbackConfig,
    },
    FeedbackReport {
        #[serde(default)]
        fingerprint: Option<String>,
        #[serde(default)]
        user_note: Option<String>,
        #[serde(default = "default_true")]
        dry_run: bool,
    },
    FeedbackResolve {
        fingerprint: String,
    },
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IpcResponse {
    Pong {
        schema: String,
        server_pid: u32,
        now_ms: i64,
    },
    ShuttingDown,
    ActiveLocks {
        locks: Vec<SessionLease>,
    },
    AcquireResult {
        outcome: AcquireOutcome,
    },
    TicketStatus {
        outcome: TicketPollOutcome,
    },
    LeaseUpdated {
        lease: SessionLease,
    },
    Released {
        promoted_next: Option<SessionLease>,
    },
    ForceUnlocked {
        new_fencing_token: String,
        promoted_next: Option<SessionLease>,
    },
    BindingUpdated {
        binding: HarnessBinding,
    },
    SessionResolved {
        canonical_session_id: String,
        head_sequence: u64,
        projected_sequence: u64,
    },
    Ingested {
        report: IngestReport,
    },
    Projected {
        report: ProjectionReport,
    },
    SyncedStatus {
        canonical_session_id: String,
        updated: bool,
        projected_sequence: u64,
    },
    WatchTickCompleted {
        report: WatchTickReport,
    },
    ConflictsListed {
        conflicts: Vec<QuarantinedConflict>,
    },
    ResourcesScanned {
        report: ResourceScanReport,
    },
    SkillsSynced {
        report: SkillSyncReport,
    },
    McpSynced {
        report: McpSyncReport,
    },
    ScheduleSaved {
        schedule: ScheduleDefinition,
    },
    SlotClaimResult {
        outcome: SlotClaimOutcome,
    },
    ScheduleProjected {
        projection: HarnessScheduleProjection,
    },
    ResourceWatchSaved {
        watch: ResourceWatchRoot,
    },
    SessionMeshSaved {
        mesh: SessionWatchMesh,
    },
    SessionMeshesListed {
        meshes: Vec<SessionWatchMesh>,
    },
    ProjectSaved {
        project_id: String,
    },
    ProjectsListed {
        projects: Vec<ProjectRecord>,
    },
    SectionSaved {
        section_id: String,
    },
    SectionsListed {
        sections: Vec<SectionGroupRecord>,
    },
    RulesListed {
        rules: Vec<RuleRegistryEntry>,
    },
    RulesSynced {
        report: Option<RuleSyncReport>,
    },
    RollbackCompleted {
        target_path: String,
        restored: bool,
    },
    HooksInstalled {
        result: serde_json::Value,
    },
    HooksUninstalled {
        result: serde_json::Value,
    },
    ResourceRemoved {
        result: serde_json::Value,
    },
    SchedulesListed {
        schedules: Vec<ScheduleDefinition>,
    },
    ScheduleRunsListed {
        runs: Vec<ScheduleRunRecord>,
    },
    MaintenanceGcCompleted {
        report: MaintenanceGcReport,
    },
    CrossHarnessGcCompleted {
        report: CrossHarnessGcReport,
    },
    ConvergenceCompleted {
        report: ConvergenceReport,
    },
    DoctorSummary {
        report: DoctorReport,
    },
    SkillsListed {
        skills: Vec<SkillRegistryEntry>,
    },
    McpListed {
        servers: Vec<McpRegistryEntry>,
    },
    PluginsListed {
        plugins: Vec<PluginRegistryEntry>,
    },
    PluginUpdated {
        plugin: PluginRegistryEntry,
    },
    SessionsListed {
        sessions: Vec<SessionSummary>,
    },
    SearchResults {
        query: String,
        hits: Vec<SessionSearchHit>,
    },
    SessionForked {
        report: ForkSessionReport,
    },
    ConflictResolved {
        report: ConflictResolutionReport,
    },
    SchedulesDispatched {
        report: ScheduleDispatchReport,
    },
    WorkspaceGuardChecked {
        result: WorkspaceGuardResult,
    },
    ExternalSchemaChecked {
        status: SchemaGuardStatus,
    },
    DeferredProjectionsListed {
        deferred: Vec<DeferredProjectionRecord>,
    },
    DeferredProjectionsFlushed {
        report: DeferredFlushReport,
    },
    WarmDeltaContext {
        head_sequence: u64,
        previous_sequence: Option<u64>,
        delta_context: Option<String>,
    },
    FileOpResult {
        report: BatchFileReport,
    },
    FileBatchResult {
        report: BatchFileReport,
    },
    FileOpsAuditRecorded {
        tx_id: String,
    },
    FeedbackStatusResult {
        status: crate::watchdog::WatchdogStatusSnapshot,
    },
    FeedbackConfigSaved {
        config: crate::watchdog::WatchdogFeedbackConfig,
    },
    FeedbackReportResult {
        outcome: crate::watchdog::WatchdogReportOutcome,
    },
    FeedbackResolved {
        fingerprint: String,
        resolved: bool,
    },
    Error {
        code: String,
        message: String,
    },
}

/// Execute one IPC request deterministically against `EventStore`.
pub fn dispatch_ipc_request(
    store: &mut EventStore,
    req: IpcRequest,
    probe: &dyn ProcessLivenessProbe,
) -> (IpcResponse, bool) {
    let now_ms = now_epoch_ms();
    match req {
        IpcRequest::Ping => (
            IpcResponse::Pong {
                schema: IPC_SCHEMA_ID.into(),
                server_pid: std::process::id(),
                now_ms,
            },
            false,
        ),
        IpcRequest::Shutdown => (IpcResponse::ShuttingDown, true),
        IpcRequest::ListLocks => match store.list_active_locks(now_ms, probe) {
            Ok(locks) => (IpcResponse::ActiveLocks { locks }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::AcquireLock {
            session_id,
            actor_id,
            harness_id,
            owner_pid,
            proc_start_tag,
            mode,
            lease_ttl_ms,
        } => match store.acquire_session_lock(
            AcquireRequest {
                session_id,
                actor_id,
                harness_id,
                owner_pid,
                proc_start_tag,
                mode,
                lease_ttl_ms: lease_ttl_ms.unwrap_or(DEFAULT_LEASE_TTL_MS),
                wait_timeout_ms: DEFAULT_WAIT_TIMEOUT_MS,
                now_ms,
            },
            probe,
        ) {
            Ok(outcome) => (IpcResponse::AcquireResult { outcome }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::PollTicket {
            session_id,
            ticket_id,
        } => match store.poll_fifo_ticket(&session_id, &ticket_id, now_ms, probe) {
            Ok(outcome) => (IpcResponse::TicketStatus { outcome }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::HeartbeatLock {
            session_id,
            lease_id,
            lease_ttl_ms,
        } => match store.heartbeat_session_lock(
            &session_id,
            &lease_id,
            lease_ttl_ms.unwrap_or(DEFAULT_LEASE_TTL_MS),
            now_ms,
            probe,
        ) {
            Ok(lease) => (IpcResponse::LeaseUpdated { lease }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::ReleaseLock {
            session_id,
            lease_id,
            actor_id,
            owner_pid,
        } => match store.release_session_lock(
            &session_id,
            lease_id.as_deref(),
            actor_id.as_deref(),
            owner_pid,
            now_ms,
            probe,
        ) {
            Ok(promoted_next) => (IpcResponse::Released { promoted_next }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::ForceUnlock { session_id } => {
            match store.force_unlock_session(&session_id, now_ms, probe) {
                Ok((new_fencing_token, promoted_next)) => (
                    IpcResponse::ForceUnlocked {
                        new_fencing_token,
                        promoted_next,
                    },
                    false,
                ),
                Err(e) => (err_resp(e), false),
            }
        }
        IpcRequest::BindHarnessSession {
            session_id,
            harness_id,
            native_session_id,
            native_locator,
        } => match store.bind_harness_session(
            &session_id,
            &harness_id,
            &native_session_id,
            &native_locator,
            "cow_mirror",
            now_ms,
        ) {
            Ok(binding) => (IpcResponse::BindingUpdated { binding }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::ResolveSession {
            harness_id,
            native_session_id,
        } => match store.resolve_canonical_session_id(&harness_id, &native_session_id) {
            Ok(canonical_session_id) => {
                let head_sequence = store
                    .session_head_sequence(&canonical_session_id)
                    .unwrap_or(0);
                let projected_sequence = store
                    .get_binding(&canonical_session_id, &harness_id)
                    .ok()
                    .flatten()
                    .map(|b| b.projected_sequence)
                    .unwrap_or(0);
                (
                    IpcResponse::SessionResolved {
                        canonical_session_id,
                        head_sequence,
                        projected_sequence,
                    },
                    false,
                )
            }
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::IngestJsonl {
            session_id,
            harness_id,
            native_session_id,
            path,
            lease_id,
        } => {
            // Live hook guard: if this native session belongs to a T3 Code settled, archived,
            // deleted, delegated/subagent/mcp, or scheduled-ephemeral thread, return a clean no-op
            // so `nexus-hook` exits 0 without binding or projecting temporary T3 sessions!
            let inferred_home = infer_home_root_for_hook_path(store, Path::new(&path));
            if let Some(ref hr) = inferred_home {
                if lookup_t3_excluded_reason_for_native(hr, &harness_id, &native_session_id)
                    .is_some()
                {
                    return (
                        IpcResponse::Ingested {
                            report: IngestReport {
                                session_id,
                                harness_id,
                                native_locator: path,
                                events_appended: 0,
                                new_byte_offset: 0,
                                head_sequence: 0,
                                echo_suppressed: true,
                            },
                        },
                        false,
                    );
                }
            }
            match store.ingest_jsonl_delta(
                &session_id,
                &harness_id,
                &native_session_id,
                Path::new(&path),
                lease_id.as_deref(),
                now_ms,
                probe,
            ) {
                Ok(report) => (IpcResponse::Ingested { report }, false),
                Err(e) => (err_resp(e), false),
            }
        }
        IpcRequest::ProjectSession {
            session_id,
            target_harness,
            native_session_id,
            target_path,
            codex_home,
            cwd,
        } => match store.project_harness_session(
            &session_id,
            &target_harness,
            &native_session_id,
            Path::new(&target_path),
            codex_home.as_deref().map(Path::new),
            &cwd,
            now_ms,
        ) {
            Ok(report) => (IpcResponse::Projected { report }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::SyncIfStale {
            harness_id,
            native_session_id,
            transcript_path,
            cwd,
        } => {
            let res = (|| -> Result<IpcResponse, StoreError> {
                let canonical_id =
                    store.resolve_canonical_session_id(&harness_id, &native_session_id)?;
                if let Some(ref incoming_cwd) = cwd {
                    let guard =
                        store.verify_session_workspace_guard(&canonical_id, incoming_cwd)?;
                    let strict = [
                        "NMS_STRICT_WORKSPACE_GUARD",
                        "NEXUS_MEMORY_STRICT_WORKSPACE_GUARD",
                    ]
                    .iter()
                    .any(|k| {
                        std::env::var(k)
                            .map(|v| matches!(v.trim(), "1" | "true" | "yes"))
                            .unwrap_or(false)
                    });
                    if !guard.allowed && strict {
                        return Err(StoreError::Conflict(
                            guard
                                .reason
                                .unwrap_or_else(|| "workspace root mismatch".into()),
                        ));
                    }
                }
                let head_seq = store.session_head_sequence(&canonical_id)?;
                let binding = store.get_binding(&canonical_id, &harness_id)?;
                if binding
                    .as_ref()
                    .map(|b| b.sync_mode == "read_only_source" || b.harness_id == "antigravity-acp")
                    .unwrap_or(false)
                {
                    let proj_seq = binding.as_ref().map(|b| b.projected_sequence).unwrap_or(0);
                    return Ok(IpcResponse::SyncedStatus {
                        canonical_session_id: canonical_id,
                        updated: false,
                        projected_sequence: proj_seq,
                    });
                }
                let proj_seq = binding.as_ref().map(|b| b.projected_sequence).unwrap_or(0);
                if head_seq > proj_seq {
                    let locator = transcript_path
                        .or_else(|| binding.as_ref().map(|b| b.native_locator.clone()));
                    if let Some(loc) = locator {
                        if !loc.is_empty() {
                            let raw_loc = loc.split('#').next().unwrap_or(&loc);
                            let ws = cwd.unwrap_or_else(|| ".".into());
                            let extra_home = crate::mesh_sync::infer_extra_home_from_locator(
                                &harness_id,
                                raw_loc,
                            );
                            if let Ok(rep) = store.project_harness_session(
                                &canonical_id,
                                &harness_id,
                                &native_session_id,
                                Path::new(raw_loc),
                                extra_home.as_deref(),
                                &ws,
                                now_ms,
                            ) {
                                return Ok(IpcResponse::SyncedStatus {
                                    canonical_session_id: canonical_id,
                                    updated: true,
                                    projected_sequence: rep.projected_sequence,
                                });
                            }
                        }
                    }
                }
                Ok(IpcResponse::SyncedStatus {
                    canonical_session_id: canonical_id,
                    updated: false,
                    projected_sequence: proj_seq,
                })
            })();
            match res {
                Ok(r) => (r, false),
                Err(e) => (err_resp(e), false),
            }
        }
        IpcRequest::WatchTick { eager_sync } => {
            match store.run_watch_tick(eager_sync, now_ms, probe) {
                Ok(report) => (IpcResponse::WatchTickCompleted { report }, false),
                Err(e) => (err_resp(e), false),
            }
        }
        IpcRequest::ListConflicts { session_id } => {
            match store.list_quarantined_conflicts(&session_id) {
                Ok(conflicts) => (IpcResponse::ConflictsListed { conflicts }, false),
                Err(e) => (err_resp(e), false),
            }
        }
        IpcRequest::ScanResources {
            home_root,
            project_root,
            canonical_skills_root,
            project_id,
        } => {
            let skills_store = canonical_skills_root
                .map(PathBuf::from)
                .unwrap_or_else(|| default_nexus_home().join("skills"));
            match store.scan_and_register_resources(
                home_root.as_deref().map(Path::new),
                project_root.as_deref().map(Path::new),
                &skills_store,
                project_id.as_deref().unwrap_or(""),
                now_ms,
            ) {
                Ok(report) => (IpcResponse::ResourcesScanned { report }, false),
                Err(e) => (err_resp(e), false),
            }
        }
        IpcRequest::SyncSkills {
            target_harness,
            scope,
            project_id,
            target_base_root,
        } => match store.sync_skills_to_harness(
            &target_harness,
            &scope,
            project_id.as_deref().unwrap_or(""),
            Path::new(&target_base_root),
            now_ms,
        ) {
            Ok(report) => (IpcResponse::SkillsSynced { report }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::SyncMcp {
            target_harness,
            scope,
            project_id,
            config_path,
        } => match store.sync_mcp_to_harness_config(
            &target_harness,
            &scope,
            project_id.as_deref().unwrap_or(""),
            Path::new(&config_path),
            now_ms,
        ) {
            Ok(report) => (IpcResponse::McpSynced { report }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::RegisterSchedule { definition } => {
            match store.register_schedule(definition, now_ms) {
                Ok(schedule) => (IpcResponse::ScheduleSaved { schedule }, false),
                Err(e) => (err_resp(e), false),
            }
        }
        IpcRequest::ApproveSchedule {
            schedule_id,
            active_executor_harness,
            enabled,
        } => {
            match store.approve_schedule(&schedule_id, &active_executor_harness, enabled, now_ms) {
                Ok(schedule) => (IpcResponse::ScheduleSaved { schedule }, false),
                Err(e) => (err_resp(e), false),
            }
        }
        IpcRequest::ClaimScheduleSlot {
            schedule_id,
            scheduled_slot_utc,
            caller_executor_harness,
        } => match store.claim_schedule_slot(
            &schedule_id,
            &scheduled_slot_utc,
            &caller_executor_harness,
            now_ms,
            probe,
        ) {
            Ok(outcome) => (IpcResponse::SlotClaimResult { outcome }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::ProjectSchedule {
            schedule_id,
            target_harness,
        } => match store.project_schedule_for_harness(&schedule_id, &target_harness) {
            Ok(projection) => (IpcResponse::ScheduleProjected { projection }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::RegisterResourceWatch {
            watch_id,
            scope,
            project_id,
            base_root,
            canonical_skills_root,
            harnesses,
            auto_sync_skills,
            auto_sync_mcp,
            auto_sync_rules,
        } => {
            let skills_store = canonical_skills_root
                .map(PathBuf::from)
                .unwrap_or_else(|| default_nexus_home().join("skills"));
            match store.register_resource_watch_root(
                &watch_id,
                &scope,
                project_id.as_deref().unwrap_or(""),
                Path::new(&base_root),
                &skills_store,
                &harnesses,
                auto_sync_skills,
                auto_sync_mcp,
                auto_sync_rules,
                now_ms,
            ) {
                Ok(watch) => (IpcResponse::ResourceWatchSaved { watch }, false),
                Err(e) => (err_resp(e), false),
            }
        }
        IpcRequest::RegisterSessionMesh {
            mesh_id,
            home_root,
            project_root,
            project_id,
            harnesses,
            auto_project_siblings,
        } => match store.register_session_watch_mesh(
            &mesh_id,
            Path::new(&home_root),
            project_root.as_deref().map(Path::new),
            project_id.as_deref().unwrap_or(""),
            &harnesses,
            auto_project_siblings,
            now_ms,
        ) {
            Ok(mesh) => (IpcResponse::SessionMeshSaved { mesh }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::ListSessionMeshes => match store.list_session_watch_meshes() {
            Ok(meshes) => (IpcResponse::SessionMeshesListed { meshes }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::UpsertProject {
            project_id,
            canonical_root_path,
            title,
            git_remote,
        } => match store.upsert_project(
            &project_id,
            &canonical_root_path,
            &title,
            git_remote.as_deref(),
            now_ms,
        ) {
            Ok(()) => (IpcResponse::ProjectSaved { project_id }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::ListProjects => match store.list_projects() {
            Ok(projects) => (IpcResponse::ProjectsListed { projects }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::UpsertSection {
            section_id,
            section_name,
            source_origin,
            session_id,
        } => match store.upsert_section_membership(
            &section_id,
            &section_name,
            &source_origin,
            &session_id,
            None,
            now_ms,
        ) {
            Ok(()) => (IpcResponse::SectionSaved { section_id }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::ListSections => match store.list_section_groups() {
            Ok(sections) => (IpcResponse::SectionsListed { sections }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::ListRules { scope, project_id } => {
            match store.list_rules(scope.as_deref(), project_id.as_deref()) {
                Ok(rules) => (IpcResponse::RulesListed { rules }, false),
                Err(e) => (err_resp(e), false),
            }
        }
        IpcRequest::SyncRules {
            target_harness,
            scope,
            project_id,
            target_base_root,
        } => match store.sync_rules_to_harness(
            &target_harness,
            &scope,
            project_id.as_deref().unwrap_or(""),
            Path::new(&target_base_root),
            now_ms,
        ) {
            Ok(report) => (IpcResponse::RulesSynced { report }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::RollbackTarget { target_path } => {
            match store.restore_latest_backup(Path::new(&target_path)) {
                Ok(restored) => (
                    IpcResponse::RollbackCompleted {
                        target_path,
                        restored,
                    },
                    false,
                ),
                Err(e) => (err_resp(e), false),
            }
        }
        IpcRequest::InstallHooks {
            target_harness,
            config_path,
            nexus_hook_bin,
            socket_path,
        } => match store.install_harness_hooks(
            &target_harness,
            Path::new(&config_path),
            Path::new(&nexus_hook_bin),
            Path::new(&socket_path),
            now_ms,
        ) {
            Ok(result) => (IpcResponse::HooksInstalled { result }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::UninstallHooks { config_path } => {
            match store.uninstall_harness_hooks(Path::new(&config_path), now_ms) {
                Ok(result) => (IpcResponse::HooksUninstalled { result }, false),
                Err(e) => (err_resp(e), false),
            }
        }
        IpcRequest::RemoveSkill {
            skill_name,
            scope,
            project_id,
        } => match store.remove_skill_and_propagate(
            &skill_name,
            &scope,
            project_id.as_deref().unwrap_or(""),
        ) {
            Ok(result) => (IpcResponse::ResourceRemoved { result }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::RemoveMcp {
            server_name,
            scope,
            project_id,
        } => match store.remove_mcp_and_propagate(
            &server_name,
            &scope,
            project_id.as_deref().unwrap_or(""),
            now_ms,
        ) {
            Ok(result) => (IpcResponse::ResourceRemoved { result }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::RemoveRule {
            rule_key,
            scope,
            project_id,
        } => match store.remove_rule_and_propagate(
            &rule_key,
            &scope,
            project_id.as_deref().unwrap_or(""),
        ) {
            Ok(result) => (IpcResponse::ResourceRemoved { result }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::ListSchedules => match store.list_schedules() {
            Ok(schedules) => (IpcResponse::SchedulesListed { schedules }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::ListScheduleRuns { schedule_id } => {
            match store.list_schedule_runs(schedule_id.as_deref()) {
                Ok(runs) => (IpcResponse::ScheduleRunsListed { runs }, false),
                Err(e) => (err_resp(e), false),
            }
        }
        IpcRequest::RunMaintenanceGc { extra_tmp_dirs } => {
            let mut dirs: Vec<PathBuf> = vec![default_nexus_home()];
            for d in extra_tmp_dirs {
                dirs.push(PathBuf::from(d));
            }
            let refs: Vec<&Path> = dirs.iter().map(PathBuf::as_path).collect();
            match store.run_maintenance_gc(&GcPolicy::default(), &refs, now_ms) {
                Ok(report) => (IpcResponse::MaintenanceGcCompleted { report }, false),
                Err(e) => (err_resp(e), false),
            }
        }
        IpcRequest::RunCrossHarnessGc { policy, home_root } => {
            let resolved_home = home_root
                .map(PathBuf::from)
                .or_else(|| {
                    store
                        .list_session_watch_meshes()
                        .ok()
                        .and_then(|ms| ms.into_iter().next())
                        .map(|m| PathBuf::from(m.home_root))
                })
                .unwrap_or_else(default_user_home);
            match run_cross_harness_gc(store, &resolved_home, &policy, now_ms) {
                Ok(report) => (IpcResponse::CrossHarnessGcCompleted { report }, false),
                Err(e) => (err_resp(e), false),
            }
        }
        IpcRequest::RunConvergence => match run_authoritative_convergence_pass(store, now_ms) {
            Ok(report) => (IpcResponse::ConvergenceCompleted { report }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::Doctor => match store.doctor_report() {
            Ok(report) => (IpcResponse::DoctorSummary { report }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::ListSkills { scope, project_id } => {
            match store.list_skills(scope.as_deref(), project_id.as_deref()) {
                Ok(skills) => (IpcResponse::SkillsListed { skills }, false),
                Err(e) => (err_resp(e), false),
            }
        }
        IpcRequest::ListMcp { scope, project_id } => {
            match store.list_mcp_servers(scope.as_deref(), project_id.as_deref()) {
                Ok(servers) => (IpcResponse::McpListed { servers }, false),
                Err(e) => (err_resp(e), false),
            }
        }
        IpcRequest::ListPlugins => match store.list_plugins() {
            Ok(plugins) => (IpcResponse::PluginsListed { plugins }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::ApprovePlugin { plugin_id, enabled } => {
            match store.approve_plugin(&plugin_id, enabled, now_ms) {
                Ok(plugin) => (IpcResponse::PluginUpdated { plugin }, false),
                Err(e) => (err_resp(e), false),
            }
        }
        IpcRequest::ListSessions { limit } => match store.list_all_sessions(limit.unwrap_or(100)) {
            Ok(sessions) => (IpcResponse::SessionsListed { sessions }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::SearchSessions {
            query,
            project_id,
            limit,
        } => match store.search_sessions_fts(&query, project_id.as_deref(), limit.unwrap_or(50)) {
            Ok(hits) => (IpcResponse::SearchResults { query, hits }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::ForkSession {
            source_session_id,
            new_session_id,
            title,
        } => match store.fork_session(
            &source_session_id,
            new_session_id.as_deref(),
            title.as_deref(),
            now_ms,
        ) {
            Ok(report) => (IpcResponse::SessionForked { report }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::ListAllConflicts => match store.list_all_quarantined_conflicts() {
            Ok(conflicts) => (IpcResponse::ConflictsListed { conflicts }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::ResolveConflict {
            conflict_id,
            action,
        } => match store.resolve_quarantined_conflict(&conflict_id, &action, now_ms) {
            Ok(report) => (IpcResponse::ConflictResolved { report }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::DispatchSchedules {
            runner_bin,
            timeout_ms,
        } => {
            let _ = store.tick_due_schedules(now_ms, probe);
            match store.dispatch_claimed_schedules(
                runner_bin.as_deref().map(Path::new),
                timeout_ms.unwrap_or(30_000),
                now_ms,
                probe,
            ) {
                Ok(report) => (IpcResponse::SchedulesDispatched { report }, false),
                Err(e) => (err_resp(e), false),
            }
        }
        IpcRequest::CheckWorkspaceGuard { session_id, cwd } => {
            match store.verify_session_workspace_guard(&session_id, &cwd) {
                Ok(result) => (IpcResponse::WorkspaceGuardChecked { result }, false),
                Err(e) => (err_resp(e), false),
            }
        }
        IpcRequest::CheckExternalSchema {
            harness_id,
            db_path,
        } => match verify_external_sqlite_schema(&harness_id, Path::new(&db_path)) {
            Ok(status) => (IpcResponse::ExternalSchemaChecked { status }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::ListDeferredProjections => match store.list_deferred_projections() {
            Ok(deferred) => (IpcResponse::DeferredProjectionsListed { deferred }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::FlushDeferredProjections => {
            let gui_probe = OsGuiProcessProbe;
            match store.flush_deferred_projections(now_ms, &gui_probe) {
                Ok(report) => (IpcResponse::DeferredProjectionsFlushed { report }, false),
                Err(e) => (err_resp(e), false),
            }
        }
        IpcRequest::WarmDeltaSync {
            session_id,
            actor_id,
            record_only,
        } => match store.sync_warm_process_delta(&session_id, &actor_id, record_only, now_ms) {
            Ok((head_sequence, previous_sequence, delta_context)) => (
                IpcResponse::WarmDeltaContext {
                    head_sequence,
                    previous_sequence,
                    delta_context,
                },
                false,
            ),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::FileOp {
            workspace_root,
            operation,
            dry_run,
            session_id,
        } => {
            let ws = Path::new(&workspace_root);
            let outcome = execute_single_op(ws, &operation, dry_run);
            let report = wrap_single_outcome(ws, dry_run, outcome);
            let sid = session_id.as_deref().unwrap_or("");
            let _ = record_file_ops_audit_event(store, sid, "ipc:file_op", &report);
            (IpcResponse::FileOpResult { report }, false)
        }
        IpcRequest::FileBatch {
            workspace_root,
            mode,
            ops,
            dry_run,
            session_id,
        } => {
            let ws = Path::new(&workspace_root);
            let req = BatchFileRequest { mode, dry_run, ops };
            let report = execute_batch(ws, &req);
            let sid = session_id.as_deref().unwrap_or("");
            let _ = record_file_ops_audit_event(store, sid, "ipc:file_batch", &report);
            (IpcResponse::FileBatchResult { report }, false)
        }
        IpcRequest::RecordFileOpsAudit {
            session_id,
            actor_id,
            report,
        } => {
            let tx_id = report.tx_id.clone();
            match record_file_ops_audit_event(store, &session_id, &actor_id, &report) {
                Ok(()) => (IpcResponse::FileOpsAuditRecorded { tx_id }, false),
                Err(e) => (err_resp(e), false),
            }
        }
        IpcRequest::FeedbackStatus => (
            IpcResponse::FeedbackStatusResult {
                status: store.watchdog_status(),
            },
            false,
        ),
        IpcRequest::FeedbackSetConfig { config } => match store.save_watchdog_config(&config) {
            Ok(saved) => (IpcResponse::FeedbackConfigSaved { config: saved }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::FeedbackReport {
            fingerprint,
            user_note,
            dry_run,
        } => match store.render_or_submit_feedback_report(
            fingerprint.as_deref(),
            user_note.as_deref(),
            dry_run,
            now_ms,
        ) {
            Ok(outcome) => (IpcResponse::FeedbackReportResult { outcome }, false),
            Err(e) => (err_resp(e), false),
        },
        IpcRequest::FeedbackResolve { fingerprint } => {
            match store.resolve_watchdog_incident(&fingerprint, now_ms) {
                Ok(resolved) => (
                    IpcResponse::FeedbackResolved {
                        fingerprint,
                        resolved,
                    },
                    false,
                ),
                Err(e) => (err_resp(e), false),
            }
        }
    }
}

fn err_resp(err: StoreError) -> IpcResponse {
    let code = match &err {
        StoreError::FencedOut(_) => "fenced_out",
        StoreError::Conflict(_) => "conflict",
        StoreError::NotFound(_) => "not_found",
        StoreError::Protocol(_) => "protocol_error",
        StoreError::Sql(_) => "sqlite_error",
        StoreError::Io(_) => "io_error",
        StoreError::State(_) => "invalid_state",
    };
    IpcResponse::Error {
        code: code.into(),
        message: err.to_string(),
    }
}

pub fn default_user_home() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home);
        }
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        if !profile.trim().is_empty() {
            return PathBuf::from(profile);
        }
    }
    std::env::temp_dir()
}

fn infer_home_root_for_hook_path(store: &EventStore, path: &Path) -> Option<PathBuf> {
    if let Ok(meshes) = store.list_session_watch_meshes() {
        for m in meshes {
            let hr = PathBuf::from(&m.home_root);
            if path.starts_with(&hr) {
                return Some(hr);
            }
        }
    }
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name().and_then(|n| n.to_str()) {
            if matches!(name, ".codex" | ".claude" | ".gemini" | ".t3") {
                return Some(parent.to_path_buf());
            }
        }
        cur = parent;
    }
    None
}

/// Losslessly migrate legacy `~/.nexus-memory` into `~/.nexus-memory-system` when the new home
/// directory does not yet exist and no live legacy `nexusd` daemon is actively serving on it.
pub fn migrate_legacy_home_if_needed(new_home: &Path, legacy_home: &Path) -> std::io::Result<bool> {
    if new_home.exists() || !legacy_home.join("canonical.sqlite").is_file() {
        return Ok(false);
    }
    for legacy_sock in [
        legacy_home.join("run").join("nexusd.sock"),
        legacy_home.join("nexusd.sock"),
    ] {
        if legacy_sock.exists()
            && matches!(
                send_ipc_unix(&legacy_sock, &IpcRequest::Ping),
                Ok(IpcResponse::Pong { .. })
            )
        {
            return Ok(false);
        }
    }
    fs::rename(legacy_home, new_home)?;
    let _ = fs::remove_file(new_home.join("run").join("nexusd.sock"));
    let _ = fs::remove_file(new_home.join("nexusd.sock"));
    Ok(true)
}

pub fn default_nms_home() -> PathBuf {
    for key in ["NEXUS_MEMORY_SYSTEM_HOME", "NMS_HOME", "NEXUS_MEMORY_HOME"] {
        if let Ok(custom) = std::env::var(key) {
            if !custom.trim().is_empty() {
                return PathBuf::from(custom);
            }
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let base = PathBuf::from(home);
        let new_home = base.join(".nexus-memory-system");
        let legacy_home = base.join(".nexus-memory");
        let _ = migrate_legacy_home_if_needed(&new_home, &legacy_home);
        return new_home;
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let base = PathBuf::from(profile);
        let new_home = base.join(".nexus-memory-system");
        let legacy_home = base.join(".nexus-memory");
        let _ = migrate_legacy_home_if_needed(&new_home, &legacy_home);
        return new_home;
    }
    std::env::temp_dir().join("nexus-memory-system")
}

/// Compatibility alias for `default_nms_home`.
pub fn default_nexus_home() -> PathBuf {
    default_nms_home()
}

pub fn default_socket_path() -> PathBuf {
    for key in [
        "NEXUS_MEMORY_SYSTEM_SOCKET",
        "NMS_SOCKET",
        "NEXUS_MEMORY_SOCKET",
    ] {
        if let Ok(custom) = std::env::var(key) {
            if !custom.trim().is_empty() {
                return PathBuf::from(custom);
            }
        }
    }
    let candidate = default_nms_home().join("run").join("nmsd.sock");
    #[cfg(unix)]
    {
        // macOS sockaddr_un.sun_path (SUN_LEN) is 104 bytes; fall back to an owner-verified
        // `/tmp/nms-<euid>/nmsd.sock` directory when the home path is too deep.
        if candidate.to_string_lossy().len() >= 96 {
            let euid = unsafe { libc::geteuid() };
            return PathBuf::from(format!("/tmp/nms-{euid}/nmsd.sock"));
        }
    }
    candidate
}

pub fn default_db_path() -> PathBuf {
    default_nms_home().join("canonical.sqlite")
}

/// Run the single-threaded serialized `nexusd` IPC server loop.
#[cfg(unix)]
pub fn serve_ipc_unix(
    db_path: &Path,
    socket_path: &Path,
    max_requests: Option<usize>,
) -> Result<(), StoreError> {
    serve_ipc_unix_with_options(db_path, socket_path, max_requests, None, false)
}

/// Run the single-threaded serialized `nexusd` IPC server loop with optional kernel `poll()`
/// idle timeout driving the lock-free single-threaded background `run_watch_tick` auto-tailer!
#[cfg(unix)]
pub fn serve_ipc_unix_with_options(
    db_path: &Path,
    socket_path: &Path,
    max_requests: Option<usize>,
    watch_interval_ms: Option<u64>,
    eager_watch_sync: bool,
) -> Result<(), StoreError> {
    serve_ipc_unix_full(
        db_path,
        socket_path,
        max_requests,
        watch_interval_ms,
        eager_watch_sync,
        Some(300),
    )
}

/// Append one bounded, owner-only (`0600`) JSONL observability log line for `nexusd`
/// (rotates `.1` automatically once exceeding 5 MiB).
#[cfg(unix)]
fn append_daemon_log(log_path: Option<&Path>, event: &serde_json::Value) {
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;

    let Some(path) = log_path else {
        return;
    };
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() >= 5 * 1024 * 1024 {
            let rotated = PathBuf::from(format!("{}.1", path.display()));
            let _ = fs::rename(path, rotated);
        }
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = fs::create_dir_all(parent);
        }
    }
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
    {
        if let Ok(mut line) = serde_json::to_string(event) {
            line.push('\n');
            let _ = file.write_all(line.as_bytes());
        }
    }
}

#[cfg(unix)]
fn log_watch_tick_if_notable(
    log_path: Option<&Path>,
    trigger: &str,
    elapsed_us: u128,
    rep: &WatchTickReport,
) {
    let active = rep.sessions_ingested > 0
        || rep.siblings_projected > 0
        || rep.siblings_deferred > 0
        || rep.deferred_flushed > 0
        || rep.conflicts_quarantined > 0
        || rep.mesh_sessions_discovered > 0
        || rep.mesh_siblings_projected > 0
        || rep.resource_skills_synced > 0
        || rep.resource_mcp_synced > 0
        || rep.resource_rules_synced > 0;
    if active {
        append_daemon_log(
            log_path,
            &serde_json::json!({
                "ts_ms": now_epoch_ms(),
                "event": "watch_tick",
                "trigger": trigger,
                "elapsed_ms": (elapsed_us as f64) / 1000.0,
                "rss_kib": crate::storage_gc::current_process_max_rss_kib(),
                "checked_bindings": rep.checked_bindings,
                "sessions_ingested": rep.sessions_ingested,
                "events_appended": rep.events_appended,
                "siblings_projected": rep.siblings_projected,
                "siblings_deferred": rep.siblings_deferred,
                "deferred_flushed": rep.deferred_flushed,
                "conflicts_quarantined": rep.conflicts_quarantined,
                "mesh_discovered": rep.mesh_sessions_discovered,
                "mesh_projected": rep.mesh_siblings_projected,
                "skills_synced": rep.resource_skills_synced,
                "mcp_synced": rep.resource_mcp_synced,
                "rules_synced": rep.resource_rules_synced
            }),
        );
    }
}

/// Full-featured `nexusd` event loop with configurable background watch interval AND
/// periodic automatic bounded storage/WAL/memory GC (`gc_interval_secs`).
#[cfg(unix)]
pub fn serve_ipc_unix_full(
    db_path: &Path,
    socket_path: &Path,
    max_requests: Option<usize>,
    watch_interval_ms: Option<u64>,
    eager_watch_sync: bool,
    gc_interval_secs: Option<u64>,
) -> Result<(), StoreError> {
    let default_log = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|d| d.join("nexusd.log"));
    serve_ipc_unix_with_log(
        db_path,
        socket_path,
        max_requests,
        watch_interval_ms,
        eager_watch_sync,
        gc_interval_secs,
        default_log.as_deref(),
    )
}

/// Full-featured `nexusd` event loop with explicit structured JSONL observability log path.
#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
pub fn serve_ipc_unix_with_log(
    db_path: &Path,
    socket_path: &Path,
    max_requests: Option<usize>,
    watch_interval_ms: Option<u64>,
    eager_watch_sync: bool,
    gc_interval_secs: Option<u64>,
    log_path: Option<&Path>,
) -> Result<(), StoreError> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    let mut store = EventStore::open(db_path)?;
    let db_dir = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf);
    if let Some(parent) = socket_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
            let mut p = fs::metadata(parent)?.permissions();
            p.set_mode(0o700);
            let _ = fs::set_permissions(parent, p);
        }
    }
    if socket_path.exists() {
        let _ = fs::remove_file(socket_path);
    }
    let listener = UnixListener::bind(socket_path)?;
    let mut sock_perm = fs::metadata(socket_path)?.permissions();
    sock_perm.set_mode(0o600);
    fs::set_permissions(socket_path, sock_perm)?;

    let probe = OsProcessProbe;
    let gc_policy = GcPolicy::default();
    let mut handled = 0usize;
    let watch_interval = watch_interval_ms
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis);
    let gc_interval = gc_interval_secs
        .filter(|&secs| secs > 0)
        .map(Duration::from_secs);
    let mut last_watch_tick = std::time::Instant::now();
    let mut last_gc_tick = std::time::Instant::now();
    let mut last_heartbeat = std::time::Instant::now();
    let mut watchdog = crate::watchdog::RuntimeWatchdogMonitor::new();

    append_daemon_log(
        log_path,
        &serde_json::json!({
            "ts_ms": now_epoch_ms(),
            "event": "daemon.started",
            "version": env!("CARGO_PKG_VERSION"),
            "pid": std::process::id(),
            "db_path": db_path.to_string_lossy(),
            "socket_path": socket_path.to_string_lossy(),
            "watch_interval_ms": watch_interval_ms,
            "eager_watch_sync": eager_watch_sync,
            "rss_kib": crate::storage_gc::current_process_max_rss_kib()
        }),
    );

    // Native OS kernel event multiplexer (`kqueue` on macOS, `inotify` + `poll` on Linux)!
    let mut fs_watcher = if watch_interval.is_some() {
        let mut w = crate::fs_notify::KernelFsWatcher::new();
        if let Some(ref mut watcher) = w {
            watcher.sync_paths(&store.collect_kernel_watch_paths());
            let _ = watcher.drain_fs_events();
        }
        w
    } else {
        None
    };

    let fs_debounce = Duration::from_millis(150);
    let mut pending_fs_sync = false;
    // Run full 13-harness directory discovery every 15s (or immediately on first tick / after
    // RegisterSessionMesh / RegisterResourceWatch), while running O(1) bound-session tail on
    // every 1s / kqueue wakeup! Keep immediate discovery when watch_interval <= 200ms (tests!).
    let full_discovery_interval = match watch_interval {
        Some(iv) if iv <= Duration::from_millis(250) => Duration::from_millis(0),
        _ => Duration::from_secs(15),
    };
    let mut last_full_discovery = std::time::Instant::now()
        .checked_sub(Duration::from_secs(60))
        .unwrap_or_else(std::time::Instant::now);

    loop {
        if let Some(g_int) = gc_interval {
            if last_gc_tick.elapsed() >= g_int {
                let mut tmp_dirs: Vec<&Path> = Vec::new();
                if let Some(ref d) = db_dir {
                    tmp_dirs.push(d.as_path());
                }
                let conv_count = run_authoritative_convergence_pass(&mut store, now_epoch_ms())
                    .map(|c| {
                        c.t3_ephemeral_converged
                            + c.deleted_sessions_converged
                            + c.archived_sessions_converged
                    })
                    .unwrap_or(0);
                if let Ok(gc_rep) = store.run_maintenance_gc(&gc_policy, &tmp_dirs, now_epoch_ms())
                {
                    append_daemon_log(
                        log_path,
                        &serde_json::json!({
                            "ts_ms": now_epoch_ms(),
                            "event": "gc.completed",
                            "pruned_backups": gc_rep.backups_pruned,
                            "pruned_orphan_tmp": gc_rep.orphan_tmps_deleted,
                            "sessions_converged": conv_count,
                            "rss_kib": crate::storage_gc::current_process_max_rss_kib()
                        }),
                    );
                }
                last_gc_tick = std::time::Instant::now();
            }
        }
        if last_heartbeat.elapsed() >= Duration::from_secs(60) {
            let hb_now = now_epoch_ms();
            watchdog.observe_heartbeat(&mut store, hb_now);
            let active_locks = store
                .list_active_locks(hb_now, &probe)
                .map(|v| v.len())
                .unwrap_or(0);
            let deferred = store
                .list_deferred_projections()
                .map(|v| v.len())
                .unwrap_or(0);
            append_daemon_log(
                log_path,
                &serde_json::json!({
                    "ts_ms": hb_now,
                    "event": "daemon.heartbeat",
                    "pid": std::process::id(),
                    "ipc_handled": handled,
                    "active_locks": active_locks,
                    "deferred_projections": deferred,
                    "rss_kib": crate::storage_gc::current_process_rss_kib()
                }),
            );
            last_heartbeat = std::time::Instant::now();
        }
        if let Some(interval) = watch_interval {
            let elapsed = last_watch_tick.elapsed();
            if elapsed >= interval || (pending_fs_sync && elapsed >= fs_debounce) {
                let t0 = std::time::Instant::now();
                let trig = if pending_fs_sync && elapsed < interval {
                    "kernel_fs_coalesced"
                } else {
                    "interval"
                };
                pending_fs_sync = false;
                if let Some(ref mut watcher) = fs_watcher {
                    let _ = watcher.drain_fs_events();
                }
                let do_full = last_full_discovery.elapsed() >= full_discovery_interval;
                let tick_now = now_epoch_ms();
                let tick_res = store.run_watch_tick_with_discovery(
                    eager_watch_sync,
                    do_full,
                    tick_now,
                    &probe,
                );
                let elapsed_us = t0.elapsed().as_micros();
                watchdog.observe_watch_tick_result(
                    &mut store,
                    (elapsed_us / 1000) as u64,
                    do_full,
                    &tick_res,
                    tick_now,
                );
                if let Ok(ref rep) = tick_res {
                    log_watch_tick_if_notable(log_path, trig, elapsed_us, rep);
                }
                if do_full {
                    last_full_discovery = std::time::Instant::now();
                    if let Some(ref mut watcher) = fs_watcher {
                        watcher.sync_paths(&store.collect_kernel_watch_paths());
                    }
                }
                last_watch_tick = std::time::Instant::now();
            }
            let next_deadline = if pending_fs_sync {
                fs_debounce.min(interval)
            } else {
                interval
            };
            let rem_ms = next_deadline
                .saturating_sub(last_watch_tick.elapsed())
                .as_millis()
                .max(1)
                .min(i32::MAX as u128) as libc::c_int;

            let wakeup = if let Some(ref mut watcher) = fs_watcher {
                watcher.wait_for_ipc_or_fs(listener.as_raw_fd(), rem_ms)
            } else {
                let mut pfd = libc::pollfd {
                    fd: listener.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: `pfd` points to 1 valid stack `pollfd` for `listener`.
                let rc = unsafe { libc::poll(&mut pfd as *mut libc::pollfd, 1, rem_ms) };
                crate::fs_notify::WaitWakeup {
                    ipc_ready: rc > 0 && (pfd.revents & libc::POLLIN) != 0,
                    fs_ready: false,
                    timed_out: rc == 0,
                }
            };

            if wakeup.fs_ready && last_watch_tick.elapsed() < fs_debounce {
                // Coalesce bursty WAL / chunk writes into a single watch tick after 150ms!
                pending_fs_sync = true;
            } else if wakeup.timed_out || wakeup.fs_ready {
                let t0 = std::time::Instant::now();
                let trig = if wakeup.fs_ready {
                    "kernel_fs"
                } else if pending_fs_sync {
                    "kernel_fs_coalesced"
                } else {
                    "poll_timeout"
                };
                pending_fs_sync = false;
                let do_full = last_full_discovery.elapsed() >= full_discovery_interval;
                let tick_now = now_epoch_ms();
                let tick_res = store.run_watch_tick_with_discovery(
                    eager_watch_sync,
                    do_full,
                    tick_now,
                    &probe,
                );
                let elapsed_us = t0.elapsed().as_micros();
                watchdog.observe_watch_tick_result(
                    &mut store,
                    (elapsed_us / 1000) as u64,
                    do_full,
                    &tick_res,
                    tick_now,
                );
                if let Ok(ref rep) = tick_res {
                    log_watch_tick_if_notable(log_path, trig, elapsed_us, rep);
                }
                if do_full {
                    last_full_discovery = std::time::Instant::now();
                    if let Some(ref mut watcher) = fs_watcher {
                        watcher.sync_paths(&store.collect_kernel_watch_paths());
                    }
                }
                last_watch_tick = std::time::Instant::now();
            }
            if !wakeup.ipc_ready {
                continue;
            }
        }

        let stream = match listener.accept() {
            Ok((s, _)) => s,
            Err(_) => continue,
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

        let mut reader = BufReader::new(&stream);
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            continue;
        }
        let t_ipc = std::time::Instant::now();
        let (resp, should_stop) = match serde_json::from_str::<IpcRequest>(line.trim()) {
            Ok(req) => {
                let log_tag = match &req {
                    IpcRequest::AcquireLock {
                        session_id,
                        harness_id,
                        ..
                    } => Some(("lock.acquire", session_id.clone(), harness_id.clone())),
                    IpcRequest::ReleaseLock { session_id, .. } => {
                        Some(("lock.release", session_id.clone(), String::new()))
                    }
                    IpcRequest::ForceUnlock { session_id } => {
                        Some(("lock.force_unlock", session_id.clone(), String::new()))
                    }
                    _ => None,
                };
                let mutates_watch_paths = matches!(
                    req,
                    IpcRequest::BindHarnessSession { .. }
                        | IpcRequest::IngestJsonl { .. }
                        | IpcRequest::ProjectSession { .. }
                        | IpcRequest::RegisterSessionMesh { .. }
                        | IpcRequest::RegisterResourceWatch { .. }
                        | IpcRequest::WatchTick { .. }
                );
                let triggers_post_turn_sync = matches!(
                    req,
                    IpcRequest::ReleaseLock { .. }
                        | IpcRequest::ForceUnlock { .. }
                        | IpcRequest::IngestJsonl { .. }
                );
                let out = dispatch_ipc_request(&mut store, req, &probe);
                if triggers_post_turn_sync && eager_watch_sync {
                    pending_fs_sync = true;
                }
                if mutates_watch_paths {
                    if let Some(ref mut watcher) = fs_watcher {
                        watcher.sync_paths(&store.collect_kernel_watch_paths());
                    }
                }
                if let Some((ev_name, sid, hid)) = log_tag {
                    let outcome_str = match &out.0 {
                        IpcResponse::AcquireResult { outcome } => format!("{outcome:?}"),
                        IpcResponse::Released { .. } => "released".into(),
                        IpcResponse::ForceUnlocked { .. } => "force_unlocked".into(),
                        IpcResponse::Error { code, .. } => format!("error:{code}"),
                        _ => "ok".into(),
                    };
                    append_daemon_log(
                        log_path,
                        &serde_json::json!({
                            "ts_ms": now_epoch_ms(),
                            "event": ev_name,
                            "session_id": sid,
                            "harness_id": hid,
                            "elapsed_ms": (t_ipc.elapsed().as_micros() as f64) / 1000.0,
                            "outcome": outcome_str
                        }),
                    );
                }
                out
            }
            Err(e) => (
                IpcResponse::Error {
                    code: "bad_request_json".into(),
                    message: e.to_string(),
                },
                false,
            ),
        };
        if let Ok(mut encoded) = serde_json::to_vec(&resp) {
            encoded.push(b'\n');
            let mut writer = &stream;
            let _ = writer.write_all(&encoded);
            let _ = writer.flush();
        }
        handled += 1;
        if should_stop || max_requests.map(|m| handled >= m).unwrap_or(false) {
            append_daemon_log(
                log_path,
                &serde_json::json!({
                    "ts_ms": now_epoch_ms(),
                    "event": "daemon.stopped",
                    "pid": std::process::id(),
                    "ipc_handled": handled
                }),
            );
            break;
        }
    }
    let _ = fs::remove_file(socket_path);
    Ok(())
}

fn ipc_read_timeout(req: &IpcRequest) -> Duration {
    match req {
        IpcRequest::RunCrossHarnessGc { .. }
        | IpcRequest::RunConvergence
        | IpcRequest::RunMaintenanceGc { .. } => Duration::from_secs(120),
        _ => Duration::from_secs(5),
    }
}

/// Send one request to `nexus-memory-systemd` (`nmsd`) over the Unix Domain Socket (`< 0.5 ms` round-trip).
#[cfg(unix)]
pub fn send_ipc_unix(socket_path: &Path, req: &IpcRequest) -> Result<IpcResponse, StoreError> {
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(socket_path)?;
    stream.set_read_timeout(Some(ipc_read_timeout(req)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    let mut payload = serde_json::to_vec(req)
        .map_err(|e| StoreError::State(format!("serialize IPC request: {e}")))?;
    payload.push(b'\n');
    stream.write_all(&payload)?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    let n = reader.read_line(&mut resp_line)?;
    if n == 0 {
        return Err(StoreError::State(
            "empty IPC response from nexus-memory-systemd".into(),
        ));
    }
    serde_json::from_str::<IpcResponse>(resp_line.trim())
        .map_err(|e| StoreError::State(format!("invalid IPC response JSON: {e}")))
}

#[cfg(not(unix))]
pub fn serve_ipc_unix(
    db_path: &Path,
    socket_addr_file: &Path,
    max_requests: Option<usize>,
) -> Result<(), StoreError> {
    serve_ipc_unix_with_options(db_path, socket_addr_file, max_requests, None, false)
}

#[cfg(not(unix))]
pub fn serve_ipc_unix_with_options(
    db_path: &Path,
    socket_addr_file: &Path,
    max_requests: Option<usize>,
    watch_interval_ms: Option<u64>,
    eager_watch_sync: bool,
) -> Result<(), StoreError> {
    serve_ipc_unix_full(
        db_path,
        socket_addr_file,
        max_requests,
        watch_interval_ms,
        eager_watch_sync,
        Some(300),
    )
}

#[cfg(not(unix))]
#[allow(clippy::too_many_arguments)]
pub fn serve_ipc_unix_with_log(
    db_path: &Path,
    socket_addr_file: &Path,
    max_requests: Option<usize>,
    watch_interval_ms: Option<u64>,
    eager_watch_sync: bool,
    gc_interval_secs: Option<u64>,
    _log_path: Option<&Path>,
) -> Result<(), StoreError> {
    serve_ipc_unix_full(
        db_path,
        socket_addr_file,
        max_requests,
        watch_interval_ms,
        eager_watch_sync,
        gc_interval_secs,
    )
}

#[cfg(not(unix))]
pub fn serve_ipc_unix_full(
    db_path: &Path,
    socket_addr_file: &Path,
    max_requests: Option<usize>,
    watch_interval_ms: Option<u64>,
    eager_watch_sync: bool,
    gc_interval_secs: Option<u64>,
) -> Result<(), StoreError> {
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc::{self, RecvTimeoutError};

    if socket_addr_file.exists() {
        let _ = fs::remove_file(socket_addr_file);
    }
    let mut store = EventStore::open(db_path)?;
    let db_dir = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf);
    if let Some(parent) = socket_addr_file.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    crate::adapters::atomic_write_private(socket_addr_file, addr.to_string().as_bytes())?;
    let (tx, rx) = mpsc::channel::<TcpStream>();
    let accept_handle = std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            if tx.send(stream).is_err() {
                break;
            }
        }
    });

    let probe = OsProcessProbe;
    let gc_policy = GcPolicy::default();
    let watch_interval = watch_interval_ms
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis);
    let gc_interval = gc_interval_secs
        .filter(|&secs| secs > 0)
        .map(Duration::from_secs);
    let mut last_watch_tick = std::time::Instant::now();
    let mut last_gc_tick = std::time::Instant::now();
    let mut last_heartbeat = std::time::Instant::now();
    let mut watchdog = crate::watchdog::RuntimeWatchdogMonitor::new();
    let mut handled = 0usize;
    loop {
        if let Some(g_int) = gc_interval {
            if last_gc_tick.elapsed() >= g_int {
                let mut tmp_dirs: Vec<&Path> = Vec::new();
                if let Some(ref d) = db_dir {
                    tmp_dirs.push(d.as_path());
                }
                let _ = store.run_maintenance_gc(&gc_policy, &tmp_dirs, now_epoch_ms());
                last_gc_tick = std::time::Instant::now();
            }
        }
        if last_heartbeat.elapsed() >= Duration::from_secs(60) {
            watchdog.observe_heartbeat(&mut store, now_epoch_ms());
            last_heartbeat = std::time::Instant::now();
        }
        if let Some(interval) = watch_interval {
            if last_watch_tick.elapsed() >= interval {
                let t0 = std::time::Instant::now();
                let tick_now = now_epoch_ms();
                let tick_res = store.run_watch_tick(eager_watch_sync, tick_now, &probe);
                watchdog.observe_watch_tick_result(
                    &mut store,
                    t0.elapsed().as_millis() as u64,
                    true,
                    &tick_res,
                    tick_now,
                );
                last_watch_tick = std::time::Instant::now();
            }
        }

        let mut next_wait: Option<Duration> = None;
        if let Some(interval) = watch_interval {
            let rem = interval.saturating_sub(last_watch_tick.elapsed());
            next_wait = Some(next_wait.map_or(rem, |cur| cur.min(rem)));
        }
        if let Some(g_int) = gc_interval {
            let rem = g_int.saturating_sub(last_gc_tick.elapsed());
            next_wait = Some(next_wait.map_or(rem, |cur| cur.min(rem)));
        }

        let stream = match next_wait {
            Some(wait) => match rx.recv_timeout(wait) {
                Ok(s) => s,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            },
            None => match rx.recv() {
                Ok(s) => s,
                Err(_) => break,
            },
        };

        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let mut reader = BufReader::new(&stream);
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            continue;
        }
        let (resp, should_stop) = match serde_json::from_str::<IpcRequest>(line.trim()) {
            Ok(req) => dispatch_ipc_request(&mut store, req, &probe),
            Err(e) => (
                IpcResponse::Error {
                    code: "bad_request_json".into(),
                    message: e.to_string(),
                },
                false,
            ),
        };
        if let Ok(mut encoded) = serde_json::to_vec(&resp) {
            encoded.push(b'\n');
            let mut writer = &stream;
            let _ = writer.write_all(&encoded);
        }
        handled += 1;
        if should_stop || max_requests.map(|m| handled >= m).unwrap_or(false) {
            break;
        }
    }
    drop(rx);
    let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(200));
    let _ = accept_handle.join();
    let _ = fs::remove_file(socket_addr_file);
    Ok(())
}

#[cfg(not(unix))]
pub fn send_ipc_unix(socket_addr_file: &Path, req: &IpcRequest) -> Result<IpcResponse, StoreError> {
    use std::net::{SocketAddr, TcpStream};
    let addr_text = fs::read_to_string(socket_addr_file)?;
    let sock_addr: SocketAddr = addr_text
        .trim()
        .parse()
        .map_err(|e| StoreError::State(format!("invalid loopback IPC address: {e}")))?;
    let mut stream = TcpStream::connect_timeout(&sock_addr, Duration::from_secs(2))?;
    let _ = stream.set_nodelay(true);
    stream.set_read_timeout(Some(ipc_read_timeout(req).max(Duration::from_secs(10))))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut payload = serde_json::to_vec(req)
        .map_err(|e| StoreError::State(format!("serialize IPC request: {e}")))?;
    payload.push(b'\n');
    stream.write_all(&payload)?;
    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    let n = reader.read_line(&mut resp_line)?;
    if n == 0 {
        return Err(StoreError::State("empty IPC response".into()));
    }
    serde_json::from_str::<IpcResponse>(resp_line.trim())
        .map_err(|e| StoreError::State(format!("invalid IPC response JSON: {e}")))
}
