use futures_util::StreamExt;
use serde_json::Value;

const MAX_SEARCH_BODY: usize = 4 * 1024 * 1024;

pub(super) async fn post(
    request: reqwest::RequestBuilder,
    body: &Value,
) -> Result<(u16, Vec<u8>), String> {
    let response = request
        .json(body)
        .send()
        .await
        .map_err(|e| format!("web provider request failed: {}", e.without_url()))?;
    let status = response.status().as_u16();
    let mut stream = response.bytes_stream();
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|e| format!("cannot read web provider response: {}", e.without_url()))?;
        if chunk.len() > MAX_SEARCH_BODY - out.len() {
            return Err("web provider response exceeds 4 MiB".into());
        }
        out.extend_from_slice(&chunk);
    }
    Ok((status, out))
}
