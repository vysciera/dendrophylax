mod status;

use std::sync::Arc;

use axum::{
    routing::get,
    Router,
};

use crate::storage::Store;

#[derive(Clone)]
pub struct AppState{
    pub store: Arc<Store>,
}

pub fn router(store: Arc<Store>) -> Router {
    let state = AppState { store };

    Router::new()
        .route("/v1/status", get(status::status))
        .with_state(state)
}
