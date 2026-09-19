/// Backup providers for BorgTUI
use std::{path::PathBuf, sync::Arc};

use async_trait::async_trait;
use tokio::sync::Semaphore;

use crate::profiles::{Passphrase, PruneOptions, Repository, RepositoryOptions};
use crate::types::{BorgResult, CommandResponseSender, RepositoryArchives};

#[async_trait]
pub(crate) trait BackupProvider: Send {
    /// `prune_options` are the profile's retention rules. A backend whose
    /// repository prunes itself (lorentz applies them in the maintenance
    /// pass after every backup) needs them per run; borg and restic prune
    /// only through the separate `prune` action and ignore them here.
    #[allow(clippy::too_many_arguments)]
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
    ) -> BorgResult<()>;
    async fn list_archives(&self, repo: &Repository) -> BorgResult<RepositoryArchives>;
    /// `prune_options` are stored in the repository where the backend
    /// supports it, so a backup taken outside borgtui prunes by the same
    /// rules.
    async fn init_repo(
        &self,
        repo_loc: String,
        passphrase: Option<Passphrase>,
        config: RepositoryOptions,
        prune_options: PruneOptions,
    ) -> BorgResult<()>;
    async fn mount(
        &self,
        repo: &Repository,
        given_repository_path: String,
        mountpoint: PathBuf,
    ) -> BorgResult<()>;
    // TODO: Figure out unmounting
    #[allow(unused)]
    async fn unmount(&self, mountpoint: PathBuf) -> BorgResult<()>;
    async fn prune(
        &self,
        repo: &Repository,
        prune_options: PruneOptions,
        progress_channel: CommandResponseSender,
    ) -> BorgResult<()>;
    async fn compact(
        &self,
        repo: &Repository,
        progress_channel: CommandResponseSender,
    ) -> BorgResult<()>;
    async fn check(
        &self,
        repo: &Repository,
        progress_channel: CommandResponseSender,
    ) -> BorgResult<bool>;
    async fn repair(
        &self,
        repo: &Repository,
        progress_channel: CommandResponseSender,
    ) -> BorgResult<bool>;
}
