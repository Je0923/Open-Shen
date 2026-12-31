//! The tower glue: `tower reload` reads the pack's tower tables again on every game.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use open_shen_ecs::prelude::{Registrar, Resource, World};
use open_shen_feature_tower::{check_reload, reload_tables};
use open_shen_resources::{LoadError, PackDir, ResourcesConfig, TowerTables};
use open_shen_transport::catalogue::{game, node};
use open_shen_transport::proto::{ListServersReq, TowerReloadReq, TowerReloadRsp};
use open_shen_transport::{Broker, BrokerError, Context, Delivery, ServerId, ServiceKind};
use open_shen_types::Retcode;
use tokio::task::JoinSet;
use tokio::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::runtime::RuntimeEnv;

const LIST_TIMEOUT: Duration = Duration::from_secs(2);
/// Waited on each game; with `LIST_TIMEOUT`, it fits the console's default 10 s reply timeout.
const RELOAD_TIMEOUT: Duration = Duration::from_secs(6);

/// The tower tables `tower reload` last read.
///
/// A world started later swaps them in at init.
#[derive(Resource, Clone, Default)]
pub struct TowerReload {
    /// `resources.path`, read again on each reload.
    pack: PathBuf,
    latest: Arc<Mutex<Option<Arc<TowerTables>>>>,
    /// Held across a whole reload, apart from `latest`, which a world starting mid-reload reads.
    running: Arc<Mutex<()>>,
}

impl TowerReload {
    pub(crate) fn new(pack: PathBuf) -> Self {
        Self {
            pack,
            latest: Arc::default(),
            running: Arc::default(),
        }
    }

    fn latest(&self) -> Option<Arc<TowerTables>> {
        let latest = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
        latest.clone()
    }
}

/// Reads the pack's tower tables again, checks them, then swaps them into every world.
///
/// Blocking, and one reload runs at a time. Returns the row count and the worlds swapped.
pub(crate) fn reload(env: &RuntimeEnv) -> Result<(usize, usize), String> {
    let _running = env
        .tower
        .running
        .lock()
        .unwrap_or_else(PoisonError::into_inner);

    let config = ResourcesConfig { path: env.tower.pack.clone() };
    let pack = PackDir::open(&config).map_err(|error| error.to_string())?;
    let tables = TowerTables::load(&pack).map_err(|errors| LoadError(errors).to_string())?;
    let rows = check_reload(&tables).map_err(|error| error.to_string())?;
    let tables = Arc::new(tables);

    // Stored first, so a world starting during the loop below swaps them in at init.
    *env.tower
        .latest
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(tables.clone());

    let runtime = tokio::runtime::Handle::current();
    let mut swapped = 0;
    for world in env.directory.handles() {
        let tables = tables.clone();
        let ran = runtime.block_on(world.run(move |cx| reload_tables(cx.world, tables)));
        match ran {
            Ok(reloaded) => swapped += usize::from(reloaded),
            Err(error) => debug!("tower reload skipped a world: {error}"),
        }
    }

    Ok((rows, swapped))
}

/// One game's answer to `tower.reload`: the rows it read, or why it kept the old tables.
pub(crate) type GameReload = (ServerId, Result<usize, String>);

/// Answers this game's `tower.reload` until `stop`, one reload at a time.
pub(crate) async fn serve_reloads(
    env: &RuntimeEnv,
    stop: CancellationToken,
) -> Result<(), BrokerError> {
    let route = env
        .broker
        .route_to(&game::TOWER_RELOAD, env.broker.identity().id);
    let mut requests = env.broker.serve(&route, Delivery::Fanout).await?;
    let env = env.clone();
    tokio::spawn(async move {
        loop {
            let request = tokio::select! {
                () = stop.cancelled() => break,
                Some(request) = requests.next() => request,
            };

            let rsp = answer_reload(env.clone()).await;
            if let Err(error) = request.reply(&rsp).await {
                debug!("tower reload reply dropped: {error}");
            }
        }
    });

    Ok(())
}

async fn answer_reload(env: RuntimeEnv) -> TowerReloadRsp {
    let reloaded = tokio::task::spawn_blocking(move || reload(&env)).await;
    match reloaded.unwrap_or_else(|error| Err(error.to_string())) {
        Ok((rows, worlds)) => {
            info!("tower reload read {rows} schedule rows into {worlds} worlds");
            TowerReloadRsp {
                retcode: Retcode::SUCC.0,
                rows: u32::try_from(rows).unwrap_or(u32::MAX),
                ..TowerReloadRsp::default()
            }
        }
        Err(reason) => {
            warn!("tower reload kept the old tables: {reason}");
            TowerReloadRsp {
                retcode: Retcode::FAIL.0,
                reason,
                ..TowerReloadRsp::default()
            }
        }
    }
}

/// Asks every game of the region, this one included, to reload its tower tables.
///
/// Blocking. One answer per game, lowest id first.
pub(crate) fn reload_region(env: &RuntimeEnv) -> Vec<GameReload> {
    let runtime = tokio::runtime::Handle::current();
    runtime.block_on(ask_games(env.broker.clone()))
}

async fn ask_games(broker: Broker) -> Vec<GameReload> {
    let mut asking = JoinSet::new();
    for game in region_games(&broker).await {
        let broker = broker.clone();
        asking.spawn(async move {
            let route = broker.route_to(&game::TOWER_RELOAD, game);
            let request = TowerReloadReq::default();
            let context = Context::new_trace();
            let asked = broker
                .request_with_timeout(&route, &request, &context, RELOAD_TIMEOUT)
                .await;
            let answer = match asked {
                Ok(rsp) if rsp.retcode == Retcode::SUCC.0 => Ok(rsp.rows as usize),
                Ok(rsp) => Err(rsp.reason),
                Err(error) => Err(error.to_string()),
            };

            (game, answer)
        });
    }

    let mut answers = asking.join_all().await;
    answers.sort_by_key(|(game, _)| *game);

    answers
}

/// The games node lists, and this one, which node may not list yet.
async fn region_games(broker: &Broker) -> Vec<ServerId> {
    let request = ListServersReq {
        kind: u32::from(ServiceKind::Game as u8),
        ..ListServersReq::default()
    };
    let route = broker.route(&node::SERVER_LIST);
    let listed = broker
        .request_with_timeout(&route, &request, &Context::new_trace(), LIST_TIMEOUT)
        .await;
    let mut games: Vec<ServerId> = match listed {
        Ok(rsp) if rsp.retcode == Retcode::SUCC.0 => rsp
            .servers
            .iter()
            .filter_map(|server| ServerId::new(server.server_id))
            .collect(),
        Ok(rsp) => {
            warn!(
                "tower reload reaches only this game: node answered retcode {}",
                rsp.retcode
            );
            Vec::new()
        }
        Err(error) => {
            warn!("tower reload reaches only this game: {error}");
            Vec::new()
        }
    };
    games.push(broker.identity().id);
    games.sort();
    games.dedup();

    games
}

pub(super) fn register(r: &mut Registrar) {
    r.init_world(|world, _| swap_in_reloaded(world));
}

/// A world started after a `tower reload` serves the reloaded tables, not the pack's.
fn swap_in_reloaded(world: &mut World) {
    let reloaded = world
        .get_resource::<TowerReload>()
        .and_then(TowerReload::latest);
    if let Some(tables) = reloaded {
        reload_tables(world, tables);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::testing::{empty_registry, env};

    const PACK_MINIMAL: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../crates/open-shen-resources/tests/fixtures/pack-minimal"
    );

    #[tokio::test]
    async fn a_region_reload_reaches_this_game_through_the_broker() {
        let mut env = env(empty_registry());
        env.tower = TowerReload::new(PACK_MINIMAL.into());
        serve_reloads(&env, CancellationToken::new()).await.unwrap();

        let region = env.clone();
        let answers = tokio::task::spawn_blocking(move || reload_region(&region));

        let own = env.broker.identity().id;
        assert_eq!(answers.await.unwrap(), [(own, Ok(1))]);
    }

    #[tokio::test]
    async fn a_reload_of_a_missing_pack_refuses_and_stores_nothing() {
        let mut env = env(empty_registry());
        env.tower = TowerReload::new(PathBuf::from(PACK_MINIMAL).join("no-such-pack"));

        let reloaded = reload(&env);

        assert!(reloaded.is_err());
        assert!(env.tower.latest().is_none());
    }
}
