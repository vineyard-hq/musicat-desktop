//! Authority travels only on the dedicated Musicat route. Ordinary source replies,
//! including ones with extra JSON fields, cannot override selection.
use anyhow::{Result, ensure};
use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};

use super::{Event, RESPONSE_LIMIT, report};
use crate::LyricsHit;

#[derive(Serialize)]
pub struct ApprovalRequest {
    asset: String,
}

/// A single approved encoding. The asset id alone is never enough to select one.
#[derive(Clone)]
pub struct Approval {
    scope: [u8; 32],
    version: u32,
    hit: Option<LyricsHit>,
}

#[derive(Deserialize)]
struct Envelope {
    approval: Authority,
    r#type: String,
}

#[derive(Deserialize)]
struct Authority {
    scope: String,
    version: u32,
}

impl ApprovalRequest {
    /// Validate the entire index before sending an asset, even after a match.
    pub fn listed(&self, body: &[u8]) -> Result<bool> {
        let index = std::str::from_utf8(body)
            .map_err(|_| anyhow::anyhow!("invalid approval index encoding"))?;
        let mut listed = false;
        for line in index.lines() {
            ensure!(
                line.len() == 64 && line.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
                "invalid approval index entry"
            );
            listed |= line == self.asset;
        }
        Ok(listed)
    }

    pub fn new(asset: [u8; 32]) -> Self {
        Self {
            asset: report::hex(&asset),
        }
    }
}

impl Approval {
    /// Parse the whole bounded response or reject it. Retain the original byte identity
    /// for a future report even when a restore put back the exact same sheet.
    pub fn read(body: &[u8]) -> Result<Vec<Self>> {
        ensure!(
            body.len() <= RESPONSE_LIMIT && body.ends_with(b"\n"),
            "incomplete approvals"
        );
        let mut entries = Vec::new();
        for line in body[..body.len() - 1].split(|&b| b == b'\n') {
            let envelope: Envelope = serde_json::from_slice(line)?;
            let authority = envelope.approval;
            let scope = report::unhex(&authority.scope)
                .ok_or_else(|| anyhow::anyhow!("invalid approval scope"))?;
            ensure!(
                entries.len() < 16
                    && authority.version > 0
                    && !entries.iter().any(|a: &Self| a.scope == scope),
                "invalid approval"
            );
            if envelope.r#type == "automatic" {
                entries.push(Self {
                    scope,
                    version: authority.version,
                    hit: None,
                });
                continue;
            }
            let event: Event = serde_json::from_slice(line)?;
            let Some((_, mut hits)) = event.into_received(line)? else {
                anyhow::bail!("missing approved reply")
            };
            ensure!(
                hits.len() == 1 && !hits[0].instrumental && !hits[0].lyrics.is_empty(),
                "invalid approved sheet"
            );
            entries.push(Self {
                scope,
                version: authority.version,
                hit: Some(hits.remove(0)),
            });
        }
        Ok(entries)
    }

    /// Refuse another asset, edit or encoding, even one with identical metadata.
    pub fn select(entries: &[Self], asset: [u8; 32], audio: [u8; 32]) -> Option<&Self> {
        let mut input = Context::new(&SHA256);
        input.update(b"musicat-approval-v1\0");
        input.update(report::hex(&asset).as_bytes());
        input.update(report::hex(&audio).as_bytes());
        let scope = input.finish();
        entries.iter().find(|a| a.scope == scope.as_ref())
    }

    /// A new publication must advance the same scope, or be byte-identical.
    pub fn supersedes(&self, old: &Self) -> bool {
        self.scope == old.scope
            && (self.version > old.version
                || (self.version == old.version
                    && self.hit.as_ref().and_then(|hit| hit.candidate)
                        == old.hit.as_ref().and_then(|hit| hit.candidate)))
    }

    pub fn version(&self) -> u32 {
        self.version
    }
    pub fn hit(&self) -> Option<&LyricsHit> {
        self.hit.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lyrics_wire::Candidate;

    #[test]
    fn an_empty_index_is_valid_but_a_partial_match_is_not() {
        let request = ApprovalRequest::new([1; 32]);
        assert!(!request.listed(b"").unwrap());
        let line = format!("{}\n", request.asset);
        assert!(request.listed(line.as_bytes()).unwrap());
        assert!(request.listed(format!("{line}abc").as_bytes()).is_err());
    }

    #[test]
    fn the_scope_binds_both_hashes_and_the_report_binds_the_approval() {
        let line=serde_json::json!({"type":"reply","source":"Kugou","hits":[{
          "title":"Synthetic","artist":"Example","trust":1,"instrumental":false,"writers":["Writer"],
          "lyrics":{"Plain":{"text":"sample"}}}],"approval":{"scope":"c42692b7e20e28a6c4195a63363748843e61f83c1addc547016c79b965e8cd93","version":2}}).to_string();
        assert!(Approval::read(line.as_bytes()).is_err());
        let body = format!("{line}\n");
        let entries = Approval::read(body.as_bytes()).unwrap();
        assert!(Approval::select(&entries, [1; 32], [3; 32]).is_none());
        assert!(Approval::select(&entries, [2; 32], [2; 32]).is_none());
        let found = Approval::select(&entries, [1; 32], [2; 32]).unwrap();
        assert_eq!(found.version(), 2);
        assert_eq!(
            found.hit().unwrap().candidate,
            Candidate::of_line(line.as_bytes(), 0)
        );
        assert_eq!(found.hit().unwrap().writers, ["Writer"]);
        assert!(Approval::read(body.repeat(2).as_bytes()).is_err());
    }
}
