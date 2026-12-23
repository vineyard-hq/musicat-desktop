use std::collections::HashSet;

use anyhow::Result;
use music::AccountChoice;
use ytmusic::{Identity, YtMusic};

const LIMIT: usize = 8;

pub struct Account {
    pub index: usize,
    pub identity: Identity,
}

impl Account {
    pub fn id(&self) -> String {
        match &self.identity.page_id {
            Some(page) => format!("{}:{page}", self.index),
            None => self.index.to_string(),
        }
    }

    pub fn choice(&self) -> AccountChoice {
        AccountChoice {
            id: self.id(),
            name: self.identity.profile.name.clone(),
            detail: self.identity.profile.email.clone(),
        }
    }
}

/// The accounts the cookies are signed in to, or none when they could not be asked, whatever
/// the reason.
pub async fn list(cookies: &str) -> Vec<Account> {
    discover(cookies, &|| true).await.unwrap_or_else(|error| {
        log::debug!(
            "youtube: account discovery failed: {}",
            music::trouble::log_category(error)
        );
        Vec::new()
    })
}

/// The accounts the cookies are signed in to. An error means not even the first could be asked,
/// and the caller tells a refusal of the cookies from a service that did not answer. Past the
/// first, a failure only says there are no more accounts. `proceed` is asked before each
/// account, and a sign-in that was given up meanwhile sends nothing more.
pub async fn discover(cookies: &str, proceed: &(dyn Fn() -> bool + Sync)) -> Result<Vec<Account>> {
    let mut found: Vec<Account> = Vec::new();
    let mut seen = HashSet::new();
    for index in 0..LIMIT {
        if !proceed() {
            anyhow::bail!("account discovery was given up");
        }
        let identities = match YtMusic::with_cookies(cookies)
            .as_user(index)
            .identities()
            .await
        {
            Ok(identities) => identities,
            Err(error) if index == 0 => return Err(error),
            Err(error) => {
                log::debug!(
                    "youtube: account discovery stopped: {}",
                    music::trouble::log_category(error)
                );
                break;
            }
        };
        let known = found.len();
        for identity in identities {
            if seen.insert(identity.key()) {
                found.push(Account { index, identity });
            }
        }
        if found.len() == known {
            break;
        }
    }
    Ok(found)
}
