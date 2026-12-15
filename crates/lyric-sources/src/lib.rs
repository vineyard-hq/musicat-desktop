//! The worker's online lyrics providers. Desktop only calls the Musicat API.

mod candidates;
mod credits;
pub mod kugou;
pub mod kuwo;
pub mod lrclib;
pub mod lrcred;
pub mod netease;
pub mod qqmusic;

/// Cap decoded response bytes even when the upstream omits a length or uses compression.
async fn read_limited(mut response: reqwest::Response, limit: usize) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(
        response
            .content_length()
            .is_none_or(|size| size <= limit as u64),
        "oversized lyrics response"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        anyhow::ensure!(
            chunk.len() <= limit - bytes.len(),
            "oversized lyrics response"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}
