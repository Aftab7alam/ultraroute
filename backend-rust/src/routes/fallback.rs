use crate::state::AppState;
use axum::body::{to_bytes, Body};
use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::StreamExt;
use serde_json::json;

const MAX_PROXY_HOPS: u8 = 3;

/// Strangler-Fig fallback proxy: forwards any route not yet natively implemented
/// in Rust to `NODE_FALLBACK_URL`, streaming the response body (including SSE),
/// preventing proxy loops via `x-ultraroute-proxy-hop`, and preserving auth/cookies.
/// If `NODE_FALLBACK_URL` is unset, returns a clean 404 JSON payload.
pub async fn proxy_to_node(State(state): State<AppState>, req: Request) -> Response {
    let Some(ref fallback) = state.config.node_fallback_url else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({
                "error": "Not found",
                "hint": "This endpoint is not yet migrated to Rust. Set NODE_FALLBACK_URL to proxy it to the Node backend."
            })),
        )
            .into_response();
    };

    // Guard against proxy loops in hybrid mode
    let current_hops: u8 = req
        .headers()
        .get("x-ultraroute-proxy-hop")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if current_hops >= MAX_PROXY_HOPS {
        return (
            StatusCode::LOOP_DETECTED,
            Json(json!({ "error": "Proxy loop detected between Rust and Node backends" })),
        )
            .into_response();
    }

    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    let target_url = format!("{}{path_and_query}", fallback.trim_end_matches('/'));
    let method = req.method().clone();
    let req_headers = req.headers().clone();
    let body_bytes = match to_bytes(req.into_body(), 128 * 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({ "error": "Request body too large" })),
            )
                .into_response();
        }
    };

    let mut builder = state.stream_client.request(method, &target_url);
    for (name, val) in req_headers.iter() {
        if name.as_str().eq_ignore_ascii_case("host")
            || name.as_str().eq_ignore_ascii_case("content-length")
            || name.as_str().eq_ignore_ascii_case("connection")
            || name.as_str().eq_ignore_ascii_case("x-ultraroute-proxy-hop")
        {
            continue;
        }
        builder = builder.header(name, val);
    }
    builder = builder.header("x-ultraroute-proxy-hop", (current_hops + 1).to_string());
    if !body_bytes.is_empty() {
        builder = builder.body(body_bytes);
    }

    match builder.send().await {
        Ok(resp) => {
            let status =
                StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let mut out_headers = axum::http::HeaderMap::new();
            for (k, v) in resp.headers() {
                if k.as_str().eq_ignore_ascii_case("transfer-encoding")
                    || k.as_str().eq_ignore_ascii_case("content-length")
                    || k.as_str().eq_ignore_ascii_case("connection")
                {
                    continue;
                }
                out_headers.insert(k, v.clone());
            }
            out_headers.insert(
                "x-ultraroute-backend",
                HeaderValue::from_static("node-fallback"),
            );

            let stream = resp
                .bytes_stream()
                .map(|c| c.map_err(|e| std::io::Error::other(e.to_string())));
            let mut response = Response::new(Body::from_stream(stream));
            *response.status_mut() = status;
            *response.headers_mut() = out_headers;
            response
        }
        Err(_) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": "Node fallback backend unavailable" })),
        )
            .into_response(),
    }
}
