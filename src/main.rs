use std::{
    fs,
    path::Path,
    sync::Arc,
};

use dendrophylax::{
    api,
    storage::Store,
};
use tokio::net::UnixListener;

const DATABASE_PATH: &str = "./dendrophylax.db";
const SOCKET_PATH: &str = "/tmp/dendrophylax.sock";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt::init();

    let store = Arc::new(
        Store::local(DATABASE_PATH).await?,
    );

    let app = api::router(store);

    remove_existing_socket(SOCKET_PATH)?;

    let listener = UnixListener::bind(SOCKET_PATH)?;

    tracing::info!(
        socket = SOCKET_PATH,
        "dendrophylax listening"
    );

    axum::serve(listener, app).await?;
    Ok(())
}

fn remove_existing_socket(path: impl AsRef<Path>) -> std::io::Result<()> {
    let path = path.as_ref();

    if path.exists() {
        fs::remove_file(path)?;
    }

    Ok(())
}
