//! Port of `wiwi/server/routers/public.py` — `/public/models`.

use axum::extract::State;
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use serde_json::{json, Value};

use crate::app::{json_response, SharedState};

pub fn router() -> Router<SharedState> {
    Router::new().route("/public/models", get(public_models))
}

async fn public_models(State(state): State<SharedState>) -> Response {
    let mut names = state.router.group_names();
    names.sort();
    let mut groups: Vec<Value> = Vec::new();
    for gname in names {
        let deps = state.router.group(&gname);
        groups.push(json!({
            "name": gname,
            "deployments": deps.iter().map(|d| json!({
                "provider": d.provider.name,
                "type": d.provider.provider_type,
                "model_id": d.model_id,
            })).collect::<Vec<_>>(),
        }));
    }
    let aliases: serde_json::Map<String, Value> = state
        .router
        .settings
        .model_group_alias
        .iter()
        .map(|(k, v)| (k.clone(), wiwi_config::models::alias_value_to_json(v)))
        .collect();
    json_response(200, json!({"groups": groups, "aliases": aliases}), &[])
}
