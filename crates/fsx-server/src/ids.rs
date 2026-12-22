// SPDX-License-Identifier: GPL-3.0-only
//! Identifiers from the operating system's secure random source.

use fsx_core::executor::{Clock, Ids};
use fsx_types::{AccountId, CharacterId, SessionId};
use ring::rand::{SecureRandom, SystemRandom};

/// 128 random bits as 32 lowercase hex digits.
pub fn random_hex128() -> Result<String, ring::error::Unspecified> {
    let mut bytes = [0u8; 16];
    SystemRandom::new().fill(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// The executor's ID source. A failing random source is unrecoverable for
/// identity: the process aborts rather than issue a predictable ID.
#[derive(Debug, Default)]
pub struct RandomIds;

fn fresh(prefix: &str) -> String {
    match random_hex128() {
        Ok(hex) => format!("{prefix}{hex}"),
        Err(_) => std::process::abort(),
    }
}

impl Ids for RandomIds {
    fn account(&mut self) -> AccountId {
        AccountId::parse(&fresh("acct_")).unwrap_or_else(|_| std::process::abort())
    }
    fn character(&mut self) -> CharacterId {
        CharacterId::parse(&fresh("char_")).unwrap_or_else(|_| std::process::abort())
    }
    fn session(&mut self) -> SessionId {
        SessionId::parse(&fresh("sess_")).unwrap_or_else(|_| std::process::abort())
    }
    /// 64 bits from the secure source for a drop ID (`drop_` and 16 hex).
    fn drop_bits(&mut self) -> u64 {
        let mut bytes = [0u8; 8];
        if SystemRandom::new().fill(&mut bytes).is_err() {
            std::process::abort();
        }
        u64::from_be_bytes(bytes)
    }
}

#[derive(Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }

    fn now_ms(&self) -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
            .unwrap_or(0)
    }
}
