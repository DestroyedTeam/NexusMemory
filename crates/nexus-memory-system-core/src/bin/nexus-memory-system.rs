//! `nexus-memory-system` (`nms`) — Operator CLI for Nexus Memory System (`nexus-memory-systemd` / `nmsd` status, locks, live sync, resources, watcher, schedules, GC/doctor, Vault, service manifests, dashboard, hooks).
use nexus_memory_system_core::adapter_sdk::{
    ingest_declarative_session, install_adapter_manifest, list_installed_adapters,
    load_adapter_manifest_file, load_installed_adapter, project_declarative_session,
    remove_adapter_manifest, validate_adapter_manifest,
};
use nexus_memory_system_core::adapters::build_harness_hooks_config;
use nexus_memory_system_core::convergence::run_authoritative_convergence_pass;
use nexus_memory_system_core::coordinator::{AcquireMode, OsProcessProbe};
use nexus_memory_system_core::cross_harness_gc::{
    run_cross_harness_gc, ColdSessionAction, CrossHarnessGcPolicy,
};
use nexus_memory_system_core::file_ops::{
    execute_batch, execute_single_op, wrap_single_outcome, BatchFileRequest, BatchMode,
    BatchStatus, FileOpKind, FileOpRequest,
};
use nexus_memory_system_core::ipc::{
    default_db_path, default_nexus_home, default_socket_path, send_ipc_unix, IpcRequest,
    IpcResponse,
};
use nexus_memory_system_core::mesh_sync::{ALL_TWENTY_TWO_CLIENTS, LIVE_FIVE_HARNESSES};
use nexus_memory_system_core::onboarding::{
    execute_lossless_detach, execute_zero_downtime_onboard, list_pristine_snapshots, DetachOptions,
    OnboardOptions,
};
use nexus_memory_system_core::registry_repair::{repair_registries, RegistryRepairOptions};
use nexus_memory_system_core::runtime_guards::OsGuiProcessProbe;
use nexus_memory_system_core::scheduler::ScheduleDefinition;
use nexus_memory_system_core::service_dashboard::{
    generate_os_service_manifest, install_os_service_manifest, serve_dashboard_loopback,
    uninstall_os_service_manifest,
};
use nexus_memory_system_core::store::EventStore;
use nexus_memory_system_core::time_util::now_epoch_ms;
use nexus_memory_system_core::vault::{
    resolve_mcp_env_template, OsKeychainVault, PrivateFileVault, SecretVault,
};
use nexus_memory_system_core::vfs_server::serve_vfs_webdav_loopback;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

fn print_usage() {
    println!(
        "Usage: nexus-memory-system [--socket <nmsd.sock>] <subcommand> [options]

Subcommands:
  ping                                                      Health-check nexus-memory-systemd (nmsd) daemon
  doctor                                                    Show storage, WAL, CAS, backup, lock & RSS diagnostics
  gc [--cross-harness] [--dry-run] [--cold-days 120]        Run storage maintenance or cross-harness session/resource GC
     [--max-per-project 100] [--max-archived 50] [--archived-days 90] [--cold-action archive|delete]
     [--no-resources] [--include-external-managed] [--no-vacuum] [--home <dir>] [--db <canonical.sqlite>]
  converge                                                  Run non-append authoritative lifecycle convergence pass
  repair-registries [--apply] [--force] [--home <dir>] [--db <canonical.sqlite>]
                                                            Dry-run (default) or apply Codex & Antigravity registry repairs
  locks                                                     List all active exclusive session locks
  sessions [limit]                                          List canonical sessions (newest updated first)
  search <query> [--project-id <id>] [--limit <N>]          FTS5 full-text search (English & CJK) across sessions
  fork <session_id> [--title <title>] [--new-id <id>]       Safely fork a canonical session into an unlocked branch
  conflicts [session_id]                                    List quarantined concurrent conflicts (all or one session)
  conflict-resolve <conflict_id> <dismiss|promote_fork>     Dismiss or promote a quarantined conflict into a fork
  acquire <session_id> <harness> [pid]                      Acquire exclusive session lock (fail-fast)
  release <session_id> <actor_id>                           Release active session lock
  force-unlock <session_id>                                 Bump fencing epoch & force-reclaim lock
  bind <session_id> <harness> <native_id> <path>
  ingest <session_id> <harness> <native_id> <path>
  project <session_id> <target_harness> <native_id> <target_path> <cwd> [extra_home]
  projects                                                  List canonical registered projects
  project-add <project_id> <root_path> <title> [git_remote] Register/update canonical project
  sections                                                  List sidebar Section Groups & memberships
  section-bind <sec_id> <sec_name> <session_id> [origin]    Bind session to a Section Group
  watch-tick [--eager]                                      Run incremental auto-tail, mesh & resource sync tick
  watch-mesh <id> <home_root> <harnesses_csv> [--project-root <dir>] [--project-id <id>]
  watch-resources <id> <user|project> <base_root> <harnesses_csv> [project_id]
  bootstrap --home <dir> [--project <dir>] [--project-id <id>] [--harnesses <csv> | --all-harnesses]
  resources-scan [--home <dir>] [--project <dir>] [--project-id <id>]
  skills | mcp | rules | plugins                            List canonical resources
  approve-plugin <plugin_id> <true|false>                   Approve or disable a P2/P3 plugin
  sync-skills <target_harness> <user|project> <target_base_root> [project_id]
  sync-mcp <target_harness> <user|project> <config_path> [project_id]
  sync-rules <target_harness> <user|project> <target_base_root> [project_id]
  skill-remove <name> <user|project> [project_id]           Remove Skill from registry & all synced harnesses
  mcp-remove <name> <user|project> [project_id]             Remove MCP server from registry & all synced configs
  rule-remove <rule_key> <user|project> [project_id]        Remove Rule from registry & synced rule files
  rollback <target_path>                                    Atomically restore latest pristine backup of target file
  install-hooks <harness> <config_path> <nms_hook_bin>    Backup & surgically install nms-hook into config JSON
  uninstall-hooks <config_path>                             Backup & surgically remove hooks block from config JSON
  schedule <list|register|approve|claim|project|runs|dispatch> ...
  workspace-check <session_id> <cwd>                        Verify session workspace root guard against incoming cwd
  schema-check <harness> <sqlite_path>                      Run Pre-Flight Schema Guard on an external Harness SQLite DB
  deferred-list | deferred-flush                            Inspect or flush deferred desktop-GUI SQLite projections
  vfs-serve [--port <N>] [--token <tok>] [--db <path>]      Start zero-driver Mode A 127.0.0.1 WebDAV VFS server
  file-op --workspace <dir> --op <create|update|upsert|delete|rename|mkdir> --path <p> [...]
                                                            Single concurrent CAS file op (zero global lock)
  file-batch --workspace <dir> [--mode <atomic|best_effort>] [--spec <file>|--stdin] [--dry-run] [--session-id <id>]
                                                            Transactional multi-file create/update/upsert/delete/rename/mkdir batch
  vault [--os-keychain] [--vault <path>] <set|get|delete|list> [key] [val]
  mcp-exec <server_name> [--db <path>] [--vault <path>] [--os-keychain] [--scope <user|project>] [--project-id <id>]
  service-manifest <macos|linux|windows> <nmsd_bin>       Emit native background service manifest
  service-install <macos|linux|windows> <nmsd_bin> [--target-dir <dir>]
  service-uninstall <macos|linux|windows> [--target-dir <dir>]
  dashboard [--port <N>] [--token <tok>] [--db <path>]      Start interactive 127.0.0.1 Control Center & FTS5 UI
  feedback <status|config|report|resolve> [options]         Inspect anomalies, toggle auto-feedback, or file redacted GitHub Issue
  onboard --home <dir> [--project <dir>] [--project-id <id>] [--harnesses <csv>] [--install-hooks --hook-bin <path>] [--install-service --nmsd-bin <path>] [--nms-home <dir>] [--db <path>] [--dry-run]
  snapshots [--nms-home <dir>]                            List 0600 pristine onboarding config snapshots
  detach [--nms-home <dir>] [--db <path>] [--snapshot-id <id>] [--restore-configs] [--keep-hooks] [--keep-watch-roots]
  adapter <validate|install|list|remove|ingest|project> ... Open Nexus Adapter SDK (nexus.adapter/v1) commands
  hook-config <harness> <nms_hook_bin>                    Emit JSON hooks block for settings.json / hooks.json
  shutdown                                                  Stop running nexus-memory-systemd (nmsd) cleanly"
    );
}

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args[0] == "--help" || args[0] == "-h" {
        print_usage();
        return ExitCode::SUCCESS;
    }
    if args[0] == "--version" || args[0] == "-V" {
        println!("nexus-memory-system {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    let mut socket_path = default_socket_path();
    if args.len() >= 2 && args[0] == "--socket" {
        socket_path = PathBuf::from(&args[1]);
        args.drain(0..2);
    }
    if args.is_empty() {
        print_usage();
        return ExitCode::from(64);
    }

    let cmd = args[0].as_str();
    if cmd == "onboard" {
        let mut home_root: Option<PathBuf> = None;
        let mut project_root: Option<PathBuf> = None;
        let mut project_id = "default".to_string();
        let mut nexus_home = default_nexus_home();
        let mut db_path_override: Option<PathBuf> = None;
        let mut harnesses: Option<Vec<String>> = None;
        let mut install_hooks = false;
        let mut hook_bin: Option<PathBuf> = None;
        let mut install_service = false;
        let mut nexusd_bin: Option<PathBuf> = None;
        let mut service_platform: Option<String> = None;
        let mut service_target_dir: Option<PathBuf> = None;
        let mut dry_run = false;
        let mut recent_hours: Option<u64> = None;
        let mut all_history = false;
        let mut idx = 1;
        while idx < args.len() {
            match args[idx].as_str() {
                "--home" if idx + 1 < args.len() => {
                    home_root = Some(PathBuf::from(&args[idx + 1]));
                    idx += 2;
                }
                "--project" if idx + 1 < args.len() => {
                    project_root = Some(PathBuf::from(&args[idx + 1]));
                    idx += 2;
                }
                "--project-id" if idx + 1 < args.len() => {
                    project_id = args[idx + 1].clone();
                    idx += 2;
                }
                "--nms-home" | "--nexus-home" if idx + 1 < args.len() => {
                    nexus_home = PathBuf::from(&args[idx + 1]);
                    idx += 2;
                }
                "--db" if idx + 1 < args.len() => {
                    db_path_override = Some(PathBuf::from(&args[idx + 1]));
                    idx += 2;
                }
                "--harnesses" if idx + 1 < args.len() => {
                    harnesses = Some(
                        args[idx + 1]
                            .split(',')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string)
                            .collect(),
                    );
                    idx += 2;
                }
                "--install-hooks" => {
                    install_hooks = true;
                    idx += 1;
                }
                "--hook-bin" if idx + 1 < args.len() => {
                    hook_bin = Some(PathBuf::from(&args[idx + 1]));
                    idx += 2;
                }
                "--install-service" => {
                    install_service = true;
                    idx += 1;
                }
                "--nmsd-bin" | "--nexusd-bin" if idx + 1 < args.len() => {
                    nexusd_bin = Some(PathBuf::from(&args[idx + 1]));
                    idx += 2;
                }
                "--service-platform" if idx + 1 < args.len() => {
                    service_platform = Some(args[idx + 1].clone());
                    idx += 2;
                }
                "--service-dir" if idx + 1 < args.len() => {
                    service_target_dir = Some(PathBuf::from(&args[idx + 1]));
                    idx += 2;
                }
                "--dry-run" => {
                    dry_run = true;
                    idx += 1;
                }
                "--recent-hours" if idx + 1 < args.len() => {
                    recent_hours = args[idx + 1].parse::<u64>().ok();
                    idx += 2;
                }
                "--all-history" => {
                    all_history = true;
                    idx += 1;
                }
                other => {
                    eprintln!("unknown onboard option: {other}");
                    return ExitCode::from(64);
                }
            }
        }
        let Some(home_dir) = home_root.or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        else {
            eprintln!("usage: nexus-memory-system onboard --home <dir> [options]");
            return ExitCode::from(64);
        };
        let db_path = db_path_override.unwrap_or_else(|| nexus_home.join("canonical.sqlite"));
        let mut store = match EventStore::open(&db_path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("onboard open store error: {e}");
                return ExitCode::from(1);
            }
        };
        let opts = OnboardOptions {
            home_root: home_dir,
            project_root,
            project_id,
            nexus_home: nexus_home.clone(),
            harnesses,
            install_hooks,
            nexus_hook_bin: hook_bin,
            socket_path: Some(socket_path.clone()),
            install_service,
            service_platform,
            nexusd_bin,
            service_target_dir,
            dry_run,
            recent_hours,
            all_history,
        };
        match execute_zero_downtime_onboard(&mut store, &opts, now_epoch_ms(), &OsGuiProcessProbe) {
            Ok(rep) => {
                println!("{}", serde_json::to_string_pretty(&rep).unwrap());
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("onboard error: {e}");
                return ExitCode::from(1);
            }
        }
    }
    if cmd == "snapshots" {
        let mut nexus_home = default_nexus_home();
        if args.len() >= 3 && args[1] == "--nexus-home" {
            nexus_home = PathBuf::from(&args[2]);
        }
        match list_pristine_snapshots(&nexus_home.join("snapshots")) {
            Ok(list) => {
                println!("{}", serde_json::to_string_pretty(&list).unwrap());
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("snapshots error: {e}");
                return ExitCode::from(1);
            }
        }
    }
    if cmd == "detach" {
        let mut nexus_home = default_nexus_home();
        let mut db_path_override: Option<PathBuf> = None;
        let mut snapshot_id: Option<String> = None;
        let mut restore_snapshot_configs = false;
        let mut unregister_watch_roots = true;
        let mut remove_service_manifests = true;
        let mut uninstall_hooks = true;
        let mut idx = 1;
        while idx < args.len() {
            match args[idx].as_str() {
                "--nms-home" | "--nexus-home" if idx + 1 < args.len() => {
                    nexus_home = PathBuf::from(&args[idx + 1]);
                    idx += 2;
                }
                "--db" if idx + 1 < args.len() => {
                    db_path_override = Some(PathBuf::from(&args[idx + 1]));
                    idx += 2;
                }
                "--snapshot-id" if idx + 1 < args.len() => {
                    snapshot_id = Some(args[idx + 1].clone());
                    idx += 2;
                }
                "--restore-configs" => {
                    restore_snapshot_configs = true;
                    idx += 1;
                }
                "--keep-watch-roots" => {
                    unregister_watch_roots = false;
                    idx += 1;
                }
                "--keep-service" => {
                    remove_service_manifests = false;
                    idx += 1;
                }
                "--keep-hooks" => {
                    uninstall_hooks = false;
                    idx += 1;
                }
                other => {
                    eprintln!("unknown detach option: {other}");
                    return ExitCode::from(64);
                }
            }
        }
        let db_path = db_path_override.unwrap_or_else(|| nexus_home.join("canonical.sqlite"));
        let mut store_opt = if db_path.is_file() {
            EventStore::open(&db_path).ok()
        } else {
            None
        };
        let opts = DetachOptions {
            nexus_home,
            snapshot_id,
            restore_snapshot_configs,
            unregister_watch_roots,
            remove_service_manifests,
            uninstall_hooks,
        };
        match execute_lossless_detach(store_opt.as_mut(), &opts, now_epoch_ms()) {
            Ok(rep) => {
                println!("{}", serde_json::to_string_pretty(&rep).unwrap());
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("detach error: {e}");
                return ExitCode::from(1);
            }
        }
    }
    if cmd == "adapter" {
        if args.len() < 2 {
            eprintln!("usage: nexus-memory-system adapter <validate|install|list|remove|ingest|project> ...");
            return ExitCode::from(64);
        }
        let mut adapters_dir = default_nexus_home().join("adapters");
        let mut db_path = default_db_path();
        let mut pos = Vec::new();
        let mut idx = 1;
        while idx < args.len() {
            match args[idx].as_str() {
                "--adapters-dir" if idx + 1 < args.len() => {
                    adapters_dir = PathBuf::from(&args[idx + 1]);
                    idx += 2;
                }
                "--db" if idx + 1 < args.len() => {
                    db_path = PathBuf::from(&args[idx + 1]);
                    idx += 2;
                }
                _ => {
                    pos.push(args[idx].clone());
                    idx += 1;
                }
            }
        }
        if pos.is_empty() {
            eprintln!("usage: nexus-memory-system adapter <validate|install|list|remove|ingest|project> ...");
            return ExitCode::from(64);
        }
        match pos[0].as_str() {
            "validate" => {
                if pos.len() < 2 {
                    eprintln!("usage: nexus-memory-system adapter validate <manifest.json>");
                    return ExitCode::from(64);
                }
                match load_adapter_manifest_file(Path::new(&pos[1])) {
                    Ok(m) => {
                        let rep = validate_adapter_manifest(&m);
                        println!("{}", serde_json::to_string_pretty(&rep).unwrap());
                        return if rep.valid {
                            ExitCode::SUCCESS
                        } else {
                            ExitCode::from(1)
                        };
                    }
                    Err(e) => {
                        eprintln!("adapter validate error: {e}");
                        return ExitCode::from(1);
                    }
                }
            }
            "install" => {
                if pos.len() < 2 {
                    eprintln!(
                        "usage: nexus adapter install <manifest.json> [--adapters-dir <dir>]"
                    );
                    return ExitCode::from(64);
                }
                let manifest = match load_adapter_manifest_file(Path::new(&pos[1])) {
                    Ok(m) => m,
                    Err(e) => {
                        eprintln!("adapter install parse error: {e}");
                        return ExitCode::from(1);
                    }
                };
                match install_adapter_manifest(&adapters_dir, &manifest) {
                    Ok(dst) => {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "installed": true,
                                "adapter_id": manifest.adapter_id,
                                "installed_path": dst.to_string_lossy()
                            }))
                            .unwrap()
                        );
                        return ExitCode::SUCCESS;
                    }
                    Err(e) => {
                        eprintln!("adapter install error: {e}");
                        return ExitCode::from(1);
                    }
                }
            }
            "list" => match list_installed_adapters(&adapters_dir) {
                Ok(list) => {
                    println!("{}", serde_json::to_string_pretty(&list).unwrap());
                    return ExitCode::SUCCESS;
                }
                Err(e) => {
                    eprintln!("adapter list error: {e}");
                    return ExitCode::from(1);
                }
            },
            "remove" => {
                if pos.len() < 2 {
                    eprintln!("usage: nexus-memory-system adapter remove <adapter_id> [--adapters-dir <dir>]");
                    return ExitCode::from(64);
                }
                match remove_adapter_manifest(&adapters_dir, &pos[1]) {
                    Ok(removed) => {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "adapter_id": pos[1],
                                "removed": removed
                            }))
                            .unwrap()
                        );
                        return ExitCode::SUCCESS;
                    }
                    Err(e) => {
                        eprintln!("adapter remove error: {e}");
                        return ExitCode::from(1);
                    }
                }
            }
            "ingest" => {
                if pos.len() < 5 {
                    eprintln!("usage: nexus-memory-system adapter ingest <adapter_id> <session_id> <native_id> <path> [--adapters-dir <dir>] [--db <path>]");
                    return ExitCode::from(64);
                }
                let manifest = match load_installed_adapter(&adapters_dir, &pos[1]) {
                    Ok(m) => m,
                    Err(e) => {
                        eprintln!("adapter load error: {e}");
                        return ExitCode::from(1);
                    }
                };
                let mut store = match EventStore::open(&db_path) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("adapter open db error: {e}");
                        return ExitCode::from(1);
                    }
                };
                match ingest_declarative_session(
                    &mut store,
                    &manifest,
                    &pos[2],
                    &pos[3],
                    Path::new(&pos[4]),
                    None,
                    now_epoch_ms(),
                    &OsProcessProbe,
                ) {
                    Ok(rep) => {
                        println!("{}", serde_json::to_string_pretty(&rep).unwrap());
                        return ExitCode::SUCCESS;
                    }
                    Err(e) => {
                        eprintln!("adapter ingest error: {e}");
                        return ExitCode::from(1);
                    }
                }
            }
            "project" => {
                if pos.len() < 6 {
                    eprintln!("usage: nexus-memory-system adapter project <adapter_id> <session_id> <native_id> <target_path> <cwd> [--adapters-dir <dir>] [--db <path>]");
                    return ExitCode::from(64);
                }
                let manifest = match load_installed_adapter(&adapters_dir, &pos[1]) {
                    Ok(m) => m,
                    Err(e) => {
                        eprintln!("adapter load error: {e}");
                        return ExitCode::from(1);
                    }
                };
                let mut store = match EventStore::open(&db_path) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("adapter open db error: {e}");
                        return ExitCode::from(1);
                    }
                };
                match project_declarative_session(
                    &mut store,
                    &manifest,
                    &pos[2],
                    &pos[3],
                    Path::new(&pos[4]),
                    &pos[5],
                    now_epoch_ms(),
                ) {
                    Ok(rep) => {
                        println!("{}", serde_json::to_string_pretty(&rep).unwrap());
                        return ExitCode::SUCCESS;
                    }
                    Err(e) => {
                        eprintln!("adapter project error: {e}");
                        return ExitCode::from(1);
                    }
                }
            }
            other => {
                eprintln!("unknown adapter subcommand: {other}");
                return ExitCode::from(64);
            }
        }
    }
    if cmd == "hook-config" {
        if args.len() < 3 {
            eprintln!("usage: nexus-memory-system hook-config <harness> <nms_hook_bin>");
            return ExitCode::from(64);
        }
        let cfg = build_harness_hooks_config(&args[1], Path::new(&args[2]), &socket_path);
        println!("{}", serde_json::to_string_pretty(&cfg).unwrap());
        return ExitCode::SUCCESS;
    }
    if cmd == "service-manifest" {
        if args.len() < 3 {
            eprintln!(
                "usage: nexus-memory-system service-manifest <macos|linux|windows> <nmsd_bin>"
            );
            return ExitCode::from(64);
        }
        match generate_os_service_manifest(
            &args[1],
            Path::new(&args[2]),
            &default_db_path(),
            &socket_path,
            500,
        ) {
            Ok(m) => {
                println!("{}", serde_json::to_string_pretty(&m).unwrap());
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("service-manifest error: {e}");
                return ExitCode::from(1);
            }
        }
    }
    if cmd == "service-install" {
        if args.len() < 3 {
            eprintln!("usage: nexus-memory-system service-install <macos|linux|windows> <nmsd_bin> [--target-dir <dir>]");
            return ExitCode::from(64);
        }
        let mut target_dir: Option<PathBuf> = None;
        let mut idx = 3;
        while idx < args.len() {
            if args[idx] == "--target-dir" {
                target_dir = args.get(idx + 1).map(PathBuf::from);
                idx += 2;
            } else {
                idx += 1;
            }
        }
        match install_os_service_manifest(
            &args[1],
            Path::new(&args[2]),
            &default_db_path(),
            &socket_path,
            500,
            target_dir.as_deref(),
        ) {
            Ok(v) => {
                println!("{}", serde_json::to_string_pretty(&v).unwrap());
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("service-install error: {e}");
                return ExitCode::from(1);
            }
        }
    }
    if cmd == "service-uninstall" {
        if args.len() < 2 {
            eprintln!("usage: nexus-memory-system service-uninstall <macos|linux|windows> [--target-dir <dir>]");
            return ExitCode::from(64);
        }
        let mut target_dir: Option<PathBuf> = None;
        let mut idx = 2;
        while idx < args.len() {
            if args[idx] == "--target-dir" {
                target_dir = args.get(idx + 1).map(PathBuf::from);
                idx += 2;
            } else {
                idx += 1;
            }
        }
        match uninstall_os_service_manifest(&args[1], target_dir.as_deref()) {
            Ok(v) => {
                println!("{}", serde_json::to_string_pretty(&v).unwrap());
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("service-uninstall error: {e}");
                return ExitCode::from(1);
            }
        }
    }
    if cmd == "vault" {
        let mut use_os = false;
        let mut vault_file = default_nexus_home().join("vault.json");
        let mut rest: Vec<String> = Vec::new();
        let mut idx = 1;
        while idx < args.len() {
            match args[idx].as_str() {
                "--os-keychain" => {
                    use_os = true;
                    idx += 1;
                }
                "--vault" => {
                    if let Some(p) = args.get(idx + 1) {
                        vault_file = PathBuf::from(p);
                    }
                    idx += 2;
                }
                _ => {
                    rest.push(args[idx].clone());
                    idx += 1;
                }
            }
        }
        let Some(sub) = rest.first().map(String::as_str) else {
            eprintln!("usage: nexus-memory-system vault [--os-keychain] [--vault <path>] <set|get|delete|list> [key] [val]");
            return ExitCode::from(64);
        };
        let os_vault = OsKeychainVault::new(Some(default_nexus_home().join("vault.keys.json")));
        let file_vault = PrivateFileVault::new(vault_file);
        let vault: &dyn SecretVault = if use_os { &os_vault } else { &file_vault };
        let res = match sub {
            "set" => {
                if rest.len() < 3 {
                    eprintln!("usage: nexus-memory-system vault set <key> <value>");
                    return ExitCode::from(64);
                }
                vault
                    .set_secret(&rest[1], &rest[2])
                    .map(|_| serde_json::json!({"ok": true, "key": rest[1]}))
            }
            "get" => {
                if rest.len() < 2 {
                    eprintln!("usage: nexus-memory-system vault get <key>");
                    return ExitCode::from(64);
                }
                vault
                    .get_secret(&rest[1])
                    .map(|v| serde_json::json!({"key": rest[1], "present": v.is_some()}))
            }
            "delete" => {
                if rest.len() < 2 {
                    eprintln!("usage: nexus-memory-system vault delete <key>");
                    return ExitCode::from(64);
                }
                vault
                    .delete_secret(&rest[1])
                    .map(|deleted| serde_json::json!({"key": rest[1], "deleted": deleted}))
            }
            "list" => vault
                .list_secret_keys()
                .map(|keys| serde_json::json!({"keys": keys})),
            other => {
                eprintln!("unknown vault action: {other}");
                return ExitCode::from(64);
            }
        };
        match res {
            Ok(v) => {
                println!("{}", serde_json::to_string_pretty(&v).unwrap());
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("vault error: {e}");
                return ExitCode::from(1);
            }
        }
    }
    if cmd == "dashboard" {
        let mut port = 7337u16;
        let mut token = format!("nxm-{}", std::process::id());
        let mut db = default_db_path();
        let mut idx = 1;
        while idx < args.len() {
            match args[idx].as_str() {
                "--port" => {
                    if let Some(p) = args.get(idx + 1).and_then(|s| s.parse::<u16>().ok()) {
                        port = p;
                    }
                    idx += 2;
                }
                "--token" => {
                    if let Some(t) = args.get(idx + 1) {
                        token = t.clone();
                    }
                    idx += 2;
                }
                "--db" => {
                    if let Some(d) = args.get(idx + 1) {
                        db = PathBuf::from(d);
                    }
                    idx += 2;
                }
                _ => idx += 1,
            }
        }
        eprintln!(
            "Nexus Memory System Control Center listening on http://127.0.0.1:{port}/?token={token}"
        );
        if let Err(e) = serve_dashboard_loopback(&db, port, &token, None) {
            eprintln!("dashboard error: {e}");
            return ExitCode::from(1);
        }
        return ExitCode::SUCCESS;
    }

    if cmd == "file-op" {
        let mut workspace: Option<PathBuf> = None;
        let mut op_str: Option<String> = None;
        let mut path: Option<String> = None;
        let mut destination: Option<String> = None;
        let mut content: Option<String> = None;
        let mut content_file: Option<PathBuf> = None;
        let mut content_base64: Option<String> = None;
        let mut read_stdin = false;
        let mut old_text: Option<String> = None;
        let mut new_text: Option<String> = None;
        let mut replace_all = false;
        let mut expected_sha256: Option<String> = None;
        let mut expected_dest_sha256: Option<String> = None;
        let mut overwrite = false;
        let mut create_parents = true;
        let mut ignore_missing = false;
        let mut dry_run = false;
        let mut session_id: Option<String> = None;
        let mut via_daemon = false;

        let mut idx = 1;
        while idx < args.len() {
            match args[idx].as_str() {
                "--workspace" | "--cwd" if idx + 1 < args.len() => {
                    workspace = Some(PathBuf::from(&args[idx + 1]));
                    idx += 2;
                }
                "--op" if idx + 1 < args.len() => {
                    op_str = Some(args[idx + 1].clone());
                    idx += 2;
                }
                "--path" if idx + 1 < args.len() => {
                    path = Some(args[idx + 1].clone());
                    idx += 2;
                }
                "--dest" | "--destination" if idx + 1 < args.len() => {
                    destination = Some(args[idx + 1].clone());
                    idx += 2;
                }
                "--content" if idx + 1 < args.len() => {
                    content = Some(args[idx + 1].clone());
                    idx += 2;
                }
                "--content-file" if idx + 1 < args.len() => {
                    content_file = Some(PathBuf::from(&args[idx + 1]));
                    idx += 2;
                }
                "--content-base64" if idx + 1 < args.len() => {
                    content_base64 = Some(args[idx + 1].clone());
                    idx += 2;
                }
                "--stdin" => {
                    read_stdin = true;
                    idx += 1;
                }
                "--old-text" if idx + 1 < args.len() => {
                    old_text = Some(args[idx + 1].clone());
                    idx += 2;
                }
                "--new-text" if idx + 1 < args.len() => {
                    new_text = Some(args[idx + 1].clone());
                    idx += 2;
                }
                "--replace-all" => {
                    replace_all = true;
                    idx += 1;
                }
                "--expected-sha256" if idx + 1 < args.len() => {
                    expected_sha256 = Some(args[idx + 1].clone());
                    idx += 2;
                }
                "--expected-dest-sha256" if idx + 1 < args.len() => {
                    expected_dest_sha256 = Some(args[idx + 1].clone());
                    idx += 2;
                }
                "--overwrite" => {
                    overwrite = true;
                    idx += 1;
                }
                "--no-create-parents" => {
                    create_parents = false;
                    idx += 1;
                }
                "--ignore-missing" => {
                    ignore_missing = true;
                    idx += 1;
                }
                "--dry-run" => {
                    dry_run = true;
                    idx += 1;
                }
                "--session-id" if idx + 1 < args.len() => {
                    session_id = Some(args[idx + 1].clone());
                    idx += 2;
                }
                "--via-daemon" => {
                    via_daemon = true;
                    idx += 1;
                }
                other => {
                    eprintln!("file-op: unknown or incomplete flag: {other}");
                    return ExitCode::from(64);
                }
            }
        }

        let ws = workspace
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let Some(op_raw) = op_str else {
            eprintln!("usage: nexus-memory-system file-op --workspace <dir> --op <create|update|upsert|delete|rename|mkdir> --path <p> [...]");
            return ExitCode::from(64);
        };
        let op = match op_raw.to_ascii_lowercase().as_str() {
            "create" => FileOpKind::Create,
            "update" => FileOpKind::Update,
            "upsert" => FileOpKind::Upsert,
            "delete" | "remove" => FileOpKind::Delete,
            "rename" | "move" => FileOpKind::Rename,
            "mkdir" => FileOpKind::Mkdir,
            other => {
                eprintln!("file-op: unsupported --op '{other}' (expected create|update|upsert|delete|rename|mkdir)");
                return ExitCode::from(64);
            }
        };
        let Some(path) = path else {
            eprintln!("file-op: --path is required");
            return ExitCode::from(64);
        };
        if let Some(cf) = content_file {
            match std::fs::read_to_string(&cf) {
                Ok(s) => content = Some(s),
                Err(e) => {
                    eprintln!(
                        "file-op: failed reading --content-file {}: {e}",
                        cf.display()
                    );
                    return ExitCode::from(1);
                }
            }
        } else if read_stdin {
            use std::io::Read;
            let mut buf = String::new();
            if let Err(e) = std::io::stdin().read_to_string(&mut buf) {
                eprintln!("file-op: failed reading stdin: {e}");
                return ExitCode::from(1);
            }
            content = Some(buf);
        }

        let op_req = FileOpRequest {
            op,
            path,
            destination,
            content,
            content_base64,
            old_text,
            new_text,
            replace_all,
            expected_sha256,
            expected_dest_sha256,
            overwrite,
            create_parents,
            ignore_missing,
        };

        let report = if via_daemon {
            match send_ipc_unix(
                &socket_path,
                &IpcRequest::FileOp {
                    workspace_root: ws.to_string_lossy().to_string(),
                    operation: op_req,
                    dry_run,
                    session_id,
                },
            ) {
                Ok(IpcResponse::FileOpResult { report }) => report,
                Ok(other) => {
                    println!("{}", serde_json::to_string_pretty(&other).unwrap());
                    return ExitCode::from(1);
                }
                Err(e) => {
                    eprintln!("nexus-memory-system file-op IPC error: {e}");
                    return ExitCode::from(1);
                }
            }
        } else {
            let outcome = execute_single_op(&ws, &op_req, dry_run);
            let rep = wrap_single_outcome(&ws, dry_run, outcome);
            let sid = session_id
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_default();
            let _ = send_ipc_unix(
                &socket_path,
                &IpcRequest::RecordFileOpsAudit {
                    session_id: sid,
                    actor_id: format!("cli:file_op:pid:{}", std::process::id()),
                    report: rep.clone(),
                },
            );
            rep
        };

        println!("{}", serde_json::to_string_pretty(&report).unwrap());
        return match report.status {
            BatchStatus::Committed | BatchStatus::DryRun => ExitCode::SUCCESS,
            BatchStatus::PartialFailure => ExitCode::from(2),
            BatchStatus::Failed | BatchStatus::Aborted | BatchStatus::RolledBack => {
                ExitCode::from(1)
            }
        };
    }

    if cmd == "file-batch" {
        let mut workspace: Option<PathBuf> = None;
        let mut mode_override: Option<BatchMode> = None;
        let mut spec_file: Option<PathBuf> = None;
        let mut read_stdin = false;
        let mut dry_run_flag = false;
        let mut session_id: Option<String> = None;
        let mut via_daemon = false;

        let mut idx = 1;
        while idx < args.len() {
            match args[idx].as_str() {
                "--workspace" | "--cwd" if idx + 1 < args.len() => {
                    workspace = Some(PathBuf::from(&args[idx + 1]));
                    idx += 2;
                }
                "--mode" if idx + 1 < args.len() => {
                    mode_override = match args[idx + 1].to_ascii_lowercase().as_str() {
                        "atomic" => Some(BatchMode::Atomic),
                        "best_effort" | "best-effort" => Some(BatchMode::BestEffort),
                        other => {
                            eprintln!("file-batch: unsupported --mode '{other}' (expected atomic|best_effort)");
                            return ExitCode::from(64);
                        }
                    };
                    idx += 2;
                }
                "--spec" | "--file" if idx + 1 < args.len() => {
                    spec_file = Some(PathBuf::from(&args[idx + 1]));
                    idx += 2;
                }
                "--stdin" => {
                    read_stdin = true;
                    idx += 1;
                }
                "--dry-run" => {
                    dry_run_flag = true;
                    idx += 1;
                }
                "--session-id" if idx + 1 < args.len() => {
                    session_id = Some(args[idx + 1].clone());
                    idx += 2;
                }
                "--via-daemon" => {
                    via_daemon = true;
                    idx += 1;
                }
                other => {
                    eprintln!("file-batch: unknown or incomplete flag: {other}");
                    return ExitCode::from(64);
                }
            }
        }

        let ws = workspace
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let raw_json = if let Some(sf) = spec_file {
            match std::fs::read_to_string(&sf) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("file-batch: failed reading --spec {}: {e}", sf.display());
                    return ExitCode::from(1);
                }
            }
        } else if read_stdin {
            use std::io::Read;
            let mut buf = String::new();
            if let Err(e) = std::io::stdin().read_to_string(&mut buf) {
                eprintln!("file-batch: failed reading stdin: {e}");
                return ExitCode::from(1);
            }
            buf
        } else {
            eprintln!("usage: nexus-memory-system file-batch --workspace <dir> [--mode <atomic|best_effort>] <--spec <json> | --stdin> [--dry-run] [--session-id <id>]");
            return ExitCode::from(64);
        };

        let mut batch_req: BatchFileRequest = if let Ok(req) =
            serde_json::from_str::<BatchFileRequest>(&raw_json)
        {
            req
        } else if let Ok(ops) = serde_json::from_str::<Vec<FileOpRequest>>(&raw_json) {
            BatchFileRequest {
                mode: BatchMode::Atomic,
                dry_run: false,
                ops,
            }
        } else {
            eprintln!("file-batch: invalid JSON spec (expected {{\"mode\", \"ops\": [...]}} or an array of FileOpRequest)");
            return ExitCode::from(64);
        };
        if let Some(m) = mode_override {
            batch_req.mode = m;
        }
        if dry_run_flag {
            batch_req.dry_run = true;
        }

        let report = if via_daemon {
            match send_ipc_unix(
                &socket_path,
                &IpcRequest::FileBatch {
                    workspace_root: ws.to_string_lossy().to_string(),
                    mode: batch_req.mode,
                    ops: batch_req.ops,
                    dry_run: batch_req.dry_run,
                    session_id,
                },
            ) {
                Ok(IpcResponse::FileBatchResult { report }) => report,
                Ok(other) => {
                    println!("{}", serde_json::to_string_pretty(&other).unwrap());
                    return ExitCode::from(1);
                }
                Err(e) => {
                    eprintln!("nexus-memory-system file-batch IPC error: {e}");
                    return ExitCode::from(1);
                }
            }
        } else {
            let rep = execute_batch(&ws, &batch_req);
            let sid = session_id
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_default();
            let _ = send_ipc_unix(
                &socket_path,
                &IpcRequest::RecordFileOpsAudit {
                    session_id: sid,
                    actor_id: format!("cli:file_batch:pid:{}", std::process::id()),
                    report: rep.clone(),
                },
            );
            rep
        };

        println!("{}", serde_json::to_string_pretty(&report).unwrap());
        return match report.status {
            BatchStatus::Committed | BatchStatus::DryRun => ExitCode::SUCCESS,
            BatchStatus::PartialFailure => ExitCode::from(2),
            BatchStatus::Failed | BatchStatus::Aborted | BatchStatus::RolledBack => {
                ExitCode::from(1)
            }
        };
    }

    if cmd == "vfs-serve" {
        let mut port = 7338u16;
        let mut token = String::new();
        let mut db = default_db_path();
        let mut idx = 1;
        while idx < args.len() {
            match args[idx].as_str() {
                "--port" => {
                    if let Some(p) = args.get(idx + 1).and_then(|s| s.parse::<u16>().ok()) {
                        port = p;
                    }
                    idx += 2;
                }
                "--token" => {
                    if let Some(t) = args.get(idx + 1) {
                        token = t.clone();
                    }
                    idx += 2;
                }
                "--db" => {
                    if let Some(d) = args.get(idx + 1) {
                        db = PathBuf::from(d);
                    }
                    idx += 2;
                }
                _ => idx += 1,
            }
        }
        eprintln!("Nexus Memory System Mode A WebDAV VFS listening on http://127.0.0.1:{port}/");
        if let Err(e) = serve_vfs_webdav_loopback(&db, port, &token, None) {
            eprintln!("vfs-serve error: {e}");
            return ExitCode::from(1);
        }
        return ExitCode::SUCCESS;
    }

    if cmd == "mcp-exec" {
        if args.len() < 2 {
            eprintln!("usage: nexus-memory-system mcp-exec <server_name> [--db <path>] [--vault <path>] [--os-keychain] [--scope <user|project>] [--project-id <id>]");
            return ExitCode::from(64);
        }
        let server_name = args[1].clone();
        let mut db = default_db_path();
        let mut vault_file = default_nexus_home().join("vault.json");
        let mut use_os = false;
        let mut scope: Option<String> = None;
        let mut project_id: Option<String> = None;
        let mut idx = 2;
        while idx < args.len() {
            match args[idx].as_str() {
                "--db" => {
                    if let Some(d) = args.get(idx + 1) {
                        db = PathBuf::from(d);
                    }
                    idx += 2;
                }
                "--vault" => {
                    if let Some(v) = args.get(idx + 1) {
                        vault_file = PathBuf::from(v);
                    }
                    idx += 2;
                }
                "--os-keychain" => {
                    use_os = true;
                    idx += 1;
                }
                "--scope" => {
                    scope = args.get(idx + 1).cloned();
                    idx += 2;
                }
                "--project-id" => {
                    project_id = args.get(idx + 1).cloned();
                    idx += 2;
                }
                _ => idx += 1,
            }
        }
        let store = match EventStore::open(&db) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("mcp-exec failed to open db {}: {e}", db.display());
                return ExitCode::from(1);
            }
        };
        let servers = match store.list_mcp_servers(scope.as_deref(), project_id.as_deref()) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("mcp-exec failed to read mcp_registry: {e}");
                return ExitCode::from(1);
            }
        };
        let Some(entry) = servers.into_iter().find(|s| s.server_name == server_name) else {
            eprintln!("mcp-exec: MCP server '{server_name}' not found in registry");
            return ExitCode::from(1);
        };
        let Some(program) = entry.command else {
            eprintln!(
                "mcp-exec: MCP server '{server_name}' has no stdio command (transport={})",
                entry.transport
            );
            return ExitCode::from(1);
        };
        let os_vault = OsKeychainVault::new(Some(default_nexus_home().join("vault.keys.json")));
        let file_vault = PrivateFileVault::new(vault_file);
        let vault: &dyn SecretVault = if use_os { &os_vault } else { &file_vault };
        let resolved = match resolve_mcp_env_template(&entry.env_template, vault) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("mcp-exec vault resolution error: {e}");
                return ExitCode::from(1);
            }
        };
        if !resolved.missing_placeholders.is_empty() {
            eprintln!(
                "[Nexus Memory System] warning: unresolved MCP secret placeholders: {:?}",
                resolved.missing_placeholders
            );
        }
        let mut child_cmd = Command::new(&program);
        child_cmd.args(&entry.args);
        for (k, v) in resolved.env {
            child_cmd.env(k, v);
        }
        match child_cmd.status() {
            Ok(st) if st.success() => return ExitCode::SUCCESS,
            Ok(st) => return ExitCode::from(st.code().unwrap_or(1) as u8),
            Err(e) => {
                eprintln!("mcp-exec spawn '{program}' failed: {e}");
                return ExitCode::from(1);
            }
        }
    }
    if cmd == "bootstrap" {
        let mut home_root: Option<String> = None;
        let mut project_root: Option<String> = None;
        let mut project_id: Option<String> = None;
        let mut harnesses: Vec<String> = LIVE_FIVE_HARNESSES
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let mut idx = 1;
        while idx < args.len() {
            match args[idx].as_str() {
                "--home" => {
                    home_root = args.get(idx + 1).cloned();
                    idx += 2;
                }
                "--project" => {
                    project_root = args.get(idx + 1).cloned();
                    idx += 2;
                }
                "--project-id" => {
                    project_id = args.get(idx + 1).cloned();
                    idx += 2;
                }
                "--all-harnesses" => {
                    harnesses = ALL_TWENTY_TWO_CLIENTS
                        .iter()
                        .map(|s| (*s).to_string())
                        .collect();
                    idx += 1;
                }
                "--harnesses" => {
                    if let Some(csv) = args.get(idx + 1) {
                        harnesses = csv
                            .split(',')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string)
                            .collect();
                    }
                    idx += 2;
                }
                _ => idx += 1,
            }
        }
        let Some(home) = home_root else {
            eprintln!("usage: nexus-memory-system bootstrap --home <dir> [--project <dir>] [--project-id <id>] [--harnesses <csv>]");
            return ExitCode::from(64);
        };
        let mut out = serde_json::Map::new();
        let mesh_r = send_ipc_unix(
            &socket_path,
            &IpcRequest::RegisterSessionMesh {
                mesh_id: "default-mesh".into(),
                home_root: home.clone(),
                project_root: project_root.clone(),
                project_id: project_id.clone(),
                harnesses: harnesses.clone(),
                auto_project_siblings: true,
            },
        );
        let user_rw_r = send_ipc_unix(
            &socket_path,
            &IpcRequest::RegisterResourceWatch {
                watch_id: "default-user-resources".into(),
                scope: "user".into(),
                project_id: None,
                base_root: home,
                canonical_skills_root: None,
                harnesses: harnesses.clone(),
                auto_sync_skills: true,
                auto_sync_mcp: true,
                auto_sync_rules: true,
            },
        );
        if let Some(proj) = project_root {
            let pid = project_id.clone().unwrap_or_else(|| {
                Path::new(&proj)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("project")
                    .to_string()
            });
            let _ = send_ipc_unix(
                &socket_path,
                &IpcRequest::RegisterResourceWatch {
                    watch_id: format!("project-{pid}"),
                    scope: "project".into(),
                    project_id: Some(pid),
                    base_root: proj,
                    canonical_skills_root: None,
                    harnesses,
                    auto_sync_skills: true,
                    auto_sync_mcp: true,
                    auto_sync_rules: true,
                },
            );
        }
        let tick_r = send_ipc_unix(&socket_path, &IpcRequest::WatchTick { eager_sync: true });
        match (mesh_r, user_rw_r, tick_r) {
            (Ok(m), Ok(u), Ok(t)) => {
                out.insert("mesh".into(), serde_json::to_value(m).unwrap());
                out.insert("user_resources".into(), serde_json::to_value(u).unwrap());
                out.insert("initial_tick".into(), serde_json::to_value(t).unwrap());
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::Value::Object(out)).unwrap()
                );
                return ExitCode::SUCCESS;
            }
            (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
                eprintln!("bootstrap IPC error: {e}");
                return ExitCode::from(1);
            }
        }
    }

    if cmd == "gc" && args.len() > 1 {
        let mut cross_harness = false;
        let mut policy = CrossHarnessGcPolicy::default();
        let mut home_override: Option<PathBuf> = None;
        let mut db_override: Option<PathBuf> = None;
        let mut i = 1;
        while i < args.len() {
            match args[i].as_str() {
                "--cross-harness" | "--all-harnesses" => {
                    cross_harness = true;
                    i += 1;
                }
                "--dry-run" => {
                    cross_harness = true;
                    policy.dry_run = true;
                    i += 1;
                }
                "--cold-days" if i + 1 < args.len() => {
                    cross_harness = true;
                    if let Ok(v) = args[i + 1].parse::<u64>() {
                        policy.session_cold_max_age_days = v;
                    }
                    i += 2;
                }
                "--max-per-project" if i + 1 < args.len() => {
                    cross_harness = true;
                    if let Ok(v) = args[i + 1].parse::<usize>() {
                        policy.max_sessions_per_project = v;
                    }
                    i += 2;
                }
                "--max-archived" if i + 1 < args.len() => {
                    cross_harness = true;
                    if let Ok(v) = args[i + 1].parse::<usize>() {
                        policy.max_archived_sessions_per_harness = v;
                    }
                    i += 2;
                }
                "--archived-days" if i + 1 < args.len() => {
                    cross_harness = true;
                    if let Ok(v) = args[i + 1].parse::<u64>() {
                        policy.archived_max_age_days = v;
                    }
                    i += 2;
                }
                "--cold-action" if i + 1 < args.len() => {
                    cross_harness = true;
                    policy.cold_session_action = match args[i + 1].as_str() {
                        "delete" | "purge" => ColdSessionAction::Delete,
                        _ => ColdSessionAction::Archive,
                    };
                    i += 2;
                }
                "--no-resources" => {
                    cross_harness = true;
                    policy.gc_resources = false;
                    i += 1;
                }
                "--no-t3-leaks" => {
                    cross_harness = true;
                    policy.clean_t3_ephemeral_leaks = false;
                    i += 1;
                }
                "--include-external-managed" => {
                    cross_harness = true;
                    policy.respect_external_resource_manager = false;
                    i += 1;
                }
                "--no-vacuum" => {
                    cross_harness = true;
                    policy.vacuum_sqlite_stores = false;
                    i += 1;
                }
                "--home" if i + 1 < args.len() => {
                    cross_harness = true;
                    home_override = Some(PathBuf::from(&args[i + 1]));
                    i += 2;
                }
                "--db" if i + 1 < args.len() => {
                    cross_harness = true;
                    db_override = Some(PathBuf::from(&args[i + 1]));
                    i += 2;
                }
                other => {
                    eprintln!("unknown gc option: {other}");
                    return ExitCode::from(64);
                }
            }
        }
        if cross_harness {
            let ipc_req = IpcRequest::RunCrossHarnessGc {
                policy: policy.clone(),
                home_root: home_override
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned()),
            };
            // If `--db` wasn't forced, prefer live `nexusd` IPC so single-arbiter serialization holds;
            // fall back cleanly to local canonical store when `nexusd` isn't running (or `--db` set)!
            if db_override.is_none() {
                if let Ok(resp) = send_ipc_unix(&socket_path, &ipc_req) {
                    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                    return if matches!(resp, IpcResponse::Error { .. }) {
                        ExitCode::from(1)
                    } else {
                        ExitCode::SUCCESS
                    };
                }
            }
            let db_path = db_override.unwrap_or_else(default_db_path);
            let home_root = home_override.unwrap_or_else(|| {
                std::env::var_os("HOME")
                    .or_else(|| std::env::var_os("USERPROFILE"))
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("."))
            });
            match EventStore::open(&db_path).and_then(|mut store| {
                run_cross_harness_gc(&mut store, &home_root, &policy, now_epoch_ms())
            }) {
                Ok(report) => {
                    println!("{}", serde_json::to_string_pretty(&report).unwrap());
                    return ExitCode::SUCCESS;
                }
                Err(e) => {
                    eprintln!("cross-harness gc error: {e}");
                    return ExitCode::from(1);
                }
            }
        }
    }

    if cmd == "feedback" {
        let sub = args.get(1).map(String::as_str).unwrap_or("status");
        let db_path = default_db_path();
        match sub {
            "status" => {
                if let Ok(resp) = send_ipc_unix(&socket_path, &IpcRequest::FeedbackStatus) {
                    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                    return if matches!(resp, IpcResponse::Error { .. }) {
                        ExitCode::from(1)
                    } else {
                        ExitCode::SUCCESS
                    };
                }
                match EventStore::open(&db_path) {
                    Ok(store) => {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&store.watchdog_status()).unwrap()
                        );
                        return ExitCode::SUCCESS;
                    }
                    Err(e) => {
                        eprintln!("feedback status error: {e}");
                        return ExitCode::from(1);
                    }
                }
            }
            "config" => {
                let mut store = match EventStore::open(&db_path) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("feedback config error: {e}");
                        return ExitCode::from(1);
                    }
                };
                let mut cfg = store.load_watchdog_config();
                let mut i = 2usize;
                while i < args.len() {
                    match args[i].as_str() {
                        "--enable" => {
                            cfg.auto_report_enabled = true;
                            i += 1;
                        }
                        "--disable" => {
                            cfg.auto_report_enabled = false;
                            i += 1;
                        }
                        "--repo" if i + 1 < args.len() => {
                            cfg.repo = args[i + 1].clone();
                            i += 2;
                        }
                        "--cooldown-secs" if i + 1 < args.len() => {
                            if let Ok(v) = args[i + 1].parse::<u64>() {
                                cfg.cooldown_secs = v;
                            }
                            i += 2;
                        }
                        "--deferred-stuck-hours" if i + 1 < args.len() => {
                            if let Ok(v) = args[i + 1].parse::<u64>() {
                                cfg.deferred_stuck_hours = v;
                            }
                            i += 2;
                        }
                        _ => i += 1,
                    }
                }
                if let Ok(resp) = send_ipc_unix(
                    &socket_path,
                    &IpcRequest::FeedbackSetConfig {
                        config: cfg.clone(),
                    },
                ) {
                    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                    return if matches!(resp, IpcResponse::Error { .. }) {
                        ExitCode::from(1)
                    } else {
                        ExitCode::SUCCESS
                    };
                }
                match store.save_watchdog_config(&cfg) {
                    Ok(saved) => {
                        println!("{}", serde_json::to_string_pretty(&saved).unwrap());
                        return ExitCode::SUCCESS;
                    }
                    Err(e) => {
                        eprintln!("feedback config error: {e}");
                        return ExitCode::from(1);
                    }
                }
            }
            "report" => {
                let mut fp: Option<String> = None;
                let mut note: Option<String> = None;
                let mut dry_run = true;
                let mut i = 2usize;
                while i < args.len() {
                    match args[i].as_str() {
                        "--fingerprint" if i + 1 < args.len() => {
                            fp = Some(args[i + 1].clone());
                            i += 2;
                        }
                        "--note" if i + 1 < args.len() => {
                            note = Some(args[i + 1].clone());
                            i += 2;
                        }
                        "--submit" => {
                            dry_run = false;
                            i += 1;
                        }
                        "--dry-run" => {
                            dry_run = true;
                            i += 1;
                        }
                        _ => i += 1,
                    }
                }
                if let Ok(resp) = send_ipc_unix(
                    &socket_path,
                    &IpcRequest::FeedbackReport {
                        fingerprint: fp.clone(),
                        user_note: note.clone(),
                        dry_run,
                    },
                ) {
                    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                    return if matches!(resp, IpcResponse::Error { .. }) {
                        ExitCode::from(1)
                    } else {
                        ExitCode::SUCCESS
                    };
                }
                match EventStore::open(&db_path).and_then(|mut s| {
                    s.render_or_submit_feedback_report(
                        fp.as_deref(),
                        note.as_deref(),
                        dry_run,
                        now_epoch_ms(),
                    )
                }) {
                    Ok(out) => {
                        println!("{}", serde_json::to_string_pretty(&out).unwrap());
                        return ExitCode::SUCCESS;
                    }
                    Err(e) => {
                        eprintln!("feedback report error: {e}");
                        return ExitCode::from(1);
                    }
                }
            }
            "resolve" => {
                let Some(fp) = args.get(2).cloned() else {
                    eprintln!("usage: nexus-memory-system feedback resolve <fingerprint>");
                    return ExitCode::from(64);
                };
                if let Ok(resp) = send_ipc_unix(
                    &socket_path,
                    &IpcRequest::FeedbackResolve {
                        fingerprint: fp.clone(),
                    },
                ) {
                    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                    return ExitCode::SUCCESS;
                }
                match EventStore::open(&db_path)
                    .and_then(|mut s| s.resolve_watchdog_incident(&fp, now_epoch_ms()))
                {
                    Ok(resolved) => {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(
                                &serde_json::json!({ "fingerprint": fp, "resolved": resolved })
                            )
                            .unwrap()
                        );
                        return ExitCode::SUCCESS;
                    }
                    Err(e) => {
                        eprintln!("feedback resolve error: {e}");
                        return ExitCode::from(1);
                    }
                }
            }
            _ => {
                eprintln!(
                    "usage: nexus-memory-system feedback <status|config|report|resolve> [options]"
                );
                return ExitCode::from(64);
            }
        }
    }

    if cmd == "repair-registries" {
        let mut opts = RegistryRepairOptions::default();
        let mut home_root = std::env::var("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("."));
        let mut db_path_override: Option<PathBuf> = None;
        let mut idx = 1;
        while idx < args.len() {
            match args[idx].as_str() {
                "--apply" => {
                    opts.apply = true;
                    idx += 1;
                }
                "--dry-run" => {
                    opts.apply = false;
                    idx += 1;
                }
                "--force" => {
                    opts.force = true;
                    idx += 1;
                }
                "--home" if idx + 1 < args.len() => {
                    home_root = PathBuf::from(&args[idx + 1]);
                    idx += 2;
                }
                "--db" if idx + 1 < args.len() => {
                    db_path_override = Some(PathBuf::from(&args[idx + 1]));
                    idx += 2;
                }
                other => {
                    eprintln!("unknown repair-registries flag: {other}");
                    return ExitCode::from(64);
                }
            }
        }
        let db_path = db_path_override.unwrap_or_else(default_db_path);
        let store_opt = if db_path.is_file() {
            EventStore::open(&db_path).ok()
        } else {
            None
        };
        match repair_registries(&home_root, store_opt.as_ref(), &opts, now_epoch_ms()) {
            Ok(report) => {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("repair-registries error: {e}");
                return ExitCode::from(1);
            }
        }
    }

    if cmd == "converge" {
        if let Ok(resp) = send_ipc_unix(&socket_path, &IpcRequest::RunConvergence) {
            println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            return if matches!(resp, IpcResponse::Error { .. }) {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            };
        }
        let db_path = default_db_path();
        match EventStore::open(&db_path)
            .and_then(|mut store| run_authoritative_convergence_pass(&mut store, now_epoch_ms()))
        {
            Ok(report) => {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("converge error: {e}");
                return ExitCode::from(1);
            }
        }
    }

    let req = match cmd {
        "ping" => IpcRequest::Ping,
        "doctor" => IpcRequest::Doctor,
        "gc" => IpcRequest::RunMaintenanceGc {
            extra_tmp_dirs: Vec::new(),
        },
        "locks" => IpcRequest::ListLocks,
        "projects" => IpcRequest::ListProjects,
        "project-add" => {
            if args.len() < 4 {
                eprintln!("usage: nexus-memory-system project-add <project_id> <root_path> <title> [git_remote]");
                return ExitCode::from(64);
            }
            IpcRequest::UpsertProject {
                project_id: args[1].clone(),
                canonical_root_path: args[2].clone(),
                title: args[3].clone(),
                git_remote: args.get(4).cloned(),
            }
        }
        "sections" => IpcRequest::ListSections,
        "section-bind" => {
            if args.len() < 4 {
                eprintln!("usage: nexus-memory-system section-bind <sec_id> <sec_name> <session_id> [origin]");
                return ExitCode::from(64);
            }
            IpcRequest::UpsertSection {
                section_id: args[1].clone(),
                section_name: args[2].clone(),
                session_id: args[3].clone(),
                source_origin: args.get(4).cloned().unwrap_or_else(|| "cli".into()),
            }
        }
        "skills" => IpcRequest::ListSkills {
            scope: None,
            project_id: None,
        },
        "mcp" => IpcRequest::ListMcp {
            scope: None,
            project_id: None,
        },
        "rules" => IpcRequest::ListRules {
            scope: None,
            project_id: None,
        },
        "plugins" => IpcRequest::ListPlugins,
        "approve-plugin" => {
            if args.len() < 3 {
                eprintln!("usage: nexus-memory-system approve-plugin <plugin_id> <true|false>");
                return ExitCode::from(64);
            }
            let enabled = matches!(args[2].as_str(), "true" | "1" | "yes");
            IpcRequest::ApprovePlugin {
                plugin_id: args[1].clone(),
                enabled,
            }
        }
        "rollback" => {
            if args.len() < 2 {
                eprintln!("usage: nexus-memory-system rollback <target_path>");
                return ExitCode::from(64);
            }
            IpcRequest::RollbackTarget {
                target_path: args[1].clone(),
            }
        }
        "install-hooks" => {
            if args.len() < 4 {
                eprintln!("usage: nexus-memory-system install-hooks <harness> <config_path> <nms_hook_bin>");
                return ExitCode::from(64);
            }
            IpcRequest::InstallHooks {
                target_harness: args[1].clone(),
                config_path: args[2].clone(),
                nexus_hook_bin: args[3].clone(),
                socket_path: socket_path.to_string_lossy().into_owned(),
            }
        }
        "uninstall-hooks" => {
            if args.len() < 2 {
                eprintln!("usage: nexus-memory-system uninstall-hooks <config_path>");
                return ExitCode::from(64);
            }
            IpcRequest::UninstallHooks {
                config_path: args[1].clone(),
            }
        }
        "skill-remove" => {
            if args.len() < 3 {
                eprintln!(
                    "usage: nexus-memory-system skill-remove <name> <user|project> [project_id]"
                );
                return ExitCode::from(64);
            }
            IpcRequest::RemoveSkill {
                skill_name: args[1].clone(),
                scope: args[2].clone(),
                project_id: args.get(3).cloned(),
            }
        }
        "mcp-remove" => {
            if args.len() < 3 {
                eprintln!(
                    "usage: nexus-memory-system mcp-remove <name> <user|project> [project_id]"
                );
                return ExitCode::from(64);
            }
            IpcRequest::RemoveMcp {
                server_name: args[1].clone(),
                scope: args[2].clone(),
                project_id: args.get(3).cloned(),
            }
        }
        "rule-remove" => {
            if args.len() < 3 {
                eprintln!(
                    "usage: nexus-memory-system rule-remove <rule_key> <user|project> [project_id]"
                );
                return ExitCode::from(64);
            }
            IpcRequest::RemoveRule {
                rule_key: args[1].clone(),
                scope: args[2].clone(),
                project_id: args.get(3).cloned(),
            }
        }
        "sync-rules" => {
            if args.len() < 4 {
                eprintln!(
                    "usage: nexus sync-rules <target_harness> <user|project> <target_base_root> [project_id]"
                );
                return ExitCode::from(64);
            }
            IpcRequest::SyncRules {
                target_harness: args[1].clone(),
                scope: args[2].clone(),
                target_base_root: args[3].clone(),
                project_id: args.get(4).cloned(),
            }
        }
        "watch-mesh" => {
            if args.len() < 4 {
                eprintln!("usage: nexus-memory-system watch-mesh <id> <home_root> <harnesses_csv> [--project-root <dir>] [--project-id <id>]");
                return ExitCode::from(64);
            }
            let harnesses: Vec<String> = args[3]
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .collect();
            let mut project_root = None;
            let mut project_id = None;
            let mut idx = 4;
            while idx < args.len() {
                match args[idx].as_str() {
                    "--project-root" => {
                        project_root = args.get(idx + 1).cloned();
                        idx += 2;
                    }
                    "--project-id" => {
                        project_id = args.get(idx + 1).cloned();
                        idx += 2;
                    }
                    _ => idx += 1,
                }
            }
            IpcRequest::RegisterSessionMesh {
                mesh_id: args[1].clone(),
                home_root: args[2].clone(),
                project_root,
                project_id,
                harnesses,
                auto_project_siblings: true,
            }
        }
        "schedule" => {
            let Some(sub) = args.get(1).map(String::as_str) else {
                eprintln!("usage: nexus-memory-system schedule <list|register|approve|claim|project|runs> ...");
                return ExitCode::from(64);
            };
            match sub {
                "list" => IpcRequest::ListSchedules,
                "runs" => IpcRequest::ListScheduleRuns {
                    schedule_id: args.get(2).cloned(),
                },
                "register" => {
                    if args.len() < 7 {
                        eprintln!("usage: nexus-memory-system schedule register <id> <name> <interval|once|cron> <expr> <executor_harness> [prompt] [--cwd <dir>] [--session <id>] [--mode <fresh_session|bound_session>] [--timezone <tz>] [--on-conflict <queue_fifo|skip|fail_fast>]");
                        return ExitCode::from(64);
                    }
                    let mut prompt_template = String::from("Scheduled check");
                    let mut workspace_cwd: Option<String> = None;
                    let mut bound_session_id: Option<String> = None;
                    let mut session_mode = String::from("fresh_session");
                    let mut timezone = String::from("UTC");
                    let mut on_lock_conflict = String::from("queue_fifo");
                    let mut idx = 7;
                    let mut got_positional_prompt = false;
                    while idx < args.len() {
                        match args[idx].as_str() {
                            "--cwd" => {
                                workspace_cwd = args.get(idx + 1).cloned();
                                idx += 2;
                            }
                            "--session" => {
                                bound_session_id = args.get(idx + 1).cloned();
                                if session_mode == "fresh_session" && bound_session_id.is_some() {
                                    session_mode = "bound_session".into();
                                }
                                idx += 2;
                            }
                            "--mode" => {
                                if let Some(m) = args.get(idx + 1) {
                                    session_mode = m.clone();
                                }
                                idx += 2;
                            }
                            "--timezone" => {
                                if let Some(tz) = args.get(idx + 1) {
                                    timezone = tz.clone();
                                }
                                idx += 2;
                            }
                            "--on-conflict" => {
                                if let Some(c) = args.get(idx + 1) {
                                    on_lock_conflict = c.clone();
                                }
                                idx += 2;
                            }
                            "--prompt" => {
                                if let Some(p) = args.get(idx + 1) {
                                    prompt_template = p.clone();
                                    got_positional_prompt = true;
                                }
                                idx += 2;
                            }
                            other if !other.starts_with("--") && !got_positional_prompt => {
                                prompt_template = other.to_string();
                                got_positional_prompt = true;
                                idx += 1;
                            }
                            _ => idx += 1,
                        }
                    }
                    IpcRequest::RegisterSchedule {
                        definition: ScheduleDefinition {
                            schedule_id: args[2].clone(),
                            name: args[3].clone(),
                            trigger_kind: args[4].clone(),
                            trigger_expr: args[5].clone(),
                            timezone,
                            session_mode,
                            bound_session_id,
                            workspace_cwd,
                            prompt_template,
                            on_lock_conflict,
                            ownership_mode: "nexus_central".into(),
                            active_executor_harness: args[6].clone(),
                            enabled: false,
                            approved_at_ms: None,
                            updated_at_ms: now_epoch_ms(),
                        },
                    }
                }
                "approve" => {
                    if args.len() < 5 {
                        eprintln!(
                            "usage: nexus schedule approve <id> <executor_harness> <true|false>"
                        );
                        return ExitCode::from(64);
                    }
                    IpcRequest::ApproveSchedule {
                        schedule_id: args[2].clone(),
                        active_executor_harness: args[3].clone(),
                        enabled: matches!(args[4].as_str(), "true" | "1" | "yes"),
                    }
                }
                "claim" => {
                    if args.len() < 5 {
                        eprintln!("usage: nexus-memory-system schedule claim <id> <slot_utc> <caller_harness>");
                        return ExitCode::from(64);
                    }
                    IpcRequest::ClaimScheduleSlot {
                        schedule_id: args[2].clone(),
                        scheduled_slot_utc: args[3].clone(),
                        caller_executor_harness: args[4].clone(),
                    }
                }
                "project" => {
                    if args.len() < 4 {
                        eprintln!(
                            "usage: nexus-memory-system schedule project <id> <target_harness>"
                        );
                        return ExitCode::from(64);
                    }
                    IpcRequest::ProjectSchedule {
                        schedule_id: args[2].clone(),
                        target_harness: args[3].clone(),
                    }
                }
                "dispatch" => {
                    let mut runner_bin: Option<String> = None;
                    let mut timeout_ms: Option<u64> = None;
                    let mut idx = 2;
                    while idx < args.len() {
                        match args[idx].as_str() {
                            "--runner" => {
                                runner_bin = args.get(idx + 1).cloned();
                                idx += 2;
                            }
                            "--timeout-ms" => {
                                timeout_ms = args.get(idx + 1).and_then(|s| s.parse::<u64>().ok());
                                idx += 2;
                            }
                            _ => idx += 1,
                        }
                    }
                    IpcRequest::DispatchSchedules {
                        runner_bin,
                        timeout_ms,
                    }
                }
                other => {
                    eprintln!("unknown schedule action: {other}");
                    return ExitCode::from(64);
                }
            }
        }
        "workspace-check" => {
            if args.len() < 3 {
                eprintln!("usage: nexus-memory-system workspace-check <session_id> <cwd>");
                return ExitCode::from(64);
            }
            IpcRequest::CheckWorkspaceGuard {
                session_id: args[1].clone(),
                cwd: args[2].clone(),
            }
        }
        "schema-check" => {
            if args.len() < 3 {
                eprintln!("usage: nexus-memory-system schema-check <harness> <sqlite_path>");
                return ExitCode::from(64);
            }
            IpcRequest::CheckExternalSchema {
                harness_id: args[1].clone(),
                db_path: args[2].clone(),
            }
        }
        "deferred-list" => IpcRequest::ListDeferredProjections,
        "deferred-flush" => IpcRequest::FlushDeferredProjections,
        "shutdown" => IpcRequest::Shutdown,
        "sessions" => IpcRequest::ListSessions {
            limit: args.get(1).and_then(|s| s.parse::<usize>().ok()),
        },
        "search" => {
            if args.len() < 2 {
                eprintln!(
                    "usage: nexus-memory-system search <query> [--project-id <id>] [--limit <N>]"
                );
                return ExitCode::from(64);
            }
            let mut query_parts: Vec<String> = Vec::new();
            let mut project_id: Option<String> = None;
            let mut limit: Option<usize> = None;
            let mut idx = 1;
            while idx < args.len() {
                match args[idx].as_str() {
                    "--project-id" => {
                        project_id = args.get(idx + 1).cloned();
                        idx += 2;
                    }
                    "--limit" => {
                        limit = args.get(idx + 1).and_then(|s| s.parse::<usize>().ok());
                        idx += 2;
                    }
                    _ => {
                        query_parts.push(args[idx].clone());
                        idx += 1;
                    }
                }
            }
            IpcRequest::SearchSessions {
                query: query_parts.join(" "),
                project_id,
                limit,
            }
        }
        "fork" => {
            if args.len() < 2 {
                eprintln!("usage: nexus-memory-system fork <session_id> [--title <title>] [--new-id <id>]");
                return ExitCode::from(64);
            }
            let source_session_id = args[1].clone();
            let mut title: Option<String> = None;
            let mut new_session_id: Option<String> = None;
            let mut idx = 2;
            while idx < args.len() {
                match args[idx].as_str() {
                    "--title" => {
                        title = args.get(idx + 1).cloned();
                        idx += 2;
                    }
                    "--new-id" => {
                        new_session_id = args.get(idx + 1).cloned();
                        idx += 2;
                    }
                    _ => idx += 1,
                }
            }
            IpcRequest::ForkSession {
                source_session_id,
                new_session_id,
                title,
            }
        }
        "conflicts" => {
            if args.len() < 2 {
                IpcRequest::ListAllConflicts
            } else {
                IpcRequest::ListConflicts {
                    session_id: args[1].clone(),
                }
            }
        }
        "conflict-resolve" => {
            if args.len() < 3 {
                eprintln!("usage: nexus-memory-system conflict-resolve <conflict_id> <dismiss|promote_fork>");
                return ExitCode::from(64);
            }
            IpcRequest::ResolveConflict {
                conflict_id: args[1].clone(),
                action: args[2].clone(),
            }
        }
        "watch-tick" => IpcRequest::WatchTick {
            eager_sync: args.iter().any(|a| a == "--eager"),
        },
        "watch-resources" => {
            if args.len() < 5 {
                eprintln!(
                    "usage: nexus watch-resources <id> <user|project> <base_root> <harnesses_csv> [project_id]"
                );
                return ExitCode::from(64);
            }
            let harnesses: Vec<String> = args[4]
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .collect();
            IpcRequest::RegisterResourceWatch {
                watch_id: args[1].clone(),
                scope: args[2].clone(),
                project_id: args.get(5).cloned(),
                base_root: args[3].clone(),
                canonical_skills_root: None,
                harnesses,
                auto_sync_skills: true,
                auto_sync_mcp: true,
                auto_sync_rules: true,
            }
        }
        "resources-scan" => {
            let mut home_root = None;
            let mut project_root = None;
            let mut project_id = None;
            let mut idx = 1;
            while idx < args.len() {
                match args[idx].as_str() {
                    "--home" => {
                        home_root = args.get(idx + 1).cloned();
                        idx += 2;
                    }
                    "--project" => {
                        project_root = args.get(idx + 1).cloned();
                        idx += 2;
                    }
                    "--project-id" => {
                        project_id = args.get(idx + 1).cloned();
                        idx += 2;
                    }
                    _ => idx += 1,
                }
            }
            IpcRequest::ScanResources {
                home_root,
                project_root,
                canonical_skills_root: None,
                project_id,
            }
        }
        "sync-skills" => {
            if args.len() < 4 {
                eprintln!(
                    "usage: nexus sync-skills <target_harness> <user|project> <target_base_root> [project_id]"
                );
                return ExitCode::from(64);
            }
            IpcRequest::SyncSkills {
                target_harness: args[1].clone(),
                scope: args[2].clone(),
                target_base_root: args[3].clone(),
                project_id: args.get(4).cloned(),
            }
        }
        "sync-mcp" => {
            if args.len() < 4 {
                eprintln!(
                    "usage: nexus sync-mcp <target_harness> <user|project> <config_path> [project_id]"
                );
                return ExitCode::from(64);
            }
            IpcRequest::SyncMcp {
                target_harness: args[1].clone(),
                scope: args[2].clone(),
                config_path: args[3].clone(),
                project_id: args.get(4).cloned(),
            }
        }
        "acquire" => {
            if args.len() < 3 {
                eprintln!("usage: nexus-memory-system acquire <session_id> <harness> [pid]");
                return ExitCode::from(64);
            }
            let pid = args.get(3).and_then(|s| s.parse::<u32>().ok());
            let actor_id = match pid {
                Some(p) => format!("harness:{}:pid:{p}", args[2]),
                None => format!("cli:{}", args[2]),
            };
            IpcRequest::AcquireLock {
                session_id: args[1].clone(),
                actor_id,
                harness_id: args[2].clone(),
                owner_pid: pid,
                proc_start_tag: None,
                mode: AcquireMode::InteractiveFailFast,
                lease_ttl_ms: None,
            }
        }
        "release" => {
            if args.len() < 3 {
                eprintln!("usage: nexus-memory-system release <session_id> <actor_id>");
                return ExitCode::from(64);
            }
            IpcRequest::ReleaseLock {
                session_id: args[1].clone(),
                lease_id: None,
                actor_id: Some(args[2].clone()),
                owner_pid: None,
            }
        }
        "force-unlock" => {
            if args.len() < 2 {
                eprintln!("usage: nexus-memory-system force-unlock <session_id>");
                return ExitCode::from(64);
            }
            IpcRequest::ForceUnlock {
                session_id: args[1].clone(),
            }
        }
        "bind" => {
            if args.len() < 5 {
                eprintln!(
                    "usage: nexus-memory-system bind <session_id> <harness> <native_id> <path>"
                );
                return ExitCode::from(64);
            }
            IpcRequest::BindHarnessSession {
                session_id: args[1].clone(),
                harness_id: args[2].clone(),
                native_session_id: args[3].clone(),
                native_locator: args[4].clone(),
            }
        }
        "ingest" => {
            if args.len() < 5 {
                eprintln!(
                    "usage: nexus-memory-system ingest <session_id> <harness> <native_id> <path>"
                );
                return ExitCode::from(64);
            }
            IpcRequest::IngestJsonl {
                session_id: args[1].clone(),
                harness_id: args[2].clone(),
                native_session_id: args[3].clone(),
                path: args[4].clone(),
                lease_id: None,
            }
        }
        "project" => {
            if args.len() < 6 {
                eprintln!(
                    "usage: nexus project <session_id> <target_harness> <native_id> <target_path> <cwd> [extra_home]"
                );
                return ExitCode::from(64);
            }
            IpcRequest::ProjectSession {
                session_id: args[1].clone(),
                target_harness: args[2].clone(),
                native_session_id: args[3].clone(),
                target_path: args[4].clone(),
                codex_home: args.get(6).cloned(),
                cwd: args[5].clone(),
            }
        }
        other => {
            eprintln!("unknown subcommand: {other}");
            return ExitCode::from(64);
        }
    };

    match send_ipc_unix(&socket_path, &req) {
        Ok(resp) => {
            println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("nexus-memory-system IPC error: {err}");
            ExitCode::from(1)
        }
    }
}
