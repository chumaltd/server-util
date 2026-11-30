use log::error;
pub use deadpool_redis::{
    PoolError,
    redis::{
        Cmd,
        FromRedisValue,
        RedisResult, RedisError, ErrorKind,
        ToRedisArgs,
        cmd
    }
};
use crate::RDS_POOL;

pub async fn get<S: ToRedisArgs, T: FromRedisValue>(arg: S) -> RedisResult<T> {
    let mut conn = RDS_POOL.get().await
        .map_err(convert_pool_error)?;
    cmd("GET").arg(arg)
        .query_async(&mut conn).await
}

pub async fn set<S: ToRedisArgs>(arg: S) -> RedisResult<()> {
    let mut conn = RDS_POOL.get().await
        .map_err(convert_pool_error)?;
    cmd("SET").arg(arg)
        .query_async::<()>(&mut conn).await
}

/// SET+EXPIRE(key, time, value)
pub async fn setex(arg: &[&str;3]) -> RedisResult<()> {
    let mut conn = RDS_POOL.get().await
        .map_err(convert_pool_error)?;
    cmd("SET").arg(&[arg[0], arg[2]])
        .arg(&["EX", arg[1]])
        .query_async::<()>(&mut conn).await
}

pub async fn delete<S: ToRedisArgs>(arg: S) -> RedisResult<usize> {
    let mut conn = RDS_POOL.get().await
        .map_err(convert_pool_error)?;
    cmd("DEL").arg(arg)
        .query_async::<usize>(&mut conn).await
}

pub async fn delete_all<S: ToRedisArgs>() -> RedisResult<()> {
    let mut conn = RDS_POOL.get().await
        .map_err(convert_pool_error)?;
    cmd("flushdb")
        .query_async::<()>(&mut conn).await
}

fn convert_pool_error(pe: PoolError) -> RedisError {
    error!("{pe}");
    if let PoolError::Backend(re) = pe {
        return re;
    }
    //TODO: PoolError::PostCreateHook is infallible?

    return (ErrorKind::Extension, "PoolError", format!("{pe}")).into()
}
