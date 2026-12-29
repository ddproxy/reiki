use worker::{Context, Env, Request, Response, Result, RouteContext, Router, event};

use crate::{CONFIG_VAR, EdgeConfig, EdgeError, EdgeResult, process};

#[event(fetch)]
async fn fetch(req: Request, env: Env, _ctx: Context) -> Result<Response> {
    Router::new()
        .post_async("/", handle)
        .post_async("/v1/redact", handle)
        .run(req, env)
        .await
}

async fn handle(mut req: Request, ctx: RouteContext<()>) -> Result<Response> {
    let raw = ctx.env.var(CONFIG_VAR).ok().map(|var| var.to_string());
    let config = match EdgeConfig::from_json(raw.as_deref()) {
        Ok(config) => config,
        Err(error) => return failed(error),
    };
    let body = req.bytes().await?;

    match process(&body, &config) {
        Ok(EdgeResult::Redacted { body }) => Response::from_json(&serde_json::json!({
            "ok": true,
            "redacted": body,
        })),
        Ok(EdgeResult::Blocked { detectors }) => Ok(Response::from_json(&serde_json::json!({
            "ok": false,
            "blocked": true,
            "detectors": detectors,
        }))?
        .with_status(422)),
        Err(error) => failed(error),
    }
}

fn failed(error: EdgeError) -> Result<Response> {
    let status = match error {
        EdgeError::NotConfigured { .. } => 503,
        EdgeError::Internal { .. } => 500,
        EdgeError::Oversize { .. } => 413,
        EdgeError::InvalidJson { .. } | EdgeError::UnsupportedShape { .. } => 400,
    };
    Ok(Response::from_json(&serde_json::json!({
        "ok": false,
        "error": error,
    }))?
    .with_status(status))
}
