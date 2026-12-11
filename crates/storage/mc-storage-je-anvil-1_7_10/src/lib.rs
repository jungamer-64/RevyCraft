mod chunk_nbt;
mod level;
mod nbt;
mod playerdata;
mod region;

#[cfg(test)]
mod tests;

use mc_storage_common::{AnvilWorld, StorageAdapter, StorageError, save_anvil_checkpoint};
use revy_voxel_semantic::WorldSnapshot;
use std::path::Path;

const LEVEL_DAT: &str = "level.dat";
const PLAYERDATA_DIR: &str = "playerdata";
const REGION_DIR: &str = "region";
pub const JE_1_7_10_STORAGE_PROFILE_ID: &str = "je-anvil-1_7_10";

#[derive(Default)]
pub struct Je1710StorageAdapter;

impl StorageAdapter for Je1710StorageAdapter {
    fn load_snapshot(&self, world_dir: &Path) -> Result<Option<WorldSnapshot>, StorageError> {
        let Some(world) = AnvilWorld::open(world_dir)? else {
            return Ok(None);
        };
        let world_dir = world.path();
        let level_path = world_dir.join(LEVEL_DAT);
        if !level_path.try_exists()? {
            return Ok(None);
        }
        let meta = level::read_level_dat(&level_path)?;
        let (chunks, block_entities) = region::read_regions(&world_dir.join(REGION_DIR))?;
        let players = playerdata::read_playerdata(&world_dir.join(PLAYERDATA_DIR))?;
        Ok(Some(WorldSnapshot {
            meta,
            chunks,
            block_entities,
            players,
        }))
    }

    fn save_snapshot(
        &self,
        world_dir: &Path,
        snapshot: &WorldSnapshot,
    ) -> Result<(), StorageError> {
        save_anvil_checkpoint(world_dir, |stage| {
            level::write_level_dat(&stage.join(LEVEL_DAT), &snapshot.meta)?;
            region::write_regions(
                &stage.join(REGION_DIR),
                &snapshot.chunks,
                &snapshot.block_entities,
            )?;
            playerdata::write_playerdata(&stage.join(PLAYERDATA_DIR), &snapshot.players)
        })
    }
}
