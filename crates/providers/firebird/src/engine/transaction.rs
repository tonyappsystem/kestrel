use std::time::{Duration, Instant};

use super::error::{FbResult, FirebirdError, FirebirdErrorKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxMode {
    Read,
    Write,
}

#[derive(Debug, Clone, Copy)]
pub struct TxOptions {
    pub mode: TxMode,
    pub read_committed: bool,
    pub rec_version: bool,
    pub nowait: bool,
}

impl TxOptions {
    pub fn read_default() -> Self {
        Self {
            mode: TxMode::Read,
            read_committed: true,
            rec_version: true,
            nowait: true,
        }
    }

    pub fn write_default() -> Self {
        Self {
            mode: TxMode::Write,
            read_committed: true,
            rec_version: true,
            nowait: true,
        }
    }

    /// TPB bytes for isc_start_transaction (classic ISC API).
    pub fn tpb(&self) -> Vec<u8> {
        // isc_tpb_version3 = 3, read=8, write=9, consistency=1, concurrency=2,
        // read_committed=15, rec_version=17, no_rec_version=18, wait=6, nowait=7
        let mut tpb = vec![3u8];
        tpb.push(match self.mode {
            TxMode::Read => 8,
            TxMode::Write => 9,
        });
        if self.read_committed {
            tpb.push(15);
        } else {
            tpb.push(2);
        }
        if self.read_committed {
            tpb.push(if self.rec_version { 17 } else { 18 });
        }
        tpb.push(if self.nowait { 7 } else { 6 });
        tpb
    }
}

/// Tracks a transaction lifetime to protect OAT/OIT.
pub struct TxGuard {
    pub id: u64,
    pub mode: TxMode,
    pub started_at: Instant,
    pub last_used: Instant,
    finished: bool,
}

impl TxGuard {
    pub fn new(id: u64, mode: TxMode) -> Self {
        let now = Instant::now();
        Self {
            id,
            mode,
            started_at: now,
            last_used: now,
            finished: false,
        }
    }

    pub fn touch(&mut self) {
        self.last_used = Instant::now();
    }

    pub fn idle_for(&self) -> Duration {
        self.last_used.elapsed()
    }

    pub fn mark_finished(&mut self) {
        self.finished = true;
    }
    pub fn finished(&self) -> bool {
        self.finished
    }
}

impl Drop for TxGuard {
    fn drop(&mut self) {
        if !self.finished {
            // Real code must rollback here (never panic).
            // We only mark; caller/integration should enforce rollback-on-drop at connection layer.
            tracing::warn!(tx_id = self.id, ?self.mode, "Firebird transaction dropped without commit/rollback");
        }
    }
}

pub struct TxWatchdogConfig {
    pub warn_after: Duration,
    pub auto_rollback_after: Duration,
}

impl Default for TxWatchdogConfig {
    fn default() -> Self {
        Self {
            warn_after: Duration::from_secs(60),
            auto_rollback_after: Duration::from_secs(300),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TxWatchdogAction {
    Warn { tx_id: u64, idle_secs: u64 },
    AutoRollback { tx_id: u64, idle_secs: u64 },
}

pub fn evaluate_tx_watchdog(
    tx: &TxGuard,
    cfg: &TxWatchdogConfig,
) -> FbResult<Option<TxWatchdogAction>> {
    if tx.finished() || tx.mode != TxMode::Write {
        return Ok(None);
    }
    let idle = tx.idle_for();
    if idle >= cfg.auto_rollback_after {
        return Ok(Some(TxWatchdogAction::AutoRollback {
            tx_id: tx.id,
            idle_secs: idle.as_secs(),
        }));
    }
    if idle >= cfg.warn_after {
        return Ok(Some(TxWatchdogAction::Warn {
            tx_id: tx.id,
            idle_secs: idle.as_secs(),
        }));
    }
    Ok(None)
}

/// Guardrail for UI/manual SQL execution.
pub fn ensure_write_allowed(read_only: bool, sql: &str) -> FbResult<()> {
    if !read_only {
        return Ok(());
    }
    let s = sql.trim_start().to_ascii_lowercase();
    let is_read = s.starts_with("select")
        || s.starts_with("with")
        || s.starts_with("show")
        || s.starts_with("execute block");
    if is_read {
        Ok(())
    } else {
        Err(FirebirdError::new(
            FirebirdErrorKind::Transaction,
            "read-only connection/transaction blocks write statements",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn read_tpb_has_read_committed_rec_version_nowait() {
        let tpb = TxOptions::read_default().tpb();
        assert_eq!(tpb, vec![3, 8, 15, 17, 7]);
    }
    #[test]
    fn watchdog_warns_then_rolls_back() {
        let mut tx = TxGuard::new(1, TxMode::Write);
        tx.last_used = Instant::now() - Duration::from_secs(301);
        let cfg = TxWatchdogConfig::default();
        let action = evaluate_tx_watchdog(&tx, &cfg).unwrap();
        assert_eq!(
            action,
            Some(TxWatchdogAction::AutoRollback {
                tx_id: 1,
                idle_secs: 301
            })
        );
    }
}
