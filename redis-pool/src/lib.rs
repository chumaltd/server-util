use std::{sync::LazyLock, time::Duration};

use deadpool::managed::{self, Timeouts};
use deadpool_redis::Runtime;
use log::error;
use server_conf::SV_CONF;

pub use manager::{Connection, Manager};

mod manager;
pub mod rds;

pub type Pool = managed::Pool<Manager, Connection>;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

pub static RDS_POOL: LazyLock<Pool> = LazyLock::new(|| init_pool().unwrap());

fn init_pool() -> Result<Pool, Box<dyn std::error::Error>> {
    let conf = SV_CONF.redis.as_ref();
    let url = conf.map_or("redis://[::1]/", |redis| redis.url.as_str());
    let tls = conf.and_then(|redis| redis.tls.as_ref());
    let verify_host = conf.and_then(|redis| redis.tls_verify_host).unwrap_or(true);
    let manager = Manager::new(url, tls, verify_host).inspect_err(|error| error!("{error}"))?;
    let timeouts = Timeouts {
        wait: Some(DEFAULT_TIMEOUT),
        create: Some(DEFAULT_TIMEOUT),
        recycle: Some(DEFAULT_TIMEOUT),
    };
    Ok(Pool::builder(manager)
        .timeouts(timeouts)
        .runtime(Runtime::Tokio1)
        .build()?)
}
