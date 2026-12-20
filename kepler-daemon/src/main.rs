#[cfg(all(feature = "jemalloc", not(feature = "dhat-heap")))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// jemalloc configuration: don't retain virtual memory mappings after freeing.
/// Without this, jemalloc keeps freed mappings (madvise'd MADV_DONTNEED) for reuse,
/// which inflates VIRT in monitoring tools. With retain:false, freed extents are
/// munmap'd, reducing virtual memory at the cost of extra mmap syscalls on re-allocation.
#[cfg(all(feature = "jemalloc", not(feature = "dhat-heap")))]
#[allow(non_upper_case_globals)]
#[unsafe(export_name = "_rjem_malloc_conf")]
pub static malloc_conf: &[u8] = b"retain:false\0";

#[cfg(feature = "dhat-heap")]
#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

use kepler_daemon::config_actor::context::ConfigEvent;
use kepler_daemon::config_registry::{ConfigRegistry, SharedConfigRegistry};
use kepler_daemon::containment::ContainmentManager;
use kepler_daemon::errors::DaemonError;
use kepler_daemon::hardening::HardeningLevel;
use kepler_daemon::logs::SqliteLogReader;
use kepler_daemon::orchestrator::ServiceOrchestrator;
use kepler_daemon::persistence::ConfigPersistence;
use kepler_daemon::process::{kill_process_by_pid, parse_signal_name, validate_running_process, ProcessExitEvent};
use kepler_daemon::state::{ServiceState, ServiceStatus};
use kepler_daemon::watcher::FileChangeEvent;
use kepler_daemon::token_store::{SharedTokenStore, TokenStore};
use kepler_daemon::Daemon;
use kepler_protocol::protocol::{ProgressEvent, Request, Response, ResponseData, ServiceInfo, ServicePhase, ServiceTarget};
use kepler_protocol::server::{PeerCredentials, ProgressSender, Server};
use dashmap::DashMap;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

/// Cached ACL data for unloaded configs.
///
/// When a config is not loaded in the registry (e.g. `autostart: false` after
/// daemon restart), we cache the parsed ACL and owner UID to avoid re-reading
/// and re-parsing the config file from disk on every request.
#[derive(Clone)]
struct UnloadedAclEntry {
    owner_uid: Option<u32>,
    acl: Option<kepler_daemon::acl::ResolvedAcl>,
}

type UnloadedAclCache = Arc<DashMap<PathBuf, UnloadedAclEntry>>;

/// Resolve the GID of the "kepler" group.
#[cfg(unix)]
fn resolve_kepler_group_gid() -> anyhow::Result<u32> {
    nix::unistd::Group::from_name("kepler")?
        .map(|g| g.gid.as_raw())
        .ok_or_else(|| anyhow::anyhow!("kepler group does not exist. Create it with: groupadd kepler"))
}

/// Parse CLI arguments for the daemon.
///
/// Supports:
/// - `--hardening <none|no-root|strict>` (or `KEPLER_HARDENING` env var)
/// - `--help` / `-h`
fn parse_hardening_level() -> HardeningLevel {
    let args: Vec<String> = std::env::args().collect();

    // Check for --help / -h
    if args.iter().any(|a| a == "--help" || a == "-h") {
        eprintln!("Usage: kepler-daemon [OPTIONS]");
        eprintln!();
        eprintln!("Options:");
        eprintln!("  --hardening <level>  Set privilege hardening level (default: none)");
        eprintln!("                       Levels: none, no-root, strict");
        eprintln!("  -h, --help           Show this help message");
        eprintln!();
        eprintln!("Environment variables:");
        eprintln!("  KEPLER_HARDENING     Same as --hardening (CLI flag takes precedence)");
        std::process::exit(0);
    }

    // Check for --hardening <level>
    let mut hardening_arg = None;
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "--hardening" {
            match iter.next() {
                Some(val) => {
                    hardening_arg = Some(val.clone());
                    break;
                }
                None => {
                    eprintln!("Error: --hardening requires a value (none, no-root, strict)");
                    std::process::exit(1);
                }
            }
        }
    }

    // CLI flag takes precedence over env var
    let raw = hardening_arg.or_else(|| std::env::var("KEPLER_HARDENING").ok());

    match raw {
        Some(val) => match val.parse::<HardeningLevel>() {
            Ok(level) => level,
            Err(e) => {
                eprintln!("Error: {}", e);
                std::process::exit(1);
            }
        },
        None => HardeningLevel::default(),
    }
}

/// Unified per-config ACL gate.
///
/// Applies to all auth types:
/// - **Root** (without token): always allowed (prevents softlock)
/// - **Group**: owner bypass → ACL check
/// - **Token**: effective = token.allow ∩ ACL scopes, then check required scopes
///   - Root (uid 0) has implicit `*` ACL
///   - Owner has implicit `*` ACL
///   - Otherwise: look up ACL rules for uid/gid
///
/// Unified ACL gate for all auth types in the authorization pipeline.
///
/// - **Root**: Always bypasses — returns `Ok(())` unconditionally.
/// - **Group**: Config owner has full access. Other group members are checked
///   against the per-config ACL rules; denied if no ACL section or no matching rules.
/// - **Token**: Computes `effective = token.allow ∩ ACL(uid, gid)`, where root and
///   config owner have implicit `ACL = *`. The intersection ensures neither the token
///   scopes nor the ACL can escalate beyond the other.
///
/// Returns `Err("permission denied")` with a generic message on failure
/// (detailed information is logged server-side only to prevent information leakage).
///
/// After static rights pass, Lua authorizers (if any) are evaluated.
async fn check_config_acl(
    auth_ctx: &kepler_daemon::auth::AuthContext,
    handle: &kepler_daemon::config_actor::ConfigActorHandle,
    request: &Request,
) -> std::result::Result<(), String> {
    let effective = kepler_daemon::acl::effective_rights(auth_ctx, handle.owner_uid(), handle.acl())
        .map_err(|e| { warn!("ACL denied: {}", e); "permission denied".to_string() })?
        .ok_or_else(|| { warn!("ACL denied: no access for this caller"); "permission denied".to_string() })?;
    kepler_daemon::permissions::check_rights(&effective, request)
        .map_err(|e| format!("permission denied: {}", e))?;

    // Run Lua authorizers (if any)
    if let Some(acl) = handle.acl() {
        run_authorizers(acl, auth_ctx, request).await?;
    }
    Ok(())
}

/// Check if the caller can read a config (for global query filtering).
///
/// Root and config owners always see everything.
/// Group members need `status` right via ACL.
/// Token bearers: check token.allow ∩ ACL for `status`.
fn can_read_config_status(
    auth_ctx: &kepler_daemon::auth::AuthContext,
    handle: &kepler_daemon::config_actor::ConfigActorHandle,
) -> bool {
    match kepler_daemon::acl::effective_rights(auth_ctx, handle.owner_uid(), handle.acl()) {
        Ok(Some(rights)) => rights.contains("status"),
        _ => false,
    }
}

/// Load or retrieve cached ACL data for an unloaded config.
///
/// Populates the cache on first access by reading state.json and config.yaml
/// from the state directory.
fn get_unloaded_acl_entry(
    state_dir: &Path,
    cache: &UnloadedAclCache,
) -> std::result::Result<UnloadedAclEntry, String> {
    let key = state_dir.to_path_buf();
    if let Some(entry) = cache.get(&key) {
        return Ok(entry.clone());
    }

    let persistence = ConfigPersistence::new(state_dir.to_path_buf());
    let owner_uid = persistence.load_state()
        .ok()
        .flatten()
        .and_then(|s| s.owner_uid);

    let config_path = state_dir.join("config.yaml");
    let acl = if config_path.exists() {
        match kepler_daemon::config::KeplerConfig::load_without_sys_env(&config_path) {
            Ok(config) => {
                config.kepler
                    .and_then(|k| k.acl)
                    .map(|acl_config| -> Result<_, String> {
                        let mut acl = kepler_daemon::acl::ResolvedAcl::from_config(&acl_config)?;
                        acl.init_authorizers()?;
                        Ok(acl)
                    })
                    .transpose()?
            }
            Err(e) => {
                warn!("Failed to parse config for ACL check, treating as no ACL: {}", e);
                None
            }
        }
    } else {
        None
    };

    let entry = UnloadedAclEntry { owner_uid, acl };
    cache.insert(key, entry.clone());
    Ok(entry)
}

/// Check ACL for an unloaded config using cached state.
///
/// When a config is not in the registry (e.g. autostart: false after restart),
/// we read owner_uid from state.json and ACL from the copied config.yaml,
/// caching the result to avoid repeated disk reads.
async fn check_unloaded_config_acl(
    auth_ctx: &kepler_daemon::auth::AuthContext,
    state_dir: &Path,
    request: &Request,
    cache: &UnloadedAclCache,
) -> std::result::Result<(), String> {
    let entry = get_unloaded_acl_entry(state_dir, cache)?;
    let effective = kepler_daemon::acl::effective_rights(auth_ctx, entry.owner_uid, entry.acl.as_ref())
        .map_err(|e| { warn!("ACL denied: {}", e); "permission denied".to_string() })?
        .ok_or_else(|| { warn!("ACL denied: no access for this caller"); "permission denied".to_string() })?;
    kepler_daemon::permissions::check_rights(&effective, request)
        .map_err(|e| format!("permission denied: {}", e))?;

    // Run Lua authorizers (if any)
    if let Some(ref acl) = entry.acl {
        run_authorizers(acl, auth_ctx, request).await?;
    }
    Ok(())
}

/// Run Lua authorizers from an ACL against a request.
///
/// Root and config owners bypass authorizers entirely.
/// Resolves the caller's username from UID and supplementary groups.
async fn run_authorizers(
    acl: &kepler_daemon::acl::ResolvedAcl,
    auth_ctx: &kepler_daemon::auth::AuthContext,
    request: &Request,
) -> std::result::Result<(), String> {
    // Check if there are any authorizers to run (ACL or token)
    let has_token_authorizer = matches!(
        auth_ctx,
        kepler_daemon::auth::AuthContext::Token { ctx, .. } if ctx.authorizer.is_some()
    );
    if !acl.has_authorizers() && !has_token_authorizer {
        return Ok(());
    }

    // Root bypasses authorizers
    if matches!(auth_ctx, kepler_daemon::auth::AuthContext::Root { .. }) {
        return Ok(());
    }

    let (uid, gid, is_token, token_authorizer) = match auth_ctx {
        kepler_daemon::auth::AuthContext::Root { uid, gid } => (*uid, *gid, false, None),
        kepler_daemon::auth::AuthContext::Group { uid, gid } => (*uid, *gid, false, None),
        kepler_daemon::auth::AuthContext::Token { uid, gid, ctx } => {
            (*uid, *gid, true, ctx.authorizer.as_ref())
        }
    };

    // Build authorizer context from request
    let groups = kepler_daemon::acl::get_all_gids(uid, gid).unwrap_or_else(|_| vec![gid]);
    let username = resolve_username(uid);
    let context = match kepler_daemon::lua::acl_runtime::build_authorizer_context(
        request, uid, gid, username, groups, is_token,
    ) {
        Some(ctx) => ctx,
        None => return Ok(()), // Rights-free request — no authorizer needed
    };

    acl.check_authorizers(uid, gid, token_authorizer, context).await
        .map_err(|e| { warn!("Lua authorizer denied: {}", e); "permission denied".to_string() })
}

/// Resolve a UID to a username, returning None if not found.
fn resolve_username(uid: u32) -> Option<String> {
    #[cfg(unix)]
    {
        nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))
            .ok()
            .flatten()
            .map(|u| u.name)
    }
    #[cfg(not(unix))]
    {
        let _ = uid;
        None
    }
}

/// Check if a user has filesystem read access to a config file.
///
/// Uses file metadata (mode, owner, group) and the user's supplementary groups
/// to verify read permission. This prevents non-owner users from referencing
/// arbitrary config paths that they couldn't read directly.
#[cfg(unix)]
fn check_filesystem_read_access(path: &Path, uid: u32, gid: u32) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;

    let meta = fs::symlink_metadata(path).map_err(|e| {
        format!("Cannot access config file '{}': {}", path.display(), e)
    })?;

    let file_mode = meta.mode();
    let file_uid = meta.uid();
    let file_gid = meta.gid();

    // Owner check
    if uid == file_uid {
        if file_mode & 0o400 != 0 {
            return Ok(());
        }
        return Err(format!(
            "Permission denied: owner lacks read access to '{}'",
            path.display()
        ));
    }

    // Group check (primary + supplementary)
    let all_gids = kepler_daemon::acl::get_all_gids(uid, gid)
        .map_err(|e| format!("Failed to check filesystem access for '{}': {}", path.display(), e))?;
    if all_gids.contains(&file_gid) {
        if file_mode & 0o040 != 0 {
            return Ok(());
        }
        return Err(format!(
            "Permission denied: group lacks read access to '{}'",
            path.display()
        ));
    }

    // Other check
    if file_mode & 0o004 != 0 {
        return Ok(());
    }

    Err(format!(
        "Permission denied: no read access to config file '{}'",
        path.display()
    ))
}

/// Canonicalize a config path, returning an error if the path doesn't exist
fn canonicalize_config_path(path: PathBuf) -> std::result::Result<PathBuf, DaemonError> {
    std::fs::canonicalize(&path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            DaemonError::ConfigNotFound(path)
        } else {
            DaemonError::Internal(format!("Failed to canonicalize '{}': {}", path.display(), e))
        }
    })
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    #[cfg(feature = "dhat-heap")]
    let _profiler = dhat::Profiler::new_heap();

    // Initialize tracing
    // KEPLER_COLOR: "true"/"1" forces colors on, "false"/"0" forces off, unset = auto-detect TTY
    let use_ansi = match std::env::var("KEPLER_COLOR").as_deref() {
        Ok("true" | "1") => true,
        Ok("false" | "0") => false,
        _ => std::io::IsTerminal::is_terminal(&std::io::stderr()),
    };
    tracing_subscriber::fmt()
        .with_ansi(use_ansi)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    // Configure allocator for aggressive memory return (jemalloc decay rates)
    kepler_daemon::allocator::configure();

    #[cfg(unix)]
    match kepler_daemon::fd_limit::raise_nofile_limit() {
        Ok(Some((old, new))) => info!("Raised open file limit from {} to {}", old, new),
        Ok(None) => {}
        Err(e) => warn!("Failed to raise open file limit: {}", e),
    }

    if let Some(fd_count) = kepler_daemon::fd_count::count_open_fds() {
        info!("FD count at daemon start: {}", fd_count);
    }
    // Parse --hardening flag (before root check so --help works for anyone)
    let hardening = parse_hardening_level();
    if hardening != HardeningLevel::None {
        info!("Hardening level: {}", hardening);
    }

    info!("Starting Kepler daemon");

    // Require root (the kepler group controls CLI access)
    #[cfg(unix)]
    {
        if !nix::unistd::getuid().is_root() {
            eprintln!("Error: kepler-daemon must run as root.");
            eprintln!("The kepler group controls which users can access the CLI.");
            std::process::exit(1);
        }

        // Set umask to allow group access (kepler group model)
        nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o007));
    }

    // Ensure state directory exists with permissions 0o751 (root:kepler)
    let state_dir = match Daemon::global_state_dir() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("Error: {}", e);
            eprintln!("Hint: Set KEPLER_DAEMON_PATH=/path/to/state");
            std::process::exit(1);
        }
    };
    #[cfg(unix)]
    let kepler_gid = resolve_kepler_group_gid()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

        // Reject symlinked state directory before any operations
        if state_dir.exists() {
            let meta = std::fs::symlink_metadata(&state_dir)?;
            if meta.file_type().is_symlink() {
                eprintln!("Error: state directory '{}' is a symlink — refusing to start", state_dir.display());
                std::process::exit(1);
            }
        }

        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o751)
            .create(&state_dir)?;

        // Enforce permissions on both new and pre-existing directories
        // 0o751: root full access, kepler group read+traverse, world-traverse only
        // (allows socket access via KEPLER_TOKEN). No group write: the kepler group
        // must not be able to rename or recreate `configs/` and forge daemon state.
        let meta = std::fs::metadata(&state_dir)?;
        let current_mode = meta.permissions().mode() & 0o777;
        if current_mode != 0o751 {
            warn!(
                "State directory '{}' had permissions 0o{:o}, correcting to 0o751",
                state_dir.display(),
                current_mode
            );
            std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o751))?;
        }

        // chown state dir to root:kepler
        nix::unistd::chown(
            &state_dir,
            Some(nix::unistd::Uid::from_raw(0)),
            Some(nix::unistd::Gid::from_raw(kepler_gid)),
        )?;

        // Belt-and-suspenders: validate no world-accessible bits
        kepler_daemon::validate_directory_not_world_accessible(&state_dir)?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(&state_dir)?;
    }

    // Write PID file with group-readable permissions (0o660)
    let pid_file = Daemon::get_pid_file().unwrap_or_else(|e| {
        eprintln!("Error: {}", e);
        std::process::exit(1);
    });
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o660)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&pid_file)?;
        file.write_all(std::process::id().to_string().as_bytes())?;
    }
    #[cfg(not(unix))]
    {
        fs::write(&pid_file, std::process::id().to_string())?;
    }

    // Create config registry
    let registry: SharedConfigRegistry = Arc::new(ConfigRegistry::new());

    // Create channels for process exit events with larger buffer for burst handling
    // Using 1000 capacity to handle rapid process exits without blocking
    let (exit_tx, mut exit_rx) = mpsc::channel::<ProcessExitEvent>(1000);

    // Create channels for file change events (restart triggers)
    // Using 500 capacity to handle rapid file changes
    let (restart_tx, restart_rx) = mpsc::channel::<FileChangeEvent>(500);

    // Log notifiers for long-polling (per-config Notify)
    let log_notifiers: kepler_daemon::orchestrator::LogNotifiers = Arc::new(DashMap::new());

    // Create token-based permission store
    let token_store: SharedTokenStore = Arc::new(TokenStore::new());

    // Detect process containment strategy (cgroup v2 on Linux, killpg fallback otherwise)
    let containment = ContainmentManager::detect();

    // Create ServiceOrchestrator
    #[cfg(unix)]
    let kepler_gid_for_orchestrator = Some(kepler_gid);
    #[cfg(not(unix))]
    let kepler_gid_for_orchestrator: Option<u32> = None;
    let orchestrator = Arc::new(ServiceOrchestrator::new(
        registry.clone(),
        exit_tx.clone(),
        restart_tx.clone(),
        log_notifiers.clone(),
        hardening,
        kepler_gid_for_orchestrator,
        token_store.clone(),
        containment.clone(),
    ));

    // Clone orchestrator for handler
    let handler_orchestrator = orchestrator.clone();
    let handler_registry = registry.clone();
    let handler_log_notifiers = log_notifiers.clone();
    let handler_token_store = token_store.clone();
    let unloaded_acl_cache: UnloadedAclCache = Arc::new(DashMap::new());
    let handler_unloaded_acl_cache = unloaded_acl_cache.clone();
    #[cfg(unix)]
    let handler_kepler_gid = kepler_gid;

    // Create the async request handler
    let handler = move |request: Request, shutdown_tx: mpsc::Sender<()>, progress: ProgressSender, peer: PeerCredentials| {
        let orchestrator = handler_orchestrator.clone();
        let registry = handler_registry.clone();
        let log_notifiers = handler_log_notifiers.clone();
        let token_store = handler_token_store.clone();
        let unloaded_acl_cache = handler_unloaded_acl_cache.clone();
        async move {
            handle_request(
                request, orchestrator, registry, log_notifiers,
                shutdown_tx, progress, peer, token_store,
                handler_kepler_gid, unloaded_acl_cache,
            ).await
        }
    };

    let socket_path = Daemon::get_socket_path().unwrap_or_else(|e| {
        eprintln!("Error: {}", e);
        std::process::exit(1);
    });

    // When the socket lives outside the state directory (via KEPLER_SOCKET_PATH),
    // ensure its parent directory exists and is world-traversable so all users
    // (including those authenticating via KEPLER_TOKEN) can reach the socket.
    #[cfg(unix)]
    {
        if let Some(parent) = socket_path.parent()
            && parent != state_dir
        {
            if !parent.exists() {
                eprintln!(
                    "Error: socket parent directory '{}' does not exist (from KEPLER_SOCKET_PATH={})",
                    parent.display(),
                    socket_path.display()
                );
                std::process::exit(1);
            }
            let parent_meta = std::fs::metadata(parent)?;
            let parent_mode = {
                use std::os::unix::fs::PermissionsExt;
                parent_meta.permissions().mode() & 0o777
            };
            if parent_mode & 0o001 == 0 {
                warn!(
                    "Socket parent directory '{}' is not world-traversable (mode 0o{:o}). \
                     Non-root users may not be able to connect to the socket.",
                    parent.display(),
                    parent_mode
                );
            }
        }
    }

    let server = Server::new(socket_path.clone(), handler)?;

    if let Some(fd_count) = kepler_daemon::fd_count::count_open_fds() {
        info!("FD count before config discovery: {}", fd_count);
    }

    // Discover and restore existing configs from persisted snapshots
    // Kill orphaned processes and respawn services that were previously running
    discover_existing_configs(&registry, &orchestrator, &containment).await;

    if let Some(fd_count) = kepler_daemon::fd_count::count_open_fds() {
        info!("FD count after config discovery: {}", fd_count);
    }

    info!("Daemon listening on {:?}", socket_path);

    // Clone orchestrator for event handlers
    let exit_orchestrator = orchestrator.clone();

    // Spawn process exit handler (each exit handled concurrently)
    tokio::spawn(async move {
        while let Some(event) = exit_rx.recv().await {
            debug!(
                "Process exit event: {} in {:?}",
                event.service_name, event.config_path
            );
            let orch = exit_orchestrator.clone();
            tokio::spawn(async move {
                if let Err(e) = orch
                    .handle_exit(&event.config_path, &event.service_name, event.exit_code, event.signal)
                    .await
                {
                    error!("Failed to handle exit for {}: {}", event.service_name, e);
                }
            });
        }
    });

    // Spawn file change handler using ServiceOrchestrator
    orchestrator.clone().spawn_file_change_handler(restart_rx);

    // Set up SIGTERM handler for systemd stop/restart
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    // Run server — race against signals (SIGINT/SIGTERM)
    tokio::select! {
        result = server.run() => {
            // Server stopped via Request::Shutdown (graceful shutdown already done by handler)
            result?;
        }
        _ = tokio::signal::ctrl_c() => {
            info!("Received SIGINT, shutting down");
            // Just exit — state is already persisted with current statuses.
            // Child processes are killed by systemd cgroup or become orphans
            // that get cleaned up on next daemon start.
        }
        _ = sigterm.recv() => {
            info!("Received SIGTERM, shutting down");
            // Just exit — state is already persisted with current statuses.
            // systemd kills all processes in the cgroup.
        }
    }

    // Cleanup
    info!("Daemon shutting down");
    let _ = fs::remove_file(&pid_file);

    Ok(())
}

/// Extract config_path from a request by reference.
///
/// Returns `Some` for requests that target a specific config, `None` for
/// global or config-independent operations.
fn extract_config_path(request: &Request) -> Option<&PathBuf> {
    match request {
        Request::Start { config_path, .. }
        | Request::Run { config_path, .. }
        | Request::Stop { config_path, .. }
        | Request::Restart { config_path, .. }
        | Request::Recreate { config_path, .. }
        | Request::LogsStream { config_path, .. }
        | Request::SubscribeLogs { config_path, .. }
        | Request::Subscribe { config_path, .. }
        | Request::CheckQuiescence { config_path, .. }
        | Request::CheckReadiness { config_path, .. }
        | Request::UserRights { config_path, .. }
        | Request::MonitorMetrics { config_path, .. } => Some(config_path),
        Request::Inspect { config_path, .. } => Some(config_path),
        Request::Status { config_path } => config_path.as_ref(),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_request(
    mut request: Request,
    orchestrator: Arc<ServiceOrchestrator>,
    registry: SharedConfigRegistry,
    log_notifiers: kepler_daemon::orchestrator::LogNotifiers,
    shutdown_tx: mpsc::Sender<()>,
    progress: ProgressSender,
    peer: PeerCredentials,
    token_store: SharedTokenStore,
    kepler_gid: u32,
    unloaded_acl_cache: UnloadedAclCache,
) -> Response {
    // Auth gate: resolve authentication context
    let auth_ctx = match kepler_daemon::auth::resolve_auth(
        peer.token,
        peer.uid,
        peer.gid,
        kepler_gid,
        &token_store,
    ).await {
        Ok(ctx) => ctx,
        Err(e) => {
            warn!("Authentication failed for UID {}: {}", peer.uid, e);
            return Response::error(format!("Authentication failed: {}", e));
        }
    };

    // For token-based auth, check hardening floor (scope check is now in unified ACL gate)
    if let kepler_daemon::auth::AuthContext::Token { ref ctx, .. } = auth_ctx {
        let requested_hardening = match &request {
            Request::Start { hardening, .. } => hardening.as_deref(),
            Request::Run { hardening, .. } => hardening.as_deref(),
            Request::Recreate { hardening, .. } => hardening.as_deref(),
            _ => None,
        };
        match kepler_daemon::auth::check_hardening_floor(ctx, requested_hardening) {
            Ok(effective_level) => {
                if let Some(level) = effective_level {
                    let level_str = level.to_string();
                    match &mut request {
                        Request::Start { hardening, .. } => *hardening = Some(level_str),
                        Request::Run { hardening, .. } => *hardening = Some(level_str),
                        Request::Recreate { hardening, .. } => *hardening = Some(level_str),
                        _ => {}
                    }
                }
            }
            Err(e) => {
                warn!("Hardening floor denied for {}: {}", request.variant_name(), e);
                return Response::PermissionDenied { message: e };
            }
        }
    }

    // Filesystem permission check: non-root users must have read access
    // to the config file they're referencing. This prevents users from operating
    // on config files they couldn't read directly.
    #[cfg(unix)]
    match &auth_ctx {
        kepler_daemon::auth::AuthContext::Group { uid, gid }
        | kepler_daemon::auth::AuthContext::Token { uid, gid, .. } => {
            if let Some(raw_path) = extract_config_path(&request)
                && let Err(e) = check_filesystem_read_access(raw_path, *uid, *gid) {
                    warn!("Filesystem access denied for UID {} on '{}': {}", uid, raw_path.display(), e);
                    return Response::PermissionDenied { message: e };
                }
        }
        kepler_daemon::auth::AuthContext::Root { .. } => {
            // Root can always read — skip filesystem check
        }
    }

    // Per-config ACL gate: check before match destructures request fields.
    // Extract config_path from request by reference, look up handle, enforce ACL.
    {
        if let Some(raw_path) = extract_config_path(&request) {
            match std::fs::canonicalize(raw_path) {
                Ok(canonical) => {
                    if let Some(handle) = registry.get(&canonical) {
                        if let Err(e) = check_config_acl(&auth_ctx, &handle, &request).await {
                            warn!("ACL denied for UID {} on {}: {}", auth_ctx.uid(), request.variant_name(), e);
                            return Response::PermissionDenied { message: e };
                        }
                    } else if let Some(state_dir) = compute_state_dir(&canonical)
                        && let Err(e) = check_unloaded_config_acl(&auth_ctx, &state_dir, &request, &unloaded_acl_cache).await {
                            warn!("ACL denied for UID {} on unloaded {}: {}", auth_ctx.uid(), request.variant_name(), e);
                            return Response::PermissionDenied { message: e };
                        }
                }
                Err(e) => {
                    warn!("Failed to resolve config path '{}': {}", raw_path.display(), e);
                    return Response::error(format!("Config path not found or inaccessible: '{}'", raw_path.display()));
                }
            }
        }
    }

    match request {
        Request::Ping => Response::ok_with_message("pong".to_string()),

        Request::Shutdown => {
            // Daemon-level ops are root-only
            if !matches!(auth_ctx, kepler_daemon::auth::AuthContext::Root { .. }) {
                warn!("Non-root user (UID {}) attempted daemon shutdown", auth_ctx.uid());
                return Response::PermissionDenied {
                    message: "Permission denied: only root can shut down the daemon".to_string(),
                };
            }
            info!("Shutdown requested");

            // Signal shutdown — just exit. State is already persisted with
            // current statuses, so services will be respawned on restart.
            let _ = shutdown_tx.send(()).await;
            Response::ok_with_message("Daemon shutting down".to_string())
        }

        Request::Start {
            config_path,
            services,
            sys_env,
            no_deps,
            override_envs,
            hardening,
            follow,
            define_flags,
        } => {
            let config_path = match canonicalize_config_path(config_path) {
                Ok(p) => p,
                Err(e) => return Response::error(e.to_string()),
            };
            let hardening_level = match hardening.as_deref().map(|s| s.parse::<HardeningLevel>()) {
                Some(Ok(level)) => Some(level),
                Some(Err(e)) => return Response::error(e),
                None => None,
            };
            // Compute permission ceiling from auth context
            let permission_ceiling = match &auth_ctx {
                kepler_daemon::auth::AuthContext::Token { ctx, .. } => Some(ctx.allow.clone()),
                _ => None,
            };
            // Invalidate cached ACL — the config is being loaded into the registry
            if let Some(state_dir) = compute_state_dir(&config_path) {
                unloaded_acl_cache.remove(&state_dir);
            }
            match orchestrator
                .start_services(&config_path, &services, sys_env, Some((peer.uid, peer.gid)), Some(progress.clone()), no_deps, override_envs, hardening_level, permission_ceiling, define_flags)
                .await
            {
                Ok(msg) => {
                    if follow {
                        // Stream inline progress events until quiescence or client disconnect.
                        // This eliminates the need for a separate Subscribe request.
                        if let Some(handle) = registry.get(&config_path) {
                            if let Some(config) = handle.get_config().await {
                                let svc_filter = if services.is_empty() { None } else { Some(services) };
                                forward_state_events(&handle, &config, &svc_filter, &progress).await;
                            }
                        }
                    }
                    Response::ok_with_message(msg)
                }
                Err(e) => Response::error(e.to_string()),
            }
        }

        Request::Run {
            config_path,
            services,
            sys_env,
            no_deps,
            override_envs,
            hardening,
            follow,
            start_clean,
            define_flags,
        } => {
            let config_path = match canonicalize_config_path(config_path) {
                Ok(p) => p,
                Err(e) => return Response::error(e.to_string()),
            };
            let hardening_level = match hardening.as_deref().map(|s| s.parse::<HardeningLevel>()) {
                Some(Ok(level)) => Some(level),
                Some(Err(e)) => return Response::error(e),
                None => None,
            };
            // Compute permission ceiling from auth context
            let permission_ceiling = match &auth_ctx {
                kepler_daemon::auth::AuthContext::Token { ctx, .. } => Some(ctx.allow.clone()),
                _ => None,
            };
            // Invalidate cached ACL — the config is being reloaded
            if let Some(state_dir) = compute_state_dir(&config_path) {
                unloaded_acl_cache.remove(&state_dir);
            }
            match orchestrator
                .run_services(&config_path, &services, sys_env, Some((peer.uid, peer.gid)), Some(progress.clone()), no_deps, override_envs, hardening_level, permission_ceiling, start_clean, define_flags)
                .await
            {
                Ok(msg) => {
                    if follow {
                        if let Some(handle) = registry.get(&config_path) {
                            if let Some(config) = handle.get_config().await {
                                let svc_filter = if services.is_empty() { None } else { Some(services) };
                                forward_state_events(&handle, &config, &svc_filter, &progress).await;
                            }
                        }
                    }
                    Response::ok_with_message(msg)
                }
                Err(e) => Response::error(e.to_string()),
            }
        }

        Request::Stop {
            config_path,
            services,
            clean,
            signal,
        } => {
            let config_path = match canonicalize_config_path(config_path) {
                Ok(p) => p,
                Err(e) => return Response::error(e.to_string()),
            };
            // Parse signal name to number
            let signal_num = match signal.as_deref().map(parse_signal_name) {
                Some(Some(num)) => Some(num),
                Some(None) => {
                    return Response::error(format!(
                        "Unknown signal: {}",
                        signal.unwrap()
                    ));
                }
                None => None,
            };

            // For full clean shutdown, set the discard flag on the log store
            // immediately — before progress tracking or stop_services(). This
            // bypasses the config actor's message queue and also interrupts any
            // ongoing SQLite query (e.g. from a concurrent `stop` command).
            if clean && services.is_empty() {
                if let Some(handle) = registry.get(&config_path) {
                    handle.shutdown_discard_log_store();
                    handle.shutdown_discard_monitor();
                }
            }

            // Get handle + config for progress tracking
            let progress_handle = registry.get(&config_path);
            let (tracked_services, clean_services, state_rx) = match &progress_handle {
                Some(handle) => {
                    let config = handle.get_config().await;
                    let rx = handle.subscribe_state_changes();
                    match config {
                        Some(cfg) => {
                            // Determine which services to track
                            let all_services: Vec<String> = if services.is_empty() {
                                cfg.services.keys().cloned().collect()
                            } else {
                                services.iter()
                                    .filter(|s| cfg.services.contains_key(*s))
                                    .cloned()
                                    .collect()
                            };
                            // Filter to only active services
                            let mut active = Vec::new();
                            for svc in &all_services {
                                let is_active = handle
                                    .get_service_state(svc)
                                    .await
                                    .map(|s| s.status.is_active())
                                    .unwrap_or(false);
                                if is_active {
                                    active.push(svc.clone());
                                }
                            }
                            let clean_targets = if clean {
                                let mut targets = Vec::new();
                                for svc in &all_services {
                                    let status = handle.get_service_state(svc).await.map(|s| s.status);
                                    if !matches!(status, Some(ServiceStatus::Skipped) | Some(ServiceStatus::Waiting)) {
                                        targets.push(svc.clone());
                                    }
                                }
                                targets
                            } else {
                                Vec::new()
                            };
                            (active, clean_targets, Some(rx))
                        }
                        None => (Vec::new(), Vec::new(), Some(rx)),
                    }
                }
                None => (Vec::new(), Vec::new(), None),
            };

            // Send initial Stopping phase for each active service (creates all bars upfront)
            for svc in &tracked_services {
                progress.send(ProgressEvent {
                    service: svc.clone(),
                    phase: ServicePhase::Stopping,
                }).await;
            }

            // Spawn forwarding task to relay state changes as ProgressEvents
            let fwd_task = if let Some(mut state_rx) = state_rx {
                let fwd_progress = progress.clone();
                let fwd_services = tracked_services.clone();
                let fwd_clean = clean;
                Some(tokio::spawn(async move {
                    while let Some(event) = state_rx.recv().await {
                        let change = match event {
                            ConfigEvent::StatusChange(c) => c,
                            _ => continue,
                        };
                        if !fwd_services.contains(&change.service) {
                            continue;
                        }
                        // When clean=true, skip Stopped events to keep bar active for Cleaning
                        if fwd_clean && change.status == ServiceStatus::Stopped {
                            continue;
                        }
                        let phase = match change.status {
                            ServiceStatus::Stopping => ServicePhase::Stopping,
                            ServiceStatus::Stopped => ServicePhase::Stopped,
                            _ => continue,
                        };
                        fwd_progress.send(ProgressEvent {
                            service: change.service,
                            phase,
                        }).await;
                    }
                }))
            } else {
                None
            };

            // Run stop_services (blocks until done including cleanup)
            let result = orchestrator
                .stop_services(&config_path, &services, clean, signal_num)
                .await;

            // Brief sleep to drain remaining events, then abort forwarding task
            tokio::time::sleep(Duration::from_millis(50)).await;
            if let Some(task) = fwd_task {
                task.abort();
            }

            // If clean, invalidate cached ACL and send Cleaning → Cleaned for each service
            if clean {
                if let Some(state_dir) = compute_state_dir(&config_path) {
                    unloaded_acl_cache.remove(&state_dir);
                }
                for svc in &clean_services {
                    progress.send(ProgressEvent {
                        service: svc.clone(),
                        phase: ServicePhase::Cleaning,
                    }).await;
                }
                for svc in &clean_services {
                    progress.send(ProgressEvent {
                        service: svc.clone(),
                        phase: ServicePhase::Cleaned,
                    }).await;
                }
            }

            // Drop progress handle (releases its LogStoreHandle clone)
            drop(progress_handle);

            match result {
                Ok(msg) => Response::ok_with_message(msg),
                Err(e) => Response::error(e.to_string()),
            }
        }

        Request::Restart {
            config_path,
            services,
            states,
            sys_env: _,
            no_deps,
            override_envs,
            define_flags,
        } => {
            let config_path = match canonicalize_config_path(config_path) {
                Ok(p) => p,
                Err(e) => return Response::error(e.to_string()),
            };

            // Get handle + config for progress tracking
            let progress_handle = registry.get(&config_path);
            let (tracked_services, state_rx) = match &progress_handle {
                Some(handle) => {
                    let config = handle.get_config().await;
                    let rx = handle.subscribe_state_changes();
                    match config {
                        Some(cfg) => {
                            // Determine which services to track
                            let all_services: Vec<String> = if services.is_empty() {
                                cfg.services.keys().cloned().collect()
                            } else {
                                services.iter()
                                    .filter(|s| cfg.services.contains_key(*s))
                                    .cloned()
                                    .collect()
                            };
                            // Track running services and the additional selected terminal states.
                            let mut eligible = Vec::new();
                            for svc in &all_services {
                                let is_eligible = handle
                                    .get_service_state(svc)
                                    .await
                                    .map(|s| s.initialized && (s.status.is_running() || states.iter().any(|state| state.includes(s.status.as_str()))))
                                    .unwrap_or(false);
                                if is_eligible {
                                    eligible.push(svc.clone());
                                }
                            }
                            (eligible, Some(rx))
                        }
                        None => (Vec::new(), Some(rx)),
                    }
                }
                None => (Vec::new(), None),
            };

            // Terminal services have no stop phase.
            for svc in &tracked_services {
                let phase = if let Some(handle) = &progress_handle
                    && handle.is_service_running(svc).await
                {
                    ServicePhase::Stopping
                } else {
                    ServicePhase::Waiting
                };
                progress.send(ProgressEvent { service: svc.clone(), phase }).await;
            }

            // Spawn forwarding task to relay state changes as ProgressEvents
            let fwd_task = if let Some(mut state_rx) = state_rx {
                let fwd_progress = progress.clone();
                let fwd_services = tracked_services.clone();
                let fwd_handle = progress_handle.clone();
                Some(tokio::spawn(async move {
                    while let Some(event) = state_rx.recv().await {
                        let change = match event {
                            ConfigEvent::StatusChange(c) => c,
                            _ => continue,
                        };
                        if !fwd_services.contains(&change.service) {
                            continue;
                        }
                        let phase = match change.status {
                            ServiceStatus::Waiting => ServicePhase::Waiting,
                            ServiceStatus::Restarting => ServicePhase::Restarting,
                            ServiceStatus::Stopping => ServicePhase::Stopping,
                            ServiceStatus::Stopped => ServicePhase::Stopped,
                            ServiceStatus::Skipped => {
                                let reason = if let Some(handle) = &fwd_handle {
                                    handle.get_service_state(&change.service).await.and_then(|state| state.skip_reason)
                                } else {
                                    None
                                };
                                ServicePhase::Skipped { reason: reason.unwrap_or_else(|| "skipped".to_string()) }
                            },
                            ServiceStatus::Exited | ServiceStatus::Killed => ServicePhase::Stopped,
                            ServiceStatus::Starting => ServicePhase::Starting,
                            ServiceStatus::Running => ServicePhase::Started,
                            ServiceStatus::Healthy => ServicePhase::Healthy,
                            ServiceStatus::Failed => {
                                let message = if let Some(handle) = &fwd_handle {
                                    handle.get_service_state(&change.service).await.and_then(|state| state.fail_reason)
                                } else {
                                    None
                                };
                                ServicePhase::Failed { message: message.unwrap_or_else(|| "failed".to_string()) }
                            },
                            _ => continue,
                        };
                        fwd_progress.send(ProgressEvent {
                            service: change.service,
                            phase,
                        }).await;
                    }
                }))
            } else {
                None
            };

            // Run restart_services (blocks until done)
            let result = orchestrator
                .restart_services_with_states(&config_path, &services, no_deps, override_envs, define_flags, &states)
                .await;

            // Brief sleep to drain remaining events, then abort forwarding task
            tokio::time::sleep(Duration::from_millis(50)).await;
            if let Some(task) = fwd_task {
                task.abort();
            }

            match result {
                Ok(msg) if msg.is_empty() => Response::Ok { message: None, data: None },
                Ok(msg) => Response::ok_with_message(msg),
                Err(e) => Response::error(e.to_string()),
            }
        }

        Request::Recreate {
            config_path,
            sys_env,
            hardening,
            define_flags,
        } => {
            let config_path = match canonicalize_config_path(config_path) {
                Ok(p) => p,
                Err(e) => return Response::error(e.to_string()),
            };
            let hardening_level = match hardening.as_deref().map(|s| s.parse::<HardeningLevel>()) {
                Some(Ok(level)) => Some(level),
                Some(Err(e)) => return Response::error(e),
                None => None,
            };

            // Compute permission ceiling from auth context
            let permission_ceiling = match &auth_ctx {
                kepler_daemon::auth::AuthContext::Token { ctx, .. } => Some(ctx.allow.clone()),
                _ => None,
            };
            // Invalidate cached ACL — the config is being recreated
            if let Some(state_dir) = compute_state_dir(&config_path) {
                unloaded_acl_cache.remove(&state_dir);
            }
            match orchestrator
                .recreate_services(&config_path, sys_env, Some((peer.uid, peer.gid)), Some(progress.clone()), hardening_level, permission_ceiling, define_flags)
                .await
            {
                Ok(msg) if msg.is_empty() => Response::Ok { message: None, data: None },
                Ok(msg) => Response::ok_with_message(msg),
                Err(e) => Response::error(e.to_string()),
            }
        }

        Request::Status { config_path } => match config_path {
            Some(path) => {
                let path = match canonicalize_config_path(path) {
                    Ok(p) => p,
                    Err(e) => return Response::error(e.to_string()),
                };
                // Get status from specific config actor
                match registry.get(&path) {
                    Some(handle) => {
                        match handle.get_service_status(None).await {
                            Ok(services) => Response::ok_with_data(ResponseData::ServiceStatus(services)),
                            Err(_) => Response::ok_with_data(ResponseData::ServiceStatus(HashMap::new())),
                        }
                    }
                    None => {
                        let services = match compute_state_dir(&path) {
                            Some(state_dir) => read_persisted_status(&state_dir),
                            None => HashMap::new(),
                        };
                        Response::ok_with_data(ResponseData::ServiceStatus(services))
                    }
                }
            }
            None => {
                let handles = registry.all_handles();
                // Filter by ACL read access
                let visible_handles: Vec<_> = handles.iter()
                    .filter(|h| can_read_config_status(&auth_ctx, h))
                    .collect();
                let configs = futures::future::join_all(visible_handles.iter().map(|h| async {
                    let services = h.get_service_status(None).await.unwrap_or_default();
                    let log_degraded = match h.get_log_store().await {
                        Some(store) => store.is_degraded(),
                        None => false,
                    };
                    kepler_protocol::protocol::ConfigStatus {
                        config_path: h.config_path().to_string_lossy().to_string(),
                        config_hash: h.config_hash().to_string(),
                        services,
                        log_degraded,
                    }
                })).await;
                Response::ok_with_data(ResponseData::MultiConfigStatus(configs))
            }
        },

        Request::ListConfigs => {
            let handles = registry.all_handles();
            // Filter by ACL read access
            let handles: Vec<_> = handles.iter()
                .filter(|h| can_read_config_status(&auth_ctx, h))
                .cloned()
                .collect();
            let configs = futures::future::join_all(handles.iter().map(|h| async {
                let config = h.get_config().await;
                let services = h.get_service_status(None).await.unwrap_or_default();
                let running_count = services.values().filter(|s| {
                    s.status == "running" || s.status == "healthy" || s.status == "unhealthy"
                }).count();

                kepler_protocol::protocol::LoadedConfigInfo {
                    config_path: h.config_path().to_string_lossy().to_string(),
                    config_hash: h.config_hash().to_string(),
                    service_count: config.map(|c| c.services.len()).unwrap_or(0),
                    running_count,
                }
            })).await;
            Response::ok_with_data(ResponseData::ConfigList(configs))
        }

        Request::Prune { force, dry_run } => {
            // Daemon-level ops are root-only
            if !matches!(auth_ctx, kepler_daemon::auth::AuthContext::Root { .. }) {
                warn!("Non-root user (UID {}) attempted prune", auth_ctx.uid());
                return Response::PermissionDenied {
                    message: "Permission denied: only root can prune configs".to_string(),
                };
            }
            match orchestrator.prune_all(force, dry_run).await {
                Ok(results) => {
                    if !dry_run {
                        // Invalidate all cached ACLs — pruned state dirs are gone
                        unloaded_acl_cache.clear();
                    }
                    Response::ok_with_data(ResponseData::PrunedConfigs(results))
                }
                Err(e) => Response::error(e.to_string()),
            }
        }

        Request::LogsStream {
            config_path,
            services,
            after_id,
            from_end,
            limit,
            no_hooks,
            filter,
            sql,
            raw,
            tail,
            after_ts,
            before_ts,
        } => {
            use kepler_protocol::protocol::{StreamLogEntry, LogStreamData};

            // Convert filter to SqlFragment: parse DSL or wrap raw SQL
            let filter = match filter {
                Some(f) if !sql => {
                    match kepler_daemon::logs::log_query_dsl().parse(&f, 0) {
                        Ok(frag) => Some(frag),
                        Err(e) => return Response::error(format!("invalid filter: {}", e)),
                    }
                }
                Some(f) => Some(kepler_daemon::query::SqlFragment::raw(f)),
                None => None,
            };

            let config_path = match canonicalize_config_path(config_path) {
                Ok(p) => p,
                Err(e) => return Response::error(e.to_string()),
            };

            // Get log store info from config actor, or fall back to disk.
            let (db_path, storage_mode, has_pending) = match registry.get(&config_path) {
                Some(handle) => match handle.get_log_store().await {
                    Some(store) => {
                        (store.db_path().to_path_buf(), store.storage_mode(), store.has_pending())
                    }
                    None => return Response::error("Config not loaded"),
                },
                None => match compute_state_dir(&config_path) {
                    Some(state_dir) => (state_dir.join("logs").join("logs.db"), kepler_daemon::config::StorageMode::Local, false),
                    None => return Response::error("Config not loaded"),
                },
            };

            let reader = SqliteLogReader::new(db_path, storage_mode);

            // Never serialize more than one chunk into a single response — the
            // client pages forward via `after_id` for the rest. Without this, a
            // large `limit` (e.g. `--tail 100000`) would build one huge frame.
            let chunk = limit.min(kepler_protocol::protocol::STREAM_CHUNK_SIZE);

            let (entries, has_more, last_id) = {
                // Tail mode: resolve the start of the "last `limit` entries"
                // window, then read forward from it like any other cursor read.
                // The client caps the total at `limit`.
                let effective_after_id = if tail {
                    match reader.tail_start_id(limit, &services, no_hooks, filter.as_ref(), after_ts, before_ts) {
                        // `- 1` because `after` is exclusive and the window is inclusive
                        Ok(Some(start_id)) => start_id - 1,
                        // Fewer matches than requested — the window is the whole log
                        Ok(None) => 0,
                        Err(e) => return Response::error(format!("invalid filter: {}", e)),
                    }
                } else {
                    match after_id {
                        Some(id) => id,
                        None if from_end => reader.max_id(),
                        None => 0,
                    }
                };

                // Read entries
                let (entries, has_more) = match reader.after(effective_after_id, chunk, &services, no_hooks, filter.as_ref(), after_ts, before_ts) {
                    Ok(r) => r,
                    Err(e) => return Response::error(format!("invalid filter: {}", e)),
                };

                // Compute last_id from entries (or keep effective_after_id if empty)
                let last_id = entries.last().map(|e| e.id).unwrap_or(effective_after_id);
                (entries, has_more || has_pending, last_id)
            };

            // Build service table and compact entries with u16 service_id
            let mut compact_entries = Vec::with_capacity(entries.len());

            if raw {
                // Raw mode: only line content, skip metadata to reduce payload
                let empty_level: Arc<str> = Arc::from("");
                for log_line in entries {
                    compact_entries.push(StreamLogEntry {
                        id: log_line.id,
                        service_id: 0,
                        line: log_line.line,
                        timestamp: 0,
                        level: Arc::clone(&empty_level),
                        hook: None,
                        attributes: None,
                    });
                }
                Response::ok_with_data(ResponseData::LogStream(LogStreamData {
                    service_table: Vec::new(),
                    entries: compact_entries,
                    last_id,
                    has_more,
                }))
            } else {
                let mut service_table: Vec<Arc<str>> = Vec::new();
                let mut service_map: HashMap<Arc<str>, u16> = HashMap::new();
                for log_line in entries {
                    let service_id = match service_map.get(&log_line.service) {
                        Some(&id) => id,
                        None => {
                            let id = service_table.len() as u16;
                            service_table.push(Arc::clone(&log_line.service));
                            service_map.insert(Arc::clone(&log_line.service), id);
                            id
                        }
                    };
                    compact_entries.push(StreamLogEntry {
                        id: log_line.id,
                        service_id,
                        line: log_line.line,
                        timestamp: log_line.timestamp,
                        level: log_line.level,
                        hook: log_line.hook,
                        attributes: log_line.attributes.map(Arc::from),
                    });
                }
                Response::ok_with_data(ResponseData::LogStream(LogStreamData {
                    service_table,
                    entries: compact_entries,
                    last_id,
                    has_more,
                }))
            }
        }

        Request::SubscribeLogs { config_path } => {
            let config_path = match canonicalize_config_path(config_path) {
                Ok(p) => p,
                Err(e) => return Response::error(e.to_string()),
            };

            // Get or create the log notify for this config
            let notify = log_notifiers
                .entry(config_path.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Notify::new()))
                .clone();

            // Push LogsAvailable events until client disconnects
            loop {
                tokio::select! {
                    _ = notify.notified() => {
                        progress.send_logs_available().await;
                    }
                    _ = progress.closed() => break,
                }
            }

            Response::ok_with_message("Log subscription ended")
        }

        Request::Subscribe {
            config_path,
            services,
        } => {
            let config_path = match canonicalize_config_path(config_path) {
                Ok(p) => p,
                Err(e) => return Response::error(e.to_string()),
            };

            // Wait for config to be loaded (may be loading concurrently from a Start request)
            let handle = {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
                loop {
                    if let Some(h) = registry.get(&config_path) {
                        break h;
                    }
                    if tokio::time::Instant::now() >= deadline {
                        return Response::error("Config not loaded");
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                        _ = progress.closed() => return Response::error("Client disconnected"),
                    }
                }
            };

            let config = match handle.get_config().await {
                Some(c) => c,
                None => return Response::error("Config not loaded"),
            };

            forward_state_events(&handle, &config, &services, &progress).await;
            Response::ok_with_message("Subscription ended")
        }

        Request::Inspect { config_path, services, include_services, include_environment, include_flags } => {
            let config_path = match canonicalize_config_path(config_path) {
                Ok(p) => p,
                Err(e) => return Response::error(e.to_string()),
            };

            // Compute effective rights to gate sections
            let effective_rights = if let Some(handle) = registry.get(&config_path) {
                kepler_daemon::acl::effective_rights(&auth_ctx, handle.owner_uid(), handle.acl())
                    .ok().flatten()
            } else if let Some(state_dir) = compute_state_dir(&config_path) {
                get_unloaded_acl_entry(&state_dir, &unloaded_acl_cache).ok()
                    .and_then(|entry| {
                        kepler_daemon::acl::effective_rights(&auth_ctx, entry.owner_uid, entry.acl.as_ref())
                            .ok().flatten()
                    })
            } else {
                None
            };
            let rights = effective_rights.unwrap_or_default();

            // Intersect requested sections with granted sub-rights
            let show_services = include_services && rights.contains("inspect:services");
            let show_environment = include_environment && rights.contains("inspect:environment");
            let show_flags = include_flags && rights.contains("inspect:flags");

            let config_hash = compute_config_hash(&config_path);

            // Try to get data from loaded config actor, otherwise fall back to disk
            let (config, services_status, kepler_env, kepler_flags, state_dir) = if let Some(handle) = registry.get(&config_path) {
                let config = handle.get_config().await;
                let status = if show_services { handle.get_service_status(None).await.unwrap_or_default() } else { HashMap::new() };
                let env = if show_environment { Some(handle.get_kepler_env().await) } else { None };
                let flags = if show_flags { Some(handle.get_kepler_flags().await) } else { None };
                let dir = handle.get_state_dir().await;
                (config, status, env, flags, dir)
            } else if let Some(dir) = compute_state_dir(&config_path) {
                // Config not loaded — read from persisted snapshot on disk
                let persistence = ConfigPersistence::new(dir.clone());
                let snapshot = persistence.load_expanded_config().ok().flatten();

                let config = snapshot.as_ref().map(|s| s.config.clone());
                let env = if show_environment { snapshot.as_ref().map(|s| s.kepler_env.clone()) } else { None };
                let flags = if show_flags { snapshot.as_ref().map(|s| s.kepler_flags.clone()) } else { None };
                let status = if show_services { read_persisted_status(&dir) } else { HashMap::new() };
                (config, status, env, flags, dir)
            } else {
                return Response::error("Config not loaded and no state directory found");
            };

            let state_dir_str = state_dir.to_string_lossy().to_string();

            let kepler_value = config.as_ref()
                .and_then(|c| c.kepler.as_ref())
                .and_then(|k| serde_json::to_value(k).ok())
                .unwrap_or(serde_json::Value::Null);

            // Log-store health (operational; not gated). `degraded` is true when
            // the writer cannot persist logs even after reopening its connection
            // (e.g. a persistent NFS/disk error) — previously a silent failure.
            let logs_degraded = if let Some(handle) = registry.get(&config_path) {
                match handle.get_log_store().await {
                    Some(store) => store.is_degraded(),
                    None => false,
                }
            } else {
                false
            };

            // Base info — always included
            let mut result = serde_json::json!({
                "config_path": config_path.to_string_lossy(),
                "config_hash": config_hash,
                "state_dir": state_dir_str,
                "kepler": kepler_value,
                "logs": { "degraded": logs_degraded },
            });
            let obj = result.as_object_mut().unwrap();

            // Services section — gated by inspect:services
            if show_services {
                let mut services_json = serde_json::Map::new();
                let filter_services = !services.is_empty();

                // Fetch resolved env per service when environment is authorized and config is loaded
                let loaded_handle = if show_environment { registry.get(&config_path) } else { None };

                if let Some(ref config) = config {
                    for (name, raw_config) in &config.services {
                        if filter_services && !services.contains(name) { continue; }
                        let resolved_env = if let Some(ref h) = loaded_handle {
                            h.get_service_state(name).await.map(|s| s.computed_env)
                        } else {
                            None
                        };
                        let service_data = build_inspect_service(
                            name, Some(raw_config), services_status.get(name), &state_dir, resolved_env.as_ref(),
                        );
                        services_json.insert(name.clone(), service_data);
                    }
                }

                // Include services from status that aren't in config
                for (name, info) in &services_status {
                    if filter_services && !services.contains(name) { continue; }
                    if !services_json.contains_key(name) {
                        let resolved_env = if let Some(ref h) = loaded_handle {
                            h.get_service_state(name).await.map(|s| s.computed_env)
                        } else {
                            None
                        };
                        let service_data = build_inspect_service(
                            name, None, Some(info), &state_dir, resolved_env.as_ref(),
                        );
                        services_json.insert(name.clone(), service_data);
                    }
                }

                obj.insert("services".into(), serde_json::Value::Object(services_json));
            }

            // Environment — gated by inspect:environment
            if show_environment {
                obj.insert("environment".into(), serde_json::to_value(&kepler_env).unwrap_or_default());
            }

            // Flags — gated by inspect:flags
            if show_flags {
                obj.insert("flags".into(), serde_json::to_value(&kepler_flags).unwrap_or_default());
            }

            match serde_json::to_string_pretty(&result) {
                Ok(json) => Response::ok_with_data(ResponseData::Inspect(json)),
                Err(e) => Response::error(format!("Failed to serialize inspect data: {}", e)),
            }
        }

        Request::CheckQuiescence { config_path } => {
            let config_path = match canonicalize_config_path(config_path) {
                Ok(p) => p,
                Err(e) => return Response::error(e.to_string()),
            };
            let handle = match registry.get(&config_path) {
                Some(h) => h,
                None => return Response::ok_with_data(ResponseData::CheckResult(true)),
            };
            let result = handle.check_quiescence().await;
            Response::ok_with_data(ResponseData::CheckResult(result))
        }

        Request::CheckReadiness { config_path } => {
            let config_path = match canonicalize_config_path(config_path) {
                Ok(p) => p,
                Err(e) => return Response::error(e.to_string()),
            };
            let handle = match registry.get(&config_path) {
                Some(h) => h,
                None => return Response::error("Config not loaded"),
            };
            let result = handle.check_readiness().await;
            Response::ok_with_data(ResponseData::CheckResult(result))
        }

        Request::UserRights { config_path } => {
            let config_path = match canonicalize_config_path(config_path) {
                Ok(p) => p,
                Err(e) => return Response::error(e.to_string()),
            };

            let (owner_uid, acl) = match registry.get(&config_path) {
                Some(handle) => (handle.owner_uid(), handle.acl().cloned()),
                None => match compute_state_dir(&config_path) {
                    Some(state_dir) => match get_unloaded_acl_entry(&state_dir, &unloaded_acl_cache) {
                        Ok(entry) => (entry.owner_uid, entry.acl),
                        Err(_) => (None, None),
                    },
                    None => (None, None),
                },
            };
            let rights: Vec<String> = match kepler_daemon::acl::effective_rights(&auth_ctx, owner_uid, acl.as_ref()) {
                Ok(Some(r)) => r.into_iter().map(|r| r.to_string()).collect(),
                _ => vec![],
            };

            Response::ok_with_data(ResponseData::UserRights(rights))
        }

        Request::ConfigOwner { config_path } => {
            // Owner UIDs of other users' configs are not exposed to non-root callers.
            // Checked on the UID, not the auth kind: a root process holding a token
            // authenticates as `Token { uid: 0 }` and can still take over any config.
            if auth_ctx.uid() != 0 {
                warn!("Non-root user (UID {}) attempted to query a config owner", auth_ctx.uid());
                return Response::PermissionDenied {
                    message: "Permission denied: only root can query a config owner".to_string(),
                };
            }
            let config_path = match canonicalize_config_path(config_path) {
                Ok(p) => p,
                Err(e) => return Response::error(e.to_string()),
            };

            let info = match registry.get(&config_path) {
                Some(handle) => kepler_protocol::protocol::ConfigOwnerInfo {
                    owner_uid: handle.owner_uid(),
                    loaded: true,
                },
                None => kepler_protocol::protocol::ConfigOwnerInfo {
                    owner_uid: compute_state_dir(&config_path)
                        .and_then(|state_dir| get_unloaded_acl_entry(&state_dir, &unloaded_acl_cache).ok())
                        .and_then(|entry| entry.owner_uid),
                    loaded: false,
                },
            };

            Response::ok_with_data(ResponseData::ConfigOwner(info))
        }

        Request::MonitorMetrics { config_path, service, since, limit, filter, sql, bucket_ms, after_ts, before_ts } => {
            // Convert filter to SqlFragment: parse DSL or wrap raw SQL
            let filter = match filter {
                Some(f) if !sql => {
                    match kepler_daemon::monitor::monitor_query_dsl().parse(&f, 0) {
                        Ok(frag) => Some(frag),
                        Err(e) => return Response::error(format!("invalid filter: {}", e)),
                    }
                }
                Some(f) => Some(kepler_daemon::query::SqlFragment::raw(f)),
                None => None,
            };

            let config_path = match canonicalize_config_path(config_path) {
                Ok(p) => p,
                Err(e) => return Response::error(e.to_string()),
            };
            let state_dir = match registry.get(&config_path) {
                Some(h) => h.get_state_dir().await,
                None => match compute_state_dir(&config_path) {
                    Some(d) => d,
                    None => return Response::error("Config not loaded and no state directory found"),
                },
            };
            match tokio::task::spawn_blocking(move || {
                let conn = kepler_daemon::monitor::open_monitor_db_readonly(&state_dir)?;
                match filter {
                    Some(frag) => kepler_daemon::monitor::query_filtered(
                        &conn, service.as_deref(), since, limit, &frag, bucket_ms, after_ts, before_ts,
                    ),
                    None => match (since, after_ts, before_ts) {
                        (Some(since_ts), _, _) => kepler_daemon::monitor::query_history(
                            &conn, service.as_deref(), since_ts, limit, bucket_ms, before_ts,
                        ),
                        (None, Some(after_ts_val), _) => kepler_daemon::monitor::query_history(
                            &conn, service.as_deref(), after_ts_val, limit, bucket_ms, before_ts,
                        ),
                        (None, None, Some(_)) => kepler_daemon::monitor::query_history(
                            &conn, service.as_deref(), 0, limit, bucket_ms, before_ts,
                        ),
                        _ => kepler_daemon::monitor::query_latest(
                            &conn, service.as_deref(),
                        ),
                    },
                }
            }).await {
                Ok(Ok(entries)) => Response::ok_with_data(ResponseData::MonitorMetrics(entries)),
                Ok(Err(e)) => Response::error(format!("Monitor query failed: {}", e)),
                Err(e) => Response::error(format!("Monitor query task failed: {}", e)),
            }
        }
    }
}

/// Forward state-change events to the client until Quiescent or client disconnect.
///
/// Shared by `Request::Subscribe` and `Request::Start { follow: true }`.
/// Sends an initial snapshot, replays unhandled failures, then streams
/// StatusChange / Ready / Quiescent / UnhandledFailure until done.
///
/// With a service filter, Ready covers only the requested services (like
/// `docker compose up -d --wait svc…`): the config-wide Ready is ignored and
/// readiness of the subset is re-evaluated on every status change, since a
/// service left out of the request (e.g. `Stopped`) never becomes ready.
async fn forward_state_events(
    handle: &kepler_daemon::config_actor::ConfigActorHandle,
    config: &kepler_daemon::config::KeplerConfig,
    services: &Option<Vec<String>>,
    progress: &ProgressSender,
) {
    // Subscribe FIRST — events during snapshot are buffered in unbounded channel
    let mut rx = handle.subscribe_state_changes();

    // THEN send initial snapshot as ProgressEvents (no gap possible)
    for (name, svc_config) in &config.services {
        if services.as_ref().is_none_or(|s| s.contains(name)) {
            let state = handle.get_service_state(name).await;
            let has_hc = svc_config.has_healthcheck();
            let target = if has_hc { ServiceTarget::Healthy } else { ServiceTarget::Started };
            let phase = status_to_phase(state.as_ref(), target);
            progress.send(ProgressEvent {
                service: name.clone(),
                phase,
            }).await;
        }
    }

    // Re-check Ready/Quiescent in case the signals fired before we subscribed
    handle.recheck_ready_quiescent().await;

    // Replay any unhandled failures that occurred before we subscribed.
    // Unlike Ready/Quiescent, UnhandledFailure is a one-time event that
    // isn't re-emitted by recheck_ready_quiescent, so we scan current
    // service states and emit for any that qualify.
    for (name, svc_config) in &config.services {
        if services.as_ref().is_none_or(|s| s.contains(name)) {
            let state = handle.get_service_state(name).await;
            if let Some(state) = &state {
                let exit_code = state.exit_code;
                let is_failure = match state.status {
                    ServiceStatus::Failed | ServiceStatus::Killed => true,
                    ServiceStatus::Exited => exit_code.is_some_and(|c| c != 0),
                    _ => false,
                };
                if is_failure {
                    let would_restart = kepler_daemon::deps::restart_follows(
                        state.status,
                        exit_code,
                        &svc_config.restart.as_static().cloned().unwrap_or_default(),
                    );
                    if !would_restart && !kepler_daemon::deps::is_failure_handled(name, &config.services) {
                        progress.send_unhandled_failure(name.clone(), exit_code).await;
                    }
                }
            }
        }
    }

    // Scoped readiness for a service filter: a change on any service (including
    // an unrequested dependency) can affect it, so it is re-evaluated each time.
    //
    // Ready must not overtake an UnhandledFailure: the CLI only grants a short
    // grace window to failures arriving after Ready. The config-wide path gets
    // this ordering for free (the actor emits StatusChange, UnhandledFailure,
    // then Ready). Here, the readiness query is answered by the actor after it
    // has queued the events of the change being processed, so Ready is held
    // until `rx` is drained, and the initial check runs after the failure replay.
    let scoped = services.as_ref().filter(|s| !s.is_empty());
    let mut scoped_ready = false;
    let mut scoped_ready_sent = false;
    if let Some(svcs) = scoped {
        scoped_ready = handle.check_services_readiness(svcs.clone()).await;
        if scoped_ready && rx.is_empty() {
            scoped_ready_sent = true;
            progress.send_ready().await;
        }
    }

    // Stream config events until client disconnects or channel closes
    let mut quiescence_handled = false;
    loop {
        tokio::select! {
            event = rx.recv() => {
                match event {
                    Some(ConfigEvent::StatusChange(change)) => {
                        if services.as_ref().is_none_or(|s| s.contains(&change.service)) {
                            let has_hc = config.services.get(&change.service)
                                .is_some_and(|s| s.has_healthcheck());
                            let target = if has_hc { ServiceTarget::Healthy } else { ServiceTarget::Started };
                            // Fetch full state for skip_reason on Skipped status
                            let state = handle.get_service_state(&change.service).await;
                            progress.send(ProgressEvent {
                                service: change.service,
                                phase: status_to_phase(state.as_ref(), target),
                            }).await;
                        }
                        if let Some(svcs) = scoped {
                            // Edge-triggered like the config-wide signal: emit on
                            // the not-ready → ready transition only.
                            scoped_ready = handle.check_services_readiness(svcs.clone()).await;
                            if !scoped_ready {
                                scoped_ready_sent = false;
                            }
                        }
                    }
                    Some(ConfigEvent::Ready) => {
                        // With a service filter, Ready is computed per subscription above.
                        if scoped.is_none() {
                            progress.send_ready().await;
                        }
                    }
                    Some(ConfigEvent::Quiescent) => {
                        // Guard: Quiescent can arrive more than once
                        // (e.g. recheck races with the original event).
                        if !quiescence_handled {
                            quiescence_handled = true;
                        }
                        progress.send_quiescent().await;
                    }
                    Some(ConfigEvent::UnhandledFailure { service, exit_code }) => {
                        progress.send_unhandled_failure(service, exit_code).await;
                    }
                    None => break, // Channel closed (config unloaded)
                }
                // Send the scoped Ready once the events already queued (such as
                // the UnhandledFailure of the change that made us ready) are out.
                if scoped_ready && !scoped_ready_sent && rx.is_empty() {
                    scoped_ready_sent = true;
                    progress.send_ready().await;
                }
            }
            _ = progress.closed() => break, // Client disconnected
        }
    }
}

/// Map ServiceStatus to ServicePhase for Subscribe events
fn status_to_phase(state: Option<&ServiceState>, target: ServiceTarget) -> ServicePhase {
    match state.map(|s| s.status) {
        None => ServicePhase::Pending { target },
        Some(ServiceStatus::Waiting) => ServicePhase::Waiting,
        Some(ServiceStatus::Starting) => ServicePhase::Starting,
        Some(ServiceStatus::Running) => ServicePhase::Started,
        Some(ServiceStatus::Healthy) => ServicePhase::Healthy,
        Some(ServiceStatus::Restarting) => ServicePhase::Restarting,
        Some(ServiceStatus::Stopping) => ServicePhase::Stopping,
        Some(ServiceStatus::Stopped) | Some(ServiceStatus::Exited) | Some(ServiceStatus::Killed) => ServicePhase::Stopped,
        Some(ServiceStatus::Skipped) => {
            let reason = state
                .and_then(|s| s.skip_reason.as_deref())
                .unwrap_or("skipped")
                .to_string();
            ServicePhase::Skipped { reason }
        }
        Some(ServiceStatus::Failed) => {
            let message = state
                .and_then(|s| s.fail_reason.as_deref())
                .unwrap_or("failed")
                .to_string();
            ServicePhase::Failed { message }
        }
        Some(ServiceStatus::Unhealthy) => ServicePhase::Failed { message: "unhealthy".to_string() },
    }
}

/// Maximum length for individual output values in inspect JSON.
const MAX_OUTPUT_VALUE_LEN: usize = 512;

/// Truncate output map values that exceed MAX_OUTPUT_VALUE_LEN.
fn truncate_output_map(map: HashMap<String, String>) -> serde_json::Map<String, serde_json::Value> {
    map.into_iter().map(|(k, v)| {
        let v = if v.len() > MAX_OUTPUT_VALUE_LEN {
            format!("{}... (truncated)", &v[..MAX_OUTPUT_VALUE_LEN])
        } else {
            v
        };
        (k, serde_json::Value::String(v))
    }).collect()
}

/// Build the JSON value for a single service in the inspect output.
fn build_inspect_service(
    name: &str,
    raw_config: Option<&kepler_daemon::config::RawServiceConfig>,
    info: Option<&ServiceInfo>,
    state_dir: &Path,
    resolved_env: Option<&HashMap<String, String>>,
) -> serde_json::Value {
    let config_value = raw_config
        .and_then(|c| serde_json::to_value(c).ok())
        .unwrap_or(serde_json::Value::Null);

    let state_value = info
        .and_then(|i| serde_json::to_value(i).ok())
        .unwrap_or(serde_json::Value::Null);

    // Outputs: read from disk and truncate large values
    let process_outputs = kepler_daemon::outputs::read_service_outputs(state_dir, name);
    let hook_outputs = kepler_daemon::outputs::read_all_hook_outputs(state_dir, name);
    let outputs_path = state_dir.join("outputs").join(name);

    let process_json = truncate_output_map(process_outputs);

    let hooks_json: serde_json::Map<String, serde_json::Value> = hook_outputs.into_iter().map(|(hook_name, steps)| {
        let steps_json: serde_json::Map<String, serde_json::Value> = steps.into_iter().map(|(step_name, outputs)| {
            (step_name, serde_json::Value::Object(truncate_output_map(outputs)))
        }).collect();
        (hook_name, serde_json::Value::Object(steps_json))
    }).collect();

    let outputs_value = serde_json::json!({
        "path": outputs_path.to_string_lossy(),
        "process": process_json,
        "hooks": hooks_json,
    });

    let mut service_obj = serde_json::json!({
        "config": config_value,
        "state": state_value,
        "outputs": outputs_value,
    });

    // Resolved runtime environment (gated by inspect:environment)
    if let Some(env) = resolved_env {
        service_obj.as_object_mut().unwrap().insert(
            "environment".into(),
            serde_json::to_value(env).unwrap_or_default(),
        );
    }

    service_obj
}

/// Compute the sha256 hash for a config path (same algorithm as ConfigActor::create).
fn compute_config_hash(config_path: &Path) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(config_path.to_string_lossy().as_bytes()))
}

/// Compute the state directory for a config path without needing a loaded config actor.
/// Uses the same sha256 hash-based path as ConfigActor::create (actor.rs).
fn compute_state_dir(config_path: &Path) -> Option<PathBuf> {
    let hash = compute_config_hash(config_path);
    let state_dir = kepler_daemon::global_state_dir().ok()?.join("configs").join(&hash);
    if state_dir.exists() { Some(state_dir) } else { None }
}

/// Read persisted service status from state.json on disk.
/// Used as a fallback when the config actor is not loaded in the registry.
///
/// Active statuses (running, healthy, etc.) are mapped to "stopped" because
/// when reading from disk without a loaded actor, the process is certainly dead.
fn read_persisted_status(state_dir: &Path) -> HashMap<String, ServiceInfo> {
    let persistence = ConfigPersistence::new(state_dir.to_path_buf());
    match persistence.load_state() {
        Ok(Some(state)) => state.services.into_iter().map(|(name, ps)| {
            let status: ServiceStatus = ps.status.into();
            // Active statuses are stale — the process can't be running without
            // an actor managing it. Map them to Stopped.
            let (status, pid) = if status.is_active() {
                (ServiceStatus::Stopped, None)
            } else {
                (status, ps.pid)
            };
            (name, ServiceInfo {
                status: status.as_str().to_string(),
                pid,
                started_at: ps.started_at,
                stopped_at: ps.stopped_at,
                health_check_failures: ps.health_check_failures,
                restart_count: ps.restart_count,
                exit_code: ps.exit_code,
                signal: ps.signal,
                initialized: ps.initialized,
                skip_reason: ps.skip_reason,
                fail_reason: ps.fail_reason,

            })
        }).collect(),
        _ => HashMap::new(),
    }
}

/// Discover and restore existing configs from persisted snapshots.
///
/// This is called at daemon startup to restore configs that have persisted
/// expanded config snapshots. For each config:
/// 1. Check if source config still exists
/// 2. Load the config (uses cached snapshot if available)
/// 3. Kill any orphaned processes that were previously running
/// 4. Respawn services that were in a running state
async fn discover_existing_configs(
    registry: &SharedConfigRegistry,
    orchestrator: &Arc<ServiceOrchestrator>,
    containment: &ContainmentManager,
) {
    let configs_dir = match kepler_daemon::global_state_dir() {
        Ok(dir) => dir.join("configs"),
        Err(e) => {
            warn!("Cannot determine state directory: {}", e);
            return;
        }
    };

    if !configs_dir.exists() {
        debug!("No configs directory found, skipping discovery");
        return;
    }

    let entries = match std::fs::read_dir(&configs_dir) {
        Ok(e) => e,
        Err(e) => {
            warn!("Failed to read configs directory: {}", e);
            return;
        }
    };

    let mut discovered = 0;
    let mut restored = 0;

    for entry in entries.flatten() {
        let state_dir = entry.path();
        if !state_dir.is_dir() {
            continue;
        }

        discovered += 1;

        // Create persistence instance for this config
        let persistence = ConfigPersistence::new(state_dir.clone());

        // Extract config_hash from state_dir name
        let config_hash = state_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();

        // Check if we have an expanded config (means autostart was enabled)
        if !persistence.has_expanded_config() {
            // No snapshot — autostart was disabled. Kill any orphaned processes
            // from state.json but do NOT load the config actor or respawn.
            kill_orphaned_processes_from_state(&persistence, &state_dir, containment, &config_hash).await;
            continue;
        }

        // Check if source config still exists
        let source_path = match persistence.load_source_path() {
            Ok(Some(path)) if path.exists() => path,
            Ok(Some(path)) => {
                info!(
                    "Skipping {:?}: source config no longer exists at {:?}",
                    state_dir.file_name(),
                    path
                );
                continue;
            }
            Ok(None) => {
                debug!(
                    "Skipping {:?}: no source path recorded",
                    state_dir.file_name()
                );
                continue;
            }
            Err(e) => {
                warn!("Failed to load source path from {:?}: {}", state_dir, e);
                continue;
            }
        };

        // Load the config (will restore from snapshot)
        info!("Restoring config from {:?}", source_path);
        match registry.get_or_create(source_path.clone(), None, None, None, None).await {
            Ok(handle) => {
                restored += 1;

                // Kill orphaned processes and get list of services to respawn
                let services_to_respawn =
                    kill_orphaned_processes_and_get_respawn_list(&handle, containment).await;

                // Respawn services that were previously running
                if !services_to_respawn.is_empty() {
                    info!(
                        "Respawning {} services for {:?}: {:?}",
                        services_to_respawn.len(),
                        source_path,
                        services_to_respawn
                    );

                    // Mark all respawn services as Waiting first (so dependency
                    // resolution works correctly when they start concurrently)
                    for service_name in &services_to_respawn {
                        if let Err(e) = handle
                            .set_service_status(service_name, ServiceStatus::Waiting)
                            .await
                        {
                            warn!("Failed to set {} to Waiting: {}", service_name, e);
                        }
                    }

                    // Spawn all services concurrently — each waits for its own deps
                    for service_name in &services_to_respawn {
                        let orch = orchestrator.clone();
                        let handle_clone = handle.clone();
                        let service_name_clone = service_name.clone();
                        let source_path_clone = source_path.clone();
                        tokio::spawn(async move {
                            match orch.respawn_single_service(&handle_clone, &service_name_clone).await {
                                Ok(()) => {
                                    info!("Respawned service {} for {:?}", service_name_clone, source_path_clone);
                                }
                                Err(e) => {
                                    error!(
                                        "Failed to respawn service {} for {:?}: {}",
                                        service_name_clone, source_path_clone, e
                                    );
                                }
                            }
                        });
                    }
                }
            }
            Err(e) => {
                error!("Failed to restore config {:?}: {}", source_path, e);
            }
        }
    }

    if discovered > 0 {
        info!(
            "Config discovery: found {} configs, restored {}",
            discovered, restored
        );
    }
}

/// Kill orphaned processes and return list of services to respawn.
///
/// For each service that was recorded as running:
/// 1. Kill the process if it's still alive
/// 2. Mark the service as stopped
/// 3. Add to respawn list
///
/// Returns a list of service names that should be respawned.
async fn kill_orphaned_processes_and_get_respawn_list(
    handle: &kepler_daemon::config_actor::ConfigActorHandle,
    containment: &ContainmentManager,
) -> Vec<String> {
    let mut services_to_respawn = Vec::new();
    let config_hash = handle.config_hash().to_string();

    // Get all service statuses
    let services = match handle.get_service_status(None).await {
        Ok(s) => s,
        Err(_) => return services_to_respawn,
    };

    for (service_name, info) in services {
        let is_active = !matches!(
            info.status.as_str(),
            "stopped" | "failed" | "exited" | "killed" | "skipped"
        );

        // Kill orphaned processes for this service.
        // With cgroups: enumerates the cgroup and kills all (no PID validation needed).
        // Without cgroups: validates PID ownership/timing, then kills via killpg.
        // In both cases, kills regardless of persisted status (it may be stale).
        containment
            .kill_orphans(&config_hash, &service_name, info.pid, info.started_at)
            .await;

        // Only respawn services that were in an active, non-stopping state.
        // Stopping means the user intended to stop it; terminal states don't
        // need respawning.
        if is_active && info.status.as_str() != "stopping" {
            services_to_respawn.push(service_name.clone());
        }

        // Clear stale PID and reset to Stopped for any service we touched
        if is_active || info.pid.is_some() {
            let _ = handle
                .set_service_status(&service_name, ServiceStatus::Stopped)
                .await;
            let _ = handle.set_service_pid(&service_name, None, None).await;
        }

        // Clean up service cgroup (it's empty now)
        containment.cleanup_service(&config_hash, &service_name).await;
    }

    services_to_respawn
}

/// Kill orphaned processes from a state directory that has no expanded config snapshot.
///
/// This handles configs where autostart was disabled: we still need to clean up
/// any processes that were running when the daemon was killed, but we don't load
/// the config actor or respawn anything.
async fn kill_orphaned_processes_from_state(
    persistence: &ConfigPersistence,
    state_dir: &Path,
    containment: &ContainmentManager,
    config_hash: &str,
) {
    // With cgroups: kill all processes in any cgroups for this config hash,
    // regardless of what state.json says.
    if containment.has_cgroup() {
        containment.kill_orphans_from_cgroups(config_hash).await;
    }

    let state = match persistence.load_state() {
        Ok(Some(state)) => state,
        Ok(None) => return,
        Err(e) => {
            warn!("Failed to load state from {:?}: {}", state_dir.file_name().unwrap_or_default(), e);
            return;
        }
    };

    // Without cgroups: fall back to PID validation + killpg
    if !containment.has_cgroup() {
        for (service_name, ps) in &state.services {
            // Kill any validated process regardless of status — the persisted status
            // could be stale if the daemon crashed mid-transition.
            if let Some(pid) = ps.pid {
                // Require started_at for PID validation — without it we can't
                // distinguish the original process from a recycled PID.
                if ps.started_at.is_none() {
                    warn!(
                        "Skipping orphan kill for {} (PID {}): no started_at recorded",
                        service_name, pid
                    );
                    continue;
                }
                let is_alive = validate_running_process(pid, ps.started_at);
                if is_alive {
                    info!(
                        "Killing orphaned process {} (PID {}, status={:?}) from {:?}",
                        service_name, pid, ps.status, state_dir.file_name().unwrap_or_default()
                    );
                    kill_process_by_pid(pid).await;
                }
            }
        }
    }

    // Update state.json: reset active services to Stopped, clear stale PIDs
    let mut updated_state = state;
    let mut any_changed = false;
    for ps in updated_state.services.values_mut() {
        let status: ServiceStatus = ps.status.into();
        if status.is_active() || ps.pid.is_some() {
            ps.status = ServiceStatus::Stopped.into();
            ps.pid = None;
            any_changed = true;
        }
    }
    if any_changed
        && let Err(e) = persistence.save_state(&updated_state) {
            warn!("Failed to update state.json after killing orphans: {}", e);
        }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kepler_daemon::persistence::ConfigPersistence;
    use kepler_daemon::state::{PersistedConfigState, PersistedServiceState, PersistedServiceStatus};
    use std::collections::HashMap;

    /// Helper to create a PersistedServiceState with sensible defaults.
    fn make_persisted_service(status: PersistedServiceStatus) -> PersistedServiceState {
        PersistedServiceState {
            status,
            pid: None,
            started_at: None,
            stopped_at: None,
            exit_code: None,
            signal: None,
            health_check_failures: 0,
            restart_count: 0,
            restart_count_since_healthy: 0,
            initialized: true,
            was_healthy: false,
            skip_reason: None,
            fail_reason: None,
        }
    }

    fn make_state(services: HashMap<String, PersistedServiceState>) -> PersistedConfigState {
        PersistedConfigState {
            services,
            config_initialized: true,
            snapshot_time: 1000,
            owner_uid: None,
        }
    }

    #[test]
    fn test_read_persisted_status_maps_active_to_stopped() {
        let tmp = tempfile::tempdir().unwrap();
        let persistence = ConfigPersistence::new(tmp.path().to_path_buf());

        let mut services = HashMap::new();
        services.insert("running_svc".to_string(), {
            let mut s = make_persisted_service(PersistedServiceStatus::Running);
            s.pid = Some(12345);
            s.started_at = Some(999);
            s.restart_count = 3;
            s
        });
        services.insert("healthy_svc".to_string(), {
            let mut s = make_persisted_service(PersistedServiceStatus::Healthy);
            s.pid = Some(12346);
            s
        });
        services.insert("starting_svc".to_string(), {
            let mut s = make_persisted_service(PersistedServiceStatus::Starting);
            s.pid = Some(12347);
            s
        });
        services.insert("waiting_svc".to_string(), make_persisted_service(PersistedServiceStatus::Waiting));
        services.insert("stopping_svc".to_string(), make_persisted_service(PersistedServiceStatus::Stopping));
        services.insert("unhealthy_svc".to_string(), {
            let mut s = make_persisted_service(PersistedServiceStatus::Unhealthy);
            s.pid = Some(12348);
            s
        });

        persistence.save_state(&make_state(services)).unwrap();

        let result = read_persisted_status(tmp.path());

        assert_eq!(result["running_svc"].restart_count, 3);

        // All active statuses should be mapped to "stopped" with pid: None
        for name in ["running_svc", "healthy_svc", "starting_svc", "waiting_svc", "stopping_svc", "unhealthy_svc"] {
            let info = result.get(name).unwrap_or_else(|| panic!("missing {}", name));
            assert_eq!(info.status, "stopped", "{} should be stopped, got {}", name, info.status);
            assert_eq!(info.pid, None, "{} should have pid: None", name);
        }
    }

    #[test]
    fn test_read_persisted_status_preserves_terminal_statuses() {
        let tmp = tempfile::tempdir().unwrap();
        let persistence = ConfigPersistence::new(tmp.path().to_path_buf());

        let mut services = HashMap::new();
        services.insert("stopped_svc".to_string(), {
            let mut s = make_persisted_service(PersistedServiceStatus::Stopped);
            s.stopped_at = Some(500);
            s
        });
        services.insert("failed_svc".to_string(), {
            let mut s = make_persisted_service(PersistedServiceStatus::Failed);
            s.fail_reason = Some("spawn error".to_string());
            s
        });
        services.insert("exited_svc".to_string(), {
            let mut s = make_persisted_service(PersistedServiceStatus::Exited);
            s.exit_code = Some(42);
            s.stopped_at = Some(600);
            s
        });
        services.insert("killed_svc".to_string(), {
            let mut s = make_persisted_service(PersistedServiceStatus::Killed);
            s.signal = Some(9);
            s.stopped_at = Some(700);
            s
        });
        services.insert("skipped_svc".to_string(), {
            let mut s = make_persisted_service(PersistedServiceStatus::Skipped);
            s.skip_reason = Some("condition false".to_string());
            s
        });

        persistence.save_state(&make_state(services)).unwrap();

        let result = read_persisted_status(tmp.path());

        let stopped = &result["stopped_svc"];
        assert_eq!(stopped.status, "stopped");
        assert_eq!(stopped.stopped_at, Some(500));

        let failed = &result["failed_svc"];
        assert_eq!(failed.status, "failed");
        assert_eq!(failed.fail_reason.as_deref(), Some("spawn error"));

        let exited = &result["exited_svc"];
        assert_eq!(exited.status, "exited");
        assert_eq!(exited.exit_code, Some(42));
        assert_eq!(exited.stopped_at, Some(600));

        let killed = &result["killed_svc"];
        assert_eq!(killed.status, "killed");
        assert_eq!(killed.signal, Some(9));
        assert_eq!(killed.stopped_at, Some(700));

        let skipped = &result["skipped_svc"];
        assert_eq!(skipped.status, "skipped");
        assert_eq!(skipped.skip_reason.as_deref(), Some("condition false"));
    }

    #[test]
    fn test_read_persisted_status_empty_on_missing_state() {
        let tmp = tempfile::tempdir().unwrap();
        // No state.json written — directory is empty
        let result = read_persisted_status(tmp.path());
        assert!(result.is_empty(), "Should return empty HashMap when state.json is missing");
    }

    #[test]
    fn test_read_persisted_status_empty_on_corrupted_state() {
        let tmp = tempfile::tempdir().unwrap();
        // Write invalid JSON to state.json
        fs::write(tmp.path().join("state.json"), "not valid json {{{").unwrap();
        let result = read_persisted_status(tmp.path());
        assert!(result.is_empty(), "Should return empty HashMap on corrupted state.json");
    }

    #[test]
    fn test_compute_config_hash_matches_expected() {
        use sha2::{Digest, Sha256};

        let path = Path::new("/home/user/project/kepler.yaml");
        let expected = hex::encode(Sha256::digest(path.to_string_lossy().as_bytes()));
        let actual = compute_config_hash(path);
        assert_eq!(actual, expected);

        // Verify determinism
        assert_eq!(compute_config_hash(path), compute_config_hash(path));

        // Different paths produce different hashes
        let other = Path::new("/other/path.yaml");
        assert_ne!(compute_config_hash(path), compute_config_hash(other));
    }

    // =========================================================================
    // Inspect helpers tests
    // =========================================================================

    #[test]
    fn test_truncate_output_map_short_values() {
        let map = HashMap::from([
            ("key1".to_string(), "short".to_string()),
            ("key2".to_string(), "also short".to_string()),
        ]);
        let result = truncate_output_map(map);
        assert_eq!(result["key1"], serde_json::Value::String("short".to_string()));
        assert_eq!(result["key2"], serde_json::Value::String("also short".to_string()));
    }

    #[test]
    fn test_truncate_output_map_long_values() {
        let long_value = "x".repeat(600);
        let map = HashMap::from([
            ("long".to_string(), long_value),
            ("short".to_string(), "ok".to_string()),
        ]);
        let result = truncate_output_map(map);

        // Short value preserved
        assert_eq!(result["short"], serde_json::Value::String("ok".to_string()));

        // Long value truncated at 512 chars + suffix
        let truncated = result["long"].as_str().unwrap();
        assert!(truncated.ends_with("... (truncated)"));
        // 512 chars of content + "... (truncated)" suffix
        assert_eq!(truncated.len(), 512 + "... (truncated)".len());
    }

    #[test]
    fn test_truncate_output_map_exact_boundary() {
        // Exactly 512 chars should NOT be truncated
        let exact = "x".repeat(512);
        let map = HashMap::from([("exact".to_string(), exact.clone())]);
        let result = truncate_output_map(map);
        assert_eq!(result["exact"], serde_json::Value::String(exact));

        // 513 chars should be truncated
        let over = "y".repeat(513);
        let map = HashMap::from([("over".to_string(), over)]);
        let result = truncate_output_map(map);
        let truncated = result["over"].as_str().unwrap();
        assert!(truncated.ends_with("... (truncated)"));
    }

    #[test]
    fn test_build_inspect_service_basic() {
        let tmp = tempfile::tempdir().unwrap();
        let config = kepler_daemon::config::RawServiceConfig::default();
        let info = ServiceInfo {
            status: "running".to_string(),
            pid: Some(1234),
            started_at: Some(1700000000),
            stopped_at: None,
            health_check_failures: 0,
            restart_count: 3,
            exit_code: None,
            signal: None,
            initialized: true,
            skip_reason: None,
            fail_reason: None,
        };

        let result = build_inspect_service("web", Some(&config), Some(&info), tmp.path(), None);

        // Check structure has all three top-level keys
        assert!(result.get("config").is_some());
        assert!(result.get("state").is_some());
        assert!(result.get("outputs").is_some());

        // State should have correct values
        let state = result.get("state").unwrap();
        assert_eq!(state["status"], "running");
        assert_eq!(state["pid"], 1234);
        assert_eq!(state["restart_count"], 3);

        // Outputs should have path, process, hooks
        let outputs = result.get("outputs").unwrap();
        assert!(outputs.get("path").is_some());
        assert!(outputs.get("process").is_some());
        assert!(outputs.get("hooks").is_some());
    }

    #[test]
    fn test_build_inspect_service_with_outputs() {
        let tmp = tempfile::tempdir().unwrap();

        // Write process outputs
        let process_outputs = HashMap::from([
            ("token".to_string(), "abc-123".to_string()),
            ("port".to_string(), "8080".to_string()),
        ]);
        kepler_daemon::outputs::write_process_outputs(tmp.path(), "web", &process_outputs).unwrap();

        // Write hook outputs
        let hook_outputs = HashMap::from([
            ("setup_key".to_string(), "setup_val".to_string()),
        ]);
        kepler_daemon::outputs::write_hook_step_outputs(
            tmp.path(), "web", "pre_start", "step1", &hook_outputs
        ).unwrap();

        let result = build_inspect_service("web", None, None, tmp.path(), None);
        let outputs = result.get("outputs").unwrap();

        // Process outputs
        let process = outputs.get("process").unwrap();
        assert_eq!(process["token"], "abc-123");
        assert_eq!(process["port"], "8080");

        // Hook outputs
        let hooks = outputs.get("hooks").unwrap();
        assert_eq!(hooks["pre_start"]["step1"]["setup_key"], "setup_val");
    }

    #[test]
    fn test_build_inspect_service_truncates_output_values() {
        let tmp = tempfile::tempdir().unwrap();

        let long_value = "z".repeat(600);
        let process_outputs = HashMap::from([
            ("big".to_string(), long_value),
        ]);
        kepler_daemon::outputs::write_process_outputs(tmp.path(), "svc", &process_outputs).unwrap();

        let result = build_inspect_service("svc", None, None, tmp.path(), None);
        let outputs = result.get("outputs").unwrap();
        let big_val = outputs["process"]["big"].as_str().unwrap();
        assert!(big_val.ends_with("... (truncated)"));
        assert!(big_val.len() < 600);
    }

    #[test]
    fn test_build_inspect_service_no_config() {
        let tmp = tempfile::tempdir().unwrap();
        let info = ServiceInfo {
            status: "stopped".to_string(),
            pid: None,
            started_at: None,
            stopped_at: Some(1700000100),
            health_check_failures: 0,
            restart_count: 0,
            exit_code: Some(0),
            signal: None,
            initialized: false,
            skip_reason: None,
            fail_reason: None,
        };

        let result = build_inspect_service("orphan", None, Some(&info), tmp.path(), None);

        // Config should be null when not provided
        assert_eq!(result["config"], serde_json::Value::Null);
        // State should still be present
        assert_eq!(result["state"]["status"], "stopped");
        assert_eq!(result["state"]["exit_code"], 0);
    }

    #[test]
    fn test_build_inspect_service_no_state() {
        let tmp = tempfile::tempdir().unwrap();
        let config = kepler_daemon::config::RawServiceConfig::default();

        let result = build_inspect_service("new_svc", Some(&config), None, tmp.path(), None);

        // State should be null when not provided
        assert_eq!(result["state"], serde_json::Value::Null);
        // Config should still be present (not null)
        assert_ne!(result["config"], serde_json::Value::Null);
    }

    #[test]
    fn test_inspect_from_disk_snapshot() {
        use kepler_daemon::config::KeplerConfig;
        use kepler_daemon::persistence::{ConfigPersistence, ExpandedConfigSnapshot};

        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().to_path_buf();
        let persistence = ConfigPersistence::new(state_dir.clone());

        // Create a config with one service
        let mut services = HashMap::new();
        services.insert("web".to_string(), kepler_daemon::config::RawServiceConfig::default());

        let config = KeplerConfig {
            version: None,
            lua: None,
            kepler: None,
            services,
        };

        let kepler_env = HashMap::from([
            ("PATH".to_string(), "/usr/bin".to_string()),
            ("HOME".to_string(), "/home/user".to_string()),
        ]);

        // Save expanded config snapshot
        let snapshot = ExpandedConfigSnapshot {
            config: config.clone(),
            config_dir: PathBuf::from("/home/user/project"),
            snapshot_time: 1700000000,
            kepler_env: kepler_env.clone(),
            kepler_flags: HashMap::new(),
            owner_uid: Some(1000),
            owner_gid: Some(1000),
            hardening: None,
            service_envs: HashMap::new(),
            service_working_dirs: HashMap::new(),
            permission_ceiling: None,
        };
        persistence.save_expanded_config(&snapshot).unwrap();

        // Save service state
        let mut svc_states = HashMap::new();
        svc_states.insert("web".to_string(), {
            let mut s = make_persisted_service(PersistedServiceStatus::Stopped);
            s.exit_code = Some(0);
            s.stopped_at = Some(1700000100);
            s
        });
        persistence.save_state(&make_state(svc_states)).unwrap();

        // Write some outputs
        let outputs = HashMap::from([("port".to_string(), "3000".to_string())]);
        kepler_daemon::outputs::write_process_outputs(&state_dir, "web", &outputs).unwrap();

        // Simulate what the handler does for the disk fallback path
        let loaded_snapshot = persistence.load_expanded_config().unwrap().unwrap();
        let loaded_config = loaded_snapshot.config;
        let loaded_env = loaded_snapshot.kepler_env;
        let loaded_status = read_persisted_status(&state_dir);

        // Build the inspect JSON
        let mut services_json = serde_json::Map::new();
        for (name, raw_config) in &loaded_config.services {
            let service_data = build_inspect_service(
                name, Some(raw_config), loaded_status.get(name), &state_dir, None,
            );
            services_json.insert(name.clone(), service_data);
        }

        // Verify config round-trips correctly
        assert!(services_json.contains_key("web"));
        let web = &services_json["web"];
        assert_ne!(web["config"], serde_json::Value::Null);
        assert_eq!(web["state"]["status"], "stopped");
        assert_eq!(web["state"]["exit_code"], 0);
        assert_eq!(web["outputs"]["process"]["port"], "3000");

        // Verify environment was preserved
        assert_eq!(loaded_env.get("PATH"), Some(&"/usr/bin".to_string()));
        assert_eq!(loaded_env.get("HOME"), Some(&"/home/user".to_string()));
    }

    #[test]
    fn test_inspect_from_disk_no_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().to_path_buf();
        let persistence = ConfigPersistence::new(state_dir.clone());

        // Only save state, no expanded config snapshot
        let mut svc_states = HashMap::new();
        svc_states.insert("worker".to_string(), {
            let mut s = make_persisted_service(PersistedServiceStatus::Exited);
            s.exit_code = Some(1);
            s
        });
        persistence.save_state(&make_state(svc_states)).unwrap();

        // Load snapshot (should be None)
        let snapshot = persistence.load_expanded_config().ok().flatten();
        assert!(snapshot.is_none(), "No snapshot should exist");

        // Status should still be readable from disk
        let status = read_persisted_status(&state_dir);
        assert_eq!(status["worker"].status, "exited");
        assert_eq!(status["worker"].exit_code, Some(1));

        // Build inspect for services found only in status (no config)
        let service_data = build_inspect_service(
            "worker", None, status.get("worker"), &state_dir, None,
        );
        assert_eq!(service_data["config"], serde_json::Value::Null);
        assert_eq!(service_data["state"]["status"], "exited");
    }

    #[test]
    fn test_inspect_empty_outputs() {
        let tmp = tempfile::tempdir().unwrap();

        let result = build_inspect_service("svc", None, None, tmp.path(), None);
        let outputs = result.get("outputs").unwrap();

        // Empty but present
        assert_eq!(outputs["process"], serde_json::json!({}));
        assert_eq!(outputs["hooks"], serde_json::json!({}));
    }

    #[test]
    fn test_inspect_service_resolved_environment() {
        let tmp = tempfile::tempdir().unwrap();

        // Without resolved_env, no environment field in service object
        let result = build_inspect_service("svc", None, None, tmp.path(), None);
        assert!(result.get("environment").is_none(), "no environment when resolved_env is None");

        // With resolved_env, environment field is present
        let mut env = HashMap::new();
        env.insert("FOO".to_string(), "bar".to_string());
        let result = build_inspect_service("svc", None, None, tmp.path(), Some(&env));
        let env_val = result.get("environment").expect("environment should be present");
        assert_eq!(env_val["FOO"], "bar");
    }

    #[test]
    fn test_inspect_service_config_always_includes_raw_environment() {
        use kepler_daemon::config::{RawServiceConfig, ConfigValue, EnvironmentEntries};

        let tmp = tempfile::tempdir().unwrap();
        let mut config = RawServiceConfig::default();
        config.environment = ConfigValue::Static(EnvironmentEntries(vec![
            ConfigValue::Static("FOO=bar".to_string()),
        ]));

        // Config environment is always present (even without resolved_env)
        let result = build_inspect_service("svc", Some(&config), None, tmp.path(), None);
        let config_val = result.get("config").unwrap();
        assert!(config_val.get("environment").is_some(), "config.environment should always be present");
    }

    // =========================================================================
    // check_unloaded_config_acl tests
    // =========================================================================

    fn new_acl_cache() -> UnloadedAclCache {
        Arc::new(DashMap::new())
    }

    /// Helper to save a state.json with a given owner_uid.
    fn save_state_with_owner(state_dir: &Path, owner_uid: Option<u32>) {
        let persistence = ConfigPersistence::new(state_dir.to_path_buf());
        let state = PersistedConfigState {
            services: HashMap::new(),
            config_initialized: true,
            snapshot_time: 1000,
            owner_uid,
        };
        persistence.save_state(&state).unwrap();
    }

    /// Helper to write a raw config.yaml with optional ACL (simulates the config copy).
    fn save_raw_config_with_acl(state_dir: &Path, acl: Option<kepler_daemon::config::AclConfig>) {
        use kepler_daemon::config::{KeplerConfig, KeplerGlobalConfig};

        let kepler = Some(KeplerGlobalConfig {
            default_inherit_env: None,
            logs: None,
            timeout: None,
            output_max_size: None,
            autostart: Default::default(),
            storage: Default::default(),
            acl,
            monitor: None,
            services: None,
        });
        let config = KeplerConfig {
            version: None,
            lua: None,
            kepler,
            services: HashMap::new(),
        };
        let yaml = serde_yaml::to_string(&config).unwrap();
        std::fs::write(state_dir.join("config.yaml"), yaml).unwrap();
    }

    #[tokio::test]
    async fn test_check_unloaded_config_acl_owner_bypass() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        let cache = new_acl_cache();
        save_state_with_owner(state_dir, Some(1000));
        save_raw_config_with_acl(state_dir, None);

        let auth = kepler_daemon::auth::AuthContext::Group { uid: 1000, gid: 1000 };
        let req = Request::Status { config_path: Some("/test".into()) };
        assert!(check_unloaded_config_acl(&auth, state_dir, &req, &cache).await.is_ok());
    }

    #[tokio::test]
    async fn test_check_unloaded_config_acl_non_owner_no_acl_denied() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        let cache = new_acl_cache();
        save_state_with_owner(state_dir, Some(1000));
        save_raw_config_with_acl(state_dir, None);

        let auth = kepler_daemon::auth::AuthContext::Group { uid: 2000, gid: 2000 };
        let req = Request::Status { config_path: Some("/test".into()) };
        assert!(check_unloaded_config_acl(&auth, state_dir, &req, &cache).await.is_err());
    }

    #[tokio::test]
    async fn test_check_unloaded_config_acl_non_owner_with_acl_allowed() {
        use kepler_daemon::config::{AclConfig, AclRule};

        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        let cache = new_acl_cache();
        save_state_with_owner(state_dir, Some(1000));

        let acl = AclConfig {
            lua: None,
            aliases: HashMap::new(),
            users: HashMap::from([(
                "2000".to_string(),
                AclRule { allow: vec!["status".to_string()], authorize: None },
            )]),
            groups: HashMap::new(),
        };
        save_raw_config_with_acl(state_dir, Some(acl));

        let auth = kepler_daemon::auth::AuthContext::Group { uid: 2000, gid: 2000 };
        let req = Request::Status { config_path: Some("/test".into()) };
        assert!(check_unloaded_config_acl(&auth, state_dir, &req, &cache).await.is_ok());
    }

    #[tokio::test]
    async fn test_check_unloaded_config_acl_non_owner_with_acl_denied() {
        use kepler_daemon::config::{AclConfig, AclRule};

        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        let cache = new_acl_cache();
        save_state_with_owner(state_dir, Some(1000));

        // ACL grants only status, but user needs start
        let acl = AclConfig {
            lua: None,
            aliases: HashMap::new(),
            users: HashMap::from([(
                "2000".to_string(),
                AclRule { allow: vec!["status".to_string()], authorize: None },
            )]),
            groups: HashMap::new(),
        };
        save_raw_config_with_acl(state_dir, Some(acl));

        let auth = kepler_daemon::auth::AuthContext::Group { uid: 2000, gid: 2000 };
        let req = Request::Start {
            config_path: "/test".into(),
            services: vec![],
            sys_env: None,
            no_deps: false,
            override_envs: None,
            hardening: None,
            follow: false,
            define_flags: None,
        };
        assert!(check_unloaded_config_acl(&auth, state_dir, &req, &cache).await.is_err());
    }

    #[tokio::test]
    async fn test_check_unloaded_config_acl_root_bypass() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        let cache = new_acl_cache();
        save_state_with_owner(state_dir, Some(1000));
        // No config.yaml needed — root bypasses before config is read

        let auth = kepler_daemon::auth::AuthContext::Root { uid: 0, gid: 0 };
        let req = Request::Start {
            config_path: "/test".into(),
            services: vec![],
            sys_env: None,
            no_deps: false,
            override_envs: None,
            hardening: None,
            follow: false,
            define_flags: None,
        };
        assert!(check_unloaded_config_acl(&auth, state_dir, &req, &cache).await.is_ok());
    }

    #[tokio::test]
    async fn test_check_unloaded_config_acl_missing_config_yaml_denies_non_owner() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        let cache = new_acl_cache();
        save_state_with_owner(state_dir, Some(1000));
        // No config.yaml — should deny for non-owner (no ACL available)

        let auth = kepler_daemon::auth::AuthContext::Group { uid: 2000, gid: 2000 };
        let req = Request::Status { config_path: Some("/test".into()) };
        let result = check_unloaded_config_acl(&auth, state_dir, &req, &cache).await;
        assert!(result.is_err());
    }

    // =========================================================================
    // Token ∩ ACL intersection tests (Issue #4)
    // =========================================================================

    /// Helper to create a Token AuthContext with the given rights.
    fn make_token_auth(uid: u32, gid: u32, rights: &[&str]) -> kepler_daemon::auth::AuthContext {
        use kepler_daemon::token_store::TokenContext;
        use kepler_daemon::hardening::HardeningLevel;
        let allow: Vec<String> = rights.iter().map(|s| s.to_string()).collect();
        let expanded = kepler_daemon::permissions::expand_allow(&allow, &std::collections::HashMap::new()).unwrap();
        kepler_daemon::auth::AuthContext::Token {
            uid,
            gid,
            ctx: std::sync::Arc::new(TokenContext {
                allow: expanded,
                max_hardening: HardeningLevel::None,
                service: "test".to_string(),
                config_path: "/test".into(),
                authorizer: None,
            }),
        }
    }

    #[tokio::test]
    async fn token_acl_intersection_narrows_scopes() {
        use kepler_daemon::config::{AclConfig, AclRule};

        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        let cache = new_acl_cache();
        save_state_with_owner(state_dir, Some(1000));

        // ACL grants status + logs
        let acl = AclConfig {
            lua: None,
            aliases: HashMap::new(),
            users: HashMap::from([(
                "2000".to_string(),
                AclRule { allow: vec!["status".to_string(), "logs".to_string()], authorize: None },
            )]),
            groups: HashMap::new(),
        };
        save_raw_config_with_acl(state_dir, Some(acl));

        // Token has start + status
        let auth = make_token_auth(2000, 2000, &["start", "status"]);

        // Intersection = {status} → Start denied, Status allowed
        let start_req = Request::Start {
            config_path: "/test".into(),
            services: vec![],
            sys_env: None,
            no_deps: false,
            override_envs: None,
            hardening: None,
            follow: false,
            define_flags: None,
        };
        assert!(check_unloaded_config_acl(&auth, state_dir, &start_req, &cache).await.is_err());

        let status_req = Request::Status { config_path: Some("/test".into()) };
        assert!(check_unloaded_config_acl(&auth, state_dir, &status_req, &cache).await.is_ok());
    }

    #[tokio::test]
    async fn token_acl_wildcard_acl_narrows_token() {
        use kepler_daemon::config::{AclConfig, AclRule};

        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        let cache = new_acl_cache();
        save_state_with_owner(state_dir, Some(1000));

        // ACL grants all
        let acl = AclConfig {
            lua: None,
            aliases: HashMap::new(),
            users: HashMap::from([(
                "2000".to_string(),
                AclRule { allow: vec!["all".to_string()], authorize: None },
            )]),
            groups: HashMap::new(),
        };
        save_raw_config_with_acl(state_dir, Some(acl));

        // Token has only start
        let auth = make_token_auth(2000, 2000, &["start"]);

        // Start allowed (in intersection)
        let start_req = Request::Start {
            config_path: "/test".into(),
            services: vec![],
            sys_env: None,
            no_deps: false,
            override_envs: None,
            hardening: None,
            follow: false,
            define_flags: None,
        };
        assert!(check_unloaded_config_acl(&auth, state_dir, &start_req, &cache).await.is_ok());

        // Status denied (not in token)
        let status_req = Request::Status { config_path: Some("/test".into()) };
        assert!(check_unloaded_config_acl(&auth, state_dir, &status_req, &cache).await.is_err());
    }

    #[tokio::test]
    async fn token_acl_wildcard_token_narrows_to_acl() {
        use kepler_daemon::config::{AclConfig, AclRule};

        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        let cache = new_acl_cache();
        save_state_with_owner(state_dir, Some(1000));

        // ACL grants only status
        let acl = AclConfig {
            lua: None,
            aliases: HashMap::new(),
            users: HashMap::from([(
                "2000".to_string(),
                AclRule { allow: vec!["status".to_string()], authorize: None },
            )]),
            groups: HashMap::new(),
        };
        save_raw_config_with_acl(state_dir, Some(acl));

        // Token has all (everything)
        let auth = make_token_auth(2000, 2000, &["all"]);

        // Status allowed (in ACL)
        let status_req = Request::Status { config_path: Some("/test".into()) };
        assert!(check_unloaded_config_acl(&auth, state_dir, &status_req, &cache).await.is_ok());

        // Start denied (not in ACL)
        let start_req = Request::Start {
            config_path: "/test".into(),
            services: vec![],
            sys_env: None,
            no_deps: false,
            override_envs: None,
            hardening: None,
            follow: false,
            define_flags: None,
        };
        assert!(check_unloaded_config_acl(&auth, state_dir, &start_req, &cache).await.is_err());
    }

    #[tokio::test]
    async fn token_acl_empty_intersection_denies() {
        use kepler_daemon::config::{AclConfig, AclRule};

        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        let cache = new_acl_cache();
        save_state_with_owner(state_dir, Some(1000));

        // ACL grants only status
        let acl = AclConfig {
            lua: None,
            aliases: HashMap::new(),
            users: HashMap::from([(
                "2000".to_string(),
                AclRule { allow: vec!["status".to_string()], authorize: None },
            )]),
            groups: HashMap::new(),
        };
        save_raw_config_with_acl(state_dir, Some(acl));

        // Token has only start → no overlap
        let auth = make_token_auth(2000, 2000, &["start"]);

        let start_req = Request::Start {
            config_path: "/test".into(),
            services: vec![],
            sys_env: None,
            no_deps: false,
            override_envs: None,
            hardening: None,
            follow: false,
            define_flags: None,
        };
        assert!(check_unloaded_config_acl(&auth, state_dir, &start_req, &cache).await.is_err());

        let status_req = Request::Status { config_path: Some("/test".into()) };
        assert!(check_unloaded_config_acl(&auth, state_dir, &status_req, &cache).await.is_err());
    }

    #[tokio::test]
    async fn token_root_uid_bypasses_acl() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        let cache = new_acl_cache();
        save_state_with_owner(state_dir, Some(1000));
        save_raw_config_with_acl(state_dir, None); // No ACL

        // Root (uid 0) with token → effective = token.allow (ACL implicit *)
        let auth = make_token_auth(0, 0, &["start"]);

        let start_req = Request::Start {
            config_path: "/test".into(),
            services: vec![],
            sys_env: None,
            no_deps: false,
            override_envs: None,
            hardening: None,
            follow: false,
            define_flags: None,
        };
        assert!(check_unloaded_config_acl(&auth, state_dir, &start_req, &cache).await.is_ok());
    }

    #[tokio::test]
    async fn token_owner_uid_bypasses_acl() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        let cache = new_acl_cache();
        save_state_with_owner(state_dir, Some(1000));
        save_raw_config_with_acl(state_dir, None); // No ACL

        // Owner (uid 1000) with token → effective = token.allow (ACL implicit *)
        let auth = make_token_auth(1000, 1000, &["start", "status"]);

        let start_req = Request::Start {
            config_path: "/test".into(),
            services: vec![],
            sys_env: None,
            no_deps: false,
            override_envs: None,
            hardening: None,
            follow: false,
            define_flags: None,
        };
        assert!(check_unloaded_config_acl(&auth, state_dir, &start_req, &cache).await.is_ok());

        let status_req = Request::Status { config_path: Some("/test".into()) };
        assert!(check_unloaded_config_acl(&auth, state_dir, &status_req, &cache).await.is_ok());
    }

    // =========================================================================
    // can_read_config Token bearer tests (Issue #11)
    // These test through check_unloaded_config_acl with Status requests.
    // =========================================================================

    #[tokio::test]
    async fn can_read_config_token_owner_with_status_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        let cache = new_acl_cache();
        save_state_with_owner(state_dir, Some(1000));
        save_raw_config_with_acl(state_dir, None);

        // Owner with status → allowed
        let auth = make_token_auth(1000, 1000, &["status"]);
        let req = Request::Status { config_path: Some("/test".into()) };
        assert!(check_unloaded_config_acl(&auth, state_dir, &req, &cache).await.is_ok());
    }

    #[tokio::test]
    async fn can_read_config_token_owner_without_status_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        let cache = new_acl_cache();
        save_state_with_owner(state_dir, Some(1000));
        save_raw_config_with_acl(state_dir, None);

        // Owner without status → denied (token restricts even owners)
        let auth = make_token_auth(1000, 1000, &["start"]);
        let req = Request::Status { config_path: Some("/test".into()) };
        assert!(check_unloaded_config_acl(&auth, state_dir, &req, &cache).await.is_err());
    }

    #[tokio::test]
    async fn can_read_config_token_non_owner_with_acl() {
        use kepler_daemon::config::{AclConfig, AclRule};

        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        let cache = new_acl_cache();
        save_state_with_owner(state_dir, Some(1000));

        let acl = AclConfig {
            lua: None,
            aliases: HashMap::new(),
            users: HashMap::from([(
                "2000".to_string(),
                AclRule { allow: vec!["status".to_string()], authorize: None },
            )]),
            groups: HashMap::new(),
        };
        save_raw_config_with_acl(state_dir, Some(acl));

        // Non-owner with status in token and matching ACL → allowed
        let auth = make_token_auth(2000, 2000, &["status"]);
        let req = Request::Status { config_path: Some("/test".into()) };
        assert!(check_unloaded_config_acl(&auth, state_dir, &req, &cache).await.is_ok());
    }

    #[tokio::test]
    async fn can_read_config_token_non_owner_no_acl() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        let cache = new_acl_cache();
        save_state_with_owner(state_dir, Some(1000));
        save_raw_config_with_acl(state_dir, None); // No ACL

        // Non-owner with status in token but no ACL → denied
        let auth = make_token_auth(2000, 2000, &["status"]);
        let req = Request::Status { config_path: Some("/test".into()) };
        assert!(check_unloaded_config_acl(&auth, state_dir, &req, &cache).await.is_err());
    }

    // =========================================================================
    // Missing tests from review (N-2 cross-config isolation, E-6, S-1)
    // =========================================================================

    #[tokio::test]
    async fn token_cross_config_isolation() {
        use kepler_daemon::config::{AclConfig, AclRule};

        // Config A: owner 1000, ACL grants uid 2000 start
        let tmp_a = tempfile::tempdir().unwrap();
        let state_dir_a = tmp_a.path();
        let cache = new_acl_cache();
        save_state_with_owner(state_dir_a, Some(1000));

        let acl_a = AclConfig {
            lua: None,
            aliases: HashMap::new(),
            users: HashMap::from([(
                "2000".to_string(),
                AclRule { allow: vec!["start".to_string()], authorize: None },
            )]),
            groups: HashMap::new(),
        };
        save_raw_config_with_acl(state_dir_a, Some(acl_a));

        // Config B: owner 3000, no ACL for uid 2000
        let tmp_b = tempfile::tempdir().unwrap();
        let state_dir_b = tmp_b.path();
        save_state_with_owner(state_dir_b, Some(3000));
        save_raw_config_with_acl(state_dir_b, None);

        // Token registered for config A's path
        let auth = make_token_auth(2000, 2000, &["start"]);

        let start_req = Request::Start {
            config_path: "/test".into(),
            services: vec![],
            sys_env: None,
            no_deps: false,
            override_envs: None,
            hardening: None,
            follow: false,
            define_flags: None,
        };

        // Token with ACL for config A → allowed
        assert!(check_unloaded_config_acl(&auth, state_dir_a, &start_req, &cache).await.is_ok());

        // Same token against config B → denied (no ACL match, not owner)
        assert!(check_unloaded_config_acl(&auth, state_dir_b, &start_req, &cache).await.is_err());
    }

    #[tokio::test]
    async fn token_global_status_denied_without_acl() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        let cache = new_acl_cache();
        save_state_with_owner(state_dir, Some(1000));
        save_raw_config_with_acl(state_dir, None);

        // Non-owner token without ACL: even scope-less requests are denied
        // because the Token path requires ACL for non-root non-owner users.
        // Filtering for global status happens in can_read_config, not here.
        let auth = make_token_auth(2000, 2000, &["start"]);
        let req = Request::Status { config_path: None };
        assert!(check_unloaded_config_acl(&auth, state_dir, &req, &cache).await.is_err());
    }

    #[tokio::test]
    async fn group_global_status_always_allowed() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        let cache = new_acl_cache();
        save_state_with_owner(state_dir, Some(1000));
        save_raw_config_with_acl(state_dir, None);

        // Group auth: global status (scope-less) is allowed even for non-owners
        let auth = kepler_daemon::auth::AuthContext::Group { uid: 2000, gid: 2000 };
        let req = Request::Status { config_path: None };
        assert!(check_unloaded_config_acl(&auth, state_dir, &req, &cache).await.is_ok());
    }

    #[tokio::test]
    async fn token_per_config_status_denied_without_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        let cache = new_acl_cache();
        save_state_with_owner(state_dir, Some(1000));
        save_raw_config_with_acl(state_dir, None);

        // Non-owner token without status right
        let auth = make_token_auth(2000, 2000, &["start"]);

        // Per-config status requires status right
        let req = Request::Status { config_path: Some("/test".into()) };
        assert!(check_unloaded_config_acl(&auth, state_dir, &req, &cache).await.is_err());
    }

    #[tokio::test]
    async fn token_subscribe_requires_subscribe_right() {
        use kepler_daemon::config::{AclConfig, AclRule};

        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        let cache = new_acl_cache();
        save_state_with_owner(state_dir, Some(1000));

        // ACL gives status only
        let acl = AclConfig {
            lua: None,
            aliases: HashMap::new(),
            users: HashMap::from([(
                "2000".to_string(),
                AclRule { allow: vec!["status".to_string()], authorize: None },
            )]),
            groups: HashMap::new(),
        };
        save_raw_config_with_acl(state_dir, Some(acl));

        // Token with status only → Subscribe denied (requires "subscribe" right)
        let auth = make_token_auth(2000, 2000, &["status"]);
        let req = Request::Subscribe {
            config_path: "/test".into(),
            services: None,
        };
        assert!(check_unloaded_config_acl(&auth, state_dir, &req, &cache).await.is_err());
    }

    #[tokio::test]
    async fn token_subscribe_allowed_with_subscribe_right() {
        use kepler_daemon::config::{AclConfig, AclRule};

        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        let cache = new_acl_cache();
        save_state_with_owner(state_dir, Some(1000));

        // ACL gives subscribe right
        let acl = AclConfig {
            lua: None,
            aliases: HashMap::new(),
            users: HashMap::from([(
                "2000".to_string(),
                AclRule { allow: vec!["subscribe".to_string()], authorize: None },
            )]),
            groups: HashMap::new(),
        };
        save_raw_config_with_acl(state_dir, Some(acl));

        // Token with subscribe right → Subscribe allowed
        let auth = make_token_auth(2000, 2000, &["subscribe"]);
        let req = Request::Subscribe {
            config_path: "/test".into(),
            services: None,
        };
        assert!(check_unloaded_config_acl(&auth, state_dir, &req, &cache).await.is_ok());
    }
}

