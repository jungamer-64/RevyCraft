use super::{
    AdminSurfaceCapabilitySet, AdminSurfaceGeneration, AdminSurfaceHostApiV9,
    AdminSurfaceInstanceDeclaration, AdminSurfacePauseView, AdminSurfaceProfileId,
    AdminSurfaceStatusView, Arc, Path, PluginFailureAction, PluginFailureDispatch,
    PluginGenerationId, PluginKind, RuntimeError,
};

pub(crate) struct LoadedAdminSurfaceProfile {
    generation: Arc<AdminSurfaceGeneration>,
    failures: Arc<PluginFailureDispatch>,
}

impl LoadedAdminSurfaceProfile {
    pub(crate) const fn new(
        generation: Arc<AdminSurfaceGeneration>,
        failures: Arc<PluginFailureDispatch>,
    ) -> Self {
        Self {
            generation,
            failures,
        }
    }

    pub(crate) fn current_generation(&self) -> Arc<AdminSurfaceGeneration> {
        Arc::clone(&self.generation)
    }

    fn profile_id(&self) -> &AdminSurfaceProfileId {
        &self.generation.profile_id
    }

    fn capability_set(&self) -> AdminSurfaceCapabilitySet {
        self.generation.capabilities.clone()
    }

    fn plugin_generation_id(&self) -> Option<PluginGenerationId> {
        Some(self.generation.generation_id)
    }

    fn handle_error<T>(&self, result: Result<T, String>) -> Result<T, RuntimeError> {
        match result {
            Ok(value) => Ok(value),
            Err(message) => {
                match self.failures.handle_runtime_failure(
                    PluginKind::AdminSurface,
                    &self.generation.plugin_id,
                    &message,
                ) {
                    PluginFailureAction::Skip | PluginFailureAction::Quarantine => {
                        Err(RuntimeError::Config(message))
                    }
                    PluginFailureAction::FailFast => Err(RuntimeError::PluginFatal(message)),
                }
            }
        }
    }

    fn declare_instance(
        &self,
        instance_id: &str,
        surface_config_path: Option<&Path>,
    ) -> Result<AdminSurfaceInstanceDeclaration, RuntimeError> {
        self.generation
            .declare_instance(instance_id, surface_config_path)
            .map_err(RuntimeError::Config)
    }

    fn prepare(
        &self,
        instance_id: &str,
        surface_config_path: Option<&Path>,
        host_api: AdminSurfaceHostApiV9,
    ) -> Result<AdminSurfaceStatusView, RuntimeError> {
        self.generation
            .prepare(instance_id, surface_config_path, host_api)
            .map_err(RuntimeError::Config)
    }

    fn pause_for_upgrade(
        &self,
        instance_id: &str,
        host_api: AdminSurfaceHostApiV9,
    ) -> Result<AdminSurfacePauseView, RuntimeError> {
        self.handle_error(self.generation.pause_for_upgrade(instance_id, host_api))
    }

    fn resume_from_upgrade(
        &self,
        instance_id: &str,
        surface_config_path: Option<&Path>,
        resume_payload: &[u8],
        host_api: AdminSurfaceHostApiV9,
    ) -> Result<AdminSurfaceStatusView, RuntimeError> {
        self.handle_error(self.generation.resume_from_upgrade(
            instance_id,
            surface_config_path,
            resume_payload,
            host_api,
        ))
    }

    fn set_admission(
        &self,
        instance_id: &str,
        host_api: AdminSurfaceHostApiV9,
        accepting: bool,
    ) -> Result<(), RuntimeError> {
        self.generation
            .set_admission(instance_id, host_api, accepting)
            .map_err(RuntimeError::Config)
    }

    fn resume_after_upgrade_rollback(
        &self,
        instance_id: &str,
        host_api: AdminSurfaceHostApiV9,
    ) -> Result<AdminSurfaceStatusView, RuntimeError> {
        self.handle_error(
            self.generation
                .resume_after_upgrade_rollback(instance_id, host_api),
        )
    }

    fn shutdown(
        &self,
        instance_id: &str,
        host_api: AdminSurfaceHostApiV9,
    ) -> Result<(), RuntimeError> {
        self.generation
            .shutdown(instance_id, host_api)
            .map_err(RuntimeError::Config)
    }
}

impl crate::runtime::AdminSurfaceProfileHandle for LoadedAdminSurfaceProfile {
    fn profile_id(&self) -> &AdminSurfaceProfileId {
        Self::profile_id(self)
    }

    fn capability_set(&self) -> AdminSurfaceCapabilitySet {
        Self::capability_set(self)
    }

    fn plugin_generation_id(&self) -> Option<PluginGenerationId> {
        Self::plugin_generation_id(self)
    }

    fn declare_instance(
        &self,
        instance_id: &str,
        surface_config_path: Option<&Path>,
    ) -> Result<AdminSurfaceInstanceDeclaration, crate::PluginHostError> {
        Self::declare_instance(self, instance_id, surface_config_path)
    }

    fn prepare(
        &self,
        instance_id: &str,
        surface_config_path: Option<&Path>,
        host_api: AdminSurfaceHostApiV9,
    ) -> Result<AdminSurfaceStatusView, crate::PluginHostError> {
        Self::prepare(self, instance_id, surface_config_path, host_api)
    }

    fn pause_for_upgrade(
        &self,
        instance_id: &str,
        host_api: AdminSurfaceHostApiV9,
    ) -> Result<AdminSurfacePauseView, crate::PluginHostError> {
        Self::pause_for_upgrade(self, instance_id, host_api)
    }

    fn resume_from_upgrade(
        &self,
        instance_id: &str,
        surface_config_path: Option<&Path>,
        resume_payload: &[u8],
        host_api: AdminSurfaceHostApiV9,
    ) -> Result<AdminSurfaceStatusView, crate::PluginHostError> {
        Self::resume_from_upgrade(
            self,
            instance_id,
            surface_config_path,
            resume_payload,
            host_api,
        )
    }

    fn set_admission(
        &self,
        instance_id: &str,
        host_api: AdminSurfaceHostApiV9,
        accepting: bool,
    ) -> Result<(), crate::PluginHostError> {
        Self::set_admission(self, instance_id, host_api, accepting)
    }

    fn resume_after_upgrade_rollback(
        &self,
        instance_id: &str,
        host_api: AdminSurfaceHostApiV9,
    ) -> Result<AdminSurfaceStatusView, crate::PluginHostError> {
        Self::resume_after_upgrade_rollback(self, instance_id, host_api)
    }

    fn shutdown(
        &self,
        instance_id: &str,
        host_api: AdminSurfaceHostApiV9,
    ) -> Result<(), crate::PluginHostError> {
        Self::shutdown(self, instance_id, host_api)
    }
}
