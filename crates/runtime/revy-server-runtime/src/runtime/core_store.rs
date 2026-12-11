mod journal;

use self::journal::{CoreJournal, ProcessDeltaSeal};
use crate::RuntimeError;
use mc_plugin_contract::plugin::PluginKind;
use mc_plugin_host::host::PluginFailureAction;
use mc_plugin_host::runtime::{GameplayProfileHandle, RuntimePluginHost, StorageProfileHandle};
use revy_server_gameplay_bridge::{GameplayEffectBatch, GameplayReadView};
use revy_voxel_core::{
    ConnectionId, CoreCommand, CoreEvent, CoreHandoff, CoreMutation, CoreRevision,
    CoreTransferDeltaDescriptor, CoreTransferError, CoreVersion, EventTarget,
    GameplayEffectApplyResult, GameplayLoginPreview, GameplayLoginPreviewError, PlayerId,
    PlayerSummary, PreparedCoreCommit, ServerCore, SessionCapabilitySet, TargetedEvent,
};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use tokio::sync::Mutex;

const CORE_PROCESS_DELTA_FRAMING_BYTES: usize = revy_voxel_core::CoreTransferDelta::MAX_COMMITS
    * std::mem::size_of::<u32>()
    + 8
    + std::mem::size_of::<u16>()
    + std::mem::size_of::<u64>() * 2
    + std::mem::size_of::<u32>();

pub(crate) const CORE_PROCESS_PRESTAGE_BYTES: usize =
    journal::PROCESS_BYTE_LIMIT + CORE_PROCESS_DELTA_FRAMING_BYTES;

// The acknowledged revision must catch up before freeze. Its final delta has a smaller
// independent byte budget than the journal overlap retained while a child imports a snapshot.
pub(crate) const CORE_PROCESS_DELTA_SLOT_BYTES: usize =
    8 * 1024 * 1024 + CORE_PROCESS_DELTA_FRAMING_BYTES;

struct CoreStoreState {
    persisted_revision: CoreRevision,
    latest_dirty_revision: Option<CoreRevision>,
    journal: CoreJournal,
}

#[derive(Clone)]
pub(crate) struct SharedCoreEvent {
    pub(crate) target: EventTarget,
    pub(crate) event: Arc<CoreEvent>,
}

impl From<TargetedEvent> for SharedCoreEvent {
    fn from(event: TargetedEvent) -> Self {
        Self {
            target: event.target,
            event: Arc::new(event.event),
        }
    }
}

pub(crate) struct CorePrecopy {
    version: Arc<CoreVersion>,
    persisted_revision: CoreRevision,
    latest_dirty_revision: Option<CoreRevision>,
}

pub(crate) struct CoreProcessPrecopy {
    pub(crate) version: Arc<CoreVersion>,
    pub(crate) persisted_revision: CoreRevision,
    pub(crate) latest_dirty_revision: Option<CoreRevision>,
}

pub(crate) struct CoreCandidatePlan {
    base_revision: CoreRevision,
    reconfiguration: CoreReconfiguration,
    storage_profile: Arc<dyn StorageProfileHandle>,
    world_dir: PathBuf,
}

pub(crate) enum CoreReconfiguration {
    Preserve,
    PlayerLimit(u32),
    Config(revy_voxel_core::CoreConfig),
}

pub(crate) struct CoreDeltaSeal {
    pub(crate) precopy: CorePrecopy,
    pub(crate) events: Vec<SharedCoreEvent>,
}

pub(crate) enum CoreProcessDeltaSeal {
    Ready {
        descriptor: CoreTransferDeltaDescriptor,
        persisted_revision: CoreRevision,
        latest_dirty_revision: Option<CoreRevision>,
    },
    Outpaced {
        requested_revision: CoreRevision,
        earliest_revision: CoreRevision,
    },
}

struct VersionReadView {
    version: Arc<CoreVersion>,
}

impl VersionReadView {
    fn boxed(version: Arc<CoreVersion>) -> Box<dyn GameplayReadView> {
        Box::new(Self { version })
    }
}

impl GameplayReadView for VersionReadView {
    fn world_meta(&mut self) -> revy_server_gameplay_bridge::WorldMeta {
        self.version.world_meta().clone()
    }

    fn player_snapshot(
        &mut self,
        player_id: PlayerId,
    ) -> Option<revy_server_gameplay_bridge::PlayerSnapshot> {
        self.version.player_snapshot(player_id)
    }

    fn block_state(
        &mut self,
        position: revy_server_gameplay_bridge::BlockPos,
    ) -> Option<revy_server_gameplay_bridge::BlockState> {
        self.version.block_state(position)
    }

    fn block_entity(
        &mut self,
        position: revy_server_gameplay_bridge::BlockPos,
    ) -> Option<revy_server_gameplay_bridge::BlockEntityState> {
        self.version.block_entity(position)
    }

    fn can_edit_block(
        &mut self,
        player_id: PlayerId,
        position: revy_server_gameplay_bridge::BlockPos,
    ) -> bool {
        self.version.can_edit_block(player_id, position)
    }
}

struct LoginPreviewReadView {
    preview: GameplayLoginPreview,
}

impl LoginPreviewReadView {
    fn boxed(preview: GameplayLoginPreview) -> Box<dyn GameplayReadView> {
        Box::new(Self { preview })
    }
}

impl GameplayReadView for LoginPreviewReadView {
    fn world_meta(&mut self) -> revy_server_gameplay_bridge::WorldMeta {
        self.preview.world_meta()
    }

    fn player_snapshot(
        &mut self,
        player_id: PlayerId,
    ) -> Option<revy_server_gameplay_bridge::PlayerSnapshot> {
        self.preview.player_snapshot(player_id)
    }

    fn block_state(
        &mut self,
        position: revy_server_gameplay_bridge::BlockPos,
    ) -> Option<revy_server_gameplay_bridge::BlockState> {
        self.preview.block_state(position)
    }

    fn block_entity(
        &mut self,
        position: revy_server_gameplay_bridge::BlockPos,
    ) -> Option<revy_server_gameplay_bridge::BlockEntityState> {
        self.preview.block_entity(position)
    }

    fn can_edit_block(
        &mut self,
        player_id: PlayerId,
        position: revy_server_gameplay_bridge::BlockPos,
    ) -> bool {
        self.preview.can_edit_block(player_id, position)
    }
}

pub(crate) enum CoreCommandOutcome {
    Events(Vec<SharedCoreEvent>),
    StaleGameplayCommand { player_id: PlayerId },
    StaleLogin { connection_id: ConnectionId },
}

pub(crate) struct PreparedGameplayTick {
    player_id: PlayerId,
    source_revision: CoreRevision,
    batch: GameplayEffectBatch,
}

pub(crate) struct StaleGameplayTick {
    pub(crate) player_id: PlayerId,
    pub(crate) source_revision: CoreRevision,
    pub(crate) active_revision: CoreRevision,
}

pub(crate) struct GameplayTickCommitOutcome {
    pub(crate) events: Vec<SharedCoreEvent>,
    pub(crate) stale: Vec<StaleGameplayTick>,
}

pub(crate) enum CoreInvocation {
    Internal,
    Login {
        capabilities: SessionCapabilitySet,
        gameplay: Arc<dyn GameplayProfileHandle>,
    },
    Play {
        player_id: PlayerId,
        capabilities: SessionCapabilitySet,
        gameplay: Arc<dyn GameplayProfileHandle>,
    },
}

pub(crate) struct CoreStore {
    storage_profile: Arc<dyn StorageProfileHandle>,
    world_dir: PathBuf,
    /// The sole published version. This lock only clones or exchanges an Arc; mutation,
    /// serialization and retirement never run while it is held. Snapshot readers therefore
    /// do not queue behind gameplay commits or transfer-journal preparation.
    active: RwLock<Arc<CoreVersion>>,
    /// Serializes writers and keeps publication coherent with journal/persistence metadata.
    /// Readers needing both version and metadata acquire this lock before reading `active`.
    /// The reverse lock order is never used.
    state: Mutex<CoreStoreState>,
}

impl CoreStore {
    pub(crate) fn new(
        core: ServerCore,
        storage_profile: Arc<dyn StorageProfileHandle>,
        world_dir: PathBuf,
    ) -> Self {
        let active = CoreVersion::initial(core);
        Self {
            storage_profile,
            world_dir,
            state: Mutex::new(CoreStoreState {
                persisted_revision: active.revision(),
                journal: CoreJournal::Inactive,
                latest_dirty_revision: None,
            }),
            active: RwLock::new(active),
        }
    }

    pub(crate) fn from_handoff(
        handoff: CoreHandoff,
        storage_profile: Arc<dyn StorageProfileHandle>,
        world_dir: PathBuf,
        persisted_revision: CoreRevision,
        latest_dirty_revision: Option<CoreRevision>,
    ) -> Self {
        Self {
            storage_profile,
            world_dir,
            active: RwLock::new(handoff.version()),
            state: Mutex::new(CoreStoreState {
                persisted_revision,
                latest_dirty_revision,
                journal: CoreJournal::Inactive,
            }),
        }
    }

    pub(crate) fn version(&self) -> Arc<CoreVersion> {
        Arc::clone(
            &self
                .active
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    pub(crate) async fn process_precopy(&self) -> CoreProcessPrecopy {
        let mut state = self.state.lock().await;
        let version = self.version();
        state.journal = CoreJournal::process(version.revision());
        CoreProcessPrecopy {
            version,
            persisted_revision: state.persisted_revision,
            latest_dirty_revision: state.latest_dirty_revision,
        }
    }

    pub(crate) async fn plan_candidate(
        &self,
        reconfiguration: CoreReconfiguration,
        storage_profile: Arc<dyn StorageProfileHandle>,
    ) -> (CoreCandidatePlan, Arc<Self>) {
        let mut state = self.state.lock().await;
        let version = self.version();
        state.journal = CoreJournal::resync(version.revision());
        let precopy = CorePrecopy {
            version,
            persisted_revision: state.persisted_revision,
            latest_dirty_revision: state.latest_dirty_revision,
        };
        let plan = CoreCandidatePlan {
            base_revision: precopy.version.revision(),
            reconfiguration,
            storage_profile,
            world_dir: self.world_dir.clone(),
        };
        let candidate = plan.materialize(precopy);
        (plan, candidate)
    }

    pub(crate) async fn seal_delta_since(
        &self,
        revision: CoreRevision,
    ) -> Result<CoreDeltaSeal, RuntimeError> {
        let mut state = self.state.lock().await;
        let events = state.journal.seal_resync(revision)?;
        Ok(CoreDeltaSeal {
            precopy: CorePrecopy {
                version: self.version(),
                persisted_revision: state.persisted_revision,
                latest_dirty_revision: state.latest_dirty_revision,
            },
            events,
        })
    }

    pub(crate) async fn write_process_delta_since(
        &self,
        revision: CoreRevision,
        writer: &mut (impl Write + Send),
    ) -> Result<CoreProcessDeltaSeal, CoreTransferError> {
        // Pre-copy can advance while mutations continue. Sealing a delta does not revoke the
        // journal; the cutover owner ends retention after commit or abort.
        let state = self.state.lock().await;
        let active_revision = self.version().revision();
        if revision > active_revision {
            return Err(CoreTransferError::InvalidState(format!(
                "core delta base revision {} exceeds active revision {}",
                revision.value(),
                active_revision.value(),
            )));
        }
        let descriptor = match state.journal.write_process_delta(revision, writer)? {
            ProcessDeltaSeal::Ready(descriptor) => descriptor,
            ProcessDeltaSeal::Outpaced { earliest_revision } => {
                return Ok(CoreProcessDeltaSeal::Outpaced {
                    requested_revision: revision,
                    earliest_revision,
                });
            }
        };
        Ok(CoreProcessDeltaSeal::Ready {
            descriptor,
            persisted_revision: state.persisted_revision,
            latest_dirty_revision: state.latest_dirty_revision,
        })
    }

    /// Revokes journal recording when its cutover owner abandons pre-copy or the sealed transfer.
    ///
    /// Retained entries are deliberately not released here: this operation can run while
    /// recovering a freeze, and dropping the bounded journal must not extend the data-plane
    /// pause. The next mutation or pre-copy reclaims the retained storage outside that boundary.
    pub(crate) async fn end_precopy(&self) {
        self.state.lock().await.journal.stop();
    }

    pub(crate) async fn apply_command(
        &self,
        command: CoreCommand,
        invocation: CoreInvocation,
        now_ms: u64,
    ) -> Result<CoreCommandOutcome, RuntimeError> {
        let requires_persistence = matches!(
            command,
            CoreCommand::LoginStart { .. }
                | CoreCommand::Gameplay(..)
                | CoreCommand::InventoryClick { .. }
                | CoreCommand::CloseContainer { .. }
                | CoreCommand::Disconnect { .. }
        );
        match (command, invocation) {
            (
                CoreCommand::LoginStart {
                    connection_id,
                    username,
                    player_id,
                },
                CoreInvocation::Login {
                    capabilities,
                    gameplay,
                },
            ) => {
                let preview = match self.version().login_preview(
                    connection_id,
                    username.clone(),
                    player_id,
                    now_ms,
                ) {
                    Ok(preview) => preview,
                    Err(GameplayLoginPreviewError::Rejected(events)) => {
                        return Ok(CoreCommandOutcome::Events(
                            events.into_iter().map(SharedCoreEvent::from).collect(),
                        ));
                    }
                    Err(GameplayLoginPreviewError::Invalid(message)) => {
                        return Err(RuntimeError::Config(message));
                    }
                };
                let batch = gameplay
                    .prepare_player_join(
                        LoginPreviewReadView::boxed(preview),
                        &capabilities,
                        player_id,
                        now_ms,
                    )
                    .map_err(|error| RuntimeError::Config(error.to_string()))?;
                let mut state = self.state.lock().await;
                let mut mutation = CoreMutation::from_version(&self.version());
                match mutation.validate_and_apply_login_effects(
                    connection_id,
                    username,
                    player_id,
                    batch,
                ) {
                    GameplayEffectApplyResult::Applied(events) => {
                        let prepared = mutation.prepare(events, requires_persistence);
                        Ok(CoreCommandOutcome::Events(
                            self.commit_locked(&mut state, prepared)?,
                        ))
                    }
                    GameplayEffectApplyResult::Conflict => {
                        Ok(CoreCommandOutcome::StaleLogin { connection_id })
                    }
                }
            }
            (
                CoreCommand::Gameplay(gameplay_command),
                CoreInvocation::Play {
                    player_id,
                    capabilities,
                    gameplay,
                },
            ) => {
                if gameplay_command.player_id() != player_id {
                    return Ok(CoreCommandOutcome::StaleGameplayCommand { player_id });
                }
                let batch = gameplay
                    .prepare_command(
                        VersionReadView::boxed(self.version()),
                        &capabilities,
                        &gameplay_command,
                        now_ms,
                    )
                    .map_err(|error| RuntimeError::Config(error.to_string()))?;
                let mut state = self.state.lock().await;
                let mut mutation = CoreMutation::from_version(&self.version());
                match mutation.validate_and_apply_gameplay_effects(batch) {
                    GameplayEffectApplyResult::Applied(events) => {
                        let prepared = mutation.prepare(events, requires_persistence);
                        Ok(CoreCommandOutcome::Events(
                            self.commit_locked(&mut state, prepared)?,
                        ))
                    }
                    GameplayEffectApplyResult::Conflict => {
                        Ok(CoreCommandOutcome::StaleGameplayCommand { player_id })
                    }
                }
            }
            (command, CoreInvocation::Internal)
            | (command, CoreInvocation::Login { .. })
            | (command, CoreInvocation::Play { .. }) => {
                let mut state = self.state.lock().await;
                let mut mutation = CoreMutation::from_version(&self.version());
                let events = mutation.apply_command(command, now_ms);
                let prepared = mutation.prepare(events, requires_persistence);
                Ok(CoreCommandOutcome::Events(
                    self.commit_locked(&mut state, prepared)?,
                ))
            }
        }
    }

    pub(crate) async fn apply_builtin_tick(
        &self,
        now_ms: u64,
    ) -> Result<Vec<SharedCoreEvent>, RuntimeError> {
        let mut state = self.state.lock().await;
        let mut mutation = CoreMutation::from_version(&self.version());
        let events = mutation.tick(now_ms);
        let prepared = mutation.prepare(events, false);
        self.commit_locked(&mut state, prepared)
    }

    pub(crate) fn prepare_gameplay_tick(
        snapshot: Arc<CoreVersion>,
        player_id: PlayerId,
        session_capabilities: SessionCapabilitySet,
        gameplay: Arc<dyn GameplayProfileHandle>,
        now_ms: u64,
    ) -> Result<PreparedGameplayTick, RuntimeError> {
        let batch = gameplay
            .prepare_tick(
                VersionReadView::boxed(Arc::clone(&snapshot)),
                &session_capabilities,
                player_id,
                now_ms,
            )
            .map_err(|error| RuntimeError::Config(error.to_string()))?;
        Ok(PreparedGameplayTick {
            player_id,
            source_revision: snapshot.revision(),
            batch,
        })
    }

    pub(crate) async fn commit_gameplay_ticks(
        &self,
        prepared_ticks: Vec<PreparedGameplayTick>,
    ) -> Result<GameplayTickCommitOutcome, RuntimeError> {
        if prepared_ticks.is_empty() {
            return Ok(GameplayTickCommitOutcome {
                events: Vec::new(),
                stale: Vec::new(),
            });
        }
        let mut state = self.state.lock().await;
        let active = self.version();
        let active_revision = active.revision();
        let mut mutation = CoreMutation::from_version(&active);
        let mut events = Vec::new();
        let mut stale = Vec::new();
        for prepared in prepared_ticks {
            let PreparedGameplayTick {
                player_id,
                source_revision,
                batch,
            } = prepared;
            match mutation.validate_and_apply_gameplay_effects(batch) {
                GameplayEffectApplyResult::Applied(batch_events) => {
                    events.extend(batch_events);
                }
                GameplayEffectApplyResult::Conflict => stale.push(StaleGameplayTick {
                    player_id,
                    source_revision,
                    active_revision,
                }),
            }
        }
        let prepared = mutation.prepare(events, false);
        let events = self.commit_locked(&mut state, prepared)?;
        Ok(GameplayTickCommitOutcome { events, stale })
    }

    fn commit_locked(
        &self,
        state: &mut CoreStoreState,
        prepared: PreparedCoreCommit,
    ) -> Result<Vec<SharedCoreEvent>, RuntimeError> {
        let active_revision = self.version().revision();
        if active_revision != prepared.base_revision() {
            return Err(RuntimeError::Config(format!(
                "stale core commit: expected revision {}, active revision {}",
                prepared.base_revision().value(),
                active_revision.value()
            )));
        }
        let (next_version, events, requires_persistence, transfer) = prepared.into_parts();
        let events = events
            .into_iter()
            .map(SharedCoreEvent::from)
            .collect::<Vec<_>>();
        if requires_persistence {
            state.latest_dirty_revision = Some(next_version.revision());
        }
        if next_version.revision() > active_revision {
            state
                .journal
                .record(next_version.revision(), &events, transfer);
        }
        let retired = {
            let mut active = self
                .active
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::replace(&mut *active, next_version)
        };
        // The last reference can release an entire changed component. Keep this outside the
        // publication lock so immutable readers only contend with the pointer exchange.
        drop(retired);
        Ok(events)
    }

    pub(crate) async fn player_summary(&self) -> PlayerSummary {
        self.version().player_summary()
    }

    pub(crate) async fn session_resync_events(&self, player_id: PlayerId) -> Vec<TargetedEvent> {
        self.version().session_resync_events(player_id)
    }

    pub(crate) async fn dirty(&self) -> bool {
        let state = self.state.lock().await;
        state
            .latest_dirty_revision
            .is_some_and(|revision| revision > state.persisted_revision)
    }

    pub(crate) async fn maybe_save(
        &self,
        reload_host: Option<&dyn RuntimePluginHost>,
    ) -> Result<(), RuntimeError> {
        let version = {
            let state = self.state.lock().await;
            let dirty = state
                .latest_dirty_revision
                .is_some_and(|revision| revision > state.persisted_revision);
            if !dirty {
                return Ok(());
            }
            self.version()
        };
        let saved_revision = version.revision();
        let storage_profile = Arc::clone(&self.storage_profile);
        let world_dir = self.world_dir.clone();
        let save_result = tokio::task::spawn_blocking(move || {
            let snapshot = version.snapshot();
            storage_profile.save_snapshot(&world_dir, &snapshot)
        })
        .await?;
        match save_result {
            Ok(()) => {
                let mut state = self.state.lock().await;
                if saved_revision > state.persisted_revision {
                    state.persisted_revision = saved_revision;
                }
                Ok(())
            }
            Err(mc_storage_common::StorageError::Plugin(message)) => {
                let action = reload_host.map_or(PluginFailureAction::FailFast, |reload_host| {
                    reload_host.handle_runtime_failure(
                        PluginKind::Storage,
                        self.storage_profile.plugin_id(),
                        &message,
                    )
                });
                match action {
                    PluginFailureAction::Skip => {
                        eprintln!(
                            "storage runtime failure for `{}` skipped: {message}",
                            self.storage_profile.plugin_id()
                        );
                        Ok(())
                    }
                    PluginFailureAction::FailFast => Err(RuntimeError::PluginFatal(format!(
                        "storage plugin `{}` failed during runtime: {message}",
                        self.storage_profile.plugin_id()
                    ))),
                    PluginFailureAction::Quarantine => Err(RuntimeError::Storage(
                        mc_storage_common::StorageError::Plugin(message),
                    )),
                }
            }
            Err(error) => Err(RuntimeError::Storage(error)),
        }
    }
}

impl CoreCandidatePlan {
    pub(crate) const fn base_revision(&self) -> CoreRevision {
        self.base_revision
    }

    pub(crate) fn materialize(&self, precopy: CorePrecopy) -> Arc<CoreStore> {
        let (active, latest_dirty_revision) = match &self.reconfiguration {
            CoreReconfiguration::Preserve => (precopy.version, precopy.latest_dirty_revision),
            CoreReconfiguration::PlayerLimit(limit) => {
                let mut mutation = CoreMutation::from_version(&precopy.version);
                mutation.set_max_players(*limit);
                let (version, _, _, _) = mutation.prepare(Vec::new(), false).into_parts();
                (version, precopy.latest_dirty_revision)
            }
            CoreReconfiguration::Config(config) => {
                let mut mutation = CoreMutation::from_version(&precopy.version);
                mutation.reconfigure(config.clone());
                let (version, _, _, _) = mutation.prepare(Vec::new(), true).into_parts();
                let revision = version.revision();
                (version, Some(revision))
            }
        };
        Arc::new(CoreStore::from_handoff(
            CoreHandoff::from_committed(active),
            Arc::clone(&self.storage_profile),
            self.world_dir.clone(),
            precopy.persisted_revision,
            latest_dirty_revision,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::selection::SelectionResolver;
    use crate::runtime::tests::{loopback_server_config, plugin_test_registries_all};

    #[tokio::test]
    async fn published_core_reads_remain_available_during_commit_preparation()
    -> Result<(), RuntimeError> {
        let directory = tempfile::tempdir()?;
        let config = loopback_server_config(directory.path().join("world"));
        let plugins = plugin_test_registries_all()?;
        let storage = SelectionResolver::resolve_storage_profile(&config, &plugins.loaded_plugins)?;
        let core = CoreStore::new(
            ServerCore::new(
                SelectionResolver::core_config(&config),
                SelectionResolver::content_behavior(),
            ),
            storage,
            config.bootstrap.world_dir,
        );
        let mut writer = core.state.lock().await;
        // Holding mutation authority must not prevent another callback from retaining the
        // last complete revision. Preparing a commit cannot publish any of its fields.
        let before = core.version();
        writer.journal = CoreJournal::process(before.revision());
        let mut mutation = CoreMutation::from_version(&before);
        let next_max_players = before.world_meta().max_players + 1;
        mutation.set_max_players(next_max_players);
        let prepared = mutation.prepare(Vec::new(), true);
        assert!(Arc::ptr_eq(&before, &core.version()));

        assert!(core.commit_locked(&mut writer, prepared)?.is_empty());
        let after = core.version();
        assert_eq!(after.revision().value(), before.revision().value() + 1);
        assert_eq!(after.world_meta().max_players, next_max_players);
        assert_eq!(before.world_meta().max_players + 1, next_max_players);
        assert_eq!(writer.latest_dirty_revision, Some(after.revision()));
        assert_eq!(writer.persisted_revision, before.revision());

        let mut delta = Vec::new();
        let ProcessDeltaSeal::Ready(descriptor) = writer
            .journal
            .write_process_delta(before.revision(), &mut delta)?
        else {
            panic!("an adjacent retained commit must remain transferable");
        };
        assert_eq!(descriptor.final_revision(), after.revision());
        let replayed = before.apply_process_transfer_delta(&delta)?;
        assert_eq!(replayed.world_meta(), after.world_meta());

        let mut stale = CoreMutation::from_version(&before);
        stale.set_max_players(next_max_players + 1);
        assert!(
            core.commit_locked(&mut writer, stale.prepare(Vec::new(), true))
                .is_err()
        );
        assert!(Arc::ptr_eq(&after, &core.version()));
        assert_eq!(writer.latest_dirty_revision, Some(after.revision()));
        Ok(())
    }
}
