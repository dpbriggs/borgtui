//! Backup provider backed by the [`lorentz`] library.
//!
//! The lorentz library is fully synchronous (it uses std threads and never
//! depends on tokio), so every operation here runs inside
//! `tokio::task::spawn_blocking` and progress is forwarded into the
//! `CommandResponseSender` with `blocking_send`.
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

use anyhow::{anyhow, Context};
use async_trait::async_trait;
use tokio::sync::Semaphore;

use crate::{
    borgtui::CommandResponse,
    profiles::{Passphrase, PruneOptions, Repository, RepositoryOptions},
    types::{
        send_check_complete, send_error, send_info, take_repo_lock, Archive, BackupCreateProgress,
        BackupCreationProgress, BorgResult, CommandResponseSender, RepositoryArchives,
    },
};

use super::backup_provider::BackupProvider;

const LOGGING_THROTTLE_TIME: Duration = Duration::from_millis(40);
/// How long `mount` waits for the mountpoint to become a mounted filesystem
/// before giving up on saying so. Opening the repository comes first and
/// includes the passphrase KDF, which is deliberately slow, so this is
/// generous; a failure is reported the moment the mount thread returns.
const MOUNT_READINESS_TIMEOUT: Duration = Duration::from_secs(60);
/// How often `mount` looks for the mountpoint to have come up.
const MOUNT_READINESS_POLL: Duration = Duration::from_millis(50);

const LORENTZ_PASSPHRASE_REQUIRED: &str = "Lorentz repositories require a password! Please check your configuration using `borgtui config-path`";

pub(crate) struct LorentzProvider;

/// Signal wiring shared by every lorentz mount in this process.
///
/// A lorentz mount is served in-process on a blocking thread (the library
/// has no daemon), so a foreground `borgtui mount` lives exactly as long as
/// that thread. Without this, Ctrl-C killed the process with the FUSE
/// session still open, which leaves the mountpoint as a dead endpoint
/// ("Transport endpoint is not connected") until `fusermount3 -u`.
///
/// While at least one mount is live, SIGINT and SIGTERM set the cancel flag
/// that `lorentz::mount::mount` polls: the mount is torn down cleanly, the
/// thread returns and the process exits normally. A second signal while the
/// mounts are still winding down terminates the process the old way (exit
/// 130 / 143), so an impatient user is never trapped. With no mount live the
/// signals keep their default effect, so the TUI and every other command
/// still die on SIGTERM as before.
///
/// The handlers are plain OS signal handlers (`signal_hook::flag`) rather
/// than `tokio::signal`, deliberately: by the time Ctrl-C arrives at a
/// foreground `borgtui mount`, `main` has already left `block_on` and is
/// waiting in the runtime's drop for the mount thread — the async scheduler
/// is gone, and a tokio task would never see the signal.
struct MountSignals {
    /// Set by the first SIGINT/SIGTERM while a mount is live; every live
    /// mount shares it as its cancel flag.
    cancel: Arc<AtomicBool>,
    /// True while no lorentz mount is live: the signals then terminate the
    /// process exactly as they would with no handler installed.
    idle: Arc<AtomicBool>,
    /// Number of live mounts (see [`MountGuard`]).
    live: AtomicUsize,
}

/// A live lorentz mount, for [`MountSignals`]' accounting. Held on the mount
/// thread from before `open` until `lorentz::mount::mount` returns.
struct MountGuard(&'static MountSignals);

impl MountSignals {
    /// The process-wide instance, installing the handlers on first use.
    fn get() -> BorgResult<&'static MountSignals> {
        static SIGNALS: OnceLock<std::io::Result<MountSignals>> = OnceLock::new();
        match SIGNALS.get_or_init(MountSignals::install) {
            Ok(signals) => Ok(signals),
            Err(e) => Err(anyhow!("Failed to install the signal handlers that unmount on Ctrl-C: {e}")),
        }
    }

    fn install() -> std::io::Result<MountSignals> {
        use signal_hook::consts::{SIGINT, SIGTERM};
        let cancel = Arc::new(AtomicBool::new(false));
        let idle = Arc::new(AtomicBool::new(true));
        for (signal, exit_code) in [(SIGINT, 130), (SIGTERM, 143)] {
            // signal-hook runs the actions for a signal in registration
            // order, and none of them "consumes" the signal, so the order
            // here is the whole logic:
            // 1. no mount live: behave as if no handler were installed;
            signal_hook::flag::register_conditional_default(signal, Arc::clone(&idle))?;
            // 2. already cancelling (a second Ctrl-C): give up and exit;
            signal_hook::flag::register_conditional_shutdown(
                signal,
                exit_code,
                Arc::clone(&cancel),
            )?;
            // 3. otherwise: ask the live mounts to unmount.
            signal_hook::flag::register(signal, Arc::clone(&cancel))?;
        }
        Ok(MountSignals {
            cancel,
            idle,
            live: AtomicUsize::new(0),
        })
    }

    /// Account for a mount that is about to start. Returns the guard that
    /// ends it, and the cancel flag to hand to `lorentz::mount::mount`.
    fn begin_mount(&'static self) -> (MountGuard, Arc<AtomicBool>) {
        if self.live.fetch_add(1, Ordering::SeqCst) == 0 {
            // First live mount. A cancel left over from an earlier mount in
            // this process must not unmount this one straight away, so
            // clear it *before* handing the signals over: a signal landing
            // between the two stores still terminates, one landing after
            // them cancels, and none is lost.
            self.cancel.store(false, Ordering::SeqCst);
            self.idle.store(false, Ordering::SeqCst);
        }
        (MountGuard(self), Arc::clone(&self.cancel))
    }
}

impl Drop for MountGuard {
    fn drop(&mut self) {
        if self.0.live.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.idle.store(true, Ordering::SeqCst);
        }
    }
}

fn lorentz_passphrase(passphrase: Option<Passphrase>) -> BorgResult<lorentz::SecretString> {
    let passphrase = passphrase.ok_or_else(|| anyhow!(LORENTZ_PASSPHRASE_REQUIRED))?;
    Ok(lorentz::SecretString::from(passphrase.inner()))
}

fn passphrase_from_repo(repo: &Repository) -> BorgResult<lorentz::SecretString> {
    lorentz_passphrase(repo.get_passphrase()?)
}

/// Open a lorentz repository. Must be called from a blocking context.
///
/// Anything non-fatal lorentz noticed while opening — an index segment it
/// had to skip, a document it recovered from its `.bak` mirror — goes to
/// `progress` as a warning (lorentz DESIGN.md §20): the repository opened,
/// but it is not as healthy as a silent open would suggest.
fn open_repo(
    repo_loc: &str,
    passphrase: lorentz::SecretString,
    progress: &(dyn Fn(lorentz::Progress) + Sync),
) -> BorgResult<lorentz::Repository> {
    let repo = lorentz::Repository::open(Path::new(repo_loc), passphrase)
        .map_err(anyhow::Error::new)
        .with_context(|| format!("Failed to open lorentz repository {repo_loc}"))?;
    for warning in repo.open_warnings() {
        progress(lorentz::Progress::Warning(warning.clone()));
    }
    Ok(repo)
}

/// Forward the documents lorentz had to read from their `.bak` mirror
/// since the last call — the repository is down to its last copy of each
/// (lorentz DESIGN.md §20). Operations that take a progress sink forward
/// their own; this catches the ones raised by calls that have none
/// (`snapshots_checked`, `forget`, …), so it is called after every
/// operation.
fn forward_degraded(repo: &lorentz::Repository, progress: &(dyn Fn(lorentz::Progress) + Sync)) {
    for warning in repo.take_degraded_warnings() {
        progress(lorentz::Progress::Warning(warning));
    }
}

/// A progress sink that collects warnings and logs everything else, for
/// operations with no command-response channel of their own.
fn collect_warnings(repo_loc: &str, warnings: &Mutex<Vec<String>>, progress: lorentz::Progress) {
    match progress {
        lorentz::Progress::Warning(message) => {
            tracing::warn!("lorentz {repo_loc}: {message}");
            warnings
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(message);
        }
        lorentz::Progress::Message(message) => tracing::info!("lorentz {repo_loc}: {message}"),
        _ => {}
    }
}

/// Forward `lorentz::Progress` events into borgtui's command response channel.
///
/// The returned closure is called from lorentz' worker threads, so it uses
/// `blocking_send`. Backup progress is throttled; warnings and messages are
/// always forwarded.
fn progress_forwarder(
    sender: CommandResponseSender,
    repo_loc: String,
) -> impl Fn(lorentz::Progress) + Sync + Send {
    let last_update = Mutex::new(Instant::now() - LOGGING_THROTTLE_TIME);
    move |progress| {
        let msg = match progress {
            lorentz::Progress::Backup {
                files,
                bytes_total,
                bytes_stored,
                current,
                ..
            } => {
                {
                    let mut last_update = match last_update.lock() {
                        Ok(last_update) => last_update,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    if last_update.elapsed() < LOGGING_THROTTLE_TIME {
                        return;
                    }
                    *last_update = Instant::now();
                }
                CommandResponse::CreateProgress(BackupCreateProgress {
                    repository: repo_loc.clone(),
                    create_progress: BackupCreationProgress::InProgress {
                        original_size: bytes_total,
                        compressed_size: bytes_stored,
                        deduplicated_size: bytes_stored,
                        num_files: files,
                        current_path: current,
                    },
                })
            }
            lorentz::Progress::Warning(message) => {
                CommandResponse::Error(format!("[{repo_loc}] {message}"))
            }
            lorentz::Progress::Message(message) => {
                CommandResponse::Info(format!("[{repo_loc}] {message}"))
            }
            // Restore/Check/Gc progress isn't surfaced by borgtui yet.
            _ => return,
        };
        if let Err(e) = sender.blocking_send(msg) {
            tracing::error!("Failed to send lorentz progress: {e}");
        }
    }
}

/// Forward `lorentz::Progress` as check progress messages.
fn check_progress_forwarder(
    sender: CommandResponseSender,
    repo_loc: String,
) -> impl Fn(lorentz::Progress) + Sync + Send {
    let last_update = Mutex::new(Instant::now() - LOGGING_THROTTLE_TIME);
    move |progress| {
        let message = match progress {
            lorentz::Progress::Check {
                chunks_checked,
                chunks_total,
                errors,
            } => {
                {
                    let mut last_update = match last_update.lock() {
                        Ok(last_update) => last_update,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    if last_update.elapsed() < LOGGING_THROTTLE_TIME {
                        return;
                    }
                    *last_update = Instant::now();
                }
                format!("Checked {chunks_checked} / {chunks_total} chunks ({errors} errors)")
            }
            lorentz::Progress::Gc {
                phase,
                done,
                total,
            } => format!("{phase}: {done} / {total}"),
            lorentz::Progress::Warning(message) | lorentz::Progress::Message(message) => message,
            _ => return,
        };
        let msg = CommandResponse::CheckProgress(crate::types::CheckProgress::new(
            repo_loc.clone(),
            message,
        ));
        if let Err(e) = sender.blocking_send(msg) {
            tracing::error!("Failed to send lorentz check progress: {e}");
        }
    }
}

/// The profile's retention rules as the policy lorentz applies.
///
/// One place for both the `prune` action and the maintenance pass after
/// every backup, so the two can never disagree about what the profile
/// means.
fn keep_policy(prune_options: &PruneOptions) -> lorentz::policy::KeepPolicy {
    lorentz::policy::KeepPolicy {
        daily: Some(u32::from(prune_options.keep_daily.get())),
        weekly: Some(u32::from(prune_options.keep_weekly.get())),
        monthly: Some(u32::from(prune_options.keep_monthly.get())),
        yearly: Some(u32::from(prune_options.keep_yearly.get())),
        ..Default::default()
    }
}

/// The same rules in the form `config.json` stores, for
/// `Repository::set_retention`.
fn retention_config(prune_options: &PruneOptions) -> lorentz::store::RetentionConfig {
    let policy = keep_policy(prune_options);
    lorentz::store::RetentionConfig {
        keep_daily: policy.daily,
        keep_weekly: policy.weekly,
        keep_monthly: policy.monthly,
        keep_yearly: policy.yearly,
        ..Default::default()
    }
}

/// Whether `path` is the root of a mounted filesystem: its device differs
/// from its parent's. `Ok(false)` while nothing is mounted there yet; the
/// error is a `stat` failure on either path.
fn is_mountpoint(path: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let Some(parent) = path.parent() else {
        // The filesystem root is always a mountpoint.
        return Ok(true);
    };
    Ok(std::fs::metadata(path)?.dev() != std::fs::metadata(parent)?.dev())
}

/// Convert a snapshot's nanosecond timestamp into a `NaiveDateTime` in
/// **local** time, which is what the borg backend reports (borg's `start`
/// is a local wall-clock time) and what the archive table shows without
/// any zone: a snapshot taken at 21:00 must not be listed at 19:00.
fn creation_date(time_ns: i64) -> chrono::NaiveDateTime {
    chrono::DateTime::from_timestamp(
        time_ns.div_euclid(1_000_000_000),
        time_ns.rem_euclid(1_000_000_000) as u32,
    )
    .unwrap_or_default()
    .with_timezone(&chrono::Local)
    .naive_local()
}

impl LorentzProvider {
    /// Run `check` (optionally repairing) and report the outcome.
    async fn check_inner(
        &self,
        repo: &Repository,
        repair: bool,
        progress_channel: CommandResponseSender,
    ) -> BorgResult<bool> {
        take_repo_lock!(progress_channel, repo);
        let repo_loc = repo.path();
        let passphrase = passphrase_from_repo(repo)?;
        let progress = check_progress_forwarder(progress_channel.clone(), repo_loc.clone());

        let repo_loc_clone = repo_loc.clone();
        let report = tokio::task::spawn_blocking(move || {
            let lorentz_repo = open_repo(&repo_loc_clone, passphrase, &progress)?;
            let report = lorentz_repo
                .check(
                    lorentz::CheckOptions {
                        repair,
                        ..Default::default()
                    },
                    &progress,
                )
                .map_err(anyhow::Error::new)
                .with_context(|| format!("Failed to check lorentz repository {repo_loc_clone}"));
            forward_degraded(&lorentz_repo, &progress);
            report
        })
        .await?;

        match report {
            Ok(report) => {
                // The library's presenter, not a string synthesised here:
                // it already names every category of problem the report can
                // carry (including the ones this counted by hand and the
                // ones it silently dropped, such as divergent snapshot
                // copies) and it is the same text `lorentz check` prints.
                let error = if report.is_ok() {
                    None
                } else {
                    Some(lorentz::report::summary_lines(&report).join("; "))
                };
                let is_ok = error.is_none();
                send_check_complete!(progress_channel, repo_loc, error);
                Ok(is_ok)
            }
            Err(e) => {
                send_check_complete!(progress_channel, repo_loc, Some(e.to_string()));
                Err(e)
            }
        }
    }
}

#[async_trait]
impl BackupProvider for LorentzProvider {
    async fn create_backup(
        &self,
        archive_name: String,
        backup_paths: &[PathBuf],
        exclude_patterns: &[String],
        exclude_caches: bool,
        repo: Repository,
        progress_channel: CommandResponseSender,
        completion_semaphore: Arc<Semaphore>,
        prune_options: PruneOptions,
    ) -> BorgResult<()> {
        let passphrase = passphrase_from_repo(&repo)?;
        let repo_loc = repo.path();
        let paths = backup_paths.to_vec();
        let excludes = exclude_patterns.to_vec();
        let fully_qualified_name = format!("{repo_loc}::{archive_name}");
        send_info!(
            progress_channel,
            format!("Starting lorentz backup of {fully_qualified_name}")
        );

        let progress = progress_forwarder(progress_channel.clone(), repo_loc.clone());
        let repo_loc_clone = repo_loc.clone();
        // The profile's rules go with every run (lorentz DESIGN.md §19):
        // the maintenance pass after the snapshot applies them, and
        // without them a repository whose config.json stores no policy
        // forgets nothing, however many snapshots pile up. Snapshots the
        // policy drops leave the list at once and wait out lorentz' grace
        // period (`lorentz snapshots --forgotten`, `lorentz undelete`)
        // before their space is reclaimed.
        let retention = keep_policy(&prune_options);
        // `backup_with_report`, not `backup`: lorentz runs its automatic
        // maintenance pass after the snapshot is durable, and `backup`
        // discards what it did. The report is rendered below through
        // `lorentz::report::summary_lines` — the library's one human
        // presenter per report type (lorentz DESIGN.md §12) — so borgtui and
        // the lorentz CLI describe the same outcome in the same words
        // instead of each synthesising its own.
        let handle = tokio::task::spawn_blocking(move || -> BorgResult<Vec<String>> {
            let lorentz_repo = open_repo(&repo_loc_clone, passphrase, &progress)?;
            let (snapshot, maintenance) = lorentz_repo
                .backup_with_report(
                    lorentz::BackupOptions {
                        name: Some(archive_name),
                        paths,
                        excludes,
                        exclude_caches,
                        background: true,
                        retention: Some(retention),
                        ..Default::default()
                    },
                    &progress,
                )
                .map_err(anyhow::Error::new)
                .with_context(|| format!("Lorentz backup of {repo_loc_clone} failed"))?;
            forward_degraded(&lorentz_repo, &progress);
            tracing::info!("Snapshot taken! {}", snapshot.id.to_hex());
            // Empty when the pass did nothing worth reporting, which is the
            // common case — a quiet maintenance run stays quiet.
            Ok(maintenance
                .as_ref()
                .map(lorentz::report::summary_lines)
                .unwrap_or_default())
        });

        tokio::spawn(async move {
            match handle.await {
                Ok(Ok(maintenance_lines)) => {
                    for line in maintenance_lines {
                        send_info!(progress_channel, format!("[{repo_loc}] {line}"));
                    }
                    if let Err(e) = progress_channel
                        .send(CommandResponse::CreateProgress(BackupCreateProgress {
                            repository: repo_loc,
                            create_progress: BackupCreationProgress::Finished,
                        }))
                        .await
                    {
                        tracing::error!("Failed to send lorentz backup completion: {e}");
                    }
                    send_info!(
                        progress_channel,
                        format!("Completed lorentz backup for {fully_qualified_name}")
                    );
                }
                Ok(Err(e)) => send_error!(progress_channel, format!("Lorentz backup failed: {e}")),
                Err(e) => send_error!(
                    progress_channel,
                    format!("Failed to spawn thread for lorentz backup: {e}")
                ),
            }
            completion_semaphore.add_permits(1);
        });
        Ok(())
    }

    async fn list_archives(&self, repo: &Repository) -> BorgResult<RepositoryArchives> {
        let repo_loc = repo.path();
        let passphrase = passphrase_from_repo(repo)?;
        let repo_loc_clone = repo_loc.clone();
        // `list_archives` has no command-response channel, so the warnings
        // travel in the result (`RepositoryArchives::warnings`) and the
        // caller shows them; they are logged here as well.
        let (snapshots, warnings) = tokio::task::spawn_blocking(move || -> BorgResult<_> {
            let warnings = Mutex::new(Vec::new());
            let progress = |p| collect_warnings(&repo_loc_clone, &warnings, p);
            let lorentz_repo = open_repo(&repo_loc_clone, passphrase, &progress)?;
            // `snapshots_checked`, never `snapshots`: the latter drops every
            // snapshot whose document fails to decode, and a repository
            // whose only snapshot is damaged would then look exactly like
            // one with no snapshots (lorentz DESIGN.md §20).
            let (snapshots, unreadable) = lorentz_repo
                .snapshots_checked()
                .map_err(anyhow::Error::new)
                .with_context(|| format!("Failed to list lorentz snapshots in {repo_loc_clone}"))?;
            for (id, e) in unreadable {
                progress(lorentz::Progress::Warning(format!(
                    "snapshot {id} is missing from this list: its document could not be \
                     read ({e}); run `lorentz check`"
                )));
            }
            forward_degraded(&lorentz_repo, &progress);
            Ok((snapshots, warnings.into_inner().unwrap_or_else(|e| e.into_inner())))
        })
        .await??;

        // lorentz lists newest first; borgtui's convention is borg's,
        // oldest first with the newest last: the archive table reverses the
        // list to put the newest at the top, and `borgtui list` shows the
        // last N. Handing the list over as-is put the newest at the bottom
        // and made `list` show the oldest.
        let archives = snapshots
            .into_iter()
            .rev()
            .map(|snapshot| Archive {
                name: snapshot.name,
                creation_date: creation_date(snapshot.time),
            })
            .collect();

        Ok(RepositoryArchives {
            path: repo_loc,
            archives,
            warnings,
        })
    }

    async fn init_repo(
        &self,
        repo_loc: String,
        passphrase: Option<Passphrase>,
        config: RepositoryOptions,
        prune_options: PruneOptions,
    ) -> BorgResult<()> {
        let passphrase = lorentz_passphrase(passphrase)?;
        let options = config.lorentz_options()?;
        let repo_loc_clone = repo_loc.clone();
        tokio::task::spawn_blocking(move || -> BorgResult<()> {
            let defaults = lorentz::InitOptions::default();
            let mut lorentz_repo = lorentz::Repository::init(
                Path::new(&repo_loc_clone),
                passphrase,
                lorentz::InitOptions {
                    pack_size: options.pack_size.unwrap_or(defaults.pack_size),
                    ..defaults
                },
            )
            .map_err(anyhow::Error::new)
            .with_context(|| format!("Failed to initialize lorentz repository {repo_loc_clone}"))?;
            // Stored in config.json so that a plain `lorentz backup` from
            // cron prunes by the profile's rules too, not only a backup
            // taken through borgtui (which passes them per run anyway).
            lorentz_repo
                .set_retention(Some(retention_config(&prune_options)))
                .map_err(anyhow::Error::new)
                .with_context(|| {
                    format!("Failed to store the retention policy in {repo_loc_clone}")
                })?;
            Ok(())
        })
        .await??;
        tracing::info!("Initialized lorentz repository {repo_loc}");
        Ok(())
    }

    async fn mount(
        &self,
        repo: &Repository,
        given_repository_path: String,
        mountpoint: PathBuf,
    ) -> BorgResult<()> {
        if repo.disabled() {
            anyhow::bail!("Attempted to mount disabled repo: {}", repo);
        }
        // See if the path exists, and if not, try to make it
        if let Ok(false) = tokio::fs::try_exists(&mountpoint).await {
            tracing::info!(
                "Attempting to create directory for mounting: {}",
                mountpoint.to_string_lossy()
            );
            tokio::fs::create_dir_all(&mountpoint).await?;
        }

        let passphrase = passphrase_from_repo(repo)?;
        let repo_loc = repo.path();
        // borgtui passes the repo path (optionally "<repo>::<snapshot>"); only
        // the snapshot part is meaningful to lorentz.
        let snapshot = given_repository_path
            .split_once("::")
            .map(|(_, snapshot)| snapshot)
            .filter(|snapshot| !snapshot.is_empty())
            .map(|snapshot| snapshot.to_string());

        let repo_loc_clone = repo_loc.clone();
        let mountpoint_clone = mountpoint.clone();
        let signals = MountSignals::get()?;
        // `lorentz::mount::mount` blocks until the filesystem is unmounted, so
        // this handle is deliberately never awaited to completion.
        let handle = tokio::task::spawn_blocking(move || -> BorgResult<()> {
            let mountpoint = mountpoint_clone;
            // From here until the mount returns, Ctrl-C/SIGTERM unmount
            // instead of killing the process (see `MountSignals`).
            let (_live, cancel) = signals.begin_mount();
            // A mount has no command-response channel of its own (this
            // task outlives the request), so the only things lorentz reports
            // while serving — an unreadable snapshot document it had to leave
            // out, say — go to the log. Warnings are logged at warn level so
            // they are never silently dropped.
            let log_progress = |p: lorentz::Progress| match p {
                lorentz::Progress::Warning(message) => {
                    tracing::warn!("lorentz mount {}: {}", repo_loc_clone, message)
                }
                lorentz::Progress::Message(message) => {
                    tracing::info!("lorentz mount {}: {}", repo_loc_clone, message)
                }
                _ => {}
            };
            let lorentz_repo = Arc::new(open_repo(&repo_loc_clone, passphrase, &log_progress)?);
            tracing::info!(
                "About to mount lorentz repo {} at {}",
                repo_loc_clone,
                mountpoint.to_string_lossy()
            );
            let mounted = lorentz::mount::mount(
                Arc::clone(&lorentz_repo),
                &mountpoint,
                lorentz::mount::MountOptions {
                    snapshot,
                    ..Default::default()
                },
                cancel,
                &log_progress,
            )
            .map_err(anyhow::Error::new)
            .with_context(|| format!("Failed to mount lorentz repository {repo_loc_clone}"));
            forward_degraded(&lorentz_repo, &log_progress);
            // Once the caller has returned, nobody joins this thread, so its
            // outcome is reported here or not at all.
            match &mounted {
                Ok(()) => tracing::info!(
                    "Unmounted lorentz repo {} from {}",
                    repo_loc_clone,
                    mountpoint.to_string_lossy()
                ),
                Err(e) => tracing::error!("Lorentz mount of {repo_loc_clone} ended with: {e:#}"),
            }
            mounted
        });

        // Report success only once the filesystem is actually there, and a
        // failure (bad passphrase, missing repository, FUSE refusing) as
        // soon as the mount thread returns with it. Opening the repository
        // — the slow passphrase KDF included — happens on that thread
        // before the mount, so this can legitimately take a few seconds.
        let deadline = Instant::now() + MOUNT_READINESS_TIMEOUT;
        let mut last_stat_error = None;
        while !handle.is_finished() {
            match is_mountpoint(&mountpoint) {
                Ok(true) => {
                    tracing::info!(
                        "Mounted lorentz repo {} at {}; it is served until unmounted \
                         (Ctrl-C, or `fusermount3 -u`)",
                        repo_loc,
                        mountpoint.to_string_lossy()
                    );
                    return Ok(());
                }
                Ok(false) => {}
                // A stale endpoint from an earlier crash stats as an error
                // until the new mount replaces it; remembered, not fatal.
                Err(e) => last_stat_error = Some(e),
            }
            if Instant::now() >= deadline {
                let stat = match last_stat_error {
                    Some(e) => format!("; the last stat of the mountpoint failed with: {e}"),
                    None => String::new(),
                };
                return Err(anyhow!(
                    "Lorentz mount of {repo_loc} at {} is still not serving after {:?}{stat}",
                    mountpoint.to_string_lossy(),
                    MOUNT_READINESS_TIMEOUT
                ));
            }
            tokio::time::sleep(MOUNT_READINESS_POLL).await;
        }
        match handle.await {
            Ok(Ok(())) => Err(anyhow!("Lorentz mount of {repo_loc} exited before serving")),
            Ok(Err(e)) => Err(e),
            Err(e) => Err(anyhow!("Failed to spawn lorentz mount thread: {e}")),
        }
    }

    async fn unmount(&self, mountpoint: PathBuf) -> BorgResult<()> {
        tokio::task::spawn_blocking(move || -> BorgResult<()> {
            lorentz::mount::unmount(&mountpoint)
                .map_err(anyhow::Error::new)
                .with_context(|| format!("Failed to unmount {}", mountpoint.to_string_lossy()))
        })
        .await??;
        Ok(())
    }

    async fn prune(
        &self,
        repo: &Repository,
        prune_options: PruneOptions,
        progress_channel: CommandResponseSender,
    ) -> BorgResult<()> {
        take_repo_lock!(progress_channel, repo);
        let repo_loc = repo.path();
        let passphrase = passphrase_from_repo(repo)?;
        let progress = check_progress_forwarder(progress_channel.clone(), repo_loc.clone());

        let repo_loc_clone = repo_loc.clone();
        let result = tokio::task::spawn_blocking(move || -> BorgResult<()> {
            let lorentz_repo = open_repo(&repo_loc_clone, passphrase, &progress)?;
            let policy = keep_policy(&prune_options);
            let outcome = lorentz_repo
                .forget(&policy, false)
                .map_err(anyhow::Error::new)
                .with_context(|| format!("Failed to forget lorentz snapshots in {repo_loc_clone}"))?;
            tracing::info!(
                "Forgot {} lorentz snapshot(s) in {} ({} kept)",
                outcome.forgotten.len(),
                repo_loc_clone,
                outcome.kept.len()
            );
            lorentz_repo
                .gc(false, &progress)
                .map_err(anyhow::Error::new)
                .with_context(|| format!("Failed to garbage collect {repo_loc_clone}"))?;
            forward_degraded(&lorentz_repo, &progress);
            Ok(())
        })
        .await?;

        match result {
            Ok(()) => {
                send_info!(progress_channel, format!("Pruned lorentz repo {repo_loc}"));
                Ok(())
            }
            Err(e) => {
                send_error!(progress_channel, format!("Failed to prune {repo_loc}: {e}"));
                Err(e)
            }
        }
    }

    async fn compact(
        &self,
        repo: &Repository,
        progress_channel: CommandResponseSender,
    ) -> BorgResult<()> {
        take_repo_lock!(progress_channel, repo);
        let repo_loc = repo.path();
        let passphrase = passphrase_from_repo(repo)?;
        let progress = check_progress_forwarder(progress_channel.clone(), repo_loc.clone());

        let repo_loc_clone = repo_loc.clone();
        let result = tokio::task::spawn_blocking(move || -> BorgResult<()> {
            let lorentz_repo = open_repo(&repo_loc_clone, passphrase, &progress)?;
            let stats = lorentz_repo
                .gc(false, &progress)
                .map_err(anyhow::Error::new)
                .with_context(|| format!("Failed to garbage collect {repo_loc_clone}"))?;
            tracing::info!(
                "Compacted {}: removed {} chunk(s) in {} pack(s)",
                repo_loc_clone,
                stats.chunks_removed,
                stats.packs_removed
            );
            forward_degraded(&lorentz_repo, &progress);
            Ok(())
        })
        .await?;

        match result {
            Ok(()) => {
                send_info!(progress_channel, format!("Compacted lorentz repo {repo_loc}"));
                Ok(())
            }
            Err(e) => {
                send_error!(
                    progress_channel,
                    format!("Failed to compact {repo_loc}: {e}")
                );
                Err(e)
            }
        }
    }

    async fn check(
        &self,
        repo: &Repository,
        progress_channel: CommandResponseSender,
    ) -> BorgResult<bool> {
        self.check_inner(repo, false, progress_channel).await
    }

    async fn repair(
        &self,
        repo: &Repository,
        progress_channel: CommandResponseSender,
    ) -> BorgResult<bool> {
        self.check_inner(repo, true, progress_channel).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profiles::Encryption;

    const PASSPHRASE: &str = "test-passphrase";

    /// A fresh scratch directory under the crate's own `target/`, never
    /// `/tmp` (lorentz TRAPS.md: `/tmp` is tmpfs on many systems and behaves
    /// differently from a real filesystem).
    fn test_dir(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp")
            .join(format!("{name}-{}", std::process::id()));
        // Left over from an earlier, interrupted run; absent is the normal case.
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create test dir");
        dir
    }

    /// Initialise a lorentz repository in `dir/repo` (cheap KDF) and the
    /// borgtui `Repository` that points at it.
    fn init_repo(dir: &Path) -> (PathBuf, Repository) {
        let repo_dir = dir.join("repo");
        lorentz::Repository::init(
            &repo_dir,
            lorentz::SecretString::from(PASSPHRASE),
            lorentz::InitOptions {
                kdf: Some(lorentz::crypto::KdfParams::with_random_salt(8 * 1024, 1, 1)),
                ..Default::default()
            },
        )
        .expect("init lorentz repository");
        let repo = Repository::new(
            repo_dir.to_string_lossy().to_string(),
            Encryption::Raw(PASSPHRASE.into()),
            RepositoryOptions::Lorentz(Default::default()),
        );
        (repo_dir, repo)
    }

    /// Back up `src` into the repository at `repo_dir` as snapshot `name`.
    fn take_snapshot(repo_dir: &Path, name: &str, src: &Path) -> lorentz::Snapshot {
        let lorentz_repo =
            lorentz::Repository::open(repo_dir, lorentz::SecretString::from(PASSPHRASE))
                .expect("open lorentz repository");
        lorentz_repo
            .backup(
                lorentz::BackupOptions {
                    name: Some(name.to_string()),
                    paths: vec![src.to_path_buf()],
                    maintain: false,
                    ..Default::default()
                },
                &lorentz::progress::silent,
            )
            .expect("backup")
    }

    fn mounted(path: &Path) -> bool {
        is_mountpoint(path).unwrap_or(false)
    }

    fn wait_until(deadline: Duration, mut condition: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + deadline;
        while !condition() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    /// The signal tests share one process-wide flag, so they must not run
    /// concurrently.
    static SIGNAL_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// A foreground mount is unmounted by SIGINT instead of being left as a
    /// dead endpoint. Run with `cargo test -- --ignored`.
    #[tokio::test]
    #[ignore = "requires a working /dev/fuse and fusermount3"]
    async fn sigint_unmounts_a_live_mount() {
        let _serial = SIGNAL_TESTS.lock().await;
        let dir = test_dir("mount-sigint");
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("hello.txt"), b"hello").unwrap();
        let (repo_dir, repo) = init_repo(&dir);
        take_snapshot(&repo_dir, "one", &src);
        let mountpoint = dir.join("mnt");

        LorentzProvider
            .mount(&repo, repo.path(), mountpoint.clone())
            .await
            .expect("mount");
        assert!(
            wait_until(Duration::from_secs(10), || mounted(&mountpoint)),
            "the mount is serving"
        );

        signal_hook::low_level::raise(signal_hook::consts::SIGINT).expect("raise SIGINT");
        assert!(
            wait_until(Duration::from_secs(10), || !mounted(&mountpoint)),
            "SIGINT unmounts the filesystem"
        );
        let signals = MountSignals::get().unwrap();
        assert!(
            wait_until(Duration::from_secs(10), || signals.idle.load(Ordering::SeqCst)),
            "the mount thread has returned"
        );
        // The mountpoint is an ordinary, readable directory again.
        std::fs::read_dir(&mountpoint).expect("mountpoint readable after unmount");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A mount that cannot start (wrong passphrase) is an error from
    /// `mount`, not a success followed by a dead mountpoint.
    #[tokio::test]
    async fn mount_reports_a_failure_to_open() {
        let dir = test_dir("mount-bad-passphrase");
        let (repo_dir, _) = init_repo(&dir);
        let repo = Repository::new(
            repo_dir.to_string_lossy().to_string(),
            Encryption::Raw("wrong".into()),
            RepositoryOptions::Lorentz(Default::default()),
        );
        let mountpoint = dir.join("mnt");
        let err = LorentzProvider
            .mount(&repo, repo.path(), mountpoint.clone())
            .await
            .expect_err("a wrong passphrase fails the mount");
        assert!(
            format!("{err:#}").contains("Failed to open lorentz repository"),
            "{err:#}"
        );
        assert!(!mounted(&mountpoint));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `unmount` (`fusermount3 -u`) still ends the mount from outside, and
    /// the signal accounting notices the mount thread returning.
    #[tokio::test]
    #[ignore = "requires a working /dev/fuse and fusermount3"]
    async fn unmount_action_ends_a_live_mount() {
        let _serial = SIGNAL_TESTS.lock().await;
        let dir = test_dir("mount-unmount");
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("hello.txt"), b"hello").unwrap();
        let (repo_dir, repo) = init_repo(&dir);
        take_snapshot(&repo_dir, "one", &src);
        let mountpoint = dir.join("mnt");

        LorentzProvider
            .mount(&repo, repo.path(), mountpoint.clone())
            .await
            .expect("mount");
        assert!(
            wait_until(Duration::from_secs(10), || mounted(&mountpoint)),
            "the mount is serving"
        );
        LorentzProvider.unmount(mountpoint.clone()).await.expect("unmount");
        assert!(!mounted(&mountpoint), "unmounted");
        let signals = MountSignals::get().unwrap();
        assert!(
            wait_until(Duration::from_secs(10), || signals.idle.load(Ordering::SeqCst)),
            "the mount thread has returned"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn keep_one_of_each() -> PruneOptions {
        let one = std::num::NonZeroU16::new(1).unwrap();
        PruneOptions {
            keep_daily: one,
            keep_weekly: one,
            keep_monthly: one,
            keep_yearly: one,
        }
    }

    #[test]
    fn keep_policy_carries_every_profile_rule() {
        let options = PruneOptions {
            keep_daily: std::num::NonZeroU16::new(2).unwrap(),
            keep_weekly: std::num::NonZeroU16::new(3).unwrap(),
            keep_monthly: std::num::NonZeroU16::new(4).unwrap(),
            keep_yearly: std::num::NonZeroU16::new(5).unwrap(),
        };
        let policy = keep_policy(&options);
        assert_eq!(policy.daily, Some(2));
        assert_eq!(policy.weekly, Some(3));
        assert_eq!(policy.monthly, Some(4));
        assert_eq!(policy.yearly, Some(5));
        // Rules the profile has no notion of stay unset rather than
        // silently keeping (or dropping) anything.
        assert_eq!(policy.last, None);
        assert_eq!(policy.hourly, None);
        assert_eq!(policy.within_secs, None);
        assert_eq!(policy.name, None);
        assert_eq!(policy.host, None);
        // The stored form says the same thing.
        assert_eq!(retention_config(&options).to_policy().unwrap(), policy);
    }

    /// `init_repo` stores the profile's rules in the repository, so a
    /// `lorentz backup` taken outside borgtui prunes by them as well.
    #[tokio::test]
    async fn init_repo_stores_the_retention_policy() {
        let dir = test_dir("init-retention");
        let repo_dir = dir.join("repo");
        LorentzProvider
            .init_repo(
                repo_dir.to_string_lossy().to_string(),
                Some(PASSPHRASE.into()),
                RepositoryOptions::Lorentz(Default::default()),
                keep_one_of_each(),
            )
            .await
            .expect("init");
        let lorentz_repo =
            lorentz::Repository::open(&repo_dir, lorentz::SecretString::from(PASSPHRASE))
                .expect("open");
        assert_eq!(
            lorentz_repo.retention(),
            Some(&retention_config(&keep_one_of_each()))
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The list follows borg's order — oldest first, newest last — which
    /// is what the archive table and `borgtui list` assume.
    #[tokio::test]
    async fn list_archives_puts_the_newest_last() {
        let dir = test_dir("list-order");
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("hello.txt"), b"hello").unwrap();
        let (repo_dir, repo) = init_repo(&dir);
        let first = take_snapshot(&repo_dir, "first", &src);
        let second = take_snapshot(&repo_dir, "second", &src);
        assert!(second.time > first.time);

        let listed = LorentzProvider.list_archives(&repo).await.expect("list");
        let names: Vec<_> = listed.archives.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, vec!["first", "second"]);
        assert!(listed.archives[0].creation_date <= listed.archives[1].creation_date);
        assert_eq!(listed.archives[1].creation_date, creation_date(second.time));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The creation date is local wall-clock time, like the borg backend's.
    #[test]
    fn creation_date_is_local_time() {
        use chrono::{Offset, TimeZone};
        // 2024-03-09T07:05:00.5Z
        let ns = 1_709_967_900_500_000_000_i64;
        let utc = chrono::DateTime::from_timestamp(1_709_967_900, 500_000_000).unwrap();
        let local = creation_date(ns);
        let offset = chrono::Local
            .offset_from_utc_datetime(&utc.naive_utc())
            .fix()
            .local_minus_utc();
        assert_eq!(local, utc.naive_utc() + chrono::Duration::seconds(offset.into()));
        assert_eq!(local, utc.with_timezone(&chrono::Local).naive_local());
    }

    /// A snapshot whose document cannot be read is reported, not dropped
    /// from the list: the two copies are destroyed and `list_archives`
    /// returns the readable snapshot plus a warning naming the other.
    #[tokio::test]
    async fn list_archives_reports_an_unreadable_snapshot() {
        let dir = test_dir("list-unreadable");
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("hello.txt"), b"hello").unwrap();
        let (repo_dir, repo) = init_repo(&dir);
        let good = take_snapshot(&repo_dir, "good", &src);
        let bad = take_snapshot(&repo_dir, "bad", &src);
        let bad_doc = repo_dir.join("snapshots").join(bad.id.file_name());
        for path in [bad_doc.clone(), bad_doc.with_extension("bak")] {
            std::fs::write(&path, b"not a snapshot document").unwrap();
        }

        let listed = LorentzProvider.list_archives(&repo).await.expect("list");
        let names: Vec<_> = listed.archives.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, vec!["good"]);
        assert_eq!(listed.warnings.len(), 1, "warnings: {:?}", listed.warnings);
        assert!(
            listed.warnings[0].contains(&bad.id.to_hex()),
            "the warning names the damaged snapshot: {}",
            listed.warnings[0]
        );
        assert!(!listed.warnings[0].contains(&good.id.to_hex()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Run `create_backup` to completion, returning what it sent.
    async fn run_backup(repo: &Repository, prune_options: PruneOptions) -> Vec<CommandResponse> {
        let (sender, mut receiver) = tokio::sync::mpsc::channel(64);
        let semaphore = Arc::new(Semaphore::new(0));
        LorentzProvider
            .create_backup(
                format!("snap-{}", Instant::now().elapsed().as_nanos()),
                &[repo_source(repo)],
                &[],
                false,
                repo.clone(),
                sender,
                Arc::clone(&semaphore),
                prune_options,
            )
            .await
            .expect("create_backup");
        // The completion permit is added after the last message is sent.
        let _done = semaphore.acquire().await.expect("completion permit");
        let mut responses = Vec::new();
        while let Some(response) = receiver.recv().await {
            responses.push(response);
        }
        responses
    }

    /// The directory the test repository backs up: `<dir>/src` next to it.
    fn repo_source(repo: &Repository) -> PathBuf {
        Path::new(&repo.path()).parent().unwrap().join("src")
    }

    /// A backup through borgtui applies the profile's retention rules: with
    /// "keep one of each", the second backup of the day forgets the first,
    /// which was never the case while `create_backup` passed no policy.
    #[tokio::test]
    async fn create_backup_applies_the_profile_retention() {
        let dir = test_dir("backup-retention");
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("hello.txt"), b"hello").unwrap();
        let (repo_dir, repo) = init_repo(&dir);

        run_backup(&repo, keep_one_of_each()).await;
        let responses = run_backup(&repo, keep_one_of_each()).await;
        let errors: Vec<_> = responses
            .iter()
            .filter_map(|r| match r {
                CommandResponse::Error(e) => Some(e.clone()),
                _ => None,
            })
            .collect();
        assert!(errors.is_empty(), "backup reported errors: {errors:?}");

        let lorentz_repo =
            lorentz::Repository::open(&repo_dir, lorentz::SecretString::from(PASSPHRASE))
                .expect("open");
        let (snapshots, unreadable) = lorentz_repo.snapshots_checked().expect("snapshots");
        assert!(unreadable.is_empty());
        assert_eq!(
            snapshots.len(),
            1,
            "the older snapshot of the day is forgotten by the maintenance pass"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The signal handlers only cancel while a mount is live, and a mount
    /// never starts already cancelled by a signal meant for an earlier one.
    #[test]
    fn signals_cancel_only_while_a_mount_is_live() {
        let _serial = SIGNAL_TESTS.blocking_lock();
        let signals = MountSignals::get().expect("signal handlers install");
        assert!(signals.idle.load(Ordering::SeqCst));
        {
            let (_live, cancel) = signals.begin_mount();
            assert!(!signals.idle.load(Ordering::SeqCst));
            assert!(!cancel.load(Ordering::SeqCst));
            // Delivered to this thread and handled before `raise` returns;
            // with a mount live it sets the flag instead of terminating the
            // test binary.
            signal_hook::low_level::raise(signal_hook::consts::SIGTERM).expect("raise SIGTERM");
            let deadline = Instant::now() + Duration::from_secs(5);
            while !cancel.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(cancel.load(Ordering::SeqCst), "SIGTERM sets the cancel flag");
        }
        assert!(signals.idle.load(Ordering::SeqCst));
        let (_live, cancel) = signals.begin_mount();
        assert!(
            !cancel.load(Ordering::SeqCst),
            "a new mount starts with the cancel flag cleared"
        );
    }
}
