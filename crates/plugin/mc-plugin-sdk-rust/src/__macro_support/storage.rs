use crate::storage::RustStoragePlugin;
use mc_plugin_contract::codec::storage::{StorageRequest, StorageResponse};
use mc_storage_common::StorageError;
use std::path::Path;

pub fn handle_storage_request<P: RustStoragePlugin>(
    plugin: &P,
    request: StorageRequest,
) -> Result<StorageResponse, String> {
    match request {
        StorageRequest::Describe => Ok(StorageResponse::Descriptor(plugin.descriptor())),
        StorageRequest::CapabilitySet => Ok(StorageResponse::CapabilitySet(
            crate::capabilities::storage_announcement(&plugin.capability_set()),
        )),
        StorageRequest::LoadSnapshot { world_dir } => plugin
            .load_snapshot(Path::new(&world_dir))
            .map(StorageResponse::Snapshot)
            .or_else(map_storage_error),
        StorageRequest::SaveSnapshot {
            world_dir,
            snapshot,
        } => plugin
            .save_snapshot(Path::new(&world_dir), &snapshot)
            .map(|()| StorageResponse::Empty)
            .or_else(map_storage_error),
        StorageRequest::ExportRuntimeState { world_dir } => plugin
            .export_runtime_state(Path::new(&world_dir))
            .map(StorageResponse::Snapshot)
            .or_else(map_storage_error),
        StorageRequest::ImportRuntimeState {
            world_dir,
            snapshot,
        } => plugin
            .import_runtime_state(Path::new(&world_dir), &snapshot)
            .map(|()| StorageResponse::Empty)
            .or_else(map_storage_error),
    }
}

fn map_storage_error(error: StorageError) -> Result<StorageResponse, String> {
    match error {
        StorageError::CheckpointPending(message) => Ok(StorageResponse::CheckpointPending(message)),
        error => Err(error.to_string()),
    }
}
