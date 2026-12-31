//! The tower tables a world serves and the swap `tower reload` performs.

use std::sync::Arc;

use open_shen_ecs::prelude::*;
use open_shen_resources::{ResourcePack, TowerTables};

use crate::record;

/// The tables `tower reload` last read, kept on the world.
#[derive(Resource, Clone, Default)]
struct ReloadedTowerTables {
    tables: Option<Arc<TowerTables>>,
}

/// A cheap handle to the tower tables a world serves.
#[derive(Clone)]
pub struct TowerTablesView {
    data: Arc<ResourcePack>,
    reloaded: Option<Arc<TowerTables>>,
}

impl TowerTablesView {
    pub fn tables(&self) -> &TowerTables {
        self.reloaded
            .as_deref()
            .unwrap_or_else(|| self.data.tower())
    }
}

/// The tower tables the world serves, reloaded ones first.
pub fn tower_view(world: &World) -> TowerTablesView {
    let reloaded = world
        .get_resource::<ReloadedTowerTables>()
        .and_then(|resource| resource.tables.clone());

    TowerTablesView {
        data: world.resource::<GameData>().0.clone(),
        reloaded,
    }
}

/// Why `tower reload` refused its tables.
#[derive(Debug, thiserror::Error)]
pub enum ReloadError {
    /// A missing schedule file loads as an empty table.
    #[error("the tower schedule has no rows")]
    NoSchedules,
}

/// The startup row check against reloaded tables, all or nothing, giving the schedule count.
pub fn check_reload(tables: &TowerTables) -> Result<usize, ReloadError> {
    if tables.schedules.is_empty() {
        return Err(ReloadError::NoSchedules);
    }

    Ok(tables.schedules.len())
}

/// Swaps in reloaded tables, then refreshes every player in the world.
///
/// False when already held.
pub fn reload_tables(world: &mut World, tables: Arc<TowerTables>) -> bool {
    let mut reloaded = world
        .get_resource::<ReloadedTowerTables>()
        .cloned()
        .unwrap_or_default();
    if reloaded
        .tables
        .as_ref()
        .is_some_and(|held| Arc::ptr_eq(held, &tables))
    {
        return false;
    }

    reloaded.tables = Some(tables);
    world.insert_resource(reloaded);

    let players: Vec<Entity> = world
        .resource::<PlayerIndex>()
        .iter()
        .map(|(_, player)| player)
        .collect();
    for player in players {
        record::refresh_and_notify(world, player);
    }

    true
}

#[cfg(test)]
mod tests {
    use open_shen_resources::TowerRotation;

    use super::*;
    use crate::TowerScheduleId;
    use crate::record::TowerRecords;
    use crate::testing::{Harness, PREVIOUS_SCHEDULE, at, tower_tables as fixture_tables};

    #[test]
    fn check_reload_refuses_a_pack_without_schedule_rows() {
        assert!(matches!(
            check_reload(&TowerTables::default()),
            Err(ReloadError::NoSchedules)
        ));
        assert_eq!(check_reload(&fixture_tables()).unwrap(), 2);
    }

    #[test]
    fn reloading_tables_refreshes_the_player_schedule_and_keeps_the_new_tables() {
        let mut harness = Harness::new();
        let mut tables = fixture_tables();
        tables.rotation = Some(TowerRotation {
            periods: vec![PREVIOUS_SCHEDULE],
            start: at("2026-11-17 00:00:00"),
            interval_days: 7,
        });
        let reloaded = Arc::new(tables);

        assert!(reload_tables(&mut harness.world, reloaded.clone()));
        assert!(!reload_tables(&mut harness.world, reloaded));
        harness.settle();

        let records = harness.world.get::<TowerRecords>(harness.player).unwrap();
        assert_eq!(records.schedule, Some(TowerScheduleId(PREVIOUS_SCHEDULE)));
        let view = tower_view(&harness.world);
        let rotation = view.tables().rotation.as_ref().unwrap();
        assert_eq!(rotation.periods, [PREVIOUS_SCHEDULE]);
    }
}
