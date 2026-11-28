use super::{AdminPermission, AdminSurfaceSelection, OnlineAuthKeys};
use crate::RuntimeError;
use crate::config::ServerConfig;
use mc_content_canonical::canonical_content;
use mc_plugin_contract::codec::admin_surface::AdminSurfaceInstanceDeclaration;
use mc_plugin_contract::codec::auth::AuthMode;
use mc_plugin_contract::codec::gameplay::GameplaySessionSnapshot;
use mc_plugin_host::registry::LoadedPluginSet;
use mc_plugin_host::runtime::{AdminSurfaceProfileHandle, AuthProfileHandle, StorageProfileHandle};
use revy_voxel_core::{AdapterId, GameplayProfileId, ServerCore};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RemoteAdminPrincipal {
    pub(crate) principal_id: String,
    pub(crate) permissions: Vec<AdminPermission>,
}

impl RemoteAdminPrincipal {
    #[must_use]
    pub(crate) fn new(principal_id: impl Into<String>, permissions: Vec<AdminPermission>) -> Self {
        Self {
            principal_id: principal_id.into(),
            permissions,
        }
    }
}

#[derive(Clone)]
pub(crate) struct ResolvedRuntimeSelection {
    pub(crate) config: ServerConfig,
    pub(crate) loaded_plugins: LoadedPluginSet,
    pub(crate) auth_profile: Arc<dyn AuthProfileHandle>,
    pub(crate) bedrock_auth_profile: Option<Arc<dyn AuthProfileHandle>>,
    pub(crate) admin_surfaces: Vec<ResolvedAdminSurfaceSelection>,
    pub(crate) remote_admin_principals: HashMap<String, RemoteAdminPrincipal>,
}

#[derive(Clone)]
pub(crate) struct ResolvedAdminSurfaceSelection {
    pub(crate) instance_id: String,
    pub(crate) surface_config_path: Option<PathBuf>,
    pub(crate) profile: Arc<dyn AdminSurfaceProfileHandle>,
    declaration: AdminSurfaceInstanceDeclaration,
}

impl ResolvedRuntimeSelection {
    pub(crate) fn process_admin_surfaces(&self) -> Vec<AdminSurfaceSelection> {
        self.admin_surfaces
            .iter()
            .map(|surface| AdminSurfaceSelection {
                instance_id: surface.instance_id.clone(),
                surface_config_path: surface.surface_config_path.clone(),
                profile: Arc::clone(&surface.profile),
                required_process_resources: surface.declaration.required_process_resources.clone(),
                tcp_listen_address: surface.declaration.tcp_listen_address,
            })
            .collect()
    }
}

pub(crate) struct BootstrapSelectionResolution {
    pub(crate) selection: ResolvedRuntimeSelection,
    pub(crate) storage_profile: Arc<dyn StorageProfileHandle>,
    pub(crate) online_auth_keys: Option<Arc<OnlineAuthKeys>>,
    pub(crate) core: ServerCore,
}

pub(crate) struct SelectionResolver;

impl SelectionResolver {
    pub(crate) fn content_behavior() -> std::sync::Arc<dyn revy_voxel_semantic::ContentBehavior> {
        canonical_content()
    }

    pub(crate) fn gameplay_profile_for_adapter(
        config: &ServerConfig,
        adapter_id: &str,
    ) -> GameplayProfileId {
        config
            .profiles
            .gameplay_map
            .get(&AdapterId::new(adapter_id))
            .cloned()
            .unwrap_or_else(|| config.profiles.default_gameplay.clone())
    }

    pub(crate) fn core_config(config: &ServerConfig) -> revy_voxel_core::CoreConfig {
        revy_voxel_core::CoreConfig {
            level_name: config.bootstrap.level_name.clone(),
            seed: 0,
            max_players: config.network.max_players,
            view_distance: config.bootstrap.view_distance,
            game_mode: config.bootstrap.game_mode,
            difficulty: config.bootstrap.difficulty,
            ..revy_voxel_core::CoreConfig::default()
        }
    }

    pub(crate) fn resolve_bootstrap(
        config: &ServerConfig,
        loaded_plugins: LoadedPluginSet,
    ) -> Result<BootstrapSelectionResolution, RuntimeError> {
        let storage_profile = Self::resolve_storage_profile(config, &loaded_plugins)?;
        let selection = Self::resolve(config.clone(), loaded_plugins, &[])?;
        let online_auth_keys = if config.bootstrap.online_mode {
            Some(Arc::new(OnlineAuthKeys::generate()?))
        } else {
            None
        };
        let snapshot = storage_profile.load_snapshot(&config.bootstrap.world_dir)?;
        let core_config = Self::core_config(config);
        let core = match snapshot {
            Some(snapshot) => {
                ServerCore::from_snapshot(core_config, snapshot, Self::content_behavior())
            }
            None => ServerCore::new(core_config, Self::content_behavior()),
        };
        Ok(BootstrapSelectionResolution {
            selection,
            storage_profile,
            online_auth_keys,
            core,
        })
    }

    pub(crate) fn resolve(
        config: ServerConfig,
        loaded_plugins: LoadedPluginSet,
        active_gameplay_sessions: &[GameplaySessionSnapshot],
    ) -> Result<ResolvedRuntimeSelection, RuntimeError> {
        Self::ensure_candidate_gameplay_profiles_active(&config, active_gameplay_sessions)?;
        let auth_profile = loaded_plugins
            .resolve_auth_profile(config.profiles.auth.as_str())
            .ok_or_else(|| {
                RuntimeError::Config(format!("unknown auth-profile `{}`", config.profiles.auth))
            })?;
        match (config.bootstrap.online_mode, auth_profile.mode()?) {
            (true, AuthMode::Online) | (false, AuthMode::Offline) => {}
            (true, mode) => {
                return Err(RuntimeError::Config(format!(
                    "online-mode=true requires an online auth profile, got {mode:?}"
                )));
            }
            (false, mode) => {
                return Err(RuntimeError::Config(format!(
                    "online-mode=false requires an offline auth profile, got {mode:?}"
                )));
            }
        }

        let bedrock_auth_profile = Self::resolve_bedrock_auth(&config, &loaded_plugins)?;
        let admin_surfaces = Self::resolve_admin_surface_selections(&config, &loaded_plugins)?;
        let remote_admin_principals =
            Self::materialize_remote_admin_principals(&config, &admin_surfaces)?;

        Ok(ResolvedRuntimeSelection {
            config,
            loaded_plugins,
            auth_profile,
            bedrock_auth_profile,
            admin_surfaces,
            remote_admin_principals,
        })
    }

    pub(crate) fn resolve_bedrock_auth(
        config: &ServerConfig,
        loaded_plugins: &LoadedPluginSet,
    ) -> Result<Option<Arc<dyn AuthProfileHandle>>, RuntimeError> {
        if config.topology.be_enabled {
            let profile = loaded_plugins
                .resolve_auth_profile(config.profiles.bedrock_auth.as_str())
                .ok_or_else(|| {
                    RuntimeError::Config(format!(
                        "unknown bedrock-auth-profile `{}`",
                        config.profiles.bedrock_auth
                    ))
                })?;
            match profile.mode()? {
                AuthMode::BedrockOffline | AuthMode::BedrockXbl => {}
                mode => {
                    return Err(RuntimeError::Config(format!(
                        "bedrock-auth-profile requires a bedrock auth mode, got {mode:?}"
                    )));
                }
            }
            Ok(Some(profile))
        } else {
            Ok(None)
        }
    }

    pub(crate) fn materialize_remote_admin_principals(
        config: &ServerConfig,
        surfaces: &[ResolvedAdminSurfaceSelection],
    ) -> Result<HashMap<String, RemoteAdminPrincipal>, RuntimeError> {
        let mut principals = config
            .admin
            .principals
            .iter()
            .map(|(principal_id, principal)| {
                (
                    principal_id.clone(),
                    RemoteAdminPrincipal::new(principal_id.clone(), principal.permissions.clone()),
                )
            })
            .collect::<HashMap<_, _>>();
        let mut resource_claims = HashSet::new();
        let mut fixed_listen_addresses = HashSet::new();
        for surface in surfaces {
            if let Some(address) = surface.declaration.tcp_listen_address
                && address.port() != 0
                && !fixed_listen_addresses.insert(address)
            {
                return Err(RuntimeError::Config(format!(
                    "admin TCP address `{address}` is claimed more than once"
                )));
            }
            for name in &surface.declaration.required_process_resources {
                if !resource_claims.insert(name) {
                    return Err(RuntimeError::Config(format!(
                        "admin process resource `{name}` is claimed more than once"
                    )));
                }
            }
            for principal in &surface.declaration.principals {
                let permissions = &principal.permissions;
                match principals.get(&principal.principal_id) {
                    Some(existing) if existing.permissions != *permissions => {
                        return Err(RuntimeError::Config(format!(
                            "admin principal `{}` permissions conflicted between host config and admin surface `{}`",
                            principal.principal_id, surface.instance_id
                        )));
                    }
                    Some(_) => {}
                    None => {
                        principals.insert(
                            principal.principal_id.clone(),
                            RemoteAdminPrincipal::new(
                                principal.principal_id.clone(),
                                permissions.clone(),
                            ),
                        );
                    }
                }
            }
        }
        Ok(principals)
    }

    fn resolve_admin_surface_selections(
        config: &ServerConfig,
        loaded_plugins: &LoadedPluginSet,
    ) -> Result<Vec<ResolvedAdminSurfaceSelection>, RuntimeError> {
        let mut surfaces = config.admin.surfaces.iter().collect::<Vec<_>>();
        surfaces.sort_by(|left, right| left.0.cmp(right.0));
        surfaces
            .into_iter()
            .map(|(instance_id, surface)| {
                let profile_id = surface.profile.to_string();
                let profile = loaded_plugins
                    .resolve_admin_surface_profile(&profile_id)
                    .ok_or_else(|| {
                        RuntimeError::Config(format!(
                            "unknown admin-surface profile `{profile_id}` for surface `{instance_id}`"
                        ))
                    })?;
                let declaration = profile.declare_instance(instance_id, surface.config.as_deref())?;
                Ok(ResolvedAdminSurfaceSelection {
                    declaration,
                    instance_id: instance_id.clone(),
                    surface_config_path: surface.config.clone(),
                    profile,
                })
            })
            .collect()
    }

    pub(crate) fn ensure_candidate_gameplay_profiles_active(
        candidate: &ServerConfig,
        active_gameplay_sessions: &[GameplaySessionSnapshot],
    ) -> Result<(), RuntimeError> {
        let mut active_profiles = HashSet::new();
        let _ = active_profiles.insert(candidate.profiles.default_gameplay.clone());
        active_profiles.extend(candidate.profiles.gameplay_map.values().cloned());
        for session in active_gameplay_sessions {
            if !active_profiles.contains(&session.gameplay_profile) {
                return Err(RuntimeError::Config(format!(
                    "cannot remove gameplay profile `{}` while sessions are still using it",
                    session.gameplay_profile.as_str()
                )));
            }
        }
        Ok(())
    }

    pub(crate) fn resolve_storage_profile(
        config: &ServerConfig,
        loaded_plugins: &LoadedPluginSet,
    ) -> Result<Arc<dyn StorageProfileHandle>, RuntimeError> {
        loaded_plugins
            .resolve_storage_profile(config.bootstrap.storage_profile.as_str())
            .ok_or_else(|| {
                RuntimeError::Config(format!(
                    "unknown storage-profile `{}`",
                    config.bootstrap.storage_profile.as_str()
                ))
            })
    }
}
