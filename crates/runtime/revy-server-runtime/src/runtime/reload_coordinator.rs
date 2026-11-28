use super::AdminSurfaceSelection;
use crate::RuntimeError;
use crate::config::{ServerConfigSource, StaticConfig};
use mc_plugin_host::runtime::RuntimePluginHost;
use std::sync::Arc;
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot, watch};

/// A candidate's management surfaces must be prepared before the runtime publishes its epoch.
/// A closed publication channel aborts preparation. On publication the process owner returns
/// the activation result through the supplied acknowledgement.
pub struct AdminSurfaceReloadRequest {
    pub selections: Vec<AdminSurfaceSelection>,
    pub prepared: oneshot::Sender<Result<(), RuntimeError>>,
    pub publication: oneshot::Receiver<()>,
    pub activated: oneshot::Sender<Result<(), RuntimeError>>,
}

pub(crate) struct PreparedAdminSurfaceReload {
    publish: oneshot::Sender<()>,
    activation: oneshot::Receiver<Result<(), RuntimeError>>,
}

pub(crate) struct PublishedAdminSurfaceReload {
    activation: oneshot::Receiver<Result<(), RuntimeError>>,
    epoch_revision: u64,
}

impl PreparedAdminSurfaceReload {
    pub(crate) fn publish(self, epoch_revision: u64) -> PublishedAdminSurfaceReload {
        // A vanished process owner also closes the activation channel.
        let _ = self.publish.send(());
        PublishedAdminSurfaceReload {
            activation: self.activation,
            epoch_revision,
        }
    }
}

impl PublishedAdminSurfaceReload {
    pub(crate) async fn finish(self) -> Result<(), RuntimeError> {
        self.activation
            .await
            .unwrap_or_else(|_| Err(admin_supervisor_closed()))
            .map_err(|source| RuntimeError::AdminSurfaceActivation {
                epoch_revision: self.epoch_revision,
                source: Box::new(source),
            })
    }
}

fn admin_supervisor_closed() -> RuntimeError {
    RuntimeError::Config("admin surface reload supervisor closed".to_string())
}

pub(crate) struct ReloadCoordinator {
    static_config: StaticConfig,
    config_source: ServerConfigSource,
    reload_host: Option<Arc<dyn RuntimePluginHost>>,
    reload_serial: Arc<AsyncMutex<()>>,
    admin_surfaces: Option<mpsc::Sender<AdminSurfaceReloadRequest>>,
    shutdown_requested_tx: watch::Sender<bool>,
    shutdown_tx: std::sync::Mutex<Option<oneshot::Sender<()>>>,
}

impl ReloadCoordinator {
    pub(crate) fn new(
        static_config: StaticConfig,
        config_source: ServerConfigSource,
        reload_host: Option<Arc<dyn RuntimePluginHost>>,
        admin_surfaces: Option<mpsc::Sender<AdminSurfaceReloadRequest>>,
    ) -> Self {
        Self {
            static_config,
            config_source,
            reload_host,
            admin_surfaces,
            reload_serial: Arc::new(AsyncMutex::new(())),
            shutdown_requested_tx: watch::channel(false).0,
            shutdown_tx: std::sync::Mutex::new(None),
        }
    }

    pub(crate) fn static_config(&self) -> &StaticConfig {
        &self.static_config
    }

    pub(crate) fn config_source(&self) -> &ServerConfigSource {
        &self.config_source
    }

    pub(crate) fn reload_host(&self) -> Option<&Arc<dyn RuntimePluginHost>> {
        self.reload_host.as_ref()
    }

    pub(crate) async fn lock_reload_serial(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.reload_serial.lock().await
    }

    pub(crate) async fn lock_reload_serial_owned(&self) -> tokio::sync::OwnedMutexGuard<()> {
        Arc::clone(&self.reload_serial).lock_owned().await
    }

    pub(crate) fn try_lock_reload_serial(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        self.reload_serial.try_lock().ok()
    }

    pub(crate) async fn prepare_admin_surfaces(
        &self,
        selections: impl FnOnce() -> Vec<AdminSurfaceSelection>,
    ) -> Result<Option<PreparedAdminSurfaceReload>, RuntimeError> {
        let Some(supervisor) = &self.admin_surfaces else {
            return Ok(None);
        };
        let (ready_tx, ready_rx) = oneshot::channel();
        let (publish, publication) = oneshot::channel();
        let (activated, activation) = oneshot::channel();
        supervisor
            .send(AdminSurfaceReloadRequest {
                selections: selections(),
                prepared: ready_tx,
                publication,
                activated,
            })
            .await
            .map_err(|_| admin_supervisor_closed())?;
        ready_rx.await.map_err(|_| admin_supervisor_closed())??;
        Ok(Some(PreparedAdminSurfaceReload {
            publish,
            activation,
        }))
    }

    pub(crate) fn install_shutdown_tx(&self, shutdown_tx: oneshot::Sender<()>) {
        *self
            .shutdown_tx
            .lock()
            .expect("shutdown mutex should not be poisoned") = Some(shutdown_tx);
    }

    pub(crate) fn is_shutting_down(&self) -> bool {
        *self.shutdown_requested_tx.borrow()
    }

    pub(crate) fn mark_shutting_down(&self) {
        self.shutdown_requested_tx.send_replace(true);
    }

    pub(crate) fn subscribe_shutdown_requested(&self) -> watch::Receiver<bool> {
        self.shutdown_requested_tx.subscribe()
    }

    pub(crate) fn request_shutdown(&self) -> bool {
        self.mark_shutting_down();
        self.shutdown_tx
            .lock()
            .expect("shutdown mutex should not be poisoned")
            .take()
            .is_some_and(|shutdown_tx| shutdown_tx.send(()).is_ok())
    }
}
